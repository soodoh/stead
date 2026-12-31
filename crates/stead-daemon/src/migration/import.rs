//! Makes the Threads of the sessions that are in none, and adds what is new to the Threads that an
//! earlier run made.

use std::collections::{BTreeSet, HashMap, HashSet};
use std::path::Path;

use stead_harness::{
    Anchor, AnchorKind, DiscoveredSession, NativeSessionId, ReaderError, SessionEvent,
    SubagentScope,
};
use stead_protocol::Timestamp;
use stead_protocol::migration::MigrationSource;
use stead_protocol::project::Project;
use stead_protocol::settings::{SettingsEdit, SettingsScope};
use stead_protocol::thread::{Thread, ThreadOptions, ThreadParent, ThreadState};
use stead_protocol::thread_log::{
    EntryBody, HandoffReason, Item, ItemId, ItemKind, Origin, SubagentId, ThreadId,
};

use super::discovery::{Discovery, Unit, beside, left_out};
use super::events::{fill_times, insert_subagent, introduced, scope_of, within};
use super::sources::{Reader, Source, SourceProfile, harness_id};
use crate::database::harness_sessions::{self, ReadSession, SessionStart};
use crate::database::links::{self, LinkedBy};
use crate::database::migration::{self as db_migration, Attached, SessionKey, Subagent};
use crate::database::thread_log::{self, NewEntry};
use crate::database::{WriteTx, threads as db_threads};
use crate::forge::Reference;
use crate::harnesses::{Ids, adapter};
use crate::mapper::{self, ExternalEntry, MappingState};
use crate::profile::Profiles;
use crate::projects::{self, ProjectContext};
use crate::t3_store::{Overlay, T3Thread};
use crate::threads::{NewThreadDefaults, for_new_thread, fresh_id, index};
use crate::titles::fallback_title;

/// The longest title taken from a Harness as it is, in characters. Some have the whole first
/// message as the title.
const MAX_HARNESS_TITLE_CHARS: usize = 120;

/// How often to try again to add a profile when `steady.toml` changes at the same moment.
const SETTINGS_ATTEMPTS: usize = 3;

/// One run.
pub(super) struct Importer<'a> {
    ctx: &'a ProjectContext,
    sources: Vec<Source>,
    overlay: Option<Overlay>,
    discovery: Discovery,
    attached: HashMap<SessionKey, Attached>,
    subagents: HashMap<SessionKey, Subagent>,
    /// The units that are done, or under way.
    begun: HashSet<usize>,
    /// The Thread that each of T3's threads came to, by its place among T3's.
    thread_of_t3: HashMap<usize, ThreadId>,
    /// The Threads that this run made.
    new_threads: HashSet<ThreadId>,
    /// The Project of each directory looked at, if it is in one.
    projects: HashMap<String, Option<Project>>,
    dry_run: bool,
    now: Timestamp,
}

/// What a session and its Subagents hold, for the Thread log.
struct Batch {
    entries: Vec<ExternalEntry>,
    mapping: MappingState,
    /// The last record of the session itself, if it has any.
    last_anchor: Option<Anchor>,
    subagents: Vec<ReadSubagent>,
}

/// A Subagent's session, and the last record that was read from it.
struct ReadSubagent {
    key: SessionKey,
    last_anchor: Option<Anchor>,
}

/// A place in the Thread log: a Thread and one of its Harness sessions.
type Place = (ThreadId, u32);

/// Whether a new Thread is a Fork.
enum Forked {
    No,
    /// It is, of a session that isn't imported yet.
    NotYet,
    Yes(ForkPoint),
}

/// Where a Fork left its parent.
struct ForkPoint {
    parent_thread_id: ThreadId,
    parent_item_id: ItemId,
    parent_session_id: NativeSessionId,
    /// The last record of the Fork's own session that it has from its parent.
    at: Anchor,
}

/// Where a new Thread works.
struct Workspace {
    cwd: String,
    project: Option<Project>,
    has_t3_worktree: bool,
}

impl<'a> Importer<'a> {
    #[expect(
        clippy::too_many_arguments,
        reason = "each is one of the things that a run starts from"
    )]
    pub(super) fn new(
        ctx: &'a ProjectContext,
        sources: Vec<Source>,
        overlay: Option<Overlay>,
        discovery: Discovery,
        attached: HashMap<SessionKey, Attached>,
        subagents: HashMap<SessionKey, Subagent>,
        dry_run: bool,
        now: Timestamp,
    ) -> Self {
        Self {
            ctx,
            sources,
            overlay,
            discovery,
            attached,
            subagents,
            begun: HashSet::new(),
            thread_of_t3: HashMap::new(),
            new_threads: HashSet::new(),
            projects: HashMap::new(),
            dry_run,
            now,
        }
    }

    /// Imports everything, and returns each source's report. It is `None` when Steady stops first.
    pub(super) fn run(mut self) -> rusqlite::Result<Option<Vec<MigrationSource>>> {
        for at in 0..self.discovery.units.len() {
            if self.ctx.clones.is_stopping() {
                return Ok(None);
            }
            self.import_unit(at)?;
        }
        for (t3, sessions) in std::mem::take(&mut self.discovery.t3_subagents) {
            if self.ctx.clones.is_stopping() {
                return Ok(None);
            }
            for key in sessions {
                self.import_t3_subagent(t3, &key)?;
            }
        }
        let reports = self.sources.into_iter().map(|source| source.report);
        Ok(Some(reports.collect()))
    }

    fn t3_thread(&self, at: usize) -> &T3Thread {
        let overlay = self.overlay.as_ref().expect("T3's threads are known");
        &overlay.threads[at]
    }

    fn source(&mut self, key: &SessionKey) -> &mut Source {
        &mut self.sources[self.discovery.found[key].source]
    }

    fn session(&self, key: &SessionKey) -> &DiscoveredSession {
        &self.discovery.found[key].session
    }

    fn skip(&mut self, key: &SessionKey, reason: impl Into<String>) {
        let skipped = left_out(key, reason);
        self.source(key).report.skipped.push(skipped);
    }

    /// Imports the sessions that make up one Thread, after those that it was forked from.
    fn import_unit(&mut self, at: usize) -> rusqlite::Result<()> {
        if !self.begun.insert(at) {
            return Ok(());
        }
        let Unit { sessions, t3 } = &self.discovery.units[at];
        let (sessions, t3) = (sessions.clone(), *t3);
        for parent in self.fork_parents(&sessions, t3) {
            if let Some(&parent) = self.discovery.unit_of.get(&parent) {
                self.import_unit(parent)?;
            }
        }
        let mut current: Option<ThreadId> = None;
        let mut is_waiting = false;
        for (place, key) in sessions.iter().enumerate() {
            if let Some(attached) = self.attached.get(key).cloned() {
                self.catch_up(key, &attached)?;
                current = Some(attached.thread_id);
                continue;
            }
            let Some(found) = self.discovery.found.get(key) else {
                continue;
            };
            // The sessions after one that has to wait do so too, or they would come before it.
            if found.session.flagged.is_some() || is_waiting {
                continue;
            }
            if self.discovery.is_being_written(key) {
                self.source(key).report.being_written += 1;
                is_waiting = true;
                continue;
            }
            let later = &sessions[place + 1..];
            let goes_on_in = match &current {
                Some(thread) if self.can_take(thread, later)? => Some(thread.clone()),
                _ => None,
            };
            match goes_on_in {
                Some(thread) => self.add_session(key, &thread)?,
                None => {
                    if let Some(thread) = self.create_thread(key, t3, place == 0)? {
                        current = Some(thread);
                    }
                }
            }
        }
        if let (Some(t3), Some(thread)) = (t3, current) {
            self.thread_of_t3.insert(t3, thread);
        }
        Ok(())
    }

    /// Whether a session can become the last one of `thread`, when the `later` ones aren't there
    /// already.
    fn can_take(&self, thread: &ThreadId, later: &[SessionKey]) -> rusqlite::Result<bool> {
        let is_in_thread = |key: &SessionKey| {
            let attached = self.attached.get(key);
            attached.is_some_and(|attached| attached.thread_id == *thread)
        };
        Ok(!later.iter().any(is_in_thread) && self.is_open(thread)?)
    }

    fn is_open(&self, thread: &ThreadId) -> rusqlite::Result<bool> {
        if self.new_threads.contains(thread) {
            return Ok(true);
        }
        let database = &self.ctx.database;
        database.read(|connection| db_migration::is_open(connection, thread))
    }

    /// The last of a Thread's sessions.
    fn current_index(&self, thread: &ThreadId) -> u32 {
        let of_thread = self.attached.values();
        let of_thread = of_thread.filter(|attached| attached.thread_id == *thread);
        let last = of_thread.map(|attached| attached.session_index).max();
        last.unwrap_or(0)
    }

    // Reading.

    /// The events of a session after `after`. When that record is gone, such as one that the user
    /// took back in the Harness, they are the ones after the last record that is still `known`.
    fn read(
        &self,
        key: &SessionKey,
        after: Option<&Anchor>,
        known: impl FnOnce() -> rusqlite::Result<BTreeSet<String>>,
    ) -> rusqlite::Result<Result<Vec<SessionEvent>, ReaderError>> {
        let reader = self.sources[self.discovery.found[key].source]
            .reader
            .sessions();
        let gone = match reader.read(&key.1, after) {
            Err(ReaderError::AnchorNotFound(gone)) => gone,
            read => return Ok(read),
        };
        let mut all = match reader.read(&key.1, None) {
            Ok(all) => all,
            Err(error) => return Ok(Err(error)),
        };
        let known = known()?;
        let is_known = |event: &SessionEvent| {
            let anchor = event.event.anchor.as_ref();
            anchor.is_some_and(|anchor| known.contains(&anchor.value))
        };
        Ok(match all.iter().rposition(is_known) {
            Some(last) => Ok(all.split_off(last + 1)),
            None => Err(ReaderError::AnchorNotFound(gone)),
        })
    }

    /// The anchors of what the Thread log has of a session, or of one of its Subagents.
    fn anchors_in_log(
        &self,
        (thread, session_index): &Place,
        scope: Option<&SubagentId>,
    ) -> rusqlite::Result<BTreeSet<String>> {
        let database = &self.ctx.database;
        let log = database.read(|connection| thread_log::snapshot(connection, thread))?;
        let items = log.iter().flat_map(|(_, items)| items.as_slice());
        let anchors = items
            .filter(|item| item.session_index == *session_index && item.scope.as_ref() == scope)
            .filter_map(|item| Some(item.anchor.as_ref()?.as_str().to_owned()));
        Ok(anchors.collect())
    }

    /// Puts what is new of the Subagents that `key` started among its `events`. `place` is where in
    /// the Thread log they are, unless the Thread is new.
    fn nest(
        &mut self,
        key: &SessionKey,
        events: &mut Vec<SessionEvent>,
        mapping: &MappingState,
        place: Option<&Place>,
        read: &mut Vec<ReadSubagent>,
    ) -> rusqlite::Result<()> {
        let children = self.discovery.children.get(key).cloned();
        for child in children.unwrap_or_default() {
            let session = self.session(&child);
            if session.flagged.is_some() || read.iter().any(|read| read.key == child) {
                continue;
            }
            let link = session.parent.as_ref().and_then(|it| it.subagent.clone());
            let description = session.title.clone();
            let known = self.subagents.get(&child).cloned();
            let after = match &known {
                Some(known) if place != Some(&(known.thread_id.clone(), known.session_index)) => {
                    continue;
                }
                Some(known) if known.last_anchor.is_none() => continue,
                Some(known) => known.last_anchor.clone(),
                None => None,
            };
            let in_log = || {
                let scope = |(_, scope): &(&SubagentId, &SubagentScope)| match &link {
                    Some(link) => *scope == link,
                    None => session.session_id.as_str().ends_with(scope.as_str()),
                };
                let id = mapping.subagent_scopes().find(scope).map(|(id, _)| id);
                match (id, place) {
                    (Some(id), Some(place)) => self.anchors_in_log(place, Some(id)),
                    _ => Ok(BTreeSet::new()),
                }
            };
            let of_child = match self.read(&child, after.as_ref(), in_log)? {
                Ok(events) => events,
                Err(error) => {
                    self.skip(&child, error.to_string());
                    continue;
                }
            };
            let last_anchor = last_anchor(&of_child).or(after);
            let scope = link.unwrap_or_else(|| scope_of(&of_child, child.1.as_str()));
            let mut of_child = within(&scope, of_child);
            read.push(ReadSubagent {
                key: child.clone(),
                last_anchor,
            });
            self.nest(&child, &mut of_child, mapping, place, read)?;
            let has_started = mapping.has_subagent(&scope);
            let description = description.unwrap_or_else(|| "Subagent".to_owned());
            insert_subagent(events, &scope, of_child, has_started, &description);
        }
        Ok(())
    }

    /// Reads a session and its Subagents after `after`, and maps them for the Thread log.
    fn read_batch(
        &mut self,
        key: &SessionKey,
        after: Option<&Anchor>,
        mapping: MappingState,
        place: Option<&Place>,
    ) -> rusqlite::Result<Result<Batch, ReaderError>> {
        let in_log = || match place {
            Some(place) => self.anchors_in_log(place, None),
            None => Ok(BTreeSet::new()),
        };
        let mut events = match self.read(key, after, in_log)? {
            Ok(events) => events,
            Err(error) => return Ok(Err(error)),
        };
        let last_anchor = last_anchor(&events);
        let mut subagents = Vec::new();
        self.nest(key, &mut events, &mapping, place, &mut subagents)?;
        let start = self.session(key).created_at;
        self.map(events, start, mapping, last_anchor, subagents)
            .map(Ok)
    }

    fn map(
        &self,
        mut events: Vec<SessionEvent>,
        start: Option<stead_harness::Timestamp>,
        mapping: MappingState,
        last_anchor: Option<Anchor>,
        subagents: Vec<ReadSubagent>,
    ) -> rusqlite::Result<Batch> {
        fill_times(&mut events, start);
        let end = events.last().and_then(|event| event.timestamp);
        let end = end.and_then(on_the_wire).unwrap_or(self.now);
        let mut ids = Ids::new(self.now);
        let mapped = mapper::map_migrated_events(mapping, &events, end, || ids.next());
        ids.check()?;
        Ok(Batch {
            entries: mapped.entries,
            mapping: mapped.state,
            last_anchor,
            subagents,
        })
    }

    // Forks.

    /// The sessions that a Thread's first session can have been forked from.
    fn fork_parents(&self, sessions: &[SessionKey], t3: Option<usize>) -> Vec<SessionKey> {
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
    fn forked(&self, key: &SessionKey, t3: Option<usize>) -> rusqlite::Result<Forked> {
        for parent in self.fork_parents(std::slice::from_ref(key), t3) {
            if !self.attached.contains_key(&parent) {
                let is_there = self.discovery.found.contains_key(&parent);
                if is_there && self.discovery.is_being_written(&parent) {
                    return Ok(Forked::NotYet);
                }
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
        Ok(Forked::No)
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
                let anchors = events.into_iter().filter_map(|event| event.event.anchor);
                anchors
                    .filter(|anchor| anchor.kind == AnchorKind::ClaudeUuid && ids.contains(anchor))
                    .last()?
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
            && let Some(found) = self.discovery.found.get(&key)
        {
            let Some(events) = reader_events(&self.sources[found.source], &key.1) else {
                return Ok(None);
            };
            let is_at = |event: &SessionEvent| {
                event.event.scope.is_none() && event.event.anchor.as_ref() == Some(&at)
            };
            let Some(last) = events.iter().rposition(is_at) else {
                return Ok(None);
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
            let before = events[..=last].iter().rev();
            let anchors = before
                .filter(|event| event.event.scope.is_none())
                .filter_map(|event| event.event.anchor.as_ref());
            let mut known = anchors.filter_map(|anchor| of_session.get(anchor.value.as_str()));
            if let Some(&item) = known.next() {
                return Ok(Some((thread.clone(), item.clone())));
            }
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

    // Writing.

    /// Makes a Thread for a session, unless there is nothing in it. T3's fork counts for the
    /// `is_first` session of T3's thread.
    fn create_thread(
        &mut self,
        key: &SessionKey,
        t3: Option<usize>,
        is_first: bool,
    ) -> rusqlite::Result<Option<ThreadId>> {
        let fork = match self.forked(key, t3.filter(|_| is_first))? {
            Forked::No => None,
            Forked::NotYet => {
                self.skip(
                    key,
                    "a program is writing to the session it was forked from",
                );
                return Ok(None);
            }
            Forked::Yes(fork) => Some(fork),
        };
        let after = fork.as_ref().map(|fork| &fork.at);
        let batch = match self.read_batch(key, after, MappingState::new(0), None)? {
            Ok(batch) => batch,
            Err(error) => {
                self.skip(key, error.to_string());
                return Ok(None);
            }
        };
        if !has_conversation(&batch.entries) {
            self.source(key).report.empty += 1;
            return Ok(None);
        }
        let thread_id = ThreadId::new(fresh_id(self.now)?.to_string());
        if !self.dry_run {
            if !self.add_profile(key)? {
                return Ok(None);
            }
            let t3 = t3.map(|t3| self.t3_thread(t3).clone());
            if !self.write_thread(key, &thread_id, t3, fork, batch)? {
                return Ok(None);
            }
        }
        self.source(key).report.new_threads += 1;
        self.new_threads.insert(thread_id.clone());
        self.attach(key, &thread_id, 0);
        Ok(Some(thread_id))
    }

    fn attach(&mut self, key: &SessionKey, thread_id: &ThreadId, session_index: u32) {
        let attached = Attached {
            thread_id: thread_id.clone(),
            session_index,
            continuation_key: Some(self.source(key).key.clone()),
        };
        self.attached.insert(key.clone(), attached);
    }

    /// Writes a new Thread, unless its session is in one by now.
    fn write_thread(
        &mut self,
        key: &SessionKey,
        thread_id: &ThreadId,
        t3: Option<T3Thread>,
        fork: Option<ForkPoint>,
        batch: Batch,
    ) -> rusqlite::Result<bool> {
        let session = self.session(key).clone();
        let workspace = self.workspace(t3.as_ref(), &session)?;
        let source = self.source(key);
        let (slug, continuation_key) = (source.profile.slug().to_owned(), source.key.clone());
        let profiles = self.ctx.profiles.current();
        let project_path = workspace.project.as_ref().map(|it| it.path.as_str());
        let mut thread = new_thread(thread_id, &slug, project_path, &profiles);
        thread.project_id = workspace.project.map(|project| project.id);
        thread.cwd = workspace.cwd;
        thread.title = t3.as_ref().and_then(|t3| one_line(&t3.title));
        thread.parent = fork.as_ref().map(|fork| {
            Box::new(ThreadParent::Fork {
                thread_id: fork.parent_thread_id.clone(),
                item_id: fork.parent_item_id.clone(),
            })
        });
        let harness_title = session.title.as_deref().and_then(harness_title);
        let first_message = first_message(&batch.entries).and_then(fallback_title);
        let last_activity = last_activity(&session, &batch.entries);
        let start = fork.as_ref().map(|fork| SessionStart::Fork {
            parent_session_id: fork.parent_session_id.clone(),
            at: Some(fork.at.clone()),
        });
        let (key, now) = (key.clone(), self.now);
        self.ctx.database.write(move |tx| {
            if db_migration::is_known(tx, &key)? {
                return Ok(false);
            }
            db_threads::create(tx, &thread, now)?;
            db_migration::mark_migrated(tx, &thread.id, workspace.has_t3_worktree)?;
            if thread.title.is_none() {
                match (harness_title, first_message) {
                    (Some(title), _) => {
                        db_threads::set_title_from_harness(tx, &thread.id, &title)?;
                    }
                    (None, Some(title)) => {
                        db_migration::set_fallback_title(tx, &thread.id, &title)?;
                    }
                    (None, None) => {}
                }
            }
            let read = ReadSession {
                start,
                native_id: key.1.clone(),
                continuation_key,
                last_anchor: batch.last_anchor,
                mapping: batch.mapping,
            };
            harness_sessions::add_read(tx, &thread.id, &read)?;
            if let Some(fork) = fork {
                let origin = ItemKind::ForkOrigin {
                    parent_thread_id: fork.parent_thread_id,
                    parent_item_id: fork.parent_item_id,
                };
                let at = batch.entries.first().map_or(now, |entry| entry.timestamp);
                add_marker(tx, &thread.id, 0, origin, at, now)?;
            }
            add_entries(tx, &thread.id, batch.entries)?;
            add_subagents(tx, &(thread.id.clone(), 0), &batch.subagents)?;
            db_threads::touch_activity(tx, &thread.id, last_activity.unwrap_or(now))?;
            if let Some(t3) = t3 {
                apply_t3(tx, &thread.id, &t3, now)?;
            }
            mark_all_read(tx, &thread.id)?;
            index::publish(tx, &thread.id, &profiles, now)?;
            Ok(true)
        })
    }

    /// Adds a session to the end of a Thread as its current one.
    fn add_session(&mut self, key: &SessionKey, thread_id: &ThreadId) -> rusqlite::Result<()> {
        let before = self.current_index(thread_id);
        let place = (thread_id.clone(), before + 1);
        let batch = match self.read_batch(key, None, MappingState::new(place.1), None)? {
            Ok(batch) => batch,
            Err(error) => {
                self.skip(key, error.to_string());
                return Ok(());
            }
        };
        if !has_conversation(&batch.entries) {
            self.source(key).report.empty += 1;
            return Ok(());
        }
        if !self.new_threads.contains(thread_id) {
            self.source(key).report.records_appended += records(&batch.entries);
        }
        if !self.dry_run {
            if !self.add_profile(key)? {
                return Ok(());
            }
            let source = self.source(key);
            let (slug, continuation_key) = (source.profile.slug().to_owned(), source.key.clone());
            let last_activity = last_activity(self.session(key), &batch.entries);
            let profiles = self.ctx.profiles.current();
            let (key, now) = (key.clone(), self.now);
            self.ctx.database.write(move |tx| {
                let (thread_id, session_index) = &place;
                if db_migration::is_known(tx, &key)? || !db_migration::is_open(tx, thread_id)? {
                    return Ok(());
                }
                let previous = harness_sessions::current(tx, thread_id)?;
                let is_same_home = previous.continuation_key.as_ref() == Some(&continuation_key);
                // T3 doesn't say how it went on. In the same home it had no reason to hand over.
                let (start, marker) = if is_same_home {
                    (SessionStart::Fresh, ItemKind::FreshSession)
                } else {
                    let reason = HandoffReason::ProfileSwitch;
                    let marker = ItemKind::Handoff {
                        from_session_index: Some(previous.index),
                        to_session_index: *session_index,
                        reason,
                        digest_tokens: 0,
                    };
                    (SessionStart::Handoff { reason }, marker)
                };
                let was_read = is_read(tx, thread_id)?;
                let read = ReadSession {
                    start: Some(start),
                    native_id: key.1.clone(),
                    continuation_key: continuation_key.clone(),
                    last_anchor: batch.last_anchor,
                    mapping: batch.mapping,
                };
                harness_sessions::add_read(tx, thread_id, &read)?;
                let at = batch.entries.first().map_or(now, |entry| entry.timestamp);
                add_marker(tx, thread_id, *session_index, marker, at, now)?;
                add_entries(tx, thread_id, batch.entries)?;
                add_subagents(tx, &place, &batch.subagents)?;
                let thread = db_threads::get(tx, thread_id)?;
                if let Some(thread) = thread
                    && !profiles
                        .find(&thread.profile)
                        .is_ok_and(|it| profiles.continuation_key(&it) == continuation_key)
                {
                    let project = thread.project_id.as_ref();
                    let project = project
                        .map(|id| crate::database::projects::get(tx, id))
                        .transpose()?
                        .flatten();
                    let path = project.as_ref().map(|project| project.path.as_str());
                    let options = new_thread(thread_id, &slug, path, &profiles);
                    db_threads::set_options(tx, &options)?;
                }
                finish(tx, thread_id, last_activity, was_read)?;
                index::publish(tx, thread_id, &profiles, now)
            })?;
        }
        self.attach(key, thread_id, before + 1);
        Ok(())
    }

    /// Adds what is new in a session that is in a Thread already, if Migration made that and Steady
    /// hasn't run a Turn there.
    fn catch_up(&mut self, key: &SessionKey, attached: &Attached) -> rusqlite::Result<()> {
        let Some(found) = self.discovery.found.get(key) else {
            return Ok(());
        };
        if found.session.flagged.is_some() || !self.is_open(&attached.thread_id)? {
            return Ok(());
        }
        if self.discovery.is_being_written(key) {
            self.source(key).report.being_written += 1;
            return Ok(());
        }
        let place = (attached.thread_id.clone(), attached.session_index);
        let (session, mapping) = self.ctx.database.read(|connection| {
            let session = harness_sessions::get(connection, &place.0, place.1)?;
            Ok((session, harness_sessions::mapping(connection, &place.0)?))
        })?;
        let Some(after) = session.and_then(|session| session.last_anchor) else {
            return Ok(());
        };
        let is_current = place.1 == self.current_index(&place.0);
        let batch = match self.read_batch(key, Some(&after), mapping, Some(&place))? {
            Ok(batch) => batch,
            Err(error) => {
                self.skip(key, error.to_string());
                return Ok(());
            }
        };
        if !is_current {
            if !batch.entries.is_empty() {
                self.skip(key, "it went on after a later session of its Thread");
            }
            return Ok(());
        }
        self.source(key).report.records_appended += records(&batch.entries);
        let has_news = batch.last_anchor.is_some() || !batch.entries.is_empty();
        if self.dry_run || !has_news {
            return Ok(());
        }
        let last_activity = last_activity(self.session(key), &batch.entries);
        let profiles = self.ctx.profiles.current();
        let now = self.now;
        self.ctx.database.write(move |tx| {
            let thread_id = &place.0;
            let session = harness_sessions::current_optional(tx, thread_id)?;
            let is_unchanged = session.is_some_and(|session| {
                session.index == place.1 && session.last_anchor.as_ref() == Some(&after)
            });
            if !is_unchanged || !db_migration::is_open(tx, thread_id)? {
                return Ok(());
            }
            let was_read = is_read(tx, thread_id)?;
            add_entries(tx, thread_id, batch.entries)?;
            add_subagents(tx, &place, &batch.subagents)?;
            harness_sessions::set_mapping(tx, thread_id, &batch.mapping)?;
            if let Some(anchor) = &batch.last_anchor {
                harness_sessions::set_last_anchor(tx, thread_id, anchor)?;
            }
            finish(tx, thread_id, last_activity, was_read)?;
            index::publish(tx, thread_id, &profiles, now)
        })
    }

    /// Imports a session that only T3 knows as a Subagent's, into the Thread of the one that
    /// started it, or adds what is new in it.
    fn import_t3_subagent(&mut self, t3: usize, key: &SessionKey) -> rusqlite::Result<()> {
        let Some(found) = self.discovery.found.get(key) else {
            return Ok(());
        };
        if found.session.flagged.is_some() || self.attached.contains_key(key) {
            return Ok(());
        }
        if self.discovery.is_being_written(key) {
            self.source(key).report.being_written += 1;
            return Ok(());
        }
        let known = self.subagents.get(key).cloned();
        let (thread_id, above) = match self.t3_parent(t3) {
            Some(parent) => parent,
            None if known.is_some() => return Ok(()),
            None => {
                self.skip(key, "the T3 thread that started it has no session here");
                return Ok(());
            }
        };
        if !self.is_open(&thread_id)? {
            return Ok(());
        }
        // One below another shares the mapper's state with it, so that it nests in there.
        let owner = above
            .as_ref()
            .map_or_else(|| key.clone(), |(owner, _)| owner.clone());
        let of_owner = self.subagents.get(&owner).cloned();
        let session_index = match &of_owner {
            Some(owner) => owner.session_index,
            None => self.current_index(&thread_id),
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
                self.skip(key, error.to_string());
                return Ok(());
            }
        };
        let last_anchor = last_anchor(&events).or(after);
        let mut events = within(&scope, events);
        let mut nested = Vec::new();
        let place_of_known = known.is_some().then_some(&place);
        self.nest(key, &mut events, &mapping, place_of_known, &mut nested)?;
        if events.is_empty() {
            return Ok(());
        }
        let start = self.session(key).created_at;
        if !mapping.has_subagent(&scope) {
            events = introduced(&scope, events, &self.t3_thread(t3).title);
            if let Some((_, above)) = &above {
                for event in &mut events {
                    event.event.scope.get_or_insert_with(|| above.clone());
                }
            }
        }
        let batch = self.map(events, start, mapping, last_anchor, nested)?;
        if !self.new_threads.contains(&place.0) {
            self.source(key).report.records_appended += records(&batch.entries);
        }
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
        self.subagents.extend(read.iter().cloned());
        if self.dry_run {
            return Ok(());
        }
        let profiles = self.ctx.profiles.current();
        let now = self.now;
        self.ctx.database.write(move |tx| {
            let thread_id = &place.0;
            if !db_migration::is_open(tx, thread_id)? {
                return Ok(());
            }
            let was_read = is_read(tx, thread_id)?;
            add_entries(tx, thread_id, batch.entries)?;
            for (key, subagent) in &read {
                db_migration::set_subagent(tx, key, subagent)?;
            }
            add_subagents(tx, &place, &batch.subagents)?;
            finish(tx, thread_id, None, was_read)?;
            index::publish(tx, thread_id, &profiles, now)
        })
    }

    /// The Thread that a T3 Subagent thread belongs in. If others that only T3 knows are between the
    /// two, then also the topmost of those, whose mapper's state they share, and the scope of the
    /// one that started it.
    fn t3_parent(&self, t3: usize) -> Option<(ThreadId, Option<(SessionKey, SubagentScope)>)> {
        let threads = &self.overlay.as_ref()?.threads;
        let is_t3s = |key: &SessionKey| {
            let found = self.discovery.found.get(key);
            self.subagents.contains_key(key)
                && !found.is_some_and(|found| found.session.parent.is_some())
        };
        let session_of = |thread: &T3Thread| {
            let keys = thread.sessions.iter().filter_map(|session| {
                let harness = harness_id(session.harness?);
                Some((harness.to_owned(), session.native_id.clone()))
            });
            keys.into_iter().find(is_t3s)
        };
        let (mut at, mut seen) = (t3, HashSet::new());
        let mut between = Vec::new();
        while let Some(parent) = &threads[at].subagent_of {
            if !seen.insert(at) {
                return None;
            }
            at = threads.iter().position(|thread| thread.id == *parent)?;
            if threads[at].subagent_of.is_some() {
                between.extend(session_of(&threads[at]));
            }
        }
        let thread = self.thread_of_t3.get(&at)?.clone();
        let started_by = between
            .first()
            .map(|key| SubagentScope::new(key.1.as_str()));
        Some((thread, between.pop().zip(started_by)))
    }

    // Projects and profiles.

    /// Where a new Thread works. T3 knows better than the session's own directory.
    fn workspace(
        &mut self,
        t3: Option<&T3Thread>,
        session: &DiscoveredSession,
    ) -> rusqlite::Result<Workspace> {
        let text = |path: &Path| path.to_string_lossy().into_owned();
        let worktree = t3.and_then(|t3| t3.worktree.as_ref());
        let t3_project = t3.and_then(|t3| t3.project.as_ref());
        let cwd = worktree
            .map(|worktree| worktree.path.as_path())
            .or(t3_project.map(|project| project.root.as_path()))
            .or(session.cwd.as_deref())
            .map(text);
        let project = match (t3_project, &cwd) {
            (Some(project), _) => {
                self.project_at(&text(&project.root), one_line(&project.title))?
            }
            (None, Some(cwd)) => self.project_at(cwd, None)?,
            (None, None) => Some(projects::ensure_missing(self.ctx, self.now)?),
        };
        Ok(Workspace {
            // Nobody knows where it ran, and a Harness has to start somewhere.
            cwd: cwd.unwrap_or_else(|| text(&self.ctx.profiles.current().user_home())),
            project,
            has_t3_worktree: worktree.is_some(),
        })
    }

    /// The Project that `dir` is in, or the missing one if it is gone.
    fn project_at(
        &mut self,
        dir: &str,
        title: Option<String>,
    ) -> rusqlite::Result<Option<Project>> {
        if let Some(known) = self.projects.get(dir) {
            return Ok(known.clone());
        }
        let project = if Path::new(dir).is_dir() {
            projects::ensure(self.ctx, dir, title, self.now)?
        } else {
            Some(projects::ensure_missing(self.ctx, self.now)?)
        };
        self.projects.insert(dir.to_owned(), project.clone());
        Ok(project)
    }

    /// Makes the profile that the Threads of a session's home run under, if it is still to be made.
    /// Returns whether there is one.
    fn add_profile(&mut self, key: &SessionKey) -> rusqlite::Result<bool> {
        let settings = &self.ctx.settings;
        let source = &mut self.sources[self.discovery.found[key].source];
        if source.report.failed.is_some() {
            return Ok(false);
        }
        let SourceProfile::New { slug, home, args } = source.profile.clone() else {
            return Ok(true);
        };
        let set = |name: &str, value| SettingsEdit::Set {
            scope: SettingsScope::Profile { slug: slug.clone() },
            key: vec![name.to_owned()],
            value,
        };
        let mut edits = vec![
            SettingsEdit::AddProfile { slug: slug.clone() },
            set("harness", source.harness.into()),
            set("home", home.into()),
        ];
        if !args.is_empty() {
            edits.push(set("args", args.into()));
        }
        let files = settings.change();
        let mut written = Err(None);
        for _ in 0..SETTINGS_ATTEMPTS {
            written = settings
                .text()
                .and_then(|(base, _)| files.edit(&base, &edits))
                .map_err(Some);
            if written.is_ok() {
                break;
            }
        }
        if let Err(error) = written {
            let reason = error.map_or_else(String::new, |error| error.message);
            source.report.failed =
                Some(format!("cannot add the Harness profile `{slug}`: {reason}"));
            return Ok(false);
        }
        self.ctx.profiles.settings.catch_up_locked(&files);
        drop(files);
        self.ctx.settings_reloader.reload();
        source.profile = SourceProfile::Known(slug);
        Ok(true)
    }
}

/// A Thread that runs under the profile `slug` with what the settings say for a new one, as far as
/// that is possible.
fn new_thread(
    id: &ThreadId,
    slug: &str,
    project_path: Option<&str>,
    profiles: &Profiles,
) -> Thread {
    let options = ThreadOptions {
        profile: Some(slug.to_owned()),
        ..ThreadOptions::default()
    };
    let mut thread = Thread {
        id: id.clone(),
        project_id: None,
        cwd: String::new(),
        title: None,
        state: ThreadState::Idle,
        profile: slug.to_owned(),
        model: None,
        effort: None,
        model_options: Default::default(),
        access_level: adapter::wire_access_level(profiles.threads_for(project_path).default_access),
        plan_mode: false,
        parent: None,
    };
    // The Harness need not be installed, or can have been turned off since.
    if let Ok(chosen) = for_new_thread(options, NewThreadDefaults::All, project_path, profiles) {
        thread.model = chosen.model;
        thread.effort = chosen.effort;
        thread.model_options = chosen.model_options;
        thread.access_level = chosen.access_level;
        thread.plan_mode = chosen.plan_mode;
    }
    thread
}

/// Takes over what T3 knew about a thread besides its title and where it worked.
fn apply_t3(
    tx: &mut WriteTx<'_>,
    thread_id: &ThreadId,
    t3: &T3Thread,
    now: Timestamp,
) -> rusqlite::Result<()> {
    for link in &t3.pull_requests {
        if let Some(reference) = Reference::parse(&link.url) {
            links::link(tx, thread_id, &reference, LinkedBy::Migration, now)?;
        }
    }
    if t3.archived || t3.workflow_run_ended == Some(true) {
        db_threads::set_archived_at(tx, thread_id, Some(now))
    } else {
        db_threads::set_pinned(tx, thread_id, t3.pinned)
    }
}

fn add_marker(
    tx: &mut WriteTx<'_>,
    thread_id: &ThreadId,
    session_index: u32,
    kind: ItemKind,
    timestamp: Timestamp,
    now: Timestamp,
) -> rusqlite::Result<()> {
    let item = Item {
        id: ItemId::new(fresh_id(now)?.to_string()),
        turn_id: None,
        scope: None,
        session_index,
        anchor: None,
        origin: Origin::Migrated,
        rewound_by: None,
        resolution: None,
        kind,
    };
    let entry = NewEntry {
        timestamp,
        turn_id: None,
        body: EntryBody::Create { item },
    };
    thread_log::append(tx, thread_id, entry).map(drop)
}

fn add_entries(
    tx: &mut WriteTx<'_>,
    thread_id: &ThreadId,
    entries: Vec<ExternalEntry>,
) -> rusqlite::Result<()> {
    for entry in entries {
        let entry = NewEntry {
            timestamp: entry.timestamp,
            turn_id: entry.turn_id,
            body: entry.body,
        };
        thread_log::append(tx, thread_id, entry)?;
    }
    Ok(())
}

fn add_subagents(
    tx: &mut WriteTx<'_>,
    (thread_id, session_index): &Place,
    subagents: &[ReadSubagent],
) -> rusqlite::Result<()> {
    for read in subagents {
        let subagent = Subagent {
            thread_id: thread_id.clone(),
            session_index: *session_index,
            last_anchor: read.last_anchor.clone(),
            mapping: None,
        };
        db_migration::set_subagent(tx, &read.key, &subagent)?;
    }
    Ok(())
}

/// Whether the user has read all of a Thread.
fn is_read(tx: &WriteTx<'_>, thread_id: &ThreadId) -> rusqlite::Result<bool> {
    Ok(db_threads::read_watermark(tx, thread_id)? >= thread_log::last_seq(tx, thread_id)?)
}

/// Marks all of a Thread as read, since none of it is news.
fn mark_all_read(tx: &mut WriteTx<'_>, thread_id: &ThreadId) -> rusqlite::Result<()> {
    let last = thread_log::last_seq(tx, thread_id)?.unwrap_or(0);
    db_threads::mark_read(tx, thread_id, last)
}

/// Records when the owner was last active in a Thread that got more entries, which are as read as
/// it was.
fn finish(
    tx: &mut WriteTx<'_>,
    thread_id: &ThreadId,
    last_activity: Option<Timestamp>,
    was_read: bool,
) -> rusqlite::Result<()> {
    if let Some(at) = last_activity {
        db_threads::touch_activity(tx, thread_id, at)?;
    }
    if was_read {
        mark_all_read(tx, thread_id)?;
    }
    Ok(())
}

fn reader_events(source: &Source, session: &NativeSessionId) -> Option<Vec<SessionEvent>> {
    source.reader.sessions().read(session, None).ok()
}

fn last_anchor(events: &[SessionEvent]) -> Option<Anchor> {
    let mut anchors = events.iter().rev();
    anchors.find_map(|event| event.event.anchor.clone())
}

/// A Harness's timestamp as the wire has it.
fn on_the_wire(timestamp: stead_harness::Timestamp) -> Option<Timestamp> {
    Timestamp::from_unix_millis(timestamp.unix_millis())
}

fn last_activity(session: &DiscoveredSession, entries: &[ExternalEntry]) -> Option<Timestamp> {
    let updated_at = session.updated_at.and_then(on_the_wire);
    updated_at.or_else(|| entries.iter().map(|entry| entry.timestamp).max())
}

fn created(entries: &[ExternalEntry]) -> impl Iterator<Item = &Item> {
    entries.iter().filter_map(|entry| match &entry.body {
        EntryBody::Create { item } => Some(item),
        EntryBody::Patch { .. } => None,
    })
}

/// How many records of a session the entries are for: one for each item.
fn records(entries: &[ExternalEntry]) -> u64 {
    u64::try_from(created(entries).count()).unwrap_or(u64::MAX)
}

fn has_conversation(entries: &[ExternalEntry]) -> bool {
    created(entries).any(|item| {
        matches!(
            item.kind,
            ItemKind::UserMessage { .. } | ItemKind::TurnStarted { .. }
        )
    })
}

fn first_message(entries: &[ExternalEntry]) -> Option<&str> {
    created(entries).find_map(|item| match &item.kind {
        ItemKind::UserMessage { text, .. } if item.scope.is_none() => Some(text.as_str()),
        _ => None,
    })
}

/// `title` on one line, unless it is blank.
fn one_line(title: &str) -> Option<String> {
    let words: Vec<&str> = title.split_whitespace().collect();
    let title = words.join(" ");
    let end = title.floor_char_boundary(stead_protocol::request::MAX_TITLE_LEN);
    Some(title[..end].to_owned()).filter(|title| !title.is_empty())
}

/// The title that a Harness has for a session, cut short where it is the whole first message.
fn harness_title(title: &str) -> Option<String> {
    let is_message = title.trim().contains('\n') || title.chars().count() > MAX_HARNESS_TITLE_CHARS;
    if is_message {
        fallback_title(title)
    } else {
        one_line(title)
    }
}
