//! Seam 1 of one-shot Tabs, popups and `[[keys.command]]`, against the scripted fake Steady: what
//! is asked of Steady, what shows, and when the program is killed.

mod common;

use std::process::Command;

use common::app_driver::{AppDriver, SIZES, SteadTui};
use common::fake_steady::FakeSteady;
use common::open_thread::{assert_hides, assert_shows, click_on, find, is_response};
use common::terminal_pane::*;
use ratatui::crossterm::event::{KeyCode, KeyModifiers, MouseButton, MouseEvent, MouseEventKind};
use serde_json::{Value, json};
use stead_cli::app::pages::route::PageRoute;
use stead_cli::app::{Launch, PopupPlace};
use stead_cli::config::ClientState;
use stead_cli::connect::EnvironmentName;
use stead_cli::geometry::Pane;
use stead_client::ClientEvent;
use stead_protocol::layout::{SplitDirection, TabId, ThreadLayout};
use stead_protocol::project::ProjectId;
use stead_protocol::request::{ErrorCode, Outcome, Page, RequestBody, RequestError, ResponseBody};
use stead_protocol::terminal::{
    NewTabPosition, TerminalEndReason, TerminalId, TerminalInputFile, TerminalKind, TerminalOnExit,
    TerminalOpen, TerminalOpenPlacement,
};
use stead_protocol::thread_log::ThreadId;

type Driver = AppDriver<SteadTui>;

/// The Terminal that Steady opens.
const NEW: &str = "trm_new";

/// How `$EDITOR` is run, or else `vi`, on the file that goes with the request.
const EDIT_FILE: &str = r#"exec /bin/sh -c 'eval "${EDITOR:-vi} \"\$@\""' sh {file}"#;

/// A command of the user's own in each `run` mode, and one that stays once it exits.
const COMMANDS: &str = r#"
[[keys.command]]
key = "prefix g"
command = "lazygit"

[[keys.command]]
key = "prefix e"
command = "yazi"
run = "tab"

[[keys.command]]
key = "prefix u"
command = "gitui"
run = "split"
on_exit = "keep"

[[keys.command]]
key = "prefix y"
command = "make check"
on_exit = "keep"
"#;

/// A Steady whose Thread's conversation has the Pane of [`a_steady`], and that opens the Terminal
/// of [`NEW`], on whose screen is this.
fn a_steady_opening(screen: &str) -> FakeSteady {
    let steady = a_steady("$ pane");
    steady.seed_terminal(&new(), size(94, 30), screen);
    opening(&steady);
    steady
}

fn new() -> TerminalId {
    TerminalId::new(NEW)
}

/// Has the index tell of the Terminal that Steady opened.
fn list_new(steady: &FakeSteady, driver: &mut Driver, ephemeral: bool) {
    let mut record = record(NEW);
    record.kind = TerminalKind::Command;
    record.ephemeral = ephemeral;
    put(steady, &record);
    driver.wait_for(is_change);
}

/// Waits until Steady has opened the popup's Terminal and its View is attached.
fn wait_for_popup(steady: &FakeSteady, driver: &mut Driver) {
    driver.wait_for(is_response);
    driver.wait_for(is_attached);
    list_new(steady, driver, true);
}

fn popup(command: &str, on_exit: TerminalOnExit) -> TerminalOpen {
    TerminalOpen {
        thread_id: Some(ThreadId::new(THREAD)),
        command: Some(command.to_owned()),
        on_exit,
        ephemeral: true,
        ..TerminalOpen::default()
    }
}

fn open(request: TerminalOpen) -> RequestBody {
    RequestBody::TerminalOpen(Box::new(request))
}

fn close(id: &str) -> RequestBody {
    RequestBody::TerminalClose {
        terminal_id: TerminalId::new(id),
    }
}

/// The Terminal that gets what is typed, by typing something.
#[track_caller]
fn typed_into(steady: &FakeSteady, driver: &mut Driver) -> String {
    let before = steady.terminal_inputs().len();
    driver.key(KeyCode::Char('k'));
    let input = common::wait_for(|| steady.terminal_inputs().get(before).cloned());
    let input = input.unwrap_or_else(|| panic!("nothing is typed:\n{}", driver.screen()));
    input.terminal_id.as_str().to_owned()
}

/// The size that Steady was last told of for the View of [`NEW`].
fn told_size(steady: &FakeSteady) -> Option<(u16, u16)> {
    let resized = steady.terminal_resizes().into_iter().rev();
    let mut resized = resized.filter(|it| it.terminal_id == new());
    resized
        .next()
        .map(|it| (it.size.columns.get(), it.size.rows.get()))
}

/// Asserts the screen at each of the supported sizes, where the Terminal of [`NEW`] has these
/// sizes of View.
#[track_caller]
fn assert_at_each_size(
    steady: &FakeSteady,
    driver: &mut Driver,
    name: &str,
    text: &str,
    sizes: [(u16, u16); 3],
) {
    for (screen, (columns, rows)) in SIZES.into_iter().zip(sizes) {
        driver.resize(screen);
        if screen != SIZES[0] {
            let told =
                common::wait_for(|| (told_size(steady) == Some((columns, rows))).then_some(()));
            assert!(told.is_some(), "{screen:?}: {:?}", told_size(steady));
        }
        steady.terminal_resync(&new(), size(columns, rows), text);
        driver.wait_for(|event| matches!(event, ClientEvent::TerminalResync { .. }));
        let suffix = format!("{}x{}", screen.width, screen.height);
        insta::with_settings!({ snapshot_suffix => suffix, omit_expression => true }, {
            insta::assert_snapshot!(name, driver.screen());
        });
    }
    driver.resize(SIZES[0]);
}

/// The sizes of a popup's View on a screen of each of [`SIZES`].
const POPUP: [(u16, u16); 3] = [(94, 30), (62, 17), (58, 18)];

/// Has Steady open the Terminal of [`NEW`].
fn opening(steady: &FakeSteady) {
    steady.respond_with(|body, _| match body {
        RequestBody::TerminalOpen(_) => Some(Outcome::Result(ResponseBody::TerminalOpened {
            terminal_id: TerminalId::new(NEW),
        })),
        RequestBody::TerminalClose { .. } => Some(Outcome::Result(ResponseBody::TerminalClosed)),
        _ => None,
    });
}

/// `stead` with the focus in the Terminal of the conversation's Pane.
fn in_pane(steady: &FakeSteady, config: &str) -> Driver {
    let mut state = ClientState::default();
    let panes = state.thread_panes.entry(ThreadId::new(THREAD)).or_default();
    panes.focus(None, Pane::Terminal(pane()));
    let mut driver = open_on(steady, state, config);
    driver.wait_for(is_attached);
    driver
}

fn one_shot_tab(command: &str, input_file: Option<TerminalInputFile>) -> RequestBody {
    RequestBody::TerminalOpen(Box::new(TerminalOpen {
        thread_id: Some(ThreadId::new(THREAD)),
        command: Some(command.to_owned()),
        on_exit: TerminalOnExit::Close,
        input_file,
        placement: Some(TerminalOpenPlacement::NewTab {
            position: NewTabPosition::AfterConversation,
        }),
        ..TerminalOpen::default()
    }))
}

fn input_file(name: &str, text: &str) -> TerminalInputFile {
    TerminalInputFile {
        name: name.to_owned(),
        bytes: text.as_bytes().to_vec(),
    }
}

#[test]
fn prefix_e_opens_the_scrollback_and_the_screen_in_the_editor_in_a_one_shot_tab() {
    // Enough lines that the first ones are only in the scrollback.
    let lines: Vec<String> = (1..=30).map(|line| format!("line {line}")).collect();
    let steady = a_steady(&format!("{}\r\n$ ", lines.join("\r\n")));
    opening(&steady);
    let mut driver = in_pane(&steady, "");
    prefix(&mut driver, 'E');
    let text = format!("{}\n$\n", lines.join("\n"));
    let file = input_file("scrollback.txt", &text);
    assert_eq!(
        asked_until(&steady, 1),
        [one_shot_tab(EDIT_FILE, Some(file))]
    );

    // The editor shows in its Tab.
    steady.seed_terminal(&new(), size(86, 36), "~ editing");
    driver.wait_for(is_response);
    list_new(&steady, &mut driver, false);
    put_and_tell(&steady, &mut driver, with_new_tab());
    driver.wait_for(is_attached);
    assert_at_each_size(&steady, &mut driver, "scrollback", "~ editing", WHOLE);
}

/// The layout with the Tab that Steady has opened for [`NEW`] after the conversation.
fn with_new_tab() -> ThreadLayout {
    let mut with_new = layout(2, json!({ "terminal": PANE, "visible": true }));
    let tab = json!({
        "id": "tab_new", "kind": "terminal", "name": null, "root": { "pane": NEW },
    });
    with_new
        .tabs
        .insert(0, serde_json::from_value(tab).unwrap());
    with_new
}

#[test]
fn a_command_runs_in_a_popup_that_floats_over_the_thread() {
    let steady = a_steady_opening("lazygit is here");
    let mut driver = in_pane(&steady, COMMANDS);
    prefix(&mut driver, 'g');
    assert_eq!(
        asked_until(&steady, 1),
        [open(popup("lazygit", TerminalOnExit::Close))]
    );
    wait_for_popup(&steady, &mut driver);
    assert_eq!(typed_into(&steady, &mut driver), NEW);
    assert_at_each_size(&steady, &mut driver, "popup", "lazygit is here", POPUP);
}

#[test]
fn a_click_outside_a_popup_keeps_it_and_its_keys_go_nowhere_else() {
    let steady = a_steady_opening("in the popup");
    let mut driver = in_pane(&steady, COMMANDS);
    prefix(&mut driver, 'g');
    wait_for_popup(&steady, &mut driver);
    // The header's title, the sidebar, and the Pane under the popup's edge.
    for outside in ["Fix the build", "stead"] {
        click_on(&mut driver, outside);
        assert_eq!(typed_into(&steady, &mut driver), NEW);
    }
    // Neither does a key of `stead`'s own that acts on what the popup covers.
    for key in ['t', 'v'] {
        driver.key(alt(key));
    }
    prefix(&mut driver, 'c');
    assert_eq!(typed_into(&steady, &mut driver), NEW);
    assert_shows(&driver, "in the popup");
    assert_eq!(asked(&steady).len(), 1);
}

#[test]
fn closing_a_popup_kills_its_program() {
    // `prefix x`, or the key that opened it again.
    for key in ['x', 'g'] {
        let steady = a_steady_opening("in the popup");
        let mut driver = in_pane(&steady, COMMANDS);
        prefix(&mut driver, 'g');
        wait_for_popup(&steady, &mut driver);
        prefix(&mut driver, key);
        assert_eq!(asked_until(&steady, 2)[1], close(NEW));
        assert_hides(&driver, "in the popup");
        // The Pane has the focus still.
        assert_eq!(typed_into(&steady, &mut driver), PANE);
    }
}

#[test]
fn a_popup_closed_before_steady_has_opened_it_is_closed_then() {
    let steady = a_steady_opening("in the popup");
    let mut driver = in_pane(&steady, COMMANDS);
    prefix(&mut driver, 'g');
    assert_shows(&driver, "Attaching…");
    prefix(&mut driver, 'x');
    assert_hides(&driver, "Attaching…");
    driver.wait_for(is_response);
    assert_eq!(asked_until(&steady, 2)[1], close(NEW));
}

#[test]
fn a_popup_closes_when_its_program_exits() {
    // Steady takes the record away. One whose holder died stays, and is closed here.
    for is_removed in [true, false] {
        let steady = a_steady_opening("in the popup");
        let mut driver = in_pane(&steady, COMMANDS);
        prefix(&mut driver, 'g');
        wait_for_popup(&steady, &mut driver);
        if is_removed {
            steady.delete_index_record("terminal", NEW);
        } else {
            steady.end_terminal(&new(), TerminalEndReason::HolderLost);
        }
        driver.wait_for(is_change);
        assert_hides(&driver, "in the popup");
        assert_eq!(typed_into(&steady, &mut driver), PANE);
        let closes = if is_removed { 1 } else { 2 };
        assert_eq!(asked_until(&steady, closes).len(), closes);
    }
}

#[test]
fn a_popup_whose_program_exits_before_its_view_attaches_goes_away() {
    // Steady has taken the Terminal away already, so it refuses the attach.
    let steady = a_steady("$ pane");
    opening(&steady);
    let mut driver = in_pane(&steady, COMMANDS);
    prefix(&mut driver, 'g');
    driver.wait_for(is_response);
    driver.wait_for(|event| matches!(event, ClientEvent::SubscribeFailed { .. }));
    assert_hides(&driver, "lazygit");
    assert_eq!(typed_into(&steady, &mut driver), PANE);
}

#[test]
fn a_full_screen_terminal_covers_a_popup_and_leaves_its_program_running() {
    let steady = a_steady_opening("in the popup");
    let sign_in = TerminalId::new("trm_sign_in");
    steady.seed_terminal(&sign_in, size(120, 39), "sign in");
    let mut driver = in_pane(&steady, COMMANDS);
    prefix(&mut driver, 'g');
    wait_for_popup(&steady, &mut driver);
    driver.open_full_screen_terminal(&sign_in, "Sign in");
    driver.wait_for(is_attached);
    assert_hides(&driver, "in the popup");
    assert_eq!(typed_into(&steady, &mut driver), "trm_sign_in");
    prefix(&mut driver, 'x');
    assert_eq!(asked_until(&steady, 2)[1], close("trm_sign_in"));
    // The Pane under the popup, and then the popup, show again.
    for _ in 0..2 {
        driver.wait_for(is_attached);
    }
    assert_shows(&driver, "in the popup");
    assert_eq!(typed_into(&steady, &mut driver), NEW);
}

#[test]
fn a_popup_that_ends_under_a_full_screen_terminal_leaves_its_copy_mode_on() {
    let steady = a_steady_opening("in the popup");
    let sign_in = TerminalId::new("trm_sign_in");
    steady.seed_terminal(&sign_in, size(120, 39), "sign in");
    let mut driver = in_pane(&steady, COMMANDS);
    prefix(&mut driver, 'g');
    wait_for_popup(&steady, &mut driver);
    driver.open_full_screen_terminal(&sign_in, "Sign in");
    driver.wait_for(is_attached);
    prefix(&mut driver, '[');
    steady.delete_index_record("terminal", NEW);
    driver.wait_for(is_change);
    // Its keys still select and copy.
    for key in ['V', 'y'] {
        driver.key(KeyCode::Char(key));
    }
    assert_eq!(driver.copied(), ["sign in"]);
}

#[test]
fn a_popup_that_keeps_stays_with_its_output_once_its_program_exits() {
    let steady = a_steady_opening("1 error");
    let mut driver = in_pane(&steady, COMMANDS);
    prefix(&mut driver, 'y');
    assert_eq!(
        asked_until(&steady, 1),
        [open(popup("make check", TerminalOnExit::Keep))]
    );
    wait_for_popup(&steady, &mut driver);
    steady.end_terminal(&new(), TerminalEndReason::Exited { code: 2 });
    driver.wait_for(is_change);
    assert_shows(&driver, "1 error");
    assert_shows(&driver, "Exit status 2");
    // Its keys don't reach the composer.
    driver.key(KeyCode::Char('q'));
    assert_hides(&driver, "› q");
    // Steady can't restart an ephemeral Terminal, so nothing offers it.
    assert_shows(&driver, "x close");
    assert_hides(&driver, "restart");
    // The help starts with the keys of an ended Terminal.
    prefix(&mut driver, '?');
    assert_shows(&driver, "Close the Terminal");
    assert_hides(&driver, "Restart the Terminal");
    driver.key(KeyCode::Esc);
    for key in [KeyCode::Char('R'), KeyCode::Enter, KeyCode::Char('x')] {
        driver.key(key);
    }
    assert_eq!(asked_until(&steady, 2)[1], close(NEW));
    // Requests arrive in order, so one to restart would be here by now.
    let restart = RequestBody::TerminalRestart { terminal_id: new() };
    let mut requests = steady.requests().into_iter();
    assert!(!requests.any(|request| request.body == restart));
    assert_hides(&driver, "1 error");
}

#[test]
fn help_and_copy_mode_open_on_a_popup_and_leave_it_open() {
    let steady = a_steady_opening("in the popup");
    let mut driver = in_pane(&steady, COMMANDS);
    prefix(&mut driver, 'g');
    wait_for_popup(&steady, &mut driver);
    prefix(&mut driver, '?');
    assert_shows(&driver, "Keys");
    driver.key(KeyCode::Esc);
    assert_hides(&driver, "Keys");

    prefix(&mut driver, '[');
    for key in ['V', 'y'] {
        driver.key(KeyCode::Char(key));
    }
    assert_eq!(driver.copied(), ["in the popup"]);
    // Nothing of the popup's is opened in a Tab under it.
    prefix(&mut driver, 'E');
    assert_shows(&driver, "can't open in a Tab");
    assert_eq!(typed_into(&steady, &mut driver), NEW);
    assert_eq!(asked(&steady).len(), 1);
}

#[test]
fn quick_select_picks_from_a_popup_and_pastes_into_it() {
    let steady = a_steady_opening("see /tmp/in-the-popup");
    let mut driver = in_pane(&steady, COMMANDS);
    prefix(&mut driver, 'g');
    wait_for_popup(&steady, &mut driver);
    prefix(&mut driver, 'f');
    driver.key(KeyCode::Char('A'));
    let input = common::wait_for(|| steady.terminal_inputs().pop());
    let input = input.expect("something is pasted");
    assert_eq!(input.terminal_id, new());
    assert_eq!(input.bytes, b"/tmp/in-the-popup");
    assert_eq!(asked(&steady).len(), 1);
}

#[test]
fn prefix_e_says_when_no_terminal_has_the_focus() {
    let steady = a_steady_opening("");
    let mut driver = open_on(&steady, ClientState::default(), "");
    prefix(&mut driver, 'E');
    assert_shows(&driver, "No Terminal has the focus");
    assert_eq!(asked(&steady), []);
}

#[test]
fn a_popups_program_gets_the_mouse_and_what_it_covers_does_not() {
    let steady = a_steady_opening("\x1b[?1000h\x1b[?1006hstatus");
    let mut driver = in_pane(&steady, "");
    driver.open_terminal_popup(Launch::command("lazygit"), PopupPlace::Here);
    wait_for_popup(&steady, &mut driver);
    let start = find(&driver, "status");
    let click = |driver: &mut Driver, column, row| {
        driver.mouse(MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column,
            row,
            modifiers: KeyModifiers::NONE,
        });
    };

    // The first is beside the popup, over the Pane under it.
    click(&mut driver, 115, 30);
    click(&mut driver, start.x + 2, start.y + 1);
    let input = common::wait_for(|| steady.terminal_inputs().first().cloned()).unwrap();
    assert_eq!(input.terminal_id, new());
    assert_eq!(input.bytes, b"\x1b[<0;3;2M");
}

#[test]
fn there_is_one_popup_at_most() {
    let steady = a_steady_opening("in the popup");
    let mut driver = in_pane(&steady, COMMANDS);
    prefix(&mut driver, 'g');
    wait_for_popup(&steady, &mut driver);
    for key in ['y', 'e', 'u'] {
        prefix(&mut driver, key);
        assert_shows(&driver, "A popup is open already");
    }
    driver.open_terminal_popup(Launch::command("htop"), PopupPlace::Here);
    assert_eq!(typed_into(&steady, &mut driver), NEW);
    assert_eq!(asked(&steady).len(), 1);
}

#[test]
fn a_popup_that_steady_cannot_open_says_why() {
    let steady = a_steady("$ pane");
    steady.respond_with(|body, _| {
        matches!(body, RequestBody::TerminalOpen(_)).then(|| {
            Outcome::Error(RequestError {
                code: ErrorCode::TerminalSpawnFailed,
                message: "there is no such shell".to_owned(),
                details: None,
            })
        })
    });
    let mut driver = in_pane(&steady, COMMANDS);
    prefix(&mut driver, 'g');
    driver.wait_for(is_response);
    assert_hides(&driver, "Attaching…");
    assert_shows(&driver, "there is no such shell");
    assert_eq!(typed_into(&steady, &mut driver), PANE);
}

#[test]
fn a_popup_over_a_page_belongs_to_its_project_or_to_none() {
    let steady = a_steady_opening("in the popup");
    let mut driver = in_pane(&steady, COMMANDS);
    driver.open_page(PageRoute::page(Page::Usage));
    prefix(&mut driver, 'g');
    let of_project = TerminalOpen {
        thread_id: None,
        project_id: Some(ProjectId::new(PROJECT)),
        ..popup("lazygit", TerminalOnExit::Close)
    };
    assert_eq!(asked_until(&steady, 1), [open(of_project)]);
    wait_for_popup(&steady, &mut driver);
    assert_at_each_size(&steady, &mut driver, "page", "in the popup", POPUP);
    prefix(&mut driver, 'g');
    assert_eq!(asked_until(&steady, 2)[1], close(NEW));

    // A page's own popup, for a folder that is in no Project.
    let pager = Launch::pager([]).with_input_file("run.log", b"it ran\n".to_vec());
    let place = PopupPlace::Directory {
        environment: EnvironmentName::Local,
        cwd: Some("/work/workflows".to_owned()),
    };
    driver.open_terminal_popup(pager, place);
    let in_folder = TerminalOpen {
        cwd: Some("/work/workflows".to_owned()),
        command: Some(r#"exec /bin/sh -c 'eval "${PAGER:-less -R} \"\$@\""' sh {file}"#.to_owned()),
        on_exit: TerminalOnExit::Close,
        input_file: Some(input_file("run.log", "it ran\n")),
        ephemeral: true,
        ..TerminalOpen::default()
    };
    assert_eq!(asked_until(&steady, 3)[2], open(in_folder));
    assert_shows(&driver, "$PAGER");
}

#[test]
fn a_popup_with_no_thread_and_no_project_names_neither() {
    let steady = a_steady_opening("in the popup");
    let mut driver = AppDriver::new(SteadTui::new("/elsewhere"), steady.client());
    driver.save_config(COMMANDS);
    driver.tick();
    driver.wait_for(|event| matches!(event, ClientEvent::EnvironmentIndexSnapshot { .. }));
    driver.open_page(PageRoute::page(Page::Workflows));
    let place = PopupPlace::Directory {
        environment: EnvironmentName::Local,
        cwd: None,
    };
    driver.open_terminal_popup(Launch::command("make test"), place);
    let bare = TerminalOpen {
        thread_id: None,
        ..popup("make test", TerminalOnExit::Close)
    };
    assert_eq!(asked_until(&steady, 1), [open(bare)]);
    wait_for_popup(&steady, &mut driver);
    assert_at_each_size(&steady, &mut driver, "no_project", "in the popup", POPUP);

    // Nor does a command's, which falls back to `$HOME` in the same way.
    prefix(&mut driver, 'x');
    prefix(&mut driver, 'g');
    let bare = TerminalOpen {
        thread_id: None,
        ..popup("lazygit", TerminalOnExit::Close)
    };
    assert_eq!(asked_until(&steady, 3)[2], open(bare));
}

#[test]
fn a_popup_on_another_environment_is_not_opened_on_this_one() {
    let steady = a_steady_opening("in the popup");
    let mut driver = in_pane(&steady, "");
    let place = PopupPlace::Directory {
        environment: EnvironmentName::Named("vps".to_owned()),
        cwd: None,
    };
    driver.open_terminal_popup(Launch::command("make test"), place);
    assert_shows(&driver, "A popup on vps: not built yet");
    assert_eq!(typed_into(&steady, &mut driver), PANE);
    assert_eq!(asked(&steady), []);
}

/// The request for a command in a place of the Thread's layout.
fn placed(command: &str, on_exit: TerminalOnExit, placement: TerminalOpenPlacement) -> RequestBody {
    open(TerminalOpen {
        ephemeral: false,
        placement: Some(placement),
        ..popup(command, on_exit)
    })
}

#[test]
fn a_command_runs_in_a_new_tab_and_goes_there() {
    let steady = a_steady_opening("yazi is here");
    let mut driver = in_pane(&steady, COMMANDS);
    prefix(&mut driver, 'e');
    let new_tab = TerminalOpenPlacement::NewTab {
        position: NewTabPosition::AfterConversation,
    };
    assert_eq!(
        asked_until(&steady, 1),
        [placed("yazi", TerminalOnExit::Close, new_tab)]
    );
    driver.wait_for(is_response);
    list_new(&steady, &mut driver, false);
    put_and_tell(&steady, &mut driver, with_new_tab());
    driver.wait_for(is_attached);
    assert_eq!(typed_into(&steady, &mut driver), NEW);
    assert_at_each_size(&steady, &mut driver, "tab", "yazi is here", WHOLE);

    // It closes with its program, and `stead` is where it came from.
    steady.delete_index_record("terminal", NEW);
    driver.wait_for(is_change);
    put_and_tell(
        &steady,
        &mut driver,
        layout(3, json!({ "terminal": PANE, "visible": true })),
    );
    driver.wait_for(is_attached);
    assert_eq!(typed_into(&steady, &mut driver), PANE);
}

/// The sizes of the View of a Terminal that has a whole Tab.
const WHOLE: [(u16, u16); 3] = [(86, 36), (46, 20), (60, 16)];

#[test]
fn a_command_splits_the_pane_of_a_terminal_tab() {
    let steady = a_steady_opening("gitui is here");
    let mut state = ClientState::default();
    let panes = state.thread_panes.entry(ThreadId::new(THREAD)).or_default();
    let in_tab = Pane::Terminal(TerminalId::new(IN_TAB));
    panes.focus(Some(TabId::new(TAB)), in_tab);
    steady.seed_terminal(&TerminalId::new(IN_TAB), size(86, 36), "$ tab");
    let mut driver = open_on(&steady, state, COMMANDS);
    driver.wait_for(is_attached);
    prefix(&mut driver, 'u');
    let split = TerminalOpenPlacement::Split {
        terminal_id: TerminalId::new(IN_TAB),
        direction: SplitDirection::Beside,
    };
    assert_eq!(
        asked_until(&steady, 1),
        [placed("gitui", TerminalOnExit::Keep, split)]
    );
    driver.wait_for(is_response);
    let mut split = layout(2, json!({ "terminal": PANE, "visible": true }));
    let beside = json!({ "split": "beside", "children": [
        { "weight": 1.0, "node": { "pane": IN_TAB } },
        { "weight": 1.0, "node": { "pane": NEW } },
    ] });
    let tab = json!({ "id": TAB, "kind": "terminal", "name": null, "root": beside });
    split.tabs[0] = serde_json::from_value(tab).unwrap();
    list_new(&steady, &mut driver, false);
    put_and_tell(&steady, &mut driver, split);
    driver.wait_for(is_attached);
    assert_eq!(typed_into(&steady, &mut driver), NEW);
    assert_at_each_size(
        &steady,
        &mut driver,
        "split",
        "gitui is here",
        [(42, 36), (22, 20), (60, 16)],
    );
}

#[test]
fn a_command_splits_the_conversation_into_its_terminal_pane() {
    let steady = a_steady_opening("gitui is here");
    put_layout(&steady, layout(1, Value::Null));
    let mut driver = open_on(&steady, ClientState::default(), COMMANDS);
    prefix(&mut driver, 'u');
    let pane = TerminalOpenPlacement::ConversationPane;
    assert_eq!(
        asked_until(&steady, 1),
        [placed("gitui", TerminalOnExit::Keep, pane)]
    );
    driver.wait_for(is_response);
    list_new(&steady, &mut driver, false);
    put_and_tell(
        &steady,
        &mut driver,
        layout(2, json!({ "terminal": NEW, "visible": true })),
    );
    driver.wait_for(is_attached);
    assert_eq!(typed_into(&steady, &mut driver), NEW);

    // That Pane doesn't split.
    prefix(&mut driver, 'u');
    assert_shows(&driver, "split from a terminal Tab");
    assert_eq!(asked(&steady).len(), 1);
}

#[test]
fn a_tab_or_a_split_needs_a_thread() {
    let steady = a_steady_opening("");
    let mut driver = in_pane(&steady, COMMANDS);
    driver.open_page(PageRoute::page(Page::Usage));
    for key in ['e', 'u'] {
        prefix(&mut driver, key);
        assert_shows(&driver, "There is no Thread here for a Terminal");
    }
    assert_eq!(asked(&steady), []);
}

#[test]
fn a_one_shot_tab_takes_an_editor_its_arguments_and_a_file() {
    let steady = a_steady_opening("");
    let mut driver = in_pane(&steady, "");
    driver.open_one_shot_tab(Launch::editor(["+12", "src/main.rs"]));
    let edit = r#"exec /bin/sh -c 'eval "${EDITOR:-vi} \"\$@\""' sh '+12' 'src/main.rs'"#;
    assert_eq!(asked_until(&steady, 1), [one_shot_tab(edit, None)]);
}

/// What the editor or pager of a launch is run with, by a shell that has these variables. The
/// input file's `{file}` is what Steady puts in its place.
fn arguments_of(steady: &FakeSteady, driver: &mut Driver, launch: Launch, value: &str) -> String {
    let before = asked(steady).len();
    driver.open_one_shot_tab(launch);
    let asked = asked_until(steady, before + 1);
    let RequestBody::TerminalOpen(request) = &asked[before] else {
        panic!("not a Terminal: {:?}", asked[before]);
    };
    let command = request.command.as_ref().unwrap();
    let command = command.replace("{file}", "'/run/steady/a file'");
    let output = Command::new("sh")
        .args(["-c", &command])
        .env("EDITOR", value)
        .env("PAGER", value)
        .output()
        .unwrap();
    driver.wait_for(is_response);
    String::from_utf8(output.stdout).unwrap()
}

#[test]
fn the_shell_gives_the_editor_and_the_pager_every_argument_whole() {
    let steady = a_steady_opening("");
    let mut driver = in_pane(&steady, "");
    let awkward = ["+12", "it's a \\ \"name\" $HOME; `x`"];
    // A value with a flag of its own.
    let printed = arguments_of(
        &steady,
        &mut driver,
        Launch::editor(awkward),
        "printf [%s] --wait",
    );
    assert_eq!(printed, "[--wait][+12][it's a \\ \"name\" $HOME; `x`]");
    let file = Launch::pager([]).with_input_file("a.diff", Vec::new());
    let printed = arguments_of(&steady, &mut driver, file, "printf [%s]");
    assert_eq!(printed, "[/run/steady/a file]");
}
