//! A command in a pseudo-terminal, as the user sees it: a terminal emulator keeps its screen,
//! and answers what it asks the terminal.

use std::fs::File;
use std::io::{self, Read, Write};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::process::CommandExt;
use std::process::{Child, Command, ExitStatus};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::{panic, ptr, thread};

use super::wait_for;

const ROWS: u16 = 24;
const COLUMNS: u16 = 80;

/// How a program asks which keyboard enhancement flags are set, and what a terminal that
/// supports them says.
const KEYBOARD_QUERY: &[u8] = b"\x1b[?u";
const KEYBOARD_REPLY: &[u8] = b"\x1b[?0u";
/// The same for what the terminal is, which every terminal answers.
const DEVICE_QUERY: &[u8] = b"\x1b[c";
const DEVICE_REPLY: &[u8] = b"\x1b[?62c";

struct Output {
    raw: Vec<u8>,
    /// How much of `raw` has been looked through for queries.
    answered: usize,
    emulator: vt100::Parser,
}

enum Terminal {
    /// Still open while the child runs, so its settings can be read live.
    Open(OwnedFd),
    /// Closed once the child has exited so the emulator sees EOF/`EIO`, with the final mode cached.
    Closed { cooked: bool },
}

/// A command that runs in a terminal of 80×24. It is killed when this is dropped.
pub struct Pty {
    child: Child,
    /// The terminal emulator's end.
    controller: File,
    terminal: Terminal,
    output: Arc<Mutex<Output>>,
    /// Kept so `wait` can wait for the emulator to drain remaining output.
    emulator: Option<thread::JoinHandle<()>>,
}

impl Pty {
    /// Starts `command` in a terminal that supports the keyboard enhancement flags, or that
    /// doesn't.
    pub fn spawn(mut command: Command, enhances_keyboard: bool) -> Self {
        let (controller, terminal) = open_pty();
        let stdio = || terminal.try_clone().unwrap();
        command
            .env("TERM", "xterm-256color")
            .env_remove("NO_COLOR")
            .stdin(stdio())
            .stdout(stdio())
            .stderr(stdio());
        // SAFETY: setsid is async-signal-safe, and touches no memory.
        unsafe {
            command.pre_exec(|| {
                // The command must not find the terminal the tests run in. Its own doesn't
                // become its controlling one either, because macOS would take that away from
                // this process too once the command exits.
                if libc::setsid() < 0 {
                    return Err(io::Error::last_os_error());
                }
                Ok(())
            });
        }
        let child = command.spawn().expect("the command starts");
        let (rows, columns) = (ROWS.try_into().unwrap(), COLUMNS.try_into().unwrap());
        let output = Arc::new(Mutex::new(Output {
            raw: Vec::new(),
            answered: 0,
            emulator: vt100::Parser::new(rows, columns, 0),
        }));
        let controller_for_pty = controller.try_clone().unwrap();
        let output_for_emulator = Arc::clone(&output);
        let emulator =
            thread::spawn(move || emulate(controller, &output_for_emulator, enhances_keyboard));
        Self {
            child,
            controller: controller_for_pty,
            terminal: Terminal::Open(terminal),
            output,
            emulator: Some(emulator),
        }
    }

    fn output(&self) -> MutexGuard<'_, Output> {
        self.output.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// What the emulator shows.
    pub fn screen(&self) -> vt100::Screen {
        self.output().emulator.screen().clone()
    }

    /// Whether the command has written `sequence` so far.
    pub fn has_written(&self, sequence: &str) -> bool {
        find(&self.output().raw, sequence.as_bytes()).is_some()
    }

    /// How many times the command has written `sequence` so far.
    pub fn times_written(&self, sequence: &str) -> usize {
        let sequence = sequence.as_bytes();
        let output = self.output();
        let windows = output.raw.windows(sequence.len());
        windows.filter(|window| *window == sequence).count()
    }

    /// Waits until the screen shows `text`.
    #[track_caller]
    pub fn wait_until_shown(&self, text: &str) {
        if wait_for(|| self.screen().contents().contains(text).then_some(())).is_none() {
            panic!("{text:?} never showed:\n{}", self.screen().contents());
        }
    }

    /// Waits until the screen no longer shows `text`.
    #[track_caller]
    pub fn wait_until_hidden(&self, text: &str) {
        if wait_for(|| (!self.screen().contents().contains(text)).then_some(())).is_none() {
            panic!("{text:?} still shows:\n{}", self.screen().contents());
        }
    }

    /// Types `keys`, as the bytes a terminal sends for them.
    pub fn send(&mut self, keys: &str) {
        self.controller.write_all(keys.as_bytes()).unwrap();
    }

    /// Whether the terminal takes whole lines and echoes them, as a shell leaves it.
    pub fn is_cooked(&self) -> bool {
        match &self.terminal {
            Terminal::Open(terminal) => is_cooked(terminal),
            Terminal::Closed { cooked } => *cooked,
        }
    }

    /// Sends `signal` to the command.
    pub fn signal(&self, signal: libc::c_int) {
        // SAFETY: `self.child.id()` is a valid PID owned by this `Pty`.
        unsafe {
            libc::kill(self.child.id() as libc::pid_t, signal);
        }
    }

    /// Sends `SIGINT` to the command.
    pub fn interrupt(&self) {
        self.signal(libc::SIGINT);
    }

    /// Waits for the command to exit and for the emulator to process all of its output.
    #[track_caller]
    pub fn wait(&mut self) -> ExitStatus {
        let status = wait_for(|| self.child.try_wait().unwrap())
            .unwrap_or_else(|| panic!("it still runs:\n{}", self.screen().contents()));
        self.drain_output();
        status
    }

    #[track_caller]
    fn drain_output(&mut self) {
        if let Terminal::Open(terminal) = &self.terminal {
            let cooked = is_cooked(terminal);
            self.terminal = Terminal::Closed { cooked };
        }
        let Some(emulator) = self.emulator.as_ref() else {
            return;
        };
        if wait_for(|| emulator.is_finished().then_some(())).is_none() {
            panic!(
                "the terminal emulator did not finish:\n{}",
                self.screen().contents()
            );
        }
        if let Some(emulator) = self.emulator.take()
            && let Err(payload) = emulator.join()
        {
            panic::resume_unwind(payload);
        }
    }
}

fn is_cooked(terminal: &OwnedFd) -> bool {
    // SAFETY: termios is plain data, for which zeroes are valid, and tcgetattr only
    // writes to it.
    let settings = unsafe {
        let mut settings: libc::termios = std::mem::zeroed();
        assert_eq!(
            libc::tcgetattr(terminal.as_raw_fd(), &mut settings),
            0,
            "{}",
            io::Error::last_os_error()
        );
        settings
    };
    settings.c_lflag & (libc::ICANON | libc::ECHO) == libc::ICANON | libc::ECHO
}

impl Drop for Pty {
    fn drop(&mut self) {
        // It fails only when the child has already exited.
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn open_pty() -> (File, OwnedFd) {
    let (mut controller, mut terminal) = (-1, -1);
    let mut size = libc::winsize {
        ws_row: ROWS,
        ws_col: COLUMNS,
        ws_xpixel: 0,
        ws_ypixel: 0,
    };
    // SAFETY: openpty writes the two descriptors, reads `size`, and accepts null for the rest.
    // On success both descriptors are open and owned by nothing else.
    unsafe {
        let opened = libc::openpty(
            &mut controller,
            &mut terminal,
            ptr::null_mut(),
            ptr::null_mut(),
            ptr::from_mut(&mut size),
        );
        assert_eq!(opened, 0, "{}", io::Error::last_os_error());
        // Neither may leak into the command, or into one another test starts.
        for end in [controller, terminal] {
            libc::fcntl(end, libc::F_SETFD, libc::FD_CLOEXEC);
        }
        (
            File::from_raw_fd(controller),
            OwnedFd::from_raw_fd(terminal),
        )
    }
}

/// Feeds the emulator with what the command writes, and answers its queries, until the
/// terminal closes.
fn emulate(mut controller: File, output: &Mutex<Output>, enhances_keyboard: bool) {
    let mut buf = [0; 4096];
    while let Ok(read @ 1..) = controller.read(&mut buf) {
        let mut output = output.lock().unwrap_or_else(PoisonError::into_inner);
        output.raw.extend_from_slice(&buf[..read]);
        output.emulator.process(&buf[..read]);
        // The device query comes after the keyboard's.
        let new = &output.raw[output.answered..];
        if let Some(at) = find(new, DEVICE_QUERY) {
            let asks_keyboard = find(&new[..at], KEYBOARD_QUERY).is_some();
            output.answered += at + DEVICE_QUERY.len();
            if asks_keyboard && enhances_keyboard {
                write_reply(&mut controller, KEYBOARD_REPLY);
            }
            write_reply(&mut controller, DEVICE_REPLY);
        }
    }
}

fn write_reply(controller: &mut File, reply: &[u8]) {
    if let Err(error) = controller.write_all(reply) {
        // The child may have exited and closed the terminal end before this query was read.
        let closed = matches!(
            error.raw_os_error(),
            Some(libc::EIO | libc::EPIPE | libc::ENXIO)
        );
        if !closed {
            panic!("failed to reply to terminal query: {error}");
        }
    }
}

fn find(bytes: &[u8], sequence: &[u8]) -> Option<usize> {
    bytes
        .windows(sequence.len())
        .position(|window| window == sequence)
}
