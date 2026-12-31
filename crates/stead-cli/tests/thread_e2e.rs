//! `stead thread …` end to end: the real `stead`, `steady` and `stead-fake-harness`.

mod common;

use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::iter;
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::thread;

use common::e2e::{E2e, Process};
use common::{PATIENCE, wait_for};
use serde_json::{Value, json};
use stead_fake_harness::{Action, ApprovalSpec, Scenario, TurnSpec};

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

fn init_git_repo(dir: &Path) {
    fs::create_dir_all(dir).unwrap();
    for args in [
        &["init"][..],
        &["config", "user.email", "test@example.com"],
        &["config", "user.name", "Test"],
        &["commit", "--allow-empty", "-m", "init"],
    ] {
        let status = Command::new("git")
            .args(args)
            .current_dir(dir)
            .status()
            .unwrap();
        assert!(status.success(), "git {args:?} failed");
    }
}

fn run_stdin(mut command: Command, input: &[u8], code: i32) -> String {
    let mut child = command
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child.stdin.take().unwrap().write_all(input).unwrap();
    let output = child.wait_with_output().unwrap();
    assert_eq!(
        output.status.code(),
        Some(code),
        "stdout: {}\nstderr: {}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout).unwrap()
}

#[test]
fn project_thread_options_attach_search_and_delete_work_end_to_end() {
    let e2e = E2e::new("cli-full-e2e");
    e2e.script_claude(
        &Scenario::claude().with_turn(TurnSpec::new().with_action(Action::text(["ok"]))),
    );

    let repo = e2e.home().join("demo");
    init_git_repo(&repo);
    let note = e2e.home().join("note.txt");
    fs::write(&note, b"attached contents").unwrap();

    let added = json_of(&run(
        stead(
            &e2e,
            &["project", "add", "demo", "--title", "Demo", "--json"],
        ),
        0,
    ));
    let project_id = added["id"].as_str().unwrap();
    assert_eq!(added["title"], "Demo");
    let projects = json_of(&run(stead(&e2e, &["project", "list", "--json"]), 0));
    assert_eq!(projects.as_array().unwrap().len(), 1);

    let on_project = |args: &[&str]| {
        let mut cmd = stead(&e2e, args);
        cmd.env("STEAD_PROJECT", project_id);
        cmd
    };
    let renamed = json_of(&run(
        on_project(&["project", "rename", "Demo Two", "--json"]),
        0,
    ));
    assert_eq!(renamed["title"], "Demo Two");

    // `thread new` defaults to $STEAD_PROJECT.
    let created = json_of(&run(
        on_project(&["thread", "new", "--title", "Main", "--json"]),
        0,
    ));
    let thread = created["id"].as_str().unwrap();
    assert_eq!(created["project_id"], project_id);

    // `options` reads offered model options, accepts `ultracode=true`, and refuses invalid ones
    // with 2.
    let opts = json_of(&run(on(&e2e, thread, &["thread", "options", "--json"]), 0));
    assert_eq!(opts["profile"], "claude");
    assert!(
        opts["offered_model_options"]
            .as_array()
            .unwrap()
            .iter()
            .any(|opt| opt["id"] == "ultracode"),
        "{opts}"
    );
    let updated = json_of(&run(
        on(
            &e2e,
            thread,
            &["thread", "options", "--option", "ultracode=true", "--json"],
        ),
        0,
    ));
    assert_eq!(updated["model_options"]["ultracode"], true);

    let effort_err = on(
        &e2e,
        thread,
        &["thread", "options", "--option", "effort=high"],
    )
    .output()
    .unwrap();
    assert_eq!(effort_err.status.code(), Some(2));
    assert!(
        String::from_utf8_lossy(&effort_err.stderr).contains("--effort"),
        "{}",
        String::from_utf8_lossy(&effort_err.stderr)
    );

    let bogus_err = on(&e2e, thread, &["thread", "options", "--option", "bogus=1"])
        .output()
        .unwrap();
    assert_eq!(bogus_err.status.code(), Some(2));
    assert!(
        String::from_utf8_lossy(&bogus_err.stderr).contains("ultracode"),
        "{}",
        String::from_utf8_lossy(&bogus_err.stderr)
    );

    let cleared = json_of(&run(
        on(
            &e2e,
            thread,
            &["thread", "options", "--option", "ultracode=", "--json"],
        ),
        0,
    ));
    assert!(cleared.get("model_options").is_none(), "{cleared}");

    // `send - --attach <file> --wait` reads stdin and uploads the attachment locally.
    let sent = json_of(&run_stdin(
        on(
            &e2e,
            thread,
            &[
                "thread",
                "send",
                "-",
                "--attach",
                note.to_str().unwrap(),
                "--wait",
                "--json",
            ],
        ),
        b"check unique-attach-token",
        0,
    ));
    assert_eq!(sent["outcome"]["type"], "completed");

    let items = json_of(&run(on(&e2e, thread, &["thread", "show", "--json"]), 0));
    let user_msg = items
        .as_array()
        .unwrap()
        .iter()
        .find(|item| item["type"] == "user_message")
        .unwrap();
    assert_eq!(user_msg["attachments"][0]["type"], "content");
    assert_eq!(user_msg["attachments"][0]["name"], "note.txt");

    let waited = json_of(&run(on(&e2e, thread, &["thread", "wait", "--json"]), 0));
    assert_eq!(waited["outcome"]["type"], "completed");

    // Search scoped by $STEAD_PROJECT finds the message.
    let search = json_of(&run(
        on_project(&["thread", "search", "unique-attach-token", "--json"]),
        0,
    ));
    assert_eq!(search["hits"][0]["thread_id"], thread);

    // Pin, archive, list --archived, unarchive, fork, and thread delete.
    run(on(&e2e, thread, &["thread", "pin"]), 0);
    let pinned = json_of(&run(
        on_project(&["thread", "list", "--pinned", "--json"]),
        0,
    ));
    assert_eq!(pinned.as_array().unwrap().len(), 1);
    run(on(&e2e, thread, &["thread", "unpin"]), 0);
    run(on(&e2e, thread, &["thread", "archive"]), 0);
    assert!(
        json_of(&run(on_project(&["thread", "list", "--json"]), 0))
            .as_array()
            .unwrap()
            .is_empty()
    );
    assert_eq!(
        json_of(&run(
            on_project(&["thread", "list", "--archived", "--json"]),
            0
        ))
        .as_array()
        .unwrap()
        .len(),
        1
    );
    run(on(&e2e, thread, &["thread", "unarchive"]), 0);
    let forked = json_of(&run(on(&e2e, thread, &["thread", "fork", "--json"]), 0));
    let fork_id = forked["id"].as_str().unwrap();
    assert_eq!(forked["parent"]["type"], "fork");
    run(on(&e2e, fork_id, &["thread", "delete", "--yes"]), 0);

    // `project remove` refuses without --force while a Thread belongs to it.
    run(on_project(&["project", "remove"]), 2);

    // `project delete` refuses without --yes (exit 2) and succeeds with --yes.
    let refusal = on_project(&["project", "delete"]).output().unwrap();
    assert_eq!(refusal.status.code(), Some(2));
    assert!(
        String::from_utf8_lossy(&refusal.stderr).contains("--yes"),
        "{}",
        String::from_utf8_lossy(&refusal.stderr)
    );
    let deleted = json_of(&run(
        on_project(&["project", "delete", "--yes", "--json"]),
        0,
    ));
    assert_eq!(deleted["deleted"], true);
    assert_eq!(deleted["deleted_threads"], 1);
    assert!(
        json_of(&run(stead(&e2e, &["project", "list", "--json"]), 0))
            .as_array()
            .unwrap()
            .is_empty()
    );
}

#[test]
fn needs_list_and_answer_approval_end_to_end() {
    let e2e = E2e::new("needs-e2e");
    let turn = TurnSpec::new()
        .with_action(Action::Approval(ApprovalSpec {
            request_id: Some("req-e2e".to_owned()),
            tool_use_id: "toolu_e2e".to_owned(),
            tool_name: "Bash".to_owned(),
            title: Some("Run echo".to_owned()),
            decision_reason: Some("Confirm command".to_owned()),
            input: json!({ "command": "echo hi" }),
            permission_suggestions: Vec::new(),
            suppress_always_allow_rule: false,
            auto_mode_unchecked: false,
            options: Vec::new(),
            timeout_ms: None,
        }))
        .with_action(Action::text(["done"]));
    e2e.script_claude(&Scenario::claude().with_turn(turn));
    let thread = new_thread(&e2e);

    let mut waiter = e2e.spawn(on(
        &e2e,
        &thread,
        &["thread", "send", "Go", "--wait", "--json"],
    ));
    let item_id = wait_for(|| {
        let out = stead(&e2e, &["needs", "list", "--json"]).output().unwrap();
        if out.status.code() != Some(0) {
            return None;
        }
        let items: Value = serde_json::from_slice(&out.stdout).ok()?;
        items.as_array()?.iter().find_map(|item| {
            (item["kind"] == "approval" && item["thread_id"] == thread)
                .then(|| item["id"].as_str().unwrap().to_owned())
        })
    })
    .expect("approval appears in `stead needs list`");

    let answered = json_of(&run(
        stead(
            &e2e,
            &[
                "needs",
                "answer",
                &item_id,
                "allow",
                "--reason",
                "looks good",
                "--json",
            ],
        ),
        0,
    ));
    assert_eq!(answered["id"], item_id);
    assert_eq!(answered["option_id"], "allow");

    let line = lines(&mut waiter).next().expect("send --wait finishes");
    assert_eq!(json_of(&line)["outcome"]["type"], "completed");
    assert_eq!(waiter.wait().unwrap().code(), Some(0));
}
