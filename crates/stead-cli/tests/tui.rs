//! A Thread's View in `stead`'s TUI against the scripted fake Steady: what the screen shows, and
//! which requests go out. Its Environment index is empty, as a Steady without Projects has it.

mod common;

use common::app_driver::{AppDriver, SteadTui, assert_app_snapshots};
use common::fake_steady::{self, FakeSteady};
use ratatui::crossterm::event::{
    KeyCode, KeyEvent, KeyEventKind, KeyModifiers, MouseEvent, MouseEventKind,
};
use ratatui::layout::Size;
use serde_json::{Value, json};
use stead_cli::app::Exit;
use stead_client::ClientEvent;
use stead_protocol::handshake::RejectReason;
use stead_protocol::request::{ErrorCode, Outcome, RequestBody, RequestError, ResponseBody};
use stead_protocol::thread::{Thread, ThreadState};
use stead_protocol::thread_log::{Entry, ItemId, ThreadId};

const CWD: &str = "/work/stead";
const THREAD: &str = "01KCRT00000000000000000001";
const TURN: &str = "01KCRT000000000000000TVRN1";

/// An idle Thread.
fn a_thread(id: &str, cwd: &str, title: Option<&str>) -> Thread {
    fake_steady::a_thread(id, cwd, title, ThreadState::Idle)
}

/// Answers `thread_list` with `threads`, and accepts every message and interrupt.
fn answer(steady: &FakeSteady, threads: Vec<Thread>) {
    steady.respond_with(move |body, _| {
        let result = match body {
            RequestBody::ThreadList => ResponseBody::ThreadList {
                threads: threads.clone(),
            },
            RequestBody::ThreadSend { .. } => ResponseBody::ThreadSent {
                item_id: ItemId::new("sent"),
            },
            RequestBody::ThreadInterrupt { .. } => ResponseBody::ThreadInterruptRequested,
            _ => return None,
        };
        Some(Outcome::Result(result))
    });
}

fn refuse(steady: &FakeSteady, code: ErrorCode, message: &str, refused: fn(&RequestBody) -> bool) {
    let error = RequestError {
        code,
        message: message.to_owned(),
    };
    steady.respond_with(move |body, _| refused(body).then(|| Outcome::Error(error.clone())));
}

/// A Thread log being written, which numbers its entries.
struct Log<'a> {
    steady: &'a FakeSteady,
    seq: u64,
}

impl<'a> Log<'a> {
    fn new(steady: &'a FakeSteady) -> Self {
        let log = Self { steady, seq: 0 };
        steady.append_thread_log(&ThreadId::new(THREAD), []);
        log
    }

    /// Appends an entry with this body for each of `bodies`. All but the user's messages are
    /// in the same Turn: a message is sent before its Turn is known.
    fn append(&mut self, bodies: impl IntoIterator<Item = Value>) {
        let entries: Vec<Entry> = bodies
            .into_iter()
            .map(|body| {
                self.seq += 1;
                let is_message = body["item"]["type"] == "user_message";
                serde_json::from_value(json!({
                    "seq": self.seq,
                    "timestamp": "2026-12-22T10:00:00.000Z",
                    "turn_id": (!is_message).then_some(TURN),
                    "body": body,
                }))
                .unwrap()
            })
            .collect();
        let thread = ThreadId::new(THREAD);
        self.steady.append_thread_log(&thread, entries);
    }

    /// Appends entries, and feeds them to the app.
    fn stream(
        &mut self,
        driver: &mut AppDriver<SteadTui>,
        bodies: impl IntoIterator<Item = Value>,
    ) {
        self.append(bodies);
        let last = self.seq;
        driver.wait_for(
            |event| matches!(event, ClientEvent::ThreadLogEntry { cursor, .. } if cursor.seq == last),
        );
    }
}

/// The body of an entry that creates an item with these kind-specific fields.
fn create(id: &str, mut kind: Value) -> Value {
    let item = kind.as_object_mut().unwrap();
    item.insert("id".to_owned(), id.into());
    item.insert("session_index".to_owned(), 0.into());
    item.insert("origin".to_owned(), "live".into());
    json!({ "type": "create", "item": kind })
}

fn patch(id: &str, patch: Value) -> Value {
    json!({ "type": "patch", "item_id": id, "patch": patch })
}

fn user(id: &str, text: &str) -> Value {
    let kind = json!({ "type": "user_message", "text": text, "attachments": [] });
    create(id, kind)
}

/// The Turn takes the message.
fn set_turn(id: &str) -> Value {
    patch(id, json!({ "type": "set_turn", "turn_id": TURN }))
}

fn started() -> Value {
    create("started", json!({ "type": "turn_started" }))
}

fn finished(id: &str, outcome: Value) -> Value {
    create(id, json!({ "type": "turn_finished", "outcome": outcome }))
}

fn completed(id: &str) -> Value {
    finished(id, json!({ "type": "completed" }))
}

fn text(id: &str, kind: &str, text: &str) -> Value {
    create(id, json!({ "type": kind, "text": text }))
}

fn append_text(id: &str, text: &str) -> Value {
    patch(id, json!({ "type": "append_text", "text": text }))
}

fn tool(id: &str, title: &str, status: &str) -> Value {
    let kind = json!({
        "type": "tool_call",
        "call_id": id,
        "tool_name": "Bash",
        "tool_kind": "command",
        "input": {},
        "title": title,
        "output": "",
        "status": status,
    });
    create(id, kind)
}

fn append_output(id: &str, output: &str) -> Value {
    patch(id, json!({ "type": "append_output", "output": output }))
}

fn set_status(id: &str, status: &str) -> Value {
    patch(id, json!({ "type": "set_status", "status": status }))
}

fn is_snapshot(event: &ClientEvent) -> bool {
    matches!(event, ClientEvent::ThreadLogSnapshot { .. })
}

fn is_response(event: &ClientEvent) -> bool {
    matches!(event, ClientEvent::Response { .. })
}

/// The TUI with the Thread open, whose log so far is what was appended before.
fn open(steady: &FakeSteady) -> AppDriver<SteadTui> {
    answer(steady, vec![a_thread(THREAD, CWD, Some("Fix the build"))]);
    let mut driver = AppDriver::new(SteadTui::new(CWD), steady.client());
    driver.wait_for(is_snapshot);
    driver
}

fn type_text(driver: &mut AppDriver<SteadTui>, text: &str) {
    for typed in text.chars() {
        driver.key(KeyCode::Char(typed));
    }
}

fn control(key: char) -> KeyEvent {
    KeyEvent::new(KeyCode::Char(key), KeyModifiers::CONTROL)
}

fn wheel(kind: MouseEventKind) -> MouseEvent {
    MouseEvent {
        kind,
        column: 0,
        row: 0,
        modifiers: KeyModifiers::NONE,
    }
}

#[track_caller]
fn assert_shows(driver: &AppDriver<SteadTui>, text: &str) {
    let screen = driver.screen();
    assert!(screen.contains(text), "no {text:?} in:\n{screen}");
}

#[track_caller]
fn assert_hides(driver: &AppDriver<SteadTui>, text: &str) {
    let screen = driver.screen();
    assert!(!screen.contains(text), "{text:?} is in:\n{screen}");
}

/// The bodies of the requests received, without the subscription.
fn asked(steady: &FakeSteady) -> Vec<RequestBody> {
    let requests = steady.requests().into_iter().map(|request| request.body);
    requests
        .filter(|body| !matches!(body, RequestBody::Subscribe { .. }))
        .collect()
}

fn send(text: &str) -> RequestBody {
    RequestBody::ThreadSend {
        thread_id: ThreadId::new(THREAD),
        text: text.to_owned(),
    }
}

fn interrupt() -> RequestBody {
    RequestBody::ThreadInterrupt {
        thread_id: ThreadId::new(THREAD),
    }
}

#[test]
fn it_opens_the_newest_thread_of_the_current_directory() {
    let steady = FakeSteady::new();
    let threads = vec![
        a_thread("oldest", CWD, None),
        a_thread(THREAD, CWD, Some("Fix the build")),
        a_thread("elsewhere", "/work", None),
        a_thread("below", "/work/stead/crates", None),
    ];
    answer(&steady, threads);
    Log::new(&steady).append([
        user("hello", "Hello"),
        started(),
        set_turn("hello"),
        completed("f1"),
    ]);

    let mut driver = AppDriver::new(SteadTui::new(CWD), steady.client());
    assert_shows(&driver, "connecting · opening");
    driver.wait_for(is_snapshot);
    assert_shows(&driver, "› Hello");
    assert_shows(&driver, "connected · idle");
    assert_shows(&driver, " stead / Fix the build ");
    assert_eq!(asked(&steady), [RequestBody::ThreadList]);
}

#[test]
fn it_creates_a_thread_when_the_current_directory_has_none() {
    let steady = FakeSteady::new();
    answer(&steady, vec![a_thread("elsewhere", "/work", None)]);
    let create = RequestBody::ThreadCreate {
        cwd: CWD.to_owned(),
        title: None,
    };
    let created = ResponseBody::ThreadCreated {
        thread: a_thread(THREAD, CWD, None),
    };
    steady.respond(create.clone(), Outcome::Result(created));
    Log::new(&steady);

    let mut driver = AppDriver::new(SteadTui::new(CWD), steady.client());
    driver.wait_for(is_snapshot);
    assert_shows(&driver, "connected · idle");
    assert_shows(&driver, " stead / New thread ");
    assert_eq!(asked(&steady), [RequestBody::ThreadList, create]);

    // A reconnect opens nothing again.
    steady.disconnect_clients();
    driver.wait_for(|event| matches!(event, ClientEvent::Subscribed { .. }));
    assert_eq!(asked(&steady).len(), 2);
}

#[test]
fn a_streaming_turn_renders_every_kind_of_item() {
    let steady = FakeSteady::new();
    let mut log = Log::new(&steady);
    log.append([
        user("m1", "Why does the build fail?\nPlease fix it."),
        started(),
        set_turn("m1"),
        text("r1", "reasoning", "The user wants a green build. "),
        append_text("r1", "I should run it first.\nThen read the error it prints, and look for what changed."),
        text("a1", "assistant_message", "I'll run the build"),
        append_text("a1", " to see what is wrong with it. That takes a moment, because it compiles every crate in the workspace.\n\n  - then I'll fix it"),
        tool("t1", "cargo build", "in_progress"),
        append_output("t1", "error[E0425]: cannot find value `x`\n"),
        set_status("t1", "failed"),
        tool("t2", "Read crates/stead-cli/src/lib.rs", "completed"),
        create("p1", json!({ "type": "todo_list", "todos": [] })),
        create("u1", json!({ "type": "recipe", "steps": ["one", "two"] })),
    ]);
    let mut driver = open(&steady);
    log.stream(
        &mut driver,
        [
            tool("t3", "cargo test --workspace", "in_progress"),
            append_output("t3", "line 1\nline 2\nline 3\nline 4\nline 5\n"),
            append_output("t3", "\u{1b}[32mline 6\u{1b}[0m\n"),
        ],
    );
    assert_app_snapshots!(driver, "streaming_turn");
}

#[test]
fn turn_boundaries_say_how_the_turn_ended() {
    let steady = FakeSteady::new();
    Log::new(&steady).append([
        user("m1", "One"),
        started(),
        set_turn("m1"),
        text("a1", "assistant_message", "Done."),
        completed("f1"),
        user("m2", "Two"),
        started(),
        set_turn("m2"),
        finished("f2", json!({ "type": "interrupted", "reason": "user" })),
        finished(
            "f3",
            json!({ "type": "interrupted", "reason": "steady_restart" }),
        ),
        finished(
            "f4",
            json!({ "type": "interrupted", "reason": "holder_lost" }),
        ),
        finished("f5", json!({ "type": "failed" })),
    ]);
    let mut driver = open(&steady);
    assert_app_snapshots!(driver, "turn_boundaries");
}

#[test]
fn enter_sends_and_c_j_and_pasting_insert_newlines() {
    let steady = FakeSteady::new();
    Log::new(&steady);
    let mut driver = open(&steady);
    // Nothing to send.
    driver.key(KeyCode::Enter);
    type_text(&mut driver, " ");
    driver.key(KeyCode::Enter);
    driver.key(KeyCode::Backspace);

    type_text(&mut driver, "Fix it");
    driver.key(control('j'));
    type_text(&mut driver, "Now");
    driver.key(KeyEvent::new(KeyCode::Enter, KeyModifiers::SHIFT));
    driver.paste("a\rb");
    driver.key(KeyEvent::new_with_kind(
        KeyCode::Char('x'),
        KeyModifiers::NONE,
        KeyEventKind::Release,
    ));
    assert_app_snapshots!(driver, "composer");

    driver.key(KeyCode::Enter);
    assert_hides(&driver, "Fix it");
    assert_shows(&driver, "working");
    driver.wait_for(is_response);
    assert_eq!(asked(&steady)[1..], [send("Fix it\nNow\na\nb")]);
}

#[test]
fn a_message_steady_refuses_goes_back_into_the_composer() {
    let steady = FakeSteady::new();
    Log::new(&steady);
    refuse(&steady, ErrorCode::InvalidMessage, "too long", |body| {
        matches!(body, RequestBody::ThreadSend { .. })
    });
    let mut driver = open(&steady);
    type_text(&mut driver, "Long");
    driver.key(KeyCode::Enter);
    type_text(&mut driver, "More");
    driver.wait_for(is_response);
    assert_shows(&driver, "› Long");
    assert_shows(&driver, "  More");
    assert_shows(&driver, "connected · idle");
    assert_shows(&driver, "too long");
    type_text(&mut driver, "!");
    assert_hides(&driver, "too long");
}

#[test]
fn c_c_interrupts_a_turn_and_quits_when_none_runs() {
    let steady = FakeSteady::new();
    let mut log = Log::new(&steady);
    log.append([user("m1", "Go"), started(), set_turn("m1")]);
    let mut driver = open(&steady);
    assert_shows(&driver, "working");
    // The first press leaves INSERT, and the next one interrupts.
    assert_shows(&driver, "C-c C-c interrupt");
    driver.key(control('c'));
    assert_shows(&driver, "C-c interrupt");
    assert_hides(&driver, "interrupting");
    driver.key(control('c'));
    assert_shows(&driver, "interrupting");
    driver.wait_for(is_response);
    assert_eq!(asked(&steady)[1..], [interrupt()]);
    assert_eq!(driver.app().exit, None);

    let by_user = json!({ "type": "interrupted", "reason": "user" });
    log.stream(&mut driver, [finished("f1", by_user)]);
    assert_shows(&driver, "Turn interrupted (user)");
    assert_shows(&driver, "connected · idle");
    driver.key(control('c'));
    assert_eq!(driver.app().exit, None);
    driver.key(control('c'));
    assert_eq!(driver.app().exit, Some(Exit::Quit));
    assert_eq!(asked(&steady).len(), 2);
}

#[test]
fn a_message_waiting_for_its_turn_counts_as_working() {
    let steady = FakeSteady::new();
    let mut log = Log::new(&steady);
    log.append([user("m1", "One")]);
    let mut driver = open(&steady);
    assert_shows(&driver, "working");

    // Sent while the first Turn runs, the second message waits for its own.
    log.stream(
        &mut driver,
        [
            started(),
            set_turn("m1"),
            user("m2", "Two"),
            completed("f1"),
        ],
    );
    assert_shows(&driver, "working");

    // A later message that is taken first leaves the second one waiting.
    log.stream(
        &mut driver,
        [
            user("m3", "Three"),
            create("s2", json!({ "type": "turn_started" })),
            set_turn("m3"),
            completed("f2"),
        ],
    );
    assert_shows(&driver, "working");

    log.stream(
        &mut driver,
        [
            create("s3", json!({ "type": "turn_started" })),
            set_turn("m2"),
            completed("f3"),
        ],
    );
    assert_shows(&driver, "idle");
    assert_eq!(asked(&steady), [RequestBody::ThreadList]);
}

#[test]
fn a_message_that_says_nothing_about_the_threads_turn_leaves_it_idle() {
    let steady = FakeSteady::new();
    let mut subagents = user("m1", "One");
    subagents["item"]["scope"] = json!("helper");
    let mut migrated = user("m2", "Two");
    migrated["item"]["origin"] = json!("migrated");
    Log::new(&steady).append([subagents, migrated]);
    assert_shows(&open(&steady), "connected · idle");
}

#[test]
fn a_message_steady_gave_up_on_leaves_the_thread_idle() {
    let steady = FakeSteady::new();
    let mut log = Log::new(&steady);
    log.append([user("m1", "One")]);
    let mut driver = open(&steady);
    assert_shows(&driver, "working");
    // The Harness died without taking it.
    log.stream(
        &mut driver,
        [
            started(),
            set_turn("m1"),
            finished("f1", json!({ "type": "failed" })),
        ],
    );
    assert_shows(&driver, "idle");
    // A later message waits again.
    log.stream(&mut driver, [user("m2", "Two")]);
    assert_shows(&driver, "working");
    assert_eq!(asked(&steady), [RequestBody::ThreadList]);
}

#[test]
fn a_change_above_a_scrolled_conversation_does_not_move_it() {
    let steady = FakeSteady::new();
    let mut log = Log::new(&steady);
    log.append([
        started(),
        tool("t1", "first", "in_progress"),
        append_output("t1", "a\nb\nc\nd\ne"),
        text("a1", "assistant_message", "1.\n2.\n3.\n4.\n5.\n6.\n7.\n8."),
    ]);
    let mut driver = open(&steady);
    driver.resize(Size::new(41, 11));
    driver.mouse(wheel(MouseEventKind::ScrollUp));
    assert_shows(&driver, "5.");
    assert_hides(&driver, "6.");
    log.stream(&mut driver, [set_status("t1", "completed")]);
    assert_shows(&driver, "5.");
    assert_hides(&driver, "6.");
}

#[test]
fn a_turn_that_ends_before_the_interrupt_arrives_leaves_the_thread_idle() {
    let steady = FakeSteady::new();
    let mut log = Log::new(&steady);
    log.append([user("m1", "Go"), started(), set_turn("m1")]);
    refuse(&steady, ErrorCode::ThreadNotWorking, "no Turn", |body| {
        matches!(body, RequestBody::ThreadInterrupt { .. })
    });
    let mut driver = open(&steady);
    driver.key(control('c'));
    driver.key(control('c'));
    driver.wait_for(is_response);
    log.stream(&mut driver, [completed("f1")]);
    assert_shows(&driver, "connected · idle");
    driver.key(control('c'));
    driver.key(control('c'));
    assert_eq!(driver.app().exit, Some(Exit::Quit));
    assert_eq!(asked(&steady), [RequestBody::ThreadList, interrupt()]);
}

#[test]
fn a_dropped_connection_shows_and_the_turn_goes_on_after_it() {
    let steady = FakeSteady::new();
    let mut log = Log::new(&steady);
    log.append([
        user("m1", "Go"),
        started(),
        set_turn("m1"),
        text("a1", "assistant_message", "Half a "),
    ]);
    let mut driver = open(&steady);
    steady.disconnect_clients();
    driver.wait_for(|event| matches!(event, ClientEvent::Disconnected));
    type_text(&mut driver, "Next");
    driver.key(KeyCode::Enter);
    assert_app_snapshots!(driver, "reconnecting");

    log.stream(
        &mut driver,
        [append_text("a1", "sentence."), completed("f1")],
    );
    assert_shows(&driver, "Half a sentence.");
    assert_shows(&driver, "connected");
    steady.wait_for_request(|body| *body == send("Next"));
}

#[test]
fn without_a_steady_that_answers_c_c_still_quits() {
    let steady = FakeSteady::new();
    Log::new(&steady).append([user("m1", "Go"), started()]);
    let mut driver = open(&steady);
    driver.client_event(ClientEvent::Disconnected);
    driver.key(control('c'));
    driver.key(control('c'));
    assert_shows(&driver, "reconnecting · ⠋ interrupting");
    // The interrupt that isn't answered doesn't keep the user here.
    driver.key(control('c'));
    driver.key(control('c'));
    assert_eq!(driver.app().exit, Some(Exit::Quit));
}

#[test]
fn a_thread_that_cannot_be_opened_leaves_needs_you() {
    let steady = FakeSteady::new();
    refuse(
        &steady,
        ErrorCode::InvalidCwd,
        "no such directory",
        |body| matches!(body, RequestBody::ThreadCreate { .. }),
    );
    answer(&steady, Vec::new());
    let mut driver = AppDriver::new(SteadTui::new(CWD), steady.client());
    driver.wait_for(is_response);
    driver.wait_for(is_response);
    assert_shows(&driver, " stead / Needs you ");
    assert_shows(&driver, "no such directory");

    // The list names a Thread whose log is gone.
    let steady = FakeSteady::new();
    answer(&steady, vec![a_thread(THREAD, CWD, None)]);
    let mut driver = AppDriver::new(SteadTui::new(CWD), steady.client());
    driver.wait_for(|event| matches!(event, ClientEvent::SubscribeFailed { .. }));
    assert_shows(&driver, " stead / Needs you ");
    assert_eq!(driver.app().exit, None);
}

#[test]
fn a_refused_client_ends_the_app() {
    let steady = FakeSteady::new();
    let mut driver = AppDriver::new(SteadTui::new(CWD), steady.client());
    let reason = RejectReason::AuthFailed;
    driver.client_event(ClientEvent::Rejected {
        reason: reason.clone(),
    });
    assert_eq!(driver.app().exit, Some(Exit::Rejected(reason)));
}

#[test]
fn a_long_conversation_scrolls_and_stays_put_while_its_end_grows() {
    let steady = FakeSteady::new();
    let mut log = Log::new(&steady);
    let lines: Vec<String> = (1..=50).map(|line| format!("line {line}.")).collect();
    log.append([
        user("m1", "Count"),
        started(),
        set_turn("m1"),
        text("a1", "assistant_message", &lines.join("\n")),
    ]);
    let mut driver = open(&steady);
    driver.resize(Size::new(41, 16));
    // The header and its rule, ten lines of conversation, then the composer with its border, the
    // status and the bottom bar.
    assert_shows(&driver, "line 50.");
    assert_shows(&driver, "line 41.");
    assert_hides(&driver, "line 40.");

    driver.mouse(wheel(MouseEventKind::ScrollUp));
    assert_shows(&driver, "line 38.");
    assert_hides(&driver, "line 48.");
    assert_shows(&driver, "more below");
    log.stream(
        &mut driver,
        [append_text("a1", "\nline 51.\nline 52."), completed("f1")],
    );
    assert_shows(&driver, "line 38.");
    assert_hides(&driver, "line 48.");

    for _ in 0..10 {
        driver.key(KeyCode::PageUp);
    }
    assert_shows(&driver, "› Count");
    // It stopped at the top, so one page down moves by a page.
    driver.key(KeyCode::PageDown);
    assert_shows(&driver, "line 9.");
    assert_hides(&driver, "line 8.");

    // Sending goes back to the end.
    type_text(&mut driver, "More");
    driver.key(KeyCode::Enter);
    assert_shows(&driver, "Turn completed");
    assert_shows(&driver, "line 52.");
}

#[test]
fn the_smallest_screens_draw() {
    let steady = FakeSteady::new();
    let mut log = Log::new(&steady);
    log.append([
        user("m1", "日本語 text"),
        started(),
        tool("t1", "", "in_progress"),
        append_output("t1", "output"),
        finished("f1", json!({ "type": "failed" })),
    ]);
    let mut driver = open(&steady);
    type_text(&mut driver, "日本語");
    for width in 1..12 {
        for height in 0..6 {
            driver.resize(Size::new(width, height));
            driver.mouse(wheel(MouseEventKind::ScrollUp));
            driver.screen();
        }
    }
}
