//! `stead secret …`: manage secrets in Steady's secret store without ever echoing values.

use std::cell::UnsafeCell;
use std::io::{self, BufRead, IsTerminal, Read, Write};
use std::mem::{self, MaybeUninit};
use std::os::fd::{AsRawFd, RawFd};
use std::ptr;
use std::sync::atomic::{AtomicI32, AtomicU8, Ordering};
use std::sync::{Mutex, MutexGuard, PoisonError};

use clap::Subcommand;
use serde_json::json;
use stead_protocol::request::{RequestBody, ResponseBody};
use stead_protocol::settings::{
    MAX_SECRET_LEN, MAX_SECRET_NAME_LEN, RESERVED_SECRET_PREFIX, SecretText,
};

use super::link::{Failure, Link, report_outcome, unexpected_response, write_line};
use super::{Cli, ExitStatus};

/// Verbs for Steady's secret store.
#[derive(Clone, Debug, PartialEq, Eq, Subcommand)]
pub enum SecretCommand {
    /// Store a secret, reading the value from stdin or a hidden TTY prompt.
    Set {
        /// Secret name (cannot be blank, contain control characters, exceed 256 bytes, or start
        /// with `steady.`).
        name: String,
    },
    /// List secret names in Steady's store.
    List,
    /// Remove a secret from Steady's store.
    Rm {
        /// Secret name to remove.
        name: String,
    },
}

/// Runs `command` against Steady's secret store over `link`.
pub(super) fn run(
    command: &SecretCommand,
    cli: &Cli,
    link: &mut Link<'_>,
    stdout: &mut impl Write,
) -> Result<ExitStatus, Failure> {
    match command {
        SecretCommand::Set { name } => {
            check_name(name)?;
            let value = read_secret_value(name)?;
            let ResponseBody::SecretSet = link.call(
                RequestBody::SecretSet {
                    name: name.clone(),
                    value,
                },
                |_| {},
            )?
            else {
                return Err(unexpected_response());
            };
            report_outcome(
                cli,
                stdout,
                &json!({ "name": name }),
                &format!("set {name}"),
            )?;
            Ok(ExitStatus::Ok)
        }
        SecretCommand::List => {
            let ResponseBody::SecretList { names } = link.call(RequestBody::SecretList, |_| {})?
            else {
                return Err(unexpected_response());
            };
            if cli.json {
                let text = serde_json::to_string(&names)
                    .map_err(|error| Failure::request(format!("can't encode JSON: {error}")))?;
                write_line(stdout, &text)?;
            } else {
                for name in &names {
                    write_line(stdout, name)?;
                }
            }
            Ok(ExitStatus::Ok)
        }
        SecretCommand::Rm { name } => {
            let ResponseBody::SecretRemoved =
                link.call(RequestBody::SecretRemove { name: name.clone() }, |_| {})?
            else {
                return Err(unexpected_response());
            };
            report_outcome(
                cli,
                stdout,
                &json!({ "name": name }),
                &format!("removed {name}"),
            )?;
            Ok(ExitStatus::Ok)
        }
    }
}

fn check_name(name: &str) -> Result<(), Failure> {
    if name.starts_with(RESERVED_SECRET_PREFIX) {
        return Err(Failure::request(format!(
            "names that start with `{RESERVED_SECRET_PREFIX}` are for Steady's own secrets"
        )));
    }
    if name.trim().is_empty()
        || name.len() > MAX_SECRET_NAME_LEN
        || name.chars().any(char::is_control)
    {
        return Err(Failure::request(format!(
            "a secret's name can't be blank, have control characters or be longer than \
             {MAX_SECRET_NAME_LEN} bytes"
        )));
    }
    Ok(())
}

fn read_secret_value(name: &str) -> Result<SecretText, Failure> {
    // Allow room for MAX_SECRET_LEN plus a trailing CRLF, plus one sentinel byte so oversized
    // input is rejected as too long rather than failing UTF-8 decoding at a cut code point.
    let limit = MAX_SECRET_LEN + 3;
    let stdin = io::stdin();
    let raw = if stdin.is_terminal() {
        // The terminal echoes input as it arrives, so echo is off before the prompt asks for it.
        let _echo = EchoGuard::disable(stdin.as_raw_fd())?;
        let mut stderr = io::stderr();
        let _ = write!(stderr, "Secret value for '{name}': ");
        let _ = stderr.flush();
        let mut line = Vec::new();
        let read = stdin.lock().take(limit as u64).read_until(b'\n', &mut line);
        drop(_echo);
        let _ = writeln!(stderr);
        let _ = stderr.flush();
        read.map_err(|error| Failure::request(format!("can't read secret value: {error}")))?;
        line
    } else {
        let mut bytes = Vec::new();
        stdin
            .lock()
            .take(limit as u64)
            .read_to_end(&mut bytes)
            .map_err(|error| Failure::request(format!("can't read secret value: {error}")))?;
        bytes
    };

    if raw.len() >= limit {
        return Err(too_long_or_empty());
    }
    let mut text = String::from_utf8(raw)
        .map_err(|_| Failure::request("the secret value is not valid UTF-8"))?;
    if text.ends_with('\n') {
        text.pop();
        if text.ends_with('\r') {
            text.pop();
        }
    }
    if text.is_empty() || text.len() > MAX_SECRET_LEN {
        return Err(too_long_or_empty());
    }
    Ok(SecretText(text))
}

fn too_long_or_empty() -> Failure {
    Failure::request(format!(
        "a secret can't be empty or longer than {MAX_SECRET_LEN} bytes"
    ))
}

/// Serializes access to the process-wide `ECHO_*` signal state (never acquired in the handler).
static ECHO_LOCK: Mutex<()> = Mutex::new(());

/// No terminal echo guard is armed and no signal handler is reading `SAVED_TERMIOS`.
const ECHO_IDLE: u8 = 0;
/// `SAVED_TERMIOS` and `ECHO_FD` are published and ready for `restore_echo_on_signal`.
const ECHO_ARMED: u8 = 1;
/// A signal handler owns `SAVED_TERMIOS` while calling `tcsetattr`.
const ECHO_RESTORING: u8 = 2;

/// Signal-safe state machine coordinating `EchoGuard` with `restore_echo_on_signal`.
static ECHO_STATE: AtomicU8 = AtomicU8::new(ECHO_IDLE);
static ECHO_FD: AtomicI32 = AtomicI32::new(-1);

struct SavedTermios(UnsafeCell<MaybeUninit<libc::termios>>);

// SAFETY: `SavedTermios` is written only under `ECHO_LOCK` while `ECHO_STATE` is `ECHO_IDLE`
// (after waiting out any `ECHO_RESTORING`), and read only by `restore_echo_on_signal` while it
// holds `ECHO_RESTORING` acquired from `ECHO_ARMED`. Both `Drop` and the `tcsetattr` failure path
// disarm back to `ECHO_IDLE` (spinning while `ECHO_RESTORING`) before releasing `ECHO_LOCK`.
unsafe impl Sync for SavedTermios {}

static SAVED_TERMIOS: SavedTermios = SavedTermios(UnsafeCell::new(MaybeUninit::uninit()));

/// Transitions `ECHO_STATE` out of `ECHO_ARMED` into `ECHO_IDLE`, spinning if a signal handler is
/// currently in `ECHO_RESTORING` so `SAVED_TERMIOS` is never reclaimed concurrently with a reader.
fn disarm_echo_state() {
    loop {
        match ECHO_STATE.compare_exchange(
            ECHO_ARMED,
            ECHO_IDLE,
            Ordering::AcqRel,
            Ordering::Acquire,
        ) {
            Ok(_) | Err(ECHO_IDLE) => return,
            Err(_) => std::hint::spin_loop(),
        }
    }
}

extern "C" fn restore_echo_on_signal(signal: libc::c_int) {
    match ECHO_STATE.compare_exchange(
        ECHO_ARMED,
        ECHO_RESTORING,
        Ordering::AcqRel,
        Ordering::Acquire,
    ) {
        Ok(_) => {
            let fd = ECHO_FD.load(Ordering::Acquire);
            if fd >= 0 {
                // SAFETY: `SAVED_TERMIOS` and `ECHO_FD` were published before `ECHO_STATE` became
                // `ECHO_ARMED` (`Release`), `ECHO_RESTORING` prevents any writer from reusing
                // `SAVED_TERMIOS` until we store `ECHO_IDLE` (`Release`), and `tcsetattr` is
                // async-signal-safe per POSIX.
                unsafe {
                    let termios = (*SAVED_TERMIOS.0.get()).as_ptr();
                    let _ = libc::tcsetattr(fd, libc::TCSANOW, termios);
                }
            }
            ECHO_STATE.store(ECHO_IDLE, Ordering::Release);
        }
        Err(ECHO_RESTORING) => {
            // Another thread holds `ECHO_RESTORING` (with both `SIGINT` and `SIGTERM` masked via
            // `sa_mask`); wait for its `tcsetattr` to finish before terminating the process.
            while ECHO_STATE.load(Ordering::Acquire) == ECHO_RESTORING {
                std::hint::spin_loop();
            }
        }
        Err(_) => {}
    }
    // SAFETY: `sigaction`, `sigemptyset`, `sigaddset`, `pthread_sigmask`, and `raise` are
    // async-signal-safe per POSIX. Restoring `SIG_DFL` and unblocking `signal` ensures `raise`
    // terminates immediately with the original signal.
    unsafe {
        let mut default: libc::sigaction = mem::zeroed();
        default.sa_sigaction = libc::SIG_DFL;
        libc::sigemptyset(&mut default.sa_mask);
        default.sa_flags = 0;
        let _ = libc::sigaction(signal, &default, ptr::null_mut());

        let mut unblock: libc::sigset_t = mem::zeroed();
        libc::sigemptyset(&mut unblock);
        libc::sigaddset(&mut unblock, signal);
        let _ = libc::pthread_sigmask(libc::SIG_UNBLOCK, &unblock, ptr::null_mut());
        libc::raise(signal);
    }
}

/// Installs `handler` for `signal` (blocking `SIGINT` and `SIGTERM` while it runs) unless the
/// current disposition is `SIG_IGN`. Returns the previous `sigaction` to restore on drop.
///
/// # Safety
/// Must be called while holding `ECHO_LOCK` and with `SAVED_TERMIOS`/`ECHO_STATE` initialized.
unsafe fn install_signal_handler(signal: libc::c_int) -> Option<libc::sigaction> {
    unsafe {
        let mut prev: libc::sigaction = mem::zeroed();
        if libc::sigaction(signal, ptr::null(), &mut prev) != 0 {
            return None;
        }
        if prev.sa_sigaction == libc::SIG_IGN {
            return None;
        }
        let mut action: libc::sigaction = mem::zeroed();
        action.sa_sigaction = restore_echo_on_signal as *const () as libc::sighandler_t;
        libc::sigemptyset(&mut action.sa_mask);
        libc::sigaddset(&mut action.sa_mask, libc::SIGINT);
        libc::sigaddset(&mut action.sa_mask, libc::SIGTERM);
        action.sa_flags = 0;
        if libc::sigaction(signal, &action, ptr::null_mut()) != 0 {
            return None;
        }
        Some(prev)
    }
}

/// Disables terminal echo on `fd` and restores the original `termios` on drop or termination
/// signal.
struct EchoGuard {
    fd: RawFd,
    original: libc::termios,
    prev_int: Option<libc::sigaction>,
    prev_term: Option<libc::sigaction>,
    _lock: MutexGuard<'static, ()>,
}

impl EchoGuard {
    fn disable(fd: RawFd) -> Result<Self, Failure> {
        let lock = ECHO_LOCK.lock().unwrap_or_else(PoisonError::into_inner);
        // SAFETY: `termios` is plain data where zeroing is valid; `tcgetattr` initializes it on
        // success, and `SAVED_TERMIOS` is written under `ECHO_LOCK` only after `ECHO_STATE` is
        // `ECHO_IDLE` and before `ECHO_ARMED` or the signal handlers are installed.
        unsafe {
            let mut original: libc::termios = mem::zeroed();
            if libc::tcgetattr(fd, &mut original) != 0 {
                return Err(Failure::request(format!(
                    "can't read terminal settings: {}",
                    io::Error::last_os_error()
                )));
            }
            while ECHO_STATE.load(Ordering::Acquire) == ECHO_RESTORING {
                std::hint::spin_loop();
            }
            (*SAVED_TERMIOS.0.get()).write(original);
            ECHO_FD.store(fd, Ordering::Release);
            ECHO_STATE.store(ECHO_ARMED, Ordering::Release);
            let prev_int = install_signal_handler(libc::SIGINT);
            let prev_term = install_signal_handler(libc::SIGTERM);

            let mut hidden = original;
            hidden.c_lflag &= !(libc::ECHO | libc::ECHONL);
            if libc::tcsetattr(fd, libc::TCSANOW, &hidden) != 0 {
                let error = io::Error::last_os_error();
                disarm_echo_state();
                if let Some(prev) = prev_int {
                    libc::sigaction(libc::SIGINT, &prev, ptr::null_mut());
                }
                if let Some(prev) = prev_term {
                    libc::sigaction(libc::SIGTERM, &prev, ptr::null_mut());
                }
                return Err(Failure::request(format!(
                    "can't disable terminal echo: {error}"
                )));
            }
            Ok(Self {
                fd,
                original,
                prev_int,
                prev_term,
                _lock: lock,
            })
        }
    }
}

impl Drop for EchoGuard {
    fn drop(&mut self) {
        // SAFETY: `self.original` and the previous signal handlers were captured under `ECHO_LOCK`
        // during `disable`. Restore `termios` before disarming `ECHO_STATE` so a signal arriving
        // mid-drop never exits with echo still disabled, and wait out any in-flight
        // `ECHO_RESTORING` handler before releasing `ECHO_LOCK`.
        unsafe {
            let _ = libc::tcsetattr(self.fd, libc::TCSANOW, &self.original);
            disarm_echo_state();
            if let Some(prev) = self.prev_int {
                libc::sigaction(libc::SIGINT, &prev, ptr::null_mut());
            }
            if let Some(prev) = self.prev_term {
                libc::sigaction(libc::SIGTERM, &prev, ptr::null_mut());
            }
        }
    }
}
