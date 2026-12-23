//! Seam 4: bytes go into an [`Emulator`], a snapshot comes out, and replaying it into a fresh
//! emulator gives the same screen. The replay target is a bare libghostty-vt terminal, so the
//! checks don't rely on the code under test.

use std::fmt::Write as _;

use libghostty_vt::color::{PaletteIndex, Rgb};
use libghostty_vt::fmt::{Extras, Format, Formatter};
use libghostty_vt::mode::Mode;
use libghostty_vt::point::{Coordinate, Point};
use libghostty_vt::screen::{CellContentTag, Screen};
use libghostty_vt::style::StyleColor;
use libghostty_vt::terminal::CursorStyle;
use libghostty_vt::{RenderState, Terminal};
use stead_vt::Emulator;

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

/// The terminal's text, scrollback first, with blank lines at the end removed.
fn text(terminal: &Terminal<'_>) -> String {
    let mut formatter = Formatter::new(terminal).unwrap();
    String::from_utf8(formatter.format_alloc(None).unwrap().to_vec()).unwrap()
}

#[test]
fn replaying_a_snapshot_gives_the_same_screen_text_and_cursor() {
    let mut emulator = emulator(20, 5, b"$ ls\r\nCargo.toml  src\r\n$ ");

    let replayed = terminal(20, 5, &emulator.snapshot().unwrap());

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
    let snapshot = emulator(cols, rows, bytes).snapshot().unwrap();
    let replayed = terminal(cols, rows, &snapshot);
    assert_eq!(state(&replayed), state(&original));
    assert_eq!(
        replayed.scrollback_rows().unwrap(),
        original.scrollback_rows().unwrap()
    );
    assert_eq!(cursor_shape(&replayed), cursor_shape(&original));
    replayed
}

#[test]
fn a_snapshot_holds_the_scrollback_before_the_screen() {
    let mut emulator = emulator(20, 3, b"one\r\ntwo\r\nthree\r\nfour\r\nfive");

    let snapshot = emulator.snapshot().unwrap();

    let replayed = terminal(20, 3, &snapshot);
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
    assert_replays(
        40,
        4,
        b"\x1b[1;3;4;38;5;196mpalette\x1b[0m \x1b[38;2;1;2;3;48;2;4;5;6mrgb\x1b[0m\r\n\
          \x1b]8;;https://example.com\x1b\\link\x1b]8;;\x1b\\\r\n\
          \x1b[44m\x1b[K\x1b[0m\r\n\x1b[7mpen stays on",
    );
}

#[test]
fn wide_characters_and_grapheme_clusters_survive() {
    let replayed = assert_replays(5, 4, "\x1b[?2027hab漢字e\u{301}🧑\u{200d}🚀".as_bytes());
    assert_eq!(text(&replayed), "ab漢\n字e\u{301}🧑\u{200d}🚀");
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
    assert_replays(
        20,
        6,
        b"\x1b[?2004h\x1b[?1h\x1b[?1002h\x1b[?1006h\x1b[>5u\x1b[?25l\
          \x1b[3g\x1b[5G\x1bH\rtext\x1b(0\x1b[2;5r\x1b[?6h\x1b[2;3H",
    );
}

#[test]
fn a_pending_wrap_survives() {
    let mut replayed = assert_replays(5, 3, b"12345");
    replayed.vt_write(b"6");
    assert_eq!(text(&replayed), "12345\n6");
}

#[test]
fn colours_the_program_set_survive_and_the_defaults_stay_unset() {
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
        let replayed = terminal(10, 4, &emulator.snapshot().unwrap());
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

    let replayed = terminal(10, 4, &emulator.snapshot().unwrap());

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
        let replayed = terminal(5, 3, &emulator.snapshot().unwrap());
        assert_eq!(text(&replayed), expected);
    }
}

#[test]
fn blank_cells_of_a_short_line_dont_move_the_line_after_an_erased_wrap() {
    let output = b"short\r\n0123456789abc\x1b[2;1H\x1b[2K";
    let mut emulator = emulator(10, 4, output);

    let replayed = terminal(10, 4, &emulator.snapshot().unwrap());

    assert_eq!(text(&replayed), "short\n\nabc");
}

#[test]
fn an_erased_wrap_in_the_scrollback_keeps_modes_margins_and_order() {
    let output = b"\x1b[?2004h0123456789abc\x1b[2;1H\x1b[2X\x1b[3;1Hone\r\ntwo\r\nthree\x1b[2;3r\x1b[?6h\x1b[2;3H";
    let mut emulator = emulator(10, 3, output);
    let original = terminal(10, 3, output);

    let replayed = terminal(10, 3, &emulator.snapshot().unwrap());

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
        let mut replayed = terminal(10, 2, &emulator.snapshot().unwrap());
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

    let mut replayed = terminal(10, 2, &emulator.snapshot().unwrap());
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

        let replayed = terminal(20, 3, &emulator.snapshot().unwrap());

        assert_eq!(replayed.active_screen().unwrap(), Screen::Primary);
        assert_eq!(text(&replayed), "one\ntwo\nthree\nfour");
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

    let replayed = terminal(80, 24, &emulator.snapshot().unwrap());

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
    let narrow = terminal(10, 3, &emulator.snapshot().unwrap());
    assert_eq!(text(&narrow), "first\na line of\n20 columns\nlast");
    assert_eq!(narrow.scrollback_rows().unwrap(), 1);

    emulator.resize(20, 4).unwrap();
    let wide = terminal(20, 4, &emulator.snapshot().unwrap());
    assert_eq!(text(&wide), "first\na line of 20 columns\nlast");
    assert_eq!(wide.scrollback_rows().unwrap(), 0);
}

#[test]
fn resizing_on_the_alternate_screen_reflows_the_primary_screen_behind_it() {
    let mut emulator = emulator(20, 4, b"a line of 20 columns\x1b[?1049h\x1b[Heditor");

    emulator.resize(10, 4).unwrap();
    let replayed = terminal(10, 4, &emulator.snapshot().unwrap());
    assert_eq!(replayed.active_screen().unwrap(), Screen::Alternate);
    assert_eq!(text(&replayed), "editor");

    emulator.feed(b"\x1b[?1049l");
    let replayed = terminal(10, 4, &emulator.snapshot().unwrap());
    assert_eq!(text(&replayed), "a line of\n20 columns");
}

#[test]
fn a_size_without_cells_is_an_error_and_changes_nothing() {
    assert!(Emulator::new(0, 24).is_err());
    let mut emulator = emulator(20, 3, b"text");
    let before = emulator.snapshot().unwrap();
    assert!(emulator.resize(0, 3).is_err());
    assert!(emulator.resize(20, 0).is_err());
    assert_eq!(emulator.snapshot().unwrap(), before);
}
