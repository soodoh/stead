//! Where a session was forked from another, as a place in the Thread log.

use std::collections::HashSet;

use stead_harness::{Anchor, AnchorKind, EventKind, NativeSessionId, SessionEvent};
use stead_protocol::thread_log::{ItemId, ThreadId};

use super::super::discovery::beside;
use super::super::sources::Reader;
use super::{Migrator, reader_events};
use crate::database::migration::SessionKey;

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

/// A session's own fork: the session it is from, and the last record that it has from there.
struct Origin {
    parent: SessionKey,
    /// The record's id in the session.
    at: Anchor,
    /// Its id in the parent.
    in_parent: Anchor,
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
            // Also one with a Thread can have records that the Thread still lacks.
            if self.postponed.contains(&parent) {
                has_to_wait = true;
                continue;
            }
            if !self.attached.contains_key(&parent) {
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
        // Without the parent's file, only what the fork recorded itself says which id is which.
        let copied = reader.fork_anchor_map(&parent.1, &key.1);
        if let Some(recorded) = recorded {
            // It is named as in the parent. The Agent SDK gives copies ids of their own.
            let in_parent = recorded?;
            let at = copied
                .ok()
                .and_then(|copied| copied.get(&in_parent).cloned());
            return Some((at.unwrap_or_else(|| in_parent.clone()), in_parent));
        }
        // A fork made with `--fork-session` records nothing, but keeps the ids of what it copied.
        let ids: HashSet<Anchor> = copied.ok()?.into_values().collect();
        let events = reader_events(&self.sources[found.source], &key.1)?;
        let mut anchors = events.into_iter().rev().filter_map(|it| it.event.anchor);
        let at = anchors.find(|anchor| ids.contains(anchor))?;
        Some((at.clone(), at))
    }

    /// Where `key` was forked itself, if that is known.
    fn origin(&self, key: &SessionKey) -> Option<Origin> {
        let unit = self.discovery.unit_of.get(key);
        let unit = unit.map(|&unit| &self.discovery.units[unit]);
        // T3's fork counts for the first session of its thread.
        let t3 = unit.filter(|unit| unit.sessions.first() == Some(key));
        let parents = self.fork_parents(std::slice::from_ref(key), t3.and_then(|unit| unit.t3));
        parents.into_iter().find_map(|parent| {
            let (at, in_parent) = self.fork_anchors(key, &parent)?;
            Some(Origin {
                parent,
                at,
                in_parent,
            })
        })
    }

    /// What `at`, a record that `key` has from the parent it was forked from, is called there.
    fn name_in_parent(&self, key: &SessionKey, parent: &SessionKey, at: &Anchor) -> Anchor {
        let source = &self.sources[self.discovery.found[key].source];
        let original = match &source.reader {
            Reader::Claude(reader) => {
                let copied = reader
                    .fork_anchor_map(&parent.1, &key.1)
                    .unwrap_or_default();
                let mut copied = copied.into_iter();
                copied.find_map(|(original, copy)| (copy == *at).then_some(original))
            }
            Reader::Other(_) => None,
        };
        original.unwrap_or_else(|| at.clone())
    }

    /// The item of the Thread log for a session's record `at`, or for the last one before it that
    /// has an item. One that the session has from its own parent is in the Thread of that. It is
    /// `None` where the log lacks what was said up to there, so that nobody takes the Fork for one
    /// that has it all.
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
            let thread = &attached.thread_id;
            let items = self.items_by_anchor(&(thread.clone(), attached.session_index))?;
            let item_of = |anchor: &Anchor| {
                let item = items.get(&anchor.value)?;
                Some((thread.clone(), item.clone()))
            };
            let found = self.discovery.found.get(&key);
            let events = found.and_then(|it| reader_events(&self.sources[it.source], &key.1));
            let events = events.unwrap_or_default();
            let is_at = |event: &SessionEvent| event.event.anchor.as_ref() == Some(&at);
            let mut last = events.iter().rposition(is_at);
            if last.is_none() {
                // The parent's file can be gone, or have lost the record since.
                if let Some(item) = item_of(&at) {
                    return Ok(Some(item));
                }
                last = last_step_by(&events, &at);
            }
            let Some(last) = last else {
                return Ok(None);
            };
            let origin = self.origin(&key);
            let inherited = origin.as_ref().and_then(|origin| {
                let is_origin =
                    |event: &SessionEvent| event.event.anchor.as_ref() == Some(&origin.at);
                let last = events.iter().rposition(is_origin);
                last.or_else(|| last_step_by(&events, &origin.at))
            });
            let is_inherited = |place| inherited.is_some_and(|inherited| place <= inherited);
            for (place, event) in events[..=last].iter().enumerate().rev() {
                let (None, Some(anchor)) = (&event.event.scope, &event.event.anchor) else {
                    continue;
                };
                if let Some(item) = item_of(anchor) {
                    return Ok(Some(item));
                }
                if is_said(&event.event.kind) {
                    if is_inherited(place) {
                        break;
                    }
                    return Ok(None);
                }
            }
            let Some(origin) = origin else {
                return Ok(None);
            };
            at = if is_inherited(last) {
                self.name_in_parent(&key, &origin.parent, &at)
            } else {
                origin.in_parent
            };
            key = origin.parent;
        }
        Ok(None)
    }
}

/// The last event at or before the agy step that `at` names. Agy numbers steps that its transcript
/// has no record of.
fn last_step_by(events: &[SessionEvent], at: &Anchor) -> Option<usize> {
    let step = |anchor: &Anchor| match anchor.kind {
        AnchorKind::AgyStepIndex => anchor.value.parse::<u64>().ok(),
        _ => None,
    };
    let at = step(at)?;
    events.iter().rposition(|event| {
        let anchor = event.event.anchor.as_ref();
        anchor.and_then(step).is_some_and(|step| step <= at)
    })
}

/// Whether an event adds something to the conversation, which always gets an item of its own.
fn is_said(kind: &EventKind) -> bool {
    matches!(
        kind,
        EventKind::UserMessage { .. }
            | EventKind::AssistantMessageStarted { .. }
            | EventKind::ReasoningStarted { .. }
            | EventKind::ToolCallStarted { .. }
    )
}
