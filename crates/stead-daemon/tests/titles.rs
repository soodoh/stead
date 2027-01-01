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
use stead_daemon::database::holders::{self, Holder, HolderKind, HolderOwner, HolderState};
use stead_daemon::database::threads::{self as db_threads, TitleSource};
use stead_daemon::database::{Database, MIGRATIONS, WriteTx, worktrees as db_worktrees};
use stead_daemon::profile::Profiles;
use stead_daemon::serve::Options;
use stead_daemon::session::{Requests, SteadyRequests};
use stead_daemon::threads::stead_messages::{self, SteadMessage};
use stead_fake_harness::{Action, OneShotSpec, Scenario, StdinLogEntry, TurnSpec, TurnUsageSpec};
use stead_holder::client::{HolderSpawnRequest, SpawnSpec, spawn_detached};
use stead_holder::paths::{HolderId, HolderPaths};
use stead_protocol::Timestamp;
use stead_protocol::request::{
    ErrorCode, Outcome, RequestBody, RequestError, ResponseBody, RewindMode,
};
use stead_protocol::server::Principal;
use stead_protocol::stream::SubscriptionId;
use stead_protocol::thread::{
    AccessLevel, THREAD_RECORD_KIND, Thread, ThreadOptions, ThreadParent, ThreadState,
    WorkspaceStrategy,
};
use stead_protocol::thread_log::{ItemKind, SteadReason, SteadReasonKind, ThreadId};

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
            auto_titles: true,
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
        auto_titles: true,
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
    assert!(Options::default().auto_titles);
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

    // Subcase C: default-model `pi` Thread (`model: None`) resolves model from `turn_usage`.
    let home_c = Home::new();
    let mut pi_c_scenario = Scenario::pi()
        .with_turn(
            TurnSpec::new()
                .with_action(Action::TurnUsage(TurnUsageSpec {
                    model: Some("pi-from-usage".to_owned()),
                    input_tokens: 10,
                    cache_read_tokens: 0,
                    cache_write_tokens: 0,
                    output_tokens: 5,
                    thought_tokens: 0,
                    total_tokens: None,
                    cost_usd: None,
                    context_window: None,
                    context_used: None,
                }))
                .with_action(Action::text(["pi default reply"])),
        )
        .with_one_shot(
            OneShotSpec::ok("Pi usage model title").expecting_model("scripted/pi-from-usage"),
        );
    pi_c_scenario.pi.model = "pi-from-usage".to_owned();
    let _pi_c = FakePi::install(&home_c, &pi_c_scenario);
    let steady_c = home_c.start(base_options(&home_c));
    let (client_c, _) = home_c.connect();
    let index_c = client_c.subscribe_environment_index();
    let thread_c = create_thread(
        &client_c,
        home_c.root(),
        None,
        Some(ThreadOptions {
            profile: Some("pi".to_owned()),
            model: None,
            ..ThreadOptions::default()
        }),
        None,
    );
    let follower_c = Follower::follow(client_c, thread_c.id.clone());
    follower_c.send("Summarize default pi model");
    follower_c.wait_for_turns(1);
    let deadline_state = wait_for("pi-c title settled", || {
        steady_c
            .database()
            .read(|c| db_threads::title_state(c, &thread_c.id))
            .unwrap()
            .filter(|state| state.pending.is_none() && state.checked_count == 1)
    });
    let usage_rows = steady_c
        .database()
        .read(|c| stead_daemon::database::turn_usage::by_thread(c, &thread_c.id))
        .unwrap();
    let pi_c_launches =
        fs::read_to_string(home_c.root().join("fake-pi/launches")).unwrap_or_default();
    assert_eq!(
        deadline_state.title.as_deref(),
        Some("Pi usage model title"),
        "state={deadline_state:?} usage={usage_rows:?} launches={pi_c_launches}"
    );
    wait_for_title(
        &follower_c.client,
        index_c,
        &thread_c.id,
        "Pi usage model title",
    );
    assert_eq!(
        steady_c
            .database()
            .read(|c| db_threads::get(c, &thread_c.id))
            .unwrap()
            .unwrap()
            .model,
        None
    );
    let pi_c_log = home_c.root().join("fake-pi/stdin.jsonl");
    assert_eq!(one_shot_entries(&pi_c_log).len(), 1);
    assert_eq!(
        one_shot_entries(&pi_c_log)[0].raw["model"],
        "scripted/pi-from-usage"
    );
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

    // Subcase C: late ACP `session_info_update.title` arriving after Fallback commits replaces it.
    let home_c = Home::new();
    let acp_c = home_c.root().join("acp-agent");
    let log_c = home_c.root().join("acp-c.jsonl");
    write_script(
        &acp_c,
        &format!(
            r#"turn=0
echo "$*" >> "{log}.launches"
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
      turn=$((turn + 1))
      if [ "$turn" -eq 2 ]; then
        printf '{{"jsonrpc":"2.0","method":"session/update","params":{{"sessionId":"s-acp","update":{{"sessionUpdate":"session_info_update","title":"Late agent title"}}}}}}\n'
      fi
      printf '{{"jsonrpc":"2.0","method":"session/update","params":{{"sessionId":"s-acp","update":{{"sessionUpdate":"agent_message_chunk","content":{{"type":"text","text":"ACP ok"}}}}}}}}\n'
      printf '{{"jsonrpc":"2.0","id":%s,"result":{{"stopReason":"end_turn"}}}}\n' "$id"
      ;;
  esac
done"#,
            log = log_c.display(),
        ),
    );
    home_c.configure(&format!(
        r#"
[profiles.generic]
harness = "acp"
binary_path = "{acp_c}"
"#,
        acp_c = acp_c.display(),
    ));
    let steady_c = home_c.start(base_options(&home_c));
    let (client_c, _) = home_c.connect();
    let index_c = client_c.subscribe_environment_index();
    let thread_c = create_thread(
        &client_c,
        home_c.root(),
        None,
        Some(ThreadOptions {
            profile: Some("generic".to_owned()),
            ..ThreadOptions::default()
        }),
        None,
    );
    let follower_c = Follower::follow(client_c, thread_c.id.clone());
    follower_c.send("Late ACP prompt");
    follower_c.wait_for_turns(1);
    wait_for_title(&follower_c.client, index_c, &thread_c.id, "Late ACP prompt");
    assert_eq!(
        steady_c
            .database()
            .read(|c| db_threads::title_state(c, &thread_c.id))
            .unwrap()
            .unwrap()
            .source,
        Some(TitleSource::Fallback)
    );
    follower_c.send("Second ACP turn");
    follower_c.wait_for_turns(2);
    wait_for_title(
        &follower_c.client,
        index_c,
        &thread_c.id,
        "Late agent title",
    );
    let state_c = steady_c
        .database()
        .read(|c| db_threads::title_state(c, &thread_c.id))
        .unwrap()
        .unwrap();
    assert_eq!(state_c.source, Some(TitleSource::Harness));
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
            let one_shots = steady.database().read(holders::one_shot).unwrap();
            (home.holder_sockets().len() == 1 && one_shots.is_empty()).then_some(())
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
    let claude = FakeClaude::install(&home, &scenario);
    let internal = Internal::default();
    let steady = home.start(internal.options(&home));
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
            details: None,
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
    // Regenerating an already-refined thread must keep `refined = true`. Use Steady's own DB
    // handle and `claude.script` instead of raw `Connection::open` / `FakeClaude::install` while
    // Steady is running.
    let tid_ref = thread.id.clone();
    internal.call(&follower.client, move |tx, _, _| {
        tx.execute(
            "UPDATE threads SET title_refined = 1 WHERE id = ?1",
            [tid_ref.as_str()],
        )
        .unwrap();
    });
    claude.script(&Scenario::claude().with_one_shot(OneShotSpec::ok("Regenerated again")));
    let _ = fs::remove_file(home.root().join("fake/stdin.jsonl.one-shots"));
    let regen_r = follower.client.request(RequestBody::ThreadRegenerateTitle {
        thread_id: thread.id.clone(),
    });
    assert_eq!(
        outcome(&follower.client, regen_r),
        Outcome::Result(ResponseBody::ThreadTitleRegenerateRequested)
    );
    wait_for_title(&follower.client, index, &thread.id, "Regenerated again");
    let after_r = steady
        .database()
        .read(|c| db_threads::title_state(c, &thread.id))
        .unwrap()
        .unwrap();
    assert!(after_r.refined);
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
        assert_eq!(user.pending_seq, 0);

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

#[test]
fn one_shot_receives_immediate_eof_on_stdin() {
    let home = Home::new();
    let _claude = FakeClaude::install(&home, &Scenario::claude().with_turn(says("ok")));
    let gen_bin = home.root().join("eof-gen/claude");
    fs::create_dir_all(gen_bin.parent().unwrap()).unwrap();
    write_script(
        &gen_bin,
        r#"data=$(cat)
if [ -n "$data" ]; then
  printf '{"type":"result","subtype":"error","is_error":true,"result":"expected empty stdin"}\n'
  exit 1
fi
printf '{"type":"result","subtype":"success","is_error":false,"result":"EOF title"}\n'"#,
    );
    home.configure(&format!(
        r#"
text_generation = {{ profile = "eof-gen", model = "haiku" }}

[profiles.eof-gen]
harness = "claude"
binary_path = "{gen_bin}"
"#,
        gen_bin = gen_bin.display(),
    ));
    let options = Options {
        text_generation_timeout: Duration::from_secs(3),
        ..base_options(&home)
    };
    let _steady = home.start(options);
    let (client, _) = home.connect();
    let index = client.subscribe_environment_index();
    let thread = create_thread(&client, home.root(), None, None, None);
    let follower = Follower::follow(client, thread.id.clone());
    follower.send("Verify immediate stdin EOF");
    follower.wait_for_turns(1);
    wait_for_title(&follower.client, index, &thread.id, "EOF title");
}

#[test]
fn one_shot_holder_is_reaped_on_startup_recovery() {
    let home = Home::new();
    let paths = home.paths();
    paths.prepare().unwrap();
    let holder_id = HolderId::new("01KCRT0000ONESHOT000000001").unwrap();
    let holder_paths = HolderPaths::from_dirs(&paths.runtime, &paths.state, &holder_id);
    let mut tmp_name = holder_paths
        .spool
        .file_name()
        .unwrap_or_default()
        .to_os_string();
    tmp_name.push(".tmp");
    let spool_tmp = holder_paths.spool.with_file_name(tmp_name);
    let spawn = SpawnSpec::new("/bin/sh", "/")
        .args(["-c", "sleep 60"])
        .stdin_null();
    let request = HolderSpawnRequest::new(
        env!("CARGO_BIN_EXE_steady"),
        holder_id.clone(),
        holder_paths.clone(),
        spawn,
    );
    let spawned = spawn_detached(&request).unwrap();
    let holder_pid = i32::try_from(spawned.pid).unwrap();
    fs::write(&spool_tmp, b"partial").unwrap();

    let stale_id = HolderId::new("01KCRT0000ONESHOT000000002").unwrap();
    let stale_paths = HolderPaths::from_dirs(&paths.runtime, &paths.state, &stale_id);
    fs::create_dir_all(stale_paths.socket.parent().unwrap()).unwrap();
    fs::create_dir_all(stale_paths.spool.parent().unwrap()).unwrap();
    let stale_listener = std::os::unix::net::UnixListener::bind(&stale_paths.socket).unwrap();
    drop(stale_listener);
    fs::write(&stale_paths.spool, b"stale").unwrap();

    let now = home.now();
    let db = Database::open(
        &paths.database(),
        &paths.progress_note(),
        MIGRATIONS,
        now,
        |_| (),
    )
    .unwrap();
    db.write(move |tx| {
        holders::insert(
            tx,
            &Holder {
                id: holder_id.clone(),
                kind: HolderKind::Pipe,
                owner: HolderOwner::OneShot(holder_id),
                paths: spawned.paths,
                pid: Some(spawned.pid),
                protocol_version: None,
                state: HolderState::Running,
                cursor: 0,
            },
        )?;
        holders::insert(
            tx,
            &Holder {
                id: stale_id.clone(),
                kind: HolderKind::Pipe,
                owner: HolderOwner::OneShot(stale_id),
                paths: stale_paths,
                pid: None,
                protocol_version: None,
                state: HolderState::Spawning,
                cursor: 0,
            },
        )
    })
    .unwrap();
    drop(db);

    let steady = home.start(base_options(&home));
    wait_for("leftover one-shot holder reaped", || {
        let rows = steady.database().read(holders::one_shot).unwrap();
        // SAFETY: signal 0 only probes whether the holder process still exists.
        let process_gone = unsafe { libc::kill(holder_pid, 0) } != 0
            && std::io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH);
        (rows.is_empty()
            && home.holder_sockets().is_empty()
            && home.spools().is_empty()
            && !spool_tmp.exists()
            && process_gone)
            .then_some(())
    });
}

#[test]
fn blank_sanitized_output_and_stale_state_preserve_live_titles() {
    // Subcase A: Regenerate returning punctuation-only output preserves user-set title.
    let home = Home::new();
    let claude = FakeClaude::install(
        &home,
        &Scenario::claude()
            .with_turn(says("ok"))
            .with_one_shot(OneShotSpec::ok("### ")),
    );
    let internal = Internal::default();
    let steady = home.start(internal.options(&home));
    let (client, _) = home.connect();
    let index = client.subscribe_environment_index();
    let thread = create_thread(&client, home.root(), Some("Keep user title"), None, None);
    let follower = Follower::follow(client, thread.id.clone());
    follower.send("User message");
    follower.wait_for_turns(1);
    let regen = follower.client.request(RequestBody::ThreadRegenerateTitle {
        thread_id: thread.id.clone(),
    });
    assert_eq!(
        outcome(&follower.client, regen),
        Outcome::Result(ResponseBody::ThreadTitleRegenerateRequested)
    );
    follower.wait_until("blank regenerate warning notice", |items| {
        items.iter().any(|item| {
            matches!(&item.kind, ItemKind::Notice { text, .. } if text.contains("regenerate"))
        })
    });
    wait_for("blank regenerate settled", || {
        steady
            .database()
            .read(|c| db_threads::title_state(c, &thread.id))
            .unwrap()
            .filter(|state| state.pending.is_none())
    });
    let state = steady
        .database()
        .read(|c| db_threads::title_state(c, &thread.id))
        .unwrap()
        .unwrap();
    assert_eq!(state.title.as_deref(), Some("Keep user title"));
    assert!(state.user_set);

    // Subcase B: Initial one-shot delayed in flight returns Err while Harness emits a title
    // mid-flight -> live Harness title is preserved instead of overwritten by Fallback.
    let _ = fs::remove_file(home.root().join("fake/stdin.jsonl.one-shots"));
    claude.script(
        &Scenario::claude()
            .with_turn(says("ok"))
            .with_one_shot(OneShotSpec::err("boom").after_ms(400)),
    );
    let thread2 = create_thread(&follower.client, home.root(), None, None, None);
    let (client2, _) = home.connect();
    let follower2 = Follower::follow(client2, thread2.id.clone());
    let stdin_log = home.root().join("fake/stdin.jsonl");
    follower2.send("Should keep live harness title");
    follower2.wait_for_turns(1);
    wait_for("delayed initial one-shot started", || {
        one_shot_entries(&stdin_log).into_iter().find(|entry| {
            entry
                .prompt_text
                .as_deref()
                .is_some_and(|p| p.contains("Should keep live harness title"))
        })
    });
    let tid2 = thread2.id.clone();
    internal.call(&follower2.client, move |tx, profiles, now| {
        assert!(db_threads::set_title_from_harness(tx, &tid2, "Live harness title").unwrap());
        stead_daemon::threads::index::publish(tx, &tid2, profiles, now).unwrap();
    });
    wait_for("failed initial settled", || {
        steady
            .database()
            .read(|c| db_threads::title_state(c, &thread2.id))
            .unwrap()
            .filter(|state| state.pending.is_none() && state.checked_count == 1)
    });
    let state2 = steady
        .database()
        .read(|c| db_threads::title_state(c, &thread2.id))
        .unwrap()
        .unwrap();
    assert_eq!(state2.title.as_deref(), Some("Live harness title"));
    assert_eq!(state2.source, Some(TitleSource::Harness));
    wait_for_title(&follower.client, index, &thread2.id, "Live harness title");
}

#[test]
fn post_stead_turn_title_changed_is_ignored() {
    let home = Home::new();
    write_script(
        &home.claude(),
        r#"if [ "$1" = "-p" ]; then
  printf '{"type":"result","subtype":"success","is_error":false,"result":"Owner title"}\n'
  exit 0
fi
while IFS= read -r line; do
  id=$(printf '%s' "$line" | sed -n 's/.*"request_id":"\([^"]*\)".*/\1/p')
  case "$line" in
    *'"subtype":"initialize"'*)
      printf '{"type":"control_response","response":{"subtype":"success","request_id":"%s","response":{"claude_code_version":"2.1.348","commands":[],"models":[]}}}\n' "$id"
      ;;
    *'"subtype":"get_settings"'*)
      printf '{"type":"control_response","response":{"subtype":"success","request_id":"%s","response":{"applied":{}}}}\n' "$id"
      ;;
    *'"subtype":"get_usage"'*|*'"subtype":"apply_flag_settings"'*)
      printf '{"type":"control_response","response":{"subtype":"success","request_id":"%s","response":{}}}\n' "$id"
      ;;
    *'"type":"user"'*)
      printf '{"type":"system","subtype":"init","session_id":"s-stead","model":"claude-haiku-4-5","permissionMode":"bypassPermissions","claude_code_version":"2.1.348"}\n'
      printf '{"type":"assistant","uuid":"a-1","message":{"id":"m-1","role":"assistant","content":[{"type":"text","text":"Handled"}]}}\n'
      printf '{"type":"result","subtype":"success","is_error":false,"duration_ms":1,"session_id":"s-stead","result":"Handled"}\n'
      sleep 0.05
      printf '{"type":"system","subtype":"session_title_changed","title":"Stead leaked title","session_id":"s-stead"}\n'
      ;;
  esac
done"#,
    );
    let internal = Internal::default();
    let steady = home.start(internal.options(&home));
    let (client, _) = home.connect();
    let thread = create_thread(&client, home.root(), None, None, None);
    let follower = Follower::follow(client, thread.id.clone());
    let tid = thread.id.clone();
    internal.call(&follower.client, move |tx, profiles, now| {
        stead_messages::queue(
            tx,
            &tid,
            SteadMessage {
                text: "STEAD_ONLY_WAKE".to_owned(),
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
    std::thread::sleep(Duration::from_millis(200));
    let state = steady
        .database()
        .read(|c| db_threads::title_state(c, &thread.id))
        .unwrap()
        .unwrap();
    assert_eq!(state.title, None);
    assert_eq!(state.source, None);
}

#[test]
fn rewind_clamps_title_checked_count_so_refinement_still_runs() {
    let home = Home::new();
    let scenario = Scenario::claude()
        .with_turn(says("t1"))
        .with_turn(says("t2"))
        .with_turn(says("t3"))
        .with_turn(says("t4"))
        .with_turn(says("t5"))
        .with_turn(says("t6"))
        .with_turn(says("t7"))
        .with_one_shot(OneShotSpec::ok("Topic A initial"))
        .with_one_shot(OneShotSpec::ok("KEEP"))
        .with_one_shot(OneShotSpec::ok("KEEP"))
        .with_one_shot(OneShotSpec::ok("KEEP"))
        .with_one_shot(OneShotSpec::ok("Topic B refined"));
    let _claude = FakeClaude::install(&home, &scenario);
    let steady = home.start(base_options(&home));
    let (client, _) = home.connect();
    let index = client.subscribe_environment_index();
    let thread = create_thread(&client, home.root(), None, None, None);
    let follower = Follower::follow(client, thread.id.clone());

    follower.send("Topic A 1");
    let after_t1 = follower.wait_for_turns(1);
    wait_for_title(&follower.client, index, &thread.id, "Topic A initial");
    let t1_assistant = after_t1
        .iter()
        .find(|item| matches!(&item.kind, ItemKind::AssistantMessage { text } if text == "t1"))
        .unwrap()
        .id
        .clone();

    for (idx, msg) in ["Topic A 2", "Topic A 3", "Topic A 4", "Topic A 5"]
        .into_iter()
        .enumerate()
    {
        let expected_turn = idx + 2;
        follower.send(msg);
        follower.wait_for_turns(expected_turn);
        if expected_turn >= 3 {
            let expected_checked = expected_turn as u64;
            wait_for(&format!("KEEP check at {expected_checked}"), || {
                steady
                    .database()
                    .read(|c| db_threads::title_state(c, &thread.id))
                    .unwrap()
                    .filter(|state| {
                        state.pending.is_none()
                            && state.checked_count == expected_checked
                            && !state.refined
                    })
            });
        }
    }

    // Rewind back to Turn 1's assistant message (leaving 1 eligible user message).
    let rewind = follower.client.request(RequestBody::ThreadRewind {
        thread_id: thread.id.clone(),
        target_item_id: t1_assistant,
        mode: RewindMode::ConversationOnly,
    });
    assert!(matches!(
        outcome(&follower.client, rewind),
        Outcome::Result(ResponseBody::ThreadRewound { .. })
    ));
    assert_eq!(
        steady
            .database()
            .read(|c| db_threads::title_state(c, &thread.id))
            .unwrap()
            .unwrap()
            .checked_count,
        1
    );

    // Two more requests on Topic B bring the eligible count back to 3 and trigger refinement.
    follower.send("Topic B rewrite payments");
    follower.wait_for_turns(6);
    follower.send("Topic B add billing tests");
    follower.wait_for_turns(7);
    wait_for_title(&follower.client, index, &thread.id, "Topic B refined");
    let final_state = steady
        .database()
        .read(|c| db_threads::title_state(c, &thread.id))
        .unwrap()
        .unwrap();
    assert!(final_state.refined);
}

#[test]
fn regenerate_aba_and_archive_during_in_flight_initial() {
    // Subcase A: ABA on Regenerate — stale #1 must not overwrite or clear #2.
    let home = Home::new();
    let claude = FakeClaude::install(
        &home,
        &Scenario::claude()
            .with_turn(says("ok"))
            .with_one_shot(OneShotSpec::ok("Initial"))
            .with_one_shot(OneShotSpec::ok("Stale regen 1").after_ms(450))
            .with_one_shot(OneShotSpec::ok("Fresh regen 2")),
    );
    let steady = home.start(base_options(&home));
    let (client, _) = home.connect();
    let index = client.subscribe_environment_index();
    let thread = create_thread(&client, home.root(), None, None, None);
    let follower = Follower::follow(client, thread.id.clone());
    let stdin_log = home.root().join("fake/stdin.jsonl");
    follower.send("Seed message");
    follower.wait_for_turns(1);
    wait_for_title(&follower.client, index, &thread.id, "Initial");

    let regen1 = follower.client.request(RequestBody::ThreadRegenerateTitle {
        thread_id: thread.id.clone(),
    });
    assert_eq!(
        outcome(&follower.client, regen1),
        Outcome::Result(ResponseBody::ThreadTitleRegenerateRequested)
    );
    wait_for("regen 1 started", || {
        (one_shot_entries(&stdin_log).len() >= 2).then_some(())
    });
    let regen2 = follower.client.request(RequestBody::ThreadRegenerateTitle {
        thread_id: thread.id.clone(),
    });
    assert_eq!(
        outcome(&follower.client, regen2),
        Outcome::Result(ResponseBody::ThreadTitleRegenerateRequested)
    );
    wait_for_title(&follower.client, index, &thread.id, "Fresh regen 2");
    assert_eq!(
        steady
            .database()
            .read(|c| db_threads::title_state(c, &thread.id))
            .unwrap()
            .unwrap()
            .title
            .as_deref(),
        Some("Fresh regen 2")
    );

    // Subcase B: Archiving while Initial is in flight clears `title_pending` and leaves title None.
    let _ = fs::remove_file(home.root().join("fake/stdin.jsonl.one-shots"));
    claude.script(
        &Scenario::claude()
            .with_turn(says("ok"))
            .with_one_shot(OneShotSpec::ok("Archived title").after_ms(450)),
    );
    let thread2 = create_thread(&follower.client, home.root(), None, None, None);
    let (client2, _) = home.connect();
    let follower2 = Follower::follow(client2, thread2.id.clone());
    follower2.send("Archive while titling");
    follower2.wait_for_turns(1);
    wait_for("initial for thread2 started", || {
        one_shot_entries(&stdin_log).into_iter().find(|entry| {
            entry
                .prompt_text
                .as_deref()
                .is_some_and(|p| p.contains("Archive while titling"))
        })
    });
    let archive = follower2.client.request(RequestBody::ThreadArchive {
        thread_id: thread2.id.clone(),
    });
    assert_eq!(
        outcome(&follower2.client, archive),
        Outcome::Result(ResponseBody::ThreadArchived)
    );
    assert_eq!(
        steady
            .database()
            .read(|c| db_threads::title_state(c, &thread2.id))
            .unwrap()
            .unwrap()
            .pending,
        None
    );
    std::thread::sleep(Duration::from_millis(600));
    assert_eq!(
        steady
            .database()
            .read(|c| db_threads::title_state(c, &thread2.id))
            .unwrap()
            .unwrap()
            .title,
        None
    );
}

#[test]
fn rewind_clears_in_flight_refine_so_stale_result_is_dropped() {
    for (label, stale_response) in [("new_title", "Stale topic A refine"), ("keep", "KEEP")] {
        let home = Home::new();
        let scenario = Scenario::claude()
            .with_turn(says("t1"))
            .with_turn(says("t2"))
            .with_turn(says("t3"))
            .with_turn(says("t4"))
            .with_turn(says("t5"))
            .with_one_shot(OneShotSpec::ok("Topic A initial"))
            .with_one_shot(OneShotSpec::ok(stale_response).after_ms(450))
            .with_one_shot(OneShotSpec::ok("Topic B refined"));
        let _claude = FakeClaude::install(&home, &scenario);
        let steady = home.start(base_options(&home));
        let (client, _) = home.connect();
        let index = client.subscribe_environment_index();
        let thread = create_thread(&client, home.root(), None, None, None);
        let follower = Follower::follow(client, thread.id.clone());
        let stdin_log = home.root().join("fake/stdin.jsonl");

        follower.send("Topic A 1");
        let after_t1 = follower.wait_for_turns(1);
        wait_for_title(&follower.client, index, &thread.id, "Topic A initial");
        let t1_assistant = after_t1
            .iter()
            .find(|item| matches!(&item.kind, ItemKind::AssistantMessage { text } if text == "t1"))
            .unwrap()
            .id
            .clone();

        follower.send("Topic A 2");
        follower.wait_for_turns(2);
        follower.send("Topic A 3");
        follower.wait_for_turns(3);
        wait_for("in-flight refine started", || {
            (one_shot_entries(&stdin_log).len() >= 2).then_some(())
        });

        let rewind = follower.client.request(RequestBody::ThreadRewind {
            thread_id: thread.id.clone(),
            target_item_id: t1_assistant,
            mode: RewindMode::ConversationOnly,
        });
        assert!(matches!(
            outcome(&follower.client, rewind),
            Outcome::Result(ResponseBody::ThreadRewound { .. })
        ));
        let right_after = steady
            .database()
            .read(|c| db_threads::title_state(c, &thread.id))
            .unwrap()
            .unwrap();
        assert_eq!(right_after.pending, None, "{label}");
        assert_eq!(right_after.checked_count, 1, "{label}");

        // Wait until the pre-rewind one-shot holder exits and `apply_result` finishes.
        wait_for("in-flight refine holder exited", || {
            let one_shots = steady.database().read(holders::one_shot).unwrap();
            let thread_sockets = steady
                .database()
                .read(|c| holders::of_thread(c, &thread.id))
                .unwrap()
                .into_iter()
                .filter(|h| h.paths.socket.exists())
                .count();
            (one_shots.is_empty() && home.holder_sockets().len() == thread_sockets).then_some(())
        });
        std::thread::sleep(Duration::from_millis(150));

        let after_stale = steady
            .database()
            .read(|c| db_threads::title_state(c, &thread.id))
            .unwrap()
            .unwrap();
        assert_eq!(
            after_stale.title.as_deref(),
            Some("Topic A initial"),
            "{label}"
        );
        assert!(!after_stale.refined, "{label}");
        assert_eq!(after_stale.checked_count, 1, "{label}");
        assert_eq!(after_stale.pending, None, "{label}");

        // Two new requests on Topic B bring eligible count back to 3 and trigger refinement.
        follower.send("Topic B rewrite payments");
        follower.wait_for_turns(4);
        follower.send("Topic B add billing tests");
        follower.wait_for_turns(5);
        wait_for_title(&follower.client, index, &thread.id, "Topic B refined");
        let final_state = steady
            .database()
            .read(|c| db_threads::title_state(c, &thread.id))
            .unwrap()
            .unwrap();
        assert!(final_state.refined, "{label}");
        assert_eq!(final_state.checked_count, 3, "{label}");
    }
}

#[test]
fn one_shot_title_generation_isolates_ambient_home_var() {
    let test_name = "one_shot_title_generation_isolates_ambient_home_var";
    if !common::in_ambient_harness_env(test_name) {
        return;
    }
    assert_eq!(
        std::env::var("CLAUDE_CONFIG_DIR").as_deref(),
        Ok("/ambient/claude")
    );

    let home = Home::new();
    let repo = init_git_repo(&home.root().join("repo"));
    let other_dir = home.root().join("other");
    fs::create_dir_all(&other_dir).unwrap();
    let _claude = FakeClaude::install(&home, &Scenario::claude().with_turn(says("ok")));

    let default_seen = home.root().join("default-gen.env");
    let custom_seen = home.root().join("custom-gen.env");
    let custom_claude_home = home.root().join("custom-claude");
    let default_bin = home.root().join("default-gen/claude");
    let custom_bin = home.root().join("custom-gen/claude");
    fs::create_dir_all(default_bin.parent().unwrap()).unwrap();
    fs::create_dir_all(custom_bin.parent().unwrap()).unwrap();
    write_script(
        &default_bin,
        &format!(
            r#"PATH=/usr/bin:/bin
printf '%s\n' "${{CLAUDE_CONFIG_DIR-unset}}" > '{seen}.part'
mv '{seen}.part' '{seen}'
printf '{{"type":"result","subtype":"success","is_error":false,"result":"Default gen title"}}\n'"#,
            seen = default_seen.display(),
        ),
    );
    write_script(
        &custom_bin,
        &format!(
            r#"PATH=/usr/bin:/bin
printf '%s\n' "${{CLAUDE_CONFIG_DIR-unset}}" > '{seen}.part'
mv '{seen}.part' '{seen}'
printf '{{"type":"result","subtype":"success","is_error":false,"result":"Custom gen title"}}\n'"#,
            seen = custom_seen.display(),
        ),
    );
    home.configure(&format!(
        r#"
text_generation = {{ profile = "default-gen", model = "haiku" }}

[profiles.default-gen]
harness = "claude"
binary_path = "{default_bin}"

[profiles.custom-gen]
harness = "claude"
binary_path = "{custom_bin}"
home = "{custom_home}"

[projects."{repo}".text_generation]
profile = "custom-gen"
model = "haiku"
"#,
        default_bin = default_bin.display(),
        custom_bin = custom_bin.display(),
        custom_home = custom_claude_home.display(),
        repo = repo.display(),
    ));

    let _steady = home.start(Options {
        text_generation_timeout: Duration::from_secs(3),
        ..base_options(&home)
    });
    let (client, _) = home.connect();
    let index = client.subscribe_environment_index();
    add_project(&client, &repo);

    let default_thread = create_thread(&client, &other_dir, None, None, None);
    let default_follower = Follower::follow(client, default_thread.id.clone());
    default_follower.send("Check default title env");
    default_follower.wait_for_turns(1);
    wait_for_title(
        &default_follower.client,
        index,
        &default_thread.id,
        "Default gen title",
    );
    assert_eq!(fs::read_to_string(&default_seen).unwrap(), "unset\n");

    let custom_thread = create_thread(&default_follower.client, &repo, None, None, None);
    let (client2, _) = home.connect();
    let custom_follower = Follower::follow(client2, custom_thread.id.clone());
    custom_follower.send("Check custom title env");
    custom_follower.wait_for_turns(1);
    wait_for_title(
        &default_follower.client,
        index,
        &custom_thread.id,
        "Custom gen title",
    );
    assert_eq!(
        fs::read_to_string(&custom_seen).unwrap(),
        format!("{}\n", custom_claude_home.display())
    );
}
