//! The operations commands and `stopped_on_request`, end to end: the real `stead` and `steady`.

mod common;

use std::os::unix::net::UnixStream;
use std::process::Output;
use std::thread;
use std::time::Duration;

use common::e2e::{E2e, kill};
use common::pty::Pty;
use common::{PATIENCE, wait_for};
use stead_cli::connect::{Connections, EnvironmentName};
use stead_client::ClientEvent;
use stead_protocol::CloseReason;

/// `C-Space`, the prefix key, and `S`, which starts a Steady that stopped on request.
const START_STEADY: &str = "\0S";
const CTRL_C: &str = "\u{3}";

/// Long enough for `stead` to try to reconnect several times over, which is after two that it
/// would start a Steady that had died.
const SEVERAL_RECONNECTS: Duration = Duration::from_secs(2);

fn text(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).into_owned()
}

fn stead(e2e: &E2e, args: &[&str]) -> Output {
    e2e.stead().args(args).output().unwrap()
}

fn is_running(e2e: &E2e) -> bool {
    // A Steady that is gone may leave its socket file behind.
    UnixStream::connect(e2e.home().join("steady.sock")).is_ok()
}

#[track_caller]
fn next_event(connections: &Connections) -> ClientEvent {
    let event = connections.events().recv_timeout(PATIENCE);
    event.expect("a client event").event
}

#[test]
fn a_requested_stop_is_respected_and_a_kill_is_not() {
    let e2e = E2e::new("ops-stop");
    let connections = e2e.connect();
    connections
        .wait_connected(&EnvironmentName::Local, PATIENCE)
        .unwrap();

    let stopped = stead(&e2e, &["stop"]);
    assert!(stopped.status.success(), "{stopped:?}");
    assert_eq!(
        next_event(&connections),
        ClientEvent::Closed {
            reason: CloseReason::StoppedOnRequest,
        }
    );
    assert_eq!(next_event(&connections), ClientEvent::Disconnected);
    thread::sleep(SEVERAL_RECONNECTS);
    assert!(!is_running(&e2e));

    connections.start_steady();
    let event = next_event(&connections);
    assert!(matches!(event, ClientEvent::Connected { .. }), "{event:?}");
    let started = e2e.steady_pid();

    // A crash says nothing, so this is started again.
    kill(started);
    assert_eq!(next_event(&connections), ClientEvent::Disconnected);
    let event = next_event(&connections);
    assert!(matches!(event, ClientEvent::Connected { .. }), "{event:?}");
    assert_ne!(e2e.steady_pid(), started);
    drop(connections);
}

#[test]
fn the_tui_says_that_steady_stopped_and_starts_it_on_its_key() {
    let e2e = E2e::new("ops-tui");
    let state_dir = e2e.home().join("state");
    std::fs::create_dir_all(&state_dir).unwrap();
    std::fs::write(
        state_dir.join("client-state.json"),
        r#"{"welcome_done":true}"#,
    )
    .unwrap();
    let mut command = e2e.stead();
    command.current_dir(e2e.home());
    let mut pty = Pty::spawn(command, true);
    pty.wait_until_shown("● local");

    let stopped = stead(&e2e, &["stop", "--all", "--yes"]);
    assert!(stopped.status.success(), "{stopped:?}");
    pty.wait_until_shown("Steady stopped on request");
    thread::sleep(SEVERAL_RECONNECTS);
    assert!(!is_running(&e2e));

    pty.send(START_STEADY);
    wait_for(|| is_running(&e2e).then_some(())).expect("Steady is started");
    pty.wait_until_hidden("stopped");
    pty.wait_until_hidden("reconnecting");

    pty.send(CTRL_C);
    pty.send(CTRL_C);
    pty.send(CTRL_C);
    assert!(pty.wait().success());
}

#[test]
fn restart_replaces_the_real_steady_in_place() {
    let e2e = E2e::new("ops-restart");
    let listed = stead(&e2e, &["thread", "list"]);
    assert!(listed.status.success(), "{listed:?}");
    let before = e2e.steady_pid();

    let restarted = stead(&e2e, &["steady", "restart"]);
    assert!(restarted.status.success(), "{restarted:?}");
    let out = text(&restarted.stdout);
    assert!(out.starts_with("Steady restarted: "), "{out}");
    // `execve` keeps the process, and the new Steady logs that it started.
    assert_eq!(e2e.steady_pid(), before);
    let listed = stead(&e2e, &["thread", "list"]);
    assert!(listed.status.success(), "{listed:?}");
}

#[test]
fn doctor_reports_on_the_real_steady_and_no_operations_command_starts_one() {
    let e2e = E2e::new("ops-doctor");
    for (args, code) in [
        (&["doctor"][..], 4),
        (&["steady", "restart"], 4),
        (&["stop"], 0),
        (&["stop", "--all", "--yes"], 0),
        (&["service", "status"], 0),
    ] {
        let output = stead(&e2e, args);
        assert_eq!(output.status.code(), Some(code), "{args:?}: {output:?}");
        assert!(!is_running(&e2e), "{args:?} started Steady");
    }

    let listed = stead(&e2e, &["thread", "list"]);
    assert!(listed.status.success(), "{listed:?}");
    let doctor = stead(&e2e, &["doctor"]);
    assert!(doctor.status.success(), "{doctor:?}");
    let out = text(&doctor.stdout);
    let database = format!("database: {}", e2e.home().join("data").display());
    assert!(out.contains(&database), "{out}");
    assert!(out.contains("settings: ok"), "{out}");
}
