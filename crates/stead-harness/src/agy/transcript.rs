//! The records of `transcript_full.jsonl`, agy's readable copy of a conversation.

use std::fs::{self, File};
use std::io::{self, Read, Seek, SeekFrom};
use std::path::Path;

use serde::Deserialize;
use serde::de::DeserializeOwned;
use serde_json::Value;

use crate::reader::{FlagReason, ReaderError};

/// One step of a conversation.
#[derive(Debug, Default, Deserialize)]
pub(super) struct Record {
    pub step_index: u64,
    #[serde(rename = "type")]
    pub kind: RecordKind,
    #[serde(default)]
    pub status: String,
    pub created_at: Option<String>,
    #[serde(default)]
    pub content: String,
    #[serde(default)]
    pub thinking: String,
    #[serde(default)]
    pub tool_calls: Vec<ToolCall>,
    /// The images a tool returned.
    #[serde(default)]
    pub media: Vec<Value>,
    pub exit_code: Option<i64>,
    pub model: Option<String>,
    #[serde(default)]
    pub input_tokens: u64,
    #[serde(default)]
    pub cache_read_tokens: u64,
    #[serde(default)]
    pub output_tokens: u64,
    /// The whole record as agy wrote it.
    #[serde(skip)]
    pub raw: Value,
}

/// What a step is.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub(super) enum RecordKind {
    UserInput,
    /// What the model wrote and which tools it called.
    PlannerResponse,
    /// The result of a tool call.
    Generic,
    /// A message from another conversation, a background task or agy itself.
    SystemMessage,
    /// A compaction.
    Checkpoint,
    ErrorMessage,
    /// A kind, or a shape of a known kind, that this reader doesn't know.
    #[default]
    #[serde(other)]
    Unknown,
}

/// A tool call of a planner response. It has no id: its result is the step whose distance from
/// the planner response is the call's position in the list.
#[derive(Debug, Clone, Deserialize)]
pub(super) struct ToolCall {
    pub name: String,
    #[serde(default)]
    pub args: Value,
}

/// Reads every record of the transcript at `path`.
///
/// Agy appends whole lines, so a last line without its newline is still being written and is
/// left out. Only a line without a step index makes the transcript undecodable.
pub(super) fn records(path: &Path) -> Result<Vec<Record>, ReaderError> {
    let bytes = fs::read(path).map_err(|source| io_error(path, source))?;
    let mut records = Vec::new();
    for (index, line) in bytes.split_inclusive(|&byte| byte == b'\n').enumerate() {
        let Some(line) = line.strip_suffix(b"\n") else {
            break;
        };
        let raw: Value = decode(line, || format!("line {}", index + 1))?;
        let mut record = match Record::deserialize(&raw) {
            Ok(record) => record,
            Err(err) => Record {
                step_index: raw["step_index"]
                    .as_u64()
                    .ok_or_else(|| undecodable(&format!("line {}", index + 1), &err))?,
                ..Record::default()
            },
        };
        record.raw = raw;
        records.push(record);
    }
    Ok(records)
}

/// Reads the index of the transcript's last step from the end of the file, or `None` when it
/// has no step yet.
pub(super) fn last_step(path: &Path) -> Result<Option<u64>, ReaderError> {
    #[derive(Deserialize)]
    struct Step {
        step_index: u64,
    }
    let Some(line) = last_line(path).map_err(|source| io_error(path, source))? else {
        return Ok(None);
    };
    let step: Step = decode(&line, || "the last line".to_owned())?;
    Ok(Some(step.step_index))
}

/// The last line that ends in a newline, without it.
fn last_line(path: &Path) -> io::Result<Option<Vec<u8>>> {
    let mut file = File::open(path)?;
    let mut start = file.seek(SeekFrom::End(0))?;
    let mut tail = Vec::new();
    let mut size: u64 = 16 * 1024;
    loop {
        let mut chunk = Vec::new();
        let wanted = size.min(start);
        start -= wanted;
        file.seek(SeekFrom::Start(start))?;
        Read::by_ref(&mut file)
            .take(wanted)
            .read_to_end(&mut chunk)?;
        chunk.append(&mut tail);
        tail = chunk;

        let newline = |bytes: &[u8]| bytes.iter().rposition(|&byte| byte == b'\n');
        let end = newline(&tail);
        let line_start = end.and_then(|end| newline(&tail[..end])).map(|at| at + 1);
        match (line_start, end) {
            (Some(line_start), Some(end)) => return Ok(Some(tail[line_start..end].to_vec())),
            (None, end) if start == 0 => return Ok(end.map(|end| tail[..end].to_vec())),
            _ => size *= 2,
        }
    }
}

fn decode<T: DeserializeOwned>(line: &[u8], place: impl Fn() -> String) -> Result<T, ReaderError> {
    serde_json::from_slice(line).map_err(|err| undecodable(&place(), &err))
}

fn undecodable(place: &str, err: &serde_json::Error) -> ReaderError {
    ReaderError::Flagged(FlagReason::Undecodable {
        detail: format!("{place}: {err}"),
    })
}

pub(super) fn io_error(path: &Path, source: io::Error) -> ReaderError {
    ReaderError::Io {
        path: path.to_owned(),
        source,
    }
}
