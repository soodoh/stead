//! Finding a Gemini home's chat files, and which Subagents its sessions started.

use std::cmp::Reverse;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs;
use std::io::{self, BufRead, BufReader, Read};
use std::path::{Path, PathBuf};

use serde_json::Value;

use super::events;
use super::replay::Chat;
use crate::event::NativeSessionId;
use crate::jsonl;
use crate::reader::{FlagReason, ReaderError};
use crate::time::Timestamp;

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
    /// The session id it records, or else its name. A directory that can't be listed stands as
    /// one of these, named by its path in `tmp`.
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

/// Why a session that a version before 0.65.0 wrote, or a part of it, isn't read.
const OLDER_VERSION: &str = "a Gemini CLI older than 0.65.0 wrote it, and only 0.65.0 and newer \
                             are supported";

/// Why a session into which a checkpoint was loaded isn't read.
const LOADED_CHECKPOINT: &str = "a saved checkpoint was loaded into it, as with `/resume resume`, \
                                 or its log can't be told from one where that was done, and such \
                                 sessions of Gemini CLI 0.65.0 and newer aren't supported";

/// From the first message that Gemini CLI took back to the next one that it logged, if any.
pub(super) struct Span {
    pub(super) from: Timestamp,
    pub(super) to: Option<Timestamp>,
}

/// What a session's log says about when Subagents started and which it started.
#[derive(Default)]
pub(super) struct Lineage {
    pub(super) started_at: Option<Timestamp>,
    /// The Subagents that its calls name.
    pub(super) named: HashSet<String>,
    /// The Subagents that no call names but those that were taken back.
    pub(super) named_by_removed: HashSet<String>,
    /// The times whose conversation was taken back.
    pub(super) removed_spans: Vec<Span>,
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

/// Reads and replays a chat file.
pub(super) fn load(path: &Path) -> Result<Chat, ReaderError> {
    let mut chat = Chat::default();
    // A line that can't be read is skipped, as Gemini CLI does.
    for line in text_of(path)?.lines() {
        if let Some(record) = jsonl::parse(line.as_bytes()) {
            chat.apply(record);
        }
    }
    if !chat.metadata.get("sessionId").is_some_and(Value::is_string) {
        Err(undecodable("it names no session"))
    } else if chat.has_loaded_checkpoint() {
        Err(ReaderError::Flagged(loaded_checkpoint()))
    } else {
        Ok(chat)
    }
}

fn text_of(path: &Path) -> Result<String, ReaderError> {
    let bytes = fs::read(path).map_err(|source| ReaderError::io(path, source))?;
    // A write that was cut off can end inside a character, which costs only its line.
    Ok(String::from_utf8_lossy(&bytes).into_owned())
}

/// Why a session into which a checkpoint was loaded is flagged, with its Subagents.
pub(super) fn loaded_checkpoint() -> FlagReason {
    FlagReason::Unsupported {
        detail: LOADED_CHECKPOINT.to_owned(),
    }
}

/// Whether `chat` is refused because a checkpoint was loaded into it.
pub(super) fn is_loaded_checkpoint(chat: &Result<Chat, ReaderError>) -> bool {
    matches!(chat, Err(ReaderError::Flagged(reason)) if *reason == loaded_checkpoint())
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
/// that it resumes. A session has several logs of its own when a hook clears its context, which
/// starts a new one. They are read as one.
///
/// A main session and its Subagents are one to Gemini CLI, so if a version that isn't supported
/// wrote any part of them, none is read. Where a checkpoint was loaded into the main session, the
/// Subagents' logs don't say which of them it kept, so the caller has to refuse them too.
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
    let mut found = choose(&copies, is_unsupported)
        .ok_or_else(|| ReaderError::SessionNotFound(session.clone()))?;
    if let Some(dir) = &found.file.parent_dir
        && found.chat.is_ok()
        && files().any(|(_, file)| {
            file.parent_dir.is_none()
                && file.subagents_dir() == *dir
                && is_loaded_checkpoint(&load(&file.path))
        })
    {
        found.chat = Err(ReaderError::Flagged(loaded_checkpoint()));
    }
    Ok(found)
}

fn choose<'a>(
    copies: &[(&'a Project, &'a ChatFile)],
    is_unsupported: impl Fn(&ChatFile) -> bool,
) -> Option<Session<'a>> {
    let is_unsupported = copies.iter().any(|(_, file)| is_unsupported(file));
    let load = |file: &ChatFile| {
        if is_unsupported {
            return Err(ReaderError::Flagged(FlagReason::Unsupported {
                detail: OLDER_VERSION.to_owned(),
            }));
        }
        load(&file.path)
    };
    let mut loaded: Vec<(&Project, &ChatFile, Result<Chat, ReaderError>)> = copies
        .iter()
        .map(|&(project, file)| (project, file, load(file)))
        .collect();
    let latest = (0..loaded.len()).max_by_key(|&at| {
        let (project, _, chat) = &loaded[at];
        let updated = chat.as_ref().ok().and_then(Chat::updated_at);
        (chat.is_ok(), updated, project.root.is_some())
    })?;
    // A checkpoint that any copy shows was loaded into the session.
    let is_loaded = loaded.iter().any(|(_, _, chat)| is_loaded_checkpoint(chat));
    let (project, file, mut chat) = loaded.swap_remove(latest);
    if is_loaded {
        chat = Err(ReaderError::Flagged(loaded_checkpoint()));
    }
    if let Ok(chat) = &mut chat {
        // Other logs beside it that hold other messages are earlier parts of the session.
        let beside = loaded
            .into_iter()
            .filter(|(_, other, _)| other.path.parent() == file.path.parent());
        let mut parts: Vec<Chat> = beside
            .filter_map(|(_, _, other)| other.ok())
            .filter(|other| !other.overlaps(chat))
            .collect();
        parts.sort_by_key(|part| Reverse(part.started_at()));
        for part in parts {
            chat.prepend(part);
        }
    }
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
