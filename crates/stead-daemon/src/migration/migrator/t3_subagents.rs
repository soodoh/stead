//! The sessions that no Harness links to a parent, but that T3 Code ran as a Subagent's.

use std::collections::{BTreeSet, HashSet};

use stead_harness::SubagentScope;
use stead_protocol::thread_log::ThreadId;

use super::super::events::{introduced, within};
use super::super::sources::{harness_id, was_read};
use super::{
    CHANGED_MEANWHILE, Migrator, Nested, add_entries, add_subagents, finish, is_seen, last_anchor,
    records,
};
use crate::database::migration::{self as db_migration, SessionKey, Subagent};
use crate::mapper::MappingState;
use crate::threads::index;

/// Where a T3 Subagent thread belongs.
enum Parent {
    /// The T3 thread above it is no Thread here.
    Gone,
    /// One that it is nested in has to come first.
    NotYet,
    In {
        thread_id: ThreadId,
        /// If others that only T3 knows are between the two, the topmost of those, whose mapper's
        /// state they all share, and the scope of the one that started it.
        nested: Option<(SessionKey, SubagentScope)>,
    },
}

impl Migrator<'_> {
    /// Brings a session that only T3 knows as a Subagent's into the Thread of the one that started
    /// it, or adds what is new in it. An earlier run knows where one is that it brought in, so that
    /// T3 needn't tell again.
    pub(super) fn migrate_t3_subagent(
        &mut self,
        t3: Option<usize>,
        key: &SessionKey,
    ) -> rusqlite::Result<()> {
        // It got a Thread before T3 told what it is.
        if let Some(attached) = self.attached.get(key).cloned() {
            return self.catch_up(key, &attached);
        }
        let Some(found) = self.discovery.found.get(key) else {
            return Ok(());
        };
        if found.session.flagged.is_some() {
            return Ok(());
        }
        let known = self.subagents.get(key).cloned();
        let (thread_id, owner, above) = match (&known, t3) {
            (Some(known), _) => {
                let owner = self.state_owner(key, known);
                (known.thread_id.clone(), owner, None)
            }
            (None, Some(t3)) => match self.t3_parent(t3) {
                Parent::In { thread_id, nested } => {
                    let (owner, above) = nested.unzip();
                    (thread_id, owner.unwrap_or_else(|| key.clone()), above)
                }
                Parent::NotYet => {
                    self.postpone(key, "the Subagent that started it has to come first");
                    return Ok(());
                }
                Parent::Gone => {
                    self.postpone(key, "the T3 thread that started it is no Thread here");
                    return Ok(());
                }
            },
            (None, None) => return Ok(()),
        };
        if !self.can_grow(&thread_id)? {
            if known.is_none() {
                self.skip(
                    key,
                    "the T3 thread that started it has gone on in Steady since",
                );
            }
            return Ok(());
        }
        if self.waits_for_writer(key) {
            return Ok(());
        }
        let of_owner = self.subagents.get(&owner).cloned();
        let session_index = match &of_owner {
            Some(owner) => owner.session_index,
            None => self.current_index(&thread_id)?,
        };
        let place = (thread_id, session_index);
        let mapping = of_owner.as_ref().and_then(|owner| owner.mapping.clone());
        let mapping = mapping.unwrap_or_else(|| MappingState::new(session_index));
        let scope = SubagentScope::new(key.1.as_str());
        let after = known.as_ref().and_then(|known| known.last_anchor.clone());
        let in_log = || {
            let mut scopes = mapping.subagent_scopes();
            match scopes.find(|(_, known)| **known == scope) {
                Some((id, _)) => self.anchors_in_log(&place, Some(id)),
                None => Ok(BTreeSet::new()),
            }
        };
        let events = match self.read(key, after.as_ref(), in_log)? {
            Ok(events) => events,
            Err(error) => {
                self.unreadable(key, &error);
                return Ok(());
            }
        };
        let last_anchor = last_anchor(&events).or(after);
        let mut events = within(&scope, events);
        let mut nested = Nested::default();
        let place_of_known = known.is_some().then_some(&place);
        self.nest(
            key,
            &mut events,
            &mapping,
            place_of_known,
            Some(&scope),
            &mut nested,
        )?;
        if events.is_empty() {
            return Ok(());
        }
        let start = self.session(key).created_at;
        if !mapping.has_subagent(&scope) {
            let title = t3.map(|t3| self.t3_thread(t3).title.clone());
            let title = title.as_deref().unwrap_or("Subagent");
            events = introduced(&scope, events, title, above.as_ref());
        }
        let batch = self.map(events, start, mapping, last_anchor, nested.read)?;
        let appended = if self.new_threads.contains(&place.0) {
            0
        } else {
            records(&batch.entries)
        };
        let mapping = Some(batch.mapping);
        let mut read = vec![(
            key.clone(),
            Subagent {
                thread_id: place.0.clone(),
                session_index,
                last_anchor: batch.last_anchor,
                mapping: mapping.clone().filter(|_| owner == *key),
            },
        )];
        if let Some(of_owner) = of_owner.filter(|_| owner != *key) {
            read.push((
                owner,
                Subagent {
                    mapping,
                    ..of_owner
                },
            ));
        }
        if self.dry_run {
            self.source(key).report.records_appended += appended;
            self.subagents.extend(read);
            return Ok(());
        }
        let profiles = self.ctx.profiles.current();
        let now = self.now;
        let written = read.clone();
        let is_written = self.ctx.database.write(move |tx| {
            let thread_id = &place.0;
            if !db_migration::can_grow(tx, thread_id)? {
                return Ok(false);
            }
            let was_seen = is_seen(tx, thread_id)?;
            add_entries(tx, thread_id, batch.entries)?;
            for (key, subagent) in &written {
                db_migration::set_subagent(tx, key, subagent)?;
            }
            add_subagents(tx, &place, &batch.subagents)?;
            finish(tx, thread_id, None, was_seen)?;
            index::publish(tx, thread_id, &profiles, now)?;
            Ok(true)
        })?;
        if is_written {
            self.source(key).report.records_appended += appended;
            self.subagents.extend(read);
        } else {
            self.postpone(key, CHANGED_MEANWHILE);
        }
        Ok(())
    }

    /// The Subagent whose row has the mapper's state for `key`: itself, or the topmost of those it
    /// is nested in.
    fn state_owner(&self, key: &SessionKey, known: &Subagent) -> SessionKey {
        let scope = SubagentScope::new(key.1.as_str());
        let owns = |other: &Subagent| {
            other.thread_id == known.thread_id
                && other
                    .mapping
                    .as_ref()
                    .is_some_and(|mapping| mapping.has_subagent(&scope))
        };
        let mut others = self.subagents.iter();
        let owner = others.find(|(_, other)| owns(other));
        owner.map_or_else(|| key.clone(), |(owner, _)| owner.clone())
    }

    fn t3_parent(&self, t3: usize) -> Parent {
        let Some(overlay) = &self.overlay else {
            return Parent::Gone;
        };
        let threads = &overlay.threads;
        // One that its Harness links to a parent is in the state of the Thread's session.
        let is_t3s = |key: &SessionKey| {
            let found = self.discovery.found.get(key);
            !found.is_some_and(|found| found.session.parent.is_some())
        };
        let (mut at, mut seen) = (t3, HashSet::new());
        let mut between = Vec::new();
        while let Some(parent) = &threads[at].subagent_of {
            let parent = threads.iter().position(|thread| thread.id == *parent);
            let (true, Some(parent)) = (seen.insert(at), parent) else {
                return Parent::Gone;
            };
            at = parent;
            if threads[at].subagent_of.is_some() {
                let above: Vec<(SessionKey, &str)> = threads[at]
                    .sessions
                    .iter()
                    .filter_map(|session| {
                        let harness = harness_id(session.harness?);
                        let key = (harness.to_owned(), session.native_id.clone());
                        is_t3s(&key).then_some((key, session.instance.as_str()))
                    })
                    .collect();
                // A run that didn't read its home can't tell whether it is still to come.
                let is_unread = |(key, instance): &(SessionKey, &str)| {
                    !was_read(&self.sources, &key.0, instance)
                        && !self.subagents.contains_key(key)
                        && !self.attached.contains_key(key)
                };
                let has_to_wait = |session: &(SessionKey, &str)| {
                    self.postponed.contains(&session.0) || is_unread(session)
                };
                if above.iter().any(has_to_wait) {
                    return Parent::NotYet;
                }
                let mut above = above.into_iter().map(|(key, _)| key);
                between.extend(above.find(|key| self.subagents.contains_key(key)));
            }
        }
        let Some(thread_id) = self.thread_of_t3.get(&at).cloned() else {
            return Parent::Gone;
        };
        let started_by = between
            .first()
            .map(|key| SubagentScope::new(key.1.as_str()));
        Parent::In {
            thread_id,
            nested: between.pop().zip(started_by),
        }
    }
}
