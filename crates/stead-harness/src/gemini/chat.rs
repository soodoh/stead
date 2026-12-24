//! Finding a Gemini home's chat files and replaying their records.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs;
use std::io::{self, BufRead, BufReader, Read};
use std::path::{Path, PathBuf};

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

/// One chat file, not yet read beyond what names its session.
pub(super) struct ChatFile {
    pub(super) path: PathBuf,
    /// The directory under `chats/` that holds it, for a Subagent's log.
    pub(super) parent_dir: Option<String>,
    /// The session id it records, or else its name.
    pub(super) id: String,
}

impl ChatFile {
    /// The directory under `chats/` that holds the logs of the Subagents: those of the main
    /// session that this file logs, or this Subagent and those beside it. A Subagent's own
    /// Subagents are there too.
    pub(super) fn subagents_dir(&self) -> String {
        let own = || events::dir_name(&self.id);
        self.parent_dir.clone().unwrap_or_else(own)
    }
}

/// What Gemini CLI writes in place of an image or another file in the copy of a message.
const OMITTED_FILE: &str = "[Binary content omitted from previous turn to conserve memory]";

/// Why a session that a version before 0.65.0 wrote, or a part of it, isn't read.
const UNSUPPORTED: &str = "a Gemini CLI older than 0.65.0 wrote it, which isn't supported";

/// Where a message of the log stands in the conversation.
#[derive(PartialEq, Eq)]
enum Place {
    /// It is part of it, and Gemini CLI knows it.
    Current,
    /// It is part of it, but Gemini CLI goes on with a summary or a copy of it.
    Replaced,
    /// It is a summary, or a copy of the message with this id, that Gemini CLI wrote in place
    /// of what was said.
    Copy(Option<String>),
    /// Gemini CLI took it back.
    TakenBack,
}

struct Entry {
    message: Value,
    place: Place,
}

impl Entry {
    /// Whether it is part of the conversation.
    fn is_told(&self) -> bool {
        matches!(self.place, Place::Current | Place::Replaced)
    }

    /// Whether Gemini CLI has it in the history that it sends the model. The messages it logs
    /// only for the user drop out of the log whenever it writes that history again, which says
    /// nothing about them.
    fn is_sent(&self) -> bool {
        matches!(self.place, Place::Current | Place::Copy(_))
            && !events::is_for_user_only(&self.message)
    }
}

/// A session as its log leaves it.
#[derive(Default)]
pub(super) struct Chat {
    /// What the log says about the session, such as `sessionId` and `summary`.
    pub(super) metadata: Map<String, Value>,
    /// The ids of the messages, in order.
    order: Vec<String>,
    entries: HashMap<String, Entry>,
}

/// From the first message that Gemini CLI took back to the next one that it logged, if any.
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
    /// The Subagents that no call names but those that were taken back.
    named_by_removed: HashSet<String>,
    /// The times whose conversation was taken back.
    removed_spans: Vec<Span>,
}

/// The Subagents among `logs` that were taken back, with what they started: a call that started
/// them was, in any of the logs, or the part of the main session in which they started. `main` is
/// that session, and `logs` are all the logs in its directory.
///
/// A call that was cancelled or cut short names no Subagent, so the time when one started has to
/// tell that it belongs to what was taken back.
pub(super) fn taken_back<'a>(
    main: &Lineage,
    logs: &HashMap<&'a str, &Lineage>,
) -> HashSet<&'a str> {
    let was_removed = |id: &str| {
        let mut lineages = logs.values().copied().chain([main]);
        lineages.any(|it| it.named_by_removed.contains(id))
            || logs[id].started_at.is_some_and(|at| {
                let mut spans = main.removed_spans.iter();
                spans.any(|span| span.from <= at && span.to.is_none_or(|to| at < to))
            })
    };
    let is_named = |id: &str| logs.values().any(|log| log.named.contains(id));
    let (removed, others): (Vec<&str>, Vec<&str>) = logs.keys().partition(|id| was_removed(id));
    let named_by_main = removed.iter().filter(|id| main.named.contains(**id));
    let roots = others
        .iter()
        .filter(|id| main.named.contains(**id) || !is_named(id))
        .chain(named_by_main);
    // What a remaining session names remains.
    let kept = with_started(roots.copied().collect(), logs, &HashSet::new());
    let gone = removed.into_iter().filter(|id| !kept.contains(id));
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
    /// Everything the log says that happened, in order, and whether it was taken back.
    pub(super) fn log(&self) -> impl DoubleEndedIterator<Item = (&Value, bool)> {
        self.entries()
            .filter(|entry| !matches!(entry.place, Place::Copy(_)))
            .map(|entry| (&entry.message, entry.place == Place::TakenBack))
    }

    /// The messages that are part of the conversation, in order.
    pub(super) fn messages(&self) -> impl DoubleEndedIterator<Item = &Value> {
        self.log()
            .filter(|(_, is_taken_back)| !is_taken_back)
            .map(|(message, _)| message)
    }

    fn entries(&self) -> impl DoubleEndedIterator<Item = &Entry> {
        self.order.iter().filter_map(|id| self.entries.get(id))
    }

    pub(super) fn lineage(&self) -> Lineage {
        let mut named = HashSet::new();
        let mut named_by_removed = HashSet::new();
        let mut removed_spans = Vec::new();
        let mut removed_from = None;
        for (message, is_taken_back) in self.log() {
            let calls = message["toolCalls"].as_array().into_iter().flatten();
            let agents = calls.filter_map(|call| Some(call["agentId"].as_str()?.to_owned()));
            let at = timestamp(&message["timestamp"]);
            if is_taken_back {
                named_by_removed.extend(agents);
                if !events::is_for_user_only(message) {
                    removed_from = removed_from.or(at);
                }
                continue;
            }
            named.extend(agents);
            if at.is_some()
                && let Some(from) = removed_from.take()
            {
                removed_spans.push(Span { from, to: at });
            }
        }
        removed_spans.extend(removed_from.map(|from| Span { from, to: None }));
        named_by_removed.retain(|agent| !named.contains(agent));
        Lineage {
            started_at: self.metadata.get("startTime").and_then(timestamp),
            named,
            named_by_removed,
            removed_spans,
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
        if let Some(id) = record.get("$rewindTo").and_then(Value::as_str) {
            self.take_back_from(id);
        } else if let Some(patch) = record.get("$patch") {
            self.patch(patch);
        } else if record.get("id").is_some_and(Value::is_string) {
            self.upsert(Value::Object(record));
        } else if let Some(Value::Object(update)) = record.get_mut("$set") {
            self.metadata.append(update);
        } else if record.contains_key("sessionId") {
            self.metadata.append(&mut record);
        }
    }

    /// Takes back the message `id` and all after it, or everything where the log holds no such
    /// one. This is the one place that every rewind and rollback comes to.
    fn take_back_from(&mut self, id: &str) {
        let from = match self.entries.get(id).map(|entry| &entry.place) {
            Some(Place::Copy(Some(original))) => original,
            Some(Place::TakenBack) | None => "",
            Some(_) => id,
        };
        let from = self.order.iter().position(|known| known == from);
        let mut is_sent = false;
        for id in &self.order[from.unwrap_or_default()..] {
            let Some(entry) = self.entries.get_mut(id) else {
                continue;
            };
            // `id` can name what was only shown to the user before the message that goes.
            is_sent |= !events::is_for_user_only(&entry.message);
            if is_sent && entry.is_told() {
                entry.place = Place::TakenBack;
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
        let removed: HashSet<&str> = list("removeIds").filter_map(Value::as_str).collect();
        if !self.leave_out_copies(&removed) {
            self.remove(&removed);
        }
        let named: Vec<&str> = list("orderIds").filter_map(Value::as_str).collect();
        self.reorder(&named);
    }

    /// Removes the messages `ids`. Gemini CLI takes messages back from the end of its history
    /// only. What it removes before others that stay is what it doesn't send again, such as the
    /// context of an earlier start.
    fn remove(&mut self, ids: &HashSet<&str>) {
        let mut taken_back_from = None;
        let mut unsent = Vec::new();
        let mut is_end = true;
        for id in self.order.iter().rev() {
            let entry = &self.entries[id];
            if !entry.is_sent() {
                continue;
            }
            if !ids.contains(id.as_str()) {
                is_end = false;
            } else if is_end {
                taken_back_from = Some(id.clone());
            } else if entry.place == Place::Current {
                unsent.push(id.clone());
            }
        }
        if let Some(id) = taken_back_from {
            self.take_back_from(&id);
        }
        for id in unsent {
            if let Some(entry) = self.entries.get_mut(&id)
                && events::is_left_out_on_resume(&entry.message)
            {
                entry.place = Place::Replaced;
                continue;
            }
            self.entries.remove(&id);
            self.order.retain(|known| *known != id);
        }
    }

    /// Moves the messages `ids` to the end, in this order. What Gemini CLI doesn't know keeps
    /// its place among the others.
    fn reorder(&mut self, ids: &[&str]) {
        let is_current = |id: &str| {
            let entry = self.entries.get(id);
            entry.is_some_and(|entry| entry.place == Place::Current)
        };
        let named: HashSet<&str> = ids.iter().copied().collect();
        let places: Vec<usize> = (0..self.order.len())
            .filter(|&at| is_current(&self.order[at]))
            .collect();
        let others = places.iter().map(|&at| &self.order[at]);
        let ordered: Vec<String> = others
            .filter(|id| !named.contains(id.as_str()))
            .cloned()
            .chain(
                ids.iter()
                    .filter(|id| is_current(id))
                    .map(ToString::to_string),
            )
            .collect();
        for (at, id) in places.into_iter().zip(ordered) {
            self.order[at] = id;
        }
    }

    /// Leaves out what Gemini CLI wrote in place of the messages `removed`, if it did. What was
    /// said stays.
    ///
    /// Gemini CLI replaces its history with a summary of it and copies of the latest messages.
    /// It also writes copies of all of it, to shorten what tools returned.
    fn leave_out_copies(&mut self, removed: &HashSet<&str>) -> bool {
        let is_sent = |id: &&String| self.entries[*id].is_sent();
        let is_removed = |id: &String| removed.contains(id.as_str());
        let Some(last) = self
            .order
            .iter()
            .rposition(|id| is_sent(&id) && is_removed(id))
        else {
            return false;
        };
        let (before, after) = self.order.split_at(last + 1);
        let copies: Vec<(&String, Said)> = after
            .iter()
            .filter(is_sent)
            .map(|id| (id, Said::of(&self.entries[id].message)))
            .collect();
        if copies.is_empty() {
            return false;
        }
        let answer = copies
            .iter()
            .position(|(id, _)| is_summary_answer(&self.entries[*id].message));
        let (ids, originals): (Vec<&String>, Vec<Said>) = before
            .iter()
            .filter(|id| self.entries[*id].is_told())
            .map(|id| (id, Said::of(&self.entries[id].message)))
            .unzip();
        // The copies end the history, so their originals are looked up from its end.
        let mut end = originals.len();
        let mut places: Vec<(String, Option<String>)> = Vec::new();
        let mut are_copies = before.iter().filter(is_sent).all(is_removed);
        for (index, (id, copy)) in copies.iter().enumerate().rev() {
            let original = answer
                .is_none_or(|answer| index > answer)
                .then(|| find_originals(copy, &originals[..end]))
                .flatten();
            end = original.unwrap_or(end);
            are_copies &= original.is_some() || copy.is_left_out();
            places.push(((*id).clone(), original.map(|at| ids[at].clone())));
        }
        if answer.is_none() && !are_copies {
            return false;
        }
        for id in before {
            if let Some(entry) = self.entries.get_mut(id)
                && entry.is_told()
            {
                entry.place = Place::Replaced;
            }
        }
        for (id, original) in places {
            if let Some(entry) = self.entries.get_mut(&id) {
                entry.place = Place::Copy(original);
            }
        }
        true
    }

    /// Replaces a message's content, and the results of its tool calls.
    fn patch_message(&mut self, patch: &Value) {
        let Some(Entry { message, .. }) =
            patch["id"].as_str().and_then(|id| self.entries.get_mut(id))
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

    /// Adds a message, or replaces the one with its id, which keeps its place.
    fn upsert(&mut self, message: Value) {
        let Some(id) = message["id"].as_str().map(str::to_owned) else {
            return;
        };
        if let Some(entry) = self.entries.get_mut(&id) {
            if entry.place != Place::TakenBack {
                entry.message = message;
                return;
            }
            self.order.retain(|known| *known != id);
        }
        self.order.push(id.clone());
        let place = Place::Current;
        self.entries.insert(id, Entry { message, place });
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
            text: events::text(&message["content"]).replace(OMITTED_FILE, ""),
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
    let mut chat = Chat::default();
    // A line that can't be read is skipped, as Gemini CLI does.
    for line in text_of(path)?.lines() {
        if let Some(record) = jsonl::parse(line.as_bytes()) {
            chat.apply(record);
        }
    }
    if chat.metadata.get("sessionId").is_some_and(Value::is_string) {
        Ok(chat)
    } else {
        Err(undecodable("it names no session"))
    }
}

fn text_of(path: &Path) -> Result<String, ReaderError> {
    let bytes = fs::read(path).map_err(|source| ReaderError::io(path, source))?;
    // A write that was cut off can end inside a character, which costs only its line.
    Ok(String::from_utf8_lossy(&bytes).into_owned())
}

fn undecodable(detail: &str) -> ReaderError {
    ReaderError::Flagged(FlagReason::Undecodable {
        detail: detail.to_owned(),
    })
}

/// Whether the file is in a form that only versions before 0.65.0 wrote: one record with every
/// message, at first as a `.json` file and later as a checkpoint in the log.
fn is_older(file: &ChatFile) -> bool {
    let has_list = |line: &str| {
        line.contains("\"messages\"")
            && jsonl::parse(line.as_bytes()).is_some_and(|record| {
                record["messages"].is_array() || record["$set"]["messages"].is_array()
            })
    };
    file.path.extension().is_some_and(|it| it == "json")
        || text_of(&file.path).is_ok_and(|text| text.lines().any(has_list))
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

/// The session id that a file's first record names.
fn header_id(path: &Path) -> Option<String> {
    let mut first = Vec::new();
    let mut file = BufReader::new(fs::File::open(path).ok()?);
    if path.extension()? == "json" {
        // It is one record, which can span lines.
        file.read_to_end(&mut first).ok()?;
    } else {
        file.read_until(b'\n', &mut first).ok()?;
    }
    let record = jsonl::parse(String::from_utf8_lossy(&first).as_bytes())?;
    record["sessionId"].as_str().map(str::to_owned)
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
/// Of several copies of a log, such as those in a copy of the project's directory, the one that
/// was added to last is read. Gemini CLI also writes a `.jsonl` beside an older version's `.json`
/// that it resumes.
///
/// A main session and its Subagents are one to Gemini CLI, so if a version that isn't supported
/// wrote any part of them, none is read.
pub(super) fn sessions(projects: &[Project]) -> impl Iterator<Item = (&str, Session<'_>)> {
    let mut copies: BTreeMap<&str, Vec<(&Project, &ChatFile)>> = BTreeMap::new();
    let mut unsupported = HashSet::new();
    for project in projects {
        for file in &project.files {
            copies.entry(&file.id).or_default().push((project, file));
            if is_older(file) {
                unsupported.insert(file.subagents_dir());
            }
        }
    }
    copies.into_iter().filter_map(move |(id, copies)| {
        Some((
            id,
            choose(&copies, |file| unsupported.contains(&file.subagents_dir()))?,
        ))
    })
}

/// The session `id`, without reading what has nothing to do with it.
pub(super) fn find<'a>(
    projects: &'a [Project],
    session: &NativeSessionId,
) -> Result<Session<'a>, ReaderError> {
    let files = || {
        let project_files =
            |project: &'a Project| project.files.iter().map(move |it| (project, it));
        projects.iter().flat_map(project_files)
    };
    let copies: Vec<(&Project, &ChatFile)> = files()
        .filter(|(_, file)| file.id == session.as_str())
        .collect();
    let is_unsupported = |copy: &ChatFile| {
        let dir = copy.subagents_dir();
        files().any(|(_, file)| file.subagents_dir() == dir && is_older(file))
    };
    choose(&copies, is_unsupported).ok_or_else(|| ReaderError::SessionNotFound(session.clone()))
}

fn choose<'a>(
    copies: &[(&'a Project, &'a ChatFile)],
    is_unsupported: impl Fn(&ChatFile) -> bool,
) -> Option<Session<'a>> {
    let is_unsupported = copies.iter().any(|(_, file)| is_unsupported(file));
    let load = |file: &ChatFile| {
        if is_unsupported {
            return Err(undecodable(UNSUPPORTED));
        }
        load(&file.path)
    };
    let (project, file, chat) = copies
        .iter()
        .map(|&(project, file)| (project, file, load(file)))
        .max_by_key(|(project, _, chat)| {
            let updated = chat.as_ref().ok().and_then(Chat::updated_at);
            (chat.is_ok(), updated, project.root.is_some())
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
