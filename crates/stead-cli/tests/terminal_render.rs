//! Seam 2 of the Terminal View: every VT fixture, fed to a mirror and drawn at its own size, and a
//! snapshot of it replayed into a fresh mirror, which has to draw the same.

use std::fmt::Write as _;

use ratatui::backend::{Backend, CrosstermBackend, TestBackend};
use ratatui::buffer::{Buffer, Cell, CellWidth};
use ratatui::crossterm::cursor::SetCursorStyle;
use ratatui::layout::{Position, Rect};
use ratatui::style::{Color, Modifier};
use ratatui::{Terminal, TerminalOptions, Viewport};
use stead_cli::render::terminal::{Mirror, TerminalView};
use stead_protocol::terminal::TerminalSize;
use stead_vt::Emulator;

const COLUMNS: u16 = 80;
const ROWS: u16 = 24;

fn mirror(columns: u16, rows: u16, snapshot: &[u8]) -> Mirror {
    Mirror::new(TerminalSize::new(columns, rows).unwrap(), snapshot).unwrap()
}

/// What `mirror` looks like in an area of this size, with its cursor.
fn draw(mirror: &Mirror, columns: u16, rows: u16) -> (Buffer, Option<(Position, SetCursorStyle)>) {
    let mut terminal = Terminal::new(TestBackend::new(columns, rows)).unwrap();
    let area = Rect::new(0, 0, columns, rows);
    terminal
        .draw(|frame| frame.render_widget(TerminalView::new(mirror), area))
        .unwrap();
    let cursor = TerminalView::new(mirror).cursor(area);
    (terminal.backend().buffer().clone(), cursor)
}

/// How a cell is drawn, apart from its text. Empty for one in the terminal's defaults.
fn look(cell: &Cell) -> String {
    let mut look = String::new();
    if cell.fg != Color::Reset {
        write!(look, " fg={}", cell.fg).unwrap();
    }
    if cell.bg != Color::Reset {
        write!(look, " bg={}", cell.bg).unwrap();
    }
    if cell.modifier != Modifier::empty() {
        write!(look, " {:?}", cell.modifier).unwrap();
    }
    // What ratatui has no name for is written around the text.
    let (before, _, after) = parts(cell);
    if !before.is_empty() {
        let around = format!("{before}…{after}");
        write!(look, " {}", around.escape_debug()).unwrap();
    }
    look
}

/// The escape sequences before a cell's text, the text, and the sequences after it.
fn parts(cell: &Cell) -> (&str, &str, &str) {
    let symbol = cell.symbol();
    let mut start = 0;
    while let Some(sequence) = symbol[start..].strip_prefix('\x1b') {
        let end = if sequence.starts_with(']') {
            "\x1b\\"
        } else {
            "m"
        };
        start += 1 + sequence.find(end).unwrap() + end.len();
    }
    let text = &symbol[start..];
    let end = start + text.find('\x1b').unwrap_or(text.len());
    (&symbol[..start], &symbol[start..end], &symbol[end..])
}

/// The text of each row, then each run of cells that isn't in the terminal's defaults, then the
/// cursor.
fn golden(buffer: &Buffer, cursor: Option<(Position, SetCursorStyle)>) -> String {
    let mut text = String::new();
    let mut runs = String::new();
    for y in 0..buffer.area.height {
        let mut row = String::new();
        let mut run: Option<(u16, String)> = None;
        let mut covered = 0;
        for x in 0..buffer.area.width {
            let cell = &buffer[(x, y)];
            // The second half of a wide character has no text of its own.
            if x >= covered {
                row.push_str(parts(cell).1);
                covered = x + cell.cell_width();
            }
            let look = look(cell);
            if run.as_ref().is_none_or(|(_, before)| *before != look) {
                if let Some((start, look)) = run.filter(|(_, look)| !look.is_empty()) {
                    writeln!(runs, "{y}:{start}..{x}{look}").unwrap();
                }
                run = Some((x, look));
            }
        }
        if let Some((start, look)) = run.filter(|(_, look)| !look.is_empty()) {
            writeln!(runs, "{y}:{start}..{}{look}", buffer.area.width).unwrap();
        }
        writeln!(text, "{y:>2}│{}", row.trim_end()).unwrap();
    }
    format!("{text}\n{runs}\ncursor: {cursor:?}\n")
}

/// Asserts what the fixture draws, live and from a snapshot.
#[track_caller]
fn assert_fixture(name: &str, output: &[u8]) {
    let mut live = mirror(COLUMNS, ROWS, b"");
    live.feed(output);
    let (drawn, cursor) = draw(&live, COLUMNS, ROWS);

    let mut holder = Emulator::new(COLUMNS, ROWS).unwrap();
    holder.feed(output);
    let replayed = mirror(COLUMNS, ROWS, &holder.snapshot().unwrap());
    let (from_snapshot, its_cursor) = draw(&replayed, COLUMNS, ROWS);
    assert_eq!(
        golden(&from_snapshot, its_cursor),
        golden(&drawn, cursor),
        "{name} from a snapshot"
    );
    insta::with_settings!({ omit_expression => true }, {
        insta::assert_snapshot!(name, golden(&drawn, cursor));
    });
}

macro_rules! fixtures {
    ($($name:ident)+) => {$(
        #[test]
        fn $name() {
            let output = include_bytes!(concat!("../../../fixtures/vt/", stringify!($name), ".vt"));
            assert_fixture(stringify!($name), output);
        }
    )+

        /// So that a new fixture can't go without a golden.
        #[test]
        fn every_fixture_has_a_golden() {
            let directory = concat!(env!("CARGO_MANIFEST_DIR"), "/../../fixtures/vt");
            let mut there: Vec<String> = std::fs::read_dir(directory)
                .unwrap()
                .map(|file| file.unwrap().path())
                .map(|file| file.file_stem().unwrap().to_str().unwrap().to_owned())
                .collect();
            there.sort();
            assert_eq!(there, [$(stringify!($name)),+]);
        }
    };
}

fixtures! {
    alternate_screen
    ansi_16
    attributes
    bell
    colors_256
    lazygit_screen
    nvim_screen
    osc133_marks
    osc52_clipboard
    osc8_hyperlinks
    osc_title_cwd
    true_color
    wide_emoji_combining
}

/// The bytes that the outer terminal gets for `mirror`.
fn written(mirror: &Mirror, columns: u16, rows: u16) -> String {
    let mut bytes = Vec::new();
    let area = Rect::new(0, 0, columns, rows);
    let options = TerminalOptions {
        viewport: Viewport::Fixed(area),
    };
    let backend = CrosstermBackend::new(&mut bytes);
    let mut terminal = Terminal::with_options(backend, options).unwrap();
    terminal
        .draw(|frame| frame.render_widget(TerminalView::new(mirror), area))
        .unwrap();
    Backend::flush(terminal.backend_mut()).unwrap();
    drop(terminal);
    String::from_utf8(bytes).unwrap()
}

#[test]
fn colours_reach_the_outer_terminal_as_the_program_asked_for_them() {
    let shows = |output: &[u8]| written(&mirror(4, 1, output), 4, 1);
    // An index, so that the outer terminal's theme says what red is.
    assert!(shows(b"\x1b[31mx").contains("38;5;1;49m"));
    assert!(shows(b"\x1b[95mx").contains("38;5;13;49m"));
    assert!(shows(b"\x1b[38;5;200mx").contains("38;5;200;49m"));
    assert!(shows(b"\x1b[48;2;1;2;3mx").contains("48;2;1;2;3m"));
    let unstyled = shows(b"x");
    assert!(
        !unstyled.contains("38;") && !unstyled.contains("48;"),
        "{unstyled:?}"
    );
}

#[test]
fn what_is_drawn_looks_the_same_in_the_outer_terminal() {
    // Each underline next to a plain one, whose style mustn't leak into the other.
    let output = "\x1b[4:3mcurly\x1b[4:1m one\x1b[0m \x1b[4:2;58;5;9mtwo\x1b[0m \x1b[53mover\x1b[0m \
                  \x1b]8;;https://example.com/a\x1b\\\x1b[4:4mlink\x1b[0m\x1b]8;;\x1b\\ 界e\u{301}";
    let mut program = Emulator::new(40, 2).unwrap();
    program.feed(output.as_bytes());
    let mut outer = Emulator::new(40, 2).unwrap();
    outer.feed(written(&mirror(40, 2, output.as_bytes()), 40, 2).as_bytes());
    let (outer, program) = (outer.read_screen().unwrap(), program.read_screen().unwrap());
    for (row, expected) in outer.rows.iter().zip(&program.rows) {
        for (column, (cell, expected)) in row.cells.iter().zip(&expected.cells).enumerate() {
            // A blank that was written looks like one that wasn't.
            let blank = |cell: &stead_vt::Cell| stead_vt::Cell {
                grapheme: cell.grapheme.replace(' ', ""),
                ..cell.clone()
            };
            assert_eq!(blank(cell), blank(expected), "column {column}");
        }
    }
}

#[test]
fn only_what_changed_is_drawn_anew_and_the_rest_stays() {
    let mut live = mirror(10, 3, b"one\r\ntwo\r\nthree");
    draw(&live, 10, 3);
    live.feed(b"\x1b[2;1HTWO");
    let (drawn, _) = draw(&live, 10, 3);
    assert_eq!(drawn, Buffer::with_lines(["one", "TWO", "three     "]));
    // With nothing new, it still draws all of it.
    assert_eq!(draw(&live, 10, 3).0, drawn);
}

#[test]
fn a_smaller_area_keeps_the_row_of_the_cursor() {
    let rows = b"0\r\n1\r\n2\r\n3\r\n4\r\n5 is long";
    let at_the_end = mirror(12, 6, rows);
    let (drawn, cursor) = draw(&at_the_end, 6, 3);
    assert_eq!(drawn, Buffer::with_lines(["3     ", "4", "5 is l"]));
    assert_eq!(cursor, None, "it is to the right of what shows");

    let at_the_top = mirror(12, 6, &[&rows[..], b"\x1b[2;1H"].concat());
    let (drawn, cursor) = draw(&at_the_top, 6, 3);
    assert_eq!(drawn, Buffer::with_lines(["0     ", "1", "2"]));
    assert_eq!(cursor.unwrap().0, Position::new(0, 1));
}

#[test]
fn a_wide_character_that_is_cut_in_half_is_left_out() {
    let (drawn, _) = draw(&mirror(6, 1, "a界b".as_bytes()), 2, 1);
    assert_eq!(drawn, Buffer::with_lines(["a "]));
}

#[test]
fn a_larger_area_is_blank_around_the_terminal() {
    let small = mirror(4, 2, b"\x1b[41mabcdefgh");
    let area = Rect::new(0, 0, 6, 3);
    let mut buffer = Buffer::filled(area, Cell::new("#"));
    ratatui::widgets::Widget::render(TerminalView::new(&small), area, &mut buffer);
    let rows: Vec<String> = (0..3)
        .map(|y| (0..6).map(|x| buffer[(x, y)].symbol()).collect())
        .collect();
    assert_eq!(rows, ["abcd  ", "efgh  ", "      "]);
    assert_eq!(buffer[(3, 1)].bg, Color::Indexed(1));
    assert_eq!(buffer[(4, 1)].bg, Color::Reset);
}

#[test]
fn the_cursor_has_the_shape_the_program_gave_it() {
    let area = Rect::new(2, 3, 10, 2);
    let cursor = |output: &[u8]| TerminalView::new(&mirror(10, 2, output)).cursor(area);
    let shapes = [
        (&b"\x1b[1 q"[..], SetCursorStyle::BlinkingBlock),
        (b"\x1b[2 q", SetCursorStyle::SteadyBlock),
        (b"\x1b[3 q", SetCursorStyle::BlinkingUnderScore),
        (b"\x1b[4 q", SetCursorStyle::SteadyUnderScore),
        (b"\x1b[5 q", SetCursorStyle::BlinkingBar),
        (b"\x1b[6 q", SetCursorStyle::SteadyBar),
    ];
    for (sequence, shape) in shapes {
        let output = [sequence, b"ab"].concat();
        assert_eq!(cursor(&output), Some((Position::new(4, 3), shape)));
    }
    assert_eq!(cursor(b"ab\x1b[?25l"), None, "the program hid it");
}
