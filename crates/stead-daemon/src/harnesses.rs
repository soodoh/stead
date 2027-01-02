//! The running Harnesses: one runner per Thread whose Harness has a process, started by the
//! first command for it, or with Steady when the last one left the process running, and gone
//! when the process ends.
//!
//! Steady is crash-only, so a runner keeps nothing it can't read back from the database:
//!
//! - `launch` starts a process in a holder, which the registry has before the holder exists;
//! - `runner` moves records from the holder and commands to it;
//! - [`replacement`] decides when a process that runs with something old is replaced;
//! - [`catch_up`] detects and imports Turns another program added to a Thread's session;
//! - [`adapter`] is whichever adapter the process's Harness needs;
//! - `incompatible` stops a holder that Steady can't speak to;
//! - `ingest` is the transaction that commits what a batch of both changed;
//! - `recovery` has the agent go on after its holder was lost or stopped.

use std::collections::BTreeMap;
use std::io;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use stead_protocol::thread_log::ThreadId;

use crate::attachments::AttachmentFiles;
use crate::checkpoints;
use crate::connections::Clock;
use crate::database::{Database, checkpoints as db_checkpoints, holders, outbox};
use crate::mcp::McpServer;
use crate::paths::Paths;
use crate::profile::ProfileSource;
use crate::threads::lifecycle::DeletedThread;
use crate::upgrade::Upgrader;
use crate::worktrees::{self, Worktrees};

pub mod adapter;
pub mod catch_up;
pub(crate) mod incompatible;
mod ingest;
pub(crate) use ingest::Ids;
#[cfg(test)]
pub(crate) use ingest::{ProcessEnd, end_process, record_events};
pub use ingest::{settle_stopped, settle_stopped_by_user};
mod launch;
pub(crate) use launch::{
    apply_spawn_home_var, direct_command, home_variable, stage as stage_state_file,
    write_home_files,
};
pub use launch::{can_resume, sign_in};
mod recovery;
pub mod replacement;
mod runner;

use runner::{Recovering, Runner};

/// How long the start waits for the holders to be recovered. It is half of what `steady start`
/// and `stead` wait for Steady, so one stuck holder can't keep every client out.
const RECOVERY_TIMEOUT: Duration = Duration::from_secs(5);

/// What every runner works with.
pub struct Context {
    /// The database.
    pub database: Arc<Database>,
    /// Tells the time.
    pub clock: Clock,
    /// Where the holders' sockets and spools go.
    pub paths: Paths,
    /// The `steady` that runs as each holder.
    pub steady_binary: PathBuf,
    /// The Harness profiles.
    pub profiles: ProfileSource,
    /// Upgrades Steady, but not while a holder is starting.
    pub upgrader: Arc<Upgrader>,
    /// Makes a missing Worktree again before a Turn starts there.
    pub worktrees: Arc<Worktrees>,
    /// Steady's caller-bound MCP server.
    pub mcp: Arc<McpServer>,
    /// The Attachments' files, for the images that tools return.
    pub attachment_files: Arc<AttachmentFiles>,
    /// Whether automatic Turn 1 title generation and refinement are enabled.
    pub auto_titles: bool,
}

#[cfg(test)]
impl Context {
    fn for_test(
        database: Database,
        profiles: ProfileSource,
        paths: Paths,
        lock: crate::lock::InstanceLock,
        now: stead_protocol::Timestamp,
    ) -> Self {
        let database = Arc::new(database);
        let clock: Clock = Arc::new(move || now);
        let upgrader = Arc::new(Upgrader::new(lock));
        let worktrees = Worktrees::new(crate::worktrees::Context {
            database: Arc::clone(&database),
            clock: Arc::clone(&clock),
            paths: paths.clone(),
            profiles: profiles.clone(),
            upgrader: Arc::clone(&upgrader),
            requests: Arc::default(),
        });
        let attachment_files = AttachmentFiles::new(Arc::clone(&database));
        Self {
            attachment_files: Arc::new(attachment_files.unwrap()),
            database,
            clock,
            paths,
            steady_binary: PathBuf::from("steady"),
            profiles,
            upgrader,
            worktrees: Arc::new(worktrees.unwrap()),
            mcp: Arc::new(McpServer::v1()),
            auto_titles: true,
        }
    }
}

/// What the supervisor is told.
enum Event {
    /// A Thread's Harness was sent a command, or is to be replaced.
    CommandAccepted(ThreadId),
    /// The settings changed.
    SettingsChanged,
    /// A Thread was permanently deleted, so its runner and its holders are to end (and its
    /// Worktree removed if requested and unused).
    ThreadDeleted(DeletedThread),
    /// A Thread's runner is done.
    RunnerEnded(ThreadId),
    /// Steady is stopping.
    Stop,
}

/// Where the commits say which Threads' Harnesses were sent commands.
#[derive(Clone)]
pub struct Notifier(Sender<Event>);

impl Notifier {
    /// Says that this Thread's outbox has a new command. It never blocks.
    pub fn command_accepted(&self, thread_id: &ThreadId) {
        // It fails only when Steady is stopping, and then the command waits for the next one.
        let _ = self.0.send(Event::CommandAccepted(thread_id.clone()));
    }

    /// Says that the settings changed, and any Harness profile with them. It never blocks.
    pub fn settings_changed(&self) {
        let _ = self.0.send(Event::SettingsChanged);
    }

    /// Says that a Thread was permanently deleted, so its runner and its holders are to end (and
    /// its Worktree removed if requested and unused). It never blocks.
    pub fn thread_deleted(&self, deleted: DeletedThread) {
        let _ = self.0.send(Event::ThreadDeleted(deleted));
    }
}

/// The [`Notifier`]'s other end, for [`Harnesses::recover`].
pub struct Notifications(Receiver<Event>);

/// A notifier, which the database needs before the Harnesses can have the database.
pub fn notifier() -> (Notifier, Notifications) {
    let (events, inbox) = mpsc::channel();
    (Notifier(events), Notifications(inbox))
}

/// Runs the Harnesses until it is dropped. That leaves their holders running, for the next
/// Steady.
pub struct Harnesses {
    notifier: Notifier,
    supervisor: Option<JoinHandle<()>>,
}

impl Harnesses {
    /// Takes over the holders the last Steady left, with a runner for each, and starts one for
    /// every Thread that `notifications` names from now on.
    ///
    /// It returns once the Thread logs have everything the holders that are there had spooled,
    /// and the others are recorded as lost. A runner that can't get there goes on trying after
    /// `RECOVERY_TIMEOUT`. Holders that the registry doesn't know are left alone.
    pub fn recover(
        context: Context,
        notifier: &Notifier,
        notifications: Notifications,
    ) -> io::Result<Self> {
        let mut supervisor = Supervisor {
            context: Arc::new(context),
            events: notifier.0.clone(),
            runners: BTreeMap::new(),
            cleanups: Vec::new(),
        };
        if let Err(error) = checkpoints::sync_unsynced_refs(
            &supervisor.context.database,
            Some(&supervisor.context.upgrader),
        ) {
            tracing::warn!(%error, "cannot sync pending checkpoint refs during recovery");
        }
        let (open, deleted) = supervisor
            .context
            .database
            .read(|connection| {
                let mut deleted = holders::deleted_threads(connection)?;
                deleted.extend(db_checkpoints::deleted_threads(connection)?);
                Ok((holders::open_for_threads(connection)?, deleted))
            })
            .map_err(io::Error::other)?;
        let (recovering, recovered) = mpsc::channel();
        for holder in open {
            let Some(thread_id) = holder.thread_id().cloned() else {
                continue;
            };
            if deleted.contains(&thread_id) {
                continue;
            }
            tracing::info!(holder_id = %holder.id, state = ?holder.state, "recovering a holder");
            supervisor.start_runner(thread_id, Some(recovering.clone()));
        }
        drop(recovering);
        for thread_id in deleted {
            supervisor.end_deleted(DeletedThread {
                thread_id,
                worktree_id: None,
                remove_worktree: false,
            });
        }
        let supervisor = thread::Builder::new()
            .name("steady-harnesses".to_owned())
            .spawn(move || supervisor.run(&notifications.0))?;
        // Nothing is ever sent: the channel closes when the last runner has recovered.
        if recovered.recv_timeout(RECOVERY_TIMEOUT) == Err(RecvTimeoutError::Timeout) {
            tracing::error!("some holders aren't recovered yet; going on without them");
        }
        Ok(Self {
            notifier: notifier.clone(),
            supervisor: Some(supervisor),
        })
    }

    /// Has every Thread with something in its outbox go on with it.
    pub fn resume(&self, database: &Database) -> rusqlite::Result<()> {
        for thread_id in database.read(outbox::threads)? {
            self.notifier.command_accepted(&thread_id);
        }
        Ok(())
    }
}

impl Drop for Harnesses {
    fn drop(&mut self) {
        let _ = self.notifier.0.send(Event::Stop);
        if let Some(supervisor) = self.supervisor.take() {
            let _ = supervisor.join();
        }
    }
}

/// Keeps at most one runner per Thread.
struct Supervisor {
    context: Arc<Context>,
    events: Sender<Event>,
    runners: BTreeMap<ThreadId, RunnerHandle>,
    /// What ends the runners and the holders of deleted Threads.
    cleanups: Vec<JoinHandle<()>>,
}

struct RunnerHandle {
    control: runner::Control,
    thread: JoinHandle<()>,
}

impl Supervisor {
    fn run(&mut self, inbox: &Receiver<Event>) {
        if let Err(error) = self.end_exited() {
            tracing::error!(%error, "cannot end the holders that have done their work");
        }
        while let Ok(event) = inbox.recv() {
            match event {
                Event::CommandAccepted(thread_id) => match self.runners.get(&thread_id) {
                    // One that is about to end leaves the command for `runner_ended`.
                    Some(runner) => runner.control.nudge(),
                    None => self.start_runner(thread_id, None),
                },
                Event::SettingsChanged => {
                    let profiles = self.context.profiles.current();
                    let now = (self.context.clock)();
                    if let Err(error) = self.context.database.write(move |tx| {
                        crate::harnesses::replacement::clear_obsolete_replace_now(tx, &profiles)?;
                        crate::threads::index::publish_all(tx, &profiles, now)
                    }) {
                        tracing::error!(
                            %error,
                            "cannot republish Threads after settings changed"
                        );
                    }
                    for runner in self.runners.values() {
                        runner.control.settings_changed();
                    }
                }
                Event::ThreadDeleted(deleted) => self.end_deleted(deleted),
                Event::RunnerEnded(thread_id) => self.runner_ended(thread_id),
                Event::Stop => break,
            }
        }
        for runner in self.runners.values() {
            runner.control.stop();
        }
        for runner in std::mem::take(&mut self.runners).into_values() {
            let _ = runner.thread.join();
        }
        for cleanup in std::mem::take(&mut self.cleanups) {
            let _ = cleanup.join();
        }
    }

    /// Ends the holders whose exit the last Steady committed and may not have acknowledged.
    fn end_exited(&self) -> rusqlite::Result<()> {
        let (exited, deleted) = self.context.database.read(|connection| {
            Ok((
                holders::exited_for_threads(connection)?,
                holders::deleted_threads(connection)?,
            ))
        })?;
        for holder in exited {
            // `end_deleted` ends these.
            if holder
                .thread_id()
                .is_none_or(|thread_id| deleted.contains(thread_id))
            {
                continue;
            }
            // A holder takes its socket along once its exit is acknowledged.
            if holder.paths.socket.exists()
                && let Err(error) = runner::acknowledge_exit(&holder.paths.socket, holder.cursor)
            {
                tracing::warn!(holder_id = %holder.id, %error, "cannot end a holder");
            }
        }
        Ok(())
    }

    fn start_runner(&mut self, thread_id: ThreadId, recovering: Option<Recovering>) {
        let (runner, control) = Runner::new(Arc::clone(&self.context), thread_id.clone());
        let ended = Ended {
            events: self.events.clone(),
            thread_id: thread_id.clone(),
        };
        let thread = thread::Builder::new()
            .name("steady-runner".to_owned())
            .spawn(move || {
                let _ended = ended;
                runner.run(recovering);
            });
        match thread {
            Ok(thread) => {
                self.runners
                    .insert(thread_id, RunnerHandle { control, thread });
            }
            Err(error) => tracing::error!(%thread_id, %error, "cannot start a Harness's runner"),
        }
    }

    /// Ends a deleted Thread's runner, then its holders, checkpoint refs, and (when requested and
    /// unused) its Worktree, on a thread of its own. A holder leaves the registry only once it has
    /// ended, so what this can't finish, the next Steady does.
    fn end_deleted(&mut self, deleted: DeletedThread) {
        self.cleanups.retain(|cleanup| !cleanup.is_finished());
        let runner = self.runners.remove(&deleted.thread_id);
        if let Some(runner) = &runner {
            runner.control.stop();
        }
        let context = Arc::clone(&self.context);
        let cleanup = thread::Builder::new()
            .name("steady-cleanup".to_owned())
            .spawn(move || {
                let thread_id = deleted.thread_id;
                if let Some(runner) = runner {
                    let _ = runner.thread.join();
                }
                if let Err(error) = end_holders(&context.database, &thread_id) {
                    tracing::error!(%thread_id, %error, "cannot end a deleted Thread's holders");
                }
                if let Err(error) = checkpoints::cleanup_thread_refs(
                    &context.database,
                    &thread_id,
                    Some(&context.upgrader),
                ) {
                    tracing::warn!(%thread_id, %error, "cannot clean up a deleted Thread's checkpoint refs");
                }
                if deleted.remove_worktree
                    && let Some(worktree_id) = deleted.worktree_id
                    && let Err(error) =
                        worktrees::cleanup::remove_marked(&context.worktrees, worktree_id)
                {
                    tracing::warn!(
                        %thread_id,
                        worktree_id,
                        %error,
                        "cannot remove deleted Thread's Worktree"
                    );
                }
            });
        match cleanup {
            Ok(cleanup) => self.cleanups.push(cleanup),
            Err(error) => tracing::error!(%error, "cannot end a deleted Thread's holders yet"),
        }
    }

    /// Starts the next runner for a Thread that was sent a command its last one didn't see.
    fn runner_ended(&mut self, thread_id: ThreadId) {
        let Some(runner) = self.runners.remove(&thread_id) else {
            return;
        };
        if runner.thread.join().is_err() {
            // Starting it again now could panic forever. The Thread's next command does.
            tracing::error!(%thread_id, "a Harness's runner panicked");
            return;
        }
        // What a Worktree that isn't set up holds back goes on once that is.
        let is_due = self
            .context
            .database
            .read(|connection| outbox::wants_process(connection, &thread_id));
        match is_due {
            Ok(false) => {}
            Ok(true) => self.start_runner(thread_id, None),
            Err(error) => tracing::error!(%thread_id, %error, "cannot read a Thread's outbox"),
        }
    }
}

/// Ends every holder of a deleted Thread, whose runner has ended, and forgets it.
fn end_holders(database: &Database, thread_id: &ThreadId) -> rusqlite::Result<()> {
    for holder in database.read(|connection| holders::of_thread(connection, thread_id))? {
        if let Err(error) = runner::end_holder(&holder) {
            tracing::warn!(holder_id = %holder.id, %error, "cannot stop a deleted Thread's holder");
            continue;
        }
        database.write(move |tx| holders::delete(tx, &holder.id))?;
    }
    Ok(())
}

/// Says that a runner has ended when it is dropped, however the runner ended.
struct Ended {
    events: Sender<Event>,
    thread_id: ThreadId,
}

impl Drop for Ended {
    fn drop(&mut self) {
        let _ = self.events.send(Event::RunnerEnded(self.thread_id.clone()));
    }
}
