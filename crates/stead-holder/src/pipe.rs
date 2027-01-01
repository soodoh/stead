//! The holder runtime: spawns one child process, delivers each input command to it at most
//! once, retains its exit status in a durable [`Spool`] until acknowledged, relays link frames
//! between its link shims and Steady, and serves holder protocol v1 on its Unix socket
//! (ADR 0007).
//!
//! What a pipe holder does on top of that is here too: it owns a headless child's stdio pipes
//! and drains its output into the spool. A PTY holder does the rest in `pty.rs`.

use std::collections::BTreeMap;
use std::fmt;
use std::fs;
use std::io::{self, Read, Write};
use std::net::Shutdown;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::{UnixListener, UnixStream};
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::thread;
use std::time::Duration;

use serde::{Deserialize, Serialize};

use crate::paths::{HolderId, HolderPaths, SOCKET_ENV, effective_uid};
use crate::protocol::{
    self, ClientMessage, ColourScheme, Decoder, HolderMessage, PROTOCOL_VERSION, Palette, PtySize,
    Rgb, Role, Signal,
};
use crate::pty::{self, Pty};
use crate::scope::{self, HolderPlacement};
use crate::spool::{ExitStatus, LinkId, OutputStream, Spool, SpoolError};
use crate::state::{HolderState, Input, Received, SteadyConn, Step};

/// Size of the read buffer for draining child stdout and stderr pipes.
const PIPE_READ_BUF_LEN: usize = 64 * 1024;
/// How long an incoming connection has to send its initial `Hello` frame.
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(5);
/// Bounds how long a stalled Steady peer can hold the handshake lock while `Welcome` is written.
/// Kept well below the client's handshake timeout so the next connection still finishes.
const WELCOME_WRITE_TIMEOUT: Duration = Duration::from_secs(1);

/// Plain-data specification of the child process a holder runs.
///
/// Independent of `stead-harness` (ADR 0014): callers such as `stead-daemon` convert their
/// own launch specs into a [`SpawnSpec`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SpawnSpec {
    /// Executable name or path to invoke.
    pub binary: PathBuf,
    /// Command-line arguments passed to `binary`.
    #[serde(default)]
    pub args: Vec<String>,
    /// Environment variables to remove from the inherited environment before applying [`env`](Self::env).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub env_remove: Vec<String>,
    /// Environment variables to set on the child process, layered on top of the inherited
    /// environment. The holder sets [`SOCKET_ENV`] over them.
    #[serde(default)]
    pub env: BTreeMap<String, String>,
    /// Working directory for the child process.
    pub cwd: PathBuf,
    /// The size of the PTY to run the child in, which makes the holder a PTY holder. `None`
    /// runs it on stdio pipes, in a pipe holder.
    #[serde(default)]
    pub pty: Option<PtySize>,
    /// Connects a pipe holder child's stdin to `/dev/null` instead of a pipe, so CLIs that read
    /// piped stdin until EOF (such as `pi --print` and `claude -p`) proceed immediately.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub stdin_null: bool,
    /// Initial outer terminal palette applied to the PTY emulator before reading the child's
    /// first bytes, so startup colour queries receive the active client's palette immediately.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        with = "palette_serde"
    )]
    pub palette: Option<Box<Palette>>,
    /// The `oom_score_adj` to raise the child's to on Linux, from 0 to 1000, so that the
    /// kernel ends it before others when memory runs out. It is never lowered, and the
    /// holder's own stays as it is.
    #[serde(default)]
    pub oom_score_adj: Option<i32>,
}

impl SpawnSpec {
    /// Creates a minimal spawn spec with the given executable and working directory.
    pub fn new(binary: impl Into<PathBuf>, cwd: impl Into<PathBuf>) -> Self {
        Self {
            binary: binary.into(),
            args: Vec::new(),
            env_remove: Vec::new(),
            env: BTreeMap::new(),
            cwd: cwd.into(),
            pty: None,
            stdin_null: false,
            palette: None,
            oom_score_adj: None,
        }
    }

    /// Runs the child in a PTY of this size.
    #[must_use]
    pub fn pty(mut self, size: PtySize) -> Self {
        self.pty = Some(size);
        self
    }

    /// Connects a pipe holder child's stdin to `/dev/null` instead of holding an open pipe.
    #[must_use]
    pub fn stdin_null(mut self) -> Self {
        self.stdin_null = true;
        self
    }

    /// Sets the initial palette applied to a PTY holder's emulator before reading child output.
    #[must_use]
    pub fn palette(mut self, palette: Palette) -> Self {
        self.palette = Some(Box::new(palette));
        self
    }

    /// Raises the child's `oom_score_adj` to this on Linux.
    #[must_use]
    pub fn oom_score_adj(mut self, oom_score_adj: i32) -> Self {
        self.oom_score_adj = Some(oom_score_adj);
        self
    }

    /// Appends one command-line argument.
    #[must_use]
    pub fn arg(mut self, arg: impl Into<String>) -> Self {
        self.args.push(arg.into());
        self
    }

    /// Appends multiple command-line arguments.
    #[must_use]
    pub fn args<I, S>(mut self, args: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        self.args.extend(args.into_iter().map(Into::into));
        self
    }

    /// Removes one inherited environment variable from the child process before applying
    /// [`env`](Self::env).
    #[must_use]
    pub fn env_remove(mut self, key: impl Into<String>) -> Self {
        self.env_remove.push(key.into());
        self
    }

    /// Sets one environment variable override on the child process.
    #[must_use]
    pub fn env(mut self, key: impl Into<String>, value: impl Into<String>) -> Self {
        self.env.insert(key.into(), value.into());
        self
    }

    /// Resolves `cwd` against `base` if it is relative.
    pub(crate) fn absolutize_cwd(&self, base: &Path) -> Self {
        let mut copy = self.clone();
        if copy.cwd.is_relative() {
            copy.cwd = base.join(&copy.cwd);
        }
        copy
    }
}

mod palette_serde {
    use serde::{Deserialize, Deserializer, Serialize, Serializer};

    use super::{ColourScheme, Palette, Rgb};

    #[derive(Serialize, Deserialize)]
    struct WirePalette {
        foreground: [u8; 3],
        background: [u8; 3],
        cursor: Option<[u8; 3]>,
        colours: Vec<[u8; 3]>,
        light: bool,
    }

    pub fn serialize<S>(value: &Option<Box<Palette>>, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        let wire = value.as_deref().map(|palette| WirePalette {
            foreground: [
                palette.foreground.r,
                palette.foreground.g,
                palette.foreground.b,
            ],
            background: [
                palette.background.r,
                palette.background.g,
                palette.background.b,
            ],
            cursor: palette.cursor.map(|c| [c.r, c.g, c.b]),
            colours: palette.colours.iter().map(|c| [c.r, c.g, c.b]).collect(),
            light: palette.scheme == ColourScheme::Light,
        });
        wire.serialize(serializer)
    }

    pub fn deserialize<'de, D>(deserializer: D) -> Result<Option<Box<Palette>>, D::Error>
    where
        D: Deserializer<'de>,
    {
        let Some(wire) = Option::<WirePalette>::deserialize(deserializer)? else {
            return Ok(None);
        };
        let rgb = |[r, g, b]: [u8; 3]| Rgb { r, g, b };
        let mut palette = Palette {
            foreground: rgb(wire.foreground),
            background: rgb(wire.background),
            cursor: wire.cursor.map(rgb),
            scheme: if wire.light {
                ColourScheme::Light
            } else {
                ColourScheme::Dark
            },
            ..Palette::default()
        };
        for (slot, colour) in palette.colours.iter_mut().zip(wire.colours) {
            *slot = rgb(colour);
        }
        Ok(Some(Box::new(palette)))
    }
}

/// Complete configuration passed to `steady hold` to launch one holder.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct HoldConfig {
    /// The holder's unique id.
    pub id: HolderId,
    /// Where the holder places its Unix socket and durable spool.
    pub paths: HolderPaths,
    /// The child process the holder will spawn and own.
    pub spawn: SpawnSpec,
}

/// Metadata reported by `steady hold` once the detached holder is listening on its socket.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct HoldStarted {
    /// The detached holder process's PID.
    pub pid: u32,
    /// Path to the holder's listening Unix socket.
    pub socket: PathBuf,
    /// Path to the holder's durable spool file.
    pub spool: PathBuf,
    /// How the detached holder was placed outside Steady's lifecycle.
    #[serde(default)]
    pub placement: HolderPlacement,
    /// Fallback warning emitted when systemd transient scope placement could not be used.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub warning: Option<String>,
}

/// Why starting or running a holder failed.
#[derive(Debug)]
pub enum HoldError {
    /// An OS I/O error occurred.
    Io(io::Error),
    /// Creating or operating the spool failed.
    Spool(SpoolError),
    /// The detached holder failed during startup before its socket was ready.
    Startup(String),
}

impl fmt::Display for HoldError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(err) => write!(f, "holder I/O error: {err}"),
            Self::Spool(err) => write!(f, "holder spool error: {err}"),
            Self::Startup(msg) => f.write_str(msg),
        }
    }
}

impl std::error::Error for HoldError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io(err) => Some(err),
            Self::Spool(err) => Some(err),
            Self::Startup(_) => None,
        }
    }
}

impl From<io::Error> for HoldError {
    fn from(err: io::Error) -> Self {
        Self::Io(err)
    }
}

impl From<SpoolError> for HoldError {
    fn from(err: SpoolError) -> Self {
        Self::Spool(err)
    }
}

/// Starts a detached holder by double-forking around `setsid`, and on Linux places it into a
/// transient systemd user scope (`stead-holder-<id>.scope` in `stead.slice`) before it spawns its
/// child process, falling back to `setsid` with a warning when a scope cannot be created.
///
/// The intermediate child exits immediately so the grandchild is reparented to init, is not
/// a session leader (and therefore cannot acquire a controlling terminal), and outlives its
/// caller.
///
/// Returns once the grandchild has been placed, created its spool, bound its Unix socket, and
/// spawned the child process, or returns an error if any startup step failed.
///
/// # Safety
///
/// Must only be called while the current process is single-threaded (such as at the start
/// of `steady hold` before any worker threads are spawned), because the detached grandchild
/// continues running Rust code after `fork` without calling `exec`.
pub unsafe fn hold_detached(config: &HoldConfig) -> Result<HoldStarted, HoldError> {
    let cwd = std::env::current_dir()?;
    let config = HoldConfig {
        id: config.id.clone(),
        paths: config.paths.absolutize(&cwd),
        spawn: config.spawn.absolutize_cwd(&cwd),
    };
    config.paths.prepare()?;

    let (pid_rx, pid_tx) = cloexec_pipe()?;
    let (go_rx, go_tx) = cloexec_pipe()?;
    let (ready_rx, ready_tx) = cloexec_pipe()?;
    // Keep all grandchild-side descriptors above STDERR_FILENO so redirecting stdio to /dev/null
    // never clobbers them even when the caller invoked `steady hold` with closed fds 0..=2.
    let pid_tx = ensure_fd_above_stdio(pid_tx)?;
    let go_rx = ensure_fd_above_stdio(go_rx)?;
    let ready_tx = ensure_fd_above_stdio(ready_tx)?;
    let pid_rx_raw = pid_rx.as_raw_fd();
    let pid_tx_raw = pid_tx.as_raw_fd();
    let go_rx_raw = go_rx.as_raw_fd();
    let go_tx_raw = go_tx.as_raw_fd();
    let ready_rx_raw = ready_rx.as_raw_fd();
    let ready_tx_raw = ready_tx.as_raw_fd();

    // SAFETY: Caller guarantees the process is single-threaded.
    let first_pid = unsafe { libc::fork() };
    if first_pid < 0 {
        return Err(io::Error::last_os_error().into());
    }
    if first_pid > 0 {
        // Original parent: close grandchild ends, reap intermediate child, place the detached
        // grandchild into its transient systemd scope before releasing it to spawn its child.
        drop(pid_tx);
        drop(go_rx);
        drop(ready_tx);
        reap_child(first_pid);

        let mut pid_file = fs::File::from(pid_rx);
        let mut pid_buf = String::new();
        pid_file.read_to_string(&mut pid_buf)?;
        let grandchild_pid: u32 = match pid_buf.trim().parse() {
            Ok(pid) => pid,
            Err(_) => {
                drop(go_tx);
                return Err(read_startup_error(ready_rx));
            }
        };

        let outcome = scope::place(&config.id, grandchild_pid);
        let mut go_file = fs::File::from(go_tx);
        let _ = go_file.write_all(b"G");
        drop(go_file);

        let mut rx = fs::File::from(ready_rx);
        let mut status = String::new();
        rx.read_to_string(&mut status)?;
        let line = status.trim();
        if let Some(pid_str) = line.strip_prefix("OK:") {
            let pid: u32 = pid_str
                .parse()
                .map_err(|_| HoldError::Startup(format!("invalid holder pid: {pid_str:?}")))?;
            if let Some(warning) = &outcome.warning {
                eprintln!("steady hold: warning: {warning}");
            }
            return Ok(HoldStarted {
                pid,
                socket: config.paths.socket,
                spool: config.paths.spool,
                placement: outcome.placement,
                warning: outcome.warning,
            });
        }
        if let Some(err) = line.strip_prefix("ERR:") {
            return Err(HoldError::Startup(err.to_owned()));
        }
        return Err(HoldError::Startup(
            "holder exited before becoming ready".to_owned(),
        ));
    }

    // Intermediate child: close parent ends, call setsid, fork again, and exit immediately.
    // Use only async-signal-safe syscalls between fork and _exit.
    // SAFETY: valid open fds from cloexec_pipe.
    unsafe {
        libc::close(pid_rx_raw);
        libc::close(go_tx_raw);
        libc::close(ready_rx_raw);
        if libc::setsid() == -1 {
            write_raw_all(ready_tx_raw, b"ERR:setsid failed\n");
            libc::close(pid_tx_raw);
            libc::close(go_rx_raw);
            libc::close(ready_tx_raw);
            libc::_exit(1);
        }
        let second_pid = libc::fork();
        if second_pid < 0 {
            write_raw_all(ready_tx_raw, b"ERR:second fork failed\n");
            libc::close(pid_tx_raw);
            libc::close(go_rx_raw);
            libc::close(ready_tx_raw);
            libc::_exit(1);
        }
        if second_pid > 0 {
            libc::_exit(0);
        }
    }

    // Detached grandchild: now runs in its own session, not a session leader, reparented to init.
    // Forget parent ends (already closed above) so Drop doesn't double-close them.
    std::mem::forget(pid_rx);
    std::mem::forget(go_tx);
    std::mem::forget(ready_rx);
    redirect_stdio_to_dev_null();
    ignore_sigpipe();

    {
        let mut pid_file = fs::File::from(pid_tx);
        if writeln!(pid_file, "{}", std::process::id()).is_err() || pid_file.flush().is_err() {
            std::process::exit(1);
        }
    }
    if !wait_for_release(go_rx) {
        std::process::exit(1);
    }

    let exit_code = run_grandchild(&config, ready_tx);
    std::process::exit(exit_code);
}

fn read_startup_error(ready_rx: OwnedFd) -> HoldError {
    let mut rx = fs::File::from(ready_rx);
    let mut status = String::new();
    let _ = rx.read_to_string(&mut status);
    let line = status.trim();
    if let Some(err) = line.strip_prefix("ERR:") {
        HoldError::Startup(err.to_owned())
    } else {
        HoldError::Startup("holder exited before becoming ready".to_owned())
    }
}

fn wait_for_release(go_rx: OwnedFd) -> bool {
    let mut rx = fs::File::from(go_rx);
    let mut byte = [0u8; 1];
    loop {
        match rx.read(&mut byte) {
            Ok(1) => return byte[0] == b'G',
            Ok(0) => return false,
            Ok(_) => unreachable!(),
            Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
            Err(_) => return false,
        }
    }
}

fn run_grandchild(config: &HoldConfig, ready_tx: OwnedFd) -> i32 {
    let mut ready = fs::File::from(ready_tx);
    let (listener, spool, child, pty) = match start_holder_resources(config) {
        Ok(resources) => resources,
        Err(err) => {
            let _ = writeln!(ready, "ERR:{err}");
            let _ = ready.flush();
            return 1;
        }
    };
    // Avoid pinning the child's working directory (for example a removable Worktree).
    let _ = std::env::set_current_dir("/");
    let _ = writeln!(ready, "OK:{}", std::process::id());
    let _ = ready.flush();
    // Dropping `ready` closes the write end so the parent unblocks immediately.
    drop(ready);

    match serve_holder(
        listener,
        spool,
        child,
        pty,
        config.spawn.stdin_null,
        config.spawn.palette.clone(),
        &config.paths,
    ) {
        Ok(()) => 0,
        Err(_) => 1,
    }
}

/// Creates the spool, binds the Unix socket, and spawns the child process.
/// Cleans up any partially created files if a later step fails.
fn start_holder_resources(
    config: &HoldConfig,
) -> Result<(UnixListener, Spool, Child, Option<Pty>), HoldError> {
    let spool = Spool::create(&config.paths.spool)?;
    let listener = match bind_holder_socket(&config.paths.socket) {
        Ok(listener) => listener,
        Err(err) => {
            drop(spool);
            remove_spool_files(&config.paths.spool);
            return Err(err.into());
        }
    };
    let (child, pty) = match spawn_child(&config.spawn, &config.paths.socket) {
        Ok(spawned) => spawned,
        Err(err) => {
            drop(listener);
            let _ = fs::remove_file(&config.paths.socket);
            drop(spool);
            remove_spool_files(&config.paths.spool);
            return Err(err.into());
        }
    };
    Ok((listener, spool, child, pty))
}

fn bind_holder_socket(path: &Path) -> io::Result<UnixListener> {
    if path.exists() {
        // Refuse to clobber a socket that another live holder is serving.
        if UnixStream::connect(path).is_ok() {
            return Err(io::Error::new(
                io::ErrorKind::AlreadyExists,
                format!("holder socket {} is already active", path.display()),
            ));
        }
        match fs::remove_file(path) {
            Err(err) if err.kind() != io::ErrorKind::NotFound => return Err(err),
            _ => {}
        }
    }
    let listener = UnixListener::bind(path)?;
    fs::set_permissions(path, fs::Permissions::from_mode(0o600))?;
    Ok(listener)
}

/// Spawns the child, in a PTY when its spec asks for one.
fn spawn_child(spec: &SpawnSpec, socket: &Path) -> io::Result<(Child, Option<Pty>)> {
    let mut cmd = Command::new(&spec.binary);
    cmd.args(&spec.args);
    for key in &spec.env_remove {
        cmd.env_remove(key);
    }
    cmd.envs(&spec.env)
        .env(SOCKET_ENV, socket)
        .current_dir(&spec.cwd);
    let pty = match spec.pty {
        Some(size) => {
            let pty = Pty::open(size)?;
            pty.connect(&mut cmd)?;
            Some(pty)
        }
        None => {
            cmd.stdin(if spec.stdin_null {
                Stdio::null()
            } else {
                Stdio::piped()
            })
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
            // SAFETY: `setpgid` is async-signal-safe and places the child in its own process
            // group so signals forwarded by the holder reach the child group without affecting
            // the holder.
            unsafe {
                cmd.pre_exec(|| {
                    if libc::setpgid(0, 0) == -1 {
                        return Err(io::Error::last_os_error());
                    }
                    Ok(())
                });
            }
            None
        }
    };
    if let Some(oom_score_adj) = spec.oom_score_adj {
        raise_oom_score_adj(&mut cmd, oom_score_adj);
    }
    Ok((cmd.spawn()?, pty))
}

/// Has `cmd` raise its own `oom_score_adj` before it becomes the child's program. A value at or
/// below `0` disables raising, and the child still runs if the kernel refuses.
#[cfg(target_os = "linux")]
fn raise_oom_score_adj(cmd: &mut Command, oom_score_adj: i32) {
    if oom_score_adj <= 0 {
        return;
    }
    const PATH: &str = "/proc/self/oom_score_adj";
    const C_PATH: &std::ffi::CStr = c"/proc/self/oom_score_adj";
    let inherited = fs::read_to_string(PATH)
        .ok()
        .and_then(|score| score.trim().parse::<i32>().ok());
    if inherited.is_none_or(|inherited| inherited >= oom_score_adj) {
        return;
    }
    let score = oom_score_adj.to_string();
    // SAFETY: open, write and close are async-signal-safe, and nothing is allocated here.
    unsafe {
        cmd.pre_exec(move || {
            let fd = libc::open(C_PATH.as_ptr(), libc::O_WRONLY | libc::O_CLOEXEC);
            if fd >= 0 {
                write_raw_all(fd, score.as_bytes());
                libc::close(fd);
            }
            Ok(())
        });
    }
}

#[cfg(not(target_os = "linux"))]
fn raise_oom_score_adj(_cmd: &mut Command, _oom_score_adj: i32) {}

/// What a holder's threads share.
pub(crate) struct Shared {
    /// Serializes Steady handshakes so a newer connection cannot shut down an incoming one
    /// before its `Welcome` is written. Always locked before `state`, never after.
    steady_handshake: Mutex<()>,
    /// Never held while writing to a socket or the child's stdin, so a slow peer can't stall
    /// the others.
    state: Mutex<HolderState<UnixStream>>,
    /// Notified after every change to `state` that another thread may be waiting for.
    changed: Condvar,
    pub child_pid: i32,
    wakeup_tx: OwnedFd,
    /// Wakes a PTY holder's terminal thread, which waits for its PTY instead of `changed`.
    terminal_wakeup_tx: Option<OwnedFd>,
}

impl Shared {
    #[cfg(test)]
    pub(crate) fn with_terminal_for_test(spool: Spool) -> io::Result<Self> {
        let (_, wakeup_tx) = nonblocking_cloexec_pipe()?;
        let (_, terminal_wakeup_tx) = nonblocking_cloexec_pipe()?;
        Ok(Self {
            steady_handshake: Mutex::new(()),
            state: Mutex::new(HolderState::with_terminal(spool)),
            changed: Condvar::new(),
            child_pid: 0,
            wakeup_tx,
            terminal_wakeup_tx: Some(terminal_wakeup_tx),
        })
    }

    fn lock_steady_handshake(&self) -> MutexGuard<'_, ()> {
        self.steady_handshake
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    pub fn lock_state(&self) -> MutexGuard<'_, HolderState<UnixStream>> {
        self.state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// Makes one call on the state, and wakes every thread that [waits](Self::wait) for a change.
    /// A PTY holder's terminal thread isn't one of them: see [`Self::wake_terminal`].
    pub fn update<T>(&self, call: impl FnOnce(&mut HolderState<UnixStream>) -> T) -> T {
        let mut state = self.lock_state();
        let result = call(&mut state);
        self.changed.notify_all();
        result
    }

    /// Repeats a call on the state until it gives something other than [`Step::Wait`].
    fn wait<T>(&self, mut call: impl FnMut(&mut HolderState<UnixStream>) -> Step<T>) -> Step<T> {
        let mut state = self.lock_state();
        loop {
            match call(&mut state) {
                Step::Wait => {
                    state = self
                        .changed
                        .wait(state)
                        .unwrap_or_else(|poisoned| poisoned.into_inner());
                }
                step => {
                    // The call changed the state too: taking a message from a link's queue
                    // makes the room its reader may be waiting for.
                    self.changed.notify_all();
                    return step;
                }
            }
        }
    }

    fn wake_accept_loop(&self) {
        wake(&self.wakeup_tx);
    }

    /// Has a PTY holder's terminal thread look for new work in the state.
    fn wake_terminal(&self) {
        if let Some(wakeup_tx) = &self.terminal_wakeup_tx {
            wake(wakeup_tx);
        }
    }
}

/// Writes to a non-blocking pipe that a thread polls. A full one wakes it already.
fn wake(wakeup_tx: &OwnedFd) {
    let byte = [1u8; 1];
    // SAFETY: the pipe's write end is open, and `byte` is 1 byte long.
    unsafe {
        let _ = libc::write(wakeup_tx.as_raw_fd(), byte.as_ptr().cast(), 1);
    }
}

fn serve_holder(
    listener: UnixListener,
    spool: Spool,
    mut child: Child,
    pty: Option<Pty>,
    stdin_null: bool,
    initial_palette: Option<Box<Palette>>,
    paths: &HolderPaths,
) -> Result<(), HoldError> {
    listener.set_nonblocking(true)?;
    let (wakeup_rx, wakeup_tx) = nonblocking_cloexec_pipe()?;
    let (terminal_wakeup_rx, terminal_wakeup_tx) = nonblocking_cloexec_pipe()?;

    let child_pid =
        i32::try_from(child.id()).map_err(|_| io::Error::other("child pid does not fit in i32"))?;
    let shared = Arc::new(Shared {
        steady_handshake: Mutex::new(()),
        state: Mutex::new(match pty {
            Some(_) => HolderState::with_terminal(spool),
            None => HolderState::new(spool),
        }),
        changed: Condvar::new(),
        child_pid,
        wakeup_tx,
        terminal_wakeup_tx: pty.is_some().then_some(terminal_wakeup_tx),
    });

    let finish_io: Box<dyn FnOnce() + Send> = match pty {
        Some(pty) => Box::new(pty::start(
            pty,
            terminal_wakeup_rx,
            initial_palette,
            &shared,
        )?),
        None => Box::new(start_pipe_threads(&mut child, stdin_null, &shared)?),
    };

    let reaper_handle = {
        let shared = Arc::clone(&shared);
        thread::Builder::new()
            .name("holder-reaper".to_owned())
            .spawn(move || reap_and_record_exit(child, finish_io, &shared))?
    };

    let own_uid = effective_uid();
    let accept_result = accept_loop(&listener, wakeup_rx.as_raw_fd(), own_uid, &shared);

    // Clean up listener and socket first so no new client can connect during teardown.
    drop(listener);
    let _ = fs::remove_file(&paths.socket);

    // Release the spool's lock and delete its files before closing Steady's connection, so a
    // client waiting for EOF after acknowledging the exit sees cleanup complete.
    let steady = shared.update(HolderState::end);
    remove_spool_files(&paths.spool);
    if let Some(steady) = steady {
        let _ = steady.shutdown(Shutdown::Both);
    }

    let _ = reaper_handle.join();
    accept_result
}

/// Starts the threads that own the child's stdio pipes. What it returns waits for them, once
/// the child has ended.
fn start_pipe_threads(
    child: &mut Child,
    stdin_null: bool,
    shared: &Arc<Shared>,
) -> io::Result<impl FnOnce() + Send + use<>> {
    let child_stdin = if stdin_null {
        None
    } else {
        Some(
            child
                .stdin
                .take()
                .ok_or_else(|| io::Error::other("child stdin pipe missing"))?,
        )
    };
    let child_stdout = child
        .stdout
        .take()
        .ok_or_else(|| io::Error::other("child stdout pipe missing"))?;
    let child_stderr = child
        .stderr
        .take()
        .ok_or_else(|| io::Error::other("child stderr pipe missing"))?;

    let stdout_handle = {
        let shared = Arc::clone(shared);
        thread::Builder::new()
            .name("holder-stdout".to_owned())
            .spawn(move || drain_pipe(child_stdout, OutputStream::Stdout, &shared))?
    };

    let stderr_handle = {
        let shared = Arc::clone(shared);
        thread::Builder::new()
            .name("holder-stderr".to_owned())
            .spawn(move || drain_pipe(child_stderr, OutputStream::Stderr, &shared))?
    };

    let stdin_handle = match child_stdin {
        Some(child_stdin) => {
            let shared = Arc::clone(shared);
            Some(
                thread::Builder::new()
                    .name("holder-stdin".to_owned())
                    .spawn(move || run_stdin_writer(child_stdin, &shared))?,
            )
        }
        None => None,
    };

    Ok(move || {
        let _ = stdout_handle.join();
        let _ = stderr_handle.join();
        if let Some(stdin_handle) = stdin_handle {
            let _ = stdin_handle.join();
        }
    })
}

fn accept_loop(
    listener: &UnixListener,
    wakeup_rx_fd: RawFd,
    own_uid: u32,
    shared: &Arc<Shared>,
) -> Result<(), HoldError> {
    let listener_fd = listener.as_raw_fd();
    loop {
        let mut fds = [
            libc::pollfd {
                fd: listener_fd,
                events: libc::POLLIN,
                revents: 0,
            },
            libc::pollfd {
                fd: wakeup_rx_fd,
                events: libc::POLLIN,
                revents: 0,
            },
        ];
        // SAFETY: `fds` points to a valid 2-element array of `pollfd`.
        let ready = unsafe { libc::poll(fds.as_mut_ptr(), fds.len() as libc::nfds_t, -1) };
        if ready < 0 {
            let err = io::Error::last_os_error();
            if err.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            return Err(err.into());
        }
        if fds[1].revents & (libc::POLLIN | libc::POLLHUP | libc::POLLERR) != 0 {
            return Ok(());
        }
        if fds[0].revents & libc::POLLIN != 0 {
            loop {
                match listener.accept() {
                    Ok((stream, _)) => {
                        if let Some(stream) = admit_peer(stream, own_uid) {
                            // On macOS accepted sockets inherit O_NONBLOCK from the listener.
                            if stream.set_nonblocking(false).is_ok() {
                                let shared = Arc::clone(shared);
                                let _ = thread::Builder::new()
                                    .name("holder-conn".to_owned())
                                    .spawn(move || handle_connection(stream, shared));
                            }
                        }
                    }
                    Err(err) if err.kind() == io::ErrorKind::WouldBlock => break,
                    Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
                    Err(err)
                        if matches!(
                            err.kind(),
                            io::ErrorKind::ConnectionAborted | io::ErrorKind::ConnectionReset
                        ) =>
                    {
                        continue;
                    }
                    Err(err) => return Err(err.into()),
                }
            }
        }
    }
}

fn drain_pipe(mut pipe: impl Read, stream: OutputStream, shared: &Shared) {
    let mut buf = vec![0u8; PIPE_READ_BUF_LEN];
    loop {
        match pipe.read(&mut buf) {
            Ok(0) => return,
            Ok(n) => {
                shared.update(|state| state.output(stream, &buf[..n]));
            }
            Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
            Err(_) => return,
        }
    }
}

fn run_stdin_writer(mut child_stdin: impl Write, shared: &Shared) {
    loop {
        let Input { command_id, bytes } = match shared.wait(HolderState::next_input) {
            Step::Ready(input) => input,
            Step::Wait => continue,
            Step::Stop | Step::Close => return,
        };
        // Write outside the lock, since the child may be slow to read its stdin.
        let written = child_stdin
            .write_all(&bytes)
            .and_then(|()| child_stdin.flush());
        if written.is_err() {
            shared.update(HolderState::input_closed);
            return;
        }
        shared.update(|state| state.input_written(command_id));
    }
}

fn reap_and_record_exit(mut child: Child, finish_io: impl FnOnce(), shared: &Shared) {
    // Wait without reaping first, so signals stop before the OS can reuse the pid.
    wait_unreaped(shared.child_pid);
    shared.update(HolderState::child_ended);
    shared.wake_terminal();
    let exit_status = match child.wait() {
        Ok(status) => convert_exit_status(status),
        Err(_) => ExitStatus::Code(-1),
    };
    // Drain the remaining output and finish the queued input, so that the exit comes last.
    finish_io();
    shared.update(|state| state.exited(exit_status));
}

fn wait_unreaped(child_pid: i32) {
    loop {
        // SAFETY: `siginfo_t` is a plain C struct; zero-initialization is valid for waitid.
        let mut info: libc::siginfo_t = unsafe { std::mem::zeroed() };
        // SAFETY: P_PID + WEXITED | WNOWAIT waits for the child without reaping it.
        let rc = unsafe {
            libc::waitid(
                libc::P_PID,
                child_pid as libc::id_t,
                &mut info,
                libc::WEXITED | libc::WNOWAIT,
            )
        };
        if rc == 0 {
            return;
        }
        let err = io::Error::last_os_error();
        if err.kind() == io::ErrorKind::Interrupted {
            continue;
        }
        return;
    }
}

fn convert_exit_status(status: std::process::ExitStatus) -> ExitStatus {
    if let Some(code) = status.code() {
        ExitStatus::Code(code)
    } else if let Some(signal) = status.signal() {
        ExitStatus::Signal(signal)
    } else {
        ExitStatus::Code(-1)
    }
}

/// Sets `stream`'s read timeout, ignoring macOS's `EINVAL` once the peer has closed the
/// socket (even with unread bytes still buffered). Zero-duration timeouts and other I/O
/// errors still fail.
pub(crate) fn set_read_timeout(stream: &UnixStream, timeout: Option<Duration>) -> io::Result<()> {
    #[expect(
        clippy::disallowed_methods,
        reason = "ignores macOS closed-socket EINVAL while propagating zero-duration and other errors"
    )]
    match stream.set_read_timeout(timeout) {
        // macOS refuses socket options once the peer has closed the connection, even with
        // messages still buffered. Reads can't block then, so no timeout is needed.
        Err(err) if err.raw_os_error() == Some(libc::EINVAL) => Ok(()),
        result => result,
    }
}

/// Sets `stream`'s write timeout, ignoring macOS's `EINVAL` once the peer has closed the
/// socket. Zero-duration timeouts and other I/O errors still fail.
fn set_write_timeout(stream: &UnixStream, timeout: Option<Duration>) -> io::Result<()> {
    #[expect(
        clippy::disallowed_methods,
        reason = "ignores macOS closed-socket EINVAL while propagating zero-duration and other errors"
    )]
    match stream.set_write_timeout(timeout) {
        // macOS refuses socket options once the peer has closed the connection. Writes can't
        // block then, so no timeout is needed.
        Err(err) if err.raw_os_error() == Some(libc::EINVAL) => Ok(()),
        result => result,
    }
}

fn handle_connection(mut stream: UnixStream, shared: Arc<Shared>) {
    let _ = set_read_timeout(&stream, Some(HANDSHAKE_TIMEOUT));
    let mut decoder = Decoder::<ClientMessage>::new();
    let mut buf = [0u8; 8 * 1024];

    let hello = match read_next_client_message(&mut stream, &mut decoder, &mut buf) {
        Ok(Some(msg)) => msg,
        _ => {
            let _ = stream.shutdown(Shutdown::Both);
            return;
        }
    };

    let role = match hello {
        ClientMessage::Hello {
            protocol_version,
            role,
        } => {
            if protocol_version != PROTOCOL_VERSION {
                let _ = write_holder_message(
                    &mut stream,
                    &HolderMessage::Rejected {
                        protocol_version: PROTOCOL_VERSION,
                        reason: format!(
                            "protocol version {protocol_version} is unsupported (this holder speaks {PROTOCOL_VERSION})"
                        ),
                    },
                );
                let _ = stream.shutdown(Shutdown::Both);
                return;
            }
            match role {
                Role::Steady | Role::LinkShim => role,
                Role::Unknown(byte) => {
                    let _ = write_holder_message(
                        &mut stream,
                        &HolderMessage::Rejected {
                            protocol_version: PROTOCOL_VERSION,
                            reason: format!("role {byte} is unknown"),
                        },
                    );
                    let _ = stream.shutdown(Shutdown::Both);
                    return;
                }
            }
        }
        _ => {
            let _ = stream.shutdown(Shutdown::Both);
            return;
        }
    };

    let _ = set_read_timeout(&stream, None);
    if role == Role::LinkShim {
        serve_link(stream, decoder, &mut buf, shared);
    } else {
        serve_steady(stream, decoder, &mut buf, shared);
    }
}

/// Serves Steady's connection, which replaces the one before it.
fn serve_steady(
    mut stream: UnixStream,
    mut decoder: Decoder<ClientMessage>,
    buf: &mut [u8],
    shared: Arc<Shared>,
) {
    let Ok(mut writer_stream) = stream.try_clone() else {
        let _ = stream.shutdown(Shutdown::Both);
        return;
    };
    let Ok(handle) = stream.try_clone() else {
        let _ = stream.shutdown(Shutdown::Both);
        return;
    };

    // Serialize registration, Welcome, and evicting the previous connection so no newer
    // connection can shut this socket down before Welcome is buffered for the client.
    let handshake = shared.lock_steady_handshake();
    let Some((conn, replaced)) = shared.update(|state| state.steady_connected(handle)) else {
        drop(handshake);
        let _ = stream.shutdown(Shutdown::Both);
        return;
    };

    // Send Welcome before shutting down the replaced connection and before starting the writer,
    // so Welcome is always first on the wire and a peer that reconnects immediately cannot race
    // ahead of it. Bound the write so a stalled peer cannot hold the handshake lock indefinitely.
    let _ = set_write_timeout(&writer_stream, Some(WELCOME_WRITE_TIMEOUT));
    let welcome_result = write_welcome(&mut writer_stream);
    let _ = set_write_timeout(&writer_stream, None);
    if let Some(replaced) = replaced {
        let _ = replaced.shutdown(Shutdown::Both);
    }
    drop(handshake);
    if welcome_result.is_err() {
        close_steady(&shared, conn, &stream);
        return;
    }
    let writer_shared = Arc::clone(&shared);
    if thread::Builder::new()
        .name("holder-writer".to_owned())
        .spawn(move || connection_writer(conn, writer_stream, &writer_shared))
        .is_err()
    {
        close_steady(&shared, conn, &stream);
        return;
    }

    // Continue reading with the same decoder so messages pipelined behind Hello are preserved.
    loop {
        let Ok(Some(message)) = read_next_client_message(&mut stream, &mut decoder, buf) else {
            close_steady(&shared, conn, &stream);
            return;
        };
        let received = receive_from_steady(&shared, conn, message);
        shared.wake_terminal();
        match received {
            Received::Continue | Received::Signal(_) => {}
            Received::CloseLinks(shims) => {
                for shim in shims {
                    let _ = shim.shutdown(Shutdown::Both);
                }
            }
            Received::End => {
                // The main thread closes the socket once it has deleted the spool.
                shared.wake_accept_loop();
                return;
            }
            Received::Stop => return,
            Received::Close => {
                let _ = stream.shutdown(Shutdown::Both);
                return;
            }
        }
    }
}

/// Applies one message from Steady, and delivers the signal it asks for, if any.
///
/// The signal is sent while the state is still locked. A newer connection can't replace this
/// one in between, so a stale signal is never delivered. Nor can the child be reaped in
/// between, because the reaper takes the lock for `child_ended` first, so the signal never
/// reaches another process that reuses the child's pid.
fn receive_from_steady(
    shared: &Shared,
    conn: SteadyConn,
    message: ClientMessage,
) -> Received<UnixStream> {
    shared.update(|state| {
        let received = state.steady_message(conn, message);
        if let Received::Signal(signal) = received {
            send_child_signal(shared.child_pid, signal);
        }
        received
    })
}

/// Closes Steady's connection once it can't be read from or written to.
fn close_steady(shared: &Shared, conn: SteadyConn, stream: &UnixStream) {
    shared.update(|state| state.steady_closed(conn));
    let _ = stream.shutdown(Shutdown::Both);
}

/// Writes Steady what the state has for it, until nothing more can be.
fn connection_writer(conn: SteadyConn, mut stream: UnixStream, shared: &Shared) {
    loop {
        let messages = match shared.wait(|state| state.next_for_steady(conn)) {
            Step::Ready(messages) => messages,
            Step::Wait => continue,
            Step::Stop => return,
            Step::Close => {
                let _ = stream.shutdown(Shutdown::Both);
                return;
            }
        };
        for message in &messages {
            if write_holder_message(&mut stream, message).is_err() {
                close_steady(shared, conn, &stream);
                return;
            }
        }
        shared.wake_terminal();
    }
}

/// Serves one link shim: spools each frame it sends, and writes it what Steady replies.
fn serve_link(
    mut stream: UnixStream,
    mut decoder: Decoder<ClientMessage>,
    buf: &mut [u8],
    shared: Arc<Shared>,
) {
    let (Ok(mut writer_stream), Ok(handle)) = (stream.try_clone(), stream.try_clone()) else {
        let _ = stream.shutdown(Shutdown::Both);
        return;
    };
    let Some(link) = shared.update(|state| state.link_connected(handle)) else {
        let _ = stream.shutdown(Shutdown::Both);
        return;
    };

    // Send Welcome before starting the writer, so it is always first on the wire.
    if write_welcome(&mut writer_stream).is_err() {
        close_link(&shared, link, &stream);
        return;
    }
    let writer_shared = Arc::clone(&shared);
    if thread::Builder::new()
        .name("holder-link-writer".to_owned())
        .spawn(move || link_writer(link, writer_stream, &writer_shared))
        .is_err()
    {
        close_link(&shared, link, &stream);
        return;
    }

    while let Ok(Some(message)) = read_next_client_message(&mut stream, &mut decoder, buf) {
        match shared.wait(|state| state.link_message(link, &message)) {
            Step::Ready(()) | Step::Wait => {}
            Step::Stop | Step::Close => break,
        }
    }
    // The writer sends what is queued, then closes the connection.
    shared.update(|state| state.link_left(link));
}

/// Closes a link shim's connection that can't be written to, and drops what is queued for it.
fn close_link(shared: &Shared, link: LinkId, stream: &UnixStream) {
    shared.update(|state| state.link_closed(link));
    let _ = stream.shutdown(Shutdown::Both);
}

/// Writes a link shim what is queued for it, until nothing more can be.
fn link_writer(link: LinkId, mut stream: UnixStream, shared: &Shared) {
    loop {
        let message = match shared.wait(|state| state.next_for_link(link)) {
            Step::Ready(message) => message,
            Step::Wait => continue,
            Step::Stop => return,
            Step::Close => {
                let _ = stream.shutdown(Shutdown::Both);
                return;
            }
        };
        if write_holder_message(&mut stream, &message).is_err() {
            close_link(shared, link, &stream);
            return;
        }
    }
}

fn read_next_client_message(
    stream: &mut UnixStream,
    decoder: &mut Decoder<ClientMessage>,
    buf: &mut [u8],
) -> Result<Option<ClientMessage>, io::Error> {
    loop {
        match decoder.next_message() {
            Ok(Some(msg)) => return Ok(Some(msg)),
            Ok(None) => {}
            Err(err) => return Err(io::Error::new(io::ErrorKind::InvalidData, err)),
        }
        match stream.read(buf) {
            Ok(0) => return Ok(None),
            Ok(n) => decoder.push(&buf[..n]),
            Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
            Err(err) => return Err(err),
        }
    }
}

fn write_welcome(stream: &mut UnixStream) -> io::Result<()> {
    write_holder_message(
        stream,
        &HolderMessage::Welcome {
            protocol_version: PROTOCOL_VERSION,
        },
    )
}

fn write_holder_message(stream: &mut UnixStream, message: &HolderMessage) -> io::Result<()> {
    let frame =
        protocol::encode(message).map_err(|err| io::Error::new(io::ErrorKind::InvalidData, err))?;
    stream.write_all(&frame)?;
    stream.flush()
}

/// Signals the child's process group. The child must not be reaped yet.
fn send_child_signal(pid: i32, signal: Signal) {
    let os_sig = match signal {
        Signal::Interrupt => libc::SIGINT,
        Signal::Terminate => libc::SIGTERM,
        Signal::Kill => libc::SIGKILL,
        Signal::Hangup => libc::SIGHUP,
    };
    // SAFETY: `kill` takes no pointers, and the caller guarantees `pid` is unreaped.
    unsafe {
        if libc::kill(-pid, os_sig) == -1
            && io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH)
        {
            let _ = libc::kill(pid, os_sig);
        }
    }
}

fn remove_spool_files(spool_path: &Path) {
    let _ = fs::remove_file(spool_path);
    let mut tmp_name = spool_path.file_name().unwrap_or_default().to_os_string();
    tmp_name.push(".tmp");
    let _ = fs::remove_file(spool_path.with_file_name(tmp_name));
}

fn admit_peer(stream: UnixStream, own_uid: u32) -> Option<UnixStream> {
    match peer_uid(&stream) {
        Ok(uid) if uid == own_uid => Some(stream),
        _ => {
            let _ = stream.shutdown(Shutdown::Both);
            None
        }
    }
}

#[cfg(any(target_os = "linux", target_os = "android"))]
fn peer_uid(stream: &UnixStream) -> io::Result<u32> {
    let mut cred = libc::ucred {
        pid: 0,
        uid: 0,
        gid: 0,
    };
    let mut len = std::mem::size_of::<libc::ucred>() as libc::socklen_t;
    // SAFETY: `cred` and `len` are valid for writes, and `len` is `cred`'s size.
    let result = unsafe {
        libc::getsockopt(
            stream.as_raw_fd(),
            libc::SOL_SOCKET,
            libc::SO_PEERCRED,
            (&raw mut cred).cast(),
            &mut len,
        )
    };
    if result != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(cred.uid)
}

#[cfg(not(any(target_os = "linux", target_os = "android")))]
fn peer_uid(stream: &UnixStream) -> io::Result<u32> {
    let mut uid: libc::uid_t = 0;
    let mut gid: libc::gid_t = 0;
    // SAFETY: `uid` and `gid` are valid for writes.
    let result = unsafe { libc::getpeereid(stream.as_raw_fd(), &mut uid, &mut gid) };
    if result != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(uid)
}

fn cloexec_pipe() -> io::Result<(OwnedFd, OwnedFd)> {
    let mut fds = [0 as RawFd; 2];
    // SAFETY: `fds` is a valid 2-element array for pipe(2).
    if unsafe { libc::pipe(fds.as_mut_ptr()) } != 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: Both fds were just created by pipe(2).
    let rx = unsafe { OwnedFd::from_raw_fd(fds[0]) };
    let tx = unsafe { OwnedFd::from_raw_fd(fds[1]) };
    set_cloexec(rx.as_raw_fd())?;
    set_cloexec(tx.as_raw_fd())?;
    Ok((rx, tx))
}

fn ensure_fd_above_stdio(fd: OwnedFd) -> io::Result<OwnedFd> {
    if fd.as_raw_fd() > libc::STDERR_FILENO {
        return Ok(fd);
    }
    // SAFETY: `fd` is a valid open descriptor; F_DUPFD_CLOEXEC duplicates it to >= 3.
    let dup = unsafe {
        libc::fcntl(
            fd.as_raw_fd(),
            libc::F_DUPFD_CLOEXEC,
            libc::STDERR_FILENO + 1,
        )
    };
    if dup < 0 {
        return Err(io::Error::last_os_error());
    }
    drop(fd);
    // SAFETY: `dup` was just returned by fcntl(F_DUPFD_CLOEXEC).
    Ok(unsafe { OwnedFd::from_raw_fd(dup) })
}

fn nonblocking_cloexec_pipe() -> io::Result<(OwnedFd, OwnedFd)> {
    let (rx, tx) = cloexec_pipe()?;
    set_nonblocking(rx.as_raw_fd())?;
    set_nonblocking(tx.as_raw_fd())?;
    Ok((rx, tx))
}

pub(crate) fn set_cloexec(fd: RawFd) -> io::Result<()> {
    // SAFETY: valid open fd.
    let flags = unsafe { libc::fcntl(fd, libc::F_GETFD) };
    if flags < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: valid open fd.
    if unsafe { libc::fcntl(fd, libc::F_SETFD, flags | libc::FD_CLOEXEC) } < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

pub(crate) fn set_nonblocking(fd: RawFd) -> io::Result<()> {
    // SAFETY: valid open fd.
    let flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
    if flags < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: valid open fd.
    if unsafe { libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) } < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

fn reap_child(pid: libc::pid_t) {
    let mut status: libc::c_int = 0;
    loop {
        // SAFETY: waiting on a direct child pid we just forked.
        let rc = unsafe { libc::waitpid(pid, &mut status, 0) };
        if rc >= 0 {
            return;
        }
        if io::Error::last_os_error().kind() != io::ErrorKind::Interrupted {
            return;
        }
    }
}

fn redirect_stdio_to_dev_null() {
    // SAFETY: "/dev/null" is a valid NUL-terminated path; dup2 redirects stdin/stdout/stderr.
    unsafe {
        let fd = libc::open(c"/dev/null".as_ptr(), libc::O_RDWR);
        if fd >= 0 {
            let _ = libc::dup2(fd, libc::STDIN_FILENO);
            let _ = libc::dup2(fd, libc::STDOUT_FILENO);
            let _ = libc::dup2(fd, libc::STDERR_FILENO);
            if fd > libc::STDERR_FILENO {
                libc::close(fd);
            }
        }
    }
}

fn ignore_sigpipe() {
    // SAFETY: Ignoring SIGPIPE prevents broken client/child pipes from killing the holder.
    unsafe {
        libc::signal(libc::SIGPIPE, libc::SIG_IGN);
    }
}

unsafe fn write_raw_all(fd: RawFd, mut bytes: &[u8]) {
    while !bytes.is_empty() {
        // SAFETY: caller ensures `fd` is open and valid.
        let written = unsafe { libc::write(fd, bytes.as_ptr().cast(), bytes.len()) };
        if written <= 0 {
            return;
        }
        bytes = &bytes[written as usize..];
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn set_read_timeout_rejects_zero_and_drains_a_closed_socket() {
        let (mut stream, mut peer) = UnixStream::pair().unwrap();
        let err = set_read_timeout(&stream, Some(Duration::ZERO)).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidInput);
        assert_eq!(err.raw_os_error(), None);

        peer.write_all(b"buffered").unwrap();
        drop(peer);

        set_read_timeout(&stream, Some(Duration::from_secs(10))).unwrap();
        let mut bytes = Vec::new();
        stream.read_to_end(&mut bytes).unwrap();
        assert_eq!(bytes, b"buffered");
        set_read_timeout(&stream, None).unwrap();
    }

    #[test]
    fn set_write_timeout_rejects_zero_and_allows_a_closed_socket() {
        let (stream, peer) = UnixStream::pair().unwrap();
        let err = set_write_timeout(&stream, Some(Duration::ZERO)).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidInput);
        assert_eq!(err.raw_os_error(), None);

        drop(peer);

        set_write_timeout(&stream, Some(Duration::from_secs(10))).unwrap();
        set_write_timeout(&stream, None).unwrap();
    }

    #[test]
    fn welcome_is_received_before_eof_after_shutdown_both() {
        let (mut server, mut client) = UnixStream::pair().unwrap();
        write_welcome(&mut server).unwrap();
        server.shutdown(Shutdown::Both).unwrap();

        let mut bytes = Vec::new();
        client.read_to_end(&mut bytes).unwrap();
        let mut decoder = Decoder::<HolderMessage>::new();
        decoder.push(&bytes);
        assert_eq!(
            decoder.next_message().unwrap(),
            Some(HolderMessage::Welcome {
                protocol_version: PROTOCOL_VERSION,
            })
        );
        assert_eq!(decoder.next_message().unwrap(), None);
    }
}
