//! Makes the Threads of the sessions that are in none, and adds what is new to the Threads that an
//! earlier run made.

mod forks;
mod t3_subagents;
mod workspace;

use std::collections::{BTreeSet, HashMap, HashSet};

use stead_harness::{
    Anchor, DiscoveredSession, NativeSessionId, ReaderError, SessionEvent, SubagentScope,
};
use stead_protocol::Timestamp;
use stead_protocol::migration::MigrationSource;
use stead_protocol::project::Project;
use stead_protocol::thread::ThreadParent;
use stead_protocol::thread_log::{
    EntryBody, HandoffReason, Item, ItemId, ItemKind, Origin, Patch, SubagentId, ThreadId,
};

use super::discovery::{Discovery, Unit, left_out};
use super::events::{fill_times, insert_subagent, scope_of, within};
use super::sources::Source;
use crate::attachments::{AttachmentFiles, ToolImages};
use crate::database::harness_sessions::{self, ReadSession, SessionStart};
use crate::database::links::{self, LinkedBy};
use crate::database::migration::{self as db_migration, Attached, SessionKey, Subagent};
use crate::database::thread_log::{self, NewEntry};
use crate::database::{WriteTx, threads as db_threads};
use crate::forge::Reference;
use crate::harnesses::Ids;
use crate::mapper::{self, ExternalEntry, MappingState};
use crate::projects::ProjectContext;
use crate::t3_store::{Overlay, T3Thread};
use crate::threads::{fresh_id, index};
use crate::titles::fallback_title;
use forks::{ForkPoint, Forked};
use workspace::new_thread;

/// The longest title taken from a Harness as it is, in characters. Some have the whole first
/// message as the title.
const MAX_HARNESS_TITLE_CHARS: usize = 120;

/// Why a session is left for a later run when Steady wrote to its Thread at the same moment.
const CHANGED_MEANWHILE: &str = "its Thread changed in the meantime";

/// One run.
pub(super) struct Migrator<'a> {
    ctx: &'a ProjectContext,
    attachment_files: &'a AttachmentFiles,
    sources: Vec<Source>,
    overlay: Option<Overlay>,
    discovery: Discovery,
    attached: HashMap<SessionKey, Attached>,
    subagents: HashMap<SessionKey, Subagent>,
    /// The units that are done, or under way.
    begun: HashSet<usize>,
    /// The sessions that a later run has to bring in, and that others may have to wait for.
    postponed: HashSet<SessionKey>,
    /// The Thread that each of T3's threads came to, by its place among T3's.
    thread_of_t3: HashMap<usize, ThreadId>,
    /// The Threads that this run made.
    new_threads: HashSet<ThreadId>,
    /// The anchors of the items that a dry run would have added in each place, for the Forks that
    /// would be linked to them.
    planned: HashMap<Place, HashSet<String>>,
    /// The Project of each directory looked at, if it is in one.
    projects: HashMap<String, Option<Project>>,
    /// Project paths already counted as new during a dry run.
    planned_projects: HashSet<String>,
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

/// What was read of the Subagents below a session.
#[derive(Default)]
struct Nested {
    read: Vec<ReadSubagent>,
    /// The ones looked at. A broken home can have them start each other.
    seen: HashSet<SessionKey>,
}

/// A place in the Thread log: a Thread and one of its Harness sessions.
type Place = (ThreadId, u32);

impl<'a> Migrator<'a> {
    #[expect(
        clippy::too_many_arguments,
        reason = "each is one of the things that a run starts from"
    )]
    pub(super) fn new(
        ctx: &'a ProjectContext,
        attachment_files: &'a AttachmentFiles,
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
            attachment_files,
            sources,
            overlay,
            discovery,
            attached,
            subagents,
            begun: HashSet::new(),
            postponed: HashSet::new(),
            thread_of_t3: HashMap::new(),
            new_threads: HashSet::new(),
            planned: HashMap::new(),
            projects: HashMap::new(),
            planned_projects: HashSet::new(),
            dry_run,
            now,
        }
    }

    /// Brings in everything, and returns each source's report. It is `None` when Steady stops first.
    pub(super) fn run(mut self) -> rusqlite::Result<Option<Vec<MigrationSource>>> {
        for at in 0..self.discovery.units.len() {
            if self.ctx.clones.is_stopping() {
                return Ok(None);
            }
            self.migrate_unit(at)?;
        }
        for (t3, key) in std::mem::take(&mut self.discovery.t3_subagents) {
            if self.ctx.clones.is_stopping() {
                return Ok(None);
            }
            self.migrate_t3_subagent(t3, &key)?;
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

    /// Leaves a session, or what is new in it, for a later run.
    fn postpone(&mut self, key: &SessionKey, reason: impl Into<String>) {
        self.skip(key, reason);
        self.postponed.insert(key.clone());
    }

    /// Reports a session that couldn't be read. There is nothing to wait for when its conversation
    /// never can be, or when it was written anew, so that nobody can tell what is new in it.
    fn unreadable(&mut self, key: &SessionKey, error: &ReaderError) {
        if matches!(
            error,
            ReaderError::Flagged(_) | ReaderError::AnchorNotFound(_)
        ) {
            self.skip(key, error.to_string());
        } else {
            self.postpone(key, error.to_string());
        }
    }

    /// Whether a program is writing to a session or one of its Subagents, which then has to wait.
    fn waits_for_writer(&mut self, key: &SessionKey) -> bool {
        let is_written = self.discovery.is_being_written(key);
        if is_written {
            self.source(key).report.being_written += 1;
            self.postponed.insert(key.clone());
        }
        is_written
    }

    /// Brings in the sessions that make up one Thread, after those that it was forked from.
    fn migrate_unit(&mut self, at: usize) -> rusqlite::Result<()> {
        if !self.begun.insert(at) {
            return Ok(());
        }
        let Unit { sessions, t3 } = &self.discovery.units[at];
        let (sessions, t3) = (sessions.clone(), *t3);
        for parent in self.fork_parents(&sessions, t3) {
            if let Some(&parent) = self.discovery.unit_of.get(&parent) {
                self.migrate_unit(parent)?;
            }
        }
        let mut current: Option<ThreadId> = None;
        let mut is_waiting = false;
        for (place, key) in sessions.iter().enumerate() {
            if let Some(attached) = self.attached.get(key).cloned() {
                self.catch_up(key, &attached)?;
                is_waiting |= self.postponed.contains(key);
                current = Some(attached.thread_id);
                continue;
            }
            let Some(found) = self.discovery.found.get(key) else {
                continue;
            };
            if found.session.flagged.is_some() {
                continue;
            }
            if let Some(thread) = &current
                && !self.can_grow(thread)?
            {
                // It is no Thread of its own either: Steady went another way with the same one.
                self.skip(key, "its T3 thread has gone on in Steady since");
                continue;
            }
            // The sessions after one that has to wait do so too, or they would come before it.
            if is_waiting {
                self.postpone(key, "an earlier session of its T3 thread has to come first");
                continue;
            }
            if self.waits_for_writer(key) {
                is_waiting = true;
                continue;
            }
            // A session can't be put before one that is there already.
            let later = &sessions[place + 1..];
            let goes_on_in = current.clone();
            match goes_on_in.filter(|thread| !self.has_any(thread, later)) {
                Some(thread) => self.add_session(key, &thread)?,
                None => {
                    if let Some(thread) = self.create_thread(key, t3, place == 0)? {
                        current = Some(thread);
                    }
                }
            }
            is_waiting = self.postponed.contains(key);
        }
        if let (Some(t3), Some(thread)) = (t3, current) {
            self.thread_of_t3.insert(t3, thread);
        }
        Ok(())
    }

    /// Whether any of `sessions` is in `thread`.
    fn has_any(&self, thread: &ThreadId, sessions: &[SessionKey]) -> bool {
        sessions.iter().any(|key| {
            let attached = self.attached.get(key);
            attached.is_some_and(|attached| attached.thread_id == *thread)
        })
    }

    fn can_grow(&self, thread: &ThreadId) -> rusqlite::Result<bool> {
        if self.new_threads.contains(thread) {
            return Ok(true);
        }
        let database = &self.ctx.database;
        database.read(|connection| db_migration::can_grow(connection, thread))
    }

    /// The last of a Thread's sessions, those that a dry run would have added included.
    fn current_index(&self, thread: &ThreadId) -> rusqlite::Result<u32> {
        let database = &self.ctx.database;
        let stored = database
            .read(|connection| harness_sessions::current_optional(connection, thread))?
            .map_or(0, |session| session.index);
        let of_thread = self.attached.values();
        let of_thread = of_thread.filter(|attached| attached.thread_id == *thread);
        let last = of_thread.map(|attached| attached.session_index).max();
        Ok(last.unwrap_or(0).max(stored))
    }

    /// The items of a session in the Thread log that were neither rewound nor a Subagent's, by the
    /// record that each is for. In a dry run, those that would be there have no id.
    fn items_by_anchor(&self, place: &Place) -> rusqlite::Result<HashMap<String, ItemId>> {
        let (thread, session_index) = place;
        let database = &self.ctx.database;
        let log = database.read(|connection| thread_log::snapshot(connection, thread))?;
        let items = log.iter().flat_map(|(_, items)| items.as_slice());
        let of_session = items.filter(|item| {
            item.session_index == *session_index
                && item.scope.is_none()
                && item.rewound_by.is_none()
        });
        let stored = of_session
            .filter_map(|item| Some((item.anchor.as_ref()?.as_str().to_owned(), item.id.clone())));
        let planned = self.planned.get(place).into_iter().flatten();
        let planned = planned.map(|anchor| (anchor.clone(), ItemId::new("")));
        Ok(planned.chain(stored).collect())
    }

    /// Notes what a dry run would have added to the Thread log.
    fn plan(&mut self, place: &Place, entries: &[ExternalEntry]) {
        let mut anchors: HashMap<&ItemId, &str> = HashMap::new();
        let mut unscoped = HashSet::new();
        for entry in entries {
            match &entry.body {
                EntryBody::Create { item } if item.scope.is_none() => {
                    unscoped.insert(&item.id);
                    let anchor = item.anchor.as_ref();
                    anchors.extend(anchor.map(|anchor| (&item.id, anchor.as_str())));
                }
                EntryBody::Patch {
                    item_id,
                    patch: Patch::SetAnchor { anchor },
                } if unscoped.contains(item_id) => {
                    anchors.insert(item_id, anchor.as_str());
                }
                _ => {}
            }
        }
        let planned = self.planned.entry(place.clone()).or_default();
        planned.extend(anchors.into_values().map(str::to_owned));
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

    /// Puts what is new of the Subagents that `key` started among its `events`, which are those of
    /// the Subagent `above` if it is one. `place` is where in the Thread log they are, unless the
    /// Thread is new.
    fn nest(
        &mut self,
        key: &SessionKey,
        events: &mut Vec<SessionEvent>,
        mapping: &MappingState,
        place: Option<&Place>,
        above: Option<&SubagentScope>,
        nested: &mut Nested,
    ) -> rusqlite::Result<()> {
        let children = self.discovery.children.get(key).cloned();
        for child in children.unwrap_or_default() {
            let session = self.session(&child);
            if session.flagged.is_some() || !nested.seen.insert(child.clone()) {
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
                    self.unreadable(&child, &error);
                    continue;
                }
            };
            let last_anchor = last_anchor(&of_child).or(after);
            let scope = link.unwrap_or_else(|| scope_of(&of_child, child.1.as_str()));
            // One that has said nothing yet is as new to a later run.
            if last_anchor.is_some() || !of_child.is_empty() {
                nested.read.push(ReadSubagent {
                    key: child.clone(),
                    last_anchor,
                });
            }
            let mut of_child = within(&scope, of_child);
            self.nest(&child, &mut of_child, mapping, place, Some(&scope), nested)?;
            let has_started = mapping.has_subagent(&scope);
            let description = description.unwrap_or_else(|| "Subagent".to_owned());
            insert_subagent(events, &scope, of_child, has_started, &description, above);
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
        let mut nested = Nested::default();
        self.nest(key, &mut events, &mapping, place, None, &mut nested)?;
        let start = self.session(key).created_at;
        self.map(events, start, mapping, last_anchor, nested.read)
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
        let images = if self.dry_run {
            ToolImages::default()
        } else {
            let with_images = events.iter_mut().map(|event| &mut event.event);
            self.attachment_files
                .store_tool_images(with_images, self.now)?
        };
        let mut ids = Ids::new(self.now);
        let mapped = mapper::map_migrated_events(mapping, &events, &images, end, || ids.next());
        ids.check()?;
        Ok(Batch {
            entries: mapped.entries,
            mapping: mapped.state,
            last_anchor,
            subagents,
        })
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
                self.postpone(key, "the session it was forked from has to come first");
                return Ok(None);
            }
            Forked::Yes(fork) => Some(fork),
        };
        let after = fork.as_ref().map(|fork| &fork.at);
        let batch = match self.read_batch(key, after, MappingState::new(0), None)? {
            Ok(batch) => batch,
            Err(error) => {
                self.unreadable(key, &error);
                return Ok(None);
            }
        };
        if !has_conversation(&batch.entries) {
            self.source(key).report.empty += 1;
            return Ok(None);
        }
        let thread_id = ThreadId::new(fresh_id(self.now)?.to_string());
        let created_project = if !self.dry_run {
            if !self.add_profile(key)? {
                self.postponed.insert(key.clone());
                return Ok(None);
            }
            let t3 = t3.map(|t3| self.t3_thread(t3).clone());
            match self.write_thread(key, &thread_id, t3, fork, batch)? {
                Some(created_project) => created_project,
                None => return Ok(None),
            }
        } else {
            self.plan(&(thread_id.clone(), 0), &batch.entries);
            let session = self.session(key).clone();
            let t3 = t3.map(|t3| self.t3_thread(t3).clone());
            self.would_create_project(t3.as_ref(), &session)?
        };
        let report = &mut self.source(key).report;
        report.new_threads += 1;
        if created_project {
            report.new_projects += 1;
        }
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

    /// Writes a new Thread, unless its session is in one by now. Returns whether a new Project was
    /// created for it.
    fn write_thread(
        &mut self,
        key: &SessionKey,
        thread_id: &ThreadId,
        t3: Option<T3Thread>,
        fork: Option<ForkPoint>,
        batch: Batch,
    ) -> rusqlite::Result<Option<bool>> {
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
        let written = self.ctx.database.write(move |tx| {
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
            mark_all_seen(tx, &thread.id)?;
            index::publish(tx, &thread.id, &profiles, now)?;
            Ok(true)
        })?;
        Ok(written.then_some(workspace.created_project))
    }

    /// Adds a session to the end of a Thread as its current one.
    fn add_session(&mut self, key: &SessionKey, thread_id: &ThreadId) -> rusqlite::Result<()> {
        let before = self.current_index(thread_id)?;
        let place = (thread_id.clone(), before + 1);
        let batch = match self.read_batch(key, None, MappingState::new(place.1), None)? {
            Ok(batch) => batch,
            Err(error) => {
                self.unreadable(key, &error);
                return Ok(());
            }
        };
        if !has_conversation(&batch.entries) {
            self.source(key).report.empty += 1;
            return Ok(());
        }
        let appended = records(&batch.entries);
        if self.dry_run {
            self.plan(&place, &batch.entries);
        } else {
            if !self.add_profile(key)? {
                self.postponed.insert(key.clone());
                return Ok(());
            }
            let source = self.source(key);
            let (slug, continuation_key) = (source.profile.slug().to_owned(), source.key.clone());
            let last_activity = last_activity(self.session(key), &batch.entries);
            let profiles = self.ctx.profiles.current();
            let (known_key, now) = (key.clone(), self.now);
            let is_written = self.ctx.database.write(move |tx| {
                let key = known_key;
                let (thread_id, session_index) = &place;
                if db_migration::is_known(tx, &key)? || !db_migration::can_grow(tx, thread_id)? {
                    return Ok(false);
                }
                let previous = harness_sessions::current(tx, thread_id)?;
                // The entries are for the session after the one that was the last.
                if previous.index != before {
                    return Ok(false);
                }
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
                let was_seen = is_seen(tx, thread_id)?;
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
                finish(tx, thread_id, last_activity, was_seen)?;
                index::publish(tx, thread_id, &profiles, now)?;
                Ok(true)
            })?;
            if !is_written {
                self.postpone(key, CHANGED_MEANWHILE);
                return Ok(());
            }
        }
        if !self.new_threads.contains(thread_id) {
            self.source(key).report.records_appended += appended;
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
        if found.session.flagged.is_some() || !self.can_grow(&attached.thread_id)? {
            return Ok(());
        }
        if self.waits_for_writer(key) {
            return Ok(());
        }
        let place = (attached.thread_id.clone(), attached.session_index);
        let (session, mapping) = self.ctx.database.read(|connection| {
            let session = harness_sessions::get(connection, &place.0, place.1)?;
            let mapping = harness_sessions::mapping_of(connection, &place.0, place.1)?;
            Ok((session, mapping))
        })?;
        let Some(after) = session.and_then(|session| session.last_anchor) else {
            return Ok(());
        };
        let batch = match self.read_batch(key, Some(&after), mapping, Some(&place))? {
            Ok(batch) => batch,
            Err(error) => {
                self.unreadable(key, &error);
                return Ok(());
            }
        };
        let appended = records(&batch.entries);
        if self.dry_run {
            self.plan(&place, &batch.entries);
            self.source(key).report.records_appended += appended;
            return Ok(());
        }
        if batch.last_anchor.is_none() && batch.entries.is_empty() {
            return Ok(());
        }
        let last_activity = last_activity(self.session(key), &batch.entries);
        let profiles = self.ctx.profiles.current();
        let now = self.now;
        let is_written = self.ctx.database.write(move |tx| {
            let thread_id = &place.0;
            // An external catch-up can have come first.
            let session = harness_sessions::get(tx, thread_id, place.1)?;
            let last_anchor = session.and_then(|session| session.last_anchor);
            let is_unchanged = last_anchor.as_ref() == Some(&after);
            if !is_unchanged || !db_migration::can_grow(tx, thread_id)? {
                return Ok(false);
            }
            let was_seen = is_seen(tx, thread_id)?;
            add_entries(tx, thread_id, batch.entries)?;
            add_subagents(tx, &place, &batch.subagents)?;
            let last_anchor = batch.last_anchor.unwrap_or(after);
            harness_sessions::set_read_to(tx, thread_id, &last_anchor, &batch.mapping)?;
            finish(tx, thread_id, last_activity, was_seen)?;
            index::publish(tx, thread_id, &profiles, now)?;
            Ok(true)
        })?;
        if is_written {
            self.source(key).report.records_appended += appended;
        } else {
            self.postpone(key, CHANGED_MEANWHILE);
        }
        Ok(())
    }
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

/// Whether the user has seen all of a Thread.
fn is_seen(tx: &WriteTx<'_>, thread_id: &ThreadId) -> rusqlite::Result<bool> {
    Ok(db_threads::read_watermark(tx, thread_id)? >= thread_log::last_seq(tx, thread_id)?)
}

/// Marks all of a Thread as seen, since none of it is news.
fn mark_all_seen(tx: &mut WriteTx<'_>, thread_id: &ThreadId) -> rusqlite::Result<()> {
    let last = thread_log::last_seq(tx, thread_id)?.unwrap_or(0);
    db_threads::mark_read(tx, thread_id, last)
}

/// Records when the owner was last active in a Thread that got more entries. If they `was_seen` all
/// of it before, that is still so.
fn finish(
    tx: &mut WriteTx<'_>,
    thread_id: &ThreadId,
    last_activity: Option<Timestamp>,
    was_seen: bool,
) -> rusqlite::Result<()> {
    if let Some(at) = last_activity {
        db_threads::touch_activity(tx, thread_id, at)?;
    }
    if was_seen {
        mark_all_seen(tx, thread_id)?;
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
