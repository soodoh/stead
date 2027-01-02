//! Thread lifecycle: Pin, Unpin, manual Archive, Unarchive, Delete, synced Drafts, user rename,
//! the internal end-of-step archive hook for #84, deletion cleanup hooks, and the background
//! auto-archive monitor (inactivity, PR merge/close, and deferred end-of-step archive).
//!
//! Auto-archive never touches pinned or `waiting_on_user` Threads, and waits (rather than
//! skipping permanently) while a Thread is working, has open requests, has a non-ephemeral Terminal
//! running a foreground program, has reported Background work (`NotReported` counts as none), has
//! unfinished Delegated threads, or has a Turn whose [end](crate::notifications::turns) the user is
//! still to be told of.

use std::io;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use rusqlite::Connection;
use stead_protocol::Timestamp;
use stead_protocol::project::ProjectId;
use stead_protocol::request::{Outcome, ResponseBody};
use stead_protocol::thread::{ThreadState, UsageLimitResume};
use stead_protocol::thread_log::{ContentRef, ThreadId};

use super::index::created_at_from_id;
use super::{index, queue, stop, unknown_thread};
use crate::attachments;
use crate::connections::Clock;
use crate::database::harness_sessions::{self, HarnessSession};
use crate::database::stead_messages as db_stead_messages;
use crate::database::threads::ThreadMetadata;
use crate::database::{
    Database, WriteTx, links, projects, terminals as db_terminals, thread_queue, threads,
    turn_ends, usage_limit_resumes,
};
use crate::mapper::MappingState;
use crate::notifications::turns;
use crate::profile::{ProfileSource, Profiles};
use crate::settings::Settings;
use crate::settings::sections::Archive;
use crate::settings::watch::LiveSettings;
use crate::usage_limits;

/// Milliseconds in one day (`86_400_000`).
const MILLIS_PER_DAY: i64 = 24 * 60 * 60 * 1000;

/// Default interval for re-reading Steady's clock while an inactivity deadline is armed.
pub const DEFAULT_ARCHIVE_TICK: Duration = Duration::from_secs(60);

/// Metadata delivered to a [`DeletedThreadSink`] once a Thread deletion transaction commits.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DeletedThread {
    /// The deleted Thread's id.
    pub thread_id: ThreadId,
    /// The Worktree row the Thread belonged to, if any (kept in SQLite for optional removal).
    pub worktree_id: Option<i64>,
    /// Whether the caller requested optional removal of the Thread's Worktree.
    pub remove_worktree: bool,
}

/// Cleanup hook fired after a Thread deletion commits (for search-row removal and optional
/// Worktree cleanup). Runs on the commit notification path, so implementations must not block or
/// query the database inline.
pub type DeletedThreadSink = Arc<dyn Fn(DeletedThread) + Send + Sync>;

/// Default [`DeletedThreadSink`] that logs deleted Thread cleanup events.
pub fn log_deleted_sink() -> DeletedThreadSink {
    Arc::new(|deleted: DeletedThread| {
        tracing::debug!(
            thread_id = %deleted.thread_id,
            worktree_id = deleted.worktree_id,
            remove_worktree = deleted.remove_worktree,
            "thread deleted cleanup hook"
        );
    })
}

/// Tells the auto-archive [`Monitor`] that Thread, Terminal, link, or settings state changed.
#[derive(Clone)]
pub struct Notifier(Sender<()>);

impl Notifier {
    /// Wakes the monitor so it re-evaluates pending and inactivity archives. Never blocks.
    pub fn changed(&self) {
        let _ = self.0.send(());
    }
}

/// What the [`Notifier`] wakes. Taken by [`Monitor::start`].
pub struct Notifications(Receiver<()>);

/// Creates a [`Notifier`] / [`Notifications`] pair.
pub fn notifier() -> (Notifier, Notifications) {
    let (sender, receiver) = mpsc::channel();
    (Notifier(sender), Notifications(receiver))
}

/// Dependencies reached by the auto-archive [`Monitor`].
pub struct Context {
    /// Steady's database.
    pub database: Arc<Database>,
    /// Tells the current time.
    pub clock: Clock,
    /// Live settings, including per-Project `archive` overrides.
    pub settings: LiveSettings,
    /// Current Harness profiles, for Environment index publishing.
    pub profiles: ProfileSource,
    /// Maximum wait before re-reading Steady's clock while an inactivity deadline is armed.
    pub tick: Duration,
}

/// Background thread that runs inactivity, PR-close, and deferred end-of-step auto-archives.
pub struct Monitor {
    wake: Sender<()>,
    is_stopping: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl Monitor {
    /// Starts the auto-archive monitor and subscribes it to live settings changes.
    pub fn start(
        context: Context,
        notifier: &Notifier,
        notifications: Notifications,
    ) -> io::Result<Self> {
        let settings_wake = notifier.clone();
        context.settings.subscribe(move |_| settings_wake.changed());
        let is_stopping = Arc::new(AtomicBool::new(false));
        let state = State {
            context,
            is_stopping: Arc::clone(&is_stopping),
        };
        let thread = thread::Builder::new()
            .name("steady-archive".to_owned())
            .spawn(move || state.run(&notifications.0))?;
        Ok(Self {
            wake: notifier.0.clone(),
            is_stopping,
            thread: Some(thread),
        })
    }
}

impl Drop for Monitor {
    fn drop(&mut self) {
        self.is_stopping.store(true, Ordering::SeqCst);
        let _ = self.wake.send(());
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

struct State {
    context: Context,
    is_stopping: Arc<AtomicBool>,
}

impl State {
    fn run(&self, inbox: &Receiver<()>) {
        loop {
            if self.is_stopping.load(Ordering::SeqCst) {
                return;
            }
            let next = match archive_due(
                &self.context.database,
                &self.context.settings.current(),
                &self.context.profiles,
                (self.context.clock)(),
            ) {
                Ok(next) => next,
                Err(error) => {
                    tracing::error!(%error, "cannot check Threads due for auto-archive");
                    None
                }
            };
            loop {
                if self.is_stopping.load(Ordering::SeqCst) {
                    return;
                }
                let wait = match next {
                    Some(due) => {
                        let remaining = due
                            .unix_millis()
                            .saturating_sub((self.context.clock)().unix_millis());
                        if remaining <= 0 {
                            break;
                        }
                        let timeout =
                            Duration::from_millis(remaining as u64).min(self.context.tick);
                        inbox.recv_timeout(timeout)
                    }
                    None => match inbox.recv() {
                        Ok(()) => Ok(()),
                        Err(_) => Err(RecvTimeoutError::Disconnected),
                    },
                };
                match wait {
                    Ok(()) => break,
                    Err(RecvTimeoutError::Disconnected) => return,
                    Err(RecvTimeoutError::Timeout) => {}
                }
                let now = (self.context.clock)();
                if next.is_some_and(|due| due <= now) {
                    break;
                }
            }
            while inbox.try_recv().is_ok() {}
        }
    }
}

/// Answers `thread_pin`: pins the Thread, cancels any pending PR-close or end-of-step archive,
/// and makes an archived Thread active again.
pub fn pin(
    tx: &mut WriteTx<'_>,
    thread_id: &ThreadId,
    profiles: &Profiles,
    now: Timestamp,
) -> rusqlite::Result<Outcome> {
    if threads::state(tx, thread_id)?.is_none() {
        return Ok(unknown_thread());
    }
    threads::set_pinned(tx, thread_id, true)?;
    if !reactivate_if_archived(tx, thread_id, now)? {
        threads::cancel_pending_auto_archive(tx, thread_id, now)?;
    }
    index::publish(tx, thread_id, profiles, now)?;
    Ok(Outcome::Result(ResponseBody::ThreadPinned))
}

/// Answers `thread_unpin`. Any PR close from before the unpin (even one the forge monitor hasn't
/// observed yet) is cancelled so unpinning never immediately archives the Thread.
pub fn unpin(
    tx: &mut WriteTx<'_>,
    thread_id: &ThreadId,
    profiles: &Profiles,
    now: Timestamp,
) -> rusqlite::Result<Outcome> {
    if threads::state(tx, thread_id)?.is_none() {
        return Ok(unknown_thread());
    }
    threads::set_pinned(tx, thread_id, false)?;
    threads::cancel_pending_auto_archive(tx, thread_id, now)?;
    index::publish(tx, thread_id, profiles, now)?;
    Ok(Outcome::Result(ResponseBody::ThreadUnpinned))
}

/// Answers `thread_archive`: marks the Thread archived, unpins it, ends all of its Terminals,
/// stops its Background work and unfinished Delegated threads, and drops the messages from
/// Stead that wait to start a Turn.
pub fn archive(
    tx: &mut WriteTx<'_>,
    thread_id: &ThreadId,
    profiles: &Profiles,
    now: Timestamp,
) -> rusqlite::Result<Outcome> {
    let Some(meta) = threads::metadata(tx, thread_id)? else {
        return Ok(unknown_thread());
    };
    if meta.archived_at.is_none() {
        archive_thread(tx, thread_id, ArchiveMode::Manual, profiles, now)?;
    }
    Ok(Outcome::Result(ResponseBody::ThreadArchived))
}

/// Answers `thread_unarchive`: makes an archived Thread active again.
pub fn unarchive(
    tx: &mut WriteTx<'_>,
    thread_id: &ThreadId,
    profiles: &Profiles,
    now: Timestamp,
) -> rusqlite::Result<Outcome> {
    if threads::state(tx, thread_id)?.is_none() {
        return Ok(unknown_thread());
    }
    reactivate_if_archived(tx, thread_id, now)?;
    index::publish(tx, thread_id, profiles, now)?;
    Ok(Outcome::Result(ResponseBody::ThreadUnarchived))
}

/// Answers `thread_delete`: stops unfinished Delegated threads, deletes the Thread and its
/// Terminals (non-ephemeral and ephemeral), queues checkpoint ref cleanup, and emits the
/// [`DeletedThread`] cleanup hook event.
pub fn delete(
    tx: &mut WriteTx<'_>,
    thread_id: &ThreadId,
    remove_worktree: bool,
    profiles: &Profiles,
    now: Timestamp,
) -> rusqlite::Result<Outcome> {
    if threads::state(tx, thread_id)?.is_none() {
        return Ok(unknown_thread());
    }
    stop_delegated_below(tx, thread_id, profiles, now)?;
    threads::delete_with_options(tx, thread_id, remove_worktree, now)?;
    Ok(Outcome::Result(ResponseBody::ThreadDeleted))
}

/// Answers `thread_set_draft`: stores or clears a Thread's synced composer Draft.
pub fn set_draft(
    tx: &mut WriteTx<'_>,
    thread_id: &ThreadId,
    text: Option<String>,
    files: Option<&[ContentRef]>,
    profiles: &Profiles,
    now: Timestamp,
) -> rusqlite::Result<Outcome> {
    let Some(before) = threads::metadata(tx, thread_id)? else {
        return Ok(unknown_thread());
    };
    let draft = text.filter(|text| !text.is_empty());
    let files = match files {
        Some(files) => match attachments::find(tx, files)? {
            Ok(files) => files,
            Err(refusal) => return Ok(refusal),
        },
        None if draft.is_none() => Vec::new(),
        None => before.draft_attachments,
    };
    threads::set_draft(tx, thread_id, draft.as_deref(), &files, now)?;
    index::publish(tx, thread_id, profiles, now)?;
    Ok(Outcome::Result(ResponseBody::ThreadDraftSet))
}

/// Answers `thread_rename`: sets or clears a Thread's title on behalf of the user, marking
/// `title_user_set` and notifying Worktree branch naming when a title is set.
pub fn rename(
    tx: &mut WriteTx<'_>,
    thread_id: &ThreadId,
    title: Option<String>,
    profiles: &Profiles,
    now: Timestamp,
) -> rusqlite::Result<Outcome> {
    if threads::state(tx, thread_id)?.is_none() {
        return Ok(unknown_thread());
    }
    if threads::set_title_by_user(tx, thread_id, title.as_deref())?
        && let Some(title) = title.as_deref()
    {
        crate::titles::push_to_harness(tx, thread_id, title, now)?;
    }
    index::publish(tx, thread_id, profiles, now)?;
    Ok(Outcome::Result(ResponseBody::ThreadRenamed))
}

/// Internal hook for #84's end-of-step archive: marks `thread_id` for archiving once blockers
/// clear, archiving immediately when it is already eligible. Returns `true` if archived right
/// away. Already-archived, pinned, or `waiting_on_user` Threads are left untouched.
pub fn request_step_archive(
    tx: &mut WriteTx<'_>,
    thread_id: &ThreadId,
    profiles: &Profiles,
    now: Timestamp,
) -> rusqlite::Result<bool> {
    let Some(meta) = threads::metadata(tx, thread_id)? else {
        return Ok(false);
    };
    if meta.archived_at.is_some()
        || meta.pinned
        || meta.thread.state == ThreadState::WaitingOnUser
        || harness_sessions::mapping(tx, thread_id)?.has_blocking_request()
    {
        return Ok(false);
    }
    threads::set_pending_step_archive(tx, thread_id, true)?;
    if can_auto_archive(tx, &meta)? {
        archive_thread(tx, thread_id, ArchiveMode::Auto, profiles, now)?;
        return Ok(true);
    }
    Ok(false)
}

/// Reactivates an archived Thread, cancels any pending auto-archive, records owner activity, and
/// releases an empty held queue left behind by archiving. Returns `true` when the Thread was
/// archived and reactivated, and does nothing when it is already active.
pub(crate) fn reactivate_if_archived(
    tx: &mut WriteTx<'_>,
    thread_id: &ThreadId,
    now: Timestamp,
) -> rusqlite::Result<bool> {
    if !threads::is_archived(tx, thread_id)? {
        return Ok(false);
    }
    threads::set_archived_at(tx, thread_id, None)?;
    threads::cancel_pending_auto_archive(tx, thread_id, now)?;
    threads::touch_activity(tx, thread_id, now)?;
    if !thread_queue::has_messages(tx, thread_id)? {
        queue::release(tx, thread_id, now)?;
    }
    Ok(true)
}

/// Handles a new message from the owner (never called for messages from Stead): makes an archived
/// Thread active again, cancels any pending PR-close or end-of-step archive (even if the forge
/// monitor hasn't observed the merge yet), and records owner activity for the inactivity timer.
pub(crate) fn on_owner_message(
    tx: &mut WriteTx<'_>,
    thread_id: &ThreadId,
    now: Timestamp,
) -> rusqlite::Result<()> {
    if threads::is_archived(tx, thread_id)? {
        threads::set_archived_at(tx, thread_id, None)?;
    }
    threads::cancel_pending_auto_archive(tx, thread_id, now)?;
    threads::touch_activity(tx, thread_id, now)?;
    Ok(())
}

/// Archives every eligible Thread whose inactivity timer, PR close, or end-of-step hook is due,
/// and returns the earliest future inactivity deadline (if any).
pub fn archive_due(
    database: &Database,
    settings: &Arc<Settings>,
    profiles: &ProfileSource,
    now: Timestamp,
) -> rusqlite::Result<Option<Timestamp>> {
    let (ready, next_due) = database.read(|connection| {
        let mut ready = Vec::new();
        let mut next_due: Option<Timestamp> = None;
        for thread_id in threads::active_ids(connection)? {
            let Some(meta) = threads::metadata(connection, &thread_id)? else {
                continue;
            };
            let (is_due, thread_next) = evaluate_due(connection, &meta, settings, now)?;
            if let Some(due_at) = thread_next {
                next_due = Some(next_due.map_or(due_at, |cur| cur.min(due_at)));
            }
            if is_due && can_auto_archive(connection, &meta)? {
                ready.push(thread_id);
            }
        }
        Ok((ready, next_due))
    })?;

    for thread_id in ready {
        let thread_settings = Arc::clone(settings);
        let thread_profiles = profiles.current();
        database.write(move |tx| {
            let Some(meta) = threads::metadata(tx, &thread_id)? else {
                return Ok(());
            };
            // Re-evaluate against the latest state under the write lock so a concurrent Pin,
            // owner message, Turn start, or terminal command never loses a race.
            let (is_due, _) = evaluate_due(tx, &meta, &thread_settings, now)?;
            if is_due && can_auto_archive(tx, &meta)? {
                archive_thread(tx, &thread_id, ArchiveMode::Auto, &thread_profiles, now)?;
            }
            Ok(())
        })?;
    }
    Ok(next_due)
}

fn evaluate_due(
    connection: &Connection,
    meta: &ThreadMetadata,
    settings: &Settings,
    now: Timestamp,
) -> rusqlite::Result<(bool, Option<Timestamp>)> {
    if meta.archived_at.is_some() || meta.pinned {
        return Ok((false, None));
    }
    let archive = archive_settings(connection, settings, meta.thread.project_id.as_ref())?;
    let mut is_due = meta.pending_step_archive;
    if !is_due
        && archive.on_pr_close
        && let Some(closed_at) = links::pull_requests_closed_at(connection, &meta.thread.id)?
        && meta
            .pr_close_cancelled_at
            .is_none_or(|cancelled_at| closed_at > cancelled_at)
    {
        is_due = true;
    }
    let mut next_due = None;
    if archive.after_days > 0 {
        let last = meta
            .owner_activity_at
            .or_else(|| created_at_from_id(meta.thread.id.as_str()));
        if let Some(last) = last {
            let delay = i64::from(archive.after_days).saturating_mul(MILLIS_PER_DAY);
            let due_millis = last.unix_millis().saturating_add(delay);
            if let Some(due_at) = Timestamp::from_unix_millis(due_millis) {
                if due_at <= now {
                    is_due = true;
                } else {
                    next_due = Some(due_at);
                }
            }
        }
    }
    Ok((is_due, next_due))
}

fn archive_settings(
    connection: &Connection,
    settings: &Settings,
    project_id: Option<&ProjectId>,
) -> rusqlite::Result<Archive> {
    let repo_path = match project_id {
        Some(id) => projects::get(connection, id)?.map(|project| project.path),
        None => None,
    };
    Ok(match repo_path.as_deref() {
        Some(path) => settings.for_project::<Archive>(path).clone(),
        None => settings.get::<Archive>().clone(),
    })
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ArchiveMode {
    Manual,
    Auto,
}

fn needs_stop(session: Option<&HarnessSession>, mapping: &MappingState) -> bool {
    let has_process = session.is_some_and(|session| session.process.is_some());
    has_process
        || mapping.is_working()
        || mapping.has_background_work()
        || mapping.has_open_requests()
        || mapping.is_scheduled_resume_suppressed()
}

fn archive_thread(
    tx: &mut WriteTx<'_>,
    thread_id: &ThreadId,
    mode: ArchiveMode,
    profiles: &Profiles,
    now: Timestamp,
) -> rusqlite::Result<()> {
    threads::set_pinned(tx, thread_id, false)?;
    threads::set_archived_at(tx, thread_id, Some(now))?;
    threads::set_pending_profile_switch(tx, thread_id, None)?;
    threads::clear_auto_title_pending(tx, thread_id)?;
    db_terminals::delete_by_thread(tx, thread_id, now)?;
    db_terminals::delete_ephemeral_by_thread(tx, thread_id, now)?;
    usage_limits::cancel(tx, thread_id, false, now)?;
    let session = harness_sessions::current_optional(tx, thread_id)?;
    let mapping = harness_sessions::mapping(tx, thread_id)?;
    if needs_stop(session.as_ref(), &mapping) {
        stop::end_all(tx, thread_id, profiles, now)?;
    } else {
        crate::project_trust::cancel_thread(tx, thread_id, now)?;
        if thread_queue::has_messages(tx, thread_id)? {
            queue::hold(tx, thread_id, now)?;
        }
    }
    // After `end_all`, so what `end_never_sent` put back is dropped too, but for the notes.
    db_stead_messages::clear_waiting(tx, thread_id)?;
    turns::archived(tx, thread_id)?;
    if mode == ArchiveMode::Manual {
        stop_delegated_below(tx, thread_id, profiles, now)?;
    }
    index::publish(tx, thread_id, profiles, now)
}

fn stop_delegated_below(
    tx: &mut WriteTx<'_>,
    thread_id: &ThreadId,
    profiles: &Profiles,
    now: Timestamp,
) -> rusqlite::Result<()> {
    for delegated in threads::delegated_below(tx, thread_id)? {
        let mut stopped = usage_limits::cancel(tx, &delegated, false, now)?;
        let session = harness_sessions::current_optional(tx, &delegated)?;
        let mapping = harness_sessions::mapping(tx, &delegated)?;
        if needs_stop(session.as_ref(), &mapping) {
            stop::end_all(tx, &delegated, profiles, now)?;
            stopped = true;
        } else if thread_queue::has_messages(tx, &delegated)? {
            queue::hold(tx, &delegated, now)?;
        }
        db_stead_messages::clear_waiting(tx, &delegated)?;
        turns::forget(tx, &delegated)?;
        if stopped {
            index::publish(tx, &delegated, profiles, now)?;
        }
    }
    Ok(())
}

fn is_thread_busy(
    connection: &Connection,
    thread_id: &ThreadId,
    state: ThreadState,
    usage_limit_resume: Option<&UsageLimitResume>,
) -> rusqlite::Result<bool> {
    if matches!(state, ThreadState::Working | ThreadState::WaitingOnUser) {
        return Ok(true);
    }
    let mapping = harness_sessions::mapping(connection, thread_id)?;
    if mapping.is_working()
        || mapping.has_open_requests()
        || mapping.has_background_work()
        || mapping.has_scheduled_resume()
    {
        return Ok(true);
    }
    Ok(matches!(
        usage_limit_resume,
        Some(UsageLimitResume::Scheduled { .. })
    ))
}

fn can_auto_archive(connection: &Connection, meta: &ThreadMetadata) -> rusqlite::Result<bool> {
    if meta.archived_at.is_some() || meta.pinned {
        return Ok(false);
    }
    let thread_id = &meta.thread.id;
    if is_thread_busy(
        connection,
        thread_id,
        meta.thread.state,
        meta.usage_limit_resume.as_ref(),
    )? {
        return Ok(false);
    }
    // The user is still to be told that its Turn finished.
    if turn_ends::get(connection, thread_id)?.turn_id.is_some() {
        return Ok(false);
    }
    if db_terminals::thread_has_running_program(connection, thread_id)? {
        return Ok(false);
    }
    if has_unfinished_delegated(connection, thread_id)? {
        return Ok(false);
    }
    Ok(true)
}

fn has_unfinished_delegated(
    connection: &Connection,
    thread_id: &ThreadId,
) -> rusqlite::Result<bool> {
    for delegated in threads::delegated_below(connection, thread_id)? {
        if threads::is_archived(connection, &delegated)? {
            continue;
        }
        let Some(state) = threads::state(connection, &delegated)? else {
            continue;
        };
        let resume = usage_limit_resumes::get(connection, &delegated)?;
        if is_thread_busy(connection, &delegated, state, resume.as_ref())? {
            return Ok(true);
        }
        let queue = thread_queue::get(connection, &delegated)?;
        if !queue.held
            && (!queue.messages.is_empty()
                || db_stead_messages::any_waiting(connection, &delegated)?)
        {
            return Ok(true);
        }
    }
    Ok(false)
}
