//! Sets the terminal up for the TUI, and puts it back however `stead` ends: with
//! [`TerminalIo`]'s drop, or with a panic hook that runs before the panic is printed.

use std::io::{self, Write};
use std::panic;
use std::sync::Once;
use std::sync::atomic::{AtomicBool, Ordering};

use ratatui::crossterm::cursor::Show;
use ratatui::crossterm::event::{
    DisableBracketedPaste, DisableFocusChange, DisableMouseCapture, EnableBracketedPaste,
    EnableFocusChange, EnableMouseCapture, KeyboardEnhancementFlags, PopKeyboardEnhancementFlags,
    PushKeyboardEnhancementFlags,
};
use ratatui::crossterm::terminal::{
    EnterAlternateScreen, LeaveAlternateScreen, disable_raw_mode, enable_raw_mode,
    supports_keyboard_enhancement,
};
use ratatui::crossterm::{execute, queue};

/// Whether the terminal is set up, and so has to be put back.
static SET_UP: AtomicBool = AtomicBool::new(false);
/// Whether the terminal was asked for enhanced keys.
static KEYS_ENHANCED: AtomicBool = AtomicBool::new(false);

/// The terminal, set up for the TUI for as long as this lives: raw mode, the alternate
/// screen, mouse capture, bracketed paste, focus reporting and, where the terminal supports
/// them, the keyboard enhancement flags.
#[derive(Debug)]
pub struct TerminalIo(());

impl TerminalIo {
    /// Sets up the terminal on standard output. If any of it fails, the terminal is put back.
    pub fn enter() -> io::Result<Self> {
        static PANIC_HOOK: Once = Once::new();
        PANIC_HOOK.call_once(|| {
            let previous = panic::take_hook();
            panic::set_hook(Box::new(move |panic| {
                restore();
                previous(panic);
            }));
        });

        SET_UP.store(true, Ordering::SeqCst);
        let terminal = Self(());
        enable_raw_mode()?;
        execute!(
            io::stdout(),
            EnterAlternateScreen,
            EnableMouseCapture,
            EnableBracketedPaste,
            EnableFocusChange,
        )?;
        // A terminal that answers no query at all holds this up for two seconds, and counts
        // as one without support.
        if supports_keyboard_enhancement().unwrap_or(false) {
            // The flags belong to the alternate screen, so they are set once it is there.
            KEYS_ENHANCED.store(true, Ordering::SeqCst);
            execute!(
                io::stdout(),
                PushKeyboardEnhancementFlags(KeyboardEnhancementFlags::DISAMBIGUATE_ESCAPE_CODES)
            )?;
        }
        Ok(terminal)
    }
}

impl Drop for TerminalIo {
    fn drop(&mut self) {
        restore();
    }
}

/// Puts the terminal back, once. There is nothing to do about a failure, and each step is
/// tried whether or not the one before it worked.
fn restore() {
    if !SET_UP.swap(false, Ordering::SeqCst) {
        return;
    }
    let mut stdout = io::stdout();
    if KEYS_ENHANCED.swap(false, Ordering::SeqCst) {
        let _ = queue!(stdout, PopKeyboardEnhancementFlags);
    }
    let _ = queue!(
        stdout,
        DisableFocusChange,
        DisableBracketedPaste,
        DisableMouseCapture,
        LeaveAlternateScreen,
        Show,
    );
    let _ = stdout.flush();
    let _ = disable_raw_mode();
}
