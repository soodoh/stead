//! The end-to-end harness: the real `stead`, `steady` and `stead-fake-harness` processes.

mod common;

use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::num::NonZeroU16;
use std::path::{Path, PathBuf};
use std::thread;

use common::app_driver::AppDriver;
use common::e2e::{E2e, HolderEvent, HolderExit, PtyHolder, kill};
use common::probe_app::ProbeApp;
use common::{PATIENCE, Scratch, wait_for, write_script};
use serde_json::{Value, json};
use stead_client::ClientEvent;
use stead_fake_harness::{Scenario, SignInSpec, WireProtocol};

fn process_exists(pid: i32) -> bool {
    // SAFETY: signal 0 only checks that the process exists.
    unsafe { libc::kill(pid, 0) == 0 }
}

/// Waits for `pid`, whose parent is init, to be gone and reaped.
fn assert_ends(pid: i32) {
    wait_for(|| (!process_exists(pid)).then_some(()))
        .unwrap_or_else(|| panic!("process {pid} is still running"));
}

#[test]
fn stead_starts_the_real_steady_beside_it_and_teardown_ends_it() {
    let e2e = E2e::new("e2e-stead");
    let first = e2e.stead().args(["thread", "list"]).output().unwrap();
    assert!(first.status.success(), "{first:?}");
    let steady = e2e.steady_pid();
    assert!(process_exists(steady));

    let second = e2e.stead().args(["thread", "list"]).output().unwrap();
    assert!(second.status.success(), "{second:?}");
    assert_eq!(e2e.steady_pid(), steady, "no second Steady started");

    let home = e2e.home();
    drop(e2e);
    assert_ends(steady);
    assert!(!home.exists());
}

#[test]
fn an_app_in_process_survives_a_kill_of_the_real_steady() {
    let e2e = E2e::new("e2e-app");
    let mut driver = AppDriver::new(ProbeApp::new(None), e2e.connect());
    driver.wait_for(|event| matches!(event, ClientEvent::Connected { .. }));
    assert!(driver.screen().contains("connected"), "{}", driver.screen());

    let killed = e2e.steady_pid();
    kill(killed);
    driver.wait_for(|event| matches!(event, ClientEvent::Disconnected));
    assert!(
        driver.screen().contains("reconnecting"),
        "{}",
        driver.screen()
    );
    driver.wait_for(|event| matches!(event, ClientEvent::Connected { .. }));
    assert!(driver.screen().contains("connected"), "{}", driver.screen());
    let restarted = e2e.steady_pid();
    assert_ne!(restarted, killed);

    drop(driver);
    drop(e2e);
    assert_ends(restarted);
}

#[test]
fn claude_on_the_path_is_the_scripted_fake_harness() {
    let e2e = E2e::new("e2e-claude");
    let mut scenario = Scenario::claude();
    scenario.claude_code_version = "9.9.9-scripted".to_owned();
    e2e.script_claude(&scenario);

    let mut command = e2e.command("claude");
    command.args([
        "-p",
        "--output-format=stream-json",
        "--input-format=stream-json",
    ]);
    let mut claude = e2e.spawn(command);
    let initialize = json!({
        "type": "control_request",
        "request_id": "1",
        "request": { "subtype": "initialize" },
    });
    writeln!(claude.stdin.as_mut().unwrap(), "{initialize}").unwrap();
    let mut line = String::new();
    BufReader::new(claude.stdout.as_mut().unwrap())
        .read_line(&mut line)
        .unwrap();
    let frame: Value = serde_json::from_str(&line).unwrap();
    assert_eq!(
        frame["response"]["response"]["claude_code_version"],
        "9.9.9-scripted"
    );

    let pid = i32::try_from(claude.id()).unwrap();
    assert!(process_exists(pid), "claude waits for more input");
    drop(claude);
    assert!(
        !process_exists(pid),
        "a dropped process is killed and reaped"
    );
}

#[test]
fn teardown_ends_a_detached_holder_and_its_claude() {
    let e2e = E2e::new("e2e-hold");
    e2e.script_claude(&Scenario::claude());
    let claude = r#"echo $$ > "$STEAD_HOME/pid" && mv "$STEAD_HOME/pid" "$STEAD_HOME/claude.pid" && exec claude -p"#;
    let output = e2e
        .steady()
        .args(["hold", "--id", "h1", "--", "sh", "-c", claude])
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    let started: Value = serde_json::from_slice(&output.stdout).unwrap();
    let holder = i32::try_from(started["pid"].as_i64().unwrap()).unwrap();
    let claude = wait_for_pid(&e2e.home().join("claude.pid"));
    assert!(process_exists(holder));
    assert!(process_exists(claude));

    drop(e2e);
    assert_ends(holder);
    assert_ends(claude);
}

/// The pid a process writes to the file at `path`.
fn wait_for_pid(path: &Path) -> i32 {
    let pid = wait_for(|| fs::read_to_string(path).ok()).expect("the process writes its pid");
    pid.trim().parse().unwrap()
}

fn missing_binary_message(built: &[&str]) -> String {
    let scratch = Scratch::new("e2e-missing");
    for name in built {
        write_script(&scratch.root.join(name), "#!/bin/sh\n");
    }
    let dir: PathBuf = scratch.root.clone();
    let panic = thread::spawn(move || drop(E2e::with_binaries_in(&dir, "e2e-never")))
        .join()
        .expect_err("a missing binary fails the test");
    *panic.downcast::<String>().unwrap()
}

#[test]
fn a_binary_that_is_not_built_fails_the_test_by_name() {
    let message = missing_binary_message(&["stead"]);
    assert!(message.contains("`steady` is not built"), "{message}");
    assert!(
        message.contains("mise run test -- -p stead-cli"),
        "{message}"
    );

    let message = missing_binary_message(&["stead", "steady"]);
    assert!(
        message.contains("`stead-fake-harness` is not built"),
        "{message}"
    );
}

fn new_parser(rows: u16, columns: u16) -> vt100::Parser {
    vt100::Parser::new(
        NonZeroU16::new(rows).unwrap(),
        NonZeroU16::new(columns).unwrap(),
        1000,
    )
}

fn wait_for_holder_event<T>(
    holder: &mut PtyHolder,
    parser: &mut vt100::Parser,
    mut done: impl FnMut(Option<HolderEvent>, &vt100::Parser) -> Option<T>,
) -> Option<T> {
    wait_for(|| {
        let event = holder.next_event(std::time::Duration::from_millis(200));
        match &event {
            Some(HolderEvent::Snapshot {
                columns,
                rows,
                resync: true,
                bytes,
            }) => {
                *parser = new_parser(*rows, *columns);
                parser.process(bytes);
            }
            Some(HolderEvent::Output(bytes)) => parser.process(bytes),
            Some(HolderEvent::Snapshot { resync: false, .. } | HolderEvent::Exit { .. }) | None => {
            }
        }
        done(event, parser)
    })
}

fn wait_for_holder_text(holder: &mut PtyHolder, parser: &mut vt100::Parser, needle: &str) {
    let found = wait_for_holder_event(holder, parser, |_, parser| {
        parser.screen().contents().contains(needle).then_some(())
    });
    assert!(
        found.is_some(),
        "{needle:?} never appeared on holder screen:\n{}",
        parser.screen().contents()
    );
}

fn wait_for_holder_exit(holder: &mut PtyHolder, parser: &mut vt100::Parser) -> (u64, HolderExit) {
    wait_for_holder_event(holder, parser, |event, _| match event {
        Some(HolderEvent::Exit { seq, status }) => Some((seq, status)),
        _ => None,
    })
    .unwrap_or_else(|| {
        panic!(
            "holder never exited; screen:\n{}",
            parser.screen().contents()
        )
    })
}

#[test]
fn a_pty_holder_serves_snapshot_input_resize_and_reconnect() {
    let e2e = E2e::new("e2e-pty-holder");
    let mut holder = e2e.spawn_pty_holder(
        "pty1",
        80,
        24,
        "sh",
        &[
            "-c",
            "stty size; trap 'stty size' WINCH; echo ready; while :; do if read -r line; then [ -n \"$line\" ] && echo \"echo:$line\"; fi; done",
        ],
    );
    let mut parser = new_parser(24, 80);

    holder.attach();
    wait_for_holder_text(&mut holder, &mut parser, "ready");
    assert!(parser.screen().contents().contains("24 80"));

    holder.resize(100, 30);
    wait_for_holder_text(&mut holder, &mut parser, "30 100");

    // A fresh connection receives a resync snapshot of the resized, still-running Terminal.
    holder.reconnect();
    parser = new_parser(24, 80);
    holder.attach();
    let reattached = wait_for_holder_event(&mut holder, &mut parser, |event, _| {
        matches!(
            event,
            Some(HolderEvent::Snapshot {
                columns: 100,
                rows: 30,
                resync: true,
                ..
            })
        )
        .then_some(())
    });
    assert!(
        reattached.is_some(),
        "reconnect never delivered a 100x30 resync snapshot"
    );
    assert!(
        parser.screen().contents().contains("30 100"),
        "{}",
        parser.screen().contents()
    );
    holder.write_input(b"hello\n");
    wait_for_holder_text(&mut holder, &mut parser, "echo:hello");

    let pid = holder.pid();
    assert!(process_exists(pid));
    drop(e2e);
    assert_ends(pid);
}

#[test]
fn a_sign_in_screen_runs_inside_a_real_pty_holder_and_exits_on_keypress() {
    let e2e = E2e::new("e2e-sign-in");
    let mut default_holder = e2e.spawn_sign_in_holder("si-default", 80, 24, None);
    let mut default_parser = new_parser(24, 80);
    default_holder.attach();
    default_holder.read_from(0);
    let default_spec = SignInSpec::default();
    wait_for_holder_text(
        &mut default_holder,
        &mut default_parser,
        &default_spec.banner,
    );
    default_holder.write_input(b"\n");
    let (seq, status) = wait_for_holder_exit(&mut default_holder, &mut default_parser);
    assert_eq!(status, HolderExit::Code(0));
    assert!(
        default_parser
            .screen()
            .contents()
            .contains(&default_spec.success_message)
    );
    default_holder.acknowledge(seq);
    assert_eq!(default_holder.next_event(PATIENCE), None);

    let mut custom = Scenario::sign_in();
    custom.wire = WireProtocol::SignIn;
    custom.sign_in = SignInSpec {
        banner: "Sign in to Stead Test".to_owned(),
        prompt: "Press Enter> ".to_owned(),
        success_message: "Signed in!".to_owned(),
        exit_code: 3,
    };
    let mut custom_holder = e2e.spawn_sign_in_holder("si-custom", 80, 24, Some(&custom));
    let mut custom_parser = new_parser(24, 80);
    custom_holder.attach();
    custom_holder.read_from(0);
    wait_for_holder_text(
        &mut custom_holder,
        &mut custom_parser,
        "Sign in to Stead Test",
    );
    custom_holder.write_input(b"x\n");
    let (seq, status) = wait_for_holder_exit(&mut custom_holder, &mut custom_parser);
    assert_eq!(status, HolderExit::Code(3));
    assert!(custom_parser.screen().contents().contains("Signed in!"));
    custom_holder.acknowledge(seq);
    assert_eq!(custom_holder.next_event(PATIENCE), None);
}
