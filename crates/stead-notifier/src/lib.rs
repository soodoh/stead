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

/// Abstraction over macOS's `UNUserNotificationCenter` and `NSApplication` lifecycle.
pub trait NotificationBackend: Send + Sync {
    /// Queries whether notifications are currently available without prompting the user.
    fn status(&self) -> NotifierStatus;

    /// Requests authorization if not yet determined, then posts or replaces the notification.
    ///
    /// Returns `Some(status)` when delivery revealed a status change to report back to Steady.
    fn post(&self, request: &PostRequest) -> Option<NotifierStatus>;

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
    /// How long to retry connecting to Steady after an unexpected disconnect or restart.
    pub reconnect_window: Duration,
    /// Delay between reconnect attempts.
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

enum RuntimeEvent {
    Daemon {
        conn_id: u64,
        message: DaemonMessage,
    },
    Disconnected {
        conn_id: u64,
    },
    Click(PendingClick),
}

/// Runs the Notifier's IPC session loop until Steady sends [`DaemonMessage::Shutdown`], Steady
/// disappears past [`RuntimeConfig::reconnect_window`], or an idle launch times out.
///
/// Always calls [`NotificationBackend::quit`] before returning.
pub fn run_runtime(
    config: RuntimeConfig,
    backend: Arc<dyn NotificationBackend>,
    inbox: ClickInbox,
) {
    let mut queued_clicks: VecDeque<PendingClick> = VecDeque::new();
    let mut target_socket =
        match resolve_initial_connection(&config, &inbox.receiver, &mut queued_clicks) {
            Some(path) => path,
            None => {
                fail_clicks(&mut queued_clicks);
                backend.quit();
                return;
            }
        };

    let mut next_conn_id: u64 = 1;
    let mut reconnect_deadline: Option<Instant> = None;
    loop {
        let deadline =
            reconnect_deadline.unwrap_or_else(|| Instant::now() + config.reconnect_window);
        let stream = match connect_with_retry(
            &target_socket,
            deadline,
            &config,
            &inbox.receiver,
            &mut queued_clicks,
        ) {
            ConnectOutcome::Connected(stream) => stream,
            ConnectOutcome::SwitchSocket(alt) => {
                target_socket = alt;
                reconnect_deadline = None;
                continue;
            }
            ConnectOutcome::TimedOut => {
                if let Some(alt) = queued_clicks
                    .iter()
                    .find_map(|pending| pending.event.socket_path.clone())
                    .filter(|path| *path != target_socket)
                {
                    target_socket = alt;
                    reconnect_deadline = None;
                    continue;
                }
                fail_clicks(&mut queued_clicks);
                backend.quit();
                return;
            }
        };

        let conn_id = next_conn_id;
        next_conn_id += 1;
        match serve_connection(
            conn_id,
            stream,
            &target_socket,
            &config,
            &backend,
            &inbox,
            &mut queued_clicks,
        ) {
            ConnectionEnd::Shutdown => {
                fail_clicks(&mut queued_clicks);
                backend.quit();
                return;
            }
            ConnectionEnd::Disconnected { handshook } => {
                if handshook {
                    // A healthy session ended unexpectedly (e.g. Steady restart/upgrade):
                    // start a fresh reconnect window.
                    reconnect_deadline = Some(Instant::now() + config.reconnect_window);
                } else {
                    // Immediate disconnect before Welcome (e.g. peer rejected or version mismatch):
                    // keep the same deadline and back off so we never hot-spin.
                    reconnect_deadline = Some(deadline);
                    let now = Instant::now();
                    if now >= deadline {
                        fail_clicks(&mut queued_clicks);
                        backend.quit();
                        return;
                    }
                    let wait = config
                        .reconnect_interval
                        .min(deadline.saturating_duration_since(now));
                    if let Ok(RuntimeEvent::Click(pending)) = inbox.receiver.recv_timeout(wait) {
                        queued_clicks.push_back(pending);
                    }
                }
            }
        }
    }
}

enum ConnectionEnd {
    Shutdown,
    Disconnected { handshook: bool },
}

enum ConnectOutcome {
    Connected(UnixStream),
    SwitchSocket(PathBuf),
    TimedOut,
}

fn resolve_initial_connection(
    config: &RuntimeConfig,
    events: &Receiver<RuntimeEvent>,
    queued_clicks: &mut VecDeque<PendingClick>,
) -> Option<PathBuf> {
    if let Some(path) = &config.socket_path {
        return Some(path.clone());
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
            return None;
        }
        let step = Duration::from_millis(50).min(deadline.saturating_duration_since(now));
        match events.recv_timeout(step) {
            Ok(RuntimeEvent::Click(pending)) => {
                let target = pending
                    .event
                    .socket_path
                    .clone()
                    .or_else(|| config.default_socket_path.clone());
                queued_clicks.push_back(pending);
                if target.is_some() {
                    return target;
                }
            }
            Ok(RuntimeEvent::Daemon { .. } | RuntimeEvent::Disconnected { .. }) => {}
            Err(RecvTimeoutError::Timeout) => {
                if !probed_default && Instant::now() >= default_probe_at {
                    probed_default = true;
                    if let Some(default_path) = &config.default_socket_path
                        && UnixStream::connect(default_path).is_ok()
                    {
                        return Some(default_path.clone());
                    }
                }
            }
            Err(RecvTimeoutError::Disconnected) => {
                return config.default_socket_path.clone();
            }
        }
    }
}

fn connect_with_retry(
    socket_path: &Path,
    deadline: Instant,
    config: &RuntimeConfig,
    events: &Receiver<RuntimeEvent>,
    queued_clicks: &mut VecDeque<PendingClick>,
) -> ConnectOutcome {
    loop {
        drain_clicks(events, queued_clicks);
        match UnixStream::connect(socket_path) {
            Ok(stream) => return ConnectOutcome::Connected(stream),
            Err(_) => {
                // If a click arrived targeting a different Steady socket, switch immediately
                // instead of stalling on an unreachable socket.
                if let Some(alt) = queued_clicks
                    .iter()
                    .find_map(|pending| pending.event.socket_path.clone())
                    .filter(|path| path != socket_path)
                {
                    return ConnectOutcome::SwitchSocket(alt);
                }
                let now = Instant::now();
                if now >= deadline {
                    return ConnectOutcome::TimedOut;
                }
                let wait = config
                    .reconnect_interval
                    .min(deadline.saturating_duration_since(now));
                match events.recv_timeout(wait) {
                    Ok(RuntimeEvent::Click(pending)) => queued_clicks.push_back(pending),
                    Ok(RuntimeEvent::Daemon { .. } | RuntimeEvent::Disconnected { .. })
                    | Err(RecvTimeoutError::Timeout | RecvTimeoutError::Disconnected) => {}
                }
            }
        }
    }
}

fn drain_clicks(events: &Receiver<RuntimeEvent>, queued_clicks: &mut VecDeque<PendingClick>) {
    while let Ok(event) = events.try_recv() {
        if let RuntimeEvent::Click(pending) = event {
            queued_clicks.push_back(pending);
        }
    }
}

fn fail_clicks(queued_clicks: &mut VecDeque<PendingClick>) {
    while let Some(pending) = queued_clicks.pop_front() {
        let _ = pending.ack.send(false);
    }
}

fn serve_connection(
    conn_id: u64,
    mut writer: UnixStream,
    active_socket: &Path,
    config: &RuntimeConfig,
    backend: &Arc<dyn NotificationBackend>,
    inbox: &ClickInbox,
    queued_clicks: &mut VecDeque<PendingClick>,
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
    let mut awaiting_ack: HashMap<String, Vec<PendingClick>> = HashMap::new();
    let mut handshook = false;

    // Flush any clicks that arrived before this connection came up.
    while let Some(pending) = queued_clicks.pop_front() {
        if !dispatch_click(
            pending,
            &mut writer,
            active_socket,
            config,
            &mut awaiting_ack,
        ) {
            requeue_inflight(&mut awaiting_ack, queued_clicks);
            let _ = writer.shutdown(Shutdown::Both);
            let _ = reader_thread.join();
            return ConnectionEnd::Disconnected { handshook };
        }
    }

    let end = loop {
        let Ok(event) = inbox.receiver.recv() else {
            break ConnectionEnd::Disconnected { handshook };
        };

        match event {
            RuntimeEvent::Click(pending) => {
                if !dispatch_click(
                    pending,
                    &mut writer,
                    active_socket,
                    config,
                    &mut awaiting_ack,
                ) {
                    break ConnectionEnd::Disconnected { handshook };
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
                handshook = true;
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
                handshook = true;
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
                if let Some(new_status) = backend.post(&request)
                    && new_status != last_status
                {
                    last_status = new_status.clone();
                    if write_message(&mut writer, &NotifierMessage::Status { status: new_status })
                        .is_err()
                    {
                        break ConnectionEnd::Disconnected { handshook };
                    }
                }
            }
            RuntimeEvent::Daemon {
                message: DaemonMessage::Withdraw { id, .. },
                ..
            } => {
                handshook = true;
                backend.withdraw(&id);
            }
            RuntimeEvent::Daemon {
                message: DaemonMessage::ClickAck { id, .. },
                ..
            } => {
                handshook = true;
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

fn requeue_inflight(
    awaiting_ack: &mut HashMap<String, Vec<PendingClick>>,
    queued_clicks: &mut VecDeque<PendingClick>,
) {
    for (_, waiters) in awaiting_ack.drain() {
        for pending in waiters {
            queued_clicks.push_back(pending);
        }
    }
}

/// Sends a click either over the active socket (when targeting `active_socket`) or over a
/// short-lived direct connection when the notification belongs to a different Steady socket.
///
/// Returns `false` if writing to the active connection failed (signalling disconnect).
fn dispatch_click(
    pending: PendingClick,
    writer: &mut UnixStream,
    active_socket: &Path,
    config: &RuntimeConfig,
    awaiting_ack: &mut HashMap<String, Vec<PendingClick>>,
) -> bool {
    let target = pending.event.socket_path.as_deref();
    if let Some(other) = target
        && other != active_socket
    {
        let acked = send_one_shot_click(other, &pending.event, config);
        let _ = pending.ack.send(acked);
        return true;
    }

    let message = NotifierMessage::Clicked {
        id: pending.event.id.clone(),
        object: pending.event.object.clone(),
        needs_you_id: pending.event.needs_you_id.clone(),
    };
    let ok = write_message(writer, &message).is_ok();
    awaiting_ack
        .entry(pending.event.id.clone())
        .or_default()
        .push(pending);
    ok
}

/// Delivers a single click to an alternate Steady socket and waits for [`DaemonMessage::ClickAck`].
pub fn send_one_shot_click(socket_path: &Path, click: &ClickEvent, config: &RuntimeConfig) -> bool {
    let deadline = Instant::now() + config.click_ack_timeout;
    let mut stream = loop {
        match UnixStream::connect(socket_path) {
            Ok(stream) => break stream,
            Err(_) => {
                if Instant::now() >= deadline {
                    return false;
                }
                thread::sleep(config.reconnect_interval.min(Duration::from_millis(25)));
            }
        }
    };
    if set_read_timeout(&stream, Some(config.click_ack_timeout)).is_err()
        || set_write_timeout(&stream, Some(config.click_ack_timeout)).is_err()
    {
        return false;
    }
    let clicked = NotifierMessage::Clicked {
        id: click.id.clone(),
        object: click.object.clone(),
        needs_you_id: click.needs_you_id.clone(),
    };
    if write_message(&mut stream, &clicked).is_err() {
        return false;
    }
    loop {
        match read_message::<_, DaemonMessage>(&mut stream) {
            Ok(Some(DaemonMessage::ClickAck { id, .. })) if id == click.id => return true,
            Ok(Some(_)) => {}
            Ok(None) | Err(_) => return false,
        }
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
    use std::sync::atomic::{AtomicBool, Ordering};

    use stead_protocol::thread::RunId;
    use stead_protocol::thread_log::ThreadId;
    use tempfile::TempDir;

    use super::*;

    struct FakeBackend {
        initial_status: Mutex<NotifierStatus>,
        post_result: Mutex<Option<NotifierStatus>>,
        posted: Mutex<Vec<PostRequest>>,
        withdrawn: Mutex<Vec<String>>,
        quit_called: AtomicBool,
    }

    impl FakeBackend {
        fn ready() -> Arc<Self> {
            Arc::new(Self {
                initial_status: Mutex::new(NotifierStatus::Ready),
                post_result: Mutex::new(None),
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

        fn post(&self, request: &PostRequest) -> Option<NotifierStatus> {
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
}
