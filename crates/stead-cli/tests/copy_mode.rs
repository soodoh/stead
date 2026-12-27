//! Seam 3 of copy mode: lines and keys in; the cursor, the selection, the matches and what is copied
//! out.

use std::borrow::Cow;

use ratatui::buffer;
use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::layout::Size;
use stead_cli::copy_mode::{
    Cell, CopyMode, Line, LineSource, Outcome, Position, Start, Unit, Wrap,
};
use stead_cli::render::terminal::{Mirror, TerminalLines};
use stead_protocol::terminal::TerminalSize;
use unicode_width::UnicodeWidthChar;

#[derive(Debug)]
struct Lines(Vec<Line>);

impl LineSource for Lines {
    fn line_count(&self) -> usize {
        self.0.len()
    }

    fn line(&self, index: usize) -> Cow<'_, Line> {
        Cow::Borrowed(&self.0[index])
    }
}

fn line(text: &str) -> Line {
    Line::new(cells(text))
}

fn cells(text: &str) -> Vec<Cell> {
    let cells = text.chars().flat_map(|character| {
        let mut drawn = buffer::Cell::default();
        drawn.set_char(character);
        let tail = Cell::saying(buffer::Cell::default(), "");
        let is_wide = character.width() == Some(2);
        [Cell::new(drawn)]
            .into_iter()
            .chain(is_wide.then_some(tail))
    });
    cells.collect()
}

/// One line for each line of `text`. One that ends in `↩` wraps right there, and one that ends in
/// one or more `␣` at as many spaces.
fn lines(text: &str) -> Lines {
    let lines = text.lines().map(|text| {
        let shown = text.trim_end_matches(['↩', '␣']);
        let wraps = match text[shown.len()..].replace('␣', " ") {
            wrap if wrap.is_empty() => None,
            wrap if wrap == "↩" => Some(Wrap::Direct),
            blanks => Some(Wrap::AtBlanks(blanks.into())),
        };
        Line {
            cells: cells(shown),
            wraps,
            ..Line::default()
        }
    });
    Lines(lines.collect())
}

/// `keys` with spaces between them. What isn't a chord or a named key is typed.
fn events(keys: &str) -> Vec<KeyEvent> {
    let events = keys.split(' ').flat_map(|key| match key {
        "Enter" => vec![KeyCode::Enter.into()],
        "Esc" => vec![KeyCode::Esc.into()],
        "Backspace" => vec![KeyCode::Backspace.into()],
        "Space" => vec![KeyCode::Char(' ').into()],
        "Up" => vec![KeyCode::Up.into()],
        "Down" => vec![KeyCode::Down.into()],
        key => match key.strip_prefix("C-") {
            Some(key) => {
                let key = KeyCode::Char(key.parse().unwrap());
                vec![KeyEvent::new(key, KeyModifiers::CONTROL)]
            }
            None => key.chars().map(|it| KeyCode::Char(it).into()).collect(),
        },
    });
    events.collect()
}

/// Copy mode on some lines.
struct Copying<S> {
    source: S,
    mode: CopyMode,
}

impl<S: LineSource> Copying<S> {
    /// On a screen of 20 by 5 that begins at the first line.
    fn new(source: S) -> Self {
        Self::at(source, Size::new(20, 5), Start::default())
    }

    fn at(source: S, size: Size, start: Start) -> Self {
        let mode = CopyMode::new(&source, size, start);
        Self { source, mode }
    }

    /// Presses the keys, and returns what came out of them.
    fn press(&mut self, keys: &str) -> Vec<Outcome> {
        let events = events(keys).into_iter();
        let outcomes = events.flat_map(|key| self.mode.key(&self.source, key));
        outcomes.collect()
    }

    /// The line and column of the cursor after the keys, which do nothing else.
    fn go(&mut self, keys: &str) -> (usize, usize) {
        assert_eq!(self.press(keys), [], "{keys}");
        self.cursor()
    }

    fn cursor(&self) -> (usize, usize) {
        let Position { line, column } = self.mode.cursor();
        (line, column)
    }

    /// What the keys copy. Copying leaves.
    fn copy(&mut self, keys: &str) -> String {
        let mut outcomes = self.press(keys);
        assert_eq!(outcomes.pop(), Some(Outcome::Leave), "{keys}");
        match &mut outcomes[..] {
            [Outcome::Copy(text)] => std::mem::take(text),
            other => panic!("{keys} came to {other:?}"),
        }
    }

    /// Every line that has a match, with `[…]` around each and `<…>` around the one at the cursor.
    fn matches(&self) -> Vec<String> {
        let marked = (0..self.source.line_count()).filter_map(|index| {
            let mut text = String::new();
            let mut end = 0;
            let line = self.source.line(index);
            let say = |columns: std::ops::Range<usize>| -> String {
                line.cells[columns]
                    .iter()
                    .map(|cell| cell.drawn().symbol())
                    .collect()
            };
            for (columns, is_current) in self.mode.matches_on(index) {
                text += &say(end..columns.start);
                end = columns.end;
                let found = say(columns);
                text += &if is_current {
                    format!("<{found}>")
                } else {
                    format!("[{found}]")
                };
            }
            (end > 0).then(|| text + &say(end..line.cells.len()))
        });
        marked.collect()
    }
}

fn on(text: &str) -> Copying<Lines> {
    Copying::new(lines(text))
}

fn copied(text: &str, keys: &str) -> String {
    on(text).copy(keys)
}

/// `line 0` and on.
fn numbered(count: usize) -> String {
    let lines: Vec<String> = (0..count).map(|at| format!("line {at}")).collect();
    lines.join("\n")
}

#[test]
fn h_j_k_and_l_stay_on_the_text_and_keep_the_column() {
    let mut copying = on("one two\nab\n\nlonger");
    assert_eq!(copying.go("h k"), (0, 0));
    assert_eq!(copying.go("llll"), (0, 4));
    assert_eq!(copying.go("j"), (1, 1), "the line is shorter");
    assert_eq!(copying.go("j"), (2, 0));
    assert_eq!(copying.go("j"), (3, 4), "it goes back to its column");
    assert_eq!(copying.go("j"), (3, 4));
    assert_eq!(copying.go("lll"), (3, 5));
    assert_eq!(copying.go("h Up Up"), (1, 1));
}

#[test]
fn a_wide_character_is_one_step() {
    let mut copying = on("a日本b\n.....");
    assert_eq!(copying.go("l"), (0, 1));
    assert_eq!(copying.go("l"), (0, 3));
    assert_eq!(copying.go("l"), (0, 5));
    assert_eq!(copying.go("h"), (0, 3));
    assert_eq!(copying.go("j l k"), (0, 3), "from its second column");
}

#[test]
fn words_end_at_punctuation_and_big_ones_only_at_blanks() {
    let text = "foo.bar  baz_1\n\n  qux: 日本";
    let mut copying = on(text);
    let mut steps = |key| -> Vec<(usize, usize)> { (0..7).map(|_| copying.go(key)).collect() };
    let words = [(0, 3), (0, 4), (0, 9), (1, 0), (2, 2), (2, 5), (2, 7)];
    assert_eq!(steps("w"), words);
    let back = [(2, 5), (2, 2), (1, 0), (0, 9), (0, 4), (0, 3), (0, 0)];
    assert_eq!(steps("b"), back);
    let ends = [(0, 2), (0, 3), (0, 6), (0, 13), (2, 4), (2, 5), (2, 9)];
    assert_eq!(steps("e"), ends);

    let mut copying = on(text);
    let mut steps = |key| -> Vec<(usize, usize)> { (0..4).map(|_| copying.go(key)).collect() };
    assert_eq!(steps("W"), [(0, 9), (1, 0), (2, 2), (2, 7)]);
    assert_eq!(steps("B"), [(2, 2), (1, 0), (0, 9), (0, 0)]);
    assert_eq!(steps("E"), [(0, 6), (0, 13), (2, 5), (2, 9)]);
}

#[test]
fn a_word_goes_on_where_its_line_wraps() {
    let mut copying = on("see abc↩\ndef ghi␣\njkl");
    assert_eq!(copying.go("w"), (0, 4));
    assert_eq!(copying.go("e"), (1, 2));
    assert_eq!(copying.go("b"), (0, 4));
    assert_eq!(copying.go("w"), (1, 4));
    assert_eq!(copying.go("w"), (2, 0));
}

#[test]
fn a_blank_where_a_line_wraps_is_between_two_words() {
    let text = "hello ↩\nworld\na world";
    let mut copying = on(text);
    assert_eq!(copying.go("w"), (1, 0));
    assert_eq!(copying.go("e b"), (1, 0));
    assert_eq!(copying.go("b"), (0, 0));
    // A match can start in it.
    assert_eq!(copying.go("/ Space world Enter"), (0, 5));
    assert_eq!(copying.mode.match_at_cursor(), Some(0));
    assert_eq!(copying.go("n"), (2, 1));
    assert_eq!(copying.go("n"), (0, 5));
}

#[test]
fn a_line_has_a_start_a_first_character_and_an_end() {
    let mut copying = on("  indented\nx\n    more here");
    assert_eq!(copying.go("$"), (0, 9));
    assert_eq!(copying.go("0"), (0, 0));
    assert_eq!(copying.go("^"), (0, 2));
    // The cursor stays at the end from line to line.
    assert_eq!(copying.go("$ j"), (1, 0));
    assert_eq!(copying.go("j"), (2, 12));
}

#[test]
fn the_ends_of_the_lines_and_of_the_screen_are_a_key_away() {
    let mut copying = on(&numbered(20));
    assert_eq!(copying.go("G"), (19, 0));
    assert_eq!(copying.mode.top(), 15);
    assert_eq!(copying.go("H"), (15, 0));
    assert_eq!(copying.go("L"), (19, 0));
    assert_eq!(copying.go("M"), (17, 0));
    assert_eq!(copying.mode.top(), 15);
    assert_eq!(copying.go("gg"), (0, 0));
    assert_eq!(copying.mode.top(), 0);
    assert_eq!(copying.go("g j"), (1, 0), "only `g g` is a motion");
}

#[test]
fn half_and_whole_pages_scroll_with_the_cursor() {
    let mut copying = Copying::at(lines(&numbered(30)), Size::new(20, 10), Start::default());
    copying.go("jj ll");
    let mut steps = |keys| {
        let at = copying.go(keys);
        (at, copying.mode.top())
    };
    assert_eq!(steps("C-d"), ((7, 2), 5));
    assert_eq!(steps("C-f"), ((15, 2), 13));
    assert_eq!(steps("C-u"), ((10, 2), 8));
    assert_eq!(steps("C-b"), ((2, 2), 0));
    assert_eq!(steps("C-u"), ((0, 2), 0), "the cursor goes on alone");
    assert_eq!(steps("C-f C-f C-f"), ((24, 2), 20));
    assert_eq!(steps("C-d C-d"), ((29, 2), 20));
}

#[test]
fn a_line_wider_than_the_screen_scrolls_sideways_with_the_cursor() {
    let mut copying = on("0123456789012345678901234\nshort");
    assert_eq!(copying.go("$"), (0, 24));
    assert_eq!(copying.mode.left(), 5);
    copying.go("j");
    assert_eq!(copying.mode.left(), 0);

    // All of a wide character is on the screen.
    let mut copying = on("0123456789012345678日本");
    copying.go("$ h");
    assert_eq!((copying.cursor(), copying.mode.left()), ((0, 19), 3));
    copying.go("0 / 日 Enter");
    assert_eq!((copying.cursor(), copying.mode.left()), ((0, 19), 1));
}

#[test]
fn a_new_size_keeps_the_cursor_on_the_screen() {
    let mut copying = on(&numbered(20));
    copying.go("G");
    let Copying { source, mode } = &mut copying;
    mode.resize(source, Size::new(20, 2));
    assert_eq!(mode.top(), 18);
    mode.resize(source, Size::new(20, 8));
    assert_eq!(mode.top(), 12, "nothing is blank that need not be");
    mode.scroll(source, -30);
    assert_eq!((mode.top(), mode.cursor().line), (0, 7));
}

#[test]
fn a_screen_without_rows_or_columns_can_be_scrolled() {
    for size in [Size::new(20, 0), Size::new(0, 5), Size::new(0, 0)] {
        let mut started = Copying::at(lines(&numbered(20)), size, Start::default());
        let mut resized = on(&numbered(20));
        resized.mode.resize(&resized.source, size);
        for copying in [&mut started, &mut resized] {
            copying.go("G");
            let mut scroll = |lines| {
                copying.mode.scroll(&copying.source, lines);
                copying.mode.cursor().line
            };
            assert_eq!(scroll(3), 19, "{size}");
            scroll(-30);
            assert_eq!(scroll(-3), usize::from(size.height.max(1)) - 1, "{size}");
            scroll(30);
            assert_eq!(scroll(3), 20 - usize::from(size.height.max(1)), "{size}");
            copying.go("H M L C-d C-u C-f C-b gg");
        }
    }
}

#[test]
fn v_selects_characters_up_to_the_cursor() {
    let text = "one two\nthree\nfour";
    assert_eq!(copied(text, "v e y"), "one");
    assert_eq!(copied(text, "w v j Enter"), "two\nthree");
    assert_eq!(copied(text, "jj $ v kk 0 y"), "one two\nthree\nfour");
    assert_eq!(copied("a日本b", "l v l y"), "日本");
}

#[test]
fn capital_v_selects_whole_lines() {
    let text = "  one two   \n\nthree\n\n\nfour";
    assert_eq!(copied(text, "ll V y"), "  one two");
    assert_eq!(copied(text, "V jj y"), "  one two\n\nthree");
    assert_eq!(copied(text, "V jjj y"), "  one two\n\nthree");
}

#[test]
fn control_v_selects_a_block() {
    let text = "ab cde\nfg\nhi日jkl";
    assert_eq!(copied(text, "ll C-v jj l y"), " cd\n\n日j");
    assert_eq!(copied(text, "l C-v jj y"), "b\ng\ni");
    // A wide character counts with both of its columns, from either end.
    assert_eq!(copied(text, "jj ll C-v kk y"), " c\n\n日");
    assert_eq!(copied(text, "ll C-v jj y"), " c\n\n日");
    assert_eq!(copied(text, "l C-v jj $ y"), "b cde\ng\ni日jkl");
    // A block is of what is on the screen, so a line that wraps isn't joined.
    assert_eq!(copied("abc↩\ndef", "l C-v j y"), "b\ne");
}

#[test]
fn a_selection_can_change_its_shape_and_its_end() {
    let text = "one two\nthree four";
    let mut copying = on(text);
    copying.go("w v j");
    assert_eq!(copying.cursor(), (1, 4));
    assert_eq!(copying.go("o"), (0, 4));
    assert_eq!(copying.go("b"), (0, 0));
    assert_eq!(copying.copy("y"), "one two\nthree");
    assert_eq!(copied(text, "w v V j y"), text);
    // The same key lets it go.
    assert_eq!(on(text).press("v l v y"), [Outcome::Leave]);
}

#[test]
fn copies_join_lines_that_wrapped_and_trim_blanks() {
    let text = "git log ↩\n--oneline␣\nmain   \n  next";
    let joined = "git log --oneline main";
    assert_eq!(copied(text, "V jj y"), joined);
    assert_eq!(copied(text, "v jjj 0 y"), joined);
    assert_eq!(copied(text, "w v j $ y"), "log --oneline");

    // However many spaces it wrapped at, they are part of the text.
    let mut copying = on("a = 1;␣␣␣\n// one␣\ntwo");
    copying.go("/ ; Space Space Space / / Enter");
    assert_eq!(copying.matches(), ["a = 1<;>", "<//> one"]);
    assert_eq!(copying.copy("gg V G y"), "a = 1;   // one two");
}

#[test]
fn a_row_without_text_is_no_frame_where_a_line_wraps() {
    let row = |text: &str, wraps| Line {
        inside: Some(2..text.chars().count()),
        wraps,
        ..Line::new(cells(text))
    };
    let source = || {
        Lines(vec![
            row("│ a", None),
            row("│ ", Some(Wrap::AtBlanks("    ".into()))),
            row("│ ^ here", Some(Wrap::Direct)),
            row("│ ", None),
            row("│ b", None),
        ])
    };
    let copy = |keys| Copying::new(source()).copy(keys);
    assert_eq!(copy("V G y"), "a\n    ^ here\nb");
    assert_eq!(copy("j V j y"), "    ^ here");
    assert_eq!(copy("v G $ y"), "a\n    ^ here\nb");
}

#[test]
fn copies_leave_out_the_frame_around_a_text() {
    let framed = |text: &str, inside| Line {
        inside: Some(inside),
        ..line(text)
    };
    let source = || {
        let mut lines = vec![
            framed("╭─ Plan ───────╮", 0..0),
            framed("│ - fix the    │", 2..11),
            framed("│   build      │", 4..9),
            framed("│              │", 2..14),
            framed("│ - ship       │", 2..14),
            framed("╰──────────────╯", 0..0),
        ];
        lines[1].wraps = Some(Wrap::AtBlanks(" ".into()));
        Lines(lines)
    };
    let copy = |keys| Copying::new(source()).copy(keys);
    assert_eq!(copy("V G y"), "- fix the build\n\n- ship");
    assert_eq!(copy("j ^ v j $ y"), "- fix the build");
    // It is what the user wants when it is all there is.
    assert_eq!(copy("lll v lll y"), "Plan");
    assert_eq!(copy("j lll C-v jjj 0 y"), "│ -\n│\n│\n│ -");

    let mut copying = Copying::new(source());
    assert_eq!(copying.go("j ^"), (1, 2));
    assert_eq!(copying.go("www"), (2, 4), "past the frame");
    assert_eq!(copying.go("/the Space build Enter"), (1, 8));
    assert_eq!(
        copying.matches(),
        ["│ - fix <the>    │", "│   <build>      │"]
    );
}

#[test]
fn there_may_be_nothing_to_copy_or_no_lines() {
    let nothing = [Outcome::Tell("There is nothing to copy there")];
    assert_eq!(on("\n\n").press("V j y"), nothing);
    assert_eq!(on("one").press("y"), [Outcome::Leave]);
    let mut copying = on("");
    copying.go("j k l h w b e 0 ^ $ gg G H M L C-d C-u v o /x Enter n");
    assert_eq!(copying.press("q"), [Outcome::Leave]);
}

#[test]
fn q_and_escape_leave() {
    for key in ["q", "Esc"] {
        assert_eq!(on("one").press(&format!("v {key}")), [Outcome::Leave]);
    }
}

const LOG: &str = "Error: one\nall fine\nan error and an ERROR\nerr↩\nor at the end";

#[test]
fn a_search_ignores_case_unless_it_has_a_capital() {
    let mut copying = on(LOG);
    copying.go("/error");
    let everything = [
        "<Error>: one",
        "an [error] and an [ERROR]",
        "[err]",
        "[or] at the end",
    ];
    assert_eq!(copying.matches(), everything, "as it is typed");
    assert_eq!(copying.mode.search().unwrap().count(), 4);
    copying.go("C-u Error");
    assert_eq!(copying.matches(), ["<Error>: one"]);
    copying.go("C-u nowhere Enter");
    assert_eq!(copying.mode.search().unwrap().count(), 0);
    assert_eq!(copying.go("n"), (0, 0));
}

#[test]
fn n_goes_on_and_capital_n_back_around_the_ends() {
    let mut copying = on(LOG);
    assert_eq!(copying.go("/error Enter"), (2, 3), "after the cursor");
    assert_eq!(copying.mode.match_at_cursor(), Some(1));
    assert_eq!(
        copying.matches()[1],
        "an <error> and an [ERROR]",
        "it stands out"
    );
    assert_eq!(copying.go("n"), (2, 16));
    assert_eq!(copying.go("n"), (3, 0));
    assert_eq!(copying.matches()[2..], ["<err>", "<or> at the end"]);
    assert_eq!(copying.go("n"), (0, 0));
    assert_eq!(copying.go("N"), (3, 0));

    // Backwards, `n` goes up.
    assert_eq!(copying.go("?error Enter"), (2, 16));
    assert_eq!(copying.go("n"), (2, 3));
    assert_eq!(copying.go("N"), (2, 16));
    copying.go("l");
    assert_eq!(copying.mode.match_at_cursor(), None);
}

#[test]
fn a_search_that_is_being_typed_can_be_corrected_or_given_up() {
    let mut copying = on(LOG);
    copying.go("/finx Backspace e");
    let search = copying.mode.search().unwrap();
    assert_eq!(
        (search.text().as_str(), search.is_typing()),
        ("/fine", true)
    );
    copying.go("Esc");
    assert!(copying.mode.search().is_none());
    copying.go("? Backspace");
    assert!(copying.mode.search().is_none());
    // Its keys are text, and those of the motions come back after it.
    assert_eq!(copying.go("/ Space at Enter"), (4, 2));
    assert_eq!(copying.go("0"), (4, 0));
    let Copying { source, mode } = &mut copying;
    mode.paste(source, "ignored");
    mode.key(source, KeyCode::Char('?').into());
    mode.paste(source, " fi\x1b[1mne\n");
    assert_eq!(mode.search().unwrap().text(), "?fine");
}

#[test]
fn a_match_off_the_screen_comes_to_its_middle() {
    let mut copying = on(&numbered(40));
    assert_eq!(copying.go("/27 Enter"), (27, 5));
    assert_eq!(copying.mode.top(), 25);
    // A selection goes along.
    assert_eq!(copying.go("0 v /29 Enter"), (29, 5));
    assert_eq!(copying.copy("y"), "line 27\nline 28\nline 2");
}

/// Copy mode on what a program has sent to a Terminal of 20 by 6.
fn in_terminal(output: &str) -> Copying<TerminalLines> {
    let size = TerminalSize::new(20, 6).unwrap();
    let mirror = Mirror::new(size, output.as_bytes()).unwrap();
    let (lines, start) = mirror.lines(6).unwrap();
    Copying::at(lines, Size::new(20, 6), start)
}

/// A prompt, the command typed at it, and its output, as fish 4 marks them.
fn command(typed: &str, output: &str) -> String {
    format!("\x1b]133;A\x07$ \x1b]133;B\x07{typed}\r\n\x1b]133;C\x07{output}\x1b]133;D;0\x07")
}

/// A prompt without a command.
const PROMPT: &str = "\x1b]133;A\x07$ \x1b]133;B\x07";

/// Three commands, the second of which prints nothing and the third a line that wraps.
fn session() -> String {
    [
        "Welcome\r\n",
        &command("echo \\\r\n  hi", "hi\r\nthere\r\n\r\n"),
        &command("cd src", ""),
        &command("ls", "a_file_name_that_is_long.rs b.rs  \r\n"),
        PROMPT,
    ]
    .concat()
}

#[test]
fn a_terminals_lines_are_its_scrollback_and_screen() {
    let mut copying = in_terminal(&session());
    // It starts where the program's cursor is, on the last screen.
    assert_eq!(copying.cursor(), (10, 0));
    assert_eq!(copying.mode.top(), 5);
    assert_eq!(copying.go("gg"), (0, 0));
    assert_eq!(copying.copy("V G y").lines().count(), 10);

    let mut copying = in_terminal("\x1b[31mred\x1b[0m \x1b[4:3mcurly\x1b[0m\r\n日本");
    assert_eq!(copying.cursor(), (1, 2));
    assert_eq!(copying.copy("V gg y"), "red curly\n日本");
}

#[test]
fn brackets_go_from_prompt_to_prompt() {
    let mut copying = in_terminal(&session());
    assert_eq!(copying.go("["), (7, 0));
    assert_eq!(copying.go("["), (6, 0));
    assert_eq!(copying.go("["), (1, 0));
    assert_eq!(
        copying.press("["),
        [Outcome::Tell("No marked prompt further up")]
    );
    assert_eq!(copying.go("jj ]"), (6, 0));
    assert_eq!(copying.go("] ]"), (10, 0));
    assert_eq!(
        copying.press("]"),
        [Outcome::Tell("No marked prompt further down")]
    );
}

#[test]
fn capital_y_copies_the_output_of_the_last_command_at_or_above_the_cursor() {
    let last = "a_file_name_that_is_long.rs b.rs";
    // The last prompt has no command yet.
    assert_eq!(in_terminal(&session()).copy("Y"), last);
    assert_eq!(
        in_terminal(&session()).copy("[ j Y"),
        last,
        "from its output"
    );
    assert_eq!(in_terminal(&session()).copy("[ [ [ Y"), "hi\nthere");
    assert_eq!(in_terminal(&session()).copy("[ [ [ j Y"), "hi\nthere");
    let nothing = in_terminal(&session()).press("[ [ Y");
    assert_eq!(nothing, [Outcome::Tell("That command printed nothing")]);
    let none = [Outcome::Tell("No marked command here or further up")];
    assert_eq!(in_terminal(&session()).press("gg Y"), none);
    assert_eq!(in_terminal("$ ls\r\na\r\n$ ").press("Y"), none);
    // One that still runs counts too, whether it has printed something or not.
    let silent = format!(
        "{}{PROMPT}sleep 9\r\n\x1b]133;C\x07",
        command("ls", "a\r\n")
    );
    assert_eq!(in_terminal(&silent).press("Y"), nothing);
    let running = format!(
        "{}{}",
        command("ls", "a\r\n"),
        "\x1b]133;A\x07$ \x1b]133;B\x07make\r\n\x1b]133;C\x07cc a.c\r\n"
    );
    assert_eq!(in_terminal(&running).copy("Y"), "cc a.c");
}

#[test]
fn a_press_selects_a_character_a_word_or_a_line_at_its_place_on_the_screen() {
    let mut copying = Copying::new(lines("one two_three.four\nfive sev↩\nen eight"));
    let mut selected = |row, column, unit| {
        let at = copying.mode.place(row, column);
        copying.mode.select_at(&copying.source, at, unit);
        match copying.mode.copy_selection(&copying.source).first() {
            Some(Outcome::Copy(text)) => text.clone(),
            _ => String::new(),
        }
    };

    assert_eq!(selected(0, 4, Unit::Character), "t");
    assert_eq!(selected(0, 6, Unit::Word), "two_three");
    assert_eq!(selected(0, 13, Unit::Word), ".");
    // A wrapped word and line are taken whole, from either of their rows.
    assert_eq!(selected(1, 5, Unit::Word), "seven");
    assert_eq!(selected(2, 0, Unit::Word), "seven");
    assert_eq!(selected(1, 0, Unit::Line), "five seven eight");
    assert_eq!(selected(2, 5, Unit::Line), "five seven eight");
}
