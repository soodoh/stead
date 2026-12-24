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
//! tell what an older Subagent copied from its parent, and for archived Subagents.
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
//! back includes the Subagents started in it, which are neither told nor listed.
//!
//! A Turn that Codex never ended, as when its process died, ends as interrupted when the next
//! one starts.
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

    /// The sessions that each session started as Subagents, oldest first.
    fn children(&self, index: &Index) -> BTreeMap<String, Vec<String>> {
        // A poisoned cache is only stale, which its sizes and times catch.
        let mut cache = self
            .parents
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut children: BTreeMap<String, Vec<&RolloutFile>> = BTreeMap::new();
        for file in index.sessions.values().chain(index.archived.values()) {
            let metadata = std::fs::metadata(&file.path).ok();
            let len = metadata.as_ref().map_or(0, std::fs::Metadata::len);
            let modified = metadata.and_then(|metadata| metadata.modified().ok());
            let parent = match cache.get(&file.path) {
                Some(known) if known.len == len && known.modified == modified => {
                    known.parent.clone()
                }
                _ => {
                    // A file that can't be read is nobody's Subagent; discovery flags it.
                    let parent = rollout::meta(file).ok().and_then(|meta| meta.parent);
                    let known = CachedParent {
                        len,
                        modified,
                        parent: parent.clone(),
                    };
                    cache.insert(file.path.clone(), known);
                    parent
                }
            };
            if let Some(parent) = parent {
                children.entry(parent).or_default().push(file);
            }
        }
        children
            .into_iter()
            .map(|(parent, mut files)| {
                files.sort_by(|a, b| (&a.stamp, &a.session_id).cmp(&(&b.stamp, &b.session_id)));
                let ids = files.iter().map(|file| file.session_id.clone()).collect();
                (parent, ids)
            })
            .collect()
    }

    /// The events of a session and of the Subagents it started, in the order they happened. A
    /// listed Subagent only starts and finishes here; an archived one's conversation is here.
    fn tree(
        &self,
        index: &Index,
        children: &BTreeMap<String, Vec<String>>,
        session: &Rollout,
        visited: &mut BTreeSet<String>,
    ) -> Vec<SessionEvent> {
        let mapped = events::map(&session.records);
        let mut events = mapped.events;
        for child in children.get(&session.meta.id).into_iter().flatten() {
            // Guards against files that name each other as parents.
            if !visited.insert(child.clone()) {
                continue;
            }
            let Some(spawn) = kept_spawn(session, &mapped.rolled_back, child) else {
                continue;
            };
            // A Subagent that can't be read doesn't hide its parent; discovery flags it.
            let Some(Ok(subagent)) = index.file(child).map(|file| index.load(file)) else {
                continue;
            };
            let listed = index.sessions.contains_key(child);
            let conversation = if listed {
                // Only for the task it was given.
                events::map(&subagent.records).events
            } else {
                self.tree(index, children, &subagent, visited)
            };
            let stream = events::subagent(spawn, &subagent, conversation, listed);
            events = events::merge(events, stream);
        }
        events
    }

    /// The Subagents that a rollback or revert took back, with those under them.
    fn taken_back(
        &self,
        index: &Index,
        children: &BTreeMap<String, Vec<String>>,
    ) -> BTreeSet<String> {
        let mut found = Vec::new();
        for (parent, started) in children {
            // What can't be read takes nothing back.
            let Some(Ok(parent)) = index.file(parent).map(|file| index.load(file)) else {
                continue;
            };
            let rolled_back = events::map(&parent.records).rolled_back;
            let gone = started
                .iter()
                .filter(|child| kept_spawn(&parent, &rolled_back, child).is_none());
            found.extend(gone.cloned());
        }
        let mut taken = BTreeSet::new();
        while let Some(id) = found.pop() {
            if !taken.contains(&id) {
                found.extend(children.get(&id).into_iter().flatten().cloned());
                taken.insert(id);
            }
        }
        taken
    }

    /// What Migration learns about the session whose current rollout is `file`.
    fn describe(&self, index: &Index, file: &RolloutFile) -> DiscoveredSession {
        let mut session = DiscoveredSession::new(NativeSessionId::new(&file.session_id));
        session.being_written = store::is_being_written(&self.home, &file.session_id);
        let meta = match rollout::meta(file) {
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
            Ok((meta, records)) => {
                // The fork's own history names the rollouts it kept, which its parent may
                // have since left by a revert.
                if let (Some(fork), Some(end)) = (&mut session.fork, meta.fork_end) {
                    fork.at = rollout::fork_point(&records, end);
                }
                let own = records.iter().filter(|r| r.ordinal >= meta.own_from());
                session.updated_at = own.filter_map(|record| record.timestamp).max();
            }
            Err(err) => session.flagged = Some(flag(err)),
        }
        session
    }
}

/// The call that started the Subagent `child`, where `parent` says, or `None` when a rollback
/// or revert took the Subagent back.
fn kept_spawn(
    parent: &Rollout,
    rolled_back: &[Range<u64>],
    child: &str,
) -> Option<Option<events::Spawn>> {
    // A Subagent goes with the Turn that started it. A revert leaves no record of that Turn,
    // so a reverted session keeps only the Subagents its records name.
    let spawn = events::spawn(&parent.records, child);
    let taken = match &spawn {
        Some(spawn) => rolled_back
            .iter()
            .any(|turns| turns.contains(&spawn.ordinal)),
        None => parent.reverted,
    };
    (!taken).then_some(spawn)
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
        let mut events = self.tree(&index, &children, &rollout, &mut visited);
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
        let taken_back = self.taken_back(&index, &self.children(&index));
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
