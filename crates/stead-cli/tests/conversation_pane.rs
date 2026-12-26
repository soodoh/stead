//! Seam 1 of the conversation's terminal Pane, against the scripted fake Steady: how it is opened,
//! where it shows, what this Device remembers of it, and how its layout stays in step with Steady's.

mod common;

use std::sync::{Arc, Mutex};

use common::app_driver::{AppDriver, SIZES, SteadTui, assert_app_snapshots};
use common::fake_steady::FakeSteady;
use common::open_thread::{assert_hides, assert_shows, click_on, control, is_response};
use common::terminal_pane::*;
use ratatui::crossterm::event::KeyCode;
use serde_json::{Value, json};
use stead_cli::config::{ClientState, ThreadPanes};
use stead_cli::geometry::Pane;
use stead_client::ClientEvent;
use stead_protocol::layout::{SplitDirection, TabId, ThreadLayout};
use stead_protocol::project::ProjectId;
use stead_protocol::request::{ErrorCode, Outcome, RequestBody, RequestError, ResponseBody};
use stead_protocol::stream::Stream;
use stead_protocol::terminal::{
    TerminalId, TerminalOpen, TerminalOpenPlacement, TerminalRecord, TerminalSize,
};
use stead_protocol::thread_log::ThreadId;

type Driver = AppDriver<SteadTui>;

fn is_detached(event: &ClientEvent) -> bool {
    matches!(event, ClientEvent::Unsubscribed { .. })
}

fn is_thread_log(event: &ClientEvent) -> bool {
    matches!(event, ClientEvent::ThreadLogSnapshot { .. })
}

/// `stead` on a Device that remembers `state`, with the Thread open.
fn open_on(steady: &FakeSteady, state: ClientState, config: &str) -> Driver {
    let mut driver = AppDriver::new(SteadTui::on_device(CWD, state), steady.client());
    driver.save_config(config);
    driver.tick();
    driver.wait_for(is_thread_log);
    driver
}

fn open(steady: &FakeSteady) -> Driver {
    open_on(steady, ClientState::default(), "")
}

fn prefix(driver: &mut Driver, key: char) {
    driver.key(control(' '));
    driver.key(KeyCode::Char(key));
}

fn shown(revision: u64) -> ThreadLayout {
    layout(revision, json!({ "terminal": PANE, "visible": true }))
}

fn hidden(revision: u64) -> ThreadLayout {
    layout(revision, json!({ "terminal": PANE, "visible": false }))
}

/// The document with another name for its Tab, as another Device would give it.
fn renamed(mut layout: ThreadLayout) -> ThreadLayout {
    let mut value = serde_json::to_value(&layout).unwrap();
    value["tabs"][0]["name"] = "build".into();
    layout = serde_json::from_value(value).unwrap();
    layout
}

/// What another Device does to the layout, or Steady itself.
fn put_and_tell(steady: &FakeSteady, driver: &mut Driver, layout: ThreadLayout) {
    put_layout(steady, layout);
    driver.wait_for(is_change);
}

/// A Steady that keeps the document, and answers edits by comparing revisions. It tells the index
/// only when a test does.
fn storing(steady: &FakeSteady, layout: ThreadLayout) -> Arc<Mutex<ThreadLayout>> {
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

fn edit(base: ThreadLayout) -> RequestBody {
    RequestBody::OpenItemsLayoutEdit {
        project_id: ProjectId::new(PROJECT),
        thread_id: ThreadId::new(THREAD),
        base_revision: base.revision,
        layout: Box::new(base),
    }
}

/// The requests about Terminals and layouts, so far. Attaches aren't among them.
fn asked(steady: &FakeSteady) -> Vec<RequestBody> {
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
fn asked_until(steady: &FakeSteady, count: usize) -> Vec<RequestBody> {
    let asked = common::wait_for(|| {
        let asked = asked(steady);
        (asked.len() >= count).then_some(asked)
    });
    asked.expect("the requests arrive")
}

/// The sizes that Views were attached with, so far.
fn attaches(steady: &FakeSteady) -> Vec<TerminalSize> {
    let requests = steady.requests().into_iter();
    let sizes = requests.filter_map(|request| match request.body {
        RequestBody::Subscribe {
            stream: Stream::Terminal { size, .. },
            ..
        } => Some(size),
        _ => None,
    });
    sizes.collect()
}

fn refuse(steady: &FakeSteady, code: ErrorCode, message: &str) {
    let error = RequestError {
        code,
        message: message.to_owned(),
    };
    steady.respond_with(move |body, _| {
        let is_refused = matches!(
            body,
            RequestBody::TerminalOpen(_) | RequestBody::OpenItemsLayoutEdit { .. }
        );
        is_refused.then(|| Outcome::Error(error.clone()))
    });
}

fn open_in_pane() -> RequestBody {
    RequestBody::TerminalOpen(Box::new(TerminalOpen {
        thread_id: Some(ThreadId::new(THREAD)),
        placement: Some(TerminalOpenPlacement::ConversationPane),
        ..TerminalOpen::default()
    }))
}

/// What the Device remembers of the Thread's Panes.
fn remembered(driver: &Driver) -> ThreadPanes {
    let state = driver.app().remembered();
    let panes = state.thread_panes.get(&ThreadId::new(THREAD));
    panes.cloned().unwrap_or_default()
}

fn terminal_pane() -> Pane {
    Pane::Terminal(pane())
}

/// Whether what is typed goes to the Terminal.
fn pane_has_focus(driver: &Driver) -> bool {
    // The cursor is in the row of the shell's prompt, not in the composer's.
    let (at, _) = driver.cursor().expect("a cursor shows");
    let screen = driver.screen();
    screen.lines().nth(at.y.into()).unwrap().contains("$ ")
}

#[test]
fn prefix_t_opens_a_shell_the_first_time_and_then_hides_and_shows_it() {
    let steady = a_steady("$ ");
    steady.respond_with(|body, _| {
        let RequestBody::TerminalOpen(_) = body else {
            return None;
        };
        let terminal_id = pane();
        Some(Outcome::Result(ResponseBody::TerminalOpened {
            terminal_id,
        }))
    });
    storing(&steady, layout(1, Value::Null));
    let mut driver = open(&steady);
    assert_app_snapshots!(driver, "without");

    prefix(&mut driver, 't');
    // One is being opened already.
    prefix(&mut driver, 't');
    assert_eq!(asked_until(&steady, 1), [open_in_pane()]);
    driver.wait_for(is_response);
    put_and_tell(&steady, &mut driver, shown(2));
    driver.wait_for(is_attached);
    assert!(pane_has_focus(&driver));
    assert_eq!(
        remembered(&driver).conversation.focused,
        Some(terminal_pane())
    );
    assert_eq!(asked(&steady).len(), 1);
}

#[test]
fn hiding_the_pane_keeps_its_terminal() {
    let steady = a_steady("$ here");
    let stored = storing(&steady, shown(1));
    let mut driver = open(&steady);
    driver.wait_for(is_attached);
    prefix(&mut driver, 't');
    // It doesn't wait for Steady.
    assert_hides(&driver, "$ here");
    assert_eq!(asked_until(&steady, 1), [edit(hidden(1))]);
    driver.wait_for(is_response);
    assert_app_snapshots!(driver, "hidden");
    let told = stored.lock().unwrap().clone();
    assert_eq!(told, hidden(2));
    put_and_tell(&steady, &mut driver, told);
    assert_hides(&driver, "$ here");

    prefix(&mut driver, 't');
    driver.wait_for(is_attached);
    assert_shows(&driver, "$ here");
    assert_eq!(asked_until(&steady, 2)[1], edit(shown(2)));
    // Nothing was closed or opened for that.
    assert_eq!(asked(&steady).len(), 2);
}

#[test]
fn the_headers_toggle_does_the_same() {
    let steady = a_steady("$ here");
    storing(&steady, shown(1));
    let mut driver = open(&steady);
    driver.wait_for(is_attached);
    click_on(&mut driver, " terminal ");
    assert_hides(&driver, "$ here");
    click_on(&mut driver, " terminal ");
    driver.wait_for(is_attached);
    assert_shows(&driver, "$ here");
    assert_eq!(asked_until(&steady, 2), [edit(hidden(1)), edit(shown(2))]);
}

const SHELL: &str = "$ cargo test\r\n   Compiling stead v0.0.0\r\n\x1b[32mok\x1b[0m\r\n$ ";

#[test]
fn terminal_panel_says_where_the_pane_goes() {
    for (panel, name, sizes) in [
        ("bottom", "bottom", [(86, 14), (46, 7), (60, 16)]),
        ("right", "right", [(38, 36), (20, 20), (60, 16)]),
        ("full", "full", [(86, 36), (46, 20), (60, 16)]),
    ] {
        let steady = a_steady("$ ");
        storing(&steady, hidden(1));
        let config = format!("[terminal]\npanel = \"{panel}\"\n");
        let mut driver = open_on(&steady, ClientState::default(), &config);
        prefix(&mut driver, 't');
        driver.wait_for(is_attached);
        for (screen, (columns, rows)) in SIZES.into_iter().zip(sizes) {
            driver.resize(screen);
            let is_first = screen == SIZES[0];
            if is_first {
                assert_eq!(attaches(&steady), [size(columns, rows)], "{panel}");
            } else {
                steady.wait_for_terminal_resize(|it| it.size == size(columns, rows));
            }
            resync(&steady, &mut driver, size(columns, rows), SHELL);
            let suffix = format!("{}x{}", screen.width, screen.height);
            insta::with_settings!({ snapshot_suffix => suffix, omit_expression => true }, {
                insta::assert_snapshot!(name, driver.screen());
            });
        }
    }
}

#[test]
fn over_the_conversation_prefix_t_goes_from_the_one_to_the_other() {
    let full = "[terminal]\npanel = \"full\"\n";
    for (config, screen) in [(full, SIZES[0]), (full, SIZES[1]), ("", SIZES[2])] {
        let steady = a_steady("$ here");
        storing(&steady, shown(1));
        let mut driver = open_on(&steady, ClientState::default(), config);
        driver.resize(screen);
        assert_hides(&driver, "$ here");
        prefix(&mut driver, 't');
        driver.wait_for(is_attached);
        assert_shows(&driver, "$ here");
        assert_hides(&driver, "connected");
        prefix(&mut driver, 't');
        driver.wait_for(is_detached);
        assert_hides(&driver, "$ here");
        assert_shows(&driver, "connected");
        // For the other Devices it shows all along.
        assert_eq!(asked(&steady), []);
    }
}

#[test]
fn a_full_pane_stays_while_the_sidebar_has_the_focus() {
    let steady = a_steady("$ here");
    storing(&steady, shown(1));
    let config = "[terminal]\npanel = \"full\"\n";
    let mut driver = open_on(&steady, ClientState::default(), config);
    driver.key(alt('B'));
    prefix(&mut driver, 't');
    driver.wait_for(is_attached);
    // On a narrow screen, the sidebar is a sheet over the Pane.
    driver.resize(SIZES[2]);
    driver.key(alt('B'));
    assert_hides(&driver, "$ here");
    driver.resize(SIZES[0]);
    driver.wait_for(is_attached);
    assert_shows(&driver, "$ here");
    assert_shows(&driver, "Command Palette");
    driver.resize(SIZES[2]);
    driver.key(alt('B'));
    driver.wait_for(is_attached);
    assert_shows(&driver, "$ here");
    driver.key(KeyCode::Char('x'));
    assert_hides(&driver, "› x");
}

/// Adds an older Thread to the Project.
fn add_another_thread(steady: &FakeSteady) {
    steady.append_thread_log(&ThreadId::new("other"), []);
    let other = json!({
        "cwd": CWD,
        "title": "Another one",
        "profile": "claude",
        "state": "idle",
        "project_id": PROJECT,
        "updated_at": "2026-12-24T11:00:00.000Z",
    });
    steady.upsert_index_record("thread", "other", other);
}

#[test]
fn a_side_chosen_from_the_composer_is_remembered_for_the_thread() {
    let steady = a_steady("$ here");
    add_another_thread(&steady);
    storing(&steady, hidden(1));
    let mut driver = open(&steady);
    driver.key(alt('v'));
    driver.wait_for(is_attached);
    assert_eq!(attaches(&steady), [size(38, 36)]);
    let beside = Some(SplitDirection::Beside);
    assert_eq!(remembered(&driver).conversation_side, beside);
    assert_app_snapshots!(driver, "chosen_beside");

    // Only from the composer is it a side.
    leave_pane(&mut driver);
    driver.key(alt('s'));
    steady.wait_for_terminal_resize(|it| it.size == size(86, 14));
    assert_eq!(
        remembered(&driver).conversation_side,
        Some(SplitDirection::Below)
    );
    leave_pane(&mut driver);
    prefix(&mut driver, '%');
    assert_eq!(remembered(&driver).conversation_side, beside);
    assert_eq!(asked(&steady), [edit(shown(1))]);

    // Another Thread, and another Device, don't have it.
    let state = driver.app().remembered();
    assert_eq!(state.thread_panes.len(), 1);
    // The next `stead` on this one does, whatever the setting.
    let config = "[terminal]\npanel = \"full\"\n";
    put_layout(&steady, shown(2));
    let mut next = open_on(&steady, state, config);
    next.wait_for(is_attached);
    assert_eq!(attaches(&steady).last(), Some(&size(38, 36)));
}

#[test]
fn the_pane_itself_does_not_split() {
    let steady = a_steady("$ here");
    storing(&steady, shown(1));
    let mut driver = open(&steady);
    driver.wait_for(is_attached);
    click_on(&mut driver, "$ here");
    // Where the bottom bar is tight, too.
    driver.resize(SIZES[1]);
    for key in ['v', 's'] {
        driver.key(KeyCode::Char('a'));
        assert_hides(&driver, "Can't split");
        driver.key(alt(key));
        assert_shows(&driver, "Can't split here: A-T moves it to a Tab");
    }
    assert_eq!(asked(&steady), []);
    assert_eq!(remembered(&driver).conversation_side, None);

    driver.save_config("[keys]\npreset = \"emacs\"\n");
    driver.key(control('z'));
    driver.key(KeyCode::Char('2'));
    assert_shows(&driver, "Can't split here: C-z ! moves it to a Tab");
}

#[test]
fn a_conflict_applies_the_edit_to_the_newer_layout() {
    let steady = a_steady("$ here");
    let stored = storing(&steady, shown(1));
    let mut driver = open(&steady);
    driver.wait_for(is_attached);
    // Another Device was first, and the index hasn't told yet.
    *stored.lock().unwrap() = renamed(shown(5));
    prefix(&mut driver, 't');
    driver.wait_for(is_response);
    let requests = asked_until(&steady, 2);
    assert_eq!(requests, [edit(hidden(1)), edit(renamed(hidden(5)))]);
    assert_hides(&driver, "$ here");
    driver.wait_for(is_response);
    let told = stored.lock().unwrap().clone();
    assert_eq!(told, renamed(hidden(6)));
    // What the index says late is older than what Steady has answered.
    put_and_tell(&steady, &mut driver, renamed(shown(5)));
    assert_app_snapshots!(driver, "after_a_conflict");
    put_and_tell(&steady, &mut driver, told);
    assert_hides(&driver, "$ here");
    assert_eq!(asked(&steady).len(), 2);
}

#[test]
fn an_edit_of_a_pane_that_has_gone_is_dropped_without_a_word() {
    let steady = a_steady("$ here");
    let stored = storing(&steady, hidden(1));
    let mut driver = open(&steady);
    *stored.lock().unwrap() = layout(2, Value::Null);
    prefix(&mut driver, 't');
    driver.wait_for(is_response);
    assert_eq!(asked(&steady).len(), 1);
    // The composer has the focus again.
    driver.key(KeyCode::Char('x'));
    assert_shows(&driver, "› x");
    let screen = driver.screen();
    let bar = screen.lines().last().unwrap();
    assert!(bar.trim_matches('"').trim().ends_with("F1 keys"), "{bar}");
    assert!(!bar.contains("Pane") && !bar.contains("Terminal"), "{bar}");
}

#[test]
fn what_another_device_wants_too_is_not_sent_again() {
    let steady = a_steady("$ here");
    let stored = storing(&steady, shown(1));
    let mut driver = open(&steady);
    driver.wait_for(is_attached);
    *stored.lock().unwrap() = hidden(2);
    prefix(&mut driver, 't');
    driver.wait_for(is_response);
    assert_eq!(asked(&steady).len(), 1);
    assert_hides(&driver, "$ here");
}

#[test]
fn edits_go_out_one_after_the_other() {
    let steady = a_steady("$ here");
    let stored = storing(&steady, shown(1));
    let mut driver = open(&steady);
    driver.wait_for(is_attached);
    // Three presses before Steady's first answer is taken in.
    for _ in 0..3 {
        prefix(&mut driver, 't');
    }
    assert_hides(&driver, "$ here");
    asked_until(&steady, 1);
    assert_eq!(asked(&steady), [edit(hidden(1))]);
    driver.wait_for(is_response);
    // To show it and hide it again comes to nothing.
    assert_eq!(asked(&steady).len(), 1);

    prefix(&mut driver, 't');
    prefix(&mut driver, 't');
    assert_eq!(asked_until(&steady, 2)[1], edit(shown(2)));
    driver.wait_for(is_response);
    assert_eq!(asked_until(&steady, 3)[2], edit(hidden(3)));
    driver.wait_for(is_response);
    assert_eq!(*stored.lock().unwrap(), hidden(4));
    assert_hides(&driver, "$ here");
}

#[test]
fn the_index_may_tell_of_an_edit_before_its_answer() {
    let steady = a_steady("$ here");
    storing(&steady, shown(1));
    let mut driver = open(&steady);
    driver.wait_for(is_attached);
    // The app takes these in after the key is pressed, and before the answer: its own edit, and
    // then another Device that shows the Pane again.
    put_layout(&steady, hidden(2));
    put_layout(&steady, shown(3));
    prefix(&mut driver, 't');
    assert_hides(&driver, "$ here");
    driver.wait_for(is_change);
    assert_hides(&driver, "$ here");
    driver.wait_for(is_change);
    // Its own edit isn't made a second time.
    driver.wait_for(is_attached);
    assert_shows(&driver, "$ here");
    assert_eq!(asked(&steady), [edit(hidden(1))]);
}

#[test]
fn a_conflict_that_is_answered_late_does_not_bring_an_older_layout_back() {
    let steady = a_steady("$ here");
    let stored = storing(&steady, shown(1));
    let mut driver = open(&steady);
    driver.wait_for(is_attached);
    // As after a reconnect: the index has told of later edits when the answer arrives, which is
    // still the one from when the request was first made.
    *stored.lock().unwrap() = hidden(2);
    put_layout(&steady, hidden(2));
    put_layout(&steady, shown(3));
    prefix(&mut driver, 't');
    driver.wait_for(is_response);
    driver.wait_for(is_attached);
    assert_shows(&driver, "$ here");
}

#[test]
fn a_refused_edit_is_undone_and_explained() {
    let steady = a_steady("$ here");
    refuse(
        &steady,
        ErrorCode::LayoutTooLarge,
        "the layout is too large",
    );
    let mut driver = open(&steady);
    driver.wait_for(is_attached);
    prefix(&mut driver, 't');
    assert_hides(&driver, "$ here");
    driver.wait_for(is_response);
    assert_shows(&driver, "the layout is too large");
    driver.wait_for(is_attached);
    assert_shows(&driver, "$ here");
}

#[test]
fn a_layout_from_another_device_shows_at_once() {
    let steady = a_steady("$ here");
    storing(&steady, hidden(1));
    let mut driver = open(&steady);
    assert_hides(&driver, "$ here");
    put_and_tell(&steady, &mut driver, shown(2));
    driver.wait_for(is_attached);
    // It doesn't take the focus from what the user is doing.
    driver.key(KeyCode::Char('x'));
    assert_shows(&driver, "› x");
    assert_app_snapshots!(driver, "shown_by_another_device");
    driver.wait_for(is_attached);

    click_on(&mut driver, "$ here");
    put_and_tell(&steady, &mut driver, hidden(3));
    assert_hides(&driver, "$ here");
    driver.key(KeyCode::Char('y'));
    assert_shows(&driver, "› xy");
    assert_eq!(asked(&steady), []);
}

#[test]
fn a_terminal_that_cannot_be_opened_says_why() {
    let steady = a_steady("$ ");
    put_layout(&steady, layout(1, Value::Null));
    refuse(&steady, ErrorCode::ThreadNotOpen, "the Thread isn't open");
    let mut driver = open(&steady);
    prefix(&mut driver, 't');
    driver.wait_for(is_response);
    assert_shows(&driver, "the Thread isn't open");
    // It can be tried again.
    prefix(&mut driver, 't');
    assert_eq!(asked_until(&steady, 2), [open_in_pane(), open_in_pane()]);

    let steady = a_steady("$ ");
    put_layout(&steady, layout(1, Value::Null));
    refuse(&steady, ErrorCode::UnknownProject, "in Steady's own words");
    let mut driver = open(&steady);
    prefix(&mut driver, 't');
    driver.wait_for(is_response);
    assert_shows(&driver, "Only a Thread in a Project has Terminals");
}

#[test]
fn a_terminal_that_another_device_opened_first_is_shown_instead() {
    let steady = a_steady("$ here");
    put_layout(&steady, layout(1, Value::Null));
    refuse(&steady, ErrorCode::InvalidPlacement, "it holds one already");
    let mut driver = open(&steady);
    prefix(&mut driver, 't');
    // The answer may come before the index tells of the other one.
    driver.wait_for(is_response);
    assert_shows(&driver, "it holds one already");
    put_and_tell(&steady, &mut driver, shown(2));
    driver.wait_for(is_attached);
    assert!(pane_has_focus(&driver));
    assert_hides(&driver, "it holds one already");
}

#[test]
fn a_terminal_that_another_device_opened_and_hid_is_shown_when_steady_refuses() {
    let steady = a_steady("$ here");
    let stored = storing(&steady, layout(1, Value::Null));
    refuse(&steady, ErrorCode::InvalidPlacement, "it holds one already");
    let mut driver = open(&steady);
    // The app hasn't taken this in when the key is pressed, but has when the answer comes.
    *stored.lock().unwrap() = hidden(3);
    put_layout(&steady, hidden(3));
    prefix(&mut driver, 't');
    driver.wait_for(is_response);
    driver.wait_for(is_attached);
    assert!(pane_has_focus(&driver));
    assert_hides(&driver, "it holds one already");
    assert_eq!(asked(&steady), [open_in_pane(), edit(shown(3))]);
}

#[test]
fn a_terminal_that_opens_late_leaves_the_focus_where_it_went() {
    let steady = a_steady("$ here");
    put_layout(&steady, layout(1, Value::Null));
    let mut driver = open(&steady);
    prefix(&mut driver, 't');
    driver.key(KeyCode::Esc);
    put_and_tell(&steady, &mut driver, shown(2));
    driver.wait_for(is_attached);
    driver.key(KeyCode::Char('i'));
    driver.key(KeyCode::Char('x'));
    assert_shows(&driver, "› x");
}

#[test]
fn a_terminal_that_opens_in_a_thread_that_was_left_never_takes_the_focus() {
    let steady = a_steady("$ here");
    add_another_thread(&steady);
    put_layout(&steady, layout(1, Value::Null));
    steady.respond_with(|body, _| {
        let terminal_id = pane();
        let opened = ResponseBody::TerminalOpened { terminal_id };
        matches!(body, RequestBody::TerminalOpen(_)).then_some(Outcome::Result(opened))
    });
    let mut driver = open(&steady);
    prefix(&mut driver, 't');
    driver.key(alt('J'));
    put_and_tell(&steady, &mut driver, shown(2));
    driver.key(alt('K'));
    driver.wait_for(is_attached);
    // Something else changes while the user writes.
    driver.key(KeyCode::Char('x'));
    put_and_tell(&steady, &mut driver, renamed(shown(3)));
    driver.key(KeyCode::Char('y'));
    assert_shows(&driver, "› xy");
}

#[test]
fn the_focused_pane_is_remembered_on_this_device() {
    let steady = a_steady("$ ");
    storing(&steady, shown(1));
    let mut driver = open(&steady);
    driver.wait_for(is_attached);
    assert_eq!(remembered(&driver), ThreadPanes::default());
    click_on(&mut driver, "$ ");
    let panes = remembered(&driver);
    assert_eq!(panes.active_tab, None);
    assert_eq!(panes.conversation.focused, Some(terminal_pane()));
    assert_eq!(panes.conversation.last, Some(Pane::Conversation));

    // Another View comes between.
    click_on(&mut driver, "Needs you");
    assert_eq!(remembered(&driver), panes);
    click_on(&mut driver, "Fix the build");
    driver.wait_for(is_attached);
    assert!(pane_has_focus(&driver));
    // So does another run.
    let mut next = open_on(&steady, driver.app().remembered(), "");
    next.wait_for(is_attached);
    assert!(pane_has_focus(&next));

    leave_pane(&mut next);
    let panes = remembered(&next);
    assert_eq!(panes.conversation.focused, Some(Pane::Conversation));
    assert_eq!(panes.conversation.last, Some(terminal_pane()));
    assert_eq!(asked(&steady), [], "Steady hears nothing of it");
}

#[test]
fn a_zoomed_pane_covers_the_tab_and_the_zoom_follows_the_focus() {
    let steady = a_steady("$ here");
    storing(&steady, shown(1));
    let mut panes = ThreadPanes::default();
    panes.focus(None, terminal_pane());
    panes.zoomed = Some(terminal_pane());
    let mut state = ClientState::default();
    state.thread_panes.insert(ThreadId::new(THREAD), panes);
    let mut driver = open_on(&steady, state, "");
    driver.wait_for(is_attached);
    assert_eq!(attaches(&steady), [size(86, 36)]);
    leave_pane(&mut driver);
    assert_hides(&driver, "$ here");
    assert_eq!(remembered(&driver).zoomed, Some(Pane::Conversation));

    // A zoomed Pane that has gone zooms nothing.
    let mut state = driver.app().remembered();
    let panes = state.thread_panes.get_mut(&ThreadId::new(THREAD)).unwrap();
    panes.zoomed = Some(Pane::Terminal(TerminalId::new("trm_gone")));
    panes.active_tab = Some(TabId::new("tab_gone"));
    let mut driver = open_on(&steady, state, "");
    driver.wait_for(is_attached);
    assert_eq!(attaches(&steady).last(), Some(&size(86, 14)));
}

#[test]
fn a_deleted_thread_is_forgotten() {
    let steady = a_steady("$ here");
    let mut driver = open(&steady);
    driver.wait_for(is_attached);
    click_on(&mut driver, "$ here");
    assert_eq!(driver.app().remembered().thread_panes.len(), 1);
    steady.delete_index_record("thread", THREAD);
    driver.wait_for(is_change);
    assert_eq!(driver.app().remembered().thread_panes.len(), 0);
    assert_shows(&driver, "The Thread was deleted");
}

#[test]
fn a_page_has_no_pane() {
    let steady = a_steady("$ here");
    let mut driver = open(&steady);
    driver.wait_for(is_attached);
    click_on(&mut driver, "Needs you");
    for key in [None, Some('v'), Some('s')] {
        match key {
            None => prefix(&mut driver, 't'),
            Some(key) => driver.key(alt(key)),
        }
        assert_shows(&driver, "There is no Thread here for a Terminal");
        driver.key(KeyCode::Down);
    }
    assert_eq!(asked(&steady), []);
}

#[test]
fn an_ended_terminal_can_be_hidden_too() {
    let steady = a_steady("$ here");
    storing(&steady, shown(1));
    let ended: TerminalRecord = {
        let mut value = serde_json::to_value(record(PANE)).unwrap();
        value["state"] = json!({ "type": "ended", "reason": { "type": "exited", "code": 0 } });
        serde_json::from_value(value).unwrap()
    };
    put(&steady, &ended);
    let mut driver = open(&steady);
    driver.wait_for(is_attached);
    click_on(&mut driver, "$ here");
    prefix(&mut driver, 't');
    assert_hides(&driver, "$ here");
    prefix(&mut driver, 't');
    assert_shows(&driver, "Exit status 0");
}
