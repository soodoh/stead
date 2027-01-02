//! The deterministic scrubber behind `cargo xtask record-harness`.
//!
//! A transcript is one JSON record per line. The scrubber rewrites only what has to change,
//! so member order, numbers and escapes stay as Claude wrote them:
//!
//! - **Identifiers** (uuids, `msg_`, `toolu_` and `req_` ids) are numbered in the order they
//!   appear, so every reference to one still matches. A uuid the adapter wrote to stdin is
//!   kept, because a replay derives it again.
//! - **Paths, email addresses, secrets and AWS resource names** get placeholders, including
//!   ones that Claude split across streamed fragments.
//! - **What describes the recording machine** (command, skill, plugin and model catalogues,
//!   the user's settings, the account, clocks, thinking signatures and encrypted reasoning) is
//!   blanked.
//!
//! A line that can't be read is an error, so nothing is written unscrubbed.
//!
//! A Harness's session files ([`session_files`]) go through the same rules as one transcript,
//! so that an identifier gets the same placeholder in every file and in the files' names.
//! They keep their clocks, which session readers report and which say nothing private.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::ops::Range;

use serde::de::{Deserialize, Deserializer, MapAccess, Visitor};
use serde_json::Value;
use serde_json::value::RawValue;

/// A string the recording machine puts on the wire, and what replaces it.
pub struct Literal {
    pub private: String,
    pub placeholder: String,
    /// Whether it is a path, which only counts where it ends: `/home/ann` is not part of
    /// `/home/anna`.
    pub is_path: bool,
}

/// Members of Claude's `init` message and of its answers to `initialize` and `get_settings` that
/// list what is installed, what the user set or who is signed in.
const CATALOGUES: &[&str] = &[
    "account",
    "agents",
    "apiKeySource",
    "available_output_styles",
    "commands",
    "effective",
    "errors",
    "mcp_servers",
    "memory_paths",
    "messaging_socket_path",
    "plugins",
    "skills",
    "slash_commands",
    "sources",
    "terminal_slash_commands",
];

/// What an API key or token starts with.
const SECRET_PREFIXES: &[&str] = &[
    "AIza",
    "AKIA",
    "ASIA",
    "eyJ",
    "ghp_",
    "gho_",
    "ghs_",
    "ghu_",
    "github_pat_",
    "glpat-",
    "npm_",
    "sk-",
    "xoxb-",
    "xoxp-",
    "ya29.",
];

/// Scrubs a transcript of one JSON record per line.
pub fn transcript(raw: &str, literals: &[Literal]) -> Result<String, String> {
    scrub(raw, literals, Clocks::Blanked)
}

/// Scrubs a model-list JSON answer (`models.json`), keeping placeholder uuids, clocks, and every
/// entry in `models`. Returns compact JSON, so compare parsed `serde_json::Value`s when checking
/// a pretty-printed file.
#[cfg(test)]
fn model_list(raw: &str) -> Result<String, String> {
    let record: &RawValue = serde_json::from_str(raw).map_err(|err| err.to_string())?;
    let mut scrubber = Scrubber::new(&[]);
    scrubber.keep_placeholders_in(raw);
    scrubber
        .rewrite(record, &mut Vec::new(), 0, &model_list_blanked)
        .map_err(|err| err.to_string())
}

/// Scrubs a plain-text or SQL fixture (`models.txt`, `agy/**/*.sql`), keeping placeholder uuids
/// and clocks. Does not decode hex blobs in SQL.
#[cfg(test)]
fn plain_text(raw: &str) -> String {
    let mut scrubber = Scrubber::new(&[]);
    scrubber.keep_placeholders_in(raw);
    scrubber.redacted(raw)
}

/// Scrubs the files of one recorded session, each given by its relative path and contents, and
/// returns them in path order. A `.jsonl` file holds one record per line, and any other file
/// is one string.
pub fn session_files(
    files: &[(String, String)],
    literals: &[Literal],
) -> Result<Vec<(String, String)>, String> {
    let mut sorted: Vec<&(String, String)> = files.iter().collect();
    sorted.sort();
    let json = |text: &str| Value::String(text.to_owned()).to_string();
    let mut joined = String::new();
    for (path, contents) in sorted {
        joined.push_str(&format!("{{\"file\":{}}}\n", json(path)));
        if path.ends_with(".jsonl") {
            for line in contents.lines() {
                joined.push_str(line);
                joined.push('\n');
            }
        } else {
            joined.push_str(&format!("{{\"text\":{}}}\n", json(contents)));
        }
    }

    let mut scrubbed: Vec<(String, String)> = Vec::new();
    for line in scrub(&joined, literals, Clocks::Kept)?.lines() {
        let value: Value = serde_json::from_str(line).map_err(|err| err.to_string())?;
        if let Some(path) = value["file"].as_str() {
            scrubbed.push((path.to_owned(), String::new()));
            continue;
        }
        let Some((path, contents)) = scrubbed.last_mut() else {
            return Err("a record before the first file".to_owned());
        };
        if path.ends_with(".jsonl") {
            contents.push_str(line);
            contents.push('\n');
        } else if let Some(text) = value["text"].as_str() {
            contents.push_str(text);
        }
    }
    scrubbed.sort();
    Ok(scrubbed)
}

/// Whether the times in a recording are blanked.
#[derive(Clone, Copy, PartialEq)]
enum Clocks {
    Blanked,
    Kept,
}

fn scrub(raw: &str, literals: &[Literal], clocks: Clocks) -> Result<String, String> {
    let mut scrubber = Scrubber::new(literals);
    let mut records = Vec::new();
    for (number, line) in raw.lines().enumerate() {
        let unreadable = |err: serde_json::Error| format!("transcript line {}: {err}", number + 1);
        let record: &RawValue = serde_json::from_str(line).map_err(unreadable)?;
        let value: Value = serde_json::from_str(line).map_err(unreadable)?;
        if !value["stdin"].is_null() {
            let text = value["stdin"].to_string();
            let uuids = (0..text.len()).filter_map(|at| uuid_at(&text, at));
            scrubber
                .kept_uuids
                .extend(uuids.map(|found| text[found].to_owned()));
        }
        records.push((record, value));
    }
    scrubber.join_fragments(records.iter().map(|(_, value)| value));

    let blank = |object: &Value, path: &[String], key: &str, value: &str| {
        blanked(object, path, key, value, clocks)
    };
    let mut scrubbed = String::new();
    for (number, (record, _)) in records.iter().enumerate() {
        let line = scrubber
            .rewrite(record, &mut Vec::new(), number, &blank)
            .map_err(|err| format!("transcript line {}: {err}", number + 1))?;
        scrubbed.push_str(&line);
        scrubbed.push('\n');
    }
    Ok(scrubbed)
}

/// Scrubs the files of one Codex recording together, so that an identifier gets the same
/// placeholder in all of them. Each file is given and returned as its path inside the Codex
/// home, which is scrubbed too, and its text of one JSON record per line.
pub fn codex_files(
    files: &[(String, String)],
    literals: &[Literal],
) -> Result<Vec<(String, String)>, String> {
    let mut scrubber = Scrubber::new(literals);
    scrubber.prefixed_uuids = true;
    let blank =
        |object: &Value, _: &[String], key: &str, value: &str| codex_blanked(object, key, value);
    let mut scrubbed = Vec::new();
    for (name, text) in files {
        let mut lines = String::new();
        for (number, line) in text.lines().enumerate() {
            let unreadable = |err: serde_json::Error| format!("{name} line {}: {err}", number + 1);
            let record: &RawValue = serde_json::from_str(line).map_err(unreadable)?;
            let record = scrubber
                .rewrite(record, &mut Vec::new(), number, &blank)
                .map_err(unreadable)?;
            lines.push_str(&record);
            lines.push('\n');
        }
        // The name is scrubbed after the text, so that the ids are numbered as they appear.
        scrubbed.push((scrubber.redacted(name), lines));
    }
    Ok(scrubbed)
}

/// Scrubs the files of Copilot sessions together, so that an identifier gets the same
/// placeholder in all of them. Each file is given and returned as its path inside
/// `session-state/`, which is scrubbed too, and its text.
///
/// Unlike a Claude transcript, the session files keep their clocks, which the reader reports.
/// The model provider's request ids and reasoning payloads are blanked. So are the prompts
/// Copilot wrote for the model, which describe the recording machine and are GitHub's text.
///
/// `committed` is the other files of the same home. The new identifiers get the placeholders
/// that those don't use.
pub fn copilot_files(
    files: &[(String, String)],
    committed: &[(String, String)],
    literals: &[Literal],
) -> Result<Vec<(String, String)>, String> {
    let mut scrubber = Scrubber::new(literals);
    scrubber.keep_placeholders(committed);
    let mut scrubbed = Vec::new();
    for (name, text) in files {
        let text = if name.ends_with(".jsonl") {
            let mut lines = String::new();
            for (number, line) in text.lines().enumerate() {
                let unreadable =
                    |err: serde_json::Error| format!("{name} line {}: {err}", number + 1);
                let record: &RawValue = serde_json::from_str(line).map_err(unreadable)?;
                let value: Value = serde_json::from_str(line).map_err(unreadable)?;
                let kind = value["type"].as_str().unwrap_or_default();
                let blank = |_: &Value, path: &[String], key: &str, value: &str| {
                    copilot_blanked(kind, path, key, value)
                };
                lines += &scrubber
                    .rewrite(record, &mut Vec::new(), number, &blank)
                    .map_err(unreadable)?;
                lines.push('\n');
            }
            lines
        } else {
            scrubber.redacted(text)
        };
        scrubbed.push((scrubber.redacted(name), text));
    }
    Ok(scrubbed)
}

/// The blank for a member of a Copilot event, if it gets one. `kind` is the event's type and
/// `path` leads to the object that holds the member.
fn copilot_blanked(kind: &str, path: &[String], key: &str, value: &str) -> Option<String> {
    let in_data = matches!(path, [data] if data == "data");
    let blank = match (kind, key) {
        ("system.message" | "instruction.update", "content") if in_data => "\"\"",
        ("system.message", "contentBlocks") if in_data => "[]",
        ("system.message", "metadata") if in_data => "{}",
        ("user.message", "transformedContent") if in_data => "\"\"",
        ("session.usage_checkpoint", "modelCacheState" | "promptCacheBreakState") if in_data => {
            "[]"
        }
        // Ids that the model provider gave the account's requests.
        (
            _,
            "apiCallId" | "clientRequestId" | "providerCallId" | "requestId" | "serviceRequestId"
            | "usageId",
        ) if value.starts_with('"') => "\"redacted\"",
        (_, "reasoningBlocks" | "serverTools") if value.starts_with('{') => "{}",
        // The account's usage limits and the user's GitHub login.
        (_, "quotaSnapshots") => "{}",
        (_, "actorLogin") if value.starts_with('"') => "\"\"",
        (_, "reasoningOpaque" | "encryptedContent") if value.starts_with('"') => "\"redacted\"",
        _ => return None,
    };
    Some(blank.to_owned())
}

/// Decides whether a member is blanked, from the object that holds it, the path to that object,
/// and the member's name and value.
type Blank<'a> = dyn Fn(&Value, &[String], &str, &str) -> Option<String> + 'a;

/// What a uuid's placeholder starts with, before its number.
const UUID_PLACEHOLDER: &str = "00000000-0000-4000-8000-";

struct Scrubber<'a> {
    /// Whether ids carry a uuid after a prefix, such as Codex's `msg_` or `fco_`.
    prefixed_uuids: bool,
    literals: &'a [Literal],
    kept_uuids: BTreeSet<String>,
    /// Placeholders already given out, by the identifier they replace.
    placeholders: BTreeMap<String, String>,
    /// How many identifiers of each kind were numbered.
    counts: BTreeMap<&'static str, u32>,
    /// The new text of each streamed fragment, by record number.
    fragments: BTreeMap<usize, String>,
}

/// An object's members in the order they were written.
struct Members<'a>(Vec<(String, &'a RawValue)>);

impl<'de> Deserialize<'de> for Members<'de> {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct InOrder;

        impl<'de> Visitor<'de> for InOrder {
            type Value = Members<'de>;

            fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                formatter.write_str("an object")
            }

            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
                let mut members = Vec::new();
                while let Some(member) = map.next_entry::<String, &RawValue>()? {
                    members.push(member);
                }
                Ok(Members(members))
            }
        }

        deserializer.deserialize_map(InOrder)
    }
}

/// The fields of a streaming delta that carry a block's text a piece at a time.
const FRAGMENT_FIELDS: &[&str] = &["partial_json", "text", "thinking"];

impl<'a> Scrubber<'a> {
    fn new(literals: &'a [Literal]) -> Self {
        Self {
            prefixed_uuids: false,
            literals,
            kept_uuids: BTreeSet::new(),
            placeholders: BTreeMap::new(),
            counts: BTreeMap::new(),
            fragments: BTreeMap::new(),
        }
    }

    /// Keeps the uuid placeholders in `text`, so that no new identifier is given one of them.
    fn keep_placeholders_in(&mut self, text: &str) {
        for (at, _) in text.match_indices(UUID_PLACEHOLDER) {
            if let Some(found) = uuid_at(text, at) {
                self.kept_uuids.insert(text[found].to_owned());
            }
        }
    }

    /// Keeps the uuid placeholders in `files`, so that no new identifier is given one of them.
    fn keep_placeholders(&mut self, files: &[(String, String)]) {
        for text in files.iter().flat_map(|(name, text)| [name, text]) {
            self.keep_placeholders_in(text);
        }
    }

    /// Scrubs each streamed block as one string and cuts it back into its fragments, so
    /// that a value split between two of them is still found. A replacement goes into the
    /// fragment where the value starts.
    fn join_fragments<'v>(&mut self, records: impl Iterator<Item = &'v Value>) {
        // Each block's fragments, by scope and block index.
        let mut open: BTreeMap<(String, u64), Vec<(usize, String)>> = BTreeMap::new();
        let mut blocks = Vec::new();
        for (number, record) in records.enumerate() {
            let message = &record["stdout"];
            if message["type"] == "stream_event" {
                let event = &message["event"];
                let key = (
                    message["parent_tool_use_id"].to_string(),
                    event["index"].as_u64().unwrap_or_default(),
                );
                if event["type"] == "content_block_start" {
                    blocks.extend(open.remove(&key));
                    continue;
                }
                let fragment = FRAGMENT_FIELDS
                    .iter()
                    .find_map(|field| event["delta"][field].as_str());
                if let Some(fragment) = fragment {
                    let fragment = (number, fragment.to_owned());
                    open.entry(key).or_default().push(fragment);
                }
            } else if message["type"] == "message_update" {
                let event = &message["assistantMessageEvent"];
                let kind = event["type"].as_str().unwrap_or_default();
                let (family, phase) = kind
                    .strip_suffix("_start")
                    .map(|family| (family, "start"))
                    .or_else(|| kind.strip_suffix("_delta").map(|family| (family, "delta")))
                    .or_else(|| kind.strip_suffix("_end").map(|family| (family, "end")))
                    .unwrap_or_default();
                if matches!(family, "thinking" | "text" | "toolcall") {
                    let key = (
                        format!("pi:{family}"),
                        event["contentIndex"].as_u64().unwrap_or_default(),
                    );
                    if matches!(phase, "start" | "end") {
                        blocks.extend(open.remove(&key));
                    } else if let Some(fragment) = event["delta"].as_str() {
                        open.entry(key)
                            .or_default()
                            .push((number, fragment.to_owned()));
                    }
                }
            }
        }
        blocks.extend(open.into_values());
        blocks.sort_by_key(|block| block.first().map(|(number, _)| *number));

        for block in blocks {
            let joined: String = block.iter().map(|(_, text)| text.as_str()).collect();
            let found = self.redactions(&joined);
            let mut start = 0;
            for (number, text) in block {
                let end = start + text.len();
                self.fragments
                    .insert(number, replace(&joined, start..end, &found));
                start = end;
            }
        }
    }

    /// Returns `raw` with everything private replaced. `path` names the members that lead to
    /// it and `number` is its record.
    fn rewrite(
        &mut self,
        raw: &RawValue,
        path: &mut Vec<String>,
        number: usize,
        blank: &Blank<'_>,
    ) -> Result<String, serde_json::Error> {
        let text = raw.get();
        Ok(match text.as_bytes().first() {
            Some(b'{') => {
                let Members(members) = serde_json::from_str(text)?;
                let object: Value = serde_json::from_str(text)?;
                let mut written = Vec::new();
                for (key, value) in members {
                    let new_key = serde_json::to_string(&self.redacted(&key))?;
                    let new_value = match blank(&object, path, &key, value.get()) {
                        Some(blank) => blank,
                        None => {
                            path.push(key);
                            let value = self.rewrite(value, path, number, blank)?;
                            path.pop();
                            value
                        }
                    };
                    written.push(format!("{new_key}:{new_value}"));
                }
                format!("{{{}}}", written.join(","))
            }
            Some(b'[') => {
                let items: Vec<&RawValue> = serde_json::from_str(text)?;
                let mut written = Vec::new();
                for item in items {
                    written.push(self.rewrite(item, path, number, blank)?);
                }
                format!("[{}]", written.join(","))
            }
            Some(b'"') => {
                let string: String = serde_json::from_str(text)?;
                let fragment = match path.as_slice() {
                    [stdout, event, delta, field]
                        if stdout == "stdout"
                            && event == "event"
                            && delta == "delta"
                            && FRAGMENT_FIELDS.contains(&field.as_str()) =>
                    {
                        self.fragments.get(&number).cloned()
                    }
                    [stdout, event, field]
                        if stdout == "stdout"
                            && event == "assistantMessageEvent"
                            && field == "delta" =>
                    {
                        self.fragments.get(&number).cloned()
                    }
                    _ => None,
                };
                let new = fragment.unwrap_or_else(|| self.redacted(&string));
                if new == string {
                    text.to_owned()
                } else {
                    serde_json::to_string(&new)?
                }
            }
            _ => text.to_owned(),
        })
    }

    fn redacted(&mut self, text: &str) -> String {
        let found = self.redactions(text);
        replace(text, 0..text.len(), &found)
    }

    /// What to replace in `text`, in order and without overlaps. Where two finds overlap,
    /// the one that starts first wins, and then the longer one.
    fn redactions(&mut self, text: &str) -> Vec<(Range<usize>, String)> {
        let mut found: Vec<(Range<usize>, Find)> = Vec::new();
        for literal in self.literals {
            if literal.private.is_empty() {
                continue;
            }
            for (start, part) in text.match_indices(&literal.private) {
                let end = start + part.len();
                let goes_on = |next: char| next.is_alphanumeric() || next == '_';
                if literal.is_path && text[end..].starts_with(goes_on) {
                    continue;
                }
                let placeholder = literal.placeholder.clone();
                found.push((start..start + part.len(), Find::Fixed(placeholder)));
            }
        }
        for at in (0..text.len()).filter(|&at| text.is_char_boundary(at)) {
            let codex = self.prefixed_uuids;
            // Codex's ids carry a uuid after a prefix, such as `msg_` or `fco_`.
            let after_prefix = codex && text[..at].ends_with('_');
            let uuid = uuid_at(text, at).or_else(|| after_prefix.then(|| uuid_shape(text, at))?);
            if let Some(range) = uuid
                && !self.kept_uuids.contains(&text[range.clone()])
            {
                found.push((range, Find::Numbered("uuid")));
            }
            for prefix in ["msg_", "req_", "srvtoolu_", "toolu_"] {
                let holds_uuid = codex
                    && text[at..]
                        .strip_prefix(prefix)
                        .is_some_and(|rest| uuid_shape(rest, 0).is_some());
                if !holds_uuid && let Some(range) = id_at(text, at, prefix) {
                    found.push((range, Find::Numbered(prefix)));
                }
            }
            if let Some(range) = arn_at(text, at) {
                found.push((range, Find::Fixed("<arn>".to_owned())));
            }
            if let Some(range) = secret_at(text, at) {
                found.push((range, Find::Fixed("<secret>".to_owned())));
            }
            if let Some(range) = email_around(text, at) {
                found.push((range, Find::Fixed("user@example.com".to_owned())));
            }
            if let Some(range) = user_name_at(text, at) {
                found.push((range, Find::Fixed("user".to_owned())));
            }
        }
        found.sort_by_key(|(range, _)| (range.start, usize::MAX - range.end));

        let mut end = 0;
        let mut redactions = Vec::new();
        for (range, find) in found {
            if range.start < end {
                continue;
            }
            end = range.end;
            let placeholder = match find {
                Find::Fixed(placeholder) => placeholder,
                Find::Numbered(kind) => self.placeholder_for(kind, &text[range.clone()]),
            };
            redactions.push((range, placeholder));
        }
        redactions
    }

    /// The placeholder for an identifier, which is the same every time it appears.
    fn placeholder_for(&mut self, kind: &'static str, id: &str) -> String {
        if let Some(placeholder) = self.placeholders.get(id) {
            return placeholder.clone();
        }
        let count = self.counts.entry(kind).or_default();
        let placeholder = loop {
            *count += 1;
            let placeholder = match kind {
                "uuid" => format!("{UUID_PLACEHOLDER}{count:012}"),
                prefix => format!("{prefix}{count:04}"),
            };
            if !self.kept_uuids.contains(&placeholder) {
                break placeholder;
            }
        };
        self.placeholders.insert(id.to_owned(), placeholder.clone());
        placeholder
    }
}

enum Find {
    Fixed(String),
    Numbered(&'static str),
}

/// The part of `text` in `range`, with the replacements that start inside it.
fn replace(text: &str, range: Range<usize>, redactions: &[(Range<usize>, String)]) -> String {
    let mut new = String::new();
    let mut at = range.start;
    for (found, placeholder) in redactions {
        if found.end <= range.start || found.start >= range.end {
            continue;
        }
        if found.start >= range.start {
            new.push_str(&text[at..found.start]);
            new.push_str(placeholder);
        }
        at = found.end.min(range.end);
    }
    new.push_str(&text[at..range.end]);
    new
}

/// The blank for a member of a Claude catalogue object (`CATALOGUES` or `pid`), if it is one.
fn catalogue_blank(key: &str, value: &str) -> Option<&'static str> {
    if CATALOGUES.contains(&key) {
        return match value.as_bytes().first()? {
            b'[' => Some("[]"),
            b'{' => Some("{}"),
            _ => Some("\"\""),
        };
    }
    let is_number = value.starts_with(|first: char| first.is_ascii_digit());
    (key == "pid" && is_number).then_some("0")
}

/// The blank for a member of a Claude `models.json` answer, if it gets one. The `models` array
/// is kept intact rather than collapsed to one entry.
#[cfg(test)]
fn model_list_blanked(_: &Value, path: &[String], key: &str, value: &str) -> Option<String> {
    let path: Vec<&str> = path.iter().map(String::as_str).collect();
    if path != ["response", "response"] {
        return None;
    }
    catalogue_blank(key, value).map(str::to_owned)
}

/// The blank for a member that only describes the recording, if it is one. `object` holds the
/// member, and `path` leads to the object.
fn blanked(
    object: &Value,
    path: &[String],
    key: &str,
    value: &str,
    clocks: Clocks,
) -> Option<String> {
    let kind = object["type"].as_str().unwrap_or_default();
    let is_number = value.starts_with(|first: char| first.is_ascii_digit());
    let path: Vec<&str> = path.iter().map(String::as_str).collect();
    let catalogue =
        (path == ["stdout"] && kind == "system") || path == ["stdout", "response", "response"];
    if catalogue {
        if let Some(blank) = catalogue_blank(key, value) {
            return Some(blank.to_owned());
        }
        if key == "models" {
            return Some(scrub_models(value));
        }
    }
    let blank = match key {
        // The account's usage limits.
        "rate_limit_info" if kind == "rate_limit_event" => "{}",
        "signature" if kind == "thinking" || kind == "signature_delta" => "\"signature\"",
        "thoughtSignature" if value.starts_with('"') => "\"signature\"",
        "data" if kind == "redacted_thinking" => "\"redacted\"",
        // What opencode keeps of a provider's encrypted reasoning.
        "reasoningDetails" => "[]",
        "timestamp" | "updatedAt" | "written_at"
            if clocks == Clocks::Blanked && value.starts_with('"') =>
        {
            "\"1970-01-01T00:00:00.000Z\""
        }
        _ if (key.ends_with("_ms") || key.ends_with("Ms")) && is_number => "0",
        _ => return None,
    };
    Some(blank.to_owned())
}

/// Whether a model entry's `value` or `resolvedModel` is a public Anthropic Claude name (not a
/// private proxy or inference-profile name).
fn is_public_claude_model(name: &str) -> bool {
    let base = name.strip_suffix("[1m]").unwrap_or(name);
    if matches!(
        base,
        "default" | "opus" | "fable" | "sonnet" | "haiku" | "opusplan"
    ) {
        return true;
    }
    base.starts_with("claude-")
        && base.len() > "claude-".len()
        && base.bytes().all(|byte| {
            byte.is_ascii_lowercase() || byte.is_ascii_digit() || matches!(byte, b'-' | b'.')
        })
}

/// The model catalogue can hold private proxy models, so keep only public Claude entries with the
/// fields the adapter reads, falling back to one synthetic entry when none are public.
fn scrub_models(models: &str) -> String {
    let models: Vec<Value> = serde_json::from_str(models).unwrap_or_default();
    if models.is_empty() {
        return "[]".to_owned();
    }
    let public: Vec<String> = models
        .iter()
        .filter_map(|model| {
            let value = model["value"].as_str()?;
            if !is_public_claude_model(value) {
                return None;
            }
            let resolved = model["resolvedModel"]
                .as_str()
                .filter(|name| is_public_claude_model(name));
            let thinks = model["supportsAdaptiveThinking"] != false;
            let effort = model["supportsEffort"] == true;
            let auto_mode = model["supportsAutoMode"] == true;
            let fast_mode = model["supportsFastMode"] == true;
            let mut fields = vec![format!(r#""value":{}"#, serde_json::to_string(value).ok()?)];
            if let Some(resolved) = resolved {
                fields.push(format!(
                    r#""resolvedModel":{}"#,
                    serde_json::to_string(resolved).ok()?
                ));
            }
            fields.push(format!(r#""supportsAdaptiveThinking":{thinks}"#));
            fields.push(format!(r#""supportsEffort":{effort}"#));
            fields.push(format!(r#""supportsAutoMode":{auto_mode}"#));
            if fast_mode {
                fields.push(r#""supportsFastMode":true"#.to_owned());
            }
            Some(format!("{{{}}}", fields.join(",")))
        })
        .collect();
    if !public.is_empty() {
        return format!("[{}]", public.join(","));
    }
    let thinks = models
        .iter()
        .any(|model| model["supportsAdaptiveThinking"] != false);
    let any = |field: &str| models.iter().any(|model| model[field] == true);
    let (effort, auto_mode) = (any("supportsEffort"), any("supportsAutoMode"));
    format!(
        r#"[{{"value":"default","supportsAdaptiveThinking":{thinks},"supportsEffort":{effort},"supportsAutoMode":{auto_mode}}}]"#
    )
}

fn starts_a_word(text: &str, at: usize) -> bool {
    !text[..at].ends_with(|before: char| before.is_ascii_alphanumeric() || before == '_')
}

/// How many bytes at the start of `text` `belongs` accepts.
fn prefix_len(text: &str, belongs: impl Fn(u8) -> bool) -> usize {
    text.as_bytes()
        .iter()
        .take_while(|&&byte| belongs(byte))
        .count()
}

/// The blank for a member of a Codex record that describes the recording machine or account,
/// or that holds Codex's own prompts.
fn codex_blanked(object: &Value, key: &str, value: &str) -> Option<String> {
    let kind = object["type"].as_str().unwrap_or_default();
    let role = object["role"].as_str().unwrap_or_default();
    // What Codex tells the model about itself and the machine, rather than the conversation.
    let context = kind == "message"
        && (role == "developer"
            || (role == "user"
                && object["content"][0]["text"]
                    .as_str()
                    .is_some_and(|text| text.starts_with('<'))));
    let blank = match key {
        "content" if context => "[]",
        "tools" if kind == "additional_tools" => "[]",
        "base_instructions"
        | "creator_account_id"
        | "creator_user_id"
        | "developer_instructions"
        | "dynamic_tools"
        | "instructions"
        | "rate_limits"
        | "user_instructions" => "null",
        // A world state lists what is installed.
        "state" if object["full"].is_boolean() => "{}",
        "encrypted_content" if value.starts_with('"') => "\"\"",
        "timezone" if value.starts_with('"') => "\"Etc/UTC\"",
        _ => return None,
    };
    Some(blank.to_owned())
}

/// The uuid at `at`, unless it is part of a longer word.
fn uuid_at(text: &str, at: usize) -> Option<Range<usize>> {
    // The shape comes first: only a match is sure to start where a character does.
    uuid_shape(text, at).filter(|_| starts_a_word(text, at))
}

/// The uuid at `at`, whatever comes before it.
fn uuid_shape(text: &str, at: usize) -> Option<Range<usize>> {
    let bytes = text.as_bytes().get(at..at + 36)?;
    let shaped = bytes.iter().enumerate().all(|(index, byte)| match index {
        8 | 13 | 18 | 23 => *byte == b'-',
        _ => byte.is_ascii_hexdigit(),
    });
    // Only a match is sure to be ASCII, so that `text` can be sliced at both of its ends.
    if !shaped {
        return None;
    }
    let goes_on = text[at + 36..].starts_with(|after: char| after.is_ascii_alphanumeric());
    (!goes_on).then_some(at..at + 36)
}

/// An id of the Messages API, such as `msg_011Ci…`, or `msg_bdrk_01…` through a cloud
/// provider. Its digit tells it from a field name.
fn id_at(text: &str, at: usize, prefix: &str) -> Option<Range<usize>> {
    let rest = text[at..].strip_prefix(prefix)?;
    let provider = ["bdrk_", "vrtx_"]
        .iter()
        .find(|provider| rest.starts_with(**provider))
        .map_or(0, |provider| provider.len());
    let rest = &rest[provider..];
    let length = prefix_len(rest, |byte| byte.is_ascii_alphanumeric());
    let is_id = length >= 4 && rest[..length].bytes().any(|byte| byte.is_ascii_digit());
    (is_id && starts_a_word(text, at)).then_some(at..at + prefix.len() + provider + length)
}

/// An AWS resource name, which holds the account's number.
fn arn_at(text: &str, at: usize) -> Option<Range<usize>> {
    if !text[at..].starts_with("arn:aws") || !starts_a_word(text, at) {
        return None;
    }
    let name = &text[at..];
    let length = prefix_len(name, |byte| {
        byte.is_ascii_alphanumeric() || b":/._-".contains(&byte)
    });
    Some(at..at + name[..length].trim_end_matches('.').len())
}

/// A token with a well-known prefix, a `Bearer` credential, or a PEM private key.
fn secret_at(text: &str, at: usize) -> Option<Range<usize>> {
    let rest = &text[at..];
    if rest.starts_with("-----BEGIN ") && rest.lines().next()?.contains("PRIVATE KEY") {
        let end = rest.find("-----END ").and_then(|end| {
            let tail = end + "-----END ".len();
            let close = rest[tail..].find("-----")?;
            Some(tail + close + "-----".len())
        });
        return Some(at..at + end.unwrap_or(rest.len()));
    }
    let token = |byte: u8| byte.is_ascii_alphanumeric() || b"._-+/=".contains(&byte);
    if let Some(credential) = rest.strip_prefix("Bearer ") {
        let length = prefix_len(credential, token);
        let start = at + "Bearer ".len();
        return (length >= 16).then_some(start..start + length);
    }
    let prefixed = SECRET_PREFIXES
        .iter()
        .any(|prefix| rest.starts_with(prefix));
    if !prefixed || !starts_a_word(text, at) || text[..at].ends_with('-') {
        return None;
    }
    let length = prefix_len(rest, token);
    (length >= 16).then_some(at..at + length)
}

/// The email address whose `@` is at `at`.
fn email_around(text: &str, at: usize) -> Option<Range<usize>> {
    if text.as_bytes()[at] != b'@' {
        return None;
    }
    let local: usize = text[..at]
        .chars()
        .rev()
        .take_while(|&c| c.is_alphanumeric() || "._%+-".contains(c))
        .map(char::len_utf8)
        .sum();
    let domain = prefix_len(&text[at + 1..], |byte| {
        byte.is_ascii_alphanumeric() || b".-".contains(&byte)
    });
    let host = text[at + 1..at + 1 + domain].trim_end_matches(['.', '-']);
    let (_, top) = host.rsplit_once('.')?;
    let is_email =
        local > 0 && top.len() >= 2 && top.bytes().all(|byte| byte.is_ascii_alphabetic());
    is_email.then_some(at - local..at + 1 + host.len())
}

/// The user's name in a home directory path that no literal covered.
fn user_name_at(text: &str, at: usize) -> Option<Range<usize>> {
    let before = &text[..at];
    if !before.ends_with("/home/") && !before.ends_with("/Users/") {
        return None;
    }
    let length = prefix_len(&text[at..], |byte| {
        byte.is_ascii_alphanumeric() || b"._-".contains(&byte)
    });
    // A full stop after the name ends a sentence.
    let length = text[at..at + length].trim_end_matches('.').len();
    (length > 0).then_some(at..at + length)
}

#[cfg(test)]
mod tests {
    use std::path::{Component, Path, PathBuf};

    use super::{Literal, codex_files, copilot_files, transcript};

    fn literal(private: &str, placeholder: &str) -> Literal {
        Literal {
            private: private.to_owned(),
            placeholder: placeholder.to_owned(),
            is_path: private.starts_with(['/', '-']),
        }
    }

    fn scrubbed(lines: &[&str], literals: &[Literal]) -> Vec<String> {
        let raw: String = lines.iter().map(|line| format!("{line}\n")).collect();
        let scrubbed = transcript(&raw, literals).unwrap();
        assert_eq!(
            transcript(&scrubbed, literals).unwrap(),
            scrubbed,
            "scrubbing is a fixed point"
        );
        scrubbed.lines().map(str::to_owned).collect()
    }

    fn codex(files: &[(&str, &[&str])]) -> Vec<(String, String)> {
        let files: Vec<(String, String)> = files
            .iter()
            .map(|(name, lines)| {
                let text = lines.iter().map(|line| format!("{line}\n")).collect();
                ((*name).to_owned(), text)
            })
            .collect();
        let scrubbed = codex_files(&files, &[]).unwrap();
        assert_eq!(
            codex_files(&scrubbed, &[]).unwrap(),
            scrubbed,
            "scrubbing is a fixed point"
        );
        scrubbed
    }

    #[test]
    fn codex_ids_stay_linked_across_files_and_their_names() {
        let id = "01a2a203-c09c-7e01-908d-5a91204366ae";
        let other = "01a2a203-cd77-7c53-936a-c136932d3369";
        let first = format!(r#"{{"id":"{id}","item":"msg_{other}"}}"#);
        let second = format!(r#"{{"id":"{other}","parent":"{id}"}}"#);
        let names = [
            format!("sessions/rollout-2026-12-23T08-28-04-{id}.jsonl"),
            format!("sessions/rollout-2026-12-23T08-28-07-{other}_{id}.jsonl"),
        ];
        let one = "00000000-0000-4000-8000-000000000001";
        let two = "00000000-0000-4000-8000-000000000002";
        assert_eq!(
            codex(&[(&names[0], &[&first]), (&names[1], &[&second])]),
            [
                (
                    format!("sessions/rollout-2026-12-23T08-28-04-{one}.jsonl"),
                    format!("{{\"id\":\"{one}\",\"item\":\"msg_{two}\"}}\n"),
                ),
                (
                    format!("sessions/rollout-2026-12-23T08-28-07-{two}_{one}.jsonl"),
                    format!("{{\"id\":\"{two}\",\"parent\":\"{one}\"}}\n"),
                ),
            ]
        );
    }

    #[test]
    fn codex_prompts_and_account_are_blanked_and_its_clocks_kept() {
        let lines = [
            r#"{"timestamp":"2026-12-23T08:28:04.685Z","payload":{"base_instructions":{"text":"You are"},"creator_account_id":"acct","timezone":"Europe/Paris","started_at_ms":5}}"#,
            r#"{"payload":{"type":"message","role":"developer","content":[{"type":"input_text","text":"skills"}]}}"#,
            r#"{"payload":{"type":"message","role":"user","content":[{"type":"input_text","text":"<environment_context>"}]}}"#,
            r#"{"payload":{"type":"message","role":"user","content":[{"type":"input_text","text":"Hello"}]}}"#,
            r#"{"payload":{"full":true,"state":{"agents_md":{}}}}"#,
        ];
        assert_eq!(
            codex(&[("a.jsonl", &lines)])[0]
                .1
                .lines()
                .collect::<Vec<_>>(),
            [
                r#"{"timestamp":"2026-12-23T08:28:04.685Z","payload":{"base_instructions":null,"creator_account_id":null,"timezone":"Etc/UTC","started_at_ms":5}}"#,
                r#"{"payload":{"type":"message","role":"developer","content":[]}}"#,
                r#"{"payload":{"type":"message","role":"user","content":[]}}"#,
                lines[3],
                r#"{"payload":{"full":true,"state":{}}}"#,
            ]
        );
    }

    /// Every committed Codex recording went through the scrubber.
    #[test]
    fn committed_codex_fixtures_are_scrubbed() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .unwrap()
            .join("crates/stead-harness/fixtures/codex");
        let mut recordings = 0;
        for version in std::fs::read_dir(root).unwrap() {
            for entry in std::fs::read_dir(version.unwrap().path()).unwrap() {
                let home = entry.unwrap().path();
                if !home.is_dir() {
                    continue;
                }
                let files = crate::record_codex::files(&home).unwrap();
                assert!(files.len() >= 2, "{}", home.display());
                assert_eq!(
                    codex_files(&files, &[]).unwrap(),
                    files,
                    "{}",
                    home.display()
                );
                recordings += 1;
            }
        }
        assert!(recordings >= 1, "found no recording");
    }

    #[test]
    fn a_line_with_nothing_private_keeps_every_byte() {
        let line =
            r#"{"stdout":{"type":"result","zeta":1.50,"alpha":"a\/b é","list":[true,null]}}"#;
        assert_eq!(scrubbed(&[line], &[]), [line]);
    }

    #[test]
    fn encrypted_reasoning_is_blanked() {
        let line = r#"{"session_part":{"native":{"reasoningDetails":[{"data":"o2d2ZXJz"}]}}}"#;
        assert_eq!(
            scrubbed(&[line], &[]),
            [r#"{"session_part":{"native":{"reasoningDetails":[]}}}"#]
        );
    }

    #[test]
    fn identifiers_are_numbered_in_order_and_stay_linked() {
        let lines = [
            r#"{"launch":{"session_id":"e5d18f9b-c993-4e60-91b3-803f7b0531cd"}}"#,
            r#"{"stdout":{"uuid":"d66eb57c-fc2b-49cc-bff7-ec9406965fe1","session_id":"e5d18f9b-c993-4e60-91b3-803f7b0531cd","id":"msg_011CiGFxGzfv5CB1TH4kQUQc"}}"#,
            r#"{"stdout":{"wire":{"toolu_01CkVnHQPi6poMcDR9Bn9tCd":1},"tool_use_id":"toolu_01CkVnHQPi6poMcDR9Bn9tCd","parent":"d66eb57c-fc2b-49cc-bff7-ec9406965fe1","request_id":"req_011CiGFxLM6BqV71","type":"req_type"}}"#,
        ];
        assert_eq!(
            scrubbed(&lines, &[]),
            [
                r#"{"launch":{"session_id":"00000000-0000-4000-8000-000000000001"}}"#,
                r#"{"stdout":{"uuid":"00000000-0000-4000-8000-000000000002","session_id":"00000000-0000-4000-8000-000000000001","id":"msg_0001"}}"#,
                r#"{"stdout":{"wire":{"toolu_0001":1},"tool_use_id":"toolu_0001","parent":"00000000-0000-4000-8000-000000000002","request_id":"req_0001","type":"req_type"}}"#,
            ]
        );
    }

    #[test]
    fn uuids_the_adapter_wrote_survive_so_that_a_replay_matches() {
        let lines = [
            r#"{"stdin":{"type":"user","uuid":"bd4ad887-f4e0-5b3f-87a4-43ff72d3095e"}}"#,
            r#"{"stdout":{"type":"user","uuid":"bd4ad887-f4e0-5b3f-87a4-43ff72d3095e","other":"d66eb57c-fc2b-49cc-bff7-ec9406965fe1"}}"#,
        ];
        assert_eq!(
            scrubbed(&lines, &[]),
            [
                lines[0],
                r#"{"stdout":{"type":"user","uuid":"bd4ad887-f4e0-5b3f-87a4-43ff72d3095e","other":"00000000-0000-4000-8000-000000000001"}}"#,
            ]
        );
    }

    #[test]
    fn local_paths_emails_and_secrets_are_redacted() {
        let literals = [
            literal("/tmp/rec-1/work", "/work"),
            literal("-tmp-rec-1-work", "-work"),
            literal("hunter2-hunter2", "<secret>"),
        ];
        let line = r#"{"stdout":{"a":"/tmp/rec-1/work/n.txt","b":"/home/ann/.claude/projects/-tmp-rec-1-work/","c":"/Users/ann/x","d":"mail ann.o@corp.example.org, not common@inline","e":"sk-ant-api03-abcdefgh12345678 and ghp_abcdefgh1234567890 task-list-of-things","f":"eyJhbGciOiJIUzI1NiJ9.eyJzdWIiOiIxIn0.sig","g":"key=hunter2-hunter2","h":"-----BEGIN PRIVATE KEY-----\nMIIE\n-----END PRIVATE KEY-----\ndone"}}"#;
        assert_eq!(
            scrubbed(&[line], &literals),
            [
                r#"{"stdout":{"a":"/work/n.txt","b":"/home/user/.claude/projects/-work/","c":"/Users/user/x","d":"mail user@example.com, not common@inline","e":"<secret> and <secret> task-list-of-things","f":"<secret>","g":"key=<secret>","h":"<secret>\ndone"}}"#
            ]
        );
    }

    #[test]
    fn a_value_split_across_streamed_fragments_is_redacted_and_keeps_its_records() {
        let literals = [literal("/tmp/rec-1/work", "/work")];
        let delta = |index: u32, field: &str, text: &str| {
            format!(
                r#"{{"stdout":{{"type":"stream_event","event":{{"type":"content_block_delta","index":{index},"delta":{{"{field}":"{text}"}}}},"parent_tool_use_id":null}}}}"#
            )
        };
        let lines = [
            delta(0, "partial_json", r#"{\"file_path\": \"/tm"#),
            delta(0, "partial_json", "p/rec"),
            delta(0, "partial_json", r#"-1/work/n.txt\"}"#),
            delta(1, "text", "ask ann@co"),
            delta(1, "text", "rp.org now"),
        ];
        let lines: Vec<&str> = lines.iter().map(String::as_str).collect();
        assert_eq!(
            scrubbed(&lines, &literals),
            [
                delta(0, "partial_json", r#"{\"file_path\": \"/work"#),
                delta(0, "partial_json", ""),
                delta(0, "partial_json", r#"/n.txt\"}"#),
                delta(1, "text", "ask user@example.com"),
                delta(1, "text", " now"),
            ]
        );
    }

    #[test]
    fn a_value_split_across_pi_message_updates_is_redacted_and_keeps_its_records() {
        let literals = [literal("/tmp/rec-1/work", "/work")];
        let delta = |index: u32, kind: &str, text: &str| {
            format!(
                r#"{{"stdout":{{"type":"message_update","assistantMessageEvent":{{"type":"{kind}","contentIndex":{index},"delta":"{text}"}}}}}}"#
            )
        };
        let lines = [
            delta(0, "thinking_delta", "key sk-ant-api03-"),
            delta(0, "thinking_delta", "abcdefgh12345678 ok"),
            delta(1, "text_delta", "see /tm"),
            delta(1, "text_delta", "p/rec-1/work/a.txt"),
            delta(2, "toolcall_delta", r#"{\"path\":\"/tm"#),
            delta(2, "toolcall_delta", r#"p/rec-1/work/b.txt\"}"#),
        ];
        let lines: Vec<&str> = lines.iter().map(String::as_str).collect();
        assert_eq!(
            scrubbed(&lines, &literals),
            [
                delta(0, "thinking_delta", "key <secret>"),
                delta(0, "thinking_delta", " ok"),
                delta(1, "text_delta", "see /work"),
                delta(1, "text_delta", "/a.txt"),
                delta(2, "toolcall_delta", r#"{\"path\":\"/work"#),
                delta(2, "toolcall_delta", r#"/b.txt\"}"#),
            ]
        );
    }

    #[test]
    fn pi_message_updates_flush_at_block_boundaries_so_adjacent_messages_stay_separate() {
        let literals = [literal("/tmp/rec-1/work", "/work")];
        let event = |index: u32, kind: &str, extra: &str| {
            format!(
                r#"{{"stdout":{{"type":"message_update","assistantMessageEvent":{{"type":"{kind}","contentIndex":{index}{extra}}}}}}}"#
            )
        };
        let delta = |index: u32, kind: &str, text: &str| {
            event(index, kind, &format!(r#","delta":"{text}""#))
        };
        // Each message ends with "/tm" and the next begins with "p/rec-1/work"; flushing on
        // *_end and *_start must keep them from merging into a false path match across turns.
        let lines = [
            event(0, "thinking_start", ""),
            delta(0, "thinking_delta", "prefix /tm"),
            event(0, "thinking_end", ""),
            event(0, "thinking_start", ""),
            delta(0, "thinking_delta", "p/rec-1/work"),
            event(0, "thinking_end", ""),
            delta(0, "text_delta", "prefix /tm"),
            event(0, "text_end", ""),
            delta(0, "text_delta", "p/rec-1/work"),
            delta(0, "toolcall_delta", "prefix /tm"),
            event(0, "toolcall_start", ""),
            delta(0, "toolcall_delta", "p/rec-1/work"),
            event(0, "toolcall_end", ""),
        ];
        let lines: Vec<&str> = lines.iter().map(String::as_str).collect();
        assert_eq!(scrubbed(&lines, &literals), lines);
    }

    #[test]
    fn the_recording_machines_catalogues_clocks_and_signatures_are_blanked() {
        let lines = [
            r#"{"stdout":{"type":"system","subtype":"init","tools":["Read"],"slash_commands":["mine"],"terminal_slash_commands":["x"],"agents":["a"],"skills":["s"],"plugins":[{"name":"p"}],"mcp_servers":[{"name":"bank"}],"apiKeySource":"apiKeyHelper","memory_paths":{"auto":"/x"},"messaging_socket_path":"/tmp/cc-socks/1.sock","written_at":"2026-12-22T06:05:21.486Z"}}"#,
            r#"{"stdout":{"type":"control_response","response":{"subtype":"success","request_id":"stead-1","response":{"commands":[{"name":"mine"}],"agents":[{"name":"a"}],"models":[{"value":"default","supportsAdaptiveThinking":true},{"value":"proxy/secret-model"}],"account":{"organization":"Acme"},"available_output_styles":["mine"],"pid":514987}}}}"#,
            r#"{"stdout":{"type":"control_response","response":{"subtype":"success","request_id":"stead-2","response":{"effective":{"env":{"BANK":"mine"}},"sources":[{"source":"userSettings","settings":{"model":"mine"}}],"applied":{"model":"claude-haiku-5-5","effort":"low"}}}}}"#,
            r#"{"stdout":{"type":"rate_limit_event","rate_limit_info":{"status":"allowed","resetsAt":1798000000}}}"#,
            r#"{"stdout":{"type":"assistant","message":{"content":[{"type":"thinking","thinking":"hm","signature":"EqMBCkYICxgC"},{"type":"redacted_thinking","data":"EmwKAhgB"}]},"timestamp":"2026-12-22T06:03:48.936Z"}}"#,
            r#"{"stdout":{"type":"stream_event","event":{"type":"content_block_delta","index":0,"delta":{"type":"signature_delta","signature":"EqMBCkYICxgC"}}}}"#,
            r#"{"stdout":{"type":"result","duration_ms":4499,"ttft_ms":785,"durationMs":3,"num_turns":1}}"#,
        ];
        assert_eq!(
            scrubbed(&lines, &[]),
            [
                r#"{"stdout":{"type":"system","subtype":"init","tools":["Read"],"slash_commands":[],"terminal_slash_commands":[],"agents":[],"skills":[],"plugins":[],"mcp_servers":[],"apiKeySource":"","memory_paths":{},"messaging_socket_path":"","written_at":"1970-01-01T00:00:00.000Z"}}"#,
                r#"{"stdout":{"type":"control_response","response":{"subtype":"success","request_id":"stead-1","response":{"commands":[],"agents":[],"models":[{"value":"default","supportsAdaptiveThinking":true,"supportsEffort":false,"supportsAutoMode":false}],"account":{},"available_output_styles":[],"pid":0}}}}"#,
                r#"{"stdout":{"type":"control_response","response":{"subtype":"success","request_id":"stead-2","response":{"effective":{},"sources":[],"applied":{"model":"claude-haiku-5-5","effort":"low"}}}}}"#,
                r#"{"stdout":{"type":"rate_limit_event","rate_limit_info":{}}}"#,
                r#"{"stdout":{"type":"assistant","message":{"content":[{"type":"thinking","thinking":"hm","signature":"signature"},{"type":"redacted_thinking","data":"redacted"}]},"timestamp":"1970-01-01T00:00:00.000Z"}}"#,
                r#"{"stdout":{"type":"stream_event","event":{"type":"content_block_delta","index":0,"delta":{"type":"signature_delta","signature":"signature"}}}}"#,
                r#"{"stdout":{"type":"result","duration_ms":0,"ttft_ms":0,"durationMs":0,"num_turns":1}}"#,
            ]
        );
    }

    #[test]
    fn text_outside_ascii_is_scanned_without_splitting_a_character() {
        let lines = [
            r#"{"stdin":{"content":"Réponds avec un seul mot, s'il te plaît, merci beaucoup"}}"#,
            r#"{"stdout":{"a":"The closest is 12 × 7 + 30 = 114, then (30 − 12) × 7 = 126 — done, that is all of it."}}"#,
        ];
        assert_eq!(scrubbed(&lines, &[]), lines);
    }

    #[test]
    fn a_path_is_replaced_only_where_it_ends_at_a_boundary() {
        let literals = [
            literal("/home/dev", "/home/user"),
            literal("-home-dev", "-home-user"),
        ];
        let line = r#"{"stdout":{"a":"/home/developer/x my-home-devices /home/dev/y -home-dev-z in /home/dev."}}"#;
        assert_eq!(
            scrubbed(&[line], &literals),
            [
                r#"{"stdout":{"a":"/home/user/x my-home-devices /home/user/y -home-user-z in /home/user."}}"#
            ]
        );
    }

    #[test]
    fn ids_and_credentials_of_other_providers_are_redacted() {
        let line = r#"{"stdout":{"a":"msg_bdrk_01XFDUDYJgAA toolu_vrtx_01A09q90qw90","b":"glpat-abcdefgh1234567890 npm_abcdefgh1234567890abcd ASIAABCDEFGH12345678","c":"josé.núñez@corp.example.org","d":"arn:aws:bedrock:us-east-1:123456789012:application-inference-profile/acme."}}"#;
        assert_eq!(
            scrubbed(&[line], &[]),
            [
                r#"{"stdout":{"a":"msg_0001 toolu_0001","b":"<secret> <secret> <secret>","c":"user@example.com","d":"<arn>."}}"#
            ]
        );
    }

    #[test]
    fn a_model_entry_keeps_only_what_the_adapter_reads() {
        let answer = |models: &str| {
            format!(
                r#"{{"stdout":{{"type":"control_response","response":{{"response":{{"models":{models}}}}}}}}}"#
            )
        };
        let line = answer(
            r#"[{"value":"acme","resolvedModel":"acme-profile","supportsAdaptiveThinking":false},{"value":"b","supportsAdaptiveThinking":true,"supportsEffort":true}]"#,
        );
        assert_eq!(
            scrubbed(&[&line], &[]),
            [answer(
                r#"[{"value":"default","supportsAdaptiveThinking":true,"supportsEffort":true,"supportsAutoMode":false}]"#
            )]
        );
        assert_eq!(scrubbed(&[&answer("[]")], &[]), [answer("[]")]);
        let public = answer(
            r#"[{"value":"default","displayName":"Opus","resolvedModel":"claude-opus-5-5","supportsAdaptiveThinking":true,"supportsEffort":true,"supportsAutoMode":true,"supportsFastMode":true},{"value":"proxy/acme","supportsFastMode":true},{"value":"claude-opus-4-8","resolvedModel":"claude-opus-4-8","supportsAdaptiveThinking":true,"supportsFastMode":true}]"#,
        );
        assert_eq!(
            scrubbed(&[&public], &[]),
            [answer(
                r#"[{"value":"default","resolvedModel":"claude-opus-5-5","supportsAdaptiveThinking":true,"supportsEffort":true,"supportsAutoMode":true,"supportsFastMode":true},{"value":"claude-opus-4-8","resolvedModel":"claude-opus-4-8","supportsAdaptiveThinking":true,"supportsEffort":false,"supportsAutoMode":false,"supportsFastMode":true}]"#
            )]
        );
    }

    #[test]
    fn model_list_redacts_private_values_and_catalogues_but_keeps_all_models() {
        let dirty = r#"{
	"type": "control_response",
	"response": {
		"subtype": "success",
		"request_id": "stead-models",
		"response": {
			"commands": [{"name": "mine"}],
			"user_output_styles_dir": "/home/alice/.claude/output-styles",
			"models": [
				{
					"value": "default",
					"description": "sk-ant-api03-abcdefgh12345678 alice@corp.example.org arn:aws:bedrock:us-east-1:123456789012:profile/acme e5d18f9b-c993-4e60-91b3-803f7b0531cd"
				},
				{
					"value": "haiku",
					"description": "kept entry"
				}
			],
			"account": {"organization": "Acme", "email": "alice@corp.example.org"},
			"pid": 42
		}
	}
}"#;
        let scrubbed = super::model_list(dirty).unwrap();
        assert_eq!(
            super::model_list(&scrubbed).unwrap(),
            scrubbed,
            "scrubbing is a fixed point"
        );
        let actual: serde_json::Value = serde_json::from_str(&scrubbed).unwrap();
        let expected: serde_json::Value = serde_json::from_str(
            r#"{
	"type": "control_response",
	"response": {
		"subtype": "success",
		"request_id": "stead-models",
		"response": {
			"commands": [],
			"user_output_styles_dir": "/home/user/.claude/output-styles",
			"models": [
				{
					"value": "default",
					"description": "<secret> user@example.com <arn> 00000000-0000-4000-8000-000000000001"
				},
				{
					"value": "haiku",
					"description": "kept entry"
				}
			],
			"account": {},
			"pid": 0
		}
	}
}"#,
        )
        .unwrap();
        assert_eq!(actual, expected);
        assert_ne!(
            actual,
            serde_json::from_str::<serde_json::Value>(dirty).unwrap()
        );
        assert_eq!(
            actual["response"]["response"]["models"]
                .as_array()
                .unwrap()
                .len(),
            2
        );
        assert!(super::model_list("{not json").is_err());

        let pi_dirty = r#"{
	"id": "stead-models",
	"type": "response",
	"command": "get_available_models",
	"success": true,
	"data": {
		"models": [
			{"id": "a", "baseUrl": "https://api.example.com", "note": "/home/alice/x sk-ant-api03-abcdefgh12345678 alice@corp.example.org"}
		]
	}
}"#;
        let pi_scrubbed: serde_json::Value =
            serde_json::from_str(&super::model_list(pi_dirty).unwrap()).unwrap();
        assert_eq!(
            pi_scrubbed["data"]["models"][0]["note"],
            "/home/user/x <secret> user@example.com"
        );
    }

    #[test]
    fn plain_text_redacts_private_values_and_keeps_placeholder_uuids_and_clocks() {
        let models = "gemini-4-neon-high\tGemini 4 Neon (High)\n\
                      sk-ant-api03-abcdefgh12345678 alice@corp.example.org /home/alice/x\n";
        let scrubbed_models = super::plain_text(models);
        assert_eq!(super::plain_text(&scrubbed_models), scrubbed_models);
        assert_eq!(
            scrubbed_models,
            "gemini-4-neon-high\tGemini 4 Neon (High)\n\
             <secret> user@example.com /home/user/x\n"
        );

        let sql = "INSERT INTO conversation_summaries VALUES \
                   ('00000000-0000-4000-8000-000000000001', 'e5d18f9b-c993-4e60-91b3-803f7b0531cd', \
                   '2026-12-20 18:05:08.25+00:00', 'file:///home/alice/project', \
                   'alice@corp.example.org', 'sk-ant-api03-abcdefgh12345678', \
                   'arn:aws:bedrock:us-east-1:123456789012:profile/acme');\n";
        let scrubbed_sql = super::plain_text(sql);
        assert_eq!(super::plain_text(&scrubbed_sql), scrubbed_sql);
        assert_eq!(
            scrubbed_sql,
            "INSERT INTO conversation_summaries VALUES \
             ('00000000-0000-4000-8000-000000000001', '00000000-0000-4000-8000-000000000002', \
             '2026-12-20 18:05:08.25+00:00', 'file:///home/user/project', \
             'user@example.com', '<secret>', '<arn>');\n"
        );
    }

    #[test]
    fn a_line_that_cannot_be_read_is_an_error_rather_than_written_unscrubbed() {
        assert!(transcript("{\"stdout\":oops}\n", &[]).is_err());
        assert!(transcript("{\"stdout\":\"\\ud83d\"}\n", &[]).is_err());
    }

    #[derive(Debug, PartialEq, Eq)]
    enum FixtureKind {
        Allowlisted,
        SessionSet,
        ModelListJson,
        PlainText,
        Transcript,
        Uncovered,
    }

    fn classify_fixture(relative: &Path) -> FixtureKind {
        let mut parts = Vec::new();
        for component in relative.components() {
            let Component::Normal(part) = component else {
                return FixtureKind::Uncovered;
            };
            let Some(part) = part.to_str() else {
                return FixtureKind::Uncovered;
            };
            parts.push(part);
        }
        let Some(&name) = parts.last() else {
            return FixtureKind::Uncovered;
        };
        if name == "README.md"
            || name.ends_with(".events.jsonl")
            || matches!(parts.as_slice(), ["copilot", _, "events", file] if file.ends_with(".jsonl"))
        {
            return FixtureKind::Allowlisted;
        }
        match parts.as_slice() {
            ["claude-sessions", _, "home", _, ..]
            | ["gemini", _, _, _, ..]
            | ["copilot", _, "session-state", _, _]
            | ["codex", _, _, "session_index.jsonl"]
            | ["codex", _, _, "sessions", _, ..] => FixtureKind::SessionSet,
            ["claude" | "pi", _, "models.json"] => FixtureKind::ModelListJson,
            ["agy", _, "models.txt"] => FixtureKind::PlainText,
            ["agy", ..] if name.ends_with(".sql") => FixtureKind::PlainText,
            _ if name.ends_with(".jsonl") => FixtureKind::Transcript,
            _ => FixtureKind::Uncovered,
        }
    }

    /// Every file path under `dir`, sorted.
    fn paths_under(dir: &Path) -> Vec<PathBuf> {
        let mut paths = Vec::new();
        for entry in std::fs::read_dir(dir).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                paths.extend(paths_under(&path));
            } else {
                paths.push(path);
            }
        }
        paths.sort();
        paths
    }

    /// The files under `dir`, by their path relative to `base`.
    fn files_under(dir: &Path, base: &Path) -> Vec<(String, String)> {
        let mut files: Vec<(String, String)> = paths_under(dir)
            .into_iter()
            .map(|path| {
                let relative = path.strip_prefix(base).unwrap().to_str().unwrap();
                (relative.to_owned(), std::fs::read_to_string(&path).unwrap())
            })
            .collect();
        files.sort();
        files
    }

    #[test]
    fn session_files_share_placeholders_and_keep_their_clocks() {
        let parent = "e5d18f9b-c993-4e60-91b3-803f7b0531cd";
        let child = "d66eb57c-fc2b-49cc-bff7-ec9406965fe1";
        let files = [
            (
                "chats/session-1.jsonl".to_owned(),
                format!(
                    r#"{{"sessionId":"{parent}","agentId":"{child}","timestamp":"2026-12-22T06:05:21.486Z"}}"#
                ) + "\n",
            ),
            (
                format!("chats/{parent}/{child}.jsonl"),
                format!(r#"{{"sessionId":"{child}","thoughtSignature":"EqMBCkYICxgC"}}"#) + "\n",
            ),
            (".project_root".to_owned(), "/tmp/rec-1/work".to_owned()),
        ];
        let literals = [literal("/tmp/rec-1/work", "/work")];
        let first = "00000000-0000-4000-8000-000000000001";
        let second = "00000000-0000-4000-8000-000000000002";

        let scrubbed = super::session_files(&files, &literals).unwrap();

        assert_eq!(
            scrubbed,
            [
                (".project_root".to_owned(), "/work".to_owned()),
                (
                    format!("chats/{first}/{second}.jsonl"),
                    format!(r#"{{"sessionId":"{second}","thoughtSignature":"signature"}}"#) + "\n",
                ),
                (
                    "chats/session-1.jsonl".to_owned(),
                    format!(
                        r#"{{"sessionId":"{first}","agentId":"{second}","timestamp":"2026-12-22T06:05:21.486Z"}}"#
                    ) + "\n",
                ),
            ]
        );
    }

    #[test]
    fn copilot_files_share_placeholders_and_lose_prompts_but_keep_clocks() {
        let session = "e5d18f9b-c993-4e60-91b3-803f7b0531cd";
        let file = |name: &str, text: String| (name.to_owned(), text);
        let files = [
            file(
                &format!("{session}/events.jsonl"),
                [
                    format!(
                        r#"{{"type":"session.start","data":{{"sessionId":"{session}","context":{{"cwd":"/tmp/rec-1/work"}}}},"timestamp":"2026-12-22T06:03:48.936Z"}}"#
                    ),
                    r#"{"type":"system.message","data":{"content":"prompt","contentBlocks":[{"content":"x"}],"metadata":{"os":"x"}}}"#.to_owned(),
                    r#"{"type":"user.message","data":{"content":"hi","transformedContent":"<now>hi","actorLogin":"ann"}}"#.to_owned(),
                    r#"{"type":"assistant.message","data":{"content":"prompt","reasoningOpaque":"abc","apiCallId":"gen-1","serviceRequestId":"s","reasoningBlocks":{"blocks":["x"]}}}"#.to_owned(),
                ]
                .map(|line| line + "\n")
                .concat(),
            ),
            file(
                &format!("{session}/workspace.yaml"),
                format!("id: {session}\ncwd: /tmp/rec-1/work\n"),
            ),
        ];
        let literals = [literal("/tmp/rec-1/work", "/work")];
        let scrubbed = copilot_files(&files, &[], &literals).unwrap();
        assert_eq!(copilot_files(&scrubbed, &[], &literals).unwrap(), scrubbed);
        let id = "00000000-0000-4000-8000-000000000001";
        assert_eq!(
            scrubbed,
            [
                file(
                    &format!("{id}/events.jsonl"),
                    [
                        format!(
                            r#"{{"type":"session.start","data":{{"sessionId":"{id}","context":{{"cwd":"/work"}}}},"timestamp":"2026-12-22T06:03:48.936Z"}}"#
                        ),
                        r#"{"type":"system.message","data":{"content":"","contentBlocks":[],"metadata":{}}}"#.to_owned(),
                        r#"{"type":"user.message","data":{"content":"hi","transformedContent":"","actorLogin":""}}"#.to_owned(),
                        r#"{"type":"assistant.message","data":{"content":"prompt","reasoningOpaque":"redacted","apiCallId":"redacted","serviceRequestId":"redacted","reasoningBlocks":{}}}"#.to_owned(),
                    ]
                    .map(|line| line + "\n")
                    .concat(),
                ),
                file(
                    &format!("{id}/workspace.yaml"),
                    format!("id: {id}\ncwd: /work\n"),
                ),
            ]
        );
    }

    #[test]
    fn a_new_copilot_session_takes_the_placeholders_the_committed_ones_do_not() {
        let session = |id: &str| (format!("{id}/workspace.yaml"), format!("id: {id}\n"));
        let committed = [session("00000000-0000-4000-8000-000000000002")];
        let new = [
            session("e5d18f9b-c993-4e60-91b3-803f7b0531cd"),
            session("f6e29a0c-da04-4f71-a2c4-914a8c1642de"),
        ];
        assert_eq!(
            copilot_files(&new, &committed, &[]).unwrap(),
            [
                session("00000000-0000-4000-8000-000000000001"),
                session("00000000-0000-4000-8000-000000000003"),
            ]
        );
        assert_eq!(
            copilot_files(&committed, &committed, &[]).unwrap(),
            committed
        );
    }

    #[test]
    fn fixture_classifier_covers_known_layouts_and_flags_unhandled_files() {
        let cases = [
            ("agy/README.md", FixtureKind::Allowlisted),
            ("pi/1.10.0/reader/README.md", FixtureKind::Allowlisted),
            (
                "claude/2.1.348/fresh_session.events.jsonl",
                FixtureKind::Allowlisted,
            ),
            (
                "claude-sessions/2.1.353/session.events.jsonl",
                FixtureKind::Allowlisted,
            ),
            (
                "codex/0.180.0/session.events.jsonl",
                FixtureKind::Allowlisted,
            ),
            (
                "gemini/0.74.1/session.events.jsonl",
                FixtureKind::Allowlisted,
            ),
            (
                "copilot/1.0.129/events/00000000-0000-4000-8000-000000000001.jsonl",
                FixtureKind::Allowlisted,
            ),
            (
                "claude-sessions/2.1.353/home/projects/-work/00000000-0000-4000-8000-000000000001.jsonl",
                FixtureKind::SessionSet,
            ),
            (
                "claude-sessions/2.1.353/home/projects/-work/00000000-0000-4000-8000-000000000001/subagents/agent-a4b558905d96ef54e.meta.json",
                FixtureKind::SessionSet,
            ),
            (
                "gemini/0.74.1/session/tmp/work/.project_root",
                FixtureKind::SessionSet,
            ),
            (
                "gemini/0.74.1/session/tmp/work/chats/session-2026-12-23T07-57-00000000.jsonl",
                FixtureKind::SessionSet,
            ),
            (
                "copilot/1.0.129/session-state/00000000-0000-4000-8000-000000000001/events.jsonl",
                FixtureKind::SessionSet,
            ),
            (
                "copilot/1.0.129/session-state/00000000-0000-4000-8000-000000000001/workspace.yaml",
                FixtureKind::SessionSet,
            ),
            (
                "codex/0.180.0/session/session_index.jsonl",
                FixtureKind::SessionSet,
            ),
            (
                "codex/0.180.0/session/sessions/2026/12/23/rollout-2026-12-23T08-35-11-00000000-0000-4000-8000-000000000001.jsonl",
                FixtureKind::SessionSet,
            ),
            ("claude/2.1.348/models.json", FixtureKind::ModelListJson),
            ("pi/1.10.0/models.json", FixtureKind::ModelListJson),
            ("agy/1.6.4/models.txt", FixtureKind::PlainText),
            (
                "agy/1.6.1/home/conversation_summaries.sql",
                FixtureKind::PlainText,
            ),
            (
                "agy/1.6.1/home/conversations/00000000-0000-4000-8000-000000000001.sql",
                FixtureKind::PlainText,
            ),
            (
                "claude/2.1.348/fresh_session.jsonl",
                FixtureKind::Transcript,
            ),
            (
                "pi/1.10.0/reader/get_entries.jsonl",
                FixtureKind::Transcript,
            ),
            (
                "agy/1.6.4/home/brain/00000000-0000-4000-8000-000000000001/.system_generated/logs/transcript_full.jsonl",
                FixtureKind::Transcript,
            ),
            ("claude/2.1.348/notes.txt", FixtureKind::Uncovered),
            ("agy/1.6.4/dump.bin", FixtureKind::Uncovered),
            ("claude/2.1.348/extra.meta.json", FixtureKind::Uncovered),
            ("claude/2.1.348/workspace.yaml", FixtureKind::Uncovered),
            ("claude/2.1.348/.project_root", FixtureKind::Uncovered),
            ("claude/2.1.348/notes.sql", FixtureKind::Uncovered),
            ("codex/0.180.0/session/extra.txt", FixtureKind::Uncovered),
            ("gemini/0.74.1/extra.json", FixtureKind::Uncovered),
            (
                "copilot/1.0.129/session-state/00000000-0000-4000-8000-000000000001/sub/extra.txt",
                FixtureKind::Uncovered,
            ),
            ("copilot/1.0.129/events/notes.txt", FixtureKind::Uncovered),
            ("other/1.0/models.json", FixtureKind::Uncovered),
            ("other/1.0/models.txt", FixtureKind::Uncovered),
        ];
        for (path, expected) in cases {
            assert_eq!(classify_fixture(Path::new(path)), expected, "{path}");
        }
    }

    /// Every committed fixture under `crates/stead-harness/fixtures/` is either verified by a
    /// scrubber check (transcripts, Claude/Gemini CLI/Copilot/Codex session sets, `models.json`,
    /// `models.txt`, and agy's `.sql` files — without decoding hex blobs inside `.sql`) or in
    /// the allowlist (`README.md`, `*.events.jsonl`, and `copilot/<ver>/events/*.jsonl`).
    /// Scrubbing a fixture again changes nothing, catching hand-edited or unscrubbed files, and
    /// any unclassified file fails the test.
    #[test]
    fn committed_fixtures_are_scrubbed() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .unwrap()
            .join("crates/stead-harness/fixtures");
        // Claude's session fixtures are sets of session files, checked a set at a time. Every
        // other file is a transcript.
        let sessions = root.join("claude-sessions");
        let mut checked = 0;
        for version in std::fs::read_dir(&sessions).unwrap() {
            let home = version.unwrap().path().join("home");
            let files = files_under(&home, &home);
            assert_eq!(
                super::session_files(&files, &[]).unwrap(),
                files,
                "{}",
                home.display()
            );
            checked += files.len();
        }
        assert!(checked >= 3, "found only {checked} session files");
        checked = 0;
        // Gemini CLI's fixtures are sets of session files too, one for each scenario.
        let gemini = root.join("gemini");
        for version in std::fs::read_dir(&gemini).unwrap() {
            for scenario in std::fs::read_dir(version.unwrap().path()).unwrap() {
                let scenario = scenario.unwrap().path();
                if !scenario.is_dir() {
                    continue;
                }
                let files = files_under(&scenario, &scenario);
                assert_eq!(
                    super::session_files(&files, &[]).unwrap(),
                    files,
                    "{}",
                    scenario.display()
                );
                checked += files.len();
            }
        }
        // Copilot's session files share their placeholders, so each home is scrubbed as one.
        let copilot = root.join("copilot");
        for version in std::fs::read_dir(&copilot).unwrap() {
            let sessions = version.unwrap().path().join("session-state");
            let mut files = Vec::new();
            for session in std::fs::read_dir(&sessions).unwrap() {
                let session = session.unwrap().path();
                for file in std::fs::read_dir(&session).unwrap() {
                    let file = file.unwrap().path();
                    let name = file.strip_prefix(&sessions).unwrap();
                    let name = name.to_str().unwrap().to_owned();
                    files.push((name, std::fs::read_to_string(&file).unwrap()));
                }
            }
            files.sort();
            assert_eq!(
                copilot_files(&files, &files, &[]).unwrap(),
                files,
                "{}",
                sessions.display()
            );
            checked += files.len();
        }
        assert!(checked >= 5, "found only {checked} session files");
        let mut checked_transcripts = 0;
        let mut checked_models_json = 0;
        let mut checked_plain = 0;
        let mut uncovered = Vec::new();
        for path in paths_under(&root) {
            let relative = path.strip_prefix(&root).unwrap();
            let read = || std::fs::read_to_string(&path).unwrap();
            match classify_fixture(relative) {
                FixtureKind::Allowlisted | FixtureKind::SessionSet => {}
                FixtureKind::Transcript => {
                    let text = read();
                    assert_eq!(transcript(&text, &[]).unwrap(), text, "{}", path.display());
                    checked_transcripts += 1;
                }
                FixtureKind::ModelListJson => {
                    let text = read();
                    let expected: serde_json::Value = serde_json::from_str(&text).unwrap();
                    let scrubbed = super::model_list(&text).unwrap();
                    let actual: serde_json::Value = serde_json::from_str(&scrubbed).unwrap();
                    assert_eq!(actual, expected, "{}", path.display());
                    assert_eq!(
                        super::model_list(&scrubbed).unwrap(),
                        scrubbed,
                        "scrubbing is a fixed point: {}",
                        path.display()
                    );
                    checked_models_json += 1;
                }
                FixtureKind::PlainText => {
                    let text = read();
                    assert_eq!(super::plain_text(&text), text, "{}", path.display());
                    checked_plain += 1;
                }
                FixtureKind::Uncovered => uncovered.push(relative.display().to_string()),
            }
        }
        assert!(
            uncovered.is_empty(),
            "uncovered files under {}: {}",
            root.display(),
            uncovered.join(", ")
        );
        assert!(
            checked_transcripts >= 3,
            "found only {checked_transcripts} fixtures"
        );
        assert!(
            checked_models_json >= 2,
            "found only {checked_models_json} model-list JSON fixtures"
        );
        assert!(
            checked_plain >= 6,
            "found only {checked_plain} plain-text/SQL fixtures"
        );
    }
}
