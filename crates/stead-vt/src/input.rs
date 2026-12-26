//! Encoding keys, mouse events, pastes and the focus the way the program asked for.

use libghostty_vt::focus;
use libghostty_vt::key::{self, OptionAsAlt};
use libghostty_vt::mode::Mode;
use libghostty_vt::mouse::{self, EncoderSize, Position};
use libghostty_vt::paste;

use crate::modes::{mouse_format, mouse_tracking};
use crate::{Emulator, Error, Key, KeyAction, Mods, MouseAction, MouseButton, MouseFormat};

/// The encoders and the events they take, kept because they are allocated by libghostty-vt.
#[derive(Debug)]
pub(crate) struct Encoders {
    key: key::Encoder<'static>,
    key_event: key::Event<'static>,
    /// Remembers the cell of the last event, to report motion only when it reaches another one.
    mouse: mouse::Encoder<'static>,
    mouse_event: mouse::Event<'static>,
}

impl Encoders {
    pub(crate) fn new() -> Result<Self, Error> {
        let mut mouse = mouse::Encoder::new()?;
        mouse.set_track_last_cell(true);
        Ok(Self {
            key: key::Encoder::new()?,
            key_event: key::Event::new()?,
            mouse,
            mouse_event: mouse::Event::new()?,
        })
    }
}

/// A key that was pressed, held or released.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct KeyEvent<'a> {
    /// What happened to the key. Only the kitty keyboard protocol reports releases.
    pub action: KeyAction,
    /// The key, by its place on a US keyboard.
    pub key: Key,
    /// The modifiers held down.
    pub mods: Mods,
    /// Those of `mods` that went into `text`, such as Shift for `A`.
    pub consumed_mods: Mods,
    /// The text the key types, without the effect of Ctrl and Alt. `None` for keys that type none,
    /// such as the arrow keys, Enter and Escape.
    pub text: Option<&'a str>,
    /// The character the key types without any modifiers.
    pub unshifted: Option<char>,
}

impl KeyEvent<'_> {
    /// A press of `key` without modifiers or text.
    #[must_use]
    pub const fn press(key: Key) -> Self {
        Self {
            action: KeyAction::Press,
            key,
            mods: Mods::empty(),
            consumed_mods: Mods::empty(),
            text: None,
            unshifted: None,
        }
    }
}

/// A mouse button that was pressed or released, a turn of the wheel, or a move of the mouse.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MouseEvent {
    /// What happened. A turn of the wheel is a press without a release.
    pub action: MouseAction,
    /// The button, or for a move the button held down. [`MouseButton::Four`] to
    /// [`MouseButton::Seven`] turn the wheel up, down, left and right.
    pub button: Option<MouseButton>,
    /// The modifiers held down.
    pub mods: Mods,
    /// The column of the screen the mouse is in, counted from 0. While a button is held it can be
    /// past the last column, as when a drag leaves the screen.
    pub column: u16,
    /// The row of the screen the mouse is in, counted from 0. It can be past the last row in the
    /// same way.
    pub row: u16,
}

impl Emulator {
    /// The bytes that tell the program about a key, in the encoding its modes ask for. Empty when
    /// there is nothing to tell, as for the release of a key without the kitty keyboard protocol.
    pub fn encode_key(&mut self, event: &KeyEvent<'_>) -> Result<Vec<u8>, Error> {
        let Encoders { key, key_event, .. } = &mut self.encoders;
        key_event
            .set_action(event.action)
            .set_key(event.key)
            .set_mods(event.mods)
            .set_consumed_mods(event.consumed_mods)
            .set_utf8(event.text)
            .set_unshifted_codepoint(event.unshifted.unwrap_or('\0'));
        let mut encoded = Vec::new();
        key.set_options_from_terminal(&self.terminal)
            // On macOS, Alt would otherwise count as the Option key that types other characters.
            // The outer terminal has decided that already.
            .set_macos_option_as_alt(OptionAsAlt::True)
            .encode_to_vec(key_event, &mut encoded)?;
        Ok(encoded)
    }

    /// The bytes that tell the program about a mouse event, in the encoding its modes ask for.
    /// Empty when the program didn't ask for such events, or when the mouse moved within a cell.
    ///
    /// A program that asked for pixels (mode 1016) gets cells, as if each were one pixel.
    pub fn encode_mouse(&mut self, event: &MouseEvent) -> Result<Vec<u8>, Error> {
        let Encoders {
            mouse, mouse_event, ..
        } = &mut self.encoders;
        mouse_event
            .set_action(event.action)
            .set_button(event.button)
            .set_mods(event.mods)
            // The middle of the cell.
            .set_position(Position {
                x: f32::from(event.column) + 0.5,
                y: f32::from(event.row) + 0.5,
            });
        let format = match mouse_format(&self.terminal)? {
            // With cells of one pixel it writes the same, but it also reports moves within a cell
            // and places past the edge.
            MouseFormat::SgrPixels => MouseFormat::Sgr,
            format => format,
        };
        let mut encoded = Vec::new();
        mouse
            .set_tracking_mode(mouse_tracking(&self.terminal)?)
            .set_format(format)
            .set_any_button_pressed(event.button.is_some() && event.action != MouseAction::Release)
            .set_size(EncoderSize {
                screen_width: self.terminal.cols()?.into(),
                screen_height: self.terminal.rows()?.into(),
                cell_width: 1,
                cell_height: 1,
                ..EncoderSize::default()
            })?
            .encode_to_vec(mouse_event, &mut encoded)?;
        Ok(encoded)
    }

    /// The bytes that paste `text`, marked as a paste if the program asked for that. Otherwise each
    /// line feed becomes the carriage return that Enter types.
    ///
    /// Control characters that would press a key or end the paste early become spaces.
    pub fn encode_paste(&self, text: &str) -> Result<Vec<u8>, Error> {
        /// What marks the start and the end.
        const MARKS: usize = "\x1b[200~\x1b[201~".len();

        let mut text = text.as_bytes().to_vec();
        let mut encoded = vec![0; text.len() + MARKS];
        let is_marked = self.terminal.mode(Mode::BRACKETED_PASTE)?;
        let length = paste::encode(&mut text, is_marked, &mut encoded)?;
        encoded.truncate(length);
        Ok(encoded)
    }

    /// The bytes that tell the program that it has gained the focus, or lost it. Empty when it
    /// didn't ask for that.
    pub fn encode_focus(&self, gained: bool) -> Result<Vec<u8>, Error> {
        if !self.terminal.mode(Mode::FOCUS_EVENT)? {
            return Ok(Vec::new());
        }
        let event = if gained {
            focus::Event::Gained
        } else {
            focus::Event::Lost
        };
        let mut encoded = vec![0; "\x1b[I".len()];
        let length = event.encode(&mut encoded)?;
        encoded.truncate(length);
        Ok(encoded)
    }
}
