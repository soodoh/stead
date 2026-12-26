//! Sets the terminal up for the TUI, and puts it back however `stead` ends: with
//! [`TerminalIo`]'s drop, or with a panic hook that runs before the panic is printed.
//!
//! What the terminal reports of its colours arrives between the user's keys, and crossterm can't
//! read it: a change of its colour scheme would have it wait for the rest of a sequence that is
//! complete, with the whole TUI. So while the terminal is set up, standard input is a
//! pseudo-terminal of `stead`'s own. A thread reads the terminal, keeps its reports, and writes the
//! rest there for crossterm.

use std::fs::File;
use std::io::{self, ErrorKind, IsTerminal, Read, Write};
use std::mem::MaybeUninit;
use std::os::fd::{AsFd, AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::net::UnixStream;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Mutex, Once, OnceLock, PoisonError};
use std::{panic, ptr, thread};

use ratatui::crossterm::cursor::{SetCursorStyle, Show};
use ratatui::crossterm::event::{
    DisableBracketedPaste, DisableFocusChange, DisableMouseCapture, EnableBracketedPaste,
    EnableFocusChange, EnableMouseCapture, KeyboardEnhancementFlags, PopKeyboardEnhancementFlags,
    PushKeyboardEnhancementFlags,
};
use ratatui::crossterm::style::Print;
use ratatui::crossterm::terminal::{
    EnterAlternateScreen, LeaveAlternateScreen, disable_raw_mode, enable_raw_mode,
    supports_keyboard_enhancement,
};
use ratatui::crossterm::{execute, queue};

use crate::outer_palette::{Filter, Report};

/// Has the terminal report when its colour scheme changes (mode 2031), and ends that.
const REPORT_SCHEME: Print<&str> = Print("\x1b[?2031h");
const REPORT_NO_SCHEME: Print<&str> = Print("\x1b[?2031l");

/// Whether the terminal is set up, and so has to be put back.
static SET_UP: AtomicBool = AtomicBool::new(false);
/// Whether the terminal was asked for enhanced keys.
static KEYS_ENHANCED: AtomicBool = AtomicBool::new(false);
/// Whether the cursor may have another shape than the user's.
static CURSOR_SHAPED: AtomicBool = AtomicBool::new(false);
/// Standard input as it was, while something else is there.
static INPUT: Mutex<Option<Interposed>> = Mutex::new(None);

/// The terminal, set up for the TUI for as long as this lives: raw mode, the alternate
/// screen, mouse capture, bracketed paste, reporting of the focus and of the colour scheme and,
/// where the terminal supports them, the keyboard enhancement flags.
#[derive(Debug)]
pub struct TerminalIo {
    reports: Receiver<Report>,
}

impl TerminalIo {
    /// Sets up the terminal on standard input and output. If any of it fails, the terminal is put
    /// back.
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
        let (sender, reports) = mpsc::channel();
        let terminal = Self { reports };
        enable_raw_mode()?;
        // Before crossterm first reads.
        interpose(sender)?;
        execute!(
            io::stdout(),
            EnterAlternateScreen,
            EnableMouseCapture,
            EnableBracketedPaste,
            EnableFocusChange,
            REPORT_SCHEME,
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

    /// What the terminal says of its colours. It is disconnected once the terminal is gone.
    pub fn reports(&self) -> &Receiver<Report> {
        &self.reports
    }

    /// Whether the terminal reports enhanced keys.
    pub fn has_enhanced_keys(&self) -> bool {
        KEYS_ENHANCED.load(Ordering::SeqCst)
    }

    /// Gives the cursor this shape.
    pub fn set_cursor_style(&self, style: SetCursorStyle) -> io::Result<()> {
        CURSOR_SHAPED.store(true, Ordering::SeqCst);
        execute!(io::stdout(), style)
    }
}

/// The terminal's own input, whose place the pseudo-terminal has.
struct Interposed {
    terminal: File,
    /// Ends the thread that reads the terminal when it is dropped.
    _reading: UnixStream,
}

/// Puts `stead`'s own pseudo-terminal in the place of standard input, and has a thread write to it
/// what the user types.
fn interpose(reports: Sender<Report>) -> io::Result<()> {
    /// The two ends. They stay for as long as `stead` runs, because crossterm keeps the one it
    /// has first read from.
    static OWN: OnceLock<(File, OwnedFd)> = OnceLock::new();

    let stdin = io::stdin();
    if !stdin.is_terminal() {
        return Err(io::Error::other("standard input is not a terminal"));
    }
    let terminal = File::from(stdin.as_fd().try_clone_to_owned()?);
    let (controller, own) = match OWN.get() {
        Some(own) => own,
        None => {
            let own = open_pty(&terminal)?;
            OWN.get_or_init(|| own)
        }
    };
    let keys = controller.try_clone()?;
    let source = terminal.try_clone()?;
    let (reading, ended) = UnixStream::pair()?;
    // SAFETY: both descriptors are open. tcflush drops what an earlier TUI hasn't read.
    unsafe {
        libc::tcflush(own.as_raw_fd(), libc::TCIFLUSH);
        if libc::dup2(own.as_raw_fd(), libc::STDIN_FILENO) < 0 {
            return Err(io::Error::last_os_error());
        }
    }
    *INPUT.lock().unwrap_or_else(PoisonError::into_inner) = Some(Interposed {
        terminal,
        _reading: reading,
    });
    thread::Builder::new()
        .name("stead-input".to_owned())
        .spawn(move || {
            // Without the terminal there is nothing more to read, and the TUI hears of it from
            // `reports`, which ends with this thread.
            let _ = pass_on(source, keys, &ended, &reports);
        })?;
    Ok(())
}

/// A pseudo-terminal with the settings of `like`.
fn open_pty(like: &File) -> io::Result<(File, OwnedFd)> {
    let (mut controller, mut own) = (-1, -1);
    let mut settings = MaybeUninit::<libc::termios>::uninit();
    // SAFETY: tcgetattr fills `settings` when it succeeds. openpty then only reads them, writes the
    // two descriptors, and accepts null for the rest. On success both descriptors are open and
    // owned by nothing else.
    unsafe {
        if libc::tcgetattr(like.as_raw_fd(), settings.as_mut_ptr()) != 0
            || libc::openpty(
                &mut controller,
                &mut own,
                ptr::null_mut(),
                settings.as_mut_ptr(),
                ptr::null_mut(),
            ) != 0
        {
            return Err(io::Error::last_os_error());
        }
        for end in [controller, own] {
            libc::fcntl(end, libc::F_SETFD, libc::FD_CLOEXEC);
        }
        Ok((File::from_raw_fd(controller), OwnedFd::from_raw_fd(own)))
    }
}

/// Writes what is read from `terminal` to `keys`, without its reports, until `ended` is hung up.
fn pass_on(
    mut terminal: File,
    mut keys: File,
    ended: &UnixStream,
    reports: &Sender<Report>,
) -> io::Result<()> {
    let mut filter = Filter::default();
    let mut buffer = [0; 4096];
    loop {
        let timeout = filter.patience().map_or(-1, |it| it.as_millis() as i32);
        let mut sources = [ended.as_raw_fd(), terminal.as_raw_fd()].map(|fd| libc::pollfd {
            fd,
            events: libc::POLLIN,
            revents: 0,
        });
        // SAFETY: `sources` is an array of that many descriptors, which are open.
        let ready = unsafe { libc::poll(sources.as_mut_ptr(), sources.len() as _, timeout) };
        if ready < 0 {
            let error = io::Error::last_os_error();
            if error.kind() == ErrorKind::Interrupted {
                continue;
            }
            return Err(error);
        }
        // From here on, the terminal's input is for whatever comes after `stead`.
        if sources[0].revents != 0 {
            return Ok(());
        }
        let input = if ready == 0 {
            filter.give_up(KEYS_ENHANCED.load(Ordering::SeqCst))
        } else {
            let length = match terminal.read(&mut buffer) {
                Ok(0) => return Ok(()),
                Err(error) if error.kind() == ErrorKind::Interrupted => continue,
                length => length?,
            };
            let mut found = Vec::new();
            let input = filter.split(&buffer[..length], &mut found);
            for report in found {
                // The TUI may have ended meanwhile.
                let _ = reports.send(report);
            }
            input
        };
        keys.write_all(&input)?;
    }
}

/// Puts standard input back.
fn withdraw() {
    let input = INPUT.lock().unwrap_or_else(PoisonError::into_inner).take();
    if let Some(input) = input {
        // SAFETY: both descriptors are open.
        unsafe { libc::dup2(input.terminal.as_raw_fd(), libc::STDIN_FILENO) };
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
    // First, since crossterm looks there for the terminal whose settings it restores.
    withdraw();
    let mut stdout = io::stdout();
    if CURSOR_SHAPED.swap(false, Ordering::SeqCst) {
        let _ = queue!(stdout, SetCursorStyle::DefaultUserShape);
    }
    if KEYS_ENHANCED.swap(false, Ordering::SeqCst) {
        let _ = queue!(stdout, PopKeyboardEnhancementFlags);
    }
    let _ = queue!(
        stdout,
        REPORT_NO_SCHEME,
        DisableFocusChange,
        DisableBracketedPaste,
        DisableMouseCapture,
        LeaveAlternateScreen,
        Show,
    );
    let _ = stdout.flush();
    let _ = disable_raw_mode();
}
