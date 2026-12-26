//! Seam 1 of the terminal Tabs, against the scripted fake Steady: how Tabs and Panes are opened,
//! split, closed, moved between and zoomed, and what each shows.

mod common;

use common::app_driver::{AppDriver, SIZES, SteadTui};
use common::fake_steady::FakeSteady;
use common::open_thread::{assert_hides, assert_shows, click_on, control, find, is_response};
use common::terminal_pane::*;
use ratatui::crossterm::event::{KeyCode, KeyEvent};
use ratatui::layout::Size;
use ratatui::style::Color;
use serde_json::{Value, json};
use stead_cli::app::Mark;
use stead_cli::config::ClientState;
use stead_cli::geometry::Pane;
use stead_client::ClientEvent;
use stead_protocol::layout::{SplitDirection, TabId, ThreadLayout};
use stead_protocol::request::{ErrorCode, Outcome, RequestBody, RequestError, ResponseBody};
use stead_protocol::stream::Stream;
use stead_protocol::terminal::{
    ForegroundProgram, NewTabPosition, TerminalEndReason, TerminalId, TerminalKind, TerminalOpen,
    TerminalOpenPlacement,
};
use stead_protocol::thread_log::ThreadId;

type Driver = AppDriver<SteadTui>;

/// The size of a View, in columns and rows, on a screen of each of [`SIZES`] that shows it.
type Sizes = [Option<(u16, u16)>; 3];

/// A Tab, or the conversation's, and its Pane that has the focus.
type Place = (Option<String>, Option<Pane>);

/// The other Terminals of the Tab that is split: the one at the top right, and the one below it.
const TOP: &str = "trm_top";
const BELOW: &str = "trm_below";
/// The one in the last Tab.
const LOGS: &str = "trm_logs";
/// The one that Steady opens.
const NEW: &str = "trm_new";

const FUTURE_TAB: &str = "tab_future";
const LOGS_TAB: &str = "tab_logs";

/// The keys that move the focus, in both forms.
const LEFT: char = 'h';
const DOWN: char = 'j';
const UP: char = 'k';
const RIGHT: char = 'l';

const NEEDS_NEWER: &str = "This Tab needs a newer stead";

fn terminal(id: &str) -> TerminalId {
    TerminalId::new(id)
}

fn terminal_pane(id: &str) -> Pane {
    Pane::Terminal(terminal(id))
}

fn split(direction: &str, nodes: &[Value]) -> Value {
    let children = nodes
        .iter()
        .map(|node| json!({ "weight": 1.0, "node": node }));
    json!({ "split": direction, "children": children.collect::<Vec<_>>() })
}

fn a_tab(id: &str, root: &Value) -> Value {
    json!({ "id": id, "kind": "terminal", "name": null, "root": root })
}

/// The document with these Tabs, and nothing in the conversation's Pane.
fn with_tabs(revision: u64, tabs: &[Value]) -> ThreadLayout {
    with_tabs_and_pane(revision, tabs, Value::Null)
}

fn with_tabs_and_pane(revision: u64, tabs: &[Value], pane: Value) -> ThreadLayout {
    serde_json::from_value(json!({
        "version": 1,
        "revision": revision,
        "conversation_pane": pane,
        "tabs": tabs,
    }))
    .unwrap()
}

fn one_pane() -> Value {
    a_tab(TAB, &json!({ "pane": IN_TAB }))
}

/// A Pane at the left, and two on top of each other at its right.
fn nested() -> Value {
    let right = split("below", &[json!({ "pane": TOP }), json!({ "pane": BELOW })]);
    a_tab(TAB, &split("beside", &[json!({ "pane": IN_TAB }), right]))
}

fn logs() -> Value {
    a_tab(LOGS_TAB, &json!({ "pane": LOGS }))
}

/// A Tab as a later `stead` may have it.
fn future() -> Value {
    json!({ "id": FUTURE_TAB, "kind": "browser", "url": "https://example.com" })
}

/// A Steady whose Thread has these Tabs. It has a Terminal for every id here, whose program is its
/// shell and which says what it is.
fn steady_with(layout: ThreadLayout) -> FakeSteady {
    let steady = a_steady("$ pane");
    for id in [IN_TAB, TOP, BELOW, LOGS, NEW] {
        steady.seed_terminal(&terminal(id), size(80, 24), screen_of(id));
        run(&steady, id, "fish", true);
    }
    steady.respond_with(|body, _| {
        let is_close = matches!(body, RequestBody::TerminalClose { .. });
        is_close.then_some(Outcome::Result(ResponseBody::TerminalClosed))
    });
    storing(&steady, layout);
    steady
}

fn screen_of(id: &str) -> String {
    format!("$ echo {id}\r\n{id}\r\n$ ")
}

/// Has this program run in a Terminal, which may be its shell.
fn run(steady: &FakeSteady, id: &str, name: &str, is_shell: bool) {
    let mut record = record(id);
    record.cwd = format!("/work/stead/{id}");
    record.foreground_program = Some(ForegroundProgram {
        name: name.to_owned(),
        is_shell,
    });
    put(steady, &record);
}

/// `stead` with the Thread open on this Tab, which was left with this Pane focused.
fn open_at(steady: &FakeSteady, tab: &str, pane: Pane, config: &str) -> Driver {
    let mut state = ClientState::default();
    let panes = state.thread_panes.entry(ThreadId::new(THREAD)).or_default();
    panes.focus(Some(TabId::new(tab)), pane);
    open_on(steady, state, config)
}

fn open_nested(steady: &FakeSteady, focused: &str) -> Driver {
    let mut driver = open_at(steady, TAB, terminal_pane(focused), "");
    attach(&mut driver, 3);
    driver
}

/// Waits for this many Views to be attached.
fn attach(driver: &mut Driver, count: usize) {
    for _ in 0..count {
        driver.wait_for(is_attached);
    }
}

fn prefixed(driver: &mut Driver, key: impl Into<KeyEvent>) {
    driver.key(control(' '));
    driver.key(key);
}

/// The Terminal that gets what is typed, by typing something.
#[track_caller]
fn typed_into(steady: &FakeSteady, driver: &mut Driver) -> String {
    let before = steady.terminal_inputs().len();
    driver.key(KeyCode::Char('x'));
    let input = common::wait_for(|| steady.terminal_inputs().get(before).cloned());
    let input = input.unwrap_or_else(|| panic!("nothing is typed:\n{}", driver.screen()));
    assert_eq!(input.bytes, b"x");
    input.terminal_id.as_str().to_owned()
}

/// The Tab that the Device remembers as open, and the Pane there that has the focus.
fn active(driver: &Driver) -> Place {
    let panes = remembered(driver);
    let focused = match &panes.active_tab {
        // Without one, it is the first.
        None => panes
            .conversation
            .focused
            .clone()
            .or(Some(Pane::Conversation)),
        Some(tab) => panes.tabs[tab].focused.clone(),
    };
    let tab = panes.active_tab.map(|tab| tab.as_str().to_owned());
    (tab, focused)
}

fn at(tab: &str, pane: &str) -> Place {
    (Some(tab.to_owned()), Some(terminal_pane(pane)))
}

fn on_the_conversation() -> Place {
    (None, Some(Pane::Conversation))
}

/// The size that Steady was last told of for a Terminal's View.
fn told_size(steady: &FakeSteady, id: &str) -> Option<(u16, u16)> {
    let resized = steady.terminal_resizes().into_iter().rev();
    let resized = resized.map(|it| (it.terminal_id, it.size));
    let requests = steady.requests().into_iter().rev();
    let attached = requests.filter_map(|request| match request.body {
        RequestBody::Subscribe {
            stream: Stream::Terminal { terminal_id, size },
            ..
        } => Some((terminal_id, size)),
        _ => None,
    });
    // A View is attached before it is resized, but one that shows again may be attached at last.
    let last = |mut sizes: Box<dyn Iterator<Item = (TerminalId, _)>>| {
        let size: Option<stead_protocol::terminal::TerminalSize> = sizes
            .find(|(it, _)| it.as_str() == id)
            .map(|(_, size)| size);
        size.map(|size| (size.columns.get(), size.rows.get()))
    };
    last(Box::new(resized)).or(last(Box::new(attached)))
}

/// Asserts the screen at each of the supported sizes, where these Terminals show with these sizes
/// of their Views. It starts at the first of them, with those of that size attached.
#[track_caller]
fn assert_at_each_size(
    steady: &FakeSteady,
    driver: &mut Driver,
    name: &str,
    shown: &[(&str, Sizes)],
) {
    for (at, screen) in SIZES.into_iter().enumerate() {
        driver.resize(screen);
        for (id, sizes) in shown {
            if at > 0 && sizes[at - 1].is_none() && sizes[at].is_some() {
                driver.wait_for(is_attached);
            }
            let Some((columns, rows)) = sizes[at] else {
                continue;
            };
            let told =
                common::wait_for(|| (told_size(steady, id) == Some((columns, rows))).then_some(()));
            assert!(
                told.is_some(),
                "{name}: {id} at {screen:?} has {:?}",
                told_size(steady, id)
            );
            steady.terminal_resync(&terminal(id), size(columns, rows), screen_of(id));
            driver.wait_for(|event| matches!(event, ClientEvent::TerminalResync { .. }));
        }
        let suffix = format!("{}x{}", screen.width, screen.height);
        insta::with_settings!({ snapshot_suffix => suffix, omit_expression => true }, {
            insta::assert_snapshot!(name, driver.screen());
        });
    }
}

/// The sizes of the Views in the nested Tab, with this Pane focused.
fn nested_sizes(focused: &str) -> Vec<(&str, Sizes)> {
    let sizes = [
        (IN_TAB, (43, 36), (23, 20)),
        (TOP, (42, 18), (22, 10)),
        (BELOW, (42, 17), (22, 9)),
    ];
    let sizes = sizes.map(|(id, roomy, standard)| {
        // On a narrow screen, only the focused one shows.
        let narrow = (id == focused).then_some((60, 16));
        (id, [Some(roomy), Some(standard), narrow])
    });
    sizes.into()
}

/// The sizes of a View that has a whole Tab.
const WHOLE: Sizes = [Some((86, 36)), Some((46, 20)), Some((60, 16))];

/// Has Steady open the Terminal of [`NEW`], or refuse the requests that `is_refused` picks.
fn opening(
    steady: &FakeSteady,
    is_refused: impl Fn(&TerminalOpen) -> Option<ErrorCode> + Send + 'static,
) {
    steady.respond_with(move |body, _| {
        let RequestBody::TerminalOpen(open) = body else {
            return None;
        };
        Some(match is_refused(open) {
            None => Outcome::Result(ResponseBody::TerminalOpened {
                terminal_id: terminal(NEW),
            }),
            Some(code) => Outcome::Error(RequestError {
                code,
                message: "in Steady's own words".to_owned(),
            }),
        })
    });
}

fn open_in(placement: TerminalOpenPlacement, cwd: Option<&str>) -> RequestBody {
    RequestBody::TerminalOpen(Box::new(TerminalOpen {
        thread_id: Some(ThreadId::new(THREAD)),
        placement: Some(placement),
        cwd: cwd.map(str::to_owned),
        ..TerminalOpen::default()
    }))
}

fn new_tab(position: NewTabPosition) -> RequestBody {
    open_in(TerminalOpenPlacement::NewTab { position }, None)
}

fn new_split(of: &str, direction: SplitDirection, cwd: Option<&str>) -> RequestBody {
    let terminal_id = terminal(of);
    let split = TerminalOpenPlacement::Split {
        terminal_id,
        direction,
    };
    open_in(split, cwd)
}

fn close(id: &str) -> RequestBody {
    let terminal_id = terminal(id);
    RequestBody::TerminalClose { terminal_id }
}

#[test]
fn a_t_opens_a_tab_after_the_open_one_with_a_shell_where_the_thread_runs() {
    let steady = steady_with(with_tabs(1, &[logs()]));
    opening(&steady, |_| None);
    let mut driver = open_on(&steady, ClientState::default(), "");
    driver.key(alt('t'));
    // One is being opened already.
    driver.key(alt('t'));
    assert_eq!(
        asked_until(&steady, 1),
        [new_tab(NewTabPosition::AfterConversation)]
    );
    driver.wait_for(is_response);
    let new = a_tab("tab_new", &json!({ "pane": NEW }));
    put_and_tell(&steady, &mut driver, with_tabs(2, &[new.clone(), logs()]));
    attach(&mut driver, 1);
    assert_eq!(typed_into(&steady, &mut driver), NEW);
    assert_eq!(active(&driver), at("tab_new", NEW));
    assert_at_each_size(&steady, &mut driver, "one_pane", &[(NEW, WHOLE)]);

    prefix(&mut driver, 'c');
    let after = NewTabPosition::After {
        tab_id: TabId::new("tab_new"),
    };
    assert_eq!(asked_until(&steady, 2)[1], new_tab(after));
    assert_eq!(asked(&steady).len(), 2);
}

#[test]
fn a_new_tab_opens_whichever_comes_first_of_the_answer_and_the_layout() {
    let steady = steady_with(with_tabs(1, &[]));
    opening(&steady, |_| None);
    let mut driver = open_on(&steady, ClientState::default(), "");
    // The app takes this in after the key is pressed, and before the answer.
    let new = a_tab("tab_new", &json!({ "pane": NEW }));
    put_layout(&steady, with_tabs(2, &[new]));
    driver.key(alt('t'));
    driver.wait_for(is_response);
    attach(&mut driver, 1);
    assert_eq!(typed_into(&steady, &mut driver), NEW);
}

#[test]
fn a_new_tab_does_not_take_the_user_from_where_they_went_meanwhile() {
    let steady = steady_with(with_tabs(1, &[logs()]));
    opening(&steady, |_| None);
    let mut driver = open_on(&steady, ClientState::default(), "");
    driver.key(alt('t'));
    // The layout doesn't have it yet.
    driver.wait_for(is_response);
    prefix(&mut driver, 'n');
    attach(&mut driver, 1);
    let new = a_tab("tab_new", &json!({ "pane": NEW }));
    put_and_tell(&steady, &mut driver, with_tabs(2, &[new, logs()]));
    assert_eq!(typed_into(&steady, &mut driver), LOGS);
}

#[test]
fn splitting_a_pane_starts_the_new_shell_in_the_directory_of_its_terminal() {
    let steady = steady_with(with_tabs(1, &[one_pane()]));
    opening(&steady, |_| None);
    let mut driver = open_at(&steady, TAB, terminal_pane(IN_TAB), "");
    attach(&mut driver, 1);
    let cwd = "/work/stead/trm_tab";
    let expected = [
        new_split(IN_TAB, SplitDirection::Beside, Some(cwd)),
        new_split(IN_TAB, SplitDirection::Below, Some(cwd)),
    ];
    for (keys, expected) in [["v", "%"], ["s", "\""]].into_iter().zip(expected) {
        for (at, key) in keys.into_iter().enumerate() {
            let key = key.chars().next().unwrap();
            let before = asked(&steady).len();
            if at == 0 {
                driver.key(alt(key));
            } else {
                prefix(&mut driver, key);
            }
            assert_eq!(asked_until(&steady, before + 1)[before], expected);
            driver.wait_for(is_response);
        }
    }

    let beside = split(
        "beside",
        &[json!({ "pane": IN_TAB }), json!({ "pane": NEW })],
    );
    put_and_tell(&steady, &mut driver, with_tabs(2, &[a_tab(TAB, &beside)]));
    attach(&mut driver, 1);
    assert_eq!(typed_into(&steady, &mut driver), NEW);
}

#[test]
fn the_new_shell_starts_where_the_thread_runs_if_that_directory_is_not_there() {
    let steady = steady_with(with_tabs(1, &[one_pane()]));
    opening(&steady, |open| {
        open.cwd.is_some().then_some(ErrorCode::InvalidCwd)
    });
    let mut driver = open_at(&steady, TAB, terminal_pane(IN_TAB), "");
    attach(&mut driver, 1);
    driver.key(alt('v'));
    driver.wait_for(is_response);
    let requests = asked_until(&steady, 2);
    let beside = |cwd| new_split(IN_TAB, SplitDirection::Beside, cwd);
    assert_eq!(
        requests,
        [beside(Some("/work/stead/trm_tab")), beside(None)]
    );
    driver.wait_for(is_response);
    assert_hides(&driver, "in Steady's own words");
    let beside = split(
        "beside",
        &[json!({ "pane": IN_TAB }), json!({ "pane": NEW })],
    );
    put_and_tell(&steady, &mut driver, with_tabs(2, &[a_tab(TAB, &beside)]));
    attach(&mut driver, 1);
    assert_eq!(typed_into(&steady, &mut driver), NEW);
}

#[test]
fn a_tab_or_pane_that_cannot_be_opened_says_why() {
    for (code, why) in [
        (ErrorCode::TerminalSpawnFailed, "in Steady's own words"),
        (
            ErrorCode::UnknownProject,
            "Only a Thread in a Project has Terminals",
        ),
    ] {
        let steady = steady_with(with_tabs(1, &[one_pane()]));
        opening(&steady, move |_| Some(code));
        let mut driver = open_at(&steady, TAB, terminal_pane(IN_TAB), "");
        attach(&mut driver, 1);
        for key in ['t', 's'] {
            driver.key(alt(key));
            driver.wait_for(is_response);
            assert_shows(&driver, why);
            assert_eq!(typed_into(&steady, &mut driver), IN_TAB);
        }
        assert_eq!(asked(&steady).len(), 2);
    }
}

#[test]
fn a_tab_shows_its_nested_splits_and_marks_the_focused_pane() {
    let steady = steady_with(with_tabs(1, &[nested(), logs()]));
    run(&steady, TOP, "nvim", false);
    let mut driver = open_nested(&steady, TOP);
    // Any key takes away what `stead` said when it started.
    assert_eq!(typed_into(&steady, &mut driver), TOP);
    let shown = nested_sizes(TOP);
    assert_at_each_size(&steady, &mut driver, "nested", &shown);

    // Only the focused Pane's own borders have the accent colour.
    driver.resize(SIZES[0]);
    attach(&mut driver, 2);
    let buffer = driver.buffer();
    let accented = |x, y| buffer[(x, y)].fg == Color::Cyan;
    let top = find(&driver, "$ echo trm_top");
    assert!(accented(top.x, top.y - 1), "its top border");
    assert!(accented(top.x - 1, top.y), "its left border");
    for other in ["$ echo trm_tab", "$ echo trm_below"] {
        let other = find(&driver, other);
        assert!(!accented(other.x, other.y - 1));
    }
}

#[test]
fn a_pane_says_on_its_border_what_state_it_is_in() {
    let steady = steady_with(with_tabs(1, &[nested()]));
    let mut driver = open_nested(&steady, IN_TAB);
    steady.end_terminal(&terminal(BELOW), TerminalEndReason::Exited { code: 3 });
    driver.wait_for(is_change);
    steady.terminal_resync(&terminal(TOP), size(80, 24), "$ ");
    driver.wait_for(|event| matches!(event, ClientEvent::TerminalResync { .. }));
    let screen = driver.screen();
    assert!(screen.contains("─ ended ─"), "{screen}");
    assert!(screen.contains("sized by another View"), "{screen}");
    assert!(screen.contains("Exit status 3"), "{screen}");
}

#[test]
fn a_click_focuses_a_pane() {
    let steady = steady_with(with_tabs(1, &[nested()]));
    let mut driver = open_nested(&steady, IN_TAB);
    for id in [BELOW, TOP, IN_TAB, BELOW] {
        click_on(&mut driver, &format!("$ echo {id}"));
        assert_eq!(typed_into(&steady, &mut driver), id);
        assert_eq!(active(&driver), at(TAB, id));
    }
    let last = &remembered(&driver).tabs[&TabId::new(TAB)].last;
    assert_eq!(*last, Some(terminal_pane(IN_TAB)));
    let shown = nested_sizes(BELOW);
    assert_at_each_size(&steady, &mut driver, "clicked", &shown);
    assert_eq!(asked(&steady), []);
}

#[test]
fn a_shell_closes_at_once() {
    let steady = steady_with(with_tabs(1, &[nested(), logs()]));
    let mut driver = open_nested(&steady, TOP);
    driver.key(alt('x'));
    // It has been asked for.
    driver.key(alt('x'));
    assert_eq!(asked_until(&steady, 1), [close(TOP)]);
    driver.wait_for(is_response);
    // No other Pane had the focus before, so the first gets it.
    let beside = split(
        "beside",
        &[json!({ "pane": IN_TAB }), json!({ "pane": BELOW })],
    );
    let tab = a_tab(TAB, &beside);
    put_and_tell(&steady, &mut driver, with_tabs(2, &[tab, logs()]));
    assert_hides(&driver, "trm_top");
    assert_eq!(typed_into(&steady, &mut driver), IN_TAB);
    assert_eq!(asked(&steady).len(), 1);
}

#[test]
fn closing_the_last_pane_closes_the_tab() {
    let steady = steady_with(with_tabs(1, &[one_pane(), future(), logs()]));
    let mut driver = open_at(&steady, LOGS_TAB, terminal_pane(LOGS), "");
    attach(&mut driver, 1);
    prefix(&mut driver, 'x');
    assert_eq!(asked_until(&steady, 1), [close(LOGS)]);
    put_and_tell(&steady, &mut driver, with_tabs(2, &[one_pane(), future()]));
    // The Tab at its left is open now.
    assert_shows(&driver, NEEDS_NEWER);
    put_and_tell(&steady, &mut driver, with_tabs(3, &[one_pane()]));
    attach(&mut driver, 1);
    assert_eq!(typed_into(&steady, &mut driver), IN_TAB);
    put_and_tell(&steady, &mut driver, with_tabs(4, &[]));
    driver.key(KeyCode::Char('y'));
    assert_shows(&driver, "› y");
    assert_eq!(active(&driver), on_the_conversation());
}

#[test]
fn a_program_is_not_ended_without_a_question() {
    let steady = steady_with(with_tabs(1, &[nested()]));
    run(&steady, TOP, "nvim", false);
    let mut driver = open_nested(&steady, TOP);
    driver.key(alt('x'));
    let shown = nested_sizes(TOP);
    assert_at_each_size(&steady, &mut driver, "close_confirmation", &shown);
    driver.resize(SIZES[0]);
    attach(&mut driver, 2);

    let question = "nvim is running in it.";
    for no in [KeyCode::Esc, KeyCode::Char('n')] {
        assert_shows(&driver, question);
        driver.key(no);
        assert_hides(&driver, question);
        driver.key(alt('x'));
    }
    // Other keys neither answer it nor reach the program.
    driver.key(KeyCode::Char('q'));
    assert_shows(&driver, question);
    assert_eq!(asked(&steady), []);
    assert_eq!(steady.terminal_inputs(), []);
    for (at, yes) in [KeyCode::Enter, KeyCode::Char('y')].into_iter().enumerate() {
        driver.key(yes);
        assert_hides(&driver, question);
        assert_eq!(asked_until(&steady, at + 1)[at], close(TOP));
        driver.wait_for(is_response);
        driver.key(alt('x'));
    }
    assert_shows(&driver, question);

    // Another Device closes it.
    let left = with_tabs(2, &[one_pane()]);
    put_and_tell(&steady, &mut driver, left);
    assert_hides(&driver, question);
    assert_eq!(asked(&steady).len(), 2);
}

#[test]
fn a_pane_that_does_not_have_the_focus_stays() {
    let steady = steady_with(with_tabs(1, &[one_pane()]));
    let mut driver = open_at(&steady, TAB, terminal_pane(IN_TAB), "");
    attach(&mut driver, 1);
    // The sidebar covers it.
    driver.resize(SIZES[2]);
    driver.key(alt('B'));
    driver.key(alt('x'));
    assert_shows(&driver, "No Pane has the focus");
    assert_eq!(asked(&steady), []);
}

#[test]
fn the_question_goes_with_its_thread() {
    let steady = steady_with(with_tabs(1, &[one_pane()]));
    run(&steady, IN_TAB, "nvim", false);
    let mut driver = open_at(&steady, TAB, terminal_pane(IN_TAB), "");
    attach(&mut driver, 1);
    driver.key(alt('x'));
    steady.delete_index_record("thread", THREAD);
    driver.wait_for(is_change);
    assert_hides(&driver, "nvim is running in it.");
    assert_shows(&driver, "The Thread was deleted");
}

#[test]
fn c_c_does_not_clear_a_composer_that_does_not_show() {
    let steady = steady_with(with_tabs(1, &[one_pane()]));
    let mut driver = open_on(&steady, ClientState::default(), "");
    driver.key(KeyCode::Char('y'));
    prefix(&mut driver, 'n');
    attach(&mut driver, 1);
    driver.resize(SIZES[2]);
    driver.key(alt('B'));
    driver.key(control('c'));
    assert_shows(&driver, "Press C-c again to quit");
    prefix(&mut driver, 'p');
    assert_shows(&driver, "› y");
}

#[test]
fn a_program_ends_without_a_question_if_the_user_wants_none() {
    let steady = steady_with(with_tabs(1, &[one_pane()]));
    run(&steady, IN_TAB, "nvim", false);
    let config = "confirm_destructive = false\n";
    let mut driver = open_at(&steady, TAB, terminal_pane(IN_TAB), config);
    attach(&mut driver, 1);
    driver.key(alt('x'));
    assert_eq!(asked_until(&steady, 1), [close(IN_TAB)]);
}

#[test]
fn what_a_command_runs_can_pass_for_its_shell_and_is_asked_about_too() {
    let steady = steady_with(with_tabs(1, &[one_pane()]));
    let mut command = record(IN_TAB);
    command.kind = TerminalKind::Command;
    command.foreground_program = Some(ForegroundProgram {
        name: "sh".to_owned(),
        is_shell: true,
    });
    put(&steady, &command);
    let mut driver = open_at(&steady, TAB, terminal_pane(IN_TAB), "");
    attach(&mut driver, 1);
    driver.key(alt('x'));
    assert_shows(&driver, "A program is running in it.");
    driver.key(KeyCode::Esc);

    // Once it has ended, there is nothing to lose.
    steady.end_terminal(&terminal(IN_TAB), TerminalEndReason::Exited { code: 0 });
    driver.wait_for(is_change);
    driver.key(alt('x'));
    assert_eq!(asked_until(&steady, 1), [close(IN_TAB)]);
}

#[test]
fn on_the_conversation_the_key_closes_no_pane_but_in_its_pane_it_does() {
    let pane = json!({ "terminal": PANE, "visible": true });
    let steady = steady_with(with_tabs_and_pane(1, &[], pane));
    let mut driver = open_on(&steady, ClientState::default(), "");
    attach(&mut driver, 1);
    driver.key(alt('x'));
    assert_shows(&driver, "Closing the Thread: not built yet");
    assert_eq!(asked(&steady), []);
    click_on(&mut driver, "$ pane");
    driver.key(alt('x'));
    assert_eq!(asked_until(&steady, 1), [close(PANE)]);
}

/// Moves the focus with each of the keys, and asserts which Pane has it after each.
#[track_caller]
fn assert_moves(steady: &FakeSteady, driver: &mut Driver, moves: &[(char, Place)]) {
    for (step, (key, expected)) in moves.iter().enumerate() {
        // Every other time in its other form.
        if step % 2 == 0 {
            driver.key(alt(*key));
        } else {
            prefixed(
                driver,
                match *key {
                    LEFT => KeyCode::Left,
                    DOWN => KeyCode::Down,
                    UP => KeyCode::Up,
                    _ => KeyCode::Right,
                },
            );
        }
        assert_eq!(active(driver), *expected, "after step {step}, {key}");
    }
    assert_eq!(asked(steady), []);
}

#[test]
fn at_its_edge_a_move_goes_on_to_the_nearest_pane_of_the_tab_beside() {
    let pane = json!({ "terminal": PANE, "visible": true });
    let steady = steady_with(with_tabs_and_pane(1, &[nested(), logs()], pane));
    let mut driver = open_nested(&steady, IN_TAB);
    let in_pane = (None, Some(terminal_pane(PANE)));
    assert_moves(
        &steady,
        &mut driver,
        &[
            (RIGHT, at(TAB, TOP)),
            (DOWN, at(TAB, BELOW)),
            // Up and down never leave the Tab.
            (DOWN, at(TAB, BELOW)),
            (UP, at(TAB, TOP)),
            (UP, at(TAB, TOP)),
            (RIGHT, at(LOGS_TAB, LOGS)),
            // There is none after the last.
            (RIGHT, at(LOGS_TAB, LOGS)),
            (LEFT, at(TAB, TOP)),
            (LEFT, at(TAB, IN_TAB)),
            // The conversation is higher than its Pane.
            (LEFT, on_the_conversation()),
            (LEFT, on_the_conversation()),
            (DOWN, in_pane.clone()),
            (RIGHT, at(TAB, IN_TAB)),
            (LEFT, on_the_conversation()),
            (RIGHT, at(TAB, IN_TAB)),
            (RIGHT, at(TAB, TOP)),
            (RIGHT, at(LOGS_TAB, LOGS)),
        ],
    );
    driver.wait_for(|event| matches!(event, ClientEvent::Unsubscribed { .. }));
    common::wait_for(|| (told_size(&steady, LOGS) == Some((86, 36))).then_some(())).unwrap();
    // The last View that was asked for is the one that shows.
    while !driver.screen().contains("$ echo trm_logs") {
        driver.wait_for(is_attached);
    }
    assert_at_each_size(&steady, &mut driver, "edge_tab", &[(LOGS, WHOLE)]);
}

#[test]
fn a_move_can_wrap_inside_the_tab_instead() {
    let steady = steady_with(with_tabs(1, &[nested(), logs()]));
    let config = "[terminal]\nedge = \"wrap\"\n";
    let mut driver = open_at(&steady, TAB, terminal_pane(IN_TAB), config);
    attach(&mut driver, 3);
    assert_moves(
        &steady,
        &mut driver,
        &[
            (LEFT, at(TAB, TOP)),
            (RIGHT, at(TAB, IN_TAB)),
            (LEFT, at(TAB, TOP)),
            (UP, at(TAB, BELOW)),
            (DOWN, at(TAB, TOP)),
            (UP, at(TAB, BELOW)),
        ],
    );
    let shown = nested_sizes(BELOW);
    assert_at_each_size(&steady, &mut driver, "edge_wrap", &shown);
}

#[test]
fn a_move_from_the_sidebar_goes_back_into_the_tab() {
    let steady = steady_with(with_tabs(1, &[nested(), logs()]));
    let mut driver = open_nested(&steady, TOP);
    // Hidden, and shown with the focus.
    driver.key(alt('B'));
    driver.resize(SIZES[2]);
    driver.key(alt('B'));
    driver.resize(SIZES[0]);
    assert_eq!(steady.terminal_inputs(), []);
    driver.key(alt(RIGHT));
    attach(&mut driver, 1);
    assert_eq!(active(&driver), at(TAB, TOP));
}

#[test]
fn prefix_n_and_p_go_through_the_tabs_and_around_the_ends() {
    let steady = steady_with(with_tabs(1, &[nested(), future(), logs()]));
    let mut driver = open_on(&steady, ClientState::default(), "");
    let placeholder = (Some(FUTURE_TAB.to_owned()), Some(Pane::Placeholder));
    let forwards = [
        at(TAB, IN_TAB),
        placeholder.clone(),
        at(LOGS_TAB, LOGS),
        on_the_conversation(),
        at(TAB, IN_TAB),
    ];
    for expected in &forwards {
        prefix(&mut driver, 'n');
        assert_eq!(active(&driver), *expected);
    }
    // Each Tab keeps which of its Panes has the focus.
    driver.key(alt(RIGHT));
    let backwards = [
        on_the_conversation(),
        at(LOGS_TAB, LOGS),
        placeholder,
        at(TAB, TOP),
    ];
    for expected in &backwards {
        prefix(&mut driver, 'p');
        assert_eq!(active(&driver), *expected);
    }
    assert_eq!(asked(&steady), []);
}

#[test]
fn a_tab_can_be_left_for_the_composer_or_the_conversations_pane() {
    let pane = json!({ "terminal": PANE, "visible": false });
    let steady = steady_with(with_tabs_and_pane(1, &[one_pane()], pane));
    let mut driver = open_at(&steady, TAB, terminal_pane(IN_TAB), "");
    attach(&mut driver, 1);
    // The composer isn't there.
    assert_hides(&driver, "connected ·");
    leave_pane(&mut driver);
    driver.key(KeyCode::Char('y'));
    assert_shows(&driver, "› y");
    assert_eq!(active(&driver), on_the_conversation());

    prefix(&mut driver, 'n');
    attach(&mut driver, 1);
    prefix(&mut driver, 't');
    attach(&mut driver, 1);
    assert_shows(&driver, "$ pane");
    assert_eq!(typed_into(&steady, &mut driver), PANE);
    assert_eq!(active(&driver), (None, Some(terminal_pane(PANE))));
}

#[test]
fn prefix_z_zooms_the_focused_pane_and_the_zoom_follows_the_focus() {
    let steady = steady_with(with_tabs(1, &[nested(), logs()]));
    let mut driver = open_nested(&steady, TOP);
    prefix(&mut driver, 'z');
    assert_at_each_size(&steady, &mut driver, "zoomed", &[(TOP, WHOLE)]);
    driver.resize(SIZES[0]);
    assert_eq!(remembered(&driver).zoomed, Some(terminal_pane(TOP)));

    driver.key(alt(DOWN));
    attach(&mut driver, 1);
    assert_shows(&driver, "$ echo trm_below");
    assert_hides(&driver, "$ echo trm_top");
    assert_eq!(remembered(&driver).zoomed, Some(terminal_pane(BELOW)));

    // It is the Tab's own, and is there when the user comes back.
    driver.key(alt(RIGHT));
    attach(&mut driver, 1);
    driver.key(alt(LEFT));
    attach(&mut driver, 1);
    assert_hides(&driver, "$ echo trm_tab");

    prefix(&mut driver, 'z');
    attach(&mut driver, 2);
    for id in [IN_TAB, TOP, BELOW] {
        assert_shows(&driver, &format!("$ echo {id}"));
    }
    assert_eq!(remembered(&driver).zoomed, None);
    assert_eq!(asked(&steady), []);
}

#[test]
fn a_zoom_ends_with_its_pane() {
    let steady = steady_with(with_tabs(1, &[nested()]));
    let mut driver = open_nested(&steady, TOP);
    prefix(&mut driver, 'z');
    let beside = split(
        "beside",
        &[json!({ "pane": IN_TAB }), json!({ "pane": BELOW })],
    );
    put_and_tell(&steady, &mut driver, with_tabs(2, &[a_tab(TAB, &beside)]));
    attach(&mut driver, 2);
    assert_shows(&driver, "$ echo trm_tab");
    assert_shows(&driver, "$ echo trm_below");
    assert_eq!(remembered(&driver).zoomed, None);
}

#[test]
fn a_pane_that_is_alone_in_its_tab_is_not_zoomed() {
    let steady = steady_with(with_tabs(1, &[one_pane()]));
    let mut driver = open_at(&steady, TAB, terminal_pane(IN_TAB), "");
    attach(&mut driver, 1);
    prefix(&mut driver, 'z');
    assert_eq!(remembered(&driver).zoomed, None);
}

#[test]
fn the_conversation_can_be_zoomed_over_its_pane() {
    let pane = json!({ "terminal": PANE, "visible": true });
    let steady = steady_with(with_tabs_and_pane(1, &[], pane));
    let mut driver = open_on(&steady, ClientState::default(), "");
    attach(&mut driver, 1);
    prefix(&mut driver, 'z');
    assert_hides(&driver, "$ pane");
    prefix(&mut driver, 'z');
    attach(&mut driver, 1);
    assert_shows(&driver, "$ pane");

    // Without the Pane, there is nothing left to cover.
    prefix(&mut driver, 'z');
    assert_eq!(remembered(&driver).zoomed, Some(Pane::Conversation));
    put_and_tell(&steady, &mut driver, with_tabs(2, &[]));
    assert_eq!(remembered(&driver).zoomed, None);
}

#[test]
fn a_narrow_screen_shows_the_focused_pane_alone() {
    let steady = steady_with(with_tabs(1, &[nested()]));
    let mut driver = open_nested(&steady, TOP);
    driver.resize(SIZES[2]);
    assert_hides(&driver, "$ echo trm_tab");
    driver.key(alt(LEFT));
    attach(&mut driver, 1);
    assert_shows(&driver, "$ echo trm_tab");
    assert_hides(&driver, "$ echo trm_top");
    assert_eq!(remembered(&driver).zoomed, None);
}

#[test]
fn a_tab_of_an_unknown_kind_keeps_its_place_and_asks_for_a_newer_stead() {
    let steady = steady_with(with_tabs(1, &[one_pane(), future(), logs()]));
    let mut driver = open_at(&steady, FUTURE_TAB, Pane::Placeholder, "");
    driver.key(KeyCode::Down);
    assert_at_each_size(&steady, &mut driver, "unknown_kind", &[]);
    driver.resize(SIZES[0]);

    let shows_it_twice = |driver: &Driver| driver.screen().matches(NEEDS_NEWER).count() == 2;
    assert!(!shows_it_twice(&driver));
    let keys: [&dyn Fn(&mut Driver); 7] = [
        &|driver| driver.key(alt('x')),
        &|driver| prefix(driver, 'x'),
        &|driver| prefix(driver, 'X'),
        &|driver| prefix(driver, 'T'),
        &|driver| driver.key(alt('v')),
        &|driver| driver.key(alt('s')),
        &|driver| prefix(driver, '%'),
    ];
    for (at, press) in keys.iter().enumerate() {
        press(&mut driver);
        assert!(shows_it_twice(&driver), "{at}:\n{}", driver.screen());
        // What is typed goes nowhere, and takes the message away.
        driver.key(KeyCode::Char('q'));
        assert!(!shows_it_twice(&driver));
    }
    driver.paste("nowhere");
    assert_eq!(asked(&steady), []);
    assert_eq!(steady.terminal_inputs(), []);

    // A new Tab can go after it.
    driver.key(alt('t'));
    let after = NewTabPosition::After {
        tab_id: TabId::new(FUTURE_TAB),
    };
    assert_eq!(asked_until(&steady, 1), [new_tab(after)]);
    // The composer is as it was.
    leave_unknown(&mut driver);
    assert_hides(&driver, "nowhere");
    assert_hides(&driver, "› q");
}

/// Goes from the Tab of an unknown kind, the third, to the conversation.
fn leave_unknown(driver: &mut Driver) {
    prefix(driver, 'p');
    prefix(driver, 'p');
}

#[test]
fn a_tab_of_any_kind_moves_and_the_conversation_does_not() {
    let steady = steady_with(with_tabs(1, &[one_pane(), future(), logs()]));
    let mut driver = open_at(&steady, FUTURE_TAB, Pane::Placeholder, "");
    driver.key(alt('i'));
    let moved = with_tabs(1, &[future(), one_pane(), logs()]);
    assert_eq!(asked_until(&steady, 1), [edit(moved)]);
    driver.wait_for(is_response);
    // It is the first already, which is no error.
    prefix(&mut driver, '<');
    assert_eq!(driver.screen().matches(NEEDS_NEWER).count(), 1);
    assert_hides(&driver, "tab_future");
    driver.key(alt('o'));
    let back = with_tabs(2, &[one_pane(), future(), logs()]);
    assert_eq!(asked_until(&steady, 2)[1], edit(back));
    driver.wait_for(is_response);

    prefix(&mut driver, 'n');
    prefix(&mut driver, '<');
    let moved = with_tabs(3, &[one_pane(), logs(), future()]);
    assert_eq!(asked_until(&steady, 3)[2], edit(moved));
    driver.wait_for(is_response);
    assert_eq!(active(&driver), at(LOGS_TAB, LOGS));

    prefix(&mut driver, 'p');
    prefix(&mut driver, 'p');
    for key in ['i', 'o'] {
        driver.key(alt(key));
        assert_shows(&driver, "The conversation is always the first Tab");
    }
    assert_eq!(asked(&steady).len(), 3);
}

#[test]
fn a_thread_opens_on_the_tab_it_was_left_on() {
    let steady = steady_with(with_tabs(1, &[one_pane(), nested_logs()]));
    let mut driver = open_on(&steady, ClientState::default(), "");
    prefix(&mut driver, 'p');
    attach(&mut driver, 2);
    click_on(&mut driver, "$ echo trm_top");
    // Another View comes between.
    click_on(&mut driver, "Needs you");
    click_on(&mut driver, "Fix the build");
    attach(&mut driver, 2);
    assert_eq!(typed_into(&steady, &mut driver), TOP);
    // So does another run.
    let mut next = open_on(&steady, driver.app().remembered(), "");
    attach(&mut next, 2);
    assert_eq!(typed_into(&steady, &mut next), TOP);
    // To choose the Thread that is open means its conversation.
    click_on(&mut next, "Idle · local");
    next.key(KeyCode::Char('y'));
    assert_shows(&next, "› y");
}

fn nested_logs() -> Value {
    let beside = split("beside", &[json!({ "pane": LOGS }), json!({ "pane": TOP })]);
    a_tab(LOGS_TAB, &beside)
}

#[test]
fn a_tab_is_seen_whole_once_it_shows() {
    let steady = steady_with(with_tabs(1, &[nested(), logs()]));
    let mut driver = open_nested(&steady, TOP);
    prefix(&mut driver, 'z');
    prefix(&mut driver, 'n');
    let mut hidden = record(BELOW);
    hidden.bell_count = 1;
    put(&steady, &hidden);
    driver.wait_for(is_change);
    let tab = TabId::new(TAB);
    assert_eq!(driver.tab_mark(Some(&tab)), Some(Mark::Bell));
    assert_shows(&driver, " 2 fish \u{f009a} ");
    // The Pane that rang is behind the zoomed one.
    prefix(&mut driver, 'p');
    assert_eq!(driver.tab_mark(Some(&tab)), None);
}

#[test]
fn copy_mode_is_on_the_focused_pane() {
    let steady = steady_with(with_tabs(1, &[nested()]));
    let mut driver = open_nested(&steady, BELOW);
    prefix(&mut driver, '[');
    assert_shows(&driver, "copy mode");
    for key in ['k', 'V', 'y'] {
        driver.key(KeyCode::Char(key));
    }
    assert_eq!(driver.copied(), ["trm_below"]);
    // Another Pane doesn't take it over.
    prefix(&mut driver, '[');
    driver.key(alt(LEFT));
    assert_hides(&driver, "copy mode");
    assert_eq!(typed_into(&steady, &mut driver), IN_TAB);
}

#[test]
fn many_tabs_leave_room_for_a_message() {
    let tabs: Vec<Value> = (0..9)
        .map(|at| {
            let mut tab = future();
            tab["id"] = json!(format!("tab_{at}"));
            tab
        })
        .collect();
    let steady = steady_with(with_tabs(1, &tabs));
    let mut driver = open_at(&steady, "tab_0", Pane::Placeholder, "");
    driver.resize(SIZES[1]);
    // Any key takes away what `stead` said when it started.
    driver.key(KeyCode::Down);
    assert_shows(&driver, " 4 Tab ");
    driver.key(alt('x'));
    assert_eq!(driver.screen().matches(NEEDS_NEWER).count(), 2);
}

#[test]
fn a_page_has_no_tabs() {
    let steady = steady_with(with_tabs(1, &[one_pane()]));
    let mut driver = open_on(&steady, ClientState::default(), "");
    click_on(&mut driver, "Needs you");
    let before = driver.screen();
    for key in [LEFT, DOWN, UP, RIGHT, 'x', 'i'] {
        driver.key(alt(key));
        assert_eq!(driver.screen(), before, "{key}");
    }
    for key in ['n', 'p', 'z'] {
        prefix(&mut driver, key);
    }
    driver.key(alt('t'));
    assert_shows(&driver, "There is no Thread here for a Terminal");
    assert_eq!(asked(&steady), []);
    assert_eq!(remembered(&driver), Default::default());
}

/// A terminal Tab with one Pane, which has a name of its own if `name` says one.
fn a_tab_of(id: &str, name: Option<&str>, terminal: &str) -> Value {
    json!({ "id": id, "kind": "terminal", "name": name, "root": { "pane": terminal } })
}

/// Has the Terminal ring its bell, or write something.
fn does_something(steady: &FakeSteady, driver: &mut Driver, id: &str, rings: bool) {
    let mut record = record(id);
    record.foreground_program = Some(ForegroundProgram {
        name: "cargo".to_owned(),
        is_shell: false,
    });
    record.bell_count = u64::from(rings);
    record.output_count = 1;
    put(steady, &record);
    driver.wait_for(is_change);
}

/// The bottom bar.
fn bar(driver: &Driver) -> String {
    let screen = driver.screen();
    screen.lines().last().unwrap().to_owned()
}

#[test]
fn the_bar_marks_the_open_tab_and_those_with_a_bell_or_new_output() {
    let tabs = [
        one_pane(),
        a_tab_of("tab_tests", None, TOP),
        a_tab_of(LOGS_TAB, Some("logs"), LOGS),
    ];
    let steady = steady_with(with_tabs(1, &tabs));
    run(&steady, IN_TAB, "nvim", false);
    let mut driver = open_at(&steady, TAB, terminal_pane(IN_TAB), "");
    attach(&mut driver, 1);
    // Any key takes away what `stead` said when it started.
    assert_eq!(typed_into(&steady, &mut driver), IN_TAB);
    does_something(&steady, &mut driver, TOP, true);
    does_something(&steady, &mut driver, LOGS, false);
    assert_at_each_size(&steady, &mut driver, "tabs_marks", &[(IN_TAB, WHOLE)]);
    driver.resize(SIZES[0]);
    assert_shows(&driver, " 2 nvim  3 cargo \u{f009a}  4 logs • ");

    // Each mark goes once its Tab is the open one.
    prefix(&mut driver, 'n');
    assert!(
        bar(&driver).contains(" 3 cargo  4 logs • "),
        "{}",
        bar(&driver)
    );
    prefix(&mut driver, 'n');
    assert!(
        bar(&driver).contains(" 3 cargo  4 logs "),
        "{}",
        bar(&driver)
    );
    assert!(!bar(&driver).contains('•'), "{}", bar(&driver));
}

#[test]
fn a_bar_without_room_for_every_tab_scrolls_around_the_open_one() {
    let names: Vec<String> = (2..=13).map(|number| format!("service-{number}")).collect();
    let tabs: Vec<Value> = names
        .iter()
        .map(|name| {
            let terminal = match name.as_str() {
                "service-8" => IN_TAB.to_owned(),
                _ => format!("trm_{name}"),
            };
            a_tab_of(&format!("tab_{name}"), Some(name), &terminal)
        })
        .collect();
    let steady = steady_with(with_tabs(1, &tabs));
    let mut driver = open_at(&steady, "tab_service-8", terminal_pane(IN_TAB), "");
    attach(&mut driver, 1);
    assert_eq!(typed_into(&steady, &mut driver), IN_TAB);
    assert_at_each_size(&steady, &mut driver, "tabs_overflow", &[(IN_TAB, WHOLE)]);

    driver.resize(SIZES[1]);
    let has = |driver: &Driver, text: &str| bar(driver).contains(text);
    assert!(has(&driver, "‹") && has(&driver, "›"), "{}", bar(&driver));
    // Back to the conversation, which is the first: the ones beyond are all at its right.
    for _ in 1..8 {
        prefix(&mut driver, 'p');
    }
    assert!(
        has(&driver, " 1 \u{f036a}  2 service-2 "),
        "{}",
        bar(&driver)
    );
    assert!(has(&driver, "›") && !has(&driver, "‹"), "{}", bar(&driver));
    // And to the last one, around the start.
    prefix(&mut driver, 'p');
    assert!(has(&driver, " 13 service-13 "), "{}", bar(&driver));
    assert!(has(&driver, "‹") && !has(&driver, "›"), "{}", bar(&driver));
}

#[test]
fn a_message_takes_room_from_the_other_tabs_and_not_from_the_open_one() {
    let tabs: Vec<Value> = (0..9)
        .map(|at| a_tab_of(&format!("tab_{at}"), Some("build"), &format!("trm_{at}")))
        .collect();
    let steady = steady_with(with_tabs(1, &tabs));
    let mut driver = open_on(&steady, ClientState::default(), "");
    driver.resize(SIZES[1]);
    driver.key(alt('i'));
    let bar = bar(&driver);
    assert!(bar.contains(" 1 \u{f036a} "), "{bar}");
    assert!(
        bar.contains("The conversation is always the first Tab"),
        "{bar}"
    );
}

#[test]
fn the_tabs_table_of_config_toml_says_what_the_bar_calls_them() {
    let steady = steady_with(with_tabs(1, &[one_pane()]));
    run(&steady, IN_TAB, "nvim", false);
    let tui = SteadTui::on_device(CWD, ClientState::default()).with_home("/work");
    let mut driver = AppDriver::new(tui, steady.client());
    driver.save_config("[tabs]\npreset = 'full'\n");
    driver.tick();
    driver.wait_for(is_thread_log);
    let full = " 1 \u{f036a} ~/stead  2 \u{f36f} nvim ~/stead/trm_tab ";
    assert!(bar(&driver).contains(full), "{}", bar(&driver));

    // A change to the file shows at once.
    driver.save_config("[tabs]\nformat = '{process}:{icon}'\nicons = { nvim = 'V' }\n");
    assert!(bar(&driver).contains(" nvim:V "), "{}", bar(&driver));
}

#[test]
fn a_long_title_of_the_open_tab_is_cut_before_a_message_takes_its_place() {
    let steady = steady_with(with_tabs(1, &[one_pane()]));
    let config = "[tabs]\nformat = '{index} a title of forty columns for this Tab'\n";
    let mut driver = open_on(&steady, ClientState::default(), config);
    driver.resize(Size::new(90, 24));
    driver.key(alt('x'));
    let bar = bar(&driver);
    assert!(bar.contains(" 1 a title of forty"), "{bar}");
    assert!(bar.contains("Closing the Thread: not built yet"), "{bar}");
}
