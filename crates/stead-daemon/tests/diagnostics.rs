//! Seam 1 tests for `doctor`, `holders_list`, `holder_kill` and `keep_awake`: a real Steady, whose
//! PATH has only the scripts that a test installs, driven through `stead-client`.

mod common;

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::thread;
use std::time::Duration;

use common::claude::{FakeClaude, Follower, outcomes};
use common::process::{Scratch, restart, restarted};
use common::{Home, end_holder, outcome, wait_for, wait_for_or, write_script};
use stead_client::Client;
use stead_daemon::build;
use stead_daemon::notifications::decision::Notification;
use stead_daemon::notifications::sink::{BackendState, BackendStatus, Sink};
use stead_daemon::serve::Options;
use stead_daemon::session::SteadyRequests;
use stead_fake_harness::{Action, ApprovalSpec, Scenario, TurnSpec};
use stead_holder::client::{HolderClient, HolderSpawnRequest, SpawnSpec};
use stead_holder::paths::{HolderId, HolderPaths};
use stead_protocol::diagnostics::{
    DoctorReport, DoctorWarningKind, HolderInfo, HolderKind, HolderOwner, HolderSignal,
    HolderState, NotificationBackend, NotificationBackendState,
};
use stead_protocol::harness::HarnessBinary;
use stead_protocol::notification::NotificationObject;
use stead_protocol::request::{ErrorCode, Outcome, RequestBody, ResponseBody};
use stead_protocol::thread_log::{ApprovalOptionId, HarnessRequestId, ItemKind, TurnOutcome};

/// Long enough for something that mustn't happen to happen anyway.
const A_WHILE: Duration = Duration::from_millis(500);

fn options(home: &Home) -> Options {
    Options {
        requests: Arc::new(SteadyRequests),
        ..home.options()
    }
}

/// Makes `script` the program called `name` on Steady's PATH, and returns its path. The script gets
/// a PATH that has the system's programs.
fn install(home: &Home, name: &str, script: &str) -> PathBuf {
    let path = home.root().join(name);
    write_script(&path, &format!("PATH=/usr/bin:/bin\n{script}"));
    path
}

fn doctor(client: &Client) -> DoctorReport {
    let request = client.request(RequestBody::Doctor);
    match outcome(client, request) {
        Outcome::Result(ResponseBody::Doctor { report }) => *report,
        other => panic!("expected a report, got {other:?}"),
    }
}

fn warning_kinds(report: &DoctorReport) -> Vec<DoctorWarningKind> {
    report.warnings.iter().map(|warning| warning.kind).collect()
}

fn holders(client: &Client) -> Vec<HolderInfo> {
    let request = client.request(RequestBody::HoldersList);
    match outcome(client, request) {
        Outcome::Result(ResponseBody::HoldersList { holders }) => holders,
        other => panic!("expected holders, got {other:?}"),
    }
}

fn kill(client: &Client, holder_id: &str, signal: HolderSignal) -> Outcome {
    let request = client.request(RequestBody::HolderKill {
        holder_id: holder_id.to_owned(),
        signal,
    });
    outcome(client, request)
}

fn killed() -> Outcome {
    Outcome::Result(ResponseBody::HolderKilled)
}

#[track_caller]
fn assert_unknown_holder(outcome: Outcome) {
    match outcome {
        Outcome::Error(error) => assert_eq!(error.code, ErrorCode::UnknownHolder, "{error:?}"),
        other => panic!("expected a refusal, got {other:?}"),
    }
}

fn is_alive(pid: u32) -> bool {
    // SAFETY: signal 0 only checks that the process is there.
    unsafe { libc::kill(pid.try_into().unwrap(), 0) == 0 }
}

/// A sink whose backend is in a given state.
struct FakeSink(BackendState);

impl Sink for FakeSink {
    fn deliver(&self, _: &str, _: &Notification) {}

    fn withdraw(&self, _: &str, _: &NotificationObject) {}

    fn status(&self) -> BackendStatus {
        BackendStatus {
            backend: "fake",
            state: self.0.clone(),
        }
    }
}

/// A holder that Steady has no record of, running `binary`.
fn orphan(home: &Home, id: &str, binary: &str, args: &[&str]) -> (PathBuf, u32) {
    let runtime = home.paths().runtime;
    let state = home.paths().state;
    let id = HolderId::new(id).unwrap();
    let paths = HolderPaths::from_dirs(&runtime, &state, &id);
    let socket = paths.socket.clone();
    let spawn = args
        .iter()
        .fold(SpawnSpec::new(binary, "/"), |spawn, arg| spawn.arg(*arg));
    let request = HolderSpawnRequest::new(env!("CARGO_BIN_EXE_steady"), id, paths, spawn);
    let (client, spawned) = HolderClient::spawn(&request).unwrap();
    client.close();
    (socket, spawned.pid)
}

/// Makes a repository a Project.
fn add_project(home: &Home, client: &Client) {
    let repository = home.root().join("repository");
    let init = Command::new("git")
        .args(["init", "--quiet"])
        .arg(&repository)
        .status()
        .unwrap();
    assert!(init.success());
    let add = client.request(RequestBody::ProjectAdd {
        path: repository.to_str().unwrap().to_owned(),
        title: None,
    });
    assert!(matches!(
        outcome(client, add),
        Outcome::Result(ResponseBody::ProjectAdded { .. })
    ));
}

/// Runs `steady doctor` on `home`.
fn steady_doctor(home: &Home) -> Output {
    Command::new(env!("CARGO_BIN_EXE_steady"))
        .arg("doctor")
        .env_clear()
        .env("STEAD_HOME", home.root())
        .output()
        .unwrap()
}

/// Ends the holder on a socket when a test is done with it, whether or not it passed.
struct EndOnDrop(PathBuf);

impl Drop for EndOnDrop {
    fn drop(&mut self) {
        let _ = end_holder(&self.0);
    }
}

#[test]
fn doctor_reports_the_build_paths_harnesses_path_and_notification_backends() {
    let home = Home::new();
    let claude = install(&home, "claude", "echo '2.1.348 (Claude Code)'");
    let work = install(&home, "old-claude", "echo '1.0.0 (Claude Code)'");
    home.configure(&format!(
        "[profiles.work]\nharness = \"claude\"\nbinary_path = \"{}\"\n",
        work.display()
    ));
    let _steady = home.start(Options {
        notification_sinks: Arc::new(|_| {
            let ready = BackendState::Ready {
                server: "mako 1".to_owned(),
            };
            let unavailable = BackendState::Unavailable {
                reason: "no session bus".to_owned(),
            };
            vec![
                Box::new(FakeSink(ready)),
                Box::new(FakeSink(unavailable)),
                Box::new(FakeSink(BackendState::Connecting)),
            ]
        }),
        ..options(&home)
    });
    let (client, _) = home.connect();

    let report = doctor(&client);

    assert_eq!(report.build, common::build());
    let paths = home.paths();
    let text = |path: PathBuf| path.to_str().unwrap().to_owned();
    assert_eq!(report.paths.runtime, text(paths.runtime.clone()));
    assert_eq!(report.paths.data, text(paths.data.clone()));
    assert_eq!(report.paths.state, text(paths.state.clone()));
    assert_eq!(report.paths.config, text(paths.config.clone()));
    assert_eq!(report.paths.socket, text(paths.socket()));
    assert_eq!(report.paths.database, text(paths.database()));
    assert_eq!(report.paths.settings, text(paths.settings()));
    assert_eq!(report.paths.log, text(paths.log()));
    assert_eq!(report.holder_count, 0);
    assert_eq!(report.settings_error, None);
    assert_eq!(report.path, Some(text(home.root().to_owned())));
    assert!(report.missing_from_path.contains(&"pi".to_owned()));
    assert!(!report.missing_from_path.contains(&"claude".to_owned()));
    // The plain `acp` Harness has no binary to miss.
    assert!(!report.missing_from_path.contains(&"acp".to_owned()));
    let harness = |id: &str| report.harnesses.iter().find(|it| it.id == id).unwrap();
    assert_eq!(
        harness("claude").binary,
        HarnessBinary::Found {
            path: text(claude),
            version: Some("2.1.348".to_owned()),
            tested: true,
        }
    );
    assert!(harness("claude").tested_versions.is_some());
    let work = harness("claude")
        .profiles
        .iter()
        .find(|profile| profile.slug == "work")
        .unwrap();
    assert!(
        matches!(&work.binary, HarnessBinary::Found { tested: false, version: Some(version), .. }
            if version == "1.0.0"),
        "{:?}",
        work.binary
    );
    let backend = |state| NotificationBackend {
        name: "fake".to_owned(),
        state,
    };
    assert_eq!(
        report.notification_backends,
        [
            backend(NotificationBackendState::Ready {
                server: "mako 1".to_owned()
            }),
            backend(NotificationBackendState::Unavailable {
                reason: "no session bus".to_owned()
            }),
            backend(NotificationBackendState::Connecting),
        ]
    );
    // Nothing is wrong: there is no user manager, and no Project to need `gh`.
    assert_eq!(report.lingering, None);
    assert_eq!(report.github_login, None);
    assert_eq!(report.warnings, []);
    assert_eq!(report.listener, None);
    assert_eq!(report.web_push, None);
}

#[test]
fn doctor_says_why_steady_toml_is_refused() {
    let home = Home::new();
    home.configure("keep_awake = \"yes\"\n");
    let _steady = home.start(options(&home));
    let (client, _) = home.connect();

    let report = doctor(&client);

    let error = report.settings_error.clone().unwrap();
    assert_eq!(error.file, home.paths().settings().to_str().unwrap());
    assert_eq!(error.line, Some(1));
    assert_eq!(warning_kinds(&report), [DoctorWarningKind::SettingsRefused]);
    assert!(report.warnings[0].message.contains(&error.message));
}

#[test]
fn doctor_warns_of_a_missing_github_login_once_there_is_a_project() {
    let home = Home::new();
    let _steady = home.start(options(&home));
    let (client, _) = home.connect();
    assert_eq!(doctor(&client).github_login, None);

    add_project(&home, &client);

    let report = doctor(&client);
    assert_eq!(report.github_login, Some(false));
    assert_eq!(
        warning_kinds(&report),
        [DoctorWarningKind::GithubLoginMissing]
    );
    assert!(report.warnings[0].message.contains("gh auth login"));
    assert!(report.warnings[0].message.contains("GH_TOKEN"));

    install(
        &home,
        "gh",
        "[ \"$1 $2\" = 'auth token' ] && echo gho_secret",
    );
    let report = doctor(&client);
    assert_eq!(report.github_login, Some(true));
    assert_eq!(report.warnings, []);
    assert!(!format!("{report:?}").contains("gho_secret"));
}

#[test]
fn doctor_takes_gh_token_for_a_github_login() {
    let home = Home::new();
    let variables = home.variables();
    let _steady = home.start(Options {
        variables: Arc::new(move |name| match name {
            "GH_TOKEN" => Some("gho_secret".into()),
            _ => variables(name),
        }),
        ..options(&home)
    });
    let (client, _) = home.connect();
    add_project(&home, &client);

    assert_eq!(doctor(&client).github_login, Some(true));
}

/// A Steady that finds a systemd user manager, whose `loginctl` says `linger`.
#[cfg(target_os = "linux")]
fn with_user_manager(home: &Home, linger: &str) -> Options {
    let runtime = home.root().join("xdg");
    fs::create_dir_all(runtime.join("systemd")).unwrap();
    fs::write(runtime.join("systemd/private"), "").unwrap();
    // SAFETY: getuid(2) always succeeds and touches no memory.
    let uid = unsafe { libc::getuid() };
    install(
        home,
        "loginctl",
        &format!("[ \"$*\" = 'show-user {uid} --property=Linger --value' ] && echo {linger}"),
    );
    let variables = home.variables();
    Options {
        variables: Arc::new(move |name| match name {
            "XDG_RUNTIME_DIR" => Some(runtime.clone().into()),
            _ => variables(name),
        }),
        ..options(home)
    }
}

#[cfg(target_os = "linux")]
#[test]
fn doctor_warns_loudly_when_lingering_is_off() {
    let home = Home::new();
    let _steady = home.start(with_user_manager(&home, "no"));
    let (client, _) = home.connect();

    let report = doctor(&client);

    assert_eq!(report.lingering, Some(false));
    assert_eq!(warning_kinds(&report), [DoctorWarningKind::LingeringOff]);
    let message = &report.warnings[0].message;
    assert!(message.contains("$XDG_RUNTIME_DIR"), "{message}");
    assert!(
        message.contains("loginctl enable-linger $USER"),
        "{message}"
    );
}

#[cfg(target_os = "linux")]
#[test]
fn doctor_says_nothing_of_lingering_that_is_on() {
    let home = Home::new();
    let _steady = home.start(with_user_manager(&home, "yes"));
    let (client, _) = home.connect();

    let report = doctor(&client);

    assert_eq!(report.lingering, Some(true));
    assert_eq!(report.warnings, []);
}

#[test]
fn steady_doctor_prints_the_report_of_the_running_steady() {
    let home = Home::new();
    home.configure("keep_awake = \"yes\"\n");
    install(&home, "claude", "echo '2.1.348 (Claude Code)'");
    let stopped = steady_doctor(&home);
    assert_eq!(stopped.status.code(), Some(1), "{stopped:?}");
    let stderr = String::from_utf8(stopped.stderr).unwrap();
    assert!(stderr.contains("isn't running"), "{stderr}");
    // It never starts one.
    assert!(!home.paths().socket().exists());

    let _steady = home.start(Options {
        build: build::current(),
        ..options(&home)
    });
    let running = steady_doctor(&home);
    assert_eq!(running.status.code(), Some(0), "{running:?}");
    let stdout = String::from_utf8(running.stdout).unwrap();
    // The warnings come first.
    assert!(stdout.starts_with("WARNING: "), "{stdout}");
    for part in [
        "build",
        "socket",
        "holders: 0",
        "Claude Code: 2.1.348 (tested",
        "expected a boolean",
        "PATH",
        home.paths().database().to_str().unwrap(),
    ] {
        assert!(stdout.contains(part), "no {part:?} in {stdout}");
    }
}

#[test]
fn holders_list_has_each_holder_and_the_orphans_and_holder_kill_signals_one() {
    let home = Home::new();
    let waits = TurnSpec::new().with_action(Action::WaitForInterrupt {
        timeout_ms: Some(60_000),
    });
    let claude = FakeClaude::install(&home, &Scenario::claude().with_turn(waits));
    let _steady = home.start(options(&home));
    let (client, _) = home.connect();
    let thread = Follower::of_a_new_thread(&home);
    thread.send("Go");
    wait_for("the prompt", || claude.was_sent("Go").then_some(()));
    let (socket, orphan_holder) = orphan(&home, "lost-and-found", "/bin/sleep", &["600"]);
    let _end = EndOnDrop(socket.clone());

    let listed = holders(&client);

    assert_eq!(listed.len(), 2, "{listed:?}");
    let [of_thread, found] = &listed[..] else {
        unreachable!()
    };
    assert_eq!(of_thread.kind, Some(HolderKind::Pipe));
    assert_eq!(
        of_thread.owner,
        Some(HolderOwner::Thread {
            thread_id: thread.thread_id.clone()
        })
    );
    assert_eq!(of_thread.state, HolderState::Running);
    let harness_pid = of_thread.child_pid.unwrap();
    assert!(is_alive(harness_pid));
    assert!(
        of_thread
            .command
            .as_ref()
            .unwrap()
            .contains("stead-fake-harness"),
        "{of_thread:?}"
    );
    assert!(of_thread.rss_bytes.unwrap() > 0);
    assert_eq!(found.id, "lost-and-found");
    assert_eq!(found.kind, None);
    assert_eq!(found.owner, None);
    assert_eq!(found.state, HolderState::Orphan);
    let sleep_pid = found.child_pid.unwrap();
    assert_ne!(sleep_pid, orphan_holder);
    assert!(
        found.command.as_ref().unwrap().contains("sleep 600"),
        "{found:?}"
    );
    assert_eq!(doctor(&client).holder_count, 2);

    // An orphan goes with its child.
    assert_eq!(
        kill(&client, "lost-and-found", HolderSignal::Terminate),
        killed()
    );
    wait_for("the end of the orphan", || {
        (!socket.exists() && !is_alive(sleep_pid)).then_some(())
    });
    assert_eq!(holders(&client).len(), 1);
    assert_unknown_holder(kill(&client, "lost-and-found", HolderSignal::Kill));

    // A Harness that is killed fails its Turn, as one that crashed does.
    assert_eq!(kill(&client, &of_thread.id, HolderSignal::Kill), killed());
    let items = thread.wait_for_turns(1);
    assert_eq!(outcomes(&items), [TurnOutcome::Failed]);
    wait_for("the end of the holder", || {
        holders(&client).is_empty().then_some(())
    });
    assert_unknown_holder(kill(&client, &of_thread.id, HolderSignal::Kill));
    assert_unknown_holder(kill(&client, "../../etc", HolderSignal::Kill));
}

#[test]
fn an_orphan_socket_that_nothing_answers_on_is_listed_and_can_be_removed() {
    let home = Home::new();
    let _steady = home.start(options(&home));
    let (client, _) = home.connect();
    let socket = home.root().join("h/stale.sock");
    fs::create_dir_all(socket.parent().unwrap()).unwrap();
    drop(std::os::unix::net::UnixListener::bind(&socket).unwrap());

    let listed = holders(&client);

    assert_eq!(listed.len(), 1, "{listed:?}");
    assert_eq!(listed[0].id, "stale");
    assert_eq!(listed[0].state, HolderState::Orphan);
    assert_eq!(listed[0].child_pid, None);
    assert_eq!(kill(&client, "stale", HolderSignal::Kill), killed());
    assert!(!socket.exists());
}

#[test]
fn steady_doctor_names_the_binary_that_a_profile_does_not_find() {
    let home = Home::new();
    home.configure("[profiles.gone]\nharness = \"pi\"\nbinary_path = \"/nowhere/pi\"\n");
    let _steady = home.start(Options {
        build: build::current(),
        ..options(&home)
    });

    let output = steady_doctor(&home);

    let stdout = String::from_utf8(output.stdout).unwrap();
    assert!(
        stdout.contains("profile gone: missing: /nowhere/pi"),
        "{stdout}"
    );
}

#[test]
fn an_orphan_ends_with_a_child_that_takes_its_time() {
    let home = Home::new();
    let _steady = home.start(options(&home));
    let (client, _) = home.connect();
    let ready = home.root().join("ready");
    let script = format!(
        "trap 'sleep 3; exit' TERM; : > '{}'; while :; do sleep 0.1; done",
        ready.display()
    );
    let (socket, _) = orphan(&home, "slow", "/bin/sh", &["-c", &script]);
    let _end = EndOnDrop(socket.clone());
    wait_for("the trap", || ready.exists().then_some(()));

    assert_eq!(kill(&client, "slow", HolderSignal::Terminate), killed());

    wait_for("the end of the orphan", || (!socket.exists()).then_some(()));
}

/// The `caffeinate` or `systemd-inhibit` on Steady's PATH, which notes each run.
struct FakeInhibitor {
    runs: PathBuf,
}

impl FakeInhibitor {
    const NAME: &str = if cfg!(target_os = "macos") {
        "caffeinate"
    } else {
        "systemd-inhibit"
    };

    /// Installs it in `dir`, which is on Steady's PATH.
    fn install(dir: &Path) -> Self {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let runs = dir.join(format!(
            "inhibitor-{}",
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        // Like the real ones, it runs until Steady ends it.
        let wait = if cfg!(target_os = "macos") {
            "exec sleep 600"
        } else {
            "exec cat >/dev/null"
        };
        write_script(
            &dir.join(Self::NAME),
            &format!(
                "PATH=/usr/bin:/bin\necho \"$$ $*\" >> \"{}\"\n{wait}",
                runs.display()
            ),
        );
        Self { runs }
    }

    /// The pid and the arguments of each run.
    fn runs(&self) -> Vec<(u32, String)> {
        let runs = fs::read_to_string(&self.runs).unwrap_or_default();
        runs.lines()
            .map(|line| {
                let (pid, args) = line.split_once(' ').unwrap();
                (pid.parse().unwrap(), args.to_owned())
            })
            .collect()
    }

    /// Waits until it has run `count` times and the last run is on.
    #[track_caller]
    fn wait_until_held(&self, count: usize) -> u32 {
        wait_for_or(
            || {
                let runs = self.runs();
                let pid = runs.last()?.0;
                (runs.len() == count && is_alive(pid)).then_some(pid)
            },
            || {
                let runs: Vec<_> = self
                    .runs()
                    .into_iter()
                    .map(|(pid, args)| (pid, args, is_alive(pid)))
                    .collect();
                format!(
                    "run {count} of `{}` was never seen on; the runs noted, as (pid, args, alive), \
                     are {runs:?}",
                    Self::NAME
                )
            },
        )
    }

    #[track_caller]
    fn wait_until_released(&self, pid: u32) {
        wait_for("the machine to be let sleep", || {
            (!is_alive(pid)).then_some(())
        });
    }
}

/// The request that the second Turn of [`waiting_claude`] waits on.
const APPROVAL: &str = "approval-1";

/// A Claude whose first Turn lasts until it is interrupted, and whose second lasts until
/// [`APPROVAL`] is allowed, and then ends by itself.
fn waiting_claude(home: &Home) -> FakeClaude {
    let waits = TurnSpec::new().with_action(Action::WaitForInterrupt {
        timeout_ms: Some(60_000),
    });
    let asks = TurnSpec::new().with_action(Action::Approval(ApprovalSpec {
        request_id: Some(APPROVAL.to_owned()),
        tool_use_id: "toolu_1".to_owned(),
        tool_name: "Bash".to_owned(),
        title: None,
        decision_reason: None,
        input: serde_json::json!({ "command": "ls" }),
        permission_suggestions: Vec::new(),
        suppress_always_allow_rule: false,
        auto_mode_unchecked: false,
        options: Vec::new(),
        timeout_ms: Some(60_000),
    }));
    FakeClaude::install(home, &Scenario::claude().with_turn(waits).with_turn(asks))
}

/// Allows [`APPROVAL`], once the Thread's log has it.
fn allow(thread: &Follower) {
    thread.wait_until("the approval", |items| {
        items
            .iter()
            .any(|item| matches!(item.kind, ItemKind::ApprovalRequest { .. }))
    });
    let request = thread.client.request(RequestBody::ApprovalAnswer {
        thread_id: thread.thread_id.clone(),
        request_id: HarnessRequestId::new(APPROVAL),
        option_id: ApprovalOptionId::new("allow"),
        message: None,
    });
    assert_eq!(
        outcome(&thread.client, request),
        Outcome::Result(ResponseBody::ApprovalAnswered)
    );
}

/// Waits until the Harness has `prompt`. The machine is kept awake from when the message is
/// accepted, which can be before there is a holder to interrupt or to clean up after.
fn wait_for_prompt(claude: &FakeClaude, prompt: &str) {
    wait_for("the prompt", || claude.was_sent(prompt).then_some(()));
}

#[test]
fn the_machine_is_kept_awake_while_a_turn_runs() {
    let home = Home::new();
    let claude = waiting_claude(&home);
    let inhibitor = FakeInhibitor::install(home.root());
    home.configure("keep_awake = true\n[titles]\nauto = false\n");
    let _steady = home.start(options(&home));
    let thread = Follower::of_a_new_thread(&home);
    thread::sleep(A_WHILE);
    assert_eq!(inhibitor.runs(), []);

    thread.send("Go");
    let pid = inhibitor.wait_until_held(1);
    let expected = if cfg!(target_os = "macos") {
        format!("-i -w {}", std::process::id())
    } else {
        "--what=idle:sleep --who=Steady --why=An agent is working --mode=block cat".to_owned()
    };
    assert_eq!(inhibitor.runs()[0].1, expected);

    wait_for_prompt(&claude, "Go");
    thread.interrupt();
    inhibitor.wait_until_released(pid);

    // The next Turn takes it again. That one can't end until it is allowed to.
    thread.send("Again");
    let pid = inhibitor.wait_until_held(2);
    allow(&thread);
    let items = thread.wait_for_turns(2);
    assert_eq!(outcomes(&items).last(), Some(&TurnOutcome::Completed));
    inhibitor.wait_until_released(pid);
}

#[test]
fn keep_awake_follows_the_setting_while_a_turn_runs() {
    let home = Home::new();
    let claude = waiting_claude(&home);
    let inhibitor = FakeInhibitor::install(home.root());
    home.configure("keep_awake = false\n");
    let _steady = home.start(options(&home));
    let thread = Follower::of_a_new_thread(&home);
    thread.send("Go");
    wait_for_prompt(&claude, "Go");
    thread::sleep(A_WHILE);
    assert_eq!(inhibitor.runs(), []);

    home.configure("keep_awake = true\n");
    let pid = inhibitor.wait_until_held(1);
    home.configure("keep_awake = false\n");
    inhibitor.wait_until_released(pid);
}

#[test]
fn keep_awake_is_on_by_default_only_on_macos() {
    let home = Home::new();
    let claude = waiting_claude(&home);
    let inhibitor = FakeInhibitor::install(home.root());
    let _steady = home.start(options(&home));
    let thread = Follower::of_a_new_thread(&home);
    thread.send("Go");
    wait_for_prompt(&claude, "Go");
    thread::sleep(A_WHILE);

    assert_eq!(
        inhibitor.runs().len(),
        usize::from(cfg!(target_os = "macos"))
    );
}

#[test]
fn stopping_steady_lets_the_machine_sleep() {
    let home = Home::new();
    let claude = waiting_claude(&home);
    let inhibitor = FakeInhibitor::install(home.root());
    home.configure("keep_awake = true\n");
    let steady = home.start(options(&home));
    let thread = Follower::of_a_new_thread(&home);
    thread.send("Go");
    wait_for_prompt(&claude, "Go");
    let pid = inhibitor.wait_until_held(1);

    drop(steady);

    assert!(!is_alive(pid));
    for socket in home.holder_sockets() {
        end_holder(&socket);
    }
}

/// A Steady process that keeps the machine awake for a Turn, with its inhibitor.
fn kept_awake() -> (Scratch, Follower, FakeInhibitor, u32) {
    let mut scratch = Scratch::new();
    let waits = TurnSpec::new().with_action(Action::WaitForInterrupt {
        timeout_ms: Some(60_000),
    });
    let claude = FakeClaude::install_at(
        &scratch.bin().join("claude"),
        &Scenario::claude().with_turn(waits),
    );
    let inhibitor = FakeInhibitor::install(&scratch.bin());
    let config = scratch.home().join("config");
    fs::create_dir_all(&config).unwrap();
    let settings = format!("keep_awake = true\n{}", common::NO_AUTO_TITLES);
    fs::write(config.join("steady.toml"), settings).unwrap();
    scratch.serve();
    let thread = Follower::of_a_new_thread_on(scratch.connect());
    thread.send("Go");
    wait_for_prompt(&claude, "Go");
    let pid = inhibitor.wait_until_held(1);
    (scratch, thread, inhibitor, pid)
}

#[test]
fn an_upgrade_leaves_one_program_keeping_the_machine_awake() {
    let (scratch, thread, inhibitor, old) = kept_awake();
    let copy = scratch.copy_steady();

    assert_eq!(restart(&scratch.connect(), &copy), restarted());

    // The new Steady has the pid of the old one, which left it nothing to wait for.
    inhibitor.wait_until_released(old);
    let new = inhibitor.wait_until_held(2);
    thread.interrupt();
    inhibitor.wait_until_released(new);
}

/// `caffeinate` watches Steady's pid by itself, which the fake one doesn't.
#[cfg(target_os = "linux")]
#[test]
fn a_steady_that_is_killed_lets_the_machine_sleep() {
    let (mut scratch, _thread, inhibitor, pid) = kept_awake();

    scratch.kill();

    inhibitor.wait_until_released(pid);
}

/// A `claude` that says it has Background work once its Turn starts, ends the Turn, and reports
/// the work done once `done` is there.
fn claude_with_background_work(home: &Home, done: &Path) {
    install(
        home,
        "claude",
        &format!(
            r#"
case "$*" in *--version*) echo '2.1.348 (Claude Code)'; exit ;; esac
session_id=s
prev=""
for arg in "$@"; do
    if [ "$prev" = "--session-id" ]; then session_id="$arg"; fi
    prev="$arg"
done
field() {{ printf '%s' "$line" | sed -n "s/.*\"$1\":\"\([^\"]*\)\".*/\1/p"; }}
while IFS= read -r line; do
    case "$line" in
        *'"type":"control_request"'*)
            printf '{{"type":"control_response","response":{{"subtype":"success","request_id":"%s","response":{{}}}}}}\n' "$(field request_id)"
            ;;
        *'"type":"user"'*)
            uuid=$(field uuid)
            printf '{{"type":"system","subtype":"init","session_id":"%s","claude_code_version":"2.1.348","user_message_uuids":["%s"]}}\n' "$session_id" "$uuid"
            printf '{{"type":"user","uuid":"%s","isReplay":true,"session_id":"%s","message":{{"role":"user","content":[{{"type":"text","text":"echo"}}]}}}}\n' "$uuid" "$session_id"
            printf '{{"type":"system","subtype":"background_tasks_changed","tasks":[{{"task_id":"b1","task_type":"local_bash","description":"sleep"}}]}}\n'
            printf '{{"type":"result","subtype":"success","is_error":false,"num_turns":1,"session_id":"%s","result":"ok"}}\n' "$session_id"
            (
                while kill -0 $$ 2>/dev/null && [ ! -f "{done}" ]; do sleep 0.02; done
                printf '{{"type":"system","subtype":"background_tasks_changed","tasks":[]}}\n'
            ) &
            ;;
    esac
done
"#,
            done = done.display(),
        ),
    );
}

#[test]
fn the_machine_is_kept_awake_while_a_thread_has_background_work() {
    let home = Home::new();
    let done = home.root().join("done");
    claude_with_background_work(&home, &done);
    let inhibitor = FakeInhibitor::install(home.root());
    home.configure("keep_awake = true\n[titles]\nauto = false\n");
    let _steady = home.start(options(&home));
    let thread = Follower::of_a_new_thread(&home);

    thread.send("Go");
    thread.wait_for_turns(1);
    let pid = inhibitor.wait_until_held(1);
    thread::sleep(A_WHILE);
    assert!(is_alive(pid), "the Turn ended, and the work goes on");

    fs::write(&done, "").unwrap();
    inhibitor.wait_until_released(pid);
    for socket in home.holder_sockets() {
        end_holder(&socket);
    }
}
