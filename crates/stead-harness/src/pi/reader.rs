//! The session reader for pi's v3 session tree. [`PiReader`] says what it does.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use serde::{Deserialize, Serialize};
use serde_json::Value;

use self::events::{Entry, Mapper, adds_to_conversation, branch, current_branch, since_rewind};
use self::files::{EntriesFromEnd, FirstLine, Header};
use crate::command::CommandId;
use crate::event::{Anchor, AnchorKind, NativeSessionId};
use crate::reader::{
    DiscoveredSession, FlagReason, ForkOrigin, GrowthCheck, ReaderError, SessionEvent,
    SessionReader, changed_within,
};

mod events;
mod files;

/// How recently a session's file must have changed for it to count as being written.
const WRITTEN_WITHIN: Duration = Duration::from_secs(60);

/// The same while pi still has to answer, since a model or a tool can take long.
const RUNNING_WITHIN: Duration = Duration::from_secs(60 * 60);

/// A running pi's answer to [`PiAdapter::request_entries`](super::PiAdapter::request_entries).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PiEntries {
    /// The id the request was made under.
    pub command_id: CommandId,
    /// The session pi was in.
    pub(super) session_id: Option<NativeSessionId>,
    /// The anchor that was asked about.
    pub(super) after: Option<Anchor>,
    /// The entries pi holds after the one asked about, or `None` when it refused.
    pub(super) entries: Option<Vec<Value>>,
    /// The entry the conversation is at.
    pub(super) leaf_id: Option<String>,
}

/// Reads the pi sessions of one agent directory: `~/.pi/agent`, or a Harness profile's
/// `PI_CODING_AGENT_DIR`.
///
/// pi keeps each session in a file of its own under `sessions/`, or in the directory that
/// `sessionDir` in the agent's `settings.json` names.
///
/// # A running pi
///
/// While a pi process is in the session, its entries come from the process: ask with
/// [`PiAdapter::request_entries`](super::PiAdapter::request_entries), and give the
/// [`PiEntries`] it puts out to [`read_running`](Self::read_running). With no such process,
/// [`read`](SessionReader::read) reads the file. Both give the same events, unless another
/// program adds to the session file too. The process doesn't see what that adds, which the file
/// and [`has_grown`](GrowthCheck::has_grown) do. When it was added during a Turn of the process,
/// a steering message after it starts a new Turn in the file, and stays in the Turn here.
///
/// # Events
///
/// - **Anchors** are entry ids. What finishes a call or a Turn is anchored at the entry that
///   says so. The end that a Turn gets only from the next prompt has no anchor of its own.
/// - **The tree.** The conversation is the path from the last entry to the root, so what a
///   Rewind or pi's `/tree` left behind is left out. Reading after an anchor gives what is on
///   that path and was added after the anchor's entry, also when the anchor's own branch was
///   left since.
/// - **Reading on.** A read after an anchor goes on from the Turn and the calls that were open
///   at the anchor, so it ends no Turn that had ended there. The results that a Rewind kept
///   after the anchored message are left out, since the Thread has them.
/// - **Turns** end when the model answers without calling a tool, fails or is aborted. One that
///   a Rewind or `/tree` left in its middle ends as interrupted at the next prompt. A
///   message that pi retries therefore shows as a failed Turn before the one that answers. The
///   file doesn't say when pi took a queued message, or that a tool ended the run, so a
///   message queued for after an answer starts a Turn of its own, and one that follows such a
///   tool stays in its Turn. So does one sent after pi died with no call left to answer.
/// - A shell command the user ran with `!` is left out, as the adapter never sees one.
/// - **Usage.** A compaction pi makes on its own after the final answer isn't counted, since the
///   file doesn't tell it from one the user asked for.
/// - **Title.** A session is titled only once it is named. A name alone is no growth, and is
///   read with what follows it. One given on a branch that was left since shows only in
///   [`discover`](SessionReader::discover).
/// - A session in format version 1, which pi converts when it next opens it, is flagged.
///
/// # Discovery
///
/// - A **Fork** is a session that pi recorded a parent for. Its fork point is the last user or
///   assistant message of its conversation that the parent holds too. Reading it with that
///   anchor leaves out the copied messages, except the results of calls that message made. pi
///   records no Subagents.
/// - A session counts as **being written** when its file changed in the last minute, or in the
///   last hour with a message pi still has to answer.
#[derive(Debug, Clone)]
pub struct PiReader {
    home: PathBuf,
    user_home: Option<PathBuf>,
    session_dir: Option<PathBuf>,
}

impl PiReader {
    /// Creates a reader for pi's agent directory.
    pub fn new(home: impl Into<PathBuf>) -> Self {
        Self {
            home: home.into(),
            user_home: std::env::home_dir(),
            session_dir: None,
        }
    }

    /// Sets the `HOME` that pi runs with, which `~` stands for. It is this process's by
    /// default.
    #[must_use]
    pub fn with_user_home(mut self, user_home: impl Into<PathBuf>) -> Self {
        self.user_home = Some(user_home.into());
        self
    }

    /// Sets the `PI_CODING_AGENT_SESSION_DIR` that pi runs with, which comes before the one in
    /// its settings.
    #[must_use]
    pub fn with_session_dir(mut self, session_dir: impl Into<PathBuf>) -> Self {
        self.session_dir = Some(session_dir.into());
        self
    }

    /// Returns what `session` holds after the anchor that was asked about, from the answer of
    /// the pi process that is in it. It reads the file instead when the answer is about another
    /// session, or pi refused.
    pub fn read_running(
        &self,
        session: &NativeSessionId,
        running: &PiEntries,
    ) -> Result<Vec<SessionEvent>, ReaderError> {
        let after = running.after.as_ref();
        let Some(added) = running
            .entries
            .as_ref()
            .filter(|_| running.session_id.as_ref() == Some(session))
        else {
            return self.read(session, after);
        };
        let after = after.map(anchored_entry).transpose()?;
        // What came before says which Turn and calls are open.
        let mut entries = match after {
            Some(after) => self.entries_through(session, after)?,
            None => Vec::new(),
        };
        let new_from = entries.len();
        entries.extend(added.iter().cloned().filter_map(Entry::new));
        let path = running
            .leaf_id
            .as_deref()
            .map(|leaf| branch(&entries, leaf))
            .unwrap_or_default();

        // Without the file, a Turn is open if the first message isn't one that starts one.
        let starts_in_turn = after.is_some()
            && new_from == 0
            && path
                .iter()
                .find_map(|&place| entries[place].role())
                .is_some_and(|role| role == "assistant" || role == "toolResult");
        let mapper = match after {
            Some(_) if starts_in_turn => Mapper::in_turn(),
            Some(after) => Mapper::after(&entries, after),
            None => return Ok(map_all(&entries, &path)),
        };
        Ok(map_new(mapper, &entries, &path, new_from))
    }

    /// The entries of the file up to the anchored one, or none when the file can't say.
    fn entries_through(
        &self,
        session: &NativeSessionId,
        after: &str,
    ) -> Result<Vec<Entry>, ReaderError> {
        let path = match self.find(session) {
            Ok(path) => path,
            Err(ReaderError::SessionNotFound(_)) => return Ok(Vec::new()),
            Err(error) => return Err(error),
        };
        let mut entries = files::entries(&path)?;
        let through = entries.iter().position(|entry| entry.id == after);
        entries.truncate(through.map_or(0, |place| place + 1));
        Ok(entries)
    }

    /// The file of `session`.
    fn find(&self, session: &NativeSessionId) -> Result<PathBuf, ReaderError> {
        let paths = files::session_files(&self.session_dirs())?;
        // pi names a file after its session, which saves reading every header.
        let (named, other): (Vec<&PathBuf>, Vec<&PathBuf>) = paths
            .iter()
            .partition(|path| files::id_in_name(path) == Some(session.as_str()));
        for candidates in [named, other] {
            let mut found: Option<(SystemTime, &PathBuf)> = None;
            let mut broken = None;
            for path in candidates {
                let is_named = files::id_in_name(path) == Some(session.as_str());
                match files::first_line(path) {
                    Ok(FirstLine::Session(header)) if header.id == session.as_str() => {
                        let written = modified(path);
                        if found.is_none_or(|(latest, _)| written > latest) {
                            found = Some((written, path));
                        }
                    }
                    Ok(FirstLine::Undecodable { detail, header })
                        if is_named
                            || header
                                .as_ref()
                                .is_some_and(|header| header.id == session.as_str()) =>
                    {
                        broken = Some(files::undecodable(detail));
                    }
                    Err(error) if is_named => broken = Some(error),
                    // Another session's file, which must not hide this one.
                    _ => {}
                }
            }
            if let Some((_, path)) = found {
                return Ok(path.clone());
            }
            if let Some(error) = broken {
                return Err(error);
            }
        }
        Err(ReaderError::SessionNotFound(session.clone()))
    }

    fn session_dirs(&self) -> Vec<PathBuf> {
        files::session_dirs(
            &self.home,
            self.user_home.as_deref(),
            self.session_dir.as_deref(),
        )
    }
}

impl SessionReader for PiReader {
    fn read(
        &self,
        session: &NativeSessionId,
        after: Option<&Anchor>,
    ) -> Result<Vec<SessionEvent>, ReaderError> {
        let path = self.find(session)?;
        let entries = files::entries(&path)?;
        let path = current_branch(&entries);
        let Some(anchor) = after else {
            return Ok(map_all(&entries, &path));
        };
        let id = anchored_entry(anchor)?;
        let place = entries.iter().position(|entry| entry.id == id);
        let place = place.ok_or_else(|| ReaderError::AnchorNotFound(anchor.clone()))?;
        let mapper = Mapper::after(&entries, id);
        Ok(map_new(mapper, &entries, &path, place + 1))
    }

    fn discover(&self) -> Result<Vec<DiscoveredSession>, ReaderError> {
        // A session that is in two places is listed from the file written last.
        let mut sessions: BTreeMap<NativeSessionId, (SystemTime, DiscoveredSession)> =
            BTreeMap::new();
        for path in files::session_files(&self.session_dirs())? {
            let Some(session) = describe(&path) else {
                continue;
            };
            let written = modified(&path);
            let id = session.session_id.clone();
            if sessions
                .get(&id)
                .is_none_or(|(latest, _)| written > *latest)
            {
                sessions.insert(id, (written, session));
            }
        }
        Ok(sessions.into_values().map(|(_, session)| session).collect())
    }
}

impl GrowthCheck for PiReader {
    /// Reads the file from its end only as far as the anchored entry.
    fn has_grown(&self, session: &NativeSessionId, after: &Anchor) -> Result<bool, ReaderError> {
        let id = anchored_entry(after)?;
        let path = self.find(session)?;
        let mut entries = EntriesFromEnd::open(&path)?;
        let mut grown = false;
        // Whether a Rewind kept the entries that are still to come.
        let mut kept = false;
        // The next entry up the branch. The last one of the file starts it.
        let mut wanted: Option<Option<String>> = None;
        while let Some(entry) = entries.next_entry()? {
            if entry.id == id {
                return Ok(grown);
            }
            if wanted
                .as_ref()
                .is_none_or(|wanted| wanted.as_ref() == Some(&entry.id))
            {
                kept |= entry.is_rewind();
                grown |= entry.adds_to_conversation() && !(kept && entry.is_tool_result());
                wanted = Some(entry.parent_id);
            }
        }
        Err(ReaderError::AnchorNotFound(after.clone()))
    }
}

/// The entry an anchor names.
fn anchored_entry(anchor: &Anchor) -> Result<&str, ReaderError> {
    match anchor.kind {
        AnchorKind::PiEntryId => Ok(&anchor.value),
        _ => Err(ReaderError::AnchorNotFound(anchor.clone())),
    }
}

/// The events of the entries at `path`.
fn map_all(entries: &[Entry], path: &[usize]) -> Vec<SessionEvent> {
    let mut mapper = Mapper::default();
    path.iter()
        .flat_map(|&place| mapper.map(entries, place))
        .collect()
}

/// The events of those entries at `path` that are at `new_from` or later, for a Thread that is
/// where `mapper` is.
fn map_new(
    mut mapper: Mapper,
    entries: &[Entry],
    path: &[usize],
    new_from: usize,
) -> Vec<SessionEvent> {
    let mut new = &path[path.partition_point(|&place| place < new_from)..];
    if let Some(since) = since_rewind(entries, new) {
        // pi rewinds only between Turns.
        mapper = Mapper::default();
        new = since;
    }
    let mapped: Vec<Vec<SessionEvent>> = new
        .iter()
        .map(|&place| mapper.map(entries, place))
        .collect();
    // A name alone is no growth.
    if mapped.iter().any(|events| adds_to_conversation(events)) {
        mapped.concat()
    } else {
        Vec::new()
    }
}

/// What Migration learns from the file at `path`, or `None` when it holds no session.
fn describe(path: &Path) -> Option<DiscoveredSession> {
    let id = files::id_in_name(path);
    let flagged = |id: &str, reason| {
        let mut session = DiscoveredSession::new(NativeSessionId::new(id));
        session.being_written = changed_within(path, WRITTEN_WITHIN);
        session.flagged = Some(reason);
        Some(session)
    };
    let undecodable = |detail| FlagReason::Undecodable { detail };
    let header = match files::first_line(path) {
        Ok(FirstLine::Session(header)) => header,
        Ok(FirstLine::Undecodable {
            detail,
            header: Some(header),
        }) => {
            let mut session = flagged(&header.id, undecodable(detail))?;
            session.cwd = header.cwd.map(PathBuf::from);
            session.created_at = header.created_at;
            return Some(session);
        }
        // Without a header, only a file that pi named is sure to be a session.
        Ok(FirstLine::Undecodable { detail, .. }) => return flagged(id?, undecodable(detail)),
        Ok(FirstLine::Unfinished) => return None,
        Err(error) => return flagged(id?, undecodable(error.to_string())),
    };
    let entries = match files::entries(path) {
        Ok(entries) => entries,
        Err(error) => return flagged(&header.id, undecodable(error.to_string())),
    };

    let mut session = DiscoveredSession::new(NativeSessionId::new(&header.id));
    session.cwd = header.cwd.as_ref().map(PathBuf::from);
    session.title = entries
        .iter()
        .rfind(|entry| entry.kind == "session_info")
        .and_then(|entry| entry.name().map(str::to_owned));
    session.created_at = header.created_at;
    session.updated_at = entries
        .iter()
        .filter_map(|entry| entry.timestamp)
        .max()
        .max(header.created_at);
    session.fork = fork_origin(&header, &entries);
    let unanswered = entries
        .iter()
        .rev()
        .find_map(Entry::awaits_answer)
        .unwrap_or_default();
    let within = if unanswered {
        RUNNING_WITHIN
    } else {
        WRITTEN_WITHIN
    };
    session.being_written = changed_within(path, within);
    Some(session)
}

fn fork_origin(header: &Header, entries: &[Entry]) -> Option<ForkOrigin> {
    let parent = header.parent_session.as_deref()?;
    let (session_id, held) = match files::first_line(parent) {
        Ok(FirstLine::Session(parent_header)) => {
            let held = files::entries(parent).unwrap_or_default();
            (parent_header.id, held)
        }
        // The parent is gone, and pi's name for its file still says which it was.
        _ => (files::id_in_name(parent)?.to_owned(), Vec::new()),
    };
    let held: BTreeSet<&str> = held.iter().map(|entry| entry.id.as_str()).collect();
    // Thread items are created at these. A tool result only finishes one.
    let is_message = |entry: &&Entry| matches!(entry.role(), Some("user" | "assistant"));
    let at = current_branch(entries)
        .iter()
        .rev()
        .map(|&place| &entries[place])
        .filter(is_message)
        .find(|entry| held.contains(entry.id.as_str()))
        .map(|entry| Anchor::pi_entry_id(&entry.id));
    Some(ForkOrigin {
        session_id: NativeSessionId::new(session_id),
        at,
    })
}

/// When the file at `path` last changed, as far as that can be told.
fn modified(path: &Path) -> SystemTime {
    let modified = fs::metadata(path).and_then(|file| file.modified());
    modified.unwrap_or(SystemTime::UNIX_EPOCH)
}
