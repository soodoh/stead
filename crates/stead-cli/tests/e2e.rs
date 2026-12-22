//! The end-to-end harness: the real `stead`, `steady` and `stead-fake-harness` processes.

mod common;

use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::thread;
use std::time::{Duration, Instant};

use common::app_driver::AppDriver;
use common::e2e::{E2e, kill};
use common::probe_app::ProbeApp;
use common::{PATIENCE, Scratch, write_script};
use serde_json::{Value, json};
use stead_client::ClientEvent;
use stead_fake_harness::Scenario;

fn process_exists(pid: i32) -> bool {
    // SAFETY: signal 0 only checks that the process exists.
    unsafe { libc::kill(pid, 0) == 0 }
}

/// Waits for `pid`, whose parent is init, to be gone and reaped.
fn assert_ends(pid: i32) {
    let deadline = Instant::now() + PATIENCE;
    while process_exists(pid) {
        assert!(Instant::now() < deadline, "process {pid} is still running");
        thread::sleep(Duration::from_millis(5));
    }
}

#[test]
fn stead_starts_the_real_steady_beside_it_and_teardown_ends_it() {
    let e2e = E2e::new("e2e-stead");
    let first = e2e.stead().output().unwrap();
    assert!(first.status.success(), "{first:?}");
    let steady = e2e.steady_pid();
    assert!(process_exists(steady));

    let second = e2e.stead().output().unwrap();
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
    let deadline = Instant::now() + PATIENCE;
    while !path.exists() {
        assert!(Instant::now() < deadline, "no pid at {}", path.display());
        thread::sleep(Duration::from_millis(5));
    }
    fs::read_to_string(path).unwrap().trim().parse().unwrap()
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
    assert!(message.contains("cargo build --workspace"), "{message}");

    let message = missing_binary_message(&["stead", "steady"]);
    assert!(
        message.contains("`stead-fake-harness` is not built"),
        "{message}"
    );
}
