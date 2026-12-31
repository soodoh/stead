//! Integration tests for `steady stop [--all]`, `SIGTERM`/`SIGINT`, `stopped_on_request`
//! close-reason semantics, and `SIGHUP -> SIGTERM -> SIGKILL` holder teardown.

mod common;

use std::fs;
use std::net::TcpStream;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::time::Instant;

use common::claude::FakeClaude;
use common::process::{Scratch, restart, restarted};
use common::{Home, NO_AUTO_TITLES, PATIENCE, next_event, outcome, wait_for, write_script};
use stead_client::{Client, ClientEvent};
use stead_daemon::serve::Options;
use stead_daemon::session::SteadyRequests;
use stead_fake_harness::{Action, Scenario, TurnSpec};
use stead_holder::client::{HolderClient, HolderSpawnRequest, SpawnSpec};
use stead_holder::paths::{HolderId, HolderPaths};
use stead_protocol::codec::{Frame, websocket};
use stead_protocol::request::{Outcome, RequestBody, ResponseBody};
use stead_protocol::terminal::{
    TERMINAL_RECORD_KIND, TerminalEndReason, TerminalId, TerminalOnExit, TerminalOpen,
    TerminalOpenPlacement, TerminalRecord, TerminalState,
};
use stead_protocol::thread::{Thread, ThreadState};
use stead_protocol::thread_log::{InterruptReason, ItemKind, ThreadId, TurnOutcome};
use stead_protocol::{CloseReason, ControlFrame};
use tungstenite::Message;
use tungstenite::client::IntoClientRequest;

fn init_git_repo(dir: &Path) {
    fs::create_dir_all(dir).unwrap();
    let status = Command::new("git")
        .args(["init", "-q"])
        .current_dir(dir)
        .status()
        .unwrap();
    assert!(status.success(), "git init failed");
}

fn configure_scratch(scratch: &Scratch, config: &str) {
    let dir = scratch.home().join("config");
    fs::create_dir_all(&dir).unwrap();
    fs::write(dir.join("steady.toml"), config).unwrap();
}

fn create_project_and_thread(client: &Client, repo: &Path) -> ThreadId {
    let add = client.request(RequestBody::ProjectAdd {
        path: repo.to_string_lossy().into_owned(),
        title: None,
    });
    assert!(matches!(
        outcome(client, add),
        Outcome::Result(ResponseBody::ProjectAdded { .. })
    ));
    let create = client.request(RequestBody::ThreadCreate {
        cwd: repo.to_string_lossy().into_owned(),
        title: Some("stop test".to_owned()),
        options: None,
        workspace: None,
    });
    match outcome(client, create) {
        Outcome::Result(ResponseBody::ThreadCreated { thread }) => thread.id,
        other => panic!("ThreadCreate failed: {other:?}"),
    }
}

fn open_command_terminal(client: &Client, thread_id: &ThreadId, command: &str) -> TerminalId {
    let open = client.request(RequestBody::TerminalOpen(Box::new(TerminalOpen {
        project_id: None,
        thread_id: Some(thread_id.clone()),
        cwd: None,
        command: Some(command.to_owned()),
        on_exit: TerminalOnExit::Keep,
        input_file: None,
        ephemeral: false,
        placement: Some(TerminalOpenPlacement::ConversationPane),
    })));
    match outcome(client, open) {
        Outcome::Result(ResponseBody::TerminalOpened { terminal_id }) => terminal_id,
        other => panic!("TerminalOpen failed: {other:?}"),
    }
}

fn spawn_orphan_holder(scratch: &Scratch, id: &str, program: &Path, args: &[&str]) -> PathBuf {
    let holder_id = HolderId::new(id).unwrap();
    let paths = HolderPaths::from_dirs(&scratch.home(), &scratch.home().join("state"), &holder_id);
    fs::create_dir_all(paths.socket.parent().unwrap()).unwrap();
    fs::create_dir_all(paths.spool.parent().unwrap()).unwrap();
    let mut spawn = SpawnSpec::new(program, &scratch.root);
    spawn.args = args.iter().map(|arg| (*arg).to_owned()).collect();
    let request = HolderSpawnRequest::new(
        env!("CARGO_BIN_EXE_steady"),
        holder_id,
        paths.clone(),
        spawn,
    );
    let (client, _spawned) = HolderClient::spawn(&request).expect("spawn orphan holder");
    client.close();
    paths.socket
}

fn wait_for_closed_then_disconnected(client: &Client, expected: CloseReason) {
    let deadline = Instant::now() + PATIENCE;
    let mut saw_closed = false;
    loop {
        let left = deadline.saturating_duration_since(Instant::now());
        let event = client
            .events()
            .recv_timeout(left)
            .unwrap_or_else(|_| panic!("timed out waiting for Closed({expected:?})/Disconnected"));
        match event {
            ClientEvent::Closed { reason } => {
                assert_eq!(reason, expected);
                saw_closed = true;
            }
            ClientEvent::Disconnected => {
                assert!(
                    saw_closed,
                    "expected ClientEvent::Closed({expected:?}) before Disconnected"
                );
                return;
            }
            _ => {}
        }
    }
}

fn terminal_record(client: &Client, terminal_id: &TerminalId) -> Option<TerminalRecord> {
    let sub = client.subscribe_environment_index();
    let deadline = Instant::now() + PATIENCE;
    loop {
        let left = deadline.saturating_duration_since(Instant::now());
        match client.events().recv_timeout(left) {
            Ok(ClientEvent::EnvironmentIndexSnapshot {
                subscription_id,
                records,
                ..
            }) if subscription_id == sub => {
                client.unsubscribe(sub);
                return records
                    .get(TERMINAL_RECORD_KIND, terminal_id.as_str())
                    .map(|value| serde_json::from_value(value.clone()).unwrap());
            }
            Ok(_) => {}
            Err(_) => panic!("timed out waiting for EnvironmentIndexSnapshot"),
        }
    }
}

fn thread_list(client: &Client) -> Vec<Thread> {
    let req = client.request(RequestBody::ThreadList);
    match outcome(client, req) {
        Outcome::Result(ResponseBody::ThreadList { threads }) => threads,
        other => panic!("ThreadList failed: {other:?}"),
    }
}

fn thread_items(client: &Client, thread_id: &ThreadId) -> Vec<stead_protocol::thread_log::Item> {
    let sub = client.subscribe_thread_log(thread_id.clone(), None);
    let deadline = Instant::now() + PATIENCE;
    loop {
        let left = deadline.saturating_duration_since(Instant::now());
        match client.events().recv_timeout(left) {
            Ok(ClientEvent::ThreadLogSnapshot {
                subscription_id,
                items,
                ..
            }) if subscription_id == sub => {
                client.unsubscribe(sub);
                return items.into_iter().collect();
            }
            Ok(_) => {}
            Err(_) => panic!("timed out waiting for ThreadLogSnapshot"),
        }
    }
}

fn waiting_scenario() -> Scenario {
    let mut scenario = Scenario::claude();
    scenario.turns = vec![TurnSpec {
        actions: vec![Action::WaitForInterrupt {
            timeout_ms: Some(60_000),
        }],
        ..TurnSpec::default()
    }];
    scenario
}

#[test]
fn steady_stop_leaves_holders_running_and_sends_stopped_on_request() {
    let mut scratch = Scratch::new();
    configure_scratch(&scratch, NO_AUTO_TITLES);
    let fake = FakeClaude::install_at(&scratch.bin().join("claude"), &waiting_scenario());
    let repo = scratch.root.join("repo");
    init_git_repo(&repo);

    scratch.serve();
    let client = scratch.connect();
    let thread_id = create_project_and_thread(&client, &repo);
    let send = client.request(RequestBody::ThreadSend {
        thread_id: thread_id.clone(),
        text: "hold on".to_owned(),
        follow_up: None,
        attachments: Vec::new(),
    });
    assert!(matches!(
        outcome(&client, send),
        Outcome::Result(ResponseBody::ThreadSent { .. })
    ));
    wait_for("claude launch", || {
        (!fake.launches().is_empty()).then_some(())
    });
    let _terminal_id = open_command_terminal(&client, &thread_id, "sleep 60");
    let sockets_before = wait_for("two holders", || {
        let sockets = scratch.holder_sockets();
        (sockets.len() == 2).then_some(sockets)
    });

    // Another connected observer must receive stopped_on_request before disconnect.
    let observer = scratch.connect();

    let stopped = scratch.run(&["stop"]);
    assert!(stopped.status.success(), "{stopped:?}");
    let serve_status = scratch.serve.take().unwrap().wait().unwrap();
    assert!(serve_status.success(), "steady serve exited {serve_status}");

    wait_for_closed_then_disconnected(&observer, CloseReason::StoppedOnRequest);
    wait_for_closed_then_disconnected(&client, CloseReason::StoppedOnRequest);

    // Every holder stayed alive and accepts connections after `steady stop`.
    let sockets_after = scratch.holder_sockets();
    assert_eq!(sockets_after.len(), sockets_before.len());
    for socket in &sockets_before {
        UnixStream::connect(socket).expect("holder stayed alive after steady stop");
    }

    // Because `steady stop` waited for lock release, a fresh `steady serve` starts immediately.
    scratch.serve();
    assert_eq!(scratch.holder_sockets().len(), 2);
}

#[test]
fn steady_stop_all_stops_all_holders_and_marks_owned_objects_stopped_by_user() {
    let mut scratch = Scratch::new();
    configure_scratch(&scratch, NO_AUTO_TITLES);
    let fake = FakeClaude::install_at(&scratch.bin().join("claude"), &waiting_scenario());
    let repo = scratch.root.join("repo");
    init_git_repo(&repo);

    scratch.serve();
    let client = scratch.connect();
    let thread_id = create_project_and_thread(&client, &repo);
    let send = client.request(RequestBody::ThreadSend {
        thread_id: thread_id.clone(),
        text: "hold on".to_owned(),
        follow_up: None,
        attachments: Vec::new(),
    });
    assert!(matches!(
        outcome(&client, send),
        Outcome::Result(ResponseBody::ThreadSent { .. })
    ));
    wait_for("claude launch", || {
        (fake.launches().len() == 1 && fake.was_sent("hold on")).then_some(())
    });
    let terminal_id = open_command_terminal(&client, &thread_id, "sleep 60");
    let _orphan = spawn_orphan_holder(
        &scratch,
        "orphan_stop_all",
        Path::new("/bin/sleep"),
        &["60"],
    );
    wait_for("three holders", || {
        (scratch.holder_sockets().len() == 3).then_some(())
    });

    let observer = scratch.connect();

    let stopped = scratch.run(&["stop", "--all"]);
    assert!(stopped.status.success(), "{stopped:?}");
    let serve_status = scratch.serve.take().unwrap().wait().unwrap();
    assert!(serve_status.success(), "steady serve exited {serve_status}");

    wait_for_closed_then_disconnected(&observer, CloseReason::StoppedOnRequest);
    assert_eq!(
        scratch.holder_sockets(),
        Vec::<PathBuf>::new(),
        "every holder (Thread, Terminal, orphan) must be gone after steady stop --all"
    );

    // Restart Steady and inspect owned objects: marked stopped by user, and no auto-resume.
    scratch.serve();
    let fresh = scratch.connect();

    let threads = thread_list(&fresh);
    let thread = threads.iter().find(|t| t.id == thread_id).unwrap();
    assert_eq!(thread.state, ThreadState::Interrupted);
    let items = thread_items(&fresh, &thread_id);
    assert!(
        items.iter().any(|item| matches!(
            item.kind,
            ItemKind::TurnFinished {
                outcome: TurnOutcome::Interrupted {
                    reason: InterruptReason::User
                },
                ..
            }
        )),
        "expected TurnFinished interrupted by user in {items:?}"
    );
    assert_eq!(
        fake.launches().len(),
        1,
        "stopped Thread must not auto-resume on restart"
    );

    let term = terminal_record(&fresh, &terminal_id).expect("non-ephemeral Terminal stays open");
    assert_eq!(
        term.state,
        TerminalState::Ended {
            reason: TerminalEndReason::StoppedByUser
        }
    );
    assert!(term.attachable);
    assert_eq!(term.foreground_program, None);
}

#[test]
fn steady_stop_all_escalates_sighup_sigterm_sigkill() {
    let mut scratch = Scratch::new();
    configure_scratch(&scratch, NO_AUTO_TITLES);
    scratch.serve();

    let term_log = scratch.root.join("trap-hup.log");
    let kill_log = scratch.root.join("trap-hup-term.log");
    let trap_hup = scratch.root.join("trap-hup.sh");
    let trap_hup_term = scratch.root.join("trap-hup-term.sh");

    write_script(
        &trap_hup,
        &format!(
            r#"trap 'echo HUP >> "{log}"' HUP
trap 'echo TERM >> "{log}"; exit 0' TERM
echo READY >> "{log}"
while :; do sleep 1; done"#,
            log = term_log.display()
        ),
    );
    write_script(
        &trap_hup_term,
        &format!(
            r#"trap 'echo HUP >> "{log}"' HUP
trap 'echo TERM >> "{log}"' TERM
echo READY >> "{log}"
while :; do sleep 1; done"#,
            log = kill_log.display()
        ),
    );

    let _h1 = spawn_orphan_holder(&scratch, "escalate_term", &trap_hup, &[]);
    let _h2 = spawn_orphan_holder(&scratch, "escalate_kill", &trap_hup_term, &[]);
    wait_for("both trap scripts ready", || {
        let a = fs::read_to_string(&term_log).unwrap_or_default();
        let b = fs::read_to_string(&kill_log).unwrap_or_default();
        (a.contains("READY") && b.contains("READY")).then_some(())
    });

    let stopped = scratch.run(&["stop", "--all"]);
    assert!(stopped.status.success(), "{stopped:?}");
    let serve_status = scratch.serve.take().unwrap().wait().unwrap();
    assert!(serve_status.success(), "steady serve exited {serve_status}");
    assert_eq!(scratch.holder_sockets(), Vec::<PathBuf>::new());

    let hup_lines: Vec<String> = fs::read_to_string(&term_log)
        .unwrap()
        .lines()
        .map(str::to_owned)
        .collect();
    assert_eq!(hup_lines, vec!["READY", "HUP", "TERM"]);

    let kill_lines: Vec<String> = fs::read_to_string(&kill_log)
        .unwrap()
        .lines()
        .map(str::to_owned)
        .collect();
    assert_eq!(kill_lines, vec!["READY", "HUP", "TERM"]);
}

#[test]
fn sigterm_and_sigint_send_stopped_on_request_and_leave_holders_running() {
    for signal in [libc::SIGTERM, libc::SIGINT] {
        let mut scratch = Scratch::new();
        configure_scratch(&scratch, NO_AUTO_TITLES);
        scratch.serve();
        let holder_sock = spawn_orphan_holder(
            &scratch,
            "signal_survivor",
            Path::new("/bin/sleep"),
            &["60"],
        );
        let client = scratch.connect();
        let pid = scratch.pid();

        // SAFETY: `pid` is the live `steady serve` child owned by `scratch`.
        assert_eq!(unsafe { libc::kill(pid, signal) }, 0);
        let status = scratch.serve.take().unwrap().wait().unwrap();
        assert!(status.success(), "signal {signal} exit status: {status}");

        wait_for_closed_then_disconnected(&client, CloseReason::StoppedOnRequest);
        UnixStream::connect(&holder_sock).expect("holder survived SIGTERM/SIGINT");
    }
}

#[test]
fn kill_9_and_execve_upgrade_never_send_stopped_on_request() {
    let mut scratch = Scratch::new();
    configure_scratch(&scratch, NO_AUTO_TITLES);
    scratch.serve();
    let client = scratch.connect();

    // Crash / kill -9 must emit Disconnected directly, never Closed(StoppedOnRequest).
    scratch.kill();
    assert_eq!(next_event(&client), ClientEvent::Disconnected);

    // Restart and trigger an in-place execve upgrade (`steady_restart`).
    scratch.serve();
    assert!(matches!(next_event(&client), ClientEvent::Connected { .. }));

    let copy = scratch.copy_steady();
    let req = client.request(RequestBody::SteadyRestart {
        path: copy.to_string_lossy().into_owned(),
    });
    let deadline = Instant::now() + PATIENCE;
    let mut saw_disconnect = false;
    loop {
        let left = deadline.saturating_duration_since(Instant::now());
        match client.events().recv_timeout(left).unwrap() {
            ClientEvent::Closed { reason } => {
                panic!("execve upgrade must never send ControlFrame::Close({reason:?})");
            }
            ClientEvent::Disconnected => {
                saw_disconnect = true;
            }
            ClientEvent::Response {
                request_id,
                outcome,
            } if request_id == req => {
                assert!(saw_disconnect, "expected connection drop across execve");
                assert_eq!(outcome, restarted());
                break;
            }
            _ => {}
        }
    }
    // Sanity check helper works too.
    assert_eq!(restart(&client, &copy), restarted());
}

#[test]
fn steady_stop_when_not_running_never_starts_steady_and_all_stops_leftover_holders() {
    let scratch = Scratch::new();
    let output = scratch.run(&["stop"]);
    assert!(output.status.success(), "{output:?}");
    assert!(
        String::from_utf8_lossy(&output.stderr).contains("isn't running"),
        "{output:?}"
    );
    assert!(!scratch.socket().exists());
    assert!(!scratch.home().join("data/steady.db").exists());

    // Offline `steady stop --all` stops orphan holders without starting Steady.
    let orphan = spawn_orphan_holder(&scratch, "offline_orphan", Path::new("/bin/sleep"), &["60"]);
    UnixStream::connect(&orphan).unwrap();
    let output = scratch.run(&["stop", "--all"]);
    assert!(output.status.success(), "{output:?}");
    assert!(!scratch.socket().exists());
    assert_eq!(scratch.holder_sockets(), Vec::<PathBuf>::new());
}

#[test]
fn websocket_client_receives_stopped_on_request_on_steady_stop() {
    let home = Home::new();
    home.configure("listen = \"127.0.0.1:0\"\n");
    let options = Options {
        requests: Arc::new(SteadyRequests),
        ..home.options()
    };
    let steady = home.start(options);
    let address = wait_for("web address", || steady.web_address());

    // Connect a raw WebSocket client to `/ws` and read ServerHello.
    let stream = TcpStream::connect(address).unwrap();
    stream.set_read_timeout(Some(PATIENCE)).unwrap();
    let request = format!("ws://{address}/ws").into_client_request().unwrap();
    let (mut ws, _) = tungstenite::client(request, stream).unwrap();
    let Message::Text(hello_json) = ws.read().unwrap() else {
        panic!("expected server_hello text frame");
    };
    assert!(matches!(
        websocket::decode(websocket::Message::Text(hello_json.to_string())).unwrap(),
        Frame::Control(ControlFrame::ServerHello(_))
    ));

    // Request clean stop over the Unix socket.
    let (local, _) = home.connect();
    let req = local.request(RequestBody::SteadyStop { all: false });
    assert_eq!(
        outcome(&local, req),
        Outcome::Result(ResponseBody::SteadyStopping)
    );
    wait_for_closed_then_disconnected(&local, CloseReason::StoppedOnRequest);

    // The WebSocket client must receive ControlFrame::Close { reason: StoppedOnRequest } before close.
    let Message::Text(close_json) = ws.read().unwrap() else {
        panic!("expected close control frame on WebSocket");
    };
    assert_eq!(
        websocket::decode(websocket::Message::Text(close_json.to_string())).unwrap(),
        Frame::Control(ControlFrame::Close {
            reason: CloseReason::StoppedOnRequest,
        })
    );
    let next = ws.read();
    assert!(
        matches!(next, Ok(Message::Close(_)) | Err(_)),
        "expected WebSocket close after Close frame, got {next:?}"
    );
    drop(steady);
}
