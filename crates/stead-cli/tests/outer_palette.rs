//! The outer terminal's colours: its answers among the user's keys, and the real `stead` in a
//! pseudo-terminal, which hands them to a fake Steady.

mod common;

use std::process::Command;
use std::time::{Duration, Instant};

use common::fake_steady::FakeSteady;
use common::pty::Pty;
use common::{Scratch, wait_for};
use serde_json::json;
use stead_cli::build;
use stead_cli::outer_palette::{Filter, OuterPalette, Report};
use stead_protocol::request::RequestBody;
use stead_protocol::terminal::{TerminalColourScheme, TerminalPalette, TerminalRgb};

const fn rgb(r: u8, g: u8, b: u8) -> TerminalRgb {
    TerminalRgb { r, g, b }
}

/// What `chunks` of input come to: the keys, and the reports.
fn split(chunks: &[&str]) -> (String, Vec<Report>) {
    let mut filter = Filter::default();
    let mut reports = Vec::new();
    let mut keys = Vec::new();
    for chunk in chunks {
        keys.extend(filter.split(chunk.as_bytes(), &mut reports));
    }
    assert_eq!(filter.patience(), None, "nothing is left over");
    (String::from_utf8(keys).unwrap(), reports)
}

#[test]
fn reports_are_taken_out_from_between_keys() {
    let (keys, reports) = split(&[
        "a\x1b]10;rgb:ffff/8080/0000\x1b\\b\x1b]11;rgb:1e/1e/2e\x07c\x1b]4;12;rgb:f/0/8\x1b\\",
        "\x1b[A\x1b[?997;2n\x1b[?997;1nd\x1b",
    ]);
    assert_eq!(keys, "abc\x1b[Ad\x1b");
    assert_eq!(
        reports,
        [
            Report::Foreground(rgb(255, 128, 0)),
            Report::Background(rgb(0x1e, 0x1e, 0x2e)),
            Report::Colour(12, rgb(255, 0, 136)),
            Report::Scheme(TerminalColourScheme::Light),
            Report::Scheme(TerminalColourScheme::Dark),
        ]
    );
}

#[test]
fn a_report_may_arrive_in_pieces() {
    let whole = "x\x1b]4;1;rgb:ffff/0000/0000\x1b\\\x1b]10;rgb:0/0/0\x07\x1b[?997;1nz";
    let expected = split(&[whole]);
    assert_eq!((expected.0.as_str(), expected.1.len()), ("xz", 3));
    for at in 1..whole.len() {
        let (first, second) = whole.split_at(at);
        // An Escape after a key is one too, as it is to crossterm.
        if first != "x\x1b" {
            assert_eq!(split(&[first, second]), expected, "cut at {at}");
        }
    }
}

#[test]
fn an_escape_read_on_its_own_after_a_report_starts_the_next_one() {
    let whole = "\x1b]4;1;rgb:0/0/0\x1b\\\x1b]4;2;rgb:0/0/0\x07\x1b[?997;1nx";
    let (first, rest) = whole.split_at(2);
    let mut chunks = vec![first.to_owned()];
    chunks.extend(rest.chars().map(String::from));
    let chunks: Vec<&str> = chunks.iter().map(String::as_str).collect();
    let (keys, reports) = split(&chunks);
    assert_eq!((keys.as_str(), reports.len()), ("x", 3));

    // Once there was a key or a pause, it is the Escape key again.
    let mut filter = Filter::default();
    let mut feed = |chunk: &[u8]| filter.split(chunk, &mut Vec::new());
    assert_eq!(feed(b"\x1b[?997;1n"), b"");
    assert_eq!(feed(b"x"), b"x");
    assert_eq!(feed(b"\x1b"), b"\x1b");
    assert_eq!(feed(b"\x1b[?997;1n"), b"");
    assert_eq!(feed(b"\x1b"), b"");
    assert_eq!(filter.give_up(false), b"\x1b");
    assert_eq!(filter.split(b"\x1b", &mut Vec::new()), b"\x1b");
}

#[test]
fn what_crossterm_would_choke_on_is_dropped_and_its_own_answers_are_not() {
    let own = "\x1b[?0u\x1b[?62;22c";
    assert_eq!(split(&[own]), (own.to_owned(), vec![]));
    // An answer to nothing that was asked, and a colour that isn't one.
    let unknown = "\x1b[?2026;2$y\x1b]52;c;aGk=\x07\x1b]11;red\x07\x1b[?997;3n";
    assert_eq!(split(&[unknown]), (String::new(), vec![]));
}

#[test]
fn alt_with_what_starts_a_sequence_is_still_a_key() {
    // crossterm would wait for the rest of the last two, and take the next key for that.
    for (key, given) in [
        ("\x1b]", "\x1b]"),
        ("\x1b[", "\x1b[91;3u"),
        ("\x1bO", "\x1b[79;4u"),
    ] {
        let mut filter = Filter::default();
        assert_eq!(filter.split(key.as_bytes(), &mut Vec::new()), b"");
        assert!(filter.patience().unwrap() < Duration::from_millis(100));
        assert_eq!(filter.give_up(false), given.as_bytes());
        assert_eq!(filter.patience(), None);
        // With enhanced keys, the rest of a sequence is late.
        filter.split(key.as_bytes(), &mut Vec::new());
        assert_eq!(filter.give_up(true), key.as_bytes());
    }
    assert_eq!(split(&["\x1b]x"]).0, "\x1b]x");
    assert_eq!(split(&["\x1bO", "A\x1bOB"]).0, "\x1bOA\x1bOB");
    // After a report it may start another, but not for long.
    let mut filter = Filter::default();
    assert_eq!(filter.split(b"\x1b[?997;1n\x1b", &mut Vec::new()), b"");
    assert_eq!(filter.give_up(false), b"\x1b");

    // The start of a report never reaches the composer.
    let mut filter = Filter::default();
    filter.split(b"\x1b]11;rgb:", &mut Vec::new());
    assert_eq!(filter.give_up(false), b"");
}

/// The grey for this entry of the palette.
fn grey(index: u8) -> TerminalRgb {
    rgb(index * 10, index * 10, index * 10)
}

/// Every answer about colours there is.
fn answers() -> impl Iterator<Item = Report> {
    let defaults = [
        Report::Foreground(rgb(1, 2, 3)),
        Report::Background(rgb(250, 251, 252)),
    ];
    let ansi = (0..16).map(|index| Report::Colour(index, grey(index)));
    defaults.into_iter().chain(ansi)
}

#[test]
fn the_palette_is_there_with_the_last_answer() {
    let now = Instant::now();
    let mut outer = OuterPalette::default();
    outer.ask(now);
    assert!(!outer.report(Report::Scheme(TerminalColourScheme::Dark), now));
    for answer in answers() {
        assert_eq!(outer.poll(now), None);
        assert!(!outer.report(answer, now));
    }
    let palette = TerminalPalette {
        foreground: rgb(1, 2, 3),
        background: rgb(250, 251, 252),
        cursor: None,
        ansi: (0..16).map(grey).collect(),
        // What the terminal says counts, however light its background is.
        scheme: TerminalColourScheme::Dark,
    };
    assert_eq!(outer.poll(now), Some(palette));
    assert_eq!(outer.poll(now), None, "it is told once");
}

#[test]
fn a_terminal_that_answers_some_of_it_is_not_waited_for_long() {
    let now = Instant::now();
    let later = now + Duration::from_secs(1);
    let mut outer = OuterPalette::default();
    outer.ask(now);
    for answer in answers().take(3) {
        assert!(!outer.report(answer, now));
    }
    assert_eq!(outer.poll(now), None);
    let palette = outer.poll(later).unwrap();
    // It doesn't tell its scheme, but it has dark text on a light background.
    assert_eq!(palette.scheme, TerminalColourScheme::Light);
    assert_eq!(palette.ansi[0], grey(0));
    // Ghostty's red, which is what holders have without a palette.
    assert_eq!(palette.ansi[1], rgb(0xcc, 0x66, 0x66));
    assert_eq!(palette.ansi.len(), 16);

    outer.ask(now);
    assert_eq!(outer.poll(later), None, "one that tells nothing");
}

#[test]
fn a_change_of_scheme_asks_anew_and_the_newest_answers_count() {
    let now = Instant::now();
    let dark = Report::Scheme(TerminalColourScheme::Dark);
    let light = Report::Scheme(TerminalColourScheme::Light);
    let mut outer = OuterPalette::default();
    assert!(outer.report(dark, now), "it changed on its own");
    outer.ask(now);
    assert!(!outer.report(dark, now));
    // It changes again before it has answered.
    assert!(outer.report(light, now));
    outer.ask(now);
    for answer in answers() {
        assert!(!outer.report(answer, now));
    }
    assert_eq!(outer.poll(now), None, "those were the first answers");
    assert!(!outer.report(light, now));
    assert!(!outer.report(Report::Background(rgb(9, 9, 9)), now));
    assert!(!outer.report(Report::Colour(15, rgb(8, 8, 8)), now));
    let palette = outer.poll(now).unwrap();
    assert_eq!(palette.background, rgb(9, 9, 9));
    assert_eq!(palette.scheme, TerminalColourScheme::Light);
}

#[test]
fn answers_that_come_too_late_are_not_taken_for_a_change() {
    let now = Instant::now();
    let after = |seconds| now + Duration::from_secs(seconds);
    let dark = Report::Scheme(TerminalColourScheme::Dark);
    let mut outer = OuterPalette::default();
    outer.ask(now);
    assert_eq!(outer.poll(after(1)), None);
    assert!(!outer.report(dark, after(2)));
    for answer in answers() {
        assert!(!outer.report(answer, after(2)));
    }
    // The next one is, and so is one from a terminal that never answers.
    assert!(outer.report(dark, after(3)));
    outer.ask(after(3));
    assert_eq!(outer.poll(after(4)), None);
    assert!(outer.report(dark, after(60)));
}

/// What a terminal with this background says about its colours.
fn told(background: &str, scheme: u8) -> String {
    let mut told = format!(
        "\x1b[?997;{scheme}n\x1b]10;rgb:cccc/cccc/cccc\x1b\\\x1b]11;rgb:{background}\x1b\\"
    );
    for index in 0..16 {
        told += &format!("\x1b]4;{index};rgb:{index:02x}/00/00\x1b\\");
    }
    told
}

#[test]
fn stead_tells_steady_its_terminals_colours_and_loses_no_key() {
    let scratch = Scratch::new("palette");
    let state_dir = scratch.home().join("state");
    std::fs::create_dir_all(&state_dir).unwrap();
    std::fs::write(
        state_dir.join("client-state.json"),
        r#"{"welcome_done":true}"#,
    )
    .unwrap();
    let steady = FakeSteady::listen(scratch.socket(), build::current());
    steady.upsert_index_record("project", "p", json!({ "path": "/work/p", "title": "p" }));
    let mut command = Command::new(env!("CARGO_BIN_EXE_stead"));
    command
        .env("STEAD_HOME", scratch.home())
        .current_dir(&scratch.root);
    let mut pty = Pty::spawn(command, true);
    let palette_with = |background: TerminalRgb| {
        let request = steady.wait_for_request(|body| {
            matches!(body, RequestBody::TerminalPalette { palette } if palette.background == background)
        });
        match request.body {
            RequestBody::TerminalPalette { palette } => palette,
            other => unreachable!("{other:?}"),
        }
    };

    let asks = wait_for(|| pty.has_written("\x1b]4;15;?").then_some(()));
    assert!(asks.is_some(), "{}", pty.screen().contents());
    assert!(pty.has_written("\x1b[?2031h"));
    pty.send(&told("1e1e/1e1e/2e2e", 1));
    let dark = palette_with(rgb(0x1e, 0x1e, 0x2e));
    assert_eq!(dark.scheme, TerminalColourScheme::Dark);
    assert_eq!(dark.foreground, rgb(0xcc, 0xcc, 0xcc));
    assert_eq!(dark.ansi[15], rgb(15, 0, 0));

    // The user turns the lights on, and presses keys meanwhile.
    pty.wait_until_shown("Command Palette");
    pty.send("\x1b[?997;2n");
    pty.send("\x1bOP");
    pty.wait_until_shown("Esc closes");
    let twice = wait_for(|| (pty.times_written("\x1b]4;15;?") == 2).then_some(()));
    assert!(twice.is_some());
    pty.send(&told("ffff/ffff/ffff", 2));
    let light = palette_with(rgb(255, 255, 255));
    assert_eq!(light.scheme, TerminalColourScheme::Light);

    pty.send("\x1b");
    pty.wait_until_hidden("Esc closes");
    pty.send("\0d");
    assert_eq!(pty.wait().code(), Some(0));
    assert!(pty.is_cooked());
    assert!(pty.has_written("\x1b[?2031l"));
}
