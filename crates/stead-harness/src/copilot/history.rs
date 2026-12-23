//! Reading the records of one session from its files, without changing them.

use std::collections::HashSet;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use serde::Deserialize;
use serde_json::Value;

use crate::reader::{FlagReason, ReaderError};
use crate::time::Timestamp;

/// The file Copilot appends a session's events to.
const EVENTS: &str = "events.jsonl";

/// One line of the event log.
#[derive(Debug, Deserialize)]
pub(super) struct Record {
    pub(super) id: String,
    #[serde(rename = "type")]
    pub(super) kind: String,
    #[serde(default)]
    timestamp: Option<String>,
    /// The Subagent the record belongs to.
    #[serde(default, rename = "agentId")]
    pub(super) agent_id: Option<String>,
    /// Whether it repeats an earlier record to restore state, rather than being history.
    #[serde(default)]
    checkpoint: bool,
    #[serde(default)]
    pub(super) data: Value,
}

impl Record {
    /// A member of the record's data that is a string with something in it.
    pub(super) fn text(&self, key: &str) -> Option<&str> {
        self.data[key].as_str().filter(|text| !text.is_empty())
    }

    /// When Copilot wrote the record.
    pub(super) fn timestamp(&self) -> Option<Timestamp> {
        self.timestamp.as_deref().and_then(Timestamp::from_rfc3339)
    }
}

/// Every record of the session in `dir`, oldest first.
///
/// Copilot may move older history into a numbered file and start `events.jsonl` afresh with a
/// `session.journal_link` to it, so the files are followed back from there.
pub(super) fn load(dir: &Path) -> Result<Vec<Record>, ReaderError> {
    let mut files = Vec::new();
    let mut followed = HashSet::new();
    let mut name = EVENTS.to_owned();
    loop {
        let path = dir.join(&name);
        let records = load_file(&path)?;
        let previous = records
            .iter()
            .find(|record| record.kind == "session.journal_link")
            .and_then(|link| link.text("previousFile"))
            .map(str::to_owned);
        files.push(records);
        followed.insert(name);
        let Some(previous) = previous else { break };
        // Only a file of this session, and each one once.
        if Path::new(&previous).file_name() != Some(previous.as_ref())
            || followed.contains(&previous)
        {
            return Err(undecodable(format!(
                "its journal links to {previous:?}, which isn't an earlier file of it"
            )));
        }
        name = previous;
    }

    let mut seen = HashSet::new();
    let records = files.into_iter().rev().flatten();
    Ok(records
        .filter(|record| !record.checkpoint && record.kind != "session.journal_link")
        .filter(|record| seen.insert(record.id.clone()))
        .collect())
}

/// The records of one file. A line that can't be decoded, such as one Copilot is still
/// writing, is left out, unless none can.
fn load_file(path: &Path) -> Result<Vec<Record>, ReaderError> {
    let bytes = fs::read(path).map_err(|source| match source.kind() {
        io::ErrorKind::NotFound => ReaderError::Flagged(FlagReason::MissingTranscript),
        _ => io_error(path, source),
    })?;
    let mut records = Vec::new();
    let mut failure = None;
    for line in bytes.split(|&byte| byte == b'\n') {
        if line.is_empty() {
            continue;
        }
        match serde_json::from_slice(line) {
            Ok(record) => records.push(record),
            Err(err) => failure = Some(err),
        }
    }
    match failure {
        Some(err) if records.is_empty() => Err(undecodable(err.to_string())),
        _ => Ok(records),
    }
}

fn undecodable(detail: String) -> ReaderError {
    ReaderError::Flagged(FlagReason::Undecodable { detail })
}

pub(super) fn io_error(path: &Path, source: io::Error) -> ReaderError {
    ReaderError::Io {
        path: PathBuf::from(path),
        source,
    }
}
