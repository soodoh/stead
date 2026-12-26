//! One key press, as bindings name it: `A-J`, `C-Space`, `S-Tab`, `F1`.

use std::fmt;
use std::str::FromStr;

use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

/// The keys that have a name rather than a character.
const NAMED: &[(&str, KeyCode)] = &[
    ("Space", KeyCode::Char(' ')),
    ("Enter", KeyCode::Enter),
    ("Esc", KeyCode::Esc),
    ("Tab", KeyCode::Tab),
    ("Backspace", KeyCode::Backspace),
    ("Delete", KeyCode::Delete),
    ("Insert", KeyCode::Insert),
    ("Left", KeyCode::Left),
    ("Down", KeyCode::Down),
    ("Up", KeyCode::Up),
    ("Right", KeyCode::Right),
    ("Home", KeyCode::Home),
    ("End", KeyCode::End),
    ("PageUp", KeyCode::PageUp),
    ("PageDown", KeyCode::PageDown),
];

const MODIFIERS: &[(&str, KeyModifiers)] = &[
    ("C-", KeyModifiers::CONTROL),
    ("A-", KeyModifiers::ALT),
    ("S-", KeyModifiers::SHIFT),
];

/// The character of a chord with Ctrl alone. crossterm reads the bytes of C-\ C-] C-^ C-_ as C-4 to
/// C-7, which send the same.
pub(crate) fn control_character(typed: char) -> char {
    match typed {
        '4' => '\\',
        '5' => ']',
        '6' => '^',
        '7' => '_',
        typed => typed,
    }
}

/// A key press in the one form that every way terminals report it comes down to.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Key {
    code: KeyCode,
    modifiers: KeyModifiers,
}

impl Key {
    fn new(code: KeyCode, mut modifiers: KeyModifiers) -> Self {
        let code = match code {
            KeyCode::BackTab => {
                modifiers |= KeyModifiers::SHIFT;
                KeyCode::Tab
            }
            KeyCode::Char(typed) if modifiers == KeyModifiers::CONTROL => {
                KeyCode::Char(control_character(typed))
            }
            KeyCode::Char(typed) if modifiers.contains(KeyModifiers::SHIFT) => {
                let mut upper = typed.to_uppercase();
                let upper = upper.next().filter(|_| upper.next().is_none());
                let letter = upper.filter(|it| *it != typed || typed.is_uppercase());
                // Shift is part of a letter. A terminal with enhanced keys still reports A-J as `j`
                // with Alt and Shift. It reports A-! as `1` with both, and only the keyboard layout
                // tells that this is `!`, so Shift stays there to keep it from being A-1.
                if letter.is_some() || modifiers == KeyModifiers::SHIFT {
                    modifiers.remove(KeyModifiers::SHIFT);
                }
                KeyCode::Char(letter.unwrap_or(typed))
            }
            code => code,
        };
        Self { code, modifiers }
    }

    /// `character` with Alt held.
    pub(super) fn alt(character: char) -> Self {
        Self::new(KeyCode::Char(character), KeyModifiers::ALT)
    }

    /// The character it types, if no modifier makes a chord of it.
    pub(super) fn typed(self) -> Option<char> {
        match self.code {
            KeyCode::Char(typed) if self.modifiers.is_empty() => Some(typed),
            _ => None,
        }
    }

    /// The event of pressing it.
    pub(super) fn event(self) -> KeyEvent {
        KeyEvent::new(self.code, self.modifiers)
    }
}

impl From<KeyEvent> for Key {
    fn from(event: KeyEvent) -> Self {
        Self::new(event.code, event.modifiers)
    }
}

impl fmt::Display for Key {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        for (prefix, modifier) in MODIFIERS {
            if self.modifiers.contains(*modifier) {
                f.write_str(prefix)?;
            }
        }
        match (NAMED.iter().find(|(_, code)| *code == self.code), self.code) {
            (Some((name, _)), _) => f.write_str(name),
            (None, KeyCode::Char(character)) => write!(f, "{character}"),
            (None, KeyCode::F(number)) => write!(f, "F{number}"),
            (None, code) => write!(f, "{code}"),
        }
    }
}

impl FromStr for Key {
    /// What is wrong with it.
    type Err = String;

    fn from_str(text: &str) -> Result<Self, String> {
        let mut rest = text;
        let mut modifiers = KeyModifiers::NONE;
        while let Some((after, modifier)) = MODIFIERS
            .iter()
            .find_map(|(prefix, modifier)| Some((rest.strip_prefix(prefix)?, *modifier)))
        {
            rest = after;
            modifiers |= modifier;
        }

        let mut characters = rest.chars();
        let code = if let Some((_, code)) = NAMED.iter().find(|(name, _)| *name == rest) {
            *code
        } else if let (Some(character), None) = (characters.next(), characters.next()) {
            KeyCode::Char(character)
        } else if let Some(number @ 1..=24) = rest
            .strip_prefix('F')
            .and_then(|number| number.parse().ok())
        {
            KeyCode::F(number)
        } else {
            return Err(format!("`{text}` is not a key"));
        };
        if matches!(code, KeyCode::Char(_)) && modifiers.contains(KeyModifiers::SHIFT) {
            return Err(format!(
                "`{text}` has S- on a character; write the character that Shift gives, such as `J`"
            ));
        }
        Ok(Self::new(code, modifiers))
    }
}
