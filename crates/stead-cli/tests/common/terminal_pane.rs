//! A Thread whose conversation shows a Terminal in its Pane, over a fake Steady, and what the
//! Terminal does.

use std::sync::{Arc, Mutex};

use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::layout::Size;
use serde_json::{Value, json};
use stead_cli::config::{ClientState, ThreadPanes};
use stead_client::ClientEvent;
use stead_protocol::layout::ThreadLayout;
use stead_protocol::open_items::OpenItemsRecord;
use stead_protocol::project::ProjectId;
use stead_protocol::request::{Outcome, RequestBody, ResponseBody};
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
/// The one in the Thread's terminal Tab.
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

pub fn is_thread_log(event: &ClientEvent) -> bool {
    matches!(event, ClientEvent::ThreadLogSnapshot { .. })
}

/// `stead` on a Device that remembers `state`, with the Thread open.
pub fn open_on(steady: &FakeSteady, state: ClientState, config: &str) -> AppDriver<SteadTui> {
    let mut driver = AppDriver::new(SteadTui::on_device(CWD, state), steady.client());
    driver.save_config(config);
    driver.tick();
    driver.wait_for(is_thread_log);
    driver
}

pub fn prefix(driver: &mut AppDriver<SteadTui>, key: char) {
    driver.key(control(' '));
    driver.key(KeyCode::Char(key));
}

/// What another Device does to the layout, or Steady itself.
pub fn put_and_tell(steady: &FakeSteady, driver: &mut AppDriver<SteadTui>, layout: ThreadLayout) {
    put_layout(steady, layout);
    driver.wait_for(is_change);
}

/// A Steady that keeps the document, and answers edits by comparing revisions. It tells the index
/// only when a test does.
pub fn storing(steady: &FakeSteady, layout: ThreadLayout) -> Arc<Mutex<ThreadLayout>> {
    put_layout(steady, layout.clone());
    let stored = Arc::new(Mutex::new(layout));
    let answering = Arc::clone(&stored);
    steady.respond_with(move |body, _| {
        let RequestBody::OpenItemsLayoutEdit {
            base_revision,
            layout,
            ..
        } = body
        else {
            return None;
        };
        let mut stored = answering.lock().unwrap();
        Some(Outcome::Result(if *base_revision == stored.revision {
            *stored = (**layout).clone();
            stored.revision = base_revision + 1;
            ResponseBody::OpenItemsLayoutEdited {
                revision: stored.revision,
            }
        } else {
            ResponseBody::OpenItemsLayoutConflict {
                latest: Box::new(stored.clone()),
            }
        }))
    });
    stored
}

pub fn edit(base: ThreadLayout) -> RequestBody {
    RequestBody::OpenItemsLayoutEdit {
        project_id: ProjectId::new(PROJECT),
        thread_id: ThreadId::new(THREAD),
        base_revision: base.revision,
        layout: Box::new(base),
    }
}

/// The requests about Terminals and layouts, so far. Attaches aren't among them.
pub fn asked(steady: &FakeSteady) -> Vec<RequestBody> {
    let requests = steady.requests().into_iter().map(|request| request.body);
    let is_about_terminals = |body: &RequestBody| {
        matches!(
            body,
            RequestBody::TerminalOpen(_)
                | RequestBody::TerminalClose { .. }
                | RequestBody::OpenItemsLayoutEdit { .. }
        )
    };
    requests.filter(is_about_terminals).collect()
}

/// Waits until Steady has got this many of them, and returns them.
#[track_caller]
pub fn asked_until(steady: &FakeSteady, count: usize) -> Vec<RequestBody> {
    let asked = super::wait_for(|| {
        let asked = asked(steady);
        (asked.len() >= count).then_some(asked)
    });
    asked.expect("the requests arrive")
}

/// What the Device remembers of the Thread's Panes.
pub fn remembered(driver: &AppDriver<SteadTui>) -> ThreadPanes {
    let state = driver.app().remembered();
    let panes = state.thread_panes.get(&ThreadId::new(THREAD));
    panes.cloned().unwrap_or_default()
}
