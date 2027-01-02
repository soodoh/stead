//! The `stead thread` commands as processes, against a scripted fake Steady: the requests
//! they send, what they print and how they exit.

mod common;

use std::collections::BTreeMap;
use std::fs;
use std::io::{Read, Write};
use std::process::{Child, Command, Output, Stdio};
use std::sync::{Arc, Mutex};
use std::thread;

use common::fake_steady::a_thread;
use common::{FakeSteady, Scratch, wait_for};
use serde_json::{Value, json};
use stead_cli::build;
use stead_protocol::project::{Project, ProjectId};
use stead_protocol::request::{
    ErrorCode, MAX_MESSAGE_LEN, Outcome, ProfileSwitchTiming, RequestBody, RequestError,
    ResponseBody, RewindMode, SearchItemKind, ThreadSearchHit,
};
use stead_protocol::stream::Stream;
use stead_protocol::thread::{
    AccessLevel, BackgroundWork, BackgroundWorkId, BackgroundWorkKind, ModelOptionValue,
    ThreadOptions, ThreadState, WorkspaceStrategy,
};
use stead_protocol::thread_log::{
    ContentRef, Entry, ItemId, Origin, RewindId, StoredAttachment, ThreadId,
};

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
            .env_remove("STEAD_PROJECT")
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
        world.steady.wait_for_handled_request(|body| {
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
        [RequestBody::thread_send(ThreadId::new(THREAD), "Go on")]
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

#[test]
fn new_supports_project_env_options_workspace_and_send() {
    let world = World::new("thread-new-full");
    world.steady.respond_with(|body, _| match body {
        RequestBody::ProjectList => Some(Outcome::Result(ResponseBody::ProjectList {
            projects: vec![Project {
                id: ProjectId::new("proj-1"),
                path: "/repo/one".to_owned(),
                title: Some("One".to_owned()),
                found_by_root: false,
                missing: false,
                remote_url: None,
            }],
        })),
        RequestBody::ThreadCreate { cwd, title, .. } => {
            Some(Outcome::Result(ResponseBody::ThreadCreated {
                thread: Box::new(a_thread(THREAD, cwd, title.as_deref(), ThreadState::Idle)),
            }))
        }
        RequestBody::ThreadSend { .. } => Some(Outcome::Result(ResponseBody::ThreadSent {
            item_id: ItemId::new("m1"),
            queued: false,
        })),
        _ => None,
    });

    let output = world
        .command(&[
            "thread",
            "new",
            "--profile",
            "claude-fast",
            "--model",
            "opus",
            "--effort",
            "high",
            "--option",
            "fast=true",
            "--option",
            "ultracode=",
            "--workspace",
            "worktree=origin/main",
            "--title",
            "Ship it",
            "--send",
            "Go",
            "--json",
        ])
        .env("STEAD_PROJECT", "proj-1")
        .output()
        .unwrap();
    assert_exit(&output, 0);
    assert_eq!(json_of(&output)["id"], THREAD);
    assert_eq!(json_of(&output)["cwd"], "/repo/one");

    let mut expected_options = BTreeMap::new();
    expected_options.insert(
        "fast".to_owned(),
        Some(ModelOptionValue::Choice("true".to_owned())),
    );
    expected_options.insert("ultracode".to_owned(), None);
    let bodies = world.bodies();
    assert_eq!(
        bodies,
        [
            RequestBody::ProjectList,
            RequestBody::ThreadCreate {
                cwd: "/repo/one".to_owned(),
                title: Some("Ship it".to_owned()),
                options: Some(Box::new(ThreadOptions {
                    profile: Some("claude-fast".to_owned()),
                    model: Some("opus".to_owned()),
                    effort: Some("high".to_owned()),
                    model_options: expected_options,
                    access_level: None,
                    plan_mode: None,
                })),
                workspace: Some(Box::new(WorkspaceStrategy::NewWorktree {
                    base: Some("origin/main".to_owned()),
                    branch: None,
                })),
            },
            RequestBody::thread_send(ThreadId::new(THREAD), "Go"),
        ]
    );

    // Explicit --cwd overrides $STEAD_PROJECT.
    let output = world
        .command(&[
            "thread",
            "new",
            "--cwd",
            "/other",
            "--workspace",
            "checkout",
        ])
        .env("STEAD_PROJECT", "proj-1")
        .output()
        .unwrap();
    assert_exit(&output, 0);
    assert_eq!(
        world.bodies().last().unwrap(),
        &RequestBody::ThreadCreate {
            cwd: "/other".to_owned(),
            title: None,
            options: None,
            workspace: Some(Box::new(WorkspaceStrategy::Checkout)),
        }
    );

    // `--option effort=...` (including padded whitespace) is refused before contacting Steady.
    let before = world.bodies().len();
    for bad in ["effort=high", " effort =high"] {
        let output = world.stead(&["thread", "new", "--option", bad]);
        assert_exit(&output, 2);
        assert!(stderr(&output).contains("--effort"), "{}", stderr(&output));
    }
    assert_eq!(world.bodies().len(), before);

    // Empty base ref in `--workspace worktree=` is refused with exit 2.
    let output = world.stead(&["thread", "new", "--workspace", "worktree="]);
    assert_exit(&output, 2);
    assert_eq!(world.bodies().len(), before);

    // Unknown --project exits 2.
    let output = world.stead(&["thread", "new", "--project", "missing"]);
    assert_exit(&output, 2);
    assert!(stderr(&output).contains("missing"), "{}", stderr(&output));
}

#[test]
fn list_filters_by_project_env_archived_and_pinned() {
    let world = World::new("thread-list-filters");
    let mut t1 = a_thread("t1", "/p1", Some("Active"), ThreadState::Idle);
    t1.project_id = Some(ProjectId::new("p1"));
    let mut t2 = a_thread("t2", "/p1", Some("Pinned"), ThreadState::Idle);
    t2.project_id = Some(ProjectId::new("p1"));
    let mut t3 = a_thread("t3", "/p1", Some("Archived"), ThreadState::Idle);
    t3.project_id = Some(ProjectId::new("p1"));
    let mut t4 = a_thread("t4", "/p2", Some("Other"), ThreadState::Idle);
    t4.project_id = Some(ProjectId::new("p2"));

    world.steady.upsert_index_record(
        "thread",
        "t1",
        json!({ "project_id": "p1", "pinned": false, "archived": false }),
    );
    world.steady.upsert_index_record(
        "thread",
        "t2",
        json!({ "project_id": "p1", "pinned": true, "archived": false }),
    );
    world.steady.upsert_index_record(
        "thread",
        "t3",
        json!({ "project_id": "p1", "pinned": false, "archived": true }),
    );
    world.steady.upsert_index_record(
        "thread",
        "t4",
        json!({ "project_id": "p2", "pinned": true, "archived": false }),
    );
    let listed = vec![t1, t2, t3, t4];
    world.steady.respond_with(move |body, _| {
        (*body == RequestBody::ThreadList).then(|| {
            Outcome::Result(ResponseBody::ThreadList {
                threads: listed.clone(),
            })
        })
    });

    let ids_of = |output: &Output| -> Vec<String> {
        json_of(output)
            .as_array()
            .unwrap()
            .iter()
            .map(|it| it["id"].as_str().unwrap().to_owned())
            .collect()
    };

    // Default hides archived threads.
    let out = world.stead(&["thread", "list", "--json"]);
    assert_exit(&out, 0);
    assert_eq!(ids_of(&out), ["t1", "t2", "t4"]);

    // $STEAD_PROJECT scopes the list.
    let out = world
        .command(&["thread", "list", "--json"])
        .env("STEAD_PROJECT", "p1")
        .output()
        .unwrap();
    assert_exit(&out, 0);
    assert_eq!(ids_of(&out), ["t1", "t2"]);

    // --pinned filters to pinned active threads.
    let out = world
        .command(&["thread", "list", "--pinned", "--json"])
        .env("STEAD_PROJECT", "p1")
        .output()
        .unwrap();
    assert_exit(&out, 0);
    assert_eq!(ids_of(&out), ["t2"]);

    // --archived shows only archived threads.
    let out = world.stead(&["thread", "list", "--project", "p1", "--archived", "--json"]);
    assert_exit(&out, 0);
    assert_eq!(ids_of(&out), ["t3"]);
}

fn rewind_marker(seq: u64, id: &str, target: &str) -> Entry {
    create(
        seq,
        None,
        id,
        json!({
            "type": "rewind",
            "rewind_id": id,
            "target_item_id": target,
        }),
    )
}

fn mark_rewound(seq: u64, item_id: &str, rewind_id: &str) -> Entry {
    patch(
        seq,
        None,
        item_id,
        json!({ "type": "mark_rewound", "rewind_id": rewind_id }),
    )
}

#[test]
fn wait_does_not_hang_after_mid_turn_rewind() {
    // 1. Mid-Turn rewind leaves `TurnStarted(t1)` kept and marks `TurnFinished(t1)` rewound.
    let world = World::new("thread-wait-rewind-idle");
    world.append([
        message(1, "m1", "Go"),
        started(2, "t1"),
        set_turn(3, "t1", "m1"),
        assistant(4, "t1", "a1", "Partial"),
        finished(5, "t1", completed()),
        rewind_marker(6, "rw1", "a1"),
        mark_rewound(7, "t1-finished", "rw1"),
    ]);
    let out = world.stead(&["thread", "wait", "--thread", THREAD, "--json"]);
    assert_exit(&out, 0);
    assert_eq!(json_of(&out), json!({ "thread_id": THREAD, "idle": true }));

    // 2. Rewinding back to a completed Turn's user message keeps `m1` (with `turn_id` set) and
    //    marks the rest of `t1` rewound; `wait` must report idle.
    let world = World::new("thread-wait-rewind-msg");
    world.append([
        message(1, "m1", "Old"),
        started(2, "t1"),
        set_turn(3, "t1", "m1"),
        assistant(4, "t1", "a1", "Reply"),
        finished(5, "t1", completed()),
        rewind_marker(6, "rw1", "m1"),
        mark_rewound(7, "t1-started", "rw1"),
        mark_rewound(8, "a1", "rw1"),
        mark_rewound(9, "t1-finished", "rw1"),
    ]);
    let out = world.stead(&["thread", "wait", "--thread", THREAD, "--json"]);
    assert_exit(&out, 0);
    assert_eq!(json_of(&out), json!({ "thread_id": THREAD, "idle": true }));

    // 3. Rewind into `t1` followed by completed `t2` reports `t2`.
    let world = World::new("thread-wait-rewind-later-turn");
    world.append([
        message(1, "m1", "Go"),
        started(2, "t1"),
        set_turn(3, "t1", "m1"),
        assistant(4, "t1", "a1", "Partial"),
        finished(5, "t1", completed()),
        rewind_marker(6, "rw1", "a1"),
        mark_rewound(7, "t1-finished", "rw1"),
        message(8, "m2", "Again"),
        started(9, "t2"),
        set_turn(10, "t2", "m2"),
        finished(11, "t2", completed()),
    ]);
    let out = world.stead(&["thread", "wait", "--thread", THREAD, "--json"]);
    assert_exit(&out, 0);
    assert_eq!(
        json_of(&out),
        json!({
            "thread_id": THREAD,
            "turn_id": "t2",
            "outcome": { "type": "completed" },
        })
    );

    // 4. Waiting message added after a Rewind marker is still tracked until its Turn finishes.
    let world = World::new("thread-wait-rewind-waiting-msg");
    world.append([
        message(1, "m1", "Go"),
        started(2, "t1"),
        set_turn(3, "t1", "m1"),
        assistant(4, "t1", "a1", "Partial"),
        finished(5, "t1", completed()),
        rewind_marker(6, "rw1", "a1"),
        mark_rewound(7, "t1-finished", "rw1"),
        message(8, "m2", "Retry"),
    ]);
    let child = world
        .command(&["thread", "wait", "--json"])
        .env("STEAD_THREAD", THREAD)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    world
        .steady
        .wait_for_handled_request(|body| matches!(body, RequestBody::Subscribe { .. }));
    world.append([
        started(9, "t2"),
        set_turn(10, "t2", "m2"),
        finished(11, "t2", completed()),
    ]);
    let out = child.wait_with_output().unwrap();
    assert_exit(&out, 0);
    assert_eq!(
        json_of(&out),
        json!({
            "thread_id": THREAD,
            "turn_id": "t2",
            "outcome": { "type": "completed" },
        })
    );
}

#[test]
fn send_stdin_rejects_oversized_and_invalid_utf8_input_without_sending() {
    let world = World::new("thread-send-stdin-limit");

    // Place a 2-byte UTF-8 char across the MAX_MESSAGE_LEN boundary so the size check must run
    // before UTF-8 decoding.
    let mut oversized = vec![b'a'; MAX_MESSAGE_LEN - 1];
    oversized.extend_from_slice("é".as_bytes());
    assert_eq!(oversized.len(), MAX_MESSAGE_LEN + 1);

    let mut child = world
        .command(&["thread", "send", "-", "--thread", THREAD])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut stdin = child.stdin.take().unwrap();
    let writer = thread::spawn(move || {
        // The CLI stops reading after MAX_MESSAGE_LEN + 1 bytes, so broken pipe is expected.
        let _ = stdin.write_all(&oversized);
    });
    let output = child.wait_with_output().unwrap();
    writer.join().unwrap();
    assert_exit(&output, 2);
    let err = stderr(&output);
    assert!(err.contains("2 MiB"), "{err}");
    assert!(!err.contains("UTF-8"), "{err}");
    assert_eq!(world.bodies(), []);

    let mut child = world
        .command(&["thread", "send", "-", "--thread", THREAD])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(&[0xff, 0xfe])
        .unwrap();
    let output = child.wait_with_output().unwrap();
    assert_exit(&output, 2);
    assert!(stderr(&output).contains("UTF-8"), "{}", stderr(&output));
    assert_eq!(world.bodies(), []);
}

#[test]
fn send_reads_stdin_and_uploads_attachments() {
    let world = World::new("thread-send-attach");
    let note = world.scratch.root.join("note.txt");
    fs::write(&note, b"hello attachment").unwrap();

    world.steady.respond_with(|body, _| match body {
        RequestBody::AttachmentUpload { name, bytes } => {
            assert_eq!(name, "note.txt");
            assert_eq!(bytes, b"hello attachment");
            Some(Outcome::Result(ResponseBody::AttachmentUploaded {
                attachment: StoredAttachment {
                    content_ref: ContentRef::new("ref-1"),
                    name: name.clone(),
                    media_type: "text/plain".to_owned(),
                    size: bytes.len() as u64,
                    dimensions: None,
                },
            }))
        }
        RequestBody::ThreadSend { .. } => Some(Outcome::Result(ResponseBody::ThreadSent {
            item_id: ItemId::new("m1"),
            queued: false,
        })),
        _ => None,
    });

    let mut child = world
        .command(&[
            "thread",
            "send",
            "-",
            "--attach",
            note.to_str().unwrap(),
            "--json",
        ])
        .env("STEAD_THREAD", THREAD)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(b"from stdin")
        .unwrap();
    let output = child.wait_with_output().unwrap();
    assert_exit(&output, 0);
    assert_eq!(
        world.bodies(),
        [
            RequestBody::AttachmentUpload {
                name: "note.txt".to_owned(),
                bytes: b"hello attachment".to_vec(),
            },
            RequestBody::ThreadSend {
                thread_id: ThreadId::new(THREAD),
                text: "from stdin".to_owned(),
                follow_up: None,
                attachments: vec![ContentRef::new("ref-1")],
            },
        ]
    );
}

#[test]
fn show_items_limits_snapshot_to_the_tail() {
    let world = World::new("thread-show-items");
    world.append([
        message(1, "m1", "One"),
        message(2, "m2", "Two"),
        message(3, "m3", "Three"),
    ]);

    let out = world.stead(&[
        "thread", "show", "--thread", THREAD, "--items", "2", "--json",
    ]);
    assert_exit(&out, 0);
    let items = json_of(&out);
    let ids: Vec<&str> = items
        .as_array()
        .unwrap()
        .iter()
        .map(|it| it["id"].as_str().unwrap())
        .collect();
    assert_eq!(ids, ["m2", "m3"]);
}

#[test]
fn wait_tracks_open_turn_and_reports_last_finished_or_idle() {
    // 1. Open turn finishes with failure -> exit 1.
    let world = World::new("thread-wait-open");
    world.append([
        message(1, "m1", "Go"),
        started(2, "t1"),
        set_turn(3, "t1", "m1"),
    ]);
    let child = world
        .command(&["thread", "wait", "--json"])
        .env("STEAD_THREAD", THREAD)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    world
        .steady
        .wait_for_handled_request(|body| matches!(body, RequestBody::Subscribe { .. }));
    world.append([finished(4, "t1", failed())]);
    let out = child.wait_with_output().unwrap();
    assert_exit(&out, 1);
    assert_eq!(
        json_of(&out),
        json!({
            "thread_id": THREAD,
            "turn_id": "t1",
            "outcome": { "type": "failed" },
        })
    );

    // 2. Already finished completed turn -> exit 0.
    let world = World::new("thread-wait-done");
    world.append([
        message(1, "m1", "Go"),
        started(2, "t1"),
        set_turn(3, "t1", "m1"),
        finished(4, "t1", completed()),
    ]);
    let out = world.stead(&["thread", "wait", "--thread", THREAD]);
    assert_exit(&out, 0);
    assert_eq!(stdout(&out), "completed\n");

    // 3. Empty log -> idle, exit 0.
    let world = World::new("thread-wait-idle");
    world.append([]);
    let out = world.stead(&["thread", "wait", "--thread", THREAD, "--json"]);
    assert_exit(&out, 0);
    assert_eq!(json_of(&out), json!({ "thread_id": THREAD, "idle": true }));
}

#[test]
fn wait_tracks_unread_steers_written_before_turn_finished() {
    // 1. An unread steer written during `t1` stays waiting after `TurnFinished(t1)` until `t2`.
    let world = World::new("thread-wait-unread-steer");
    world.append([
        message(1, "m1", "First"),
        started(2, "t1"),
        set_turn(3, "t1", "m1"),
        message(4, "m2", "Follow-up steer"),
        finished(5, "t1", completed()),
    ]);
    let child = world
        .command(&["thread", "wait", "--json"])
        .env("STEAD_THREAD", THREAD)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    world
        .steady
        .wait_for_handled_request(|body| matches!(body, RequestBody::Subscribe { .. }));
    world.append([
        started(6, "t2"),
        set_turn(7, "t2", "m2"),
        finished(8, "t2", failed()),
    ]);
    let out = child.wait_with_output().unwrap();
    assert_exit(&out, 1);
    assert_eq!(
        json_of(&out),
        json!({
            "thread_id": THREAD,
            "turn_id": "t2",
            "outcome": { "type": "failed" },
        })
    );

    // 2. When multiple unread steers wait, `wait` tracks the oldest FIFO message (`m2`), not `m3`.
    let world = World::new("thread-wait-unread-steers-fifo");
    world.append([
        message(1, "m1", "First"),
        started(2, "t1"),
        set_turn(3, "t1", "m1"),
        message(4, "m2", "First steer"),
        message(5, "m3", "Second steer"),
        finished(6, "t1", completed()),
    ]);
    let child = world
        .command(&["thread", "wait", "--json"])
        .env("STEAD_THREAD", THREAD)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    world
        .steady
        .wait_for_handled_request(|body| matches!(body, RequestBody::Subscribe { .. }));
    world.append([
        started(7, "t2"),
        set_turn(8, "t2", "m2"),
        finished(9, "t2", completed()),
        started(10, "t3"),
        set_turn(11, "t3", "m3"),
        finished(12, "t3", failed()),
    ]);
    let out = child.wait_with_output().unwrap();
    assert_exit(&out, 0);
    assert_eq!(
        json_of(&out),
        json!({
            "thread_id": THREAD,
            "turn_id": "t2",
            "outcome": { "type": "completed" },
        })
    );
}

#[test]
fn lifecycle_verbs_send_expected_requests_and_use_stead_thread() {
    let world = World::new("thread-lifecycle");
    world.append([
        message(1, "m1", "First"),
        started(2, "t1"),
        set_turn(3, "t1", "m1"),
        finished(4, "t1", completed()),
    ]);
    world.steady.respond_with(|body, _| match body {
        RequestBody::ThreadStop { .. } => Some(Outcome::Result(ResponseBody::ThreadStopRequested)),
        RequestBody::ThreadPin { .. } => Some(Outcome::Result(ResponseBody::ThreadPinned)),
        RequestBody::ThreadUnpin { .. } => Some(Outcome::Result(ResponseBody::ThreadUnpinned)),
        RequestBody::ThreadArchive { .. } => Some(Outcome::Result(ResponseBody::ThreadArchived)),
        RequestBody::ThreadUnarchive { .. } => {
            Some(Outcome::Result(ResponseBody::ThreadUnarchived))
        }
        RequestBody::ThreadRename { .. } => Some(Outcome::Result(ResponseBody::ThreadRenamed)),
        RequestBody::ThreadRegenerateTitle { .. } => Some(Outcome::Result(
            ResponseBody::ThreadTitleRegenerateRequested,
        )),
        RequestBody::ThreadDelete { .. } => Some(Outcome::Result(ResponseBody::ThreadDeleted)),
        RequestBody::ThreadFork { .. } => Some(Outcome::Result(ResponseBody::ThreadForked {
            thread: Box::new(a_thread("fork-1", "/repo", None, ThreadState::Idle)),
        })),
        RequestBody::ThreadRewind { .. } => Some(Outcome::Result(ResponseBody::ThreadRewound {
            rewind_id: RewindId::new("rw-1"),
        })),
        RequestBody::ThreadLink { .. } => Some(Outcome::Result(ResponseBody::ThreadLinked)),
        _ => None,
    });

    let run_env = |args: &[&str]| {
        world
            .command(args)
            .env("STEAD_THREAD", THREAD)
            .output()
            .unwrap()
    };

    assert_exit(&run_env(&["thread", "stop", "--quiet"]), 0);
    assert_exit(&run_env(&["thread", "pin"]), 0);
    assert_exit(&run_env(&["thread", "unpin"]), 0);
    assert_exit(&run_env(&["thread", "archive"]), 0);
    assert_exit(&run_env(&["thread", "unarchive"]), 0);
    assert_exit(&run_env(&["thread", "rename", "New title"]), 0);
    assert_exit(&run_env(&["thread", "title"]), 2);
    assert_exit(&run_env(&["thread", "title", "--regenerate"]), 0);
    assert_exit(&run_env(&["thread", "delete"]), 2);
    assert_exit(&run_env(&["thread", "delete", "--yes"]), 0);
    let forked = run_env(&["thread", "fork", "--json"]);
    assert_exit(&forked, 0);
    assert_eq!(json_of(&forked)["id"], "fork-1");
    let rewound = run_env(&["thread", "rewind", "--to", "m1", "--files", "--json"]);
    assert_exit(&rewound, 0);
    assert_eq!(json_of(&rewound)["rewind_id"], "rw-1");
    assert_eq!(json_of(&rewound)["mode"], "files_too");
    assert_exit(
        &run_env(&["thread", "link", "https://github.com/soodoh/stead/pull/1"]),
        0,
    );

    let tid = ThreadId::new(THREAD);
    let bodies: Vec<_> = world
        .bodies()
        .into_iter()
        .filter(|body| !matches!(body, RequestBody::Subscribe { .. }))
        .collect();
    assert_eq!(
        bodies,
        [
            RequestBody::ThreadStop {
                thread_id: tid.clone()
            },
            RequestBody::ThreadPin {
                thread_id: tid.clone()
            },
            RequestBody::ThreadUnpin {
                thread_id: tid.clone()
            },
            RequestBody::ThreadArchive {
                thread_id: tid.clone()
            },
            RequestBody::ThreadUnarchive {
                thread_id: tid.clone()
            },
            RequestBody::ThreadRename {
                thread_id: tid.clone(),
                title: Some("New title".to_owned()),
            },
            RequestBody::ThreadRegenerateTitle {
                thread_id: tid.clone()
            },
            RequestBody::ThreadDelete {
                thread_id: tid.clone(),
                remove_worktree: false,
            },
            RequestBody::ThreadFork {
                thread_id: tid.clone(),
                item_id: ItemId::new("t1-finished"),
                title: None,
            },
            RequestBody::ThreadRewind {
                thread_id: tid.clone(),
                target_item_id: ItemId::new("m1"),
                mode: RewindMode::FilesToo,
            },
            RequestBody::ThreadLink {
                thread_id: tid,
                url: "https://github.com/soodoh/stead/pull/1".to_owned(),
            },
        ]
    );
}

#[test]
fn options_reads_offered_options_sends_typed_values_and_surfaces_refusals() {
    let world = World::new("thread-options");
    let mut thread = a_thread(THREAD, "/repo", Some("Opts"), ThreadState::Idle);
    thread.model = Some("opus".to_owned());
    thread.effort = Some("high".to_owned());
    thread
        .model_options
        .insert("fast".to_owned(), ModelOptionValue::Switch(true));
    let listed = vec![thread.clone()];
    world.steady.upsert_index_record(
        "thread",
        THREAD,
        json!({
            "offered_model_options": [
                {
                    "id": "fast",
                    "name": "Fast mode",
                    "description": "Faster output; costs more.",
                    "category": "speed",
                    "value": true,
                    "held_back": "cooldown for 30s"
                },
                {
                    "id": "mode",
                    "name": "Mode",
                    "description": "Pick a mode.",
                    "choices": [
                        { "value": "std", "name": "Standard" },
                        { "value": "deep", "name": "Deep" }
                    ],
                    "value": "std"
                }
            ]
        }),
    );
    world.steady.respond_with(move |body, _| match body {
        RequestBody::ThreadList => Some(Outcome::Result(ResponseBody::ThreadList {
            threads: listed.clone(),
        })),
        RequestBody::ThreadSetOptions { options, .. } => {
            if options.model_options.contains_key("bogus") {
                return Some(Outcome::Error(RequestError {
                    code: ErrorCode::UnsupportedOption,
                    message: "Claude doesn't offer the model option `bogus`; the valid ones are `fast` (true or false)".to_owned(),
                    details: None,
                }));
            }
            Some(Outcome::Result(ResponseBody::ThreadOptionsSet {
                thread: Box::new(thread.clone()),
            }))
        }
        _ => None,
    });

    // Plain read output shows current values, description, choices, value in force and held_back.
    let out = world.stead(&["thread", "options", "--thread", THREAD]);
    assert_exit(&out, 0);
    let text = stdout(&out);
    for expected in [
        "profile: claude",
        "model: opus",
        "effort: high",
        "access: full_access",
        "plan: off",
        "fast (Fast mode) = true [held back: cooldown for 30s]",
        "Faster output; costs more.",
        "choices: true, false",
        "mode (Mode) = std",
        "choices: std (Standard), deep (Deep)",
    ] {
        assert!(text.contains(expected), "missing {expected:?} in:\n{text}");
    }

    // JSON read output carries the same data.
    let out = world.stead(&["thread", "options", "--thread", THREAD, "--json"]);
    assert_exit(&out, 0);
    let json = json_of(&out);
    assert_eq!(json["offered_model_options"][0]["id"], "fast");
    assert_eq!(
        json["offered_model_options"][0]["held_back"],
        "cooldown for 30s"
    );
    assert_eq!(
        json["offered_model_options"][1]["choices"][1]["value"],
        "deep"
    );

    // Repeated --option sends values as typed, empty clears.
    let out = world.stead(&[
        "thread",
        "options",
        "--thread",
        THREAD,
        "--profile",
        "claude",
        "--model",
        "sonnet",
        "--effort",
        "low",
        "--option",
        "fast=false",
        "--option",
        "mode=",
        "--access",
        "auto-accept-edits",
        "--plan",
        "on",
        "--json",
    ]);
    assert_exit(&out, 0);
    let mut expected = BTreeMap::new();
    expected.insert(
        "fast".to_owned(),
        Some(ModelOptionValue::Choice("false".to_owned())),
    );
    expected.insert("mode".to_owned(), None);
    let last_set = world
        .bodies()
        .into_iter()
        .rfind(|b| matches!(b, RequestBody::ThreadSetOptions { .. }))
        .unwrap();
    assert_eq!(
        last_set,
        RequestBody::ThreadSetOptions {
            thread_id: ThreadId::new(THREAD),
            options: ThreadOptions {
                profile: Some("claude".to_owned()),
                model: Some("sonnet".to_owned()),
                effort: Some("low".to_owned()),
                model_options: expected,
                access_level: Some(AccessLevel::AutoAcceptEdits),
                plan_mode: Some(true),
            },
            on_background_work: None,
        }
    );

    // `--option effort=...` is refused pointing to `--effort`.
    let out = world.stead(&[
        "thread",
        "options",
        "--thread",
        THREAD,
        "--option",
        "effort=low",
    ]);
    assert_exit(&out, 2);
    assert!(stderr(&out).contains("--effort"), "{}", stderr(&out));

    // Refused option from Steady exits 2 and prints valid ones.
    let out = world.stead(&[
        "thread", "options", "--thread", THREAD, "--option", "bogus=1",
    ]);
    assert_exit(&out, 2);
    assert!(stderr(&out).contains("`fast`"), "{}", stderr(&out));
}

#[test]
fn options_marks_unchecked_chosen_value_separately_from_value_in_force() {
    let world = World::new("thread-options-unchecked");
    let mut thread = a_thread(THREAD, "/repo", None, ThreadState::Idle);
    thread
        .model_options
        .insert("ultracode".to_owned(), ModelOptionValue::Switch(true));
    let listed = vec![thread];
    world.steady.upsert_index_record(
        "thread",
        THREAD,
        json!({
            "offered_model_options": [{
                "id": "ultracode",
                "name": "Ultracode",
                "description": "Runs larger workflows."
            }]
        }),
    );
    world.steady.respond_with(move |body, _| {
        (*body == RequestBody::ThreadList).then(|| {
            Outcome::Result(ResponseBody::ThreadList {
                threads: listed.clone(),
            })
        })
    });

    let out = world.stead(&["thread", "options", "--thread", THREAD]);
    assert_exit(&out, 0);
    assert!(
        stdout(&out).contains("ultracode (Ultracode) = (not checked; chosen: true)"),
        "{}",
        stdout(&out)
    );
}

#[test]
fn new_send_failure_names_the_created_thread() {
    let world = World::new("thread-new-send-fail");
    world.steady.respond_with(|body, _| match body {
        RequestBody::ThreadCreate { cwd, title, .. } => {
            Some(Outcome::Result(ResponseBody::ThreadCreated {
                thread: Box::new(a_thread(THREAD, cwd, title.as_deref(), ThreadState::Idle)),
            }))
        }
        RequestBody::ThreadSend { .. } => Some(Outcome::Error(RequestError {
            code: ErrorCode::InvalidMessage,
            message: "a message can't be blank".to_owned(),
            details: None,
        })),
        _ => None,
    });

    let out = world.stead(&["thread", "new", "--send", "   "]);
    assert_exit(&out, 2);
    let err = stderr(&out);
    assert!(err.contains(THREAD), "{err}");
    assert!(err.contains("a message can't be blank"), "{err}");
}

#[test]
fn search_sends_filters_and_formats_results() {
    let world = World::new("thread-search");
    let hit = ThreadSearchHit {
        thread_id: ThreadId::new(THREAD),
        thread_title: Some("Title".to_owned()),
        project_id: Some(ProjectId::new("p1")),
        archived: false,
        item_id: ItemId::new("m1"),
        scope: None,
        kind: SearchItemKind::AssistantMessage,
        origin: Origin::Live,
        harness: Some("claude".to_owned()),
        snippet: "matching snippet".to_owned(),
    };
    let returned = vec![hit.clone()];
    world.steady.respond_with(move |body, _| {
        matches!(body, RequestBody::ThreadSearch { .. }).then(|| {
            Outcome::Result(ResponseBody::ThreadSearchResults {
                hits: returned.clone(),
                truncated: true,
            })
        })
    });

    let out = world
        .command(&[
            "thread",
            "search",
            "needle",
            "--harness",
            "claude",
            "--kind",
            "assistant-message",
            "--kind",
            "tool-call",
            "--origin",
            "live",
            "--limit",
            "10",
            "--json",
        ])
        .env("STEAD_PROJECT", "p1")
        .output()
        .unwrap();
    assert_exit(&out, 0);
    assert_eq!(
        json_of(&out),
        json!({
            "hits": [serde_json::to_value(&hit).unwrap()],
            "truncated": true,
        })
    );
    assert_eq!(
        world.bodies().last().unwrap(),
        &RequestBody::ThreadSearch {
            query: "needle".to_owned(),
            project_id: Some(ProjectId::new("p1")),
            harness: Some("claude".to_owned()),
            kinds: vec![SearchItemKind::AssistantMessage, SearchItemKind::ToolCall],
            origin: Some(Origin::Live),
            limit: Some(10),
        }
    );

    let out = world.stead(&["thread", "search", "needle"]);
    assert_exit(&out, 0);
    assert_eq!(
        stdout(&out),
        format!("{THREAD}  m1  assistant_message  matching snippet\n(results truncated)\n")
    );
}

/// A Thread on `claude` with Background work, whose switch to another profile Steady refuses
/// without a timing, holds for `when_finished` and applies for `now`.
fn switching_world(name: &str) -> World {
    let world = World::new(name);
    let thread = a_thread(THREAD, "/repo", None, ThreadState::Idle);
    world.steady.respond_with(move |body, _| {
        let RequestBody::ThreadSetOptions {
            options,
            on_background_work,
            ..
        } = body
        else {
            return None;
        };
        let mut thread = thread.clone();
        match on_background_work {
            None => {
                return Some(Outcome::Error(RequestError::background_work_running(
                    "the Thread's Background work would stop; switch now anyway, or when it \
                     finishes",
                    vec![
                        background_work("bg-1", BackgroundWorkKind::Command, "cargo\ntest"),
                        background_work("bg-2", BackgroundWorkKind::Subagent, "Review the diff"),
                    ],
                )));
            }
            Some(ProfileSwitchTiming::Now) => thread.profile = options.profile.clone().unwrap(),
            Some(_) => {}
        }
        Some(Outcome::Result(ResponseBody::ThreadOptionsSet {
            thread: Box::new(thread),
        }))
    });
    world
}

fn background_work(id: &str, kind: BackgroundWorkKind, description: &str) -> BackgroundWork {
    BackgroundWork {
        id: BackgroundWorkId::new(id),
        kind,
        description: description.to_owned(),
        started_at: None,
    }
}

const SWITCH: [&str; 6] = ["thread", "options", "--thread", THREAD, "--profile", "work"];

#[test]
fn options_refused_for_background_work_lists_it_and_names_the_flag() {
    let world = switching_world("thread-options-bg-refused");

    let out = world.stead(&SWITCH);
    assert_exit(&out, 2);
    assert_eq!(stdout(&out), "");
    assert_eq!(
        stderr(&out),
        "stead: the Thread's Background work would stop; switch now anyway, or when it finishes\n  \
         command: cargo test\n  \
         subagent: Review the diff\n\
         Run again with `--on-background-work now` to switch and stop that work, or with \
         `--on-background-work when-finished` to switch once it has finished.\n"
    );
}

#[test]
fn options_on_background_work_now_switches() {
    let world = switching_world("thread-options-bg-now");

    let mut args = SWITCH.to_vec();
    args.extend(["--on-background-work", "now"]);
    let out = world.stead(&args);
    assert_exit(&out, 0);
    assert!(
        stdout(&out).starts_with("profile: work\n"),
        "{}",
        stdout(&out)
    );
    assert_eq!(
        world.bodies(),
        [RequestBody::ThreadSetOptions {
            thread_id: ThreadId::new(THREAD),
            options: ThreadOptions {
                profile: Some("work".to_owned()),
                ..ThreadOptions::default()
            },
            on_background_work: Some(ProfileSwitchTiming::Now),
        }]
    );
}

#[test]
fn options_on_background_work_when_finished_says_that_the_switch_waits() {
    let world = switching_world("thread-options-bg-waits");
    let mut args = SWITCH.to_vec();
    args.extend(["--on-background-work", "when-finished"]);

    let out = world.stead(&args);
    assert_exit(&out, 0);
    assert_eq!(
        stdout(&out),
        "waiting: the switch to profile `work`, with any other options given, applies when the \
         Background work finishes\n"
    );
    assert!(matches!(
        world.bodies().last(),
        Some(RequestBody::ThreadSetOptions {
            on_background_work: Some(ProfileSwitchTiming::WhenFinished),
            ..
        })
    ));

    // With --json it is the Thread as it still is.
    args.push("--json");
    let out = world.stead(&args);
    assert_exit(&out, 0);
    assert_eq!(json_of(&out)["profile"], "claude");
}

#[test]
fn options_on_background_work_needs_a_profile() {
    let world = World::new("thread-options-bg-no-profile");

    let out = world.stead(&[
        "thread",
        "options",
        "--thread",
        THREAD,
        "--on-background-work",
        "now",
    ]);
    assert_exit(&out, 2);
    assert!(stderr(&out).contains("--profile"), "{}", stderr(&out));
    assert_eq!(world.bodies(), []);
}
