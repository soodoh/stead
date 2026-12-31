//! Where a session was forked from another, as a place in the Thread log.

use std::collections::{HashMap, HashSet};

use stead_harness::{Anchor, AnchorKind, NativeSessionId};
use stead_protocol::thread_log::{ItemId, ThreadId};

use super::super::discovery::beside;
use super::super::sources::Reader;
use super::{Migrator, reader_events};
use crate::database::migration::SessionKey;
use crate::database::thread_log;

/// Whether a new Thread is a Fork.
pub(super) enum Forked {
    No,
    /// It is, of a session that isn't in a Thread yet.
    NotYet,
    Yes(ForkPoint),
}

/// Where a Fork left its parent.
pub(super) struct ForkPoint {
    pub(super) parent_thread_id: ThreadId,
    pub(super) parent_item_id: ItemId,
    pub(super) parent_session_id: NativeSessionId,
    /// The last record of the Fork's own session that it has from its parent.
    pub(super) at: Anchor,
}

impl Migrator<'_> {
    /// The sessions that a Thread's first session can have been forked from.
    pub(super) fn fork_parents(
        &self,
        sessions: &[SessionKey],
        t3: Option<usize>,
    ) -> Vec<SessionKey> {
        let Some(first) = sessions.first() else {
            return Vec::new();
        };
        let Some(found) = self.discovery.found.get(first) else {
            return Vec::new();
        };
        if let Some(fork) = &found.session.fork {
            return vec![beside(first, &fork.session_id)];
        }
        // T3 only names the thread. The fork can be from any session in it, and most likely from
        // the last.
        let parent = t3.and_then(|t3| self.t3_thread(t3).forked_from.as_ref());
        let units = self.discovery.units.iter();
        let mut of_parent = units.filter(|unit| {
            let thread = unit.t3.map(|t3| &self.t3_thread(t3).id);
            thread.is_some() && thread == parent
        });
        let sessions = of_parent.next().map(|unit| &unit.sessions[..]);
        let sessions = sessions.unwrap_or_default().iter().rev();
        let is_same_harness = |key: &&SessionKey| key.0 == first.0 && *key != first;
        sessions.filter(is_same_harness).cloned().collect()
    }

    /// Finds where a new Thread's first session was forked from another. Only the ids that a
    /// Harness recorded say so, never what was said.
    pub(super) fn forked(&self, key: &SessionKey, t3: Option<usize>) -> rusqlite::Result<Forked> {
        let mut has_to_wait = false;
        for parent in self.fork_parents(std::slice::from_ref(key), t3) {
            if !self.attached.contains_key(&parent) {
                has_to_wait |= self.postponed.contains(&parent);
                continue;
            }
            let Some((at, in_parent)) = self.fork_anchors(key, &parent) else {
                continue;
            };
            if let Some((parent_thread_id, parent_item_id)) = self.item_at(&parent, in_parent)? {
                return Ok(Forked::Yes(ForkPoint {
                    parent_thread_id,
                    parent_item_id,
                    parent_session_id: parent.1,
                    at,
                }));
            }
        }
        Ok(if has_to_wait {
            Forked::NotYet
        } else {
            Forked::No
        })
    }

    /// The last record that a session has from its `parent`: its id in the session, and in the
    /// parent.
    fn fork_anchors(&self, key: &SessionKey, parent: &SessionKey) -> Option<(Anchor, Anchor)> {
        let found = &self.discovery.found[key];
        let recorded = found.session.fork.as_ref().map(|fork| fork.at.clone());
        let Reader::Claude(reader) = &self.sources[found.source].reader else {
            let at = recorded??;
            return Some((at.clone(), at));
        };
        // A fork made with `--fork-session` records nothing, but keeps the ids of what it copied.
        // One made by the Agent SDK has ids of its own.
        let copied = reader.fork_anchor_map(&parent.1, &key.1).ok()?;
        let at = match recorded {
            Some(at) => at?,
            None => {
                let ids: HashSet<&Anchor> = copied.values().collect();
                let events = reader_events(&self.sources[found.source], &key.1)?;
                let mut anchors = events.into_iter().rev().filter_map(|it| it.event.anchor);
                anchors
                    .find(|anchor| anchor.kind == AnchorKind::ClaudeUuid && ids.contains(anchor))?
            }
        };
        let in_parent = copied.iter().find(|(_, copy)| **copy == at);
        let in_parent = in_parent.map_or_else(|| at.clone(), |(original, _)| original.clone());
        Some((at, in_parent))
    }

    /// The item of the Thread log for a session's record `at`, or for the last one before it that
    /// has an item. One that the session has from its own parent is in the Thread of that.
    fn item_at(
        &self,
        key: &SessionKey,
        at: Anchor,
    ) -> rusqlite::Result<Option<(ThreadId, ItemId)>> {
        let (mut key, mut at) = (key.clone(), at);
        let mut seen = HashSet::new();
        while seen.insert(key.clone())
            && let Some(attached) = self.attached.get(&key)
        {
            // The parent's file can be gone, while its Thread is still there.
            let found = self.discovery.found.get(&key);
            let events = found.and_then(|it| reader_events(&self.sources[it.source], &key.1));
            let anchors: Vec<Anchor> = match events {
                Some(events) => {
                    let unscoped = events.into_iter().filter(|it| it.event.scope.is_none());
                    let mut anchors: Vec<Anchor> =
                        unscoped.filter_map(|it| it.event.anchor).collect();
                    let Some(last) = anchors.iter().rposition(|anchor| *anchor == at) else {
                        return Ok(None);
                    };
                    anchors.truncate(last + 1);
                    anchors
                }
                None => vec![at.clone()],
            };
            let thread = &attached.thread_id;
            if self.dry_run && self.new_threads.contains(thread) {
                // Nobody sees this item, which has no log to be in.
                return Ok(Some((thread.clone(), ItemId::new(""))));
            }
            let database = &self.ctx.database;
            let log = database.read(|connection| thread_log::snapshot(connection, thread))?;
            let items = log.iter().flat_map(|(_, items)| items.as_slice());
            let of_session: HashMap<&str, &ItemId> = items
                .filter(|item| {
                    item.session_index == attached.session_index
                        && item.scope.is_none()
                        && item.rewound_by.is_none()
                })
                .filter_map(|item| Some((item.anchor.as_ref()?.as_str(), &item.id)))
                .collect();
            let mut known = anchors
                .iter()
                .rev()
                .filter_map(|anchor| of_session.get(anchor.value.as_str()));
            if let Some(&item) = known.next() {
                return Ok(Some((thread.clone(), item.clone())));
            }
            let Some(found) = found else {
                return Ok(None);
            };
            let Some(fork) = &found.session.fork else {
                return Ok(None);
            };
            let parent = beside(&key, &fork.session_id);
            if let Reader::Claude(reader) = &self.sources[found.source].reader
                && let Ok(copied) = reader.fork_anchor_map(&parent.1, &key.1)
                && let Some((original, _)) = copied.iter().find(|(_, copy)| **copy == at)
            {
                at = original.clone();
            }
            key = parent;
        }
        Ok(None)
    }
}
