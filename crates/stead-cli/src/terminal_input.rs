//! What the program in a Terminal gets for the user's keys, pastes, mouse events and changes of the
//! focus.
//!
//! `stead-vt` encodes them for the modes of the Terminal's [`Mirror`], as Ghostty would. This turns
//! what crossterm reports of the outer terminal into what that takes. crossterm tells which
//! character a key typed, but not which key it was, so for that a US keyboard is assumed. It only
//! matters to a program that asks for keys rather than text.

use ratatui::crossterm::event::{
    KeyCode, KeyEvent, KeyEventKind, KeyEventState, KeyModifiers, MouseButton, MouseEvent,
    MouseEventKind,
};
use ratatui::layout::Rect;
use stead_vt::{Error, Key, KeyAction, Mods, MouseAction};

use crate::keymap::control_character;
use crate::render::terminal::Mirror;

/// The keys of a US keyboard that type a character other than a letter: what each types alone and
/// with Shift.
const SYMBOLS: [(char, char, Key); 22] = [
    (' ', ' ', Key::Space),
    ('`', '~', Key::Backquote),
    ('1', '!', Key::Digit1),
    ('2', '@', Key::Digit2),
    ('3', '#', Key::Digit3),
    ('4', '$', Key::Digit4),
    ('5', '%', Key::Digit5),
    ('6', '^', Key::Digit6),
    ('7', '&', Key::Digit7),
    ('8', '*', Key::Digit8),
    ('9', '(', Key::Digit9),
    ('0', ')', Key::Digit0),
    ('-', '_', Key::Minus),
    ('=', '+', Key::Equal),
    ('[', '{', Key::BracketLeft),
    (']', '}', Key::BracketRight),
    ('\\', '|', Key::Backslash),
    (';', ':', Key::Semicolon),
    ('\'', '"', Key::Quote),
    (',', '<', Key::Comma),
    ('.', '>', Key::Period),
    ('/', '?', Key::Slash),
];

const LETTERS: [Key; 26] = [
    Key::A,
    Key::B,
    Key::C,
    Key::D,
    Key::E,
    Key::F,
    Key::G,
    Key::H,
    Key::I,
    Key::J,
    Key::K,
    Key::L,
    Key::M,
    Key::N,
    Key::O,
    Key::P,
    Key::Q,
    Key::R,
    Key::S,
    Key::T,
    Key::U,
    Key::V,
    Key::W,
    Key::X,
    Key::Y,
    Key::Z,
];

const FUNCTION_KEYS: [Key; 25] = [
    Key::F1,
    Key::F2,
    Key::F3,
    Key::F4,
    Key::F5,
    Key::F6,
    Key::F7,
    Key::F8,
    Key::F9,
    Key::F10,
    Key::F11,
    Key::F12,
    Key::F13,
    Key::F14,
    Key::F15,
    Key::F16,
    Key::F17,
    Key::F18,
    Key::F19,
    Key::F20,
    Key::F21,
    Key::F22,
    Key::F23,
    Key::F24,
    Key::F25,
];

/// The key that was pressed when crossterm reports `event`. Unless the outer terminal has enhanced
/// keys, crossterm takes `C-\`, `C-]`, `C-^` and `C-_` for chords with a digit.
pub fn pressed(event: KeyEvent, has_enhanced_keys: bool) -> KeyEvent {
    let is_byte = event.modifiers.difference(KeyModifiers::ALT) == KeyModifiers::CONTROL;
    match event.code {
        KeyCode::Char(typed) if is_byte && !has_enhanced_keys => KeyEvent {
            code: KeyCode::Char(control_character(typed)),
            ..event
        },
        _ => event,
    }
}

/// The bytes for a key. Empty for one that the program can't be told of.
pub fn key(mirror: &mut Mirror, event: KeyEvent) -> Result<Vec<u8>, Error> {
    // The encoder doesn't know these, and would leave a key that the user didn't press.
    let unknown = KeyModifiers::HYPER | KeyModifiers::META;
    if event.modifiers.intersects(unknown) {
        return Ok(Vec::new());
    }
    let mut mods = mods(event.modifiers);
    for (state, lock) in [
        (KeyEventState::CAPS_LOCK, Mods::CAPS_LOCK),
        (KeyEventState::NUM_LOCK, Mods::NUM_LOCK),
    ] {
        mods.set(lock, event.state.contains(state));
    }
    let action = match event.kind {
        KeyEventKind::Press => KeyAction::Press,
        KeyEventKind::Repeat => KeyAction::Repeat,
        KeyEventKind::Release => KeyAction::Release,
    };
    let is_on_keypad = event.state.contains(KeyEventState::KEYPAD);
    let mut text = [0; 4];
    let encoded = match event.code {
        KeyCode::Char(typed) if is_on_keypad => stead_vt::KeyEvent {
            action,
            mods,
            text: Some(typed.encode_utf8(&mut text)),
            ..stead_vt::KeyEvent::press(keypad_character(typed))
        },
        KeyCode::Char(typed) => {
            let character = Character::typed(typed, mods);
            stead_vt::KeyEvent {
                action,
                key: character.key,
                mods: mods | character.shift,
                consumed_mods: character.shift,
                text: Some(character.text.encode_utf8(&mut text)),
                unshifted: Some(character.unshifted),
            }
        }
        code => {
            let named = if is_on_keypad {
                keypad_key(code)
            } else {
                named_key(code)
            };
            let Some(key) = named else {
                return Ok(Vec::new());
            };
            stead_vt::KeyEvent {
                action,
                mods: mods | shift(code == KeyCode::BackTab),
                ..stead_vt::KeyEvent::press(key)
            }
        }
    };
    mirror.emulator().encode_key(&encoded)
}

/// The bytes that paste `text`, in brackets if the program asked for that.
pub fn paste(mirror: &mut Mirror, text: &str) -> Result<Vec<u8>, Error> {
    mirror.emulator().encode_paste(text)
}

/// The bytes that say whether the Terminal has gained the focus or lost it. Empty for a program
/// that didn't ask.
pub fn focus(mirror: &mut Mirror, gained: bool) -> Result<Vec<u8>, Error> {
    mirror.emulator().encode_focus(gained)
}

/// The bytes for a mouse event on the outer terminal's screen, where the Terminal's View has
/// `area`. Empty for a program that didn't ask for such events.
pub fn mouse(mirror: &mut Mirror, event: MouseEvent, area: Rect) -> Result<Vec<u8>, Error> {
    let pressed = |button| (MouseAction::Press, Some(button));
    let (action, button) = match event.kind {
        MouseEventKind::Down(button) => pressed(mouse_button(button)),
        MouseEventKind::Up(button) => (MouseAction::Release, Some(mouse_button(button))),
        MouseEventKind::Drag(button) => (MouseAction::Motion, Some(mouse_button(button))),
        MouseEventKind::Moved => (MouseAction::Motion, None),
        MouseEventKind::ScrollUp => pressed(stead_vt::MouseButton::Four),
        MouseEventKind::ScrollDown => pressed(stead_vt::MouseButton::Five),
        MouseEventKind::ScrollLeft => pressed(stead_vt::MouseButton::Six),
        MouseEventKind::ScrollRight => pressed(stead_vt::MouseButton::Seven),
    };
    let row = event.row.saturating_sub(area.y);
    let encoded = stead_vt::MouseEvent {
        action,
        button,
        mods: mods(event.modifiers),
        column: event.column.saturating_sub(area.x),
        row: row.saturating_add(mirror.first_row(area.height)),
    };
    mirror.emulator().encode_mouse(&encoded)
}

fn mods(modifiers: KeyModifiers) -> Mods {
    let known = [
        (KeyModifiers::SHIFT, Mods::SHIFT),
        (KeyModifiers::CONTROL, Mods::CTRL),
        (KeyModifiers::ALT, Mods::ALT),
        (KeyModifiers::SUPER, Mods::SUPER),
    ];
    let held = known
        .into_iter()
        .filter(|(modifier, _)| modifiers.contains(*modifier));
    held.map(|(_, held)| held).fold(Mods::empty(), Mods::union)
}

fn mouse_button(button: MouseButton) -> stead_vt::MouseButton {
    match button {
        MouseButton::Left => stead_vt::MouseButton::Left,
        MouseButton::Right => stead_vt::MouseButton::Right,
        MouseButton::Middle => stead_vt::MouseButton::Middle,
    }
}

/// A key that types a character.
struct Character {
    key: Key,
    /// What it types without any modifiers.
    unshifted: char,
    /// What it types with those that are held, except for Ctrl and Alt.
    text: char,
    /// Shift, if it takes that to type this rather than what the key types without it. Also for any
    /// capital, since crossterm adds Shift to each, even to one without a small letter.
    shift: Mods,
}

impl Character {
    /// The key that typed this. With Ctrl or Alt held, an outer terminal with enhanced keys reports
    /// what the key types without Shift, and any other what it types with it.
    fn typed(typed: char, mods: Mods) -> Self {
        let has_shift = mods.contains(Mods::SHIFT);
        let symbol = SYMBOLS
            .iter()
            .find(|(plain, shifted, _)| [*plain, *shifted].contains(&typed));
        if let Some(&(plain, shifted, key)) = symbol {
            let is_shifted = has_shift || typed != plain;
            return Self {
                key,
                unshifted: plain,
                text: if is_shifted { shifted } else { plain },
                shift: shift(is_shifted && plain != shifted),
            };
        }
        let lower = single(typed.to_lowercase()).unwrap_or(typed);
        let upper = single(typed.to_uppercase()).unwrap_or(typed);
        let is_shifted = has_shift || typed != lower;
        let is_upper = is_shifted != mods.contains(Mods::CAPS_LOCK);
        let text = match typed {
            // Neither: the `Lj` that is one character, which also has an `LJ` and an `lj`.
            title if title != lower && title != upper => title,
            _ if is_upper => upper,
            _ => lower,
        };
        let at = u32::from(lower).checked_sub(u32::from('a'));
        let letter = at.and_then(|at| LETTERS.get(usize::try_from(at).ok()?));
        Self {
            key: letter.copied().unwrap_or(Key::Unidentified),
            unshifted: lower,
            text,
            shift: shift(is_shifted && (lower != upper || typed.is_uppercase())),
        }
    }
}

fn shift(is_held: bool) -> Mods {
    if is_held { Mods::SHIFT } else { Mods::empty() }
}

/// The character, if there is only one.
fn single(mut characters: impl Iterator<Item = char>) -> Option<char> {
    let first = characters.next()?;
    characters.next().is_none().then_some(first)
}

/// The key of the keypad that types this.
fn keypad_character(typed: char) -> Key {
    match typed {
        '0' => Key::Numpad0,
        '1' => Key::Numpad1,
        '2' => Key::Numpad2,
        '3' => Key::Numpad3,
        '4' => Key::Numpad4,
        '5' => Key::Numpad5,
        '6' => Key::Numpad6,
        '7' => Key::Numpad7,
        '8' => Key::Numpad8,
        '9' => Key::Numpad9,
        '.' => Key::NumpadDecimal,
        '/' => Key::NumpadDivide,
        '*' => Key::NumpadMultiply,
        '-' => Key::NumpadSubtract,
        '+' => Key::NumpadAdd,
        '=' => Key::NumpadEqual,
        ',' => Key::NumpadSeparator,
        _ => Key::Unidentified,
    }
}

/// A key of the keypad that types nothing.
fn keypad_key(code: KeyCode) -> Option<Key> {
    Some(match code {
        KeyCode::Enter => Key::NumpadEnter,
        KeyCode::Up => Key::NumpadUp,
        KeyCode::Down => Key::NumpadDown,
        KeyCode::Left => Key::NumpadLeft,
        KeyCode::Right => Key::NumpadRight,
        KeyCode::Home => Key::NumpadHome,
        KeyCode::End => Key::NumpadEnd,
        KeyCode::PageUp => Key::NumpadPageUp,
        KeyCode::PageDown => Key::NumpadPageDown,
        KeyCode::Insert => Key::NumpadInsert,
        KeyCode::Delete => Key::NumpadDelete,
        KeyCode::KeypadBegin => Key::NumpadBegin,
        code => return named_key(code),
    })
}

/// A key that types nothing, unless the encoder doesn't know it.
fn named_key(code: KeyCode) -> Option<Key> {
    Some(match code {
        KeyCode::Backspace => Key::Backspace,
        KeyCode::Enter => Key::Enter,
        KeyCode::Left => Key::ArrowLeft,
        KeyCode::Right => Key::ArrowRight,
        KeyCode::Up => Key::ArrowUp,
        KeyCode::Down => Key::ArrowDown,
        KeyCode::Home => Key::Home,
        KeyCode::End => Key::End,
        KeyCode::PageUp => Key::PageUp,
        KeyCode::PageDown => Key::PageDown,
        KeyCode::Tab | KeyCode::BackTab => Key::Tab,
        KeyCode::Delete => Key::Delete,
        KeyCode::Insert => Key::Insert,
        KeyCode::F(number) => {
            let at = usize::from(number).checked_sub(1)?;
            *FUNCTION_KEYS.get(at)?
        }
        KeyCode::Esc => Key::Escape,
        KeyCode::PrintScreen => Key::PrintScreen,
        KeyCode::ScrollLock => Key::ScrollLock,
        KeyCode::Pause => Key::Pause,
        KeyCode::Menu => Key::ContextMenu,
        KeyCode::KeypadBegin => Key::NumpadBegin,
        // Ghostty tells no program of the media keys. Caps Lock, Num Lock and the modifiers alone
        // are only reported by an outer terminal that is asked for every key, which `stead`
        // doesn't.
        _ => return None,
    })
}
