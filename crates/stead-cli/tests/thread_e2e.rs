//! `stead thread …` end to end: the real `stead`, `steady` and `stead-fake-harness`.

mod common;

use std::io::{BufRead, BufReader};
use std::iter;
use std::process::Command;
use std::sync::mpsc::{self, RecvTimeoutError};
use std::thread;

use common::PATIENCE;
use common::e2e::{E2e, Process};
use serde_json::{Value, json};
use stead_fake_harness::{Action, Scenario, TurnSpec};

/// Runs `stead` with `args`, asserts it exits with `code`, and returns its standard output.
#[track_caller]
fn run(mut command: Command, code: i32) -> String {
    let output = command.output().unwrap();
    assert_eq!(
        output.status.code(),
        Some(code),
        "stdout: {}\nstderr: {}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout).unwrap()
}

fn stead(e2e: &E2e, args: &[&str]) -> Command {
    let mut command = e2e.stead();
    command.args(args).current_dir(e2e.home());
    command
}

fn json_of(output: &str) -> Value {
    serde_json::from_str(output).unwrap_or_else(|error| panic!("{error}: {output:?}"))
}

/// The lines `process` prints. One that doesn't come within [`PATIENCE`] fails the test,
/// where a plain read would hang it.
fn lines(process: &mut Process) -> impl Iterator<Item = String> + use<> {
    let stdout = BufReader::new(process.stdout.take().unwrap());
    let (sender, receiver) = mpsc::channel();
    thread::spawn(move || {
        for line in stdout.lines() {
            if sender.send(line.unwrap()).is_err() {
                return;
            }
        }
    });
    iter::from_fn(move || match receiver.recv_timeout(PATIENCE) {
        Ok(line) => Some(line),
        Err(RecvTimeoutError::Disconnected) => None,
        Err(RecvTimeoutError::Timeout) => panic!("nothing was printed within {PATIENCE:?}"),
    })
}

/// Creates a Thread, and returns its id.
fn new_thread(e2e: &E2e) -> String {
    let thread = json_of(&run(stead(e2e, &["thread", "new", "--json"]), 0));
    thread["id"].as_str().unwrap().to_owned()
}

/// A `stead` command on the Thread in `$STEAD_THREAD`.
fn on(e2e: &E2e, thread: &str, args: &[&str]) -> Command {
    let mut command = stead(e2e, args);
    command.env("STEAD_THREAD", thread);
    command
}

#[test]
fn new_send_wait_and_show_run_a_whole_turn_on_an_auto_started_steady() {
    let e2e = E2e::new("thread-cycle");
    let turn = TurnSpec::new()
        .with_action(Action::thinking(["Hmm."]))
        .with_action(Action::text(["Hello", ", world"]));
    e2e.script_claude(&Scenario::claude().with_turn(turn));

    // Nothing is running: the first command starts Steady.
    let created = json_of(&run(
        stead(&e2e, &["thread", "new", "--title", "Greeting", "--json"]),
        0,
    ));
    let thread = created["id"].as_str().unwrap();
    assert_eq!(created["title"], "Greeting");
    assert_eq!(created["state"], "idle");
    assert_eq!(created["profile"], "claude");
    assert_eq!(
        created["cwd"],
        e2e.home().canonicalize().unwrap().to_str().unwrap()
    );
    let steady = e2e.steady_pid();

    let sent = json_of(&run(
        on(&e2e, thread, &["thread", "send", "Hi", "--wait", "--json"]),
        0,
    ));
    assert_eq!(sent["thread_id"], *thread);
    assert_eq!(sent["outcome"]["type"], "completed");
    assert!(sent["turn_id"].is_string(), "{sent}");

    assert_eq!(
        run(on(&e2e, thread, &["thread", "show"]), 0),
        "user: Hi\nreasoning: Hmm.\nassistant: Hello, world\nturn: completed\n"
    );
    let items = json_of(&run(on(&e2e, thread, &["thread", "show", "--json"]), 0));
    let kinds: Vec<&str> = items
        .as_array()
        .unwrap()
        .iter()
        .map(|item| item["type"].as_str().unwrap())
        .collect();
    assert_eq!(
        kinds,
        [
            "user_message",
            "turn_started",
            "reasoning",
            "assistant_message",
            "context_usage",
            "turn_finished"
        ]
    );
    assert_eq!(items[0]["id"], sent["item_id"]);

    let threads = json_of(&run(stead(&e2e, &["thread", "list", "--json"]), 0));
    assert_eq!(threads, Value::Array(vec![created.clone()]));
    assert_eq!(e2e.steady_pid(), steady, "one Steady served every command");
}

#[test]
fn clients_that_start_steady_at_once_all_succeed() {
    let e2e = E2e::new("thread-race");
    let clients: Vec<_> = (0..2)
        .map(|_| e2e.spawn(stead(&e2e, &["thread", "new", "--quiet"])))
        .collect();
    let mut created: Vec<String> = clients
        .into_iter()
        .map(|mut client| {
            let line = lines(&mut client).next().expect("the new Thread's id");
            let status = client.wait().unwrap();
            assert_eq!(status.code(), Some(0));
            line
        })
        .collect();

    let mut listed: Vec<String> = run(stead(&e2e, &["thread", "list", "--quiet"]), 0)
        .lines()
        .map(str::to_owned)
        .collect();
    created.sort();
    listed.sort();
    assert_eq!(listed, created);
}

#[test]
fn an_interrupted_or_failed_turn_makes_send_wait_exit_1() {
    let e2e = E2e::new("thread-interrupt");
    let waits = TurnSpec::new()
        .with_action(Action::text(["Working"]))
        .with_action(Action::wait_for_interrupt());
    e2e.script_claude(&Scenario::claude().with_turn(waits));
    let thread = new_thread(&e2e);

    // An idle Thread has nothing to interrupt.
    run(on(&e2e, &thread, &["thread", "interrupt"]), 2);

    let mut follow = e2e.spawn(on(&e2e, &thread, &["thread", "show", "--follow", "--json"]));
    let mut waiter = e2e.spawn(on(&e2e, &thread, &["thread", "send", "Go", "--wait"]));
    let working = lines(&mut follow)
        .map(|line| json_of(&line))
        .find(|item| item["text"] == "Working");
    assert!(working.is_some(), "--follow streams the reply");

    assert_eq!(
        run(on(&e2e, &thread, &["thread", "interrupt"]), 0),
        "interrupt requested\n"
    );
    assert_eq!(
        lines(&mut waiter).next().as_deref(),
        Some("interrupted (user)")
    );
    assert_eq!(waiter.wait().unwrap().code(), Some(1));

    // A message sent while the agent works gets its own Turn's outcome.
    let waits = TurnSpec::new()
        .with_action(Action::text(["Busy"]))
        .with_action(Action::wait_for_interrupt());
    let answers = TurnSpec::new().with_action(Action::text(["Later"]));
    e2e.script_claude(&Scenario::claude().with_turn(waits).with_turn(answers));
    let thread = new_thread(&e2e);
    let sent = json_of(&run(
        on(&e2e, &thread, &["thread", "send", "First", "--json"]),
        0,
    ));
    assert_eq!(sent["thread_id"], *thread);
    assert!(sent["item_id"].is_string(), "{sent}");
    let mut follow = e2e.spawn(on(&e2e, &thread, &["thread", "show", "--follow", "--json"]));
    let mut items = lines(&mut follow).map(|line| json_of(&line));
    assert!(items.any(|item| item["text"] == "Busy"));
    let mut waiter = e2e.spawn(on(&e2e, &thread, &["thread", "send", "Second", "--wait"]));
    assert!(items.any(|item| item["text"] == "Second"));

    assert_eq!(
        json_of(&run(
            on(&e2e, &thread, &["thread", "interrupt", "--json"]),
            0
        )),
        json!({ "thread_id": thread })
    );
    assert_eq!(lines(&mut waiter).next().as_deref(), Some("completed"));
    assert_eq!(waiter.wait().unwrap().code(), Some(0));

    // A Harness that dies mid-Turn fails it.
    let dies = TurnSpec::new().with_action(Action::exit(3));
    e2e.script_claude(&Scenario::claude().with_turn(dies));
    let thread = new_thread(&e2e);
    assert_eq!(
        run(on(&e2e, &thread, &["thread", "send", "Go", "--wait"]), 1),
        "failed\n"
    );
}
