//! Seam 1 of the mouse on Terminals and the conversation, against the scripted fake Steady: what a
//! program gets of it, how the wheel scrolls, and what a selection puts on the clipboard.

mod common;

use common::app_driver::{AppDriver, SIZES, SteadTui};
use common::fake_steady::FakeSteady;
use common::open_thread::{
    self, Log, TOGGLE_SIDEBAR, assert_hides, assert_shows, completed, control, create, find,
    set_turn, started, text, tool, user,
};
use common::terminal_pane::*;
use ratatui::crossterm::event::{KeyCode, KeyModifiers, MouseButton, MouseEvent, MouseEventKind};
use ratatui::layout::{Position, Size};
use ratatui::style::{Color, Modifier};
use serde_json::json;
use stead_protocol::terminal::TerminalEndReason;

type Driver = AppDriver<SteadTui>;

const LEFT: MouseButton = MouseButton::Left;

/// The modes of a program that wants clicks, drags and the wheel, in SGR.
const TRACKING: &str = "\x1b[?1002h\x1b[?1006h";

/// `stead` with the Thread open, and the Pane attached, with the focus in the composer.
fn attached(steady: &FakeSteady) -> Driver {
    let mut driver = AppDriver::new(SteadTui::new(CWD), steady.client());
    driver.tick();
    driver.wait_for(is_attached);
    driver
}

/// The same with the focus in the Pane.
fn in_pane(steady: &FakeSteady) -> Driver {
    let mut driver = attached(steady);
    // Over the conversation and the sidebar.
    driver.key(KeyCode::Esc);
    driver.key(KeyCode::Esc);
    for _ in 0..2 {
        driver.key(control('w'));
        driver.key(KeyCode::Char('w'));
    }
    driver
}

/// The place this many columns and rows from `from`.
fn off(from: Position, columns: u16, rows: u16) -> Position {
    Position::new(from.x + columns, from.y + rows)
}

fn mouse(driver: &mut Driver, kind: MouseEventKind, at: Position, modifiers: KeyModifiers) {
    driver.mouse(MouseEvent {
        kind,
        column: at.x,
        row: at.y,
        modifiers,
    });
}

fn plain(driver: &mut Driver, kind: MouseEventKind, at: Position) {
    mouse(driver, kind, at, KeyModifiers::NONE);
}

fn press(driver: &mut Driver, at: Position) {
    plain(driver, MouseEventKind::Down(LEFT), at);
}

fn release(driver: &mut Driver, at: Position) {
    plain(driver, MouseEventKind::Up(LEFT), at);
}

fn click(driver: &mut Driver, at: Position) {
    press(driver, at);
    release(driver, at);
}

/// What the program has got so far, up to a `.` that is typed now.
#[track_caller]
fn sent(steady: &FakeSteady, driver: &mut Driver) -> String {
    let all = || {
        let inputs = steady.terminal_inputs().into_iter();
        let bytes: Vec<u8> = inputs.flat_map(|input| input.bytes).collect();
        String::from_utf8(bytes).unwrap()
    };
    let dots = all().matches('.').count();
    driver.key(KeyCode::Char('.'));
    let all = common::wait_for(|| Some(all()).filter(|all| all.matches('.').count() > dots));
    let all = all.unwrap_or_else(|| panic!("nothing is typed:\n{}", driver.screen()));
    let before = all.strip_suffix('.').unwrap();
    let since = before.rsplit_once('.').map_or(before, |(_, since)| since);
    since.to_owned()
}

#[test]
fn a_program_that_tracks_the_mouse_gets_clicks_drags_and_the_wheel() {
    let steady = a_steady(&format!("{TRACKING}program"));
    let mut driver = in_pane(&steady);
    let start = find(&driver, "program");

    press(&mut driver, off(start, 4, 2));
    plain(&mut driver, MouseEventKind::Drag(LEFT), off(start, 6, 3));
    release(&mut driver, off(start, 6, 3));
    assert_eq!(
        sent(&steady, &mut driver),
        "\x1b[<0;5;3M\x1b[<32;7;4M\x1b[<0;7;4m"
    );

    let right = MouseButton::Right;
    plain(&mut driver, MouseEventKind::Down(right), start);
    plain(&mut driver, MouseEventKind::Up(right), start);
    plain(&mut driver, MouseEventKind::ScrollUp, off(start, 1, 0));
    plain(&mut driver, MouseEventKind::ScrollDown, off(start, 1, 0));
    assert_eq!(
        sent(&steady, &mut driver),
        "\x1b[<2;1;1M\x1b[<2;1;1m\x1b[<64;2;1M\x1b[<65;2;1M"
    );

    // A drag that leaves the Pane stops at its edge.
    press(&mut driver, off(start, 3, 2));
    plain(&mut driver, MouseEventKind::Drag(LEFT), Position::new(0, 0));
    release(&mut driver, Position::new(0, 0));
    assert_eq!(
        sent(&steady, &mut driver),
        "\x1b[<0;4;3M\x1b[<32;1;1M\x1b[<0;1;1m"
    );
    assert_eq!(driver.copied(), Vec::<String>::new());
}

#[test]
fn the_click_that_focuses_a_pane_is_not_its_programs() {
    let steady = a_steady(&format!("{TRACKING}program"));
    let mut driver = attached(&steady);
    let start = find(&driver, "program");

    click(&mut driver, start);
    assert_eq!(sent(&steady, &mut driver), "");

    click(&mut driver, start);
    assert_eq!(sent(&steady, &mut driver), "\x1b[<0;1;1M\x1b[<0;1;1m");
}

#[test]
fn a_held_ctrl_backslash_reaches_the_program_before_the_mouse_does() {
    let steady = a_steady(&format!("{TRACKING}program"));
    let mut driver = in_pane(&steady);
    let start = find(&driver, "program");

    driver.key(control('\\'));
    plain(&mut driver, MouseEventKind::ScrollUp, start);
    assert_eq!(sent(&steady, &mut driver), "\x1c\x1b[<64;1;1M");
}

/// Thirty lines, of which the Pane shows the last ones.
fn thirty_lines() -> String {
    let lines: Vec<String> = (1..=30).map(|at| format!("line {at:02}")).collect();
    lines.join("\r\n")
}

fn wheel_up(driver: &mut Driver, at: Position) {
    plain(driver, MouseEventKind::ScrollUp, at);
}

fn wheel_down(driver: &mut Driver, at: Position) {
    plain(driver, MouseEventKind::ScrollDown, at);
}

#[test]
fn the_wheel_scrolls_back_until_the_bottom_while_keys_go_to_the_program() {
    let steady = a_steady(&thirty_lines());
    let mut driver = in_pane(&steady);
    let at = find(&driver, "line 30");
    let bottom = driver.screen();
    assert_hides(&driver, "line 14");

    wheel_up(&mut driver, at);
    assert_shows(&driver, "scrolled up 3 lines");
    assert_shows(&driver, "line 14");
    assert_hides(&driver, "line 28");
    // The program's cursor is below what shows.
    assert_eq!(driver.cursor(), None);

    // The keys are the program's, and what it prints doesn't move what is read.
    driver.key(KeyCode::Char('q'));
    driver.key(KeyCode::Esc);
    assert_eq!(sent(&steady, &mut driver), "q\x1b");
    write(&steady, &mut driver, "\r\nline 31");
    assert_shows(&driver, "scrolled up 4 lines");
    assert_shows(&driver, "line 14");
    assert_hides(&driver, "line 31");

    // A new snapshot of the same program leaves it there.
    let again = format!("{}\r\nline 31", thirty_lines());
    resync(&steady, &mut driver, size(86, 14), &again);
    assert_shows(&driver, "scrolled up 4 lines");

    wheel_down(&mut driver, at);
    assert_shows(&driver, "scrolled up 1 line");
    wheel_down(&mut driver, at);
    assert_hides(&driver, "scrolled up");
    assert_shows(&driver, "line 31");

    // Back at the bottom, the screen is as it would have been.
    resync(&steady, &mut driver, size(86, 14), &thirty_lines());
    assert_eq!(driver.screen(), bottom);
}

#[test]
fn a_program_that_has_ended_no_longer_has_the_mouse() {
    let steady = a_steady(&format!("{TRACKING}{}", thirty_lines()));
    let mut driver = in_pane(&steady);
    steady.end_terminal(&pane(), TerminalEndReason::Exited { code: 1 });
    driver.wait_for(is_change);
    let at = find(&driver, "line 30");

    wheel_up(&mut driver, at);
    assert_shows(&driver, "scrolled up 3 lines");
    let line = find(&driver, "line 20");
    drag(&mut driver, line, off(line, 6, 0), KeyModifiers::NONE);
    assert_eq!(driver.copied(), ["line 20"]);
    assert_eq!(steady.terminal_inputs(), []);
}

/// Lines `from` to `to`, as a program prints them one below the other.
fn numbered(from: u32, to: u32) -> String {
    let lines: Vec<String> = (from..=to).map(|at| format!("line {at:02}")).collect();
    lines.join("\r\n")
}

/// Turns the wheel up until it gets no further.
fn wheel_to_the_top(driver: &mut Driver, at: Position) {
    for _ in 0..40 {
        wheel_up(driver, at);
    }
}

/// The text of the first row of the Pane's screen, under the border that says how far back it is.
#[track_caller]
fn top_row(driver: &Driver) -> String {
    let at = find(driver, "scrolled up");
    let screen = driver.screen();
    let row = screen.lines().nth(usize::from(at.y) + 1).unwrap();
    // After the quote, the sidebar and its border.
    let text: String = row.chars().skip(35).collect();
    text.trim_end_matches('"').trim_end().to_owned()
}

#[test]
fn the_wheel_reaches_the_first_line_of_a_program_that_has_ended() {
    // The line that says how it ended hides a row, with scrollback above it or without.
    for last in [30, 14] {
        let steady = a_steady(&numbered(1, last));
        let mut driver = in_pane(&steady);
        steady.end_terminal(&pane(), TerminalEndReason::Exited { code: 0 });
        driver.wait_for(is_change);
        assert_hides(&driver, "line 01");
        let at = find(&driver, &format!("line {last}"));

        wheel_to_the_top(&mut driver, at);
        assert_eq!(top_row(&driver), "line 01", "of {last}");
        assert_shows(&driver, &format!("scrolled up {} line", last - 13));

        for _ in 0..40 {
            wheel_down(&mut driver, at);
        }
        assert_hides(&driver, "scrolled up");
        assert_hides(&driver, "line 01");
        assert_shows(&driver, &format!("line {last}"));
    }
}

#[test]
fn a_view_shorter_than_its_terminal_scrolls_over_the_rows_it_hides() {
    // The cursor is on row 45 of 50, so the Pane's 14 rows hide 32 above, with scrollback over
    // them or without.
    for last in [46, 80] {
        let steady = a_steady("");
        let mut driver = in_pane(&steady);
        // Without scrollback, the cursor stays above the empty rows at the bottom.
        let below = if last == 46 {
            ""
        } else {
            "\r\n\r\n\r\n\r\n\x1b[4A"
        };
        let screen = format!("{}{below}", numbered(1, last));
        resync(&steady, &mut driver, size(86, 50), &screen);
        let first_shown = format!("line {:02}", last - 13);
        let at = find(&driver, &first_shown);
        let live = driver.screen();

        wheel_up(&mut driver, at);
        assert_eq!(top_row(&driver), format!("line {:02}", last - 16));
        assert_shows(&driver, "scrolled up 3 lines");

        wheel_to_the_top(&mut driver, at);
        assert_eq!(top_row(&driver), "line 01", "of {last}");
        assert_eq!(driver.cursor(), None);

        // The keys are still the program's, and what it does with its cursor doesn't move what
        // is read.
        write(&steady, &mut driver, "\x1b[H");
        assert_eq!(top_row(&driver), "line 01");

        let line = find(&driver, "line 02");
        drag(&mut driver, line, off(line, 6, 0), KeyModifiers::NONE);
        assert_eq!(driver.copied().last().unwrap(), "line 02");
        // Copy mode starts on what shows.
        prefix(&mut driver, '[');
        assert_shows(&driver, "line 01");
        driver.key(KeyCode::Char('q'));

        // Back where it was.
        write(&steady, &mut driver, "\x1b[46;8H");
        for _ in 0..40 {
            wheel_down(&mut driver, at);
        }
        assert_hides(&driver, "scrolled up");
        assert_eq!(driver.screen().replace("Copied", "      "), live);
    }
}

#[test]
fn what_is_read_among_the_hidden_rows_stays_while_output_scrolls_the_screen() {
    let steady = a_steady("");
    let mut driver = in_pane(&steady);
    resync(&steady, &mut driver, size(86, 50), &numbered(1, 50));
    let at = find(&driver, "line 50");

    wheel_up(&mut driver, at);
    assert_eq!(top_row(&driver), "line 34");
    // Fewer lines than are still hidden above, and then more than that.
    write(&steady, &mut driver, &format!("\r\n{}", numbered(51, 60)));
    assert_eq!(top_row(&driver), "line 34");
    assert_shows(&driver, "scrolled up 13 lines");
    write(&steady, &mut driver, &format!("\r\n{}", numbered(61, 90)));
    assert_eq!(top_row(&driver), "line 34");
    assert_shows(&driver, "scrolled up 43 lines");
}

#[test]
fn shift_and_the_wheel_press_no_keys_in_a_full_screen_program_that_tracks_the_mouse() {
    let steady = a_steady(&format!("\x1b[?1049h{TRACKING}full screen"));
    let mut driver = in_pane(&steady);
    let at = find(&driver, "full screen");

    mouse(
        &mut driver,
        MouseEventKind::ScrollUp,
        at,
        KeyModifiers::SHIFT,
    );
    assert_eq!(sent(&steady, &mut driver), "");
}

#[test]
fn shift_scrolls_back_although_the_program_tracks_the_mouse() {
    let steady = a_steady(&format!("{TRACKING}{}", thirty_lines()));
    let mut driver = in_pane(&steady);
    let at = find(&driver, "line 30");

    mouse(
        &mut driver,
        MouseEventKind::ScrollUp,
        at,
        KeyModifiers::SHIFT,
    );
    assert_shows(&driver, "scrolled up 3 lines");
    // What shows isn't the program's screen, so the mouse isn't its own there.
    click(&mut driver, at);
    wheel_down(&mut driver, at);
    assert_hides(&driver, "scrolled up");
    assert_eq!(sent(&steady, &mut driver), "");
}

#[test]
fn on_the_alternate_screen_the_wheel_presses_the_arrow_keys() {
    let steady = a_steady("\x1b[?1049hfull screen");
    let mut driver = in_pane(&steady);
    let at = find(&driver, "full screen");

    wheel_up(&mut driver, at);
    wheel_down(&mut driver, at);
    assert_eq!(
        sent(&steady, &mut driver),
        "\x1b[A\x1b[A\x1b[A\x1b[B\x1b[B\x1b[B"
    );

    // With application cursor keys, they are those.
    write(&steady, &mut driver, "\x1b[?1h");
    wheel_up(&mut driver, at);
    assert_eq!(sent(&steady, &mut driver), "\x1bOA\x1bOA\x1bOA");

    write(&steady, &mut driver, "\x1b[?1007l");
    wheel_up(&mut driver, at);
    assert_eq!(sent(&steady, &mut driver), "");
    assert_hides(&driver, "scrolled up");
}

fn drag(driver: &mut Driver, from: Position, to: Position, modifiers: KeyModifiers) {
    mouse(driver, MouseEventKind::Down(LEFT), from, modifiers);
    mouse(driver, MouseEventKind::Drag(LEFT), to, modifiers);
    mouse(driver, MouseEventKind::Up(LEFT), to, modifiers);
}

/// What is selected: the screen's text in reverse video, without the bottom bar.
fn selected(driver: &Driver) -> Vec<String> {
    let buffer = driver.buffer();
    let rows = buffer.content.chunks(buffer.area.width.into());
    let rows = rows.take(usize::from(buffer.area.height) - 1).skip(2);
    let texts = rows.map(|row| {
        let cells = row
            .iter()
            .filter(|cell| cell.modifier.contains(Modifier::REVERSED) && cell.fg == Color::Reset);
        cells.map(|cell| cell.symbol()).collect::<String>()
    });
    texts.filter(|text| !text.is_empty()).collect()
}

/// What the clipboard got since the last call.
fn copied(driver: &Driver, seen: &mut usize) -> Vec<String> {
    let all = driver.copied();
    let new = all[*seen..].to_vec();
    *seen = all.len();
    new
}

/// A line that wraps in the Pane, which is 86 columns wide, so that its last word is cut in two.
fn long_line() -> String {
    format!("{} tail end", "w".repeat(82))
}

/// Two lines with blanks at their ends, and one that wraps.
fn words() -> String {
    format!(
        "alpha beta_gamma.delta   \r\nsecond line   \r\n{}\r\nlast",
        long_line()
    )
}

#[test]
fn a_drag_selects_characters_and_the_release_copies_them() {
    let steady = a_steady(&words());
    let mut driver = in_pane(&steady);
    let mut seen = 0;
    let alpha = find(&driver, "alpha");
    let before = driver.screen();

    press(&mut driver, off(alpha, 6, 0));
    assert_eq!(driver.screen(), before, "a press selects nothing yet");
    plain(&mut driver, MouseEventKind::Drag(LEFT), off(alpha, 5, 1));
    assert_shows(&driver, "copy mode");
    assert_eq!(selected(&driver), ["beta_gamma.delta", "second"]);
    assert_eq!(driver.copied(), Vec::<String>::new());
    release(&mut driver, off(alpha, 5, 1));
    // The blanks at the end of the first line are left out.
    assert_eq!(copied(&driver, &mut seen), ["beta_gamma.delta\nsecond"]);
    assert_hides(&driver, "copy mode");
    assert_shows(&driver, "Copied");

    // A soft wrap joins its two rows, also from the end to the start.
    let end = find(&driver, "l end");
    let start = find(&driver, "wwww");
    drag(&mut driver, off(end, 4, 0), start, KeyModifiers::NONE);
    assert_eq!(copied(&driver, &mut seen), [long_line()]);

    // A click selects nothing, nor does a drag within one cell.
    driver.tick_at(10_000);
    click(&mut driver, alpha);
    driver.tick_at(11_000);
    drag(&mut driver, alpha, alpha, KeyModifiers::NONE);
    assert_eq!(copied(&driver, &mut seen), Vec::<String>::new());
    assert_hides(&driver, "copy mode");
    assert_eq!(sent(&steady, &mut driver), "");
}

#[test]
fn a_double_click_copies_a_word_and_a_triple_click_a_line() {
    let steady = a_steady(&words());
    let mut driver = in_pane(&steady);
    let mut seen = 0;
    let at = find(&driver, "gamma");

    click(&mut driver, at);
    click(&mut driver, at);
    assert_eq!(copied(&driver, &mut seen), ["beta_gamma"]);
    click(&mut driver, at);
    assert_eq!(copied(&driver, &mut seen), ["alpha beta_gamma.delta"]);

    // Both take in what wraps onto the next row.
    let rest = find(&driver, "l end");
    click(&mut driver, rest);
    click(&mut driver, rest);
    assert_eq!(copied(&driver, &mut seen), ["tail"]);
    click(&mut driver, rest);
    assert_eq!(copied(&driver, &mut seen), [long_line()]);

    // A press whose button never came up is no click.
    driver.tick_at(5_000);
    press(&mut driver, at);
    press(&mut driver, at);
    release(&mut driver, at);

    // Clicks that are slow, or at two places, are each one.
    driver.tick_at(10_000);
    click(&mut driver, at);
    driver.tick_at(11_000);
    click(&mut driver, at);
    click(&mut driver, off(at, 1, 0));
    assert_eq!(copied(&driver, &mut seen), Vec::<String>::new());
}

#[test]
fn shift_selects_instead_of_the_program() {
    let steady = a_steady(&format!("{TRACKING}program"));
    let mut driver = in_pane(&steady);
    let mut seen = 0;
    let start = find(&driver, "program");

    drag(&mut driver, start, off(start, 3, 0), KeyModifiers::SHIFT);
    assert_eq!(copied(&driver, &mut seen), ["prog"]);
    for _ in 0..2 {
        mouse(
            &mut driver,
            MouseEventKind::Down(LEFT),
            start,
            KeyModifiers::SHIFT,
        );
        mouse(
            &mut driver,
            MouseEventKind::Up(LEFT),
            start,
            KeyModifiers::SHIFT,
        );
    }
    assert_eq!(copied(&driver, &mut seen), ["program"]);
    assert_eq!(sent(&steady, &mut driver), "");
}

#[test]
fn what_is_scrolled_back_to_can_be_selected() {
    let steady = a_steady(&thirty_lines());
    let mut driver = in_pane(&steady);
    let mut seen = 0;
    let at = find(&driver, "line 30");

    wheel_up(&mut driver, at);
    let line = find(&driver, "line 20");
    drag(&mut driver, line, off(line, 6, 1), KeyModifiers::NONE);
    assert_eq!(copied(&driver, &mut seen), ["line 20\nline 21"]);
    // It is still scrolled back.
    assert_shows(&driver, "scrolled up 3 lines");

    // Copy mode starts on what shows, too.
    prefix(&mut driver, '[');
    assert_shows(&driver, "line 14");
    assert_hides(&driver, "line 28");
}

#[test]
fn a_drag_selects_what_shows_of_a_long_scrollback() {
    let lines: Vec<String> = (1..=3000).map(|at| format!("row {at:04}")).collect();
    let steady = a_steady(&lines.join("\r\n"));
    let mut driver = in_pane(&steady);
    let mut seen = 0;

    let line = find(&driver, "row 2990");
    drag(&mut driver, line, off(line, 7, 1), KeyModifiers::NONE);
    assert_eq!(copied(&driver, &mut seen), ["row 2990\nrow 2991"]);
}

#[test]
fn what_is_blank_has_nothing_to_select() {
    let steady = a_steady("one two\r\nthree");
    let mut driver = in_pane(&steady);
    let one = find(&driver, "one two");

    // Right of a line, and below the last one.
    for (at, millis) in [(off(one, 20, 0), 10_000), (off(one, 0, 4), 20_000)] {
        driver.tick_at(millis);
        click(&mut driver, at);
        click(&mut driver, at);
        driver.tick_at(millis + 1000);
        drag(&mut driver, at, off(at, 5, 0), KeyModifiers::NONE);
    }
    assert_eq!(driver.copied(), Vec::<String>::new());
    assert_hides(&driver, "copy mode");

    // A third click anywhere on a line's row takes the line.
    driver.tick_at(30_000);
    for _ in 0..3 {
        click(&mut driver, off(one, 20, 0));
    }
    assert_eq!(driver.copied(), ["one two"]);
}

#[test]
fn a_view_narrower_than_its_terminal_selects_what_is_under_the_mouse() {
    let steady = a_steady("");
    let mut driver = in_pane(&steady);
    // The cursor is right of what shows.
    let screen = format!("first words\r\n{}", "x".repeat(100));
    resync(&steady, &mut driver, size(120, 14), &screen);
    let at = find(&driver, "words");

    drag(&mut driver, at, off(at, 4, 0), KeyModifiers::NONE);
    assert_eq!(driver.copied(), ["words"]);
}

#[test]
fn what_comes_over_a_drag_ends_it() {
    let steady = a_steady("some words");
    let mut driver = in_pane(&steady);
    let at = find(&driver, "some");

    // The help opens while the button is down.
    press(&mut driver, at);
    plain(&mut driver, MouseEventKind::Drag(LEFT), off(at, 3, 0));
    driver.key(KeyCode::F(1));
    release(&mut driver, off(at, 3, 0));
    driver.key(KeyCode::Esc);
    assert_hides(&driver, "copy mode");

    // The release never comes.
    press(&mut driver, at);
    plain(&mut driver, MouseEventKind::Drag(LEFT), off(at, 3, 0));
    driver.tick_at(10_000);
    click(&mut driver, off(at, 8, 0));
    assert_hides(&driver, "copy mode");
    assert_eq!(driver.copied(), Vec::<String>::new());
    assert_eq!(sent(&steady, &mut driver), "");
}

#[test]
fn buttons_held_together_are_each_released_to_the_program() {
    let steady = a_steady(&format!("{TRACKING}program"));
    let mut driver = in_pane(&steady);
    let at = find(&driver, "program");
    let right = MouseButton::Right;

    plain(&mut driver, MouseEventKind::Down(right), at);
    press(&mut driver, at);
    plain(&mut driver, MouseEventKind::Up(right), at);
    release(&mut driver, at);
    assert_eq!(
        sent(&steady, &mut driver),
        "\x1b[<2;1;1M\x1b[<0;1;1M\x1b[<2;1;1m\x1b[<0;1;1m"
    );
}

#[test]
fn in_copy_mode_a_drag_selects_copies_and_leaves() {
    let steady = a_steady(&words());
    let mut driver = in_pane(&steady);
    let mut seen = 0;
    let alpha = find(&driver, "alpha");

    prefix(&mut driver, '[');
    click(&mut driver, alpha);
    assert_shows(&driver, "copy mode");
    drag(&mut driver, alpha, off(alpha, 4, 0), KeyModifiers::NONE);
    assert_eq!(copied(&driver, &mut seen), ["alpha"]);
    assert_hides(&driver, "copy mode");
}

#[test]
fn a_terminal_over_the_whole_screen_has_the_mouse_too() {
    let steady = a_steady(&format!("{TRACKING}program"));
    let mut driver = attached(&steady);
    driver.open_full_screen_terminal(&pane(), "Sign in");
    let start = find(&driver, "program");

    click(&mut driver, start);
    assert_eq!(sent(&steady, &mut driver), "\x1b[<0;1;1M\x1b[<0;1;1m");
    let mut seen = 0;
    drag(&mut driver, start, off(start, 3, 0), KeyModifiers::SHIFT);
    assert_eq!(copied(&driver, &mut seen), ["prog"]);
}

#[test]
fn the_wheel_takes_a_selection_on_into_the_scrollback() {
    let steady = a_steady(&thirty_lines());
    let mut driver = in_pane(&steady);
    let mut seen = 0;
    let at = find(&driver, "line 20");

    press(&mut driver, off(at, 6, 0));
    let top = find(&driver, "line 17");
    plain(&mut driver, MouseEventKind::Drag(LEFT), top);
    wheel_up(&mut driver, top);
    release(&mut driver, top);
    let lines: Vec<String> = (14..=20).map(|at| format!("line {at}")).collect();
    assert_eq!(copied(&driver, &mut seen), [lines.join("\n")]);
    // The Terminal is as it was before the selection.
    assert_hides(&driver, "scrolled up");
    assert_shows(&driver, "line 30");
}

#[test]
fn scrolled_back_and_selecting_show_at_each_size() {
    let steady = a_steady("");
    let mut driver = in_pane(&steady);
    for size in SIZES {
        driver.resize(size);
        resync(&steady, &mut driver, view_size(size), &thirty_lines());
        let at = find(&driver, "line 30");
        wheel_up(&mut driver, at);
        assert_screen(&driver, "scrolled_back", size);
        let line = find(&driver, "line 25");
        press(&mut driver, line);
        plain(&mut driver, MouseEventKind::Drag(LEFT), off(line, 3, 1));
        assert_screen(&driver, "selecting", size);
        assert_eq!(selected(&driver), ["line 25", "line"]);
        release(&mut driver, off(line, 3, 1));
        wheel_down(&mut driver, at);
    }
}

/// Asserts the screen under this name and size.
fn assert_screen(driver: &Driver, name: &str, size: Size) {
    let suffix = format!("{}x{}", size.width, size.height);
    insta::with_settings!({ snapshot_suffix => suffix, omit_expression => true }, {
        insta::assert_snapshot!(name, driver.screen());
    });
}

#[test]
fn a_drag_from_a_subagents_row_only_opens_it() {
    let steady = FakeSteady::new();
    let mut log = Log::new(&steady);
    let helper = json!({
        "type": "subagent_started",
        "subagent_id": "s",
        "description": "Check the tests",
        "harness_ids": [],
        "status": "completed",
    });
    let report: Vec<String> = (1..=20).map(|at| format!("finding {at:02}")).collect();
    let mut reported = text("r1", "assistant_message", &report.join("\n\n"));
    reported["item"]["scope"] = "s".into();
    log.append([
        user("m1", "Why is the build red?"),
        started(),
        set_turn("m1"),
        create("start-s", helper),
        reported,
    ]);
    let mut driver = open_thread::open(&steady);
    driver.key(TOGGLE_SIDEBAR);
    driver.tick();
    let row = find(&driver, "Check the tests");

    drag(&mut driver, row, off(row, 5, 0), KeyModifiers::NONE);
    assert_shows(&driver, "via parent");
    assert_hides(&driver, "copy mode");
    assert_hides(&driver, "nothing to copy");
    assert_eq!(driver.copied(), Vec::<String>::new());
}

/// A conversation that is longer than the screen.
fn a_long_conversation<'a>(steady: &'a FakeSteady, log: &mut Log<'a>) -> Driver {
    let reply: Vec<String> = (1..=60).map(|at| format!("point {at:02}")).collect();
    log.append([
        user("m1", "Why is the build red?"),
        started(),
        set_turn("m1"),
        text("a1", "assistant_message", &reply.join("\n\n")),
        completed("end"),
    ]);
    let mut driver = open_thread::open(steady);
    driver.key(TOGGLE_SIDEBAR);
    driver.tick();
    driver
}

#[test]
fn the_wheel_scrolls_the_conversation_until_the_bottom_while_keys_stay_where_they_go() {
    let steady = FakeSteady::new();
    let mut log = Log::new(&steady);
    let mut driver = a_long_conversation(&steady, &mut log);
    let at = find(&driver, "point 60");

    wheel_up(&mut driver, at);
    assert_shows(&driver, "more below");
    driver.key(KeyCode::Char('h'));
    assert_shows(&driver, "› h");
    assert_shows(&driver, "more below");
    wheel_down(&mut driver, at);
    assert_hides(&driver, "more below");
    assert_shows(&driver, "point 60");
}

/// The Thread with a conversation, without the sidebar.
fn a_conversation<'a>(steady: &'a FakeSteady, log: &mut Log<'a>) -> Driver {
    log.append([
        user("m1", "Why is the build red?"),
        started(),
        set_turn("m1"),
        tool("t1", "cargo build", "completed"),
        text(
            "a1",
            "assistant_message",
            "The crate asks for the old_name of the feature.",
        ),
        completed("end"),
    ]);
    let mut driver = open_thread::open(steady);
    driver.key(TOGGLE_SIDEBAR);
    driver.tick();
    driver
}

#[test]
fn the_conversation_has_the_same_selection() {
    let steady = FakeSteady::new();
    let mut log = Log::new(&steady);
    let mut driver = a_conversation(&steady, &mut log);
    let mut seen = 0;
    let at = find(&driver, "old_name");

    drag(&mut driver, at, off(at, 10, 0), KeyModifiers::NONE);
    assert_eq!(copied(&driver, &mut seen), ["old_name of"]);
    assert_hides(&driver, "copy mode");

    driver.tick_at(10_000);
    click(&mut driver, at);
    click(&mut driver, at);
    assert_eq!(copied(&driver, &mut seen), ["old_name"]);
    click(&mut driver, at);
    assert_eq!(
        copied(&driver, &mut seen),
        ["The crate asks for the old_name of the feature."]
    );

    // A drag from a row that a click folds or opens leaves it as it was.
    let header = find(&driver, "Worked");
    assert_shows(&driver, "Worked ›");
    drag(&mut driver, header, off(header, 5, 0), KeyModifiers::NONE);
    assert_eq!(copied(&driver, &mut seen), ["Worked"]);
    assert_shows(&driver, "Worked ›");
    assert_hides(&driver, "cargo build");
}
