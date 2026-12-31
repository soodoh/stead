//! Companion macOS notification helper behind `Stead Notifier.app`.
//!
//! On macOS, [`app`] hosts an `LSUIElement` `NSApplication` and binds `UNUserNotificationCenter`
//! through `objc2`. The IPC session, payload encoding, click handoff and restart reconnect logic
//! live here without macOS-only dependencies so they are tested on every platform.
#![deny(missing_docs)]

use std::collections::{BTreeMap, HashMap, VecDeque};
use std::ffi::OsString;
use std::io;
use std::net::Shutdown;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::thread;
use std::time::{Duration, Instant};

use stead_protocol::notification::NotificationObject;
use stead_protocol::notifier::{
    DaemonMessage, NotifierMessage, NotifierStatus, PROTOCOL_VERSION, read_message, write_message,
};

pub mod app;

/// Display name reported to Steady's `doctor` diagnostics.
pub const SERVER_NAME: &str = "Stead Notifier";

/// Environment variable that overrides Steady's notifier socket path when `--socket` is omitted.
pub const SOCKET_ENV_VAR: &str = "STEAD_NOTIFIER_SOCKET";

/// `userInfo` key holding the serialized [`NotificationObject`] JSON.
pub const USER_INFO_OBJECT: &str = "stead_object";

/// `userInfo` key holding the optional Needs you item id.
pub const USER_INFO_NEEDS_YOU_ID: &str = "stead_needs_you_id";

/// `userInfo` key holding Steady's local notifier socket path.
pub const USER_INFO_SOCKET_PATH: &str = "stead_socket_path";

/// The Notifier's name and version string for [`NotifierMessage::Hello`].
pub fn server_identity() -> String {
    format!("{SERVER_NAME} {}", env!("CARGO_PKG_VERSION"))
}

/// Parsed command-line arguments for `stead-notifier`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LaunchArgs {
    /// Explicit path to Steady's local notifier Unix socket, when provided.
    pub socket_path: Option<PathBuf>,
}

/// Top-level CLI action for `stead-notifier`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CliAction {
    /// Run the notifier helper.
    Run(LaunchArgs),
    /// Print `--version` output and exit.
    Version,
    /// Print `--help` output and exit.
    Help,
}

/// Parses `stead-notifier` command-line arguments and optional `STEAD_NOTIFIER_SOCKET` fallback.
///
/// Ignores macOS LaunchServices arguments such as `-psn_0_...` and `-NSDocumentRevisionsDebugMode`.
pub fn parse_args<I, S>(args: I, env_socket: Option<OsString>) -> Result<CliAction, String>
where
    I: IntoIterator<Item = S>,
    S: Into<OsString>,
{
    let mut socket_path: Option<PathBuf> = None;
    let mut iter = args.into_iter().map(Into::into).peekable();
    while let Some(arg) = iter.next() {
        let Some(text) = arg.to_str() else {
            return Err(format!("unexpected non-UTF-8 argument: {arg:?}"));
        };
        match text {
            "--version" | "-V" => return Ok(CliAction::Version),
            "--help" | "-h" => return Ok(CliAction::Help),
            "--socket" => {
                let value = iter
                    .next()
                    .ok_or_else(|| "--socket requires a path".to_owned())?;
                if value.is_empty() {
                    return Err("--socket requires a non-empty path".to_owned());
                }
                socket_path = Some(PathBuf::from(value));
            }
            _ if text.starts_with("--socket=") => {
                let value = &text["--socket=".len()..];
                if value.is_empty() {
                    return Err("--socket requires a non-empty path".to_owned());
                }
                socket_path = Some(PathBuf::from(value));
            }
            // macOS LaunchServices passes `-psn_0_...` when launching `.app` bundles.
            _ if text.starts_with("-psn_") => {}
            // macOS LaunchServices / AppKit may pass arbitrary single-dash user-defaults flags
            // such as `-AppleLanguages`, `-NSDocumentRevisionsDebugMode`, etc.
            _ if text.starts_with('-') && !text.starts_with("--") => {
                if let Some(next) = iter.peek().and_then(|value| value.to_str())
                    && !next.starts_with('-')
                {
                    let _ = iter.next();
                }
            }
            _ => return Err(format!("unknown argument: {text}")),
        }
    }
    if socket_path.is_none() {
        socket_path = env_socket
            .filter(|value| !value.is_empty())
            .map(PathBuf::from);
    }
    Ok(CliAction::Run(LaunchArgs { socket_path }))
}

/// Resolves Steady's default `notifier.sock` path from environment variables, matching
/// `stead-daemon`'s `Paths::resolve`.
pub fn default_socket_path() -> Option<PathBuf> {
    let cwd = std::env::current_dir().ok()?;
    // SAFETY: `getuid(2)` always succeeds and touches no memory.
    let uid = unsafe { libc::getuid() };
    Some(resolve_default_socket(
        |name| std::env::var_os(name),
        uid,
        &cwd,
    ))
}

/// Pure resolver for [`default_socket_path`].
pub fn resolve_default_socket(
    var: impl Fn(&str) -> Option<OsString>,
    uid: u32,
    cwd: &Path,
) -> PathBuf {
    let var = |name: &str| {
        var(name)
            .filter(|value| !value.is_empty())
            .map(|value| cwd.join(value))
    };
    let runtime = if let Some(root) = var("STEAD_HOME") {
        root
    } else if let Some(dir) = var("XDG_RUNTIME_DIR") {
        dir.join("stead")
    } else {
        var("TMPDIR")
            .unwrap_or_else(|| PathBuf::from("/tmp"))
            .join(format!("stead-{uid}"))
    };
    runtime.join("notifier.sock")
}

/// Encodes notification click metadata for `UNMutableNotificationContent.userInfo`.
pub fn encode_user_info(
    object: &NotificationObject,
    needs_you_id: Option<&str>,
    socket_path: &str,
) -> BTreeMap<String, String> {
    let mut map = BTreeMap::new();
    if let Ok(json) = serde_json::to_string(object) {
        map.insert(USER_INFO_OBJECT.to_owned(), json);
    }
    if let Some(item_id) = needs_you_id {
        map.insert(USER_INFO_NEEDS_YOU_ID.to_owned(), item_id.to_owned());
    }
    if !socket_path.is_empty() {
        map.insert(USER_INFO_SOCKET_PATH.to_owned(), socket_path.to_owned());
    }
    map
}

/// Decodes a click event from the OS notification identifier and its `userInfo` dictionary.
pub fn decode_click(id: String, user_info: &BTreeMap<String, String>) -> ClickEvent {
    let object = user_info
        .get(USER_INFO_OBJECT)
        .and_then(|raw| serde_json::from_str::<NotificationObject>(raw).ok());
    let needs_you_id = user_info
        .get(USER_INFO_NEEDS_YOU_ID)
        .filter(|value| !value.is_empty())
        .cloned();
    let socket_path = user_info
        .get(USER_INFO_SOCKET_PATH)
        .filter(|value| !value.is_empty())
        .map(PathBuf::from);
    ClickEvent {
        id,
        object,
        needs_you_id,
        socket_path,
    }
}

/// A notification to post through the macOS backend.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PostRequest {
    /// Stable identifier (used by `UNNotificationRequest` to replace prior notifications).
    pub id: String,
    /// Notification title.
    pub title: String,
    /// Notification body.
    pub body: String,
    /// String key/value pairs stored in `UNNotificationContent.userInfo`.
    pub user_info: BTreeMap<String, String>,
}

/// A click callback reported by `UNUserNotificationCenterDelegate`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ClickEvent {
    /// The clicked notification's identifier.
    pub id: String,
    /// The serialized object restored from `userInfo`, if present.
    pub object: Option<NotificationObject>,
    /// The Needs you item id restored from `userInfo`, if present.
    pub needs_you_id: Option<String>,
    /// Steady's notifier socket path restored from `userInfo`, if present.
    pub socket_path: Option<PathBuf>,
}

/// Outcome of an asynchronous macOS notification authorization prompt.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AuthorizationOutcome {
    /// The user granted notification permission.
    Granted,
    /// The user denied permission or macOS reported an authorization error.
    Denied {
        /// User-facing diagnostic reason for `doctor`.
        reason: String,
    },
}

/// Result of a non-blocking [`NotificationBackend::post`] call.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PostOutcome {
    /// Delivery completed (or failed immediately), with an optional updated status for Steady.
    Done(Option<NotifierStatus>),
    /// macOS authorization status is not yet determined and a prompt is open asynchronously.
    ///
    /// The runtime keeps the notification pending (coalescing replacements and removing withdrawn
    /// ids) until the backend finishes the prompt through [`AuthHandle`].
    PendingAuthorization,
}

/// Abstraction over macOS's `UNUserNotificationCenter` and `NSApplication` lifecycle.
pub trait NotificationBackend: Send + Sync {
    /// Queries whether notifications are currently available without prompting the user.
    fn status(&self) -> NotifierStatus;

    /// Attempts to post or replace `request` without blocking on an interactive permission prompt.
    ///
    /// If authorization is not yet determined, starts the macOS authorization prompt
    /// asynchronously and returns [`PostOutcome::PendingAuthorization`].
    fn post(&self, request: &PostRequest) -> PostOutcome;

    /// Submits `request` directly after authorization has been granted, returning any status
    /// update for Steady.
    fn deliver_authorized(&self, request: &PostRequest) -> Option<NotifierStatus>;

    /// Withdraws pending and delivered notifications matching `id`.
    fn withdraw(&self, id: &str);

    /// Asks the host application run loop to terminate cleanly.
    fn quit(&self);
}

/// Timings and paths controlling [`run_runtime`].
#[derive(Clone, Debug)]
pub struct RuntimeConfig {
    /// Explicit socket path Steady passed via `--socket` or `STEAD_NOTIFIER_SOCKET`.
    pub socket_path: Option<PathBuf>,
    /// Fallback socket path when neither `--socket` nor `userInfo` specifies one.
    pub default_socket_path: Option<PathBuf>,
    /// How long to retry connecting to Steady when no click is queued.
    pub reconnect_window: Duration,
    /// How long to keep retrying a queued click's target socket (must comfortably exceed Steady's
    /// worst-case restart time, including holder recovery).
    pub click_retry_window: Duration,
    /// Delay between reconnect attempts to the same unreachable target socket.
    pub reconnect_interval: Duration,
    /// How long a click-launched helper waits for a click or default Steady before quitting.
    pub idle_timeout: Duration,
    /// How long [`ClickHandle::send_click`] waits for Steady's [`DaemonMessage::ClickAck`].
    pub click_ack_timeout: Duration,
    /// Server name/version announced in [`NotifierMessage::Hello`].
    pub server: String,
}

impl RuntimeConfig {
    /// Production defaults for the given launch arguments.
    pub fn from_launch(args: LaunchArgs) -> Self {
        Self {
            socket_path: args.socket_path,
            default_socket_path: default_socket_path(),
            reconnect_window: Duration::from_secs(3),
            click_retry_window: Duration::from_secs(60),
            reconnect_interval: Duration::from_millis(50),
            idle_timeout: Duration::from_secs(5),
            click_ack_timeout: Duration::from_secs(2),
            server: server_identity(),
        }
    }
}

struct PendingClick {
    event: ClickEvent,
    ack: Sender<bool>,
}

struct QueuedClick {
    event: ClickEvent,
    target: PathBuf,
    deadline: Instant,
    ack: Sender<bool>,
}

/// Handle passed to OS notification delegate callbacks to forward clicks into the IPC runtime.
#[derive(Clone)]
pub struct ClickHandle {
    sender: Sender<RuntimeEvent>,
    ack_timeout: Duration,
}

impl ClickHandle {
    /// Hands `click` to the IPC runtime and waits up to `click_ack_timeout` for Steady's
    /// [`DaemonMessage::ClickAck`]. Returns `true` when acknowledged.
    pub fn send_click(&self, click: ClickEvent) -> bool {
        let (ack_tx, ack_rx) = mpsc::channel();
        if self
            .sender
            .send(RuntimeEvent::Click(PendingClick {
                event: click,
                ack: ack_tx,
            }))
            .is_err()
        {
            return false;
        }
        ack_rx.recv_timeout(self.ack_timeout).unwrap_or(false)
    }
}

/// Handle passed to a [`NotificationBackend`] to report asynchronous authorization prompt results
/// back into [`run_runtime`].
#[derive(Clone)]
pub struct AuthHandle {
    sender: Sender<RuntimeEvent>,
}

impl AuthHandle {
    /// Delivers the user's authorization decision to [`run_runtime`]. Never blocks.
    pub fn finish(&self, outcome: AuthorizationOutcome) {
        let _ = self.sender.send(RuntimeEvent::Authorization(outcome));
    }
}

/// Creates the `(ClickHandle, ClickInbox)` pair used to wire OS click callbacks to [`run_runtime`].
pub fn click_channel(ack_timeout: Duration) -> (ClickHandle, ClickInbox) {
    let (sender, receiver) = mpsc::channel();
    (
        ClickHandle {
            sender: sender.clone(),
            ack_timeout,
        },
        ClickInbox { sender, receiver },
    )
}

/// Receiving end of [`click_channel`], consumed by [`run_runtime`].
pub struct ClickInbox {
    sender: Sender<RuntimeEvent>,
    receiver: Receiver<RuntimeEvent>,
}

impl ClickInbox {
    /// Returns an [`AuthHandle`] feeding asynchronous authorization outcomes into this runtime.
    pub fn auth_handle(&self) -> AuthHandle {
        AuthHandle {
            sender: self.sender.clone(),
        }
    }
}

enum RuntimeEvent {
    Daemon {
        conn_id: u64,
        message: DaemonMessage,
    },
    Disconnected {
        conn_id: u64,
    },
    Click(PendingClick),
    Authorization(AuthorizationOutcome),
}

#[derive(Default)]
struct AuthState {
    in_flight: bool,
    pending_posts: Vec<PostRequest>,
}

impl AuthState {
    fn queue_post(&mut self, request: PostRequest) {
        self.pending_posts
            .retain(|existing| existing.id != request.id);
        self.pending_posts.push(request);
    }

    fn withdraw(&mut self, id: &str) {
        self.pending_posts.retain(|existing| existing.id != id);
    }
}

/// Runs the Notifier's IPC session loop until Steady sends [`DaemonMessage::Shutdown`], every
/// target socket's retry window expires, or an idle launch times out.
///
/// Always calls [`NotificationBackend::quit`] before returning.
pub fn run_runtime(
    config: RuntimeConfig,
    backend: Arc<dyn NotificationBackend>,
    inbox: ClickInbox,
) {
    run_runtime_with_connector(config, backend, inbox, |path| UnixStream::connect(path));
}

fn run_runtime_with_connector<F>(
    config: RuntimeConfig,
    backend: Arc<dyn NotificationBackend>,
    inbox: ClickInbox,
    mut connect: F,
) where
    F: FnMut(&Path) -> std::io::Result<UnixStream>,
{
    let mut queued_clicks: VecDeque<QueuedClick> = VecDeque::new();
    let mut auth_state = AuthState::default();
    let mut base_target: Option<PathBuf> = None;
    let mut base_deadline: Option<Instant> = None;

    match resolve_initial_connection(
        &config,
        &inbox.receiver,
        &mut queued_clicks,
        &mut auth_state,
        &backend,
    ) {
        InitialTarget::Socket(path) => {
            base_target = Some(path);
            base_deadline = Some(Instant::now() + config.reconnect_window);
        }
        InitialTarget::FromClicks => {}
        InitialTarget::IdleTimeout => {
            fail_clicks(&mut queued_clicks);
            backend.quit();
            return;
        }
    }

    let mut next_conn_id: u64 = 1;
    let mut next_attempt: HashMap<PathBuf, Instant> = HashMap::new();
    let mut alt_threads: Vec<thread::JoinHandle<()>> = Vec::new();
    loop {
        alt_threads.retain(|handle| !handle.is_finished());
        let Some((connected_socket, stream)) = connect_next_target(
            &mut base_target,
            &mut base_deadline,
            &mut next_attempt,
            &config,
            &inbox.receiver,
            &mut queued_clicks,
            &mut auth_state,
            &backend,
            &mut connect,
        ) else {
            fail_clicks(&mut queued_clicks);
            // Wait for any in-flight alternate-socket click retries before terminating the app.
            for handle in alt_threads {
                let _ = handle.join();
            }
            backend.quit();
            return;
        };

        let conn_id = next_conn_id;
        next_conn_id += 1;
        match serve_connection(
            conn_id,
            stream,
            &connected_socket,
            &config,
            &backend,
            &inbox,
            &mut queued_clicks,
            &mut auth_state,
            &mut alt_threads,
        ) {
            ConnectionEnd::Shutdown => {
                fail_clicks(&mut queued_clicks);
                backend.quit();
                return;
            }
            ConnectionEnd::Disconnected { handshook } => {
                if handshook {
                    // A healthy session ended unexpectedly (e.g. Steady restart/upgrade):
                    // start a fresh short reconnect window for this socket and allow an immediate
                    // reconnect attempt.
                    base_target = Some(connected_socket.clone());
                    base_deadline = Some(Instant::now() + config.reconnect_window);
                    next_attempt.remove(&connected_socket);
                } else {
                    // Immediate disconnect before Welcome (e.g. peer rejected or version mismatch):
                    // keep existing deadlines untouched and back off this socket so we never spin.
                    next_attempt
                        .insert(connected_socket, Instant::now() + config.reconnect_interval);
                }
            }
        }
    }
}

enum ConnectionEnd {
    Shutdown,
    Disconnected { handshook: bool },
}

enum InitialTarget {
    Socket(PathBuf),
    FromClicks,
    IdleTimeout,
}

fn enqueue_click(
    pending: PendingClick,
    fallback_target: Option<&Path>,
    config: &RuntimeConfig,
    queued_clicks: &mut VecDeque<QueuedClick>,
    next_attempt: Option<&mut HashMap<PathBuf, Instant>>,
) {
    let target = pending
        .event
        .socket_path
        .clone()
        .or_else(|| fallback_target.map(Path::to_path_buf))
        .or_else(|| config.default_socket_path.clone());
    let Some(target) = target else {
        let _ = pending.ack.send(false);
        return;
    };
    if let Some(next_attempt) = next_attempt {
        // Only clear backoff when no existing click is already retrying this target, so a
        // newly introduced target is tried immediately without defeating backoff on one that
        // just failed.
        if !queued_clicks
            .iter()
            .any(|existing| existing.target == target)
        {
            next_attempt.remove(&target);
        }
    }
    queued_clicks.push_back(QueuedClick {
        event: pending.event,
        target,
        deadline: Instant::now() + config.click_retry_window,
        ack: pending.ack,
    });
}

fn resolve_initial_connection(
    config: &RuntimeConfig,
    events: &Receiver<RuntimeEvent>,
    queued_clicks: &mut VecDeque<QueuedClick>,
    auth_state: &mut AuthState,
    backend: &Arc<dyn NotificationBackend>,
) -> InitialTarget {
    if let Some(path) = &config.socket_path {
        return InitialTarget::Socket(path.clone());
    }
    // Relaunched by macOS (no `--socket` arg): wait briefly for a launch-triggering click whose
    // `userInfo` carries Steady's exact socket path, falling back to `default_socket_path` only if
    // a live Steady is actually accepting connections there (ignoring stale socket files).
    let deadline = Instant::now() + config.idle_timeout;
    let default_probe_at = Instant::now() + Duration::from_millis(150);
    let mut probed_default = false;
    loop {
        let now = Instant::now();
        if now >= deadline {
            return InitialTarget::IdleTimeout;
        }
        let step = Duration::from_millis(50).min(deadline.saturating_duration_since(now));
        match events.recv_timeout(step) {
            Ok(RuntimeEvent::Click(pending)) => {
                enqueue_click(pending, None, config, queued_clicks, None);
                if !queued_clicks.is_empty() {
                    return InitialTarget::FromClicks;
                }
            }
            Ok(RuntimeEvent::Authorization(outcome)) => {
                apply_authorization_offline(outcome, auth_state, backend);
            }
            Ok(RuntimeEvent::Daemon { .. } | RuntimeEvent::Disconnected { .. }) => {}
            Err(RecvTimeoutError::Timeout) => {
                if !probed_default && Instant::now() >= default_probe_at {
                    probed_default = true;
                    if let Some(default_path) = &config.default_socket_path
                        && UnixStream::connect(default_path).is_ok()
                    {
                        return InitialTarget::Socket(default_path.clone());
                    }
                }
            }
            Err(RecvTimeoutError::Disconnected) => {
                return match &config.default_socket_path {
                    Some(path) => InitialTarget::Socket(path.clone()),
                    None => InitialTarget::IdleTimeout,
                };
            }
        }
    }
}

#[expect(
    clippy::too_many_arguments,
    reason = "coordinates per-target retry deadlines, click queue and offline auth events without hidden global state"
)]
fn connect_next_target<F>(
    base_target: &mut Option<PathBuf>,
    base_deadline: &mut Option<Instant>,
    next_attempt: &mut HashMap<PathBuf, Instant>,
    config: &RuntimeConfig,
    events: &Receiver<RuntimeEvent>,
    queued_clicks: &mut VecDeque<QueuedClick>,
    auth_state: &mut AuthState,
    backend: &Arc<dyn NotificationBackend>,
    connect: &mut F,
) -> Option<(PathBuf, UnixStream)>
where
    F: FnMut(&Path) -> std::io::Result<UnixStream>,
{
    loop {
        while let Ok(event) = events.try_recv() {
            match event {
                RuntimeEvent::Click(pending) => {
                    enqueue_click(
                        pending,
                        base_target.as_deref(),
                        config,
                        queued_clicks,
                        Some(next_attempt),
                    );
                }
                RuntimeEvent::Authorization(outcome) => {
                    apply_authorization_offline(outcome, auth_state, backend);
                }
                RuntimeEvent::Daemon { .. } | RuntimeEvent::Disconnected { .. } => {}
            }
        }

        let now = Instant::now();
        if base_deadline.is_some_and(|deadline| now >= deadline) {
            *base_deadline = None;
        }
        expire_clicks(queued_clicks, now);

        // Build the deduplicated list of distinct active target sockets.
        let mut targets: Vec<PathBuf> = Vec::new();
        if base_deadline.is_some()
            && let Some(path) = base_target.as_ref()
        {
            targets.push(path.clone());
        }
        for click in queued_clicks.iter() {
            if !targets.contains(&click.target) {
                targets.push(click.target.clone());
            }
        }
        if targets.is_empty() {
            return None;
        }
        next_attempt.retain(|path, _| targets.contains(path));

        // Try each distinct target whose backoff has elapsed at most once per sweep.
        for target in &targets {
            if next_attempt.get(target).is_some_and(|&at| now < at) {
                continue;
            }
            match connect(target) {
                Ok(stream) => {
                    next_attempt.remove(target);
                    return Some((target.clone(), stream));
                }
                Err(_) => {
                    next_attempt.insert(target.clone(), Instant::now() + config.reconnect_interval);
                }
            }
        }

        // Sleep until the earliest backoff expires or the earliest target deadline passes, waking
        // immediately if a new click or authorization outcome arrives.
        let mut wake_at: Option<Instant> = None;
        let mut consider = |at: Instant| {
            wake_at = Some(match wake_at {
                Some(current) => current.min(at),
                None => at,
            });
        };
        if let Some(deadline) = *base_deadline {
            consider(deadline);
        }
        for click in queued_clicks.iter() {
            consider(click.deadline);
        }
        for target in &targets {
            if let Some(&at) = next_attempt.get(target) {
                consider(at);
            }
        }
        let wait = wake_at
            .map(|at| at.saturating_duration_since(Instant::now()))
            .unwrap_or(config.reconnect_interval);
        if wait.is_zero() {
            continue;
        }
        match events.recv_timeout(wait) {
            Ok(RuntimeEvent::Click(pending)) => {
                enqueue_click(
                    pending,
                    base_target.as_deref(),
                    config,
                    queued_clicks,
                    Some(next_attempt),
                );
            }
            Ok(RuntimeEvent::Authorization(outcome)) => {
                apply_authorization_offline(outcome, auth_state, backend);
            }
            Ok(RuntimeEvent::Daemon { .. } | RuntimeEvent::Disconnected { .. })
            | Err(RecvTimeoutError::Timeout | RecvTimeoutError::Disconnected) => {}
        }
    }
}

fn expire_clicks(queued_clicks: &mut VecDeque<QueuedClick>, now: Instant) {
    let mut kept = VecDeque::with_capacity(queued_clicks.len());
    while let Some(click) = queued_clicks.pop_front() {
        if now >= click.deadline {
            let _ = click.ack.send(false);
        } else {
            kept.push_back(click);
        }
    }
    *queued_clicks = kept;
}

fn fail_clicks(queued_clicks: &mut VecDeque<QueuedClick>) {
    while let Some(click) = queued_clicks.pop_front() {
        let _ = click.ack.send(false);
    }
}

fn apply_authorization_offline(
    outcome: AuthorizationOutcome,
    auth_state: &mut AuthState,
    backend: &Arc<dyn NotificationBackend>,
) {
    auth_state.in_flight = false;
    let pending = std::mem::take(&mut auth_state.pending_posts);
    if matches!(outcome, AuthorizationOutcome::Granted) {
        for request in pending {
            let _ = backend.deliver_authorized(&request);
        }
    }
}

#[expect(
    clippy::too_many_arguments,
    reason = "holds the active connection state alongside shared retry queues, alt-click handles and auth state"
)]
fn serve_connection(
    conn_id: u64,
    mut writer: UnixStream,
    active_socket: &Path,
    config: &RuntimeConfig,
    backend: &Arc<dyn NotificationBackend>,
    inbox: &ClickInbox,
    queued_clicks: &mut VecDeque<QueuedClick>,
    auth_state: &mut AuthState,
    alt_threads: &mut Vec<thread::JoinHandle<()>>,
) -> ConnectionEnd {
    let mut last_status = backend.status();
    let hello = NotifierMessage::Hello {
        protocol_version: PROTOCOL_VERSION,
        server: config.server.clone(),
        status: last_status.clone(),
    };
    if write_message(&mut writer, &hello).is_err() {
        return ConnectionEnd::Disconnected { handshook: false };
    }

    let Ok(mut reader) = writer.try_clone() else {
        return ConnectionEnd::Disconnected { handshook: false };
    };

    let daemon_tx = inbox.sender.clone();
    let reader_thread = thread::Builder::new()
        .name("stead-notifier-read".to_owned())
        .spawn(move || {
            loop {
                match read_message::<_, DaemonMessage>(&mut reader) {
                    Ok(Some(message)) => {
                        let is_shutdown = matches!(message, DaemonMessage::Shutdown);
                        if daemon_tx
                            .send(RuntimeEvent::Daemon { conn_id, message })
                            .is_err()
                            || is_shutdown
                        {
                            break;
                        }
                    }
                    Ok(None) | Err(_) => {
                        let _ = daemon_tx.send(RuntimeEvent::Disconnected { conn_id });
                        break;
                    }
                }
            }
        });
    let Ok(reader_thread) = reader_thread else {
        return ConnectionEnd::Disconnected { handshook: false };
    };

    // Tracks click acknowledgements currently in flight on this connection, keyed by notification id.
    let mut awaiting_ack: HashMap<String, Vec<QueuedClick>> = HashMap::new();
    let mut handshook = false;

    // Before `Welcome` arrives, only flush clicks targeting `active_socket` so a rejecting peer
    // never steals queued clicks meant for other Steady sockets.
    if !flush_queued_clicks(
        queued_clicks,
        true,
        &mut writer,
        active_socket,
        config,
        &mut awaiting_ack,
        alt_threads,
    ) {
        requeue_inflight(&mut awaiting_ack, queued_clicks);
        let _ = writer.shutdown(Shutdown::Both);
        let _ = reader_thread.join();
        return ConnectionEnd::Disconnected { handshook };
    }

    let end = 'session: loop {
        let Ok(event) = inbox.receiver.recv() else {
            break ConnectionEnd::Disconnected { handshook };
        };

        match event {
            RuntimeEvent::Click(pending) => {
                let target = pending
                    .event
                    .socket_path
                    .clone()
                    .unwrap_or_else(|| active_socket.to_path_buf());
                let click = QueuedClick {
                    event: pending.event,
                    target,
                    deadline: Instant::now() + config.click_retry_window,
                    ack: pending.ack,
                };
                if !handshook && click.target != active_socket {
                    queued_clicks.push_back(click);
                    continue;
                }
                if !dispatch_click(
                    click,
                    &mut writer,
                    active_socket,
                    config,
                    &mut awaiting_ack,
                    alt_threads,
                ) {
                    break ConnectionEnd::Disconnected { handshook };
                }
            }
            RuntimeEvent::Authorization(outcome) => {
                auth_state.in_flight = false;
                let pending = std::mem::take(&mut auth_state.pending_posts);
                match outcome {
                    AuthorizationOutcome::Granted => {
                        last_status = NotifierStatus::Ready;
                        let mut write_failed = write_message(
                            &mut writer,
                            &NotifierMessage::Status {
                                status: NotifierStatus::Ready,
                            },
                        )
                        .is_err();
                        // Deliver all pending notifications locally even if reporting Status to
                        // Steady hits a disconnect mid-loop.
                        for request in pending {
                            if let Some(new_status) = backend.deliver_authorized(&request)
                                && !write_failed
                                && new_status != last_status
                            {
                                last_status = new_status.clone();
                                if write_message(
                                    &mut writer,
                                    &NotifierMessage::Status { status: new_status },
                                )
                                .is_err()
                                {
                                    write_failed = true;
                                }
                            }
                        }
                        if write_failed {
                            break 'session ConnectionEnd::Disconnected { handshook };
                        }
                    }
                    AuthorizationOutcome::Denied { reason } => {
                        drop(pending);
                        let status = NotifierStatus::Unavailable { reason };
                        last_status = status.clone();
                        if write_message(&mut writer, &NotifierMessage::Status { status }).is_err()
                        {
                            break ConnectionEnd::Disconnected { handshook };
                        }
                    }
                }
            }
            RuntimeEvent::Daemon { conn_id: id, .. }
            | RuntimeEvent::Disconnected { conn_id: id }
                if id != conn_id => {}
            RuntimeEvent::Daemon {
                message:
                    DaemonMessage::Welcome {
                        protocol_version, ..
                    },
                ..
            } => {
                if protocol_version != PROTOCOL_VERSION {
                    break ConnectionEnd::Disconnected { handshook: false };
                }
                if !handshook {
                    handshook = true;
                    if !flush_queued_clicks(
                        queued_clicks,
                        false,
                        &mut writer,
                        active_socket,
                        config,
                        &mut awaiting_ack,
                        alt_threads,
                    ) {
                        break ConnectionEnd::Disconnected { handshook };
                    }
                }
            }
            RuntimeEvent::Daemon {
                message:
                    DaemonMessage::Post {
                        id,
                        title,
                        body,
                        object,
                        needs_you_id,
                        socket_path,
                        ..
                    },
                ..
            } => {
                if !handshook {
                    handshook = true;
                    if !flush_queued_clicks(
                        queued_clicks,
                        false,
                        &mut writer,
                        active_socket,
                        config,
                        &mut awaiting_ack,
                        alt_threads,
                    ) {
                        break ConnectionEnd::Disconnected { handshook };
                    }
                }
                let effective_socket = if socket_path.is_empty() {
                    active_socket.to_string_lossy().into_owned()
                } else {
                    socket_path
                };
                let request = PostRequest {
                    id,
                    title,
                    body,
                    user_info: encode_user_info(
                        &object,
                        needs_you_id.as_deref(),
                        &effective_socket,
                    ),
                };
                if auth_state.in_flight {
                    auth_state.queue_post(request);
                    continue;
                }
                match backend.post(&request) {
                    PostOutcome::PendingAuthorization => {
                        auth_state.in_flight = true;
                        auth_state.queue_post(request);
                    }
                    PostOutcome::Done(Some(new_status)) if new_status != last_status => {
                        last_status = new_status.clone();
                        if write_message(
                            &mut writer,
                            &NotifierMessage::Status { status: new_status },
                        )
                        .is_err()
                        {
                            break ConnectionEnd::Disconnected { handshook };
                        }
                    }
                    PostOutcome::Done(_) => {}
                }
            }
            RuntimeEvent::Daemon {
                message: DaemonMessage::Withdraw { id, .. },
                ..
            } => {
                if !handshook {
                    handshook = true;
                    if !flush_queued_clicks(
                        queued_clicks,
                        false,
                        &mut writer,
                        active_socket,
                        config,
                        &mut awaiting_ack,
                        alt_threads,
                    ) {
                        break ConnectionEnd::Disconnected { handshook };
                    }
                }
                auth_state.withdraw(&id);
                backend.withdraw(&id);
            }
            RuntimeEvent::Daemon {
                message: DaemonMessage::ClickAck { id, .. },
                ..
            } => {
                if !handshook {
                    handshook = true;
                    if !flush_queued_clicks(
                        queued_clicks,
                        false,
                        &mut writer,
                        active_socket,
                        config,
                        &mut awaiting_ack,
                        alt_threads,
                    ) {
                        break ConnectionEnd::Disconnected { handshook };
                    }
                }
                if let Some(waiters) = awaiting_ack.remove(&id) {
                    for pending in waiters {
                        let _ = pending.ack.send(true);
                    }
                }
            }
            RuntimeEvent::Daemon {
                message: DaemonMessage::Shutdown,
                ..
            } => {
                break ConnectionEnd::Shutdown;
            }
            RuntimeEvent::Daemon { .. } => {}
            RuntimeEvent::Disconnected { .. } => {
                break ConnectionEnd::Disconnected { handshook };
            }
        }
    };

    if matches!(end, ConnectionEnd::Disconnected { .. }) {
        requeue_inflight(&mut awaiting_ack, queued_clicks);
    } else {
        for (_, waiters) in awaiting_ack {
            for pending in waiters {
                let _ = pending.ack.send(false);
            }
        }
    }
    let _ = writer.shutdown(Shutdown::Both);
    let _ = reader_thread.join();
    end
}

fn flush_queued_clicks(
    queued_clicks: &mut VecDeque<QueuedClick>,
    only_active: bool,
    writer: &mut UnixStream,
    active_socket: &Path,
    config: &RuntimeConfig,
    awaiting_ack: &mut HashMap<String, Vec<QueuedClick>>,
    alt_threads: &mut Vec<thread::JoinHandle<()>>,
) -> bool {
    expire_clicks(queued_clicks, Instant::now());
    let mut deferred = VecDeque::new();
    while let Some(click) = queued_clicks.pop_front() {
        if only_active && click.target != active_socket {
            deferred.push_back(click);
            continue;
        }
        if !dispatch_click(
            click,
            writer,
            active_socket,
            config,
            awaiting_ack,
            alt_threads,
        ) {
            while let Some(rest) = deferred.pop_back() {
                queued_clicks.push_front(rest);
            }
            return false;
        }
    }
    *queued_clicks = deferred;
    true
}

fn requeue_inflight(
    awaiting_ack: &mut HashMap<String, Vec<QueuedClick>>,
    queued_clicks: &mut VecDeque<QueuedClick>,
) {
    for (_, waiters) in awaiting_ack.drain() {
        for pending in waiters {
            queued_clicks.push_back(pending);
        }
    }
}

/// Sends a click either over the active socket (when targeting `active_socket`) or asynchronously
/// over a direct connection when the notification belongs to a different Steady socket.
///
/// Returns `false` if writing to the active connection failed (signalling disconnect).
fn dispatch_click(
    click: QueuedClick,
    writer: &mut UnixStream,
    active_socket: &Path,
    config: &RuntimeConfig,
    awaiting_ack: &mut HashMap<String, Vec<QueuedClick>>,
    alt_threads: &mut Vec<thread::JoinHandle<()>>,
) -> bool {
    if click.target != active_socket {
        alt_threads.retain(|handle| !handle.is_finished());
        let config = config.clone();
        if let Ok(handle) = thread::Builder::new()
            .name("stead-notifier-click-alt".to_owned())
            .spawn(move || {
                let acked =
                    send_one_shot_click_until(&click.target, &click.event, click.deadline, &config);
                let _ = click.ack.send(acked);
            })
        {
            alt_threads.push(handle);
        }
        return true;
    }

    let message = NotifierMessage::Clicked {
        id: click.event.id.clone(),
        object: click.event.object.clone(),
        needs_you_id: click.event.needs_you_id.clone(),
    };
    let ok = write_message(writer, &message).is_ok();
    awaiting_ack
        .entry(click.event.id.clone())
        .or_default()
        .push(click);
    ok
}

/// Delivers a single click to an alternate Steady socket and waits for [`DaemonMessage::ClickAck`].
pub fn send_one_shot_click(socket_path: &Path, click: &ClickEvent, config: &RuntimeConfig) -> bool {
    send_one_shot_click_until(
        socket_path,
        click,
        Instant::now() + config.click_retry_window,
        config,
    )
}

fn send_one_shot_click_until(
    socket_path: &Path,
    click: &ClickEvent,
    deadline: Instant,
    config: &RuntimeConfig,
) -> bool {
    let clicked = NotifierMessage::Clicked {
        id: click.id.clone(),
        object: click.object.clone(),
        needs_you_id: click.needs_you_id.clone(),
    };
    loop {
        if let Ok(mut stream) = UnixStream::connect(socket_path)
            && set_read_timeout(&stream, Some(config.click_ack_timeout)).is_ok()
            && set_write_timeout(&stream, Some(config.click_ack_timeout)).is_ok()
            && write_message(&mut stream, &clicked).is_ok()
        {
            loop {
                match read_message::<_, DaemonMessage>(&mut stream) {
                    Ok(Some(DaemonMessage::ClickAck { id, .. })) if id == click.id => return true,
                    Ok(Some(_)) => {}
                    Ok(None) | Err(_) => break,
                }
            }
        }
        let now = Instant::now();
        if now >= deadline {
            return false;
        }
        thread::sleep(
            config
                .reconnect_interval
                .min(deadline.saturating_duration_since(now)),
        );
    }
}

/// Sets `stream`'s read timeout, ignoring macOS's `EINVAL` once the peer has closed the socket.
fn set_read_timeout(stream: &UnixStream, timeout: Option<Duration>) -> io::Result<()> {
    #[expect(
        clippy::disallowed_methods,
        reason = "ignores macOS closed-socket EINVAL while propagating zero-duration and other errors"
    )]
    match stream.set_read_timeout(timeout) {
        Err(err) if err.raw_os_error() == Some(libc::EINVAL) => Ok(()),
        result => result,
    }
}

/// Sets `stream`'s write timeout, ignoring macOS's `EINVAL` once the peer has closed the socket.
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

#[cfg(test)]
mod tests {
    use std::os::unix::net::UnixListener;
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

    use stead_protocol::thread::RunId;
    use stead_protocol::thread_log::ThreadId;
    use tempfile::TempDir;

    use super::*;

    struct FakeBackend {
        initial_status: Mutex<NotifierStatus>,
        post_result: Mutex<Option<NotifierStatus>>,
        require_async_auth: AtomicBool,
        prompt_count: AtomicUsize,
        posted: Mutex<Vec<PostRequest>>,
        withdrawn: Mutex<Vec<String>>,
        quit_called: AtomicBool,
    }

    impl FakeBackend {
        fn ready() -> Arc<Self> {
            Arc::new(Self {
                initial_status: Mutex::new(NotifierStatus::Ready),
                post_result: Mutex::new(None),
                require_async_auth: AtomicBool::new(false),
                prompt_count: AtomicUsize::new(0),
                posted: Mutex::new(Vec::new()),
                withdrawn: Mutex::new(Vec::new()),
                quit_called: AtomicBool::new(false),
            })
        }
    }

    impl NotificationBackend for FakeBackend {
        fn status(&self) -> NotifierStatus {
            self.initial_status.lock().unwrap().clone()
        }

        fn post(&self, request: &PostRequest) -> PostOutcome {
            if self.require_async_auth.load(Ordering::SeqCst) {
                self.prompt_count.fetch_add(1, Ordering::SeqCst);
                return PostOutcome::PendingAuthorization;
            }
            PostOutcome::Done(self.deliver_authorized(request))
        }

        fn deliver_authorized(&self, request: &PostRequest) -> Option<NotifierStatus> {
            self.posted.lock().unwrap().push(request.clone());
            self.post_result.lock().unwrap().clone()
        }

        fn withdraw(&self, id: &str) {
            self.withdrawn.lock().unwrap().push(id.to_owned());
        }

        fn quit(&self) {
            self.quit_called.store(true, Ordering::SeqCst);
        }
    }

    fn fast_config(socket_path: Option<PathBuf>) -> RuntimeConfig {
        RuntimeConfig {
            socket_path,
            default_socket_path: None,
            reconnect_window: Duration::from_secs(2),
            click_retry_window: Duration::from_secs(2),
            reconnect_interval: Duration::from_millis(15),
            idle_timeout: Duration::from_millis(300),
            click_ack_timeout: Duration::from_secs(2),
            server: "Stead Notifier test".to_owned(),
        }
    }

    #[test]
    fn parse_args_supports_socket_env_and_ignores_launchservices_flags() {
        assert_eq!(
            parse_args(["--socket", "/tmp/n.sock"], None).unwrap(),
            CliAction::Run(LaunchArgs {
                socket_path: Some(PathBuf::from("/tmp/n.sock")),
            })
        );
        assert_eq!(
            parse_args(["--socket=/tmp/eq.sock", "-psn_0_123456"], None).unwrap(),
            CliAction::Run(LaunchArgs {
                socket_path: Some(PathBuf::from("/tmp/eq.sock")),
            })
        );
        assert_eq!(
            parse_args(
                [
                    "-psn_0_999",
                    "-NSDocumentRevisionsDebugMode",
                    "YES",
                    "-AppleLanguages",
                    "(en)",
                ],
                Some(OsString::from("/tmp/env.sock"))
            )
            .unwrap(),
            CliAction::Run(LaunchArgs {
                socket_path: Some(PathBuf::from("/tmp/env.sock")),
            })
        );
        assert_eq!(parse_args(["--version"], None).unwrap(), CliAction::Version);
        assert_eq!(parse_args(["--help"], None).unwrap(), CliAction::Help);
        assert!(parse_args(["--socket"], None).is_err());
        assert!(parse_args(["--bogus"], None).is_err());
    }

    #[test]
    fn user_info_round_trips_click_metadata() {
        let object = NotificationObject::Thread {
            thread_id: ThreadId::new("t-42"),
        };
        let info = encode_user_info(&object, Some("ny-7"), "/tmp/stead-501/notifier.sock");
        let click = decode_click("thread:t-42".to_owned(), &info);
        assert_eq!(
            click,
            ClickEvent {
                id: "thread:t-42".to_owned(),
                object: Some(object),
                needs_you_id: Some("ny-7".to_owned()),
                socket_path: Some(PathBuf::from("/tmp/stead-501/notifier.sock")),
            }
        );

        let empty = decode_click("run:r-1".to_owned(), &BTreeMap::new());
        assert_eq!(
            empty,
            ClickEvent {
                id: "run:r-1".to_owned(),
                object: None,
                needs_you_id: None,
                socket_path: None,
            }
        );
    }

    #[test]
    fn default_socket_matches_steady_runtime_paths() {
        let resolve = |vars: &[(&str, &str)]| {
            let map: HashMap<&str, &str> = vars.iter().copied().collect();
            resolve_default_socket(
                |name| map.get(name).map(OsString::from),
                501,
                Path::new("/work"),
            )
        };
        assert_eq!(
            resolve(&[("STEAD_HOME", "/custom")]),
            PathBuf::from("/custom/notifier.sock")
        );
        assert_eq!(
            resolve(&[("XDG_RUNTIME_DIR", "/run/user/501")]),
            PathBuf::from("/run/user/501/stead/notifier.sock")
        );
        assert_eq!(
            resolve(&[("TMPDIR", "/var/folders/x/T")]),
            PathBuf::from("/var/folders/x/T/stead-501/notifier.sock")
        );
        assert_eq!(resolve(&[]), PathBuf::from("/tmp/stead-501/notifier.sock"));
    }

    #[test]
    fn session_handles_post_status_change_withdraw_click_and_shutdown() {
        let dir = TempDir::new().unwrap();
        let socket_path = dir.path().join("notifier.sock");
        let listener = UnixListener::bind(&socket_path).unwrap();

        let backend = FakeBackend::ready();
        *backend.post_result.lock().unwrap() = Some(NotifierStatus::Unavailable {
            reason: "denied in System Settings".to_owned(),
        });
        let (clicks, inbox) = click_channel(Duration::from_secs(2));
        let config = fast_config(Some(socket_path.clone()));
        let runtime_backend = Arc::clone(&backend);
        let worker = thread::spawn(move || run_runtime(config, runtime_backend, inbox));

        let (mut stream, _) = listener.accept().unwrap();
        let hello: NotifierMessage = read_message(&mut stream).unwrap().unwrap();
        assert_eq!(
            hello,
            NotifierMessage::Hello {
                protocol_version: PROTOCOL_VERSION,
                server: "Stead Notifier test".to_owned(),
                status: NotifierStatus::Ready,
            }
        );
        write_message(
            &mut stream,
            &DaemonMessage::Welcome {
                protocol_version: PROTOCOL_VERSION,
            },
        )
        .unwrap();

        // Post -> backend receives request with userInfo, and reports status change back.
        let thread_obj = NotificationObject::Thread {
            thread_id: ThreadId::new("t-1"),
        };
        write_message(
            &mut stream,
            &DaemonMessage::Post {
                id: "thread:t-1".to_owned(),
                title: "Build".to_owned(),
                body: "Turn finished".to_owned(),
                object: thread_obj.clone(),
                needs_you_id: Some("ny-1".to_owned()),
                socket_path: socket_path.to_string_lossy().into_owned(),
            },
        )
        .unwrap();
        let status_msg: NotifierMessage = read_message(&mut stream).unwrap().unwrap();
        assert_eq!(
            status_msg,
            NotifierMessage::Status {
                status: NotifierStatus::Unavailable {
                    reason: "denied in System Settings".to_owned(),
                },
            }
        );

        // Withdraw.
        write_message(
            &mut stream,
            &DaemonMessage::Withdraw {
                id: "thread:t-1".to_owned(),
            },
        )
        .unwrap();

        // Click -> Steady receives Clicked and sends ClickAck; send_click returns true.
        let click_thread = thread::spawn({
            let clicks = clicks.clone();
            let socket_path = socket_path.clone();
            let thread_obj = thread_obj.clone();
            move || {
                clicks.send_click(ClickEvent {
                    id: "thread:t-1".to_owned(),
                    object: Some(thread_obj),
                    needs_you_id: Some("ny-1".to_owned()),
                    socket_path: Some(socket_path),
                })
            }
        });
        let clicked: NotifierMessage = read_message(&mut stream).unwrap().unwrap();
        assert_eq!(
            clicked,
            NotifierMessage::Clicked {
                id: "thread:t-1".to_owned(),
                object: Some(thread_obj),
                needs_you_id: Some("ny-1".to_owned()),
            }
        );
        write_message(
            &mut stream,
            &DaemonMessage::ClickAck {
                id: "thread:t-1".to_owned(),
            },
        )
        .unwrap();
        assert!(click_thread.join().unwrap());

        // Shutdown -> runtime exits cleanly and calls backend.quit().
        write_message(&mut stream, &DaemonMessage::Shutdown).unwrap();
        worker.join().unwrap();
        assert!(backend.quit_called.load(Ordering::SeqCst));
        let posted = backend.posted.lock().unwrap();
        assert_eq!(posted.len(), 1);
        assert_eq!(posted[0].id, "thread:t-1");
        assert_eq!(
            posted[0]
                .user_info
                .get(USER_INFO_SOCKET_PATH)
                .map(String::as_str),
            Some(socket_path.to_str().unwrap())
        );
        assert_eq!(*backend.withdrawn.lock().unwrap(), ["thread:t-1"]);
    }

    #[test]
    fn relaunched_without_socket_arg_connects_from_click_user_info_and_survives_steady_restart() {
        let dir = TempDir::new().unwrap();
        let socket_path = dir.path().join("notifier.sock");
        let listener = UnixListener::bind(&socket_path).unwrap();

        let backend = FakeBackend::ready();
        let (clicks, inbox) = click_channel(Duration::from_secs(2));
        // Launched by macOS on click: no `--socket` arg and no default socket.
        let config = fast_config(None);
        let runtime_backend = Arc::clone(&backend);
        let worker = thread::spawn(move || run_runtime(config, runtime_backend, inbox));

        let run_obj = NotificationObject::Run {
            run_id: RunId::new("run-9"),
        };
        let click_thread = thread::spawn({
            let clicks = clicks.clone();
            let socket_path = socket_path.clone();
            let run_obj = run_obj.clone();
            move || {
                clicks.send_click(ClickEvent {
                    id: "run:run-9".to_owned(),
                    object: Some(run_obj),
                    needs_you_id: None,
                    socket_path: Some(socket_path),
                })
            }
        });

        // First Steady accepts, receives Hello + Clicked, acks, then crashes (raw EOF).
        let (mut stream1, _) = listener.accept().unwrap();
        assert!(matches!(
            read_message::<_, NotifierMessage>(&mut stream1).unwrap(),
            Some(NotifierMessage::Hello { .. })
        ));
        assert_eq!(
            read_message::<_, NotifierMessage>(&mut stream1).unwrap(),
            Some(NotifierMessage::Clicked {
                id: "run:run-9".to_owned(),
                object: Some(run_obj),
                needs_you_id: None,
            })
        );
        write_message(
            &mut stream1,
            &DaemonMessage::ClickAck {
                id: "run:run-9".to_owned(),
            },
        )
        .unwrap();
        assert!(click_thread.join().unwrap());

        // Simulate Steady restart: drop first connection & listener, rebind same socket path.
        drop(stream1);
        drop(listener);
        std::fs::remove_file(&socket_path).unwrap();
        let listener2 = UnixListener::bind(&socket_path).unwrap();

        // Click arriving during restart is queued and delivered once Steady #2 accepts.
        let thread_obj = NotificationObject::Thread {
            thread_id: ThreadId::new("after-restart"),
        };
        let click2 = thread::spawn({
            let clicks = clicks.clone();
            let socket_path = socket_path.clone();
            let thread_obj = thread_obj.clone();
            move || {
                clicks.send_click(ClickEvent {
                    id: "thread:after-restart".to_owned(),
                    object: Some(thread_obj),
                    needs_you_id: None,
                    socket_path: Some(socket_path),
                })
            }
        });

        let (mut stream2, _) = listener2.accept().unwrap();
        assert!(matches!(
            read_message::<_, NotifierMessage>(&mut stream2).unwrap(),
            Some(NotifierMessage::Hello { .. })
        ));
        assert_eq!(
            read_message::<_, NotifierMessage>(&mut stream2).unwrap(),
            Some(NotifierMessage::Clicked {
                id: "thread:after-restart".to_owned(),
                object: Some(thread_obj),
                needs_you_id: None,
            })
        );
        write_message(
            &mut stream2,
            &DaemonMessage::ClickAck {
                id: "thread:after-restart".to_owned(),
            },
        )
        .unwrap();
        assert!(click2.join().unwrap());

        write_message(&mut stream2, &DaemonMessage::Shutdown).unwrap();
        worker.join().unwrap();
        assert!(backend.quit_called.load(Ordering::SeqCst));
    }

    #[test]
    fn idle_launch_without_socket_or_click_quits_cleanly() {
        let backend = FakeBackend::ready();
        let (_clicks, inbox) = click_channel(Duration::from_millis(100));
        let mut config = fast_config(None);
        config.idle_timeout = Duration::from_millis(60);
        let runtime_backend = Arc::clone(&backend);
        run_runtime(config, runtime_backend, inbox);
        assert!(backend.quit_called.load(Ordering::SeqCst));
    }

    #[test]
    fn immediate_eof_from_rejected_peer_stops_at_reconnect_window_without_spinning() {
        let dir = TempDir::new().unwrap();
        let socket_path = dir.path().join("rejecting.sock");
        let listener = UnixListener::bind(&socket_path).unwrap();
        let accepts = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let accept_count = Arc::clone(&accepts);
        let server = thread::spawn(move || {
            for _ in 0..20 {
                let Ok((stream, _)) = listener.accept() else {
                    break;
                };
                accept_count.fetch_add(1, Ordering::SeqCst);
                drop(stream);
            }
        });

        let backend = FakeBackend::ready();
        let (_clicks, inbox) = click_channel(Duration::from_millis(100));
        let mut config = fast_config(Some(socket_path.clone()));
        config.reconnect_window = Duration::from_millis(120);
        config.reconnect_interval = Duration::from_millis(30);
        let started = Instant::now();
        let runtime_backend = Arc::clone(&backend);
        run_runtime(config, runtime_backend, inbox);

        assert!(backend.quit_called.load(Ordering::SeqCst));
        assert!(started.elapsed() < Duration::from_secs(1));
        assert!(
            accepts.load(Ordering::SeqCst) <= 10,
            "must back off instead of hot-spinning on immediate EOF"
        );
        // Unblock server thread if still waiting.
        for _ in accepts.load(Ordering::SeqCst)..20 {
            let _ = UnixStream::connect(&socket_path);
        }
        let _ = server.join();
    }

    #[test]
    fn stale_default_socket_file_does_not_stall_click_for_custom_steady_socket() {
        let dir = TempDir::new().unwrap();
        // Create a stale socket file that nobody listens on.
        let stale_default = dir.path().join("stale.sock");
        drop(UnixListener::bind(&stale_default).unwrap());
        assert!(stale_default.exists());

        let custom_socket = dir.path().join("custom.sock");
        let listener = UnixListener::bind(&custom_socket).unwrap();

        let backend = FakeBackend::ready();
        let (clicks, inbox) = click_channel(Duration::from_secs(2));
        let mut config = fast_config(None);
        config.default_socket_path = Some(stale_default);
        config.idle_timeout = Duration::from_secs(2);
        let runtime_backend = Arc::clone(&backend);
        let worker = thread::spawn(move || run_runtime(config, runtime_backend, inbox));

        // Wait past the 150ms default-socket probe, then deliver a click carrying `custom_socket`.
        thread::sleep(Duration::from_millis(200));
        let click_thread = thread::spawn({
            let clicks = clicks.clone();
            let custom_socket = custom_socket.clone();
            move || {
                clicks.send_click(ClickEvent {
                    id: "thread:custom".to_owned(),
                    object: Some(NotificationObject::Thread {
                        thread_id: ThreadId::new("custom"),
                    }),
                    needs_you_id: None,
                    socket_path: Some(custom_socket),
                })
            }
        });

        let (mut stream, _) = listener.accept().unwrap();
        assert!(matches!(
            read_message::<_, NotifierMessage>(&mut stream).unwrap(),
            Some(NotifierMessage::Hello { .. })
        ));
        write_message(
            &mut stream,
            &DaemonMessage::Welcome {
                protocol_version: PROTOCOL_VERSION,
            },
        )
        .unwrap();
        assert!(matches!(
            read_message::<_, NotifierMessage>(&mut stream).unwrap(),
            Some(NotifierMessage::Clicked { ref id, .. }) if id == "thread:custom"
        ));
        write_message(
            &mut stream,
            &DaemonMessage::ClickAck {
                id: "thread:custom".to_owned(),
            },
        )
        .unwrap();
        assert!(click_thread.join().unwrap());
        write_message(&mut stream, &DaemonMessage::Shutdown).unwrap();
        worker.join().unwrap();
    }

    #[test]
    fn queued_click_survives_slow_steady_restart_past_reconnect_window() {
        let dir = TempDir::new().unwrap();
        let socket_path = dir.path().join("slow-restart.sock");

        let backend = FakeBackend::ready();
        let (clicks, inbox) = click_channel(Duration::from_secs(2));
        let mut config = fast_config(None);
        // Short no-click reconnect window, longer click retry window for slow Steady startup.
        config.reconnect_window = Duration::from_millis(80);
        config.click_retry_window = Duration::from_secs(2);
        config.reconnect_interval = Duration::from_millis(15);
        let runtime_backend = Arc::clone(&backend);
        let worker = thread::spawn(move || run_runtime(config, runtime_backend, inbox));

        let thread_obj = NotificationObject::Thread {
            thread_id: ThreadId::new("slow-restart"),
        };
        let click_thread = thread::spawn({
            let clicks = clicks.clone();
            let socket_path = socket_path.clone();
            let thread_obj = thread_obj.clone();
            move || {
                clicks.send_click(ClickEvent {
                    id: "thread:slow-restart".to_owned(),
                    object: Some(thread_obj),
                    needs_you_id: None,
                    socket_path: Some(socket_path),
                })
            }
        });

        // Bind Steady's socket well AFTER `reconnect_window` (80ms) has elapsed.
        thread::sleep(Duration::from_millis(200));
        let listener = UnixListener::bind(&socket_path).unwrap();

        let (mut stream, _) = listener.accept().unwrap();
        assert!(matches!(
            read_message::<_, NotifierMessage>(&mut stream).unwrap(),
            Some(NotifierMessage::Hello { .. })
        ));
        write_message(
            &mut stream,
            &DaemonMessage::Welcome {
                protocol_version: PROTOCOL_VERSION,
            },
        )
        .unwrap();
        assert_eq!(
            read_message::<_, NotifierMessage>(&mut stream).unwrap(),
            Some(NotifierMessage::Clicked {
                id: "thread:slow-restart".to_owned(),
                object: Some(thread_obj),
                needs_you_id: None,
            })
        );
        write_message(
            &mut stream,
            &DaemonMessage::ClickAck {
                id: "thread:slow-restart".to_owned(),
            },
        )
        .unwrap();
        assert!(click_thread.join().unwrap());
        write_message(&mut stream, &DaemonMessage::Shutdown).unwrap();
        worker.join().unwrap();
    }

    #[test]
    fn two_unreachable_sockets_with_queued_clicks_bound_attempts_and_exit() {
        let dir = TempDir::new().unwrap();
        let sock_a = dir.path().join("steady-a.sock");
        let sock_b = dir.path().join("steady-b.sock");

        let backend = FakeBackend::ready();
        let (clicks, inbox) = click_channel(Duration::from_secs(2));
        let mut config = fast_config(None);
        config.reconnect_window = Duration::from_millis(80);
        config.click_retry_window = Duration::from_millis(180);
        config.reconnect_interval = Duration::from_millis(30);

        let attempts_a = Arc::new(AtomicUsize::new(0));
        let attempts_b = Arc::new(AtomicUsize::new(0));
        let sock_a_match = sock_a.clone();
        let sock_b_match = sock_b.clone();
        let a_ref = Arc::clone(&attempts_a);
        let b_ref = Arc::clone(&attempts_b);
        let runtime_backend = Arc::clone(&backend);
        let started = Instant::now();
        let worker = thread::spawn(move || {
            run_runtime_with_connector(config, runtime_backend, inbox, move |path| {
                if path == sock_a_match {
                    a_ref.fetch_add(1, Ordering::SeqCst);
                } else if path == sock_b_match {
                    b_ref.fetch_add(1, Ordering::SeqCst);
                }
                UnixStream::connect(path)
            });
        });

        let click_a = thread::spawn({
            let clicks = clicks.clone();
            move || {
                clicks.send_click(ClickEvent {
                    id: "thread:a".to_owned(),
                    object: Some(NotificationObject::Thread {
                        thread_id: ThreadId::new("a"),
                    }),
                    needs_you_id: None,
                    socket_path: Some(sock_a),
                })
            }
        });
        let click_b = thread::spawn({
            let clicks = clicks.clone();
            move || {
                clicks.send_click(ClickEvent {
                    id: "thread:b".to_owned(),
                    object: Some(NotificationObject::Thread {
                        thread_id: ThreadId::new("b"),
                    }),
                    needs_you_id: None,
                    socket_path: Some(sock_b),
                })
            }
        });

        assert!(!click_a.join().unwrap());
        assert!(!click_b.join().unwrap());
        worker.join().unwrap();
        let elapsed = started.elapsed();
        let count_a = attempts_a.load(Ordering::SeqCst);
        let count_b = attempts_b.load(Ordering::SeqCst);
        let total_attempts = count_a + count_b;

        assert!(backend.quit_called.load(Ordering::SeqCst));
        assert!(
            elapsed < Duration::from_secs(2),
            "must expire cleanly instead of looping forever (elapsed: {elapsed:?})"
        );
        assert!(count_a >= 1, "socket A must be attempted at least once");
        assert!(count_b >= 1, "socket B must be attempted at least once");
        // 180ms / 30ms = ~6 sweeps across 2 sockets (~14 attempts max with timing jitter).
        assert!(
            (2..=30).contains(&total_attempts),
            "expected bounded connect attempts across two unreachable sockets, got {total_attempts} (a={count_a}, b={count_b})"
        );
    }

    #[test]
    fn alt_socket_click_survives_primary_disconnect_and_slow_alt_restart() {
        let dir = TempDir::new().unwrap();
        let sock_a = dir.path().join("primary-a.sock");
        let sock_b = dir.path().join("alt-b.sock");
        let listener_a = UnixListener::bind(&sock_a).unwrap();

        let backend = FakeBackend::ready();
        let (clicks, inbox) = click_channel(Duration::from_secs(2));
        let mut config = fast_config(Some(sock_a.clone()));
        config.reconnect_window = Duration::from_millis(80);
        config.click_retry_window = Duration::from_secs(2);
        config.reconnect_interval = Duration::from_millis(15);
        let runtime_backend = Arc::clone(&backend);
        let worker = thread::spawn(move || run_runtime(config, runtime_backend, inbox));

        let (mut stream_a, _) = listener_a.accept().unwrap();
        assert!(matches!(
            read_message::<_, NotifierMessage>(&mut stream_a).unwrap(),
            Some(NotifierMessage::Hello { .. })
        ));
        write_message(
            &mut stream_a,
            &DaemonMessage::Welcome {
                protocol_version: PROTOCOL_VERSION,
            },
        )
        .unwrap();

        // Click arrives for alternate Steady B, which is currently mid-restart.
        let thread_b = NotificationObject::Thread {
            thread_id: ThreadId::new("alt-b"),
        };
        let click_b = thread::spawn({
            let clicks = clicks.clone();
            let sock_b = sock_b.clone();
            let thread_b = thread_b.clone();
            move || {
                clicks.send_click(ClickEvent {
                    id: "thread:alt-b".to_owned(),
                    object: Some(thread_b),
                    needs_you_id: None,
                    socket_path: Some(sock_b),
                })
            }
        });

        // Wait briefly so the alt click is dispatched, then kill primary Steady A completely.
        thread::sleep(Duration::from_millis(30));
        drop(stream_a);
        drop(listener_a);
        let _ = std::fs::remove_file(&sock_a);

        // Wait past primary Steady A's 80ms `reconnect_window`; the runtime must NOT quit while
        // the alternate-socket click is still retrying.
        thread::sleep(Duration::from_millis(160));
        assert!(
            !backend.quit_called.load(Ordering::SeqCst),
            "must wait for in-flight alt-socket click retry before quitting"
        );

        let listener_b = UnixListener::bind(&sock_b).unwrap();
        let (mut stream_b, _) = listener_b.accept().unwrap();
        assert_eq!(
            read_message::<_, NotifierMessage>(&mut stream_b).unwrap(),
            Some(NotifierMessage::Clicked {
                id: "thread:alt-b".to_owned(),
                object: Some(thread_b),
                needs_you_id: None,
            })
        );
        write_message(
            &mut stream_b,
            &DaemonMessage::ClickAck {
                id: "thread:alt-b".to_owned(),
            },
        )
        .unwrap();

        assert!(click_b.join().unwrap());
        worker.join().unwrap();
        assert!(backend.quit_called.load(Ordering::SeqCst));
    }

    #[test]
    fn late_authorization_grant_posts_pending_respects_withdraw_and_does_not_block_ipc() {
        let dir = TempDir::new().unwrap();
        let socket_path = dir.path().join("auth-grant.sock");
        let listener = UnixListener::bind(&socket_path).unwrap();

        let backend = FakeBackend::ready();
        backend.require_async_auth.store(true, Ordering::SeqCst);
        let (clicks, inbox) = click_channel(Duration::from_secs(2));
        let auth = inbox.auth_handle();
        let config = fast_config(Some(socket_path.clone()));
        let runtime_backend = Arc::clone(&backend);
        let worker = thread::spawn(move || run_runtime(config, runtime_backend, inbox));

        let (mut stream, _) = listener.accept().unwrap();
        assert!(matches!(
            read_message::<_, NotifierMessage>(&mut stream).unwrap(),
            Some(NotifierMessage::Hello { .. })
        ));
        write_message(
            &mut stream,
            &DaemonMessage::Welcome {
                protocol_version: PROTOCOL_VERSION,
            },
        )
        .unwrap();

        let thread1 = NotificationObject::Thread {
            thread_id: ThreadId::new("t-1"),
        };
        let thread2 = NotificationObject::Thread {
            thread_id: ThreadId::new("t-2"),
        };
        let sock_str = socket_path.to_string_lossy().into_owned();

        // First post opens the macOS permission prompt asynchronously; second replaces t-1;
        // third queues t-2; withdraw removes t-2 before the user answers the prompt.
        for (id, title, object) in [
            ("thread:t-1", "First v1", thread1.clone()),
            ("thread:t-1", "First v2", thread1.clone()),
            ("thread:t-2", "Withdrawn", thread2),
        ] {
            write_message(
                &mut stream,
                &DaemonMessage::Post {
                    id: id.to_owned(),
                    title: title.to_owned(),
                    body: "Turn finished".to_owned(),
                    object,
                    needs_you_id: None,
                    socket_path: sock_str.clone(),
                },
            )
            .unwrap();
        }
        write_message(
            &mut stream,
            &DaemonMessage::Withdraw {
                id: "thread:t-2".to_owned(),
            },
        )
        .unwrap();

        // While the permission prompt is STILL open, IPC is completely unblocked: a click is
        // forwarded and acknowledged immediately.
        let click_thread = thread::spawn({
            let clicks = clicks.clone();
            let socket_path = socket_path.clone();
            let thread1 = thread1.clone();
            move || {
                clicks.send_click(ClickEvent {
                    id: "thread:t-1".to_owned(),
                    object: Some(thread1),
                    needs_you_id: None,
                    socket_path: Some(socket_path),
                })
            }
        });
        assert_eq!(
            read_message::<_, NotifierMessage>(&mut stream).unwrap(),
            Some(NotifierMessage::Clicked {
                id: "thread:t-1".to_owned(),
                object: Some(thread1),
                needs_you_id: None,
            })
        );
        write_message(
            &mut stream,
            &DaemonMessage::ClickAck {
                id: "thread:t-1".to_owned(),
            },
        )
        .unwrap();
        assert!(click_thread.join().unwrap());
        assert_eq!(backend.prompt_count.load(Ordering::SeqCst), 1);
        assert!(backend.posted.lock().unwrap().is_empty());

        // User grants permission late -> runtime reports Ready and delivers only t-1 ("First v2").
        backend.require_async_auth.store(false, Ordering::SeqCst);
        auth.finish(AuthorizationOutcome::Granted);

        assert_eq!(
            read_message::<_, NotifierMessage>(&mut stream).unwrap(),
            Some(NotifierMessage::Status {
                status: NotifierStatus::Ready,
            })
        );

        write_message(&mut stream, &DaemonMessage::Shutdown).unwrap();
        worker.join().unwrap();

        let posted = backend.posted.lock().unwrap();
        assert_eq!(posted.len(), 1);
        assert_eq!(posted[0].id, "thread:t-1");
        assert_eq!(posted[0].title, "First v2");
        assert_eq!(*backend.withdrawn.lock().unwrap(), ["thread:t-2"]);
    }

    #[test]
    fn late_authorization_denial_drops_pending_posts_and_reports_unavailable() {
        let dir = TempDir::new().unwrap();
        let socket_path = dir.path().join("auth-deny.sock");
        let listener = UnixListener::bind(&socket_path).unwrap();

        let backend = FakeBackend::ready();
        backend.require_async_auth.store(true, Ordering::SeqCst);
        let (_clicks, inbox) = click_channel(Duration::from_secs(2));
        let auth = inbox.auth_handle();
        let config = fast_config(Some(socket_path.clone()));
        let runtime_backend = Arc::clone(&backend);
        let worker = thread::spawn(move || run_runtime(config, runtime_backend, inbox));

        let (mut stream, _) = listener.accept().unwrap();
        assert!(matches!(
            read_message::<_, NotifierMessage>(&mut stream).unwrap(),
            Some(NotifierMessage::Hello { .. })
        ));
        write_message(
            &mut stream,
            &DaemonMessage::Welcome {
                protocol_version: PROTOCOL_VERSION,
            },
        )
        .unwrap();

        write_message(
            &mut stream,
            &DaemonMessage::Post {
                id: "thread:denied".to_owned(),
                title: "Denied".to_owned(),
                body: "Turn finished".to_owned(),
                object: NotificationObject::Thread {
                    thread_id: ThreadId::new("denied"),
                },
                needs_you_id: None,
                socket_path: socket_path.to_string_lossy().into_owned(),
            },
        )
        .unwrap();

        // Wait until the prompt has been triggered before delivering the late denial.
        let wait_deadline = Instant::now() + Duration::from_secs(2);
        while backend.prompt_count.load(Ordering::SeqCst) == 0 {
            assert!(Instant::now() < wait_deadline, "prompt never triggered");
            thread::sleep(Duration::from_millis(5));
        }

        auth.finish(AuthorizationOutcome::Denied {
            reason: "notifications are disabled for Stead Notifier in System Settings".to_owned(),
        });

        assert_eq!(
            read_message::<_, NotifierMessage>(&mut stream).unwrap(),
            Some(NotifierMessage::Status {
                status: NotifierStatus::Unavailable {
                    reason: "notifications are disabled for Stead Notifier in System Settings"
                        .to_owned(),
                },
            })
        );

        write_message(&mut stream, &DaemonMessage::Shutdown).unwrap();
        worker.join().unwrap();
        assert!(backend.posted.lock().unwrap().is_empty());
    }
}
