//! Seam 1 of quick select, against the scripted fake Steady: what it shows over a Terminal and over
//! the conversation, what it puts on the clipboard and what it pastes.

mod common;

use common::app_driver::{AppDriver, SIZES, SteadTui};
use common::fake_steady::FakeSteady;
use common::open_thread::{
    self, Log, TOGGLE_SIDEBAR, assert_hides, assert_shows, completed, control, find, set_turn,
    started, text, type_text, user, wheel,
};
use common::terminal_pane::*;
use ratatui::crossterm::event::{KeyCode, MouseButton, MouseEvent, MouseEventKind};
use ratatui::layout::{Position, Size};
use ratatui::style::{Color, Modifier};
use stead_client::ClientEvent;
use stead_protocol::terminal::TerminalEndReason;

type Driver = AppDriver<SteadTui>;

/// What a program has printed, with one of everything that can be picked.
const OUTPUT: &str = "$ git push\r\nTo ssh://git@host.dev/a.git\r\n   357fd4d..9def102  main\r\n\
                      error at src/main.rs:12:5\r\nsee /var/log/build.log\r\n\
                      ping 192.168.0.1 fe80::1\r\n$ ";

/// `stead` with the Thread open, and the Pane attached and focused.
fn in_pane(steady: &FakeSteady) -> Driver {
    let mut driver = AppDriver::new(SteadTui::new(CWD), steady.client());
    driver.tick();
    driver.wait_for(|event| matches!(event, ClientEvent::TerminalAttached { .. }));
    // Over the conversation and the sidebar.
    driver.key(KeyCode::Esc);
    driver.key(KeyCode::Esc);
    for _ in 0..2 {
        driver.key(control('w'));
        driver.key(KeyCode::Char('w'));
    }
    driver
}

/// What has been typed or pasted into the Terminals so far, one string for each time, once there
/// are this many. Ask for one more than a key that must not arrive, after one that does.
fn sent(steady: &FakeSteady, count: usize) -> Vec<String> {
    common::wait_for(|| (steady.terminal_inputs().len() >= count).then_some(()));
    let inputs = steady.terminal_inputs().into_iter();
    let inputs = inputs.map(|input| String::from_utf8(input.bytes).unwrap());
    inputs.collect()
}

fn quick_select(driver: &mut Driver) {
    prefix(driver, 'f');
}

/// The screen without word of a copy, which stays until the next key.
fn without_notice(driver: &Driver) -> String {
    driver.screen().replace("Copied", "      ")
}

/// Asserts the screen under this name and the current size.
fn assert_screen(driver: &Driver, name: &str, size: Size) {
    let suffix = format!("{}x{}", size.width, size.height);
    insta::with_settings!({ snapshot_suffix => suffix, omit_expression => true }, {
        insta::assert_snapshot!(name, driver.screen());
    });
}

/// The label that is drawn over the start of what shows as `rest` after it.
#[track_caller]
fn label_before(driver: &Driver, rest: &str) -> String {
    let at = find(driver, rest);
    let before = Position::new(at.x - 1, at.y);
    driver.buffer()[before].symbol().to_owned()
}

#[test]
fn quick_select_on_a_terminal_copies_and_pastes_what_a_label_is_on() {
    let steady = a_steady("");
    let mut driver = in_pane(&steady);
    for size in SIZES {
        driver.resize(size);
        resync(&steady, &mut driver, view_size(size), "");
        write(&steady, &mut driver, OUTPUT);
        let before = without_notice(&driver);
        quick_select(&mut driver);
        assert_screen(&driver, "terminal", size);

        // The one nearest the cursor.
        assert_eq!(label_before(&driver, "92.168.0.1"), "a", "{size}");
        driver.key(KeyCode::Char('a'));
        assert_eq!(driver.copied().pop().unwrap(), "192.168.0.1");
        assert_shows(&driver, "Copied");
        // The Terminal is back as it was, with the keys, and the program got none of them.
        assert_eq!(without_notice(&driver), before, "{size}");
    }
    driver.key(KeyCode::Char('z'));
    assert_eq!(sent(&steady, 1), ["z"]);

    let copied = driver.copied().len();
    quick_select(&mut driver);
    assert_eq!(label_before(&driver, "rc/main.rs:12:5"), "f");
    driver.key(KeyCode::Char('F'));
    assert_hides(&driver, "quick select");
    assert_eq!(driver.copied().len(), copied);
    assert_eq!(sent(&steady, 2), ["z", "src/main.rs:12:5"]);

    // A program that asked for bracketed paste gets one.
    write(&steady, &mut driver, "\x1b[?2004h");
    quick_select(&mut driver);
    driver.key(KeyCode::Char('A'));
    assert_eq!(sent(&steady, 3)[2..], ["\x1b[200~192.168.0.1\x1b[201~"]);
}

#[test]
fn labels_narrow_down_as_they_are_typed_and_keep_on_their_rows() {
    let steady = a_steady("");
    let mut driver = in_pane(&steady);
    let width = view_size(SIZES[0]).columns.get();
    // Ten of them, so that the two furthest from the cursor get two letters. The furthest one
    // starts in the last column, and the next has a wide character.
    let at_end = " ".repeat(usize::from(width) - 1);
    let paths: String = (1..=8).map(|at| format!("/p/{at}\r\n")).collect();
    write(
        &steady,
        &mut driver,
        &format!("{at_end}/end\r\n/\u{754c}/wide\r\n{paths}$ "),
    );
    quick_select(&mut driver);
    // The wide character that the label covers half of is blank.
    assert_shows(&driver, "la /wide");
    assert_shows(&driver, "ap/8");

    // At the end of its row, a label moves left to show all of it.
    let next_row = find(&driver, "end ");
    let last = Position::new(next_row.x + width - 2, next_row.y - 1);
    let shown = |driver: &Driver, at: Position| {
        let cell = &driver.buffer()[at];
        (cell.symbol().to_owned(), cell.fg, cell.bg)
    };
    let label = |key: &str| (key.to_owned(), Color::Black, Color::Yellow);
    assert_eq!(shown(&driver, last), label("l"));
    assert_eq!(
        shown(&driver, Position::new(last.x + 1, last.y)),
        label("s")
    );
    // What it has found stands out from the rest.
    let found = &driver.buffer()[find(&driver, "/8")];
    assert_eq!(found.fg, Color::Yellow);
    assert!(found.modifier.contains(Modifier::UNDERLINED));

    driver.key(KeyCode::Char('l'));
    // Only the labels that go on from it stay, with what is typed set apart.
    assert_shows(&driver, "/p/8");
    assert_shows(&driver, "la /wide");
    assert_eq!(
        shown(&driver, last),
        ("l".to_owned(), Color::Yellow, Color::DarkGray)
    );
    driver.key(KeyCode::Char('a'));
    assert_eq!(driver.copied(), ["/\u{754c}/wide"]);
}

#[test]
fn quick_select_works_on_a_full_screen_terminal() {
    let steady = a_steady("made /tmp/out\r\n$ ");
    let mut driver = in_pane(&steady);
    driver.open_full_screen_terminal(&pane(), "Sign in");
    quick_select(&mut driver);
    assert_shows(&driver, "quick select");
    driver.key(KeyCode::Char('a'));
    assert_eq!(driver.copied(), ["/tmp/out"]);
    assert_hides(&driver, "quick select");
}

#[test]
fn escape_leaves_quick_select_as_the_screen_was() {
    let steady = a_steady(OUTPUT);
    let mut driver = in_pane(&steady);
    let before = driver.screen();
    let cursor = driver.cursor().unwrap().0;
    quick_select(&mut driver);
    assert_shows(&driver, "quick select");
    assert_eq!(driver.cursor(), None);

    // Under a popup, the keys are the popup's, which lists quick select's own.
    driver.key(KeyCode::F(1));
    assert_shows(&driver, "Copy what it is on and leave");
    driver.key(KeyCode::Esc);
    assert_shows(&driver, "quick select");

    // Neither a key that no label starts with nor pasted text does anything.
    type_text(&mut driver, "xq");
    driver.paste("rm -rf .");
    assert_shows(&driver, "quick select");
    driver.key(KeyCode::Esc);
    assert_eq!(driver.screen(), before);
    assert_eq!(driver.cursor().unwrap().0, cursor);
    assert_eq!(driver.copied(), Vec::<String>::new());
    driver.key(KeyCode::Char('z'));
    assert_eq!(sent(&steady, 1), ["z"]);
}

#[test]
fn the_mouse_moves_nothing_under_the_labels() {
    let steady = a_steady("");
    let mut driver = in_pane(&steady);
    let lines: String = (1..=40).map(|at| format!("/line/{at}\r\n")).collect();
    // The program asks for the mouse.
    write(
        &steady,
        &mut driver,
        &format!("{lines}$ \x1b[?1000h\x1b[?1006h"),
    );
    quick_select(&mut driver);
    let before = driver.screen();
    let at = find(&driver, "line/40");
    for kind in [
        MouseEventKind::ScrollUp,
        MouseEventKind::ScrollDown,
        MouseEventKind::Down(MouseButton::Left),
        MouseEventKind::Drag(MouseButton::Left),
        MouseEventKind::Up(MouseButton::Left),
    ] {
        driver.mouse(MouseEvent {
            column: at.x,
            row: at.y,
            ..wheel(kind)
        });
        assert_eq!(driver.screen(), before, "{kind:?}");
    }
    assert_eq!(driver.copied(), Vec::<String>::new());
    driver.key(KeyCode::Esc);
    driver.key(KeyCode::Char('z'));
    assert_eq!(sent(&steady, 1), ["z"]);
}

#[test]
fn quick_select_labels_what_a_scrolled_back_terminal_shows() {
    let steady = a_steady("");
    let mut driver = in_pane(&steady);
    let lines: String = (1..=60).map(|at| format!("/line/{at}\r\n")).collect();
    write(&steady, &mut driver, &lines);
    let at = find(&driver, "/line/60");
    for _ in 0..10 {
        driver.mouse(MouseEvent {
            column: at.x,
            row: at.y,
            ..wheel(MouseEventKind::ScrollUp)
        });
    }
    assert_hides(&driver, "/line/60");
    let before = driver.screen();
    quick_select(&mut driver);
    // The lowest line that shows is the nearest to the cursor, which is further down.
    driver.key(KeyCode::Char('a'));
    let lowest = driver.copied().pop().unwrap();
    assert!(before.contains(&lowest), "{lowest} in:\n{before}");
    assert_eq!(without_notice(&driver), before);
}

#[test]
fn a_terminal_without_anything_to_pick_or_with_an_ended_program_says_so() {
    let steady = a_steady("$ ");
    let mut driver = in_pane(&steady);
    quick_select(&mut driver);
    assert_shows(&driver, "Nothing to quick select here");
    type_text(&mut driver, "a");
    assert_eq!(sent(&steady, 1), ["a"]);

    write(&steady, &mut driver, "made /tmp/out\r\n");
    steady.end_terminal(&pane(), TerminalEndReason::Exited { code: 3 });
    driver.wait_for(|event| matches!(event, ClientEvent::EnvironmentIndexChange { .. }));
    quick_select(&mut driver);
    driver.key(KeyCode::Char('A'));
    assert_shows(&driver, "Nothing was pasted: the program has ended");
    // Had the label been pasted, it would have come before this.
    assert_eq!(sent(&steady, 1), ["a"]);
}

#[test]
fn a_change_of_size_leaves_quick_select() {
    let steady = a_steady("");
    let mut driver = in_pane(&steady);
    let lines: String = (1..=40).map(|at| format!("/line/{at}\r\n")).collect();
    write(&steady, &mut driver, &lines);
    quick_select(&mut driver);
    assert_shows(&driver, "quick select");
    // Its labels are for what showed at the old size.
    driver.resize(SIZES[1]);
    assert_hides(&driver, "quick select");
    assert_eq!(driver.copied(), Vec::<String>::new());
}

const REPLY: &str = "The build failed in `crates/a/src/lib.rs:7`, which 357fd4d broke.\n\n\
                     - See https://a.dev/docs/features/renaming-a-feature-across-a-workspace for \
                     how to rename it\n- Done";

/// The Thread with a conversation, without the sidebar.
fn a_conversation<'a>(steady: &'a FakeSteady, log: &mut Log<'a>) -> Driver {
    log.append([
        user("m1", "Why is the build red?"),
        started(),
        set_turn("m1"),
        text("a1", "assistant_message", REPLY),
        completed("end"),
    ]);
    let mut driver = open_thread::open(steady);
    driver.key(TOGGLE_SIDEBAR);
    driver.tick();
    driver
}

#[test]
fn the_first_label_is_nearest_the_cursor_that_shows() {
    let steady = FakeSteady::new();
    let mut log = Log::new(&steady);
    log.append([
        user("m1", "Where is it?"),
        started(),
        set_turn("m1"),
        text("a1", "assistant_message", "/the/first\n\n/the/last"),
        completed("end"),
    ]);
    let mut driver = open_thread::open(&steady);
    driver.tick();
    // The composer's is below the conversation.
    quick_select(&mut driver);
    driver.key(KeyCode::Char('a'));
    assert_eq!(driver.copied().pop().unwrap(), "/the/last");

    // The conversation's is on the first line of its last block.
    driver.key(KeyCode::Esc);
    driver.key(KeyCode::Esc);
    quick_select(&mut driver);
    // The sidebar takes a part of the width, which the rows were laid out for.
    driver.key(TOGGLE_SIDEBAR);
    assert_hides(&driver, "quick select");
    quick_select(&mut driver);
    driver.key(KeyCode::Char('a'));
    assert_eq!(driver.copied().pop().unwrap(), "/the/first");
}

#[test]
fn quick_select_on_the_conversation_copies_and_pastes_into_the_composer() {
    let steady = FakeSteady::new();
    let mut log = Log::new(&steady);
    let mut driver = a_conversation(&steady, &mut log);
    type_text(&mut driver, "look at ");
    let url = "https://a.dev/docs/features/renaming-a-feature-across-a-workspace";
    for size in SIZES {
        driver.resize(size);
        let before = without_notice(&driver);
        quick_select(&mut driver);
        assert_screen(&driver, "conversation", size);
        let label = label_before(&driver, "ttps://a.dev");
        type_text(&mut driver, &label);
        // All of an address that wraps.
        assert_eq!(driver.copied().pop().unwrap(), url, "{size}");
        // The composer has the focus again, and its text.
        assert_eq!(without_notice(&driver), before, "{size}");
    }

    quick_select(&mut driver);
    let label = label_before(&driver, "rates/a/src/lib.rs:7");
    type_text(&mut driver, &label.to_uppercase());
    assert_hides(&driver, "quick select");
    assert_shows(&driver, "› look at crates/a/src/lib.rs:7");
    // The composer has the keys.
    type_text(&mut driver, " now");
    assert_shows(&driver, "› look at crates/a/src/lib.rs:7 now");
}
