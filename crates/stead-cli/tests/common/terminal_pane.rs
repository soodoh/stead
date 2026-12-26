//! A Thread whose conversation shows a Terminal in its Pane, over a fake Steady, and what the
//! Terminal does.

use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::layout::Size;
use serde_json::{Value, json};
use stead_client::ClientEvent;
use stead_protocol::layout::ThreadLayout;
use stead_protocol::open_items::OpenItemsRecord;
use stead_protocol::project::ProjectId;
use stead_protocol::terminal::{
    TerminalId, TerminalKind, TerminalOnExit, TerminalRecord, TerminalSize, TerminalState,
};
use stead_protocol::thread_log::ThreadId;

use super::app_driver::{AppDriver, SteadTui};
use super::fake_steady::FakeSteady;
use super::open_thread::control;

pub const PROJECT: &str = "stead";
pub const CWD: &str = "/work/stead";
pub const THREAD: &str = "fix";
/// The Terminal in the conversation's Pane.
pub const PANE: &str = "trm_pane";
/// The one in the Thread's terminal Tab, which can't be opened yet.
pub const IN_TAB: &str = "trm_tab";
pub const TAB: &str = "tab_build";

pub fn pane() -> TerminalId {
    TerminalId::new(PANE)
}

pub fn size(columns: u16, rows: u16) -> TerminalSize {
    TerminalSize::new(columns, rows).unwrap()
}

/// The size of the Pane's View on a screen of each of [`SIZES`]. The conversation keeps 60% of the
/// height, and the Pane's border takes a row. In the narrow one, the Pane has the whole Tab.
pub fn view_size(screen: Size) -> TerminalSize {
    match (screen.width, screen.height) {
        (120, 40) => size(86, 14),
        (80, 24) => size(46, 7),
        (60, 20) => size(60, 16),
        other => panic!("no such size: {other:?}"),
    }
}

pub fn record(id: &str) -> TerminalRecord {
    TerminalRecord {
        id: TerminalId::new(id),
        project_id: Some(ProjectId::new(PROJECT)),
        thread_id: Some(ThreadId::new(THREAD)),
        kind: TerminalKind::Shell,
        ephemeral: false,
        on_exit: TerminalOnExit::Keep,
        title: None,
        cwd: CWD.to_owned(),
        foreground_program: None,
        size: size(86, 14),
        state: TerminalState::Running,
        attachable: true,
        bell_count: 0,
        output_count: 0,
    }
}

pub fn put(steady: &FakeSteady, record: &TerminalRecord) {
    let value = serde_json::to_value(record).unwrap();
    steady.upsert_index_record("terminal", record.id.as_str(), value);
}

/// The document with this revision and conversation Pane, and one other Tab.
pub fn layout(revision: u64, conversation_pane: Value) -> ThreadLayout {
    serde_json::from_value(json!({
        "version": 1,
        "revision": revision,
        "conversation_pane": conversation_pane,
        "tabs": [{ "id": TAB, "kind": "terminal", "name": null, "root": { "pane": IN_TAB } }],
    }))
    .unwrap()
}

/// Has the Thread's conversation Pane show, or hides it.
pub fn show_pane(steady: &FakeSteady, visible: bool) {
    put_layout(
        steady,
        layout(1, json!({ "terminal": PANE, "visible": visible })),
    );
}

/// Goes from the Pane to the composer.
pub fn leave_pane(driver: &mut AppDriver<SteadTui>) {
    driver.key(control('\\'));
    driver.key(control('n'));
}

pub fn alt(key: char) -> KeyEvent {
    KeyEvent::new(KeyCode::Char(key), KeyModifiers::ALT)
}

pub fn is_attached(event: &ClientEvent) -> bool {
    matches!(event, ClientEvent::TerminalAttached { .. })
}

/// Whether the Environment index has told of a change.
pub fn is_change(event: &ClientEvent) -> bool {
    matches!(event, ClientEvent::EnvironmentIndexChange { .. })
}

pub fn put_layout(steady: &FakeSteady, layout: ThreadLayout) {
    let mut open_items = OpenItemsRecord::empty(ProjectId::new(PROJECT));
    open_items.layouts.insert(ThreadId::new(THREAD), layout);
    let value = serde_json::to_value(open_items).unwrap();
    steady.upsert_index_record("open_items", PROJECT, value);
}

/// A Steady with a Thread whose conversation Pane shows a Terminal with this on its screen, and
/// that has another Terminal in a Tab.
pub fn a_steady(screen: &str) -> FakeSteady {
    a_steady_at(screen, FakeSteady::new())
}

pub fn a_steady_at(screen: &str, steady: FakeSteady) -> FakeSteady {
    let project = json!({ "path": CWD, "title": PROJECT });
    steady.upsert_index_record("project", PROJECT, project);
    steady.append_thread_log(&ThreadId::new(THREAD), []);
    let thread = json!({
        "cwd": CWD,
        "title": "Fix the build",
        "profile": "claude",
        "state": "idle",
        "project_id": PROJECT,
        "updated_at": "2026-12-24T11:55:00.000Z",
    });
    steady.upsert_index_record("thread", THREAD, thread);
    steady.seed_terminal(&pane(), size(86, 14), screen);
    put(&steady, &record(PANE));
    put(&steady, &record(IN_TAB));
    show_pane(&steady, true);
    steady
}

/// Has the Terminal write this.
pub fn write(steady: &FakeSteady, driver: &mut AppDriver<SteadTui>, output: &str) {
    steady.terminal_output(&pane(), output.as_bytes());
    driver.wait_for(|event| matches!(event, ClientEvent::TerminalOutput { .. }));
}

/// Has the Terminal take this size, with this on its screen.
pub fn resync(
    steady: &FakeSteady,
    driver: &mut AppDriver<SteadTui>,
    size: TerminalSize,
    screen: &str,
) {
    steady.terminal_resync(&pane(), size, screen);
    driver.wait_for(|event| matches!(event, ClientEvent::TerminalResync { .. }));
}
