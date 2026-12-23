//! Reading the records of one transcript, forwards for events and discovery, and backwards for
//! the growth check.

use std::collections::BTreeSet;
use std::fs::File;
use std::io::{self, BufRead, BufReader, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};

use serde_json::Value;
use time::OffsetDateTime;
use time::format_description::well_known::Rfc3339;

use crate::claude::wire;
use crate::time::Timestamp;

use super::millis;

/// How much of a file the growth check reads at first.
const CHUNK: u64 = 64 * 1024;

/// One record of a conversation: a line with a uuid.
pub(super) struct Record {
    pub(super) uuid: String,
    pub(super) timestamp: Option<Timestamp>,
    /// Where the record falls among those of other files: its time, or the latest one before it
    /// in its file.
    pub(super) order: i64,
    pub(super) value: Value,
}

/// Whether a Subagent's record at `order` comes before the session's own `record`. At the same
/// time, the call that starts a Subagent comes first and the result that ends it last.
pub(super) fn precedes(order: i64, record: &Record) -> bool {
    order < record.order || (order == record.order && holds_tool_result(&record.value))
}

/// What the growth check needs to know about a record.
pub(super) struct Line {
    pub(super) uuid: String,
    pub(super) timestamp: Option<Timestamp>,
    value: Value,
}

impl Line {
    /// Whether this record, from another file than `anchor`, comes after it.
    pub(super) fn follows(&self, anchor: &Line, is_main: bool, anchor_is_main: bool) -> bool {
        let (time, anchor_time) = (millis(self.timestamp), millis(anchor.timestamp));
        time > anchor_time
            || (time == anchor_time
                && ((is_main && holds_tool_result(&self.value))
                    || (anchor_is_main && !holds_tool_result(&anchor.value))))
    }
}

/// The record in one line, if the line is a record of a conversation.
fn record(line: &[u8]) -> Option<(String, Value)> {
    let value = parse(line)?;
    let uuid = value.get("uuid")?.as_str()?.to_owned();
    Some((uuid, value))
}

/// Parses a line. A file truncated in place and written on can hold NULs before a record.
fn parse(line: &[u8]) -> Option<Value> {
    let start = line.iter().position(|&byte| byte != 0)?;
    wire::parse(line[start..].trim_ascii())
}

fn timestamp(value: &Value) -> Option<Timestamp> {
    let text = value.get("timestamp")?.as_str()?;
    let instant = OffsetDateTime::parse(text, &Rfc3339).ok()?;
    let millis = i64::try_from(instant.unix_timestamp_nanos() / 1_000_000).ok()?;
    Some(Timestamp::from_unix_millis(millis))
}

/// Calls `each` with every complete line.
fn lines(path: &Path, mut each: impl FnMut(&[u8])) -> io::Result<()> {
    let mut reader = BufReader::new(File::open(path)?);
    let mut line = Vec::new();
    loop {
        line.clear();
        // A line without its newline is still being written.
        if reader.read_until(b'\n', &mut line)? == 0 || line.pop() != Some(b'\n') {
            return Ok(());
        }
        each(&line);
    }
}

/// Every record of the conversation, in file order, each uuid once.
pub(super) fn records(path: &Path) -> io::Result<Vec<Record>> {
    let mut records = Vec::new();
    let mut seen = BTreeSet::new();
    let mut order = i64::MIN;
    lines(path, |line| {
        let Some((uuid, value)) = record(line) else {
            return;
        };
        if seen.insert(uuid.clone()) {
            let timestamp = timestamp(&value);
            order = order.max(timestamp.map_or(i64::MIN, Timestamp::unix_millis));
            records.push(Record {
                uuid,
                timestamp,
                order,
                value,
            });
        }
    })?;
    Ok(records)
}

/// What a transcript says about its session.
#[derive(Default)]
pub(super) struct Summary {
    pub(super) cwd: Option<PathBuf>,
    pub(super) created_at: Option<Timestamp>,
    pub(super) updated_at: Option<Timestamp>,
    pub(super) custom_title: Option<String>,
    pub(super) ai_title: Option<String>,
    /// The session this one was branched from, and the last item it copied from there.
    pub(super) forked_from: Option<(String, Option<String>)>,
    /// It has lines, and none of them can be read.
    pub(super) undecodable: bool,
}

pub(super) fn summary(path: &Path) -> io::Result<Summary> {
    let mut summary = Summary::default();
    let (mut any_line, mut any_record) = (false, false);
    lines(path, |line| {
        any_line |= !line.trim_ascii().is_empty();
        let Some(value) = parse(line) else {
            return;
        };
        any_record = true;
        let text = |name: &str| value.get(name).and_then(Value::as_str);
        match text("type") {
            Some("custom-title") => {
                summary.custom_title = text("customTitle").map(str::to_owned);
            }
            Some("ai-title") => summary.ai_title = text("aiTitle").map(str::to_owned),
            _ => {}
        }
        if summary.cwd.is_none() {
            summary.cwd = text("cwd").map(PathBuf::from);
        }
        if let Some(at) = timestamp(&value) {
            summary.created_at = Some(summary.created_at.map_or(at, |first| first.min(at)));
            summary.updated_at = summary.updated_at.max(Some(at));
        }
        if let Some(origin) = value.get("forkedFrom")
            && let Some(session) = origin.get("sessionId").and_then(Value::as_str)
        {
            let (_, last) = summary
                .forked_from
                .get_or_insert_with(|| (session.to_owned(), None));
            // Claude copies records that are no part of the conversation too.
            if matches!(text("type"), Some("user" | "assistant")) && holds_items(&value, true) {
                *last = origin
                    .get("messageUuid")
                    .and_then(Value::as_str)
                    .map(str::to_owned);
            }
        }
    })?;
    summary.undecodable = any_line && !any_record;
    Ok(summary)
}

/// Whether the record is the result of a tool call.
pub(super) fn holds_tool_result(value: &Value) -> bool {
    value["message"]["content"]
        .as_array()
        .is_some_and(|blocks| blocks.iter().any(|block| block["type"] == "tool_result"))
}

/// Whether Claude Code added the message itself, so that nobody said it.
pub(super) fn is_added_by_claude(value: &Value) -> bool {
    ["isMeta", "isCompactSummary", "isVisibleInTranscriptOnly"]
        .iter()
        .any(|flag| value[*flag] == true)
}

/// Whether the record is Claude Code saying that there is nothing to say.
pub(super) fn is_placeholder_reply(value: &Value) -> bool {
    value["message"]["model"] == "<synthetic>"
        && value["isApiErrorMessage"] != true
        && value["message"]["content"][0]["text"] == "No response requested."
}

/// Whether reading the record can give events, where `in_turns` is false for a Subagent's
/// record. It has to agree with [`events`](super::events): the growth check counts these records.
pub(super) fn holds_items(value: &Value, in_turns: bool) -> bool {
    match value["type"].as_str() {
        // Of what is said to a Subagent, only tool results and notifications are events.
        Some("user") => {
            !is_added_by_claude(value)
                && (in_turns
                    || holds_tool_result(value)
                    || value["origin"]["kind"] == "task-notification")
        }
        Some("assistant") => !is_placeholder_reply(value),
        Some("attachment") => {
            let attachment = &value["attachment"];
            attachment["type"] == "queued_command"
                && (in_turns || attachment["commandMode"] == "task-notification")
        }
        Some("system") => {
            in_turns && value["subtype"] == "local_command" && value["content"].is_string()
        }
        Some("progress") => false,
        _ => true,
    }
}

/// The record with `uuid`, looking from the end of the file.
pub(super) fn find(path: &Path, uuid: &str) -> io::Result<Option<Line>> {
    for line in Backwards::open(path)? {
        let line = line?;
        // Parsing is the expensive part, so only lines that can be it are parsed.
        if !line.windows(uuid.len()).any(|part| part == uuid.as_bytes()) {
            continue;
        }
        if let Some((found, value)) = record(&line)
            && found == uuid
        {
            return Ok(Some(Line {
                uuid: found,
                timestamp: timestamp(&value),
                value,
            }));
        }
    }
    Ok(None)
}

/// Whether the records at the end of the file that `is_after` accepts hold anything.
pub(super) fn grew(
    path: &Path,
    in_turns: bool,
    is_after: impl Fn(&Line) -> bool,
) -> io::Result<bool> {
    for line in Backwards::open(path)? {
        let Some((uuid, value)) = record(&line?) else {
            continue;
        };
        let line = Line {
            uuid,
            timestamp: timestamp(&value),
            value,
        };
        if !is_after(&line) {
            break;
        }
        if holds_items(&line.value, in_turns) {
            return Ok(true);
        }
    }
    Ok(false)
}

/// The lines of a file, the last first. A file that is truncated while it is read is read again
/// from its new end.
struct Backwards {
    file: File,
    /// Where the part that was read starts.
    start: u64,
    /// The bytes from `start` that no line was returned for.
    held: Vec<u8>,
    done: bool,
}

impl Backwards {
    fn open(path: &Path) -> io::Result<Self> {
        let mut file = File::open(path)?;
        let start = file.seek(SeekFrom::End(0))?;
        Ok(Self {
            file,
            start,
            held: Vec::new(),
            done: false,
        })
    }

    /// Puts the bytes before `start` in front of the held ones.
    fn read_more(&mut self) -> io::Result<()> {
        // Growing with the held line keeps a very long one from being copied over and over.
        let length = CHUNK.max(self.held.len() as u64).min(self.start);
        let mut bytes = Vec::new();
        self.file.seek(SeekFrom::Start(self.start - length))?;
        (&mut self.file).take(length).read_to_end(&mut bytes)?;
        if bytes.len() as u64 == length {
            self.start -= length;
            bytes.append(&mut self.held);
            self.held = bytes;
        } else {
            self.start = self.file.seek(SeekFrom::End(0))?;
            self.held.clear();
        }
        Ok(())
    }
}

impl Iterator for Backwards {
    type Item = io::Result<Vec<u8>>;

    fn next(&mut self) -> Option<Self::Item> {
        while !self.done {
            if let Some(newline) = self.held.iter().rposition(|&byte| byte == b'\n') {
                let line = self.held.split_off(newline + 1);
                self.held.pop();
                return Some(Ok(line));
            }
            if self.start == 0 {
                self.done = true;
                return Some(Ok(std::mem::take(&mut self.held)));
            }
            if let Err(err) = self.read_more() {
                self.done = true;
                return Some(Err(err));
            }
        }
        None
    }
}

#[cfg(test)]
mod tests {
    use std::io::Write;

    use super::{Backwards, CHUNK};

    #[test]
    fn lines_come_last_first_across_chunks() {
        let long = "x".repeat(usize::try_from(CHUNK).unwrap() * 3);
        let mut file = tempfile::NamedTempFile::new().unwrap();
        write!(file, "first\n{long}\n\nlast\npartial").unwrap();
        let lines: Vec<Vec<u8>> = Backwards::open(file.path())
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        let expected = ["partial", "last", "", &long, "first"];
        assert_eq!(lines, expected.map(|line| line.as_bytes().to_vec()));
    }

    #[test]
    fn a_file_cut_short_while_read_is_read_again_from_its_new_end() {
        let long = "x".repeat(usize::try_from(CHUNK).unwrap() * 2);
        let mut file = tempfile::NamedTempFile::new().unwrap();
        write!(file, "first\n{long}\nlast\n").unwrap();
        let mut lines = Backwards::open(file.path()).unwrap();
        assert_eq!(lines.next().unwrap().unwrap(), b"");
        assert_eq!(lines.next().unwrap().unwrap(), b"last");
        file.as_file().set_len(6).unwrap();
        let rest: Vec<Vec<u8>> = lines.collect::<Result<_, _>>().unwrap();
        assert_eq!(rest.last().unwrap(), b"first");
    }
}
