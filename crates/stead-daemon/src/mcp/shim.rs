//! The `steady mcp` stdio MCP shim (ADR 0012).
//!
//! Runs as a child of a Harness, speaks newline-delimited JSON-RPC 2.0 MCP over stdio, and
//! connects solely to its holder's Unix socket named by [`SOCKET_ENV`].
//!
//! - Answers `initialize` and `tools/list` locally from the latest [`ServerMessage::ToolsCache`]
//!   retained by the holder, notifying the Harness with `notifications/tools/list_changed` when
//!   the cached tool list changes after initialization.
//! - Reports [`ShimMessage::ToolsListed`] through the holder when the Harness asks for
//!   `tools/list` so Steady knows the Harness loaded Stead's tools.
//! - Forwards `tools/call` JSON-RPC requests unchanged wrapped in [`ShimMessage::ToolsCall`] with
//!   a 2-minute deadline, holds in-flight calls across Steady disconnects/reconnects, returns
//!   [`ServerMessage::ToolsCallResponse`] payloads unchanged, and replies with a `"Steady
//!   unavailable"` tool error once the deadline expires.
//! - Never exits because Steady disconnected; exits cleanly when stdio closes.

use std::collections::{BTreeMap, VecDeque};
use std::env;
use std::fmt;
use std::io::{self, BufRead, Write};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde_json::{Value, json};
use stead_holder::client::{ClientError, LinkClient, LinkMessage, LinkWriter};
use stead_holder::paths::SOCKET_ENV;
use stead_protocol::Timestamp;

use super::link::{ServerMessage, ShimMessage, decode_server_frame, encode_shim_frame};
use super::result::{MAX_RESULT_BYTES, ToolResult, enforce_limit};

/// Usage text printed for `steady mcp --help` or bad arguments.
pub const USAGE: &str = "usage: steady mcp

Run the stdio MCP shim over the holder socket named by STEAD_HOLDER_SOCKET.";

/// Default maximum time `steady mcp` holds an in-flight `tools/call` while Steady is away
/// (2 minutes, ADR 0012).
pub const DEFAULT_HOLD_TIMEOUT: Duration = Duration::from_secs(120);

/// Upper bound applied to `hold_timeout` (including [`HOLD_TIMEOUT_ENV`]) so deadline arithmetic
/// can never overflow `Instant` or `Timestamp`.
const MAX_HOLD_TIMEOUT: Duration = Duration::from_secs(24 * 60 * 60);

/// Maximum Unix millisecond value accepted by [`Timestamp::from_unix_millis`] (`9999-12-31T23:59:59.999Z`).
const MAX_TIMESTAMP_UNIX_MILLIS: i64 = 253_402_300_799_999;

/// Optional environment variable overriding [`DEFAULT_HOLD_TIMEOUT`] in milliseconds (used by
/// integration tests).
pub const HOLD_TIMEOUT_ENV: &str = "STEAD_MCP_HOLD_TIMEOUT_MS";

/// Initial and maximum reconnect backoff when the holder socket is transiently unavailable.
const INITIAL_RECONNECT_BACKOFF: Duration = Duration::from_millis(20);
const MAX_RECONNECT_BACKOFF: Duration = Duration::from_millis(250);

/// Maximum time `tools/list` waits for the holder's local `LinkQueued` ack on `ToolsListed`
/// (including across transient disconnects/reconnects) before returning the cached tool list to
/// the Harness.
const TOOLS_LISTED_ACK_TIMEOUT: Duration = Duration::from_secs(10);

const JSONRPC_PARSE_ERROR: i64 = -32700;
const JSONRPC_INVALID_REQUEST: i64 = -32600;
const JSONRPC_METHOD_NOT_FOUND: i64 = -32601;
const JSONRPC_SERVER_ERROR: i64 = -32000;

/// Error message returned when an in-flight `tools/call` outlives its hold deadline.
pub const STEADY_UNAVAILABLE_MESSAGE: &str = "Steady unavailable: timed out waiting for Steady \
    to handle this tool call. The call will not run later unless Steady had already started it.";

/// Configuration for one `steady mcp` shim invocation.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ShimConfig {
    /// Path to the holder Unix socket (normally read from [`SOCKET_ENV`]).
    pub socket_path: PathBuf,
    /// Maximum time to hold an in-flight `tools/call` (and initial cache wait) before returning
    /// `"Steady unavailable"`.
    pub hold_timeout: Duration,
}

impl ShimConfig {
    /// Builds a configuration for `socket_path` with [`DEFAULT_HOLD_TIMEOUT`].
    pub fn new(socket_path: impl Into<PathBuf>) -> Self {
        Self {
            socket_path: socket_path.into(),
            hold_timeout: DEFAULT_HOLD_TIMEOUT,
        }
    }

    /// Reads [`ShimConfig`] from the current process's environment.
    pub fn from_env() -> Result<Self, ShimError> {
        let socket_path = env::var_os(SOCKET_ENV)
            .filter(|value| !value.is_empty())
            .map(PathBuf::from)
            .ok_or(ShimError::MissingSocket)?;
        let hold_timeout = env::var(HOLD_TIMEOUT_ENV)
            .ok()
            .and_then(|raw| raw.trim().parse::<u64>().ok())
            .filter(|&ms| ms > 0)
            .map_or(DEFAULT_HOLD_TIMEOUT, |ms| {
                Duration::from_millis(ms).min(MAX_HOLD_TIMEOUT)
            });
        Ok(Self {
            socket_path,
            hold_timeout,
        })
    }

    fn effective_hold_timeout(&self) -> Duration {
        self.hold_timeout.min(MAX_HOLD_TIMEOUT)
    }
}

/// Why `steady mcp` failed to start or run.
#[derive(Debug)]
pub enum ShimError {
    /// [`SOCKET_ENV`] is unset or empty.
    MissingSocket,
    /// A fatal I/O error occurred while reading stdin or spawning worker threads.
    Io(io::Error),
}

impl fmt::Display for ShimError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::MissingSocket => write!(
                f,
                "{SOCKET_ENV} is not set; `steady mcp` must be launched inside a Stead holder"
            ),
            Self::Io(err) => write!(f, "MCP shim I/O error: {err}"),
        }
    }
}

impl std::error::Error for ShimError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::MissingSocket => None,
            Self::Io(err) => Some(err),
        }
    }
}

impl From<io::Error> for ShimError {
    fn from(err: io::Error) -> Self {
        Self::Io(err)
    }
}

/// Runs `steady mcp` on process stdin/stdout using configuration from the environment.
pub fn run_from_env() -> Result<(), ShimError> {
    let config = ShimConfig::from_env()?;
    let stdin = io::stdin();
    let stdout = io::stdout();
    run(config, stdin.lock(), stdout)
}

/// Runs the MCP shim loop over `stdin` and `stdout`, connecting to `config.socket_path`.
pub fn run<R, W>(config: ShimConfig, mut stdin: R, stdout: W) -> Result<(), ShimError>
where
    R: BufRead,
    W: Write + Send + 'static,
{
    let shared = Arc::new(Shared {
        config,
        stdout: Mutex::new(stdout),
        stdout_broken: AtomicBool::new(false),
        state: Mutex::new(ShimState::default()),
        changed: Condvar::new(),
    });

    let holder_handle = {
        let shared = Arc::clone(&shared);
        thread::Builder::new()
            .name("steady-mcp-holder".to_owned())
            .spawn(move || holder_loop(&shared))?
    };

    let reaper_handle = {
        let shared = Arc::clone(&shared);
        thread::Builder::new()
            .name("steady-mcp-reaper".to_owned())
            .spawn(move || reaper_loop(&shared))?
    };

    let mut line = String::new();
    let stdin_result = loop {
        if shared.stdout_broken.load(Ordering::Acquire) {
            break Ok(());
        }
        line.clear();
        match stdin.read_line(&mut line) {
            Ok(0) => break Ok(()),
            Ok(_) => {
                let trimmed = line.trim();
                if trimmed.is_empty() {
                    continue;
                }
                handle_stdin_line(&shared, trimmed);
            }
            Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
            Err(err) => break Err(ShimError::Io(err)),
        }
    };

    shared.shutdown();
    let _ = holder_handle.join();
    let _ = reaper_handle.join();
    stdin_result
}

/// Canonical map key for a JSON-RPC 2.0 `id` so integer `1` and string `"1"` never collide.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum RpcIdKey {
    Null,
    Bool(bool),
    Int(i64),
    Uint(u64),
    String(String),
    Other(String),
}

impl RpcIdKey {
    fn from_value(value: &Value) -> Self {
        match value {
            Value::Null => Self::Null,
            Value::Bool(b) => Self::Bool(*b),
            Value::Number(n) => {
                if let Some(i) = n.as_i64() {
                    Self::Int(i)
                } else if let Some(u) = n.as_u64() {
                    Self::Uint(u)
                } else {
                    Self::Other(n.to_string())
                }
            }
            Value::String(s) => Self::String(s.clone()),
            other => Self::Other(other.to_string()),
        }
    }
}

#[derive(Clone, Debug)]
struct CachedTools {
    initialize: Value,
    tools_list: Value,
}

#[derive(Clone, Debug)]
struct PendingCall {
    nonce: u64,
    id: Value,
    deadline: Instant,
}

#[derive(Clone, Debug)]
struct QueuedCall {
    nonce: u64,
    key: RpcIdKey,
    frame: Vec<u8>,
}

#[derive(Default)]
struct ShimState {
    cache: Option<CachedTools>,
    initialized: bool,
    /// Whether the Harness has asked for `tools/list` at least once.
    tools_listed_requested: bool,
    /// Whether the holder has confirmed (`LinkMessage::Queued`) spooling `ShimMessage::ToolsListed`.
    tools_listed_acked: bool,
    /// Target `queued_acks` count on the current `conn_generation` for an in-flight `ToolsListed`.
    tools_listed_ack_target: Option<u64>,
    writer: Option<LinkWriter>,
    conn_generation: u64,
    sent_on_conn: u64,
    queued_acks: u64,
    next_call_nonce: u64,
    unsent_calls: VecDeque<QueuedCall>,
    pending: BTreeMap<RpcIdKey, PendingCall>,
    shutdown: bool,
}

struct Shared<W> {
    config: ShimConfig,
    stdout: Mutex<W>,
    stdout_broken: AtomicBool,
    state: Mutex<ShimState>,
    changed: Condvar,
}

enum FlushItem {
    ToolsListed,
    Call(QueuedCall),
}

impl<W: Write> Shared<W> {
    fn write_json(&self, value: &Value) {
        if self.stdout_broken.load(Ordering::Acquire) {
            return;
        }
        let Ok(mut line) = serde_json::to_vec(value) else {
            return;
        };
        line.push(b'\n');
        let mut stdout = self
            .stdout
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if stdout.write_all(&line).is_err() || stdout.flush().is_err() {
            self.stdout_broken.store(true, Ordering::Release);
            drop(stdout);
            self.shutdown();
        }
    }

    fn shutdown(&self) {
        let writer = {
            let mut state = self
                .state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            state.shutdown = true;
            self.changed.notify_all();
            state.writer.take()
        };
        if let Some(writer) = writer {
            writer.shutdown();
        }
    }

    /// Waits up to `self.config.effective_hold_timeout()` for Steady's `tools_cache` to arrive
    /// from the holder.
    fn wait_for_cache(&self) -> Option<CachedTools> {
        let deadline = deadline_instant(self.config.effective_hold_timeout());
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        loop {
            if let Some(cache) = &state.cache {
                return Some(cache.clone());
            }
            if state.shutdown {
                return None;
            }
            let remaining = deadline.checked_duration_since(Instant::now())?;
            if remaining.is_zero() {
                return None;
            }
            let (guard, _) = self
                .changed
                .wait_timeout(state, remaining)
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            state = guard;
        }
    }

    /// Clears the live writer on `state` when `conn_gen` is still current. Returns `true` if
    /// `conn_gen` matched (so the caller should shut down `writer` after dropping the lock to wake
    /// `holder_loop` immediately).
    fn detach_if_current(&self, state: &mut ShimState, conn_gen: u64) -> bool {
        if state.conn_generation == conn_gen {
            state.writer = None;
            self.changed.notify_all();
            true
        } else {
            false
        }
    }

    /// Removes `key` (matching `nonce`) from pending calls, corrects `sent_on_conn` if `conn_gen`
    /// is still current (since `LinkFrameTooLarge` fails before writing to the socket), and emits
    /// an MCP tool error.
    fn fail_frame_too_large(&self, key: &RpcIdKey, nonce: u64, conn_gen: u64, len: usize) {
        let removed = {
            let mut state = self
                .state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if state.conn_generation == conn_gen {
                state.sent_on_conn = state.sent_on_conn.saturating_sub(1);
                self.changed.notify_all();
            }
            match state.pending.get(key) {
                Some(pending) if pending.nonce == nonce => state.pending.remove(key),
                _ => None,
            }
        };
        if let Some(pending) = removed {
            self.write_json(&tool_error_json(
                pending.id,
                format!("MCP request of {len} bytes exceeds the holder frame limit."),
            ));
        }
    }

    /// Sends `ShimMessage::ToolsListed` once per shim process (retrying across disconnects until
    /// confirmed by `LinkMessage::Queued`), waiting up to [`TOOLS_LISTED_ACK_TIMEOUT`] (or
    /// shutdown) for the holder's local confirmation so the spooled record precedes the Harness's
    /// subsequent stdout output.
    fn notify_tools_listed(&self) {
        let Ok(encoded) = encode_shim_frame(&ShimMessage::ToolsListed) else {
            return;
        };
        let ack_deadline = Instant::now() + TOOLS_LISTED_ACK_TIMEOUT;
        loop {
            let (writer, conn_gen) = {
                let mut state = self
                    .state
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                state.tools_listed_requested = true;
                if state.shutdown || state.tools_listed_acked {
                    return;
                }
                let Some(remaining) = ack_deadline.checked_duration_since(Instant::now()) else {
                    return;
                };
                if remaining.is_zero() {
                    return;
                }
                if state.tools_listed_ack_target.is_none()
                    && let Some(writer) = state.writer.clone()
                {
                    state.sent_on_conn += 1;
                    state.tools_listed_ack_target = Some(state.sent_on_conn);
                    (writer, state.conn_generation)
                } else {
                    let _ = self
                        .changed
                        .wait_timeout(state, remaining)
                        .unwrap_or_else(|poisoned| poisoned.into_inner());
                    continue;
                }
            };

            if writer.send_frame(&encoded).is_err() {
                let mut state = self
                    .state
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                if self.detach_if_current(&mut state, conn_gen) {
                    state.tools_listed_ack_target = None;
                    drop(state);
                    writer.shutdown();
                }
            }
        }
    }

    /// Sends a pending `tools/call` frame on the current writer, or queues it in `unsent_calls`
    /// while disconnected/reconnecting.
    fn send_call(&self, call: QueuedCall) {
        loop {
            let send_info = {
                let mut state = self
                    .state
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                let still_pending = state
                    .pending
                    .get(&call.key)
                    .is_some_and(|pending| pending.nonce == call.nonce);
                if state.shutdown || !still_pending {
                    return;
                }
                if let Some(writer) = state.writer.clone() {
                    state.sent_on_conn += 1;
                    Some((writer, state.conn_generation))
                } else {
                    state.unsent_calls.push_back(call);
                    self.changed.notify_all();
                    return;
                }
            };

            let Some((writer, conn_gen)) = send_info else {
                return;
            };
            match writer.send_frame(&call.frame) {
                Ok(()) => return,
                Err(ClientError::LinkFrameTooLarge { len }) => {
                    self.fail_frame_too_large(&call.key, call.nonce, conn_gen, len);
                    return;
                }
                Err(_) => {
                    let mut state = self
                        .state
                        .lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner());
                    let detached = self.detach_if_current(&mut state, conn_gen);
                    let still_pending = state
                        .pending
                        .get(&call.key)
                        .is_some_and(|pending| pending.nonce == call.nonce);
                    if detached {
                        if still_pending {
                            state.unsent_calls.push_back(call);
                            self.changed.notify_all();
                        }
                        drop(state);
                        writer.shutdown();
                        return;
                    }
                    if !still_pending {
                        return;
                    }
                    // `holder_loop` already tore down or replaced `conn_gen`; retry on the new
                    // connection (or queue if currently disconnected).
                }
            }
        }
    }
}

fn holder_loop<W: Write>(shared: &Shared<W>) {
    let mut backoff = INITIAL_RECONNECT_BACKOFF;
    loop {
        if is_shutdown(shared) {
            return;
        }
        let client = match LinkClient::connect(&shared.config.socket_path) {
            Ok(client) => {
                backoff = INITIAL_RECONNECT_BACKOFF;
                client
            }
            Err(_) => {
                wait_or_shutdown(shared, backoff);
                backoff = (backoff * 2).min(MAX_RECONNECT_BACKOFF);
                continue;
            }
        };
        let (mut reader, writer) = client.split();

        // Start a fresh connection generation while keeping `state.writer == None` until all
        // queued frames are flushed, so concurrent callers append in FIFO order and no drained
        // call can ever be lost on a mid-flush error.
        let this_gen = {
            let mut state = shared
                .state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if state.shutdown {
                drop(state);
                writer.shutdown();
                return;
            }
            state.conn_generation += 1;
            state.sent_on_conn = 0;
            state.queued_acks = 0;
            state.tools_listed_ack_target = None;
            state.conn_generation
        };

        let mut flush_failed = false;
        let mut tools_listed_sent_here = false;
        loop {
            let next_item = {
                let mut state = shared
                    .state
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                if state.shutdown {
                    flush_failed = true;
                    break;
                }
                if !tools_listed_sent_here
                    && state.tools_listed_requested
                    && !state.tools_listed_acked
                {
                    tools_listed_sent_here = true;
                    state.sent_on_conn += 1;
                    state.tools_listed_ack_target = Some(state.sent_on_conn);
                    Some(FlushItem::ToolsListed)
                } else {
                    let now = Instant::now();
                    let mut next_call = None;
                    while let Some(call) = state.unsent_calls.pop_front() {
                        if state.pending.get(&call.key).is_some_and(|pending| {
                            pending.nonce == call.nonce && pending.deadline > now
                        }) {
                            state.sent_on_conn += 1;
                            next_call = Some(FlushItem::Call(call));
                            break;
                        }
                    }
                    if next_call.is_none() {
                        // Queue is completely drained; expose the live writer atomically so later
                        // sends preserve FIFO ordering behind everything flushed above.
                        state.writer = Some(writer.clone());
                        shared.changed.notify_all();
                    }
                    next_call
                }
            };

            let Some(item) = next_item else {
                break;
            };
            match item {
                FlushItem::ToolsListed => {
                    if let Ok(encoded) = encode_shim_frame(&ShimMessage::ToolsListed)
                        && writer.send_frame(&encoded).is_err()
                    {
                        let mut state = shared
                            .state
                            .lock()
                            .unwrap_or_else(|poisoned| poisoned.into_inner());
                        state.tools_listed_ack_target = None;
                        flush_failed = true;
                        break;
                    }
                }
                FlushItem::Call(call) => match writer.send_frame(&call.frame) {
                    Ok(()) => {}
                    Err(ClientError::LinkFrameTooLarge { len }) => {
                        shared.fail_frame_too_large(&call.key, call.nonce, this_gen, len);
                    }
                    Err(_) => {
                        let mut state = shared
                            .state
                            .lock()
                            .unwrap_or_else(|poisoned| poisoned.into_inner());
                        if state
                            .pending
                            .get(&call.key)
                            .is_some_and(|pending| pending.nonce == call.nonce)
                        {
                            state.unsent_calls.push_front(call);
                        }
                        flush_failed = true;
                        break;
                    }
                },
            }
        }

        if !flush_failed {
            loop {
                match reader.next_message() {
                    Ok(Some(LinkMessage::Queued)) => {
                        let mut state = shared
                            .state
                            .lock()
                            .unwrap_or_else(|poisoned| poisoned.into_inner());
                        state.queued_acks += 1;
                        if state
                            .tools_listed_ack_target
                            .is_some_and(|target| state.queued_acks >= target)
                        {
                            state.tools_listed_acked = true;
                            state.tools_listed_ack_target = None;
                        }
                        shared.changed.notify_all();
                    }
                    Ok(Some(LinkMessage::Frame(bytes))) => handle_server_frame(shared, &bytes),
                    Ok(None) | Err(_) => break,
                }
            }
        }

        // Clear the dead writer and reconnect (unless stdin closed). Leaving
        // `tools_listed_requested == true` with `tools_listed_acked == false` ensures an unacked
        // `ToolsListed` is re-sent on the next connection.
        {
            let mut state = shared
                .state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            state.writer = None;
            state.conn_generation += 1;
            state.sent_on_conn = 0;
            state.queued_acks = 0;
            state.tools_listed_ack_target = None;
            shared.changed.notify_all();
        }
        writer.shutdown();
        if !is_shutdown(shared) {
            wait_or_shutdown(shared, backoff);
            backoff = (backoff * 2).min(MAX_RECONNECT_BACKOFF);
        }
    }
}

fn handle_server_frame<W: Write>(shared: &Shared<W>, bytes: &[u8]) {
    let Ok(message) = decode_server_frame(bytes) else {
        return;
    };
    match message {
        ServerMessage::ToolsCache {
            initialize,
            tools_list,
        } => {
            let notify_changed = {
                let mut state = shared
                    .state
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                let changed = state
                    .cache
                    .as_ref()
                    .is_some_and(|prev| prev.tools_list != tools_list);
                state.cache = Some(CachedTools {
                    initialize,
                    tools_list,
                });
                shared.changed.notify_all();
                state.initialized && changed
            };
            if notify_changed {
                shared.write_json(&json!({
                    "jsonrpc": "2.0",
                    "method": "notifications/tools/list_changed",
                }));
            }
        }
        ServerMessage::ToolsCallResponse { response } => {
            let Some(id) = response.get("id") else {
                return;
            };
            let key = RpcIdKey::from_value(id);
            let matched = {
                let mut state = shared
                    .state
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                let removed = state.pending.remove(&key).is_some();
                if removed {
                    shared.changed.notify_all();
                }
                removed
            };
            if matched {
                shared.write_json(&response);
            }
        }
    }
}

fn reaper_loop<W: Write>(shared: &Shared<W>) {
    loop {
        let expired: Vec<PendingCall> = {
            let mut state = shared
                .state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            loop {
                if state.shutdown {
                    return;
                }
                let now = Instant::now();
                let expired_keys: Vec<RpcIdKey> = state
                    .pending
                    .iter()
                    .filter(|(_, call)| call.deadline <= now)
                    .map(|(key, _)| key.clone())
                    .collect();
                if !expired_keys.is_empty() {
                    state
                        .unsent_calls
                        .retain(|call| !expired_keys.contains(&call.key));
                    break expired_keys
                        .into_iter()
                        .filter_map(|key| state.pending.remove(&key))
                        .collect();
                }
                let next_deadline = state.pending.values().map(|call| call.deadline).min();
                state = match next_deadline {
                    Some(deadline) => {
                        let wait = deadline.saturating_duration_since(now);
                        if wait.is_zero() {
                            continue;
                        }
                        let (guard, _) = shared
                            .changed
                            .wait_timeout(state, wait)
                            .unwrap_or_else(|poisoned| poisoned.into_inner());
                        guard
                    }
                    None => shared
                        .changed
                        .wait(state)
                        .unwrap_or_else(|poisoned| poisoned.into_inner()),
                };
            }
        };
        for call in expired {
            shared.write_json(&tool_error_json(call.id, STEADY_UNAVAILABLE_MESSAGE));
        }
    }
}

fn handle_stdin_line<W: Write>(shared: &Shared<W>, line: &str) {
    let value: Value = match serde_json::from_str(line) {
        Ok(value) => value,
        Err(err) => {
            shared.write_json(&jsonrpc_error(
                Value::Null,
                JSONRPC_PARSE_ERROR,
                format!("Parse error: {err}"),
            ));
            return;
        }
    };
    let Some(obj) = value.as_object() else {
        shared.write_json(&jsonrpc_error(
            Value::Null,
            JSONRPC_INVALID_REQUEST,
            "JSON-RPC message must be an object",
        ));
        return;
    };

    let id = obj.get("id").cloned();
    let Some(method) = obj.get("method").and_then(Value::as_str) else {
        if let Some(id) = id {
            shared.write_json(&jsonrpc_error(
                id,
                JSONRPC_INVALID_REQUEST,
                "JSON-RPC request is missing `method`",
            ));
        }
        return;
    };

    // Notifications carry no `id` and receive no response.
    let Some(id) = id else {
        if method == "notifications/cancelled"
            && let Some(req_id) = obj.get("params").and_then(|p| p.get("requestId"))
        {
            let key = RpcIdKey::from_value(req_id);
            let mut state = shared
                .state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if state.pending.remove(&key).is_some() {
                state.unsent_calls.retain(|call| call.key != key);
                shared.changed.notify_all();
            }
        }
        return;
    };

    match method {
        "initialize" => match shared.wait_for_cache() {
            Some(cache) => {
                {
                    let mut state = shared
                        .state
                        .lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner());
                    state.initialized = true;
                }
                shared.write_json(&json!({
                    "jsonrpc": "2.0",
                    "id": id,
                    "result": cache.initialize,
                }));
            }
            None => {
                shared.write_json(&jsonrpc_error(
                    id,
                    JSONRPC_SERVER_ERROR,
                    "Steady unavailable: timed out waiting for Stead tool cache during initialize.",
                ));
            }
        },
        "ping" => {
            shared.write_json(&json!({
                "jsonrpc": "2.0",
                "id": id,
                "result": {},
            }));
        }
        "tools/list" => match shared.wait_for_cache() {
            Some(cache) => {
                shared.notify_tools_listed();
                shared.write_json(&json!({
                    "jsonrpc": "2.0",
                    "id": id,
                    "result": cache.tools_list,
                }));
            }
            None => {
                shared.write_json(&jsonrpc_error(
                    id,
                    JSONRPC_SERVER_ERROR,
                    "Steady unavailable: timed out waiting for Stead tool list.",
                ));
            }
        },
        "tools/call" => handle_tools_call(shared, id, value),
        other => {
            // Replying `-32601` to unknown requests (such as Antigravity's `server/discover`)
            // lets clients fall back cleanly to standard `initialize`.
            shared.write_json(&jsonrpc_error(
                id,
                JSONRPC_METHOD_NOT_FOUND,
                format!("Method not found: `{other}`"),
            ));
        }
    }
}

fn handle_tools_call<W: Write>(shared: &Shared<W>, id: Value, request: Value) {
    let key = RpcIdKey::from_value(&id);
    let hold_timeout = shared.config.effective_hold_timeout();
    let deadline = deadline_instant(hold_timeout);
    let deadline_ts = deadline_timestamp(hold_timeout);
    let frame = match encode_shim_frame(&ShimMessage::ToolsCall {
        deadline: deadline_ts,
        request,
    }) {
        Ok(frame) => frame,
        Err(err) => {
            shared.write_json(&tool_error_json(
                id,
                format!("Cannot encode MCP tool call frame: {err}"),
            ));
            return;
        }
    };
    if frame.len() > stead_holder::spool::MAX_LINK_FRAME_LEN {
        shared.write_json(&tool_error_json(
            id,
            format!(
                "MCP request of {} bytes exceeds the holder frame limit.",
                frame.len()
            ),
        ));
        return;
    }

    let nonce = {
        let mut state = shared
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if state.pending.contains_key(&key) {
            drop(state);
            shared.write_json(&jsonrpc_error(
                id,
                JSONRPC_INVALID_REQUEST,
                "Duplicate in-flight JSON-RPC request `id`",
            ));
            return;
        }
        state.next_call_nonce += 1;
        let nonce = state.next_call_nonce;
        state.pending.insert(
            key.clone(),
            PendingCall {
                nonce,
                id,
                deadline,
            },
        );
        shared.changed.notify_all();
        nonce
    };

    shared.send_call(QueuedCall { nonce, key, frame });
}

fn deadline_instant(hold_timeout: Duration) -> Instant {
    let timeout = hold_timeout.min(MAX_HOLD_TIMEOUT);
    Instant::now()
        .checked_add(timeout)
        .unwrap_or_else(Instant::now)
}

fn deadline_timestamp(hold_timeout: Duration) -> Timestamp {
    let timeout = hold_timeout.min(MAX_HOLD_TIMEOUT);
    let now_ms = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_millis());
    let deadline_ms = now_ms.saturating_add(timeout.as_millis());
    let millis = i64::try_from(deadline_ms)
        .unwrap_or(MAX_TIMESTAMP_UNIX_MILLIS)
        .min(MAX_TIMESTAMP_UNIX_MILLIS);
    Timestamp::from_unix_millis(millis).unwrap_or_else(|| {
        Timestamp::from_unix_millis(MAX_TIMESTAMP_UNIX_MILLIS).expect("max timestamp valid")
    })
}

fn is_shutdown<W>(shared: &Shared<W>) -> bool {
    shared
        .state
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .shutdown
}

fn wait_or_shutdown<W>(shared: &Shared<W>, duration: Duration) {
    let state = shared
        .state
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    if state.shutdown {
        return;
    }
    let _ = shared
        .changed
        .wait_timeout(state, duration)
        .unwrap_or_else(|poisoned| poisoned.into_inner());
}

fn tool_error_json(id: Value, message: impl Into<String>) -> Value {
    let result = enforce_limit(ToolResult::error(message), MAX_RESULT_BYTES);
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "result": result.to_json(),
    })
}

fn jsonrpc_error(id: Value, code: i64, message: impl Into<String>) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "error": {
            "code": code,
            "message": message.into(),
        }
    })
}

#[cfg(test)]
mod tests {
    use std::io::{BufReader, Read};
    use std::os::unix::net::{UnixListener, UnixStream};
    use std::sync::mpsc;

    use stead_holder::protocol::{self, ClientMessage, Decoder, HolderMessage, PROTOCOL_VERSION};

    use super::*;
    use crate::mcp::link::{decode_shim_frame, encode_server_frame};

    /// A tiny scripted Unix-socket holder for testing `shim::run` directly in-process.
    struct FakeHolder {
        socket: PathBuf,
        dir: PathBuf,
    }

    impl FakeHolder {
        fn bind() -> (Self, UnixListener) {
            use std::sync::atomic::{AtomicUsize, Ordering};
            static NEXT: AtomicUsize = AtomicUsize::new(0);
            // Keep the directory and socket names short so `UnixListener::bind` stays under
            // macOS's 104-byte `SUN_LEN` even when `TMPDIR` is a long `/var/folders/...` path.
            let dir = std::env::temp_dir().join(format!(
                "sm-{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            ));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).unwrap();
            let socket = dir.join("s");
            let listener = UnixListener::bind(&socket).unwrap();
            (Self { socket, dir }, listener)
        }
    }

    impl Drop for FakeHolder {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.dir);
        }
    }

    /// Channel-backed `Write` capturing every complete JSON line written by the shim.
    struct LineSink {
        buf: Vec<u8>,
        tx: mpsc::Sender<Value>,
    }

    impl LineSink {
        fn new() -> (Self, mpsc::Receiver<Value>) {
            let (tx, rx) = mpsc::channel();
            (
                Self {
                    buf: Vec::new(),
                    tx,
                },
                rx,
            )
        }
    }

    impl Write for LineSink {
        fn write(&mut self, data: &[u8]) -> io::Result<usize> {
            self.buf.extend_from_slice(data);
            while let Some(pos) = self.buf.iter().position(|&b| b == b'\n') {
                let line: Vec<u8> = self.buf.drain(..=pos).collect();
                let value: Value = serde_json::from_slice(&line)
                    .map_err(|err| io::Error::new(io::ErrorKind::InvalidData, err))?;
                let _ = self.tx.send(value);
            }
            Ok(data.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    /// Channel-backed `Read` for feeding lines into `shim::run` interactively.
    struct PipeReader {
        rx: mpsc::Receiver<Vec<u8>>,
        buf: VecDeque<u8>,
    }

    impl PipeReader {
        fn new() -> (mpsc::Sender<Vec<u8>>, BufReader<Self>) {
            let (tx, rx) = mpsc::channel();
            (
                tx,
                BufReader::new(Self {
                    rx,
                    buf: VecDeque::new(),
                }),
            )
        }
    }

    impl Read for PipeReader {
        fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
            while self.buf.is_empty() {
                match self.rx.recv() {
                    Ok(chunk) => self.buf.extend(chunk),
                    Err(_) => return Ok(0),
                }
            }
            let n = out.len().min(self.buf.len());
            for slot in &mut out[..n] {
                *slot = self.buf.pop_front().unwrap();
            }
            Ok(n)
        }
    }

    fn handshake_link_shim(stream: &mut UnixStream, cache: Option<&ServerMessage>) {
        let mut dec = Decoder::<ClientMessage>::new();
        let mut buf = [0u8; 4096];
        loop {
            let n = stream.read(&mut buf).unwrap();
            assert!(n > 0);
            dec.push(&buf[..n]);
            if let Some(msg) = dec.next_message().unwrap() {
                assert!(matches!(
                    msg,
                    ClientMessage::Hello {
                        protocol_version: PROTOCOL_VERSION,
                        ..
                    }
                ));
                break;
            }
        }
        stream
            .write_all(
                &protocol::encode(&HolderMessage::Welcome {
                    protocol_version: PROTOCOL_VERSION,
                })
                .unwrap(),
            )
            .unwrap();
        if let Some(cache) = cache {
            let bytes = encode_server_frame(cache).unwrap();
            stream
                .write_all(&protocol::encode(&HolderMessage::LinkReply { bytes }).unwrap())
                .unwrap();
        }
    }

    fn read_shim_frame(stream: &mut UnixStream, dec: &mut Decoder<ClientMessage>) -> ShimMessage {
        let mut buf = [0u8; 4096];
        loop {
            if let Some(ClientMessage::LinkFrame { bytes }) = dec.next_message().unwrap() {
                stream
                    .write_all(&protocol::encode(&HolderMessage::LinkQueued).unwrap())
                    .unwrap();
                return decode_shim_frame(&bytes).unwrap();
            }
            let n = stream.read(&mut buf).unwrap();
            assert!(n > 0, "shim closed holder socket unexpectedly");
            dec.push(&buf[..n]);
        }
    }

    fn send_line(tx: &mpsc::Sender<Vec<u8>>, value: &Value) {
        let mut bytes = serde_json::to_vec(value).unwrap();
        bytes.push(b'\n');
        tx.send(bytes).unwrap();
    }

    #[test]
    fn default_hold_timeout_is_two_minutes() {
        assert_eq!(DEFAULT_HOLD_TIMEOUT, Duration::from_secs(120));
    }

    #[test]
    fn serves_cache_reports_tools_listed_handles_discover_and_forwards_calls_with_deadline() {
        let (holder, listener) = FakeHolder::bind();
        let initial_cache = ServerMessage::ToolsCache {
            initialize: json!({
                "protocolVersion": "2025-03-26",
                "capabilities": { "tools": { "listChanged": true } },
                "serverInfo": { "name": "stead", "version": "0.0.0" }
            }),
            tools_list: json!({ "tools": [{ "name": "link" }] }),
        };
        let updated_cache = ServerMessage::ToolsCache {
            initialize: json!({ "protocolVersion": "2025-03-26" }),
            tools_list: json!({ "tools": [{ "name": "link" }, { "name": "unlink" }] }),
        };

        let cache_clone = initial_cache.clone();
        let updated_clone = updated_cache.clone();
        let (push_update_tx, push_update_rx) = mpsc::channel();
        let holder_thread = thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            handshake_link_shim(&mut stream, Some(&cache_clone));
            let mut dec = Decoder::new();

            // 1. tools/list triggers ShimMessage::ToolsListed.
            assert_eq!(
                read_shim_frame(&mut stream, &mut dec),
                ShimMessage::ToolsListed
            );

            // 2. Wait until the test has observed the initial tools/list reply, then push an
            //    updated tools_cache -> shim emits notifications/tools/list_changed.
            push_update_rx.recv_timeout(Duration::from_secs(5)).unwrap();
            let bytes = encode_server_frame(&updated_clone).unwrap();
            stream
                .write_all(&protocol::encode(&HolderMessage::LinkReply { bytes }).unwrap())
                .unwrap();

            // 3. Receive two concurrent tools/call frames and reply out of order.
            let ShimMessage::ToolsCall {
                deadline: d1,
                request: r1,
            } = read_shim_frame(&mut stream, &mut dec)
            else {
                panic!("expected tools_call 1");
            };
            let ShimMessage::ToolsCall {
                deadline: d2,
                request: r2,
            } = read_shim_frame(&mut stream, &mut dec)
            else {
                panic!("expected tools_call 2");
            };
            assert!(d1.unix_millis() > 0);
            assert!(d2.unix_millis() >= d1.unix_millis());
            assert_eq!(r1["id"], "c1");
            assert_eq!(r2["id"], 2);

            for reply in [
                json!({"jsonrpc": "2.0", "id": 2, "result": {"content": [{"type": "text", "text": "two"}], "isError": false}}),
                json!({"jsonrpc": "2.0", "id": "c1", "result": {"content": [{"type": "text", "text": "one"}], "isError": false}}),
            ] {
                let bytes =
                    encode_server_frame(&ServerMessage::ToolsCallResponse { response: reply })
                        .unwrap();
                stream
                    .write_all(&protocol::encode(&HolderMessage::LinkReply { bytes }).unwrap())
                    .unwrap();
            }

            // Keep connection alive until shim exits.
            let mut eof = [0u8; 16];
            let _ = stream.read(&mut eof);
        });

        let (stdin_tx, stdin_reader) = PipeReader::new();
        let (sink, stdout_rx) = LineSink::new();
        let config = ShimConfig {
            socket_path: holder.socket.clone(),
            hold_timeout: Duration::from_secs(5),
        };
        let shim_thread = thread::spawn(move || run(config, stdin_reader, sink));

        // Unknown method `server/discover` (used by agy 1.6.4) gets -32601 so agy falls back.
        send_line(
            &stdin_tx,
            &json!({"jsonrpc": "2.0", "id": 0, "method": "server/discover", "params": {}}),
        );
        let discover = stdout_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        assert_eq!(discover["id"], 0);
        assert_eq!(discover["error"]["code"], JSONRPC_METHOD_NOT_FOUND);

        // initialize answered from cache.
        send_line(
            &stdin_tx,
            &json!({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {}}),
        );
        let init = stdout_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        assert_eq!(init["id"], 1);
        assert_eq!(init["result"]["serverInfo"]["name"], "stead");

        // Notification ignored cleanly; ping answered immediately.
        send_line(
            &stdin_tx,
            &json!({"jsonrpc": "2.0", "method": "notifications/initialized"}),
        );
        send_line(
            &stdin_tx,
            &json!({"jsonrpc": "2.0", "id": "p", "method": "ping"}),
        );
        let ping = stdout_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        assert_eq!(ping, json!({"jsonrpc": "2.0", "id": "p", "result": {}}));

        // tools/list answered from cache and sends ToolsListed.
        send_line(
            &stdin_tx,
            &json!({"jsonrpc": "2.0", "id": 2, "method": "tools/list"}),
        );
        let list = stdout_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        assert_eq!(list["id"], 2);
        assert_eq!(list["result"]["tools"][0]["name"], "link");

        // Holder pushes updated tools_cache -> shim notifies list_changed and serves new list.
        let _ = push_update_tx.send(());
        let changed = stdout_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        assert_eq!(changed["method"], "notifications/tools/list_changed");
        send_line(
            &stdin_tx,
            &json!({"jsonrpc": "2.0", "id": 3, "method": "tools/list"}),
        );
        let list2 = stdout_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        assert_eq!(list2["result"]["tools"].as_array().unwrap().len(), 2);

        // Concurrent tools/call requests forwarded unchanged and answered out of order.
        send_line(
            &stdin_tx,
            &json!({"jsonrpc": "2.0", "id": "c1", "method": "tools/call", "params": {"name": "link", "arguments": {"url": "https://example.com"}}}),
        );
        send_line(
            &stdin_tx,
            &json!({"jsonrpc": "2.0", "id": 2, "method": "tools/call", "params": {"name": "unlink", "arguments": {"url": "https://example.com"}}}),
        );
        let r_first = stdout_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        let r_second = stdout_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        assert_eq!(r_first["id"], 2);
        assert_eq!(r_first["result"]["content"][0]["text"], "two");
        assert_eq!(r_second["id"], "c1");
        assert_eq!(r_second["result"]["content"][0]["text"], "one");

        drop(stdin_tx);
        shim_thread.join().unwrap().unwrap();
        holder_thread.join().unwrap();
    }

    #[test]
    fn hold_timeout_returns_steady_unavailable_and_drops_late_replies_without_exiting() {
        let (holder, listener) = FakeHolder::bind();
        let cache = ServerMessage::ToolsCache {
            initialize: json!({ "protocolVersion": "2025-03-26" }),
            tools_list: json!({ "tools": [] }),
        };

        let (connected_tx, connected_rx) = mpsc::channel();
        let (timed_out_tx, timed_out_rx) = mpsc::channel();
        let (reconnected_tx, reconnected_rx) = mpsc::channel();
        let cache_clone = cache.clone();
        let holder_thread = thread::spawn(move || {
            // First connection accepts a call and holds it until the shim reports the hold
            // timeout, then sends a late reply and drops the connection.
            let (mut stream1, _) = listener.accept().unwrap();
            handshake_link_shim(&mut stream1, Some(&cache_clone));
            let _ = connected_tx.send(());
            let mut dec = Decoder::new();
            assert!(matches!(
                read_shim_frame(&mut stream1, &mut dec),
                ShimMessage::ToolsCall { .. }
            ));
            timed_out_rx.recv_timeout(Duration::from_secs(5)).unwrap();
            let late = encode_server_frame(&ServerMessage::ToolsCallResponse {
                response: json!({"jsonrpc": "2.0", "id": 7, "result": {"content": [{"type": "text", "text": "too-late"}], "isError": false}}),
            })
            .unwrap();
            stream1
                .write_all(&protocol::encode(&HolderMessage::LinkReply { bytes: late }).unwrap())
                .unwrap();
            let _ = stream1.flush();
            let _ = stream1.shutdown(std::net::Shutdown::Write);
            drop(stream1);

            // Second connection proves the shim processed the late reply + EOF and reconnected
            // instead of exiting.
            let (mut stream2, _) = listener.accept().unwrap();
            handshake_link_shim(&mut stream2, Some(&cache_clone));
            let _ = reconnected_tx.send(());
            let mut eof = [0u8; 16];
            let _ = stream2.read(&mut eof);
        });

        let (stdin_tx, stdin_reader) = PipeReader::new();
        let (sink, stdout_rx) = LineSink::new();
        let config = ShimConfig {
            socket_path: holder.socket.clone(),
            hold_timeout: Duration::from_millis(250),
        };
        let shim_thread = thread::spawn(move || run(config, stdin_reader, sink));

        // Ensure stream1 is connected and its initial cache/writer are live before sending the
        // timed call so CI scheduling jitter cannot expire id=7 before stream1 connects.
        connected_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        send_line(
            &stdin_tx,
            &json!({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {}}),
        );
        let init = stdout_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        assert_eq!(init["id"], 1);
        assert_eq!(init["result"]["protocolVersion"], "2025-03-26");

        send_line(
            &stdin_tx,
            &json!({"jsonrpc": "2.0", "id": 7, "method": "tools/call", "params": {"name": "link", "arguments": {}}}),
        );
        let timed_out = stdout_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        assert_eq!(timed_out["id"], 7);
        assert_eq!(timed_out["result"]["isError"], true);
        let text = timed_out["result"]["content"][0]["text"].as_str().unwrap();
        assert!(text.contains("Steady unavailable"), "{text}");
        assert!(
            text.contains("will not run later unless Steady had already started it"),
            "{text}"
        );

        // Release the late reply and wait for the shim to drain stream1 (dropping the late id=7
        // reply) and complete the stream2 reconnect before sending ping and shutting down.
        let _ = timed_out_tx.send(());
        reconnected_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        send_line(
            &stdin_tx,
            &json!({"jsonrpc": "2.0", "id": 8, "method": "ping"}),
        );
        let ping = stdout_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        assert_eq!(ping, json!({"jsonrpc": "2.0", "id": 8, "result": {}}));

        drop(stdin_tx);
        shim_thread.join().unwrap().unwrap();
        holder_thread.join().unwrap();
    }

    #[test]
    fn oversized_call_does_not_drift_ack_counter_and_dropped_write_recovers_on_reconnect() {
        let (holder, listener) = FakeHolder::bind();
        let cache = ServerMessage::ToolsCache {
            initialize: json!({ "protocolVersion": "2025-03-26" }),
            tools_list: json!({ "tools": [{ "name": "link", "description": "Link", "inputSchema": {"type": "object"} }] }),
        };

        let (conn1_dropped_tx, conn1_dropped_rx) = mpsc::channel();
        let cache_clone = cache.clone();
        let holder_thread = thread::spawn(move || {
            let (mut stream1, _) = listener.accept().unwrap();
            handshake_link_shim(&mut stream1, Some(&cache_clone));
            let mut dec = Decoder::new();
            // After an oversized request fails client-side, ToolsListed must arrive cleanly and
            // receive its LinkQueued ack without stalling.
            assert_eq!(
                read_shim_frame(&mut stream1, &mut dec),
                ShimMessage::ToolsListed
            );
            // Drop stream1 before the next tools/call arrives; the shim must reconnect and
            // deliver the call on stream2 without stranding it.
            drop(stream1);
            let _ = conn1_dropped_tx.send(());

            let (mut stream2, _) = listener.accept().unwrap();
            handshake_link_shim(&mut stream2, Some(&cache_clone));
            let mut dec2 = Decoder::new();
            let ShimMessage::ToolsCall { request, .. } = read_shim_frame(&mut stream2, &mut dec2)
            else {
                panic!("expected reconnected ToolsCall");
            };
            assert_eq!(request["id"], 99);
            let reply = encode_server_frame(&ServerMessage::ToolsCallResponse {
                response: json!({
                    "jsonrpc": "2.0",
                    "id": 99,
                    "result": { "content": [{ "type": "text", "text": "recovered" }], "isError": false }
                }),
            })
            .unwrap();
            stream2
                .write_all(&protocol::encode(&HolderMessage::LinkReply { bytes: reply }).unwrap())
                .unwrap();
            let mut eof = [0u8; 16];
            let _ = stream2.read(&mut eof);
        });

        let (stdin_tx, stdin_reader) = PipeReader::new();
        let (sink, stdout_rx) = LineSink::new();
        let config = ShimConfig {
            socket_path: holder.socket.clone(),
            hold_timeout: Duration::from_secs(5),
        };
        let shim_thread = thread::spawn(move || run(config, stdin_reader, sink));

        // Ensure stream1 is connected and cached so the ack timing check below measures only the
        // local ToolsListed -> LinkQueued round-trip, not initial connection startup.
        send_line(
            &stdin_tx,
            &json!({"jsonrpc": "2.0", "id": 0, "method": "initialize", "params": {}}),
        );
        let init = stdout_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        assert_eq!(init["id"], 0);

        // 1. Oversized tools/call fails client-side with LinkFrameTooLarge and does not drift
        //    sent_on_conn.
        let huge = "x".repeat(stead_holder::spool::MAX_LINK_FRAME_LEN + 64);
        send_line(
            &stdin_tx,
            &json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call", "params": {"name": "link", "arguments": {"url": huge}}}),
        );
        let too_large = stdout_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        assert_eq!(too_large["id"], 1);
        assert_eq!(too_large["result"]["isError"], true);
        assert!(
            too_large["result"]["content"][0]["text"]
                .as_str()
                .unwrap()
                .contains("exceeds the holder frame limit")
        );

        // 2. tools/list ack must complete promptly (well under the 500 ms ack timeout).
        let started = Instant::now();
        send_line(
            &stdin_tx,
            &json!({"jsonrpc": "2.0", "id": 2, "method": "tools/list"}),
        );
        let listed = stdout_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        assert_eq!(listed["id"], 2);
        assert!(
            started.elapsed() < Duration::from_millis(400),
            "ToolsListed ack stalled due to counter drift: {:?}",
            started.elapsed()
        );

        // 3. Wait until stream1 is closed on the holder side, then send a call; it must hit a
        //    dead socket or disconnected writer and be delivered over stream2 without stranding.
        conn1_dropped_rx
            .recv_timeout(Duration::from_secs(5))
            .unwrap();
        send_line(
            &stdin_tx,
            &json!({"jsonrpc": "2.0", "id": 99, "method": "tools/call", "params": {"name": "link", "arguments": {}}}),
        );
        let recovered = stdout_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        assert_eq!(recovered["id"], 99);
        assert_eq!(recovered["result"]["content"][0]["text"], "recovered");

        drop(stdin_tx);
        shim_thread.join().unwrap().unwrap();
        holder_thread.join().unwrap();
    }

    fn read_shim_frame_without_ack(
        stream: &mut UnixStream,
        dec: &mut Decoder<ClientMessage>,
    ) -> ShimMessage {
        let mut buf = [0u8; 4096];
        loop {
            if let Some(ClientMessage::LinkFrame { bytes }) = dec.next_message().unwrap() {
                return decode_shim_frame(&bytes).unwrap();
            }
            let n = stream.read(&mut buf).unwrap();
            assert!(n > 0, "shim closed holder socket unexpectedly");
            dec.push(&buf[..n]);
        }
    }

    #[test]
    fn tools_listed_is_resent_after_pre_ack_disconnect_and_preserves_queued_calls_in_fifo_order() {
        let (holder, listener) = FakeHolder::bind();
        let cache = ServerMessage::ToolsCache {
            initialize: json!({ "protocolVersion": "2025-03-26" }),
            tools_list: json!({ "tools": [{ "name": "link", "description": "Link", "inputSchema": {"type": "object"} }] }),
        };

        let (conn1_dropped_tx, conn1_dropped_rx) = mpsc::channel();
        let (allow_conn2_tx, allow_conn2_rx) = mpsc::channel();
        let (listed_replied_tx, listed_replied_rx) = mpsc::channel();
        let (conn3_dropped_tx, conn3_dropped_rx) = mpsc::channel();
        let (allow_conn4_tx, allow_conn4_rx) = mpsc::channel();
        let cache_clone = cache.clone();
        let holder_thread = thread::spawn(move || {
            // 1. First connection delivers cache, reads ToolsListed, and drops BEFORE sending
            //    LinkQueued (pre-ack disconnect).
            let (mut stream1, _) = listener.accept().unwrap();
            handshake_link_shim(&mut stream1, Some(&cache_clone));
            let mut dec1 = Decoder::new();
            assert_eq!(
                read_shim_frame_without_ack(&mut stream1, &mut dec1),
                ShimMessage::ToolsListed
            );
            drop(stream1);
            let _ = conn1_dropped_tx.send(());

            // 2. Wait until the test confirms tools/list did not reply during the disconnect, then
            //    accept conn2, read Hello, shut down its read side BEFORE sending Welcome so the
            //    very first flush write (`ToolsListed`) deterministically hits EPIPE, and drop it.
            allow_conn2_rx.recv_timeout(Duration::from_secs(5)).unwrap();
            let (mut stream2, _) = listener.accept().unwrap();
            let mut dec2 = Decoder::<ClientMessage>::new();
            let mut buf2 = [0u8; 4096];
            loop {
                let n = stream2.read(&mut buf2).unwrap();
                assert!(n > 0);
                dec2.push(&buf2[..n]);
                if let Some(msg) = dec2.next_message().unwrap() {
                    assert!(matches!(
                        msg,
                        ClientMessage::Hello {
                            protocol_version: PROTOCOL_VERSION,
                            ..
                        }
                    ));
                    break;
                }
            }
            stream2.shutdown(std::net::Shutdown::Read).unwrap();
            stream2
                .write_all(
                    &protocol::encode(&HolderMessage::Welcome {
                        protocol_version: PROTOCOL_VERSION,
                    })
                    .unwrap(),
                )
                .unwrap();
            drop(stream2);

            // 3. Third connection must receive ToolsListed again and ack it so tools/list replies.
            let (mut stream3, _) = listener.accept().unwrap();
            handshake_link_shim(&mut stream3, Some(&cache_clone));
            let mut dec3 = Decoder::new();
            assert_eq!(
                read_shim_frame(&mut stream3, &mut dec3),
                ShimMessage::ToolsListed
            );
            listed_replied_rx
                .recv_timeout(Duration::from_secs(5))
                .unwrap();
            drop(stream3);
            let _ = conn3_dropped_tx.send(());

            // 4. Wait until both tools/call frames have been queued while disconnected, then accept
            //    conn4, shut down its read side before Welcome so flushing call 10 hits EPIPE, and
            //    drop it.
            allow_conn4_rx.recv_timeout(Duration::from_secs(5)).unwrap();
            let (mut stream4, _) = listener.accept().unwrap();
            let mut dec4 = Decoder::<ClientMessage>::new();
            let mut buf4 = [0u8; 4096];
            loop {
                let n = stream4.read(&mut buf4).unwrap();
                assert!(n > 0);
                dec4.push(&buf4[..n]);
                if let Some(msg) = dec4.next_message().unwrap() {
                    assert!(matches!(
                        msg,
                        ClientMessage::Hello {
                            protocol_version: PROTOCOL_VERSION,
                            ..
                        }
                    ));
                    break;
                }
            }
            stream4.shutdown(std::net::Shutdown::Read).unwrap();
            stream4
                .write_all(
                    &protocol::encode(&HolderMessage::Welcome {
                        protocol_version: PROTOCOL_VERSION,
                    })
                    .unwrap(),
                )
                .unwrap();
            drop(stream4);

            // 5. Fifth connection must NOT resend the already-acked ToolsListed, and must deliver
            //    both queued calls in exact FIFO order (id=10 then id=11).
            let (mut stream5, _) = listener.accept().unwrap();
            handshake_link_shim(&mut stream5, Some(&cache_clone));
            let mut dec5 = Decoder::new();
            let ShimMessage::ToolsCall { request: first, .. } =
                read_shim_frame(&mut stream5, &mut dec5)
            else {
                panic!("expected first queued ToolsCall");
            };
            let ShimMessage::ToolsCall {
                request: second, ..
            } = read_shim_frame(&mut stream5, &mut dec5)
            else {
                panic!("expected second queued ToolsCall");
            };
            assert_eq!(first["id"], 10);
            assert_eq!(second["id"], 11);

            for (id, text) in [(10, "first-ok"), (11, "second-ok")] {
                let bytes = encode_server_frame(&ServerMessage::ToolsCallResponse {
                    response: json!({
                        "jsonrpc": "2.0",
                        "id": id,
                        "result": { "content": [{ "type": "text", "text": text }], "isError": false }
                    }),
                })
                .unwrap();
                stream5
                    .write_all(&protocol::encode(&HolderMessage::LinkReply { bytes }).unwrap())
                    .unwrap();
            }
            let mut eof = [0u8; 16];
            let _ = stream5.read(&mut eof);
        });

        let (stdin_tx, stdin_reader) = PipeReader::new();
        let (sink, stdout_rx) = LineSink::new();
        let config = ShimConfig {
            socket_path: holder.socket.clone(),
            hold_timeout: Duration::from_secs(5),
        };
        let shim_thread = thread::spawn(move || run(config, stdin_reader, sink));

        // tools/list triggers ToolsListed on conn1, which drops pre-ack; tools/list must wait
        // across conn1's drop and conn2's flush EPIPE until conn3 sends LinkQueued.
        send_line(
            &stdin_tx,
            &json!({"jsonrpc": "2.0", "id": 1, "method": "tools/list"}),
        );
        conn1_dropped_rx
            .recv_timeout(Duration::from_secs(5))
            .unwrap();
        assert_eq!(
            stdout_rx.recv_timeout(Duration::from_millis(200)),
            Err(mpsc::RecvTimeoutError::Timeout),
            "tools/list must not reply before LinkQueued after pre-ack disconnect"
        );
        let _ = allow_conn2_tx.send(());

        let listed = stdout_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        assert_eq!(listed["id"], 1);
        let _ = listed_replied_tx.send(());
        conn3_dropped_rx
            .recv_timeout(Duration::from_secs(5))
            .unwrap();

        // Queue two calls while disconnected (conn3 is closed and conn4 has not been accepted
        // yet), round-trip ping to guarantee both are enqueued in FIFO order, then release conn4.
        send_line(
            &stdin_tx,
            &json!({"jsonrpc": "2.0", "id": 10, "method": "tools/call", "params": {"name": "link", "arguments": {"seq": 1}}}),
        );
        send_line(
            &stdin_tx,
            &json!({"jsonrpc": "2.0", "id": 11, "method": "tools/call", "params": {"name": "link", "arguments": {"seq": 2}}}),
        );
        send_line(
            &stdin_tx,
            &json!({"jsonrpc": "2.0", "id": "sync", "method": "ping"}),
        );
        let sync = stdout_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        assert_eq!(sync["id"], "sync");
        let _ = allow_conn4_tx.send(());

        let r1 = stdout_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        let r2 = stdout_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        assert_eq!(r1["id"], 10);
        assert_eq!(r1["result"]["content"][0]["text"], "first-ok");
        assert_eq!(r2["id"], 11);
        assert_eq!(r2["result"]["content"][0]["text"], "second-ok");

        drop(stdin_tx);
        shim_thread.join().unwrap().unwrap();
        holder_thread.join().unwrap();
    }

    #[test]
    fn cancelled_or_expired_unsent_call_is_not_sent_when_id_is_reused() {
        let (holder, listener) = FakeHolder::bind();
        let cache = ServerMessage::ToolsCache {
            initialize: json!({ "protocolVersion": "2025-03-26" }),
            tools_list: json!({ "tools": [] }),
        };

        let (allow_connect_tx, allow_connect_rx) = mpsc::channel();
        let cache_clone = cache.clone();
        let holder_thread = thread::spawn(move || {
            // Wait until the shim has cancelled id=1 and timed out id=2, then re-sent new calls
            // reusing both ids before connecting.
            allow_connect_rx
                .recv_timeout(Duration::from_secs(5))
                .unwrap();
            let (mut stream, _) = listener.accept().unwrap();
            handshake_link_shim(&mut stream, Some(&cache_clone));
            let mut dec = Decoder::new();
            let ShimMessage::ToolsCall { request: first, .. } =
                read_shim_frame(&mut stream, &mut dec)
            else {
                panic!("expected first surviving ToolsCall");
            };
            let ShimMessage::ToolsCall {
                request: second, ..
            } = read_shim_frame(&mut stream, &mut dec)
            else {
                panic!("expected second surviving ToolsCall");
            };
            // Neither stale frame ("stale-cancel" or "stale-expired") may ever be delivered.
            assert_eq!(first["id"], 1);
            assert_eq!(first["params"]["arguments"]["tag"], "fresh-after-cancel");
            assert_eq!(second["id"], 2);
            assert_eq!(second["params"]["arguments"]["tag"], "fresh-after-expire");

            for (id, text) in [(1, "fresh-1"), (2, "fresh-2")] {
                let bytes = encode_server_frame(&ServerMessage::ToolsCallResponse {
                    response: json!({
                        "jsonrpc": "2.0",
                        "id": id,
                        "result": { "content": [{ "type": "text", "text": text }], "isError": false }
                    }),
                })
                .unwrap();
                stream
                    .write_all(&protocol::encode(&HolderMessage::LinkReply { bytes }).unwrap())
                    .unwrap();
            }
            let mut eof = [0u8; 16];
            let _ = stream.read(&mut eof);
        });

        // Start the shim before calling `listener.accept()` so `LinkClient::connect` waits in
        // handshake for `Welcome` and `state.writer` stays `None` while calls are queued.
        let (stdin_tx, stdin_reader) = PipeReader::new();
        let (sink, stdout_rx) = LineSink::new();
        let config = ShimConfig {
            socket_path: holder.socket.clone(),
            hold_timeout: Duration::from_millis(500),
        };
        let shim_thread = thread::spawn(move || run(config, stdin_reader, sink));

        // 1. Queue id=2 (will expire at 400 ms while holder is not accepting yet).
        send_line(
            &stdin_tx,
            &json!({"jsonrpc": "2.0", "id": 2, "method": "tools/call", "params": {"name": "link", "arguments": {"tag": "stale-expired"}}}),
        );
        let expired = stdout_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        assert_eq!(expired["id"], 2);
        assert_eq!(expired["result"]["isError"], true);

        // 2. Queue id=1, immediately cancel it, then reuse both id=1 and id=2 right before
        //    letting the holder accept the connection.
        send_line(
            &stdin_tx,
            &json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call", "params": {"name": "link", "arguments": {"tag": "stale-cancel"}}}),
        );
        send_line(
            &stdin_tx,
            &json!({"jsonrpc": "2.0", "method": "notifications/cancelled", "params": {"requestId": 1}}),
        );
        send_line(
            &stdin_tx,
            &json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call", "params": {"name": "link", "arguments": {"tag": "fresh-after-cancel"}}}),
        );
        send_line(
            &stdin_tx,
            &json!({"jsonrpc": "2.0", "id": 2, "method": "tools/call", "params": {"name": "link", "arguments": {"tag": "fresh-after-expire"}}}),
        );
        // Round-trip a ping on the same stdin thread to guarantee all four lines above were
        // processed before releasing the holder accept.
        send_line(
            &stdin_tx,
            &json!({"jsonrpc": "2.0", "id": "sync", "method": "ping"}),
        );
        let sync = stdout_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        assert_eq!(sync["id"], "sync");
        let _ = allow_connect_tx.send(());

        let r1 = stdout_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        let r2 = stdout_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        assert_eq!(r1["id"], 1);
        assert_eq!(r1["result"]["content"][0]["text"], "fresh-1");
        assert_eq!(r2["id"], 2);
        assert_eq!(r2["result"]["content"][0]["text"], "fresh-2");

        drop(stdin_tx);
        shim_thread.join().unwrap().unwrap();
        holder_thread.join().unwrap();
    }

    #[test]
    fn tools_list_waits_for_link_queued_past_500ms() {
        let (holder, listener) = FakeHolder::bind();
        let cache = ServerMessage::ToolsCache {
            initialize: json!({ "protocolVersion": "2025-03-26" }),
            tools_list: json!({ "tools": [{ "name": "link", "description": "Link", "inputSchema": {"type": "object"} }] }),
        };

        let (release_ack_tx, release_ack_rx) = mpsc::channel();
        let (listed_received_tx, listed_received_rx) = mpsc::channel();
        let cache_clone = cache.clone();
        let holder_thread = thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            handshake_link_shim(&mut stream, Some(&cache_clone));
            let mut dec = Decoder::new();
            assert_eq!(
                read_shim_frame_without_ack(&mut stream, &mut dec),
                ShimMessage::ToolsListed
            );
            let _ = listed_received_tx.send(());
            release_ack_rx.recv_timeout(Duration::from_secs(5)).unwrap();
            stream
                .write_all(&protocol::encode(&HolderMessage::LinkQueued).unwrap())
                .unwrap();
            let mut eof = [0u8; 16];
            let _ = stream.read(&mut eof);
        });

        let (stdin_tx, stdin_reader) = PipeReader::new();
        let (sink, stdout_rx) = LineSink::new();
        let config = ShimConfig {
            socket_path: holder.socket.clone(),
            hold_timeout: Duration::from_secs(5),
        };
        let shim_thread = thread::spawn(move || run(config, stdin_reader, sink));

        send_line(
            &stdin_tx,
            &json!({"jsonrpc": "2.0", "id": 0, "method": "initialize", "params": {}}),
        );
        assert_eq!(
            stdout_rx.recv_timeout(Duration::from_secs(5)).unwrap()["id"],
            0
        );

        send_line(
            &stdin_tx,
            &json!({"jsonrpc": "2.0", "id": 1, "method": "tools/list"}),
        );
        listed_received_rx
            .recv_timeout(Duration::from_secs(5))
            .unwrap();
        assert_eq!(
            stdout_rx.recv_timeout(Duration::from_millis(700)),
            Err(mpsc::RecvTimeoutError::Timeout),
            "tools/list must not reply before LinkQueued arrives even past 500ms"
        );
        let _ = release_ack_tx.send(());
        let listed = stdout_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        assert_eq!(listed["id"], 1);
        assert_eq!(listed["result"]["tools"][0]["name"], "link");

        drop(stdin_tx);
        shim_thread.join().unwrap().unwrap();
        holder_thread.join().unwrap();
    }

    #[test]
    fn tools_list_waits_for_reconnect_when_writer_is_disconnected() {
        let (holder, listener) = FakeHolder::bind();
        let cache = ServerMessage::ToolsCache {
            initialize: json!({ "protocolVersion": "2025-03-26" }),
            tools_list: json!({ "tools": [{ "name": "link", "description": "Link", "inputSchema": {"type": "object"} }] }),
        };

        let (init_done_tx, init_done_rx) = mpsc::channel();
        let (conn1_dropped_tx, conn1_dropped_rx) = mpsc::channel();
        let (allow_conn2_tx, allow_conn2_rx) = mpsc::channel();
        let (listed_received_tx, listed_received_rx) = mpsc::channel();
        let (release_ack_tx, release_ack_rx) = mpsc::channel();
        let cache_clone = cache.clone();
        let holder_thread = thread::spawn(move || {
            let (mut stream1, _) = listener.accept().unwrap();
            handshake_link_shim(&mut stream1, Some(&cache_clone));
            init_done_rx.recv_timeout(Duration::from_secs(5)).unwrap();
            drop(stream1);
            let _ = conn1_dropped_tx.send(());

            // Hold conn2 back until tools/list has been sent while disconnected, then verify
            // tools/list waits for both the reconnect and LinkQueued before replying.
            allow_conn2_rx.recv_timeout(Duration::from_secs(5)).unwrap();
            let (mut stream2, _) = listener.accept().unwrap();
            handshake_link_shim(&mut stream2, Some(&cache_clone));
            let mut dec2 = Decoder::new();
            assert_eq!(
                read_shim_frame_without_ack(&mut stream2, &mut dec2),
                ShimMessage::ToolsListed
            );
            let _ = listed_received_tx.send(());
            release_ack_rx.recv_timeout(Duration::from_secs(5)).unwrap();
            stream2
                .write_all(&protocol::encode(&HolderMessage::LinkQueued).unwrap())
                .unwrap();
            let mut eof = [0u8; 16];
            let _ = stream2.read(&mut eof);
        });

        let (stdin_tx, stdin_reader) = PipeReader::new();
        let (sink, stdout_rx) = LineSink::new();
        let config = ShimConfig {
            socket_path: holder.socket.clone(),
            hold_timeout: Duration::from_secs(5),
        };
        let shim_thread = thread::spawn(move || run(config, stdin_reader, sink));

        send_line(
            &stdin_tx,
            &json!({"jsonrpc": "2.0", "id": 0, "method": "initialize", "params": {}}),
        );
        assert_eq!(
            stdout_rx.recv_timeout(Duration::from_secs(5)).unwrap()["id"],
            0
        );
        let _ = init_done_tx.send(());
        conn1_dropped_rx
            .recv_timeout(Duration::from_secs(5))
            .unwrap();

        send_line(
            &stdin_tx,
            &json!({"jsonrpc": "2.0", "id": 1, "method": "tools/list"}),
        );
        assert_eq!(
            stdout_rx.recv_timeout(Duration::from_millis(200)),
            Err(mpsc::RecvTimeoutError::Timeout),
            "tools/list must wait for reconnect when writer is disconnected"
        );
        let _ = allow_conn2_tx.send(());
        listed_received_rx
            .recv_timeout(Duration::from_secs(5))
            .unwrap();
        assert_eq!(
            stdout_rx.recv_timeout(Duration::from_millis(150)),
            Err(mpsc::RecvTimeoutError::Timeout),
            "tools/list must wait for LinkQueued after reconnect"
        );
        let _ = release_ack_tx.send(());
        let listed = stdout_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        assert_eq!(listed["id"], 1);
        assert_eq!(listed["result"]["tools"][0]["name"], "link");

        drop(stdin_tx);
        shim_thread.join().unwrap().unwrap();
        holder_thread.join().unwrap();
    }

    #[test]
    fn huge_hold_timeout_clamps_without_panicking() {
        let cfg = ShimConfig {
            socket_path: PathBuf::from("/tmp/unused.sock"),
            hold_timeout: Duration::MAX,
        };
        assert_eq!(cfg.effective_hold_timeout(), MAX_HOLD_TIMEOUT);
        let ts = deadline_timestamp(Duration::MAX);
        assert!(ts.unix_millis() > 0 && ts.unix_millis() <= MAX_TIMESTAMP_UNIX_MILLIS);
        let inst = deadline_instant(Duration::MAX);
        assert!(inst >= Instant::now());
    }
}
