//! Seam 1 of the Terminal View, against the scripted fake Steady: what the conversation's terminal
//! Pane shows, when its View is attached, and what goes out for it.

mod common;

use std::process::Command;
use std::time::{Duration, Instant};

use common::app_driver::{AppDriver, SIZES, SteadTui};
use common::fake_steady::FakeSteady;
use common::open_thread::{assert_hides, assert_shows, click_on, control};
use common::pty::Pty;
use common::{Scratch, wait_for};
use ratatui::crossterm::cursor::SetCursorStyle;
use ratatui::crossterm::event::{
    KeyCode, KeyEvent, KeyModifiers, MouseButton, MouseEvent, MouseEventKind,
};
use ratatui::layout::{Position, Size};
use serde_json::{Value, json};
use stead_cli::app::Mark;
use stead_cli::build;
use stead_client::ClientEvent;
use stead_protocol::layout::{TabId, ThreadLayout};
use stead_protocol::open_items::OpenItemsRecord;
use stead_protocol::project::ProjectId;
use stead_protocol::request::{ErrorCode, Outcome, RequestBody, RequestError, ResponseBody};
use stead_protocol::stream::Stream;
use stead_protocol::terminal::{
    TerminalColourScheme, TerminalEndReason, TerminalId, TerminalKind, TerminalOnExit,
    TerminalPalette, TerminalRecord, TerminalRgb, TerminalSize, TerminalState,
};
use stead_protocol::thread_log::ThreadId;
use stead_vt::ClipboardTarget;

const PROJECT: &str = "stead";
const CWD: &str = "/work/stead";
const THREAD: &str = "fix";
/// The Terminal in the conversation's Pane.
const PANE: &str = "trm_pane";
/// The one in the Thread's terminal Tab, which can't be opened yet.
const IN_TAB: &str = "trm_tab";
const TAB: &str = "tab_build";

type Driver = AppDriver<SteadTui>;

fn pane() -> TerminalId {
    TerminalId::new(PANE)
}

fn size(columns: u16, rows: u16) -> TerminalSize {
    TerminalSize::new(columns, rows).unwrap()
}

/// The size of the Pane's View on a screen of each of [`SIZES`]. The conversation keeps 60% of the
/// height, and the Pane's border takes a row. In the narrow one, the Pane has the whole Tab.
fn view_size(screen: Size) -> TerminalSize {
    match (screen.width, screen.height) {
        (120, 40) => size(86, 14),
        (80, 24) => size(46, 7),
        (60, 20) => size(60, 16),
        other => panic!("no such size: {other:?}"),
    }
}

fn record(id: &str) -> TerminalRecord {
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

fn put(steady: &FakeSteady, record: &TerminalRecord) {
    let value = serde_json::to_value(record).unwrap();
    steady.upsert_index_record("terminal", record.id.as_str(), value);
}

/// Has the Thread's conversation Pane show, or hides it.
fn show_pane(steady: &FakeSteady, visible: bool) {
    let layout: ThreadLayout = serde_json::from_value(json!({
        "version": 1,
        "revision": 1,
        "conversation_pane": { "terminal": PANE, "visible": visible },
        "tabs": [{ "id": TAB, "kind": "terminal", "name": null, "root": { "pane": IN_TAB } }],
    }))
    .unwrap();
    put_layout(steady, layout);
}

fn put_layout(steady: &FakeSteady, layout: ThreadLayout) {
    let mut open_items = OpenItemsRecord::empty(ProjectId::new(PROJECT));
    open_items.layouts.insert(ThreadId::new(THREAD), layout);
    let value = serde_json::to_value(open_items).unwrap();
    steady.upsert_index_record("open_items", PROJECT, value);
}

/// A Steady with a Thread whose conversation Pane shows a Terminal with this on its screen, and
/// that has another Terminal in a Tab.
fn a_steady(screen: &str) -> FakeSteady {
    a_steady_at(screen, FakeSteady::new())
}

fn a_steady_at(screen: &str, steady: FakeSteady) -> FakeSteady {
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

fn is_attached(event: &ClientEvent) -> bool {
    matches!(event, ClientEvent::TerminalAttached { .. })
}

fn is_resync(event: &ClientEvent) -> bool {
    matches!(event, ClientEvent::TerminalResync { .. })
}

fn is_output(event: &ClientEvent) -> bool {
    matches!(event, ClientEvent::TerminalOutput { .. })
}

fn is_change(event: &ClientEvent) -> bool {
    matches!(event, ClientEvent::EnvironmentIndexChange { .. })
}

/// `stead` with the Thread open, before the Terminal has been attached.
fn attaching(steady: &FakeSteady) -> Driver {
    let mut driver = AppDriver::new(SteadTui::new(CWD), steady.client());
    driver.tick();
    driver.wait_for(|event| matches!(event, ClientEvent::ThreadLogSnapshot { .. }));
    driver
}

/// `stead` with the Thread open, and its Pane's View attached.
fn open(steady: &FakeSteady) -> Driver {
    let mut driver = AppDriver::new(SteadTui::new(CWD), steady.client());
    driver.tick();
    driver.wait_for(is_attached);
    driver
}

/// Has the Terminal write this.
fn write(steady: &FakeSteady, driver: &mut Driver, output: &str) {
    steady.terminal_output(&pane(), output.as_bytes());
    driver.wait_for(is_output);
}

/// Changes the record of a Terminal.
fn change(steady: &FakeSteady, driver: &mut Driver, record: &TerminalRecord) {
    put(steady, record);
    driver.wait_for(is_change);
}

/// Focuses the Pane, which in a narrow screen is what shows it.
fn focus_pane(driver: &mut Driver) {
    let screen = driver.screen();
    let at = screen.lines().position(|line| line.contains("$ ")).unwrap();
    driver.mouse(MouseEvent {
        kind: MouseEventKind::Down(MouseButton::Left),
        column: 40,
        row: at.try_into().unwrap(),
        modifiers: KeyModifiers::NONE,
    });
}

fn next_region(driver: &mut Driver) {
    driver.key(control('w'));
    driver.key(KeyCode::Char('w'));
}

/// Goes from the composer over the conversation and the sidebar to the last region, the Pane.
fn go_to_pane(driver: &mut Driver) {
    driver.key(KeyCode::Esc);
    next_region(driver);
    next_region(driver);
}

fn leave_pane(driver: &mut Driver) {
    driver.key(control('\\'));
    driver.key(control('n'));
}

/// The bodies of the requests that match, so far.
fn asked(steady: &FakeSteady, matches: impl Fn(&RequestBody) -> bool) -> Vec<RequestBody> {
    let requests = steady.requests().into_iter().map(|request| request.body);
    requests.filter(matches).collect()
}

/// The sizes that Views of the Pane's Terminal were attached with, so far.
fn attaches(steady: &FakeSteady) -> Vec<TerminalSize> {
    let requests = steady.requests().into_iter();
    let sizes = requests.filter_map(|request| match request.body {
        RequestBody::Subscribe {
            stream: Stream::Terminal { terminal_id, size },
            ..
        } => {
            assert_eq!(terminal_id, pane(), "nothing else shows");
            Some(size)
        }
        _ => None,
    });
    sizes.collect()
}

fn detaches(steady: &FakeSteady) -> usize {
    asked(steady, |it| matches!(it, RequestBody::Unsubscribe { .. })).len()
}

/// Asserts the screen at each of the supported sizes, each with the Pane focused and with what
/// `prepare` makes of the Terminal there.
fn assert_at_each_size(
    driver: &mut Driver,
    name: &str,
    mut prepare: impl FnMut(&mut Driver, TerminalSize),
) {
    for screen in SIZES {
        driver.resize(screen);
        prepare(driver, view_size(screen));
        let suffix = format!("{}x{}", screen.width, screen.height);
        insta::with_settings!({ snapshot_suffix => suffix, omit_expression => true }, {
            insta::assert_snapshot!(name, driver.screen());
        });
    }
    driver.resize(SIZES[0]);
}

/// Has the Terminal take this size, with this on its screen.
fn resync(steady: &FakeSteady, driver: &mut Driver, size: TerminalSize, screen: &str) {
    steady.terminal_resync(&pane(), size, screen);
    driver.wait_for(is_resync);
}

const SHELL: &str = "$ cargo test\r\n   Compiling stead v0.0.0\r\n\x1b[32mok\x1b[0m\r\n$ ";

#[test]
fn a_terminal_that_shows_is_attached_and_drawn_as_it_changes() {
    let steady = a_steady("$ ");
    let mut driver = open(&steady);
    assert_eq!(attaches(&steady), [size(86, 14)]);
    write(&steady, &mut driver, "make\r\n");
    write(&steady, &mut driver, "\x1b[31mfailed\x1b[0m");
    assert_shows(&driver, "$ make");
    assert_shows(&driver, "failed");

    focus_pane(&mut driver);
    assert_at_each_size(&mut driver, "running", |driver, size| {
        resync(&steady, driver, size, SHELL);
    });
    // The Pane never stopped showing, so its View was only resized.
    assert_eq!(attaches(&steady).len(), 1);
    assert_eq!(detaches(&steady), 0);
    let resized = steady.wait_for_terminal_resize(|it| it.size == size(60, 16));
    assert_eq!(resized.terminal_id, pane());
}

#[test]
fn a_terminal_that_no_longer_shows_is_detached() {
    let steady = a_steady("$ before");
    let mut driver = open(&steady);
    show_pane(&steady, false);
    driver.wait_for(|event| matches!(event, ClientEvent::Unsubscribed { .. }));
    assert_hides(&driver, "$ before");
    assert_eq!(detaches(&steady), 1);

    // It starts from a new snapshot when it shows again.
    steady.terminal_output(&pane(), b" and after");
    show_pane(&steady, true);
    driver.wait_for(is_attached);
    assert_shows(&driver, "$ before and after");
    assert_eq!(attaches(&steady).len(), 2);

    // Another View takes its place.
    click_on(&mut driver, "Needs you");
    assert_hides(&driver, "$ before");
    for _ in ["the Thread's log", "the Terminal"] {
        driver.wait_for(|event| matches!(event, ClientEvent::Unsubscribed { .. }));
    }
    assert_eq!(detaches(&steady), 3);
}

#[test]
fn on_a_narrow_screen_the_pane_shows_while_it_has_the_focus() {
    let steady = a_steady("$ here");
    let mut driver = open(&steady);
    focus_pane(&mut driver);
    driver.resize(SIZES[2]);
    assert_shows(&driver, "$ here");
    leave_pane(&mut driver);
    assert_hides(&driver, "$ here");
    driver.wait_for(|event| matches!(event, ClientEvent::Unsubscribed { .. }));
    // The composer has the keys again.
    driver.key(KeyCode::Char('h'));
    assert_shows(&driver, "› h");

    go_to_pane(&mut driver);
    driver.wait_for(is_attached);
    assert_shows(&driver, "$ here");
}

/// What marks the region that has the focus, on a screen of 120x40 with the Pane.
fn focused(driver: &Driver) -> &'static str {
    let screen = driver.screen();
    // The Pane's first row is the 26th.
    let is_in_pane = driver.cursor().is_some_and(|(at, _)| at.y >= 25);
    // The first line is the header's, after the quote that each line starts with.
    let edge = screen.lines().next().unwrap().chars().nth(1 + 33);
    match () {
        () if is_in_pane => "Pane",
        () if driver.cursor().is_some() => "composer",
        () if edge == Some('┃') => "sidebar",
        () if screen.contains("Esc closes") => "panel",
        () => "conversation",
    }
}

#[test]
fn every_region_can_be_reached_by_key_while_the_pane_shows() {
    let steady = a_steady("$ ");
    let mut driver = open(&steady);
    assert_eq!(focused(&driver), "composer");
    driver.key(KeyCode::Esc);
    assert_eq!(focused(&driver), "conversation");
    next_region(&mut driver);
    assert_eq!(focused(&driver), "sidebar");
    next_region(&mut driver);
    assert_eq!(focused(&driver), "Pane");
    leave_pane(&mut driver);
    assert_eq!(focused(&driver), "composer");

    // The right panel comes before the sidebar.
    click_on(&mut driver, " diff ");
    assert_eq!(focused(&driver), "panel");
    for region in ["sidebar", "Pane"] {
        next_region(&mut driver);
        assert_eq!(focused(&driver), region);
    }

    driver.save_config("[keys]\npreset = \"emacs\"\n");
    leave_pane(&mut driver);
    for region in ["conversation", "panel", "sidebar", "Pane"] {
        driver.key(control('x'));
        driver.key(KeyCode::Char('o'));
        assert_eq!(focused(&driver), region);
    }
}

#[test]
fn a_resync_replaces_the_mirror_and_leaves_the_focus() {
    let steady = a_steady("$ old");
    let mut driver = open(&steady);
    focus_pane(&mut driver);
    resync(&steady, &mut driver, size(86, 14), "\r\n$ new");
    assert_hides(&driver, "$ old");
    assert_shows(&driver, "$ new");
    let (at, _) = driver.cursor().expect("the Pane still has the focus");
    write(&steady, &mut driver, "er");
    assert_shows(&driver, "$ newer");
    assert_eq!(driver.cursor().unwrap().0, Position::new(at.x + 2, at.y));
}

#[test]
fn a_dropped_connection_attaches_the_view_again() {
    let steady = a_steady("$ kept");
    let mut driver = open(&steady);
    steady.disconnect_clients();
    driver.wait_for(|event| matches!(event, ClientEvent::Disconnected));
    assert_shows(&driver, "$ kept");
    driver.wait_for(is_attached);
    write(&steady, &mut driver, " going");
    assert_shows(&driver, "$ kept going");
}

#[test]
fn only_a_focused_pane_shows_the_programs_cursor() {
    let steady = a_steady("$ \x1b[5 q");
    let mut driver = open(&steady);
    let (in_composer, style) = driver.cursor().unwrap();
    assert_eq!(style, SetCursorStyle::DefaultUserShape);

    focus_pane(&mut driver);
    let (at, style) = driver.cursor().unwrap();
    assert_eq!(style, SetCursorStyle::BlinkingBar);
    // The first row under the Pane's border, after the prompt.
    assert_eq!(at, Position::new(34 + 2, 25));
    write(&steady, &mut driver, "\x1b[?25l");
    assert_eq!(driver.cursor(), None, "the program hid it");
    write(&steady, &mut driver, "\x1b[?25h");
    assert_eq!(driver.cursor().unwrap().0, at);

    leave_pane(&mut driver);
    let back = Some((in_composer, SetCursorStyle::DefaultUserShape));
    assert_eq!(driver.cursor(), back);
}

#[test]
fn a_terminal_of_another_size_is_clipped_around_its_cursor() {
    let steady = a_steady("$ ");
    let mut driver = open(&steady);
    focus_pane(&mut driver);
    let rows: Vec<String> = (1..=60)
        .map(|row| format!("row {row} {}", "-".repeat(150)))
        .collect();
    // Thirty rows from the top, with more below it.
    let screen = format!("{}\x1b[30;5H", rows.join("\r\n"));
    assert_at_each_size(&mut driver, "clipped", |driver, _| {
        resync(&steady, driver, size(200, 60), &screen);
    });
    assert_shows(&driver, "row 30 ");
    assert_hides(&driver, "row 31 ");
}

#[test]
fn a_smaller_terminal_has_blank_cells_around_it() {
    let steady = a_steady("$ ");
    let mut driver = open(&steady);
    focus_pane(&mut driver);
    assert_at_each_size(&mut driver, "padded", |driver, _| {
        resync(&steady, driver, size(20, 4), SHELL);
    });
}

#[test]
fn a_terminal_that_is_being_attached_says_so() {
    let steady = a_steady("$ ");
    let mut driver = attaching(&steady);
    go_to_pane(&mut driver);
    assert_at_each_size(&mut driver, "attaching", |_, _| {});
}

/// Answers what an ended Terminal can be asked.
fn answer(steady: &FakeSteady) {
    steady.respond_with(|body, _| {
        Some(Outcome::Result(match body {
            RequestBody::TerminalRestart { .. } => ResponseBody::TerminalRestarted,
            RequestBody::TerminalClose { .. } => ResponseBody::TerminalClosed,
            _ => return None,
        }))
    });
}

#[test]
fn an_ended_terminal_keeps_its_screen_and_can_be_restarted() {
    let steady = a_steady("$ ");
    answer(&steady);
    let mut driver = open(&steady);
    focus_pane(&mut driver);
    let exited = TerminalEndReason::Exited { code: 101 };
    steady.end_terminal(&pane(), exited);
    driver.wait_for(is_change);
    assert_at_each_size(&mut driver, "ended", |driver, size| {
        resync(&steady, driver, size, SHELL);
    });

    let restart = RequestBody::TerminalRestart {
        terminal_id: pane(),
    };
    let restarts = || asked(&steady, |body| *body == restart).len();
    driver.key(KeyCode::Char('R'));
    // Steady hasn't answered, so it isn't asked twice.
    driver.key(KeyCode::Enter);
    driver.wait_for(|event| matches!(event, ClientEvent::Response { .. }));
    assert_eq!(restarts(), 1);
    driver.key(KeyCode::Enter);
    driver.wait_for(|event| matches!(event, ClientEvent::Response { .. }));
    assert_eq!(restarts(), 2);

    change(&steady, &mut driver, &record(PANE));
    assert_hides(&driver, "Exit status");
}

#[test]
fn an_ended_terminal_can_be_closed_and_the_composer_gets_the_focus() {
    let steady = a_steady("$ ");
    answer(&steady);
    let mut driver = open(&steady);
    focus_pane(&mut driver);
    // Only a program that has ended is closed with a plain key.
    driver.key(KeyCode::Char('x'));
    steady.end_terminal(&pane(), TerminalEndReason::Signaled { signal: 9 });
    driver.wait_for(is_change);
    assert_shows(&driver, "Ended by signal 9");
    driver.key(KeyCode::Char('x'));
    let close = RequestBody::TerminalClose {
        terminal_id: pane(),
    };
    steady.wait_for_request(|body| *body == close);
    assert_eq!(asked(&steady, |body| *body == close).len(), 1);

    // Steady takes it out of the layout.
    put_layout(&steady, ThreadLayout::new());
    driver.wait_for(|event| matches!(event, ClientEvent::Unsubscribed { .. }));
    driver.key(KeyCode::Char('h'));
    assert_shows(&driver, "› h");
}

#[test]
fn each_way_to_end_is_told() {
    let steady = a_steady("$ ");
    let mut driver = open(&steady);
    let message = "no such\nshell".to_owned();
    for (reason, told) in [
        (json!({ "type": "exited", "code": 0 }), "Exit status 0"),
        (
            json!(TerminalEndReason::SpawnFailed { message }),
            "Couldn't restart: no such shell",
        ),
        (json!({ "type": "holder_lost" }), "Ended with its holder"),
        (json!({ "type": "closed" }), "Closed"),
        // From a newer Steady.
        (json!({ "type": "evaporated" }), "Ended  "),
    ] {
        let mut record = serde_json::to_value(record(PANE)).unwrap();
        record["state"] = json!({ "type": "ended", "reason": reason });
        steady.upsert_index_record("terminal", PANE, record);
        driver.wait_for(is_change);
        assert_shows(&driver, told);
    }
}

#[test]
fn a_terminal_with_an_incompatible_holder_is_not_attached() {
    let steady = a_steady("$ ");
    let mut incompatible = record(PANE);
    incompatible.attachable = false;
    put(&steady, &incompatible);
    let mut driver = attaching(&steady);
    go_to_pane(&mut driver);
    assert_at_each_size(&mut driver, "not_attachable", |_, _| {});
    assert_eq!(attaches(&steady), []);

    // Once Steady can speak to its holder, it is.
    put(&steady, &record(PANE));
    driver.wait_for(is_attached);
    assert_hides(&driver, "not attachable");
}

#[test]
fn a_refused_attach_says_why_until_the_terminal_changes() {
    let steady = a_steady("$ back");
    steady.set_terminal_not_attachable(
        &pane(),
        RequestError {
            code: ErrorCode::TerminalNotAttachable,
            message: "its holder is too old".to_owned(),
        },
    );
    let mut driver = AppDriver::new(SteadTui::new(CWD), steady.client());
    driver.wait_for(|event| matches!(event, ClientEvent::SubscribeFailed { .. }));
    assert_shows(
        &driver,
        "This Terminal can't be shown: its holder is too old",
    );
    driver.tick();
    assert_eq!(
        attaches(&steady).len(),
        1,
        "it isn't asked for over and over"
    );

    steady.seed_terminal(&pane(), size(86, 14), "$ back");
    put(&steady, &record(PANE));
    driver.wait_for(is_attached);
    assert_shows(&driver, "$ back");
}

/// Everything a program can send to copy "hi", or to read the clipboard.
const COPIES: &str = "\x1b]52;c;aGk=\x07\x1b]52;p;aGk=\x1b\\\x1b]52;c;?\x07";

#[test]
fn what_a_program_copies_goes_to_the_users_clipboard() {
    let steady = a_steady("$ \x1b]52;c;b2xk\x07");
    let mut driver = open(&steady);
    assert_eq!(
        driver.copied_for_programs(),
        [],
        "what it copied before is over"
    );
    focus_pane(&mut driver);
    let mut copied = Vec::new();
    for size in SIZES {
        driver.resize(size);
        write(&steady, &mut driver, COPIES);
        write(&steady, &mut driver, "\x1b]52;c;\x07");
        copied.extend([
            (ClipboardTarget::Standard, b"hi".to_vec()),
            (ClipboardTarget::Primary, b"hi".to_vec()),
            (ClipboardTarget::Standard, Vec::new()),
        ]);
        assert_eq!(driver.copied_for_programs(), copied, "{size}");
    }
    assert_eq!(steady.terminal_inputs(), [], "a read is never answered");
}

#[test]
fn what_a_program_copies_goes_nowhere_when_that_is_off() {
    let steady = a_steady("$ ");
    let mut driver = open(&steady);
    driver.save_config("[terminal]\nosc52 = \"off\"\n");
    focus_pane(&mut driver);
    for size in SIZES {
        driver.resize(size);
        write(&steady, &mut driver, COPIES);
        assert_eq!(driver.copied_for_programs(), [], "{size}");
    }
    assert_eq!(steady.terminal_inputs(), []);

    // What was dropped doesn't come back.
    driver.save_config("[terminal]\nosc52 = \"write\"\n");
    write(&steady, &mut driver, "\x1b]52;c;bm93\x07");
    let now = (ClipboardTarget::Standard, b"now".to_vec());
    assert_eq!(driver.copied_for_programs(), [now]);
}

#[test]
fn a_tab_is_marked_for_what_its_terminals_do_unseen() {
    let steady = a_steady("$ ");
    let mut in_tab = record(IN_TAB);
    // From before `stead` started.
    in_tab.output_count = 500;
    in_tab.bell_count = 2;
    put(&steady, &in_tab);
    let mut driver = open(&steady);
    let tab = TabId::new(TAB);
    assert_eq!(driver.tab_mark(Some(&tab)), None);

    in_tab.output_count += 10;
    change(&steady, &mut driver, &in_tab);
    assert_eq!(driver.tab_mark(Some(&tab)), Some(Mark::Activity));
    in_tab.bell_count += 1;
    change(&steady, &mut driver, &in_tab);
    assert_eq!(driver.tab_mark(Some(&tab)), Some(Mark::Bell));
    // More output doesn't hide that the bell rang.
    in_tab.output_count += 10;
    change(&steady, &mut driver, &in_tab);
    assert_eq!(driver.tab_mark(Some(&tab)), Some(Mark::Bell));
    assert_eq!(driver.tab_mark(None), None, "it isn't the conversation's");
}

#[test]
fn a_restart_alone_marks_nothing() {
    let steady = a_steady("$ ");
    let mut in_tab = record(IN_TAB);
    (in_tab.output_count, in_tab.bell_count) = (500, 2);
    put(&steady, &in_tab);
    let mut driver = open(&steady);
    let tab = TabId::new(TAB);
    // Its counts start again from 0.
    change(&steady, &mut driver, &record(IN_TAB));
    assert_eq!(driver.tab_mark(Some(&tab)), None);
    (in_tab.output_count, in_tab.bell_count) = (20, 1);
    change(&steady, &mut driver, &in_tab);
    assert_eq!(driver.tab_mark(Some(&tab)), Some(Mark::Bell));
}

#[test]
fn the_conversations_tab_is_marked_until_its_pane_shows() {
    const ACTIVITY: &str = "\u{f036a} • ";
    const BELL: &str = "\u{f036a} \u{f009a} ";
    let steady = a_steady("$ ");
    let mut driver = open(&steady);
    let mut in_pane = record(PANE);
    // What it does while it shows is seen.
    write(&steady, &mut driver, "1234567");
    write(&steady, &mut driver, "\x07");

    show_pane(&steady, false);
    driver.wait_for(is_change);
    // Steady counts what already showed only now.
    (in_pane.output_count, in_pane.bell_count) = (8, 1);
    change(&steady, &mut driver, &in_pane);
    assert_eq!(driver.tab_mark(None), None);
    assert_hides(&driver, ACTIVITY);

    in_pane.output_count = 9;
    change(&steady, &mut driver, &in_pane);
    assert_shows(&driver, ACTIVITY);
    in_pane.bell_count = 2;
    change(&steady, &mut driver, &in_pane);
    assert_shows(&driver, BELL);

    show_pane(&steady, true);
    driver.wait_for(is_attached);
    assert_eq!(driver.tab_mark(None), None);
    assert_hides(&driver, BELL);
}

fn a_palette(scheme: TerminalColourScheme) -> TerminalPalette {
    let grey = |level| TerminalRgb {
        r: level,
        g: level,
        b: level,
    };
    TerminalPalette {
        foreground: grey(200),
        background: grey(20),
        cursor: None,
        ansi: (0..16).map(grey).collect(),
        scheme,
    }
}

#[test]
fn steady_learns_the_outer_terminals_colours_on_each_connection() {
    let steady = a_steady("$ ");
    steady.respond_with(|body, _| {
        matches!(body, RequestBody::TerminalPalette { .. })
            .then_some(Outcome::Result(ResponseBody::TerminalPaletteSet))
    });
    let sent = |palette: &TerminalPalette| {
        let palette = RequestBody::TerminalPalette {
            palette: palette.clone(),
        };
        asked(&steady, |body| *body == palette).len()
    };
    let is_response = |event: &ClientEvent| matches!(event, ClientEvent::Response { .. });
    let mut driver = open(&steady);
    let dark = a_palette(TerminalColourScheme::Dark);
    driver.palette(dark.clone());
    driver.wait_for(is_response);
    assert_eq!(sent(&dark), 1);

    let light = a_palette(TerminalColourScheme::Light);
    driver.palette(light.clone());
    driver.wait_for(is_response);
    assert_eq!(sent(&light), 1);

    steady.disconnect_clients();
    driver.wait_for(is_response);
    assert_eq!((sent(&dark), sent(&light)), (1, 2));
}

#[test]
fn a_steady_that_does_not_know_palettes_is_no_error() {
    let steady = a_steady("$ ");
    let mut driver = open(&steady);
    let before = driver.screen();
    driver.palette(a_palette(TerminalColourScheme::Dark));
    driver.wait_for(|event| matches!(event, ClientEvent::Response { .. }));
    assert_eq!(driver.screen(), before);
}

/// What the program in the Pane has been sent so far, one string for each frame.
fn sent(steady: &FakeSteady, driver: &mut Driver) -> Vec<String> {
    // Steady gets what comes from one connection in order, so once it has this it has the rest.
    let is_palette = |body: &RequestBody| matches!(body, RequestBody::TerminalPalette { .. });
    let mut palette = a_palette(TerminalColourScheme::Dark);
    palette.foreground.r = asked(steady, is_palette).len().try_into().unwrap();
    let last = RequestBody::TerminalPalette {
        palette: palette.clone(),
    };
    driver.palette(palette);
    steady.wait_for_request(|body| *body == last);
    let inputs = steady.terminal_inputs().into_iter().map(|input| {
        assert_eq!(input.terminal_id, pane());
        String::from_utf8(input.bytes).unwrap()
    });
    inputs.collect()
}

fn alt(key: char) -> KeyEvent {
    KeyEvent::new(KeyCode::Char(key), KeyModifiers::ALT)
}

#[test]
fn a_focused_terminal_gets_every_key_that_is_not_steads() {
    let steady = a_steady("$ ");
    let mut driver = open(&steady);
    driver.key(KeyCode::Char('h'));
    assert_shows(&driver, "› h");
    focus_pane(&mut driver);
    for key in [
        KeyCode::Char('l').into(),
        KeyCode::Char('s').into(),
        KeyCode::Enter.into(),
        KeyCode::Esc.into(),
        control('c'),
        control('d'),
        control('w'),
        KeyCode::Tab.into(),
        KeyCode::Up.into(),
        KeyCode::PageUp.into(),
        KeyCode::F(5).into(),
        // The global layer has other Alt chords, but not these.
        alt('f'),
        alt('.'),
    ] {
        driver.key(key);
    }
    let expected = [
        "l", "s", "\r", "\x1b", "\x03", "\x04", "\x17", "\t", "\x1b[A", "\x1b[5~", "\x1b[15~",
        "\x1bf", "\x1b.",
    ];
    assert_eq!(sent(&steady, &mut driver), expected);
    assert_eq!(focused(&driver), "Pane");
    assert_shows(&driver, "› h");
    assert_hides(&driver, "not built yet");

    // These are the global layer's.
    driver.key(KeyCode::F(1));
    assert_shows(&driver, "Esc closes");
    driver.key(KeyCode::Esc);
    assert_hides(&driver, "Esc closes");
    assert_eq!(sent(&steady, &mut driver), expected);
    // The composer's keys are its own again.
    leave_pane(&mut driver);
    driver.key(KeyCode::Char('i'));
    assert_shows(&driver, "› hi");
    assert_eq!(sent(&steady, &mut driver), expected);
}

#[test]
fn keys_follow_the_modes_that_the_program_sets() {
    let steady = a_steady("$ \x1b[?1h");
    let mut driver = open(&steady);
    focus_pane(&mut driver);
    driver.key(KeyCode::Up);
    write(&steady, &mut driver, "\x1b[?1l");
    driver.key(KeyCode::Up);
    driver.key(control('c'));
    write(&steady, &mut driver, "\x1b[>1u");
    driver.key(control('c'));
    driver.key(KeyCode::Esc);
    // The snapshot has its modes too.
    resync(&steady, &mut driver, size(86, 14), "$ ");
    driver.key(KeyCode::Esc);
    let expected = ["\x1bOA", "\x1b[A", "\x03", "\x1b[99;5u", "\x1b[27u", "\x1b"];
    assert_eq!(sent(&steady, &mut driver), expected);
}

#[test]
fn the_prefix_pressed_twice_reaches_the_program_once() {
    for (preset, prefix, expected) in [("vim", ' ', "\0"), ("emacs", 'z', "\x1a")] {
        let steady = a_steady("$ ");
        let mut driver = open(&steady);
        driver.save_config(&format!("[keys]\npreset = \"{preset}\"\n"));
        focus_pane(&mut driver);
        driver.key(control(prefix));
        driver.key(control(prefix));
        assert_eq!(sent(&steady, &mut driver), [expected], "{preset}");
        // Alone it is Stead's, however long that takes.
        driver.key(control(prefix));
        driver.tick_at(10_000);
        driver.key(KeyCode::Char('?'));
        assert_eq!(sent(&steady, &mut driver), [expected], "{preset}");
    }
}

#[test]
fn a_backslash_chord_reaches_the_program_unless_c_n_follows_in_time() {
    let steady = a_steady("$ ");
    let mut driver = open(&steady);
    driver.key(KeyCode::Char('h'));
    focus_pane(&mut driver);
    // Followed by another key, both go at once.
    driver.key(control('\\'));
    assert!(sent(&steady, &mut driver).is_empty());
    driver.key(KeyCode::Char('x'));
    assert_eq!(sent(&steady, &mut driver), ["\x1cx"]);

    // Followed by nothing, it goes after half a second.
    driver.tick_at(1000);
    driver.key(control('\\'));
    assert!(driver.tick_after() <= Duration::from_millis(500));
    driver.tick_at(1450);
    assert_eq!(driver.tick_after(), Duration::from_millis(50));
    driver.tick_at(1499);
    assert_eq!(sent(&steady, &mut driver).len(), 1);
    driver.tick_at(1500);
    assert_eq!(sent(&steady, &mut driver)[1..], ["\x1c"]);
    driver.key(control('n'));
    assert_eq!(sent(&steady, &mut driver)[2..], ["\x0e"]);
    assert_eq!(focused(&driver), "Pane");

    // A click ends the wait too.
    driver.key(control('\\'));
    focus_pane(&mut driver);
    assert_eq!(sent(&steady, &mut driver)[3..], ["\x1c"]);

    // So does anything else that could come between.
    driver.key(control('\\'));
    driver.save_config("");
    driver.key(KeyCode::Char('y'));
    assert_eq!(sent(&steady, &mut driver)[4..], ["\x1c", "y"]);

    // In time, it leaves for the composer, and the program gets neither.
    driver.key(control('\\'));
    driver.tick_at(1999);
    driver.key(control('n'));
    assert_eq!(focused(&driver), "composer");
    driver.tick_at(5000);
    driver.key(KeyCode::Char('i'));
    assert_shows(&driver, "› hi");
    assert_eq!(sent(&steady, &mut driver).len(), 6);
}

#[test]
fn an_option_chord_that_arrives_as_a_character_is_typed_and_explained() {
    let steady = a_steady("$ ");
    let mut driver = open(&steady);
    focus_pane(&mut driver);
    driver.key(KeyCode::Char('∆'));
    assert_shows(&driver, "Your terminal typed `∆` for Option");
    assert_eq!(sent(&steady, &mut driver), ["∆"]);
}

#[test]
fn a_paste_goes_to_the_focused_terminal() {
    let steady = a_steady("$ ");
    let mut driver = open(&steady);
    focus_pane(&mut driver);
    driver.paste("ls\npwd");
    write(&steady, &mut driver, "\x1b[?2004h");
    driver.paste("ls\npwd");
    // What was pressed before it comes first.
    driver.key(control('\\'));
    driver.paste("x");
    let expected = [
        "ls\rpwd",
        "\x1b[200~ls\npwd\x1b[201~",
        "\x1c",
        "\x1b[200~x\x1b[201~",
    ];
    assert_eq!(sent(&steady, &mut driver), expected);

    // Not when something else has the keys.
    driver.key(KeyCode::F(1));
    driver.paste("in help");
    driver.key(KeyCode::Esc);
    leave_pane(&mut driver);
    driver.paste("in the composer");
    assert_shows(&driver, "› in the composer");
    assert_eq!(sent(&steady, &mut driver), expected);
}

#[test]
fn a_program_that_asks_is_told_when_its_pane_gains_and_loses_the_focus() {
    let steady = a_steady("$ ");
    let mut driver = open(&steady);
    focus_pane(&mut driver);
    leave_pane(&mut driver);
    assert!(sent(&steady, &mut driver).is_empty(), "it didn't ask");

    write(&steady, &mut driver, "\x1b[?1004h");
    focus_pane(&mut driver);
    assert_eq!(sent(&steady, &mut driver), ["\x1b[I"]);
    // A resync, and a click where the focus is already, change nothing.
    resync(&steady, &mut driver, size(86, 14), "$ \x1b[?1004h");
    focus_pane(&mut driver);
    assert_eq!(sent(&steady, &mut driver).len(), 1);
    leave_pane(&mut driver);
    assert_eq!(sent(&steady, &mut driver)[1..], ["\x1b[O"]);

    // While the outer terminal has no focus, neither has a Pane.
    driver.focus(false);
    focus_pane(&mut driver);
    assert_eq!(sent(&steady, &mut driver).len(), 2);
    driver.focus(true);
    assert_eq!(sent(&steady, &mut driver)[2..], ["\x1b[I"]);
    // What was pressed before comes first.
    driver.key(control('\\'));
    driver.focus(false);
    assert_eq!(sent(&steady, &mut driver)[3..], ["\x1c", "\x1b[O"]);
    leave_pane(&mut driver);
    driver.focus(true);
    assert_eq!(sent(&steady, &mut driver).len(), 5);
}

#[test]
fn a_restarted_program_is_told_of_the_focus_only_if_it_asks() {
    let steady = a_steady("$ \x1b[?1004h");
    let mut driver = open(&steady);
    focus_pane(&mut driver);
    for (screen, expected) in [("$ ", 1), ("$ \x1b[?1004h", 2)] {
        steady.end_terminal(&pane(), TerminalEndReason::Exited { code: 0 });
        driver.wait_for(is_change);
        // The last screen may come after the end.
        resync(&steady, &mut driver, size(86, 14), "$ \x1b[?1004h");
        change(&steady, &mut driver, &record(PANE));
        assert_eq!(sent(&steady, &mut driver).len(), 1);
        resync(&steady, &mut driver, size(86, 14), screen);
        assert_eq!(sent(&steady, &mut driver), vec!["\x1b[I"; expected]);
    }
    driver.key(KeyCode::Char('a'));
    assert_eq!(sent(&steady, &mut driver)[2..], ["a"]);
}

#[test]
fn a_pane_that_goes_with_the_focus_is_told_before_it_is_detached() {
    let steady = a_steady("$ \x1b[?1004h");
    let mut driver = open(&steady);
    // Here the Pane only shows while it has the focus.
    driver.resize(SIZES[2]);
    driver.wait_for(|event| matches!(event, ClientEvent::Unsubscribed { .. }));
    go_to_pane(&mut driver);
    assert!(sent(&steady, &mut driver).is_empty(), "nothing is attached");
    driver.wait_for(is_attached);
    assert_eq!(sent(&steady, &mut driver), ["\x1b[I"]);
    leave_pane(&mut driver);
    assert_eq!(sent(&steady, &mut driver), ["\x1b[I", "\x1b[O"]);
}

#[test]
fn a_program_that_has_ended_is_sent_nothing() {
    let steady = a_steady("$ \x1b[?1004h");
    let mut driver = open(&steady);
    focus_pane(&mut driver);
    driver.key(control('\\'));
    steady.end_terminal(&pane(), TerminalEndReason::Exited { code: 0 });
    driver.wait_for(is_change);
    driver.tick_at(5000);
    driver.key(KeyCode::Char('a'));
    driver.paste("b");
    leave_pane(&mut driver);
    assert_eq!(sent(&steady, &mut driver), ["\x1b[I"]);
}

#[test]
fn what_is_typed_before_the_terminal_is_attached_goes_nowhere() {
    let steady = a_steady("$ ");
    let mut driver = attaching(&steady);
    go_to_pane(&mut driver);
    driver.key(KeyCode::Char('a'));
    driver.paste("b");
    driver.wait_for(is_attached);
    driver.key(KeyCode::Char('c'));
    assert_eq!(sent(&steady, &mut driver), ["c"]);
}

#[test]
fn a_layout_this_stead_cannot_read_shows_no_pane() {
    let steady = a_steady("$ here");
    let mut driver = open(&steady);
    let layouts = json!({ THREAD: { "version": 2, "surfaces": Value::Null } });
    let open_items = json!({ "project_id": PROJECT, "layouts": layouts });
    steady.upsert_index_record("open_items", PROJECT, open_items);
    driver.wait_for(is_change);
    assert_hides(&driver, "$ here");
}

#[test]
fn the_real_stead_passes_the_clipboard_and_the_cursors_shape_on_to_its_terminal() {
    let scratch = Scratch::new("terminal-view");
    let steady = a_steady_at(
        "$ ready ",
        FakeSteady::listen(scratch.socket(), build::current()),
    );
    let mut command = Command::new(env!("CARGO_BIN_EXE_stead"));
    command
        .env("STEAD_HOME", scratch.home())
        .current_dir(&scratch.root);
    let mut pty = Pty::spawn(command, true);
    pty.wait_until_shown("$ ready");
    steady.terminal_output(
        &pane(),
        b"copied\x1b]52;c;aGk=\x07\x1b]52;p;aGk=\x07\x1b[5 q",
    );
    pty.wait_until_shown("$ ready copied");
    assert!(pty.has_written("\x1b]52;c;aGk=\x1b\\"));
    assert!(pty.has_written("\x1b]52;p;aGk=\x1b\\"));
    assert!(!pty.has_written("\x1b[5 q"), "the composer has the focus");

    // A click on the Pane.
    pty.send("\x1b[<0;41;18M\x1b[<0;41;18m");
    let is_bar = wait_for(|| pty.has_written("\x1b[5 q").then_some(()));
    assert!(is_bar.is_some(), "{}", pty.screen().contents());
    pty.send("\0d");
    assert_eq!(pty.wait().code(), Some(0));
    assert!(pty.has_written("\x1b[0 q"), "the user's shape is back");
}

#[test]
fn the_real_stead_types_into_a_terminal() {
    let scratch = Scratch::new("terminal-typing");
    let steady = a_steady_at(
        "$ ready \x1b[?1004h\x1b[?2004h",
        FakeSteady::listen(scratch.socket(), build::current()),
    );
    let mut command = Command::new(env!("CARGO_BIN_EXE_stead"));
    command
        .env("STEAD_HOME", scratch.home())
        .current_dir(&scratch.root);
    // Without enhanced keys, which is where some keys look like the start of others.
    let mut pty = Pty::spawn(command, false);
    pty.wait_until_shown("$ ready");
    let typed = |expected: &str| {
        steady.wait_for_terminal_input(|input| input.bytes == expected.as_bytes());
    };
    // A click on the Pane.
    pty.send("\x1b[<0;41;18M\x1b[<0;41;18m");
    typed("\x1b[I");
    pty.send("a\x1b[A\x1bf\x1b[200~b\nc\x1b[201~");
    for expected in ["a", "\x1b[A", "\x1bf", "\x1b[200~b\nc\x1b[201~"] {
        typed(expected);
    }
    // Each of these starts a longer sequence, too.
    for expected in ["\x1b[", "\x1bO"] {
        pty.send(expected);
        typed(expected);
    }
    // The outer terminal loses the focus.
    pty.send("\x1b[O");
    typed("\x1b[O");

    let pressed = Instant::now();
    pty.send("\x1c");
    typed("\x1c");
    assert!(pressed.elapsed() >= Duration::from_millis(480));
    pty.send("\x1c\x0eto the composer");
    pty.wait_until_shown("› to the composer");
    let backslashes = steady.terminal_inputs().into_iter();
    let backslashes = backslashes.filter(|input| input.bytes.contains(&0x1c));
    assert_eq!(backslashes.count(), 1);
}
