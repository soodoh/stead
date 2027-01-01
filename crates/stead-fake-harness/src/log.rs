//! Durable NDJSON log of inbound stdin frames received by `stead-fake-harness`.

use std::fs::{File, OpenOptions};
use std::io::{self, BufRead, BufReader, Write};
use std::path::Path;

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::cli::CliOptions;

/// High-level classification of an inbound stdin line.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StdinFrameKind {
    /// A Claude `control_request` message.
    ControlRequest,
    /// A Claude `control_response` message.
    ControlResponse,
    /// A Claude `control_cancel_request` message.
    ControlCancelRequest,
    /// A Claude `keep_alive` message.
    KeepAlive,
    /// A user prompt message (`{"type": "user", ...}`).
    User,
    /// A pi `extension_ui_response` message.
    ExtensionUiResponse,
    /// A pi RPC command (`get_state`, `prompt`, `abort`, `clear_queue`, etc.).
    RpcCommand,
    /// An ACP JSON-RPC 2.0 request, notification, or response.
    JsonRpc,
    /// Valid JSON with any other `type`.
    Other,
    /// Non-JSON line received on stdin.
    Malformed,
}

/// One inbound stdin line recorded by `stead-fake-harness`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StdinLogEntry {
    /// Zero-based sequence number of this frame within the invocation.
    pub seq: u64,
    /// Classification of the frame.
    pub kind: StdinFrameKind,
    /// Plain-text user prompt extracted when `kind == StdinFrameKind::User`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prompt_text: Option<String>,
    /// Control request subtype (such as `"initialize"` or `"interrupt"`) when present.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub control_subtype: Option<String>,
    /// Control request id when present.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub request_id: Option<String>,
    /// Parsed JSON payload, or `Value::String(line)` if malformed.
    pub raw: Value,
}

impl StdinLogEntry {
    pub(crate) fn from_line(seq: u64, line: &str) -> Self {
        let Ok(raw) = serde_json::from_str::<Value>(line) else {
            return Self {
                seq,
                kind: StdinFrameKind::Malformed,
                prompt_text: None,
                control_subtype: None,
                request_id: None,
                raw: Value::String(line.to_owned()),
            };
        };

        if raw.get("jsonrpc").and_then(Value::as_str) == Some("2.0") {
            let request_id = raw.get("id").and_then(json_id_to_string);
            let control_subtype = raw.get("method").and_then(Value::as_str).map(str::to_owned);
            let prompt_text = (control_subtype.as_deref() == Some("session/prompt"))
                .then(|| extract_acp_prompt_text(&raw));
            return Self {
                seq,
                kind: StdinFrameKind::JsonRpc,
                prompt_text,
                control_subtype,
                request_id,
                raw,
            };
        }

        match raw.get("type").and_then(Value::as_str) {
            Some("control_request") => Self {
                seq,
                kind: StdinFrameKind::ControlRequest,
                prompt_text: None,
                control_subtype: raw
                    .get("request")
                    .and_then(|r| r.get("subtype"))
                    .and_then(Value::as_str)
                    .map(str::to_owned),
                request_id: raw
                    .get("request_id")
                    .and_then(Value::as_str)
                    .map(str::to_owned),
                raw,
            },
            Some("control_response") => Self {
                seq,
                kind: StdinFrameKind::ControlResponse,
                prompt_text: None,
                control_subtype: raw
                    .pointer("/response/subtype")
                    .and_then(Value::as_str)
                    .map(str::to_owned),
                request_id: raw
                    .pointer("/response/request_id")
                    .and_then(Value::as_str)
                    .map(str::to_owned),
                raw,
            },
            Some("control_cancel_request") => Self {
                seq,
                kind: StdinFrameKind::ControlCancelRequest,
                prompt_text: None,
                control_subtype: None,
                request_id: raw
                    .get("request_id")
                    .and_then(Value::as_str)
                    .map(str::to_owned),
                raw,
            },
            Some("keep_alive") => Self {
                seq,
                kind: StdinFrameKind::KeepAlive,
                prompt_text: None,
                control_subtype: None,
                request_id: None,
                raw,
            },
            Some("user") => Self {
                seq,
                kind: StdinFrameKind::User,
                prompt_text: Some(extract_user_prompt_text(&raw)),
                control_subtype: None,
                request_id: None,
                raw,
            },
            Some("extension_ui_response") => Self {
                seq,
                kind: StdinFrameKind::ExtensionUiResponse,
                prompt_text: None,
                control_subtype: None,
                request_id: raw.get("id").and_then(json_id_to_string),
                raw,
            },
            Some(
                cmd @ ("get_state"
                | "get_available_models"
                | "prompt"
                | "steer"
                | "follow_up"
                | "abort"
                | "clear_queue"
                | "compact"
                | "new_session"
                | "set_session_name"
                | "get_entries"),
            ) => Self {
                seq,
                kind: StdinFrameKind::RpcCommand,
                prompt_text: matches!(cmd, "prompt" | "steer" | "follow_up").then(|| {
                    raw.get("message")
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .to_owned()
                }),
                control_subtype: Some(cmd.to_owned()),
                request_id: raw.get("id").and_then(json_id_to_string),
                raw,
            },
            Some("one_shot") => Self {
                seq,
                kind: StdinFrameKind::Other,
                prompt_text: raw.get("prompt").and_then(Value::as_str).map(str::to_owned),
                control_subtype: Some("one_shot".to_owned()),
                request_id: None,
                raw,
            },
            _ => Self {
                seq,
                kind: StdinFrameKind::Other,
                prompt_text: None,
                control_subtype: None,
                request_id: None,
                raw,
            },
        }
    }
}

fn json_id_to_string(id: &Value) -> Option<String> {
    if let Some(s) = id.as_str() {
        Some(s.to_owned())
    } else if let Some(n) = id.as_i64() {
        Some(n.to_string())
    } else {
        id.as_u64().map(|n| n.to_string())
    }
}

pub(crate) fn extract_acp_prompt_text(msg: &Value) -> String {
    let Some(blocks) = msg.pointer("/params/prompt").and_then(Value::as_array) else {
        return String::new();
    };
    let mut out = String::new();
    for block in blocks {
        if block.get("type").and_then(Value::as_str) == Some("text")
            && let Some(t) = block.get("text").and_then(Value::as_str)
        {
            out.push_str(t);
        }
    }
    out
}

pub(crate) fn extract_user_prompt_text(msg: &Value) -> String {
    let Some(content) = msg.get("message").and_then(|m| m.get("content")) else {
        return String::new();
    };
    if let Some(s) = content.as_str() {
        return s.to_owned();
    }
    if let Some(blocks) = content.as_array() {
        let mut out = String::new();
        for block in blocks {
            if block.get("type").and_then(Value::as_str) == Some("text")
                && let Some(t) = block.get("text").and_then(Value::as_str)
            {
                out.push_str(t);
            }
        }
        return out;
    }
    String::new()
}

pub(crate) struct StdinLogger {
    file: File,
    next_seq: u64,
}

impl StdinLogger {
    pub(crate) fn open(path: &Path) -> io::Result<Self> {
        if let Some(parent) = path.parent()
            && !parent.as_os_str().is_empty()
        {
            std::fs::create_dir_all(parent)?;
        }
        let next_seq = if path.exists() {
            BufReader::new(File::open(path)?).lines().count() as u64
        } else {
            0
        };
        let file = OpenOptions::new().create(true).append(true).open(path)?;
        Ok(Self { file, next_seq })
    }

    pub(crate) fn record_line(&mut self, line: &str) -> io::Result<StdinLogEntry> {
        let entry = StdinLogEntry::from_line(self.next_seq, line);
        self.next_seq += 1;
        let mut buf = serde_json::to_vec(&entry).map_err(io::Error::other)?;
        buf.push(b'\n');
        self.file.write_all(&buf)?;
        self.file.flush()?;
        Ok(entry)
    }
}

/// Reads all recorded [`StdinLogEntry`] lines from an NDJSON stdin log file.
pub fn read_stdin_log(path: &Path) -> io::Result<Vec<StdinLogEntry>> {
    let file = File::open(path)?;
    let reader = BufReader::new(file);
    let mut entries = Vec::new();
    for line_res in reader.lines() {
        let line = line_res?;
        if line.trim().is_empty() {
            continue;
        }
        let entry: StdinLogEntry = serde_json::from_str(&line)
            .map_err(|err| io::Error::new(io::ErrorKind::InvalidData, err))?;
        entries.push(entry);
    }
    Ok(entries)
}

/// One process launch recorded by `stead-fake-harness`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LaunchLogEntry {
    /// Exact raw command-line arguments received by the process (excluding `argv[0]`).
    pub args: Vec<String>,
    /// Values passed via `--append-system-prompt` in CLI order.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub append_system_prompt: Vec<String>,
    /// Values passed via `--append-system-prompt-file` in CLI order.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub append_system_prompt_files: Vec<String>,
    /// Value passed via `--system-prompt-snapshot`, if any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub system_prompt_snapshot: Option<String>,
    /// Value passed via `--stead-instructions`, if any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stead_instructions: Option<String>,
}

/// Appends one [`LaunchLogEntry`] line for `cli` to `path`.
pub fn record_launch(path: &Path, cli: &CliOptions) -> io::Result<()> {
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        std::fs::create_dir_all(parent)?;
    }
    let entry = LaunchLogEntry {
        args: cli.raw_args.clone(),
        append_system_prompt: cli.append_system_prompt.clone(),
        append_system_prompt_files: cli.append_system_prompt_files.clone(),
        system_prompt_snapshot: cli.system_prompt_snapshot.clone(),
        stead_instructions: cli.stead_instructions.clone(),
    };
    let mut buf = serde_json::to_vec(&entry).map_err(io::Error::other)?;
    buf.push(b'\n');
    let mut file = OpenOptions::new().create(true).append(true).open(path)?;
    file.write_all(&buf)?;
    file.flush()
}

/// Reads all recorded [`LaunchLogEntry`] lines from an NDJSON launch log file.
pub fn read_launch_log(path: &Path) -> io::Result<Vec<LaunchLogEntry>> {
    let file = File::open(path)?;
    let reader = BufReader::new(file);
    let mut entries = Vec::new();
    for line_res in reader.lines() {
        let line = line_res?;
        if line.trim().is_empty() {
            continue;
        }
        let entry: LaunchLogEntry = serde_json::from_str(&line)
            .map_err(|err| io::Error::new(io::ErrorKind::InvalidData, err))?;
        entries.push(entry);
    }
    Ok(entries)
}
