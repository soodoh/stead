//! Shows notifications on macOS through the companion `Stead Notifier.app` bundle over a local
//! Unix socket (`notifier.sock`).
//!
//! Steady listens on [`Paths::notifier_socket`](crate::paths::Paths::notifier_socket) (admitting
//! only connections from Steady's own user via [`listener::admit`]) and launches `Stead
//! Notifier.app` via macOS LaunchServices (`open -g -n -a`). When the user clicks a notification,
//! macOS relaunches `Stead Notifier.app` if needed, which connects back to Steady's local socket
//! and sends `clicked <id>` into Steady's [`ClickRouter`](super::clicks::ClickRouter) — surviving
//! Steady restarts and using the 10-minute click buffer when no `stead` client is connected.
//!
//! With no Aqua GUI session (for example, Steady started over SSH or outside a desktop login
//! session), this sink stays quiet and reports the diagnostic reason through [`Sink::status`] for
//! `doctor`.

use std::collections::HashMap;
use std::fs;
use std::io;
use std::net::Shutdown;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex, PoisonError};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use stead_protocol::notification::{NotificationClicked, NotificationObject};
use stead_protocol::notifier::{
    DaemonMessage, NotifierMessage, NotifierStatus, PROTOCOL_VERSION, notification_id,
    parse_notification_id, read_message, write_message,
};

use super::decision::Notification;
use super::sink::{BackendState, BackendStatus, OnClick, Sink};
use crate::listener;
use crate::paths::effective_uid;
use crate::profile::Variables;

/// Backend identifier reported to `doctor` diagnostics.
pub const BACKEND_NAME: &str = "UNUserNotificationCenter";

/// App bundle directory name installed under `libexec/stead/`.
pub const APP_BUNDLE_NAME: &str = "Stead Notifier.app";

/// Relative executable path inside `Stead Notifier.app`.
const APP_EXECUTABLE_REL: &str = "Contents/MacOS/stead-notifier";

/// Environment variable that overrides the path to `Stead Notifier.app`.
pub const APP_ENV_VAR: &str = "STEAD_NOTIFIER_APP";

/// How long Steady waits for a launched `Stead Notifier.app` to connect before reporting it
/// unavailable.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);

/// How long [`MacosSink::drop`] waits for the worker thread to finish stopping.
const STOP_TIMEOUT: Duration = Duration::from_secs(2);

/// How long writing a single IPC frame to `Stead Notifier.app` may block before the peer is
/// treated as wedged and dropped.
const WRITE_TIMEOUT: Duration = Duration::from_secs(2);

/// Checks whether the current process has access to a macOS Aqua GUI session.
///
/// Uses `Security.framework`'s `SessionGetInfo(callerSecuritySession, ...)` and checks
/// `sessionHasGraphicAccess`, which is `false` for headless daemons and remote SSH logins even
/// when another user session is logged into the physical display.
#[cfg(target_os = "macos")]
pub fn check_aqua_session() -> Result<(), String> {
    use objc2_security::{
        SecuritySessionId, SessionAttributeBits, SessionGetInfo, callerSecuritySession,
        errSessionSuccess,
    };

    let mut session_id: SecuritySessionId = 0;
    let mut attributes = SessionAttributeBits::empty();
    // SAFETY: `session_id` and `attributes` are valid writable out-pointers for `SessionGetInfo`.
    let status = unsafe {
        SessionGetInfo(
            callerSecuritySession,
            &raw mut session_id,
            &raw mut attributes,
        )
    };
    if status != errSessionSuccess {
        return Err(format!(
            "cannot query macOS security session (OSStatus {status}); notifications require an Aqua GUI session"
        ));
    }
    if !attributes.contains(SessionAttributeBits::sessionHasGraphicAccess) {
        let context = if attributes.contains(SessionAttributeBits::sessionIsRemote) {
            " (Steady is running in a remote session such as SSH)"
        } else {
            ""
        };
        return Err(format!(
            "no Aqua GUI session is available{context}; macOS notifications require a desktop login session"
        ));
    }
    Ok(())
}

/// Checks whether the current process has access to a macOS Aqua GUI session.
#[cfg(not(target_os = "macos"))]
pub fn check_aqua_session() -> Result<(), String> {
    Err("macOS notifications are only available on macOS".to_owned())
}

/// Locates `Stead Notifier.app` from `STEAD_NOTIFIER_APP` or under `libexec/stead/` relative to
/// `steady_binary`.
///
/// Returns `Ok(bundle_path)` when a bundle containing `Contents/MacOS/stead-notifier` exists, or
/// `Err(checked)` with the candidate paths searched for diagnostics.
pub fn find_notifier_app(
    steady_binary: &Path,
    variables: &Variables,
) -> Result<PathBuf, Vec<PathBuf>> {
    if let Some(override_path) = variables(APP_ENV_VAR).filter(|value| !value.is_empty()) {
        let candidate = PathBuf::from(override_path);
        return if is_valid_bundle(&candidate) {
            Ok(candidate)
        } else {
            Err(vec![candidate])
        };
    }

    let mut candidates = Vec::new();
    let mut push_unique = |path: PathBuf| {
        if !candidates.contains(&path) {
            candidates.push(path);
        }
    };

    let mut binary_paths = vec![steady_binary.to_path_buf()];
    if let Ok(canonical) = fs::canonicalize(steady_binary)
        && canonical != steady_binary
    {
        binary_paths.push(canonical);
    }

    for binary in binary_paths {
        let Some(bin_dir) = binary.parent() else {
            continue;
        };
        // Standard prefix install: `<prefix>/bin/steady` + `<prefix>/libexec/stead/Stead Notifier.app`.
        if let Some(prefix) = bin_dir.parent() {
            push_unique(prefix.join("libexec").join("stead").join(APP_BUNDLE_NAME));
        }
        // Flat unpacked archive or cargo target dir: `<dir>/steady` + `<dir>/libexec/stead/Stead Notifier.app`.
        push_unique(bin_dir.join("libexec").join("stead").join(APP_BUNDLE_NAME));
        // Direct sibling fallback.
        push_unique(bin_dir.join(APP_BUNDLE_NAME));
    }

    for candidate in &candidates {
        if is_valid_bundle(candidate) {
            return Ok(candidate.clone());
        }
    }
    Err(candidates)
}

fn is_valid_bundle(bundle: &Path) -> bool {
    bundle.join(APP_EXECUTABLE_REL).is_file()
}

fn format_missing_app(checked: &[PathBuf]) -> String {
    if checked.is_empty() {
        return format!("{APP_BUNDLE_NAME} is not installed");
    }
    let paths: Vec<String> = checked
        .iter()
        .map(|path| path.display().to_string())
        .collect();
    format!("{APP_BUNDLE_NAME} not found (checked {})", paths.join(", "))
}

/// Launches `Stead Notifier.app` in the background through macOS LaunchServices (`open -g -n -a`).
///
/// `-n` ensures LaunchServices passes `--args --socket` to a fresh instance even if a previous
/// instance is still exiting during a Steady restart or belongs to another `STEAD_HOME`. If an
/// older instance was still connected to this Steady, Steady sends it `Shutdown` when the new
/// instance connects.
fn launch_notifier_app(app_path: &Path, socket_path: &Path) -> io::Result<()> {
    let output = Command::new("/usr/bin/open")
        .args(["-g", "-n", "-a"])
        .arg(app_path)
        .arg("--args")
        .arg("--socket")
        .arg(socket_path)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .output()?;
    if output.status.success() {
        return Ok(());
    }
    let stderr = String::from_utf8_lossy(&output.stderr);
    let detail = stderr.trim();
    if detail.is_empty() {
        Err(io::Error::other(format!(
            "`open` exited with {}",
            output.status
        )))
    } else {
        Err(io::Error::other(format!(
            "`open` exited with {}: {detail}",
            output.status
        )))
    }
}

/// Checks whether an Aqua GUI session is available to Steady.
pub type CheckAqua = Box<dyn Fn() -> Result<(), String> + Send>;

/// Launches `Stead Notifier.app` pointed at Steady's local notifier socket.
pub type LaunchApp = Box<dyn Fn(&Path, &Path) -> io::Result<()> + Send>;

/// Platform hooks and timings for [`MacosSink::start_with`].
pub struct MacosSinkConfig {
    /// Local Unix socket Steady binds for `Stead Notifier.app`.
    pub socket_path: PathBuf,
    /// Resolved path to `Stead Notifier.app`, or an unavailable diagnostic reason.
    pub app_path: Result<PathBuf, String>,
    /// Checks whether an Aqua GUI session is available to Steady.
    pub check_aqua: CheckAqua,
    /// Launches `Stead Notifier.app` pointed at `socket_path`.
    pub launch: LaunchApp,
    /// How long to wait for a launched Notifier to connect before marking unavailable.
    pub connect_timeout: Duration,
}

enum Event {
    Deliver(Box<Notification>),
    Withdraw(NotificationObject),
    Accepted(UnixStream),
    Message {
        conn_id: u64,
        message: NotifierMessage,
    },
    Disconnected {
        conn_id: u64,
    },
    Stop,
}

enum PendingOp {
    Post(Box<Notification>),
    Withdraw(String),
}

/// The macOS [`Sink`], speaking to `Stead Notifier.app` over a local Unix socket.
pub struct MacosSink {
    /// `None` only while being dropped.
    events: Option<Sender<Event>>,
    state: Arc<Mutex<BackendState>>,
    /// Closes once the coordinator thread has exited and removed its socket.
    ended: Mutex<Receiver<()>>,
}

impl MacosSink {
    /// Starts the macOS notification sink using the live Aqua session check, `libexec/stead/`
    /// discovery, and macOS LaunchServices (`open -g -n -a`).
    pub fn start(
        socket_path: PathBuf,
        steady_binary: &Path,
        variables: &Variables,
        on_click: OnClick,
    ) -> Self {
        let app_path = find_notifier_app(steady_binary, variables)
            .map_err(|checked| format_missing_app(&checked));
        Self::start_with(
            MacosSinkConfig {
                socket_path,
                app_path,
                check_aqua: Box::new(check_aqua_session),
                launch: Box::new(launch_notifier_app),
                connect_timeout: CONNECT_TIMEOUT,
            },
            on_click,
        )
    }

    /// Starts the macOS notification sink with injected platform hooks, for integration tests.
    pub fn start_with(config: MacosSinkConfig, on_click: OnClick) -> Self {
        let (events_tx, events_rx) = mpsc::channel();
        let state = Arc::new(Mutex::new(BackendState::Connecting));
        let (alive, ended) = mpsc::channel();
        let backend = Backend {
            config,
            on_click,
            state: Arc::clone(&state),
            events_tx: events_tx.clone(),
            accept_loop: None,
            next_conn_id: 1,
            connections: HashMap::new(),
            reader_threads: HashMap::new(),
            active_conn: None,
            server_name: None,
            pending: Vec::new(),
            launch_deadline: None,
        };
        let spawned = thread::Builder::new()
            .name("steady-macos-notify".to_owned())
            .spawn(move || {
                let _alive = alive;
                backend.run(events_rx);
            });
        if let Err(error) = spawned {
            set(&state, unavailable(&error));
        }
        Self {
            events: Some(events_tx),
            state,
            ended: Mutex::new(ended),
        }
    }

    fn send(&self, event: Event) {
        if let Some(events) = &self.events {
            let _ = events.send(event);
        }
    }
}

impl Sink for MacosSink {
    fn deliver(&self, _recipient: &str, notification: &Notification) {
        self.send(Event::Deliver(Box::new(notification.clone())));
    }

    fn withdraw(&self, _recipient: &str, object: &NotificationObject) {
        self.send(Event::Withdraw(object.clone()));
    }

    fn status(&self) -> BackendStatus {
        let state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        BackendStatus {
            backend: BACKEND_NAME,
            state: state.clone(),
        }
    }
}

impl Drop for MacosSink {
    fn drop(&mut self) {
        if let Some(events) = self.events.take() {
            let _ = events.send(Event::Stop);
        }
        let ended = self.ended.get_mut().unwrap_or_else(PoisonError::into_inner);
        let _ = ended.recv_timeout(STOP_TIMEOUT);
    }
}

struct AcceptLoop {
    socket_path: PathBuf,
    stopping: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl AcceptLoop {
    fn start(socket_path: PathBuf, events_tx: Sender<Event>) -> io::Result<Self> {
        let listener = listener::bind(&socket_path)?;
        let stopping = Arc::new(AtomicBool::new(false));
        let thread_stopping = Arc::clone(&stopping);
        let thread = thread::Builder::new()
            .name("steady-notifier-accept".to_owned())
            .spawn(move || {
                let own_uid = effective_uid();
                loop {
                    let stream = match listener.accept() {
                        Ok((stream, _)) => stream,
                        Err(error) if listener::is_transient(&error) => {
                            if thread_stopping.load(Ordering::SeqCst) {
                                break;
                            }
                            thread::sleep(Duration::from_millis(10));
                            continue;
                        }
                        Err(error) => {
                            if !thread_stopping.load(Ordering::SeqCst) {
                                tracing::warn!(%error, "notifier socket accept failed");
                            }
                            break;
                        }
                    };
                    if thread_stopping.load(Ordering::SeqCst) {
                        break;
                    }
                    let Some(stream) = listener::admit(stream, own_uid) else {
                        continue;
                    };
                    if events_tx.send(Event::Accepted(stream)).is_err() {
                        break;
                    }
                }
            })?;
        Ok(Self {
            socket_path,
            stopping,
            thread: Some(thread),
        })
    }

    fn stop(mut self) {
        self.stopping.store(true, Ordering::SeqCst);
        // Wake the blocking `accept()` call, as `RunningSteady::drop` does for `steady.sock`.
        let _ = UnixStream::connect(&self.socket_path);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
        let _ = fs::remove_file(&self.socket_path);
    }
}

struct Backend {
    config: MacosSinkConfig,
    on_click: OnClick,
    state: Arc<Mutex<BackendState>>,
    events_tx: Sender<Event>,
    accept_loop: Option<AcceptLoop>,
    next_conn_id: u64,
    connections: HashMap<u64, UnixStream>,
    reader_threads: HashMap<u64, JoinHandle<()>>,
    active_conn: Option<u64>,
    server_name: Option<String>,
    pending: Vec<(String, PendingOp)>,
    launch_deadline: Option<Instant>,
}

impl Backend {
    fn run(mut self, inbox: Receiver<Event>) {
        self.ensure_ready_to_listen(true);
        loop {
            let next = match self.launch_deadline {
                Some(deadline) => {
                    let wait = deadline.saturating_duration_since(Instant::now());
                    inbox.recv_timeout(wait)
                }
                None => inbox.recv().map_err(|_| RecvTimeoutError::Disconnected),
            };
            match next {
                Ok(Event::Stop) | Err(RecvTimeoutError::Disconnected) => break,
                Ok(event) => self.handle(event),
                Err(RecvTimeoutError::Timeout) => {
                    self.launch_deadline = None;
                    self.pending.clear();
                    if self.active_conn.is_none() {
                        set(
                            &self.state,
                            unavailable(&format!(
                                "{APP_BUNDLE_NAME} did not connect within {}s",
                                self.config.connect_timeout.as_secs()
                            )),
                        );
                    }
                }
            }
        }
        self.shutdown();
    }

    /// Checks Aqua session and app bundle availability, binds `notifier.sock`, and optionally
    /// launches `Stead Notifier.app`.
    fn ensure_ready_to_listen(&mut self, launch: bool) -> bool {
        if let Err(reason) = (self.config.check_aqua)() {
            set(&self.state, unavailable(&reason));
            return false;
        }
        let app_path = match &self.config.app_path {
            Ok(path) => path.clone(),
            Err(reason) => {
                set(&self.state, unavailable(reason));
                return false;
            }
        };
        if self.accept_loop.is_none() {
            match AcceptLoop::start(self.config.socket_path.clone(), self.events_tx.clone()) {
                Ok(accept_loop) => self.accept_loop = Some(accept_loop),
                Err(error) => {
                    set(
                        &self.state,
                        unavailable(&format!(
                            "cannot bind notifier socket {}: {error}",
                            self.config.socket_path.display()
                        )),
                    );
                    return false;
                }
            }
        }
        if launch && self.active_conn.is_none() && self.launch_deadline.is_none() {
            self.launch_app(&app_path);
        }
        true
    }

    fn launch_app(&mut self, app_path: &Path) {
        match (self.config.launch)(app_path, &self.config.socket_path) {
            Ok(()) => {
                self.launch_deadline = Some(Instant::now() + self.config.connect_timeout);
            }
            Err(error) => {
                self.pending.clear();
                set(
                    &self.state,
                    unavailable(&format!("cannot launch {APP_BUNDLE_NAME}: {error}")),
                );
            }
        }
    }

    fn handle(&mut self, event: Event) {
        match event {
            Event::Deliver(notification) => self.handle_deliver(notification),
            Event::Withdraw(object) => self.handle_withdraw(object),
            Event::Accepted(stream) => self.handle_accepted(stream),
            Event::Message { conn_id, message } => self.handle_message(conn_id, message),
            Event::Disconnected { conn_id } => self.handle_disconnected(conn_id),
            Event::Stop => {}
        }
    }

    fn handle_accepted(&mut self, stream: UnixStream) {
        if let Err(error) = set_write_timeout(&stream, Some(WRITE_TIMEOUT)) {
            tracing::warn!(%error, "cannot configure notifier socket write timeout");
            return;
        }
        let Ok(mut reader) = stream.try_clone() else {
            return;
        };
        let conn_id = self.next_conn_id;
        self.next_conn_id += 1;
        // Register the writer BEFORE spawning the reader so no `Message` or `Disconnected` event
        // can ever arrive before `conn_id` is in `self.connections`.
        self.connections.insert(conn_id, stream);
        let reader_tx = self.events_tx.clone();
        match thread::Builder::new()
            .name(format!("steady-notifier-conn-{conn_id}"))
            .spawn(move || {
                loop {
                    match read_message::<_, NotifierMessage>(&mut reader) {
                        Ok(Some(message)) => {
                            if reader_tx.send(Event::Message { conn_id, message }).is_err() {
                                break;
                            }
                        }
                        Ok(None) | Err(_) => {
                            let _ = reader_tx.send(Event::Disconnected { conn_id });
                            break;
                        }
                    }
                }
            }) {
            Ok(reader_thread) => {
                self.reader_threads.insert(conn_id, reader_thread);
            }
            Err(error) => {
                tracing::warn!(%error, "cannot spawn notifier reader thread");
                self.connections.remove(&conn_id);
            }
        }
    }

    fn handle_deliver(&mut self, notification: Box<Notification>) {
        if !self.ensure_ready_to_listen(false) {
            return;
        }
        if let Some(conn_id) = self.active_conn {
            let message = self.post_message(&notification);
            if self.send_on(conn_id, &message) {
                return;
            }
            self.drop_active_connection(conn_id);
        }
        let id = notification_id(&notification.object);
        self.queue_pending(id, PendingOp::Post(notification));
        if self.launch_deadline.is_none()
            && let Ok(app_path) = self.config.app_path.clone()
        {
            self.launch_app(&app_path);
        }
    }

    fn handle_withdraw(&mut self, object: NotificationObject) {
        if self.accept_loop.is_none() && !self.ensure_ready_to_listen(false) {
            return;
        }
        let id = notification_id(&object);
        if let Some(conn_id) = self.active_conn {
            if self.send_on(conn_id, &DaemonMessage::Withdraw { id: id.clone() }) {
                return;
            }
            self.drop_active_connection(conn_id);
        }
        // Replace any queued Post for this id with Withdraw so an earlier live notification for
        // the same object is still withdrawn once the Notifier reconnects.
        self.queue_pending(id.clone(), PendingOp::Withdraw(id));
        if self.launch_deadline.is_none()
            && let Ok(app_path) = self.config.app_path.clone()
        {
            self.launch_app(&app_path);
        }
    }

    fn handle_message(&mut self, conn_id: u64, message: NotifierMessage) {
        match message {
            NotifierMessage::Hello {
                protocol_version,
                server,
                status,
                ..
            } => {
                if protocol_version != PROTOCOL_VERSION {
                    tracing::warn!(
                        protocol_version,
                        expected = PROTOCOL_VERSION,
                        "closing Stead Notifier connection with unsupported protocol version"
                    );
                    if let Some(stream) = self.connections.remove(&conn_id) {
                        let _ = stream.shutdown(Shutdown::Both);
                    }
                    return;
                }
                if let Some(previous) = self.active_conn
                    && previous != conn_id
                    && let Some(mut old_stream) = self.connections.remove(&previous)
                {
                    let _ = write_message(&mut old_stream, &DaemonMessage::Shutdown);
                    let _ = old_stream.shutdown(Shutdown::Both);
                }
                let _ = self.send_on(
                    conn_id,
                    &DaemonMessage::Welcome {
                        protocol_version: PROTOCOL_VERSION,
                    },
                );
                self.active_conn = Some(conn_id);
                self.launch_deadline = None;
                self.server_name = Some(server.clone());
                let is_ready = matches!(status, NotifierStatus::Ready);
                self.apply_notifier_status(status);
                self.flush_pending(conn_id, is_ready);
            }
            NotifierMessage::Status { status, .. } => {
                if self.active_conn == Some(conn_id) {
                    self.apply_notifier_status(status);
                }
            }
            NotifierMessage::Clicked {
                id,
                object,
                needs_you_id,
                ..
            } => {
                if !self.connections.contains_key(&conn_id) {
                    // This connection was replaced or dropped, so the click cannot be acknowledged
                    // and the Notifier sends it again. Routing it here would route it twice.
                    return;
                }
                let resolved = object.or_else(|| parse_notification_id(&id));
                if let Some(object) = resolved {
                    (self.on_click)(NotificationClicked {
                        object,
                        needs_you_id,
                        activation_token: None,
                    });
                } else {
                    tracing::debug!(id, "ignoring macOS notification click with unknown id");
                }
                let _ = self.send_on(conn_id, &DaemonMessage::ClickAck { id });
            }
            _ => {}
        }
    }

    fn handle_disconnected(&mut self, conn_id: u64) {
        self.connections.remove(&conn_id);
        if let Some(handle) = self.reader_threads.remove(&conn_id) {
            let _ = handle.join();
        }
        if self.active_conn == Some(conn_id) {
            self.active_conn = None;
            set(
                &self.state,
                unavailable(&format!("{APP_BUNDLE_NAME} disconnected")),
            );
        }
    }

    fn drop_active_connection(&mut self, conn_id: u64) {
        if let Some(stream) = self.connections.remove(&conn_id) {
            let _ = stream.shutdown(Shutdown::Both);
        }
        if self.active_conn == Some(conn_id) {
            self.active_conn = None;
        }
    }

    fn apply_notifier_status(&self, status: NotifierStatus) {
        let next = match status {
            NotifierStatus::Ready => BackendState::Ready {
                server: self
                    .server_name
                    .clone()
                    .unwrap_or_else(|| "Stead Notifier".to_owned()),
            },
            NotifierStatus::Unavailable { reason, .. } => BackendState::Unavailable { reason },
            _ => return,
        };
        set(&self.state, next);
    }

    fn queue_pending(&mut self, id: String, op: PendingOp) {
        self.pending.retain(|(existing, _)| *existing != id);
        self.pending.push((id, op));
    }

    fn flush_pending(&mut self, conn_id: u64, allow_posts: bool) {
        let pending = std::mem::take(&mut self.pending);
        for (id, op) in pending {
            let message = match op {
                PendingOp::Post(notification) => {
                    if !allow_posts {
                        continue;
                    }
                    self.post_message(&notification)
                }
                PendingOp::Withdraw(withdraw_id) => DaemonMessage::Withdraw { id: withdraw_id },
            };
            if !self.send_on(conn_id, &message) {
                tracing::debug!(id, "failed to flush pending macOS notification message");
                self.drop_active_connection(conn_id);
                return;
            }
        }
    }

    fn post_message(&self, notification: &Notification) -> DaemonMessage {
        DaemonMessage::Post {
            id: notification_id(&notification.object),
            title: notification.title.clone(),
            body: notification.body.clone(),
            object: notification.object.clone(),
            needs_you_id: notification.needs_you_id.clone(),
            socket_path: self.config.socket_path.to_string_lossy().into_owned(),
        }
    }

    fn send_on(&mut self, conn_id: u64, message: &DaemonMessage) -> bool {
        let Some(stream) = self.connections.get_mut(&conn_id) else {
            return false;
        };
        write_message(stream, message).is_ok()
    }

    fn shutdown(mut self) {
        for (_, mut stream) in self.connections.drain() {
            let _ = write_message(&mut stream, &DaemonMessage::Shutdown);
            let _ = stream.shutdown(Shutdown::Both);
        }
        if let Some(accept_loop) = self.accept_loop.take() {
            accept_loop.stop();
        }
        for (_, handle) in self.reader_threads.drain() {
            let _ = handle.join();
        }
    }
}

fn set_write_timeout(stream: &UnixStream, timeout: Option<Duration>) -> io::Result<()> {
    #[expect(
        clippy::disallowed_methods,
        reason = "ignores macOS closed-socket EINVAL while propagating zero-duration and other errors"
    )]
    match stream.set_write_timeout(timeout) {
        Err(err) if err.raw_os_error() == Some(libc::EINVAL) => Ok(()),
        result => result,
    }
}

fn set(state: &Mutex<BackendState>, to: BackendState) {
    let mut state = state.lock().unwrap_or_else(PoisonError::into_inner);
    if *state != to {
        match &to {
            BackendState::Unavailable { reason } => {
                tracing::info!(reason, "macOS notifications are unavailable");
            }
            BackendState::Ready { server } => {
                tracing::info!(server, "macOS notifications work");
            }
            BackendState::Connecting => {}
        }
        *state = to;
    }
}

fn unavailable(reason: &impl ToString) -> BackendState {
    BackendState::Unavailable {
        reason: reason.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use std::ffi::OsString;
    use std::os::unix::fs::symlink;

    use tempfile::TempDir;

    use super::*;

    fn empty_vars() -> Variables {
        Arc::new(|_| None)
    }

    fn create_fake_bundle(bundle: &Path) {
        let exe = bundle.join(APP_EXECUTABLE_REL);
        fs::create_dir_all(exe.parent().unwrap()).unwrap();
        fs::write(exe, b"binary").unwrap();
    }

    #[test]
    fn click_from_a_replaced_connection_is_left_for_the_notifier_to_retry() {
        let routed = Arc::new(Mutex::new(Vec::new()));
        let on_click: OnClick = {
            let routed = Arc::clone(&routed);
            Arc::new(move |click: NotificationClicked| routed.lock().unwrap().push(click))
        };
        let (events_tx, _events_rx) = mpsc::channel();
        let (old, mut old_peer) = UnixStream::pair().unwrap();
        let (new, mut new_peer) = UnixStream::pair().unwrap();
        let mut backend = Backend {
            config: MacosSinkConfig {
                socket_path: PathBuf::from("/nonexistent/notifier.sock"),
                app_path: Err("unused".to_owned()),
                check_aqua: Box::new(|| Ok(())),
                launch: Box::new(|_, _| Ok(())),
                connect_timeout: CONNECT_TIMEOUT,
            },
            on_click,
            state: Arc::new(Mutex::new(BackendState::Connecting)),
            events_tx,
            accept_loop: None,
            next_conn_id: 3,
            connections: HashMap::from([(1, old), (2, new)]),
            reader_threads: HashMap::new(),
            active_conn: None,
            server_name: None,
            pending: Vec::new(),
            launch_deadline: None,
        };
        let hello = NotifierMessage::Hello {
            protocol_version: PROTOCOL_VERSION,
            server: "Stead Notifier test".to_owned(),
            status: NotifierStatus::Ready,
        };
        let clicked = NotifierMessage::Clicked {
            id: "thread:t-1".to_owned(),
            object: None,
            needs_you_id: None,
        };

        // The old Notifier's click is handled only after a newer Notifier replaced it.
        backend.handle_message(1, hello.clone());
        backend.handle_message(2, hello);
        backend.handle_message(1, clicked.clone());
        assert!(routed.lock().unwrap().is_empty());
        let welcome = Some(DaemonMessage::Welcome {
            protocol_version: PROTOCOL_VERSION,
        });
        assert_eq!(read_message(&mut old_peer).unwrap(), welcome);
        assert_eq!(
            read_message(&mut old_peer).unwrap(),
            Some(DaemonMessage::Shutdown)
        );
        assert_eq!(
            read_message::<_, DaemonMessage>(&mut old_peer).unwrap(),
            None,
            "the unrouted click must not be acknowledged"
        );

        // Its retry on a live connection is routed once and acknowledged.
        backend.handle_message(2, clicked);
        assert_eq!(routed.lock().unwrap().len(), 1);
        assert_eq!(read_message(&mut new_peer).unwrap(), welcome);
        assert_eq!(
            read_message(&mut new_peer).unwrap(),
            Some(DaemonMessage::ClickAck {
                id: "thread:t-1".to_owned()
            })
        );
    }

    #[test]
    fn find_notifier_app_discovers_libexec_layouts_symlinks_and_override() {
        // 1. Standard prefix install: `<prefix>/bin/steady` + `<prefix>/libexec/stead/Stead Notifier.app`.
        let dir = TempDir::new().unwrap();
        let steady = dir.path().join("bin/steady");
        fs::create_dir_all(steady.parent().unwrap()).unwrap();
        fs::write(&steady, b"steady").unwrap();
        let libexec_app = dir.path().join("libexec/stead").join(APP_BUNDLE_NAME);
        create_fake_bundle(&libexec_app);
        assert_eq!(
            find_notifier_app(&steady, &empty_vars()),
            Ok(libexec_app.clone())
        );

        // Symlinked steady (e.g. Homebrew `/opt/homebrew/bin/steady -> ../Cellar/.../bin/steady`).
        let link_dir = TempDir::new().unwrap();
        let link = link_dir.path().join("steady");
        symlink(&steady, &link).unwrap();
        assert_eq!(
            find_notifier_app(&link, &empty_vars()),
            Ok(fs::canonicalize(&libexec_app).unwrap())
        );

        // 2. Flat archive / target dir: `<root>/steady` + `<root>/libexec/stead/Stead Notifier.app`.
        let flat = TempDir::new().unwrap();
        let flat_steady = flat.path().join("steady");
        fs::write(&flat_steady, b"steady").unwrap();
        let flat_app = flat.path().join("libexec/stead").join(APP_BUNDLE_NAME);
        create_fake_bundle(&flat_app);
        assert_eq!(find_notifier_app(&flat_steady, &empty_vars()), Ok(flat_app));

        // 3. Explicit STEAD_NOTIFIER_APP override takes precedence and reports errors cleanly.
        let override_dir = TempDir::new().unwrap();
        let custom_app = override_dir.path().join("Custom.app");
        create_fake_bundle(&custom_app);
        let vars: Variables = {
            let custom = OsString::from(&custom_app);
            Arc::new(move |name| (name == APP_ENV_VAR).then(|| custom.clone()))
        };
        assert_eq!(find_notifier_app(&steady, &vars), Ok(custom_app));

        let missing_vars: Variables = Arc::new(|name| {
            (name == APP_ENV_VAR).then(|| OsString::from("/nonexistent/Stead Notifier.app"))
        });
        assert_eq!(
            find_notifier_app(&steady, &missing_vars),
            Err(vec![PathBuf::from("/nonexistent/Stead Notifier.app")])
        );
    }

    #[test]
    fn find_notifier_app_reports_checked_paths_when_missing() {
        let dir = TempDir::new().unwrap();
        let steady = dir.path().join("bin/steady");
        fs::create_dir_all(steady.parent().unwrap()).unwrap();
        fs::write(&steady, b"steady").unwrap();
        let checked = find_notifier_app(&steady, &empty_vars()).unwrap_err();
        assert!(checked.contains(&dir.path().join("libexec/stead").join(APP_BUNDLE_NAME)));
        assert!(checked.contains(&dir.path().join("bin/libexec/stead").join(APP_BUNDLE_NAME)));
    }
}
