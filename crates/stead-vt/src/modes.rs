//! Reading the modes that a program set and a client has to act on.

use libghostty_vt::Terminal;
use libghostty_vt::mode::Mode;
use libghostty_vt::mouse::{Action, Button, Encoder, EncoderSize, Event, Position};
use libghostty_vt::screen::Screen;

use crate::{Emulator, Error, KittyKeyFlags, MouseFormat, MouseTracking};

/// The modes a program set that change what a client sends to the program or draws.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Modes {
    /// Whether the program is on the alternate screen, as full-screen programs are.
    pub alternate_screen: bool,
    /// Which mouse events the program wants. When several are set, the last one counts.
    pub mouse_tracking: MouseTracking,
    /// How the program wants mouse events encoded. When several are set, the last one counts.
    pub mouse_format: MouseFormat,
    /// Whether the wheel sends arrow keys on the alternate screen, unless the program tracks the
    /// mouse (mode 1007). On until a program turns it off.
    pub alternate_scroll: bool,
    /// Whether the program wants pasted text marked as such (mode 2004).
    pub bracketed_paste: bool,
    /// Whether the program wants to know when it gains and loses focus (mode 1004).
    pub focus_reporting: bool,
    /// Whether the cursor keys send their application sequences (mode 1).
    pub application_cursor: bool,
    /// Whether the program asked for the keypad's application sequences (mode 66). It gets them only
    /// once it has also turned off mode 1035, which [`Emulator::encode_key`] takes into account.
    pub application_keypad: bool,
    /// The kitty keyboard protocol's flags, empty while the program doesn't use it.
    pub kitty_keyboard: KittyKeyFlags,
}

impl Emulator {
    /// The modes as they are now.
    pub fn modes(&self) -> Result<Modes, Error> {
        let terminal = &self.terminal;
        Ok(Modes {
            alternate_screen: terminal.active_screen()? == Screen::Alternate,
            mouse_tracking: mouse_tracking(terminal)?,
            mouse_format: mouse_format(terminal)?,
            alternate_scroll: terminal.mode(Mode::ALT_SCROLL)?,
            bracketed_paste: terminal.mode(Mode::BRACKETED_PASTE)?,
            focus_reporting: terminal.mode(Mode::FOCUS_EVENT)?,
            application_cursor: terminal.mode(Mode::DECCKM)?,
            application_keypad: terminal.mode(Mode::KEYPAD_KEYS)?,
            kitty_keyboard: terminal.kitty_keyboard_flags()?,
        })
    }
}

/// The modes that turn mouse tracking on.
pub(crate) const MOUSE_TRACKING_MODES: [(Mode, MouseTracking); 4] = [
    (Mode::X10_MOUSE, MouseTracking::X10),
    (Mode::NORMAL_MOUSE, MouseTracking::Normal),
    (Mode::BUTTON_MOUSE, MouseTracking::Button),
    (Mode::ANY_MOUSE, MouseTracking::Any),
];

/// The modes that choose another mouse format than the default, X10's.
pub(crate) const MOUSE_FORMAT_MODES: [(Mode, MouseFormat); 4] = [
    (Mode::UTF8_MOUSE, MouseFormat::Utf8),
    (Mode::SGR_MOUSE, MouseFormat::Sgr),
    (Mode::URXVT_MOUSE, MouseFormat::Urxvt),
    (Mode::SGR_PIXELS_MOUSE, MouseFormat::SgrPixels),
];

/// The mouse tracking in effect.
pub(crate) fn mouse_tracking(terminal: &Terminal<'_>) -> Result<MouseTracking, Error> {
    let in_effect = mouse_mode_in_effect(
        terminal,
        MOUSE_TRACKING_MODES,
        |encoder, tracking| {
            encoder.set_tracking_mode(tracking);
        },
        |encoder| {
            encoder.set_format(MouseFormat::Sgr);
        },
    )?;
    Ok(in_effect.unwrap_or(MouseTracking::None))
}

/// The mouse format in effect.
pub(crate) fn mouse_format(terminal: &Terminal<'_>) -> Result<MouseFormat, Error> {
    let in_effect = mouse_mode_in_effect(
        terminal,
        MOUSE_FORMAT_MODES,
        |encoder, format| {
            encoder.set_format(format);
        },
        |encoder| {
            encoder.set_tracking_mode(MouseTracking::Any);
        },
    )?;
    Ok(in_effect.unwrap_or(MouseFormat::X10))
}

/// The one of `modes` that is in effect, or `None` when none is.
///
/// Several can be set, and then the one set last wins. Turning any of them off, even one that is off
/// already, leaves none in effect. The terminal doesn't tell which one is, but a mouse encoder can
/// copy it. `set` gives an encoder one of them to compare with, and `fix_rest` makes the encoders
/// alike otherwise.
fn mouse_mode_in_effect<T: Copy>(
    terminal: &Terminal<'_>,
    modes: [(Mode, T); 4],
    set: impl Fn(&mut Encoder<'_>, T),
    fix_rest: impl Fn(&mut Encoder<'_>),
) -> Result<Option<T>, Error> {
    let mut any_on = false;
    for (mode, _) in modes {
        any_on |= terminal.mode(mode)?;
    }
    if !any_on {
        return Ok(None);
    }
    let in_effect = mouse_reports(|encoder| {
        encoder.set_options_from_terminal(terminal);
        fix_rest(encoder);
    })?;
    for (_, value) in modes {
        let reports = mouse_reports(|encoder| {
            set(encoder, value);
            fix_rest(encoder);
        })?;
        if reports == in_effect {
            return Ok(Some(value));
        }
    }
    Ok(None)
}

/// What a mouse encoder set up by `configure` writes for events that tell every tracking mode apart,
/// at a position that tells every format apart.
fn mouse_reports(configure: impl FnOnce(&mut Encoder<'_>)) -> Result<Vec<u8>, Error> {
    let mut encoder = Encoder::new()?;
    configure(&mut encoder);
    // Columns past 95 differ between X10 and UTF-8, and cells of two pixels between SGR's formats.
    encoder.set_size(EncoderSize {
        screen_width: 400,
        screen_height: 400,
        cell_width: 2,
        cell_height: 2,
        ..EncoderSize::default()
    })?;
    let mut event = Event::new()?;
    event.set_position(Position { x: 300.0, y: 300.0 });
    let mut reports = Vec::new();
    for (action, button) in [
        (Action::Press, Some(Button::Left)),
        (Action::Release, Some(Button::Left)),
        (Action::Motion, Some(Button::Left)),
        (Action::Motion, None),
    ] {
        event.set_action(action).set_button(button);
        encoder.encode_to_vec(&event, &mut reports)?;
    }
    Ok(reports)
}
