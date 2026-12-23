//! The read-only session reader over opencode's SQLite database, for Migration.
//!
//! [`OpencodeReader`] is created for opencode's data directory, which holds `opencode.db`:
//! `~/.local/share/opencode`, or a Harness profile's `$XDG_DATA_HOME/opencode`. It reads both
//! layouts that opencode has kept there, 1.x's `session`, `message` and `part` tables and 2.x's
//! `session_v2`, `session_message` and `session_part`. It was tested with 1.19.6 and 2.6.7.
//! A 2.x database last written by a version before 2.3 lacks a table and columns that the reader
//! queries, so reading it fails.
//!
//! - Anchors are message ids. All events from one message share its id.
//! - A session's Subagents are sessions of their own. Reading a session includes theirs, with
//!   the Subagent's session id as their scope.
//! - A fork holds copies of the original's messages under new ids. Reading it with the anchor
//!   of its [`ForkOrigin`] leaves the copies out. opencode 1.x records no forks.
//! - opencode doesn't say whether a program has a session open, so a session counts as being
//!   written when a Turn in it is unfinished and it changed in the last hour.
//! - While 2.x is still bringing 1.x's sessions into its own tables, the rest are read from
//!   1.x's.
//!
//! Nothing is written to the database, but unless it is opened as immutable, reading it holds
//! SQLite's read lock. While no write-ahead log holds data, it is opened as
//! immutable, so that SQLite creates no file beside it. Otherwise SQLite needs the `-shm` file
//! that goes with the log, and creates it if a crash or a copy left the log without one.

mod database;
mod events;

use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;
use std::time::{SystemTime, UNIX_EPOCH};

use self::database::{Database, Message, Session};
use self::events::{Record, SessionMessages};
use crate::event::{Anchor, AnchorKind, NativeSessionId, SubagentScope};
use crate::reader::{
    DiscoveredSession, FlagReason, ForkOrigin, ParentLink, ReaderError, SessionEvent, SessionReader,
};
use crate::time::Timestamp;

/// How long a session with an unfinished Turn counts as being written after it last changed.
const WRITING_WINDOW_MS: i64 = 60 * 60 * 1000;

/// Reads the opencode sessions in one data directory. The module docs say how.
#[derive(Debug, Clone)]
pub struct OpencodeReader {
    home: PathBuf,
}

impl OpencodeReader {
    /// Creates a reader for the data directory that holds `opencode.db`.
    pub fn new(home: impl Into<PathBuf>) -> Self {
        Self { home: home.into() }
    }
}

impl SessionReader for OpencodeReader {
    fn read(
        &self,
        session: &NativeSessionId,
        after: Option<&Anchor>,
    ) -> Result<Vec<SessionEvent>, ReaderError> {
        let found =
            database::with_database(&self.home, |database| read(database, session, after, now()))?;
        found.unwrap_or_else(|| Err(ReaderError::SessionNotFound(session.clone())))
    }

    fn discover(&self) -> Result<Vec<DiscoveredSession>, ReaderError> {
        let found = database::with_database(&self.home, |database| discover(database, now()))?;
        found.unwrap_or_else(|| Ok(Vec::new()))
    }
}

fn now() -> i64 {
    let since = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default();
    i64::try_from(since.as_millis()).unwrap_or(i64::MAX)
}

fn read(
    database: &Database,
    session: &NativeSessionId,
    after: Option<&Anchor>,
    now: i64,
) -> Result<Vec<SessionEvent>, ReaderError> {
    let sessions = database.sessions()?;
    let children = children(&sessions);
    let root = sessions
        .iter()
        .find(|found| found.id == session.as_str())
        .ok_or_else(|| ReaderError::SessionNotFound(session.clone()))?;

    // The session and every Subagent under it, each before its own.
    let mut subtree = vec![root];
    let mut seen = BTreeSet::from([root.id.as_str()]);
    let mut next = 0;
    while let Some(&parent) = subtree.get(next) {
        // A staged revert takes back the Subagents started from its message on.
        let reverted_from = match &parent.revert {
            Some(message) => database.created(parent, message)?,
            None => None,
        };
        for &child in children.get(parent.id.as_str()).into_iter().flatten() {
            if reverted_from.is_none_or(|from| child.created < from) && seen.insert(&child.id) {
                subtree.push(child);
            }
        }
        next += 1;
    }
    let fork = fork_point(database, &sessions, root)?;
    let mut tree = Vec::new();
    for found in subtree {
        let messages = database.messages(found)?;
        tree.push(SessionMessages {
            session: found,
            being_written: is_being_written(found, &messages, now),
            messages,
            copied_through: fork
                .as_ref()
                .filter(|_| found.id == root.id)
                .map(|fork| fork.copied_seq),
        });
    }
    let mut records = events::records(&tree);

    if let Some(anchor) = after {
        let lost = || ReaderError::AnchorNotFound(anchor.clone());
        if anchor.kind != AnchorKind::OpencodeMessageId {
            return Err(lost());
        }
        let position = records
            .iter()
            .rposition(|record| record.message_id == anchor.value);
        if let Some(position) = position {
            records.drain(..=position);
        } else {
            let fork = fork
                .filter(|fork| fork.at.as_ref() == Some(anchor))
                .ok_or_else(lost)?;
            records.retain(|record| record.session_id != root.id || record.seq > fork.copied_seq);
        }
    }
    Ok(records
        .into_iter()
        .flat_map(|Record { events, .. }| events)
        .collect())
}

/// Each session's Subagent sessions.
fn children(sessions: &[Session]) -> BTreeMap<&str, Vec<&Session>> {
    let mut children: BTreeMap<&str, Vec<&Session>> = BTreeMap::new();
    for session in sessions {
        if let Some(parent) = &session.parent_id {
            children.entry(parent).or_default().push(session);
        }
    }
    children
}

/// Where a fork left the session it came from.
struct ForkPoint {
    /// The place its copies end at or before. Its own messages come after.
    copied_seq: i64,
    /// The original's last message that has events and that the fork holds a copy of.
    at: Option<Anchor>,
}

fn fork_point(
    database: &Database,
    sessions: &[Session],
    session: &Session,
) -> Result<Option<ForkPoint>, ReaderError> {
    let Some(fork) = &session.fork else {
        return Ok(None);
    };
    let Some(original) = sessions.iter().find(|found| found.id == fork.session_id) else {
        return Ok(None);
    };
    let Some(boundary) = database.seq(&fork.session_id, &fork.message_id)? else {
        return Ok(None);
    };
    let copied_seq = boundary - i64::from(fork.before);
    let messages = match database.messages(original) {
        Ok(messages) => messages,
        // The original is flagged itself, and the fork's own messages still read.
        Err(ReaderError::Flagged(_)) => Vec::new(),
        Err(error) => return Err(error),
    };
    let told = events::records(&[SessionMessages {
        session: original,
        messages,
        being_written: false,
        copied_through: None,
    }]);
    // opencode leaves what is still running out of a fork, even at its boundary. A copy keeps
    // its message's place.
    let copied = database.seqs_through(&session.id, copied_seq)?;
    let at = told
        .iter()
        .rfind(|record| copied.contains(&record.seq) && !record.events.is_empty())
        .map(|record| Anchor::opencode_message_id(&record.message_id));
    Ok(Some(ForkPoint { copied_seq, at }))
}

fn last_write(session: &Session, messages: &[Message]) -> i64 {
    messages
        .iter()
        .map(|message| message.updated)
        .fold(session.updated, i64::max)
}

fn is_being_written(session: &Session, messages: &[Message], now: i64) -> bool {
    // An unset time sorts before every set one.
    let unfinished = session.running_since > session.idle_since
        || (session.is_v1 && events::awaits_more(messages));
    let changed = last_write(session, messages).max(session.running_since.unwrap_or_default());
    unfinished && now.saturating_sub(changed) < WRITING_WINDOW_MS
}

/// What discovery learns from a session's own messages.
#[derive(Clone, Default)]
struct Summary {
    updated: i64,
    being_written: bool,
    flagged: Option<FlagReason>,
}

fn discover(database: &Database, now: i64) -> Result<Vec<DiscoveredSession>, ReaderError> {
    let sessions = database.sessions()?;
    let mut summaries: BTreeMap<&str, Summary> = BTreeMap::new();
    for session in &sessions {
        let summary = match database.messages(session) {
            Ok(messages) => Summary {
                updated: last_write(session, &messages),
                being_written: is_being_written(session, &messages, now),
                flagged: None,
            },
            Err(ReaderError::Flagged(reason)) => Summary {
                updated: session.updated,
                being_written: false,
                flagged: Some(reason),
            },
            Err(error) => return Err(error),
        };
        summaries.insert(&session.id, summary);
    }
    // A session's conversation includes its Subagents', so what holds for theirs holds for it.
    let parents: BTreeMap<&str, &str> = sessions
        .iter()
        .filter_map(|session| Some((session.id.as_str(), session.parent_id.as_deref()?)))
        .collect();
    for session in &sessions {
        let own = summaries[session.id.as_str()].clone();
        let mut seen = BTreeSet::from([session.id.as_str()]);
        let mut id = session.id.as_str();
        while let Some(&parent) = parents.get(id) {
            let Some(summary) = summaries.get_mut(parent).filter(|_| seen.insert(parent)) else {
                break;
            };
            summary.being_written |= own.being_written;
            summary.flagged = summary.flagged.take().or_else(|| own.flagged.clone());
            id = parent;
        }
    }

    sessions
        .iter()
        .map(|session| {
            let summary = &summaries[session.id.as_str()];
            let mut found = DiscoveredSession::new(NativeSessionId::new(&session.id));
            found.cwd = session.directory.as_ref().map(PathBuf::from);
            found.title = session.title.clone();
            found.created_at = Some(Timestamp::from_unix_millis(session.created));
            found.updated_at = Some(Timestamp::from_unix_millis(summary.updated));
            found.parent = session.parent_id.as_ref().map(|parent| ParentLink {
                session_id: NativeSessionId::new(parent),
                subagent: Some(SubagentScope::new(&session.id)),
            });
            if let Some(fork) = &session.fork {
                found.fork = Some(ForkOrigin {
                    session_id: NativeSessionId::new(&fork.session_id),
                    at: fork_point(database, &sessions, session)?.and_then(|point| point.at),
                });
            }
            found.being_written = summary.being_written;
            found.flagged = summary.flagged.clone();
            Ok(found)
        })
        .collect()
}
