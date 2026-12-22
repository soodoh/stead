//! Durable NDJSON log of inbound stdin frames received by `stead-fake-harness`.

use std::fs::{File, OpenOptions};
use std::io::{self, BufRead, BufReader, Write};
use std::path::Path;

use serde::{Deserialize, Serialize};
use serde_json::Value;

/// High-level classification of an inbound stdin line.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StdinFrameKind {
    /// A Claude `control_request` message.
    ControlRequest,
    /// A Claude `control_cancel_request` message.
    ControlCancelRequest,
    /// A Claude `keep_alive` message.
    KeepAlive,
    /// A user prompt message (`{"type": "user", ...}`).
    User,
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
    /// Builds a log entry from a raw stdin line and its sequence number.
    pub fn from_line(seq: u64, line: &str) -> Self {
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

/// Extracts concatenated plain-text content from a Claude `{"type": "user", ...}` frame.
pub fn extract_user_prompt_text(msg: &Value) -> String {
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

/// Appends [`StdinLogEntry`] records to an on-disk NDJSON file, flushing each entry immediately.
pub struct StdinLogger {
    file: File,
    next_seq: u64,
}

impl StdinLogger {
    /// Opens (creating parent directories if needed) `path` in append mode.
    pub fn open(path: &Path) -> io::Result<Self> {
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

    /// Appends one raw stdin line to the log file and flushes it to the OS immediately.
    pub fn record_line(&mut self, line: &str) -> io::Result<StdinLogEntry> {
        let entry = StdinLogEntry::from_line(self.next_seq, line);
        self.next_seq += 1;
        serde_json::to_writer(&mut self.file, &entry).map_err(io::Error::other)?;
        self.file.write_all(b"\n")?;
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
