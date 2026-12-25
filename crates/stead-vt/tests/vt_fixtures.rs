//! Corpus of VT byte fixtures in `fixtures/vt/`, verified through `stead_vt::Emulator`
//! including snapshot round trips (spec #130, Seam 2).

use std::sync::Arc;

use stead_vt::{
    CellContent, CellWidth, ClipboardTarget, Colour, CursorShape, Emulator, Event, Line, LineMark,
    MouseFormat, MouseTracking, Rgb, Screen, Underline,
};

const COLS: u16 = 80;
const ROWS: u16 = 24;

fn feed_fixture(bytes: &[u8]) -> Emulator {
    let mut emulator = Emulator::new(COLS, ROWS).unwrap();
    emulator.set_query_replies(true);
    emulator.feed(bytes);
    emulator
}

fn row_text(line: &Line) -> String {
    line.cells
        .iter()
        .map(|cell| match cell.grapheme.as_str() {
            "" => " ",
            grapheme => grapheme,
        })
        .collect::<String>()
        .trim_end()
        .to_owned()
}

fn screen_text(screen: &Screen) -> Vec<String> {
    screen.rows.iter().map(row_text).collect()
}

fn strip_osc133(screen: &mut Screen) {
    for row in &mut screen.rows {
        row.mark = None;
        for cell in &mut row.cells {
            cell.content = CellContent::Output;
        }
    }
}

fn assert_snapshot_round_trip(bytes: &[u8]) -> (Emulator, Emulator) {
    assert_round_trip(bytes, true)
}

fn assert_snapshot_round_trip_without_osc133(bytes: &[u8]) -> (Emulator, Emulator) {
    assert_round_trip(bytes, false)
}

fn assert_round_trip(bytes: &[u8], preserves_osc133: bool) -> (Emulator, Emulator) {
    let mut original = feed_fixture(bytes);
    let mut original_screen = original.read_screen().unwrap().clone();
    let original_modes = original.modes().unwrap();
    let snapshot = original.snapshot().unwrap();

    let mut replayed = Emulator::new(COLS, ROWS).unwrap();
    replayed.feed(&snapshot);
    let mut replayed_screen = replayed.read_screen().unwrap().clone();
    let replayed_modes = replayed.modes().unwrap();

    // `changed` tracks each emulator's own prior read, not terminal state.
    original_screen.changed.clear();
    replayed_screen.changed.clear();
    if !preserves_osc133 {
        strip_osc133(&mut original_screen);
        strip_osc133(&mut replayed_screen);
    }

    assert_eq!(replayed_screen, original_screen);
    assert_eq!(replayed_modes, original_modes);
    (original, replayed)
}

#[test]
fn ansi_16_colours_fixture() {
    let bytes = include_bytes!("../../../fixtures/vt/ansi_16.vt");
    let (mut emulator, _) = assert_snapshot_round_trip(bytes);
    let screen = emulator.read_screen().unwrap();

    // Row 1: "FG  0-7 : [0][1]...[7]"
    for i in 0u8..8 {
        let cell = &screen.rows[1].cells[10 + usize::from(i) * 3 + 1];
        assert_eq!(cell.foreground, Colour::Palette(i));
    }
    // Row 2: "FG 8-15 : [8]...[f]"
    for i in 0u8..8 {
        let cell = &screen.rows[2].cells[10 + usize::from(i) * 3 + 1];
        assert_eq!(cell.foreground, Colour::Palette(i + 8));
    }
    // Row 3 & 4: backgrounds 0-7 and 8-15
    for i in 0u8..8 {
        assert_eq!(
            screen.rows[3].cells[10 + usize::from(i) * 3 + 1].background,
            Colour::Palette(i)
        );
        assert_eq!(
            screen.rows[4].cells[10 + usize::from(i) * 3 + 1].background,
            Colour::Palette(i + 8)
        );
    }
    // Row 5: erased tail keeps ANSI palette background 4.
    assert_eq!(screen.rows[5].cells[79].background, Colour::Palette(4));
}

#[test]
fn colors_256_fixture() {
    let bytes = include_bytes!("../../../fixtures/vt/colors_256.vt");
    let (mut emulator, _) = assert_snapshot_round_trip(bytes);
    let screen = emulator.read_screen().unwrap();

    // System palette row, 6x6x6 cube start (16) and end (231), grayscale start (232) and end (255).
    assert_eq!(screen.rows[1].cells[6].background, Colour::Palette(0));
    assert_eq!(screen.rows[1].cells[36].background, Colour::Palette(15));
    assert_eq!(screen.rows[2].cells[5].background, Colour::Palette(16));
    assert_eq!(screen.rows[7].cells[75].background, Colour::Palette(231));
    assert_eq!(screen.rows[8].cells[6].background, Colour::Palette(232));
    assert_eq!(screen.rows[8].cells[52].background, Colour::Palette(255));
    assert_eq!(screen.rows[9].cells[6].foreground, Colour::Palette(196));
}

#[test]
fn true_color_rgb_fixture() {
    let bytes = include_bytes!("../../../fixtures/vt/true_color.vt");
    let (mut emulator, _) = assert_snapshot_round_trip(bytes);
    let screen = emulator.read_screen().unwrap();

    let cell = &screen.rows[1].cells[0];
    assert_eq!(
        cell.foreground,
        Colour::Rgb(Rgb {
            r: 255,
            g: 107,
            b: 107
        })
    );
    assert_eq!(
        cell.background,
        Colour::Rgb(Rgb {
            r: 30,
            g: 41,
            b: 59
        })
    );
    // Gradient bar uses distinct RGB values across columns.
    let first = screen.rows[3].cells[3].background;
    let last = screen.rows[3].cells[66].background;
    assert_eq!(first, Colour::Rgb(Rgb { r: 0, g: 32, b: 64 }));
    assert_eq!(
        last,
        Colour::Rgb(Rgb {
            r: 252,
            g: 32,
            b: 64
        })
    );
}

#[test]
fn attributes_fixture() {
    let bytes = include_bytes!("../../../fixtures/vt/attributes.vt");
    let (mut emulator, _) = assert_snapshot_round_trip(bytes);
    let screen = emulator.read_screen().unwrap();

    let row1 = &screen.rows[1].cells;
    assert!(row1[0].attributes.bold);
    assert!(row1[5].attributes.faint);
    assert!(row1[11].attributes.italic);
    assert!(row1[18].attributes.blink);
    assert!(row1[24].attributes.inverse);
    assert!(row1[32].attributes.strikethrough);

    let row2 = &screen.rows[2].cells;
    assert_eq!(row2[0].attributes.underline, Underline::Single);
    assert_eq!(row2[7].attributes.underline, Underline::Double);
    assert_eq!(row2[14].attributes.underline, Underline::Curly);
    assert_eq!(row2[20].attributes.underline, Underline::Dotted);
    assert_eq!(row2[27].attributes.underline, Underline::Dashed);

    let diag = &screen.rows[3].cells[0];
    assert_eq!(diag.attributes.underline, Underline::Curly);
    assert_eq!(
        diag.attributes.underline_colour,
        Colour::Rgb(Rgb {
            r: 255,
            g: 85,
            b: 85
        })
    );
}

#[test]
fn wide_emoji_and_combining_fixture() {
    let bytes = include_bytes!("../../../fixtures/vt/wide_emoji_combining.vt");
    let (mut emulator, _) = assert_snapshot_round_trip(bytes);
    let screen = emulator.read_screen().unwrap();

    // Row 1: "CJK: a漢字b 日本語"
    assert_eq!(screen.rows[1].cells[6].grapheme, "漢");
    assert_eq!(screen.rows[1].cells[6].width, CellWidth::Wide);
    assert_eq!(screen.rows[1].cells[7].width, CellWidth::SpacerTail);

    // Row 2: "Combining: é ñ à̧"
    assert_eq!(screen.rows[2].cells[11].grapheme, "e\u{0301}");
    assert_eq!(screen.rows[2].cells[13].grapheme, "n\u{0303}");
    assert_eq!(screen.rows[2].cells[15].grapheme, "a\u{0300}\u{0327}");

    // Row 3: ZWJ emoji and skin-tone modifier under grapheme clustering (mode 2027).
    assert_eq!(
        screen.rows[3].cells[7].grapheme,
        "\u{1f9d1}\u{200d}\u{1f680}"
    );
    assert_eq!(screen.rows[3].cells[7].width, CellWidth::Wide);
    assert_eq!(
        screen.rows[3].cells[10].grapheme,
        "\u{1f469}\u{200d}\u{1f4bb}"
    );
    assert_eq!(screen.rows[3].cells[13].grapheme, "\u{1f44d}\u{1f3fd}");

    // Row 4 wraps a wide char past column 79, leaving a SpacerHead.
    assert_eq!(screen.rows[4].cells[79].width, CellWidth::SpacerHead);
    assert_eq!(screen.rows[5].cells[0].grapheme, "漢");
}

#[test]
fn alternate_screen_fixture() {
    let bytes = include_bytes!("../../../fixtures/vt/alternate_screen.vt");
    let (mut emulator, _) = assert_snapshot_round_trip(bytes);

    assert!(emulator.modes().unwrap().alternate_screen);
    let screen = emulator.read_screen().unwrap();
    assert_eq!(row_text(&screen.rows[0]), "ALTERNATE SCREEN");
    assert_eq!(screen.cursor.row, 4);
    assert_eq!(screen.cursor.column, 3);

    // Leaving the alternate screen restores the primary buffer on the live emulator.
    emulator.feed(b"\x1b[?1049l");
    assert!(!emulator.modes().unwrap().alternate_screen);
    let primary = emulator.read_screen().unwrap();
    assert_eq!(row_text(&primary.rows[0]), "PRIMARY LINE 1");
    assert_eq!(row_text(&primary.rows[1]), "PRIMARY LINE 2");
}

#[test]
fn osc8_hyperlinks_fixture() {
    let bytes = include_bytes!("../../../fixtures/vt/osc8_hyperlinks.vt");
    let (mut emulator, _) = assert_snapshot_round_trip(bytes);
    let screen = emulator.read_screen().unwrap();

    assert_eq!(
        screen.rows[1].cells[6].hyperlink,
        Some(Arc::from("https://example.com"))
    );
    assert_eq!(screen.rows[1].cells[14].hyperlink, None);
    assert_eq!(
        screen.rows[1].cells[17].hyperlink,
        Some(Arc::from("https://docs.rs/stead-vt"))
    );
    assert_eq!(screen.rows[1].cells[22].hyperlink, None);
    assert_eq!(
        screen.rows[2].cells[0].hyperlink,
        Some(Arc::from("https://a.example"))
    );
    assert_eq!(
        screen.rows[2].cells[5].hyperlink,
        Some(Arc::from("https://b.example"))
    );
}

#[test]
fn osc133_marks_fixture() {
    let bytes = include_bytes!("../../../fixtures/vt/osc133_marks.vt");
    // `Emulator::snapshot` explicitly does not carry OSC 133 marks.
    let (mut emulator, _) = assert_snapshot_round_trip_without_osc133(bytes);
    let screen = emulator.read_screen().unwrap();

    assert_eq!(screen.rows[0].mark, Some(LineMark::Prompt));
    assert_eq!(screen.rows[0].cells[0].content, CellContent::Prompt);
    assert_eq!(screen.rows[0].cells[12].content, CellContent::Input);
    assert_eq!(screen.rows[1].mark, None);
    assert_eq!(screen.rows[1].cells[0].content, CellContent::Output);
    assert_eq!(screen.rows[2].mark, Some(LineMark::Prompt));
    assert_eq!(screen.rows[4].mark, Some(LineMark::Prompt));
    assert_eq!(screen.rows[5].mark, Some(LineMark::PromptContinuation));
}

#[test]
fn osc52_clipboard_fixture() {
    let bytes = include_bytes!("../../../fixtures/vt/osc52_clipboard.vt");
    let (mut emulator, _) = assert_snapshot_round_trip(bytes);

    assert_eq!(
        emulator.take_events(),
        [
            Event::ClipboardWrite {
                target: ClipboardTarget::Standard,
                text: b"hello stead".to_vec(),
            },
            Event::ClipboardWrite {
                target: ClipboardTarget::Primary,
                text: b"primary".to_vec(),
            },
            Event::ClipboardWrite {
                target: ClipboardTarget::Standard,
                text: Vec::new(),
            },
        ]
    );
    // OSC 52 read queries must never be answered.
    assert!(emulator.take_replies().is_empty());
}

#[test]
fn osc_title_and_cwd_fixture() {
    let bytes = include_bytes!("../../../fixtures/vt/osc_title_cwd.vt");
    let (mut original, mut replayed) = assert_snapshot_round_trip(bytes);

    assert_eq!(
        original.take_events(),
        [
            Event::Title("icon-and-title".to_owned()),
            Event::Title("stead-terminal".to_owned()),
            Event::WorkingDirectory("file://localhost/home/dev/my%20project".to_owned()),
        ]
    );
    assert_eq!(
        replayed.take_events(),
        [
            Event::WorkingDirectory("file://localhost/home/dev/my%20project".to_owned()),
            Event::Title("stead-terminal".to_owned()),
        ]
    );
}

#[test]
fn bell_fixture() {
    let bytes = include_bytes!("../../../fixtures/vt/bell.vt");
    let (mut emulator, _) = assert_snapshot_round_trip(bytes);

    assert_eq!(
        emulator.take_events(),
        [Event::Bell, Event::Bell, Event::Bell]
    );
    assert_eq!(
        row_text(&emulator.read_screen().unwrap().rows[1]),
        "three bells rung"
    );
}

#[test]
fn nvim_screen_fixture() {
    let bytes = include_bytes!("../../../fixtures/vt/nvim_screen.vt");
    let (mut emulator, _) = assert_snapshot_round_trip(bytes);

    let modes = emulator.modes().unwrap();
    assert!(modes.alternate_screen);
    assert_eq!(modes.mouse_tracking, MouseTracking::Normal);
    assert_eq!(modes.mouse_format, MouseFormat::Sgr);
    assert_eq!(
        emulator.take_events(),
        [Event::Title("nvim src/main.rs".to_owned())]
    );

    let screen = emulator.read_screen().unwrap();
    assert_eq!(screen.cursor.row, 4);
    assert_eq!(screen.cursor.column, 15);
    assert_eq!(screen.cursor.shape, CursorShape::Block);
    assert!(screen.cursor.visible);
    let lines = screen_text(screen);
    assert!(lines[3].contains("fn main()"));
    assert!(lines[22].contains("NORMAL"));
    assert!(lines[22].contains("src/main.rs"));
    assert!(lines[23].contains("\"src/main.rs\" 8L, 148B"));
}

#[test]
fn lazygit_screen_fixture() {
    let bytes = include_bytes!("../../../fixtures/vt/lazygit_screen.vt");
    let (mut emulator, _) = assert_snapshot_round_trip(bytes);

    let modes = emulator.modes().unwrap();
    assert!(modes.alternate_screen);
    assert_eq!(modes.mouse_tracking, MouseTracking::Normal);
    assert_eq!(modes.mouse_format, MouseFormat::Sgr);
    assert_eq!(emulator.take_events(), [Event::Title("lazygit".to_owned())]);

    let screen = emulator.read_screen().unwrap();
    assert!(!screen.cursor.visible);
    let lines = screen_text(screen);
    assert!(lines[0].contains("[1]-Status"));
    assert!(lines[0].contains("Diff: src/main.rs"));
    assert!(lines[3].contains("[2]-Files"));
    assert!(lines[10].contains("[3]-Branches"));
    assert!(lines[16].contains("[4]-Commits"));
    assert!(lines[23].contains("Keybindings:"));
}
