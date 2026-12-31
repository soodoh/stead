//! Clean shutdown (`steady stop [--all]`, `SIGTERM`, `SIGINT`), connection closing with
//! [`CloseReason::StoppedOnRequest`], and `SIGHUP -> SIGTERM -> SIGKILL` holder teardown.

use std::collections::BTreeSet;
use std::fs;
use std::io::{self, ErrorKind, Read, Write};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicI32, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use stead_holder::client::{ClientError, HolderClient};
use stead_holder::protocol::{HolderMessage, PROTOCOL_VERSION, Signal};
use stead_holder::spool::{Record, Seq};
use stead_protocol::codec::{Frame, length_prefixed};
use stead_protocol::handshake::{Auth, Capabilities, ClientKind, Hello, PROTOCOL_MAJOR};
use stead_protocol::request::{Outcome, Request, RequestBody, Response, ResponseBody};
use stead_protocol::terminal::{TerminalEndReason, TerminalId, TerminalState};
use stead_protocol::thread_log::ThreadId;
use stead_protocol::{CloseReason, ControlFrame, Timestamp};

use crate::build;
use crate::database::holders::{self, Holder, HolderOwner, HolderState};
use crate::database::{
    self, Database, harness_sessions, projects as db_projects, terminals as db_terminals, threads,
};
use crate::diagnostics::holders::{holder_sockets, is_socket};
use crate::harnesses;
use crate::listener::peer_pid;
use crate::lock::{InstanceLock, LockError};
use crate::paths::Paths;
use crate::profile::{self, Profiles};
use crate::random;
use crate::settings;
use crate::settings::files::SettingsFiles;

/// How long to wait for open sessions to flush `ControlFrame::Close` and finish before
/// force-closing any remaining sockets.
pub const CLOSE_GRACE: Duration = Duration::from_secs(2);

/// How long to wait after sending `SIGHUP` before escalating to `SIGTERM`.
const HUP_GRACE: Duration = Duration::from_secs(2);
/// How long to wait after sending `SIGTERM` before escalating to `SIGKILL`.
const TERM_GRACE: Duration = Duration::from_secs(2);
/// How long to wait after sending `SIGKILL` before falling back to direct OS teardown.
const KILL_GRACE: Duration = Duration::from_secs(3);
/// How long to wait for a holder to close its socket after its `Record::Exit` is acknowledged.
const EXIT_DRAIN_GRACE: Duration = Duration::from_secs(1);
/// How long `steady stop` waits for Steady to answer the stop request.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(15);
/// How long `steady stop` waits for Steady to finish shutting down and release its lock.
const EXIT_TIMEOUT: Duration = Duration::from_secs(30);
/// How long `steady stop` retries connecting when `steady.lock` is held by a starting Steady.
const STARTUP_WAIT: Duration = Duration::from_secs(5);
const POLL_INTERVAL: Duration = Duration::from_millis(20);

/// Set by the `SIGTERM`/`SIGINT` signal handler in `steady serve`.
static SIGNAL_STOPPED: AtomicBool = AtomicBool::new(false);
/// Non-blocking pipe write fd written to by the signal handler to wake `listener::serve`.
/// Reset to `-1` by [`SignalGuard::drop`] before the pipe is closed.
static SIGNAL_WAKE_FD: AtomicI32 = AtomicI32::new(-1);

#[cfg(target_os = "linux")]
unsafe fn errno_ptr() -> *mut libc::c_int {
    // SAFETY: `__errno_location` returns the current thread's `errno` address and is
    // async-signal-safe.
    unsafe { libc::__errno_location() }
}

#[cfg(target_os = "macos")]
unsafe fn errno_ptr() -> *mut libc::c_int {
    // SAFETY: `__error` returns the current thread's `errno` address and is async-signal-safe.
    unsafe { libc::__error() }
}

extern "C" fn handle_stop_signal(_sig: libc::c_int) {
    SIGNAL_STOPPED.store(true, Ordering::SeqCst);
    let fd = SIGNAL_WAKE_FD.load(Ordering::Acquire);
    if fd >= 0 {
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        // SAFETY: `errno_ptr()` returns a valid, aligned thread-local `c_int` pointer.
        let saved_errno = unsafe { *errno_ptr() };
        let byte: u8 = 1;
        // SAFETY: `write(2)` is async-signal-safe; `fd` is a non-blocking pipe write end kept
        // open until after `SignalGuard` clears `SIGNAL_WAKE_FD` and restores handlers.
        let _ = unsafe { libc::write(fd, (&raw const byte).cast(), 1) };
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        // SAFETY: restores the interrupted thread's `errno` per POSIX `signal-safety(7)`.
        unsafe {
            *errno_ptr() = saved_errno;
        }
    }
}

/// How Steady is shutting down.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StopMode {
    /// Unrequested stop (such as dropping an in-process test Steady): closes sockets without
    /// sending [`CloseReason::StoppedOnRequest`] and leaves holders running.
    Abort,
    /// Requested stop (`steady stop [--all]`, `steady service uninstall`, `SIGTERM`, or `SIGINT`):
    /// closes every client connection with [`CloseReason::StoppedOnRequest`], and stops all
    /// holders when `all` is `true`.
    Requested {
        /// Whether to stop every running holder too.
        all: bool,
    },
}

/// Coordinates shutting down Steady's accept loop, closing client sessions, and stopping holders.
pub struct Shutdown {
    mode: Mutex<Option<StopMode>>,
    tracks_signals: bool,
    wake_rx: OwnedFd,
    wake_tx: OwnedFd,
}

impl Shutdown {
    /// A shutdown controller for an in-process Steady (does not install process signal handlers).
    pub fn new() -> io::Result<Self> {
        Self::with_signal_tracking(false)
    }

    /// A shutdown controller for `steady serve` that observes process `SIGTERM`/`SIGINT` signals.
    pub fn new_for_serve() -> io::Result<Self> {
        Self::with_signal_tracking(true)
    }

    fn with_signal_tracking(tracks_signals: bool) -> io::Result<Self> {
        let (wake_rx, wake_tx) = nonblocking_cloexec_pipe()?;
        Ok(Self {
            mode: Mutex::new(None),
            tracks_signals,
            wake_rx,
            wake_tx,
        })
    }

    /// Installs `SIGTERM` and `SIGINT` handlers that wake this shutdown controller.
    ///
    /// The returned [`SignalGuard`] holds a clone of `self`, so `Drop` always restores the
    /// previous handlers and clears `SIGNAL_WAKE_FD` before `wake_tx` can be closed.
    pub fn install_signals(self: &Arc<Self>) -> io::Result<SignalGuard> {
        SIGNAL_STOPPED.store(false, Ordering::SeqCst);
        SIGNAL_WAKE_FD.store(self.wake_tx.as_raw_fd(), Ordering::Release);
        let prev_term = match install_handler(libc::SIGTERM) {
            Ok(prev) => prev,
            Err(error) => {
                SIGNAL_WAKE_FD.store(-1, Ordering::Release);
                SIGNAL_STOPPED.store(false, Ordering::SeqCst);
                return Err(error);
            }
        };
        let prev_int = match install_handler(libc::SIGINT) {
            Ok(prev) => prev,
            Err(error) => {
                SIGNAL_WAKE_FD.store(-1, Ordering::Release);
                let _ = restore_handler(libc::SIGTERM, &prev_term);
                SIGNAL_STOPPED.store(false, Ordering::SeqCst);
                return Err(error);
            }
        };
        Ok(SignalGuard {
            prev_term,
            prev_int,
            _shutdown: Arc::clone(self),
        })
    }

    /// Triggers an unrequested stop (no `stopped_on_request` frame, holders stay running).
    pub fn abort(&self) {
        let mut mode = self.mode.lock().unwrap_or_else(PoisonError::into_inner);
        if mode.is_none() {
            *mode = Some(StopMode::Abort);
        }
        drop(mode);
        self.wake();
    }

    /// Triggers a requested stop (`CloseReason::StoppedOnRequest`). Calling with `all = true`
    /// upgrades an in-flight stop so holders are stopped too.
    pub fn request(&self, all: bool) {
        let mut mode = self.mode.lock().unwrap_or_else(PoisonError::into_inner);
        *mode = match *mode {
            Some(StopMode::Requested { all: prev }) => {
                Some(StopMode::Requested { all: prev || all })
            }
            _ => Some(StopMode::Requested { all }),
        };
        drop(mode);
        self.wake();
    }

    /// Current shutdown mode, if stopping.
    pub fn mode(&self) -> Option<StopMode> {
        let mode = *self.mode.lock().unwrap_or_else(PoisonError::into_inner);
        if self.tracks_signals && SIGNAL_STOPPED.load(Ordering::SeqCst) {
            return match mode {
                Some(StopMode::Requested { all }) => Some(StopMode::Requested { all }),
                _ => Some(StopMode::Requested { all: false }),
            };
        }
        mode
    }

    /// Whether Steady has been asked to stop.
    pub fn is_stopping(&self) -> bool {
        self.mode().is_some()
    }

    /// The [`CloseReason`] to send to connected clients before closing, if this is a requested stop.
    pub fn close_reason(&self) -> Option<CloseReason> {
        match self.mode() {
            Some(StopMode::Requested { .. }) => Some(CloseReason::StoppedOnRequest),
            Some(StopMode::Abort) | None => None,
        }
    }

    /// Whether Steady should stop all holders before exiting (`steady stop --all`).
    pub fn stop_all(&self) -> bool {
        matches!(self.mode(), Some(StopMode::Requested { all: true }))
    }

    /// Read end of the wakeup pipe, polled alongside the Unix listener socket.
    pub fn wake_fd(&self) -> RawFd {
        self.wake_rx.as_raw_fd()
    }

    fn wake(&self) {
        let byte: u8 = 1;
        // SAFETY: `wake_tx` is a live non-blocking pipe write end owned by `self`.
        let _ = unsafe { libc::write(self.wake_tx.as_raw_fd(), (&raw const byte).cast(), 1) };
    }
}

/// Restores `SIGTERM` and `SIGINT` handlers when dropped, before releasing its reference to
/// [`Shutdown`] (so `wake_tx` stays open while the signal handler can still run).
pub struct SignalGuard {
    prev_term: libc::sigaction,
    prev_int: libc::sigaction,
    _shutdown: Arc<Shutdown>,
}

impl Drop for SignalGuard {
    fn drop(&mut self) {
        SIGNAL_WAKE_FD.store(-1, Ordering::Release);
        let _ = restore_handler(libc::SIGTERM, &self.prev_term);
        let _ = restore_handler(libc::SIGINT, &self.prev_int);
        SIGNAL_STOPPED.store(false, Ordering::SeqCst);
    }
}

fn install_handler(signal: libc::c_int) -> io::Result<libc::sigaction> {
    // SAFETY: zero-initialized `sigaction` is valid; we populate `sa_sigaction`, `sa_flags`, and
    // initialize `sa_mask` via `sigemptyset`.
    unsafe {
        let mut action: libc::sigaction = std::mem::zeroed();
        action.sa_sigaction = handle_stop_signal as *const () as usize;
        action.sa_flags = libc::SA_RESTART;
        libc::sigemptyset(&raw mut action.sa_mask);
        let mut previous: libc::sigaction = std::mem::zeroed();
        if libc::sigaction(signal, &raw const action, &raw mut previous) != 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(previous)
    }
}

fn restore_handler(signal: libc::c_int, previous: &libc::sigaction) -> io::Result<()> {
    // SAFETY: `previous` was returned by `libc::sigaction`.
    let rc = unsafe { libc::sigaction(signal, previous, std::ptr::null_mut()) };
    if rc != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

fn nonblocking_cloexec_pipe() -> io::Result<(OwnedFd, OwnedFd)> {
    let mut fds = [-1_i32; 2];
    // SAFETY: `fds` has room for 2 file descriptors.
    if unsafe { libc::pipe(fds.as_mut_ptr()) } != 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: both descriptors were just returned by `pipe(2)`.
    let rx = unsafe { OwnedFd::from_raw_fd(fds[0]) };
    let tx = unsafe { OwnedFd::from_raw_fd(fds[1]) };
    for fd in [rx.as_raw_fd(), tx.as_raw_fd()] {
        set_fd_flags(fd)?;
    }
    Ok((rx, tx))
}

fn set_fd_flags(fd: RawFd) -> io::Result<()> {
    // SAFETY: `fd` is a valid open file descriptor.
    unsafe {
        let fd_flags = libc::fcntl(fd, libc::F_GETFD);
        if fd_flags == -1 || libc::fcntl(fd, libc::F_SETFD, fd_flags | libc::FD_CLOEXEC) == -1 {
            return Err(io::Error::last_os_error());
        }
        let fl_flags = libc::fcntl(fd, libc::F_GETFL);
        if fl_flags == -1 || libc::fcntl(fd, libc::F_SETFL, fl_flags | libc::O_NONBLOCK) == -1 {
            return Err(io::Error::last_os_error());
        }
    }
    Ok(())
}

/// What `steady stop` did.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StopOutcome {
    /// Steady (and/or leftover holders with `--all`) was stopped.
    Stopped,
    /// Steady was not running (and with `--all`, no running holders were found).
    NotRunning,
}

/// Stops the Steady at `paths`, without starting one.
///
/// When `all` is `false`, Steady exits cleanly and leaves every holder running. When `all` is
/// `true`, Steady also stops every holder (`SIGHUP -> SIGTERM -> SIGKILL`) and marks owned
/// objects ended: stopped by user. Waits until Steady has exited and released its lock.
///
/// Reuses the single probed Unix socket connection. If the running Steady is of a different build
/// (for example after upgrading a symlinked install), stops it via `SIGTERM` to its verified
/// peer PID instead of sending `hello` (which would otherwise trigger an in-place `execve`
/// upgrade or `build_mismatch` refusal).
pub fn stop(paths: &Paths, all: bool) -> Result<StopOutcome, String> {
    let socket = paths.socket();
    let Some(mut stream) = connect_running_steady(paths, &socket) else {
        if all {
            return stop_offline_holders(paths);
        }
        return Ok(StopOutcome::NotRunning);
    };
    let steady_pid = peer_pid(&stream).ok();
    let acknowledged_all = match send_stop_over_socket(&mut stream, all)? {
        SocketStop::Stopping { all_handled } => all_handled,
        SocketStop::AlreadyClosing => false,
        SocketStop::BuildMismatch => {
            drop(stream);
            signal_steady_term(steady_pid)?;
            false
        }
    };

    wait_until_stopped(paths, steady_pid)?;
    if all && !acknowledged_all {
        // Either we stopped a mismatched-build Steady via `SIGTERM`, or we raced with a plain
        // stop/`SIGTERM` that didn't stop holders; finish `--all` offline under the lock.
        let _ = stop_offline_holders(paths)?;
    }
    Ok(StopOutcome::Stopped)
}

enum SocketStop {
    Stopping { all_handled: bool },
    AlreadyClosing,
    BuildMismatch,
}

fn send_stop_over_socket(stream: &mut UnixStream, all: bool) -> Result<SocketStop, String> {
    let deadline = Instant::now() + REQUEST_TIMEOUT;
    let mut decoder = length_prefixed::Decoder::new();
    let own_build = build::current();

    // 1. Read `server_hello` first so a build mismatch never triggers `execve` or a refusal.
    let server_hello = match read_control_frame(stream, &mut decoder, deadline)? {
        Some(ControlFrame::ServerHello(hello)) => hello,
        Some(ControlFrame::Close {
            reason: CloseReason::StoppedOnRequest,
        })
        | None => return Ok(SocketStop::AlreadyClosing),
        Some(other) => {
            return Err(format!(
                "Steady sent unexpected initial frame during stop: {other:?}"
            ));
        }
    };
    if server_hello.protocol_major != PROTOCOL_MAJOR || server_hello.build != own_build {
        return Ok(SocketStop::BuildMismatch);
    }

    // 2. Complete local handshake.
    write_control_frame(
        stream,
        &ControlFrame::Hello(Hello {
            protocol_major: PROTOCOL_MAJOR,
            build: own_build,
            capabilities: Capabilities::new(),
            client_kind: ClientKind::Other,
            auth: Auth::Local,
        }),
        deadline,
    )?;
    match read_control_frame(stream, &mut decoder, deadline)? {
        Some(ControlFrame::Welcome { .. }) => {}
        Some(ControlFrame::Close {
            reason: CloseReason::StoppedOnRequest,
        })
        | None => return Ok(SocketStop::AlreadyClosing),
        Some(ControlFrame::Rejected { reason }) => {
            return Err(format!("Steady refused the stop connection: {reason:?}"));
        }
        Some(other) => {
            return Err(format!(
                "Steady sent unexpected handshake frame during stop: {other:?}"
            ));
        }
    }

    // 3. Send `steady_stop` with a fresh UUIDv7 `client_request_id` and wait for confirmation.
    let client_request_id = random::uuid_v7(system_time())
        .map_err(|error| format!("cannot generate request id: {error}"))?;
    write_control_frame(
        stream,
        &ControlFrame::Request(Request {
            id: 1,
            client_request_id: Some(client_request_id),
            body: RequestBody::SteadyStop { all },
        }),
        deadline,
    )?;

    loop {
        match read_control_frame(stream, &mut decoder, deadline)? {
            Some(ControlFrame::Response(Response { id: 1, outcome })) => match outcome {
                Outcome::Result(ResponseBody::SteadyStopping) => {
                    return Ok(SocketStop::Stopping { all_handled: all });
                }
                Outcome::Result(other) => {
                    return Err(format!("Steady answered stop with {other:?}"));
                }
                Outcome::Error(error) => return Err(error.message),
            },
            Some(ControlFrame::Close {
                reason: CloseReason::StoppedOnRequest,
            })
            | None => return Ok(SocketStop::AlreadyClosing),
            Some(_) => {}
        }
    }
}

fn write_control_frame(
    stream: &mut UnixStream,
    frame: &ControlFrame,
    deadline: Instant,
) -> Result<(), String> {
    let encoded = length_prefixed::encode(&Frame::Control(frame.clone()))
        .map_err(|error| format!("cannot encode stop frame: {error}"))?;
    let left = deadline.saturating_duration_since(Instant::now());
    if left.is_zero() {
        return Err("Steady did not answer the stop request in time".to_owned());
    }
    set_write_timeout(stream, left)
        .map_err(|error| format!("cannot set stop write timeout: {error}"))?;
    stream
        .write_all(&encoded)
        .map_err(|error| format!("cannot send stop frame to Steady: {error}"))
}

fn read_control_frame(
    stream: &mut UnixStream,
    decoder: &mut length_prefixed::Decoder,
    deadline: Instant,
) -> Result<Option<ControlFrame>, String> {
    let mut buf = [0_u8; 4096];
    loop {
        match decoder.next_frame() {
            Ok(Some(Frame::Control(frame))) => return Ok(Some(frame)),
            Ok(Some(Frame::Stream { .. })) => continue,
            Ok(None) => {}
            Err(error) => return Err(format!("Steady sent a malformed frame: {error}")),
        }
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return Err("Steady did not answer the stop request in time".to_owned());
        }
        set_read_timeout(stream, left)
            .map_err(|error| format!("cannot set stop read timeout: {error}"))?;
        match stream.read(&mut buf) {
            Ok(0) => return Ok(None),
            Ok(n) => decoder.push(&buf[..n]),
            Err(error) if error.kind() == ErrorKind::Interrupted => continue,
            Err(error) if matches!(error.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => {
                return Err("Steady did not answer the stop request in time".to_owned());
            }
            Err(error)
                if matches!(
                    error.kind(),
                    ErrorKind::ConnectionReset | ErrorKind::BrokenPipe
                ) =>
            {
                return Ok(None);
            }
            Err(error) => return Err(format!("cannot read Steady's stop response: {error}")),
        }
    }
}

/// Sets `stream`'s read timeout, ignoring macOS's `EINVAL` once the peer has closed the socket
/// while unread bytes remain buffered.
fn set_read_timeout(stream: &UnixStream, timeout: Duration) -> io::Result<()> {
    #[expect(
        clippy::disallowed_methods,
        reason = "ignores macOS closed-socket EINVAL while propagating zero-duration and other errors"
    )]
    match stream.set_read_timeout(Some(timeout)) {
        Err(error) if error.raw_os_error() == Some(libc::EINVAL) => Ok(()),
        result => result,
    }
}

/// Sets `stream`'s write timeout, ignoring macOS's `EINVAL` once the peer has closed the socket.
fn set_write_timeout(stream: &UnixStream, timeout: Duration) -> io::Result<()> {
    #[expect(
        clippy::disallowed_methods,
        reason = "ignores macOS closed-socket EINVAL while propagating zero-duration and other errors"
    )]
    match stream.set_write_timeout(Some(timeout)) {
        Err(error) if error.raw_os_error() == Some(libc::EINVAL) => Ok(()),
        result => result,
    }
}

fn signal_steady_term(steady_pid: Option<libc::pid_t>) -> Result<(), String> {
    let Some(pid) = steady_pid.filter(|&pid| pid > 1) else {
        return Err(
            "cannot stop a Steady of another build because its peer PID is unavailable".to_owned(),
        );
    };
    // SAFETY: `pid > 1`, obtained from Unix socket peer credentials of the running Steady.
    if unsafe { libc::kill(pid, libc::SIGTERM) } == 0 {
        return Ok(());
    }
    let error = io::Error::last_os_error();
    if error.raw_os_error() == Some(libc::ESRCH) {
        return Ok(());
    }
    Err(format!(
        "cannot send SIGTERM to Steady (pid {pid}): {error}"
    ))
}

/// Connects to a running Steady, retrying briefly if `steady.lock` is held while Steady is still
/// starting up.
fn connect_running_steady(paths: &Paths, socket: &Path) -> Option<UnixStream> {
    if let Ok(stream) = UnixStream::connect(socket) {
        return Some(stream);
    }
    let lock_path = paths.lock();
    if !lock_path.exists() {
        return None;
    }
    let deadline = Instant::now() + STARTUP_WAIT;
    while Instant::now() < deadline {
        match InstanceLock::acquire(&lock_path) {
            Ok(lock) => {
                drop(lock);
                return None;
            }
            Err(LockError::AlreadyRunning) => {
                if let Ok(stream) = UnixStream::connect(socket) {
                    return Some(stream);
                }
                thread::sleep(POLL_INTERVAL);
            }
            Err(LockError::Io(_)) => return None,
        }
    }
    UnixStream::connect(socket).ok()
}

/// Waits until Steady releases its single-instance lock and (when its PID is known) exits.
fn wait_until_stopped(paths: &Paths, steady_pid: Option<libc::pid_t>) -> Result<(), String> {
    let lock_path = paths.lock();
    let deadline = Instant::now() + EXIT_TIMEOUT;
    let mut lock_released = !lock_path.exists();
    while !lock_released && Instant::now() < deadline {
        match InstanceLock::acquire(&lock_path) {
            Ok(lock) => {
                drop(lock);
                lock_released = true;
            }
            Err(LockError::AlreadyRunning) => thread::sleep(POLL_INTERVAL),
            Err(LockError::Io(error)) if error.kind() == ErrorKind::NotFound => {
                lock_released = true;
            }
            Err(LockError::Io(error)) => {
                return Err(format!("cannot check Steady's lock: {error}"));
            }
        }
    }
    if !lock_released {
        return Err("Steady did not finish stopping in time".to_owned());
    }
    let own_pid = libc::pid_t::try_from(std::process::id()).ok();
    if let Some(pid) = steady_pid.filter(|&pid| Some(pid) != own_pid) {
        let pid_deadline = Instant::now() + Duration::from_secs(1);
        while process_alive(pid) && Instant::now() < pid_deadline {
            thread::sleep(POLL_INTERVAL);
        }
    }
    Ok(())
}

/// Stops any holders that remain when Steady is not running (`steady stop --all` offline).
fn stop_offline_holders(paths: &Paths) -> Result<StopOutcome, String> {
    let orphan_sockets = holder_sockets(paths);
    let db_exists = paths.database().is_file();
    if orphan_sockets.is_empty() && !db_exists {
        return Ok(StopOutcome::NotRunning);
    }
    let lock_path = paths.lock();
    let _lock = if lock_path.parent().is_some_and(Path::is_dir) {
        match InstanceLock::acquire(&lock_path) {
            Ok(lock) => Some(lock),
            Err(LockError::AlreadyRunning) => {
                return Err("Steady started while stopping holders".to_owned());
            }
            Err(LockError::Io(error)) => {
                return Err(format!("cannot take Steady's lock: {error}"));
            }
        }
    } else {
        None
    };

    if !db_exists {
        stop_targets(
            orphan_sockets
                .into_values()
                .map(|socket| HolderTarget {
                    socket,
                    spool: None,
                })
                .collect(),
        );
        return Ok(StopOutcome::Stopped);
    }

    let now = system_time();
    let database = Database::open(
        &paths.database(),
        &paths.progress_note(),
        database::MIGRATIONS,
        now,
        |_| {},
    )
    .map_err(|error| format!("cannot open Steady's database: {error}"))?;
    let has_work = !orphan_sockets.is_empty()
        || database
            .read(|conn| {
                let open_holders = holders::all(conn)?
                    .into_iter()
                    .any(|holder| !holder.state.is_over() || holder.paths.socket.exists());
                let running_terminals = db_terminals::all(conn)?
                    .into_iter()
                    .any(|terminal| matches!(terminal.state, TerminalState::Running));
                Ok(open_holders || running_terminals)
            })
            .map_err(|error| format!("cannot read Steady's database: {error}"))?;
    if !has_work {
        return Ok(StopOutcome::NotRunning);
    }
    let profiles = load_profiles_offline(paths, &database);
    stop_all_holders(paths, &database, profiles, now)
        .map_err(|error| format!("cannot stop holders: {error}"))?;
    Ok(StopOutcome::Stopped)
}

fn load_profiles_offline(paths: &Paths, database: &Database) -> Profiles {
    let files = Arc::new(SettingsFiles::new(
        paths.settings(),
        paths.secrets(),
        settings::registry(),
    ));
    if let Ok(project_paths) = database.read(db_projects::paths) {
        files.set_projects(project_paths);
    }
    let loaded = files
        .text()
        .ok()
        .and_then(|(_, text)| files.load(&text).ok())
        .unwrap_or_else(|| files.load("").expect("empty steady.toml uses defaults"));
    Profiles::from_settings(Arc::new(loaded), files, profile::process_variables())
}

/// Stops every running holder (Thread Harness, Terminal, one-shot, and orphan) with
/// `SIGHUP -> SIGTERM -> SIGKILL` and marks owned objects ended: stopped by user in `database`.
///
/// Must be called after all Steady monitors, Harness runners, and Terminal runners have stopped
/// so nothing races holder shutdown or spawns new holders, while `database` and `InstanceLock`
/// are still held.
pub fn stop_all_holders(
    paths: &Paths,
    database: &Database,
    profiles: Profiles,
    now: Timestamp,
) -> io::Result<()> {
    let mut sockets = holder_sockets(paths);
    let recorded = database.read(holders::all).map_err(io::Error::other)?;
    let mut targets = Vec::new();
    for holder in &recorded {
        sockets.remove(holder.id.as_str());
        if !holder.state.is_over() || is_socket(&holder.paths.socket) {
            targets.push(HolderTarget {
                socket: holder.paths.socket.clone(),
                spool: Some(holder.paths.spool.clone()),
            });
        }
    }
    for socket in sockets.into_values() {
        targets.push(HolderTarget {
            socket,
            spool: None,
        });
    }
    stop_targets(targets);

    mark_owned_objects_stopped(database, recorded, profiles, now).map_err(io::Error::other)
}

struct HolderTarget {
    socket: PathBuf,
    spool: Option<PathBuf>,
}

fn stop_targets(targets: Vec<HolderTarget>) {
    if targets.is_empty() {
        return;
    }
    thread::scope(|scope| {
        for target in targets {
            scope.spawn(move || {
                stop_one_holder(&target.socket, target.spool.as_deref());
            });
        }
    });
}

/// Signals one holder's child with `SIGHUP -> SIGTERM -> SIGKILL`, waits for it to exit and
/// acknowledges its exit record so the holder exits cleanly, falling back to direct OS signals
/// for incompatible or unresponsive holders.
fn stop_one_holder(socket: &Path, spool: Option<&Path>) {
    match HolderClient::connect(socket) {
        Ok(mut client) if client.protocol_version() == PROTOCOL_VERSION => {
            if stop_via_holder_client(&mut client) {
                drop(client);
                cleanup_dead_holder_files(socket, spool);
                return;
            }
            client.close();
            stop_holder_os(socket, spool);
        }
        Err(ClientError::Io(error))
            if matches!(
                error.kind(),
                ErrorKind::NotFound | ErrorKind::ConnectionRefused
            ) =>
        {
            cleanup_dead_holder_files(socket, spool);
        }
        _ => {
            stop_holder_os(socket, spool);
        }
    }
}

/// Drives `SIGHUP -> SIGTERM -> SIGKILL` over holder protocol v1. Returns `true` when the holder
/// exited cleanly.
fn stop_via_holder_client(client: &mut HolderClient) -> bool {
    if client.read_from(Seq::default()).is_err() {
        return false;
    }
    let mut last_cursor = Seq::default();
    for (signal, grace) in [
        (Signal::Hangup, HUP_GRACE),
        (Signal::Terminate, TERM_GRACE),
        (Signal::Kill, KILL_GRACE),
    ] {
        if client.signal(signal).is_err() {
            return false;
        }
        let deadline = Instant::now() + grace;
        while let Some(left) = deadline.checked_duration_since(Instant::now()) {
            if left.is_zero() {
                break;
            }
            match client.next_message_timeout(left) {
                Ok(Some(HolderMessage::Record(record))) => {
                    if matches!(record.record, Record::Exit { .. }) {
                        let _ = client.acknowledge(record.seq);
                        drain_until_closed(client);
                        return true;
                    }
                }
                Ok(Some(HolderMessage::CursorOutOfRange { acknowledged, .. })) => {
                    if acknowledged > last_cursor {
                        last_cursor = acknowledged;
                        if client.read_from(acknowledged).is_err() {
                            return false;
                        }
                    }
                }
                Ok(Some(_)) => {}
                Ok(None) => return true,
                Err(ClientError::TimedOut) => break,
                Err(_) => return false,
            }
        }
    }
    false
}

fn drain_until_closed(client: &mut HolderClient) {
    let deadline = Instant::now() + EXIT_DRAIN_GRACE;
    while let Some(left) = deadline.checked_duration_since(Instant::now()) {
        if left.is_zero() {
            break;
        }
        match client.next_message_timeout(left) {
            Ok(Some(_)) => {}
            Ok(None) | Err(_) => break,
        }
    }
}

/// Fallback when a holder speaks an incompatible version or fails to respond over its protocol:
/// escalates `SIGHUP -> SIGTERM -> SIGKILL` to the holder's child process groups, then kills the
/// holder itself and cleans up its socket/spool files.
fn stop_holder_os(socket: &Path, spool: Option<&Path>) {
    let Ok(stream) = UnixStream::connect(socket) else {
        cleanup_dead_holder_files(socket, spool);
        return;
    };
    let Ok(holder_pid) = peer_pid(&stream) else {
        return;
    };
    drop(stream);
    if holder_pid <= 1 {
        return;
    }
    let children = crate::harnesses::incompatible::children(holder_pid).unwrap_or_default();
    if !children.is_empty() {
        for (signal, grace) in [
            (libc::SIGHUP, HUP_GRACE),
            (libc::SIGTERM, TERM_GRACE),
            (libc::SIGKILL, KILL_GRACE),
        ] {
            for &child in &children {
                if child > 1 {
                    signal_pgrp_or_pid(child, signal);
                }
            }
            let deadline = Instant::now() + grace;
            while Instant::now() < deadline {
                if children.iter().all(|&child| !process_alive(child)) {
                    break;
                }
                thread::sleep(POLL_INTERVAL);
            }
            if children.iter().all(|&child| !process_alive(child)) {
                break;
            }
        }
    }
    // SAFETY: `holder_pid > 1`, verified via peer credentials on the holder's socket.
    unsafe {
        let _ = libc::kill(holder_pid, libc::SIGKILL);
    }
    let deadline = Instant::now() + Duration::from_secs(2);
    while process_alive(holder_pid) && Instant::now() < deadline {
        thread::sleep(POLL_INTERVAL);
    }
    cleanup_dead_holder_files(socket, spool);
}

fn signal_pgrp_or_pid(pid: libc::pid_t, signal: libc::c_int) {
    // SAFETY: `pid > 1`, plain POSIX `kill(2)`.
    unsafe {
        if libc::kill(-pid, signal) == -1
            && io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH)
        {
            let _ = libc::kill(pid, signal);
        }
    }
}

fn process_alive(pid: libc::pid_t) -> bool {
    if pid <= 1 {
        return false;
    }
    // SAFETY: `kill(pid, 0)` probes liveness without sending a signal.
    let alive = unsafe { libc::kill(pid, 0) } == 0
        || io::Error::last_os_error().raw_os_error() == Some(libc::EPERM);
    alive && !is_zombie(pid)
}

#[cfg(target_os = "linux")]
fn is_zombie(pid: libc::pid_t) -> bool {
    fs::read_to_string(format!("/proc/{pid}/stat"))
        .ok()
        .is_some_and(|stat| parse_linux_proc_stat_is_zombie(&stat))
}

#[cfg(any(target_os = "linux", test))]
fn parse_linux_proc_stat_is_zombie(stat: &str) -> bool {
    let Some(rparen) = stat.rfind(')') else {
        return false;
    };
    let state = stat[rparen + 1..].trim_start().as_bytes().first().copied();
    matches!(state, Some(b'Z' | b'X' | b'x'))
}

#[cfg(target_os = "macos")]
fn is_zombie(pid: libc::pid_t) -> bool {
    /// `SZOMB` in `sys/proc.h`.
    const ZOMBIE: u32 = 5;
    // SAFETY: `proc_bsdinfo` is plain data for which zeroes are valid.
    unsafe {
        let mut info: libc::proc_bsdinfo = std::mem::zeroed();
        let size = std::mem::size_of::<libc::proc_bsdinfo>() as libc::c_int;
        let written =
            libc::proc_pidinfo(pid, libc::PROC_PIDTBSDINFO, 0, (&raw mut info).cast(), size);
        written == size && info.pbi_status == ZOMBIE
    }
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
fn is_zombie(_pid: libc::pid_t) -> bool {
    false
}

fn cleanup_dead_holder_files(socket: &Path, spool: Option<&Path>) {
    // Only unlink if nothing is still listening on the socket.
    if UnixStream::connect(socket).is_ok() {
        return;
    }
    remove_file_if_present(socket);
    if let Some(spool) = spool {
        remove_file_if_present(spool);
        if let Some(name) = spool.file_name() {
            let mut tmp_name = name.to_os_string();
            tmp_name.push(".tmp");
            remove_file_if_present(&spool.with_file_name(tmp_name));
        }
    }
}

fn remove_file_if_present(path: &Path) {
    if let Err(error) = fs::remove_file(path)
        && error.kind() != ErrorKind::NotFound
    {
        tracing::warn!(path = %path.display(), %error, "cannot remove stopped holder file");
    }
}

/// Marks every Thread, Terminal, and ephemeral/one-shot object whose holder was stopped as
/// *ended: stopped by user* in SQLite.
fn mark_owned_objects_stopped(
    database: &Database,
    recorded: Vec<Holder>,
    profiles: Profiles,
    now: Timestamp,
) -> rusqlite::Result<()> {
    let input_files_to_remove = database.write(move |tx| {
        let mut input_files = Vec::new();
        let mut settled_threads = BTreeSet::<ThreadId>::new();
        for holder in &recorded {
            if let HolderOwner::Thread(thread_id) = &holder.owner {
                if holder.state.is_over() {
                    continue;
                }
                if threads::state(tx, thread_id)?.is_none() {
                    holders::delete(tx, &holder.id)?;
                } else if settled_threads.insert(thread_id.clone())
                    && harness_sessions::current_optional(tx, thread_id)?.is_some()
                {
                    harnesses::settle_stopped_by_user(
                        tx,
                        thread_id,
                        Some(&holder.id),
                        &profiles,
                        now,
                    )?;
                } else {
                    holders::ended(tx, &holder.id, HolderState::Exited)?;
                }
            }
        }

        let persisted = db_terminals::all(tx)?;
        let mut persisted_ids = BTreeSet::<TerminalId>::new();
        for mut stored in persisted {
            persisted_ids.insert(stored.id.clone());
            if matches!(stored.state, TerminalState::Running) || stored.holder_id.is_some() {
                let old_holder_id = stored.holder_id.take();
                if matches!(stored.state, TerminalState::Running) {
                    stored.state = TerminalState::Ended {
                        reason: TerminalEndReason::StoppedByUser,
                    };
                    stored.foreground_program = None;
                    stored.attachable = true;
                }
                if let Some(path) = stored.input_file.take() {
                    input_files.push(path);
                }
                if let Some(holder_id) = old_holder_id {
                    holders::ended(tx, &holder_id, HolderState::Exited)?;
                }
                db_terminals::update_live(tx, &stored, now)?;
            }
        }

        for holder in &recorded {
            match &holder.owner {
                HolderOwner::Terminal(terminal_id) => {
                    if !persisted_ids.contains(terminal_id) {
                        db_terminals::delete_index_record(tx, terminal_id, now)?;
                        holders::delete(tx, &holder.id)?;
                    } else if !holder.state.is_over() {
                        holders::ended(tx, &holder.id, HolderState::Exited)?;
                    }
                }
                HolderOwner::OneShot(_) => {
                    holders::delete(tx, &holder.id)?;
                }
                HolderOwner::Thread(_) => {}
            }
        }
        Ok(input_files)
    })?;
    for path in input_files_to_remove {
        remove_file_if_present(&path);
    }
    Ok(())
}

fn system_time() -> Timestamp {
    let millis = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |since| since.as_millis());
    i64::try_from(millis)
        .ok()
        .and_then(Timestamp::from_unix_millis)
        .expect("the system clock is before the year 10000")
}

#[cfg(test)]
mod tests {
    use super::*;
    use stead_protocol::Nonce;
    use stead_protocol::handshake::{Build, ServerHello};

    fn send_frame(stream: &mut UnixStream, frame: ControlFrame) {
        let bytes = length_prefixed::encode(&Frame::Control(frame)).unwrap();
        stream.write_all(&bytes).unwrap();
    }

    #[test]
    fn send_stop_over_socket_detects_build_mismatch_without_sending_hello() {
        let (mut client_end, mut server_end) = UnixStream::pair().unwrap();
        let other_build = Build {
            version: "9.9.9".to_owned(),
            git_sha: "0000000000000000000000000000000000000000".to_owned(),
        };
        send_frame(
            &mut server_end,
            ControlFrame::ServerHello(ServerHello {
                protocol_major: PROTOCOL_MAJOR,
                build: other_build,
                environment_id: "01ARZ3NDEKTSV4RRFFQ69G5FAV".parse().unwrap(),
                capabilities: Capabilities::new(),
                nonce: Nonce::from_bytes([0; Nonce::LEN]),
            }),
        );

        let result = send_stop_over_socket(&mut client_end, false).unwrap();
        assert!(matches!(result, SocketStop::BuildMismatch));
        drop(client_end);

        // No `hello` frame was sent, so an older Steady is never accidentally execve-upgraded.
        let mut buf = [0_u8; 64];
        assert_eq!(server_end.read(&mut buf).unwrap(), 0);
    }

    #[test]
    fn send_stop_over_socket_returns_immediately_on_racing_close() {
        let (mut client_end, mut server_end) = UnixStream::pair().unwrap();
        send_frame(
            &mut server_end,
            ControlFrame::Close {
                reason: CloseReason::StoppedOnRequest,
            },
        );
        drop(server_end);

        let result = send_stop_over_socket(&mut client_end, true).unwrap();
        assert!(matches!(result, SocketStop::AlreadyClosing));
    }

    #[test]
    fn send_stop_over_socket_sends_steady_stop_for_matching_build() {
        let (mut client_end, mut server_end) = UnixStream::pair().unwrap();
        let server = thread::spawn(move || {
            send_frame(
                &mut server_end,
                ControlFrame::ServerHello(ServerHello {
                    protocol_major: PROTOCOL_MAJOR,
                    build: build::current(),
                    environment_id: "01ARZ3NDEKTSV4RRFFQ69G5FAV".parse().unwrap(),
                    capabilities: Capabilities::new(),
                    nonce: Nonce::from_bytes([1; Nonce::LEN]),
                }),
            );
            let mut decoder = length_prefixed::Decoder::new();
            let deadline = Instant::now() + Duration::from_secs(5);
            assert!(matches!(
                read_control_frame(&mut server_end, &mut decoder, deadline).unwrap(),
                Some(ControlFrame::Hello(_))
            ));
            send_frame(&mut server_end, ControlFrame::Welcome { device_id: None });
            let req = read_control_frame(&mut server_end, &mut decoder, deadline).unwrap();
            assert!(matches!(
                req,
                Some(ControlFrame::Request(Request {
                    id: 1,
                    client_request_id: Some(_),
                    body: RequestBody::SteadyStop { all: true },
                }))
            ));
            send_frame(
                &mut server_end,
                ControlFrame::Response(Response {
                    id: 1,
                    outcome: Outcome::Result(ResponseBody::SteadyStopping),
                }),
            );
        });

        let result = send_stop_over_socket(&mut client_end, true).unwrap();
        assert!(matches!(result, SocketStop::Stopping { all_handled: true }));
        server.join().unwrap();
    }

    static SIGNAL_TEST_LOCK: Mutex<()> = Mutex::new(());

    #[test]
    fn install_signals_sets_sa_restart_and_drop_resets_signal_state() {
        let _lock = SIGNAL_TEST_LOCK
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let shutdown = Arc::new(Shutdown::new_for_serve().unwrap());
        let guard = shutdown.install_signals().unwrap();

        for signal in [libc::SIGTERM, libc::SIGINT] {
            // SAFETY: querying current `sigaction` with null `act` does not alter handlers.
            let current = unsafe {
                let mut current: libc::sigaction = std::mem::zeroed();
                assert_eq!(
                    libc::sigaction(signal, std::ptr::null(), &raw mut current),
                    0
                );
                current
            };
            assert_ne!(
                current.sa_flags & libc::SA_RESTART,
                0,
                "signal {signal} handler must set SA_RESTART"
            );
        }

        SIGNAL_STOPPED.store(true, Ordering::SeqCst);
        drop(guard);
        assert_eq!(SIGNAL_WAKE_FD.load(Ordering::Acquire), -1);
        assert!(!SIGNAL_STOPPED.load(Ordering::SeqCst));
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[test]
    fn handle_stop_signal_preserves_errno_when_wake_pipe_is_full() {
        let _lock = SIGNAL_TEST_LOCK
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let shutdown = Arc::new(Shutdown::new_for_serve().unwrap());
        // Fill the non-blocking wake pipe until a 1-byte `write(2)` fails with `EAGAIN`.
        let chunk = [1_u8; 4096];
        loop {
            // SAFETY: `wake_tx` is a live non-blocking pipe owned by `shutdown`.
            let n = unsafe {
                libc::write(
                    shutdown.wake_tx.as_raw_fd(),
                    chunk.as_ptr().cast(),
                    chunk.len(),
                )
            };
            if n <= 0 {
                break;
            }
        }
        let byte = 1_u8;
        loop {
            // SAFETY: `wake_tx` is a live non-blocking pipe owned by `shutdown`.
            let n =
                unsafe { libc::write(shutdown.wake_tx.as_raw_fd(), (&raw const byte).cast(), 1) };
            if n <= 0 {
                break;
            }
        }

        SIGNAL_STOPPED.store(false, Ordering::SeqCst);
        SIGNAL_WAKE_FD.store(shutdown.wake_tx.as_raw_fd(), Ordering::Release);
        // SAFETY: `errno_ptr()` returns this thread's `errno` address.
        unsafe {
            *errno_ptr() = libc::ENOSPC;
        }
        handle_stop_signal(libc::SIGTERM);
        // SAFETY: `errno_ptr()` returns this thread's `errno` address.
        let after = unsafe { *errno_ptr() };
        SIGNAL_WAKE_FD.store(-1, Ordering::Release);
        let stopped = SIGNAL_STOPPED.swap(false, Ordering::SeqCst);

        assert!(stopped);
        assert_eq!(after, libc::ENOSPC, "signal handler must not clobber errno");
    }

    #[test]
    fn linux_proc_stat_parser_detects_zombies_with_spaces_and_parens_in_comm() {
        assert!(parse_linux_proc_stat_is_zombie(
            "1234 (my (steady) proc) Z 1 2 3"
        ));
        assert!(parse_linux_proc_stat_is_zombie("1234 (steady) X 1 2 3"));
        assert!(!parse_linux_proc_stat_is_zombie(
            "1234 (my (Z) proc) S 1 2 3"
        ));
        assert!(!parse_linux_proc_stat_is_zombie("malformed"));
    }
}
