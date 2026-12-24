//! The reader of Codex's sessions, which serves Migration.
//!
//! A Codex home is what Codex gets as `CODEX_HOME`. It holds:
//!
//! - `sessions/YYYY/MM/DD/rollout-<time>-<id>.jsonl`, one log per session, which Codex may
//!   compress to `.jsonl.zst` once it is cold. A Subagent is a session of its own that names
//!   its parent. A reverted session continues in a newer `rollout-<time>-<id>_<rollout>` file;
//! - `session_index.jsonl`, the names of the sessions that have one;
//! - `thread-writer-locks/<id>.lock`, which the process writing a session holds.
//!
//! The files are only ever read. Sessions that Codex moved to `archived_sessions/` are not
//! listed. They are read only for the history that a session in `sessions/` continues, to
//! tell what an older Subagent, or a fork of one, copied from the Subagent's parent, to tell
//! whether an archived parent took a listed Subagent back, and for archived Subagents.
//!
//! An anchor names the record an event comes from: its ordinal, or in a session whose records
//! Codex doesn't number, its line number. A revert numbers the records of its new rollout
//! from the cut, so their anchors are `<rollout id>:<ordinal>`, and an anchor of a discarded
//! record is not found.
//!
//! A Subagent's own session holds its conversation, with the session's id as the scope and no
//! Turns. Reading the session that started it tells only that it started and finished, naming
//! that scope. Both come from the Subagent's records, so their anchors there have
//! `<subagent id>/` before them. An archived Subagent isn't listed, so the parent's read holds
//! its conversation too, anchored the same way. What a rollback or revert of the parent takes
//! back includes the Subagents started in it, which are neither told nor listed. Where the
//! parent's records name no such Subagent, as for the reviewer of `/review`, the time it was
//! created tells whether it went with a discarded Turn.
//!
//! A Fork can still hold the Turn that started a Subagent which its original no longer lists.
//! Then the Fork's read holds the Subagent's conversation, before its fork point. A Fork of a
//! Subagent reads as an ordinary session that starts with the Subagent's own conversation,
//! without what the Subagent carries of its parent's.
//!
//! The task of a Subagent is its user's message. Some models encrypt the tasks they give, and
//! those can't be read, so such a Subagent has neither that message nor a prompt.
//!
//! A Turn that Codex never ended, as when its process died, ends as interrupted when the next
//! one starts. One from before Codex 0.100, which recorded no starts or ends, ends as
//! completed. Codex also records a Turn for a shell command that the user ran while it was
//! idle. That is none, and only the command is told. Rollouts in the older format hold no such
//! command except as context for the model, so there it is left out.
//!
//! An attached fork, such as a side chat, reads as only its own conversation. Reading it
//! from its fork point returns all of that.

mod events;
mod rollout;
mod store;
mod tools;

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::SystemTime;

use self::rollout::Rollout;
use self::store::{Index, RolloutFile};
use crate::event::{Anchor, AnchorKind, NativeSessionId, SubagentScope};
use crate::reader::{
    DiscoveredSession, FlagReason, ForkOrigin, ParentLink, ReaderError, SessionEvent, SessionReader,
};
use crate::time::Timestamp;

/// Reads the sessions of one Codex home.
#[derive(Debug)]
pub struct CodexReader {
    home: PathBuf,
    /// The parent each rollout names, so that a read doesn't open every file again to find
    /// its Subagents. An entry holds while the file's size and time do.
    parents: Mutex<HashMap<PathBuf, CachedParent>>,
}

#[derive(Debug, Clone)]
struct CachedParent {
    len: u64,
    modified: Option<SystemTime>,
    parent: Option<String>,
    created_at: Option<Timestamp>,
}

/// A session that another one started as a Subagent.
#[derive(Debug, Clone)]
struct Child {
    id: String,
    created_at: Option<Timestamp>,
}

/// The Subagents that each session started, by its id, oldest first.
type Children = BTreeMap<String, Vec<Child>>;

/// What a session's records say about the start of one of its Subagents.
enum Start {
    /// The call that started it.
    Told(events::Spawn),
    /// Nothing, as for one that Codex started by itself.
    Untold,
    /// It went with a Turn that was rolled back or reverted.
    Discarded,
}

impl CodexReader {
    /// Creates a reader of the sessions in `home`, the directory Codex gets as `CODEX_HOME`.
    pub fn new(home: impl Into<PathBuf>) -> Self {
        Self {
            home: home.into(),
            parents: Mutex::default(),
        }
    }

    /// The home Codex uses when a profile sets none: `$CODEX_HOME`, or else `.codex` in the
    /// user's home directory.
    pub fn default_home() -> Option<PathBuf> {
        std::env::var_os("CODEX_HOME")
            .filter(|home| !home.is_empty())
            .map(PathBuf::from)
            .or_else(|| std::env::home_dir().map(|home| home.join(".codex")))
    }

    /// The sessions that each session started as Subagents.
    fn children(&self, index: &Index) -> Children {
        // A poisoned cache is only stale, which its sizes and times catch.
        let mut cache = self
            .parents
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut children: BTreeMap<String, Vec<(&str, Child)>> = BTreeMap::new();
        for file in index.sessions.values().chain(index.archived.values()) {
            // A reverted session's first rollout is the one that tells when it was created.
            let file = index.rollouts.get(&file.session_id).unwrap_or(file);
            let metadata = std::fs::metadata(&file.path).ok();
            let len = metadata.as_ref().map_or(0, std::fs::Metadata::len);
            let modified = metadata.and_then(|metadata| metadata.modified().ok());
            let known = match cache.get(&file.path) {
                Some(known) if known.len == len && known.modified == modified => known.clone(),
                _ => {
                    // A file that can't be read is nobody's Subagent; discovery flags it.
                    let meta = rollout::first_record_meta(file).ok();
                    let known = CachedParent {
                        len,
                        modified,
                        created_at: meta.as_ref().and_then(|meta| meta.created_at),
                        parent: meta.and_then(|meta| meta.parent),
                    };
                    cache.insert(file.path.clone(), known.clone());
                    known
                }
            };
            if let Some(parent) = known.parent {
                let child = Child {
                    id: file.session_id.clone(),
                    created_at: known.created_at,
                };
                let siblings = children.entry(parent).or_default();
                siblings.push((&file.stamp, child));
            }
        }
        children
            .into_iter()
            .map(|(parent, mut files)| {
                files.sort_by(|(a, one), (b, two)| (a, &one.id).cmp(&(b, &two.id)));
                (parent, files.into_iter().map(|(_, child)| child).collect())
            })
            .collect()
    }

    /// The events of a session and of the Subagents it started, in the order they happened. A
    /// listed Subagent only starts and finishes here; the conversation of one that isn't, such
    /// as an archived one, is here. So are those of all its Subagents if the session was itself
    /// `taken_back`.
    fn tree(
        index: &Index,
        children: &Children,
        session: &Rollout,
        taken_back: bool,
        visited: &mut BTreeSet<String>,
    ) -> Vec<SessionEvent> {
        let mapped = events::map(&session.records);
        let mut events = mapped.events;
        for child in children.get(&session.meta.id).into_iter().flatten() {
            // Guards against files that name each other as parents.
            if !visited.insert(child.id.clone()) {
                continue;
            }
            let spawn = match start(session, &mapped.rolled_back, child) {
                Start::Told(spawn) => Some(spawn),
                Start::Untold => None,
                Start::Discarded => continue,
            };
            let listed = index.sessions.contains_key(&child.id) && !taken_back;
            let stream = Self::subagent(index, children, spawn, child, listed, taken_back, visited);
            events = events::merge(events, stream);
        }
        let inherited = inherited(index, children, session, &mapped.rolled_back);
        let above = above(children, inherited.iter().map(|(child, _)| *child));
        let gone = Self::taken_back(index, &above);
        // Reading the Fork from its fork point leaves out all that it inherited.
        let end = session.meta.fork_end.filter(|_| !inherited.is_empty());
        let fork_point =
            end.and_then(|end| rollout::fork_point(&session.records, &session.meta.id, end));
        for (child, spawn) in inherited {
            let taken_back = gone.contains(&child.id);
            // Another session returns what is listed.
            if (index.sessions.contains_key(&child.id) && !taken_back)
                || !visited.insert(child.id.clone())
            {
                continue;
            }
            let stream = Self::subagent(index, children, spawn, child, false, taken_back, visited);
            let own = events
                .iter()
                .position(|event| fork_point.is_some() && event.event.anchor == fork_point)
                .unwrap_or(events.len());
            let own = events.split_off(own);
            events = events::merge(events, stream);
            events.extend(own);
        }
        events
    }

    /// The events that a Subagent adds to those of the session that started it.
    fn subagent(
        index: &Index,
        children: &Children,
        spawn: Option<events::Spawn>,
        child: &Child,
        listed: bool,
        taken_back: bool,
        visited: &mut BTreeSet<String>,
    ) -> Vec<SessionEvent> {
        // A Subagent that can't be read doesn't hide its parent; discovery flags it.
        let Some(Ok(subagent)) = index.file(&child.id).map(|file| index.load(file)) else {
            return Vec::new();
        };
        let conversation = if listed {
            // Only for the task it was given.
            events::map(&subagent.records).events
        } else {
            Self::tree(index, children, &subagent, taken_back, visited)
        };
        events::subagent(spawn, &subagent, conversation, listed)
    }

    /// The Subagents that a rollback or revert took back, with those under them.
    fn taken_back(index: &Index, children: &Children) -> BTreeSet<String> {
        let mut found = Vec::new();
        for (parent, started) in children {
            // What can't be read takes nothing back.
            let Some(Ok(parent)) = index.file(parent).map(|file| index.load(file)) else {
                continue;
            };
            let rolled_back = events::map(&parent.records).rolled_back;
            let gone = started
                .iter()
                .filter(|child| matches!(start(&parent, &rolled_back, child), Start::Discarded));
            found.extend(gone.map(|child| child.id.clone()));
        }
        let mut taken = BTreeSet::new();
        while let Some(id) = found.pop() {
            if !taken.contains(&id) {
                let under = children.get(&id).into_iter().flatten();
                found.extend(under.map(|child| child.id.clone()));
                taken.insert(id);
            }
        }
        taken
    }

    /// What Migration learns about the session whose current rollout is `file`.
    fn describe(&self, index: &Index, file: &RolloutFile) -> DiscoveredSession {
        let mut session = DiscoveredSession::new(NativeSessionId::new(&file.session_id));
        session.being_written = store::is_being_written(&self.home, &file.session_id);
        let meta = match index.meta(file) {
            Ok(meta) => meta,
            Err(err) => {
                session.flagged = Some(flag(err));
                return session;
            }
        };
        session.cwd = meta.cwd.clone();
        session.created_at = meta.created_at;
        session.parent = meta.parent.as_ref().map(|parent| ParentLink {
            session_id: NativeSessionId::new(parent),
            subagent: Some(SubagentScope::new(&file.session_id)),
        });
        session.fork = meta.forked_from.as_ref().map(|from| ForkOrigin {
            session_id: NativeSessionId::new(from),
            at: None,
        });
        match index.history(file) {
            Ok((meta, records, _)) => {
                // The fork's own history names the rollouts it kept, which its parent may
                // have since left by a revert.
                if let (Some(fork), Some(end)) = (&mut session.fork, meta.fork_end) {
                    fork.at = rollout::fork_point(&records, &meta.id, end);
                }
                let own = records.iter().filter(|r| r.ordinal >= meta.own_from());
                session.updated_at = own.filter_map(|record| record.timestamp).max();
            }
            Err(err) => session.flagged = Some(flag(err)),
        }
        session
    }
}

/// What the records of `session` say about the start of the Subagent `child`, which goes with
/// the Turn that started it. A revert leaves the discarded records in an earlier rollout, and
/// for a child nobody names, the time the discarded Turn covered.
fn start(session: &Rollout, rolled_back: &[Range<usize>], child: &Child) -> Start {
    let discarded = |time| session.discarded(time, rolled_back);
    match events::spawn(&session.records, &child.id) {
        Some(spawn)
            if rolled_back
                .iter()
                .any(|turns| turns.contains(&spawn.record)) =>
        {
            Start::Discarded
        }
        Some(spawn) => Start::Told(spawn),
        None if session.dropped_spawns.contains(&child.id)
            || child.created_at.is_some_and(discarded) =>
        {
            Start::Discarded
        }
        None => Start::Untold,
    }
}

/// The Subagents whose start is in what a Fork inherited, with the call that started each where
/// the records tell it.
fn inherited<'a>(
    index: &Index,
    children: &'a Children,
    fork: &Rollout,
    rolled_back: &[Range<usize>],
) -> Vec<(&'a Child, Option<events::Spawn>)> {
    let until = fork.inherited_until();
    let mut found = Vec::new();
    let mut origins = BTreeSet::new();
    let mut origin = fork.meta.forked_from.clone();
    while let Some(id) = origin {
        for child in children.get(&id).into_iter().flatten() {
            match start(fork, rolled_back, child) {
                Start::Told(spawn) => found.push((child, Some(spawn))),
                Start::Untold if child.created_at.is_some() && child.created_at <= until => {
                    found.push((child, None));
                }
                Start::Untold | Start::Discarded => {}
            }
        }
        // The original can be a Fork too. What it doesn't show of the session it was forked
        // from, as a Subagent doesn't, the fork didn't inherit.
        let meta = index.file(&id).and_then(|file| index.meta(file).ok());
        origins.insert(id);
        origin = meta
            .filter(|meta| meta.own_from() == 0)
            .and_then(|meta| meta.forked_from)
            .filter(|next| !origins.contains(next));
    }
    found
}

/// The part of `children` that leads to `wanted`, which is enough to tell whether they were
/// taken back without reading every session.
fn above<'a>(children: &'a Children, wanted: impl Iterator<Item = &'a Child>) -> Children {
    let mut above = Children::new();
    let mut seen = BTreeSet::new();
    for child in wanted {
        let mut id = &child.id;
        while seen.insert(id)
            && let Some((parent, child)) = children.iter().find_map(|(parent, started)| {
                Some((parent, started.iter().find(|child| child.id == *id)?))
            })
        {
            above.entry(parent.clone()).or_default().push(child.clone());
            id = parent;
        }
    }
    above
}

fn flag(err: ReaderError) -> FlagReason {
    match err {
        ReaderError::Flagged(reason) => reason,
        err => FlagReason::Undecodable {
            detail: err.to_string(),
        },
    }
}

impl SessionReader for CodexReader {
    fn read(
        &self,
        session: &NativeSessionId,
        after: Option<&Anchor>,
    ) -> Result<Vec<SessionEvent>, ReaderError> {
        let index = Index::scan(&self.home)?;
        let file = index
            .sessions
            .get(session.as_str())
            .ok_or_else(|| ReaderError::SessionNotFound(session.clone()))?;
        let rollout = index.load(file)?;
        let children = self.children(&index);
        let mut visited = BTreeSet::from([rollout.meta.id.clone()]);
        let mut events = Self::tree(&index, &children, &rollout, false, &mut visited);
        if rollout.meta.parent.is_some() {
            events = events::scoped(events, &SubagentScope::new(&rollout.meta.id));
        }
        if let Some(anchor) = after {
            // Several events share a record's anchor, so the last of them counts.
            let last = events
                .iter()
                .rposition(|event| event.event.anchor.as_ref() == Some(anchor))
                .filter(|_| anchor.kind == AnchorKind::CodexOrdinal);
            match last {
                Some(last) => drop(events.drain(..=last)),
                // Everything an attached fork holds comes after its fork point.
                None if rollout.hidden_fork_point.as_ref() == Some(anchor) => {}
                None => return Err(ReaderError::AnchorNotFound(anchor.clone())),
            }
        }
        Ok(events)
    }

    fn discover(&self) -> Result<Vec<DiscoveredSession>, ReaderError> {
        let index = Index::scan(&self.home)?;
        let titles = store::titles(&self.home)?;
        let taken_back = Self::taken_back(&index, &self.children(&index));
        Ok(index
            .sessions
            .values()
            .filter(|file| !taken_back.contains(&file.session_id))
            .map(|file| {
                let mut session = self.describe(&index, file);
                session.title = titles.get(&file.session_id).cloned();
                session
            })
            .collect())
    }
}

/// An error reading `path`, whose content may be what is wrong.
fn read_error(path: &Path, source: std::io::Error) -> ReaderError {
    if source.kind() == std::io::ErrorKind::InvalidData {
        ReaderError::Flagged(FlagReason::Undecodable {
            detail: source.to_string(),
        })
    } else {
        ReaderError::Io {
            path: path.to_path_buf(),
            source,
        }
    }
}
