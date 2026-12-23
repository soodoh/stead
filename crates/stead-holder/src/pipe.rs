//! The pipe holder runtime: owns one headless child process's stdio pipes, drains output
//! into a durable [`Spool`], delivers each input command at most once, retains exit status
//! until acknowledged, relays link frames between the child's link shims and Steady, and
//! serves holder protocol v0 on its Unix socket (ADR 0007).

use std::collections::{BTreeMap, HashMap, HashSet};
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
use std::sync::mpsc::{self, Sender, SyncSender};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::thread;
use std::time::Duration;

use serde::{Deserialize, Serialize};

use crate::paths::{HolderId, HolderPaths, SOCKET_ENV, effective_uid};
use crate::protocol::{
    self, ClientMessage, Decoder, HolderMessage, PROTOCOL_VERSION, Role, Signal,
};
use crate::spool::{
    CommandId, ExitStatus, LinkId, MAX_LINK_FRAME_LEN, OutputStream, Record, Seq, Spool, SpoolError,
};

/// Size of the read buffer for draining child stdout and stderr pipes.
const PIPE_READ_BUF_LEN: usize = 64 * 1024;
/// Maximum number of spool records fetched per lock acquisition when streaming to Steady.
const STREAM_BATCH_RECORDS: usize = 64;
/// How long an incoming connection has to send its initial `Hello` frame.
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(5);
/// How many messages may wait for a link shim to read them before the holder drops it.
const LINK_QUEUE_LEN: usize = 64;

/// Plain-data specification of the child process a pipe holder runs.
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
    /// Environment variables to set on the child process, layered on top of the inherited
    /// environment. The holder sets [`SOCKET_ENV`] over them.
    #[serde(default)]
    pub env: BTreeMap<String, String>,
    /// Working directory for the child process.
    pub cwd: PathBuf,
}

impl SpawnSpec {
    /// Creates a minimal spawn spec with the given executable and working directory.
    pub fn new(binary: impl Into<PathBuf>, cwd: impl Into<PathBuf>) -> Self {
        Self {
            binary: binary.into(),
            args: Vec::new(),
            env: BTreeMap::new(),
            cwd: cwd.into(),
        }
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

/// Complete configuration passed to `steady hold` to launch one pipe holder.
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
}

/// Why starting or running a pipe holder failed.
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

/// Starts a detached pipe holder by double-forking around `setsid`.
///
/// The intermediate child exits immediately so the grandchild is reparented to init, is not
/// a session leader (and therefore cannot acquire a controlling terminal), and outlives its
/// caller.
///
/// Returns once the grandchild has created its spool, bound its Unix socket, and spawned
/// the child process, or returns an error if any startup step failed.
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

    let (ready_rx, ready_tx) = cloexec_pipe()?;
    // Keep ready_tx above STDERR_FILENO so redirecting stdio to /dev/null never clobbers it
    // even when the caller invoked `steady hold` with closed fds 0..=2.
    let ready_tx = ensure_fd_above_stdio(ready_tx)?;
    let ready_rx_raw = ready_rx.as_raw_fd();
    let ready_tx_raw = ready_tx.as_raw_fd();

    // SAFETY: Caller guarantees the process is single-threaded.
    let first_pid = unsafe { libc::fork() };
    if first_pid < 0 {
        return Err(io::Error::last_os_error().into());
    }
    if first_pid > 0 {
        // Original parent: close write end, reap intermediate child, read readiness status.
        drop(ready_tx);
        reap_child(first_pid);
        let mut rx = fs::File::from(ready_rx);
        let mut status = String::new();
        rx.read_to_string(&mut status)?;
        let line = status.trim();
        if let Some(pid_str) = line.strip_prefix("OK:") {
            let pid: u32 = pid_str
                .parse()
                .map_err(|_| HoldError::Startup(format!("invalid holder pid: {pid_str:?}")))?;
            return Ok(HoldStarted {
                pid,
                socket: config.paths.socket,
                spool: config.paths.spool,
            });
        }
        if let Some(err) = line.strip_prefix("ERR:") {
            return Err(HoldError::Startup(err.to_owned()));
        }
        return Err(HoldError::Startup(
            "holder exited before becoming ready".to_owned(),
        ));
    }

    // Intermediate child: close read end, call setsid, fork again, and exit immediately.
    // Use only async-signal-safe syscalls between fork and _exit.
    // SAFETY: valid open fd from cloexec_pipe.
    unsafe {
        libc::close(ready_rx_raw);
        if libc::setsid() == -1 {
            write_raw_all(ready_tx_raw, b"ERR:setsid failed\n");
            libc::close(ready_tx_raw);
            libc::_exit(1);
        }
        let second_pid = libc::fork();
        if second_pid < 0 {
            write_raw_all(ready_tx_raw, b"ERR:second fork failed\n");
            libc::close(ready_tx_raw);
            libc::_exit(1);
        }
        if second_pid > 0 {
            libc::_exit(0);
        }
    }

    // Detached grandchild: now runs in its own session, not a session leader, reparented to init.
    // Forget ready_rx (already closed above) so Drop doesn't double-close it.
    std::mem::forget(ready_rx);
    redirect_stdio_to_dev_null();
    ignore_sigpipe();

    let exit_code = run_grandchild(&config, ready_tx);
    std::process::exit(exit_code);
}

fn run_grandchild(config: &HoldConfig, ready_tx: OwnedFd) -> i32 {
    let mut ready = fs::File::from(ready_tx);
    let (listener, spool, child) = match start_holder_resources(config) {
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

    match serve_pipe_holder(listener, spool, child, &config.paths) {
        Ok(()) => 0,
        Err(_) => 1,
    }
}

/// Creates the spool, binds the Unix socket, and spawns the child process.
/// Cleans up any partially created files if a later step fails.
fn start_holder_resources(config: &HoldConfig) -> Result<(UnixListener, Spool, Child), HoldError> {
    let spool = Spool::create(&config.paths.spool)?;
    let listener = match bind_holder_socket(&config.paths.socket) {
        Ok(listener) => listener,
        Err(err) => {
            drop(spool);
            remove_spool_files(&config.paths.spool);
            return Err(err.into());
        }
    };
    let child = match spawn_child(&config.spawn, &config.paths.socket) {
        Ok(child) => child,
        Err(err) => {
            drop(listener);
            let _ = fs::remove_file(&config.paths.socket);
            drop(spool);
            remove_spool_files(&config.paths.spool);
            return Err(err.into());
        }
    };
    Ok((listener, spool, child))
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

fn spawn_child(spec: &SpawnSpec, socket: &Path) -> io::Result<Child> {
    let mut cmd = Command::new(&spec.binary);
    cmd.args(&spec.args)
        .envs(&spec.env)
        .env(SOCKET_ENV, socket)
        .current_dir(&spec.cwd)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    // SAFETY: `setpgid` is async-signal-safe and places the child in its own process group
    // so signals forwarded by the holder reach the child group without affecting the holder.
    unsafe {
        cmd.pre_exec(|| {
            if libc::setpgid(0, 0) == -1 {
                return Err(io::Error::last_os_error());
            }
            Ok(())
        });
    }
    cmd.spawn()
}

struct StdinCommand {
    command_id: CommandId,
    bytes: Vec<u8>,
}

struct Shared {
    state: Mutex<HolderState>,
    cv: Condvar,
    child_pid: Mutex<Option<i32>>,
    stdin_tx: Mutex<Option<Sender<StdinCommand>>>,
    wakeup_tx: OwnedFd,
}

struct HolderState {
    spool: Option<Spool>,
    seen_commands: HashSet<CommandId>,
    exit_seq: Option<Seq>,
    active_gen: u64,
    active_conn: Option<ActiveConn>,
    /// The id of the newest link shim connection.
    last_link: LinkId,
    links: HashMap<LinkId, Link>,
    shutting_down: bool,
}

/// A connected link shim.
struct Link {
    /// What its writer thread sends it.
    outbound: SyncSender<HolderMessage>,
    stream: UnixStream,
}

struct ActiveConn {
    generation: u64,
    stream: UnixStream,
    pending_read_from: Option<Seq>,
    streaming_cursor: Option<Seq>,
    closed: bool,
}

impl Shared {
    fn lock_state(&self) -> MutexGuard<'_, HolderState> {
        self.state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn wake_accept_loop(&self) {
        let byte = [1u8; 1];
        // SAFETY: wakeup_tx is a valid non-blocking pipe write fd.
        unsafe {
            let _ = libc::write(self.wakeup_tx.as_raw_fd(), byte.as_ptr().cast(), 1);
        }
    }
}

fn serve_pipe_holder(
    listener: UnixListener,
    spool: Spool,
    mut child: Child,
    paths: &HolderPaths,
) -> Result<(), HoldError> {
    listener.set_nonblocking(true)?;
    let (wakeup_rx, wakeup_tx) = nonblocking_cloexec_pipe()?;

    let child_pid =
        i32::try_from(child.id()).map_err(|_| io::Error::other("child pid does not fit in i32"))?;
    let child_stdin = child
        .stdin
        .take()
        .ok_or_else(|| io::Error::other("child stdin pipe missing"))?;
    let child_stdout = child
        .stdout
        .take()
        .ok_or_else(|| io::Error::other("child stdout pipe missing"))?;
    let child_stderr = child
        .stderr
        .take()
        .ok_or_else(|| io::Error::other("child stderr pipe missing"))?;

    let (stdin_tx, stdin_rx) = mpsc::channel::<StdinCommand>();

    let shared = Arc::new(Shared {
        state: Mutex::new(HolderState {
            spool: Some(spool),
            seen_commands: HashSet::new(),
            exit_seq: None,
            active_gen: 0,
            active_conn: None,
            last_link: 0,
            links: HashMap::new(),
            shutting_down: false,
        }),
        cv: Condvar::new(),
        child_pid: Mutex::new(Some(child_pid)),
        stdin_tx: Mutex::new(Some(stdin_tx)),
        wakeup_tx,
    });

    let stdout_handle = {
        let shared = Arc::clone(&shared);
        thread::Builder::new()
            .name("holder-stdout".to_owned())
            .spawn(move || drain_pipe(child_stdout, OutputStream::Stdout, &shared))?
    };

    let stderr_handle = {
        let shared = Arc::clone(&shared);
        thread::Builder::new()
            .name("holder-stderr".to_owned())
            .spawn(move || drain_pipe(child_stderr, OutputStream::Stderr, &shared))?
    };

    let stdin_handle = {
        let shared = Arc::clone(&shared);
        thread::Builder::new()
            .name("holder-stdin".to_owned())
            .spawn(move || run_stdin_writer(child_stdin, stdin_rx, &shared))?
    };

    let reaper_handle = {
        let shared = Arc::clone(&shared);
        thread::Builder::new()
            .name("holder-reaper".to_owned())
            .spawn(move || {
                reap_and_record_exit(
                    child,
                    child_pid,
                    stdout_handle,
                    stderr_handle,
                    stdin_handle,
                    &shared,
                );
            })?
    };

    let own_uid = effective_uid();
    let accept_result = accept_loop(&listener, wakeup_rx.as_raw_fd(), own_uid, &shared);

    // Clean up listener and socket first so no new client can connect during teardown.
    drop(listener);
    let _ = fs::remove_file(&paths.socket);

    // Drop the spool (releasing its flock) and delete its file before closing the client
    // socket, so a client waiting for EOF after acknowledging exit sees cleanup complete.
    let active_conn = {
        let mut state = shared.lock_state();
        state.shutting_down = true;
        let spool = state.spool.take();
        drop(spool);
        remove_spool_files(&paths.spool);
        state.active_conn.take()
    };
    if let Some(conn) = active_conn {
        let _ = conn.stream.shutdown(Shutdown::Both);
    }
    shared.cv.notify_all();

    let _ = reaper_handle.join();
    accept_result
}

fn accept_loop(
    listener: &UnixListener,
    wakeup_rx_fd: RawFd,
    own_uid: u32,
    shared: &Arc<Shared>,
) -> Result<(), HoldError> {
    let listener_fd = listener.as_raw_fd();
    loop {
        if shared.lock_state().shutting_down {
            return Ok(());
        }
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
                let record = Record::Output {
                    stream,
                    bytes: buf[..n].to_vec(),
                };
                let mut state = shared.lock_state();
                if let Some(spool) = state.spool.as_mut() {
                    let _ = spool.append(&record);
                }
                shared.cv.notify_all();
            }
            Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
            Err(_) => return,
        }
    }
}

fn run_stdin_writer(
    mut child_stdin: impl Write,
    rx: mpsc::Receiver<StdinCommand>,
    shared: &Shared,
) {
    while let Ok(StdinCommand { command_id, bytes }) = rx.recv() {
        if child_stdin
            .write_all(&bytes)
            .and_then(|()| child_stdin.flush())
            .is_err()
        {
            return;
        }
        let mut state = shared.lock_state();
        if let Some(spool) = state.spool.as_mut()
            && spool.append(&Record::InputWritten { command_id }).is_ok()
        {
            let _ = spool.sync();
        }
        shared.cv.notify_all();
    }
}

fn reap_and_record_exit(
    mut child: Child,
    child_pid: i32,
    stdout_handle: thread::JoinHandle<()>,
    stderr_handle: thread::JoinHandle<()>,
    stdin_handle: thread::JoinHandle<()>,
    shared: &Shared,
) {
    // Wait without reaping first so we can clear `child_pid` before the OS can reuse it.
    wait_unreaped(child_pid);
    {
        let mut pid = shared
            .child_pid
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        *pid = None;
    }
    let exit_status = match child.wait() {
        Ok(status) => convert_exit_status(status),
        Err(_) => ExitStatus::Code(-1),
    };
    // Close the stdin channel so any in-flight write finishes and stdin_writer exits.
    {
        let mut tx = shared
            .stdin_tx
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        *tx = None;
    }
    // Drain all remaining stdout/stderr and in-flight input_written before appending Exit.
    let _ = stdout_handle.join();
    let _ = stderr_handle.join();
    let _ = stdin_handle.join();

    let mut state = shared.lock_state();
    if let Some(spool) = state.spool.as_mut()
        && let Ok(seq) = spool.append(&Record::Exit {
            status: exit_status,
        })
    {
        let _ = spool.sync();
        state.exit_seq = Some(seq);
    }
    shared.cv.notify_all();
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

fn handle_connection(mut stream: UnixStream, shared: Arc<Shared>) {
    let _ = stream.set_read_timeout(Some(HANDSHAKE_TIMEOUT));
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

    let _ = stream.set_read_timeout(None);
    if role == Role::LinkShim {
        serve_link(stream, decoder, &mut buf, &shared);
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
    let Ok(closer_stream) = stream.try_clone() else {
        let _ = stream.shutdown(Shutdown::Both);
        return;
    };

    // Replace any previous active Steady connection cleanly.
    let generation = {
        let mut state = shared.lock_state();
        if state.shutting_down {
            let _ = stream.shutdown(Shutdown::Both);
            return;
        }
        state.active_gen += 1;
        let generation = state.active_gen;
        if let Some(old) = state.active_conn.replace(ActiveConn {
            generation,
            stream: closer_stream,
            pending_read_from: None,
            streaming_cursor: None,
            closed: false,
        }) {
            let _ = old.stream.shutdown(Shutdown::Both);
        }
        shared.cv.notify_all();
        generation
    };

    // Send Welcome before starting the streaming writer so Welcome is always first on the wire.
    if write_holder_message(
        &mut writer_stream,
        &HolderMessage::Welcome {
            protocol_version: PROTOCOL_VERSION,
        },
    )
    .is_err()
    {
        close_connection_gen(&shared, generation, &stream);
        return;
    }

    let writer_shared = Arc::clone(&shared);
    if thread::Builder::new()
        .name("holder-writer".to_owned())
        .spawn(move || connection_writer(generation, writer_stream, writer_shared))
        .is_err()
    {
        close_connection_gen(&shared, generation, &stream);
        return;
    }

    // Continue reading with the same decoder so messages pipelined behind Hello are preserved.
    loop {
        let message = match read_next_client_message(&mut stream, &mut decoder, buf) {
            Ok(Some(msg)) => msg,
            Ok(None) | Err(_) => {
                close_connection_gen(&shared, generation, &stream);
                return;
            }
        };

        match message {
            ClientMessage::ReadFrom { cursor } => {
                let mut state = shared.lock_state();
                if state.shutting_down {
                    return;
                }
                let Some(conn) = state.active_conn.as_mut() else {
                    return;
                };
                if conn.generation != generation {
                    return;
                }
                conn.pending_read_from = Some(cursor);
                shared.cv.notify_all();
            }
            ClientMessage::Acknowledge { seq } => {
                let mut trigger_shutdown = false;
                let mut protocol_violation = false;
                {
                    let mut state = shared.lock_state();
                    if state.shutting_down {
                        return;
                    }
                    let is_active = state
                        .active_conn
                        .as_ref()
                        .is_some_and(|c| c.generation == generation);
                    if !is_active {
                        return;
                    }
                    let exit_seq = state.exit_seq;
                    if let Some(spool) = state.spool.as_mut() {
                        match spool.acknowledge(seq) {
                            Ok(()) => {
                                if let Some(exit) = exit_seq
                                    && seq >= exit
                                {
                                    state.shutting_down = true;
                                    shared.cv.notify_all();
                                    trigger_shutdown = true;
                                }
                            }
                            Err(_) => {
                                protocol_violation = true;
                            }
                        }
                    }
                }
                if trigger_shutdown {
                    shared.wake_accept_loop();
                    // Leave the socket open until main finishes deleting the spool and shuts it down.
                    return;
                }
                if protocol_violation {
                    close_connection_gen(&shared, generation, &stream);
                    return;
                }
            }
            ClientMessage::WriteInput { command_id, bytes } => {
                // Reject command ids that cannot be recorded in the frozen v1 spool before
                // writing anything to child stdin.
                if command_id.as_str().len() > crate::spool::MAX_RECORD_PAYLOAD_LEN {
                    close_connection_gen(&shared, generation, &stream);
                    return;
                }
                let should_write = {
                    let mut state = shared.lock_state();
                    if state.shutting_down {
                        return;
                    }
                    let is_active = state
                        .active_conn
                        .as_ref()
                        .is_some_and(|c| c.generation == generation);
                    if !is_active {
                        return;
                    }
                    state.seen_commands.insert(command_id.clone())
                };
                if should_write {
                    let tx = shared
                        .stdin_tx
                        .lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner());
                    if let Some(tx) = tx.as_ref() {
                        let _ = tx.send(StdinCommand { command_id, bytes });
                    }
                }
            }
            ClientMessage::Signal { signal } => {
                let is_active = {
                    let state = shared.lock_state();
                    !state.shutting_down
                        && state
                            .active_conn
                            .as_ref()
                            .is_some_and(|c| c.generation == generation)
                };
                if !is_active {
                    return;
                }
                send_child_signal(&shared, signal);
            }
            ClientMessage::LinkReply { link, bytes } => {
                let mut state = shared.lock_state();
                let is_active = !state.shutting_down
                    && state
                        .active_conn
                        .as_ref()
                        .is_some_and(|c| c.generation == generation);
                if !is_active {
                    return;
                }
                relay_reply(&mut state, link, bytes);
            }
            // A second Hello, or a link shim's frame.
            ClientMessage::Hello { .. } | ClientMessage::LinkFrame { .. } => {
                close_connection_gen(&shared, generation, &stream);
                return;
            }
        }
    }
}

/// Serves one link shim: spools each frame it sends, and writes it what Steady replies.
fn serve_link(
    mut stream: UnixStream,
    mut decoder: Decoder<ClientMessage>,
    buf: &mut [u8],
    shared: &Shared,
) {
    let (Ok(writer_stream), Ok(closer_stream)) = (stream.try_clone(), stream.try_clone()) else {
        let _ = stream.shutdown(Shutdown::Both);
        return;
    };
    let (outbound, queued) = mpsc::sync_channel(LINK_QUEUE_LEN);
    // Queued before the link is listed, so Welcome is always first on the wire.
    let _ = outbound.send(HolderMessage::Welcome {
        protocol_version: PROTOCOL_VERSION,
    });
    let link = {
        let mut state = shared.lock_state();
        if state.shutting_down {
            let _ = stream.shutdown(Shutdown::Both);
            return;
        }
        state.last_link += 1;
        let link = state.last_link;
        state.links.insert(
            link,
            Link {
                outbound: outbound.clone(),
                stream: closer_stream,
            },
        );
        link
    };
    let writer = thread::Builder::new()
        .name("holder-link-writer".to_owned())
        .spawn(move || link_writer(writer_stream, &queued));

    if writer.is_ok() {
        while let Ok(Some(ClientMessage::LinkFrame { bytes })) =
            read_next_client_message(&mut stream, &mut decoder, buf)
        {
            if !queue_link_frame(shared, link, bytes) {
                break;
            }
            if outbound.send(HolderMessage::LinkQueued).is_err() {
                break;
            }
        }
    }
    // The writer sends what is queued, then closes the connection.
    shared.lock_state().links.remove(&link);
}

/// Spools a link shim's frame durably, or returns `false` if it can't be queued.
fn queue_link_frame(shared: &Shared, link: LinkId, bytes: Vec<u8>) -> bool {
    if bytes.len() > MAX_LINK_FRAME_LEN {
        return false;
    }
    let mut state = shared.lock_state();
    // Acknowledging the exit removes the spool, so a frame after it would be lost.
    if state.shutting_down || state.exit_seq.is_some() {
        return false;
    }
    let Some(spool) = state.spool.as_mut() else {
        return false;
    };
    let queued = spool.append(&Record::LinkFrame { link, bytes }).is_ok() && spool.sync().is_ok();
    shared.cv.notify_all();
    queued
}

/// Passes Steady's frame to a link shim, if it is still connected. It never waits for the
/// shim, so one that doesn't read can't stall Steady's connection: it is dropped instead.
fn relay_reply(state: &mut HolderState, link: LinkId, bytes: Vec<u8>) {
    let Some(shim) = state.links.get(&link) else {
        return;
    };
    if shim
        .outbound
        .try_send(HolderMessage::LinkFrame { bytes })
        .is_err()
    {
        let _ = shim.stream.shutdown(Shutdown::Both);
        state.links.remove(&link);
    }
}

/// Writes a link shim what is queued for it, until nothing more can be.
fn link_writer(mut stream: UnixStream, queued: &mpsc::Receiver<HolderMessage>) {
    for message in queued {
        if write_holder_message(&mut stream, &message).is_err() {
            break;
        }
    }
    let _ = stream.shutdown(Shutdown::Both);
}

fn close_connection_gen(shared: &Shared, generation: u64, stream: &UnixStream) {
    let mut state = shared.lock_state();
    if let Some(conn) = state.active_conn.as_mut()
        && conn.generation == generation
    {
        conn.closed = true;
        shared.cv.notify_all();
    }
    drop(state);
    let _ = stream.shutdown(Shutdown::Both);
}

fn connection_writer(generation: u64, mut stream: UnixStream, shared: Arc<Shared>) {
    enum Outbound {
        CursorOutOfRange {
            cursor: Seq,
            acknowledged: Seq,
            last: Seq,
        },
        Records(Vec<crate::spool::SpooledRecord>),
        SpoolFailed,
    }

    loop {
        let outbound = {
            let mut state = shared.lock_state();
            loop {
                if state.shutting_down {
                    return;
                }
                let Some(conn) = state.active_conn.as_ref() else {
                    return;
                };
                if conn.generation != generation || conn.closed {
                    return;
                }
                let has_read_from = conn.pending_read_from.is_some();
                let has_records = match (conn.streaming_cursor, state.spool.as_ref()) {
                    (Some(cursor), Some(spool)) => {
                        spool.last_seq() > cursor.max(spool.acknowledged())
                    }
                    _ => false,
                };
                if has_read_from || has_records {
                    break;
                }
                state = shared
                    .cv
                    .wait(state)
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
            }

            if state.shutting_down {
                return;
            }
            let pending = match state.active_conn.as_mut() {
                Some(conn) if conn.generation == generation && !conn.closed => {
                    conn.pending_read_from.take()
                }
                _ => return,
            };

            let next_cursor = if let Some(cursor) = pending {
                let Some(spool) = state.spool.as_ref() else {
                    return;
                };
                let ack = spool.acknowledged();
                let last = spool.last_seq();
                if cursor < ack || cursor > last {
                    if let Some(conn) = state.active_conn.as_mut()
                        && conn.generation == generation
                    {
                        conn.streaming_cursor = None;
                    }
                    Some(Err((cursor, ack, last)))
                } else {
                    if let Some(conn) = state.active_conn.as_mut()
                        && conn.generation == generation
                    {
                        conn.streaming_cursor = Some(cursor);
                    }
                    Some(Ok(cursor))
                }
            } else {
                match state.active_conn.as_ref() {
                    Some(conn) if conn.generation == generation && !conn.closed => {
                        conn.streaming_cursor.map(Ok)
                    }
                    _ => return,
                }
            };

            match next_cursor {
                None => continue,
                Some(Err((cursor, acknowledged, last))) => Outbound::CursorOutOfRange {
                    cursor,
                    acknowledged,
                    last,
                },
                Some(Ok(cursor)) => {
                    let Some(spool) = state.spool.as_mut() else {
                        return;
                    };
                    let read_cursor = cursor.max(spool.acknowledged());
                    match spool.read_from(read_cursor, STREAM_BATCH_RECORDS) {
                        Ok(batch) => {
                            if let Some(last_rec) = batch.last()
                                && let Some(conn) = state.active_conn.as_mut()
                                && conn.generation == generation
                            {
                                conn.streaming_cursor = Some(last_rec.seq);
                            }
                            if batch.is_empty() {
                                continue;
                            }
                            Outbound::Records(batch)
                        }
                        Err(_) => Outbound::SpoolFailed,
                    }
                }
            }
        };

        // Perform all socket writes outside the mutex so slow clients never stall spool appends.
        let write_result = match outbound {
            Outbound::SpoolFailed => {
                close_connection_gen(&shared, generation, &stream);
                return;
            }
            Outbound::CursorOutOfRange {
                cursor,
                acknowledged,
                last,
            } => write_holder_message(
                &mut stream,
                &HolderMessage::CursorOutOfRange {
                    cursor,
                    acknowledged,
                    last,
                },
            ),
            Outbound::Records(records) => {
                let mut res = Ok(());
                for record in records {
                    if let Err(err) =
                        write_holder_message(&mut stream, &HolderMessage::Record(record))
                    {
                        res = Err(err);
                        break;
                    }
                }
                res
            }
        };

        if write_result.is_err() {
            close_connection_gen(&shared, generation, &stream);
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

fn write_holder_message(stream: &mut UnixStream, message: &HolderMessage) -> io::Result<()> {
    let frame =
        protocol::encode(message).map_err(|err| io::Error::new(io::ErrorKind::InvalidData, err))?;
    stream.write_all(&frame)?;
    stream.flush()
}

fn send_child_signal(shared: &Shared, signal: Signal) {
    let os_sig = match signal {
        Signal::Interrupt => libc::SIGINT,
        Signal::Terminate => libc::SIGTERM,
        Signal::Kill => libc::SIGKILL,
        Signal::Hangup => libc::SIGHUP,
    };
    let pid = shared
        .child_pid
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let Some(pid) = *pid else {
        return;
    };
    // SAFETY: `pid` is guaranteed unreaped while locked in `shared.child_pid`.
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

fn set_cloexec(fd: RawFd) -> io::Result<()> {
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

fn set_nonblocking(fd: RawFd) -> io::Result<()> {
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
