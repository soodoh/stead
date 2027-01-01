//! The runner of one Harness process: it reads the holder's spool from where the database
//! has got to, and sends the holder what the outbox holds.
//!
//! It uses the adapter itself rather than `stead-harness`'s stream driver, which writes to
//! the Harness as soon as the adapter wants to. Steady must commit first.
//!
//! For each batch it:
//!
//! 1. feeds the records and the newly accepted commands to the adapter;
//! 2. commits what came of them, in one transaction;
//! 3. acknowledges the records to the holder, which drops them;
//! 4. publishes the Thread log entries to the subscribers;
//! 5. sends the holder what the adapter wants written.
//!
//! When anything fails, it drops what it has in memory, connects again and goes on from the
//! database. The holder sends again what wasn't committed, and ignores the commands it
//! already has.
//!
//! Between batches it also has the process [replaced](super::replacement) when the Thread runs on
//! something else now, or ended because the user stopped the Thread. It only ends the process: the supervisor starts another runner for the
//! messages that wait, and that launches the next one.

use std::convert::Infallible;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender, SyncSender};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use stead_harness::agy::AgyReader;
use stead_harness::claude::ClaudeReader;
use stead_harness::reader::ReaderError;
use stead_harness::{
    AdapterOutput, ClockTick, Command, CommandBody, CommandId, Event, EventKind, ExitRequest,
    StateBlob, SwitchCause,
};
use stead_holder::client::{ClientError, HolderClient, HolderReader, HolderWriter};
use stead_holder::paths::{HolderId, HolderPaths};
use stead_holder::protocol::{HolderMessage, Signal};
use stead_holder::spool::{self, LinkId, OutputStream, Record, Seq, SpooledRecord};
use stead_protocol::Timestamp;
use stead_protocol::thread_log::ThreadId;

use super::adapter::HarnessAdapter;
use super::catch_up;
use super::ingest::{
    self, Batch, CapturedEnd, CheckpointSnapshots, ForkAnchorTranslation, PendingRefSync,
    PendingRewindChange, ProcessEnd,
};
use super::replacement::{self, Agenda, Replacement};
use super::{Context, incompatible, launch};
use crate::attachments::{self, ToolImages};
use crate::checkpoints::git as checkpoint_git;
use crate::database::checkpoints::{self as db_checkpoints, PendingStart};
use crate::database::harness_sessions::SessionStart;
use crate::database::holders::{Holder, HolderState};
use crate::database::outbox::Input;
use crate::database::{
    Database, WriteTx, harness_sessions, holders, open_requests, outbox, projects, threads,
    worktrees,
};
use crate::mcp::link::{ShimMessage, decode_shim_frame, encode_server_frame};
use crate::mcp::policy::{self, CallerContext, ThreadOrigin};
use crate::mcp::tools::ProfileSummary;
use crate::mcp::{CallServices, IncomingCall, tool_error_response};
use crate::profile::{Profiles, agy_data_dir};
use crate::{handoff, random};

/// How long a batch waits for more records after its first, so that streamed text doesn't
/// cost a commit per token.
const BATCH_WINDOW: Duration = Duration::from_millis(5);
/// How many bytes of output a batch takes before it is committed whatever comes next.
const BATCH_BYTES: usize = 1024 * 1024;
/// How many messages from the holder wait for the runner before the holder has to.
const QUEUED_MESSAGES: usize = 64;
/// How long a holder may take over each message where the runner reads them itself.
const ANSWER_TIMEOUT: Duration = Duration::from_secs(5);
/// How long after connecting first fails a holder that was being started may still come up. The
/// `steady hold` that starts it outlives the Steady that ran it.
const SPAWN_GRACE: Duration = Duration::from_secs(2);
/// How long the runner waits after a failure, doubled for each in a row up to the most.
const FIRST_RETRY: Duration = Duration::from_millis(10);
const LAST_RETRY: Duration = Duration::from_secs(5);
/// How long a process may take to end once it is asked to, before it is killed.
const EXIT_GRACE: Duration = Duration::from_secs(5);
/// The least the runner waits for the adapter's clock, so that an adapter that always wants the
/// time can't keep it busy.
const SHORTEST_TICK: Duration = Duration::from_millis(10);
/// How often the runner re-reads Steady's clock while a replacement waits for the Harness to start
/// a Turn for Background work that has just ended.
const SETTLE_TICK: Duration = Duration::from_millis(50);
/// How often an active Antigravity process polls `AgyReader` for new child-work records while
/// it has tracked Subagents.
const AGY_CHILD_POLL_INTERVAL: Duration = Duration::from_millis(250);
/// How often an open Antigravity session with no tracked Subagents yet checks
/// `conversation_summaries.db` for newly attached children.
const AGY_DISCOVER_POLL_INTERVAL: Duration = Duration::from_secs(2);

/// Maximum number of concurrent MCP tool call worker threads per Thread runner.
const MAX_INFLIGHT_MCP_CALLS: usize = 32;

/// Held by each runner that recovers a holder when Steady starts, until it has caught up with
/// what the holder had spooled, or has recorded that the holder is lost.
pub type Recovering = Sender<Infallible>;

/// Why the runner has to go back to the database.
pub type Error = Box<dyn std::error::Error + Send + Sync>;

/// What wakes a runner.
enum Wake {
    Message(HolderMessage),
    /// The connection to the holder has ended. Nothing more comes from it.
    Disconnected,
    /// There is a command in the outbox, or Steady is stopping.
    Nudge,
}

/// The supervisor's hold on a runner.
pub struct Control {
    wakes: SyncSender<Wake>,
    stopping: Arc<AtomicBool>,
    settings_dirty: Arc<AtomicBool>,
}

impl Control {
    /// Has the runner look at the outbox. It never blocks: a runner with a full queue looks
    /// again anyway once it gets to what is queued.
    pub fn nudge(&self) {
        let _ = self.wakes.try_send(Wake::Nudge);
    }

    /// Marks settings as changed so the runner refreshes its MCP `tools_cache` if the list
    /// changed, and wakes the runner.
    pub fn settings_changed(&self) {
        self.settings_dirty.store(true, Ordering::Release);
        self.nudge();
    }

    /// Has the runner end soon, leaving its holder running.
    pub fn stop(&self) {
        self.stopping.store(true, Ordering::SeqCst);
        self.nudge();
    }
}

/// How an attempt to run the process went.
enum Attempt {
    /// The process has ended, or there was none to run, or Steady is stopping.
    Done,
    /// The holder dropped the connection.
    Disconnected,
}

/// What a runner carries from one attempt to the next.
struct Progress {
    /// How long to wait if this attempt fails. It starts over with every batch that commits.
    retry: Duration,
    /// Dropped once there is nothing left to recover.
    recovering: Option<Recovering>,
}

/// Runs one Thread's Harness for as long as its process lives.
pub struct Runner {
    context: Arc<Context>,
    thread_id: ThreadId,
    wakes: SyncSender<Wake>,
    inbox: Receiver<Wake>,
    stopping: Arc<AtomicBool>,
    settings_dirty: Arc<AtomicBool>,
}

impl Runner {
    pub fn new(context: Arc<Context>, thread_id: ThreadId) -> (Self, Control) {
        let (wakes, inbox) = mpsc::sync_channel(QUEUED_MESSAGES);
        let stopping = Arc::<AtomicBool>::default();
        let settings_dirty = Arc::<AtomicBool>::default();
        let control = Control {
            wakes: wakes.clone(),
            stopping: Arc::clone(&stopping),
            settings_dirty: Arc::clone(&settings_dirty),
        };
        let runner = Self {
            context,
            thread_id,
            wakes,
            inbox,
            stopping,
            settings_dirty,
        };
        (runner, control)
    }

    /// Runs the Thread's process until it ends, launching it first if there is none.
    pub fn run(&self, recovering: Option<Recovering>) {
        let thread_id = &self.thread_id;
        let mut progress = Progress {
            retry: FIRST_RETRY,
            recovering,
        };
        while !self.is_stopping() {
            match self.attempt(&mut progress) {
                Ok(Attempt::Done) => return,
                Ok(Attempt::Disconnected) => {
                    tracing::warn!(%thread_id, "lost the connection to a holder");
                }
                Err(error) => tracing::error!(%thread_id, %error, "a Harness's runner failed"),
            }
            self.pause(progress.retry);
            progress.retry = (progress.retry * 2).min(LAST_RETRY);
        }
    }

    fn is_stopping(&self) -> bool {
        self.stopping.load(Ordering::SeqCst)
    }

    /// Waits before connecting again. What the outbox gets meanwhile is found after that.
    fn pause(&self, wait: Duration) {
        let until = Instant::now() + wait;
        while !self.is_stopping()
            && let Some(left) = until.checked_duration_since(Instant::now())
        {
            let _ = self.inbox.recv_timeout(left);
        }
    }

    /// Connects to the Thread's process and serves it.
    fn attempt(&self, progress: &mut Progress) -> Result<Attempt, Error> {
        let database = &self.context.database;
        let (running, is_due) = database.read(|connection| {
            if threads::get(connection, &self.thread_id)?.is_none() {
                return Ok((None, false));
            }
            let session = harness_sessions::current(connection, &self.thread_id)?;
            let running = match session.process {
                Some(process) => {
                    holders::get(connection, &process.holder_id)?.map(|holder| (holder, process))
                }
                None => None,
            };
            // Until its Worktree is set up, the Thread's messages wait.
            Ok((running, outbox::wants_process(connection, &self.thread_id)?))
        })?;
        let (process, end_if_gone) = match running {
            Some((holder, process)) => match HarnessAdapter::restore(&process.adapter_state) {
                Ok(adapter) if holder.state == HolderState::Incompatible => {
                    // The last Steady was stopping it.
                    let socket = holder.paths.socket.clone();
                    let process = Process::new(holder.id.clone(), socket, adapter, holder.cursor);
                    return self.replace_holder(process, &holder);
                }
                Ok(adapter) => {
                    let socket = holder.paths.socket;
                    let process = Process::new(holder.id, socket, adapter, holder.cursor);
                    let end_if_gone = match holder.state {
                        HolderState::Spawning => ProcessEnd::NeverCameUp,
                        _ => ProcessEnd::HolderLost,
                    };
                    (process, end_if_gone)
                }
                Err(error) => {
                    let socket = &holder.paths.socket;
                    return self.give_up(holder.id, socket, ProcessEnd::HolderLost, &error);
                }
            },
            None if !is_due => return Ok(Attempt::Done),
            None => {
                if !self.bring_back_worktree()? {
                    return Ok(Attempt::Done);
                }
                catch_up::check_thread(
                    &self.context.database,
                    &self.context.attachment_files,
                    &self.context.profiles,
                    &self.context.clock,
                    &self.thread_id,
                )?;
                match launch::launch(&self.context, &self.thread_id)? {
                    Some(process) => (process, ProcessEnd::HolderLost),
                    None => return Ok(Attempt::Done),
                }
            }
        };
        let grace = match end_if_gone {
            ProcessEnd::NeverCameUp => SPAWN_GRACE,
            _ => Duration::ZERO,
        };
        let connected = self.connect(&process.socket, grace);
        if let Some(version) = incompatible::other_version(&connected) {
            let holder_id = process.holder_id.clone();
            tracing::warn!(thread_id = %self.thread_id, %holder_id, version, "incompatible holder");
            // Should Steady end before it is done, the next one goes on from here.
            let holder = database.write(move |tx| {
                holders::incompatible(tx, &holder_id, Some(version))?;
                holders::get(tx, &holder_id)
            })?;
            return match holder {
                Some(holder) => self.replace_holder(process, &holder),
                None => Ok(Attempt::Done),
            };
        }
        let mut client = match connected {
            Ok(client) => client,
            Err(_) if self.is_stopping() => return Ok(Attempt::Done),
            Err(error) if is_gone(&error) => {
                return self.give_up(process.holder_id, &process.socket, end_if_gone, &error);
            }
            Err(error) => return Err(error.into()),
        };
        let (holder_id, version) = (process.holder_id.clone(), client.protocol_version());
        database.write(move |tx| holders::answered(tx, &holder_id, version))?;
        let spooled = match progress.recovering {
            Some(_) => last_spooled(&mut client)?,
            None => 0,
        };

        let (reader, writer) = client.split();
        let wakes = self.wakes.clone();
        let reading = thread::Builder::new()
            .name("steady-holder".to_owned())
            .spawn(move || forward(reader, &wakes))?;
        let served = self.serve(process, &writer, spooled, progress);
        if served.is_err() {
            // What the reader still has to say must not reach the next attempt. It may be
            // waiting for room to say it.
            writer.shutdown();
            while !reading.is_finished() {
                let _ = self.inbox.recv_timeout(FIRST_RETRY);
            }
            while self.inbox.try_recv().is_ok() {}
        }
        if self.is_stopping() {
            writer.shutdown();
        }
        served
    }

    /// Makes the Thread's Worktree again before a launch, if it is missing. Returns whether the
    /// launch can go on: the Worktree may have to be set up first, or the Thread log says why there
    /// is none.
    fn bring_back_worktree(&self) -> Result<bool, Error> {
        let database = &self.context.database;
        let Some(thread) = database.read(|connection| {
            let Some(thread) = threads::get(connection, &self.thread_id)? else {
                return Ok(None);
            };
            if threads::is_archived(connection, &self.thread_id)?
                || !outbox::wants_process(connection, &self.thread_id)?
            {
                return Ok(None);
            }
            Ok(Some(thread))
        })?
        else {
            return Ok(false);
        };
        let brought_back = {
            let _holding_off = self.context.upgrader.hold_off();
            let worktrees = &self.context.worktrees;
            worktrees.bring_back(Some(&self.thread_id), Path::new(&thread.cwd))
        };
        if let Err(reason) = brought_back {
            // The next Steady goes on with it, and then with the message.
            if self.context.worktrees.requests().is_stopping() {
                return Ok(false);
            }
            let problem = format!("Stead couldn't start the Harness: {reason}");
            ingest::fail_launch(&self.context, &self.thread_id, None, problem)?;
            return Ok(false);
        }
        Ok(!database.read(|connection| worktrees::holds_back(connection, &self.thread_id))?)
    }

    /// Has the process replaced before its next Turn if the Worktree that it runs in is gone. It
    /// can't use another one in the same place, and the next launch makes that.
    fn replace_without_directory(&self) -> Result<(), Error> {
        let database = &self.context.database;
        let worktree =
            database.read(|connection| worktrees::of_thread(connection, &self.thread_id))?;
        if worktree.is_some_and(|worktree| !crate::worktrees::is_there(&worktree)) {
            let thread_id = self.thread_id.clone();
            database.write(move |tx| harness_sessions::mark_process_stale(tx, &thread_id))?;
        }
        Ok(())
    }

    /// Connects to a holder, giving one that isn't there `grace` to come up.
    fn connect(&self, socket: &Path, grace: Duration) -> Result<HolderClient, ClientError> {
        let until = Instant::now() + grace;
        loop {
            match HolderClient::connect(socket) {
                Err(error) if is_gone(&error) && !self.is_stopping() && Instant::now() < until => {
                    self.pause(FIRST_RETRY);
                }
                connected => return connected,
            }
        }
    }

    /// Stops a process whose `holder` is incompatible, and commits everything that the holder spooled.
    /// The next process goes on with what it was doing.
    fn replace_holder(&self, mut process: Process, holder: &Holder) -> Result<Attempt, Error> {
        let (thread_id, holder_id) = (self.thread_id.clone(), holder.id.clone());
        incompatible::stop(&holder.paths.socket, holder.pid)?;
        let (records, end) = match incompatible::drain(&holder.paths.spool, process.cursor) {
            Ok(records) => (records, ProcessEnd::Incompatible),
            Err(error) => {
                tracing::error!(%thread_id, %holder_id, %error, "cannot read a holder's spool");
                (Vec::new(), ProcessEnd::HolderLost)
            }
        };
        let now = (self.context.clock)();
        let profiles = self.context.profiles.current();
        let mut batch = process.digest(records, Vec::new(), now, None)?;
        batch.end.get_or_insert(end);
        batch.tool_images = self
            .context
            .attachment_files
            .store_tool_images(&mut batch.events, now)?;
        batch.checkpoints = self.capture_batch_checkpoints(&Delivers::default(), &batch);
        let auto_titles = self.context.auto_titles;
        let (ref_syncs, changes) = self.context.database.write_unpublished(move |tx| {
            ingest::apply_with_auto_titles(
                tx,
                &thread_id,
                &holder_id,
                &batch,
                &profiles,
                now,
                auto_titles,
            )
        })?;
        self.sync_checkpoint_refs(&ref_syncs);
        self.context.database.publish(&changes);
        remove_files(&holder.paths)?;
        Ok(Attempt::Done)
    }

    /// Stops what is left of a process that Steady can't go on with, and records that it is
    /// lost.
    fn give_up(
        &self,
        holder_id: HolderId,
        socket: &Path,
        end: ProcessEnd,
        reason: &dyn std::error::Error,
    ) -> Result<Attempt, Error> {
        tracing::error!(thread_id = %self.thread_id, %holder_id, %reason, "lost a holder");
        // It fails when the holder has gone, which is the usual reason.
        let _ = stop_holder(socket);
        let checkpoints = self.capture_open_turn_end();
        let (ref_syncs, changes) = ingest::end_process_with_checkpoints(
            &self.context,
            &self.thread_id,
            holder_id,
            end,
            checkpoints,
        )?;
        self.sync_checkpoint_refs(&ref_syncs);
        self.context.database.publish(&changes);
        Ok(Attempt::Done)
    }

    /// Serves the process over one connection. A failed write is no concern here: the
    /// connection is then over, which the reader reports.
    ///
    /// Once it has committed every record up to `spooled`, the process is recovered.
    fn serve(
        &self,
        mut process: Process,
        writer: &HolderWriter,
        spooled: Seq,
        progress: &mut Progress,
    ) -> Result<Attempt, Error> {
        let database = &self.context.database;
        let mut mcp_workers = JoinOnDrop::new();
        let mut last_tools_cache = Vec::new();
        self.settings_dirty.swap(false, Ordering::AcqRel);
        if let Some(encoded) = self.encode_tools_cache()? {
            let _ = writer.broadcast_link(&encoded);
            last_tools_cache = encoded;
        }
        let _ = writer.read_from(process.cursor);
        for input in database.read(|connection| outbox::unwritten(connection, &self.thread_id))? {
            send(writer, &input);
        }
        if process.ending.is_none() && process.adapter.exit_requested() {
            tracing::info!(
                thread_id = %self.thread_id,
                holder_id = %process.holder_id,
                "ending a Harness whose adapter already requested exit"
            );
            process.end(writer, false, ProcessEnd::Exited);
        }
        let agy_reader = if process.adapter.is_agy() {
            let profiles = self.context.profiles.current();
            database.read(|connection| {
                let session = harness_sessions::current_optional(connection, &self.thread_id)?;
                let thread = threads::get(connection, &self.thread_id)?;
                let profile = thread.and_then(|thread| profiles.find(&thread.profile).ok());
                Ok(session
                    .and_then(|s| s.continuation_key)
                    .map(|key| AgyReader::new(agy_data_dir(&key.home_dir, profile.as_ref()))))
            })?
        } else {
            None
        };
        let mut agy_poll = AgyPollSchedule::new(Instant::now());
        let mut arrived = Arrivals::default();
        loop {
            if self.is_stopping() {
                return Ok(Attempt::Done);
            }
            if arrived.out_of_range {
                let reason = io::Error::other("the spool doesn't go on from what was committed");
                let end = ProcessEnd::HolderLost;
                return self.give_up(process.holder_id, &process.socket, end, &reason);
            }
            // If the holder connection already dropped in this batch without a process exit,
            // stop committing before the first `LinkFrame` so spooled MCP calls remain
            // unacknowledged and replay once Steady reconnects with a live `HolderWriter`.
            if arrived.disconnected
                && !arrived.exited
                && let Some(first_link) = arrived
                    .records
                    .iter()
                    .position(|record| matches!(record.record, Record::LinkFrame { .. }))
            {
                arrived.records.truncate(first_link);
            }
            if self.settings_dirty.swap(false, Ordering::AcqRel)
                && !arrived.exited
                && !arrived.disconnected
                && process.ending.is_none()
                && let Some(next) = self.encode_tools_cache()?
                && next != last_tools_cache
            {
                let _ = writer.broadcast_link(&next);
                last_tools_cache = next;
            }
            let mut agenda = if arrived.exited || process.ending.is_some() {
                // What there is to do is for the next process.
                Agenda::default()
            } else {
                self.agenda()?
            };
            // Commit anything our live process just wrote before checking disk for external
            // writes or starting a new Turn, so a Turn the Harness started itself is recorded as
            // live first. An abortable command also never shares a batch with records because its
            // delivery can be aborted, which would lose them.
            if !arrived.records.is_empty()
                && agenda.replacement != Replacement::Stopped
                && let Some(first_abortable) = agenda.commands.iter().position(is_abortable)
            {
                let before_abortable = agenda.commands.drain(..first_abortable).collect();
                let records = std::mem::take(&mut arrived.records);
                let agy = agy_reader.as_ref().map(AgyAccess::fork_only);
                self.ingest(
                    &mut process,
                    records,
                    before_abortable,
                    writer,
                    agy,
                    &mut mcp_workers,
                )?;
                progress.retry = FIRST_RETRY;
                if arrived.disconnected {
                    return Ok(Attempt::Disconnected);
                }
                if progress.recovering.is_some() && process.cursor >= spooled {
                    self.reconcile_open_requests(&process)?;
                    progress.recovering = None;
                }
                agenda = if process.ending.is_some() {
                    Agenda::default()
                } else {
                    self.agenda()?
                };
            }
            if process.ending.is_none()
                && agenda.replacement.allows_messages()
                && agenda.commands.iter().any(needs_eligible_process)
            {
                self.replace_without_directory()?;
                let _ = catch_up::check_thread(
                    &self.context.database,
                    &self.context.attachment_files,
                    &self.context.profiles,
                    &self.context.clock,
                    &self.thread_id,
                )?;
                // Always refresh the agenda after disk I/O: another caller (such as a View open
                // or ThreadSend) may have committed catch-up first or changed replacement state
                // while `check_thread` was reading storage.
                agenda = self.agenda()?;
            }
            let Agenda {
                replacement,
                mut commands,
                awaits_background_work,
                ..
            } = agenda;
            let waits_for_adapter = hold_back_files(&process.adapter, &mut commands);
            let is_due = process.is_due((self.context.clock)());
            let agy_interval = agy_poll_interval(
                agy_reader.is_some(),
                process.ending.is_some(),
                &process.adapter,
            );
            let agy_poll_due = agy_poll.take_due(agy_interval, Instant::now());
            // What agy's children did last counts before the exit settles what is still open. An
            // exit without records was committed before.
            let is_last_batch = arrived.exited && !arrived.records.is_empty();
            let poll_agy = agy_reader.is_some() && (agy_poll_due || is_last_batch);
            if !arrived.records.is_empty() || !commands.is_empty() || is_due || poll_agy {
                let only_if_changed =
                    arrived.records.is_empty() && commands.is_empty() && !is_due && poll_agy;
                let agy = agy_reader.as_ref().map(|reader| AgyAccess {
                    reader,
                    poll: poll_agy,
                    only_if_changed,
                });
                match self.ingest(
                    &mut process,
                    arrived.records,
                    commands,
                    writer,
                    agy,
                    &mut mcp_workers,
                )? {
                    IngestOutcome::Committed => progress.retry = FIRST_RETRY,
                    IngestOutcome::Aborted => {
                        if arrived.disconnected {
                            return Ok(Attempt::Disconnected);
                        }
                        arrived = Arrivals::default();
                        continue;
                    }
                    IngestOutcome::ProcessGone => return Ok(Attempt::Done),
                }
            }
            if arrived.exited {
                return Ok(Attempt::Done);
            }
            if arrived.disconnected {
                return Ok(Attempt::Disconnected);
            }
            if progress.recovering.is_some() && process.cursor >= spooled {
                self.reconcile_open_requests(&process)?;
                progress.recovering = None;
            }
            // What was just read may have ended the Turn, or started one.
            if replacement != Replacement::NotNeeded && process.ending.is_none() {
                let replacement = self.agenda()?.replacement;
                if matches!(replacement, Replacement::Now | Replacement::Stopped) {
                    let thread_id = &self.thread_id;
                    tracing::info!(%thread_id, ?replacement, "ending a Harness's process");
                    process.end(writer, false, ProcessEnd::Replaced);
                }
            }
            process.end_overdue(writer);
            let mut wait = process.next_wake((self.context.clock)());
            let agy_interval = agy_poll_interval(
                agy_reader.is_some(),
                process.ending.is_some(),
                &process.adapter,
            );
            if let Some(poll_wait) = agy_poll.wait_duration(agy_interval, Instant::now()) {
                wait = Some(wait.map_or(poll_wait, |current| current.min(poll_wait)));
            }
            if awaits_background_work && process.ending.is_none() {
                let settles_at = database.read(|connection| {
                    let mapping = harness_sessions::mapping(connection, &self.thread_id)?;
                    Ok(mapping.work_settles_at())
                })?;
                if settles_at.is_some() {
                    wait = Some(wait.map_or(SETTLE_TICK, |current| current.min(SETTLE_TICK)));
                }
            }
            if waits_for_adapter && process.adapter.knows_native_attachments() {
                wait = Some(Duration::ZERO);
            }
            arrived = self.arrivals(process.cursor, wait);
        }
    }

    /// Ensures any approval request or question the recovered adapter still considers open is
    /// surfaced in the Thread log, `open_requests`, `MappingState`, and Environment index with
    /// the same stable request id.
    fn reconcile_open_requests(&self, process: &Process) -> Result<(), Error> {
        let open = process.adapter.open_requests();
        if open.is_empty() {
            return Ok(());
        }
        let now = (self.context.clock)();
        let profiles = self.context.profiles.current();
        let thread_id = self.thread_id.clone();
        self.context.database.write(move |tx| {
            let mut missing = Vec::new();
            for event in open {
                let request_id = match &event.kind {
                    EventKind::ApprovalRequested { request_id, .. }
                    | EventKind::QuestionAsked { request_id, .. } => request_id,
                    _ => continue,
                };
                if open_requests::get(tx, &thread_id, request_id)?.is_none() {
                    missing.push(event);
                }
            }
            if !missing.is_empty() {
                ingest::record_events(tx, &thread_id, &missing, false, &profiles, now)?;
            }
            Ok(())
        })?;
        Ok(())
    }

    /// What to do next with the process.
    fn agenda(&self) -> Result<Agenda, Error> {
        let profiles = self.context.profiles.current();
        let database = &self.context.database;
        let now = (self.context.clock)();
        let read = || {
            database
                .read(|connection| replacement::agenda(connection, &self.thread_id, &profiles, now))
        };
        let agenda = read()?;
        if !agenda.is_switch_due {
            return Ok(agenda);
        }
        // Only time has passed since the last of the Background work ended.
        let (thread_id, profiles) = (self.thread_id.clone(), self.context.profiles.current());
        database.write(move |tx| {
            crate::threads::settle_pending_switch(tx, &thread_id, &profiles, now)
        })?;
        Ok(read()?)
    }

    /// Feeds records and commands to the adapter, commits what came of them, and only then
    /// tells the holder and the subscribers.
    ///
    /// When `commands` includes a [`CommandBody::Prompt`] or [`CommandBody::RewindTo`], the write
    /// transaction re-verifies that this holder still owns an eligible, non-stale process before
    /// committing or sending bytes, closing the TOCTOU window against concurrent catch-up or
    /// session/profile changes. It also re-verifies that the user hasn't taken back or superseded
    /// any abortable command meanwhile.
    fn ingest(
        &self,
        process: &mut Process,
        records: Vec<SpooledRecord>,
        mut commands: Vec<Command>,
        writer: &HolderWriter,
        agy: Option<AgyAccess<'_>>,
        mcp_workers: &mut JoinOnDrop,
    ) -> Result<IngestOutcome, Error> {
        let only_if_changed = agy.is_some_and(|agy| agy.only_if_changed);
        let database = &self.context.database;
        let now = (self.context.clock)();
        let read = !records.is_empty();
        let delivers = Delivers::of(&commands);
        let cursor_before = process.cursor;
        let state_before = only_if_changed
            .then(|| process.adapter.save_state())
            .transpose()?;
        let current_profiles = self.context.profiles.current();
        if delivers.a_prompt {
            database.read(|connection| {
                handoff::add_digest(connection, &self.thread_id, &mut commands)
            })?;
        }
        // Only what the adapter gets has the files in it, not what waits in the outbox.
        let attachment_notices = attachments::embed(&process.adapter, &mut commands);
        let mut batch = process.digest(records, commands, now, agy)?;
        if let Some(before) = state_before
            && batch.events.is_empty()
            && batch.inputs.is_empty()
            && batch.link_frames.is_empty()
            && !batch.mcp_tools_listed
            && batch.end.is_none()
            && batch.exit_request.is_none()
            && batch.adapter_state == before
        {
            return Ok(IngestOutcome::Committed);
        }
        // Should Steady end before the batch is committed, the next one stores the same again.
        batch.tool_images = self
            .context
            .attachment_files
            .store_tool_images(&mut batch.events, now)?;
        batch.fork_translation = self.resolve_fork_anchor_translation(&batch)?;
        batch.checkpoints = self.capture_batch_checkpoints(&delivers, &batch);
        let (thread_id, holder_id) = (self.thread_id.clone(), process.holder_id.clone());
        let auto_titles = self.context.auto_titles;
        let (outcome, changes) = database.write_unpublished(move |tx| {
            apply_batch_with_auto_titles(
                tx,
                &thread_id,
                &holder_id,
                &current_profiles,
                &delivers,
                batch,
                &attachment_notices,
                now,
                auto_titles,
            )
        })?;
        let (batch, ref_syncs) = match outcome {
            IngestTx::Committed(batch, ref_syncs) => (*batch, ref_syncs),
            IngestTx::Aborted(saved_adapter) => {
                process.adapter = HarnessAdapter::restore(&saved_adapter)?;
                process.cursor = cursor_before;
                return Ok(IngestOutcome::Aborted);
            }
            IngestTx::ProcessGone => return Ok(IngestOutcome::ProcessGone),
        };
        self.sync_checkpoint_refs(&ref_syncs);
        let ack_ok = !read || writer.acknowledge(batch.cursor).is_ok();
        if !ack_ok && batch.end.is_some() {
            // Any other batch is acknowledged with the next one, but this is the last.
            let _ = acknowledge_exit(&process.socket, batch.cursor);
        }
        if batch.end.is_some() || !ack_ok || self.is_stopping() {
            mcp_workers.signal_stop();
        }
        database.publish(&changes);
        for input in &batch.inputs {
            send(writer, input);
        }
        // Link frames are dispatched only after the batch commits and its cursor is acknowledged so
        // non-idempotent tools (`delegate_task`, `send_to_user`, `request_secret`) run at most once
        // per spooled record. Skip them when the Harness already exited in the same batch (the
        // holder exit has been acknowledged and its link sockets are closing) or when acknowledging
        // failed on a dead holder socket (`!ack_ok`, so replies could not be delivered). If Steady
        // crashes mid-handler, the shim's deadline timeout reports that the call won't run again
        // unless Steady had already started it (ADR 0012).
        if batch.end.is_none() && ack_ok {
            for (link, bytes) in batch.link_frames {
                self.dispatch_link_frame(&process.holder_id, link, bytes, writer, mcp_workers);
            }
        }
        if let Some(ExitRequest { reason, force }) = batch.exit_request {
            tracing::info!(thread_id = %self.thread_id, reason, force, "ending a Harness");
            process.end(writer, force, ProcessEnd::Exited);
        }
        Ok(IngestOutcome::Committed)
    }

    /// Captures git workspace snapshots outside SQLite for any Turn boundaries in `batch` (or
    /// right before a `Prompt` is sent to the Harness). Skips cleanly outside git repos.
    fn capture_batch_checkpoints(&self, delivers: &Delivers, batch: &Batch) -> CheckpointSnapshots {
        let turn_start_count = batch
            .events
            .iter()
            .filter(|event| {
                event.scope.is_none() && matches!(event.kind, EventKind::TurnStarted { .. })
            })
            .count();
        let has_turn_start = turn_start_count > 0;
        let has_non_message_start = batch.events.iter().any(|event| {
            event.scope.is_none()
                && matches!(
                    &event.kind,
                    EventKind::TurnStarted { cause }
                        if !matches!(cause, stead_harness::TurnCause::Message)
                )
        });
        let has_turn_finish = batch.events.iter().any(|event| {
            event.scope.is_none() && matches!(event.kind, EventKind::TurnFinished { .. })
        });
        let might_end_open_turn = batch.end.is_some();
        if !delivers.a_prompt && !has_turn_start && !has_turn_finish && !might_end_open_turn {
            return CheckpointSnapshots::default();
        }
        let state = self.context.database.read(|connection| {
            let Some(thread) = threads::get(connection, &self.thread_id)? else {
                return Ok(None);
            };
            let existing_pending = db_checkpoints::pending_start(connection, &self.thread_id)?;
            let open_turn_id = harness_sessions::mapping(connection, &self.thread_id)?
                .visible_turn_id()
                .cloned();
            let open_cp = match &open_turn_id {
                Some(turn_id) => db_checkpoints::get(connection, &self.thread_id, turn_id)?,
                None => None,
            };
            Ok(Some((thread.cwd, existing_pending, open_cp)))
        });
        let Ok(Some((cwd, existing_pending, open_cp))) = state else {
            return CheckpointSnapshots::default();
        };
        let upgrader = Some(self.context.upgrader.as_ref());
        let wt = match checkpoint_git::resolve_work_tree(Path::new(&cwd), upgrader) {
            Ok(Some(wt)) => wt,
            Ok(None) => return CheckpointSnapshots::default(),
            Err(error) => {
                tracing::debug!(thread_id = %self.thread_id, %cwd, %error, "cannot inspect git repo for checkpoints");
                return CheckpointSnapshots::default();
            }
        };

        let mut snapshots = CheckpointSnapshots::default();
        if delivers.a_prompt {
            let pin = checkpoint_git::pending_start_ref(&self.thread_id);
            match checkpoint_git::capture_snapshot(
                &wt.top_level,
                Some(pin.as_str()),
                "stead turn start checkpoint",
                upgrader,
            ) {
                Ok(Some(snap)) => {
                    snapshots.pending_start = Some(PendingStart {
                        repo: snap.repo,
                        commit_oid: snap.commit_oid,
                        head_oid: snap.head_oid,
                        reflog_count: snap.reflog_count,
                    });
                }
                Ok(None) => return CheckpointSnapshots::default(),
                Err(error) => {
                    tracing::warn!(thread_id = %self.thread_id, %error, "cannot capture pre-prompt checkpoint");
                }
            }
        }

        let pending_count =
            usize::from(existing_pending.is_some() || snapshots.pending_start.is_some());
        let need_turn_start =
            has_turn_start && (has_non_message_start || turn_start_count > pending_count);
        if need_turn_start {
            let pin = (existing_pending.is_none() && snapshots.pending_start.is_none())
                .then(|| checkpoint_git::pending_start_ref(&self.thread_id));
            match checkpoint_git::capture_snapshot(
                &wt.top_level,
                pin.as_ref().map(|r| r.as_str()),
                "stead turn start checkpoint",
                upgrader,
            ) {
                Ok(Some(snap)) => {
                    snapshots.turn_start_pinned = pin.is_some();
                    snapshots.turn_start = Some(PendingStart {
                        repo: snap.repo,
                        commit_oid: snap.commit_oid,
                        head_oid: snap.head_oid,
                        reflog_count: snap.reflog_count,
                    });
                }
                Ok(None) => return snapshots,
                Err(error) => {
                    tracing::warn!(thread_id = %self.thread_id, %error, "cannot capture Turn start checkpoint");
                }
            }
        }

        let has_turn_for_exit = open_cp.is_some()
            || has_turn_start
            || existing_pending.is_some()
            || snapshots.pending_start.is_some();
        let need_turn_end = has_turn_finish || (might_end_open_turn && has_turn_for_exit);
        if need_turn_end {
            let (start_head, start_reflog_count) = open_cp
                .as_ref()
                .map(|cp| (cp.start_head.as_deref(), cp.start_reflog_count))
                .or_else(|| {
                    existing_pending
                        .as_ref()
                        .map(|p| (p.head_oid.as_deref(), p.reflog_count))
                })
                .or_else(|| {
                    snapshots
                        .turn_start
                        .as_ref()
                        .map(|p| (p.head_oid.as_deref(), p.reflog_count))
                })
                .or_else(|| {
                    snapshots
                        .pending_start
                        .as_ref()
                        .map(|p| (p.head_oid.as_deref(), p.reflog_count))
                })
                .unwrap_or((None, u64::MAX));
            snapshots.turn_end = self.capture_turn_end_snapshot(
                &wt.top_level,
                start_head,
                start_reflog_count,
                upgrader,
            );
        }
        snapshots
    }

    /// Captures a Turn-end snapshot when a holder is lost mid-Turn (or after a prompt was delivered
    /// before `TurnStarted`) so the interrupted Turn still records its `end` checkpoint and
    /// `turn_diff`.
    fn capture_open_turn_end(&self) -> CheckpointSnapshots {
        let state = self.context.database.read(|connection| {
            let Some(thread) = threads::get(connection, &self.thread_id)? else {
                return Ok(None);
            };
            if let Some(turn_id) = harness_sessions::mapping(connection, &self.thread_id)?
                .visible_turn_id()
                .cloned()
                && let Some(cp) = db_checkpoints::get(connection, &self.thread_id, &turn_id)?
            {
                return Ok(Some((thread.cwd, cp.start_head, cp.start_reflog_count)));
            }
            if let Some(pending) = db_checkpoints::pending_start(connection, &self.thread_id)? {
                return Ok(Some((thread.cwd, pending.head_oid, pending.reflog_count)));
            }
            Ok(None)
        });
        let Ok(Some((cwd, start_head, start_reflog_count))) = state else {
            return CheckpointSnapshots::default();
        };
        let upgrader = Some(self.context.upgrader.as_ref());
        let Ok(Some(wt)) = checkpoint_git::resolve_work_tree(Path::new(&cwd), upgrader) else {
            return CheckpointSnapshots::default();
        };
        CheckpointSnapshots {
            turn_end: self.capture_turn_end_snapshot(
                &wt.top_level,
                start_head.as_deref(),
                start_reflog_count,
                upgrader,
            ),
            ..CheckpointSnapshots::default()
        }
    }

    /// Captures a pinned `pending-end` snapshot and classifies pull/merge activity against the
    /// Turn's start head and reflog count.
    fn capture_turn_end_snapshot(
        &self,
        work_tree: &Path,
        start_head: Option<&str>,
        start_reflog_count: u64,
        upgrader: Option<&crate::upgrade::Upgrader>,
    ) -> Option<CapturedEnd> {
        let pin = checkpoint_git::pending_end_ref(&self.thread_id);
        let end_snap = match checkpoint_git::capture_snapshot(
            work_tree,
            Some(pin.as_str()),
            "stead turn end checkpoint",
            upgrader,
        ) {
            Ok(Some(snap)) => snap,
            Ok(None) => return None,
            Err(error) => {
                tracing::warn!(thread_id = %self.thread_id, %error, "cannot capture Turn end checkpoint");
                return None;
            }
        };
        let baseline_reflog = if start_reflog_count == u64::MAX {
            end_snap.reflog_count
        } else {
            start_reflog_count
        };
        let activity = checkpoint_git::detect_turn_activity(
            work_tree,
            start_head,
            baseline_reflog,
            end_snap.head_oid.as_deref(),
            end_snap.reflog_count,
            upgrader,
        );
        Some(CapturedEnd {
            repo: end_snap.repo,
            commit_oid: end_snap.commit_oid,
            head_oid: end_snap.head_oid,
            pulled: activity.pulled,
            merged: activity.merged,
        })
    }

    /// Writes committed checkpoint refs to git before `database.publish` notifies subscribers.
    ///
    /// Coalesces operations per `(thread_id, turn_id, repo)` into one atomic `git update-ref`
    /// transaction and only marks `(thread_id, turn_id)` synced when every sync for that pair
    /// succeeded.
    fn sync_checkpoint_refs(&self, ref_syncs: &[PendingRefSync]) {
        if ref_syncs.is_empty() {
            return;
        }
        let upgrader = Some(self.context.upgrader.as_ref());
        let mut grouped: Vec<(
            ThreadId,
            stead_protocol::thread_log::TurnId,
            String,
            Vec<checkpoint_git::RefOp>,
        )> = Vec::new();
        for sync in ref_syncs {
            if let Some(entry) = grouped.iter_mut().find(|(tid, turn, repo, _)| {
                *tid == sync.thread_id && *turn == sync.turn_id && *repo == sync.repo
            }) {
                entry.3.extend(sync.ops.iter().cloned());
            } else {
                grouped.push((
                    sync.thread_id.clone(),
                    sync.turn_id.clone(),
                    sync.repo.clone(),
                    sync.ops.clone(),
                ));
            }
        }
        let mut succeeded = std::collections::BTreeSet::new();
        let mut failed = std::collections::BTreeSet::new();
        for (thread_id, turn_id, repo, ops) in grouped {
            match checkpoint_git::apply_ref_ops(Path::new(&repo), &ops, upgrader) {
                Ok(()) => {
                    succeeded.insert((thread_id, turn_id));
                }
                Err(error) => {
                    tracing::warn!(
                        %thread_id,
                        %turn_id,
                        %error,
                        "cannot write checkpoint refs to git"
                    );
                    failed.insert((thread_id, turn_id));
                }
            }
        }
        let synced: Vec<_> = succeeded
            .into_iter()
            .filter(|pair| !failed.contains(pair))
            .collect();
        if !synced.is_empty()
            && let Err(error) = self.context.database.write(move |tx| {
                for (thread_id, turn_id) in &synced {
                    db_checkpoints::mark_refs_synced(tx, thread_id, turn_id)?;
                }
                Ok(())
            })
        {
            tracing::warn!(%error, "cannot mark checkpoint refs synced");
        }
    }

    /// Reads Claude's forked transcript outside the write lock to compute any anchor translation
    /// map for a native Claude Fork once its first Turn starts or finishes.
    fn resolve_fork_anchor_translation(
        &self,
        batch: &Batch,
    ) -> Result<Option<ForkAnchorTranslation>, Error> {
        let has_turn_start = batch
            .events
            .iter()
            .any(|event| matches!(event.kind, EventKind::TurnStarted { .. }));
        let has_turn_finish = batch
            .events
            .iter()
            .any(|event| matches!(event.kind, EventKind::TurnFinished { .. }));
        if !batch.saves_session && !has_turn_start && !has_turn_finish {
            return Ok(None);
        }
        let pending = self.context.database.read(|connection| {
            let Some(session) = harness_sessions::current_optional(connection, &self.thread_id)?
            else {
                return Ok(None);
            };
            let Some(limit) = session.fork_anchor_limit else {
                return Ok(None);
            };
            let Some(SessionStart::Fork {
                parent_session_id, ..
            }) = session.start
            else {
                return Ok(None);
            };
            let Some(key) = session.continuation_key.filter(|k| k.harness == "claude") else {
                return Ok(None);
            };
            Ok(Some((limit, parent_session_id, session.native_id, key)))
        })?;
        let Some((limit, parent_session_id, stored_native_id, key)) = pending else {
            return Ok(None);
        };
        let native_id = batch
            .events
            .iter()
            .rev()
            .find_map(|event| match &event.kind {
                EventKind::SessionSwitched {
                    to,
                    cause: SwitchCause::Fork,
                    ..
                } => Some(to.clone()),
                EventKind::SessionStarted { session_id, .. } => Some(session_id.clone()),
                _ => None,
            })
            .or(stored_native_id);
        let Some(native_id) = native_id else {
            return Ok(None);
        };
        let reader = ClaudeReader::new(&key.home_dir);
        match reader.fork_anchor_map(&parent_session_id, &native_id) {
            Ok(map) => Ok(Some(ForkAnchorTranslation { limit, map })),
            Err(ReaderError::SessionNotFound(_)) if !has_turn_finish => Ok(None),
            Err(error) => {
                tracing::debug!(
                    thread_id = %self.thread_id,
                    parent = %parent_session_id,
                    forked = %native_id,
                    %error,
                    "cannot read Claude fork anchor translation map"
                );
                Ok(has_turn_finish.then(|| ForkAnchorTranslation {
                    limit,
                    map: std::collections::BTreeMap::new(),
                }))
            }
        }
    }

    fn encode_tools_cache(&self) -> Result<Option<Vec<u8>>, Error> {
        let Some((origin, project_path)) = self.context.database.read(|connection| {
            let Some(thread) = threads::get(connection, &self.thread_id)? else {
                return Ok(None);
            };
            let project_path = thread
                .project_id
                .as_ref()
                .map(|id| projects::get(connection, id))
                .transpose()?
                .flatten()
                .map(|project| project.path);
            Ok(Some((
                ThreadOrigin::from_parent(thread.parent.as_deref()),
                project_path,
            )))
        })?
        else {
            return Ok(None);
        };
        let profiles = ProfileSummary::from_profiles_for(
            &self.context.profiles.current(),
            project_path.as_deref(),
        );
        let cache = self.context.mcp.tools_cache(origin, &profiles);
        match encode_server_frame(&cache) {
            Ok(bytes) => Ok(Some(bytes)),
            Err(error) => {
                tracing::error!(thread_id = %self.thread_id, %error, "cannot encode MCP tools_cache");
                Ok(None)
            }
        }
    }

    fn dispatch_link_frame(
        &self,
        holder_id: &HolderId,
        link: LinkId,
        bytes: Vec<u8>,
        writer: &HolderWriter,
        workers: &mut JoinOnDrop,
    ) {
        workers.prune();
        let message = match decode_shim_frame(&bytes) {
            Ok(message) => message,
            Err(error) => {
                tracing::warn!(thread_id = %self.thread_id, link, %error, "ignored malformed MCP link frame");
                return;
            }
        };
        let ShimMessage::ToolsCall { deadline, request } = message else {
            return;
        };
        let Some(slot) = workers.try_acquire_slot() else {
            send_tool_error_reply(
                writer,
                link,
                &request,
                "Too many concurrent MCP calls in flight; try again.",
            );
            return;
        };
        let context = Arc::clone(&self.context);
        let thread_id = self.thread_id.clone();
        let holder_id = holder_id.clone();
        let reply_writer = writer.clone();
        let stopping = workers.stopping();
        let spawn_request = request.clone();
        let handle = thread::Builder::new()
            .name("steady-mcp-call".to_owned())
            .spawn(move || {
                let _slot = slot;
                let services = CallServices {
                    database: Arc::clone(&context.database),
                    clock: Arc::clone(&context.clock),
                    paths: context.paths.clone(),
                    profiles: context.profiles.clone(),
                    upgrader: Arc::clone(&context.upgrader),
                    worktrees: Arc::clone(&context.worktrees),
                };
                let db = Arc::clone(&context.database);
                let reply = context.mcp.handle_call(
                    IncomingCall {
                        thread_id: thread_id.clone(),
                        deadline,
                        request,
                        stopping,
                        services: Some(services),
                    },
                    &context.clock,
                    move |caller_id| load_caller_for_holder(&db, caller_id, &holder_id),
                );
                match encode_server_frame(&reply) {
                    Ok(encoded) => {
                        if let Err(error) = reply_writer.reply_link(link, &encoded) {
                            tracing::debug!(%thread_id, link, %error, "cannot send MCP reply to holder");
                        }
                    }
                    Err(error) => {
                        tracing::error!(%thread_id, link, %error, "cannot encode MCP tools_call_response");
                    }
                }
            });
        match handle {
            Ok(handle) => workers.push(handle),
            Err(error) => {
                tracing::error!(thread_id = %self.thread_id, link, %error, "cannot spawn MCP call worker");
                send_tool_error_reply(
                    writer,
                    link,
                    &spawn_request,
                    "Steady could not start a worker for this MCP call.",
                );
            }
        }
    }

    /// Waits for something to arrive, for as long as `wait` if there is a limit, and takes what
    /// else does within the batch's limits. Records up to `cursor` are left out: they are
    /// committed already.
    fn arrivals(&self, cursor: Seq, wait: Option<Duration>) -> Arrivals {
        let mut arrived = Arrivals::default();
        let mut bytes = 0;
        let mut next = match wait {
            Some(wait) => self.inbox.recv_timeout(wait),
            None => self
                .inbox
                .recv()
                .map_err(|_| RecvTimeoutError::Disconnected),
        };
        let until = Instant::now() + BATCH_WINDOW;
        loop {
            match next {
                Ok(Wake::Message(HolderMessage::Record(record))) => {
                    if let Record::Output { bytes: payload, .. }
                    | Record::LinkFrame { bytes: payload, .. } = &record.record
                    {
                        bytes += payload.len();
                    }
                    arrived.exited = matches!(record.record, Record::Exit { .. });
                    if record.seq > cursor {
                        arrived.records.push(record);
                    }
                }
                Ok(Wake::Message(HolderMessage::CursorOutOfRange { .. })) => {
                    arrived.out_of_range = true;
                }
                // The handshake's messages, which can't come again.
                Ok(Wake::Message(_)) => {}
                Ok(Wake::Disconnected) => arrived.disconnected = true,
                Ok(Wake::Nudge) | Err(_) => return arrived,
            }
            let is_whole = arrived.exited || arrived.out_of_range || arrived.disconnected;
            if is_whole || bytes >= BATCH_BYTES {
                return arrived;
            }
            let Some(left) = until.checked_duration_since(Instant::now()) else {
                return arrived;
            };
            next = self.inbox.recv_timeout(left);
        }
    }
}

/// Result of attempting to commit a batch in [`Runner::ingest`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum IngestOutcome {
    /// The batch committed and any adapter inputs were sent to the holder.
    Committed,
    /// The delivery of a message was aborted because the user took it back, or, for a prompt,
    /// because the process became ineligible (stale, leaving its session, or outdated). The adapter
    /// was restored to its saved state.
    Aborted,
    /// The Thread or this holder's session process is no longer in the database.
    ProcessGone,
}

/// Internal result of [`apply_batch`] inside `database.write_unpublished`.
enum IngestTx {
    Committed(Box<Batch>, Vec<PendingRefSync>),
    Aborted(StateBlob),
    ProcessGone,
}

/// How [`Runner::ingest`] and [`Process::digest`] should use the `agy` transcript reader.
#[derive(Clone, Copy)]
pub(super) struct AgyAccess<'a> {
    pub(super) reader: &'a AgyReader,
    /// Whether to poll `agy` child-work transcripts on this batch (vs. only advancing the parent
    /// cursor when a native Fork opens).
    pub(super) poll: bool,
    /// When `true`, skip the database write if the poll produced no events, inputs, or state
    /// change.
    pub(super) only_if_changed: bool,
}

impl<'a> AgyAccess<'a> {
    fn fork_only(reader: &'a AgyReader) -> Self {
        Self {
            reader,
            poll: false,
            only_if_changed: false,
        }
    }

    #[cfg(test)]
    fn poll_all(reader: &'a AgyReader) -> Self {
        Self {
            reader,
            poll: true,
            only_if_changed: false,
        }
    }
}

/// The abortable commands of a batch (`Prompt`, `Steer`, or `RewindTo`).
#[derive(Default)]
struct Delivers {
    abortable: Vec<CommandId>,
    /// Whether any of them starts a Turn (and may need a Handoff digest prepended).
    a_prompt: bool,
    /// Whether any of them requires a non-stale, non-leaving process (`Prompt` or `RewindTo`).
    needs_eligible_process: bool,
}

impl Delivers {
    fn of(commands: &[Command]) -> Self {
        let abortable = commands.iter().filter(|command| is_abortable(command));
        let a_prompt = commands
            .iter()
            .any(|command| matches!(command.body, CommandBody::Prompt { .. }));
        Self {
            abortable: abortable.map(|command| command.id.clone()).collect(),
            a_prompt,
            needs_eligible_process: commands.iter().any(needs_eligible_process),
        }
    }
}

/// Whether the command requires a non-stale, non-leaving process before delivery (`Prompt` or
/// `RewindTo`).
fn needs_eligible_process(command: &Command) -> bool {
    matches!(
        command.body,
        CommandBody::Prompt { .. } | CommandBody::RewindTo { .. }
    )
}

/// Whether the command can be taken back or superseded before delivery, so it never shares a
/// batch with spooled records and aborts cleanly if removed before `apply_batch` commits.
fn is_abortable(command: &Command) -> bool {
    matches!(
        command.body,
        CommandBody::Prompt { .. } | CommandBody::Steer { .. } | CommandBody::RewindTo { .. }
    )
}

/// Commits `batch` in `tx`, or aborts when it `delivers` a prompt or rewind and the current
/// session process is no longer eligible to receive one, or when an abortable command it delivers
/// was taken back or superseded.
#[cfg(test)]
fn apply_batch(
    tx: &mut WriteTx<'_>,
    thread_id: &ThreadId,
    holder_id: &HolderId,
    profiles: &Profiles,
    delivers: &Delivers,
    batch: Batch,
    now: Timestamp,
) -> rusqlite::Result<IngestTx> {
    apply_batch_with_auto_titles(
        tx,
        thread_id,
        holder_id,
        profiles,
        delivers,
        batch,
        &[],
        now,
        true,
    )
}

#[expect(
    clippy::too_many_arguments,
    reason = "ingest transaction context plus delivery guards, attachment notices and auto-titles flag"
)]
fn apply_batch_with_auto_titles(
    tx: &mut WriteTx<'_>,
    thread_id: &ThreadId,
    holder_id: &HolderId,
    profiles: &Profiles,
    delivers: &Delivers,
    mut batch: Batch,
    attachment_notices: &[String],
    now: Timestamp,
    auto_titles: bool,
) -> rusqlite::Result<IngestTx> {
    if !outbox::has_all(tx, &delivers.abortable)? {
        let session = harness_sessions::current_optional(tx, thread_id)?;
        return Ok(match session.and_then(|session| session.process) {
            Some(process) if process.holder_id == *holder_id => {
                IngestTx::Aborted(process.adapter_state)
            }
            _ => IngestTx::ProcessGone,
        });
    }
    if delivers.needs_eligible_process {
        if threads::get(tx, thread_id)?.is_none() {
            return Ok(IngestTx::ProcessGone);
        }
        let Some(session) = harness_sessions::current_optional(tx, thread_id)? else {
            return Ok(IngestTx::ProcessGone);
        };
        let Some(current_process) = session.process else {
            return Ok(IngestTx::ProcessGone);
        };
        if current_process.holder_id != *holder_id {
            return Ok(IngestTx::ProcessGone);
        }
        if current_process.stale
            || !replacement::agenda(tx, thread_id, profiles, now)?
                .replacement
                .allows_messages()
        {
            return Ok(IngestTx::Aborted(current_process.adapter_state));
        }
    }
    let cleared_for_stop =
        !batch.inputs.is_empty() && harness_sessions::mapping(tx, thread_id)?.is_stopping();
    if cleared_for_stop {
        // The adapter can still hold a message that the Stop ended, and the Harness mustn't get it
        // before its process is gone.
        batch.inputs.clear();
    }
    let ref_syncs = ingest::apply_with_auto_titles(
        tx,
        thread_id,
        holder_id,
        &batch,
        profiles,
        now,
        auto_titles,
    )?;
    if !cleared_for_stop {
        for text in attachment_notices {
            crate::threads::add_notice(
                tx,
                thread_id,
                stead_protocol::thread_log::NoticeLevel::Warning,
                text,
                now,
            )?;
        }
    }
    Ok(IngestTx::Committed(Box::new(batch), ref_syncs))
}

/// Polling interval for `AgyReader` child work: 250ms while Subagents are tracked or a started one
/// isn't named yet, 2s for an open session with neither, and `None` when there is no reader, the process is
/// ending, the session is not open yet, or the adapter is not `agy`.
fn agy_poll_interval(has_reader: bool, ending: bool, adapter: &HarnessAdapter) -> Option<Duration> {
    if !has_reader || ending {
        return None;
    }
    if adapter.has_agy_child_work() {
        Some(AGY_CHILD_POLL_INTERVAL)
    } else if adapter.agy_session_id().is_some() {
        Some(AGY_DISCOVER_POLL_INTERVAL)
    } else {
        None
    }
}

/// Tracks the next `AgyReader` child-work poll deadline and clamps it immediately when
/// transitioning from slower discovery polling (2s) to active-subagent polling (250ms).
struct AgyPollSchedule {
    next_poll: Instant,
}

impl AgyPollSchedule {
    fn new(now: Instant) -> Self {
        Self { next_poll: now }
    }

    fn take_due(&mut self, interval: Option<Duration>, now: Instant) -> bool {
        let Some(interval) = interval else {
            return false;
        };
        if now >= self.next_poll {
            self.next_poll = now + interval;
            true
        } else {
            false
        }
    }

    fn wait_duration(&mut self, interval: Option<Duration>, now: Instant) -> Option<Duration> {
        let interval = interval?;
        let max_next = now + interval;
        if self.next_poll > max_next {
            self.next_poll = max_next;
        }
        Some(self.next_poll.saturating_duration_since(now))
    }
}

/// Loads the MCP [`CallerContext`] for `thread_id` bound to `holder_id`.
///
/// Fails closed when `thread_id`'s current Harness session has no live process owned by
/// `holder_id` (for example after the process exited or was replaced by another holder), so a
/// racing MCP worker can never fall back to widened Thread options without the ended holder's
/// `runs_with` cap. Falls back to Thread options only when the matching live process has
/// `runs_with == None` (legacy pre-migration rows).
fn load_caller_for_holder(
    database: &Database,
    thread_id: &ThreadId,
    holder_id: &HolderId,
) -> Result<Option<CallerContext>, String> {
    database
        .read(|connection| {
            let Some(thread) = threads::get(connection, thread_id)? else {
                return Ok(Ok(None));
            };
            let Some(process) = harness_sessions::current_optional(connection, thread_id)?
                .and_then(|session| session.process)
                .filter(|process| process.holder_id == *holder_id)
            else {
                return Ok(Err(
                    "calling Harness process is no longer running".to_owned()
                ));
            };
            let archived = threads::is_archived(connection, thread_id)?;
            let delegation_depth = threads::delegation_depth(connection, thread_id)?;
            // While a mid-Turn option widening or profile switch waits for process replacement,
            // cap this holder to the stricter of what the Thread wants and what the running
            // process actually runs with.
            let runs_with = process.runs_with;
            let access_level = policy::cap_access_level(
                runs_with.as_ref().map(|runs| runs.access_level),
                thread.access_level,
            );
            let plan_mode = policy::cap_plan_mode(
                runs_with.as_ref().map(|runs| runs.plan_mode),
                thread.plan_mode,
            );
            Ok(Ok(Some(CallerContext {
                origin: ThreadOrigin::from_parent(thread.parent.as_deref()),
                archived,
                access_level,
                plan_mode,
                delegation_depth,
            })))
        })
        .map_err(|err| err.to_string())?
}

/// Sends an immediate MCP tool error reply for `request`'s JSON-RPC `id` when Steady cannot
/// dispatch a worker thread for it.
fn send_tool_error_reply(
    writer: &HolderWriter,
    link: LinkId,
    request: &serde_json::Value,
    reason: &str,
) {
    let Some(id) = request.get("id").cloned() else {
        return;
    };
    let reply = tool_error_response(id, reason);
    if let Ok(encoded) = encode_server_frame(&reply) {
        let _ = writer.reply_link(link, &encoded);
    }
}

/// Releases one in-flight MCP worker slot when the worker finishes or fails to spawn.
struct InflightSlot(Arc<AtomicUsize>);

impl Drop for InflightSlot {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::AcqRel);
    }
}

/// Tracks spawned MCP call worker threads for one runner connection, signals cancellation to
/// in-flight workers on disconnect or shutdown, and joins them on drop.
struct JoinOnDrop {
    handles: Vec<JoinHandle<()>>,
    inflight: Arc<AtomicUsize>,
    attempt_stopping: Arc<AtomicBool>,
}

impl JoinOnDrop {
    fn new() -> Self {
        Self {
            handles: Vec::new(),
            inflight: Arc::new(AtomicUsize::new(0)),
            attempt_stopping: Arc::new(AtomicBool::new(false)),
        }
    }

    fn stopping(&self) -> Arc<AtomicBool> {
        Arc::clone(&self.attempt_stopping)
    }

    fn signal_stop(&self) {
        self.attempt_stopping.store(true, Ordering::SeqCst);
    }

    fn try_acquire_slot(&self) -> Option<InflightSlot> {
        self.inflight
            .try_update(Ordering::AcqRel, Ordering::Acquire, |current| {
                (current < MAX_INFLIGHT_MCP_CALLS).then_some(current + 1)
            })
            .ok()
            .map(|_| InflightSlot(Arc::clone(&self.inflight)))
    }

    fn prune(&mut self) {
        self.handles.retain(|handle| !handle.is_finished());
    }

    fn push(&mut self, handle: JoinHandle<()>) {
        self.handles.push(handle);
    }
}

impl Drop for JoinOnDrop {
    fn drop(&mut self) {
        self.signal_stop();
        for handle in std::mem::take(&mut self.handles) {
            let _ = handle.join();
        }
    }
}

/// What arrived from the holder.
#[derive(Default)]
struct Arrivals {
    records: Vec<SpooledRecord>,
    /// Whether the last record is the process's exit.
    exited: bool,
    /// Whether the holder can't read its spool from the cursor it was given.
    out_of_range: bool,
    /// Whether the connection has ended.
    disconnected: bool,
}

/// Hands everything the holder sends to the runner, until the connection or the runner ends.
fn forward(mut reader: HolderReader, wakes: &SyncSender<Wake>) {
    loop {
        match reader.next_message() {
            Ok(Some(message)) => {
                if wakes.send(Wake::Message(message)).is_err() {
                    return;
                }
            }
            Ok(None) => break,
            Err(error) => {
                tracing::warn!(%error, "cannot read from a holder");
                break;
            }
        }
    }
    let _ = wakes.send(Wake::Disconnected);
}

/// Leaves the first message with an image or a PDF, and everything after it, in the outbox until the
/// adapter knows whether the Harness takes such files. Returns whether there was one.
fn hold_back_files(adapter: &HarnessAdapter, commands: &mut Vec<Command>) -> bool {
    if adapter.knows_native_attachments() {
        return false;
    }
    let Some(first) = commands.iter().position(attachments::may_embed) else {
        return false;
    };
    commands.truncate(first);
    true
}

fn send(writer: &HolderWriter, input: &Input) {
    let command_id = spool::CommandId::new(input.command_id.as_str());
    if let Err(error) = writer.write_input(command_id, &input.bytes) {
        tracing::warn!(command_id = %input.command_id, %error, "cannot send to a holder");
    }
}

/// Whether a failure to connect means that there is no holder any more. One that is there but
/// refuses still runs its process, and a second beside it would share the Harness session.
fn is_gone(error: &ClientError) -> bool {
    matches!(error, ClientError::Io(error) if matches!(
        error.kind(),
        io::ErrorKind::NotFound | io::ErrorKind::ConnectionRefused
    ))
}

/// The seq of the last record a holder has spooled so far. It must not be streaming yet.
fn last_spooled(holder: &mut HolderClient) -> Result<Seq, ClientError> {
    // The protocol tells it only with a refusal, and no spool ever gets to this cursor.
    holder.read_from(Seq::MAX)?;
    loop {
        match holder.next_message_timeout(ANSWER_TIMEOUT)? {
            Some(HolderMessage::CursorOutOfRange { last, .. }) => return Ok(last),
            Some(_) => {}
            None => return Err(ClientError::UnexpectedEof),
        }
    }
}

/// Acknowledges the exit of a holder's process, which ends the holder, over a connection of
/// its own.
pub fn acknowledge_exit(socket: &Path, exit: Seq) -> Result<(), ClientError> {
    HolderClient::connect(socket)?.acknowledge(exit)
}

/// Kills a holder's process and acknowledges its exit, without looking at what it spooled.
fn stop_holder(socket: &Path) -> Result<(), ClientError> {
    let mut holder = HolderClient::connect(socket)?;
    holder.signal(Signal::Kill)?;
    holder.read_from(0)?;
    while let Some(message) = holder.next_message_timeout(ANSWER_TIMEOUT)? {
        match message {
            HolderMessage::Record(SpooledRecord {
                seq,
                record: Record::Exit { .. },
            }) => return holder.acknowledge(seq),
            HolderMessage::CursorOutOfRange { acknowledged, .. } => {
                holder.read_from(acknowledged)?;
            }
            _ => {}
        }
    }
    Ok(())
}

/// Stops a holder whose Thread is deleted. One that has gone already, however it went, leaves
/// nothing behind.
pub(super) fn end_holder(holder: &Holder) -> Result<(), ClientError> {
    let grace = match holder.state {
        HolderState::Spawning => SPAWN_GRACE,
        _ => Duration::ZERO,
    };
    let until = Instant::now() + grace;
    loop {
        match stop_holder(&holder.paths.socket) {
            Err(error) if is_gone(&error) && Instant::now() < until => thread::sleep(FIRST_RETRY),
            Err(error) if is_gone(&error) => break,
            stopped => return stopped,
        }
    }
    remove_files(&holder.paths)?;
    Ok(())
}

/// Removes the files of a holder that has ended. One that ends in order does that itself.
fn remove_files(HolderPaths { socket, spool }: &HolderPaths) -> io::Result<()> {
    let mut unfinished_spool = spool.clone().into_os_string();
    unfinished_spool.push(".tmp");
    for path in [socket.as_os_str(), spool.as_os_str(), &unfinished_spool] {
        if let Err(error) = fs::remove_file(path)
            && error.kind() != io::ErrorKind::NotFound
        {
            return Err(error);
        }
    }
    Ok(())
}

/// A Harness process, as of the last batch.
pub struct Process {
    holder_id: HolderId,
    socket: PathBuf,
    adapter: HarnessAdapter,
    cursor: Seq,
    /// Set once Steady has asked the process to end.
    ending: Option<Ending>,
}

/// How Steady ends a process.
struct Ending {
    /// What its exit counts as.
    end: ProcessEnd,
    /// When it is killed, unless it has been.
    kill_at: Option<Instant>,
}

impl Process {
    pub fn new(holder_id: HolderId, socket: PathBuf, adapter: HarnessAdapter, cursor: Seq) -> Self {
        Self {
            holder_id,
            socket,
            adapter,
            cursor,
            ending: None,
        }
    }

    /// Asks the process to end, or kills it if that is what `force` says. It gets no more
    /// commands. Its exit then counts as `end`.
    fn end(&mut self, writer: &HolderWriter, force: bool, end: ProcessEnd) {
        let signal = if force {
            Signal::Kill
        } else {
            Signal::Terminate
        };
        let _ = writer.signal(signal);
        let kill_at = (!force).then(|| Instant::now() + EXIT_GRACE);
        self.ending = Some(Ending { end, kill_at });
    }

    /// Kills the process if it has taken too long to end.
    fn end_overdue(&mut self, writer: &HolderWriter) {
        if let Some(ending) = &mut self.ending
            && ending.kill_at.is_some_and(|at| at <= Instant::now())
        {
            tracing::warn!(holder_id = %self.holder_id, "killing a Harness that didn't end");
            let _ = writer.signal(Signal::Kill);
            ending.kill_at = None;
        }
    }

    /// Whether the adapter wants to be told the time.
    fn is_due(&self, now: Timestamp) -> bool {
        let next = self.adapter.next_tick();
        next.is_some_and(|tick| tick.unix_millis() <= now.unix_millis())
    }

    /// How long the runner may wait before the process needs it again, if there is a limit.
    fn next_wake(&self, now: Timestamp) -> Option<Duration> {
        let tick = self.adapter.next_tick().map(|tick| {
            let left = tick.duration_since(ClockTick::from_unix_millis(now.unix_millis()));
            left.unwrap_or_default().max(SHORTEST_TICK)
        });
        let kill_at = self.ending.as_ref().and_then(|ending| ending.kill_at);
        let kill = kill_at.map(|at| at.saturating_duration_since(Instant::now()));
        tick.into_iter().chain(kill).min()
    }

    /// Feeds records and commands to the adapter, and returns what came of them.
    pub(super) fn digest(
        &mut self,
        records: Vec<SpooledRecord>,
        commands: Vec<Command>,
        now: Timestamp,
        agy: Option<AgyAccess<'_>>,
    ) -> Result<Batch, Error> {
        let rewind_before = self.adapter.pending_rewind().cloned();
        let mut written = Vec::new();
        let mut end = None;
        let mut events = Vec::new();
        let mut inputs = Vec::new();
        let mut link_frames = Vec::new();
        let mut mcp_tools_listed = false;
        let mut exit_request = None;
        let mut polled_agy = false;
        for SpooledRecord { seq, record } in records {
            self.cursor = seq;
            match record {
                Record::Output { stream, bytes } => self.feed(stream, &bytes),
                Record::InputWritten { command_id } => {
                    written.push(CommandId::new(command_id.as_str()));
                }
                Record::Exit { status } => {
                    tracing::info!(holder_id = %self.holder_id, ?status, "a Harness exited");
                    end = Some(match &self.ending {
                        Some(ending) => ending.end,
                        None => ProcessEnd::Exited,
                    });
                    if let Some(AgyAccess {
                        reader, poll: true, ..
                    }) = agy
                        && self.adapter.is_agy()
                    {
                        self.drain_outputs(now, &mut events, &mut inputs, &mut exit_request)?;
                        self.advance_agy_fork_cursors(reader, &events);
                        let polled = self.adapter.finish_child_work(reader);
                        self.add_agy_child_work(polled, &mut events);
                        polled_agy = true;
                    }
                    self.adapter
                        .finish_output(stead_harness::OutputStream::Stdout);
                    self.adapter
                        .finish_output(stead_harness::OutputStream::Stderr);
                }
                Record::LinkFrame { link, bytes } => match decode_shim_frame(&bytes) {
                    Ok(ShimMessage::ToolsListed) => {
                        mcp_tools_listed = true;
                    }
                    Ok(ShimMessage::ToolsCall { .. }) => {
                        mcp_tools_listed = true;
                        link_frames.push((link, bytes));
                    }
                    Err(_) => {
                        link_frames.push((link, bytes));
                    }
                },
                Record::Unknown { kind, .. } => {
                    tracing::warn!(kind, "a spool record of an unknown kind");
                }
            }
        }
        let given = commands.iter().map(|command| command.id.clone()).collect();
        for command in commands {
            self.adapter.handle_command(command);
        }
        if self.is_due(now) {
            let now = ClockTick::from_unix_millis(now.unix_millis());
            self.adapter.tick(now);
        }

        self.drain_outputs(now, &mut events, &mut inputs, &mut exit_request)?;
        if let Some(AgyAccess { reader, poll, .. }) = agy
            && self.adapter.is_agy()
        {
            self.advance_agy_fork_cursors(reader, &events);
            if poll && !polled_agy {
                let polled = self.adapter.poll_child_work(reader);
                self.add_agy_child_work(polled, &mut events);
            }
        }
        let rewind_after = self.adapter.pending_rewind().cloned();
        let pending_rewind = match (rewind_before, rewind_after) {
            (Some(previous), None) => PendingRewindChange::Cleared(previous),
            _ => PendingRewindChange::Unchanged,
        };
        Ok(Batch {
            cursor: self.cursor,
            written,
            given,
            held: self.adapter.held_commands(),
            saves_session: self.adapter.has_saved_session(),
            events,
            tool_images: ToolImages::default(),
            inputs,
            link_frames,
            mcp_tools_listed,
            adapter_state: self.adapter.save_state()?,
            pending_rewind,
            fork_translation: None,
            checkpoints: CheckpointSnapshots::default(),
            end,
            exit_request,
        })
    }

    /// When `agy` finishes opening a native Fork, advances the parent cursor past any copied
    /// parent steps before the first child-work poll reads the new transcript.
    fn advance_agy_fork_cursors(&mut self, reader: &AgyReader, events: &[Event]) {
        for event in events {
            if let EventKind::SessionSwitched {
                to,
                cause: SwitchCause::Fork,
                ..
            } = &event.kind
                && let Ok(Some(anchor)) = reader.last_step_anchor(to)
            {
                self.adapter.advance_agy_parent_cursor(anchor);
            }
        }
    }

    fn drain_outputs(
        &mut self,
        now: Timestamp,
        events: &mut Vec<Event>,
        inputs: &mut Vec<Input>,
        exit_request: &mut Option<ExitRequest>,
    ) -> Result<(), Error> {
        while let Some(output) = self.adapter.poll_output() {
            match output {
                AdapterOutput::Event { event } => {
                    events.push(event);
                }
                AdapterOutput::WriteBytes(write) => {
                    let command_id = match write.command_id {
                        Some(id) => id,
                        None => CommandId::new(random::ulid(now)?.to_string()),
                    };
                    inputs.push(Input {
                        command_id,
                        bytes: write.bytes,
                    });
                }
                AdapterOutput::RequestExit(request) => *exit_request = Some(request),
                output => tracing::warn!(?output, "left out what an adapter asked for"),
            }
        }
        Ok(())
    }

    fn add_agy_child_work(&self, polled: Result<Vec<Event>, ReaderError>, events: &mut Vec<Event>) {
        match polled {
            Ok(child_events) => events.extend(child_events),
            Err(error) => {
                tracing::debug!(holder_id = %self.holder_id, %error, "cannot poll agy child work");
            }
        }
    }

    fn feed(&mut self, stream: OutputStream, bytes: &[u8]) {
        let stream = match stream {
            OutputStream::Stdout => stead_harness::OutputStream::Stdout,
            OutputStream::Stderr => {
                let text = String::from_utf8_lossy(bytes);
                tracing::debug!(holder_id = %self.holder_id, %text, "a Harness wrote to stderr");
                stead_harness::OutputStream::Stderr
            }
        };
        self.adapter.feed_output(stream, bytes);
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use stead_harness::{ClaudeAdapter, NativeSessionId};

    use super::*;

    #[test]
    fn prompt_delivery_aborts_atomically_when_the_process_or_the_message_is_no_longer_for_it() {
        use std::sync::Arc;

        use stead_protocol::thread::{AccessLevel, Thread, ThreadState};

        use crate::database::harness_sessions::{SessionProcess, SessionStart};
        use crate::database::holders::{Holder, HolderKind, HolderOwner};
        use crate::database::{Database, MIGRATIONS};
        use crate::profile::ProfileSource;
        use crate::settings::files::SettingsFiles;
        use crate::settings::registry;
        use crate::settings::watch::Watcher;

        let dir = std::env::temp_dir().join(format!("stead-runner-{}", random::uuid().unwrap()));
        fs::create_dir_all(&dir).unwrap();
        let db = Database::open(
            &dir.join("steady.db"),
            &dir.join("progress"),
            MIGRATIONS,
            Timestamp::from_unix_millis(0).unwrap(),
            |_| (),
        )
        .unwrap();
        let files = Arc::new(SettingsFiles::new(
            dir.join("steady.toml"),
            dir.join("secrets.json"),
            registry(),
        ));
        let watcher = Watcher::start(Arc::clone(&files), |_| ()).unwrap();
        let profile_source = ProfileSource {
            settings: watcher.settings().clone(),
            files,
            variables: Arc::new(|name| (name == "HOME").then(|| "/home/dev".into())),
        };
        let profiles = profile_source.current();
        let thread_id = ThreadId::new("t-guard");
        let holder_id = HolderId::new("01JFQ0000000000000000000AC").unwrap();
        let now = Timestamp::from_unix_millis(10).unwrap();
        let adapter = HarnessAdapter::Claude(Box::new(ClaudeAdapter::new(NativeSessionId::new(
            "session-1",
        ))));
        let saved_adapter = adapter.save_state().unwrap();
        let prompt = Command::prompt_text(CommandId::new("cmd-prompt"), "hello");
        let claude_profile = profiles.find("claude").unwrap();
        let thread = Thread {
            id: thread_id.clone(),
            project_id: None,
            cwd: "/".to_owned(),
            title: None,
            state: ThreadState::Idle,
            profile: "claude".to_owned(),
            model: None,
            effort: None,
            model_options: BTreeMap::new(),
            access_level: AccessLevel::FullAccess,
            plan_mode: false,
            parent: None,
        };
        let runs_with = replacement::RunsWith::of(&thread, &claude_profile);
        let continuation_key = profiles.continuation_key(&claude_profile);

        db.write({
            let thread_id = thread_id.clone();
            let holder_id = holder_id.clone();
            let saved_adapter = saved_adapter.clone();
            let prompt = prompt.clone();
            let paths = HolderPaths::from_dirs(&dir, &dir, &holder_id);
            move |tx| {
                threads::create(tx, &thread, Timestamp::from_unix_millis(0).unwrap())?;
                harness_sessions::create_first(tx, &thread_id)?;
                holders::insert(
                    tx,
                    &Holder {
                        id: holder_id.clone(),
                        kind: HolderKind::Pipe,
                        owner: HolderOwner::Thread(thread_id.clone()),
                        paths,
                        pid: None,
                        protocol_version: None,
                        state: HolderState::Running,
                        cursor: 0,
                    },
                )?;
                harness_sessions::start_process(
                    tx,
                    &thread_id,
                    Some(&NativeSessionId::new("session-1")),
                    &continuation_key,
                    &SessionProcess {
                        holder_id,
                        adapter_state: saved_adapter,
                        runs_with: Some(runs_with),
                        stale: false,
                        replace_now: false,
                    },
                )?;
                outbox::push(tx, &thread_id, &prompt)?;
                Ok(())
            }
        })
        .unwrap();

        let make_batch = |saved: &StateBlob| {
            let mut process = Process::new(
                holder_id.clone(),
                PathBuf::new(),
                HarnessAdapter::restore(saved).unwrap(),
                0,
            );
            process
                .digest(Vec::new(), vec![prompt.clone()], now, None)
                .unwrap()
        };

        // 1. Concurrent external catch-up marks the process stale -> prompt delivery aborts
        //    without marking the prompt given or recording input bytes.
        db.write({
            let thread_id = thread_id.clone();
            move |tx| harness_sessions::mark_process_stale(tx, &thread_id)
        })
        .unwrap();
        let batch = make_batch(&saved_adapter);
        let (outcome, _) = db
            .write_unpublished({
                let thread_id = thread_id.clone();
                let holder_id = holder_id.clone();
                let profiles = profile_source.current();
                let delivers = Delivers::of(std::slice::from_ref(&prompt));
                move |tx| apply_batch(tx, &thread_id, &holder_id, &profiles, &delivers, batch, now)
            })
            .unwrap();
        assert!(matches!(outcome, IngestTx::Aborted(ref s) if *s == saved_adapter));
        let accepted = db.read(|c| outbox::accepted(c, &thread_id)).unwrap();
        assert_eq!(accepted.len(), 1, "prompt must remain ungiven in outbox");
        let unwritten = db.read(|c| outbox::unwritten(c, &thread_id)).unwrap();
        assert!(unwritten.is_empty(), "prompt bytes must not be recorded");

        // 2. Concurrent `ThreadFreshSession` sets `next_session` -> prompt delivery also aborts.
        db.write({
            let thread_id = thread_id.clone();
            move |tx| {
                tx.execute(
                    "UPDATE harness_sessions SET process_stale = 0 WHERE thread_id = ?1",
                    [thread_id.as_str()],
                )?;
                threads::set_next_session(tx, &thread_id, Some(SessionStart::Fresh))
            }
        })
        .unwrap();
        let batch = make_batch(&saved_adapter);
        let (outcome, _) = db
            .write_unpublished({
                let thread_id = thread_id.clone();
                let holder_id = holder_id.clone();
                let profiles = profile_source.current();
                let delivers = Delivers::of(std::slice::from_ref(&prompt));
                move |tx| apply_batch(tx, &thread_id, &holder_id, &profiles, &delivers, batch, now)
            })
            .unwrap();
        assert!(matches!(outcome, IngestTx::Aborted(_)));

        // 3. The user takes the message back once the adapter has it -> it is not sent.
        db.write({
            let (thread_id, prompt) = (thread_id.clone(), prompt.clone());
            move |tx| {
                threads::set_next_session(tx, &thread_id, None)?;
                assert!(outbox::take_back(tx, &prompt.id)?);
                Ok(())
            }
        })
        .unwrap();
        let batch = make_batch(&saved_adapter);
        let (outcome, _) = db
            .write_unpublished({
                let thread_id = thread_id.clone();
                let holder_id = holder_id.clone();
                let profiles = profile_source.current();
                let delivers = Delivers::of(std::slice::from_ref(&prompt));
                move |tx| apply_batch(tx, &thread_id, &holder_id, &profiles, &delivers, batch, now)
            })
            .unwrap();
        assert!(matches!(outcome, IngestTx::Aborted(ref s) if *s == saved_adapter));
        let unwritten = db.read(|c| outbox::unwritten(c, &thread_id)).unwrap();
        assert!(unwritten.is_empty(), "the message must not come back");
        db.write({
            let (thread_id, prompt) = (thread_id.clone(), prompt.clone());
            move |tx| outbox::push(tx, &thread_id, &prompt)
        })
        .unwrap();

        // 4. When the process is clean and eligible, prompt delivery commits normally.
        let batch = make_batch(&saved_adapter);
        let (outcome, _) = db
            .write_unpublished({
                let thread_id = thread_id.clone();
                let holder_id = holder_id.clone();
                let profiles = profile_source.current();
                let delivers = Delivers::of(std::slice::from_ref(&prompt));
                move |tx| apply_batch(tx, &thread_id, &holder_id, &profiles, &delivers, batch, now)
            })
            .unwrap();
        assert!(matches!(outcome, IngestTx::Committed(..)));
        let accepted = db.read(|c| outbox::accepted(c, &thread_id)).unwrap();
        assert!(accepted.is_empty(), "prompt should now be marked given");

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn agy_process_digest_polls_child_work_without_duplicating_after_restore() {
        use stead_harness::agy::AgyAdapter;
        use stead_harness::event::SubagentScope;
        use stead_harness::launch::HeadlessSession;

        let home =
            std::env::temp_dir().join(format!("stead-agy-runner-{}", random::uuid().unwrap()));
        let data_dir = home.join("antigravity-cli");
        let child_id = "00000000-0000-4000-8000-000000000002";
        let parent_id = "00000000-0000-4000-8000-000000000001";
        let child_transcript = data_dir
            .join("brain")
            .join(child_id)
            .join(".system_generated/logs/transcript_full.jsonl");
        fs::create_dir_all(child_transcript.parent().unwrap()).unwrap();
        let line = serde_json::json!({
            "step_index": 0,
            "type": "CORTEX_STEP_TYPE_PLANNER_RESPONSE",
            "status": "DONE",
            "created_at": "2026-12-20T18:05:08Z",
            "content": "Child finished."
        });
        fs::write(&child_transcript, format!("{line}\n")).unwrap();
        let conn = rusqlite::Connection::open(data_dir.join("conversation_summaries.db")).unwrap();
        conn.execute_batch(
            "CREATE TABLE conversation_summaries (
                conversation_id TEXT PRIMARY KEY,
                title TEXT NOT NULL,
                workspace_uris TEXT NOT NULL,
                parent_conversation_id TEXT NOT NULL,
                last_modified_time TEXT NOT NULL,
                status TEXT NOT NULL,
                not_fully_idle INTEGER NOT NULL
            );",
        )
        .unwrap();
        conn.execute(
            "INSERT INTO conversation_summaries (
                conversation_id, title, workspace_uris, parent_conversation_id,
                last_modified_time, status, not_fully_idle
             ) VALUES (?1, 'Child', '[]', ?2, '2026-12-20T18:05:08Z', 'CASCADE_RUN_STATUS_IDLE', 0)",
            [child_id, parent_id],
        )
        .unwrap();
        drop(conn);

        let reader = AgyReader::new(&data_dir);
        let holder_id = HolderId::new("01JFQ0000000000000000000AD").unwrap();
        let now = Timestamp::from_unix_millis(10).unwrap();
        let adapter = HarnessAdapter::Agy(Box::new(
            AgyAdapter::new(
                Path::new("/work"),
                HeadlessSession::Resume {
                    session_id: NativeSessionId::new(parent_id),
                },
            )
            .unwrap(),
        ));
        let mut process = Process::new(holder_id.clone(), PathBuf::new(), adapter, 0);
        let first = process
            .digest(
                Vec::new(),
                Vec::new(),
                now,
                Some(AgyAccess::poll_all(&reader)),
            )
            .unwrap();
        assert!(!first.events.is_empty());
        assert!(
            first
                .events
                .iter()
                .all(|e| e.scope == Some(SubagentScope::new(child_id)))
        );

        let restored = HarnessAdapter::restore(&first.adapter_state).unwrap();
        assert!(restored.has_agy_child_work());
        let mut process2 = Process::new(holder_id, PathBuf::new(), restored, 0);
        let second = process2
            .digest(
                Vec::new(),
                Vec::new(),
                now,
                Some(AgyAccess::poll_all(&reader)),
            )
            .unwrap();
        assert!(second.events.is_empty());

        let _ = fs::remove_dir_all(&home);
    }

    #[test]
    fn agy_exit_batch_drains_final_child_work_before_settle_and_keeps_last_anchor() {
        use std::sync::Arc;

        use stead_harness::agy::AgyAdapter;
        use stead_harness::launch::HeadlessSession;
        use stead_harness::{Adapter, Anchor};
        use stead_protocol::thread::{AccessLevel, Thread, ThreadState};
        use stead_protocol::thread_log::{ItemKind, ItemStatus};

        use crate::database::harness_sessions::SessionProcess;
        use crate::database::holders::{Holder, HolderKind, HolderOwner};
        use crate::database::{Database, MIGRATIONS, thread_log};
        use crate::profile::ProfileSource;
        use crate::settings::files::SettingsFiles;
        use crate::settings::registry;
        use crate::settings::watch::Watcher;

        let dir = std::env::temp_dir().join(format!("stead-agy-exit-{}", random::uuid().unwrap()));
        let data_dir = dir.join("antigravity-cli");
        fs::create_dir_all(&data_dir).unwrap();
        let db = Database::open(
            &dir.join("steady.db"),
            &dir.join("progress"),
            MIGRATIONS,
            Timestamp::from_unix_millis(0).unwrap(),
            |_| (),
        )
        .unwrap();
        let files = Arc::new(SettingsFiles::new(
            dir.join("steady.toml"),
            dir.join("secrets.json"),
            registry(),
        ));
        let watcher = Watcher::start(Arc::clone(&files), |_| ()).unwrap();
        let profile_source = ProfileSource {
            settings: watcher.settings().clone(),
            files,
            variables: Arc::new(|name| (name == "HOME").then(|| "/home/dev".into())),
        };
        let profiles = profile_source.current();
        let agy_profile = profiles.find("agy").unwrap();
        let continuation_key = profiles.continuation_key(&agy_profile);

        let parent_id = "00000000-0000-4000-8000-000000000031";
        let child_id = "00000000-0000-4000-8000-000000000032";
        let thread_id = ThreadId::new("t-agy-exit");
        let holder_id = HolderId::new("01JFQ0000000000000000000AE").unwrap();
        let now = Timestamp::from_unix_millis(100).unwrap();

        let mut adapter = AgyAdapter::new(
            Path::new("/work"),
            HeadlessSession::New { session_id: None },
        )
        .unwrap();
        while adapter.poll_output().is_some() {}
        for line in [
            serde_json::json!({
                "jsonrpc": "2.0",
                "id": 0,
                "result": {
                    "protocolVersion": 1,
                    "agentCapabilities": { "sessionCapabilities": { "resume": {} } },
                    "agentInfo": { "name": "Antigravity ACP Server", "version": "1.6.4" },
                    "authMethods": []
                }
            }),
            serde_json::json!({
                "jsonrpc": "2.0",
                "id": 1,
                "result": { "sessionId": parent_id }
            }),
        ] {
            adapter.feed_output(
                stead_harness::OutputStream::Stdout,
                format!("{line}\n").as_bytes(),
            );
            while adapter.poll_output().is_some() {}
        }

        let mut process = Process::new(
            holder_id.clone(),
            PathBuf::new(),
            HarnessAdapter::Agy(Box::new(adapter)),
            0,
        );

        db.write({
            let thread_id = thread_id.clone();
            let holder_id = holder_id.clone();
            let saved = process.adapter.save_state().unwrap();
            let paths = HolderPaths::from_dirs(&dir, &dir, &holder_id);
            move |tx| {
                threads::create(
                    tx,
                    &Thread {
                        id: thread_id.clone(),
                        project_id: None,
                        cwd: "/work".to_owned(),
                        title: None,
                        state: ThreadState::Idle,
                        profile: "agy".to_owned(),
                        model: None,
                        effort: None,
                        model_options: BTreeMap::new(),
                        access_level: AccessLevel::FullAccess,
                        plan_mode: false,
                        parent: None,
                    },
                    now,
                )?;
                harness_sessions::create_first(tx, &thread_id)?;
                holders::insert(
                    tx,
                    &Holder {
                        id: holder_id.clone(),
                        kind: HolderKind::Pipe,
                        owner: HolderOwner::Thread(thread_id.clone()),
                        paths,
                        pid: None,
                        protocol_version: None,
                        state: HolderState::Running,
                        cursor: 0,
                    },
                )?;
                harness_sessions::start_process(
                    tx,
                    &thread_id,
                    Some(&NativeSessionId::new(parent_id)),
                    &continuation_key,
                    &SessionProcess {
                        holder_id,
                        adapter_state: saved,
                        runs_with: None,
                        stale: false,
                        replace_now: false,
                    },
                )
            }
        })
        .unwrap();

        // Batch 1: live invoke_subagent starts `child_id` and parent streams reply at step-6.
        let live_lines = [
            serde_json::json!({
                "jsonrpc": "2.0",
                "method": "session/update",
                "params": {
                    "sessionId": parent_id,
                    "update": {
                        "sessionUpdate": "tool_call",
                        "toolCallId": "call-sub",
                        "name": "invoke_subagent",
                        "kind": "other",
                        "status": "in_progress",
                        "title": "Invoke subagent",
                        "rawInput": { "Role": "Helper", "TypeName": "research", "Prompt": "Check" }
                    }
                }
            }),
            serde_json::json!({
                "jsonrpc": "2.0",
                "method": "session/update",
                "params": {
                    "sessionId": parent_id,
                    "update": {
                        "sessionUpdate": "tool_call_update",
                        "toolCallId": "call-sub",
                        "status": "completed",
                        "rawOutput": { "output": format!("Started {{\"conversationId\":\"{child_id}\"}} successfully.") }
                    }
                }
            }),
            serde_json::json!({
                "jsonrpc": "2.0",
                "method": "session/update",
                "params": {
                    "sessionId": parent_id,
                    "update": {
                        "sessionUpdate": "agent_message_chunk",
                        "content": { "type": "text", "text": "All done." },
                        "messageId": "step-6"
                    }
                }
            }),
        ];
        let live_bytes: Vec<u8> = live_lines
            .iter()
            .flat_map(|v| format!("{v}\n").into_bytes())
            .collect();
        let batch1 = process
            .digest(
                vec![SpooledRecord {
                    seq: 1,
                    record: Record::Output {
                        stream: OutputStream::Stdout,
                        bytes: live_bytes,
                    },
                }],
                Vec::new(),
                now,
                None,
            )
            .unwrap();
        db.write({
            let thread_id = thread_id.clone();
            let holder_id = holder_id.clone();
            let profiles = profile_source.current();
            move |tx| {
                apply_batch(
                    tx,
                    &thread_id,
                    &holder_id,
                    &profiles,
                    &Delivers::default(),
                    batch1,
                    now,
                )?;
                Ok(())
            }
        })
        .unwrap();

        // Disk receives child's transcript + parent's SubagentFinished at step 5 right before exit.
        let parent_transcript = data_dir
            .join("brain")
            .join(parent_id)
            .join(".system_generated/logs/transcript_full.jsonl");
        fs::create_dir_all(parent_transcript.parent().unwrap()).unwrap();
        let parent_lines = [
            serde_json::json!({
                "step_index": 0,
                "type": "PLANNER_RESPONSE",
                "status": "DONE",
                "created_at": "2026-12-20T18:05:00Z",
                "tool_calls": [{ "name": "invoke_subagent", "args": { "Role": "Helper", "TypeName": "research", "Prompt": "Check" } }]
            }),
            serde_json::json!({
                "step_index": 1,
                "type": "GENERIC",
                "status": "DONE",
                "created_at": "2026-12-20T18:05:01Z",
                "content": format!("Started {{\"conversationId\":\"{child_id}\"}} successfully.")
            }),
            serde_json::json!({
                "step_index": 5,
                "type": "SYSTEM_MESSAGE",
                "status": "DONE",
                "created_at": "2026-12-20T18:05:05Z",
                "content": format!("<SYSTEM_MESSAGE>[Message] sender={child_id} content=Child summary</SYSTEM_MESSAGE>")
            }),
            serde_json::json!({
                "step_index": 6,
                "type": "PLANNER_RESPONSE",
                "status": "DONE",
                "created_at": "2026-12-20T18:05:06Z",
                "content": "All done."
            }),
        ];
        fs::write(
            &parent_transcript,
            parent_lines
                .iter()
                .map(|v| format!("{v}\n"))
                .collect::<String>(),
        )
        .unwrap();

        let child_transcript = data_dir
            .join("brain")
            .join(child_id)
            .join(".system_generated/logs/transcript_full.jsonl");
        fs::create_dir_all(child_transcript.parent().unwrap()).unwrap();
        let child_lines = [
            serde_json::json!({
                "step_index": 0,
                "type": "SYSTEM_MESSAGE",
                "status": "DONE",
                "created_at": "2026-12-20T18:05:01Z",
                "content": format!("<SYSTEM_MESSAGE>[Message] sender={parent_id} content=Check</SYSTEM_MESSAGE>")
            }),
            serde_json::json!({
                "step_index": 1,
                "type": "PLANNER_RESPONSE",
                "status": "DONE",
                "created_at": "2026-12-20T18:05:04Z",
                "content": "Real child answer."
            }),
        ];
        fs::write(
            &child_transcript,
            child_lines
                .iter()
                .map(|v| format!("{v}\n"))
                .collect::<String>(),
        )
        .unwrap();

        // Batch 2: process exits (`Record::Exit`) with final agy child-work poll enabled.
        let reader = AgyReader::new(&data_dir);
        let exit_batch = process
            .digest(
                vec![SpooledRecord {
                    seq: 2,
                    record: Record::Exit {
                        status: stead_holder::spool::ExitStatus::Code(0),
                    },
                }],
                Vec::new(),
                now,
                Some(AgyAccess::poll_all(&reader)),
            )
            .unwrap();
        db.write({
            let thread_id = thread_id.clone();
            let holder_id = holder_id.clone();
            let profiles = profile_source.current();
            move |tx| {
                apply_batch(
                    tx,
                    &thread_id,
                    &holder_id,
                    &profiles,
                    &Delivers::default(),
                    exit_batch,
                    now,
                )?;
                Ok(())
            }
        })
        .unwrap();

        let (_, items) = db
            .read(|c| thread_log::snapshot(c, &thread_id))
            .unwrap()
            .unwrap();
        let active_turn_id = items
            .as_slice()
            .iter()
            .find_map(|item| {
                matches!(item.kind, ItemKind::TurnStarted { .. })
                    .then(|| item.turn_id.clone())
                    .flatten()
            })
            .expect("TurnStarted item with turn_id");
        let subagent_item = items
            .as_slice()
            .iter()
            .find_map(|item| match &item.kind {
                ItemKind::SubagentStarted {
                    subagent_id,
                    status,
                    ..
                } => Some((subagent_id.clone(), *status)),
                _ => None,
            })
            .expect("SubagentStarted item");
        assert_eq!(
            subagent_item.1,
            ItemStatus::Completed,
            "final exit poll must mark completed subagent Completed, not Failed"
        );
        let child_msg_pos = items
            .as_slice()
            .iter()
            .position(|item| {
                matches!(item.kind, ItemKind::AssistantMessage { .. })
                    && item.scope.as_ref() == Some(&subagent_item.0)
            })
            .expect("child AssistantMessage");
        let turn_finished_pos = items
            .as_slice()
            .iter()
            .position(|item| matches!(item.kind, ItemKind::TurnFinished { .. }))
            .expect("TurnFinished on exit");
        assert!(
            child_msg_pos < turn_finished_pos,
            "final child events on mid-Turn exit must precede TurnFinished"
        );
        assert_eq!(
            items.as_slice()[child_msg_pos].turn_id.as_ref(),
            Some(&active_turn_id),
            "final child events on mid-Turn exit must carry the interrupted Turn's turn_id"
        );
        let child_assistant_texts: Vec<&str> = items
            .as_slice()
            .iter()
            .filter_map(|item| match &item.kind {
                ItemKind::AssistantMessage { text }
                    if item.scope.as_ref() == Some(&subagent_item.0) =>
                {
                    Some(text.as_str())
                }
                _ => None,
            })
            .collect();
        assert_eq!(
            child_assistant_texts,
            ["Real child answer."],
            "child real AssistantMessage must arrive before SubagentFinished so no fallback duplicate is synthesized"
        );

        let session = db
            .read(|c| harness_sessions::current(c, &thread_id))
            .unwrap();
        assert_eq!(
            session.last_anchor,
            Some(Anchor::agy_step_index("6")),
            "parent-polled SubagentFinished at step 5 must not regress last_anchor backwards from 6"
        );

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn agy_poll_schedule_clamps_when_switching_from_discovery_to_active_subagent() {
        let t0 = Instant::now();
        let mut schedule = AgyPollSchedule::new(t0);

        // Discovery poll fires immediately at t0 and schedules next poll at t0 + 2s.
        assert!(schedule.take_due(Some(AGY_DISCOVER_POLL_INTERVAL), t0));
        assert!(!schedule.take_due(
            Some(AGY_DISCOVER_POLL_INTERVAL),
            t0 + Duration::from_millis(100)
        ));

        // After `ingest` starts tracking a subagent, wait clamps to 250ms instead of staying at ~2s.
        let t1 = t0 + Duration::from_millis(50);
        assert_eq!(
            schedule.wait_duration(Some(AGY_CHILD_POLL_INTERVAL), t1),
            Some(AGY_CHILD_POLL_INTERVAL)
        );
        assert!(schedule.take_due(Some(AGY_CHILD_POLL_INTERVAL), t1 + AGY_CHILD_POLL_INTERVAL));
        // `None` (no reader, ending, or unopened) suppresses periodic polling.
        assert!(!schedule.take_due(None, t1 + Duration::from_secs(10)));
        assert_eq!(schedule.wait_duration(None, t1), None);
    }

    #[test]
    fn load_caller_fails_closed_for_ended_or_replaced_holder_and_respects_stopping_after_widening()
    {
        use std::sync::Arc;

        use serde_json::json;
        use stead_protocol::thread::{AccessLevel, Thread, ThreadState};

        use crate::database::harness_sessions::SessionProcess;
        use crate::database::holders::{Holder, HolderKind, HolderOwner};
        use crate::database::{Database, MIGRATIONS};
        use crate::mcp::McpServer;
        use crate::mcp::link::ServerMessage;
        use crate::mcp::registry::fn_handler;
        use crate::mcp::result::ToolResult;
        use crate::mcp::tools::v1_registry;
        use crate::profile::ProfileSource;
        use crate::settings::files::SettingsFiles;
        use crate::settings::registry;
        use crate::settings::watch::Watcher;

        let dir =
            std::env::temp_dir().join(format!("stead-runner-mcp-{}", random::uuid().unwrap()));
        fs::create_dir_all(&dir).unwrap();
        let db = Database::open(
            &dir.join("steady.db"),
            &dir.join("progress"),
            MIGRATIONS,
            Timestamp::from_unix_millis(0).unwrap(),
            |_| (),
        )
        .unwrap();
        let files = Arc::new(SettingsFiles::new(
            dir.join("steady.toml"),
            dir.join("secrets.json"),
            registry(),
        ));
        let watcher = Watcher::start(Arc::clone(&files), |_| ()).unwrap();
        let profile_source = ProfileSource {
            settings: watcher.settings().clone(),
            files,
            variables: Arc::new(|name| (name == "HOME").then(|| "/home/dev".into())),
        };
        let profiles = profile_source.current();
        let claude_profile = profiles.find("claude").unwrap();
        let continuation_key = profiles.continuation_key(&claude_profile);

        let thread_id = ThreadId::new("t-mcp-race");
        let h1 = HolderId::new("01JFQ0000000000000000000B1").unwrap();
        let h2 = HolderId::new("01JFQ0000000000000000000B2").unwrap();
        let now = Timestamp::from_unix_millis(10_000).unwrap();
        let future = Timestamp::from_unix_millis(60_000).unwrap();
        let clock: crate::connections::Clock = Arc::new(move || now);
        let saved_adapter = HarnessAdapter::Claude(Box::new(ClaudeAdapter::new(
            NativeSessionId::new("session-1"),
        )))
        .save_state()
        .unwrap();

        let narrow_thread = Thread {
            id: thread_id.clone(),
            project_id: None,
            cwd: "/".to_owned(),
            title: None,
            state: ThreadState::Idle,
            profile: "claude".to_owned(),
            model: None,
            effort: None,
            model_options: BTreeMap::new(),
            access_level: AccessLevel::Supervised,
            plan_mode: true,
            parent: None,
        };
        let h1_runs_with = replacement::RunsWith::of(&narrow_thread, &claude_profile);

        db.write({
            let thread_id = thread_id.clone();
            let h1 = h1.clone();
            let h2 = h2.clone();
            let saved_adapter = saved_adapter.clone();
            let continuation_key = continuation_key.clone();
            let p1 = HolderPaths::from_dirs(&dir, &dir, &h1);
            let p2 = HolderPaths::from_dirs(&dir, &dir, &h2);
            move |tx| {
                threads::create(tx, &narrow_thread, now)?;
                harness_sessions::create_first(tx, &thread_id)?;
                for (id, paths) in [(&h1, p1), (&h2, p2)] {
                    holders::insert(
                        tx,
                        &Holder {
                            id: id.clone(),
                            kind: HolderKind::Pipe,
                            owner: HolderOwner::Thread(thread_id.clone()),
                            paths,
                            pid: None,
                            protocol_version: None,
                            state: HolderState::Running,
                            cursor: 0,
                        },
                    )?;
                }
                harness_sessions::start_process(
                    tx,
                    &thread_id,
                    Some(&NativeSessionId::new("session-1")),
                    &continuation_key,
                    &SessionProcess {
                        holder_id: h1,
                        adapter_state: saved_adapter,
                        runs_with: Some(h1_runs_with),
                        stale: false,
                        replace_now: false,
                    },
                )?;
                // Mid-Turn widening on the Thread row while H1 still runs under Supervised + plan.
                let mut widened = narrow_thread.clone();
                widened.access_level = AccessLevel::FullAccess;
                widened.plan_mode = false;
                threads::set_options(tx, &widened)
            }
        })
        .unwrap();

        let invocations = Arc::new(AtomicUsize::new(0));
        let mut reg = v1_registry();
        {
            let invocations = Arc::clone(&invocations);
            reg.set_handler(
                "delegate_task",
                fn_handler(move |ctx, _| {
                    invocations.fetch_add(1, Ordering::SeqCst);
                    ToolResult::text(json!({ "cap": ctx.write_cap }).to_string())
                }),
            );
        }
        let server = McpServer::with_registry(reg);
        let worktree_call = || {
            json!({
                "jsonrpc": "2.0",
                "id": 1,
                "method": "tools/call",
                "params": {
                    "name": "delegate_task",
                    "arguments": { "task": "edit", "isolation": "worktree" }
                }
            })
        };

        // 1. While H1 is live (including after harness_sessions::follow), H1 stays capped at
        //    Supervised + plan_mode: true even though `threads` was widened.
        let ctx = load_caller_for_holder(&db, &thread_id, &h1)
            .unwrap()
            .unwrap();
        assert_eq!(ctx.access_level, AccessLevel::Supervised);
        assert!(ctx.plan_mode);

        db.write({
            let thread_id = thread_id.clone();
            move |tx| {
                harness_sessions::follow(tx, &thread_id, &NativeSessionId::new("session-2"), true)
            }
        })
        .unwrap();
        let ctx_after_follow = load_caller_for_holder(&db, &thread_id, &h1)
            .unwrap()
            .unwrap();
        assert_eq!(ctx_after_follow.access_level, AccessLevel::Supervised);
        assert!(ctx_after_follow.plan_mode);

        // 2. H1 exits (`end_process` clears holder_id and runs_with): load_caller fails closed and
        //    refuses the worktree write instead of collapsing runs_with to None and failing open.
        db.write({
            let thread_id = thread_id.clone();
            move |tx| harness_sessions::end_process(tx, &thread_id)
        })
        .unwrap();
        let ended_err = load_caller_for_holder(&db, &thread_id, &h1).unwrap_err();
        assert!(ended_err.contains("no longer running"), "{ended_err}");
        let ServerMessage::ToolsCallResponse { response } = server.handle_call(
            IncomingCall {
                thread_id: thread_id.clone(),
                deadline: future,
                request: worktree_call(),
                stopping: Arc::new(AtomicBool::new(false)),
                services: None,
            },
            &clock,
            |caller_id| load_caller_for_holder(&db, caller_id, &h1),
        ) else {
            panic!("expected tools_call_response");
        };
        assert_eq!(response["result"]["isError"], true);
        assert!(
            response["result"]["content"][0]["text"]
                .as_str()
                .unwrap()
                .contains("no longer running")
        );
        assert_eq!(invocations.load(Ordering::SeqCst), 0);

        // 3. H2 replaces H1 with widened runs_with: H1 still fails closed; H2 is permitted.
        let wide_thread = db.read(|c| threads::get(c, &thread_id)).unwrap().unwrap();
        let h2_runs_with = replacement::RunsWith::of(&wide_thread, &claude_profile);
        db.write({
            let thread_id = thread_id.clone();
            let h2 = h2.clone();
            let saved_adapter = saved_adapter.clone();
            let continuation_key = continuation_key.clone();
            move |tx| {
                harness_sessions::start_process(
                    tx,
                    &thread_id,
                    Some(&NativeSessionId::new("session-2")),
                    &continuation_key,
                    &SessionProcess {
                        holder_id: h2,
                        adapter_state: saved_adapter,
                        runs_with: Some(h2_runs_with),
                        stale: false,
                        replace_now: false,
                    },
                )
            }
        })
        .unwrap();
        assert!(load_caller_for_holder(&db, &thread_id, &h1).is_err());

        let ServerMessage::ToolsCallResponse { response } = server.handle_call(
            IncomingCall {
                thread_id: thread_id.clone(),
                deadline: future,
                request: worktree_call(),
                stopping: Arc::new(AtomicBool::new(false)),
                services: None,
            },
            &clock,
            |caller_id| load_caller_for_holder(&db, caller_id, &h2),
        ) else {
            panic!("expected tools_call_response");
        };
        assert_eq!(response["result"]["isError"], false);
        assert_eq!(invocations.load(Ordering::SeqCst), 1);

        // 4. Legacy pre-migration row: matching live holder with runs_with == None falls back to
        //    the Thread's options.
        db.write({
            let thread_id = thread_id.clone();
            let h2 = h2.clone();
            move |tx| {
                harness_sessions::start_process(
                    tx,
                    &thread_id,
                    Some(&NativeSessionId::new("session-2")),
                    &continuation_key,
                    &SessionProcess {
                        holder_id: h2,
                        adapter_state: saved_adapter,
                        runs_with: None,
                        stale: false,
                        replace_now: false,
                    },
                )
            }
        })
        .unwrap();
        let legacy_ctx = load_caller_for_holder(&db, &thread_id, &h2)
            .unwrap()
            .unwrap();
        assert_eq!(legacy_ctx.access_level, AccessLevel::FullAccess);
        assert!(!legacy_ctx.plan_mode);

        // 5. stopping == true refuses both before load_caller and right before tool.handler.call.
        let loader_called = Arc::new(AtomicBool::new(false));
        let ServerMessage::ToolsCallResponse { response } = server.handle_call(
            IncomingCall {
                thread_id: thread_id.clone(),
                deadline: future,
                request: worktree_call(),
                stopping: Arc::new(AtomicBool::new(true)),
                services: None,
            },
            &clock,
            |caller_id| {
                loader_called.store(true, Ordering::SeqCst);
                load_caller_for_holder(&db, caller_id, &h2)
            },
        ) else {
            panic!("expected tools_call_response");
        };
        assert_eq!(response["result"]["isError"], true);
        assert!(!loader_called.load(Ordering::SeqCst));
        assert_eq!(invocations.load(Ordering::SeqCst), 1);

        let stopping = Arc::new(AtomicBool::new(false));
        let flip = Arc::clone(&stopping);
        let ServerMessage::ToolsCallResponse { response } = server.handle_call(
            IncomingCall {
                thread_id,
                deadline: future,
                request: worktree_call(),
                stopping,
                services: None,
            },
            &clock,
            |caller_id| {
                let loaded = load_caller_for_holder(&db, caller_id, &h2);
                flip.store(true, Ordering::SeqCst);
                loaded
            },
        ) else {
            panic!("expected tools_call_response");
        };
        assert_eq!(response["result"]["isError"], true);
        assert_eq!(invocations.load(Ordering::SeqCst), 1);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn claude_pending_rewind_stale_batch_does_not_overwrite_newer_rewind() {
        use std::sync::Arc;

        use stead_harness::Anchor;
        use stead_protocol::thread::{AccessLevel, Thread, ThreadState};

        use crate::database::harness_sessions::{SessionProcess, SessionStart};
        use crate::database::holders::{Holder, HolderKind, HolderOwner};
        use crate::database::{Database, MIGRATIONS};
        use crate::profile::ProfileSource;
        use crate::settings::files::SettingsFiles;
        use crate::settings::registry;
        use crate::settings::watch::Watcher;

        let dir = std::env::temp_dir().join(format!(
            "stead-runner-rewind-race-{}",
            random::uuid().unwrap()
        ));
        fs::create_dir_all(&dir).unwrap();
        let db = Database::open(
            &dir.join("steady.db"),
            &dir.join("progress"),
            MIGRATIONS,
            Timestamp::from_unix_millis(0).unwrap(),
            |_| (),
        )
        .unwrap();
        let files = Arc::new(SettingsFiles::new(
            dir.join("steady.toml"),
            dir.join("secrets.json"),
            registry(),
        ));
        let watcher = Watcher::start(Arc::clone(&files), |_| ()).unwrap();
        let profile_source = ProfileSource {
            settings: watcher.settings().clone(),
            files,
            variables: Arc::new(|name| (name == "HOME").then(|| "/home/dev".into())),
        };
        let profiles = profile_source.current();
        let thread_id = ThreadId::new("t-rewind-race");
        let holder_id = HolderId::new("01JFQ0000000000000000000RW").unwrap();
        let now = Timestamp::from_unix_millis(10).unwrap();
        let adapter = HarnessAdapter::Claude(Box::new(ClaudeAdapter::new(NativeSessionId::new(
            "session-claude-1",
        ))));
        let saved_adapter = adapter.save_state().unwrap();
        let claude_profile = profiles.find("claude").unwrap();
        let thread = Thread {
            id: thread_id.clone(),
            project_id: None,
            cwd: "/".to_owned(),
            title: None,
            state: ThreadState::Idle,
            profile: "claude".to_owned(),
            model: None,
            effort: None,
            model_options: BTreeMap::new(),
            access_level: AccessLevel::FullAccess,
            plan_mode: false,
            parent: None,
        };
        let runs_with = replacement::RunsWith::of(&thread, &claude_profile);
        let continuation_key = profiles.continuation_key(&claude_profile);
        let a1 = Anchor::claude_uuid("uuid-a1");
        let a2 = Anchor::claude_uuid("uuid-a2");
        let cmd_a2 = Command::new(
            CommandId::new("cmd-rw-a2"),
            CommandBody::RewindTo { anchor: a2.clone() },
        );
        let cmd_a1 = Command::new(
            CommandId::new("cmd-rw-a1"),
            CommandBody::RewindTo { anchor: a1.clone() },
        );

        db.write({
            let thread_id = thread_id.clone();
            let holder_id = holder_id.clone();
            let saved_adapter = saved_adapter.clone();
            let cmd_a2 = cmd_a2.clone();
            let a2 = a2.clone();
            let paths = HolderPaths::from_dirs(&dir, &dir, &holder_id);
            move |tx| {
                threads::create(tx, &thread, Timestamp::from_unix_millis(0).unwrap())?;
                harness_sessions::create_first(tx, &thread_id)?;
                holders::insert(
                    tx,
                    &Holder {
                        id: holder_id.clone(),
                        kind: HolderKind::Pipe,
                        owner: HolderOwner::Thread(thread_id.clone()),
                        paths,
                        pid: None,
                        protocol_version: None,
                        state: HolderState::Running,
                        cursor: 0,
                    },
                )?;
                harness_sessions::start_process(
                    tx,
                    &thread_id,
                    Some(&NativeSessionId::new("session-claude-1")),
                    &continuation_key,
                    &SessionProcess {
                        holder_id,
                        adapter_state: saved_adapter,
                        runs_with: Some(runs_with),
                        stale: false,
                        replace_now: false,
                    },
                )?;
                harness_sessions::set_pending_rewind(tx, &thread_id, Some(&a2))?;
                outbox::push(tx, &thread_id, &cmd_a2)?;
                Ok(())
            }
        })
        .unwrap();

        // 1. Runner digests RewindTo(a2) outside SQLite.
        let mut process = Process::new(
            holder_id.clone(),
            PathBuf::new(),
            HarnessAdapter::restore(&saved_adapter).unwrap(),
            0,
        );
        let stale_batch = process
            .digest(Vec::new(), vec![cmd_a2.clone()], now, None)
            .unwrap();
        assert_eq!(stale_batch.pending_rewind, PendingRewindChange::Unchanged);
        assert!(stale_batch.exit_request.is_some());

        // 2. Before `apply_batch` acquires the write lock, a second `thread_rewind(a1)` runs:
        //    removes older RewindTo(a2), persists `pending_rewind = Some(a1)`, pushes RewindTo(a1).
        db.write({
            let thread_id = thread_id.clone();
            let a1 = a1.clone();
            let cmd_a1 = cmd_a1.clone();
            move |tx| {
                outbox::remove_rewinds(tx, &thread_id)?;
                harness_sessions::set_pending_rewind(tx, &thread_id, Some(&a1))?;
                outbox::push(tx, &thread_id, &cmd_a1)?;
                Ok(())
            }
        })
        .unwrap();

        // 3. `apply_batch` aborts because `cmd_a2` was superseded, preserving `pending_rewind = a1`.
        let (outcome, _) = db
            .write_unpublished({
                let thread_id = thread_id.clone();
                let holder_id = holder_id.clone();
                let profiles = profile_source.current();
                let delivers = Delivers::of(&[cmd_a2]);
                move |tx| {
                    apply_batch(
                        tx,
                        &thread_id,
                        &holder_id,
                        &profiles,
                        &delivers,
                        stale_batch,
                        now,
                    )
                }
            })
            .unwrap();
        assert!(matches!(outcome, IngestTx::Aborted(_)));
        let stored = db
            .read(|conn| harness_sessions::current(conn, &thread_id))
            .unwrap();
        assert_eq!(stored.pending_rewind, Some(a1.clone()));

        // 4. `PendingRewindChange::Cleared(a2)` does not clear a newer `a1`, whereas `Cleared(a1)`
        //    clears it cleanly.
        let make_clear_batch = |anchor: Anchor| Batch {
            cursor: 0,
            written: Vec::new(),
            given: Vec::new(),
            held: Vec::new(),
            saves_session: false,
            events: Vec::new(),
            tool_images: ToolImages::default(),
            inputs: Vec::new(),
            link_frames: Vec::new(),
            mcp_tools_listed: false,
            adapter_state: saved_adapter.clone(),
            pending_rewind: PendingRewindChange::Cleared(anchor),
            fork_translation: None,
            checkpoints: ingest::CheckpointSnapshots::default(),
            end: None,
            exit_request: None,
        };
        db.write({
            let thread_id = thread_id.clone();
            let holder_id = holder_id.clone();
            let profiles = profile_source.current();
            let batch = make_clear_batch(a2);
            move |tx| ingest::apply(tx, &thread_id, &holder_id, &batch, &profiles, now)
        })
        .unwrap();
        assert_eq!(
            db.read(|conn| harness_sessions::current(conn, &thread_id))
                .unwrap()
                .pending_rewind,
            Some(a1.clone())
        );
        db.write({
            let thread_id = thread_id.clone();
            let holder_id = holder_id.clone();
            let profiles = profile_source.current();
            let batch = make_clear_batch(a1.clone());
            move |tx| ingest::apply(tx, &thread_id, &holder_id, &batch, &profiles, now)
        })
        .unwrap();
        assert_eq!(
            db.read(|conn| harness_sessions::current(conn, &thread_id))
                .unwrap()
                .pending_rewind,
            None
        );

        // 5. Session transitions (`begin`, `follow`, and `settle` with `next_session`) all purge
        //    queued `RewindTo` commands so none ever crosses a session boundary.
        db.write({
            let thread_id = thread_id.clone();
            let cmd = cmd_a1.clone();
            move |tx| {
                outbox::clear(tx, &thread_id)?;
                outbox::push(tx, &thread_id, &cmd)?;
                harness_sessions::follow(tx, &thread_id, &NativeSessionId::new("sess-2"), false)?;
                let next_mapping = harness_sessions::mapping(tx, &thread_id)?.into_next_session();
                harness_sessions::set_mapping(tx, &thread_id, &next_mapping)?;
                assert!(outbox::accepted(tx, &thread_id)?.is_empty());

                outbox::push(tx, &thread_id, &cmd)?;
                threads::set_next_session(tx, &thread_id, Some(SessionStart::Fresh))?;
                let settle_batch = Batch {
                    cursor: 0,
                    written: Vec::new(),
                    given: Vec::new(),
                    held: Vec::new(),
                    saves_session: false,
                    events: Vec::new(),
                    tool_images: ToolImages::default(),
                    inputs: Vec::new(),
                    link_frames: Vec::new(),
                    mcp_tools_listed: false,
                    adapter_state: saved_adapter.clone(),
                    pending_rewind: PendingRewindChange::Unchanged,
                    fork_translation: None,
                    checkpoints: ingest::CheckpointSnapshots::default(),
                    end: Some(ProcessEnd::Replaced),
                    exit_request: None,
                };
                ingest::apply(tx, &thread_id, &holder_id, &settle_batch, &profiles, now)?;
                assert!(outbox::accepted(tx, &thread_id)?.is_empty());

                outbox::push(tx, &thread_id, &cmd)?;
                harness_sessions::begin(tx, &thread_id, SessionStart::Fresh, now)?;
                assert!(outbox::accepted(tx, &thread_id)?.is_empty());
                Ok(())
            }
        })
        .unwrap();

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn agy_fork_open_advances_parent_cursor_even_when_poll_agy_is_false() {
        use stead_harness::agy::AgyAdapter;
        use stead_harness::launch::HeadlessSession;

        let home =
            std::env::temp_dir().join(format!("stead-agy-fork-cursor-{}", random::uuid().unwrap()));
        let data_dir = home.join("agy-data");
        let parent_id = "00000000-0000-0000-0000-000000000021";
        let fork_id = "00000000-0000-0000-0000-000000000022";
        let old_child_id = "00000000-0000-0000-0000-000000000023";

        // Newly forked transcript contains copied parent steps (0..=5) referencing an old Subagent.
        let fork_transcript = data_dir
            .join("brain")
            .join(fork_id)
            .join(".system_generated/logs/transcript_full.jsonl");
        fs::create_dir_all(fork_transcript.parent().unwrap()).unwrap();
        let fork_lines = [
            serde_json::json!({
                "step_index": 0,
                "type": "PLANNER_RESPONSE",
                "status": "DONE",
                "created_at": "2026-12-20T18:05:00Z",
                "tool_calls": [{ "name": "invoke_subagent", "args": { "Role": "Old", "TypeName": "research", "Prompt": "Prior work" } }]
            }),
            serde_json::json!({
                "step_index": 1,
                "type": "GENERIC",
                "status": "DONE",
                "created_at": "2026-12-20T18:05:01Z",
                "content": format!("Started {{\"conversationId\":\"{old_child_id}\"}} successfully.")
            }),
            serde_json::json!({
                "step_index": 5,
                "type": "SYSTEM_MESSAGE",
                "status": "DONE",
                "created_at": "2026-12-20T18:05:05Z",
                "content": format!("<SYSTEM_MESSAGE>[Message] sender={old_child_id} content=Old done</SYSTEM_MESSAGE>")
            }),
        ];
        fs::write(
            &fork_transcript,
            fork_lines
                .iter()
                .map(|v| format!("{v}\n"))
                .collect::<String>(),
        )
        .unwrap();

        let child_transcript = data_dir
            .join("brain")
            .join(old_child_id)
            .join(".system_generated/logs/transcript_full.jsonl");
        fs::create_dir_all(child_transcript.parent().unwrap()).unwrap();
        fs::write(
            &child_transcript,
            format!(
                "{}\n",
                serde_json::json!({
                    "step_index": 0,
                    "type": "PLANNER_RESPONSE",
                    "status": "DONE",
                    "created_at": "2026-12-20T18:05:04Z",
                    "content": "Historical child output"
                })
            ),
        )
        .unwrap();

        let reader = AgyReader::new(&data_dir);
        let holder_id = HolderId::new("01JFQ0000000000000000000AF").unwrap();
        let now = Timestamp::from_unix_millis(10).unwrap();
        let adapter = HarnessAdapter::Agy(Box::new(
            AgyAdapter::new(
                Path::new("/work"),
                HeadlessSession::Fork {
                    parent_session_id: NativeSessionId::new(parent_id),
                    at: None,
                    session_id: None,
                },
            )
            .unwrap(),
        ));
        let mut process = Process::new(holder_id.clone(), PathBuf::new(), adapter, 0);
        // Drain opening initialize request (id=0).
        let _ = process.digest(Vec::new(), Vec::new(), now, None).unwrap();

        // Feed initialize response -> sends session/fork (id=1), then session/fork response.
        let init_reply = serde_json::json!({
            "jsonrpc": "2.0",
            "id": 0,
            "result": {
                "protocolVersion": 1,
                "agentCapabilities": { "sessionCapabilities": { "fork": {} } },
                "agentInfo": { "name": "Antigravity ACP Server", "version": "1.6.4" },
                "authMethods": []
            }
        });
        let fork_reply = serde_json::json!({
            "jsonrpc": "2.0",
            "id": 1,
            "result": { "sessionId": fork_id }
        });
        let _ = process
            .digest(
                vec![SpooledRecord {
                    seq: 1,
                    record: Record::Output {
                        stream: OutputStream::Stdout,
                        bytes: format!("{init_reply}\n").into_bytes(),
                    },
                }],
                Vec::new(),
                now,
                Some(AgyAccess::fork_only(&reader)),
            )
            .unwrap();
        // Fork opens with `poll_agy = false` (matching `before_abortable` and initial serve
        // batches).
        let open_batch = process
            .digest(
                vec![SpooledRecord {
                    seq: 2,
                    record: Record::Output {
                        stream: OutputStream::Stdout,
                        bytes: format!("{fork_reply}\n").into_bytes(),
                    },
                }],
                Vec::new(),
                now,
                Some(AgyAccess::fork_only(&reader)),
            )
            .unwrap();
        assert!(
            open_batch.events.iter().any(|e| matches!(
                &e.kind,
                EventKind::SessionSwitched {
                    to,
                    cause: SwitchCause::Fork,
                    ..
                } if to.as_str() == fork_id
            )),
            "expected Fork SessionSwitched, got {:?}",
            open_batch.events
        );

        // First subsequent child-work poll must start after copied step 5 and replay nothing.
        let restored = HarnessAdapter::restore(&open_batch.adapter_state).unwrap();
        let mut process2 = Process::new(holder_id, PathBuf::new(), restored, 2);
        let poll_batch = process2
            .digest(
                Vec::new(),
                Vec::new(),
                now,
                Some(AgyAccess::poll_all(&reader)),
            )
            .unwrap();
        assert!(
            poll_batch.events.is_empty(),
            "copied parent steps must not replay historical Subagent events: {:?}",
            poll_batch.events
        );

        let _ = fs::remove_dir_all(&home);
    }

    #[test]
    fn reversible_profile_switch_preserves_rewind_command_and_aborts_stale_or_leaving_delivery() {
        use std::sync::Arc;

        use stead_harness::Anchor;
        use stead_protocol::request::Outcome;
        use stead_protocol::thread::{AccessLevel, Thread, ThreadOptions, ThreadState};
        use stead_protocol::thread_log::HandoffReason;

        use crate::database::harness_sessions::{SessionProcess, SessionStart};
        use crate::database::holders::{Holder, HolderKind, HolderOwner};
        use crate::database::{Database, MIGRATIONS};
        use crate::profile::ProfileSource;
        use crate::settings::files::SettingsFiles;
        use crate::settings::registry;
        use crate::settings::watch::Watcher;

        let dir = std::env::temp_dir().join(format!(
            "stead-runner-reversible-switch-{}",
            random::uuid().unwrap()
        ));
        fs::create_dir_all(&dir).unwrap();
        let config_path = dir.join("steady.toml");
        fs::write(
            &config_path,
            format!(
                "[profiles.claude]\nharness = \"claude\"\nhome = \"{}\"\n\n[profiles.work]\nharness = \"claude\"\nhome = \"{}\"\n",
                dir.join("home-a").display(),
                dir.join("home-b").display()
            ),
        )
        .unwrap();

        let db = Database::open(
            &dir.join("steady.db"),
            &dir.join("progress"),
            MIGRATIONS,
            Timestamp::from_unix_millis(0).unwrap(),
            |_| (),
        )
        .unwrap();
        let files = Arc::new(SettingsFiles::new(
            config_path,
            dir.join("secrets.json"),
            registry(),
        ));
        let watcher = Watcher::start(Arc::clone(&files), |_| ()).unwrap();
        let profile_source = ProfileSource {
            settings: watcher.settings().clone(),
            files,
            variables: Arc::new(|name| (name == "HOME").then(|| "/home/dev".into())),
        };
        let profiles = profile_source.current();
        let thread_id = ThreadId::new("t-reversible-rewind");
        let holder_id = HolderId::new("01JFQ0000000000000000000RS").unwrap();
        let now = Timestamp::from_unix_millis(10).unwrap();
        let claude_profile = profiles.find("claude").unwrap();
        let thread = Thread {
            id: thread_id.clone(),
            project_id: None,
            cwd: "/".to_owned(),
            title: None,
            state: ThreadState::Idle,
            profile: "claude".to_owned(),
            model: None,
            effort: None,
            model_options: BTreeMap::new(),
            access_level: AccessLevel::FullAccess,
            plan_mode: false,
            parent: None,
        };
        let runs_with = replacement::RunsWith::of(&thread, &claude_profile);
        let continuation_key = profiles.continuation_key(&claude_profile);
        let saved_adapter = HarnessAdapter::Claude(Box::new(ClaudeAdapter::new(
            NativeSessionId::new("sess-claude-0"),
        )))
        .save_state()
        .unwrap();
        let a1 = Anchor::claude_uuid("uuid-a1");
        let rewind_cmd = Command::new(
            CommandId::new("cmd-rw-a1"),
            CommandBody::RewindTo { anchor: a1.clone() },
        );

        db.write({
            let thread_id = thread_id.clone();
            let holder_id = holder_id.clone();
            let saved_adapter = saved_adapter.clone();
            let rewind_cmd = rewind_cmd.clone();
            let a1 = a1.clone();
            let paths = HolderPaths::from_dirs(&dir, &dir, &holder_id);
            move |tx| {
                threads::create(tx, &thread, now)?;
                harness_sessions::create_first(tx, &thread_id)?;
                holders::insert(
                    tx,
                    &Holder {
                        id: holder_id.clone(),
                        kind: HolderKind::Pipe,
                        owner: HolderOwner::Thread(thread_id.clone()),
                        paths,
                        pid: None,
                        protocol_version: None,
                        state: HolderState::Running,
                        cursor: 0,
                    },
                )?;
                harness_sessions::start_process(
                    tx,
                    &thread_id,
                    Some(&NativeSessionId::new("sess-claude-0")),
                    &continuation_key,
                    &SessionProcess {
                        holder_id,
                        adapter_state: saved_adapter,
                        runs_with: Some(runs_with),
                        stale: false,
                        replace_now: false,
                    },
                )?;
                harness_sessions::set_resumable(tx, &thread_id)?;
                harness_sessions::set_pending_rewind(tx, &thread_id, Some(&a1))?;
                outbox::push(tx, &thread_id, &rewind_cmd)?;
                Ok(())
            }
        })
        .unwrap();

        let digest_rewind = || {
            let mut process = Process::new(
                holder_id.clone(),
                PathBuf::new(),
                HarnessAdapter::restore(&saved_adapter).unwrap(),
                0,
            );
            process
                .digest(Vec::new(), vec![rewind_cmd.clone()], now, None)
                .unwrap()
        };

        // 1. Switching to `work` (different Continuation key) marks the session as leaving without
        //    deleting the queued `RewindTo` from `outbox`.
        let switched = db
            .write({
                let thread_id = thread_id.clone();
                let profiles = profile_source.current();
                move |tx| {
                    crate::threads::set_options(
                        tx,
                        &thread_id,
                        ThreadOptions {
                            profile: Some("work".to_owned()),
                            ..ThreadOptions::default()
                        },
                        None,
                        &profiles,
                        now,
                    )
                }
            })
            .unwrap();
        assert!(matches!(switched, Outcome::Result(_)));
        assert_eq!(
            db.read(|conn| threads::next_session(conn, &thread_id))
                .unwrap(),
            Some(SessionStart::Handoff {
                reason: HandoffReason::ProfileSwitch,
            })
        );
        assert_eq!(
            db.read(|conn| outbox::accepted(conn, &thread_id))
                .unwrap()
                .len(),
            1,
            "leave_session must not eagerly delete RewindTo before the process ends"
        );
        // While leaving, `apply_batch` aborts delivering `RewindTo`.
        let (outcome, _) = db
            .write_unpublished({
                let thread_id = thread_id.clone();
                let holder_id = holder_id.clone();
                let profiles = profile_source.current();
                let delivers = Delivers::of(std::slice::from_ref(&rewind_cmd));
                let batch = digest_rewind();
                move |tx| apply_batch(tx, &thread_id, &holder_id, &profiles, &delivers, batch, now)
            })
            .unwrap();
        assert!(matches!(outcome, IngestTx::Aborted(_)));

        // 2. Switching back to `claude` before `P0` exits stays on session 0 and keeps `RewindTo`.
        let switched_back = db
            .write({
                let thread_id = thread_id.clone();
                let profiles = profile_source.current();
                move |tx| {
                    crate::threads::set_options(
                        tx,
                        &thread_id,
                        ThreadOptions {
                            profile: Some("claude".to_owned()),
                            ..ThreadOptions::default()
                        },
                        None,
                        &profiles,
                        now,
                    )
                }
            })
            .unwrap();
        assert!(matches!(switched_back, Outcome::Result(_)));
        assert_eq!(
            db.read(|conn| threads::next_session(conn, &thread_id))
                .unwrap(),
            None
        );
        let agenda = db
            .read(|conn| replacement::agenda(conn, &thread_id, &profiles, now))
            .unwrap();
        assert_eq!(agenda.replacement, Replacement::NotNeeded);
        assert_eq!(
            agenda.commands.iter().map(|c| &c.id).collect::<Vec<_>>(),
            vec![&rewind_cmd.id]
        );

        // 3. A stale process also aborts delivering `RewindTo`.
        db.write({
            let thread_id = thread_id.clone();
            move |tx| harness_sessions::mark_process_stale(tx, &thread_id)
        })
        .unwrap();
        let (outcome, _) = db
            .write_unpublished({
                let thread_id = thread_id.clone();
                let holder_id = holder_id.clone();
                let profiles = profile_source.current();
                let delivers = Delivers::of(std::slice::from_ref(&rewind_cmd));
                let batch = digest_rewind();
                move |tx| apply_batch(tx, &thread_id, &holder_id, &profiles, &delivers, batch, now)
            })
            .unwrap();
        assert!(matches!(outcome, IngestTx::Aborted(_)));

        // 4. Once clean and eligible, `RewindTo` commits cleanly on `P0`.
        db.write({
            let thread_id = thread_id.clone();
            move |tx| {
                tx.execute(
                    "UPDATE harness_sessions SET process_stale = 0 WHERE thread_id = ?1",
                    [thread_id.as_str()],
                )?;
                Ok(())
            }
        })
        .unwrap();
        let (outcome, _) = db
            .write_unpublished({
                let thread_id = thread_id.clone();
                let holder_id = holder_id.clone();
                let profiles = profile_source.current();
                let delivers = Delivers::of(std::slice::from_ref(&rewind_cmd));
                let batch = digest_rewind();
                move |tx| apply_batch(tx, &thread_id, &holder_id, &profiles, &delivers, batch, now)
            })
            .unwrap();
        assert!(matches!(outcome, IngestTx::Committed(..)));

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn reconnect_terminates_holder_when_adapter_already_requested_exit() {
        use std::io::{Read, Write};
        use std::os::unix::net::UnixListener;
        use std::sync::Arc;

        use stead_harness::launch::HeadlessSession;
        use stead_harness::{AcpAdapter, Adapter, Anchor, OutputStream, PiAdapter};
        use stead_holder::protocol::{ClientMessage, Decoder, PROTOCOL_VERSION, encode};
        use stead_holder::spool::ExitStatus;
        use stead_protocol::thread::{AccessLevel, Thread, ThreadState};
        use stead_protocol::thread_log::{HandoffReason, ItemKind};

        use crate::database::harness_sessions::{SessionProcess, SessionStart};
        use crate::database::holders::{Holder, HolderKind, HolderOwner};
        use crate::database::{Database, MIGRATIONS, thread_log};
        use crate::profile::ProfileSource;
        use crate::settings::files::SettingsFiles;
        use crate::settings::registry;
        use crate::settings::watch::Watcher;

        fn spawn_mock_holder(socket_path: &Path) -> JoinHandle<Vec<Signal>> {
            fs::create_dir_all(socket_path.parent().unwrap()).unwrap();
            let listener = UnixListener::bind(socket_path).unwrap();
            thread::spawn(move || {
                let (mut stream, _) = listener.accept().unwrap();
                let mut decoder = Decoder::<ClientMessage>::new();
                let mut buf = [0u8; 4096];
                let mut signals = Vec::new();
                let mut sent_exit = false;
                loop {
                    let n = match stream.read(&mut buf) {
                        Ok(0) | Err(_) => break,
                        Ok(n) => n,
                    };
                    decoder.push(&buf[..n]);
                    while let Some(msg) = decoder.next_message().unwrap() {
                        match msg {
                            ClientMessage::Hello { .. } => {
                                let welcome = encode(&HolderMessage::Welcome {
                                    protocol_version: PROTOCOL_VERSION,
                                })
                                .unwrap();
                                stream.write_all(&welcome).unwrap();
                            }
                            ClientMessage::Signal { signal } => {
                                signals.push(signal);
                                if !sent_exit {
                                    sent_exit = true;
                                    let exit = encode(&HolderMessage::Record(SpooledRecord {
                                        seq: 1,
                                        record: Record::Exit {
                                            status: ExitStatus::Code(0),
                                        },
                                    }))
                                    .unwrap();
                                    stream.write_all(&exit).unwrap();
                                }
                            }
                            ClientMessage::Acknowledge { seq: 1 } => return signals,
                            _ => {}
                        }
                    }
                }
                signals
            })
        }

        // Build three committed adapter states whose `outputs` were already drained while
        // `exit_requested() == true`:
        // 1) Claude after native Rewind `RequestExit`
        let mut claude = ClaudeAdapter::new(NativeSessionId::new("claude-rw-1"));
        claude.drain_outputs();
        claude.handle_command(Command::new(
            CommandId::new("rw-1"),
            CommandBody::RewindTo {
                anchor: Anchor::claude_uuid("a1"),
            },
        ));
        let claude_outputs = claude.drain_outputs();
        assert!(
            claude_outputs
                .iter()
                .any(|o| matches!(o, AdapterOutput::RequestExit(_)))
        );
        assert!(claude.exit_requested());
        let claude_blob = claude.save_state().unwrap();

        // 2) pi after failed native Fork cut `RequestExit`
        let mut pi = PiAdapter::new(HeadlessSession::Fork {
            parent_session_id: NativeSessionId::new("pi-parent-1"),
            at: Some(Anchor::pi_entry_id("e5")),
            session_id: Some(NativeSessionId::new("pi-fork-1")),
        });
        pi.drain_outputs();
        pi.feed_output(
            OutputStream::Stdout,
            b"{\"type\":\"response\",\"id\":\"stead-1\",\"command\":\"get_state\",\"success\":true,\"data\":{\"sessionId\":\"pi-fork-1\",\"sessionFile\":\"/tmp/pi-fork-1.jsonl\",\"isStreaming\":false,\"pendingMessageCount\":0}}\n",
        );
        pi.drain_outputs();
        pi.feed_output(
            OutputStream::Stdout,
            b"{\"type\":\"extension_error\",\"extensionPath\":\"command:stead-rewind\",\"event\":\"command\",\"error\":\"no such entry\"}\n{\"type\":\"response\",\"id\":\"stead-2\",\"command\":\"prompt\",\"success\":true,\"data\":{\"disposition\":\"handled\"}}\n",
        );
        let pi_outputs = pi.drain_outputs();
        assert!(
            pi_outputs
                .iter()
                .any(|o| matches!(o, AdapterOutput::RequestExit(_)))
        );
        assert!(pi.exit_requested());
        let pi_blob = pi.save_state().unwrap();

        // 3) ACP after failed native Fork `RequestExit`
        let mut acp = AcpAdapter::new(
            "/work",
            HeadlessSession::Fork {
                parent_session_id: NativeSessionId::new("acp-parent-1"),
                at: None,
                session_id: None,
            },
        )
        .unwrap();
        acp.drain_outputs();
        acp.feed_output(
            OutputStream::Stdout,
            b"{\"jsonrpc\":\"2.0\",\"id\":0,\"result\":{\"protocolVersion\":2,\"info\":{\"name\":\"agent\",\"version\":\"1.0\"},\"capabilities\":{\"session\":{}}}}\n",
        );
        let acp_outputs = acp.drain_outputs();
        assert!(
            acp_outputs
                .iter()
                .any(|o| matches!(o, AdapterOutput::RequestExit(_)))
        );
        assert!(acp.exit_requested());
        let acp_blob = acp.save_state().unwrap();

        let cases = [
            ("claude", "e1", claude_blob, false),
            ("pi", "e2", pi_blob, true),
            ("acp", "e3", acp_blob, true),
        ];

        for (i, (name, holder_str, state_blob, is_fork)) in cases.into_iter().enumerate() {
            // Short dir and holder id so Unix socket paths stay under macOS's 104-byte sun_path limit.
            let dir = std::env::temp_dir().join(format!("srx-{}-{i}", std::process::id()));
            let _ = fs::remove_dir_all(&dir);
            fs::create_dir_all(&dir).unwrap();
            let config_path = dir.join("steady.toml");
            fs::write(
                &config_path,
                "[profiles.acp]\nharness = \"acp\"\nbinary_path = \"/bin/false\"\n",
            )
            .unwrap();
            let db = Database::open(
                &dir.join("steady.db"),
                &dir.join("progress"),
                MIGRATIONS,
                Timestamp::from_unix_millis(0).unwrap(),
                |_| (),
            )
            .unwrap();
            let files = Arc::new(SettingsFiles::new(
                config_path,
                dir.join("secrets.json"),
                registry(),
            ));
            let watcher = Watcher::start(Arc::clone(&files), |_| ()).unwrap();
            let profile_source = ProfileSource {
                settings: watcher.settings().clone(),
                files,
                variables: Arc::new(|var| (var == "HOME").then(|| "/home/dev".into())),
            };
            let now = Timestamp::from_unix_millis(10).unwrap();
            let thread_id = ThreadId::new(format!("t-exit-{name}"));
            let holder_id = HolderId::new(holder_str).unwrap();
            let holder_paths = HolderPaths::from_dirs(&dir, &dir, &holder_id);
            let profiles = profile_source.current();
            let profile = profiles.find(name).unwrap();
            let key = profiles.continuation_key(&profile);
            let thread = Thread {
                id: thread_id.clone(),
                project_id: None,
                cwd: "/".to_owned(),
                title: None,
                state: ThreadState::Idle,
                profile: name.to_owned(),
                model: None,
                effort: None,
                model_options: BTreeMap::new(),
                access_level: AccessLevel::FullAccess,
                plan_mode: false,
                parent: None,
            };
            let runs_with = replacement::RunsWith::of(&thread, &profile);

            db.write({
                let thread_id = thread_id.clone();
                let holder_id = holder_id.clone();
                let holder_paths = holder_paths.clone();
                move |tx| {
                    threads::create(tx, &thread, now)?;
                    if is_fork {
                        harness_sessions::create_first_fork(
                            tx,
                            &thread_id,
                            SessionStart::Fork {
                                parent_session_id: NativeSessionId::new("parent-1"),
                                at: None,
                            },
                            Some(&key),
                            None,
                        )?;
                    } else {
                        harness_sessions::create_first(tx, &thread_id)?;
                    }
                    holders::insert(
                        tx,
                        &Holder {
                            id: holder_id.clone(),
                            kind: HolderKind::Pipe,
                            owner: HolderOwner::Thread(thread_id.clone()),
                            paths: holder_paths,
                            pid: None,
                            protocol_version: None,
                            state: HolderState::Running,
                            cursor: 0,
                        },
                    )?;
                    harness_sessions::start_process(
                        tx,
                        &thread_id,
                        Some(&NativeSessionId::new("sess-1")),
                        &key,
                        &SessionProcess {
                            holder_id,
                            adapter_state: state_blob,
                            runs_with: Some(runs_with),
                            stale: false,
                            replace_now: false,
                        },
                    )?;
                    if !is_fork {
                        harness_sessions::set_resumable(tx, &thread_id)?;
                        harness_sessions::set_pending_rewind(
                            tx,
                            &thread_id,
                            Some(&Anchor::claude_uuid("a1")),
                        )?;
                    }
                    Ok(())
                }
            })
            .unwrap();

            let holder_server = spawn_mock_holder(&holder_paths.socket);
            let paths = crate::paths::Paths {
                runtime: dir.clone(),
                data: dir.clone(),
                state: dir.clone(),
                config: dir.clone(),
            };
            let lock = crate::lock::InstanceLock::acquire(&dir.join("steady.lock")).unwrap();
            let context = Arc::new(Context::for_test(db, profile_source, paths, lock, now));
            let (runner, _control) = Runner::new(Arc::clone(&context), thread_id.clone());
            runner.run(None);

            let signals = holder_server.join().unwrap();
            assert_eq!(
                signals,
                vec![Signal::Terminate],
                "{name}: reconnect must signal Terminate to holder with exit_requested adapter"
            );
            let session = context
                .database
                .read(|conn| harness_sessions::current(conn, &thread_id))
                .unwrap();
            assert!(session.process.is_none(), "{name}: process must be settled");
            if is_fork {
                assert_eq!(session.index, 1, "{name}: failed fork must fall back");
                assert_eq!(
                    session.start,
                    Some(SessionStart::Handoff {
                        reason: HandoffReason::Fork,
                    }),
                    "{name}: failed fork must start Fork Handoff session"
                );
                let items = context
                    .database
                    .read(|conn| Ok(thread_log::snapshot(conn, &thread_id)?.unwrap().1))
                    .unwrap();
                assert!(items.as_slice().iter().any(|item| matches!(
                    item.kind,
                    ItemKind::Handoff {
                        from_session_index: None,
                        to_session_index: 1,
                        reason: HandoffReason::Fork,
                        ..
                    }
                )));
            } else {
                assert_eq!(
                    session.pending_rewind,
                    Some(Anchor::claude_uuid("a1")),
                    "claude reconnect exit must keep pending_rewind for the next launch"
                );
            }

            let _ = fs::remove_dir_all(&dir);
        }
    }

    #[test]
    fn sync_checkpoint_refs_does_not_mark_synced_when_end_ref_fails() {
        use std::collections::BTreeMap;
        use stead_protocol::thread::{AccessLevel, Thread, ThreadState};

        use crate::database::MIGRATIONS;
        use crate::profile::ProfileSource;
        use crate::settings::files::SettingsFiles;
        use crate::settings::registry;
        use crate::settings::watch::Watcher;

        let dir = std::env::temp_dir().join(format!(
            "stead-runner-sync-fail-{}",
            crate::random::uuid().unwrap()
        ));
        let repo = dir.join("repo");
        fs::create_dir_all(&repo).unwrap();
        let run_git = |args: &[&str]| {
            let out = std::process::Command::new("git")
                .args(["-c", "commit.gpgsign=false", "-C"])
                .arg(&repo)
                .args(args)
                .output()
                .unwrap();
            assert!(
                out.status.success(),
                "{:?}",
                String::from_utf8_lossy(&out.stderr)
            );
        };
        run_git(&["init", "-b", "main"]);
        run_git(&["config", "user.email", "test@stead.example"]);
        run_git(&["config", "user.name", "Stead Test"]);
        fs::write(repo.join("a.txt"), "v0\n").unwrap();
        run_git(&["add", "a.txt"]);
        run_git(&["commit", "-m", "init"]);
        let repo = fs::canonicalize(&repo).unwrap();

        let now = Timestamp::from_unix_millis(1_700_000_000_000).unwrap();
        let db = Database::open(
            &dir.join("steady.db"),
            &dir.join("progress"),
            MIGRATIONS,
            now,
            |_| (),
        )
        .unwrap();
        let thread_id = ThreadId::new("01KCP00000SYNCFAIL00000001");
        let turn_id = stead_protocol::thread_log::TurnId::new("01KCP00000SYNCFAILTURN0001");
        let sref = checkpoint_git::start_ref(&thread_id, &turn_id);
        let eref = checkpoint_git::end_ref(&thread_id, &turn_id);
        let snap = checkpoint_git::capture_snapshot(&repo, None, "start", None)
            .unwrap()
            .unwrap();
        let repo_str = snap.repo.clone();
        db.write({
            let thread_id = thread_id.clone();
            let turn_id = turn_id.clone();
            let sref = sref.clone();
            let eref = eref.clone();
            let repo_str = repo_str.clone();
            let oid = snap.commit_oid.clone();
            move |tx| {
                threads::create(
                    tx,
                    &Thread {
                        id: thread_id.clone(),
                        project_id: None,
                        cwd: repo_str.clone(),
                        title: None,
                        state: ThreadState::Idle,
                        profile: "claude".to_owned(),
                        model: None,
                        effort: None,
                        model_options: BTreeMap::new(),
                        access_level: AccessLevel::FullAccess,
                        plan_mode: false,
                        parent: None,
                    },
                    now,
                )?;
                db_checkpoints::record_start(
                    tx,
                    &db_checkpoints::NewTurnStart {
                        thread_id: thread_id.clone(),
                        turn_id: turn_id.clone(),
                        repo: repo_str,
                        start_ref: sref,
                        start_commit: oid.clone(),
                        start_head: snap.head_oid,
                        start_reflog_count: snap.reflog_count,
                    },
                )?;
                db_checkpoints::record_end(
                    tx,
                    &thread_id,
                    &turn_id,
                    &db_checkpoints::TurnEndUpdate {
                        end_ref: eref,
                        end_commit: oid,
                        end_head: None,
                        pulled: false,
                        merged: false,
                    },
                )?;
                Ok(())
            }
        })
        .unwrap();

        let files = Arc::new(SettingsFiles::new(
            dir.join("steady.toml"),
            dir.join("secrets.json"),
            registry(),
        ));
        let watcher = Watcher::start(Arc::clone(&files), |_| ()).unwrap();
        let profile_source = ProfileSource {
            settings: watcher.settings().clone(),
            files,
            variables: Arc::new(|var| (var == "HOME").then(|| "/home/dev".into())),
        };
        let paths = crate::paths::Paths {
            runtime: dir.clone(),
            data: dir.clone(),
            state: dir.clone(),
            config: dir.clone(),
        };
        let lock = crate::lock::InstanceLock::acquire(&dir.join("steady.lock")).unwrap();
        let context = Arc::new(Context::for_test(db, profile_source, paths, lock, now));
        let (runner, _control) = Runner::new(Arc::clone(&context), thread_id.clone());

        // Same-batch `start` (valid) + `end` (invalid OID) for the same `(thread_id, turn_id)`:
        // `refs_synced` MUST remain `false` so startup recovery retries it.
        runner.sync_checkpoint_refs(&[
            ingest::PendingRefSync {
                thread_id: thread_id.clone(),
                turn_id: turn_id.clone(),
                repo: repo_str.clone(),
                ops: vec![checkpoint_git::RefOp::Update {
                    ref_name: sref.as_str().to_owned(),
                    oid: snap.commit_oid.clone(),
                }],
            },
            ingest::PendingRefSync {
                thread_id: thread_id.clone(),
                turn_id: turn_id.clone(),
                repo: repo_str,
                ops: vec![checkpoint_git::RefOp::Update {
                    ref_name: eref.as_str().to_owned(),
                    oid: "deadbeefdeadbeefdeadbeefdeadbeefdeadbeef".to_owned(),
                }],
            },
        ]);
        let stored = context
            .database
            .read(|conn| db_checkpoints::get(conn, &thread_id, &turn_id))
            .unwrap()
            .unwrap();
        assert!(
            !stored.refs_synced,
            "failed end_ref sync must leave refs_synced = false"
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn batch_checkpoints_cover_same_batch_exit_pending_exit_and_multi_turn_batches() {
        use std::collections::BTreeMap;
        use stead_harness::claude::ClaudeAdapter;
        use stead_harness::{Adapter, CommandId, Event, NativeSessionId, TurnOutcome};
        use stead_protocol::thread::{AccessLevel, Thread, ThreadState};
        use stead_protocol::thread_log::{EntryBody, Item, ItemId, ItemKind, Origin};

        use crate::database::MIGRATIONS;
        use crate::database::harness_sessions::SessionProcess;
        use crate::database::holders::{HolderKind, HolderOwner};
        use crate::database::thread_log::{self, NewEntry};
        use crate::profile::ProfileSource;
        use crate::settings::files::SettingsFiles;
        use crate::settings::registry;
        use crate::settings::watch::Watcher;

        let dir = std::env::temp_dir().join(format!(
            "stead-runner-batch-cp-{}",
            crate::random::uuid().unwrap()
        ));
        let repo = dir.join("repo");
        fs::create_dir_all(&repo).unwrap();
        let run_git = |args: &[&str]| {
            let out = std::process::Command::new("git")
                .args(["-c", "commit.gpgsign=false", "-C"])
                .arg(&repo)
                .args(args)
                .output()
                .unwrap();
            assert!(
                out.status.success(),
                "{:?}",
                String::from_utf8_lossy(&out.stderr)
            );
        };
        run_git(&["init", "-b", "main"]);
        run_git(&["config", "user.email", "test@stead.example"]);
        run_git(&["config", "user.name", "Stead Test"]);
        fs::write(repo.join("a.txt"), "v0\n").unwrap();
        run_git(&["add", "a.txt"]);
        run_git(&["commit", "-m", "init"]);
        let repo = fs::canonicalize(&repo).unwrap();
        let repo_str = repo.to_string_lossy().into_owned();

        let now = Timestamp::from_unix_millis(1_700_000_000_000).unwrap();
        let db = Database::open(
            &dir.join("steady.db"),
            &dir.join("progress"),
            MIGRATIONS,
            now,
            |_| (),
        )
        .unwrap();
        let files = Arc::new(SettingsFiles::new(
            dir.join("steady.toml"),
            dir.join("secrets.json"),
            registry(),
        ));
        let watcher = Watcher::start(Arc::clone(&files), |_| ()).unwrap();
        let profile_source = ProfileSource {
            settings: watcher.settings().clone(),
            files,
            variables: Arc::new(|var| (var == "HOME").then(|| "/home/dev".into())),
        };
        let profiles = profile_source.current();
        let key = profiles.continuation_key(&profiles.find("claude").unwrap());
        let thread_id = ThreadId::new("01KCP00000BATCHCP000000001");
        let holder_id = HolderId::new("01KCP00000BATCHH0000000001").unwrap();
        let adapter_state = ClaudeAdapter::new(NativeSessionId::new("claude-batch-1"))
            .save_state()
            .unwrap();

        db.write({
            let thread_id = thread_id.clone();
            let holder_id = holder_id.clone();
            let repo_str = repo_str.clone();
            let adapter_state = adapter_state.clone();
            let dir = dir.clone();
            let key = key.clone();
            move |tx| {
                threads::create(
                    tx,
                    &Thread {
                        id: thread_id.clone(),
                        project_id: None,
                        cwd: repo_str,
                        title: None,
                        state: ThreadState::Idle,
                        profile: "claude".to_owned(),
                        model: None,
                        effort: None,
                        model_options: BTreeMap::new(),
                        access_level: AccessLevel::FullAccess,
                        plan_mode: false,
                        parent: None,
                    },
                    now,
                )?;
                harness_sessions::create_first(tx, &thread_id)?;
                holders::insert(
                    tx,
                    &Holder {
                        id: holder_id.clone(),
                        kind: HolderKind::Pipe,
                        owner: HolderOwner::Thread(thread_id.clone()),
                        paths: HolderPaths::new(dir.join("h.sock"), dir.join("h.spool")),
                        pid: None,
                        protocol_version: None,
                        state: HolderState::Running,
                        cursor: 0,
                    },
                )?;
                harness_sessions::start_process(
                    tx,
                    &thread_id,
                    None,
                    &key,
                    &SessionProcess {
                        holder_id,
                        adapter_state,
                        runs_with: None,
                        stale: false,
                        replace_now: false,
                    },
                )?;
                Ok(())
            }
        })
        .unwrap();

        let paths = crate::paths::Paths {
            runtime: dir.clone(),
            data: dir.clone(),
            state: dir.clone(),
            config: dir.clone(),
        };
        let lock = crate::lock::InstanceLock::acquire(&dir.join("steady.lock")).unwrap();
        let context = Arc::new(Context::for_test(db, profile_source, paths, lock, now));
        let (runner, _control) = Runner::new(Arc::clone(&context), thread_id.clone());

        let make_batch = |events: Vec<Event>, end: Option<ProcessEnd>| Batch {
            cursor: 0,
            written: Vec::new(),
            given: Vec::new(),
            held: Vec::new(),
            saves_session: false,
            events,
            tool_images: ToolImages::default(),
            inputs: Vec::new(),
            link_frames: Vec::new(),
            mcp_tools_listed: false,
            adapter_state: adapter_state.clone(),
            pending_rewind: PendingRewindChange::Unchanged,
            fork_translation: None,
            checkpoints: CheckpointSnapshots::default(),
            end,
            exit_request: None,
        };
        let no_delivers = Delivers::of(&[]);

        // 1. Multi-Turn batch (2 `TurnStarted { cause: Message }` in one batch while
        //    `pending_checkpoints` has 1 row): captures `turn_start` AND `turn_end`, so BOTH
        //    Turn 1 and Turn 2 record `start`, `end`, and `TurnDiff`, and `sync_checkpoint_refs`
        //    writes all refs cleanly even though both Turns emit `Delete(pending-end)`.
        let pending_start_name = checkpoint_git::pending_start_ref(&thread_id);
        let pending_end_name = checkpoint_git::pending_end_ref(&thread_id);
        let pre_snap =
            checkpoint_git::capture_snapshot(&repo, Some(pending_start_name.as_str()), "pre", None)
                .unwrap()
                .unwrap();
        context
            .database
            .write({
                let thread_id = thread_id.clone();
                move |tx| {
                    db_checkpoints::set_pending_start(
                        tx,
                        &thread_id,
                        &PendingStart {
                            repo: pre_snap.repo,
                            commit_oid: pre_snap.commit_oid,
                            head_oid: pre_snap.head_oid,
                            reflog_count: pre_snap.reflog_count,
                        },
                    )
                }
            })
            .unwrap();
        fs::write(repo.join("a.txt"), "v1\n").unwrap();
        let mut multi_batch = make_batch(
            vec![
                Event::new(EventKind::TurnStarted {
                    cause: stead_harness::TurnCause::Message,
                }),
                Event::new(EventKind::TurnFinished {
                    outcome: TurnOutcome::Completed,
                }),
                Event::new(EventKind::TurnStarted {
                    cause: stead_harness::TurnCause::Message,
                }),
                Event::new(EventKind::TurnFinished {
                    outcome: TurnOutcome::Completed,
                }),
            ],
            None,
        );
        multi_batch.checkpoints = runner.capture_batch_checkpoints(&no_delivers, &multi_batch);
        assert!(multi_batch.checkpoints.turn_start.is_some());
        assert!(multi_batch.checkpoints.turn_end.is_some());
        let multi_syncs = context
            .database
            .write({
                let thread_id = thread_id.clone();
                let holder_id = holder_id.clone();
                let profiles = context.profiles.current();
                move |tx| ingest::apply(tx, &thread_id, &holder_id, &multi_batch, &profiles, now)
            })
            .unwrap();
        runner.sync_checkpoint_refs(&multi_syncs);
        let cps = context
            .database
            .read(|conn| db_checkpoints::of_thread(conn, &thread_id))
            .unwrap();
        assert_eq!(cps.len(), 2, "both Turns must have checkpoints: {cps:?}");
        assert!(cps.iter().all(|cp| cp.end_ref.is_some()), "{cps:?}");
        assert!(
            cps.iter().all(|cp| cp.refs_synced),
            "both Turns must be marked refs_synced after sync_checkpoint_refs: {cps:?}"
        );
        for cp in &cps {
            assert!(
                checkpoint_git::ref_commit(&repo, cp.start_ref.as_str(), None)
                    .unwrap()
                    .is_some(),
                "missing synced start_ref {}",
                cp.start_ref
            );
            assert!(
                checkpoint_git::ref_commit(&repo, cp.end_ref.as_ref().unwrap().as_str(), None)
                    .unwrap()
                    .is_some(),
                "missing synced end_ref {:?}",
                cp.end_ref
            );
        }
        assert_eq!(
            checkpoint_git::ref_commit(&repo, pending_start_name.as_str(), None).unwrap(),
            None
        );
        assert_eq!(
            checkpoint_git::ref_commit(&repo, pending_end_name.as_str(), None).unwrap(),
            None
        );
        let items = context
            .database
            .read(|conn| Ok(thread_log::snapshot(conn, &thread_id)?.unwrap().1))
            .unwrap();
        let turn_diff_count = items
            .as_slice()
            .iter()
            .filter(|item| matches!(item.kind, ItemKind::TurnDiff { .. }))
            .count();
        assert_eq!(turn_diff_count, 2, "both Turns must emit TurnDiff");

        // 2. Same-batch `TurnStarted` + `ProcessEnd::Exited` (with no `TurnFinished` event and
        //    `open_cp == None` prior to commit): captures `turn_end`, so `settle()` records
        //    `end_ref` and emits `TurnDiff`.
        fs::write(repo.join("a.txt"), "v2\n").unwrap();
        let mut exit_batch = make_batch(
            vec![Event::new(EventKind::TurnStarted {
                cause: stead_harness::TurnCause::Message,
            })],
            Some(ProcessEnd::Exited),
        );
        exit_batch.checkpoints = runner.capture_batch_checkpoints(&no_delivers, &exit_batch);
        assert!(
            exit_batch.checkpoints.turn_end.is_some(),
            "same-batch TurnStarted + exit must capture turn_end"
        );
        let exit_syncs = context
            .database
            .write({
                let thread_id = thread_id.clone();
                let holder_id = holder_id.clone();
                let profiles = context.profiles.current();
                move |tx| ingest::apply(tx, &thread_id, &holder_id, &exit_batch, &profiles, now)
            })
            .unwrap();
        runner.sync_checkpoint_refs(&exit_syncs);
        let cps_after_exit = context
            .database
            .read(|conn| db_checkpoints::of_thread(conn, &thread_id))
            .unwrap();
        assert_eq!(cps_after_exit.len(), 3, "{cps_after_exit:?}");
        assert!(
            cps_after_exit
                .iter()
                .all(|cp| cp.end_ref.is_some() && cp.refs_synced),
            "same-batch exit Turn must have synced end_ref: {cps_after_exit:?}"
        );

        // 3. `capture_open_turn_end` with `pending_start` and no `visible_turn_id` (holder lost
        //    after prompt delivery before `TurnStarted`) still captures `turn_end`, and
        //    `ingest::apply` + `sync_checkpoint_refs` on a zero-event `ProcessEnd::Exited` batch
        //    with a pending accepted user message synthesizes the Turn with synced `start_ref`,
        //    `end_ref`, and `TurnDiff`.
        let holder_id2 = HolderId::new("01KCP00000BATCHH0000000002").unwrap();
        let pre3 = checkpoint_git::capture_snapshot(
            &repo,
            Some(pending_start_name.as_str()),
            "pre3",
            None,
        )
        .unwrap()
        .unwrap();
        context
            .database
            .write({
                let thread_id = thread_id.clone();
                let holder_id2 = holder_id2.clone();
                let adapter_state = adapter_state.clone();
                let dir = dir.clone();
                let key = key.clone();
                move |tx| {
                    holders::insert(
                        tx,
                        &Holder {
                            id: holder_id2.clone(),
                            kind: HolderKind::Pipe,
                            owner: HolderOwner::Thread(thread_id.clone()),
                            paths: HolderPaths::new(dir.join("h2.sock"), dir.join("h2.spool")),
                            pid: None,
                            protocol_version: None,
                            state: HolderState::Running,
                            cursor: 0,
                        },
                    )?;
                    harness_sessions::start_process(
                        tx,
                        &thread_id,
                        None,
                        &key,
                        &SessionProcess {
                            holder_id: holder_id2,
                            adapter_state,
                            runs_with: None,
                            stale: false,
                            replace_now: false,
                        },
                    )?;
                    let user_item_id = ItemId::new("01KCP00000USERMSG000000001");
                    thread_log::append(
                        tx,
                        &thread_id,
                        NewEntry {
                            timestamp: now,
                            turn_id: None,
                            body: EntryBody::Create {
                                item: Item {
                                    id: user_item_id.clone(),
                                    turn_id: None,
                                    scope: None,
                                    session_index: 0,
                                    anchor: None,
                                    origin: Origin::Live,
                                    rewound_by: None,
                                    resolution: None,
                                    kind: ItemKind::UserMessage {
                                        text: "pending prompt".to_owned(),
                                        attachments: Vec::new(),
                                        withdrawn: false,
                                        sender: None,
                                    },
                                },
                            },
                        },
                    )?;
                    harness_sessions::update_mapping(tx, &thread_id, |mapping| {
                        mapping.user_message_accepted(
                            CommandId::new("cmd-pending-exit"),
                            user_item_id,
                        );
                    })?;
                    db_checkpoints::set_pending_start(
                        tx,
                        &thread_id,
                        &PendingStart {
                            repo: pre3.repo,
                            commit_oid: pre3.commit_oid,
                            head_oid: pre3.head_oid,
                            reflog_count: pre3.reflog_count,
                        },
                    )
                }
            })
            .unwrap();
        fs::write(repo.join("a.txt"), "v3\n").unwrap();
        let pending_end_snaps = runner.capture_open_turn_end();
        assert!(
            pending_end_snaps.turn_end.is_some(),
            "capture_open_turn_end must fall back to pending_start when visible_turn_id is None"
        );
        // Same-batch `pending_start` + `ProcessEnd::Exited` (with zero events) also captures
        // `turn_end` so `settle()` records `end_ref` and `TurnDiff` on the synthesized Turn.
        let mut pending_exit_batch = make_batch(Vec::new(), Some(ProcessEnd::Exited));
        pending_exit_batch.checkpoints =
            runner.capture_batch_checkpoints(&no_delivers, &pending_exit_batch);
        assert!(
            pending_exit_batch.checkpoints.turn_end.is_some(),
            "process exit with existing pending_start must capture turn_end"
        );
        let pending_exit_syncs = context
            .database
            .write({
                let thread_id = thread_id.clone();
                let profiles = context.profiles.current();
                move |tx| {
                    ingest::apply(
                        tx,
                        &thread_id,
                        &holder_id2,
                        &pending_exit_batch,
                        &profiles,
                        now,
                    )
                }
            })
            .unwrap();
        runner.sync_checkpoint_refs(&pending_exit_syncs);
        let cps_after_pending = context
            .database
            .read(|conn| db_checkpoints::of_thread(conn, &thread_id))
            .unwrap();
        assert_eq!(cps_after_pending.len(), 4, "{cps_after_pending:?}");
        assert!(
            cps_after_pending
                .iter()
                .all(|cp| cp.end_ref.is_some() && cp.refs_synced),
            "every Turn including synthesized Turn must have synced end_ref: {cps_after_pending:?}"
        );
        let items_after_pending = context
            .database
            .read(|conn| Ok(thread_log::snapshot(conn, &thread_id)?.unwrap().1))
            .unwrap();
        let final_turn_diffs: Vec<_> = items_after_pending
            .as_slice()
            .iter()
            .filter_map(|item| match (&item.turn_id, &item.kind) {
                (Some(turn_id), ItemKind::TurnDiff { start_ref, end_ref }) => {
                    Some((turn_id, start_ref, end_ref))
                }
                _ => None,
            })
            .collect();
        assert_eq!(
            final_turn_diffs.len(),
            4,
            "synthesized Turn must emit TurnDiff"
        );
        let (synth_turn_id, synth_start_ref, synth_end_ref) = *final_turn_diffs.last().unwrap();
        let synth_cp = context
            .database
            .read(|conn| db_checkpoints::get(conn, &thread_id, synth_turn_id))
            .unwrap()
            .expect("synthesized Turn checkpoint row");
        assert_eq!(&synth_cp.start_ref, synth_start_ref);
        assert_eq!(synth_cp.end_ref.as_ref(), Some(synth_end_ref));
        assert!(synth_cp.refs_synced);
        assert!(
            checkpoint_git::ref_commit(&repo, synth_cp.start_ref.as_str(), None)
                .unwrap()
                .is_some()
        );
        assert!(
            checkpoint_git::ref_commit(&repo, synth_end_ref.as_str(), None)
                .unwrap()
                .is_some()
        );
        let synth_diff = checkpoint_git::diff_refs(
            &repo,
            synth_cp.start_ref.as_str(),
            synth_end_ref.as_str(),
            false,
            None,
            &|| false,
        )
        .unwrap();
        assert!(
            synth_diff.patch.contains("-v2") && synth_diff.patch.contains("+v3"),
            "synthesized Turn diff should capture v2 -> v3: {}",
            synth_diff.patch
        );
        assert_eq!(
            checkpoint_git::ref_commit(&repo, pending_start_name.as_str(), None).unwrap(),
            None
        );
        assert_eq!(
            checkpoint_git::ref_commit(&repo, pending_end_name.as_str(), None).unwrap(),
            None
        );

        let _ = fs::remove_dir_all(&dir);
    }
}
