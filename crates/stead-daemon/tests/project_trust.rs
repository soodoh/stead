//! End-to-end tests for per-Project pi trust (#451): asking once per Project, reusing across
//! Worktrees, pi profiles, resumed and forked sessions, checking each launch `cwd`, ignoring bare
//! `.pi/` and `~/.agents/skills`, reading `trust.json` (including multi-profile "any no wins" and
//! Stead override), changing trust via `project_trust` / `project_set_trust` from the next launch,
//! fork-PR Worktree `--no-approve` override, and concurrent Thread / stop / profile-switch
//! coordination.

mod common;

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use common::claude::{FakeClaude, Follower, on_profile, says};
use common::diagnostics::WaitForNoProcess;
use common::index;
use common::pi::{FakePi, pi_scenario};
use common::{Home, outcome, wait_for};
use serde_json::Value;
use stead_client::Client;
use stead_daemon::database::{
    Database, MIGRATIONS, projects as db_projects, threads as db_threads, worktrees as db_worktrees,
};
use stead_daemon::needs_you;
use stead_daemon::project_trust::{CHOICE_TRUSTED, CHOICE_UNTRUSTED, PROMPT_ID};
use stead_daemon::serve::Options;
use stead_daemon::session::{Requests, SteadyRequests};
use stead_protocol::project::{
    Project, ProjectId, ProjectTrust, ProjectTrustDecision, ProjectTrustSource,
};
use stead_protocol::request::{ErrorCode, Outcome, RequestBody, ResponseBody};
use stead_protocol::stream::SubscriptionId;
use stead_protocol::thread::{ThreadOptions, ThreadState, WorkspaceStrategy};
use stead_protocol::thread_log::{
    ChoiceId, HarnessRequestId, Item, ItemKind, PromptAnswer, PromptId, ThreadId,
};

fn options(home: &Home) -> Options {
    Options {
        requests: Arc::new(SteadyRequests),
        ..home.options()
    }
}

/// Routes `QuestionAnswer` through `threads::answer_question_by_thread` while `as_thread` is set.
struct MaybeByThread {
    as_thread: Arc<AtomicBool>,
}

impl Requests for MaybeByThread {
    fn check(
        &self,
        body: &RequestBody,
        profiles: &stead_daemon::profile::Profiles,
        project_path: Option<&str>,
    ) -> Option<stead_protocol::request::RequestError> {
        SteadyRequests.check(body, profiles, project_path)
    }

    fn apply(
        &self,
        tx: &mut stead_daemon::database::WriteTx<'_>,
        principal: stead_protocol::server::Principal,
        body: RequestBody,
        profiles: &stead_daemon::profile::Profiles,
        repo: Option<&str>,
        now: stead_protocol::Timestamp,
    ) -> rusqlite::Result<Outcome> {
        if self.as_thread.load(Ordering::SeqCst)
            && let RequestBody::QuestionAnswer {
                thread_id,
                request_id,
                answers,
            } = body
        {
            return stead_daemon::threads::answer_question_by_thread(
                tx,
                ThreadId::new("delegated-parent"),
                &thread_id,
                request_id,
                answers,
                profiles,
                now,
            );
        }
        SteadyRequests.apply(tx, principal, body, profiles, repo, now)
    }

    fn answer(
        &self,
        connection: &rusqlite::Connection,
        principal: stead_protocol::server::Principal,
        body: RequestBody,
    ) -> rusqlite::Result<Outcome> {
        SteadyRequests.answer(connection, principal, body)
    }
}

fn result(client: &Client, body: RequestBody) -> ResponseBody {
    let request = client.request(body);
    match outcome(client, request) {
        Outcome::Result(result) => result,
        Outcome::Error(error) => panic!("expected request to succeed, got: {error:?}"),
    }
}

fn error_code(client: &Client, body: RequestBody) -> ErrorCode {
    let request = client.request(body);
    match outcome(client, request) {
        Outcome::Error(error) => error.code,
        Outcome::Result(result) => panic!("expected request error, got: {result:?}"),
    }
}

fn init_git_repo(dir: &Path) -> PathBuf {
    fs::create_dir_all(dir).unwrap();
    for args in [
        &["init", "-b", "main"][..],
        &["config", "user.email", "dev@example.com"],
        &["config", "user.name", "Dev"],
    ] {
        let status = Command::new("git")
            .arg("-C")
            .arg(dir)
            .args(args)
            .status()
            .unwrap();
        assert!(status.success(), "git {args:?}");
    }
    fs::write(dir.join("README.md"), "# repo\n").unwrap();
    for args in [&["add", "."][..], &["commit", "-m", "init"]] {
        let status = Command::new("git")
            .arg("-C")
            .arg(dir)
            .args(args)
            .status()
            .unwrap();
        assert!(status.success(), "git {args:?}");
    }
    fs::canonicalize(dir).unwrap()
}

fn add_project(client: &Client, repo: &Path) -> Project {
    let ResponseBody::ProjectAdded { project } = result(
        client,
        RequestBody::ProjectAdd {
            path: repo.to_str().unwrap().to_owned(),
            title: None,
        },
    ) else {
        panic!("expected ProjectAdded");
    };
    project
}

fn create_pi_thread(
    client: &Client,
    cwd: &Path,
    profile: &str,
    workspace: Option<WorkspaceStrategy>,
) -> ThreadId {
    let ResponseBody::ThreadCreated { thread } = result(
        client,
        RequestBody::ThreadCreate {
            cwd: cwd.to_str().unwrap().to_owned(),
            title: None,
            options: Some(Box::new(on_profile(profile))),
            workspace: workspace.map(Box::new),
        },
    ) else {
        panic!("expected ThreadCreated");
    };
    thread.id
}

fn get_trust(client: &Client, project_id: &ProjectId) -> ProjectTrust {
    let ResponseBody::ProjectTrust { trust } = result(
        client,
        RequestBody::ProjectTrust {
            project_id: project_id.clone(),
        },
    ) else {
        panic!("expected ProjectTrust");
    };
    trust
}

fn set_trust(
    client: &Client,
    project_id: &ProjectId,
    decision: Option<ProjectTrustDecision>,
) -> ProjectTrust {
    let ResponseBody::ProjectTrustSet { trust } = result(
        client,
        RequestBody::ProjectSetTrust {
            project_id: project_id.clone(),
            decision,
        },
    ) else {
        panic!("expected ProjectTrustSet");
    };
    trust
}

fn answer_trust(
    client: &Client,
    thread_id: &ThreadId,
    request_id: &HarnessRequestId,
    choice: &str,
) {
    let ResponseBody::QuestionAnswered = result(
        client,
        RequestBody::QuestionAnswer {
            thread_id: thread_id.clone(),
            request_id: request_id.clone(),
            answers: vec![PromptAnswer {
                prompt_id: PromptId::new(PROMPT_ID),
                choices: vec![ChoiceId::new(choice)],
                other: None,
            }],
        },
    ) else {
        panic!("expected QuestionAnswered");
    };
}

fn follow(home: &Home, thread_id: &ThreadId) -> Follower {
    Follower::follow(home.connect().0, thread_id.clone())
}

fn wait_for_open_question(follower: &Follower) -> HarnessRequestId {
    let items = follower.wait_until("an open project-trust question", |items| {
        items
            .iter()
            .any(|item| matches!(item.kind, ItemKind::Question { .. }) && item.resolution.is_none())
    });
    items
        .into_iter()
        .find_map(|item| match item.kind {
            ItemKind::Question { request_id, .. } if item.resolution.is_none() => Some(request_id),
            _ => None,
        })
        .expect("open project-trust question")
}

fn wait_for_turn_reply(follower: &Follower, turns: usize, expected: &str) -> Vec<Item> {
    let items = follower.wait_for_turns(turns);
    assert!(
        items.iter().any(|item| {
            matches!(&item.kind, ItemKind::AssistantMessage { text, .. } if text == expected)
        }),
        "expected assistant reply `{expected}` after {turns} turn(s), got: {items:#?}"
    );
    items
}

fn wait_for_turn_completed(follower: &Follower, count: usize) -> Vec<Item> {
    follower.wait_for_turns(count)
}

struct IndexWatcher {
    client: Client,
    subscription: SubscriptionId,
}

impl IndexWatcher {
    fn of(home: &Home) -> Self {
        let (client, _) = home.connect();
        let subscription = client.subscribe_environment_index();
        Self {
            client,
            subscription,
        }
    }

    fn wait_needs_you_count(&self, count: usize) -> Vec<(String, Value)> {
        wait_for(&format!("{count} Needs you item(s)"), || {
            while self.client.events().try_recv().is_ok() {}
            let (cursor, records) = self.client.environment_index(self.subscription)?;
            cursor?;
            let items: Vec<(String, Value)> = records
                .of_kind(needs_you::RECORD_KIND)
                .map(|(id, value)| (id.to_owned(), value.clone()))
                .collect();
            (items.len() == count).then_some(items)
        })
    }

    #[track_caller]
    fn wait_thread_state(&self, thread_id: &ThreadId, expected: ThreadState) {
        let what = format!("thread state {expected:?}");
        index::wait_for_thread_record(
            &self.client,
            self.subscription,
            thread_id,
            &what,
            |record| {
                let state: ThreadState =
                    serde_json::from_value(record.get("state")?.clone()).ok()?;
                (state == expected).then_some(())
            },
        );
    }
}

fn has_flag(args: &str, flag: &str) -> bool {
    args.split_whitespace().any(|arg| arg == flag)
}

#[test]
fn asks_once_per_project_reuses_for_worktree_profile_resume_and_fork() {
    let home = Home::new();
    let pi_work_home = home.root().join("pi-work-home");
    fs::create_dir_all(&pi_work_home).unwrap();
    home.configure(&format!(
        r#"
[profiles.pi-work]
harness = "pi"
home = "{}"
"#,
        pi_work_home.display()
    ));

    let pi = FakePi::install(
        &home,
        &pi_scenario(&[
            "first reply",
            "worktree reply",
            "second profile reply",
            "forked reply",
            "resumed reply",
        ]),
    );
    let repo = init_git_repo(&home.root().join("repo"));
    fs::create_dir_all(repo.join(".pi")).unwrap();
    fs::write(repo.join(".pi/settings.json"), "{}").unwrap();

    let as_thread = Arc::new(AtomicBool::new(false));
    let steady = home.start(Options {
        requests: Arc::new(MaybeByThread {
            as_thread: Arc::clone(&as_thread),
        }),
        ..home.options()
    });
    let (client, _) = home.connect();
    let index = IndexWatcher::of(&home);
    let project = add_project(&client, &repo);

    // Undecided initially.
    let initial = get_trust(&client, &project.id);
    assert_eq!(initial.decision, None);
    assert_eq!(initial.source, None);
    assert_eq!(initial.stored, None);
    assert_eq!(initial.pi_trust_file, None);

    // First pi launch opens one blocking project-trust question without spawning pi.
    let t1 = create_pi_thread(&client, &repo, "pi", Some(WorkspaceStrategy::Checkout));
    let f1 = follow(&home, &t1);
    result(&client, RequestBody::thread_send(t1.clone(), "hello"));

    let request_id = wait_for_open_question(&f1);
    let needs = index.wait_needs_you_count(1);
    assert_eq!(needs[0].1["kind"], "question");
    assert_eq!(needs[0].1["title"], "Project trust");
    index.wait_thread_state(&t1, ThreadState::WaitingOnUser);
    assert!(
        pi.launches().is_empty(),
        "pi must not launch before the owner answers project trust"
    );

    // Dismissing, interrupting, or letting another Thread answer project trust is refused.
    assert_eq!(
        error_code(
            &client,
            RequestBody::QuestionDismiss {
                thread_id: t1.clone(),
                request_id: request_id.clone(),
            },
        ),
        ErrorCode::InvalidAnswer
    );
    assert_eq!(
        error_code(
            &client,
            RequestBody::ThreadInterrupt {
                thread_id: t1.clone(),
            },
        ),
        ErrorCode::ThreadNotWorking
    );
    assert_eq!(
        error_code(
            &client,
            RequestBody::thread_interrupt_and_send(t1.clone(), "skip trust"),
        ),
        ErrorCode::QuestionPending
    );
    as_thread.store(true, Ordering::SeqCst);
    assert_eq!(
        error_code(
            &client,
            RequestBody::QuestionAnswer {
                thread_id: t1.clone(),
                request_id: request_id.clone(),
                answers: vec![PromptAnswer {
                    prompt_id: PromptId::new(PROMPT_ID),
                    choices: vec![ChoiceId::new(CHOICE_TRUSTED)],
                    other: None,
                }],
            },
        ),
        ErrorCode::InvalidAnswer
    );
    as_thread.store(false, Ordering::SeqCst);

    // Answering "trusted" launches pi with --approve and settles Needs you.
    answer_trust(&client, &t1, &request_id, CHOICE_TRUSTED);
    index.wait_needs_you_count(0);
    let items_after_turn1 = wait_for_turn_reply(&f1, 1, "first reply");

    let launches = pi.launches();
    assert_eq!(launches.len(), 1, "unexpected launches: {launches:#?}");
    assert!(
        has_flag(&launches[0].1, "--approve"),
        "expected --approve in {:?}",
        launches[0].1
    );
    assert!(!has_flag(&launches[0].1, "--no-approve"));

    let after_answer = get_trust(&client, &project.id);
    assert_eq!(after_answer.decision, Some(ProjectTrustDecision::Trusted));
    assert_eq!(after_answer.source, Some(ProjectTrustSource::Stead));
    assert_eq!(after_answer.stored, Some(ProjectTrustDecision::Trusted));

    // A Worktree of the same Project reuses the stored answer without asking again.
    let t_wt = create_pi_thread(
        &client,
        &repo,
        "pi",
        Some(WorkspaceStrategy::NewWorktree {
            base: None,
            branch: Some("trust-wt".to_owned()),
        }),
    );
    let f_wt = follow(&home, &t_wt);
    result(&client, RequestBody::thread_send(t_wt.clone(), "in wt"));
    wait_for_turn_reply(&f_wt, 1, "worktree reply");
    let launches = pi.launches();
    assert_eq!(launches.len(), 2, "unexpected launches: {launches:#?}");
    assert!(
        has_flag(&launches[1].1, "--approve"),
        "Worktree launch must reuse --approve: {:?}",
        launches[1].1
    );

    // Another pi profile on the same Project also reuses the stored answer.
    let t_profile = create_pi_thread(&client, &repo, "pi-work", Some(WorkspaceStrategy::Checkout));
    let f_profile = follow(&home, &t_profile);
    result(
        &client,
        RequestBody::thread_send(t_profile.clone(), "other profile"),
    );
    wait_for_turn_reply(&f_profile, 1, "second profile reply");
    let launches = pi.launches();
    assert_eq!(launches.len(), 3, "unexpected launches: {launches:#?}");
    assert!(
        has_flag(&launches[2].1, "--approve"),
        "second pi profile must reuse --approve: {:?}",
        launches[2].1
    );

    // Forking Thread 1 launches a native pi fork with --approve.
    let anchor_item = items_after_turn1
        .iter()
        .rev()
        .find(|item| matches!(item.kind, ItemKind::AssistantMessage { .. }))
        .expect("assistant message item")
        .id
        .clone();
    let ResponseBody::ThreadForked { thread: forked } = result(
        &client,
        RequestBody::ThreadFork {
            thread_id: t1.clone(),
            item_id: anchor_item,
            title: None,
        },
    ) else {
        panic!("expected ThreadForked");
    };
    let f_fork = follow(&home, &forked.id);
    result(
        &client,
        RequestBody::thread_send(forked.id.clone(), "fork prompt"),
    );
    wait_for_turn_reply(&f_fork, 2, "forked reply");
    let launches = pi.launches();
    assert_eq!(launches.len(), 4, "unexpected launches: {launches:#?}");
    assert!(
        has_flag(&launches[3].1, "--fork") && has_flag(&launches[3].1, "--approve"),
        "fork launch must pass --fork and --approve: {:?}",
        launches[3].1
    );

    // Kill holders, restart Steady, and resume Thread 1 -> must pass --session and --approve.
    drop(f1);
    drop(f_wt);
    drop(f_profile);
    drop(f_fork);
    drop(index);
    drop(client);
    drop(steady);
    for socket in home.holder_sockets() {
        let _ = common::end_holder(&socket);
    }
    home.wait_for_no_process();

    let _steady2 = home.start(options(&home));
    let (client2, _) = home.connect();
    let f1_resumed = follow(&home, &t1);
    result(&client2, RequestBody::thread_send(t1.clone(), "resume me"));
    wait_for_turn_reply(&f1_resumed, 2, "resumed reply");

    let launches = pi.launches();
    assert_eq!(launches.len(), 5, "unexpected launches: {launches:#?}");
    assert!(
        has_flag(&launches[4].1, "--session") && has_flag(&launches[4].1, "--approve"),
        "resumed launch must pass --session and --approve: {:?}",
        launches[4].1
    );
}

#[test]
fn untrusted_answer_passes_no_approve_and_reuses_for_worktree() {
    let home = Home::new();
    let pi = FakePi::install(&home, &pi_scenario(&["untrusted reply", "wt untrusted"]));
    let repo = init_git_repo(&home.root().join("repo"));
    fs::create_dir_all(repo.join(".pi/extensions")).unwrap();

    let _steady = home.start(options(&home));
    let (client, _) = home.connect();
    let index = IndexWatcher::of(&home);
    let project = add_project(&client, &repo);

    let t1 = create_pi_thread(&client, &repo, "pi", Some(WorkspaceStrategy::Checkout));
    let f1 = follow(&home, &t1);
    result(&client, RequestBody::thread_send(t1.clone(), "hello"));

    let request_id = wait_for_open_question(&f1);
    answer_trust(&client, &t1, &request_id, CHOICE_UNTRUSTED);
    index.wait_needs_you_count(0);
    wait_for_turn_reply(&f1, 1, "untrusted reply");

    let launches = pi.launches();
    assert_eq!(launches.len(), 1);
    assert!(has_flag(&launches[0].1, "--no-approve"));
    assert!(!has_flag(&launches[0].1, "--approve"));

    let trust = get_trust(&client, &project.id);
    assert_eq!(trust.decision, Some(ProjectTrustDecision::Untrusted));
    assert_eq!(trust.source, Some(ProjectTrustSource::Stead));

    // Worktree reuses --no-approve without asking.
    let t_wt = create_pi_thread(
        &client,
        &repo,
        "pi",
        Some(WorkspaceStrategy::NewWorktree {
            base: None,
            branch: Some("untrusted-wt".to_owned()),
        }),
    );
    let f_wt = follow(&home, &t_wt);
    result(&client, RequestBody::thread_send(t_wt.clone(), "wt hello"));
    wait_for_turn_reply(&f_wt, 1, "wt untrusted");
    let launches = pi.launches();
    assert_eq!(launches.len(), 2);
    assert!(has_flag(&launches[1].1, "--no-approve"));
}

#[test]
fn repo_without_trust_gated_files_never_asks_and_checks_each_launch_cwd() {
    let home = Home::new();
    let pi = FakePi::install(&home, &pi_scenario(&["clean reply", "wt reply"]));
    // User's ~/.agents/skills must never trigger project trust.
    fs::create_dir_all(home.root().join("user/.agents/skills")).unwrap();
    let repo = init_git_repo(&home.root().join("user/clean-repo"));
    // A bare `.pi/` directory with an unrelated file does not trigger trust.
    fs::create_dir_all(repo.join(".pi")).unwrap();
    fs::write(repo.join(".pi/notes.txt"), "not gated").unwrap();

    let _steady = home.start(options(&home));
    let (client, _) = home.connect();
    let _project = add_project(&client, &repo);

    // Checkout has nothing to trust -> never asks, passes neither flag.
    let t_checkout = create_pi_thread(&client, &repo, "pi", Some(WorkspaceStrategy::Checkout));
    let f_checkout = follow(&home, &t_checkout);
    result(
        &client,
        RequestBody::thread_send(t_checkout.clone(), "clean"),
    );
    wait_for_turn_reply(&f_checkout, 1, "clean reply");
    let launches = pi.launches();
    assert_eq!(launches.len(), 1);
    assert!(!has_flag(&launches[0].1, "--approve"));
    assert!(!has_flag(&launches[0].1, "--no-approve"));

    // A Worktree of the same Project that DOES have `.pi/mcp.json` must ask!
    let ResponseBody::ThreadCreated { thread: wt_thread } = result(
        &client,
        RequestBody::ThreadCreate {
            cwd: repo.to_str().unwrap().to_owned(),
            title: None,
            options: Some(Box::new(on_profile("pi"))),
            workspace: Some(Box::new(WorkspaceStrategy::NewWorktree {
                base: None,
                branch: Some("adds-pi-mcp".to_owned()),
            })),
        },
    ) else {
        panic!("expected ThreadCreated");
    };
    let wt_dir = PathBuf::from(&wt_thread.cwd);
    fs::create_dir_all(wt_dir.join(".pi")).unwrap();
    fs::write(wt_dir.join(".pi/mcp.json"), "{}").unwrap();

    let f_wt = follow(&home, &wt_thread.id);
    result(
        &client,
        RequestBody::thread_send(wt_thread.id.clone(), "has mcp"),
    );
    let request_id = wait_for_open_question(&f_wt);
    assert_eq!(pi.launches().len(), 1);

    answer_trust(&client, &wt_thread.id, &request_id, CHOICE_TRUSTED);
    wait_for_turn_reply(&f_wt, 1, "wt reply");
    let launches = pi.launches();
    assert_eq!(launches.len(), 2);
    assert!(has_flag(&launches[1].1, "--approve"));
}

#[test]
fn agents_skills_in_repo_or_ancestor_asks_while_user_home_skills_does_not() {
    let home = Home::new();
    let pi = FakePi::install(&home, &pi_scenario(&["skills reply"]));
    fs::create_dir_all(home.root().join("user/.agents/skills")).unwrap();
    let repo = init_git_repo(&home.root().join("user/skills-repo"));
    fs::create_dir_all(repo.join(".agents/skills")).unwrap();
    let nested = repo.join("packages/app");
    fs::create_dir_all(&nested).unwrap();

    let _steady = home.start(options(&home));
    let (client, _) = home.connect();
    let _project = add_project(&client, &repo);

    let t = create_pi_thread(&client, &nested, "pi", Some(WorkspaceStrategy::Checkout));
    let f = follow(&home, &t);
    result(&client, RequestBody::thread_send(t.clone(), "nested"));
    let request_id = wait_for_open_question(&f);
    assert!(pi.launches().is_empty());

    answer_trust(&client, &t, &request_id, CHOICE_TRUSTED);
    wait_for_turn_reply(&f, 1, "skills reply");
    let launches = pi.launches();
    assert_eq!(launches.len(), 1);
    assert!(has_flag(&launches[0].1, "--approve"));
}

#[test]
fn pi_trust_json_parent_multi_profile_disagreement_and_stead_override() {
    let home = Home::new();
    let pi_home_a = home.root().join("pi-home-a");
    let pi_home_b = home.root().join("pi-home-b");
    fs::create_dir_all(&pi_home_a).unwrap();
    fs::create_dir_all(&pi_home_b).unwrap();
    home.configure(&format!(
        r#"
[profiles.pi]
enabled = false

[profiles.pi-a]
harness = "pi"
home = "{}"

[profiles.pi-b]
harness = "pi"
home = "{}"
"#,
        pi_home_a.display(),
        pi_home_b.display()
    ));

    let pi = FakePi::install(&home, &pi_scenario(&["one", "two", "three", "four"]));
    let code_root = home.root().join("code");
    let repo = init_git_repo(&code_root.join("repo"));
    fs::create_dir_all(repo.join(".pi")).unwrap();
    fs::write(repo.join(".pi/settings.json"), "{}").unwrap();
    let canonical_code_root = fs::canonicalize(&code_root).unwrap();

    // Parent directory trusted in pi-a's trust.json; pi-b has no trust.json yet.
    fs::write(
        pi_home_a.join("trust.json"),
        format!("{{\"{}\": true}}", canonical_code_root.display()),
    )
    .unwrap();

    let _steady = home.start(options(&home));
    let (client, _) = home.connect();
    let project = add_project(&client, &repo);

    let status = get_trust(&client, &project.id);
    assert_eq!(status.decision, Some(ProjectTrustDecision::Trusted));
    assert_eq!(status.source, Some(ProjectTrustSource::PiTrustFile));
    assert_eq!(status.stored, None);
    assert_eq!(status.pi_trust_file, Some(ProjectTrustDecision::Trusted));

    // Launches in a Worktree (outside code_root!) without asking and passes --approve!
    let t1 = create_pi_thread(
        &client,
        &repo,
        "pi-a",
        Some(WorkspaceStrategy::NewWorktree {
            base: None,
            branch: Some("trust-json-wt".to_owned()),
        }),
    );
    let f1 = follow(&home, &t1);
    result(&client, RequestBody::thread_send(t1.clone(), "hi"));
    wait_for_turn_reply(&f1, 1, "one");
    assert!(has_flag(&pi.launches()[0].1, "--approve"));

    // Now pi-b's trust.json saves `false` for the repo -> disagreement, any "no" wins!
    fs::write(
        pi_home_b.join("trust.json"),
        format!("{{\"{}\": false}}", repo.display()),
    )
    .unwrap();
    let status = get_trust(&client, &project.id);
    assert_eq!(status.decision, Some(ProjectTrustDecision::Untrusted));
    assert_eq!(status.source, Some(ProjectTrustSource::PiTrustFile));
    assert_eq!(status.pi_trust_file, Some(ProjectTrustDecision::Untrusted));

    let t2 = create_pi_thread(&client, &repo, "pi-a", Some(WorkspaceStrategy::Checkout));
    let f2 = follow(&home, &t2);
    result(&client, RequestBody::thread_send(t2.clone(), "hi 2"));
    wait_for_turn_reply(&f2, 1, "two");
    assert!(has_flag(&pi.launches()[1].1, "--no-approve"));

    // Stead's stored answer overrides trust.json.
    let overridden = set_trust(&client, &project.id, Some(ProjectTrustDecision::Trusted));
    assert_eq!(overridden.decision, Some(ProjectTrustDecision::Trusted));
    assert_eq!(overridden.source, Some(ProjectTrustSource::Stead));
    assert_eq!(overridden.stored, Some(ProjectTrustDecision::Trusted));
    assert_eq!(
        overridden.pi_trust_file,
        Some(ProjectTrustDecision::Untrusted)
    );

    let t3 = create_pi_thread(&client, &repo, "pi-b", Some(WorkspaceStrategy::Checkout));
    let f3 = follow(&home, &t3);
    result(&client, RequestBody::thread_send(t3.clone(), "hi 3"));
    wait_for_turn_reply(&f3, 1, "three");
    assert!(has_flag(&pi.launches()[2].1, "--approve"));

    // Clearing Stead's override falls back to trust.json ("untrusted").
    let cleared = set_trust(&client, &project.id, None);
    assert_eq!(cleared.decision, Some(ProjectTrustDecision::Untrusted));
    assert_eq!(cleared.source, Some(ProjectTrustSource::PiTrustFile));
    assert_eq!(cleared.stored, None);
    assert_eq!(cleared.pi_trust_file, Some(ProjectTrustDecision::Untrusted));

    let t4 = create_pi_thread(&client, &repo, "pi-a", Some(WorkspaceStrategy::Checkout));
    let f4 = follow(&home, &t4);
    result(&client, RequestBody::thread_send(t4.clone(), "hi 4"));
    wait_for_turn_reply(&f4, 1, "four");
    assert!(has_flag(&pi.launches()[3].1, "--no-approve"));
}

#[test]
fn fork_pr_worktree_always_gets_no_approve_even_in_trusted_project() {
    let home = Home::new();
    let pi = FakePi::install(
        &home,
        &pi_scenario(&["fork reply", "fork reply trusted project"]),
    );
    let repo = init_git_repo(&home.root().join("repo"));
    fs::create_dir_all(repo.join(".pi/extensions")).unwrap();

    let steady = home.start(options(&home));
    let (client, _) = home.connect();
    let project = add_project(&client, &repo);

    // 1. Undecided Project + fork PR Worktree -> never asks, passes --no-approve.
    let t_undecided = create_pi_thread(
        &client,
        &repo,
        "pi",
        Some(WorkspaceStrategy::NewWorktree {
            base: None,
            branch: Some("pr-10".to_owned()),
        }),
    );
    steady
        .database()
        .write({
            let tid = t_undecided.clone();
            move |tx| {
                let wt = db_worktrees::of_thread(tx, &tid)?.expect("worktree for thread");
                db_worktrees::set_holds_fork_pr(tx, wt.id, true)
            }
        })
        .unwrap();
    let f_undecided = follow(&home, &t_undecided);
    result(
        &client,
        RequestBody::thread_send(t_undecided.clone(), "check fork"),
    );
    wait_for_turn_reply(&f_undecided, 1, "fork reply");
    assert_eq!(pi.launches().len(), 1);
    assert!(has_flag(&pi.launches()[0].1, "--no-approve"));
    assert!(!has_flag(&pi.launches()[0].1, "--approve"));
    assert_eq!(
        steady
            .database()
            .read(|conn| db_projects::pi_trust(conn, &project.id))
            .unwrap(),
        None,
        "fork PR launch must not store a Project trust decision"
    );

    // 2. Trusted Project + fork PR Worktree -> STILL gets --no-approve!
    set_trust(&client, &project.id, Some(ProjectTrustDecision::Trusted));
    let t_trusted = create_pi_thread(
        &client,
        &repo,
        "pi",
        Some(WorkspaceStrategy::NewWorktree {
            base: None,
            branch: Some("pr-11".to_owned()),
        }),
    );
    steady
        .database()
        .write({
            let tid = t_trusted.clone();
            move |tx| {
                let wt = db_worktrees::of_thread(tx, &tid)?.expect("worktree for thread");
                db_worktrees::set_holds_fork_pr(tx, wt.id, true)
            }
        })
        .unwrap();
    let f_trusted = follow(&home, &t_trusted);
    result(
        &client,
        RequestBody::thread_send(t_trusted.clone(), "check fork trusted"),
    );
    wait_for_turn_reply(&f_trusted, 1, "fork reply trusted project");
    assert_eq!(pi.launches().len(), 2);
    assert!(has_flag(&pi.launches()[1].1, "--no-approve"));
    assert!(!has_flag(&pi.launches()[1].1, "--approve"));
}

#[test]
fn project_set_trust_settles_open_prompt_wakes_siblings_and_applies_from_next_launch() {
    let home = Home::new();
    let pi = FakePi::install(&home, &pi_scenario(&["ok", "ok", "ok", "ok"]));
    let repo = init_git_repo(&home.root().join("repo"));
    fs::create_dir_all(repo.join(".pi")).unwrap();
    fs::write(repo.join(".pi/settings.json"), "{}").unwrap();

    let steady = home.start(options(&home));
    let (client, _) = home.connect();
    let index = IndexWatcher::of(&home);
    let project = add_project(&client, &repo);

    // Thread 1 triggers the prompt; Thread 2 waits without opening a duplicate prompt.
    let t1 = create_pi_thread(&client, &repo, "pi", Some(WorkspaceStrategy::Checkout));
    let f1 = follow(&home, &t1);
    result(&client, RequestBody::thread_send(t1.clone(), "from t1"));
    let _req1 = wait_for_open_question(&f1);
    index.wait_needs_you_count(1);

    let t2 = create_pi_thread(&client, &repo, "pi", Some(WorkspaceStrategy::Checkout));
    let f2 = follow(&home, &t2);
    result(&client, RequestBody::thread_send(t2.clone(), "from t2"));
    wait_for("t2 waiting on project trust", || {
        steady
            .database()
            .read(|conn| stead_daemon::database::threads::waiting_project_trust(conn, &t2))
            .unwrap()
    });
    assert_eq!(index.wait_needs_you_count(1).len(), 1);
    assert!(pi.launches().is_empty());

    // Setting trust via protocol request resolves t1's prompt and wakes BOTH t1 and t2!
    set_trust(&client, &project.id, Some(ProjectTrustDecision::Trusted));
    index.wait_needs_you_count(0);
    wait_for_turn_completed(&f1, 1);
    wait_for_turn_completed(&f2, 1);
    let launches_before = pi.launches();
    assert_eq!(launches_before.len(), 2);
    assert!(has_flag(&launches_before[0].1, "--approve"));
    assert!(has_flag(&launches_before[1].1, "--approve"));

    // Changing trust to Untrusted does NOT kill t1's running process; Turn 2 reuses the same process!
    set_trust(&client, &project.id, Some(ProjectTrustDecision::Untrusted));
    result(&client, RequestBody::thread_send(t1.clone(), "second turn"));
    wait_for_turn_completed(&f1, 2);
    assert_eq!(
        pi.launches().len(),
        2,
        "changing trust must not replace an already-running pi process"
    );

    // The NEXT launch (Thread 3) gets the updated --no-approve flag.
    let t3 = create_pi_thread(&client, &repo, "pi", Some(WorkspaceStrategy::Checkout));
    let f3 = follow(&home, &t3);
    result(&client, RequestBody::thread_send(t3.clone(), "from t3"));
    wait_for_turn_completed(&f3, 1);
    let launches_after = pi.launches();
    assert_eq!(launches_after.len(), 3);
    assert!(has_flag(&launches_after[2].1, "--no-approve"));
}

#[test]
fn deleting_asking_thread_wakes_sibling_and_removing_project_cancels_prompt() {
    let home = Home::new();
    let _pi = FakePi::install(&home, &pi_scenario(&["ok", "ok"]));
    let repo = init_git_repo(&home.root().join("repo"));
    fs::create_dir_all(repo.join(".pi")).unwrap();
    fs::write(repo.join(".pi/settings.json"), "{}").unwrap();

    let steady = home.start(options(&home));
    let (client, _) = home.connect();
    let index = IndexWatcher::of(&home);
    let project = add_project(&client, &repo);

    let t1 = create_pi_thread(&client, &repo, "pi", Some(WorkspaceStrategy::Checkout));
    let f1 = follow(&home, &t1);
    result(&client, RequestBody::thread_send(t1.clone(), "from t1"));
    let _req1 = wait_for_open_question(&f1);

    let t2 = create_pi_thread(&client, &repo, "pi", Some(WorkspaceStrategy::Checkout));
    let f2 = follow(&home, &t2);
    result(&client, RequestBody::thread_send(t2.clone(), "from t2"));
    wait_for("t2 waiting on project trust", || {
        steady
            .database()
            .read(|conn| stead_daemon::database::threads::waiting_project_trust(conn, &t2))
            .unwrap()
    });

    // Deleting t1 wakes t2, which now opens the project-trust prompt.
    let ResponseBody::ThreadDeleted = result(
        &client,
        RequestBody::ThreadDelete {
            thread_id: t1,
            remove_worktree: false,
        },
    ) else {
        panic!("expected ThreadDeleted");
    };
    let _req2 = wait_for_open_question(&f2);
    index.wait_needs_you_count(1);

    // Force-removing the Project cancels t2's open prompt and unblocks t2 (now unlinked).
    let ResponseBody::ProjectRemoved = result(
        &client,
        RequestBody::ProjectRemove {
            project_id: project.id,
            force: true,
        },
    ) else {
        panic!("expected ProjectRemoved");
    };
    index.wait_needs_you_count(0);
    wait_for_turn_completed(&f2, 1);
}

#[test]
fn stopping_or_switching_profile_cancels_prompt_and_wakes_waiting_sibling() {
    let home = Home::new();
    let _pi = FakePi::install(&home, &pi_scenario(&["pi reply"]));
    let _claude = FakeClaude::install(
        &home,
        &stead_fake_harness::Scenario::claude().with_turn(says("claude reply")),
    );
    let repo = init_git_repo(&home.root().join("repo"));
    fs::create_dir_all(repo.join(".pi")).unwrap();
    fs::write(repo.join(".pi/settings.json"), "{}").unwrap();

    let steady = home.start(options(&home));
    let (client, _) = home.connect();
    let index = IndexWatcher::of(&home);
    let _project = add_project(&client, &repo);

    // Thread 1 opens the prompt.
    let t1 = create_pi_thread(&client, &repo, "pi", Some(WorkspaceStrategy::Checkout));
    let f1 = follow(&home, &t1);
    result(&client, RequestBody::thread_send(t1.clone(), "from t1"));
    let _req1 = wait_for_open_question(&f1);

    // Thread 2 joins waiting on the same Project without opening a duplicate question.
    let t2 = create_pi_thread(&client, &repo, "pi", Some(WorkspaceStrategy::Checkout));
    let f2 = follow(&home, &t2);
    result(&client, RequestBody::thread_send(t2.clone(), "from t2"));
    wait_for("t2 marked waiting_project_trust", || {
        steady
            .database()
            .read(|conn| stead_daemon::database::threads::waiting_project_trust(conn, &t2))
            .unwrap()
    });
    index.wait_needs_you_count(1);

    // Stopping Thread 1 cancels Thread 1's question and wakes Thread 2, which now opens the prompt!
    let ResponseBody::ThreadStopRequested = result(
        &client,
        RequestBody::ThreadStop {
            thread_id: t1.clone(),
        },
    ) else {
        panic!("expected ThreadStopRequested");
    };
    index.wait_thread_state(&t1, ThreadState::Idle);
    let _req2 = wait_for_open_question(&f2);
    index.wait_needs_you_count(1);
    index.wait_thread_state(&t2, ThreadState::WaitingOnUser);

    // Switching Thread 2 from pi to claude cancels the project-trust prompt and runs on claude!
    let ResponseBody::ThreadOptionsSet { .. } = result(
        &client,
        RequestBody::ThreadSetOptions {
            thread_id: t2.clone(),
            options: ThreadOptions {
                profile: Some("claude".to_owned()),
                ..ThreadOptions::default()
            },
            on_background_work: None,
        },
    ) else {
        panic!("expected ThreadOptionsSet");
    };
    index.wait_needs_you_count(0);
    wait_for_turn_reply(&f2, 1, "claude reply");
    let _ = &steady;
}

#[test]
fn withdrawing_sole_message_cancels_prompt_and_wakes_sibling() {
    let home = Home::new();
    let pi = FakePi::install(&home, &pi_scenario(&["t2 reply"]));
    let repo = init_git_repo(&home.root().join("repo"));
    fs::create_dir_all(repo.join(".pi")).unwrap();
    fs::write(repo.join(".pi/settings.json"), "{}").unwrap();

    let steady = home.start(options(&home));
    let (client, _) = home.connect();
    let index = IndexWatcher::of(&home);
    let _project = add_project(&client, &repo);

    // Thread 1 sends one message and opens the project-trust prompt.
    let t1 = create_pi_thread(&client, &repo, "pi", Some(WorkspaceStrategy::Checkout));
    let f1 = follow(&home, &t1);
    let ResponseBody::ThreadSent { item_id, .. } =
        result(&client, RequestBody::thread_send(t1.clone(), "nevermind"))
    else {
        panic!("expected ThreadSent");
    };
    let _req1 = wait_for_open_question(&f1);
    index.wait_needs_you_count(1);

    // Thread 2 queues behind Thread 1's prompt.
    let t2 = create_pi_thread(&client, &repo, "pi", Some(WorkspaceStrategy::Checkout));
    let f2 = follow(&home, &t2);
    result(&client, RequestBody::thread_send(t2.clone(), "from t2"));
    wait_for("t2 marked waiting_project_trust", || {
        steady
            .database()
            .read(|conn| stead_daemon::database::threads::waiting_project_trust(conn, &t2))
            .unwrap()
    });
    index.wait_needs_you_count(1);

    // Withdrawing Thread 1's sole unsent message cancels its prompt, returns it to Idle, and
    // wakes Thread 2 so Thread 2 now asks the owner.
    let ResponseBody::ThreadMessageWithdrawn { outcome } = result(
        &client,
        RequestBody::ThreadMessageWithdraw {
            thread_id: t1.clone(),
            item_id,
        },
    ) else {
        panic!("expected ThreadMessageWithdrawn");
    };
    assert_eq!(
        outcome,
        stead_protocol::request::WithdrawalOutcome::Withdrawn
    );
    index.wait_thread_state(&t1, ThreadState::Idle);
    assert_eq!(
        steady
            .database()
            .read(|conn| stead_daemon::database::threads::waiting_project_trust(conn, &t1))
            .unwrap(),
        None
    );

    let req2 = wait_for_open_question(&f2);
    index.wait_needs_you_count(1);
    index.wait_thread_state(&t2, ThreadState::WaitingOnUser);
    assert!(pi.launches().is_empty());

    // Answering Thread 2's prompt launches only Thread 2 with `--approve`.
    answer_trust(&client, &t2, &req2, CHOICE_TRUSTED);
    index.wait_needs_you_count(0);
    wait_for_turn_reply(&f2, 1, "t2 reply");
    let launches = pi.launches();
    assert_eq!(launches.len(), 1);
    assert!(has_flag(&launches[0].1, "--approve"));
}

#[test]
fn upgrading_from_schema_37_adds_project_trust_columns() {
    let home = Home::new();
    let repo = init_git_repo(&home.root().join("repo"));
    let wt_dir = home.root().join("wt");
    fs::create_dir_all(&wt_dir).unwrap();
    let paths = home.paths();
    paths.prepare().unwrap();
    let project_id = ProjectId::new("01KCRT0000PRE38PROJECT0001");
    let thread_id = ThreadId::new("01KCRT0000PRE38THREAD00001");

    {
        let old = Database::open(
            &paths.database(),
            &paths.progress_note(),
            &MIGRATIONS[..37],
            home.now(),
            |_| (),
        )
        .unwrap();
        old.write({
            let project_id = project_id.clone();
            let thread_id = thread_id.clone();
            move |tx| {
                tx.execute(
                    "INSERT INTO projects (id, path, found_by_root) VALUES (?1, ?2, 0)",
                    [project_id.as_str(), repo.to_str().unwrap()],
                )?;
                tx.execute(
                    "INSERT INTO worktrees (repo, path, branch, is_named, stage)
                     VALUES (?1, ?2, 'main', 0, '\"ready\"')",
                    [repo.to_str().unwrap(), wt_dir.to_str().unwrap()],
                )?;
                tx.execute(
                    "INSERT INTO threads (id, project_id, cwd, state, profile)
                     VALUES (?1, ?2, ?3, '\"idle\"', 'pi')",
                    [
                        thread_id.as_str(),
                        project_id.as_str(),
                        wt_dir.to_str().unwrap(),
                    ],
                )?;
                Ok(())
            }
        })
        .unwrap();
    }

    let steady = home.start(options(&home));
    steady
        .database()
        .read(|conn| {
            assert_eq!(db_projects::pi_trust(conn, &project_id)?, None);
            let worktrees = db_worktrees::all(conn)?;
            assert_eq!(worktrees.len(), 1);
            assert!(!worktrees[0].holds_fork_pr);
            assert_eq!(db_threads::waiting_project_trust(conn, &thread_id)?, None);
            Ok(())
        })
        .unwrap();
}
