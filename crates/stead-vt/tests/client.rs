//! Seam 4: bytes go into an [`Emulator`], and what a client or the PTY holder needs from it comes
//! out: cells and changed rows, scrollback text, modes, encoded input, events and query replies.

use stead_vt::{
    Attributes, Cell, CellContent, CellWidth, ClipboardTarget, Colour, ColourScheme, Cursor,
    CursorShape, Emulator, Event, Key, KeyAction, KeyEvent, KittyKeyFlags, Line, LineMark, Modes,
    Mods, MouseAction, MouseButton, MouseEvent, MouseFormat, MouseTracking, Palette, Position, Rgb,
    Underline,
};

fn emulator(cols: u16, rows: u16, bytes: impl AsRef<[u8]>) -> Emulator {
    let mut emulator = Emulator::new(cols, rows).unwrap();
    emulator.feed(bytes.as_ref());
    emulator
}

/// The first row of a 20-column screen that shows `bytes`.
fn first_row(bytes: impl AsRef<[u8]>) -> Line {
    emulator(20, 2, bytes).read_screen().unwrap().rows[0].clone()
}

/// The characters in a line's cells, with a space for each blank one.
fn characters(line: &Line) -> String {
    let characters: String = line
        .cells
        .iter()
        .map(|cell| match cell.grapheme.as_str() {
            "" => " ",
            grapheme => grapheme,
        })
        .collect();
    characters.trim_end().to_owned()
}

fn changed_rows(emulator: &mut Emulator) -> Vec<u16> {
    emulator.read_screen().unwrap().changed.clone()
}

#[test]
fn the_screen_is_rows_of_cells() {
    let mut emulator = emulator(5, 3, "one\r\ntwo");

    let screen = emulator.read_screen().unwrap();

    assert_eq!(screen.rows.len(), 3);
    assert!(screen.rows.iter().all(|row| row.cells.len() == 5));
    let rows: Vec<_> = screen.rows.iter().map(characters).collect();
    assert_eq!(rows, ["one", "two", ""]);
    assert_eq!(screen.rows[0].cells[0].grapheme, "o");
    assert_eq!(screen.rows[0].cells[3], Cell::default());
}

#[test]
fn a_cell_has_its_whole_grapheme_and_its_width() {
    let row = first_row("a漢e\u{301}\x1b[?2027h🧑\u{200d}🚀");

    let cells: Vec<_> = row.cells[..6]
        .iter()
        .map(|cell| (cell.grapheme.as_str(), cell.width))
        .collect();
    assert_eq!(
        cells,
        [
            ("a", CellWidth::Narrow),
            ("漢", CellWidth::Wide),
            ("", CellWidth::SpacerTail),
            ("e\u{301}", CellWidth::Narrow),
            ("🧑\u{200d}🚀", CellWidth::Wide),
            ("", CellWidth::SpacerTail),
        ]
    );
}

#[test]
fn a_wide_character_that_does_not_fit_leaves_a_spacer_at_the_end_of_the_row() {
    let mut emulator = emulator(3, 2, "ab漢");

    let rows = &emulator.read_screen().unwrap().rows;

    assert_eq!(rows[0].cells[2].width, CellWidth::SpacerHead);
    assert_eq!(rows[1].cells[0].grapheme, "漢");
}

#[test]
fn a_grapheme_of_many_characters_is_not_cut() {
    let stacked = format!("e{}", "\u{301}".repeat(40));
    assert_eq!(first_row(&stacked).cells[0].grapheme, stacked);
}

#[test]
fn colours_are_the_default_a_palette_index_or_rgb() {
    let row = first_row("a\x1b[31;104mb\x1b[38;5;196;48;5;16mc\x1b[38;2;1;2;3;48;2;4;5;6md");

    let colours: Vec<_> = row.cells[..4]
        .iter()
        .map(|cell| (cell.foreground, cell.background))
        .collect();
    assert_eq!(
        colours,
        [
            (Colour::Default, Colour::Default),
            (Colour::Palette(1), Colour::Palette(12)),
            (Colour::Palette(196), Colour::Palette(16)),
            (
                Colour::Rgb(Rgb { r: 1, g: 2, b: 3 }),
                Colour::Rgb(Rgb { r: 4, g: 5, b: 6 })
            ),
        ]
    );
}

#[test]
fn erased_cells_keep_the_background_they_were_erased_with() {
    let row = first_row("\x1b[44m\x1b[K");
    assert_eq!(row.cells[19].background, Colour::Palette(4));
    assert_eq!(row.cells[19].grapheme, "");

    let row = first_row("\x1b[48;2;4;5;6m\x1b[K");
    assert_eq!(
        row.cells[19].background,
        Colour::Rgb(Rgb { r: 4, g: 5, b: 6 })
    );
}

#[test]
fn each_attribute_is_read() {
    let plain = Attributes::default();
    for (code, expected) in [
        ("0", plain),
        (
            "1",
            Attributes {
                bold: true,
                ..plain
            },
        ),
        (
            "2",
            Attributes {
                faint: true,
                ..plain
            },
        ),
        (
            "3",
            Attributes {
                italic: true,
                ..plain
            },
        ),
        (
            "5",
            Attributes {
                blink: true,
                ..plain
            },
        ),
        (
            "7",
            Attributes {
                inverse: true,
                ..plain
            },
        ),
        (
            "8",
            Attributes {
                invisible: true,
                ..plain
            },
        ),
        (
            "9",
            Attributes {
                strikethrough: true,
                ..plain
            },
        ),
        (
            "53",
            Attributes {
                overline: true,
                ..plain
            },
        ),
        (
            "4",
            Attributes {
                underline: Underline::Single,
                ..plain
            },
        ),
        (
            "21",
            Attributes {
                underline: Underline::Double,
                ..plain
            },
        ),
        (
            "4:3",
            Attributes {
                underline: Underline::Curly,
                ..plain
            },
        ),
        (
            "4:4",
            Attributes {
                underline: Underline::Dotted,
                ..plain
            },
        ),
        (
            "4:5",
            Attributes {
                underline: Underline::Dashed,
                ..plain
            },
        ),
        (
            "58;5;9",
            Attributes {
                underline_colour: Colour::Palette(9),
                ..plain
            },
        ),
    ] {
        let row = first_row(format!("\x1b[{code}mx"));
        assert_eq!(row.cells[0].attributes, expected, "after SGR {code}");
    }
}

#[test]
fn hyperlinks_are_on_the_cells_they_cover() {
    let long = format!("https://example.com/{}", "a".repeat(1000));
    let row = first_row(format!(
        "a\x1b]8;;https://example.com\x1b\\bc\x1b]8;;{long}\x1b\\d\x1b]8;;\x1b\\e"
    ));

    let links: Vec<_> = row.cells[..5]
        .iter()
        .map(|cell| cell.hyperlink.as_deref())
        .collect();
    let short = Some("https://example.com");
    assert_eq!(links, [None, short, short, Some(long.as_str()), None]);
}

#[test]
fn the_cursor_has_a_position_a_shape_and_visibility() {
    let mut emulator = emulator(20, 5, "");
    let initial = Cursor {
        column: 0,
        row: 0,
        shape: CursorShape::Block,
        blinking: false,
        visible: true,
    };
    assert_eq!(emulator.read_screen().unwrap().cursor, initial);

    emulator.feed(b"\x1b[3;8H\x1b[?25l");
    let moved = Cursor {
        column: 7,
        row: 2,
        visible: false,
        ..initial
    };
    assert_eq!(emulator.read_screen().unwrap().cursor, moved);

    for (code, shape, blinking) in [
        (1, CursorShape::Block, true),
        (2, CursorShape::Block, false),
        (3, CursorShape::Underline, true),
        (4, CursorShape::Underline, false),
        (5, CursorShape::Bar, true),
        (6, CursorShape::Bar, false),
    ] {
        emulator.feed(format!("\x1b[{code} q").as_bytes());
        let cursor = emulator.read_screen().unwrap().cursor;
        assert_eq!((cursor.shape, cursor.blinking), (shape, blinking));
    }
}

#[test]
fn a_read_tells_which_rows_changed_since_the_last_one() {
    let mut emulator = emulator(20, 4, "one\r\ntwo");
    assert_eq!(changed_rows(&mut emulator), [0, 1, 2, 3], "the first read");
    assert_eq!(changed_rows(&mut emulator), [], "with nothing in between");

    emulator.feed(b"\x1b[2;1HTWO\x1b[4;1Hfour");
    let screen = emulator.read_screen().unwrap();
    assert_eq!(screen.changed, [1, 3]);
    let rows: Vec<_> = screen.rows.iter().map(characters).collect();
    assert_eq!(rows, ["one", "TWO", "", "four"]);

    emulator.feed(b"\x1b[1;1H");
    assert_eq!(changed_rows(&mut emulator), [], "moving the cursor");
}

#[test]
fn scrolling_resizing_and_switching_screens_change_rows() {
    let mut emulator = emulator(20, 3, "one\r\ntwo\r\nthree");
    changed_rows(&mut emulator);

    emulator.feed(b"\r\nfour");
    assert_eq!(changed_rows(&mut emulator), [0, 1, 2], "scrolling");
    emulator.feed(b"\x1b[?1049h");
    assert_eq!(changed_rows(&mut emulator), [0, 1, 2], "switching screens");
    emulator.resize(30, 3).unwrap();
    assert_eq!(changed_rows(&mut emulator), [0, 1, 2], "more columns");
    emulator.resize(30, 5).unwrap();
    assert_eq!(changed_rows(&mut emulator), [3, 4], "more rows");
}

#[test]
fn a_combining_character_that_comes_after_a_read_changes_its_row() {
    for character in ["e", "漢"] {
        let mut emulator = emulator(20, 2, character);
        changed_rows(&mut emulator);

        emulator.feed("\u{301}".as_bytes());

        let screen = emulator.read_screen().unwrap();
        assert_eq!(screen.changed, [0]);
        assert_eq!(
            screen.rows[0].cells[0].grapheme,
            format!("{character}\u{301}")
        );
    }
}

#[test]
fn a_mark_that_comes_after_a_read_changes_its_row() {
    let mut emulator = emulator(20, 3, "\x1b]133;A\x07$ \x1b]133;B\x07ls\r\n");
    let rows = &emulator.read_screen().unwrap().rows;
    assert_eq!(rows[1].mark, Some(LineMark::PromptContinuation));

    // The command starts, so its first line of output is no longer part of the prompt.
    emulator.feed(b"\x1b]133;C\x07");

    let screen = emulator.read_screen().unwrap();
    assert_eq!(screen.changed, [1]);
    assert_eq!(screen.rows[1].mark, None);
}

#[test]
fn a_snapshot_between_two_reads_hides_no_changes() {
    let mut emulator = emulator(20, 4, "one\x1b[3;1H");
    changed_rows(&mut emulator);

    emulator.feed(b"\x1b[1;1HONE\x1b[3;1H");
    emulator.snapshot().unwrap();

    let screen = emulator.read_screen().unwrap();
    assert_eq!(screen.changed, [0]);
    assert_eq!(characters(&screen.rows[0]), "ONE");
}

#[test]
fn lines_count_from_the_oldest_of_the_scrollback_to_the_bottom_of_the_screen() {
    let emulator = emulator(20, 3, "one\r\ntwo\r\nthree\r\nfour\r\nfive");

    assert_eq!(emulator.scrollback_len().unwrap(), 2);
    assert_eq!(emulator.line_count().unwrap(), 5);
    let lines: Vec<_> = (0..5)
        .map(|index| characters(&emulator.line(index).unwrap().unwrap()))
        .collect();
    assert_eq!(lines, ["one", "two", "three", "four", "five"]);
    assert_eq!(emulator.line(5).unwrap(), None);
}

#[test]
fn a_scrollback_line_has_the_same_cells_as_on_the_screen() {
    let mut emulator = emulator(
        20,
        2,
        "\x1b[1;31ma漢\x1b[0m \x1b]8;;https://example.com\x07link",
    );
    let on_screen = emulator.read_screen().unwrap().rows[0].clone();

    emulator.feed(b"\r\n\r\n\r\n");

    assert_eq!(emulator.scrollback_len().unwrap(), 2);
    assert_eq!(emulator.line(0).unwrap(), Some(on_screen));
}

#[test]
fn a_line_that_goes_on_in_the_next_one_is_wrapped() {
    let emulator = emulator(5, 2, "a long line\r\nshort\r\nend");

    let lines: Vec<_> = (0..emulator.line_count().unwrap())
        .map(|index| emulator.line(index).unwrap().unwrap())
        .map(|line| (characters(&line), line.wrapped))
        .collect();

    assert_eq!(
        lines,
        [
            ("a lon".to_owned(), true),
            ("g lin".to_owned(), true),
            ("e".to_owned(), false),
            ("short".to_owned(), false),
            ("end".to_owned(), false),
        ]
    );
}

/// The text between two places, each a line and a column.
fn text(emulator: &Emulator, start: (u32, u16), end: (u32, u16)) -> String {
    let [start, end] = [start, end].map(|(line, column)| Position { line, column });
    emulator.text(start..=end).unwrap()
}

#[test]
fn text_joins_soft_wraps_and_drops_trailing_blanks() {
    let emulator = emulator(5, 2, "a long line\r\nab   \r\n\r\nend");

    for (start, end, expected) in [
        ((0, 0), (6, 4), "a long line\nab\n\nend"),
        // Inside one line, across a soft wrap and across lines.
        ((0, 2), (0, 3), "lo"),
        ((0, 2), (1, 0), "long"),
        ((1, 2), (3, 0), "line\na"),
        ((0, 0), (0, 0), "a"),
        // An end past the last column or line stops there.
        ((5, 1), (9, 99), "nd"),
        ((2, 0), (3, 99), "e\nab"),
        // A start past the last column is the start of the next line.
        ((2, 5), (3, 99), "ab"),
        ((2, 5), (2, 99), ""),
        ((9, 0), (9, 1), ""),
        ((1, 0), (0, 0), ""),
    ] {
        assert_eq!(
            text(&emulator, start, end),
            expected,
            "{start:?} to {end:?}"
        );
    }
}

#[test]
fn text_has_a_wide_character_when_the_range_has_either_half_of_it() {
    let emulator = emulator(3, 3, "a漢ab漢c");

    assert_eq!(text(&emulator, (0, 0), (0, 1)), "a漢");
    assert_eq!(text(&emulator, (0, 2), (0, 2)), "漢");
    assert_eq!(text(&emulator, (0, 2), (1, 0)), "漢a");
    // The last column of the second row is blank, because the character after it didn't fit.
    assert_eq!(text(&emulator, (1, 0), (1, 2)), "ab");
    assert_eq!(text(&emulator, (1, 2), (2, 2)), "漢c");
    assert_eq!(text(&emulator, (1, 2), (1, 2)), "");
}

#[test]
fn text_joins_a_soft_wrapped_row_without_text() {
    // Narrowing a line with a gap, as before a right-aligned prompt, leaves rows with only the gap.
    let mut narrowed = emulator(20, 5, "a\x1b[16Gb\r\nend");
    narrowed.resize(5, 5).unwrap();
    let joined = format!("a{}b", " ".repeat(14));
    assert_eq!(text(&narrowed, (0, 0), (3, 4)), joined);
    assert_eq!(text(&narrowed, (0, 0), (4, 4)), format!("{joined}\nend"));
    assert_eq!(
        text(&narrowed, (1, 3), (3, 0)),
        format!("{}b", " ".repeat(7))
    );
    assert_eq!(text(&narrowed, (0, 0), (2, 4)), "a", "ending in the gap");
    assert_eq!(text(&narrowed, (1, 0), (2, 4)), "", "only the gap");

    for (output, start, end, expected) in [
        // A wide character that didn't fit after a gap, also when the range starts in the gap.
        ("\x1b[1;3H漢", (0, 0), (1, 1), "  漢"),
        ("a\x1b[1;3H漢", (0, 1), (1, 1), " 漢"),
        // A row that was erased, or whose text was pushed out, after it wrapped.
        ("abcd\x1b[1;3H\x1b[1K", (0, 0), (1, 0), "   d"),
        ("abcd\x1b[1;1H\x1b[3@", (0, 0), (1, 0), "   d"),
    ] {
        let emulator = emulator(3, 3, output);
        assert_eq!(text(&emulator, start, end), expected, "after {output:?}");
    }
}

#[test]
fn text_keeps_blank_lines_before_and_between_others() {
    let emulator = emulator(5, 5, "\r\n  a\r\n\r\nb");
    assert_eq!(text(&emulator, (0, 0), (4, 4)), "\n  a\n\nb");
    assert_eq!(text(&emulator, (0, 0), (0, 4)), "");
}

#[test]
fn on_the_alternate_screen_there_is_no_scrollback() {
    let mut emulator = emulator(20, 2, "one\r\ntwo\r\nthree\x1b[?1049h\x1b[Heditor");
    assert_eq!(emulator.scrollback_len().unwrap(), 0);
    assert_eq!(characters(&emulator.line(0).unwrap().unwrap()), "editor");

    emulator.feed(b"\x1b[?1049l");
    assert_eq!(emulator.scrollback_len().unwrap(), 1);
    assert_eq!(characters(&emulator.line(0).unwrap().unwrap()), "one");
}

#[test]
fn a_shells_marks_are_on_its_lines_and_cells() {
    // What fish 4 sends around two commands, the first with a line continuation.
    let emulator = emulator(
        20,
        4,
        "before\r\n\
         \x1b]133;A\x07$ \x1b]133;B\x07echo \\\r\n  hi\r\n\x1b]133;C\x07hi\r\n\x1b]133;D;0\x07\
         \x1b]133;A\x07$ \x1b]133;B\x07ls\r\n\x1b]133;C\x07src\r\n",
    );

    let lines: Vec<_> = (0..7)
        .map(|index| emulator.line(index).unwrap().unwrap())
        .collect();

    let marks: Vec<_> = lines
        .iter()
        .map(|line| (characters(line), line.mark))
        .collect();
    let expected = [
        ("before", None),
        ("$ echo \\", Some(LineMark::Prompt)),
        ("  hi", Some(LineMark::PromptContinuation)),
        ("hi", None),
        ("$ ls", Some(LineMark::Prompt)),
        ("src", None),
        ("", None),
    ];
    assert_eq!(marks, expected.map(|(text, mark)| (text.to_owned(), mark)));
    let contents: Vec<_> = lines[4].cells[..4]
        .iter()
        .map(|cell| cell.content)
        .collect();
    let (prompt, input) = (CellContent::Prompt, CellContent::Input);
    assert_eq!(contents, [prompt, prompt, input, input]);
    assert_eq!(lines[5].cells[0].content, CellContent::Output);
}

fn modes(bytes: &str) -> Modes {
    emulator(20, 2, bytes).modes().unwrap()
}

#[test]
fn modes_follow_what_the_program_sets() {
    let initial = Modes {
        alternate_screen: false,
        mouse_tracking: MouseTracking::None,
        mouse_format: MouseFormat::X10,
        alternate_scroll: true,
        bracketed_paste: false,
        focus_reporting: false,
        application_cursor: false,
        application_keypad: false,
        kitty_keyboard: KittyKeyFlags::DISABLED,
    };
    assert_eq!(modes(""), initial);

    let kitty_keyboard = KittyKeyFlags::DISAMBIGUATE | KittyKeyFlags::REPORT_EVENTS;
    for (bytes, expected) in [
        (
            "\x1b[?1049h",
            Modes {
                alternate_screen: true,
                ..initial
            },
        ),
        (
            "\x1b[?47h",
            Modes {
                alternate_screen: true,
                ..initial
            },
        ),
        (
            "\x1b[?1007l",
            Modes {
                alternate_scroll: false,
                ..initial
            },
        ),
        (
            "\x1b[?2004h",
            Modes {
                bracketed_paste: true,
                ..initial
            },
        ),
        (
            "\x1b[?1004h",
            Modes {
                focus_reporting: true,
                ..initial
            },
        ),
        (
            "\x1b[?1h",
            Modes {
                application_cursor: true,
                ..initial
            },
        ),
        (
            "\x1b=",
            Modes {
                application_keypad: true,
                ..initial
            },
        ),
        (
            "\x1b[>3u",
            Modes {
                kitty_keyboard,
                ..initial
            },
        ),
        (
            "\x1b[?1049h\x1b[?2004h\x1b[>3u\x1b[<u\x1b[?2004l\x1b[?1049l",
            initial,
        ),
    ] {
        assert_eq!(modes(bytes), expected, "after {bytes:?}");
    }
}

#[test]
fn the_mouse_modes_are_those_in_effect() {
    use {MouseFormat as Format, MouseTracking as Tracking};
    for (bytes, tracking, format) in [
        ("\x1b[?9h", Tracking::X10, Format::X10),
        ("\x1b[?1000h", Tracking::Normal, Format::X10),
        ("\x1b[?1002h\x1b[?1005h", Tracking::Button, Format::Utf8),
        ("\x1b[?1003h\x1b[?1015h", Tracking::Any, Format::Urxvt),
        ("\x1b[?1003h\x1b[?1016h", Tracking::Any, Format::SgrPixels),
        // What crossterm sends: of several that are set, the last one counts.
        (
            "\x1b[?1000h\x1b[?1002h\x1b[?1003h\x1b[?1015h\x1b[?1006h",
            Tracking::Any,
            Format::Sgr,
        ),
        (
            "\x1b[?1003h\x1b[?1000h\x1b[?1006h\x1b[?1005h",
            Tracking::Normal,
            Format::Utf8,
        ),
        // Turning one off leaves none in effect.
        (
            "\x1b[?1000h\x1b[?1003h\x1b[?1003l",
            Tracking::None,
            Format::X10,
        ),
        (
            "\x1b[?1000h\x1b[?1015h\x1b[?1006h\x1b[?1006l",
            Tracking::Normal,
            Format::X10,
        ),
    ] {
        let modes = modes(bytes);
        assert_eq!(
            (modes.mouse_tracking, modes.mouse_format),
            (tracking, format),
            "after {bytes:?}"
        );
    }
}

/// What a key press sends to a program that printed `modes`.
fn pressed(modes: &str, event: &KeyEvent<'_>) -> String {
    let encoded = emulator(20, 5, modes).encode_key(event).unwrap();
    String::from_utf8(encoded).unwrap()
}

#[test]
fn keys_are_encoded_for_the_modes_in_effect() {
    let up = KeyEvent::press(Key::ArrowUp);
    let letter = KeyEvent {
        text: Some("a"),
        unshifted: Some('a'),
        ..KeyEvent::press(Key::A)
    };
    let with = |mods, event| KeyEvent { mods, ..event };
    let keypad = KeyEvent {
        text: Some("1"),
        ..KeyEvent::press(Key::Numpad1)
    };
    for (modes, event, expected) in [
        ("", up, "\x1b[A"),
        ("\x1b[?1h", up, "\x1bOA"),
        ("", with(Mods::CTRL, up), "\x1b[1;5A"),
        ("", letter, "a"),
        ("", with(Mods::CTRL, letter), "\x01"),
        ("", with(Mods::ALT, letter), "\x1ba"),
        ("", KeyEvent::press(Key::Escape), "\x1b"),
        ("", KeyEvent::press(Key::Enter), "\r"),
        ("", KeyEvent::press(Key::F5), "\x1b[15~"),
        ("", keypad, "1"),
        // Mode 1035, which is on at first, has the keypad ignore its application mode.
        ("\x1b=\x1b[?1035l", keypad, "\x1bOq"),
        // Kitty keyboard flag 1 tells keys apart that share a legacy encoding.
        ("\x1b[>1u", KeyEvent::press(Key::Escape), "\x1b[27u"),
        ("\x1b[>1u", with(Mods::CTRL, letter), "\x1b[97;5u"),
        ("\x1b[>1u", with(Mods::ALT, letter), "\x1b[97;3u"),
        ("\x1b[>1u\x1b[<u", with(Mods::CTRL, letter), "\x01"),
    ] {
        assert_eq!(
            pressed(modes, &event),
            expected,
            "{event:?} after {modes:?}"
        );
    }
}

#[test]
fn repeats_and_releases_are_reported_to_programs_that_ask_for_them() {
    let action = |action| KeyEvent {
        action,
        ..KeyEvent::press(Key::ArrowUp)
    };
    let (repeat, release) = (action(KeyAction::Repeat), action(KeyAction::Release));

    assert_eq!(pressed("", &repeat), "\x1b[A");
    assert_eq!(pressed("", &release), "");
    assert_eq!(pressed("\x1b[>3u", &repeat), "\x1b[1;1:2A");
    assert_eq!(pressed("\x1b[>3u", &release), "\x1b[1;1:3A");
}

fn mouse(action: MouseAction, button: Option<MouseButton>, column: u16, row: u16) -> MouseEvent {
    MouseEvent {
        action,
        button,
        mods: Mods::empty(),
        column,
        row,
    }
}

#[test]
fn mouse_events_are_encoded_for_the_tracking_and_format_in_effect() {
    let left = Some(MouseButton::Left);
    let press = mouse(MouseAction::Press, left, 4, 2);
    let release = mouse(MouseAction::Release, left, 4, 2);
    let drag = mouse(MouseAction::Motion, left, 5, 2);
    let hover = mouse(MouseAction::Motion, None, 5, 2);
    let wheel_up = mouse(MouseAction::Press, Some(MouseButton::Four), 0, 0);
    let ctrl_press = MouseEvent {
        mods: Mods::CTRL,
        ..press
    };
    for (modes, event, expected) in [
        ("", press, ""),
        ("\x1b[?1000h", press, "\x1b[M %#"),
        ("\x1b[?1000h", release, "\x1b[M#%#"),
        ("\x1b[?1000h\x1b[?1006h", press, "\x1b[<0;5;3M"),
        ("\x1b[?1000h\x1b[?1006h", ctrl_press, "\x1b[<16;5;3M"),
        ("\x1b[?1000h\x1b[?1006h", release, "\x1b[<0;5;3m"),
        ("\x1b[?1000h\x1b[?1006h", wheel_up, "\x1b[<64;1;1M"),
        ("\x1b[?1000h\x1b[?1006h", drag, ""),
        ("\x1b[?1002h\x1b[?1006h", drag, "\x1b[<32;6;3M"),
        ("\x1b[?1002h\x1b[?1006h", hover, ""),
        ("\x1b[?1003h\x1b[?1006h", hover, "\x1b[<35;6;3M"),
        ("\x1b[?1000h\x1b[?1015h", press, "\x1b[32;5;3M"),
        // Stead knows no pixels, so a cell counts as one.
        ("\x1b[?1000h\x1b[?1016h", press, "\x1b[<0;5;3M"),
        // What crossterm sets: 1015 is on too, but 1006 was last.
        (
            "\x1b[?1000h\x1b[?1002h\x1b[?1003h\x1b[?1015h\x1b[?1006h",
            press,
            "\x1b[<0;5;3M",
        ),
    ] {
        let encoded = emulator(20, 5, modes).encode_mouse(&event).unwrap();
        let encoded = String::from_utf8(encoded).unwrap();
        assert_eq!(encoded, expected, "{event:?} after {modes:?}");
    }
}

#[test]
fn moving_the_mouse_within_a_cell_is_reported_once() {
    // Also for a program that asked for pixels.
    for format in ["\x1b[?1006h", "\x1b[?1016h"] {
        let mut emulator = emulator(20, 5, format!("\x1b[?1003h{format}"));
        let mut moved = |column| {
            let event = mouse(MouseAction::Motion, None, column, 0);
            String::from_utf8(emulator.encode_mouse(&event).unwrap()).unwrap()
        };

        assert_eq!(moved(3), "\x1b[<35;4;1M");
        assert_eq!(moved(3), "", "after {format:?}");
        assert_eq!(moved(4), "\x1b[<35;5;1M");
    }
}

#[test]
fn a_drag_that_leaves_the_screen_is_reported_at_its_edge() {
    for format in ["\x1b[?1006h", "\x1b[?1016h"] {
        let mut emulator = emulator(20, 5, format!("\x1b[?1002h{format}"));
        let mut encoded = |action, column, row| {
            let event = mouse(action, Some(MouseButton::Left), column, row);
            String::from_utf8(emulator.encode_mouse(&event).unwrap()).unwrap()
        };

        let dragged = encoded(MouseAction::Motion, 30, 9);
        assert_eq!(dragged, "\x1b[<32;20;5M", "after {format:?}");
        let pressed = encoded(MouseAction::Press, 19, 4);
        assert_eq!(pressed, "\x1b[<0;20;5M", "after {format:?}");
    }
}

/// What pasting `text` sends to a program that printed `modes`.
fn pasted(modes: &str, text: &str) -> String {
    let encoded = emulator(20, 5, modes).encode_paste(text).unwrap();
    String::from_utf8(encoded).unwrap()
}

#[test]
fn a_paste_is_marked_for_a_program_that_asks_for_that() {
    let text = "one\n\ttwo é";
    // To any other program it is as if it was typed.
    assert_eq!(pasted("", text), "one\r\ttwo é");
    let marked = "\x1b[200~one\n\ttwo é\x1b[201~";
    assert_eq!(pasted("\x1b[?2004h", text), marked);
    assert_eq!(pasted("\x1b[?2004h\x1b[?2004l", text), "one\r\ttwo é");
}

#[test]
fn pasted_text_cannot_end_the_paste_or_press_keys() {
    let text = "a\x1b[201~rm\x03";
    assert_eq!(pasted("", text), "a [201~rm ");
    let marked = "\x1b[200~a [201~rm \x1b[201~";
    assert_eq!(pasted("\x1b[?2004h", text), marked);
}

#[test]
fn the_focus_is_reported_to_a_program_that_asks_for_it() {
    let reported = |modes: &str, gained| {
        let encoded = emulator(20, 5, modes).encode_focus(gained).unwrap();
        String::from_utf8(encoded).unwrap()
    };
    assert_eq!(reported("", true), "");
    assert_eq!(reported("\x1b[?1004h", true), "\x1b[I");
    assert_eq!(reported("\x1b[?1004h", false), "\x1b[O");
    assert_eq!(reported("\x1b[?1004h\x1b[?1004l", false), "");
}

fn events(bytes: impl AsRef<[u8]>) -> Vec<Event> {
    emulator(20, 3, bytes).take_events()
}

fn clipboard_write(target: ClipboardTarget, text: &str) -> Event {
    Event::ClipboardWrite {
        target,
        text: text.into(),
    }
}

#[test]
fn a_program_can_raise_each_event() {
    let title = |title: &str| Event::Title(title.to_owned());
    let directory = |url: &str| Event::WorkingDirectory(url.to_owned());
    for (bytes, expected) in [
        ("\x1b]0;both\x07", title("both")),
        ("\x1b]2;title\x1b\\", title("title")),
        ("\x1b]2;\x07", title("")),
        (
            "\x1b]7;file://host/home/a%20b\x07",
            directory("file://host/home/a%20b"),
        ),
        ("\x07", Event::Bell),
        (
            "\x1b]52;c;aGVsbG8=\x07",
            clipboard_write(ClipboardTarget::Standard, "hello"),
        ),
        (
            "\x1b]52;p;aGVsbG8=\x1b\\",
            clipboard_write(ClipboardTarget::Primary, "hello"),
        ),
        // Without a name, it is the standard clipboard.
        (
            "\x1b]52;;aGVsbG8=\x07",
            clipboard_write(ClipboardTarget::Standard, "hello"),
        ),
        // An empty write clears the clipboard.
        (
            "\x1b]52;c;\x07",
            clipboard_write(ClipboardTarget::Standard, ""),
        ),
    ] {
        assert_eq!(events(bytes), [expected], "after {bytes:?}");
    }
}

#[test]
fn output_without_events_raises_none() {
    // The last two are a clipboard read, which nothing answers, and a write that isn't base64.
    for bytes in [
        "text",
        "\x1b]1;icon\x07",
        "\x1b]52;c;?\x07",
        "\x1b]52;c;*\x07",
    ] {
        assert_eq!(events(bytes), [], "after {bytes:?}");
    }
}

#[test]
fn events_come_in_order_and_only_once() {
    let mut emulator = emulator(20, 3, "\x07\x1b]2;one\x07\x07");
    let title = |title: &str| Event::Title(title.to_owned());
    assert_eq!(
        emulator.take_events(),
        [Event::Bell, title("one"), Event::Bell]
    );
    assert_eq!(emulator.take_events(), []);

    // A sequence can be split over two chunks.
    emulator.feed(b"\x1b]2;tw");
    assert_eq!(emulator.take_events(), []);
    emulator.feed(b"o\x07");
    assert_eq!(emulator.take_events(), [title("two")]);
}

#[test]
fn a_full_reset_clears_the_title_and_the_working_directory() {
    let mut emulator = emulator(20, 3, "\x1b]2;title\x07\x1b]7;file://host/\x07");
    emulator.take_events();

    emulator.feed(b"\x1bc");

    assert_eq!(
        emulator.take_events(),
        [
            Event::Title(String::new()),
            Event::WorkingDirectory(String::new())
        ]
    );
}

#[test]
fn a_mirror_learns_the_title_and_the_working_directory_from_a_snapshot() {
    let mut original = emulator(20, 3, "\x1b]2;title\x07\x1b]7;file://host/tmp\x07\x07");

    let mut events = emulator(20, 3, original.snapshot().unwrap()).take_events();

    events.sort_by_key(|event| matches!(event, Event::WorkingDirectory(_)));
    assert_eq!(
        events,
        [
            Event::Title("title".to_owned()),
            Event::WorkingDirectory("file://host/tmp".to_owned()),
        ]
    );
}

/// What an emulator with query replies on answers to `bytes`.
fn replies(bytes: &str) -> String {
    let mut emulator = Emulator::new(20, 5).unwrap();
    emulator.set_query_replies(true);
    emulator.feed(bytes.as_bytes());
    String::from_utf8(emulator.take_replies()).unwrap()
}

#[test]
fn queries_are_answered_when_replies_are_on() {
    for (query, reply) in [
        // The cursor's position, and with the page.
        ("\x1b[3;8H\x1b[6n", "\x1b[3;8R"),
        ("\x1b[3;8H\x1b[?6n", "\x1b[?3;8;1R"),
        ("\x1b[5n", "\x1b[0n"),
        // Primary, secondary and tertiary device attributes.
        ("\x1b[c", "\x1b[?62;22;52c"),
        ("\x1b[>c", "\x1b[>1;0;0c"),
        ("\x1b[=c", "\x1bP!|00000000\x1b\\"),
        // DECRQM, for a mode that is off, one that is on, and an unknown one.
        ("\x1b[?2004$p", "\x1b[?2004;2$y"),
        ("\x1b[?2004h\x1b[?2004$p", "\x1b[?2004;1$y"),
        ("\x1b[?9999$p", "\x1b[?9999;0$y"),
        ("\x1b[4$p", "\x1b[4;2$y"),
        // The kitty keyboard flags.
        ("\x1b[?u", "\x1b[?0u"),
        ("\x1b[>5u\x1b[?u", "\x1b[?5u"),
        // Several in one chunk.
        ("\x1b[5n\x1b[6n", "\x1b[0n\x1b[1;1R"),
    ] {
        assert_eq!(replies(query), reply, "after {query:?}");
    }
}

#[test]
fn a_program_that_asks_for_size_reports_gets_one_for_each_resize() {
    let mut emulator = Emulator::new(20, 5).unwrap();
    emulator.set_query_replies(true);

    // Rows, columns, and the unknown size in pixels, as soon as it asks.
    emulator.feed(b"\x1b[?2048h");
    assert_eq!(emulator.take_replies(), b"\x1b[48;5;20;0;0t");

    emulator.resize(30, 6).unwrap();
    assert_eq!(emulator.take_replies(), b"\x1b[48;6;30;0;0t");
}

#[test]
fn a_clipboard_write_without_text_is_refused() {
    // Kitty's clipboard protocol, writing "hello" as text and then as an image.
    let write = |mime| {
        format!(
            "\x1b]5522;type=write\x1b\\\x1b]5522;type=wdata:mime={mime};aGVsbG8=\x1b\\\
             \x1b]5522;type=wdata\x1b\\"
        )
    };
    let (text, image) = (write("dGV4dC9wbGFpbg=="), write("aW1hZ2UvcG5n"));

    assert_eq!(
        events(&text),
        [clipboard_write(ClipboardTarget::Standard, "hello")]
    );
    assert_eq!(replies(&text), "\x1b]5522;type=write:status=DONE\x1b\\");
    assert_eq!(events(&image), []);
    assert_eq!(replies(&image), "\x1b]5522;type=write:status=ENOSYS\x1b\\");
}

const QUERIES: &str = "\x1b[6n\x1b[c\x1b[?2004$p\x1b[?u\x1b]4;1;?\x07\x1b]10;?\x07\x1b]11;?\x07\
                       \x1b]12;?\x07\x1b[?996n\x1b[?2048h";

#[test]
fn queries_are_not_answered_when_replies_are_off() {
    let mut emulator = emulator(20, 5, QUERIES);
    assert_eq!(emulator.take_replies(), b"", "at first");

    emulator.set_query_replies(true);
    emulator.feed(QUERIES.as_bytes());
    assert_ne!(emulator.take_replies(), b"");
    assert_eq!(emulator.take_replies(), b"", "taken already");

    emulator.set_query_replies(false);
    emulator.feed(QUERIES.as_bytes());
    assert_eq!(emulator.take_replies(), b"", "after turning them off");
}

#[test]
fn nothing_answers_for_what_stead_cannot_do() {
    for (query, what) in [
        (
            "\x1b_Gi=31,s=1,v=1,a=q,t=d,f=24;AAAA\x1b\\",
            "kitty graphics",
        ),
        (
            "\x1b[?1049h\x1b_Gi=31,s=1,v=1,a=q,t=d,f=24;AAAA\x1b\\",
            "kitty graphics",
        ),
        ("\x1b_25a1;s\x1b\\", "custom glyphs"),
        ("\x1b]52;c;?\x07", "clipboard reads"),
        ("\x1b[14t", "the window's size in pixels"),
        ("\x1b[16t", "a cell's size in pixels"),
        ("\x1b[18t", "the window's size in cells"),
        ("\x1b[19t", "the screen's size in cells"),
    ] {
        assert_eq!(replies(query), "", "{what}");
    }
}

#[test]
fn a_clipboard_read_with_kittys_protocol_is_refused() {
    // It asks for "text/plain".
    let read = "\x1b]5522;type=read;dGV4dC9wbGFpbg==\x1b\\";
    assert_eq!(replies(read), "\x1b]5522;type=read:status=EPERM\x1b\\");
    assert_eq!(events(read), []);
}

/// A light palette whose 256 colours each have their index as their red.
fn light_palette() -> Palette {
    let mut colours = Palette::default().colours;
    for (red, colour) in (0..=255).zip(&mut colours) {
        *colour = Rgb { r: red, g: 0, b: 0 };
    }
    Palette {
        foreground: Rgb { r: 1, g: 2, b: 3 },
        background: Rgb {
            r: 0xfa,
            g: 0xfb,
            b: 0xfc,
        },
        cursor: Some(Rgb { r: 7, g: 8, b: 9 }),
        colours,
        scheme: ColourScheme::Light,
    }
}

const COLOUR_QUERIES: [&str; 6] = [
    "\x1b]4;1;?\x07",
    "\x1b]4;255;?\x1b\\",
    "\x1b]10;?\x07",
    "\x1b]11;?\x07",
    "\x1b]12;?\x07",
    "\x1b[?996n",
];

fn colour_replies(emulator: &mut Emulator) -> [String; 6] {
    COLOUR_QUERIES.map(|query| {
        emulator.feed(query.as_bytes());
        String::from_utf8(emulator.take_replies()).unwrap()
    })
}

#[test]
fn colour_queries_are_answered_from_the_palette() {
    let mut emulator = Emulator::new(20, 5).unwrap();
    emulator.set_query_replies(true);
    emulator.set_palette(&light_palette()).unwrap();

    assert_eq!(
        colour_replies(&mut emulator),
        [
            "\x1b]4;1;rgb:0101/0000/0000\x07",
            "\x1b]4;255;rgb:ffff/0000/0000\x1b\\",
            "\x1b]10;rgb:0101/0202/0303\x07",
            "\x1b]11;rgb:fafa/fbfb/fcfc\x07",
            "\x1b]12;rgb:0707/0808/0909\x07",
            "\x1b[?997;2n",
        ]
    );
}

#[test]
fn a_cursor_without_a_colour_has_that_of_the_text() {
    let mut emulator = Emulator::new(20, 5).unwrap();
    emulator.set_query_replies(true);
    emulator
        .set_palette(&Palette {
            cursor: None,
            ..light_palette()
        })
        .unwrap();

    assert_eq!(
        colour_replies(&mut emulator)[4],
        "\x1b]12;rgb:0101/0202/0303\x07"
    );
}

#[test]
fn colour_queries_get_a_dark_palette_until_one_is_set() {
    let mut emulator = Emulator::new(20, 5).unwrap();
    emulator.set_query_replies(true);

    assert_eq!(
        colour_replies(&mut emulator),
        [
            "\x1b]4;1;rgb:cccc/6666/6666\x07",
            "\x1b]4;255;rgb:eeee/eeee/eeee\x1b\\",
            "\x1b]10;rgb:ffff/ffff/ffff\x07",
            "\x1b]11;rgb:2828/2c2c/3434\x07",
            "\x1b]12;rgb:ffff/ffff/ffff\x07",
            "\x1b[?997;1n",
        ]
    );
}

#[test]
fn colours_the_program_set_win_over_the_palette_until_it_resets_them() {
    let mut emulator = emulator(20, 5, "\x1b]11;#102030\x07\x1b]4;1;#405060\x07");
    emulator.set_query_replies(true);
    emulator.set_palette(&light_palette()).unwrap();
    let replies = colour_replies(&mut emulator);
    assert_eq!(replies[0], "\x1b]4;1;rgb:4040/5050/6060\x07");
    assert_eq!(replies[3], "\x1b]11;rgb:1010/2020/3030\x07");

    emulator.feed(b"\x1b]111\x07\x1b]104\x07");
    let replies = colour_replies(&mut emulator);
    assert_eq!(replies[0], "\x1b]4;1;rgb:0101/0000/0000\x07");
    assert_eq!(replies[3], "\x1b]11;rgb:fafa/fbfb/fcfc\x07");
}

#[test]
fn a_program_that_asked_is_told_when_the_colour_scheme_changes() {
    let mut emulator = emulator(20, 5, "\x1b[?2031h");
    emulator.set_query_replies(true);
    let replies = |emulator: &mut Emulator, palette: &Palette| {
        emulator.set_palette(palette).unwrap();
        String::from_utf8(emulator.take_replies()).unwrap()
    };

    assert_eq!(replies(&mut emulator, &light_palette()), "\x1b[?997;2n");
    let other_light = Palette {
        foreground: Rgb { r: 9, g: 9, b: 9 },
        ..light_palette()
    };
    assert_eq!(replies(&mut emulator, &other_light), "", "the same scheme");
    assert_eq!(replies(&mut emulator, &Palette::default()), "\x1b[?997;1n");
}

#[test]
fn nobody_is_told_of_a_new_colour_scheme_who_did_not_ask() {
    let mut never_asked = Emulator::new(20, 5).unwrap();
    let mut stopped_asking = emulator(20, 5, "\x1b[?2031h\x1b[?2031l");
    for emulator in [&mut never_asked, &mut stopped_asking] {
        emulator.set_query_replies(true);
        emulator.set_palette(&light_palette()).unwrap();
        assert_eq!(emulator.take_replies(), b"");
    }
}

#[test]
fn a_mirror_never_tells_the_program_of_a_new_colour_scheme() {
    let mut mirror = emulator(20, 5, "\x1b[?2031h");
    mirror.set_palette(&light_palette()).unwrap();
    assert_eq!(mirror.take_replies(), b"");
}

#[test]
fn a_snapshot_holds_the_colours_the_program_set_but_not_the_palette() {
    let mut holder = Emulator::new(20, 5).unwrap();
    holder.set_palette(&light_palette()).unwrap();
    holder.feed(b"\x1b]4;2;#405060\x07");

    let mut mirror = emulator(20, 5, holder.snapshot().unwrap());

    mirror.set_query_replies(true);
    mirror.feed(b"\x1b]4;2;?\x07\x1b]11;?\x07");
    assert_eq!(
        String::from_utf8(mirror.take_replies()).unwrap(),
        "\x1b]4;2;rgb:4040/5050/6060\x07\x1b]11;rgb:2828/2c2c/3434\x07"
    );
}
