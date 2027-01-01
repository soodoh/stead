//! Minimal stdio MCP JSON-RPC 2.0 client used by `Action::McpCall`.

use std::collections::BTreeMap;
use std::io::{self, BufRead, BufReader, Read, Write};
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::sync::{Arc, Condvar, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use serde_json::{Value, json};

use crate::cli::CliOptions;
use crate::scenario::McpCallSpec;

/// Default timeout in milliseconds for an MCP `initialize` + `tools/call` round trip.
const DEFAULT_MCP_TIMEOUT_MS: u64 = 10_000;

/// Timeout for startup `initialize` + `tools/list` probing of Stead's injected MCP server.
/// Exceeds `steady mcp`'s 10s `ToolsListed` ack wait (and `DEFAULT_MCP_TIMEOUT_MS`) so spawning,
/// waiting for `ToolsCache`, `initialize`, and `tools/list` have headroom under load.
const PROBE_TIMEOUT: Duration = Duration::from_secs(15);

/// Maximum wait for the MCP subprocess to exit after closing its stdin.
const SHUTDOWN_GRACE: Duration = Duration::from_secs(2);

/// Maximum wait for the stderr reader thread to finish after the child has been reaped, so a
/// grandchild inheriting stderr cannot hang the fake harness.
const STDERR_DRAIN_TIMEOUT: Duration = Duration::from_millis(200);

/// Maximum bytes captured from a failing MCP server's stderr.
const MAX_STDERR_BYTES: usize = 4 * 1024;

/// Resolved launch configuration for a stdio MCP server.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct McpServerConfig {
    pub(crate) command: String,
    pub(crate) args: Vec<String>,
    pub(crate) env: BTreeMap<String, String>,
}

/// Outcome returned by an MCP `tools/call` invocation.
#[derive(Debug, Clone)]
pub(crate) struct McpCallOutcome {
    pub(crate) content: Value,
    pub(crate) is_error: bool,
}

impl McpCallOutcome {
    /// Extracts a plain-text representation suitable for `tool_execution_end` or ACP output.
    pub(crate) fn text(&self) -> String {
        if let Some(s) = self.content.as_str() {
            return s.to_owned();
        }
        if let Some(blocks) = self.content.as_array() {
            let texts: Vec<&str> = blocks
                .iter()
                .filter(|b| b.get("type").and_then(Value::as_str) == Some("text"))
                .filter_map(|b| b.get("text").and_then(Value::as_str))
                .collect();
            if !texts.is_empty() {
                return texts.join("\n");
            }
        }
        serde_json::to_string(&self.content).unwrap_or_default()
    }
}

/// Parses ACP `mcpServers` (array of `{name, command, args, env}`) into a server map.
pub(crate) fn parse_acp_servers(params: &Value) -> BTreeMap<String, McpServerConfig> {
    let mut out = BTreeMap::new();
    let Some(servers) = params.get("mcpServers").and_then(Value::as_array) else {
        return out;
    };
    for server in servers {
        let Some(name) = server.get("name").and_then(Value::as_str) else {
            continue;
        };
        if let Some(cfg) = parse_server_object(server) {
            out.insert(name.to_owned(), cfg);
        }
    }
    out
}

/// Resolves the stdio MCP server config for `spec`.
///
/// Lookup order:
/// 1. Explicit `command` on `spec`
/// 2. CLI `--mcp-config` (all occurrences merged in order, inline JSON or file path)
/// 3. Session `mcpServers` captured on the active wire (e.g. ACP `session/new`)
/// 4. `$PI_CODING_AGENT_DIR/mcp.json` when present (wins over extension registration, as in pi)
/// 5. CLI `--stead-mcp` inline JSON (pi extension injection)
pub(crate) fn resolve_server(
    spec: &McpCallSpec,
    cli: &CliOptions,
    env: &BTreeMap<String, String>,
    session_servers: &BTreeMap<String, McpServerConfig>,
) -> Result<McpServerConfig, String> {
    if let Some(command) = &spec.command {
        return Ok(McpServerConfig {
            command: command.clone(),
            args: spec.args.clone(),
            env: spec.env.clone(),
        });
    }
    resolve_named_server(&spec.server, cli, env, session_servers)
}

/// Resolves a named stdio MCP server from CLI flags, session `mcpServers`, or pi's `mcp.json`.
pub(crate) fn resolve_named_server(
    server: &str,
    cli: &CliOptions,
    env: &BTreeMap<String, String>,
    session_servers: &BTreeMap<String, McpServerConfig>,
) -> Result<McpServerConfig, String> {
    if !cli.mcp_configs.is_empty() {
        let mut merged = BTreeMap::new();
        for raw_config in &cli.mcp_configs {
            merged.extend(load_mcp_config(raw_config)?);
        }
        if let Some(cfg) = merged.get(server) {
            return Ok(cfg.clone());
        }
    }

    if let Some(cfg) = session_servers.get(server) {
        return Ok(cfg.clone());
    }

    if let Some(pi_home) = env.get("PI_CODING_AGENT_DIR")
        && !pi_home.is_empty()
    {
        let candidate = Path::new(pi_home).join("mcp.json");
        if candidate.exists() {
            let servers = load_mcp_config_file(&candidate)?;
            if let Some(cfg) = servers.get(server) {
                return Ok(cfg.clone());
            }
        }
    }

    if let Some(raw_stead) = &cli.stead_mcp
        && let Ok(val) = serde_json::from_str::<Value>(raw_stead)
        && val.get("name").and_then(Value::as_str) == Some(server)
        && let Some(cfg) = parse_server_object(&val)
    {
        return Ok(cfg);
    }

    Err(format!(
        "MCP server {server:?} not found in action, --mcp-config, --stead-mcp, session mcpServers, or $PI_CODING_AGENT_DIR/mcp.json"
    ))
}

/// Spawns `config`, runs the MCP stdio `initialize` + `tools/list` handshake, and stops the server.
pub(crate) fn probe_tools_list(
    config: &McpServerConfig,
    parent_env: &BTreeMap<String, String>,
) -> Result<Value, String> {
    let deadline = Instant::now() + PROBE_TIMEOUT;
    let mut cmd = Command::new(&config.command);
    cmd.args(&config.args)
        .envs(parent_env)
        .envs(&config.env)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

    let mut child = cmd
        .spawn()
        .map_err(|err| format!("failed to spawn MCP server {:?}: {err}", config.command))?;
    let mut stdin = child
        .stdin
        .take()
        .ok_or_else(|| "MCP server stdin was not piped".to_owned())?;
    let stdout = child
        .stdout
        .take()
        .ok_or_else(|| "MCP server stdout was not piped".to_owned())?;
    let stderr = child
        .stderr
        .take()
        .ok_or_else(|| "MCP server stderr was not piped".to_owned())?;

    let (tx, rx) = mpsc::channel::<Result<String, String>>();
    thread::spawn(move || {
        let reader = BufReader::new(stdout);
        for line in reader.lines() {
            match line {
                Ok(line) => {
                    if tx.send(Ok(line)).is_err() {
                        return;
                    }
                }
                Err(err) => {
                    let _ = tx.send(Err(err.to_string()));
                    return;
                }
            }
        }
    });

    let stderr_capture = spawn_stderr_reader(stderr);

    let result = (|| -> Result<Value, String> {
        send_json(
            &mut stdin,
            &json!({
                "jsonrpc": "2.0",
                "id": 1,
                "method": "initialize",
                "params": {
                    "protocolVersion": "2025-03-26",
                    "capabilities": {},
                    "clientInfo": {
                        "name": "stead-fake-harness",
                        "version": env!("CARGO_PKG_VERSION"),
                    }
                }
            }),
        )?;
        let init_resp = read_response(&rx, 1, deadline, "stead")?;
        if let Some(err) = init_resp.get("error") {
            return Err(format!("MCP initialize error: {err}"));
        }
        send_json(
            &mut stdin,
            &json!({
                "jsonrpc": "2.0",
                "method": "notifications/initialized",
            }),
        )?;
        send_json(
            &mut stdin,
            &json!({
                "jsonrpc": "2.0",
                "id": 2,
                "method": "tools/list",
                "params": {},
            }),
        )?;
        let list_resp = read_response(&rx, 2, deadline, "stead")?;
        if let Some(err) = list_resp.get("error") {
            return Err(format!("MCP tools/list error: {err}"));
        }
        Ok(list_resp)
    })();

    drop(stdin);
    reap_child(&mut child);
    attach_stderr(result, &stderr_capture)
}

/// Spawns `config`, runs the MCP stdio handshake, invokes `tools/call`, and stops the server.
pub(crate) fn call_tool(
    config: &McpServerConfig,
    spec: &McpCallSpec,
    parent_env: &BTreeMap<String, String>,
) -> Result<McpCallOutcome, String> {
    let timeout = Duration::from_millis(spec.timeout_ms.unwrap_or(DEFAULT_MCP_TIMEOUT_MS));
    let deadline = Instant::now() + timeout;

    let mut cmd = Command::new(&config.command);
    cmd.args(&config.args)
        .envs(parent_env)
        .envs(&config.env)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

    let mut child = cmd
        .spawn()
        .map_err(|err| format!("failed to spawn MCP server {:?}: {err}", config.command))?;

    let mut stdin = child
        .stdin
        .take()
        .ok_or_else(|| "MCP server stdin was not piped".to_owned())?;
    let stdout = child
        .stdout
        .take()
        .ok_or_else(|| "MCP server stdout was not piped".to_owned())?;
    let stderr = child
        .stderr
        .take()
        .ok_or_else(|| "MCP server stderr was not piped".to_owned())?;

    let (tx, rx) = mpsc::channel::<Result<String, String>>();
    thread::spawn(move || {
        let reader = BufReader::new(stdout);
        for line in reader.lines() {
            match line {
                Ok(line) => {
                    if tx.send(Ok(line)).is_err() {
                        return;
                    }
                }
                Err(err) => {
                    let _ = tx.send(Err(err.to_string()));
                    return;
                }
            }
        }
    });

    let stderr_capture = spawn_stderr_reader(stderr);

    let result = (|| -> Result<McpCallOutcome, String> {
        send_json(
            &mut stdin,
            &json!({
                "jsonrpc": "2.0",
                "id": 1,
                "method": "initialize",
                "params": {
                    "protocolVersion": "2025-03-26",
                    "capabilities": {},
                    "clientInfo": {
                        "name": "stead-fake-harness",
                        "version": env!("CARGO_PKG_VERSION"),
                    }
                }
            }),
        )?;

        let init_resp = read_response(&rx, 1, deadline, &spec.server)?;
        if let Some(err) = init_resp.get("error") {
            return Err(format!("MCP initialize error: {err}"));
        }

        send_json(
            &mut stdin,
            &json!({
                "jsonrpc": "2.0",
                "method": "notifications/initialized",
            }),
        )?;

        send_json(
            &mut stdin,
            &json!({
                "jsonrpc": "2.0",
                "id": 2,
                "method": "tools/call",
                "params": {
                    "name": spec.tool,
                    "arguments": spec.arguments,
                }
            }),
        )?;

        let call_resp = read_response(&rx, 2, deadline, &spec.server)?;
        if let Some(err) = call_resp.get("error") {
            let msg = err
                .get("message")
                .and_then(Value::as_str)
                .map_or_else(|| err.clone(), |s| Value::String(s.to_owned()));
            return Ok(McpCallOutcome {
                content: msg,
                is_error: true,
            });
        }

        let result_val = call_resp.get("result").cloned().unwrap_or(Value::Null);
        let is_error = result_val
            .get("isError")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let content = result_val
            .get("content")
            .cloned()
            .unwrap_or_else(|| result_val.clone());
        Ok(McpCallOutcome { content, is_error })
    })();

    drop(stdin);
    reap_child(&mut child);
    attach_stderr(result, &stderr_capture)
}

fn load_mcp_config(raw: &str) -> Result<BTreeMap<String, McpServerConfig>, String> {
    let trimmed = raw.trim();
    if trimmed.starts_with('{') {
        let value: Value = serde_json::from_str(trimmed)
            .map_err(|err| format!("failed to parse inline --mcp-config JSON: {err}"))?;
        return parse_config_document(&value);
    }
    load_mcp_config_file(Path::new(raw))
}

fn load_mcp_config_file(path: &Path) -> Result<BTreeMap<String, McpServerConfig>, String> {
    let bytes = std::fs::read(path)
        .map_err(|err| format!("failed to read MCP config {}: {err}", path.display()))?;
    let value: Value = serde_json::from_slice(&bytes)
        .map_err(|err| format!("failed to parse MCP config {}: {err}", path.display()))?;
    parse_config_document(&value)
}

fn parse_config_document(doc: &Value) -> Result<BTreeMap<String, McpServerConfig>, String> {
    let mut out = BTreeMap::new();
    let Some(map) = doc.get("mcpServers").and_then(Value::as_object) else {
        return Ok(out);
    };
    for (name, entry) in map {
        if let Some(cfg) = parse_server_object(entry) {
            out.insert(name.clone(), cfg);
        }
    }
    Ok(out)
}

fn parse_server_object(entry: &Value) -> Option<McpServerConfig> {
    let command = entry.get("command").and_then(Value::as_str)?.to_owned();
    let args = entry
        .get("args")
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(Value::as_str)
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default();
    let mut env = BTreeMap::new();
    match entry.get("env") {
        Some(Value::Object(map)) => {
            for (k, v) in map {
                if let Some(s) = v.as_str() {
                    env.insert(k.clone(), s.to_owned());
                }
            }
        }
        Some(Value::Array(items)) => {
            for item in items {
                if let (Some(k), Some(v)) = (
                    item.get("name").and_then(Value::as_str),
                    item.get("value").and_then(Value::as_str),
                ) {
                    env.insert(k.to_owned(), v.to_owned());
                }
            }
        }
        _ => {}
    }
    Some(McpServerConfig { command, args, env })
}

fn send_json(stdin: &mut impl Write, value: &Value) -> Result<(), String> {
    serde_json::to_writer(&mut *stdin, value).map_err(|err| err.to_string())?;
    stdin.write_all(b"\n").map_err(|err| err.to_string())?;
    stdin.flush().map_err(|err| err.to_string())
}

fn read_response(
    rx: &mpsc::Receiver<Result<String, String>>,
    expected_id: i64,
    deadline: Instant,
    server: &str,
) -> Result<Value, String> {
    loop {
        let Some(remaining) = deadline.checked_duration_since(Instant::now()) else {
            return Err(format!(
                "timed out waiting for MCP server {server:?} response to id {expected_id}"
            ));
        };
        if remaining.is_zero() {
            return Err(format!(
                "timed out waiting for MCP server {server:?} response to id {expected_id}"
            ));
        }
        let line = match rx.recv_timeout(remaining) {
            Ok(Ok(line)) => line,
            Ok(Err(err)) => return Err(format!("MCP server {server:?} read error: {err}")),
            Err(RecvTimeoutError::Timeout) => {
                return Err(format!(
                    "timed out waiting for MCP server {server:?} response to id {expected_id}"
                ));
            }
            Err(RecvTimeoutError::Disconnected) => {
                return Err(format!(
                    "MCP server {server:?} closed stdout before replying to id {expected_id}"
                ));
            }
        };
        if line.trim().is_empty() {
            continue;
        }
        let msg: Value = serde_json::from_str(&line)
            .map_err(|err| format!("MCP server {server:?} sent invalid JSON {line:?}: {err}"))?;
        if msg.get("id").and_then(Value::as_i64) == Some(expected_id) {
            return Ok(msg);
        }
    }
}

#[derive(Default)]
struct StderrState {
    bytes: Vec<u8>,
    eof: bool,
}

struct StderrCapture {
    state: Arc<(Mutex<StderrState>, Condvar)>,
}

impl StderrCapture {
    fn take_within(&self, timeout: Duration) -> String {
        let deadline = Instant::now() + timeout;
        let (lock, cvar) = &*self.state;
        let mut st = lock.lock().unwrap_or_else(|p| p.into_inner());
        while !st.eof && st.bytes.len() < MAX_STDERR_BYTES {
            let Some(remaining) = deadline.checked_duration_since(Instant::now()) else {
                break;
            };
            if remaining.is_zero() {
                break;
            }
            let (guard, _) = cvar
                .wait_timeout(st, remaining)
                .unwrap_or_else(|p| p.into_inner());
            st = guard;
        }
        String::from_utf8_lossy(&st.bytes).into_owned()
    }
}

/// Captures up to [`MAX_STDERR_BYTES`] directly from `stderr` (publishing each chunk immediately
/// so diagnostics survive a grandchild keeping stderr open), then drains remaining bytes to
/// [`io::sink`] until EOF so the pipe stays open for the child's lifetime.
fn spawn_stderr_reader(mut stderr: impl Read + Send + 'static) -> StderrCapture {
    let state = Arc::new((Mutex::new(StderrState::default()), Condvar::new()));
    let shared = Arc::clone(&state);
    thread::spawn(move || {
        let (lock, cvar) = &*shared;
        let mut chunk = [0u8; 1024];
        loop {
            match stderr.read(&mut chunk) {
                Ok(0) => break,
                Ok(n) => {
                    let full = {
                        let mut st = lock.lock().unwrap_or_else(|p| p.into_inner());
                        let room = MAX_STDERR_BYTES.saturating_sub(st.bytes.len());
                        if room > 0 {
                            st.bytes.extend_from_slice(&chunk[..n.min(room)]);
                            cvar.notify_all();
                        }
                        st.bytes.len() >= MAX_STDERR_BYTES
                    };
                    if full {
                        let _ = io::copy(&mut stderr, &mut io::sink());
                        break;
                    }
                }
                Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
                Err(_) => break,
            }
        }
        let mut st = lock.lock().unwrap_or_else(|p| p.into_inner());
        st.eof = true;
        cvar.notify_all();
    });
    StderrCapture { state }
}

fn attach_stderr<T>(result: Result<T, String>, capture: &StderrCapture) -> Result<T, String> {
    result.map_err(|err| {
        let stderr_text = capture.take_within(STDERR_DRAIN_TIMEOUT);
        let trimmed = stderr_text.trim();
        if trimmed.is_empty() {
            err
        } else {
            format!("{err} (stderr: {trimmed})")
        }
    })
}

fn reap_child(child: &mut Child) {
    let deadline = Instant::now() + SHUTDOWN_GRACE;
    loop {
        match child.try_wait() {
            Ok(Some(_)) => return,
            Ok(None) if Instant::now() < deadline => thread::sleep(Duration::from_millis(10)),
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                return;
            }
        }
    }
}
