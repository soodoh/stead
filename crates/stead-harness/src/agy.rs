//! The session reader for Antigravity's CLI, `agy`.
//!
//! Agy keeps each conversation twice:
//!
//! - `conversations/<id>.db` is what agy itself works with, a WAL SQLite database of
//!   undocumented protobuf messages;
//! - `brain/<id>/.system_generated/logs/transcript_full.jsonl` is a readable copy, with one
//!   record per step.
//!
//! The reader takes a conversation from the readable copy. A conversation without one is
//! flagged. `conversation_summaries.db`, agy's index, adds titles, workspaces and the parents of
//! Subagents, and the conversation's own database says what it was forked from.
//!
//! # Events
//!
//! - **Anchors** are step indexes. Agy numbers the steps of a conversation from 0 and doesn't
//!   copy every one of them, so an anchor may name a step the transcript skips.
//! - **Tool results** have no call id. A planner response's calls get their results in the steps
//!   right after it, in the order of the calls. A call whose step is missing failed.
//! - **A Subagent** is a conversation of its own. Reading its parent gives
//!   [`SubagentStarted`](crate::event::EventKind::SubagentStarted) and
//!   [`SubagentFinished`](crate::event::EventKind::SubagentFinished), and the scope in them is
//!   the Subagent's native session id. Reading that session gives its events, which carry that
//!   scope and no Turns. Each conversation has its own step indexes, so each needs its own
//!   anchor. A Subagent finishes with every report, so one that is sent another message finishes
//!   again.
//! - **A Turn** ends when agy answers and no Subagent is running, or when the user cancels a step.
//!   When agy was killed, or the user stopped everything, it ends as interrupted when agy notes
//!   with the next prompt that everything was stopped (before that prompt when a Subagent's
//!   report was waiting after a cancel, or right after it otherwise). Until then the Turn has no
//!   end, as while agy is still working. The end of Background work can wake agy after its
//!   answer, which starts another Turn.
//! - **A message** from another conversation is the user's message only in a Subagent's own
//!   conversation, where it is the task. Elsewhere it is the report of a Subagent or a notice.
//!   Agy's `sender=system` Subagent idle reports finish the Subagent; its other messages are
//!   notices.
//!
//! # Limits
//!
//! Agy can rewind a conversation, which removes its last steps from the database and frees their
//! indexes. What that does to the transcript isn't known: no recorded conversation was rewound.
//! The reader takes every record of the transcript as part of the conversation, and
//! can't tell an anchor from before a rewind from the new step with the same index.
//!
//! When agy writes the note that everything was stopped after the prompt it belongs to (rather
//! than before it), a conversation read between the two shows that prompt as part of the old
//! Turn, and a catch-up from that prompt doesn't correct it.

use std::collections::BTreeSet;
use std::fs;
use std::path::{Component, Path, PathBuf};
use std::time::Duration;

use crate::event::{Anchor, AnchorKind, NativeSessionId, SubagentScope};
use crate::reader::{
    DiscoveredSession, FlagReason, GrowthCheck, ParentLink, ReaderError, SessionEvent,
    SessionReader, changed_within,
};
use crate::sqlite;

mod adapter;
mod events;
mod launch;
mod store;
mod tools;
mod transcript;

pub use adapter::AgyAdapter;
use events::Mapper;
use store::Summary;
use transcript::Record;

/// Directory name under an agy `--gemini-dir` home that stores `settings.json`, `brain/`,
/// `conversations/`, and `conversation_summaries.db`.
pub const DATA_DIR: &str = "antigravity-cli";

/// The argument of `agy acp` that names another directory than [`DATA_DIR`].
pub const DATA_DIR_FLAG: &str = "--app-data-dir";

/// The directory in its home that agy keeps everything in when it is launched with `args`: the last
/// one that they name, or else [`DATA_DIR`]. A name that is no single directory counts for nothing,
/// because Stead can't tell what is in there.
pub fn data_dir(args: &[String]) -> &str {
    let named = args.iter().enumerate().rev().filter_map(|(at, arg)| {
        match arg.strip_prefix(DATA_DIR_FLAG)? {
            "" => args.get(at + 1).map(String::as_str),
            rest => rest.strip_prefix('='),
        }
    });
    let is_name = |name: &&str| {
        let mut parts = Path::new(name).components();
        matches!(
            (parts.next(), parts.next()),
            (Some(Component::Normal(_)), None)
        )
    };
    named.into_iter().find(is_name).unwrap_or(DATA_DIR)
}

/// How recently a conversation's files must have changed for it to count as being written.
const WRITTEN_WITHIN: Duration = Duration::from_secs(60);

/// The same when agy's index says that agy is working on it, since a tool can run for long
/// without a write. The index alone isn't enough: it still says so after agy was killed.
const RUNNING_WITHIN: Duration = Duration::from_secs(60 * 60);

/// Result of [`AgyReader::read_for_adapter`].
struct AdapterRead {
    events: Vec<SessionEvent>,
    notes: events::AdapterNotes,
}

/// Reads the conversations in one agy data directory.
#[derive(Debug, Clone)]
pub struct AgyReader {
    home: PathBuf,
}

impl AgyReader {
    /// Creates a reader for the data directory `home`, which holds `brain/` and
    /// `conversations/`. Agy's default is `~/.gemini/antigravity-cli`.
    pub fn new(home: impl Into<PathBuf>) -> Self {
        Self { home: home.into() }
    }

    fn index(&self) -> PathBuf {
        self.home.join("conversation_summaries.db")
    }

    /// Lists direct child conversations whose `parent_conversation_id` equals `parent`.
    pub fn children_of(
        &self,
        parent: &NativeSessionId,
    ) -> Result<Vec<NativeSessionId>, ReaderError> {
        store::children(&self.index(), parent)
    }

    /// The step anchor of `session`'s last complete transcript record on disk, or `None` when
    /// the transcript has no complete record yet.
    pub fn last_step_anchor(
        &self,
        session: &NativeSessionId,
    ) -> Result<Option<Anchor>, ReaderError> {
        let transcript = self.existing_transcript(session)?;
        Ok(transcript::last_step(&transcript)?.map(events::anchor))
    }

    fn database(&self, conversation: &str) -> PathBuf {
        self.home
            .join("conversations")
            .join(format!("{conversation}.db"))
    }

    fn transcript(&self, conversation: &str) -> PathBuf {
        self.home
            .join("brain")
            .join(conversation)
            .join(".system_generated/logs/transcript_full.jsonl")
    }

    /// The path of `session`'s transcript, once it is sure to be there.
    fn existing_transcript(&self, session: &NativeSessionId) -> Result<PathBuf, ReaderError> {
        let id = session.as_str();
        // Anything but a plain name would lead out of the home.
        let mut components = Path::new(id).components();
        let is_name = matches!(components.next(), Some(Component::Normal(name)) if name == id);
        if is_name {
            let transcript = self.transcript(id);
            if transcript.exists() {
                return Ok(transcript);
            }
            if self.database(id).exists()
                || !store::summaries(&self.index(), Some(session))?.is_empty()
            {
                return Err(ReaderError::Flagged(FlagReason::MissingTranscript));
            }
        }
        Err(ReaderError::SessionNotFound(session.clone()))
    }

    /// The scope of `session`'s events, if it is a Subagent's.
    fn scope(
        &self,
        session: &NativeSessionId,
        records: &[Record],
    ) -> Result<Option<SubagentScope>, ReaderError> {
        let summaries = store::summaries(&self.index(), Some(session))?;
        let is_subagent = match summaries.into_values().next() {
            Some(summary) => summary.parent.is_some(),
            // The index can lag behind the conversation, or be lost.
            None => events::starts_as_subagent(records),
        };
        Ok(is_subagent.then(|| SubagentScope::new(session.as_str())))
    }

    fn describe(&self, id: String, summary: Option<&Summary>) -> DiscoveredSession {
        let transcript = self.transcript(&id);
        let database = self.database(&id);
        let mut session = DiscoveredSession::new(NativeSessionId::new(id));
        if transcript.exists() {
            match transcript::records(&transcript) {
                Ok(records) => {
                    session.created_at = records.first().and_then(events::created_at);
                    session.updated_at = records.last().and_then(events::created_at);
                }
                Err(ReaderError::Flagged(reason)) => session.flagged = Some(reason),
                Err(err) => {
                    let detail = err.to_string();
                    session.flagged = Some(FlagReason::Undecodable { detail });
                }
            }
        } else {
            session.flagged = Some(FlagReason::MissingTranscript);
        }
        session.fork = store::fork_origin(&database);

        let mut within = WRITTEN_WITHIN;
        if let Some(summary) = summary {
            session.title.clone_from(&summary.title);
            session.cwd = first_workspace(&summary.workspace_uris);
            session.updated_at = session.updated_at.max(summary.last_modified);
            session.parent = summary.parent.clone().map(|parent| ParentLink {
                session_id: parent,
                subagent: Some(SubagentScope::new(session.session_id.as_str())),
            });
            if summary.running {
                within = RUNNING_WITHIN;
            }
        }
        let log = sqlite::beside(&database, "-wal");
        session.being_written = [&transcript, &database, &log]
            .into_iter()
            .any(|path| changed_within(path, within));
        session
    }
    /// Reads new events from `session` for [`AgyAdapter`], allowing `sender=system` idle reports
    /// for Subagents in `allow_idle_for` to bypass `completed_by_message` deduplication on new
    /// steps, and returning any Subagents whose new idle report was suppressed plus anchors of
    /// trailing stop notices already handled by their preceding `UserInput`.
    fn read_for_adapter(
        &self,
        session: &NativeSessionId,
        after: Option<&Anchor>,
        allow_idle_for: &BTreeSet<NativeSessionId>,
    ) -> Result<AdapterRead, ReaderError> {
        let transcript = self.existing_transcript(session)?;
        let after = after
            .map(|anchor| Ok((step(anchor)?, anchor)))
            .transpose()?;
        let records = transcript::records(&transcript)?;
        if let Some((after, anchor)) = after
            && records.last().is_none_or(|last| last.step_index < after)
        {
            return Err(ReaderError::AnchorNotFound(anchor.clone()));
        }
        let mut mapper = Mapper::new(session, self.scope(session, &records)?)
            .with_allow_idle_for(allow_idle_for);
        let mut events = Vec::new();
        let mut records = records.into_iter();
        while let Some(record) = records.next() {
            let is_new = after.is_none_or(|(after, _)| record.step_index > after);
            let mapped = mapper.map(record, records.as_slice(), is_new);
            if is_new {
                events.extend(mapped);
            }
        }
        Ok(AdapterRead {
            events,
            notes: mapper.into_adapter_notes(),
        })
    }
}

impl SessionReader for AgyReader {
    fn read(
        &self,
        session: &NativeSessionId,
        after: Option<&Anchor>,
    ) -> Result<Vec<SessionEvent>, ReaderError> {
        let empty = BTreeSet::new();
        self.read_for_adapter(session, after, &empty)
            .map(|read| read.events)
    }

    fn discover(&self) -> Result<Vec<DiscoveredSession>, ReaderError> {
        let summaries = store::summaries(&self.index(), None)?;
        let mut ids: BTreeSet<String> = summaries.keys().cloned().collect();
        ids.extend(
            names(&self.home.join("conversations"))?
                .into_iter()
                .filter_map(|name| Some(name.strip_suffix(".db")?.to_owned())),
        );
        ids.extend(
            names(&self.home.join("brain"))?
                .into_iter()
                .filter(|name| self.transcript(name).exists()),
        );
        let describe = |id: String| {
            let summary = summaries.get(&id);
            self.describe(id, summary)
        };
        Ok(ids.into_iter().map(describe).collect())
    }
}

impl GrowthCheck for AgyReader {
    fn has_grown(&self, session: &NativeSessionId, after: &Anchor) -> Result<bool, ReaderError> {
        let transcript = self.existing_transcript(session)?;
        let after_step = step(after)?;
        match transcript::last_step(&transcript)? {
            Some(last) if last == after_step => Ok(false),
            // The later steps can all be ones without events, such as an empty answer. Calling
            // that growth would repeat before every Turn, because their anchors never become the
            // last one Steady knows. When there are events, the caller reads them next anyway.
            Some(last) if last > after_step => Ok(!self.read(session, Some(after))?.is_empty()),
            _ => Err(ReaderError::AnchorNotFound(after.clone())),
        }
    }
}

/// The step an anchor names.
fn step(anchor: &Anchor) -> Result<u64, ReaderError> {
    let step = match anchor.kind {
        AnchorKind::AgyStepIndex => anchor.value.parse().ok(),
        _ => None,
    };
    step.ok_or_else(|| ReaderError::AnchorNotFound(anchor.clone()))
}

/// The names in a directory, or none when it doesn't exist.
fn names(dir: &Path) -> Result<Vec<String>, ReaderError> {
    let read = || -> std::io::Result<Vec<String>> {
        let mut names = Vec::new();
        for entry in fs::read_dir(dir)? {
            names.extend(entry?.file_name().into_string());
        }
        Ok(names)
    };
    match read() {
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(Vec::new()),
        names => names.map_err(|source| ReaderError::io(dir, source)),
    }
}

/// The path of the first folder in a JSON list of `file:` URIs.
fn first_workspace(uris: &str) -> Option<PathBuf> {
    let uris: Vec<String> = serde_json::from_str(uris).ok()?;
    let path = uris.first()?.strip_prefix("file://")?;
    let mut bytes = Vec::with_capacity(path.len());
    let mut rest = path.as_bytes();
    while let Some((&byte, after)) = rest.split_first() {
        let escaped = (byte == b'%')
            .then(|| std::str::from_utf8(after.get(..2)?).ok())
            .flatten()
            .and_then(|digits| u8::from_str_radix(digits, 16).ok());
        bytes.push(escaped.unwrap_or(byte));
        rest = if escaped.is_some() {
            &after[2..]
        } else {
            after
        };
    }
    Some(PathBuf::from(String::from_utf8(bytes).ok()?))
}
