//! Finding a Gemini home's chat files and replaying their records.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs;
use std::io::{self, BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::rc::Rc;

use serde_json::{Map, Value};

use super::events;
use crate::event::NativeSessionId;
use crate::jsonl;
use crate::reader::{FlagReason, ReaderError};
use crate::time::Timestamp;

/// What Gemini CLI writes as the model's answer to the summary of a compressed history.
const SUMMARIZED: &str = "Got it. Thanks for the additional context!";

/// One project's directory under `.gemini/tmp/`.
pub(super) struct Project {
    /// The path of the project, which directories named after a hash of it don't keep.
    pub(super) root: Option<PathBuf>,
    pub(super) files: Vec<ChatFile>,
}

/// One chat file, not yet read beyond its first record.
pub(super) struct ChatFile {
    pub(super) path: PathBuf,
    /// The directory under `chats/` that holds it, for a Subagent's log.
    pub(super) parent_dir: Option<String>,
    /// The session id it records, or else its name.
    pub(super) id: String,
}

/// Where a `$rewindTo` goes that names a message of what replaced a compressed history.
#[derive(Clone)]
enum Rewind {
    /// To the message that the named one is a copy of.
    Original(String),
    /// To the conversation as it was when it was compressed, which holds these messages.
    Compression(Rc<HashSet<String>>),
}

/// A session as its log leaves it.
#[derive(Default)]
pub(super) struct Chat {
    /// What the log says about the session, such as `sessionId` and `summary`.
    pub(super) metadata: Map<String, Value>,
    /// The messages that are still part of the conversation, in order.
    order: Vec<String>,
    messages: HashMap<String, Value>,
    /// The messages added since the last record that wasn't a message.
    added: Vec<String>,
    /// The messages that compressions brought and this conversation left out.
    replaced: HashMap<String, Rewind>,
    /// The Subagents that calls named before a rewind, which may have removed those calls.
    rewound: HashSet<String>,
    /// The times whose conversation a rewind took back.
    rewound_spans: Vec<Span>,
}

/// From a message that a rewind removed to the next message after the rewind, which a rewind at
/// the end of the log doesn't have.
#[derive(Clone)]
struct Span {
    from: Timestamp,
    to: Option<Timestamp>,
}

/// What a session's log says about when Subagents started and which it started.
#[derive(Default)]
pub(super) struct Lineage {
    pub(super) started_at: Option<Timestamp>,
    /// The Subagents that its calls name.
    pub(super) named: HashSet<String>,
    /// The Subagents named by calls that a rewind removed.
    unnamed: HashSet<String>,
    rewound_spans: Vec<Span>,
}

/// The Subagents among `logs` that a rewind of their main session took back, with what they
/// started. `main` is that session, and `logs` are all the logs in its directory.
///
/// A call that was cancelled or cut short names no Subagent, so the time when one started has to
/// tell that it belongs to what the rewind removed.
pub(super) fn taken_back<'a>(
    main: &Lineage,
    logs: &HashMap<&'a str, &Lineage>,
) -> HashSet<&'a str> {
    let was_rewound = |id: &str| {
        let by_call = main.unnamed.contains(id) || logs.values().any(|it| it.unnamed.contains(id));
        by_call
            || logs[id].started_at.is_some_and(|at| {
                let mut spans = main.rewound_spans.iter();
                spans.any(|span| span.from <= at && span.to.is_none_or(|to| at < to))
            })
    };
    let is_named = |id: &str| logs.values().any(|log| log.named.contains(id));
    let (rewound, others): (Vec<&str>, Vec<&str>) = logs.keys().partition(|id| was_rewound(id));
    let named_by_main = rewound.iter().filter(|id| main.named.contains(**id));
    let roots = others
        .iter()
        .filter(|id| main.named.contains(**id) || !is_named(id))
        .chain(named_by_main);
    // What a remaining session names remains.
    let kept = with_started(roots.copied().collect(), logs, &HashSet::new());
    let gone = rewound.into_iter().filter(|id| !kept.contains(id));
    with_started(gone.collect(), logs, &kept)
}

/// The Subagents `ids` and all that they started, but for those in `except`.
fn with_started<'a>(
    mut ids: Vec<&'a str>,
    logs: &HashMap<&'a str, &Lineage>,
    except: &HashSet<&str>,
) -> HashSet<&'a str> {
    let mut found = HashSet::new();
    while let Some(id) = ids.pop() {
        if found.insert(id) {
            let started = logs.keys().filter(|it| logs[id].named.contains(**it));
            ids.extend(started.filter(|it| !except.contains(**it)));
        }
    }
    found
}

impl Chat {
    pub(super) fn messages(&self) -> impl DoubleEndedIterator<Item = &Value> {
        self.order.iter().filter_map(|id| self.messages.get(id))
    }

    /// The Subagents that its calls name.
    fn subagents(&self) -> impl Iterator<Item = &str> {
        self.messages()
            .flat_map(|message| message["toolCalls"].as_array().into_iter().flatten())
            .filter_map(|call| call["agentId"].as_str())
    }

    pub(super) fn lineage(&self) -> Lineage {
        let named: HashSet<String> = self.subagents().map(str::to_owned).collect();
        Lineage {
            started_at: self.metadata.get("startTime").and_then(timestamp),
            unnamed: self.rewound.difference(&named).cloned().collect(),
            named,
            rewound_spans: self.rewound_spans.clone(),
        }
    }

    /// When something was last added to the session.
    pub(super) fn updated_at(&self) -> Option<Timestamp> {
        let noted = self.metadata.get("lastUpdated").and_then(timestamp);
        self.messages()
            .filter_map(|message| timestamp(&message["timestamp"]))
            .max()
            .max(noted)
    }

    /// Applies one record of the log, as Gemini CLI does when it loads one.
    fn apply(&mut self, record: Value) {
        let Value::Object(mut record) = record else {
            return;
        };
        if record.get("id").is_none_or(|id| !id.is_string()) {
            // Keeps what was added for the `$patch` that follows it.
            if !record.contains_key("$patch") {
                self.added.clear();
            }
        }
        if let Some(id) = record.get("$rewindTo").and_then(Value::as_str) {
            let named: Vec<String> = self.subagents().map(str::to_owned).collect();
            self.rewound.extend(named);
            let before: Vec<(String, Option<Timestamp>)> = self
                .messages()
                .filter_map(|it| Some((it["id"].as_str()?.to_owned(), timestamp(&it["timestamp"]))))
                .collect();
            self.rewind_to(id);
            let from = before
                .into_iter()
                .filter(|(id, _)| !self.messages.contains_key(id))
                .find_map(|(_, at)| at);
            self.rewound_spans
                .extend(from.map(|from| Span { from, to: None }));
        } else if let Some(patch) = record.get("$patch") {
            self.patch(patch);
            self.added.clear();
        } else if record.get("id").is_some_and(Value::is_string) {
            self.upsert(Value::Object(record));
        } else if let Some(Value::Object(mut update)) = record.remove("$set") {
            // A checkpoint of the whole conversation, which older versions wrote.
            if update.get("messages").is_some_and(Value::is_array) {
                self.order.clear();
                self.messages.clear();
            }
            self.merge(&mut update);
        } else if record.contains_key("sessionId") {
            self.merge(&mut record);
        }
    }

    /// Removes the message `id` and all after it, or everything where the log never held
    /// such a one.
    fn rewind_to(&mut self, id: &str) {
        if self.messages.contains_key(id) {
            self.remove_from(id);
            return;
        }
        match self.replaced.get(id).cloned() {
            Some(Rewind::Original(original)) => self.remove_from(&original),
            Some(Rewind::Compression(kept)) => {
                self.order.retain(|id| kept.contains(id));
                self.messages.retain(|id, _| kept.contains(id));
            }
            None => {
                self.order.clear();
                self.messages.clear();
            }
        }
    }

    /// Removes the message `id` and all after it, if it is still there.
    fn remove_from(&mut self, id: &str) {
        if let Some(from) = self.order.iter().position(|known| known == id) {
            for removed in self.order.split_off(from) {
                self.messages.remove(&removed);
            }
        }
    }

    /// Applies a `$patch`, which changes, removes or reorders messages.
    fn patch(&mut self, patch: &Value) {
        let list = |name: &str| patch[name].as_array().into_iter().flatten();
        self.patch_message(patch);
        for update in list("updates") {
            self.patch_message(update);
        }
        if list("removeIds").next().is_some() && self.has_added_summary() {
            self.leave_out_replacement();
            return;
        }
        for id in list("removeIds").filter_map(Value::as_str) {
            self.remove(id);
        }
        // The messages it names move to the end, in the order it gives.
        let moved: Vec<String> = list("orderIds")
            .filter_map(Value::as_str)
            .filter(|id| self.messages.contains_key(*id))
            .map(str::to_owned)
            .collect();
        let named: HashSet<&str> = moved.iter().map(String::as_str).collect();
        self.order.retain(|id| !named.contains(id.as_str()));
        self.order.extend(moved);
    }

    fn remove(&mut self, id: &str) {
        if self.messages.remove(id).is_some() {
            self.order.retain(|known| known != id);
        }
    }

    /// Whether the messages just added hold what Gemini CLI puts after a summary.
    fn has_added_summary(&self) -> bool {
        self.added
            .iter()
            .filter_map(|id| self.messages.get(id))
            .any(is_summary_answer)
    }

    /// Gemini CLI replaced the history with a summary of it and copies of the latest
    /// messages. What was said stays, the replacement goes, and each message of it is noted
    /// for a rewind to it.
    fn leave_out_replacement(&mut self) {
        let added = std::mem::take(&mut self.added);
        let replacement: Vec<(String, Value)> = added
            .into_iter()
            .filter_map(|id| {
                let message = self.messages.remove(&id)?;
                Some((id, message))
            })
            .collect();
        self.order.retain(|id| self.messages.contains_key(id));
        let answer = replacement
            .iter()
            .position(|(_, message)| is_summary_answer(message))
            .unwrap_or_default();
        let kept = Rc::new(self.order.iter().cloned().collect::<HashSet<_>>());
        // The copies end the history, so their originals are looked up from its end.
        let originals: Vec<Said> = self.messages().map(Said::of).collect();
        let mut before = originals.len();
        for (index, (id, copy)) in replacement.into_iter().enumerate().rev() {
            let original = (index > answer)
                .then(|| find_originals(&Said::of(&copy), &originals[..before]))
                .flatten();
            let rewind = match original {
                Some(at) => {
                    before = at;
                    Rewind::Original(self.order[at].clone())
                }
                None => Rewind::Compression(Rc::clone(&kept)),
            };
            self.replaced.insert(id, rewind);
        }
    }

    /// Replaces a message's content, and the results of its tool calls.
    fn patch_message(&mut self, patch: &Value) {
        let Some(message) = patch["id"]
            .as_str()
            .and_then(|id| self.messages.get_mut(id))
        else {
            return;
        };
        if let Some(content) = patch.get("content") {
            message["content"] = content.clone();
        }
        let Some(calls) = message.get_mut("toolCalls").and_then(Value::as_array_mut) else {
            return;
        };
        for changed in patch["toolCalls"].as_array().into_iter().flatten() {
            if let Some(result) = changed.get("result")
                && let Some(call) = calls.iter_mut().find(|call| call["id"] == changed["id"])
            {
                call["result"] = result.clone();
            }
        }
    }

    /// Takes the members of a metadata record, and the messages it may hold.
    fn merge(&mut self, record: &mut Map<String, Value>) {
        if let Some(Value::Array(messages)) = record.remove("messages") {
            for message in messages {
                self.upsert(message);
            }
        }
        self.metadata.append(record);
    }

    /// Adds a message, or replaces the one with its id, which keeps its place.
    fn upsert(&mut self, message: Value) {
        let Some(id) = message["id"].as_str().map(str::to_owned) else {
            return;
        };
        let at = timestamp(&message["timestamp"]);
        if self.messages.insert(id.clone(), message).is_none() {
            for span in &mut self.rewound_spans {
                span.to = span.to.or(at);
            }
            self.added.push(id.clone());
            self.order.push(id);
        }
    }
}

fn is_summary_answer(message: &Value) -> bool {
    message["type"] == "gemini" && events::text(&message["content"]) == SUMMARIZED
}

/// What a message is compared by to find what Gemini CLI rebuilt it from.
struct Said {
    kind: String,
    text: String,
    /// The ids of the tool calls it makes or answers.
    calls: Vec<Value>,
}

impl Said {
    fn of(message: &Value) -> Self {
        let calls = events::calls(message)
            .into_iter()
            .chain(events::responses(&message["content"]))
            .map(|mut call| call["id"].take())
            .collect();
        Self {
            kind: message["type"].as_str().unwrap_or_default().to_owned(),
            text: events::text(&message["content"]),
            calls,
        }
    }

    /// Whether Gemini CLI leaves it out of the history that it compresses: a notice or error
    /// it showed, or a reply of nothing but thoughts.
    fn is_left_out(&self) -> bool {
        !matches!(self.kind.as_str(), "user" | "gemini")
            || (self.text.is_empty() && self.calls.is_empty())
    }
}

/// Finds the first of the messages that `copy` was rebuilt from, looking from the end.
///
/// Gemini CLI merges consecutive messages of one side into one copy, such as the editor
/// context it adds and the prompt after it. Tool calls and their results are told apart by the
/// calls' ids alone, because compression can shorten a result.
fn find_originals(copy: &Said, originals: &[Said]) -> Option<usize> {
    (0..originals.len()).rev().find_map(|last| {
        if originals[last].kind != copy.kind {
            return None;
        }
        let mut text = String::new();
        let mut calls = Vec::new();
        for (at, original) in originals[..=last].iter().enumerate().rev() {
            if original.kind != copy.kind {
                if original.is_left_out() {
                    continue;
                }
                return None;
            }
            text.insert_str(0, &original.text);
            calls.splice(0..0, original.calls.iter().cloned());
            let by_text = copy.calls.is_empty();
            if calls == copy.calls && (!by_text || text == copy.text) {
                return Some(at);
            }
            if !copy.calls.ends_with(&calls) || (by_text && !copy.text.ends_with(&text)) {
                return None;
            }
        }
        None
    })
}

/// Reads and replays a chat file.
pub(super) fn load(path: &Path) -> Result<Chat, ReaderError> {
    let bytes = fs::read(path).map_err(|source| ReaderError::io(path, source))?;
    // A write that was cut off can end inside a character, which costs only its line.
    let text = String::from_utf8_lossy(&bytes);
    let mut chat = Chat::default();
    // A `.json` file is one record, which may span lines.
    if let Some(record) = jsonl::parse(text.as_bytes()) {
        chat.apply(record);
    } else {
        // A line that can't be read is skipped, as Gemini CLI does.
        for line in text.lines() {
            if let Some(record) = jsonl::parse(line.as_bytes()) {
                chat.apply(record);
            }
        }
    }
    if chat.metadata.get("sessionId").is_some_and(Value::is_string) {
        Ok(chat)
    } else {
        Err(ReaderError::Flagged(FlagReason::Undecodable {
            detail: "it names no session".to_owned(),
        }))
    }
}

/// The projects under `tmp`, each with its chat files, in path order.
pub(super) fn projects(tmp: &Path) -> Result<Vec<Project>, ReaderError> {
    let mut projects = Vec::new();
    for dir in entries(tmp)? {
        if !dir.is_dir() {
            continue;
        }
        let mut files = Vec::new();
        let chats = dir.join("chats");
        match entries(&chats) {
            Ok(found) => {
                for entry in found {
                    if !entry.is_dir() {
                        files.extend(chat_file(entry, None));
                        continue;
                    }
                    let parent = entry.file_name().and_then(|name| name.to_str());
                    let parent = parent.map(str::to_owned);
                    match entries(&entry) {
                        Ok(children) => {
                            for child in children {
                                files.extend(chat_file(child, parent.clone()));
                            }
                        }
                        Err(_) => files.extend(unlisted(entry, &dir, parent.clone())),
                    }
                }
            }
            Err(_) => files.extend(unlisted(chats, &dir, None)),
        }
        let root = fs::read_to_string(dir.join(".project_root"))
            .ok()
            .map(|root| PathBuf::from(root.trim()))
            .filter(|root| !root.as_os_str().is_empty());
        projects.push(Project { root, files });
    }
    Ok(projects)
}

/// Stands for a directory that can't be listed, so that discovery flags it. Reading it
/// says why.
fn unlisted(path: PathBuf, project: &Path, parent_dir: Option<String>) -> Option<ChatFile> {
    let id = format!(
        "{}/{}",
        project.file_name()?.to_str()?,
        path.file_name()?.to_str()?
    );
    Some(ChatFile {
        path,
        parent_dir,
        id,
    })
}

/// The paths in a directory, sorted, or none where there is no such directory.
fn entries(dir: &Path) -> Result<Vec<PathBuf>, ReaderError> {
    let entries = match fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(err)
            if matches!(
                err.kind(),
                io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
            ) =>
        {
            return Ok(Vec::new());
        }
        Err(err) => return Err(ReaderError::io(dir, err)),
    };
    let mut paths = Vec::new();
    for entry in entries {
        paths.push(entry.map_err(|err| ReaderError::io(dir, err))?.path());
    }
    paths.sort();
    Ok(paths)
}

fn chat_file(path: PathBuf, parent_dir: Option<String>) -> Option<ChatFile> {
    let extension = path.extension()?.to_str()?;
    if !matches!(extension, "json" | "jsonl") {
        return None;
    }
    let id = header_id(&path).or_else(|| Some(path.file_stem()?.to_str()?.to_owned()))?;
    Some(ChatFile {
        path,
        parent_dir,
        id,
    })
}

/// The session id in a file's first record.
fn header_id(path: &Path) -> Option<String> {
    let mut first = Vec::new();
    BufReader::new(fs::File::open(path).ok()?)
        .read_until(b'\n', &mut first)
        .ok()?;
    if let Some(record) = jsonl::parse(String::from_utf8_lossy(&first).as_bytes()) {
        return record["sessionId"].as_str().map(str::to_owned);
    }
    // An older `.json` file can spread its one record over many lines.
    let chat = load(path).ok()?;
    chat.metadata["sessionId"].as_str().map(str::to_owned)
}

/// One session, with the copy of its log that is read.
pub(super) struct Session<'a> {
    pub(super) project: &'a Project,
    pub(super) file: &'a ChatFile,
    pub(super) chat: Result<Chat, ReaderError>,
    /// Every file that logs it.
    pub(super) copies: Vec<&'a ChatFile>,
    /// The project's path, from whichever copy has one.
    pub(super) root: Option<&'a Path>,
}

/// The sessions that the projects log, in the order of their ids, each read as it is reached.
///
/// Gemini CLI can leave several copies of a log: it copies a hashed project directory to its
/// new name, and writes a `.jsonl` beside a `.json` that it resumes. The copy that was added
/// to last is read.
pub(super) fn sessions(projects: &[Project]) -> impl Iterator<Item = (&str, Session<'_>)> {
    let mut copies: BTreeMap<&str, Vec<(&Project, &ChatFile)>> = BTreeMap::new();
    for project in projects {
        for file in &project.files {
            copies.entry(&file.id).or_default().push((project, file));
        }
    }
    copies
        .into_iter()
        .filter_map(|(id, copies)| Some((id, choose(&copies)?)))
}

/// The session `id`, without reading the other sessions.
pub(super) fn find<'a>(
    projects: &'a [Project],
    session: &NativeSessionId,
) -> Result<Session<'a>, ReaderError> {
    let copies: Vec<(&Project, &ChatFile)> = projects
        .iter()
        .flat_map(|project| project.files.iter().map(move |file| (project, file)))
        .filter(|(_, file)| file.id == session.as_str())
        .collect();
    choose(&copies).ok_or_else(|| ReaderError::SessionNotFound(session.clone()))
}

fn choose<'a>(copies: &[(&'a Project, &'a ChatFile)]) -> Option<Session<'a>> {
    let (project, file, chat) = copies
        .iter()
        .map(|&(project, file)| (project, file, load(&file.path)))
        .max_by_key(|(project, file, chat)| {
            let updated = chat.as_ref().ok().and_then(Chat::updated_at);
            let jsonl = file.path.extension().is_some_and(|it| it == "jsonl");
            (chat.is_ok(), updated, jsonl, project.root.is_some())
        })?;
    let root = project.root.as_deref().or_else(|| {
        copies
            .iter()
            .find_map(|(project, _)| project.root.as_deref())
    });
    Some(Session {
        project,
        file,
        chat,
        copies: copies.iter().map(|&(_, file)| file).collect(),
        root,
    })
}

/// The time Gemini CLI wrote, such as `2026-12-23T07:43:33.302Z`.
pub(super) fn timestamp(value: &Value) -> Option<Timestamp> {
    Timestamp::from_rfc3339(value.as_str()?)
}
