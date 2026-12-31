//! The `stead thread` commands as processes, against a scripted fake Steady: the requests
//! they send, what they print and how they exit.

mod common;

use std::io::Read;
use std::process::{Child, Command, Output, Stdio};
use std::sync::{Arc, Mutex};
use std::thread;

use common::fake_steady::a_thread;
use common::{FakeSteady, Scratch, wait_for};
use serde_json::{Value, json};
use stead_cli::build;
use stead_protocol::request::{ErrorCode, Outcome, RequestBody, RequestError, ResponseBody};
use stead_protocol::stream::Stream;
use stead_protocol::thread::ThreadState;
use stead_protocol::thread_log::{Entry, ThreadId};

const THREAD: &str = "01KCRT00000000000000000001";

/// A fake Steady on its own `STEAD_HOME`, with `stead` pointed at it.
struct World {
    steady: FakeSteady,
    scratch: Scratch,
}

impl World {
    fn new(name: &str) -> Self {
        let scratch = Scratch::new(name);
        let steady = FakeSteady::listen(scratch.socket(), build::current());
        Self { steady, scratch }
    }

    fn command(&self, args: &[&str]) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_stead"));
        command
            .args(args)
            .env("STEAD_HOME", self.scratch.home())
            .env_remove("STEAD_THREAD")
            .current_dir(&self.scratch.root);
        command
    }

    fn stead(&self, args: &[&str]) -> Output {
        self.command(args).output().unwrap()
    }

    fn bodies(&self) -> Vec<RequestBody> {
        let requests = self.steady.requests().into_iter();
        requests.map(|request| request.body).collect()
    }
}

fn stdout(output: &Output) -> String {
    String::from_utf8(output.stdout.clone()).unwrap()
}

fn stderr(output: &Output) -> String {
    String::from_utf8_lossy(&output.stderr).into_owned()
}

#[track_caller]
fn assert_exit(output: &Output, code: i32) {
    assert_eq!(
        output.status.code(),
        Some(code),
        "stdout: {}\nstderr: {}",
        stdout(output),
        stderr(output)
    );
}

fn json_of(output: &Output) -> Value {
    serde_json::from_str(&stdout(output)).unwrap()
}

#[test]
fn new_creates_a_thread_in_the_current_directory_and_prints_it() {
    let world = World::new("thread-new");
    world.steady.respond_with(|body, _| match body {
        RequestBody::ThreadCreate { cwd, title, .. } => {
            Some(Outcome::Result(ResponseBody::ThreadCreated {
                thread: Box::new(a_thread(THREAD, cwd, title.as_deref(), ThreadState::Idle)),
            }))
        }
        _ => None,
    });
    let here = world.scratch.root.canonicalize().unwrap();
    let here = here.to_str().unwrap();

    let output = world.stead(&["thread", "new"]);
    assert_exit(&output, 0);
    assert_eq!(stdout(&output), format!("{THREAD}  idle     {here}\n"));

    let output = world.stead(&[
        "thread", "new", "--cwd", "sub", "--title", "Fix it", "--json",
    ]);
    assert_exit(&output, 0);
    assert_eq!(
        json_of(&output),
        json!({
            "id": THREAD,
            "cwd": format!("{here}/sub"),
            "title": "Fix it",
            "state": "idle",
            "profile": "claude",
            "access_level": "full_access",
            "plan_mode": false,
        })
    );

    let output = world.stead(&["thread", "new", "--cwd", "/tmp", "--quiet"]);
    assert_exit(&output, 0);
    assert_eq!(stdout(&output), format!("{THREAD}\n"));
    assert_eq!(
        world.bodies().last().unwrap(),
        &RequestBody::ThreadCreate {
            cwd: "/tmp".to_owned(),
            title: None,
            options: None,
            workspace: None,
        }
    );
}

#[test]
fn list_prints_a_line_per_thread_without_colour_or_a_json_array() {
    let world = World::new("thread-list");
    let threads = vec![
        a_thread(
            "a",
            "/one",
            Some("Two\nlines \u{1b}[31mred"),
            ThreadState::Working,
        ),
        a_thread("b", "/two", None, ThreadState::Idle),
    ];
    let listed = threads.clone();
    world.steady.respond_with(move |body, _| {
        (*body == RequestBody::ThreadList).then(|| {
            Outcome::Result(ResponseBody::ThreadList {
                threads: listed.clone(),
            })
        })
    });

    let output = world.stead(&["thread", "list"]);
    assert_exit(&output, 0);
    assert_eq!(
        stdout(&output),
        "a  working  /one  Two lines red\nb  idle     /two\n"
    );

    let output = world.stead(&["thread", "list", "--json"]);
    assert_exit(&output, 0);
    assert_eq!(json_of(&output), serde_json::to_value(&threads).unwrap());

    let output = world.stead(&["thread", "list", "--quiet"]);
    assert_exit(&output, 0);
    assert_eq!(stdout(&output), "a\nb\n");
}

/// One entry of a Thread log, in its wire shape.
fn entry(seq: u64, turn: Option<&str>, body: Value) -> Entry {
    let mut entry = json!({ "seq": seq, "timestamp": "2026-12-22T00:00:00.000Z", "body": body });
    if let Some(turn) = turn {
        entry["turn_id"] = json!(turn);
    }
    serde_json::from_value(entry).unwrap()
}

/// An entry that creates the item `id`, with `kind`'s fields.
fn create(seq: u64, turn: Option<&str>, id: &str, kind: Value) -> Entry {
    let mut item = json!({ "id": id, "session_index": 0, "origin": "live" });
    item.as_object_mut()
        .unwrap()
        .extend(kind.as_object().unwrap().clone());
    entry(seq, turn, json!({ "type": "create", "item": item }))
}

fn patch(seq: u64, turn: Option<&str>, id: &str, patch: Value) -> Entry {
    let body = json!({ "type": "patch", "item_id": id, "patch": patch });
    entry(seq, turn, body)
}

fn message(seq: u64, id: &str, text: &str) -> Entry {
    let kind = json!({ "type": "user_message", "text": text, "attachments": [] });
    create(seq, None, id, kind)
}

fn started(seq: u64, turn: &str) -> Entry {
    let id = format!("{turn}-started");
    create(seq, Some(turn), &id, json!({ "type": "turn_started" }))
}

fn finished(seq: u64, turn: &str, outcome: Value) -> Entry {
    let id = format!("{turn}-finished");
    let kind = json!({ "type": "turn_finished", "outcome": outcome });
    create(seq, Some(turn), &id, kind)
}

fn assistant(seq: u64, turn: &str, id: &str, text: &str) -> Entry {
    let kind = json!({ "type": "assistant_message", "text": text });
    create(seq, Some(turn), id, kind)
}

/// The Turn takes the message `id`.
fn set_turn(seq: u64, turn: &str, id: &str) -> Entry {
    let set_turn = json!({ "type": "set_turn", "turn_id": turn });
    patch(seq, Some(turn), id, set_turn)
}

fn append_text(seq: u64, turn: &str, id: &str, text: &str) -> Entry {
    let append = json!({ "type": "append_text", "text": text });
    patch(seq, Some(turn), id, append)
}

fn completed() -> Value {
    json!({ "type": "completed" })
}

fn failed() -> Value {
    json!({ "type": "failed" })
}

impl World {
    fn append(&self, entries: impl IntoIterator<Item = Entry>) {
        self.steady
            .append_thread_log(&ThreadId::new(THREAD), entries);
    }

    /// Answers `thread_send` with the message item `m2`.
    fn answer_send(&self) {
        self.steady.respond_with(|body, _| {
            matches!(body, RequestBody::ThreadSend { .. }).then(|| {
                Outcome::Result(ResponseBody::ThreadSent {
                    item_id: serde_json::from_value(json!("m2")).unwrap(),
                    queued: false,
                })
            })
        });
    }

    /// Runs `send --wait`, and once the message has been sent, appends `after` to the log.
    fn send_and_wait(&self, args: &[&str], after: impl IntoIterator<Item = Entry>) -> Output {
        self.answer_send();
        let mut command = self.command(&["thread", "send", "Go", "--wait", "--thread", THREAD]);
        let child = command
            .args(args)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        self.steady
            .wait_for_request(|body| matches!(body, RequestBody::ThreadSend { .. }));
        self.append(after);
        child.wait_with_output().unwrap()
    }
}

#[test]
fn send_wait_reports_the_turn_that_takes_the_message_not_the_one_running() {
    let world = World::new("thread-send-queued");
    // A Turn for an earlier message is running.
    world.append([
        message(1, "m1", "First"),
        started(2, "t1"),
        set_turn(3, "t1", "m1"),
    ]);

    let output = world.send_and_wait(
        &["--json"],
        [
            message(4, "m2", "Go"),
            finished(5, "t1", completed()),
            started(6, "t2"),
            set_turn(7, "t2", "m2"),
            finished(8, "t2", failed()),
        ],
    );

    assert_exit(&output, 1);
    assert_eq!(
        json_of(&output),
        json!({
            "thread_id": THREAD,
            "item_id": "m2",
            "turn_id": "t2",
            "outcome": { "type": "failed" },
        })
    );
}

#[test]
fn send_wait_reports_the_running_turn_that_the_message_steers() {
    let world = World::new("thread-send-steer");
    world.append([
        message(1, "m1", "First"),
        started(2, "t1"),
        set_turn(3, "t1", "m1"),
    ]);

    let output = world.send_and_wait(
        &[],
        [
            message(4, "m2", "Go"),
            set_turn(5, "t1", "m2"),
            finished(6, "t1", completed()),
        ],
    );

    assert_exit(&output, 0);
    assert_eq!(stdout(&output), "completed\n");
}

#[test]
fn send_wait_exits_1_for_a_message_the_harness_never_took() {
    let world = World::new("thread-send-gave-up");
    world.append([]);

    let output = world.send_and_wait(
        &[],
        [
            message(1, "m2", "Go"),
            started(2, "t1"),
            set_turn(3, "t1", "m2"),
            finished(4, "t1", failed()),
        ],
    );

    assert_exit(&output, 1);
    assert_eq!(stdout(&output), "failed\n");
}

#[test]
fn send_wait_reports_its_own_turn_after_steady_gives_up_on_an_earlier_message() {
    let world = World::new("thread-send-after-gave-up");
    world.append([message(1, "m1", "First")]);

    // The Harness died holding the first message. The next process takes the second.
    let lost = json!({ "type": "interrupted", "reason": "holder_lost" });
    let output = world.send_and_wait(
        &["--json"],
        [
            message(2, "m2", "Go"),
            started(3, "t1"),
            set_turn(4, "t1", "m1"),
            finished(5, "t1", lost),
            started(6, "t2"),
            set_turn(7, "t2", "m2"),
            finished(8, "t2", completed()),
        ],
    );

    assert_exit(&output, 0);
    assert_eq!(
        json_of(&output),
        json!({
            "thread_id": THREAD,
            "item_id": "m2",
            "turn_id": "t2",
            "outcome": { "type": "completed" },
        })
    );
}

#[test]
fn send_wait_exits_1_for_a_message_that_was_withdrawn() {
    let world = World::new("thread-send-withdrawn");
    world.append([started(1, "t1")]);
    let withdrawn = json!({ "type": "patch", "item_id": "m2", "patch": { "type": "withdraw" } });
    let withdrawn = entry(3, Some("t1"), withdrawn);
    let output = world.send_and_wait(&[], [message(2, "m2", "Go"), withdrawn]);
    assert_exit(&output, 1);
    assert_eq!(stdout(&output), "withdrawn\n");
}

/// Answers `thread_send` with the queued message `m2`, which is in the Thread's queue.
fn answer_queued(world: &World) {
    world.append([started(1, "t1")]);
    let queue = json!({ "messages": [{ "id": "m2", "text": "Go" }] });
    world
        .steady
        .upsert_index_record("thread_queue", THREAD, queue);
    world.steady.respond_with(|body, _| {
        matches!(body, RequestBody::ThreadSend { .. }).then(|| {
            Outcome::Result(ResponseBody::ThreadSent {
                item_id: serde_json::from_value(json!("m2")).unwrap(),
                queued: true,
            })
        })
    });
}

#[test]
fn send_says_that_a_message_was_queued() {
    let world = World::new("thread-send-queue");
    answer_queued(&world);
    let output = world.stead(&["thread", "send", "Go", "--thread", THREAD]);
    assert_exit(&output, 0);
    assert_eq!(stdout(&output), "queued\n");
    let output = world.stead(&["thread", "send", "Go", "--thread", THREAD, "--json"]);
    assert_eq!(
        json_of(&output),
        json!({ "thread_id": THREAD, "item_id": "m2", "queued": true })
    );
}

#[test]
fn send_wait_follows_a_queued_message_until_its_turn_ends_or_it_is_cancelled() {
    for is_cancelled in [false, true] {
        let world = World::new(if is_cancelled {
            "thread-send-queue-cancelled"
        } else {
            "thread-send-queue-sent"
        });
        answer_queued(&world);
        let mut command = world.command(&["thread", "send", "Go", "--wait", "--thread", THREAD]);
        let child = command
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        // It asks where the message is once it knows that it was queued.
        world.steady.wait_for_request(|body| {
            let index = Stream::EnvironmentIndex { cursor: None };
            matches!(body, RequestBody::Subscribe { stream, .. } if *stream == index)
        });
        let ended = finished(2, "t1", completed());
        if is_cancelled {
            world.append([ended]);
        } else {
            world.append([ended, message(3, "m2", "Go")]);
        }
        world.steady.delete_index_record("thread_queue", THREAD);
        if !is_cancelled {
            world.append([
                started(4, "t2"),
                set_turn(5, "t2", "m2"),
                finished(6, "t2", completed()),
            ]);
        }
        let output = child.wait_with_output().unwrap();
        if is_cancelled {
            assert_exit(&output, 1);
            assert_eq!(stdout(&output), "withdrawn\n");
        } else {
            assert_exit(&output, 0);
            assert_eq!(stdout(&output), "completed\n");
        }
    }
}

#[test]
fn send_without_wait_returns_once_the_message_is_in_the_log() {
    let world = World::new("thread-send");
    world.answer_send();

    let output = world
        .command(&["thread", "send", "Go on"])
        .env("STEAD_THREAD", THREAD)
        .output()
        .unwrap();
    assert_exit(&output, 0);
    assert_eq!(stdout(&output), "sent\n");
    assert_eq!(
        world.bodies(),
        [RequestBody::ThreadSend {
            thread_id: ThreadId::new(THREAD),
            text: "Go on".to_owned(),
            follow_up: None,
            attachments: Vec::new(),
        }]
    );

    // The flag wins over the variable.
    let output = world
        .command(&["thread", "send", "Go", "--thread", "other", "--json"])
        .env("STEAD_THREAD", THREAD)
        .output()
        .unwrap();
    assert_exit(&output, 0);
    assert_eq!(
        json_of(&output),
        json!({ "thread_id": "other", "item_id": "m2" })
    );
}

#[test]
fn interrupt_sends_thread_interrupt_and_a_refusal_exits_2() {
    let world = World::new("thread-interrupt");
    world.steady.respond(
        RequestBody::ThreadInterrupt {
            thread_id: ThreadId::new(THREAD),
        },
        Outcome::Result(ResponseBody::ThreadInterruptRequested),
    );
    world.steady.respond_with(|_, _| {
        Some(Outcome::Error(RequestError {
            code: ErrorCode::ThreadNotWorking,
            message: "the Thread has no Turn to interrupt".to_owned(),
            details: None,
        }))
    });

    let output = world.stead(&["thread", "interrupt", "--thread", THREAD]);
    assert_exit(&output, 0);
    assert_eq!(stdout(&output), "interrupt requested\n");

    let output = world.stead(&["thread", "interrupt", "--thread", THREAD]);
    assert_exit(&output, 2);
    assert_eq!(stdout(&output), "");
    assert_eq!(
        stderr(&output),
        "stead: the Thread has no Turn to interrupt\n"
    );
}

#[test]
fn a_command_on_no_thread_or_an_unknown_one_exits_2() {
    let world = World::new("thread-unknown");
    for verb in [&["send", "Go"][..], &["interrupt"], &["show"]] {
        let output = world.stead(&[&["thread"], verb].concat());
        assert_exit(&output, 2);
        assert!(stderr(&output).contains("--thread"), "{}", stderr(&output));
    }
    assert_eq!(world.bodies(), []);

    for verb in [&["send", "Go", "--wait"][..], &["show"]] {
        let output = world.stead(&[&["thread"], verb, &["--thread", "nope"]].concat());
        assert_exit(&output, 2);
        assert!(!stderr(&output).is_empty());
    }
}

/// A Turn with reasoning, a command and a reply.
fn a_turn() -> Vec<Entry> {
    let tool = json!({
        "type": "tool_call",
        "call_id": "c1",
        "tool_name": "Bash",
        "tool_kind": "command",
        "input": { "command": "ls" },
        "title": "ls",
        "output": "",
        "status": "in_progress",
    });
    vec![
        message(1, "m1", "List\nthe files"),
        started(2, "t1"),
        create(
            3,
            Some("t1"),
            "r1",
            json!({ "type": "reasoning", "text": "Look." }),
        ),
        create(4, Some("t1"), "c1", tool),
        patch(
            5,
            Some("t1"),
            "c1",
            json!({ "type": "append_output", "output": "a\nb\n" }),
        ),
        patch(
            6,
            Some("t1"),
            "c1",
            json!({ "type": "set_status", "status": "completed" }),
        ),
        assistant(7, "t1", "a1", "Two \u{1b}[1mfiles\u{1b}[0m."),
        finished(8, "t1", completed()),
    ]
}

#[test]
fn show_does_not_print_a_message_from_stead_as_the_users() {
    let world = World::new("thread-show-stead");
    world.append(vec![create(
        1,
        None,
        "m1",
        json!({
            "type": "user_message",
            "text": "[Stead] This is an automatic message, not from the user.\n\nGo on.",
            "attachments": [],
            "sender": { "type": "stead", "reasons": [{ "type": "interrupted_turn" }] },
        }),
    )]);
    let output = world.stead(&["thread", "show", "--thread", THREAD]);
    assert_exit(&output, 0);
    assert_eq!(
        stdout(&output),
        "stead: [Stead] This is an automatic message, not from the user.\n\n  Go on.\n"
    );
}

#[test]
fn show_prints_the_folded_items_as_text_or_as_a_json_array() {
    let world = World::new("thread-show");
    world.append(a_turn());

    let output = world.stead(&["thread", "show", "--thread", THREAD]);
    assert_exit(&output, 0);
    assert_eq!(
        stdout(&output),
        "user: List\n  the files\n\
         reasoning: Look.\n\
         tool: ls (completed)\n  a\n  b\n\
         assistant: Two files.\n\
         turn: completed\n"
    );

    let output = world.stead(&["thread", "show", "--thread", THREAD, "--json"]);
    assert_exit(&output, 0);
    let items = json_of(&output);
    let items = items.as_array().unwrap();
    let ids: Vec<&str> = items
        .iter()
        .map(|item| item["id"].as_str().unwrap())
        .collect();
    assert_eq!(ids, ["m1", "t1-started", "r1", "c1", "a1", "t1-finished"]);
    assert_eq!(items[3]["type"], "tool_call");
    assert_eq!(items[3]["output"], "a\nb\n");
    assert_eq!(items[3]["status"], "completed");
    assert_eq!(items[3]["turn_id"], "t1");
}

#[test]
fn show_names_an_item_it_does_not_show_yet() {
    let world = World::new("thread-show-named");
    world.append([create(
        1,
        None,
        "n1",
        json!({ "type": "external_catch_up" }),
    )]);

    let output = world.stead(&["thread", "show", "--thread", THREAD]);
    assert_exit(&output, 0);
    assert_eq!(stdout(&output), "item: external catch up\n");
}

/// A running `show --follow`, and the standard output it has written so far.
struct Following {
    child: Child,
    output: Arc<Mutex<String>>,
}

impl Following {
    fn start(world: &World, args: &[&str]) -> Self {
        let mut command = world.command(&["thread", "show", "--follow", "--thread", THREAD]);
        let mut child = command.args(args).stdout(Stdio::piped()).spawn().unwrap();
        let mut stdout = child.stdout.take().unwrap();
        let output = Arc::new(Mutex::new(String::new()));
        let written = Arc::clone(&output);
        thread::spawn(move || {
            let mut buf = [0; 4096];
            while let Ok(read @ 1..) = stdout.read(&mut buf) {
                let text = String::from_utf8_lossy(&buf[..read]);
                written.lock().unwrap().push_str(&text);
            }
        });
        Self { child, output }
    }

    /// Waits until the output contains `text`, and returns all of it.
    #[track_caller]
    fn wait_for(&self, text: &str) -> String {
        let found = wait_for(|| {
            let output = self.output.lock().unwrap().clone();
            output.contains(text).then_some(output)
        });
        found.unwrap_or_else(|| panic!("no {text:?} in {:?}", self.output.lock().unwrap()))
    }
}

impl Drop for Following {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

#[test]
fn show_follow_streams_what_arrives_after_the_snapshot() {
    let world = World::new("thread-follow");
    world.append([message(1, "m1", "Hi"), started(2, "t1")]);
    let following = Following::start(&world, &[]);
    following.wait_for("user: Hi\n");

    world.append([assistant(3, "t1", "a1", "")]);
    world.append([append_text(4, "t1", "a1", "Hel")]);
    following.wait_for("assistant: Hel");
    world.append([append_text(5, "t1", "a1", "lo")]);
    following.wait_for("assistant: Hello");
    world.append([finished(6, "t1", completed())]);

    assert_eq!(
        following.wait_for("turn: completed\n"),
        "user: Hi\nassistant: Hello\nturn: completed\n"
    );
}

#[test]
fn show_follow_json_prints_an_item_per_line_and_again_when_it_changes() {
    let world = World::new("thread-follow-json");
    world.append([message(1, "m1", "Hi"), started(2, "t1")]);
    let following = Following::start(&world, &["--json"]);
    following.wait_for("t1-started");
    world.append([assistant(3, "t1", "a1", "Hel")]);
    following.wait_for("Hel");
    world.append([append_text(4, "t1", "a1", "lo")]);

    let output = following.wait_for("Hello");
    let lines: Vec<(String, Option<String>)> = output
        .lines()
        .map(|line| {
            let item: Value = serde_json::from_str(line).unwrap();
            let text = item["text"].as_str().map(str::to_owned);
            (item["id"].as_str().unwrap().to_owned(), text)
        })
        .collect();
    let line = |id: &str, text: Option<&str>| (id.to_owned(), text.map(str::to_owned));
    assert_eq!(
        lines,
        [
            line("m1", Some("Hi")),
            line("t1-started", None),
            line("a1", Some("Hel")),
            line("a1", Some("Hello")),
        ]
    );
}

#[test]
fn show_follow_ends_when_the_thread_is_gone_after_a_reconnect() {
    let world = World::new("thread-follow-gone");
    world.append([message(1, "m1", "Hi")]);
    let mut following = Following::start(&world, &[]);
    following.wait_for("user: Hi\n");

    world.steady.remove_thread_log(&ThreadId::new(THREAD));
    world.steady.disconnect_clients();

    let status = wait_for(|| following.child.try_wait().unwrap()).expect("--follow ends");
    assert_eq!(status.code(), Some(2));
}
