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

/// Optional environment variable overriding [`DEFAULT_HOLD_TIMEOUT`] in milliseconds (used by
/// integration tests).
pub const HOLD_TIMEOUT_ENV: &str = "STEAD_MCP_HOLD_TIMEOUT_MS";

/// Initial and maximum reconnect backoff when the holder socket is transiently unavailable.
const INITIAL_RECONNECT_BACKOFF: Duration = Duration::from_millis(20);
const MAX_RECONNECT_BACKOFF: Duration = Duration::from_millis(250);

/// Maximum time `tools/list` waits for the holder's local `LinkQueued` ack on `ToolsListed`
/// before returning the cached tool list to the Harness.
const TOOLS_LISTED_ACK_TIMEOUT: Duration = Duration::from_millis(500);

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
            .map_or(DEFAULT_HOLD_TIMEOUT, Duration::from_millis);
        Ok(Self {
            socket_path,
            hold_timeout,
        })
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
    id: Value,
    deadline: Instant,
}

#[derive(Default)]
struct ShimState {
    cache: Option<CachedTools>,
    initialized: bool,
    tools_listed_sent: bool,
    tools_listed_pending: bool,
    writer: Option<LinkWriter>,
    conn_generation: u64,
    sent_on_conn: u64,
    queued_acks: u64,
    unsent_calls: VecDeque<(RpcIdKey, Vec<u8>)>,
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

    /// Waits up to `self.config.hold_timeout` for Steady's `tools_cache` to arrive from the holder.
    fn wait_for_cache(&self) -> Option<CachedTools> {
        let deadline = Instant::now() + self.config.hold_timeout;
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

    /// Removes `key` from pending calls, corrects `sent_on_conn` if `conn_gen` is still current
    /// (since `LinkFrameTooLarge` fails before writing to the socket), and emits an MCP tool error.
    fn fail_frame_too_large(&self, key: &RpcIdKey, conn_gen: u64, len: usize) {
        let removed = {
            let mut state = self
                .state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if state.conn_generation == conn_gen {
                state.sent_on_conn = state.sent_on_conn.saturating_sub(1);
                self.changed.notify_all();
            }
            state.pending.remove(key)
        };
        if let Some(pending) = removed {
            self.write_json(&tool_error_json(
                pending.id,
                format!("MCP request of {len} bytes exceeds the holder frame limit."),
            ));
        }
    }

    /// Sends `ShimMessage::ToolsListed` once per shim process, waiting briefly for the holder's
    /// local `LinkQueued` confirmation when connected so the spooled record precedes the Harness's
    /// subsequent stdout output.
    fn notify_tools_listed(&self) {
        let Ok(encoded) = encode_shim_frame(&ShimMessage::ToolsListed) else {
            return;
        };
        loop {
            let send_info = {
                let mut state = self
                    .state
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                if state.shutdown || state.tools_listed_sent || state.tools_listed_pending {
                    return;
                }
                if let Some(writer) = state.writer.clone() {
                    state.tools_listed_sent = true;
                    state.tools_listed_pending = false;
                    state.sent_on_conn += 1;
                    Some((writer, state.conn_generation, state.sent_on_conn))
                } else {
                    state.tools_listed_pending = true;
                    None
                }
            };

            let Some((writer, conn_gen, target_ack)) = send_info else {
                return;
            };
            if writer.send_frame(&encoded).is_err() {
                let retry = {
                    let mut state = self
                        .state
                        .lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner());
                    state.tools_listed_sent = false;
                    if state.conn_generation != conn_gen {
                        // `holder_loop` already tore down or replaced `conn_gen`; loop to either
                        // send on the new writer or queue for the pending reconnect.
                        true
                    } else {
                        state.writer = None;
                        state.tools_listed_pending = true;
                        self.changed.notify_all();
                        false
                    }
                };
                if retry {
                    continue;
                }
                writer.shutdown();
                return;
            }

            // Wait briefly for the holder's local durable spool acknowledgement so `ToolsListed`
            // lands at a lower spool seq than any TurnFinished the Harness writes next.
            let ack_deadline = Instant::now() + TOOLS_LISTED_ACK_TIMEOUT;
            let mut state = self
                .state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            while !state.shutdown
                && state.conn_generation == conn_gen
                && state.writer.is_some()
                && state.queued_acks < target_ack
            {
                let Some(remaining) = ack_deadline.checked_duration_since(Instant::now()) else {
                    break;
                };
                if remaining.is_zero() {
                    break;
                }
                let (guard, _) = self
                    .changed
                    .wait_timeout(state, remaining)
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                state = guard;
            }
            return;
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

        // Install writer and collect any frames queued while disconnected.
        let (this_gen, send_listed, queued_calls) = {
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
            let this_gen = state.conn_generation;
            state.sent_on_conn = 0;
            state.queued_acks = 0;
            state.writer = Some(writer.clone());
            let now = Instant::now();
            let mut to_send = Vec::new();
            while let Some((key, frame)) = state.unsent_calls.pop_front() {
                if state
                    .pending
                    .get(&key)
                    .is_some_and(|pending| pending.deadline > now)
                {
                    to_send.push((key, frame));
                }
            }
            let send_listed = state.tools_listed_pending && !state.tools_listed_sent;
            if send_listed {
                state.tools_listed_sent = true;
                state.tools_listed_pending = false;
                state.sent_on_conn += 1;
            }
            state.sent_on_conn += to_send.len() as u64;
            shared.changed.notify_all();
            (this_gen, send_listed, to_send)
        };

        let mut flush_failed = false;
        if send_listed
            && let Ok(encoded) = encode_shim_frame(&ShimMessage::ToolsListed)
            && writer.send_frame(&encoded).is_err()
        {
            let mut state = shared
                .state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            state.tools_listed_sent = false;
            state.tools_listed_pending = true;
            flush_failed = true;
        }
        if !flush_failed {
            for (idx, (key, frame)) in queued_calls.iter().enumerate() {
                match writer.send_frame(frame) {
                    Ok(()) => {}
                    Err(ClientError::LinkFrameTooLarge { len }) => {
                        shared.fail_frame_too_large(key, this_gen, len);
                    }
                    Err(_) => {
                        let mut state = shared
                            .state
                            .lock()
                            .unwrap_or_else(|poisoned| poisoned.into_inner());
                        for (rem_key, rem_frame) in queued_calls.into_iter().skip(idx) {
                            state.unsent_calls.push_back((rem_key, rem_frame));
                        }
                        flush_failed = true;
                        break;
                    }
                }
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
                        shared.changed.notify_all();
                    }
                    Ok(Some(LinkMessage::Frame(bytes))) => handle_server_frame(shared, &bytes),
                    Ok(None) | Err(_) => break,
                }
            }
        }

        // Clear the dead writer and reconnect (unless stdin closed).
        {
            let mut state = shared
                .state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            state.writer = None;
            state.conn_generation += 1;
            state.sent_on_conn = 0;
            state.queued_acks = 0;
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
    let deadline_instant = Instant::now() + shared.config.hold_timeout;
    let deadline_ts = deadline_timestamp(shared.config.hold_timeout);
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

    {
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
        state.pending.insert(
            key.clone(),
            PendingCall {
                id: id.clone(),
                deadline: deadline_instant,
            },
        );
        shared.changed.notify_all();
    }

    loop {
        let send_info = {
            let mut state = shared
                .state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if state.shutdown || !state.pending.contains_key(&key) {
                return;
            }
            if let Some(writer) = state.writer.clone() {
                state.sent_on_conn += 1;
                Some((writer, state.conn_generation))
            } else {
                state.unsent_calls.push_back((key, frame));
                shared.changed.notify_all();
                return;
            }
        };

        let Some((writer, conn_gen)) = send_info else {
            return;
        };
        match writer.send_frame(&frame) {
            Ok(()) => return,
            Err(ClientError::LinkFrameTooLarge { len }) => {
                shared.fail_frame_too_large(&key, conn_gen, len);
                return;
            }
            Err(_) => {
                let mut state = shared
                    .state
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                if !state.pending.contains_key(&key) {
                    return;
                }
                if state.conn_generation != conn_gen {
                    // `holder_loop` already tore down or replaced `conn_gen`; loop to either
                    // send on the new writer or queue for the pending reconnect.
                    continue;
                }
                state.writer = None;
                state.unsent_calls.push_back((key, frame));
                shared.changed.notify_all();
                drop(state);
                writer.shutdown();
                return;
            }
        }
    }
}

fn deadline_timestamp(hold_timeout: Duration) -> Timestamp {
    let now_ms = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_millis());
    let deadline_ms = now_ms.saturating_add(hold_timeout.as_millis());
    let millis = i64::try_from(deadline_ms).unwrap_or(i64::MAX);
    Timestamp::from_unix_millis(millis).expect("deadline timestamp within range")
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
        let holder_thread = thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            handshake_link_shim(&mut stream, Some(&cache_clone));
            let mut dec = Decoder::new();

            // 1. tools/list triggers ShimMessage::ToolsListed.
            assert_eq!(
                read_shim_frame(&mut stream, &mut dec),
                ShimMessage::ToolsListed
            );

            // 2. Push an updated tools_cache -> shim emits notifications/tools/list_changed.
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

        let cache_clone = cache.clone();
        let holder_thread = thread::spawn(move || {
            // First connection accepts a call and never replies before the 120ms deadline, then
            // sends a late reply and drops the connection.
            let (mut stream1, _) = listener.accept().unwrap();
            handshake_link_shim(&mut stream1, Some(&cache_clone));
            let mut dec = Decoder::new();
            assert!(matches!(
                read_shim_frame(&mut stream1, &mut dec),
                ShimMessage::ToolsCall { .. }
            ));
            thread::sleep(Duration::from_millis(220));
            let late = encode_server_frame(&ServerMessage::ToolsCallResponse {
                response: json!({"jsonrpc": "2.0", "id": 7, "result": {"content": [{"type": "text", "text": "too-late"}], "isError": false}}),
            })
            .unwrap();
            let _ = stream1
                .write_all(&protocol::encode(&HolderMessage::LinkReply { bytes: late }).unwrap());
            drop(stream1);

            // Second connection proves the shim reconnected instead of exiting.
            let (mut stream2, _) = listener.accept().unwrap();
            handshake_link_shim(&mut stream2, Some(&cache_clone));
            let mut eof = [0u8; 16];
            let _ = stream2.read(&mut eof);
        });

        let (stdin_tx, stdin_reader) = PipeReader::new();
        let (sink, stdout_rx) = LineSink::new();
        let config = ShimConfig {
            socket_path: holder.socket.clone(),
            hold_timeout: Duration::from_millis(120),
        };
        let shim_thread = thread::spawn(move || run(config, stdin_reader, sink));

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

        // Wait past the late reply and holder reconnect; verify no duplicate id=7 response arrives
        // and the shim is still alive answering ping.
        thread::sleep(Duration::from_millis(200));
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

        // 2. tools/list ack must complete immediately (< 250 ms, well under 500 ms ack timeout).
        let started = Instant::now();
        send_line(
            &stdin_tx,
            &json!({"jsonrpc": "2.0", "id": 2, "method": "tools/list"}),
        );
        let listed = stdout_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        assert_eq!(listed["id"], 2);
        assert!(
            started.elapsed() < Duration::from_millis(350),
            "ToolsListed ack stalled due to counter drift: {:?}",
            started.elapsed()
        );

        // 3. Call sent right as stream1 closes must be delivered over stream2 and never stranded.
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
}
