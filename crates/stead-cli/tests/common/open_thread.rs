//! A Thread that is open in `stead`'s TUI, over a fake Steady whose Environment index is empty: the
//! entries of its log, and what the tests ask of the screen.

use ratatui::crossterm::event::{
    KeyCode, KeyEvent, KeyModifiers, MouseButton, MouseEvent, MouseEventKind,
};
use ratatui::layout::Position;
use serde_json::{Value, json};
use stead_client::ClientEvent;
use stead_protocol::request::{ErrorCode, Outcome, RequestBody, RequestError, ResponseBody};
use stead_protocol::thread::{Thread, ThreadState};
use stead_protocol::thread_log::{Entry, ItemId, ThreadId};

use super::app_driver::{AppDriver, SteadTui};
use super::fake_steady::{self, FakeSteady};

pub const CWD: &str = "/work/stead";
pub const THREAD: &str = "01KCRT00000000000000000001";
pub const TURN: &str = "01KCRT000000000000000TVRN1";

/// Hides the sidebar, or shows it again.
pub const TOGGLE_SIDEBAR: KeyEvent = KeyEvent::new(KeyCode::Char('B'), KeyModifiers::ALT);

/// An idle Thread.
pub fn a_thread(id: &str, cwd: &str, title: Option<&str>) -> Thread {
    fake_steady::a_thread(id, cwd, title, ThreadState::Idle)
}

/// Answers `thread_list` with `threads`, and accepts every message and interrupt.
pub fn answer(steady: &FakeSteady, threads: Vec<Thread>) {
    steady.respond_with(move |body, _| {
        let result = match body {
            RequestBody::ThreadList => ResponseBody::ThreadList {
                threads: threads.clone(),
            },
            RequestBody::ThreadSend { .. } => ResponseBody::ThreadSent {
                item_id: ItemId::new("sent"),
                queued: false,
            },
            RequestBody::ThreadInterrupt { .. } => ResponseBody::ThreadInterruptRequested,
            RequestBody::ThreadSetDraft { .. } => ResponseBody::ThreadDraftSet,
            _ => return None,
        };
        Some(Outcome::Result(result))
    });
}

pub fn refuse(
    steady: &FakeSteady,
    code: ErrorCode,
    message: &str,
    refused: fn(&RequestBody) -> bool,
) {
    let error = RequestError {
        code,
        message: message.to_owned(),
        details: None,
    };
    steady.respond_with(move |body, _| refused(body).then(|| Outcome::Error(error.clone())));
}

/// A Thread log being written, which numbers its entries.
pub struct Log<'a> {
    steady: &'a FakeSteady,
    seq: u64,
}

impl<'a> Log<'a> {
    pub fn new(steady: &'a FakeSteady) -> Self {
        let log = Self { steady, seq: 0 };
        steady.append_thread_log(&ThreadId::new(THREAD), []);
        log
    }

    /// Appends an entry with this body for each of `bodies`. All but the user's messages are
    /// in the same Turn: a message is sent before its Turn is known, unless it is [`read`].
    pub fn append(&mut self, bodies: impl IntoIterator<Item = Value>) {
        let entries: Vec<Entry> = bodies
            .into_iter()
            .map(|body| {
                self.seq += 1;
                let is_message = body["item"]["type"] == "user_message";
                let is_unread = is_message && body["item"]["turn_id"].is_null();
                serde_json::from_value(json!({
                    "seq": self.seq,
                    "timestamp": "2026-12-22T10:00:00.000Z",
                    "turn_id": (!is_unread).then_some(TURN),
                    "body": body,
                }))
                .unwrap()
            })
            .collect();
        let thread = ThreadId::new(THREAD);
        self.steady.append_thread_log(&thread, entries);
    }

    /// Appends entries, and feeds them to the app.
    pub fn stream(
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
pub fn create(id: &str, mut kind: Value) -> Value {
    let item = kind.as_object_mut().unwrap();
    item.insert("id".to_owned(), id.into());
    item.insert("session_index".to_owned(), 0.into());
    item.insert("origin".to_owned(), "live".into());
    json!({ "type": "create", "item": kind })
}

pub fn patch(id: &str, patch: Value) -> Value {
    json!({ "type": "patch", "item_id": id, "patch": patch })
}

pub fn user(id: &str, text: &str) -> Value {
    let kind = json!({ "type": "user_message", "text": text, "attachments": [] });
    create(id, kind)
}

/// A message that the agent has read, so that it is a part of the conversation wherever it is.
pub fn read(mut message: Value) -> Value {
    message["item"]["turn_id"] = TURN.into();
    message
}

/// The Turn takes the message.
pub fn set_turn(id: &str) -> Value {
    patch(id, json!({ "type": "set_turn", "turn_id": TURN }))
}

pub fn started() -> Value {
    create("started", json!({ "type": "turn_started" }))
}

pub fn finished(id: &str, outcome: Value) -> Value {
    create(id, json!({ "type": "turn_finished", "outcome": outcome }))
}

pub fn completed(id: &str) -> Value {
    finished(id, json!({ "type": "completed" }))
}

pub fn text(id: &str, kind: &str, text: &str) -> Value {
    create(id, json!({ "type": kind, "text": text }))
}

pub fn append_text(id: &str, text: &str) -> Value {
    patch(id, json!({ "type": "append_text", "text": text }))
}

pub fn tool(id: &str, title: &str, status: &str) -> Value {
    let input = json!({ "command": title });
    call(id, ("Bash", "command"), title, input, status)
}

/// A call to the tool with this name and kind.
pub fn call(
    id: &str,
    (name, kind): (&str, &str),
    title: &str,
    input: Value,
    status: &str,
) -> Value {
    let kind = json!({
        "type": "tool_call",
        "call_id": id,
        "tool_name": name,
        "tool_kind": kind,
        "input": input,
        "title": title,
        "output": "",
        "status": status,
    });
    create(id, kind)
}

pub fn append_output(id: &str, output: &str) -> Value {
    patch(id, json!({ "type": "append_output", "output": output }))
}

pub fn set_status(id: &str, status: &str) -> Value {
    patch(id, json!({ "type": "set_status", "status": status }))
}

pub fn notice(id: &str, level: &str, text: &str) -> Value {
    let kind = json!({ "type": "notice", "level": level, "text": text });
    create(id, kind)
}

pub fn is_snapshot(event: &ClientEvent) -> bool {
    matches!(event, ClientEvent::ThreadLogSnapshot { .. })
}

pub fn is_response(event: &ClientEvent) -> bool {
    matches!(event, ClientEvent::Response { .. }) && !super::is_view_response(event)
}

/// The TUI with the Thread open, whose log so far is what was appended before.
pub fn open(steady: &FakeSteady) -> AppDriver<SteadTui> {
    answer(steady, vec![a_thread(THREAD, CWD, Some("Fix the build"))]);
    let mut driver = AppDriver::new(SteadTui::new(CWD), steady.client());
    driver.wait_for(is_snapshot);
    driver
}

pub fn type_text(driver: &mut AppDriver<SteadTui>, text: &str) {
    for typed in text.chars() {
        driver.key(KeyCode::Char(typed));
    }
}

pub fn control(key: char) -> KeyEvent {
    KeyEvent::new(KeyCode::Char(key), KeyModifiers::CONTROL)
}

pub fn wheel(kind: MouseEventKind) -> MouseEvent {
    MouseEvent {
        kind,
        column: 0,
        row: 0,
        modifiers: KeyModifiers::NONE,
    }
}

#[track_caller]
pub fn assert_shows(driver: &AppDriver<SteadTui>, text: &str) {
    let screen = driver.screen();
    assert!(screen.contains(text), "no {text:?} in:\n{screen}");
}

#[track_caller]
pub fn assert_hides(driver: &AppDriver<SteadTui>, text: &str) {
    let screen = driver.screen();
    assert!(!screen.contains(text), "{text:?} is in:\n{screen}");
}

/// Every page of the conversation, from its first row to its last, without the shell around it.
/// The last two pages can have rows in common.
pub fn pages(driver: &mut AppDriver<SteadTui>) -> String {
    let rows = |driver: &AppDriver<SteadTui>| -> Vec<String> {
        let screen = driver.screen();
        let rows: Vec<&str> = screen.lines().collect();
        // The header and its rule; and the composer with its border, the status and the bar.
        let rows = &rows[2..rows.len() - 4];
        let rows = rows.iter().map(|row| row.trim_matches('"').trim_end());
        rows.map(str::to_owned).collect()
    };
    for _ in 0..50 {
        driver.key(KeyCode::PageUp);
    }
    let mut pages = vec![rows(driver)];
    while driver.screen().contains("more below") {
        driver.key(KeyCode::PageDown);
        pages.push(rows(driver));
    }
    let pages: Vec<String> = pages.iter().map(|page| page.join("\n")).collect();
    pages.join("\n~~~ next page ~~~\n")
}

/// Asserts the pages of the conversation at each of the supported sizes against the snapshots with
/// this name.
macro_rules! assert_pages {
    ($driver:expr, $name:expr) => {
        // The sidebar would take a part of the width.
        if $driver.screen().contains("Command Palette") {
            $driver.key($crate::common::open_thread::TOGGLE_SIDEBAR);
        }
        for size in $crate::common::app_driver::SIZES {
            $driver.resize(size);
            let suffix = format!("{}x{}", size.width, size.height);
            insta::with_settings!({ snapshot_suffix => suffix, omit_expression => true }, {
                insta::assert_snapshot!($name, $crate::common::open_thread::pages(&mut $driver));
            });
        }
        $driver.resize($crate::common::app_driver::SIZES[0]);
    };
}
pub(crate) use assert_pages;

/// Where `text` starts on the screen.
#[track_caller]
pub fn find(driver: &AppDriver<SteadTui>, text: &str) -> Position {
    let screen = driver.screen();
    for (y, row) in screen.lines().enumerate() {
        if let Some(at) = row.find(text) {
            // The first column is the quote that the row starts with.
            let x = row[..at].chars().count() - 1;
            return Position::new(x.try_into().unwrap(), y.try_into().unwrap());
        }
    }
    panic!("no {text:?} in:\n{screen}");
}

#[track_caller]
pub fn click_on(driver: &mut AppDriver<SteadTui>, text: &str) {
    let at = find(driver, text);
    driver.mouse(MouseEvent {
        kind: MouseEventKind::Down(MouseButton::Left),
        column: at.x,
        row: at.y,
        modifiers: KeyModifiers::NONE,
    });
}

/// The text of the conversation block marked by the `█` cursor gutter.
pub fn at_cursor(driver: &AppDriver<SteadTui>) -> String {
    driver
        .screen()
        .lines()
        .filter_map(|line| line.split_once('█').map(|(_, rest)| rest))
        .collect::<Vec<_>>()
        .join("\n")
}

/// The bodies of the requests received, without subscriptions and view activity reports.
pub fn asked(steady: &FakeSteady) -> Vec<RequestBody> {
    let requests = steady.requests().into_iter().map(|request| request.body);
    requests
        .filter(|body| {
            !matches!(
                body,
                RequestBody::Subscribe { .. }
                    | RequestBody::ViewActivity { .. }
                    | RequestBody::ViewClose { .. }
            )
        })
        .collect()
}

pub fn send(text: &str) -> RequestBody {
    RequestBody::ThreadSend {
        thread_id: ThreadId::new(THREAD),
        text: text.to_owned(),
        follow_up: None,
        attachments: Vec::new(),
    }
}

pub fn interrupt() -> RequestBody {
    RequestBody::ThreadInterrupt {
        thread_id: ThreadId::new(THREAD),
    }
}
