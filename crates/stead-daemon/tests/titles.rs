//! Seam 1 tests for one-shot text generation and automatic Thread titles (#202):
//! Turn 1 generation (defaulting to the first available Claude profile on `haiku`, then the
//! Thread's own profile and current model, with `text_generation` and per-Project overrides),
//! generic ACP fallback (agent title or truncated first message, no hidden session), failure
//! fallback (error, malformed JSON, timeout with holder cleanup), single refinement after three
//! requests (`KEEP` vs refine-once vs `titles.refine = "off"`), user-title protection and
//! in-flight rename race, Stead message exclusion, Delegated thread parent-given titles, Harness
//! `rename_session` push, Worktree branch rename trigger, `thread_regenerate_title`, restart
//! durability of `title_pending`, and migration #28 backfill.

mod common;

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use common::claude::{FakeClaude, Follower, read_complete_stdin_log, says};
use common::pi::{FakePi, pi_scenario};
use common::{Home, outcome, wait_for, write_script};
use rusqlite::Connection;
use serde_json::Value;
use stead_client::Client;
use stead_daemon::database::threads::{self as db_threads, TitleSource};
use stead_daemon::database::{Database, MIGRATIONS, WriteTx, worktrees as db_worktrees};
use stead_daemon::profile::Profiles;
use stead_daemon::serve::Options;
use stead_daemon::session::{Requests, SteadyRequests};
use stead_daemon::threads::stead_messages::{self, SteadMessage};
use stead_fake_harness::{OneShotSpec, Scenario, StdinLogEntry};
use stead_protocol::Timestamp;
use stead_protocol::request::{ErrorCode, Outcome, RequestBody, RequestError, ResponseBody};
use stead_protocol::server::Principal;
use stead_protocol::stream::SubscriptionId;
use stead_protocol::thread::{
    AccessLevel, THREAD_RECORD_KIND, Thread, ThreadOptions, ThreadParent, ThreadState,
    WorkspaceStrategy,
};
use stead_protocol::thread_log::{SteadReason, SteadReasonKind, ThreadId};

type InternalCall = Box<dyn FnOnce(&mut WriteTx<'_>, &Profiles, Timestamp) + Send>;

/// Delegates to [`SteadyRequests`] and lets tests run an internal write transaction with real
/// `Profiles` via `RequestBody::TestIncrement`.
#[derive(Clone, Default)]
struct Internal {
    next: Arc<Mutex<Option<InternalCall>>>,
}

impl Requests for Internal {
    fn check(
        &self,
        body: &RequestBody,
        profiles: &Profiles,
        project_path: Option<&str>,
    ) -> Option<RequestError> {
        SteadyRequests.check(body, profiles, project_path)
    }

    fn apply(
        &self,
        tx: &mut WriteTx<'_>,
        principal: Principal,
        body: RequestBody,
        profiles: &Profiles,
        repo: Option<&str>,
        now: Timestamp,
    ) -> rusqlite::Result<Outcome> {
        if body == RequestBody::TestIncrement {
            let call = self.next.lock().unwrap().take().unwrap();
            call(tx, profiles, now);
            return Ok(Outcome::Result(ResponseBody::TestIncremented { count: 0 }));
        }
        SteadyRequests.apply(tx, principal, body, profiles, repo, now)
    }

    fn answer(
        &self,
        connection: &Connection,
        principal: Principal,
        body: RequestBody,
    ) -> rusqlite::Result<Outcome> {
        SteadyRequests.answer(connection, principal, body)
    }
}

impl Internal {
    fn options(&self, home: &Home) -> Options {
        Options {
            requests: Arc::new(self.clone()),
            ..home.options()
        }
    }

    fn call(
        &self,
        client: &Client,
        call: impl FnOnce(&mut WriteTx<'_>, &Profiles, Timestamp) + Send + 'static,
    ) {
        *self.next.lock().unwrap() = Some(Box::new(call));
        let req = client.request(RequestBody::TestIncrement);
        assert_eq!(
            outcome(client, req),
            Outcome::Result(ResponseBody::TestIncremented { count: 0 })
        );
    }
}

fn base_options(home: &Home) -> Options {
    Options {
        requests: Arc::new(SteadyRequests),
        ..home.options()
    }
}

fn init_git_repo(path: &Path) -> PathBuf {
    fs::create_dir_all(path).unwrap();
    run_git(path, &["init", "-b", "main"]);
    run_git(path, &["config", "user.name", "Test"]);
    run_git(path, &["config", "user.email", "test@example.com"]);
    fs::write(path.join("README.md"), "# test\n").unwrap();
    run_git(path, &["add", "."]);
    run_git(path, &["commit", "-m", "init"]);
    fs::canonicalize(path).unwrap()
}

fn run_git(dir: &Path, args: &[&str]) {
    let status = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(args)
        .status()
        .unwrap();
    assert!(status.success(), "git {args:?} failed with {status}");
}

fn add_project(client: &Client, repo: &Path) {
    let req = client.request(RequestBody::ProjectAdd {
        path: repo.to_string_lossy().into_owned(),
        title: None,
    });
    assert!(matches!(
        outcome(client, req),
        Outcome::Result(ResponseBody::ProjectAdded { .. })
    ));
}

fn thread_record(client: &Client, index: SubscriptionId, thread_id: &ThreadId) -> Option<Value> {
    client
        .environment_index(index)
        .and_then(|(_, records)| records.get(THREAD_RECORD_KIND, thread_id.as_str()).cloned())
}

fn wait_for_title(
    client: &Client,
    index: SubscriptionId,
    thread_id: &ThreadId,
    expected: &str,
) -> Value {
    wait_for(&format!("title {expected:?}"), || {
        thread_record(client, index, thread_id).filter(|rec| rec["title"] == expected)
    })
}

fn one_shot_entries(stdin_log: &Path) -> Vec<StdinLogEntry> {
    read_complete_stdin_log(stdin_log)
        .unwrap()
        .into_iter()
        .filter(|entry| entry.control_subtype.as_deref() == Some("one_shot"))
        .collect()
}

fn rename_entries(stdin_log: &Path) -> Vec<String> {
    read_complete_stdin_log(stdin_log)
        .unwrap()
        .into_iter()
        .filter(|entry| entry.control_subtype.as_deref() == Some("rename_session"))
        .filter_map(|entry| {
            entry
                .raw
                .pointer("/request/title")
                .and_then(Value::as_str)
                .map(str::to_owned)
        })
        .collect()
}

fn create_thread(
    client: &Client,
    cwd: &Path,
    title: Option<&str>,
    options: Option<ThreadOptions>,
    workspace: Option<WorkspaceStrategy>,
) -> Thread {
    let req = client.request(RequestBody::ThreadCreate {
        cwd: cwd.to_string_lossy().into_owned(),
        title: title.map(str::to_owned),
        options: options.map(Box::new),
        workspace: workspace.map(Box::new),
    });
    match outcome(client, req) {
        Outcome::Result(ResponseBody::ThreadCreated { thread }) => *thread,
        other => panic!("unexpected thread_create outcome: {other:?}"),
    }
}

fn install_acp_agent(path: &Path, log_path: &Path, emit_title: Option<&str>) {
    let title_line = match emit_title {
        Some(title) => format!(
            r#"printf '{{"jsonrpc":"2.0","method":"session/update","params":{{"sessionId":"s-acp","update":{{"sessionUpdate":"session_info_update","title":"%s"}}}}}}\n' "{title}""#
        ),
        None => String::new(),
    };
    write_script(
        path,
        &format!(
            r#"echo "$*" >> "{log}.launches"
while IFS= read -r line; do
  printf '%s\n' "$line" >> "{log}"
  id=$(printf '%s' "$line" | sed -n 's/.*"id":\([0-9][0-9]*\).*/\1/p')
  case "$line" in
    *'"method":"initialize"'*)
      case "$line" in
        *'"protocolVersion":2'*)
          printf '{{"jsonrpc":"2.0","id":%s,"error":{{"code":-32602,"message":"v1 only"}}}}\n' "$id"
          ;;
        *)
          printf '{{"jsonrpc":"2.0","id":%s,"result":{{"protocolVersion":1,"agentCapabilities":{{}},"agentInfo":{{"name":"fake-acp","version":"1.0"}},"authMethods":[]}}}}\n' "$id"
          ;;
      esac
      ;;
    *'"method":"session/new"'*)
      printf '{{"jsonrpc":"2.0","id":%s,"result":{{"sessionId":"s-acp"}}}}\n' "$id"
      ;;
    *'"method":"session/prompt"'*)
      {title_line}
      printf '{{"jsonrpc":"2.0","method":"session/update","params":{{"sessionId":"s-acp","update":{{"sessionUpdate":"agent_message_chunk","content":{{"type":"text","text":"ACP ok"}}}}}}}}\n'
      printf '{{"jsonrpc":"2.0","id":%s,"result":{{"stopReason":"end_turn"}}}}\n' "$id"
      ;;
    *'"method":"session/set_title"'*)
      printf '{{"jsonrpc":"2.0","id":%s,"result":{{}}}}\n' "$id"
      ;;
  esac
done"#,
            log = log_path.display(),
            title_line = title_line,
        ),
    );
}

#[test]
fn turn_one_generates_title_on_claude_haiku_pushes_rename_and_renames_worktree() {
    let home = Home::new();
    let repo = init_git_repo(&home.root().join("repo"));
    let scenario = Scenario::claude()
        .with_turn(says("Fixed the redirect."))
        .with_one_shot(OneShotSpec::ok("\"Fix login redirect\"").expecting_model("haiku"));
    let claude = FakeClaude::install(&home, &scenario);
    let steady = home.start(base_options(&home));
    let (client, _) = home.connect();
    let index = client.subscribe_environment_index();
    add_project(&client, &repo);

    let thread = create_thread(
        &client,
        &repo,
        None,
        None,
        Some(WorkspaceStrategy::NewWorktree {
            base: Some("main".to_owned()),
            branch: None,
        }),
    );
    let worktree = steady
        .database()
        .read(|c| db_worktrees::of_thread(c, &thread.id))
        .unwrap()
        .expect("thread created in worktree");
    assert!(!worktree.is_named);

    let follower = Follower::follow(client, thread.id.clone());
    follower.send("Please fix the login redirect loop");
    follower.wait_for_turns(1);

    wait_for_title(&follower.client, index, &thread.id, "Fix login redirect");
    let state = steady
        .database()
        .read(|c| db_threads::title_state(c, &thread.id))
        .unwrap()
        .unwrap();
    assert_eq!(state.source, Some(TitleSource::Generated));
    assert!(!state.user_set);
    assert!(!state.refined);
    assert_eq!(state.checked_count, 1);
    assert_eq!(state.pending, None);

    let stdin_log = home.root().join("fake/stdin.jsonl");
    let one_shots = one_shot_entries(&stdin_log);
    assert_eq!(one_shots.len(), 1);
    assert_eq!(one_shots[0].raw["model"], "haiku");
    assert!(
        one_shots[0]
            .prompt_text
            .as_deref()
            .unwrap()
            .contains("Please fix the login redirect loop")
    );

    // One-shot launch passed no model option flags and opened no session.
    let launches_text = fs::read_to_string(home.root().join("fake/launches")).unwrap();
    assert!(launches_text.contains("--output-format json"));
    assert!(launches_text.contains("--no-session-persistence"));
    assert!(launches_text.contains("--model haiku"));
    assert!(!launches_text.contains("--model-option"));
    let _ = claude;

    wait_for("rename_session pushed to Harness", || {
        rename_entries(&stdin_log)
            .into_iter()
            .find(|title| title == "Fix login redirect")
    });
    wait_for("worktree branch renamed from generated title", || {
        steady
            .database()
            .read(|c| db_worktrees::get(c, worktree.id))
            .unwrap()
            .filter(|wt| wt.is_named && wt.branch.contains("fix-login-redirect"))
    });
}

#[test]
fn text_generation_setting_and_project_override_select_profile_and_model() {
    let home = Home::new();
    let repo = init_git_repo(&home.root().join("repo"));
    let other_dir = home.root().join("other");
    fs::create_dir_all(&other_dir).unwrap();

    let thread_claude = FakeClaude::install(&home, &Scenario::claude().with_turn(says("ok")));
    let _ = thread_claude;

    let env_bin = home.root().join("env-gen/claude");
    let env_log = home.root().join("env-gen/fake/stdin.jsonl");
    FakeClaude::install_at(
        &env_bin,
        &Scenario::claude()
            .with_one_shot(OneShotSpec::ok("Env title").expecting_model("custom-env-model")),
    );
    let proj_bin = home.root().join("proj-gen/claude");
    let proj_log = home.root().join("proj-gen/fake/stdin.jsonl");
    FakeClaude::install_at(
        &proj_bin,
        &Scenario::claude()
            .with_one_shot(OneShotSpec::ok("Project title").expecting_model("custom-proj-model")),
    );

    home.configure(&format!(
        r#"
text_generation = {{ profile = "env-gen", model = "custom-env-model" }}

[profiles.env-gen]
harness = "claude"
binary_path = "{env_bin}"

[profiles.proj-gen]
harness = "claude"
binary_path = "{proj_bin}"

[projects."{repo}".text_generation]
profile = "proj-gen"
model = "custom-proj-model"
"#,
        env_bin = env_bin.display(),
        proj_bin = proj_bin.display(),
        repo = repo.display(),
    ));

    let _steady = home.start(base_options(&home));
    let (client, _) = home.connect();
    let index = client.subscribe_environment_index();
    add_project(&client, &repo);

    let env_thread = create_thread(&client, &other_dir, None, None, None);
    let env_follower = Follower::follow(client, env_thread.id.clone());
    env_follower.send("Outside project prompt");
    env_follower.wait_for_turns(1);
    wait_for_title(&env_follower.client, index, &env_thread.id, "Env title");
    assert_eq!(one_shot_entries(&env_log).len(), 1);
    assert_eq!(
        one_shot_entries(&env_log)[0].raw["model"],
        "custom-env-model"
    );

    let proj_thread = create_thread(&env_follower.client, &repo, None, None, None);
    let (client2, _) = home.connect();
    let proj_follower = Follower::follow(client2, proj_thread.id.clone());
    proj_follower.send("Inside project prompt");
    proj_follower.wait_for_turns(1);
    wait_for_title(
        &env_follower.client,
        index,
        &proj_thread.id,
        "Project title",
    );
    assert_eq!(one_shot_entries(&proj_log).len(), 1);
    assert_eq!(
        one_shot_entries(&proj_log)[0].raw["model"],
        "custom-proj-model"
    );
}

#[test]
fn defaults_to_first_claude_profile_else_thread_profile_and_model() {
    // Subcase A: default `claude` disabled -> picks first available Claude profile on `haiku`.
    let home_a = Home::new();
    let first_bin = home_a.root().join("alpha/claude");
    let first_log = home_a.root().join("alpha/fake/stdin.jsonl");
    FakeClaude::install_at(
        &first_bin,
        &Scenario::claude()
            .with_turn(says("ok"))
            .with_one_shot(OneShotSpec::ok("Alpha title").expecting_model("haiku")),
    );
    home_a.configure(&format!(
        r#"
[profiles.claude]
enabled = false

[profiles.alpha-claude]
harness = "claude"
binary_path = "{first_bin}"
"#,
        first_bin = first_bin.display(),
    ));
    let _steady_a = home_a.start(base_options(&home_a));
    let (client_a, _) = home_a.connect();
    let index_a = client_a.subscribe_environment_index();
    let thread_a = create_thread(
        &client_a,
        home_a.root(),
        None,
        Some(ThreadOptions {
            profile: Some("alpha-claude".to_owned()),
            ..ThreadOptions::default()
        }),
        None,
    );
    let follower_a = Follower::follow(client_a, thread_a.id.clone());
    follower_a.send("Use alpha claude");
    follower_a.wait_for_turns(1);
    wait_for_title(&follower_a.client, index_a, &thread_a.id, "Alpha title");
    assert_eq!(one_shot_entries(&first_log)[0].raw["model"], "haiku");

    // Subcase B: no Claude profile available at all -> uses the Thread's own `pi` profile & model.
    let home_b = Home::new();
    let pi_scenario = pi_scenario(&["pi reply"])
        .with_one_shot(OneShotSpec::ok("Pi fallback title").expecting_model("small-pi"));
    let _pi = FakePi::install(&home_b, &pi_scenario);
    let _steady_b = home_b.start(base_options(&home_b));
    let (client_b, _) = home_b.connect();
    let index_b = client_b.subscribe_environment_index();
    let thread_b = create_thread(
        &client_b,
        home_b.root(),
        None,
        Some(ThreadOptions {
            profile: Some("pi".to_owned()),
            model: Some("small-pi".to_owned()),
            ..ThreadOptions::default()
        }),
        None,
    );
    let follower_b = Follower::follow(client_b, thread_b.id.clone());
    follower_b.send("Summarize pi session");
    follower_b.wait_for_turns(1);
    wait_for_title(
        &follower_b.client,
        index_b,
        &thread_b.id,
        "Pi fallback title",
    );
    let pi_log = home_b.root().join("fake-pi/stdin.jsonl");
    assert_eq!(one_shot_entries(&pi_log).len(), 1);
    assert_eq!(one_shot_entries(&pi_log)[0].raw["model"], "small-pi");
}

#[test]
fn generic_acp_without_one_shot_keeps_agent_title_or_falls_back_to_truncated_message() {
    // Subcase A: ACP agent sends its own title -> keep it, no hidden session, no set_title echo.
    let home_a = Home::new();
    let acp_a = home_a.root().join("acp-agent");
    let log_a = home_a.root().join("acp-a.jsonl");
    install_acp_agent(&acp_a, &log_a, Some("Agent chosen title"));
    home_a.configure(&format!(
        r#"
[profiles.generic]
harness = "acp"
binary_path = "{acp_a}"
"#,
        acp_a = acp_a.display(),
    ));
    let steady_a = home_a.start(base_options(&home_a));
    let (client_a, _) = home_a.connect();
    let index_a = client_a.subscribe_environment_index();
    let thread_a = create_thread(
        &client_a,
        home_a.root(),
        None,
        Some(ThreadOptions {
            profile: Some("generic".to_owned()),
            ..ThreadOptions::default()
        }),
        None,
    );
    let follower_a = Follower::follow(client_a, thread_a.id.clone());
    follower_a.send("First ACP request");
    follower_a.wait_for_turns(1);
    wait_for_title(
        &follower_a.client,
        index_a,
        &thread_a.id,
        "Agent chosen title",
    );
    wait_for("initial title job settled", || {
        steady_a
            .database()
            .read(|c| db_threads::title_state(c, &thread_a.id))
            .unwrap()
            .filter(|state| state.pending.is_none() && state.checked_count == 1)
    });
    let state_a = steady_a
        .database()
        .read(|c| db_threads::title_state(c, &thread_a.id))
        .unwrap()
        .unwrap();
    assert_eq!(state_a.source, Some(TitleSource::Harness));
    // Turn 2 must not re-queue Initial generation or overwrite the Harness's title.
    follower_a.send("Second ACP request");
    follower_a.wait_for_turns(2);
    std::thread::sleep(Duration::from_millis(120));
    let state_a2 = steady_a
        .database()
        .read(|c| db_threads::title_state(c, &thread_a.id))
        .unwrap()
        .unwrap();
    assert_eq!(state_a2.title.as_deref(), Some("Agent chosen title"));
    assert_eq!(state_a2.source, Some(TitleSource::Harness));
    assert_eq!(state_a2.checked_count, 1);
    assert_eq!(state_a2.pending, None);
    let launches_a = fs::read_to_string(home_a.root().join("acp-a.jsonl.launches")).unwrap();
    assert_eq!(
        launches_a.lines().count(),
        1,
        "no hidden ACP session opened"
    );
    let wire_a = fs::read_to_string(&log_a).unwrap();
    assert!(!wire_a.contains("session/set_title"));

    // Subcase B: ACP agent sends no title -> truncated first user message fallback, no hidden session.
    let home_b = Home::new();
    let acp_b = home_b.root().join("acp-agent");
    let log_b = home_b.root().join("acp-b.jsonl");
    install_acp_agent(&acp_b, &log_b, None);
    home_b.configure(&format!(
        r#"
[profiles.generic]
harness = "acp"
binary_path = "{acp_b}"
"#,
        acp_b = acp_b.display(),
    ));
    let steady_b = home_b.start(base_options(&home_b));
    let (client_b, _) = home_b.connect();
    let index_b = client_b.subscribe_environment_index();
    let thread_b = create_thread(
        &client_b,
        home_b.root(),
        None,
        Some(ThreadOptions {
            profile: Some("generic".to_owned()),
            ..ThreadOptions::default()
        }),
        None,
    );
    let follower_b = Follower::follow(client_b, thread_b.id.clone());
    follower_b.send("Untitled ACP prompt");
    follower_b.wait_for_turns(1);
    wait_for_title(
        &follower_b.client,
        index_b,
        &thread_b.id,
        "Untitled ACP prompt",
    );
    let state_b = steady_b
        .database()
        .read(|c| db_threads::title_state(c, &thread_b.id))
        .unwrap()
        .unwrap();
    assert_eq!(state_b.source, Some(TitleSource::Fallback));
    let launches_b = fs::read_to_string(home_b.root().join("acp-b.jsonl.launches")).unwrap();
    assert_eq!(
        launches_b.lines().count(),
        1,
        "no hidden ACP session opened"
    );
}

#[test]
fn failure_fallback_uses_truncated_first_user_message_on_error_malformed_and_timeout() {
    let cases = [
        (
            "error",
            OneShotSpec::err("rate limit exceeded"),
            Duration::from_secs(10),
        ),
        (
            "malformed",
            OneShotSpec::malformed(),
            Duration::from_secs(10),
        ),
        (
            "timeout",
            OneShotSpec::ok("Too late").after_ms(5_000),
            Duration::from_millis(150),
        ),
    ];
    for (label, one_shot, timeout) in cases {
        let home = Home::new();
        let scenario = Scenario::claude()
            .with_turn(says("ok"))
            .with_one_shot(one_shot);
        let _claude = FakeClaude::install(&home, &scenario);
        let options = Options {
            text_generation_timeout: timeout,
            ..base_options(&home)
        };
        let steady = home.start(options);
        let (client, _) = home.connect();
        let index = client.subscribe_environment_index();
        let thread = create_thread(&client, home.root(), None, None, None);
        let follower = Follower::follow(client, thread.id.clone());
        follower.send("Debug failing integration test suite");
        follower.wait_for_turns(1);

        wait_for_title(
            &follower.client,
            index,
            &thread.id,
            "Debug failing integration test suite",
        );
        let state = steady
            .database()
            .read(|c| db_threads::title_state(c, &thread.id))
            .unwrap()
            .unwrap();
        assert_eq!(state.source, Some(TitleSource::Fallback), "{label}");
        // Only the Thread's own Harness holder remains once the timed-out/failed one-shot exits.
        wait_for("one-shot holder cleaned up", || {
            (home.holder_sockets().len() == 1).then_some(())
        });
    }

    // A transient one-shot failure preserves an existing Harness-supplied title.
    let home = Home::new();
    let mut scenario = Scenario::claude()
        .with_turn(says("ok"))
        .with_one_shot(OneShotSpec::err("temporary failure"));
    scenario.turns[0] =
        scenario.turns[0]
            .clone()
            .with_action(stead_fake_harness::Action::RawJson {
                value: serde_json::json!({
                    "type": "system",
                    "subtype": "session_title_changed",
                    "title": "Harness kept title",
                }),
            });
    let _claude = FakeClaude::install(&home, &scenario);
    let steady = home.start(base_options(&home));
    let (client, _) = home.connect();
    let index = client.subscribe_environment_index();
    let thread = create_thread(&client, home.root(), None, None, None);
    let follower = Follower::follow(client, thread.id.clone());
    follower.send("Should not overwrite harness title");
    follower.wait_for_turns(1);
    wait_for_title(&follower.client, index, &thread.id, "Harness kept title");
    wait_for("failed initial job settled", || {
        steady
            .database()
            .read(|c| db_threads::title_state(c, &thread.id))
            .unwrap()
            .filter(|state| state.pending.is_none() && state.checked_count == 1)
    });
    let state = steady
        .database()
        .read(|c| db_threads::title_state(c, &thread.id))
        .unwrap()
        .unwrap();
    assert_eq!(state.title.as_deref(), Some("Harness kept title"));
    assert_eq!(state.source, Some(TitleSource::Harness));
}

#[test]
fn single_refinement_checks_at_three_requests_respects_keep_and_refines_at_most_once() {
    let home = Home::new();
    let scenario = Scenario::claude()
        .with_turn(says("one"))
        .with_turn(says("two"))
        .with_turn(says("three"))
        .with_turn(says("four"))
        .with_turn(says("five"))
        .with_one_shot(OneShotSpec::ok("Initial title"))
        .with_one_shot(OneShotSpec::ok("KEEP").expecting_prompt("Current title: Initial title"))
        .with_one_shot(
            OneShotSpec::ok("Refined title").expecting_prompt("Current title: Initial title"),
        );
    let _claude = FakeClaude::install(&home, &scenario);
    let steady = home.start(base_options(&home));
    let (client, _) = home.connect();
    let index = client.subscribe_environment_index();
    let thread = create_thread(&client, home.root(), None, None, None);
    let follower = Follower::follow(client, thread.id.clone());
    let stdin_log = home.root().join("fake/stdin.jsonl");

    follower.send("Help with something");
    follower.wait_for_turns(1);
    wait_for_title(&follower.client, index, &thread.id, "Initial title");

    // Turn 2: below threshold, no refinement call.
    follower.send("Add a helper");
    follower.wait_for_turns(2);
    std::thread::sleep(Duration::from_millis(100));
    assert_eq!(one_shot_entries(&stdin_log).len(), 1);

    // Turn 3: refinement runs and returns KEEP -> title unchanged, refined stays false.
    follower.send("Keep going on helper");
    follower.wait_for_turns(3);
    wait_for("KEEP check finished", || {
        steady
            .database()
            .read(|c| db_threads::title_state(c, &thread.id))
            .unwrap()
            .filter(|state| state.pending.is_none() && state.checked_count == 3)
    });
    let after_keep = steady
        .database()
        .read(|c| db_threads::title_state(c, &thread.id))
        .unwrap()
        .unwrap();
    assert_eq!(after_keep.title.as_deref(), Some("Initial title"));
    assert!(!after_keep.refined);
    assert_eq!(one_shot_entries(&stdin_log).len(), 2);

    // Turn 4: clear change of direction -> refines once and pushes rename_session.
    follower.send("Actually rewrite the billing exporter in Rust");
    follower.wait_for_turns(4);
    wait_for_title(&follower.client, index, &thread.id, "Refined title");
    let after_refine = steady
        .database()
        .read(|c| db_threads::title_state(c, &thread.id))
        .unwrap()
        .unwrap();
    assert!(after_refine.refined);
    assert_eq!(after_refine.checked_count, 4);
    wait_for("refined title pushed", || {
        rename_entries(&stdin_log)
            .into_iter()
            .find(|title| title == "Refined title")
    });

    // Turn 5: already refined once -> no further one-shot call.
    follower.send("One more unrelated request about Kubernetes");
    follower.wait_for_turns(5);
    std::thread::sleep(Duration::from_millis(150));
    assert_eq!(one_shot_entries(&stdin_log).len(), 3);
    assert_eq!(
        thread_record(&follower.client, index, &thread.id).unwrap()["title"],
        "Refined title"
    );

    // With `titles.refine = "off"`, Turn 3 never triggers refinement.
    let home_off = Home::new();
    home_off.configure("[titles]\nauto = true\nrefine = \"off\"\n");
    let _claude_off = FakeClaude::install(
        &home_off,
        &Scenario::claude()
            .with_turn(says("1"))
            .with_turn(says("2"))
            .with_turn(says("3"))
            .with_one_shot(OneShotSpec::ok("Fixed title")),
    );
    let _steady_off = home_off.start(base_options(&home_off));
    let (client_off, _) = home_off.connect();
    let index_off = client_off.subscribe_environment_index();
    let thread_off = create_thread(&client_off, home_off.root(), None, None, None);
    let follower_off = Follower::follow(client_off, thread_off.id.clone());
    for (idx, msg) in ["One", "Two", "Three"].into_iter().enumerate() {
        follower_off.send(msg);
        follower_off.wait_for_turns(idx + 1);
    }
    wait_for_title(
        &follower_off.client,
        index_off,
        &thread_off.id,
        "Fixed title",
    );
    std::thread::sleep(Duration::from_millis(150));
    let log_off = home_off.root().join("fake/stdin.jsonl");
    assert_eq!(one_shot_entries(&log_off).len(), 1);
}

#[test]
fn user_set_titles_are_never_overwritten_and_win_in_flight_regenerate_race() {
    let home = Home::new();
    let scenario = Scenario::claude()
        .with_turn(says("1"))
        .with_turn(says("2"))
        .with_turn(says("3"))
        .with_one_shot(OneShotSpec::ok("Should not overwrite").after_ms(400));
    let _claude = FakeClaude::install(&home, &scenario);
    let _steady = home.start(base_options(&home));
    let (client, _) = home.connect();
    let index = client.subscribe_environment_index();
    let thread = create_thread(&client, home.root(), Some("Owner title"), None, None);
    let follower = Follower::follow(client, thread.id.clone());
    let stdin_log = home.root().join("fake/stdin.jsonl");

    for (idx, msg) in ["First", "Second", "Third"].into_iter().enumerate() {
        follower.send(msg);
        follower.wait_for_turns(idx + 1);
    }
    std::thread::sleep(Duration::from_millis(150));
    assert_eq!(one_shot_entries(&stdin_log).len(), 0);
    assert_eq!(
        thread_record(&follower.client, index, &thread.id).unwrap()["title"],
        "Owner title"
    );

    // Explicit regenerate starts a delayed one-shot; renaming during it must win.
    let regen = follower.client.request(RequestBody::ThreadRegenerateTitle {
        thread_id: thread.id.clone(),
    });
    assert_eq!(
        outcome(&follower.client, regen),
        Outcome::Result(ResponseBody::ThreadTitleRegenerateRequested)
    );
    wait_for("regenerate one-shot started", || {
        (!one_shot_entries(&stdin_log).is_empty()).then_some(())
    });
    let rename = follower.client.request(RequestBody::ThreadRename {
        thread_id: thread.id.clone(),
        title: Some("Manual override".to_owned()),
    });
    assert_eq!(
        outcome(&follower.client, rename),
        Outcome::Result(ResponseBody::ThreadRenamed)
    );
    std::thread::sleep(Duration::from_millis(550));
    assert_eq!(
        thread_record(&follower.client, index, &thread.id).unwrap()["title"],
        "Manual override"
    );
}

#[test]
fn stead_messages_are_excluded_from_titles_and_request_counts() {
    let home = Home::new();
    let scenario = Scenario::claude()
        .with_turn(says("stead wake reply"))
        .with_turn(says("real 1"))
        .with_turn(says("real 2"))
        .with_turn(says("stead wake 2"))
        .with_turn(says("real 3"))
        .with_one_shot(OneShotSpec::ok("Real request title"))
        .with_one_shot(OneShotSpec::ok("Three real requests"));
    let _claude = FakeClaude::install(&home, &scenario);
    let internal = Internal::default();
    let steady = home.start(internal.options(&home));
    let (client, _) = home.connect();
    let index = client.subscribe_environment_index();
    let thread = create_thread(&client, home.root(), None, None, None);
    let follower = Follower::follow(client, thread.id.clone());
    let stdin_log = home.root().join("fake/stdin.jsonl");

    // Turn 1 is Stead-only: must not trigger titling.
    let tid = thread.id.clone();
    internal.call(&follower.client, move |tx, profiles, now| {
        stead_messages::queue(
            tx,
            &tid,
            SteadMessage {
                text: "SECRET_STEAD_WAKE".to_owned(),
                reasons: vec![SteadReason {
                    kind: SteadReasonKind::InterruptedTurn,
                    threads: Vec::new(),
                }],
            },
            profiles,
            now,
        )
        .unwrap();
    });
    follower.wait_for_turns(1);
    std::thread::sleep(Duration::from_millis(150));
    assert!(
        thread_record(&follower.client, index, &thread.id)
            .unwrap()
            .get("title")
            .is_none()
    );
    assert_eq!(one_shot_entries(&stdin_log).len(), 0);

    // First real user message generates title without SECRET_STEAD_WAKE.
    follower.send("Real one");
    follower.wait_for_turns(2);
    wait_for_title(&follower.client, index, &thread.id, "Real request title");
    let first_prompt = one_shot_entries(&stdin_log)[0].prompt_text.clone().unwrap();
    assert!(first_prompt.contains("Real one"));
    assert!(!first_prompt.contains("SECRET_STEAD_WAKE"));

    // Second real message + second Stead message (4 turns total, only 2 real requests): no refine.
    follower.send("Real two");
    follower.wait_for_turns(3);
    let tid = thread.id.clone();
    internal.call(&follower.client, move |tx, profiles, now| {
        stead_messages::queue(
            tx,
            &tid,
            SteadMessage {
                text: "SECRET_STEAD_WAKE_2".to_owned(),
                reasons: vec![SteadReason {
                    kind: SteadReasonKind::InterruptedTurn,
                    threads: Vec::new(),
                }],
            },
            profiles,
            now,
        )
        .unwrap();
    });
    follower.wait_for_turns(4);
    std::thread::sleep(Duration::from_millis(150));
    assert_eq!(one_shot_entries(&stdin_log).len(), 1);

    // Third real user message triggers refinement, still excluding Stead messages.
    follower.send("Real three");
    follower.wait_for_turns(5);
    wait_for_title(&follower.client, index, &thread.id, "Three real requests");
    let refine_prompt = one_shot_entries(&stdin_log)[1].prompt_text.clone().unwrap();
    assert!(refine_prompt.contains("Real one"));
    assert!(refine_prompt.contains("Real two"));
    assert!(refine_prompt.contains("Real three"));
    assert!(!refine_prompt.contains("SECRET_STEAD_WAKE"));

    let _ = steady;
}

#[test]
fn delegated_thread_parent_title_counts_as_generated_and_refines_once() {
    let home = Home::new();
    let scenario = Scenario::claude()
        .with_turn(says("1"))
        .with_turn(says("2"))
        .with_turn(says("3"))
        .with_turn(says("4"))
        .with_one_shot(
            OneShotSpec::ok("Delegated refined").expecting_prompt("Current title: Parent title"),
        );
    let _claude = FakeClaude::install(&home, &scenario);
    let internal = Internal::default();
    let steady = home.start(internal.options(&home));
    let (client, _) = home.connect();
    let index = client.subscribe_environment_index();
    let parent = create_thread(&client, home.root(), Some("Parent thread"), None, None);

    let delegated_id = ThreadId::new("01KCRT0000DELEGATED0000001");
    let did = delegated_id.clone();
    let pid = parent.id.clone();
    let cwd = home.root().to_string_lossy().into_owned();
    internal.call(&client, move |tx, profiles, now| {
        db_threads::create(
            tx,
            &Thread {
                id: did.clone(),
                project_id: None,
                cwd,
                title: Some("Parent title".to_owned()),
                state: ThreadState::Idle,
                profile: "claude".to_owned(),
                model: None,
                effort: None,
                model_options: BTreeMap::new(),
                access_level: AccessLevel::FullAccess,
                plan_mode: false,
                parent: Some(Box::new(ThreadParent::Delegated { thread_id: pid })),
            },
            now,
        )
        .unwrap();
        stead_daemon::database::harness_sessions::create_first(tx, &did).unwrap();
        stead_daemon::threads::index::publish(tx, &did, profiles, now).unwrap();
    });

    let initial = steady
        .database()
        .read(|c| db_threads::title_state(c, &delegated_id))
        .unwrap()
        .unwrap();
    assert!(!initial.user_set);
    assert_eq!(initial.source, Some(TitleSource::Generated));

    let follower = Follower::follow(client, delegated_id.clone());
    let stdin_log = home.root().join("fake/stdin.jsonl");
    follower.send("Start delegated task");
    follower.wait_for_turns(1);
    std::thread::sleep(Duration::from_millis(120));
    assert_eq!(one_shot_entries(&stdin_log).len(), 0);

    follower.send("Second message");
    follower.wait_for_turns(2);
    follower.send("Switch to performance profiling");
    follower.wait_for_turns(3);
    wait_for_title(&follower.client, index, &delegated_id, "Delegated refined");

    follower.send("Fourth message");
    follower.wait_for_turns(4);
    std::thread::sleep(Duration::from_millis(120));
    assert_eq!(one_shot_entries(&stdin_log).len(), 1);
}

#[test]
fn regenerate_overrides_user_title_refuses_empty_and_pending_resumes_on_restart() {
    let home = Home::new();
    let scenario = Scenario::claude()
        .with_turn(says("ok"))
        .with_one_shot(OneShotSpec::ok("First generated"))
        .with_one_shot(OneShotSpec::ok("Regenerated title"));
    let _claude = FakeClaude::install(&home, &scenario);
    let steady = home.start(base_options(&home));
    let (client, _) = home.connect();
    let index = client.subscribe_environment_index();
    let thread = create_thread(&client, home.root(), None, None, None);

    // Empty Draft Thread refuses regenerate with `no_messages`.
    let empty_regen = client.request(RequestBody::ThreadRegenerateTitle {
        thread_id: thread.id.clone(),
    });
    assert_eq!(
        outcome(&client, empty_regen),
        Outcome::Error(RequestError {
            code: ErrorCode::NoMessages,
            message: "the Thread has no user messages to generate a title from".to_owned(),
        })
    );

    let follower = Follower::follow(client, thread.id.clone());
    let stdin_log = home.root().join("fake/stdin.jsonl");
    follower.send("Explain borrow checker lifetimes");
    follower.wait_for_turns(1);
    wait_for_title(&follower.client, index, &thread.id, "First generated");

    // User renames, then explicitly regenerates -> replaces user title.
    let rename = follower.client.request(RequestBody::ThreadRename {
        thread_id: thread.id.clone(),
        title: Some("Old manual".to_owned()),
    });
    assert_eq!(
        outcome(&follower.client, rename),
        Outcome::Result(ResponseBody::ThreadRenamed)
    );
    let regen = follower.client.request(RequestBody::ThreadRegenerateTitle {
        thread_id: thread.id.clone(),
    });
    assert_eq!(
        outcome(&follower.client, regen),
        Outcome::Result(ResponseBody::ThreadTitleRegenerateRequested)
    );
    wait_for_title(&follower.client, index, &thread.id, "Regenerated title");
    let state = steady
        .database()
        .read(|c| db_threads::title_state(c, &thread.id))
        .unwrap()
        .unwrap();
    assert!(!state.user_set);
    assert_eq!(state.source, Some(TitleSource::Generated));
    assert!(!state.refined);
    // Regenerating an already-refined thread must keep `refined = true`.
    let tid_ref = thread.id.clone();
    drop(follower);
    let conn = Connection::open(home.paths().database()).unwrap();
    conn.execute(
        "UPDATE threads SET title_refined = 1 WHERE id = ?1",
        [tid_ref.as_str()],
    )
    .unwrap();
    drop(conn);
    let (client_r, _) = home.connect();
    let index_r = client_r.subscribe_environment_index();
    let _claude_r = FakeClaude::install(
        &home,
        &Scenario::claude().with_one_shot(OneShotSpec::ok("Regenerated again")),
    );
    let _ = fs::remove_file(home.root().join("fake/stdin.jsonl.one-shots"));
    let regen_r = client_r.request(RequestBody::ThreadRegenerateTitle {
        thread_id: tid_ref.clone(),
    });
    assert_eq!(
        outcome(&client_r, regen_r),
        Outcome::Result(ResponseBody::ThreadTitleRegenerateRequested)
    );
    wait_for_title(&client_r, index_r, &tid_ref, "Regenerated again");
    let after_r = steady
        .database()
        .read(|c| db_threads::title_state(c, &tid_ref))
        .unwrap()
        .unwrap();
    assert!(after_r.refined);
    let follower = Follower::follow(client_r, tid_ref);
    wait_for("regenerated rename_session pushed", || {
        rename_entries(&stdin_log)
            .into_iter()
            .find(|title| title == "Regenerated title")
    });

    // Restart durability: simulate a crash with `title_pending = 'initial'` left in SQLite.
    let tid = thread.id.clone();
    drop(follower);
    drop(steady);
    let home2 = home;
    let scenario2 = Scenario::claude().with_one_shot(OneShotSpec::ok("Recovered title"));
    let _claude2 = FakeClaude::install(&home2, &scenario2);
    // Reset one-shot counter so index 0 hits `Recovered title`.
    let _ = fs::remove_file(home2.root().join("fake/stdin.jsonl.one-shots"));
    let paths = home2.paths();
    let conn = Connection::open(paths.database()).unwrap();
    conn.execute(
        "UPDATE threads SET title = NULL, title_user_set = 0, title_source = NULL, title_pending = 'initial' WHERE id = ?1",
        [tid.as_str()],
    )
    .unwrap();
    drop(conn);

    let _steady2 = home2.start(base_options(&home2));
    let (client2, _) = home2.connect();
    let index2 = client2.subscribe_environment_index();
    wait_for_title(&client2, index2, &tid, "Recovered title");
}

#[test]
fn migration_28_backfills_title_source_for_existing_rows() {
    let home = Home::new();
    let paths = home.paths();
    paths.prepare().unwrap();
    let now = Timestamp::from_unix_millis(1_700_000_000_000).unwrap();
    {
        let db = Database::open(
            &paths.database(),
            &paths.progress_note(),
            &MIGRATIONS[..27],
            now,
            |_| (),
        )
        .unwrap();
        db.write(|tx| {
            for (id, title, user_set) in [
                ("t-user", Some("User"), true),
                ("t-harness", Some("Harness"), false),
                ("t-none", None, false),
            ] {
                tx.execute(
                    "INSERT INTO threads (id, cwd, title, state, profile, title_user_set)
                     VALUES (?1, '/', ?2, '\"idle\"', 'claude', ?3)",
                    rusqlite::params![id, title, user_set],
                )?;
            }
            Ok(())
        })
        .unwrap();
    }

    let db = Database::open(
        &paths.database(),
        &paths.progress_note(),
        MIGRATIONS,
        now,
        |_| (),
    )
    .unwrap();
    db.read(|conn| {
        let user = db_threads::title_state(conn, &ThreadId::new("t-user"))?.unwrap();
        assert_eq!(user.source, Some(TitleSource::User));
        assert!(user.user_set);
        assert!(!user.refined);
        assert_eq!(user.checked_count, 0);
        assert_eq!(user.pending, None);

        let harness = db_threads::title_state(conn, &ThreadId::new("t-harness"))?.unwrap();
        assert_eq!(harness.source, Some(TitleSource::Harness));
        assert!(!harness.user_set);

        let none = db_threads::title_state(conn, &ThreadId::new("t-none"))?.unwrap();
        assert_eq!(none.source, None);
        assert!(!none.user_set);
        Ok(())
    })
    .unwrap();
}
