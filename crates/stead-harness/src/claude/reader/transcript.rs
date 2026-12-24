//! Reading the records of one transcript, forwards for events and discovery, and backwards for
//! the growth check.

use std::collections::{BTreeSet, HashMap};
use std::fs::File;
use std::io::{self, BufRead, BufReader, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};

use serde_json::Value;
use time::OffsetDateTime;
use time::format_description::well_known::Rfc3339;

use crate::jsonl;
use crate::time::Timestamp;
use crate::tool_output::output_text;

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

impl Record {
    /// The uuid that the record's events are anchored to.
    pub(super) fn anchor(&self) -> &str {
        anchor(&self.value).unwrap_or(&self.uuid)
    }
}

/// The uuid an anchor names the record by. A message sent while Claude was working is stored
/// under a new uuid, but its echo on the live wire has the one it was sent with.
fn anchor(value: &Value) -> Option<&str> {
    let sent = is_queued_prompt(value)
        .then(|| value["attachment"]["source_uuid"].as_str())
        .flatten();
    sent.or_else(|| value["uuid"].as_str())
}

/// The uuids that earlier messages in the record were sent with. Claude joins the messages that
/// wait for its next Turn into one record, which has the uuid of the last.
pub(super) fn joined(value: &Value) -> impl Iterator<Item = &str> {
    let uuids = value["mergedSendUuids"].as_array();
    uuids.into_iter().flatten().filter_map(Value::as_str)
}

/// Undoes such a join, so that each message has a record that follows the one before it.
///
/// Nothing tells whose block is whose, so this needs a block for each message. Otherwise the
/// record stays as it is.
fn separated(value: Value) -> Vec<Value> {
    let mut uuids: Vec<Value> = joined(&value).map(Value::from).collect();
    if uuids.is_empty() {
        return vec![value];
    }
    let blocks = value["message"]["content"].as_array();
    let Some(blocks) = blocks
        .filter(|blocks| blocks.len() == uuids.len() + 1)
        .cloned()
    else {
        return vec![value];
    };
    let last = uuids.len();
    uuids.push(value["uuid"].clone());
    let mut messages: Vec<Value> = Vec::with_capacity(uuids.len());
    for (index, (uuid, mut block)) in uuids.into_iter().zip(blocks).enumerate() {
        // Claude ends the text of each but the last with a newline.
        if index < last
            && let Some(text) = block["text"]
                .as_str()
                .and_then(|text| text.strip_suffix('\n'))
        {
            block["text"] = Value::from(text);
        }
        let mut message = value.clone();
        message["uuid"] = uuid;
        message["message"]["content"] = Value::Array(vec![block]);
        if let Some(previous) = messages.last() {
            message["parentUuid"] = previous["uuid"].clone();
        }
        messages.push(message);
    }
    messages
}

/// Whether the record is a message the user sent while Claude was working.
pub(super) fn is_queued_prompt(value: &Value) -> bool {
    let attachment = &value["attachment"];
    attachment["type"] == "queued_command"
        && !matches!(
            attachment["commandMode"].as_str(),
            Some("task-notification" | "bash")
        )
        && attachment["isMeta"] != true
        && matches!(attachment["origin"]["kind"].as_str(), None | Some("human"))
}

/// Which records a rewind took back.
///
/// Claude keeps them: it writes what comes next as another child of the record it went back to,
/// or as another first record. That is a prompt or something that [leads in](leads_in) to one.
/// So a record is taken back when it has the same parent as such a later record, or when its
/// parent was taken back. A call's result can share its parent with the next call, which takes
/// nothing back.
///
/// When Claude died during a call, resuming the session drops the call and goes on from the
/// message before it. The dropped call then reads as taken back too, because the conversation
/// that Claude holds is without it.
pub(super) fn rewound(records: &[Record]) -> Vec<bool> {
    let places: HashMap<&str, usize> = records
        .iter()
        .enumerate()
        .map(|(place, record)| (record.uuid.as_str(), place))
        .collect();
    // `Some(None)` is a first record. `None` says that the parent isn't known.
    let parents: Vec<Option<Option<usize>>> = records
        .iter()
        .enumerate()
        .map(|(place, record)| {
            let parent = record.value.get("parentUuid")?;
            // A compaction starts over, and names what it follows separately.
            let uuid = parent
                .as_str()
                .or_else(|| record.value["logicalParentUuid"].as_str());
            match uuid {
                Some(uuid) => places
                    .get(uuid)
                    .filter(|&&found| found < place)
                    .map(|&found| Some(found)),
                None => parent.is_null().then_some(None),
            }
        })
        .collect();
    // Old versions wrote each Subagent's records into the session's transcript, as another chain
    // with a first record. Such a chain and the session's own take nothing back from each other.
    let branch = |place: usize, parent| (parent, records[place].value["isSidechain"] == true);
    // The last child of each record that is a prompt or leads in to one.
    let mut last_branches: HashMap<(Option<usize>, bool), usize> = HashMap::new();
    let mut leads_to_prompt = vec![false; records.len()];
    for (place, record) in records.iter().enumerate().rev() {
        if let Some(parent) = parents[place]
            && (leads_to_prompt[place] || is_prompt(&record.value))
        {
            last_branches.entry(branch(place, parent)).or_insert(place);
            if let Some(parent) = parent {
                leads_to_prompt[parent] |= leads_in(&records[parent].value);
            }
        }
    }
    let mut rewound = vec![false; records.len()];
    for (place, parent) in parents.into_iter().enumerate() {
        if let Some(parent) = parent {
            let last = last_branches.get(&branch(place, parent));
            rewound[place] = last.is_some_and(|&last| last > place)
                || parent.is_some_and(|parent| rewound[parent]);
        }
    }
    rewound
}

/// Whether the record is a message that something new started with: the user's, a command's, or
/// a notification's.
fn is_prompt(value: &Value) -> bool {
    match value["type"].as_str() {
        Some("user") => {
            !holds_tool_result(value)
                && !is_added_by_claude(value)
                && (is_sent_over_sdk(value)
                    || !output_text(&value["message"]["content"])
                        .starts_with("[Request interrupted by user"))
        }
        Some("system") => value["subtype"] == "local_command",
        _ => false,
    }
}

/// Whether Claude Code may have written the record ahead of a prompt, which then has it as its
/// parent: a caveat before a slash command, a reminder, an attachment, or a note of its own.
///
/// The start of a compaction doesn't count, because a compaction takes nothing back. It is a
/// boundary, which names the message it follows or, when the user had Claude summarize from a
/// message on, the last one before that message. Before Claude Code wrote boundaries, it was the
/// summary, as another first record.
fn leads_in(value: &Value) -> bool {
    match value["type"].as_str() {
        Some("user") => is_added_by_claude(value) && value["isCompactSummary"] != true,
        Some("attachment") => true,
        Some("system") => value["subtype"] != "compact_boundary",
        _ => false,
    }
}

/// The tool call that started each Subagent, by the Subagent's id, as the conversation that
/// started them tells it.
///
/// A call's result names the Subagent. While it runs, and when it never got that far, older
/// versions also name it in the call's progress. A Subagent that a later call goes on with
/// belongs to the first one.
pub(super) fn subagent_calls(path: &Path) -> io::Result<HashMap<String, String>> {
    let mut calls = HashMap::new();
    lines(path, |line| {
        let Some(value) = parse(line) else {
            return;
        };
        let (agent, call) = if value["type"] == "progress" {
            (&value["data"]["agentId"], &value["parentToolUseID"])
        } else {
            let blocks = value["message"]["content"].as_array();
            let result = blocks
                .into_iter()
                .flatten()
                .find(|block| block["type"] == "tool_result");
            let call = result.map_or(&Value::Null, |result| &result["tool_use_id"]);
            (&value["toolUseResult"]["agentId"], call)
        };
        if let (Some(agent), Some(call)) = (agent.as_str(), call.as_str()) {
            calls
                .entry(agent.to_owned())
                .or_insert_with(|| call.to_owned());
        }
    })?;
    Ok(calls)
}

/// The last item that a Fork copied from the session it was forked from and still holds, as it
/// is named there.
pub(super) fn fork_point(path: &Path) -> io::Result<Option<String>> {
    let records = records(path)?.records;
    let rewound = rewound(&records);
    let mut held = records
        .iter()
        .zip(rewound)
        .filter(|(_, rewound)| !rewound)
        .map(|(record, _)| record);
    // Claude copies records that are no part of the conversation too.
    let last = held.rfind(|Record { value, .. }| {
        value.get("forkedFrom").is_some()
            && matches!(
                value["type"].as_str(),
                Some("user" | "assistant" | "attachment" | "system")
            )
            && holds_items(value)
    });
    Ok(last.and_then(|record| {
        let copied = if is_queued_prompt(&record.value) {
            Some(record.anchor())
        } else {
            record.value["forkedFrom"]["messageUuid"].as_str()
        };
        copied.map(str::to_owned)
    }))
}

/// The first record of a transcript's conversation.
pub(super) fn first(path: &Path) -> io::Result<Option<Record>> {
    let mut reader = BufReader::new(File::open(path)?);
    let mut line = Vec::new();
    loop {
        line.clear();
        if reader.read_until(b'\n', &mut line)? == 0 || line.pop() != Some(b'\n') {
            return Ok(None);
        }
        if let Some(value) = parse(&line)
            && let Some(uuid) = uuid(&value)
        {
            let timestamp = timestamp(&value);
            return Ok(Some(Record {
                uuid,
                timestamp,
                order: timestamp.map_or(i64::MIN, Timestamp::unix_millis),
                value,
            }));
        }
    }
}

/// Whether a Subagent's record at `order` comes before the session's own `record`. At the same
/// time, the call that starts a Subagent comes first and the result that ends it last.
pub(super) fn precedes(order: i64, record: &Record) -> bool {
    order < record.order || (order == record.order && holds_tool_result(&record.value))
}

/// The uuid of a line that is a record of the conversation.
fn uuid(value: &Value) -> Option<String> {
    value.get("uuid")?.as_str().map(str::to_owned)
}

/// Parses a line. A file truncated in place and written on can hold NULs before a record.
fn parse(line: &[u8]) -> Option<Value> {
    let start = line.iter().position(|&byte| byte != 0)?;
    jsonl::parse(line[start..].trim_ascii())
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

/// The records of one transcript's conversation.
pub(super) struct Records {
    /// In file order, each uuid once, where it was written last.
    pub(super) records: Vec<Record>,
    /// The transcript has lines, and none of them can be read.
    pub(super) undecodable: bool,
}

pub(super) fn records(path: &Path) -> io::Result<Records> {
    let mut records = Vec::new();
    let (mut any_line, mut any_json) = (false, false);
    lines(path, |line| {
        any_line |= !line.trim_ascii().is_empty();
        let Some(value) = parse(line) else {
            return;
        };
        any_json = true;
        for value in separated(value) {
            if let Some(uuid) = uuid(&value) {
                let timestamp = timestamp(&value);
                records.push(Record {
                    uuid,
                    timestamp,
                    order: i64::MIN,
                    value,
                });
            }
        }
    })?;
    // The growth check looks for an anchor from the end, so the last copy is the one that counts.
    let mut seen = BTreeSet::new();
    records.reverse();
    records.retain(|record| seen.insert(record.uuid.clone()));
    records.reverse();
    let mut order = i64::MIN;
    for record in &mut records {
        order = order.max(record.timestamp.map_or(i64::MIN, Timestamp::unix_millis));
        record.order = order;
    }
    Ok(Records {
        records,
        undecodable: any_line && !any_json,
    })
}

/// What a transcript says about its session.
#[derive(Default)]
pub(super) struct Summary {
    pub(super) cwd: Option<PathBuf>,
    pub(super) created_at: Option<Timestamp>,
    pub(super) updated_at: Option<Timestamp>,
    pub(super) custom_title: Option<String>,
    pub(super) ai_title: Option<String>,
    /// The session this one was forked from.
    pub(super) forked_from: Option<String>,
    /// It has lines, and none of them can be read.
    pub(super) undecodable: bool,
}

pub(super) fn summary(path: &Path) -> io::Result<Summary> {
    let mut summary = Summary::default();
    let (mut any_line, mut any_record) = (false, false);
    // When the first record that no Fork copied was written.
    let mut own_since: Option<Timestamp> = None;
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
            if value.get("forkedFrom").is_none() {
                own_since = Some(own_since.map_or(at, |first| first.min(at)));
            }
        }
        if summary.forked_from.is_none() {
            let origin = value["forkedFrom"]["sessionId"].as_str();
            summary.forked_from = origin.map(str::to_owned);
        }
    })?;
    // The records a Fork copied keep their times, from before it started.
    summary.created_at = own_since.or(summary.created_at);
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
    [
        "isMeta",
        "isSynthetic",
        "isCompactSummary",
        "isVisibleInTranscriptOnly",
    ]
    .iter()
    .any(|flag| value[*flag] == true)
}

/// Whether the record is a prompt that came over the SDK, stored as it was sent. A slash command
/// has no such mark, because Claude Code stores it with tags.
pub(super) fn is_sent_over_sdk(value: &Value) -> bool {
    value["promptSource"] == "sdk"
}

/// Whether the record says where the user sent the prompt from. Versions before about 2.1.170 never
/// say it.
pub(super) fn is_sent_by_user(value: &Value) -> bool {
    value["promptSource"]
        .as_str()
        .is_some_and(|source| source != "system")
}

/// Whether the record is Claude Code saying that there is nothing to say.
pub(super) fn is_placeholder_reply(value: &Value) -> bool {
    value["message"]["model"] == "<synthetic>"
        && value["isApiErrorMessage"] != true
        && value["message"]["content"][0]["text"] == "No response requested."
}

/// Whether reading the record may give events. The growth check looks for these records before
/// it reads, so it has to be true for every record that [`events`](super::events) reports.
pub(super) fn holds_items(value: &Value) -> bool {
    match value["type"].as_str() {
        Some("user") => holds_tool_result(value) || !is_added_by_claude(value),
        Some("assistant") => !is_placeholder_reply(value),
        Some("attachment") => matches!(
            value["attachment"]["type"].as_str(),
            // The last two tell how something in the background ended.
            Some("queued_command" | "async_agent_status" | "task_status")
        ),
        Some("system") => value["subtype"] == "local_command" && value["content"].is_string(),
        Some("progress") => false,
        _ => true,
    }
}

/// When the record that `uuid` anchors was written, looking from the end of the file. The outer
/// value is `None` when the file holds no such record.
pub(super) fn find(path: &Path, uuid: &str) -> io::Result<Option<Option<Timestamp>>> {
    for line in Backwards::open(path)? {
        let line = line?;
        // Parsing is the expensive part, so only lines that can be it are parsed.
        if !line
            .windows(uuid.len().max(1))
            .any(|part| part == uuid.as_bytes())
        {
            continue;
        }
        if let Some(value) = parse(&line)
            && self::uuid(&value).is_some()
            && (self::anchor(&value) == Some(uuid) || joined(&value).any(|sent| sent == uuid))
        {
            return Ok(Some(timestamp(&value)));
        }
    }
    Ok(None)
}

/// How far a transcript's clock can step back between two of its records. Nearly every step is
/// a few milliseconds, but Claude writes some records minutes after their time.
const SKEW_MILLIS: i64 = 10 * 60 * 1000;

/// Whether the end of the file may hold something after the anchor. In the anchor's own file,
/// that is what follows the record `after` anchors. In another file, it is what is not older
/// than `since`.
pub(super) fn may_have_grown(path: &Path, after: Option<&str>, since: i64) -> io::Result<bool> {
    let (mut items, mut newer) = (false, after.is_some());
    for line in Backwards::open(path)? {
        let Some(value) = parse(&line?) else {
            continue;
        };
        if self::uuid(&value).is_none() {
            continue;
        }
        if after.is_some() && self::anchor(&value) == after {
            break;
        }
        // The message that it was joined with follows it.
        if after.is_some_and(|after| joined(&value).any(|sent| sent == after)) {
            return Ok(true);
        }
        if after.is_none()
            && let Some(at) = timestamp(&value)
        {
            if at.unix_millis() < since.saturating_sub(SKEW_MILLIS) {
                break;
            }
            newer |= at.unix_millis() >= since;
        }
        items |= holds_items(&value);
        if items && newer {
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
