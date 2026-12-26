//! Seam 3 of a Terminal's input: keys, pastes, the focus and mouse events go in, with the modes of
//! the program, and the bytes for the program come out.

use std::time::Duration;

use ratatui::crossterm::event::{
    KeyCode, KeyEvent, KeyEventKind, KeyEventState, KeyModifiers, MediaKeyCode, ModifierKeyCode,
    MouseButton, MouseEvent, MouseEventKind,
};
use ratatui::layout::Rect;
use stead_cli::keymap::{Action, Context, Keymap, Pending, Resolution, SEQUENCE_TIME};
use stead_cli::render::terminal::Mirror;
use stead_cli::terminal_input;
use stead_protocol::terminal::TerminalSize;

const NONE: KeyModifiers = KeyModifiers::NONE;
const SHIFT: KeyModifiers = KeyModifiers::SHIFT;
const CTRL: KeyModifiers = KeyModifiers::CONTROL;
const ALT: KeyModifiers = KeyModifiers::ALT;

/// The kitty keyboard flags that tell keys apart that otherwise send the same.
const DISAMBIGUATE: &str = "\x1b[>1u";
/// Those, and a sequence for every key, with the character that Shift gives and the text.
const REPORT_ALL: &str = "\x1b[>29u";

/// A mirror of a Terminal of 20×5 whose program printed `output`.
fn mirror(output: &str) -> Mirror {
    Mirror::new(TerminalSize::new(20, 5).unwrap(), output.as_bytes()).unwrap()
}

fn typed(character: char, modifiers: KeyModifiers) -> KeyEvent {
    KeyEvent::new(KeyCode::Char(character), modifiers)
}

fn on_keypad(code: KeyCode) -> KeyEvent {
    KeyEvent {
        state: KeyEventState::KEYPAD,
        ..code.into()
    }
}

/// What `key` sends to a program that printed `modes`.
fn sent(modes: &str, key: impl Into<KeyEvent>) -> String {
    let bytes = terminal_input::key(&mut mirror(modes), key.into()).unwrap();
    String::from_utf8(bytes).unwrap()
}

#[track_caller]
fn assert_sent(modes: &str, expected: &[(KeyEvent, &str)]) {
    for (key, bytes) in expected {
        assert_eq!(sent(modes, *key), *bytes, "{key:?} after {modes:?}");
    }
}

#[test]
fn a_program_without_modes_gets_the_legacy_encoding() {
    assert_sent(
        "",
        &[
            (typed('a', NONE), "a"),
            (typed('A', SHIFT), "A"),
            (typed('!', NONE), "!"),
            (typed('é', NONE), "é"),
            (typed('漢', NONE), "漢"),
            (typed('c', CTRL), "\x03"),
            (typed('w', CTRL), "\x17"),
            (typed(' ', CTRL), "\0"),
            (typed(' ', SHIFT), " "),
            (typed('漢', SHIFT), "漢"),
            (typed('İ', SHIFT), "İ"),
            (typed('ℝ', SHIFT), "ℝ"),
            (typed('ǈ', NONE), "ǈ"),
            (typed('f', ALT), "\x1bf"),
            (typed('F', ALT | SHIFT), "\x1bF"),
            (typed('!', ALT), "\x1b!"),
            (typed('a', ALT | CTRL), "\x1b\x01"),
            (KeyCode::Esc.into(), "\x1b"),
            (KeyCode::Enter.into(), "\r"),
            (KeyCode::Tab.into(), "\t"),
            (KeyEvent::new(KeyCode::BackTab, SHIFT), "\x1b[Z"),
            (KeyCode::Backspace.into(), "\x7f"),
            (KeyEvent::new(KeyCode::Backspace, ALT), "\x1b\x7f"),
            (KeyCode::Up.into(), "\x1b[A"),
            (KeyCode::Down.into(), "\x1b[B"),
            (KeyCode::Right.into(), "\x1b[C"),
            (KeyCode::Left.into(), "\x1b[D"),
            (KeyEvent::new(KeyCode::Left, CTRL), "\x1b[1;5D"),
            (KeyCode::Home.into(), "\x1b[H"),
            (KeyCode::End.into(), "\x1b[F"),
            (KeyCode::Insert.into(), "\x1b[2~"),
            (KeyCode::Delete.into(), "\x1b[3~"),
            (KeyCode::PageUp.into(), "\x1b[5~"),
            (KeyCode::PageDown.into(), "\x1b[6~"),
            (KeyCode::F(1).into(), "\x1bOP"),
            (KeyCode::F(5).into(), "\x1b[15~"),
            (KeyCode::F(12).into(), "\x1b[24~"),
            (KeyEvent::new(KeyCode::F(5), SHIFT), "\x1b[15;2~"),
            (KeyCode::Menu.into(), "\x1b[29~"),
        ],
    );
}

#[test]
fn a_character_with_other_cases_arrives_as_it_was_typed() {
    let has_cases =
        |typed: &char| !typed.to_lowercase().eq([*typed]) || !typed.to_uppercase().eq([*typed]);
    let characters: Vec<char> = ('\0'..=char::MAX).filter(has_cases).collect();
    // In title case, which is neither the small letter nor the capital.
    for title in ['ǅ', 'ǈ', 'ǋ', 'ǲ'] {
        assert!(characters.contains(&title));
    }
    for modes in ["", DISAMBIGUATE] {
        let mut mirror = mirror(modes);
        for character in &characters {
            // As crossterm reports it.
            let modifiers = if character.is_uppercase() {
                SHIFT
            } else {
                NONE
            };
            let bytes = terminal_input::key(&mut mirror, typed(*character, modifiers)).unwrap();
            let arrived = String::from_utf8(bytes).unwrap();
            assert_eq!(arrived, character.to_string(), "after {modes:?}");
        }
    }
}

#[test]
fn application_modes_change_the_cursor_keys_and_the_keypad() {
    assert_sent(
        "\x1b[?1h",
        &[
            (KeyCode::Up.into(), "\x1bOA"),
            (KeyCode::Home.into(), "\x1bOH"),
            (on_keypad(KeyCode::Left), "\x1bOD"),
            // With a modifier there is only one form.
            (KeyEvent::new(KeyCode::Up, CTRL), "\x1b[1;5A"),
        ],
    );
    let keypad = [
        (KeyCode::Char('0'), "0", "\x1bOp"),
        (KeyCode::Char('9'), "9", "\x1bOy"),
        (KeyCode::Char('.'), ".", "\x1bOn"),
        (KeyCode::Char('/'), "/", "\x1bOo"),
        (KeyCode::Char('*'), "*", "\x1bOj"),
        (KeyCode::Char('-'), "-", "\x1bOm"),
        (KeyCode::Char('+'), "+", "\x1bOk"),
        (KeyCode::Enter, "\r", "\x1bOM"),
    ];
    for (key, normal, application) in keypad {
        assert_eq!(sent("", on_keypad(key)), normal);
        // Mode 1035, which is on at first, has the keypad ignore its application mode.
        let modes = "\x1b=\x1b[?1035l";
        assert_eq!(sent(modes, on_keypad(key)), application);
        // The same key elsewhere, or on a terminal that doesn't tell the keypad's apart.
        assert_eq!(sent(modes, key), normal);
    }
}

#[test]
fn a_program_with_the_kitty_flags_can_tell_keys_apart() {
    assert_sent(
        DISAMBIGUATE,
        &[
            (typed('a', NONE), "a"),
            (typed('A', SHIFT), "A"),
            // crossterm adds Shift to these, though they have no small letter of one character.
            (typed('İ', SHIFT), "İ"),
            (typed('ℝ', SHIFT), "ℝ"),
            // It takes Shift to type this, but crossterm doesn't add it.
            (typed('ǈ', NONE), "ǈ"),
            (KeyCode::Enter.into(), "\r"),
            (KeyCode::Esc.into(), "\x1b[27u"),
            (typed('i', CTRL), "\x1b[105;5u"),
            (typed('I', CTRL | SHIFT), "\x1b[105;6u"),
            (typed('f', ALT), "\x1b[102;3u"),
            (typed('F', ALT | SHIFT), "\x1b[102;4u"),
            (typed(' ', CTRL), "\x1b[32;5u"),
            // Shift doesn't change what these type, so it would be lost in the text.
            (typed(' ', SHIFT), "\x1b[32;2u"),
            (typed('漢', SHIFT), "\x1b[28450;2u"),
            (KeyEvent::new(KeyCode::Enter, SHIFT), "\x1b[13;2u"),
            (KeyEvent::new(KeyCode::Up, CTRL), "\x1b[1;5A"),
            // A key is named by what it types without Shift.
            (typed('!', ALT), "\x1b[49;4u"),
            (typed('_', CTRL), "\x1b[45;6u"),
            (KeyCode::F(13).into(), "\x1b[57376u"),
            (KeyCode::ScrollLock.into(), "\x1b[57359u"),
            (KeyCode::PrintScreen.into(), "\x1b[57361u"),
            (KeyCode::Pause.into(), "\x1b[57362u"),
        ],
    );
    assert_sent(
        REPORT_ALL,
        &[
            (typed('a', NONE), "\x1b[97;;97u"),
            (typed('A', SHIFT), "\x1b[97:65;2;65u"),
            (typed('?', NONE), "\x1b[47:63;2;63u"),
            (KeyCode::Enter.into(), "\x1b[13u"),
        ],
    );
}

#[test]
fn what_the_outer_terminal_can_only_report_with_enhanced_keys_gets_its_legacy_form() {
    assert_sent(
        "",
        &[
            // It names a key by what it types without Shift.
            (typed('f', ALT | SHIFT), "\x1bF"),
            (typed('1', ALT | SHIFT), "\x1b!"),
            (typed('-', CTRL | SHIFT), "\x1f"),
            (typed('\\', CTRL), "\x1c"),
            // These have no legacy form of their own. Ghostty sends them like this.
            (typed('i', CTRL | SHIFT), "\x1b[105;6u"),
            (KeyEvent::new(KeyCode::Enter, CTRL), "\x1b[27;5;13~"),
        ],
    );
}

#[test]
fn chords_with_the_bytes_of_esc_tab_and_enter_are_told_from_those_keys() {
    // A plain outer terminal sends those bytes. Ghostty does this even without the kitty flags.
    assert_sent(
        "",
        &[
            (typed('[', CTRL), "\x1b[91;5u"),
            (typed('i', CTRL), "\x1b[105;5u"),
            (typed('m', CTRL), "\x1b[109;5u"),
        ],
    );
}

#[test]
fn a_byte_that_crossterm_takes_for_a_digit_is_the_control_character_it_was() {
    for (digit, byte, meant, digits_own) in [
        ('4', "\x1c", "\x1b[92;5u", "\x1b[52;5u"),
        ('5', "\x1d", "\x1b[93;5u", "\x1b[53;5u"),
        ('6', "\x1e", "\x1b[54;6u", "\x1b[54;5u"),
        ('7', "\x1f", "\x1b[45;6u", "\x1b[55;5u"),
    ] {
        let read = typed(digit, CTRL);
        let from_byte = terminal_input::pressed(read, false);
        assert_eq!(sent("", from_byte), byte);
        assert_eq!(sent(DISAMBIGUATE, from_byte), meant);
        // An outer terminal with enhanced keys has no such bytes, so it really was the digit.
        let enhanced = terminal_input::pressed(read, true);
        assert_eq!(sent("", enhanced), byte);
        assert_eq!(sent(DISAMBIGUATE, enhanced), digits_own);
    }
    let with_alt = terminal_input::pressed(typed('4', CTRL | ALT), false);
    assert_eq!(sent("", with_alt), "\x1b\x1c");
    assert_eq!(sent(DISAMBIGUATE, with_alt), "\x1b[92;7u");
    for other in [typed('4', NONE), typed('4', ALT), typed('8', CTRL)] {
        assert_eq!(terminal_input::pressed(other, false), other);
    }
}

#[test]
fn caps_lock_changes_the_letter_of_a_chord() {
    let chord = |modifiers| KeyEvent {
        state: KeyEventState::CAPS_LOCK,
        ..typed('f', modifiers)
    };
    assert_eq!(sent("", chord(ALT)), "\x1bF");
    assert_eq!(sent("", chord(ALT | SHIFT)), "\x1bf");
    assert_eq!(sent("", chord(CTRL)), "\x06");
}

#[test]
fn a_held_key_is_sent_again_and_its_release_only_to_who_asks() {
    let up = |kind| KeyEvent::new_with_kind(KeyCode::Up, NONE, kind);
    assert_eq!(sent("", up(KeyEventKind::Repeat)), "\x1b[A");
    assert_eq!(sent("", up(KeyEventKind::Release)), "");
    let events = "\x1b[>3u";
    assert_eq!(sent(events, up(KeyEventKind::Repeat)), "\x1b[1;1:2A");
    assert_eq!(sent(events, up(KeyEventKind::Release)), "\x1b[1;1:3A");
}

#[test]
fn a_key_that_no_program_could_be_told_of_sends_nothing() {
    for modes in ["", DISAMBIGUATE] {
        for key in [
            KeyCode::Null.into(),
            KeyCode::F(30).into(),
            KeyCode::Media(MediaKeyCode::PlayPause).into(),
            KeyCode::Modifier(ModifierKeyCode::LeftShift).into(),
            // It isn't an `a`.
            typed('a', KeyModifiers::HYPER),
            typed('a', KeyModifiers::META),
        ] {
            assert_eq!(sent(modes, key), "", "{key:?} after {modes:?}");
        }
    }
}

#[test]
fn a_key_without_a_form_for_the_program_sends_nothing() {
    // Each of these has a form for the other kind of program.
    assert_eq!(sent(DISAMBIGUATE, KeyCode::Menu), "");
    for key in [KeyCode::ScrollLock, KeyCode::PrintScreen, KeyCode::Pause] {
        assert_eq!(sent("", key), "", "{key:?}");
    }
}

/// Presses `C-\` in a Terminal, then `next` after `waited`, and returns what the program gets for
/// the wait, and what `next` comes to.
fn after_backslash(waited: Duration, next: KeyEvent) -> (Vec<KeyEvent>, Resolution) {
    let keymap = Keymap::default();
    let mut pending = Pending::default();
    let first = keymap.resolve(&mut pending, Context::Terminal, typed('\\', CTRL));
    assert_eq!(first, Resolution::Pending);
    let given_up = pending.wait(waited);
    let then = keymap.resolve(&mut pending, Context::Terminal, next);
    (given_up, then)
}

#[test]
fn the_program_gets_a_backslash_chord_that_leads_nowhere() {
    let just = Duration::from_millis(1);
    assert_eq!(SEQUENCE_TIME, Duration::from_millis(500));
    let leave = typed('n', CTRL);
    let backslash = typed('\\', CTRL);
    let passed = |keys: &[KeyEvent]| Resolution::PassThrough {
        keys: keys.to_vec(),
        option_hint: None,
    };

    // In time.
    let (given_up, then) = after_backslash(SEQUENCE_TIME - just, leave);
    assert_eq!(given_up, []);
    assert_eq!(then, Resolution::Action(Action::LeaveTerminal));
    // Too late: each key goes to the program by itself.
    let (given_up, then) = after_backslash(SEQUENCE_TIME, leave);
    assert_eq!(given_up, [backslash]);
    assert_eq!(then, passed(&[leave]));
    // Another key.
    let (given_up, then) = after_backslash(just, typed('x', NONE));
    assert_eq!(given_up, []);
    assert_eq!(then, passed(&[backslash, typed('x', NONE)]));

    assert_eq!(sent("", backslash) + &sent("", leave), "\x1c\x0e");
    let enhanced = sent(DISAMBIGUATE, backslash) + &sent(DISAMBIGUATE, leave);
    assert_eq!(enhanced, "\x1b[92;5u\x1b[110;5u");
}

#[test]
fn time_adds_up_until_a_key_is_given_up() {
    let keymap = Keymap::default();
    let mut pending = Pending::default();
    let step = SEQUENCE_TIME / 5;
    assert_eq!(pending.time_left(), None);
    assert_eq!(pending.wait(SEQUENCE_TIME), []);
    keymap.resolve(&mut pending, Context::Terminal, typed('\\', CTRL));
    assert_eq!(pending.time_left(), Some(SEQUENCE_TIME));
    for passed in 1..5 {
        assert_eq!(pending.wait(step), []);
        assert_eq!(pending.time_left(), Some(step * (5 - passed)));
    }
    assert_eq!(pending.wait(step), [typed('\\', CTRL)]);
    assert_eq!(pending, Pending::default());
}

#[test]
fn a_prefix_waits_for_as_long_as_it_takes() {
    let keymap = Keymap::default();
    let mut pending = Pending::default();
    keymap.resolve(&mut pending, Context::Terminal, typed(' ', CTRL));
    assert_eq!(pending.time_left(), None);
    assert_eq!(pending.wait(SEQUENCE_TIME * 100), []);
    assert!(pending.after_prefix());
    assert_eq!(pending.give_up(), []);
    assert!(pending.after_prefix());

    let mut pending = Pending::default();
    keymap.resolve(&mut pending, Context::Terminal, typed('\\', CTRL));
    assert_eq!(pending.give_up(), [typed('\\', CTRL)]);
    assert_eq!(pending, Pending::default());
}

fn pasted(modes: &str, text: &str) -> String {
    let bytes = terminal_input::paste(&mut mirror(modes), text).unwrap();
    String::from_utf8(bytes).unwrap()
}

#[test]
fn a_paste_is_bracketed_when_the_program_asked_for_that() {
    assert_eq!(pasted("", "ls\npwd"), "ls\rpwd");
    let bracketed = "\x1b[?2004h";
    assert_eq!(pasted(bracketed, "ls\npwd"), "\x1b[200~ls\npwd\x1b[201~");
    // What is pasted can't end the paste.
    let ended = pasted(bracketed, "a\x1b[201~b");
    assert_eq!(ended, "\x1b[200~a [201~b\x1b[201~");
}

#[test]
fn the_focus_is_told_when_the_program_asked_for_that() {
    let told = |modes, gained| terminal_input::focus(&mut mirror(modes), gained).unwrap();
    assert_eq!(told("", true), b"");
    assert_eq!(told("\x1b[?1004h", true), b"\x1b[I");
    assert_eq!(told("\x1b[?1004h", false), b"\x1b[O");
}

/// Where the Terminal's View is in the tests of the mouse. It is lower than the Terminal.
const VIEW: Rect = Rect::new(10, 3, 20, 4);

/// What a mouse event at this place on the screen sends to a program that printed `modes`.
fn moused(modes: &str, kind: MouseEventKind, column: u16, row: u16) -> String {
    let event = MouseEvent {
        kind,
        column,
        row,
        modifiers: NONE,
    };
    let bytes = terminal_input::mouse(&mut mirror(modes), event, VIEW).unwrap();
    String::from_utf8(bytes).unwrap()
}

#[test]
fn mouse_events_are_encoded_for_the_tracking_that_the_program_asked_for() {
    let left = MouseButton::Left;
    let press = MouseEventKind::Down(left);
    let sgr = |tracking: &str| format!("\x1b[?{tracking}h\x1b[?1006h");
    let (clicks, drags, all) = (sgr("1000"), sgr("1002"), sgr("1003"));
    for (modes, kind, expected) in [
        ("", press, ""),
        ("\x1b[?1000h", press, "\x1b[M %#"),
        (&clicks, press, "\x1b[<0;5;3M"),
        (&clicks, MouseEventKind::Up(left), "\x1b[<0;5;3m"),
        (
            &clicks,
            MouseEventKind::Down(MouseButton::Middle),
            "\x1b[<1;5;3M",
        ),
        (
            &clicks,
            MouseEventKind::Down(MouseButton::Right),
            "\x1b[<2;5;3M",
        ),
        (&clicks, MouseEventKind::ScrollUp, "\x1b[<64;5;3M"),
        (&clicks, MouseEventKind::ScrollDown, "\x1b[<65;5;3M"),
        (&clicks, MouseEventKind::ScrollLeft, "\x1b[<66;5;3M"),
        (&clicks, MouseEventKind::ScrollRight, "\x1b[<67;5;3M"),
        (&clicks, MouseEventKind::Drag(left), ""),
        (&drags, MouseEventKind::Drag(left), "\x1b[<32;5;3M"),
        (&drags, MouseEventKind::Moved, ""),
        (&all, MouseEventKind::Moved, "\x1b[<35;5;3M"),
    ] {
        let encoded = moused(modes, kind, VIEW.x + 4, VIEW.y + 2);
        assert_eq!(encoded, expected, "{kind:?} after {modes:?}");
    }
}

#[test]
fn a_mouse_event_is_where_the_terminal_shows_that_place() {
    let modes = "\x1b[?1002h\x1b[?1006h";
    let press = MouseEventKind::Down(MouseButton::Left);
    // With the cursor in the last of its five rows, the first one is cut off.
    let scrolled = format!("{modes}\x1b[5;1H");
    assert_eq!(moused(modes, press, VIEW.x, VIEW.y), "\x1b[<0;1;1M");
    assert_eq!(moused(&scrolled, press, VIEW.x, VIEW.y), "\x1b[<0;1;2M");
    // A drag that leaves the View stops at its edge.
    let drag = MouseEventKind::Drag(MouseButton::Left);
    assert_eq!(moused(modes, drag, 0, 0), "\x1b[<32;1;1M");
    assert_eq!(moused(modes, drag, 90, 90), "\x1b[<32;20;5M");
}

#[test]
fn modifiers_go_with_a_mouse_event() {
    let event = MouseEvent {
        kind: MouseEventKind::Down(MouseButton::Left),
        column: VIEW.x,
        row: VIEW.y,
        modifiers: CTRL | ALT,
    };
    let mut mirror = mirror("\x1b[?1000h\x1b[?1006h");
    let bytes = terminal_input::mouse(&mut mirror, event, VIEW).unwrap();
    assert_eq!(bytes, b"\x1b[<24;1;1M");
}
