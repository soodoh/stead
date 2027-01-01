//! The composer by itself, as a page has it: keys and text in; text, cursor, mode and actions out,
//! and what it draws.

use std::collections::BTreeSet;

use ratatui::Terminal;
use ratatui::backend::TestBackend;
use ratatui::buffer::Buffer;
use ratatui::crossterm::cursor::SetCursorStyle;
use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use ratatui::style::{Color, Modifier};
use stead_cli::composer::{
    Chip, ChipKind, Composer, ComposerAction, KeyContext, KnownChips, rewrite_skills,
};
use stead_cli::config::{Chips, Color as ConfigColor};
use stead_cli::keymap::ComposerMode::{self, Emacs, Insert, Normal};
use stead_cli::keymap::Preset;
use stead_cli::render::composer::{ComposerWidget, cursor_style, draw, height, text_width};
use unicode_width::UnicodeWidthStr;

/// The keys of `spec`: characters, and in `<…>` keys with a name or with Ctrl, Alt or Shift.
fn keys(spec: &str) -> Vec<KeyEvent> {
    let mut keys = Vec::new();
    let mut rest = spec;
    while let Some(first) = rest.chars().next() {
        let (mut name, after) = match rest.strip_prefix('<').and_then(|it| it.split_once('>')) {
            Some(it) => it,
            None => rest.split_at(first.len_utf8()),
        };
        rest = after;
        let mut modifiers = KeyModifiers::NONE;
        for (prefix, modifier) in [
            ("C-", KeyModifiers::CONTROL),
            ("A-", KeyModifiers::ALT),
            ("S-", KeyModifiers::SHIFT),
        ] {
            if let Some(it) = name.strip_prefix(prefix) {
                (name, modifiers) = (it, modifiers | modifier);
            }
        }
        let code = match name {
            "Esc" => KeyCode::Esc,
            "Enter" => KeyCode::Enter,
            "Tab" => KeyCode::Tab,
            "BS" => KeyCode::Backspace,
            "Del" => KeyCode::Delete,
            "Left" => KeyCode::Left,
            "Right" => KeyCode::Right,
            "Up" => KeyCode::Up,
            "Down" => KeyCode::Down,
            "Home" => KeyCode::Home,
            "End" => KeyCode::End,
            character => KeyCode::Char(character.parse().expect("a key")),
        };
        keys.push(KeyEvent::new(code, modifiers));
    }
    keys
}

/// Types the keys of `spec` at 40 columns, after `history`. Returns what the last one asked for.
fn recalling(composer: &mut Composer, history: &[&str], spec: &str) -> Option<ComposerAction> {
    let context = KeyContext {
        width: 40,
        chips: &Chips::default(),
        history,
    };
    let keys = keys(spec).into_iter();
    let asked = keys.map(|key| composer.handle_key(key, &context));
    asked.last().flatten()
}

fn press(composer: &mut Composer, spec: &str) -> Option<ComposerAction> {
    recalling(composer, &[], spec)
}

/// The text with the cursor as `|`.
fn shown(composer: &Composer) -> String {
    let (before, after) = composer.text().split_at(composer.cursor());
    format!("{before}|{after}")
}

/// What the keys of `spec` make of `text`, and the mode after them.
fn edited(preset: Preset, text: &str, spec: &str) -> (String, ComposerMode) {
    let mut composer = Composer::with_text(preset, text);
    press(&mut composer, spec);
    (shown(&composer), composer.mode())
}

#[track_caller]
fn assert_edits(preset: Preset, mode: ComposerMode, cases: &[(&str, &str, &str)]) {
    for (text, spec, expected) in cases {
        let edited = edited(preset, text, spec);
        assert_eq!(edited, ((*expected).to_owned(), mode), "{text:?} {spec}");
    }
}

fn see(composer: &Composer, chips: &Chips, width: u16, height: u16) -> Buffer {
    let widget = ComposerWidget {
        composer,
        chips,
        has_focus: true,
        has_cursor: true,
        label: Some(" comment "),
        border_mode: None,
        prefix_mode: None,
        suggestion: None,
    };
    let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
    terminal
        .draw(|frame| draw(frame, frame.area(), &widget))
        .unwrap();
    terminal.backend().buffer().clone()
}

fn row(buffer: &Buffer, y: u16) -> String {
    let cells = (0..buffer.area.width).map(|x| buffer[(x, y)].symbol());
    cells.collect::<String>().trim_end().to_owned()
}

#[test]
fn vim_starts_in_insert_and_leaves_with_a_second_esc() {
    let mut composer = Composer::new(Preset::Vim);
    assert_eq!(composer.mode(), Insert);
    assert_eq!(press(&mut composer, "hello<Esc>"), None);
    assert_eq!(composer.mode(), Normal);
    assert_eq!(shown(&composer), "hell|o");
    // Esc cancels an operator first.
    assert_eq!(press(&mut composer, "d<Esc>"), None);
    assert_eq!(press(&mut composer, "<Esc>"), Some(ComposerAction::Cancel));
    assert_eq!(composer.text(), "hello");
    // It starts in INSERT again.
    composer.start(Preset::Vim);
    assert_eq!(composer.mode(), Insert);
}

#[test]
fn enter_sends_in_every_mode_and_keeps_the_text() {
    for (preset, spec) in [
        (Preset::Vim, "hi<Enter>"),
        (Preset::Vim, "hi<Esc><Enter>"),
        (Preset::Emacs, "hi<Enter>"),
    ] {
        let mut composer = Composer::new(preset);
        assert_eq!(press(&mut composer, spec), Some(ComposerAction::Submit));
        assert_eq!(composer.take(), "hi");
        assert_eq!(composer.text(), "");
    }
}

#[test]
fn vims_motions() {
    assert_edits(
        Preset::Vim,
        Normal,
        &[
            ("abcdef", "<Esc>hh", "abc|def"),
            ("abcdef", "<Esc>0ll", "ab|cdef"),
            ("abcdef", "<Esc>0$", "abcde|f"),
            // `h` and `l` stay in the line.
            ("ab\ncd", "<Esc>0h", "ab\n|cd"),
            ("ab\ncd", "<Esc>k$l", "a|b\ncd"),
            ("one two.three", "<Esc>0w", "one |two.three"),
            ("one two.three", "<Esc>0ww", "one two|.three"),
            ("one two.three", "<Esc>0www", "one two.|three"),
            ("one two.three", "<Esc>0wwww", "one two.thre|e"),
            ("one two.three", "<Esc>bbb", "one |two.three"),
            ("one two", "<Esc>0e", "on|e two"),
            ("one two", "<Esc>0ee", "one tw|o"),
            ("one two", "<Esc>0eee", "one tw|o"),
            // An empty line is a word to `w` and `b`, and a blank one isn't.
            ("one\n\ntwo", "<Esc>kkw", "one\n|\ntwo"),
            ("one\n\ntwo", "<Esc>kkww", "one\n\n|two"),
            ("one\n\ntwo", "<Esc>0b", "one\n|\ntwo"),
            ("one\n\ntwo", "<Esc>0bb", "|one\n\ntwo"),
            ("one\n  \ntwo", "<Esc>kkw", "one\n  \n|two"),
            ("one\n  \ntwo", "<Esc>0b", "|one\n  \ntwo"),
            ("one\n\ntwo", "<Esc>kke", "one\n\ntw|o"),
            ("one\n", "<Esc>e", "one\n|"),
        ],
    );
}

#[test]
fn vims_edits() {
    assert_edits(
        Preset::Vim,
        Normal,
        &[
            ("hello", "<Esc>0lx", "h|llo"),
            ("hello", "<Esc>x", "hel|l"),
            ("a\n\nb", "<Esc>kx", "a\n|\nb"),
            ("one two three", "<Esc>0dw", "|two three"),
            ("one two", "<Esc>0wdw", "one| "),
            // It stays in the line.
            ("one\ntwo", "<Esc>k0dw", "|\ntwo"),
            ("one\n\ntwo", "<Esc>kdw", "one\n|\ntwo"),
            ("one two", "<Esc>0cwONE<Esc>", "ON|E two"),
            ("one  two", "<Esc>0elcw-<Esc>", "one|-two"),
            ("one\ntwo\nthree", "<Esc>kdd", "one\n|three"),
            ("one\ntwo", "<Esc>dd", "|one"),
            ("only", "<Esc>dd", "|"),
            ("one\ntwo\nthree", "<Esc>kccTWO<Esc>", "one\nTW|O\nthree"),
            ("hello world", "<Esc>0wD", "hello| "),
            ("hello world", "<Esc>0wCrust<Esc>", "hello rus|t"),
            ("hello", "<Esc>0i!<Esc>", "|!hello"),
            ("hello", "<Esc>0a!<Esc>", "h|!ello"),
            ("  hello", "<Esc>I!<Esc>", "  |!hello"),
            ("one\ntwo", "<Esc>k0A!<Esc>", "one|!\ntwo"),
            // Another key cancels an operator, and does nothing else.
            ("one two", "<Esc>0dxl", "o|ne two"),
        ],
    );
    assert_edits(
        Preset::Vim,
        Insert,
        &[
            ("one two", "<C-w>", "one |"),
            ("one\ntwo ", "<C-w>", "one\n|"),
            ("one\n", "<C-w>", "one|"),
            ("one\ntwo", "<C-u>", "one\n|"),
            ("one", "<Left><Del><BS>", "o|"),
            ("one\n\ntwo", "<Esc>kcw", "one\n|\ntwo"),
        ],
    );
}

#[test]
fn vim_undoes_what_was_done_in_insert_at_once() {
    let mut composer = Composer::new(Preset::Vim);
    let mut steps = |spec: &str| {
        press(&mut composer, spec);
        shown(&composer)
    };
    assert_eq!(steps("one two<Esc>0cwONE<Esc>"), "ON|E two");
    assert_eq!(steps("u"), "|one two");
    assert_eq!(steps("u"), "|");
    assert_eq!(steps("u"), "|");
    assert_eq!(steps("<C-r><C-r>"), "ON|E two");
    assert_eq!(steps("<C-r>"), "ON|E two");
    // After another change there is nothing to redo.
    assert_eq!(steps("ux<C-r>"), "|ne two");
    // Each change in NORMAL is undone by itself, and so is what was typed after a move.
    assert_eq!(steps("xxu"), "|e two");
    assert_eq!(steps("Aa<Left>b<Esc>u"), "e two|a");
}

#[test]
fn emacss_chords() {
    assert_edits(
        Preset::Emacs,
        Emacs,
        &[
            ("one two", "<C-a><C-f>", "o|ne two"),
            ("one two", "<C-a><C-e><C-b>", "one tw|o"),
            ("one two three", "<C-a><A-f><A-f>", "one two| three"),
            ("one two", "<A-b>", "one |two"),
            ("one two", "<C-Left><C-Left><C-Right>", "one| two"),
            ("one two", "<C-a><A-d>", "| two"),
            ("one two", "<C-w>", "one |"),
            ("one two", "<A-BS>", "one |"),
            ("one two", "<C-a><C-d><Del>", "|e two"),
            ("one two", "<C-h><BS>", "one t|"),
            ("one\ntwo", "<C-u>", "one\n|"),
            ("one\ntwo", "<C-p><C-a><C-k>", "|\ntwo"),
            // At its end, `C-k` joins the line with the next one.
            ("one\ntwo", "<C-p><C-k>", "one|two"),
            ("one two", "<A-b><C-k><C-a><C-y> ", "two |one "),
            // What is killed in a row comes back at once.
            ("one two three", "<C-w><C-w><C-y>", "one two three|"),
            (
                "one two three",
                "<C-a><A-d><A-d><C-e><C-y>",
                " threeone two|",
            ),
            ("one two three", "<C-w><C-a><C-k><C-y>", "one two |"),
            ("one", "<C-j><Tab><C-v>", "one\n|"),
            // Each word is undone by itself.
            ("", "one two three<C-_>", "one two |"),
            ("", "one two three<C-/><C-/>", "one |"),
        ],
    );
    let mut composer = Composer::new(Preset::Emacs);
    assert_eq!(press(&mut composer, "<Esc>"), Some(ComposerAction::Cancel));
}

#[test]
fn another_preset_takes_over_and_the_same_one_keeps_the_mode() {
    let mut composer = Composer::with_text(Preset::Vim, "one");
    press(&mut composer, "<Esc>");
    composer.set_preset(Preset::Vim);
    assert_eq!(composer.mode(), Normal);
    composer.set_preset(Preset::Emacs);
    assert_eq!(composer.mode(), Emacs);
    composer.set_preset(Preset::Vim);
    assert_eq!(composer.mode(), Insert);
    assert_eq!(composer.text(), "one");
}

#[test]
fn a_new_line_goes_on_with_a_list_and_ends_it_after_an_empty_item() {
    assert_edits(
        Preset::Vim,
        Insert,
        &[
            ("one", "<C-j>two", "one\ntwo|"),
            ("one", "<S-Enter>two", "one\ntwo|"),
            ("- one", "<C-j>two", "- one\n- two|"),
            ("- one", "<S-Enter><C-j>", "- one\n|"),
            ("  * one", "<C-j>two", "  * one\n  * two|"),
            ("+ one", "<C-j>", "+ one\n+ |"),
            ("1. one", "<C-j>two", "1. one\n2. two|"),
            ("9) one", "<C-j><C-j>", "9) one\n|"),
            ("- [x] one", "<C-j>two", "- [x] one\n- [ ] two|"),
            ("- [ ] one", "<C-j><C-j>", "- [ ] one\n|"),
            // The space after the box may be missing.
            ("- one\n- [ ]", "<C-j>", "- one\n|"),
            ("3. [X] one", "<C-j>", "3. [X] one\n4. [ ] |"),
            // The rest of an item goes on in the next one.
            ("- one two", "<C-Left><C-j>", "- one \n- |two"),
            // Before the item's text, there is no item to go on with.
            ("- one", "<Home><C-j>", "\n|- one"),
            ("-one", "<C-j>", "-one\n|"),
            ("1.5 one", "<C-j>", "1.5 one\n|"),
            // Code isn't a list.
            ("```\n- one", "<C-j>", "```\n- one\n|"),
            ("```\n```\n- one", "<C-j>", "```\n```\n- one\n- |"),
        ],
    );
    assert_edits(
        Preset::Vim,
        Normal,
        &[
            ("one", "<Esc><C-j>", "on\n|e"),
            ("one", "<Esc><S-Enter>", "on\n|e"),
        ],
    );
}

#[test]
fn pasted_text_goes_in_as_it_is() {
    let mut composer = Composer::with_text(Preset::Vim, "- one");
    composer.paste("\n- two\r\nthree\rfour\t\u{1b}[31m");
    assert_eq!(shown(&composer), "- one\n- two\nthree\nfour\t|");
    press(&mut composer, "<Esc>u");
    assert_eq!(composer.text(), "- one");
    // In NORMAL, the cursor is on the end of it.
    composer.paste("!!");
    assert_eq!(shown(&composer), "- on!|!e");
}

#[test]
fn tab_c_v_and_keys_with_cmd_do_nothing() {
    let context = KeyContext {
        width: 40,
        chips: &Chips::default(),
        history: &[],
    };
    for text in ["", "one"] {
        for (preset, spec) in [
            (Preset::Vim, "<Tab><C-v>"),
            (Preset::Vim, "<Esc><Tab><C-v>"),
            (Preset::Emacs, "<Tab><C-v>"),
        ] {
            let mut composer = Composer::with_text(preset, text);
            assert_eq!(press(&mut composer, spec), None);
            assert_eq!(composer.text(), text);
            let cmd = KeyEvent::new(KeyCode::Char('x'), KeyModifiers::SUPER);
            composer.handle_key(cmd, &context);
            let release = KeyEvent {
                kind: KeyEventKind::Release,
                ..KeyEvent::from(KeyCode::Char('x'))
            };
            composer.handle_key(release, &context);
            assert_eq!(composer.text(), text);
        }
    }
}

#[test]
fn a_chip_is_one_character_and_one_word() {
    let with_chips = |spec: &str| {
        let mut composer = Composer::new(Preset::Vim);
        composer.insert_chip(&Chip::new(ChipKind::Command, "/review"));
        composer.insert_chip(&Chip::new(ChipKind::Skill, "$tdd"));
        composer.insert(" now ");
        composer.insert_chip(&Chip::new(ChipKind::File, "@src/a b.rs"));
        press(&mut composer, spec);
        shown(&composer)
    };
    assert_eq!(with_chips(""), "/review$tdd now @src/a b.rs|");
    assert_eq!(with_chips("<Left>"), "/review$tdd now |@src/a b.rs");
    assert_eq!(with_chips("<Left><Right>"), "/review$tdd now @src/a b.rs|");
    assert_eq!(with_chips("<BS>"), "/review$tdd now |");
    assert_eq!(with_chips("<Home><Del>"), "|$tdd now @src/a b.rs");
    assert_eq!(with_chips("<Esc>"), "/review$tdd now |@src/a b.rs");
    assert_eq!(with_chips("<Esc>0w"), "/review|$tdd now @src/a b.rs");
    assert_eq!(with_chips("<Esc>0ww"), "/review$tdd |now @src/a b.rs");
    assert_eq!(with_chips("<Esc>0e"), "/review|$tdd now @src/a b.rs");
    assert_eq!(with_chips("<Esc>bbb"), "|/review$tdd now @src/a b.rs");
    assert_eq!(with_chips("<Esc>0dw"), "|$tdd now @src/a b.rs");
    assert_eq!(with_chips("<Esc>x"), "/review$tdd now| ");
    assert_eq!(with_chips("<Esc>cwthen"), "/review$tdd now then|");
    // It is still one after it was deleted and brought back.
    assert_eq!(
        with_chips("<C-w><Esc>u<Esc>h"),
        "/review$tdd now| @src/a b.rs"
    );
}

#[test]
fn what_a_chips_text_looks_like_means_nothing() {
    let edited = |chip: &str, before: &str, after: &str, spec: &str| {
        let mut composer = Composer::with_text(Preset::Vim, before);
        composer.insert_chip(&Chip::new(ChipKind::File, chip));
        composer.insert(after);
        press(&mut composer, spec);
        shown(&composer)
    };
    // Its spaces aren't the line's.
    assert_eq!(edited(" foo", "", " bar", "<Esc>I"), "| foo bar");
    assert_eq!(edited("\nfoo", "  ", "", "<Esc>I"), "  | foo");
    assert_eq!(edited(" foo", "", " bar", "<Esc>I<Del>"), "| bar");
    assert_eq!(edited("@foo ", "see ", "", "<C-w>"), "see |");
    assert_eq!(edited("@foo ", "see ", " ", "<A-BS>"), "see |");
    assert_eq!(edited(" ", "see ", "", "<C-w>"), "see |");
    // It is no marker of a list, no empty item, and no fence of a code block.
    assert_eq!(edited("- ", "", "", "<C-j>"), "- \n|");
    assert_eq!(edited("- ", "", "one", "<C-j>"), "- one\n|");
    assert_eq!(edited(" ", "- ", "", "<C-j>"), "-  \n- |");
    assert_eq!(edited("[ ]", "- ", " one", "<C-j>"), "- [ ] one\n- |");
    assert_eq!(edited("```", "", "\n- one", "<C-j>"), "```\n- one\n- |");
}

#[test]
fn up_and_down_move_by_row_and_recall_messages_only_past_the_ends() {
    let context = KeyContext {
        width: 16,
        chips: &Chips::default(),
        history: &["first", "second one"],
    };
    let mut composer = Composer::with_text(Preset::Vim, "some words that need two rows");
    let mut go = |spec: &str| {
        for key in keys(spec) {
            composer.handle_key(key, &context);
        }
        shown(&composer)
    };
    // It keeps to the column.
    assert_eq!(go("<Up>"), "some words th|at need two rows");
    assert_eq!(go("<Down>"), "some words that need two rows|");
    assert_eq!(go("<Up><Up>"), "second one|");
    assert_eq!(go("<Up>"), "first|");
    assert_eq!(go("<Down>"), "second one|");
    // After the last one there is what was being written.
    assert_eq!(go("<Down>"), "some words th|at need two rows");
    assert_eq!(go("<Down><Down>"), "some words that need two rows|");
    // In NORMAL it is `k` and `j`.
    assert_eq!(go("<Esc>kkk"), "firs|t");
    assert_eq!(go("jj"), "some words t|hat need two rows");
    // Undoing brings it back too.
    assert_eq!(go("kku"), "some words t|hat need two rows");
}

#[test]
fn a_recalled_message_that_is_changed_is_a_new_one() {
    let history = ["first", "second"];
    let mut composer = Composer::with_text(Preset::Emacs, "mine");
    recalling(&mut composer, &history, "<C-p>");
    assert_eq!(composer.draft(), "mine");
    recalling(&mut composer, &history, "!<C-n>");
    assert_eq!(composer.draft(), "second!");
    assert_eq!(shown(&composer), "second!|");
    recalling(&mut composer, &history, "<C-p><C-n>");
    assert_eq!(shown(&composer), "second!|");
}

#[test]
fn replacing_a_recalled_message_replaces_the_draft_too() {
    // An empty one, such as one that was only an image, is no exception.
    for message in ["sent", ""] {
        let mut composer = Composer::with_text(Preset::Vim, "mine");
        composer.recall_older(&[message]);
        assert_eq!(composer.draft(), "mine");
        composer.replace("");
        assert_eq!((composer.text(), composer.draft()), ("", ""));
        recalling(&mut composer, &[message], "<Down>");
        assert_eq!(composer.text(), "");
    }
    // What was being written can still be brought back.
    let mut composer = Composer::with_text(Preset::Vim, "mine");
    composer.recall_older(&[""]);
    composer.replace("");
    press(&mut composer, "<Esc><C-r>u");
    assert_eq!(composer.text(), "mine");
}

#[test]
fn recalling_past_the_first_message_asks_for_older_ones() {
    let mut composer = Composer::with_text(Preset::Vim, "mine");
    let older = Some(ComposerAction::OlderMessages);
    assert_eq!(recalling(&mut composer, &["last"], "<Up>"), None);
    assert_eq!(recalling(&mut composer, &["last"], "<Up>"), older);
    assert_eq!(composer.text(), "last");
    composer.recall_older(&["older", "last"]);
    assert_eq!(composer.text(), "older");
    // The history can be another one by the next key, such as after a rewind.
    recalling(&mut composer, &[], "<Down>");
    assert_eq!(composer.text(), "mine");
    assert_eq!(recalling(&mut composer, &[], "<Down>"), None);
    assert_eq!(composer.text(), "mine");
}

#[test]
fn text_from_elsewhere_can_be_undone() {
    let mut composer = Composer::with_text(Preset::Vim, "mine");
    composer.replace("theirs");
    assert_eq!(shown(&composer), "theirs|");
    press(&mut composer, "<Esc>u");
    assert_eq!(composer.text(), "mine");
}

/// How the first `needle` on row `y` looks.
#[track_caller]
fn style(buffer: &Buffer, y: u16, needle: &str) -> (Color, Color, Modifier) {
    let row = row(buffer, y);
    let at = row.find(needle).expect(needle);
    let from = u16::try_from(row[..at].width()).unwrap();
    let cells = (from..).take(needle.width()).map(|x| &buffer[(x, y)]);
    let mut looks = cells.map(|cell| (cell.fg, cell.bg, cell.modifier));
    let first = looks.next().unwrap();
    assert!(looks.all(|look| look == first), "{needle} has one look");
    first
}

#[test]
fn markdown_is_styled_with_its_markers_dimmed() {
    const PLAIN: (Color, Color, Modifier) = (Color::Reset, Color::Reset, Modifier::empty());
    let with = |modifier| (Color::Reset, Color::Reset, modifier);
    let text = "# Plan\n- **bold _both_** *it* ~~no~~\n1. [x] `code` [docs](https://a.dev)\n\
                > quote a_b_c\n```sh\n*run*\n```\nItems:\n-";
    let composer = Composer::with_text(Preset::Vim, text);
    let buffer = see(&composer, &Chips::default(), 60, 12);
    assert_eq!(row(&buffer, 1), "› # Plan");
    assert_eq!(style(&buffer, 1, "#"), with(Modifier::DIM));
    assert_eq!(style(&buffer, 1, "Plan"), with(Modifier::BOLD));

    assert_eq!(row(&buffer, 2), "  - **bold _both_** *it* ~~no~~");
    assert_eq!(style(&buffer, 2, "- **"), with(Modifier::DIM));
    assert_eq!(style(&buffer, 2, "bold"), with(Modifier::BOLD));
    assert_eq!(style(&buffer, 2, "_"), with(Modifier::DIM));
    let both = Modifier::BOLD | Modifier::ITALIC;
    assert_eq!(style(&buffer, 2, "both"), with(both));
    assert_eq!(style(&buffer, 2, "it"), with(Modifier::ITALIC));
    assert_eq!(style(&buffer, 2, "~~"), with(Modifier::DIM));
    assert_eq!(style(&buffer, 2, "no"), with(Modifier::CROSSED_OUT));

    assert_eq!(style(&buffer, 3, "1. [x] `"), with(Modifier::DIM));
    let code = (Color::Yellow, Color::Reset, Modifier::empty());
    assert_eq!(style(&buffer, 3, "code"), code);
    let link = (Color::Blue, Color::Reset, Modifier::UNDERLINED);
    assert_eq!(style(&buffer, 3, "docs"), link);
    assert_eq!(style(&buffer, 3, "](https://a.dev)"), with(Modifier::DIM));

    assert_eq!(style(&buffer, 4, ">"), with(Modifier::DIM));
    assert_eq!(style(&buffer, 4, "quote a_b_c"), with(Modifier::ITALIC));
    assert_eq!(style(&buffer, 5, "```sh"), with(Modifier::DIM));
    assert_eq!(style(&buffer, 6, "*run*"), code);
    // What may become a list doesn't make a heading of the text above it.
    assert_eq!(style(&buffer, 8, "Items:"), PLAIN);
    assert_eq!(composer.text(), text);
}

#[test]
fn chips_look_as_the_config_says() {
    let mut composer = Composer::new(Preset::Vim);
    composer.insert("a ");
    composer.insert_chip(&Chip::new(ChipKind::Skill, "$review"));
    composer.insert(" b ");
    composer.insert_chip(&Chip::new(ChipKind::File, "@src/_app_.rs"));
    let mut chips = Chips::default();
    let bold = |color, background| (color, background, Modifier::BOLD);
    let buffer = see(&composer, &chips, 60, 3);
    assert_eq!(
        row(&buffer, 1),
        "› a  \u{f0eb} review  b  \u{f15b} _app_.rs"
    );
    let look = style(&buffer, 1, " \u{f0eb} review ");
    assert_eq!(look, bold(Color::Magenta, Color::DarkGray));
    let look = style(&buffer, 1, " \u{f15b} _app_.rs");
    assert_eq!(look, bold(Color::Cyan, Color::DarkGray));

    chips.skills.icon = "S".to_owned();
    chips.skills.color = ConfigColor(Color::Red);
    chips.files.icon = String::new();
    let buffer = see(&composer, &chips, 60, 3);
    assert_eq!(row(&buffer, 1), "› a  S review  b  _app_.rs");
    let look = style(&buffer, 1, " S review ");
    assert_eq!(look, bold(Color::Red, Color::DarkGray));

    chips.plain = true;
    let buffer = see(&composer, &chips, 60, 3);
    assert_eq!(row(&buffer, 1), "› a $review b @src/_app_.rs");
    let look = style(&buffer, 1, "$review");
    assert_eq!(look, bold(Color::Red, Color::Reset));
}

#[test]
fn it_grows_to_a_third_and_then_counts_the_rows_that_are_hidden() {
    let chips = Chips::default();
    assert_eq!(text_width(40), 37);
    assert_eq!(height(&Composer::default(), &chips, None, 40, 30), 2);
    let text: Vec<String> = (1..=9).map(|line| format!("line {line}")).collect();
    let mut composer = Composer::with_text(Preset::Vim, &text.join("\n"));
    assert_eq!(height(&composer, &chips, None, 40, 60), 10);
    assert_eq!(height(&composer, &chips, None, 40, 12), 4);
    assert_eq!(height(&composer, &chips, None, 40, 3), 2);

    let line = |composer: &Composer| row(&see(composer, &chips, 40, 4), 0);
    assert_eq!(line(&composer), "━━ comment ━━━━━━━━━━━━━━━━━━━━━━━ ↑ 6 ━");
    assert_eq!(row(&see(&composer, &chips, 40, 4), 3), "  line 9");
    press(&mut composer, "<Up><Up><Up><Up>");
    assert_eq!(line(&composer), "━━ comment ━━━━━━━━━━━━━━━━━ ↑ 3 · ↓ 3 ━");
    assert_eq!(row(&see(&composer, &chips, 40, 4), 2), "  line 5");
    press(&mut composer, "<Up><Up><Up><Up>");
    assert_eq!(line(&composer), "━━ comment ━━━━━━━━━━━━━━━━━━━━━━━ ↓ 6 ━");
    assert_eq!(row(&see(&composer, &chips, 40, 4), 1), "› line 1");
}

#[test]
fn normal_has_a_block_for_a_cursor() {
    let mut composer = Composer::new(Preset::Vim);
    composer.insert_chip(&Chip::new(ChipKind::Command, "/clear"));
    let default = SetCursorStyle::DefaultUserShape;
    assert_eq!(cursor_style(&composer), default);
    assert_eq!(cursor_style(&Composer::new(Preset::Emacs)), default);
    press(&mut composer, "<Esc>");
    assert_eq!(cursor_style(&composer), SetCursorStyle::SteadyBlock);
    // On a chip it is all of it.
    let buffer = see(&composer, &Chips::default(), 40, 3);
    let (.., modifier) = style(&buffer, 1, " \u{f120} clear");
    assert!(modifier.contains(Modifier::REVERSED));
}

fn known_chips() -> KnownChips {
    KnownChips {
        commands: BTreeSet::from(["model".to_owned(), "clear".to_owned(), "compact".to_owned()]),
        skills: BTreeSet::from(["tdd".to_owned(), "code-review".to_owned()]),
        files: BTreeSet::from(["src/app.rs".to_owned()]),
    }
}

#[test]
fn replace_range_with_chip_is_atomic_and_preserves_trailing_space() {
    let mut composer = Composer::with_text(Preset::Vim, "/co");
    composer.replace_range_with_chip(0..3, &Chip::new(ChipKind::Command, "/compact"));
    assert_eq!(shown(&composer), "/compact |");
    let buffer = see(&composer, &Chips::default(), 40, 3);
    assert_eq!(row(&buffer, 1), "›  \u{f120} compact");
    press(&mut composer, "<Esc>u");
    assert_eq!(composer.text(), "/co");

    // Existing whitespace after the replaced range is reused rather than doubled.
    let mut composer = Composer::with_text(Preset::Vim, "/co hi");
    press(&mut composer, "<Home><Right><Right><Right>");
    composer.replace_range_with_chip(0..3, &Chip::new(ChipKind::Command, "/compact"));
    assert_eq!(shown(&composer), "/compact |hi");
}

#[test]
fn chipify_before_cursor_and_recognize_chips_skip_unknown_and_code() {
    let known = known_chips();
    let mut composer = Composer::with_text(Preset::Vim, "/model");
    composer.chipify_before_cursor(&known);
    let buffer = see(&composer, &Chips::default(), 40, 3);
    assert_eq!(row(&buffer, 1), "›  \u{f120} model");

    // Mid-sentence command stays plain text; unknown names and code stay plain text.
    // An unclosed backtick hides tokens only during live typing (`chipify_before_cursor`), not in
    // finished text (`recognize_chips` / sent bubbles), and an escaped backtick never opens code.
    let text = "see /model and /nope $HOME $tdd `/compact` `$tdd` \\` $tdd\n$tdd\n```\n$tdd\n```\n~~~\n@src/app.rs\n~~~\n/skill:tdd @missing.rs @src/app.rs";
    let mut composer = Composer::with_text(Preset::Vim, text);
    composer.recognize_chips(&known, false);
    let buffer = see(&composer, &Chips::default(), 80, 12);
    let screen: String = (0..12)
        .map(|y| row(&buffer, y))
        .collect::<Vec<_>>()
        .join("\n");
    assert!(screen.contains("see /model and /nope $HOME"), "{screen}");
    assert!(screen.contains("`/compact` `$tdd` \\`"), "{screen}");
    assert!(screen.contains(" \u{f0eb} tdd "), "{screen}");
    assert!(screen.contains(" \u{f15b} app.rs"), "{screen}");
    assert!(screen.contains("@missing.rs"), "{screen}");

    // During live typing, an unclosed backtick keeps `$tdd` plain, while an escaped one does not.
    let mut live_code = Composer::with_text(Preset::Vim, "` $tdd");
    live_code.chipify_before_cursor(&known);
    assert_eq!(
        row(&see(&live_code, &Chips::default(), 40, 3), 1),
        "› ` $tdd"
    );
    let mut live_escaped = Composer::with_text(Preset::Vim, "\\` $tdd");
    live_escaped.chipify_before_cursor(&known);
    assert_eq!(
        row(&see(&live_escaped, &Chips::default(), 40, 3), 1),
        "› \\`  \u{f0eb} tdd"
    );

    // `skip_cursor = true` leaves a token touching the cursor plain until finished.
    let mut typing = Composer::with_text(Preset::Vim, "$tdd");
    typing.recognize_chips(&known, true);
    let buffer = see(&typing, &Chips::default(), 40, 3);
    assert_eq!(row(&buffer, 1), "› $tdd");
    assert_eq!(typing.text(), "$tdd");
}

#[test]
fn rewrite_skills_formats_per_harness_and_skips_code_and_unknown() {
    let skills = BTreeSet::from(["tdd".to_owned(), "skill:custom".to_owned()]);
    let message = "use $tdd and $HOME and `$tdd` and \\` $tdd and `unclosed $tdd and $unknown\n```\n$tdd\n```\n$skill:custom";
    assert_eq!(
        rewrite_skills(message, "claude", &skills),
        "use /tdd and $HOME and `$tdd` and \\` /tdd and `unclosed /tdd and $unknown\n```\n$tdd\n```\n/skill:custom"
    );
    assert_eq!(
        rewrite_skills(message, "pi", &skills),
        "use /skill:tdd and $HOME and `$tdd` and \\` /skill:tdd and `unclosed /skill:tdd and $unknown\n```\n$tdd\n```\n/skill:custom"
    );
    assert_eq!(rewrite_skills(message, "codex", &skills), message);
}

#[test]
fn suggested_reply_renders_dim_italic_with_tab_hint_only_when_empty() {
    let chips = Chips::default();
    let suggestion = "run the test suite and open a pull request";
    let empty = Composer::default();
    let h = height(&empty, &chips, Some(suggestion), 30, 24);
    assert!(h >= 3, "expected wrapped suggestion height, got {h}");

    let widget = ComposerWidget {
        composer: &empty,
        chips: &chips,
        has_focus: true,
        has_cursor: true,
        label: None,
        border_mode: None,
        prefix_mode: None,
        suggestion: Some(suggestion),
    };
    let mut terminal = Terminal::new(TestBackend::new(60, 4)).unwrap();
    terminal
        .draw(|frame| draw(frame, frame.area(), &widget))
        .unwrap();
    let buffer = terminal.backend().buffer();
    assert_eq!(
        row(buffer, 1),
        "› run the test suite and open a pull request   Tab"
    );
    let (fg, _, modifier) = style(buffer, 1, "run");
    assert_eq!(fg, Color::Reset);
    assert!(modifier.contains(Modifier::DIM), "{modifier:?}");
    assert!(modifier.contains(Modifier::ITALIC), "{modifier:?}");
    let (_, bg, _) = style(buffer, 1, " Tab");
    assert_eq!(bg, Color::DarkGray);

    // Non-empty composer hides the suggestion completely.
    let written = Composer::with_text(Preset::Vim, "hello");
    let widget = ComposerWidget {
        composer: &written,
        suggestion: Some(suggestion),
        ..widget
    };
    let mut terminal = Terminal::new(TestBackend::new(60, 3)).unwrap();
    terminal
        .draw(|frame| draw(frame, frame.area(), &widget))
        .unwrap();
    assert_eq!(row(terminal.backend().buffer(), 1), "› hello");
}

#[test]
fn recognize_chips_snaps_cursor_out_of_chip_in_normal_and_insert_modes() {
    let known = known_chips();
    // NORMAL mode: cursor lands on the last byte before recognize_chips wraps `/tdd`, then snaps
    // to range.start so the whole chip highlights reversed and `x` deletes the entire chip.
    let mut composer = Composer::with_text(Preset::Vim, "use $tdd");
    press(&mut composer, "<Esc>");
    assert_eq!(composer.cursor(), 7);
    composer.recognize_chips(&known, false);
    assert_eq!(composer.cursor(), 4);
    let buffer = see(&composer, &Chips::default(), 40, 3);
    let (.., modifier) = style(&buffer, 1, " \u{f0eb} tdd");
    assert!(modifier.contains(Modifier::REVERSED), "{modifier:?}");
    press(&mut composer, "x");
    assert_eq!(composer.text(), "use ");

    // On a chip at the start, `h` stays at 0 and `i` inserts before the chip.
    let mut composer = Composer::with_text(Preset::Vim, "$tdd");
    press(&mut composer, "<Esc>");
    composer.recognize_chips(&known, false);
    assert_eq!(composer.cursor(), 0);
    press(&mut composer, "h");
    assert_eq!(composer.cursor(), 0);
    press(&mut composer, "iok ");
    assert_eq!(composer.text(), "ok $tdd");

    // INSERT mode: cursor inside token snaps to range.end.
    let mut composer = Composer::with_text(Preset::Vim, "$tdd");
    press(&mut composer, "<Home><Right><Right>");
    assert_eq!(composer.cursor(), 2);
    composer.recognize_chips(&known, false);
    assert_eq!(composer.cursor(), 4);
}

#[test]
fn replace_range_with_chip_preserves_following_newline() {
    let mut composer = Composer::with_text(Preset::Vim, "check @ap\nwith tests");
    press(&mut composer, "<Up><End>");
    assert_eq!(shown(&composer), "check @ap|\nwith tests");
    composer.replace_range_with_chip(6..9, &Chip::new(ChipKind::File, "@src/app.rs"));
    assert_eq!(shown(&composer), "check @src/app.rs |\nwith tests");
    press(&mut composer, "ok");
    assert_eq!(shown(&composer), "check @src/app.rs ok|\nwith tests");
}

#[test]
fn known_chips_classifies_skill_colon_prefixed_skill_names() {
    let known = KnownChips {
        commands: BTreeSet::new(),
        skills: BTreeSet::from(["tdd".to_owned(), "skill:custom".to_owned()]),
        files: BTreeSet::new(),
    };
    assert_eq!(
        known.classify("/skill:custom", false),
        Some(ChipKind::Skill)
    );
    assert_eq!(known.classify("/skill:tdd", false), Some(ChipKind::Skill));
    assert_eq!(known.classify("/skill:missing", false), None);

    let mut composer = Composer::with_text(Preset::Vim, "run /skill:custom /skill:missing");
    composer.recognize_chips(&known, false);
    let buffer = see(&composer, &Chips::default(), 60, 3);
    assert_eq!(row(&buffer, 1), "› run  \u{f0eb} custom  /skill:missing");
}
