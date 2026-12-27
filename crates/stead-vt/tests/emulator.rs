//! Seam 4: bytes go into an [`Emulator`], a snapshot comes out, and replaying it into a fresh
//! emulator gives the same screen. The replay target is a bare libghostty-vt terminal, so the
//! checks don't rely on the code under test.

use std::fmt::Write as _;

use libghostty_vt::color::{PaletteIndex, Rgb};
use libghostty_vt::fmt::{Extras, Format, Formatter};
use libghostty_vt::mode::Mode;
use libghostty_vt::mouse::{Action, Button, Encoder, EncoderSize, Event, Position};
use libghostty_vt::point::{Coordinate, Point};
use libghostty_vt::screen::{CellContentTag, Screen};
use libghostty_vt::style::StyleColor;
use libghostty_vt::terminal::CursorStyle;
use libghostty_vt::{RenderState, Terminal};
use stead_vt::{CellContent, Emulator, Line, LineMark};

/// A bare terminal of the given size, fed `bytes`.
fn terminal(cols: u16, rows: u16, bytes: &[u8]) -> Terminal<'static> {
    let mut terminal = Terminal::new(cols, rows).unwrap();
    terminal.set_scrollback_max_bytes(Some(usize::MAX)).unwrap();
    terminal.vt_write(bytes);
    terminal
}

fn emulator(cols: u16, rows: u16, bytes: &[u8]) -> Emulator {
    let mut emulator = Emulator::new(cols, rows).unwrap();
    emulator.feed(bytes);
    emulator
}

/// A bare terminal of the given size, fed a snapshot of `emulator`.
fn replay(emulator: &mut Emulator, cols: u16, rows: u16) -> Terminal<'static> {
    terminal(cols, rows, &emulator.snapshot().unwrap())
}

/// The terminal's text, scrollback first, with blank lines at the end removed.
fn text(terminal: &Terminal<'_>) -> String {
    let mut formatter = Formatter::new(terminal).unwrap();
    String::from_utf8(formatter.format_alloc(None).unwrap().to_vec()).unwrap()
}

#[test]
fn replaying_a_snapshot_gives_the_same_screen_text_and_cursor() {
    let mut emulator = emulator(20, 5, b"$ ls\r\nCargo.toml  src\r\n$ ");

    let replayed = replay(&mut emulator, 20, 5);

    assert_eq!(text(&replayed), "$ ls\nCargo.toml  src\n$");
    assert_eq!(replayed.cursor_x().unwrap(), 2);
    assert_eq!(replayed.cursor_y().unwrap(), 2);
}

/// Everything libghostty-vt can restore about the active screen and its scrollback: text, styles,
/// soft wraps, hyperlinks, cursor, modes, margins, tab stops and keyboard state.
fn state(terminal: &Terminal<'_>) -> String {
    let mut formatter = Formatter::new(terminal).unwrap();
    formatter
        .set_format(Format::Vt)
        .unwrap()
        .set_unwrap(true)
        .unwrap()
        .set_trim(false)
        .unwrap()
        .set_extras(Extras::ALL.difference(Extras::PALETTE))
        .unwrap();
    String::from_utf8(formatter.format_alloc(None).unwrap().to_vec()).unwrap()
}

fn cursor_shape(terminal: &Terminal<'_>) -> CursorStyle {
    let mut render = RenderState::new().unwrap();
    let snapshot = render.update(terminal).unwrap();
    snapshot.cursor_visual_style().unwrap()
}

/// Checks that a snapshot of `bytes` replays into a terminal in the same state as one fed `bytes`
/// itself, and returns the replayed terminal for closer checks.
fn assert_replays(cols: u16, rows: u16, bytes: &[u8]) -> Terminal<'static> {
    let original = terminal(cols, rows, bytes);
    let replayed = replay(&mut emulator(cols, rows, bytes), cols, rows);
    assert_eq!(state(&replayed), state(&original));
    assert_eq!(
        replayed.scrollback_rows().unwrap(),
        original.scrollback_rows().unwrap()
    );
    assert_eq!(cursor_shape(&replayed), cursor_shape(&original));
    replayed
}

/// Every line, scrollback first, with its `OSC 133` mark and what each of its cells is.
fn lines(emulator: &Emulator) -> Vec<Line> {
    (0..emulator.line_count().unwrap())
        .map(|index| emulator.line(index).unwrap().unwrap())
        .collect()
}

/// Checks that a snapshot of `bytes` replays into an emulator with the same lines, and that both
/// still have the same lines after `more` output, and returns the replayed one.
fn assert_marks_replay(cols: u16, rows: u16, bytes: &str, more: &str) -> Emulator {
    let mut original = emulator(cols, rows, bytes.as_bytes());
    let mut replayed = Emulator::new(cols, rows).unwrap();
    replayed.feed(&original.snapshot().unwrap());
    assert_eq!(lines(&replayed), lines(&original), "after {bytes:?}");

    original.feed(more.as_bytes());
    replayed.feed(more.as_bytes());
    assert_eq!(
        lines(&replayed),
        lines(&original),
        "after {bytes:?} and then {more:?}"
    );
    replayed
}

/// A prompt starts.
const PROMPT: &str = "\x1b]133;A\x07";
/// The command typed at the prompt starts.
const INPUT: &str = "\x1b]133;B\x07";
/// The command's output starts.
const OUTPUT: &str = "\x1b]133;C\x07";

/// A command at a shell prompt that sends `OSC 133` marks, with its output.
fn command(command: &str, output: &str) -> String {
    format!("{PROMPT}$ {INPUT}{command}\r\n{OUTPUT}{output}\r\n")
}

#[test]
fn prompt_marks_in_the_scrollback_survive() {
    let commands = command("ls", "Cargo.toml") + &command("pwd", "/tmp");

    let replayed = assert_marks_replay(20, 2, &commands, &command("id", "dev"));

    let first = replayed.line(0).unwrap().unwrap();
    assert_eq!(first.mark, Some(LineMark::Prompt));
    assert_eq!(first.cells[0].content, CellContent::Prompt);
    assert_eq!(first.cells[2].content, CellContent::Input);
    assert_eq!(replayed.line(1).unwrap().unwrap().mark, None);
}

#[test]
fn prompt_marks_on_soft_wrapped_lines_survive() {
    for bytes in [
        // A prompt and a command that each wrap, then output that does.
        command("echo a long command line", "a long line of output"),
        // Input that ends at the end of the line it started on, which the shell's newline leaves.
        format!("{PROMPT}> \x1b]133;I\x07a long command line\r\noutput"),
        // A prompt that fills its row exactly, and input that starts on the next one.
        format!("{PROMPT}12345678{INPUT}ls\r\n{OUTPUT}src"),
        // A wide character that didn't fit in the last column.
        format!("{PROMPT}$ {INPUT}12345\u{6f22}\r\n{OUTPUT}src"),
        // Output that wraps into a prompt.
        format!("123456789{PROMPT}$ {INPUT}ls"),
        // Unmarked output that wraps onto a row where a prompt starts without moving, over a
        // narrow character and over a wide one.
        "abc%       \r \r\x1b]133;P;k=i\x07$ ".to_owned(),
        "abc%       \r \r\x1b]133;P;k=i\x07\u{6f22} ".to_owned(),
        "abcdefg\x1b]133;P;k=i\x07\u{6f22}$ ".to_owned(),
        "abc%       \r \r\x1b]133;P;k=i\x07$ \x1b[4h".to_owned(),
    ] {
        assert_marks_replay(8, 4, &bytes, "\r\nmore");
    }
}

#[test]
fn a_mark_that_changes_partway_through_a_row_survives() {
    for bytes in [
        format!("{PROMPT}$ {INPUT}true{OUTPUT}done"),
        // A prompt redrawn after output that didn't end its line.
        format!("half\x1b]133;P;k=i\x07$ {INPUT}ls"),
        // Blank cells and a background colour between the parts.
        format!("{PROMPT}$\x1b[3C{INPUT}ls\x1b[44m\x1b[K\x1b[m\r\n{OUTPUT}\x1b[2Csrc"),
        // Marked rows without text, and input without a prompt.
        format!("{PROMPT}\r\n\r\n$ {INPUT}ls\r\n\r\n{OUTPUT}\r\n{INPUT}typed"),
        // Fish takes the mark off a line that it leaves at once.
        format!("{PROMPT}$ {INPUT}cat\r\n{OUTPUT}{PROMPT}\r{OUTPUT}text"),
        // A prompt that moves the cursor to draw its right side and its next row.
        format!("{PROMPT}$ \x1b[1;14Hright\x1b[2;1H> {INPUT}ls"),
        // Emoji joined by grapheme clustering, in a prompt.
        format!("\x1b[?2027h{PROMPT}\u{1f469}\u{200d}\u{1f680} {INPUT}ls\r\n{OUTPUT}ok"),
    ] {
        assert_marks_replay(20, 4, &bytes, "\r\nmore");
    }
}

#[test]
fn output_after_a_replay_is_marked_as_it_would_have_been() {
    let scrolled = command("ls", "one\r\ntwo\r\nthree");
    for before in [
        // At each step of a command.
        String::new(),
        PROMPT.to_owned(),
        format!("{PROMPT}$ "),
        format!("{PROMPT}$ {INPUT}"),
        format!("{PROMPT}$ {INPUT}ec"),
        format!("{PROMPT}$ \x1b]133;I\x07ec"),
        format!("{PROMPT}$ {INPUT}ls\r\n{OUTPUT}"),
        format!("{PROMPT}$ {INPUT}ls\r\n{OUTPUT}src"),
        // With the next character about to wrap.
        format!("{PROMPT}$ {INPUT}123456"),
        format!("{PROMPT}12345678"),
        // With the cursor moved back over the prompt.
        format!("{PROMPT}$ {INPUT}ls\x1b[1G"),
        // On a full screen, with the cursor above its last row.
        format!("\r\n\r\n\r\n\r\n\x1b[2;1H{PROMPT}$ {INPUT}"),
        // With half a sequence still to come.
        format!("{PROMPT}$ {INPUT}ec\x1b]133;C"),
        format!("{PROMPT}$ {INPUT}ec\x1b]2;title"),
        // With a long sequence still to come.
        format!("{PROMPT}$ {INPUT}ec\x1b]52;c;{}", "A".repeat(900 * 1024)),
        // On the alternate screen.
        format!("\x1b[?1049h{PROMPT}$ {INPUT}"),
    ] {
        for more in ["ho hi\r\nmore", "\x07\r\nmore", "a long line that wraps"] {
            assert_marks_replay(8, 4, &format!("{scrolled}{before}"), more);
        }
    }
}

#[test]
fn a_snapshot_holds_the_scrollback_before_the_screen() {
    let mut emulator = emulator(20, 3, b"one\r\ntwo\r\nthree\r\nfour\r\nfive");

    let replayed = replay(&mut emulator, 20, 3);

    assert_eq!(text(&replayed), "one\ntwo\nthree\nfour\nfive");
    assert_eq!(replayed.scrollback_rows().unwrap(), 2);
}

#[test]
fn blank_rows_below_the_text_keep_the_scrollback_off_the_screen() {
    // Four lines scroll one into the scrollback, then the screen is cleared but for one line.
    let replayed = assert_replays(20, 3, b"one\r\ntwo\r\nthree\r\nfour\x1b[H\x1b[Jprompt");
    assert_eq!(text(&replayed), "one\nprompt");
    assert_eq!(replayed.scrollback_rows().unwrap(), 1);
}

#[test]
fn styles_colours_and_hyperlinks_survive() {
    let replayed = assert_replays(
        40,
        4,
        b"\x1b[1;3;4;38;5;196mpalette\x1b[0m \x1b[38;2;1;2;3;48;2;4;5;6mrgb\x1b[0m\r\n\
          \x1b]8;;https://example.com\x1b\\link\x1b]8;;\x1b\\\r\n\
          \x1b[44m\x1b[K\x1b[0m\r\n\x1b[7mpen stays on",
    );
    let cell = |x, y| {
        replayed
            .grid_ref(Point::Screen(Coordinate { x, y }))
            .unwrap()
    };
    let palette = cell(0, 0).style().unwrap();
    assert!(palette.bold && palette.italic);
    assert_eq!(palette.fg_color, StyleColor::Palette(PaletteIndex(196)));
    let rgb = cell(8, 0).style().unwrap();
    assert_eq!(rgb.fg_color, StyleColor::Rgb(Rgb { r: 1, g: 2, b: 3 }));
    assert_eq!(rgb.bg_color, StyleColor::Rgb(Rgb { r: 4, g: 5, b: 6 }));
    let mut uri = [0; 64];
    let length = cell(0, 1).hyperlink_uri(&mut uri).unwrap();
    assert_eq!(&uri[..length], b"https://example.com");
    let filled = cell(39, 2).cell().unwrap();
    assert_eq!(
        filled.content_tag().unwrap(),
        CellContentTag::BgColorPalette
    );
}

#[test]
fn wide_characters_and_grapheme_clusters_survive() {
    let replayed = assert_replays(5, 4, "\x1b[?2027hab漢字e\u{301}🧑\u{200d}🚀".as_bytes());
    assert_eq!(text(&replayed), "ab漢\n字e\u{301}🧑\u{200d}🚀");
}

#[test]
fn emoji_keep_their_width_whichever_way_grapheme_clustering_was_set_when_they_arrived() {
    // One emoji of two characters is two columns wide with clustering on, and four with it off.
    let emoji = "🧑\u{200d}🚀|";
    let heart = "\u{2764}\u{fe0f}|";
    let (on, off) = ("\x1b[?2027h", "\x1b[?2027l");
    for output in [
        format!("{on}{emoji}{off}"),
        format!("{emoji}{on}"),
        format!("{on}{heart}{off}"),
        format!("{heart}{on}"),
        format!("{emoji}\r\n{on}{emoji}\r\n{off}{emoji}\r\n{on}{emoji}{heart}"),
        // Wrapped lines, with the cursor waiting to wrap at the end.
        format!("{on}abcdefgh{emoji}{emoji}{emoji}abcd{off}"),
        format!("{on}abcdefg{emoji}abcdefgh🧑\u{200d}🚀{off}"),
    ] {
        let replayed = assert_replays(10, 3, output.as_bytes());
        let original = terminal(10, 3, output.as_bytes());
        let column = |terminal: &Terminal<'_>, x| {
            let row = u32::try_from(terminal.total_rows().unwrap()).unwrap() - 1;
            (0..=row)
                .map(|y| {
                    let cell = terminal
                        .grid_ref(Point::Screen(Coordinate { x, y }))
                        .unwrap()
                        .cell()
                        .unwrap();
                    (cell.codepoint().unwrap(), cell.wide().unwrap())
                })
                .collect::<Vec<_>>()
        };
        for x in 0..10 {
            assert_eq!(
                column(&replayed, x),
                column(&original, x),
                "column {x}: {output:?}"
            );
        }
    }
}

#[test]
fn soft_wrapped_lines_still_reflow_after_a_replay() {
    let mut replayed = assert_replays(10, 3, b"a line longer than the screen\r\nend");
    replayed.resize(40, 3, 0, 0).unwrap();
    assert_eq!(text(&replayed), "a line longer than the screen\nend");
}

#[test]
fn modes_margins_tab_stops_and_cursor_state_survive() {
    // Bracketed paste, application cursor keys, SGR mouse tracking, kitty keyboard flags, a
    // hidden cursor, tab stops, line drawing, a scrolling region and origin mode.
    let replayed = assert_replays(
        20,
        6,
        b"\x1b[?2004h\x1b[?1h\x1b[?1002h\x1b[?1006h\x1b[>5u\x1b[?25l\
          \x1b[3g\x1b[5G\x1bH\rtext\x1b(0\x1b[2;5r\x1b[?6h\x1b[2;3H",
    );
    assert!(replayed.mode(Mode::BRACKETED_PASTE).unwrap());
    assert!(replayed.mode(Mode::ORIGIN).unwrap());
    assert!(replayed.is_mouse_tracking().unwrap());
    assert_eq!(replayed.kitty_keyboard_flags().unwrap().bits(), 5);
    // Row 2 of the region that starts at the screen's row 2.
    assert_eq!(replayed.cursor_y().unwrap(), 2);
}

/// What libghostty-vt's encoder sends the program for a left press at column 6, row 2, then a drag, a
/// release and a move without a button.
fn mouse_reports(terminal: &Terminal<'_>) -> [String; 4] {
    let mut encoder = Encoder::new().unwrap();
    encoder.set_options_from_terminal(terminal);
    encoder
        .set_size(EncoderSize {
            screen_width: 200,
            screen_height: 120,
            cell_width: 10,
            cell_height: 20,
            ..EncoderSize::default()
        })
        .unwrap();
    [
        (Action::Press, Some(Button::Left)),
        (Action::Motion, Some(Button::Left)),
        (Action::Release, Some(Button::Left)),
        (Action::Motion, None),
    ]
    .map(|(action, button)| {
        let mut event = Event::new().unwrap();
        event
            .set_action(action)
            .set_button(button)
            .set_position(Position { x: 55.0, y: 30.0 });
        let mut report = Vec::new();
        encoder.encode_to_vec(&event, &mut report).unwrap();
        String::from_utf8(report).unwrap()
    })
}

#[test]
fn the_mouse_mode_and_format_set_last_still_win() {
    let reports_of = |output: &str| {
        let replayed = assert_replays(20, 6, output.as_bytes());
        let original = terminal(20, 6, output.as_bytes());
        let reports = mouse_reports(&replayed);
        assert_eq!(reports, mouse_reports(&original), "{output:?}");
        reports
    };

    // What crossterm writes to capture the mouse. It ends with SGR, which has the lower number.
    let [pressed, _, _, moved] =
        reports_of("\x1b[?1000h\x1b[?1002h\x1b[?1003h\x1b[?1015h\x1b[?1006h");
    assert_eq!(pressed, "\x1b[<0;6;2M");
    assert_eq!(moved, "\x1b[<35;6;2M");

    // Clicks only, though the mode for all motion is set too.
    let [pressed, dragged, _, moved] = reports_of("\x1b[?1006h\x1b[?1003h\x1b[?1000h");
    assert_eq!(pressed, "\x1b[<0;6;2M");
    assert_eq!([dragged, moved], ["", ""]);

    // Turning off one format goes back to the oldest one, though another is still set.
    let [pressed, ..] = reports_of("\x1b[?1000h\x1b[?1006h\x1b[?1015h\x1b[?1015l");
    assert_eq!(pressed, "\x1b[M &\"");

    // Turning off one tracking mode turns tracking off, though another is still set.
    assert_eq!(
        reports_of("\x1b[?1000h\x1b[?1003h\x1b[?1003l"),
        ["", "", "", ""]
    );

    let modes = [9, 1000, 1002, 1003, 1005, 1006, 1015, 1016];
    for first in modes {
        for second in modes {
            reports_of(&format!("\x1b[?1000h\x1b[?{first}h\x1b[?{second}h"));
            reports_of(&format!("\x1b[?1000h\x1b[?{first}h\x1b[?{second}l"));
        }
    }
}

#[test]
fn a_pending_wrap_survives() {
    let mut replayed = assert_replays(5, 3, b"12345");
    replayed.vt_write(b"6");
    assert_eq!(text(&replayed), "12345\n6");
}

#[test]
fn colours_the_program_set_survive() {
    let replayed = assert_replays(
        10,
        2,
        b"\x1b]4;1;rgb:01/02/03\x1b\\\x1b]10;#040506\x1b\\\x1b]11;#070809\x1b\\\x1b]12;#0a0b0c\x1b\\",
    );
    let rgb = |r, g, b| Rgb { r, g, b };
    let palette = replayed.color_palette().unwrap();
    assert_eq!(palette.0[1], rgb(1, 2, 3));
    assert_eq!(replayed.fg_color().unwrap(), Some(rgb(4, 5, 6)));
    assert_eq!(replayed.bg_color().unwrap(), Some(rgb(7, 8, 9)));
    assert_eq!(replayed.cursor_color().unwrap(), Some(rgb(10, 11, 12)));
}

#[test]
fn colours_the_program_left_alone_stay_unset() {
    // A client may draw with a palette of its own, so the snapshot must not pin the default one.
    let snapshot = emulator(10, 2, b"plain").snapshot().unwrap();
    assert!(!String::from_utf8(snapshot).unwrap().contains("\x1b]"));
}

#[test]
fn the_title_and_working_directory_survive() {
    let replayed = assert_replays(
        10,
        2,
        "\x1b]2;vim — main.rs\x1b\\\x1b]7;file://host/src\x1b\\".as_bytes(),
    );
    assert_eq!(replayed.title().unwrap(), "vim — main.rs".as_bytes());
    assert_eq!(replayed.pwd().unwrap(), b"file://host/src");
}

#[test]
fn the_cursor_shape_and_its_blinking_survive() {
    for shape in 0..=6 {
        assert_replays(10, 2, format!("\x1b[{shape} q").as_bytes());
    }
    let bar = assert_replays(10, 2, b"\x1b[6 q");
    assert_eq!(cursor_shape(&bar), CursorStyle::Bar);
}

#[test]
fn soft_wrapped_lines_survive_with_autowrap_turned_off_since() {
    let replayed = assert_replays(5, 3, b"wrapped line\x1b[?7l");
    assert_eq!(text(&replayed), "wrapp\ned li\nne");
}

#[test]
fn a_soft_wrapped_line_whose_next_row_was_erased_keeps_every_cell_in_place() {
    // Shells and TUIs redraw parts of wrapped lines, which leaves a wrap into blank cells.
    for (erase, expected) in [
        // The start of the second row.
        ("\x1b[2;1H\x1b[3X", "0123456789\n   def"),
        // All of the second row, with more text below it.
        ("\r\nend\x1b[2;1H\x1b[K", "0123456789\n\nend"),
        // The start of the second row, and the end of the first, in a background colour.
        ("\x1b[44m\x1b[2;1H\x1b[3X", "0123456789\n   def"),
        ("\x1b[44m\x1b[1;8H\x1b[K", "0123456\nabcdef"),
        // Everything after the first row.
        ("\x1b[2;1H\x1b[J", "0123456789"),
    ] {
        let output = format!("0123456789abcdef{erase}");
        let mut emulator = emulator(10, 4, output.as_bytes());
        let replayed = replay(&mut emulator, 10, 4);
        assert_eq!(text(&replayed), expected);
        assert_eq!(replayed.scrollback_rows().unwrap(), 0);
        let original = terminal(10, 4, output.as_bytes());
        assert_eq!(replayed.cursor_x().unwrap(), original.cursor_x().unwrap());
        assert_eq!(replayed.cursor_y().unwrap(), original.cursor_y().unwrap());
    }
}

#[test]
fn a_wrapped_line_in_a_background_colour_doesnt_colour_the_blank_cells_after_it() {
    // It wrapped at the top of the screen, where nothing scrolled, but replays at the bottom.
    let mut output = b"a\r\nb\r\nc\x1b[H\x1b[44m0123456789ab\x1b[0m\x1b[4;1H".to_vec();
    output.extend_from_slice(b"d\r\ne\r\nf\r\ng\r\nh\r\ni\r\nj");
    // Enough lines above it that the replay reaches it with a full screen.
    output.splice(0..0, *b"1\r\n2\r\n3\r\n4\r\n5\r\n6\x1b[H\x1b[J");
    let mut emulator = emulator(10, 4, &output);

    let replayed = replay(&mut emulator, 10, 4);

    assert_eq!(
        text(&replayed),
        "1\n2\n0123456789\nab\nc\nd\ne\nf\ng\nh\ni\nj"
    );
    let background = |x| {
        let cell = replayed
            .grid_ref(Point::Screen(Coordinate { x, y: 3 }))
            .unwrap();
        (
            cell.cell().unwrap().content_tag().unwrap(),
            cell.style().unwrap().bg_color,
        )
    };
    let blue = StyleColor::Palette(PaletteIndex::BLUE);
    assert_eq!(background(1), (CellContentTag::Codepoint, blue));
    assert_eq!(background(2), (CellContentTag::Codepoint, StyleColor::None));
}

#[test]
fn a_wide_character_that_wrapped_is_neither_repeated_nor_joined_to_other_text() {
    // The character doesn't fit in the fifth column. In a background colour, the blank cells after
    // it keep the line from wrapping on replay. In insert mode, a letter takes its place.
    for (output, expected) in [
        ("\x1b[44mabcd漢e", "abcd\n漢e"),
        ("abcd漢e\x1b[4h\x1b[2;1Hx", "abcd\nx漢e"),
        // A tab stop in the last column leaves blank cells before the wrap.
        ("ab\r\n\t漢e", "ab\n\n漢e"),
    ] {
        let mut emulator = emulator(5, 3, output.as_bytes());
        let replayed = replay(&mut emulator, 5, 3);
        assert_eq!(text(&replayed), expected);
    }
}

#[test]
fn blank_cells_of_a_short_line_dont_move_the_line_after_an_erased_wrap() {
    let output = b"short\r\n0123456789abc\x1b[2;1H\x1b[2K";
    let mut emulator = emulator(10, 4, output);

    let replayed = replay(&mut emulator, 10, 4);

    assert_eq!(text(&replayed), "short\n\nabc");
}

#[test]
fn an_erased_wrap_in_the_scrollback_keeps_modes_margins_and_order() {
    let output = b"\x1b[?2004h0123456789abc\x1b[2;1H\x1b[2X\x1b[3;1Hone\r\ntwo\r\nthree\x1b[2;3r\x1b[?6h\x1b[2;3H";
    let mut emulator = emulator(10, 3, output);
    let original = terminal(10, 3, output);

    let replayed = replay(&mut emulator, 10, 3);

    assert_eq!(text(&replayed), "0123456789\n  c\none\ntwo\nthree");
    assert_eq!(replayed.scrollback_rows().unwrap(), 2);
    assert!(replayed.mode(Mode::BRACKETED_PASTE).unwrap());
    assert!(replayed.mode(Mode::ORIGIN).unwrap());
    assert_eq!(replayed.cursor_x().unwrap(), original.cursor_x().unwrap());
    assert_eq!(replayed.cursor_y().unwrap(), original.cursor_y().unwrap());
}

#[test]
fn a_snapshot_taken_inside_a_sequence_continues_it() {
    for (before, after, expected) in [
        // A style, a title and a character, each cut in half.
        (&b"a\x1b[3"[..], &b"1mb"[..], "ab"),
        (b"a\x1b]2;tit", b"le\x1b\\b", "ab"),
        (b"a\xe6\xbc", b"\xa2b", "a\u{6f22}b"),
    ] {
        let mut emulator = emulator(10, 2, before);
        let mut replayed = replay(&mut emulator, 10, 2);
        replayed.vt_write(after);
        assert_eq!(text(&replayed), expected);

        let whole = terminal(10, 2, &[before, after].concat());
        assert_eq!(state(&replayed), state(&whole));
        assert_eq!(replayed.title().unwrap(), whole.title().unwrap());
    }
}

#[test]
fn a_snapshot_inside_a_huge_sequence_never_prints_the_rest_of_it() {
    // A clipboard write that is still arriving, far bigger than any title or style.
    let mut before = b"text\x1b]52;c;".to_vec();
    before.resize(8 * 1024 * 1024, b'A');
    let mut emulator = emulator(10, 2, &before);

    let mut replayed = replay(&mut emulator, 10, 2);
    replayed.vt_write(b"AAAA\x07!");

    assert_eq!(text(&replayed), "text!");
}

#[test]
fn on_the_alternate_screen_a_snapshot_carries_only_that_screen() {
    let mut replayed = assert_replays(
        20,
        3,
        b"one\r\ntwo\r\nthree\r\nfour\x1b[?1049h\x1b[2;4Heditor",
    );
    assert_eq!(replayed.active_screen().unwrap(), Screen::Alternate);
    assert_eq!(text(&replayed), "\n   editor");

    // The known limit: the primary screen comes back empty when the program leaves.
    replayed.vt_write(b"\x1b[?1049l");
    assert_eq!(replayed.active_screen().unwrap(), Screen::Primary);
    assert_eq!(text(&replayed), "");
}

#[test]
fn after_the_alternate_screen_a_snapshot_has_the_primary_screen_and_scrollback_again() {
    let replayed = assert_replays(
        20,
        3,
        b"one\r\ntwo\r\nthree\r\nfour\x1b[?1049heditor\x1b[?1049l",
    );
    assert_eq!(replayed.active_screen().unwrap(), Screen::Primary);
    assert_eq!(text(&replayed), "one\ntwo\nthree\nfour");
}

#[test]
fn leaving_the_alternate_screen_with_another_mode_than_it_was_entered_with_is_understood() {
    // The mode that entered the alternate screen stays set, though the primary screen is back.
    for (enter, leave) in [("?47", "?1049"), ("?1047", "?1049"), ("?1049", "?47")] {
        let output = format!("one\r\ntwo\r\nthree\r\nfour\x1b[{enter}heditor\x1b[{leave}l");
        let mut emulator = emulator(20, 3, output.as_bytes());

        let replayed = replay(&mut emulator, 20, 3);

        assert_eq!(replayed.active_screen().unwrap(), Screen::Primary);
        assert_eq!(text(&replayed), "one\ntwo\nthree\nfour");
    }
}

#[test]
fn kitty_graphics_are_ignored_on_both_screens() {
    // Placing an image would move the cursor past it.
    let image = "\x1b_Ga=T,f=24,s=1,v=1,i=1,c=4,r=2;AAAA\x1b\\X";
    for screen in ["", "\x1b[?1049h", "\x1bc", "\x1bc\x1b[?1049h"] {
        let mut emulator = emulator(20, 4, format!("{screen}{image}").as_bytes());

        let replayed = replay(&mut emulator, 20, 4);

        assert_eq!(text(&replayed), "X", "after {screen:?}");
    }
}

/// `count` coloured log lines, numbered from 0, each ending in a newline.
fn log_lines(count: usize) -> Vec<u8> {
    let mut lines = String::new();
    for n in 0..count {
        writeln!(
            lines,
            "line {n} \x1b[32mINFO\x1b[0m handled GET /projects/{n} in {} ms\r",
            n % 97
        )
        .unwrap();
    }
    lines.into_bytes()
}

/// Compresses as the owner of an idle emulator does.
fn compress_while_idle(emulator: &mut Emulator) {
    while emulator.compress_step().unwrap() {}
}

#[test]
fn scrollback_keeps_the_newest_ten_thousand_lines() {
    let mut emulator = emulator(80, 24, &log_lines(30_000));

    let replayed = replay(&mut emulator, 80, 24);

    // The oldest lines go in blocks of a few hundred, so slightly fewer may be left.
    let kept = replayed.scrollback_rows().unwrap();
    assert!((9_000..=10_000).contains(&kept), "kept {kept} lines");
    // The cursor's row is blank, so the screen shows the last 23 lines.
    let first = 30_000 - 23 - kept;
    let text = text(&replayed);
    let mut lines = text.lines();
    assert!(
        lines
            .next()
            .unwrap()
            .starts_with(&format!("line {first} INFO"))
    );
    assert!(lines.next_back().unwrap().starts_with("line 29999 INFO"));
}

#[test]
fn a_full_scrollback_costs_a_few_megabytes_and_less_once_idle() {
    let mut emulator = emulator(80, 24, &log_lines(30_000));
    let busy = emulator.memory_bytes().unwrap();
    assert!(busy < 10_000_000, "{busy} bytes while busy");

    compress_while_idle(&mut emulator);

    let idle = emulator.memory_bytes().unwrap();
    assert!(idle < 3_000_000, "{idle} bytes once idle");
    assert!(idle < busy / 2, "{idle} bytes once idle, {busy} while busy");
}

#[test]
fn compression_changes_neither_the_snapshot_nor_later_output() {
    let mut compressed = emulator(80, 24, &log_lines(5_000));
    let mut untouched = emulator(80, 24, &log_lines(5_000));
    compress_while_idle(&mut compressed);

    assert_eq!(
        compressed.snapshot().unwrap(),
        untouched.snapshot().unwrap()
    );

    compress_while_idle(&mut compressed);
    compressed.feed(b"more output");
    untouched.feed(b"more output");
    assert_eq!(
        compressed.snapshot().unwrap(),
        untouched.snapshot().unwrap()
    );
}

#[test]
fn a_snapshot_expands_the_scrollback_until_the_next_idle_compression() {
    let mut emulator = emulator(80, 24, &log_lines(10_000));
    compress_while_idle(&mut emulator);
    let idle = emulator.memory_bytes().unwrap();

    emulator.snapshot().unwrap();
    assert!(emulator.memory_bytes().unwrap() > idle);

    compress_while_idle(&mut emulator);
    assert_eq!(emulator.memory_bytes().unwrap(), idle);
}

#[test]
fn resizing_reflows_soft_wrapped_lines_and_moves_rows_into_the_scrollback() {
    let mut emulator = emulator(20, 4, b"first\r\na line of 20 columns\r\nlast");

    emulator.resize(10, 3).unwrap();
    let narrow = replay(&mut emulator, 10, 3);
    assert_eq!(text(&narrow), "first\na line of\n20 columns\nlast");
    assert_eq!(narrow.scrollback_rows().unwrap(), 1);

    emulator.resize(20, 4).unwrap();
    let wide = replay(&mut emulator, 20, 4);
    assert_eq!(text(&wide), "first\na line of 20 columns\nlast");
    assert_eq!(wide.scrollback_rows().unwrap(), 0);
}

#[test]
fn resizing_on_the_alternate_screen_reflows_the_primary_screen_behind_it() {
    let mut emulator = emulator(20, 4, b"a line of 20 columns\x1b[?1049h\x1b[Heditor");

    emulator.resize(10, 4).unwrap();
    let replayed = replay(&mut emulator, 10, 4);
    assert_eq!(replayed.active_screen().unwrap(), Screen::Alternate);
    assert_eq!(text(&replayed), "editor");

    emulator.feed(b"\x1b[?1049l");
    let replayed = replay(&mut emulator, 10, 4);
    assert_eq!(text(&replayed), "a line of\n20 columns");
}

#[test]
fn resizing_with_autowrap_off_still_reflows_the_primary_screen() {
    // Programs such as lazygit turn autowrap off while they are on the alternate screen.
    let mut emulator = emulator(
        20,
        4,
        b"a line of 20 columns\x1b[?1049h\x1b[?7l\x1b[Heditor",
    );

    emulator.resize(10, 4).unwrap();
    let replayed = replay(&mut emulator, 10, 4);
    assert_eq!(text(&replayed), "editor");
    assert!(!replayed.mode(Mode::WRAPAROUND).unwrap());

    emulator.feed(b"\x1b[?7h\x1b[?1049l");
    let replayed = replay(&mut emulator, 10, 4);
    assert_eq!(text(&replayed), "a line of\n20 columns");

    emulator.resize(20, 4).unwrap();
    let replayed = replay(&mut emulator, 20, 4);
    assert_eq!(text(&replayed), "a line of 20 columns");
}

#[test]
fn a_program_cant_change_the_width() {
    let mut emulator = emulator(20, 3, b"text\x1b[?40h\x1b[?3h");
    // The second row holds what doesn't fit in the first, until it is written over.
    emulator.feed(b"a line of 21 columns.\x1b[2Hx");
    let replayed = replay(&mut emulator, 20, 3);
    assert_eq!(text(&replayed), "a line of 21 columns\nx");

    // Nor after its owner changed it.
    emulator.resize(10, 3).unwrap();
    emulator.feed(b"\x1b[?3l");
    emulator.feed(b"11 columns.\x1b[2Hx");
    let replayed = replay(&mut emulator, 10, 3);
    assert_eq!(text(&replayed), "11 columns\nx");
}

#[test]
fn a_size_without_cells_is_an_error_and_changes_nothing() {
    assert!(Emulator::new(0, 24).is_err());
    let mut emulator = emulator(20, 3, b"text\x1b[?7l");
    let before = emulator.snapshot().unwrap();
    assert!(emulator.resize(0, 3).is_err());
    assert!(emulator.resize(20, 0).is_err());
    assert_eq!(emulator.snapshot().unwrap(), before);
}

/// The text of each row that `emulator` reads.
fn rows(emulator: &mut Emulator) -> Vec<String> {
    let screen = emulator.read_screen().unwrap();
    let text = |line: &Line| {
        let text: String = line.cells.iter().map(|it| it.grapheme.as_str()).collect();
        text
    };
    screen.rows.iter().map(text).collect()
}

#[test]
fn a_scrolled_screen_stays_on_its_lines_while_output_arrives() {
    let mut emulator = emulator(20, 2, b"one\r\ntwo\r\nthree\r\nfour");
    assert_eq!(rows(&mut emulator), ["three", "four"]);
    assert_eq!(emulator.scrolled().unwrap(), 0);

    emulator.scroll(-1).unwrap();
    assert_eq!(rows(&mut emulator), ["two", "three"]);
    assert_eq!(emulator.scrolled().unwrap(), 1);

    emulator.feed(b"\r\nfive");
    assert_eq!(rows(&mut emulator), ["two", "three"]);
    assert_eq!(emulator.scrolled().unwrap(), 2);

    // It stops at either end.
    emulator.scroll(-10).unwrap();
    assert_eq!(rows(&mut emulator), ["one", "two"]);
    emulator.scroll(10).unwrap();
    assert_eq!(rows(&mut emulator), ["four", "five"]);
    assert_eq!(emulator.scrolled().unwrap(), 0);
}
