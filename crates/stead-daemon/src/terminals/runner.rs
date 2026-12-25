//! The per-Terminal PTY holder runner: streams output and resyncs to attached Views, applies
//! latest-activity sizing, forwards palette updates, batches `InputWritten` acknowledgements,
//! publishes holder reports and output counters to the Environment index, and enforces the
//! 10-minute idle timeout on ephemeral Terminals.

use std::collections::BTreeMap;
use std::fs;
use std::io;
use std::path::Path;
use std::sync::Arc;
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender, SyncSender};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use stead_holder::client::{ClientError, HolderClient, HolderReader, HolderWriter};
use stead_holder::paths::{HolderId, HolderPaths};
use stead_holder::protocol::{
    HolderMessage, PROTOCOL_VERSION, Palette, PtySize, Signal, TerminalReport,
};
use stead_holder::spool::{CommandId, ExitStatus, Record, Seq, SpooledRecord};
use stead_protocol::Timestamp;
use stead_protocol::request::{ErrorCode, RequestError};
use stead_protocol::server::{TerminalSnapshot, TerminalViewId};
use stead_protocol::terminal::{
    ForegroundProgram, TerminalEndReason, TerminalId, TerminalKind, TerminalOnExit, TerminalRecord,
    TerminalSize, TerminalState,
};

use crate::connections::{ConnectionId, ViewSink};
use crate::database::holders::{self, Holder, HolderState};
use crate::database::terminals::{self as db_terminals, StoredTerminal};
use crate::random;

use super::parked::ParkedViews;
use super::{Context, EPHEMERAL_IDLE_TIMEOUT, OnEnded};

/// How many `InputWritten` records accumulate before flushing a batched `Acknowledge`.
const INPUT_ACK_BATCH: usize = 64;
/// How long an unacknowledged `InputWritten` waits before flushing a batched `Acknowledge`.
const INPUT_ACK_DELAY: Duration = Duration::from_secs(1);
/// Minimum interval between `output_count`-only Environment index updates while output streams.
const OUTPUT_PUBLISH_INTERVAL: Duration = Duration::from_secs(1);
/// How long to wait after `SIGHUP` before escalating to `SIGKILL` when closing a Terminal.
const CLOSE_GRACE: Duration = Duration::from_secs(5);
/// How often a detached ephemeral runner checks Steady's clock against [`EPHEMERAL_IDLE_TIMEOUT`].
const EPHEMERAL_POLL_INTERVAL: Duration = Duration::from_millis(50);
/// How long a helper waits for a holder to answer during teardown.
const TEARDOWN_TIMEOUT: Duration = Duration::from_secs(5);
/// Short sleep between reconnect probes for a `Spawning` holder.
const SPAWN_POLL: Duration = Duration::from_millis(10);
/// Grace window for a holder recorded as `Spawning` before a crash to bind its socket.
pub(super) const SPAWN_GRACE: Duration = Duration::from_secs(2);
/// How often in a row to connect to a holder anew that drops the connection before it gives a
/// snapshot, such as one that can't take any.
const MAX_RECONNECTS: u32 = 3;

/// One View attached to a Terminal.
#[derive(Clone)]
pub(super) struct AttachedView {
    pub(super) conn: ConnectionId,
    pub(super) view: TerminalViewId,
    pub(super) sink: ViewSink,
    pub(super) size: TerminalSize,
    pub(super) last_activity: u64,
}

struct PendingAttach {
    view: AttachedView,
    reply: SyncSender<Result<TerminalSnapshot, RequestError>>,
}

struct PendingResync {
    view: AttachedView,
    reply: SyncSender<Option<TerminalSnapshot>>,
}

/// Commands sent from [`super::Terminals`] to a Terminal's runner thread.
pub(super) enum RunnerCommand {
    Attach {
        sink: ViewSink,
        view: TerminalViewId,
        size: TerminalSize,
        reply: SyncSender<Result<TerminalSnapshot, RequestError>>,
    },
    ResizeView {
        conn: ConnectionId,
        view: TerminalViewId,
        size: TerminalSize,
    },
    Input {
        conn: ConnectionId,
        view: TerminalViewId,
        bytes: Vec<u8>,
    },
    ResyncView {
        conn: ConnectionId,
        old_view: TerminalViewId,
        renewed: TerminalViewId,
        reply: SyncSender<Option<TerminalSnapshot>>,
    },
    Detach {
        conn: ConnectionId,
        view: TerminalViewId,
    },
    ConnectionClosed {
        conn: ConnectionId,
    },
    SetPalette(Box<Palette>),
    Close {
        reason: TerminalEndReason,
        done: Option<SyncSender<()>>,
    },
    /// Lets go of the holder of a Terminal that has ended. The reply comes once the Terminal is
    /// registered as restarting, with its Views.
    ParkForRestart {
        reply: SyncSender<Result<(), RequestError>>,
    },
    /// Steady is shutting down: stop the runner thread. Non-ephemeral holders stay running;
    /// ephemeral holders are stopped so they do not linger unowned.
    Stop,
}

/// Events processed sequentially by one Terminal's runner thread.
pub(super) enum RunnerEvent {
    Command(RunnerCommand),
    Holder(HolderMessage),
    HolderDisconnected,
}

/// Handle held by [`super::Terminals`] for a running or ended-with-holder Terminal.
#[derive(Clone)]
pub(super) struct RunnerHandle {
    id: u64,
    tx: Sender<RunnerEvent>,
}

impl RunnerHandle {
    pub(super) fn id(&self) -> u64 {
        self.id
    }

    pub(super) fn send(&self, command: RunnerCommand) -> bool {
        self.tx.send(RunnerEvent::Command(command)).is_ok()
    }
}

/// What a runner leaves to [`super::Terminals`] when it ends.
pub(super) enum RunnerOutcome {
    /// The Terminal has ended and its holder is gone. It keeps its Views, which see an empty
    /// screen until a Restart.
    Parked {
        views: ParkedViews,
        /// Told once the Terminal is registered as restarting, if that is why it was parked.
        restart: Option<SyncSender<Result<(), RequestError>>>,
    },
    /// The Terminal is gone, or Steady is stopping.
    Removed,
}

/// Called when a runner ends, with the inbox that may hold commands it no longer handles.
pub(super) type OnFinish = Box<dyn FnOnce(RunnerOutcome, &Receiver<RunnerEvent>) + Send + 'static>;

/// Initial state passed into [`spawn_runner`].
pub(super) struct RunnerInit {
    pub(super) context: Arc<Context>,
    pub(super) client: HolderClient,
    pub(super) holder_id: HolderId,
    pub(super) holder_paths: HolderPaths,
    pub(super) acked_cursor: Seq,
    pub(super) exit_seq: Option<Seq>,
    pub(super) record: TerminalRecord,
    pub(super) stored: Option<StoredTerminal>,
    pub(super) initial_views: Vec<AttachedView>,
    pub(super) detached_since: Option<Timestamp>,
    pub(super) on_ended: Option<OnEnded>,
    pub(super) on_finish: OnFinish,
}

/// Starts a Terminal runner thread and returns its command handle and join handle.
pub(super) fn spawn_runner(
    runner_id: u64,
    init: RunnerInit,
) -> io::Result<(RunnerHandle, JoinHandle<()>)> {
    let (tx, rx) = mpsc::channel();
    let handle = RunnerHandle {
        id: runner_id,
        tx: tx.clone(),
    };
    let (reader, writer) = init.client.split();
    let reader_thread = spawn_reader(reader, &tx)?;
    let holder_size = init.record.size;
    let needs_resync_existing_views = !init.initial_views.is_empty();
    let next_activity = init
        .initial_views
        .iter()
        .map(|view| view.last_activity)
        .max()
        .unwrap_or(0);
    let input_prefix = random::ulid((init.context.clock)())
        .map_or_else(|_| format!("r-{runner_id}"), |id| id.to_string());
    let runner = PtyRunner {
        context: init.context,
        writer,
        reader_thread: Some(reader_thread),
        holder_id: init.holder_id,
        holder_paths: init.holder_paths,
        acked_cursor: init.acked_cursor,
        exit_seq: init.exit_seq,
        pending_input_ack: None,
        unacked_inputs: 0,
        input_ack_due: None,
        record: init.record,
        stored: init.stored,
        holder_size,
        resize_in_flight: None,
        snapshot_pending: true,
        rejected_resize: None,
        needs_resync_existing_views,
        snapshot_buf: Vec::new(),
        live_views: init.initial_views,
        pending_attaches: Vec::new(),
        pending_resyncs: Vec::new(),
        next_activity,
        input_prefix,
        next_input_seq: 0,
        last_output_publish: None,
        output_dirty: false,
        output_publish_due: None,
        detached_since: init.detached_since,
        closing: None,
        on_ended: init.on_ended,
        on_finish: Some(init.on_finish),
        reconnects: 0,
        events: tx,
        inbox: rx,
    };
    let thread = thread::Builder::new()
        .name("steady-pty-runner".to_owned())
        .spawn(move || runner.run())?;
    Ok((handle, thread))
}

struct Closing {
    reason: TerminalEndReason,
    kill_at: Option<Instant>,
    done: Vec<SyncSender<()>>,
}

struct PtyRunner {
    context: Arc<Context>,
    writer: HolderWriter,
    reader_thread: Option<JoinHandle<()>>,
    holder_id: HolderId,
    holder_paths: HolderPaths,
    acked_cursor: Seq,
    exit_seq: Option<Seq>,
    pending_input_ack: Option<Seq>,
    unacked_inputs: usize,
    input_ack_due: Option<Instant>,
    record: TerminalRecord,
    stored: Option<StoredTerminal>,
    holder_size: TerminalSize,
    /// Target size of an in-flight `Resize`, paired with how many stale snapshots from prior
    /// requests may arrive before accepting whatever size the holder reports (so a failed
    /// `emulator.resize` cannot wedge pending callers).
    resize_in_flight: Option<(TerminalSize, u8)>,
    /// Whether at least one `Attach` or `Resize` snapshot is currently owed by the holder.
    snapshot_pending: bool,
    /// A target size that the holder just declined to apply (e.g. emulator resize failure);
    /// cleared once `desired_size()` changes.
    rejected_resize: Option<TerminalSize>,
    needs_resync_existing_views: bool,
    snapshot_buf: Vec<u8>,
    live_views: Vec<AttachedView>,
    pending_attaches: Vec<PendingAttach>,
    pending_resyncs: Vec<PendingResync>,
    next_activity: u64,
    input_prefix: String,
    next_input_seq: u64,
    last_output_publish: Option<Instant>,
    output_dirty: bool,
    output_publish_due: Option<Instant>,
    detached_since: Option<Timestamp>,
    closing: Option<Closing>,
    on_ended: Option<OnEnded>,
    on_finish: Option<OnFinish>,
    /// Connections to the holder that dropped since it last gave a snapshot.
    reconnects: u32,
    /// Feeds `inbox`, for the thread that reads from the holder.
    events: Sender<RunnerEvent>,
    inbox: Receiver<RunnerEvent>,
}

impl PtyRunner {
    fn run(mut self) {
        let mut finish_outcome = RunnerOutcome::Removed;
        loop {
            if self.check_timers() {
                break;
            }
            let event = match self.next_timeout() {
                Some(wait) => match self.inbox.recv_timeout(wait) {
                    Ok(event) => event,
                    Err(RecvTimeoutError::Timeout) => continue,
                    Err(RecvTimeoutError::Disconnected) => break,
                },
                None => match self.inbox.recv() {
                    Ok(event) => event,
                    Err(_) => break,
                },
            };
            match event {
                RunnerEvent::Command(command) => match self.handle_command(command) {
                    LoopAction::Continue => {}
                    LoopAction::Exit(outcome) => {
                        finish_outcome = outcome;
                        break;
                    }
                },
                RunnerEvent::Holder(message) => match self.handle_holder(message) {
                    LoopAction::Continue => {}
                    LoopAction::Exit(outcome) => {
                        finish_outcome = outcome;
                        break;
                    }
                },
                RunnerEvent::HolderDisconnected => {
                    if self.reconnect() {
                        continue;
                    }
                    finish_outcome = self.handle_disconnected();
                    break;
                }
            }
        }
        self.writer.shutdown();
        if let Some(reader) = self.reader_thread.take() {
            let _ = reader.join();
        }
        if let Some(on_finish) = self.on_finish.take() {
            on_finish(finish_outcome, &self.inbox);
        }
    }

    fn next_timeout(&self) -> Option<Duration> {
        let now = Instant::now();
        let mut earliest: Option<Duration> = None;
        let mut consider = |duration: Duration| {
            earliest = Some(match earliest {
                Some(current) => current.min(duration),
                None => duration,
            });
        };
        if let Some(due) = self.input_ack_due {
            consider(due.saturating_duration_since(now));
        }
        if let Some(due) = self.output_publish_due {
            consider(due.saturating_duration_since(now));
        }
        if let Some(closing) = &self.closing
            && let Some(kill_at) = closing.kill_at
        {
            consider(kill_at.saturating_duration_since(now));
        }
        if self.record.ephemeral && self.detached_since.is_some() && self.closing.is_none() {
            consider(EPHEMERAL_POLL_INTERVAL);
        }
        earliest
    }

    /// Runs periodic timers. Returns `true` when the runner has finished and should exit.
    fn check_timers(&mut self) -> bool {
        let now = Instant::now();
        if self.input_ack_due.is_some_and(|due| due <= now) {
            self.flush_input_ack();
        }
        if self.output_publish_due.is_some_and(|due| due <= now) {
            self.flush_output_publish();
        }
        if let Some(closing) = &mut self.closing
            && closing.kill_at.is_some_and(|at| at <= now)
        {
            tracing::warn!(terminal_id = %self.record.id, "killing a Terminal that ignored SIGHUP");
            let _ = self.writer.signal(Signal::Kill);
            closing.kill_at = None;
        }
        if self.record.ephemeral
            && self.closing.is_none()
            && let Some(since) = self.detached_since
        {
            let clock_now = (self.context.clock)();
            let idle_ms = clock_now.unix_millis().saturating_sub(since.unix_millis());
            if idle_ms >= EPHEMERAL_IDLE_TIMEOUT.as_millis() as i64 {
                tracing::info!(
                    terminal_id = %self.record.id,
                    "ephemeral Terminal reached 10-minute idle timeout"
                );
                return self.begin_close(TerminalEndReason::IdleTimeout, None);
            }
        }
        false
    }

    fn handle_command(&mut self, command: RunnerCommand) -> LoopAction {
        match command {
            RunnerCommand::Attach {
                sink,
                view,
                size,
                reply,
            } => {
                if self.closing.is_some() {
                    let _ = reply.send(Err(RequestError {
                        code: ErrorCode::UnknownTerminal,
                        message: "there is no such Terminal".to_owned(),
                    }));
                    return LoopAction::Continue;
                }
                self.next_activity += 1;
                let attached = AttachedView {
                    conn: sink.connection_id(),
                    view,
                    sink,
                    size,
                    last_activity: self.next_activity,
                };
                self.detached_since = None;
                self.pending_attaches.push(PendingAttach {
                    view: attached,
                    reply,
                });
                self.sync_size(true);
                LoopAction::Continue
            }
            RunnerCommand::ResizeView { conn, view, size } => {
                self.next_activity += 1;
                let activity = self.next_activity;
                if self.update_view(conn, view, |v| {
                    v.size = size;
                    v.last_activity = activity;
                }) {
                    self.sync_size(false);
                }
                LoopAction::Continue
            }
            RunnerCommand::Input { conn, view, bytes } => {
                self.next_activity += 1;
                let activity = self.next_activity;
                if self.update_view(conn, view, |v| {
                    v.last_activity = activity;
                }) {
                    // Resize before writing input so the program observes the active View's size.
                    self.sync_size(false);
                }
                if self.exit_seq.is_none() && self.closing.is_none() && !bytes.is_empty() {
                    self.next_input_seq += 1;
                    let command_id =
                        CommandId::new(format!("{}-{}", self.input_prefix, self.next_input_seq));
                    if let Err(error) = self.writer.write_input(command_id, &bytes) {
                        tracing::debug!(terminal_id = %self.record.id, %error, "cannot write Terminal input");
                    }
                }
                LoopAction::Continue
            }
            RunnerCommand::ResyncView {
                conn,
                old_view,
                renewed,
                reply,
            } => {
                if self.closing.is_some() {
                    let _ = reply.send(None);
                    return LoopAction::Continue;
                }
                if let Some(mut existing) = self.take_view(conn, old_view) {
                    existing.view = renewed;
                    self.pending_resyncs.push(PendingResync {
                        view: existing,
                        reply,
                    });
                    // Backpressure resync is not activity, so it never changes the size.
                    if self.resize_in_flight.is_none() {
                        self.snapshot_pending = true;
                        let _ = self.writer.attach();
                    }
                } else {
                    let _ = reply.send(None);
                }
                LoopAction::Continue
            }
            RunnerCommand::Detach { conn, view } => {
                self.remove_view(conn, view);
                self.after_view_removed();
                LoopAction::Continue
            }
            RunnerCommand::ConnectionClosed { conn } => {
                self.remove_connection_views(conn);
                self.after_view_removed();
                LoopAction::Continue
            }
            RunnerCommand::SetPalette(palette) => {
                if self.closing.is_none()
                    && let Err(error) = self.writer.set_palette(&palette)
                {
                    tracing::debug!(terminal_id = %self.record.id, %error, "cannot push palette to PTY holder");
                }
                LoopAction::Continue
            }
            RunnerCommand::Close { reason, done } => {
                if self.begin_close(reason, done) {
                    LoopAction::Exit(RunnerOutcome::Removed)
                } else {
                    LoopAction::Continue
                }
            }
            RunnerCommand::ParkForRestart { reply } => {
                let Some(exit_seq) = self.exit_seq else {
                    let _ = reply.send(Err(RequestError {
                        code: ErrorCode::TerminalRunning,
                        message: "the Terminal is still running".to_owned(),
                    }));
                    return LoopAction::Continue;
                };
                let _ = self.writer.acknowledge(exit_seq);
                let mut views = self.park_views();
                self.wait_holder_eof(|command| views.apply(command));
                remove_holder_files(&self.holder_paths);
                LoopAction::Exit(RunnerOutcome::Parked {
                    views,
                    restart: Some(reply),
                })
            }
            RunnerCommand::Stop => {
                self.flush_input_ack();
                if self.output_dirty {
                    self.flush_output_publish();
                }
                if self.record.ephemeral {
                    // Ephemeral Terminals are not persisted across Steady restarts; stop their
                    // holders cleanly so they do not become unowned orphans.
                    self.stop_ephemeral_on_shutdown();
                }
                LoopAction::Exit(RunnerOutcome::Removed)
            }
        }
    }

    fn handle_holder(&mut self, message: HolderMessage) -> LoopAction {
        match message {
            HolderMessage::Snapshot {
                size,
                resync,
                more,
                bytes,
            } => {
                self.snapshot_buf.extend_from_slice(&bytes);
                if !more {
                    let bytes = std::mem::take(&mut self.snapshot_buf);
                    let size = terminal_size(size);
                    self.handle_snapshot(size, resync, bytes);
                }
                LoopAction::Continue
            }
            HolderMessage::TerminalOutput { bytes } => {
                if !bytes.is_empty() {
                    for view in &self.live_views {
                        view.sink.send_output(view.view, bytes.clone());
                    }
                    self.record.output_count =
                        self.record.output_count.saturating_add(bytes.len() as u64);
                    self.note_output_published();
                }
                LoopAction::Continue
            }
            HolderMessage::TerminalReport(report) => {
                self.handle_report(report);
                LoopAction::Continue
            }
            HolderMessage::Record(SpooledRecord { seq, record }) => self.handle_record(seq, record),
            HolderMessage::CursorOutOfRange { acknowledged, .. } => {
                self.acked_cursor = acknowledged;
                let _ = self.writer.read_from(acknowledged);
                LoopAction::Continue
            }
            HolderMessage::Welcome { .. }
            | HolderMessage::Rejected { .. }
            | HolderMessage::LinkQueued
            | HolderMessage::LinkReply { .. } => LoopAction::Continue,
        }
    }

    fn handle_snapshot(&mut self, size: TerminalSize, resync: bool, bytes: Vec<u8>) {
        self.reconnects = 0;
        let size_changed = size != self.holder_size;
        self.holder_size = size;
        if size_changed || self.record.size != size {
            self.record.size = size;
            self.persist_and_publish();
        }
        let snapshot = TerminalSnapshot { size, bytes };
        let satisfies_resize = match self.resize_in_flight {
            None => {
                self.snapshot_pending = false;
                true
            }
            Some((target, _)) if target == size => {
                self.resize_in_flight = None;
                self.rejected_resize = None;
                self.snapshot_pending = false;
                true
            }
            Some((target, 0)) => {
                // The holder answered our resize with a different size (e.g. emulator resize
                // failed). Accept the holder's reported size so pending callers cannot wedge.
                self.resize_in_flight = None;
                self.rejected_resize = Some(target);
                self.snapshot_pending = false;
                true
            }
            Some((target, allow_stale)) => {
                self.resize_in_flight = Some((target, allow_stale - 1));
                false
            }
        };
        if resync || size_changed || self.needs_resync_existing_views {
            self.needs_resync_existing_views = false;
            for view in &self.live_views {
                view.sink.send_resync(view.view, snapshot.clone());
            }
        }
        if satisfies_resize {
            for pending in std::mem::take(&mut self.pending_attaches) {
                let _ = pending.reply.send(Ok(snapshot.clone()));
                self.live_views.push(pending.view);
            }
            for pending in std::mem::take(&mut self.pending_resyncs) {
                let _ = pending.reply.send(Some(snapshot.clone()));
                self.live_views.push(pending.view);
            }
            // A View may have changed or detached while the snapshot was in flight.
            self.sync_size(false);
        }
    }

    fn handle_report(&mut self, report: TerminalReport) {
        let changed = match report {
            TerminalReport::Title(title) => {
                let title = (!title.is_empty()).then_some(title);
                if self.record.title != title {
                    self.record.title = title;
                    true
                } else {
                    false
                }
            }
            TerminalReport::WorkingDirectory(path) => {
                let cwd = path.to_string_lossy().into_owned();
                if self.record.cwd != cwd {
                    self.record.cwd = cwd;
                    true
                } else {
                    false
                }
            }
            TerminalReport::Bell { count } => {
                if self.record.bell_count != count {
                    self.record.bell_count = count;
                    true
                } else {
                    false
                }
            }
            TerminalReport::ForegroundProgram { name, is_shell } => {
                let fg = Some(ForegroundProgram { name, is_shell });
                if self.record.foreground_program != fg {
                    self.record.foreground_program = fg;
                    true
                } else {
                    false
                }
            }
        };
        if changed {
            self.persist_and_publish();
        }
    }

    fn handle_record(&mut self, seq: Seq, record: Record) -> LoopAction {
        match record {
            Record::InputWritten { .. } => {
                if self.exit_seq.is_none() && seq > self.acked_cursor {
                    self.pending_input_ack = Some(seq);
                    self.unacked_inputs += 1;
                    if self.unacked_inputs >= INPUT_ACK_BATCH {
                        self.flush_input_ack();
                    } else if self.input_ack_due.is_none() {
                        self.input_ack_due = Some(Instant::now() + INPUT_ACK_DELAY);
                    }
                }
                LoopAction::Continue
            }
            Record::Exit { status } => {
                self.exit_seq = Some(seq);
                self.pending_input_ack = None;
                self.unacked_inputs = 0;
                self.input_ack_due = None;
                if self.closing.is_some() {
                    self.finish_close();
                    return LoopAction::Exit(RunnerOutcome::Removed);
                }
                let reason = exit_reason(status);
                if self.record.on_exit == TerminalOnExit::Close
                    || self.record.kind == TerminalKind::SignIn
                {
                    self.teardown_and_remove(reason, Vec::new());
                    return LoopAction::Exit(RunnerOutcome::Removed);
                }
                // Keep the holder alive (do NOT acknowledge `exit_seq`) so late attaches and
                // Steady restarts still receive the program's last screen until Restart or close.
                self.record.state = TerminalState::Ended {
                    reason: reason.clone(),
                };
                self.persist_exit(seq);
                self.fire_on_ended(reason);
                LoopAction::Continue
            }
            Record::Output { .. } | Record::LinkFrame { .. } | Record::Unknown { .. } => {
                LoopAction::Continue
            }
        }
    }

    /// Connects to the holder anew after the connection dropped, if the holder is still there.
    /// Returns whether it did.
    fn reconnect(&mut self) -> bool {
        self.reconnects += 1;
        if self.reconnects > MAX_RECONNECTS {
            return false;
        }
        let client = match HolderClient::connect(&self.holder_paths.socket) {
            Ok(client) if client.protocol_version() == PROTOCOL_VERSION => client,
            _ => return false,
        };
        let (reader, writer) = client.split();
        if let Some(ended) = self.reader_thread.take() {
            let _ = ended.join();
        }
        match spawn_reader(reader, &self.events) {
            Ok(thread) => self.reader_thread = Some(thread),
            Err(error) => {
                tracing::error!(terminal_id = %self.record.id, %error, "cannot read from a PTY holder");
                return false;
            }
        }
        tracing::warn!(terminal_id = %self.record.id, "connected to a PTY holder anew");
        self.writer = writer;
        self.snapshot_buf.clear();
        self.resize_in_flight = None;
        self.snapshot_pending = false;
        self.needs_resync_existing_views = true;
        // The exit's record is read, but not acknowledged, so it isn't asked for again.
        let read = self.exit_seq.unwrap_or(self.acked_cursor);
        let _ = self.writer.read_from(read);
        if let Some(closing) = &self.closing {
            let signal = if closing.kill_at.is_some() {
                Signal::Hangup
            } else {
                Signal::Kill
            };
            let _ = self.writer.signal(signal);
        }
        self.sync_size(true);
        true
    }

    fn handle_disconnected(&mut self) -> RunnerOutcome {
        // A holder that is there but of no use would keep a program that nobody can reach.
        let ended = stop_pty_holder_socket(&self.holder_paths, self.exit_seq);
        if let Err(error) = &ended {
            tracing::error!(terminal_id = %self.record.id, %error, "cannot end a PTY holder");
        }
        if self.closing.is_some() {
            self.finish_close();
            return RunnerOutcome::Removed;
        }
        let now = (self.context.clock)();
        let already_ended = matches!(self.record.state, TerminalState::Ended { .. });
        if !already_ended {
            self.record.state = TerminalState::Ended {
                reason: TerminalEndReason::HolderLost,
            };
        }
        if self.record.ephemeral {
            self.teardown_and_remove(TerminalEndReason::HolderLost, Vec::new());
            return RunnerOutcome::Removed;
        }
        let mut exists = true;
        if let Some(stored) = &mut self.stored {
            sync_stored(stored, &self.record);
            let stored_snapshot = stored.clone();
            let holder_id = self.holder_id.clone();
            exists = self
                .context
                .database
                .write(move |tx| {
                    holders::ended(tx, &holder_id, HolderState::Lost)?;
                    db_terminals::update_live(tx, &stored_snapshot, now)
                })
                .unwrap_or(true);
        }
        if !already_ended {
            self.fire_on_ended(TerminalEndReason::HolderLost);
        }
        if !exists {
            // Its Project or Thread was deleted.
            self.fail_pending_views_for_removal();
            return RunnerOutcome::Removed;
        }
        RunnerOutcome::Parked {
            views: self.park_views(),
            restart: None,
        }
    }

    /// Takes the Views out of the runner, and answers those that wait for a snapshot with an
    /// empty screen.
    fn park_views(&mut self) -> ParkedViews {
        let empty = TerminalSnapshot {
            size: self.record.size,
            bytes: Vec::new(),
        };
        let mut views = std::mem::take(&mut self.live_views);
        for pending in std::mem::take(&mut self.pending_attaches) {
            let _ = pending.reply.send(Ok(empty.clone()));
            views.push(pending.view);
        }
        for pending in std::mem::take(&mut self.pending_resyncs) {
            let _ = pending.reply.send(Some(empty.clone()));
            views.push(pending.view);
        }
        ParkedViews::new(self.record.size, views)
    }

    /// Starts closing this Terminal. Returns `true` if the close finished immediately (already
    /// exited), or `false` if waiting for the child to exit after `SIGHUP`.
    fn begin_close(&mut self, reason: TerminalEndReason, done: Option<SyncSender<()>>) -> bool {
        if let Some(closing) = &mut self.closing {
            closing.done.extend(done);
            return false;
        }
        self.closing = Some(Closing {
            reason,
            kill_at: (self.exit_seq.is_none()).then(|| Instant::now() + CLOSE_GRACE),
            done: done.into_iter().collect(),
        });
        if self.exit_seq.is_some() {
            self.finish_close();
            return true;
        }
        // If the connection has dropped, `HolderDisconnected` comes next and takes it from there.
        let _ = self.writer.signal(Signal::Hangup);
        false
    }

    fn finish_close(&mut self) {
        let Some(closing) = self.closing.take() else {
            return;
        };
        self.teardown_and_remove(closing.reason, closing.done);
    }

    /// Lets the holder go, removes the Terminal with its last state, and tells whoever waits.
    fn teardown_and_remove(&mut self, reason: TerminalEndReason, done: Vec<SyncSender<()>>) {
        if let Some(exit_seq) = self.exit_seq {
            let _ = self.writer.acknowledge(exit_seq);
            self.wait_holder_eof(drop);
        }
        remove_holder_files(&self.holder_paths);
        let now = (self.context.clock)();
        self.record.state = TerminalState::Ended {
            reason: reason.clone(),
        };
        let record = self.record.clone();
        let id = self.record.id.clone();
        let holder_id = self.holder_id.clone();
        let removed = self.context.database.write(move |tx| {
            // Subscribers see why it ended before its record goes.
            if record.ephemeral {
                db_terminals::publish_record(tx, &record, now)?;
                db_terminals::delete_index_record(tx, &id, now)?;
            } else if db_terminals::get(tx, &id)?.is_some() {
                db_terminals::publish_record(tx, &record, now)?;
                db_terminals::delete(tx, &id, now)?;
            }
            holders::delete(tx, &holder_id)
        });
        if let Err(error) = removed {
            tracing::warn!(terminal_id = %self.record.id, %error, "cannot remove a Terminal");
        }
        self.fail_pending_views_for_removal();
        self.fire_on_ended(reason);
        for waiter in done {
            let _ = waiter.send(());
        }
    }

    fn stop_ephemeral_on_shutdown(&mut self) {
        self.writer.shutdown();
        if let Some(reader) = self.reader_thread.take() {
            let _ = reader.join();
        }
        let stopped = stop_pty_holder_socket(&self.holder_paths, self.exit_seq);
        let now = (self.context.clock)();
        let id = self.record.id.clone();
        let holder_id = self.holder_id.clone();
        let _ = self.context.database.write(move |tx| {
            db_terminals::delete_index_record(tx, &id, now)?;
            // The next Steady ends one that is still there.
            if stopped.is_ok() {
                holders::delete(tx, &holder_id)?;
            }
            Ok(())
        });
        self.fail_pending_views_for_removal();
    }

    /// Waits for the holder to close the connection, once its exit is acknowledged, and hands
    /// the commands that come meanwhile to `command`.
    fn wait_holder_eof(&mut self, mut command: impl FnMut(RunnerCommand)) {
        let deadline = Instant::now() + TEARDOWN_TIMEOUT;
        while let Some(left) = deadline.checked_duration_since(Instant::now()) {
            match self.inbox.recv_timeout(left) {
                Ok(RunnerEvent::Command(it)) => command(it),
                Ok(RunnerEvent::Holder(_)) => {}
                Ok(RunnerEvent::HolderDisconnected) | Err(_) => break,
            }
        }
    }

    fn fail_pending_views_for_removal(&mut self) {
        for pending in std::mem::take(&mut self.pending_attaches) {
            let _ = pending.reply.send(Err(RequestError {
                code: ErrorCode::UnknownTerminal,
                message: "the Terminal has ended".to_owned(),
            }));
        }
        for pending in std::mem::take(&mut self.pending_resyncs) {
            let _ = pending.reply.send(None);
        }
    }

    fn fire_on_ended(&mut self, reason: TerminalEndReason) {
        if let Some(callback) = self.on_ended.take() {
            callback(reason);
        }
    }

    fn desired_size(&self) -> Option<TerminalSize> {
        self.live_views
            .iter()
            .chain(self.pending_attaches.iter().map(|pending| &pending.view))
            .chain(self.pending_resyncs.iter().map(|pending| &pending.view))
            .max_by_key(|view| view.last_activity)
            .map(|view| view.size)
    }

    fn sync_size(&mut self, force_attach_snapshot: bool) {
        let current_target = self
            .resize_in_flight
            .map_or(self.holder_size, |(target, _)| target);
        if let Some(desired) = self.desired_size() {
            if self.rejected_resize != Some(desired) {
                self.rejected_resize = None;
            }
            if desired != current_target && self.rejected_resize != Some(desired) {
                let allow_stale = u8::from(self.snapshot_pending);
                self.resize_in_flight = Some((desired, allow_stale));
                self.snapshot_pending = true;
                if let Err(error) = self.writer.resize(pty_size(desired)) {
                    tracing::debug!(terminal_id = %self.record.id, %error, "cannot resize PTY holder");
                }
                return;
            }
        }
        if force_attach_snapshot && self.resize_in_flight.is_none() {
            self.snapshot_pending = true;
            if let Err(error) = self.writer.attach() {
                tracing::debug!(terminal_id = %self.record.id, %error, "cannot attach to PTY holder");
            }
        }
    }

    fn update_view(
        &mut self,
        conn: ConnectionId,
        view: TerminalViewId,
        mut update: impl FnMut(&mut AttachedView),
    ) -> bool {
        if let Some(found) = self
            .live_views
            .iter_mut()
            .find(|it| it.conn == conn && it.view == view)
        {
            update(found);
            return true;
        }
        if let Some(found) = self
            .pending_attaches
            .iter_mut()
            .find(|it| it.view.conn == conn && it.view.view == view)
        {
            update(&mut found.view);
            return true;
        }
        if let Some(found) = self
            .pending_resyncs
            .iter_mut()
            .find(|it| it.view.conn == conn && it.view.view == view)
        {
            update(&mut found.view);
            return true;
        }
        false
    }

    fn take_view(&mut self, conn: ConnectionId, view: TerminalViewId) -> Option<AttachedView> {
        if let Some(index) = self
            .live_views
            .iter()
            .position(|it| it.conn == conn && it.view == view)
        {
            return Some(self.live_views.remove(index));
        }
        if let Some(index) = self
            .pending_attaches
            .iter()
            .position(|it| it.view.conn == conn && it.view.view == view)
        {
            return Some(self.pending_attaches.remove(index).view);
        }
        if let Some(index) = self
            .pending_resyncs
            .iter()
            .position(|it| it.view.conn == conn && it.view.view == view)
        {
            return Some(self.pending_resyncs.remove(index).view);
        }
        None
    }

    fn remove_view(&mut self, conn: ConnectionId, view: TerminalViewId) {
        self.live_views
            .retain(|it| !(it.conn == conn && it.view == view));
        self.pending_attaches
            .retain(|it| !(it.view.conn == conn && it.view.view == view));
        self.pending_resyncs
            .retain(|it| !(it.view.conn == conn && it.view.view == view));
    }

    fn remove_connection_views(&mut self, conn: ConnectionId) {
        self.live_views.retain(|it| it.conn != conn);
        self.pending_attaches.retain(|it| it.view.conn != conn);
        self.pending_resyncs.retain(|it| it.view.conn != conn);
    }

    fn has_any_views(&self) -> bool {
        !self.live_views.is_empty()
            || !self.pending_attaches.is_empty()
            || !self.pending_resyncs.is_empty()
    }

    fn after_view_removed(&mut self) {
        if self.has_any_views() {
            self.sync_size(false);
        } else if self.record.ephemeral && self.detached_since.is_none() {
            self.detached_since = Some((self.context.clock)());
        }
    }

    fn flush_input_ack(&mut self) {
        self.input_ack_due = None;
        self.unacked_inputs = 0;
        let Some(seq) = self.pending_input_ack.take() else {
            return;
        };
        if self.exit_seq.is_some() || seq <= self.acked_cursor {
            return;
        }
        if self.writer.acknowledge(seq).is_ok() {
            self.acked_cursor = seq;
            let holder_id = self.holder_id.clone();
            let _ = self
                .context
                .database
                .write(move |tx| holders::set_cursor(tx, &holder_id, seq));
        }
    }

    fn note_output_published(&mut self) {
        let now = Instant::now();
        let should_publish_now = match self.last_output_publish {
            None => true,
            Some(last) => now.duration_since(last) >= OUTPUT_PUBLISH_INTERVAL,
        };
        if should_publish_now {
            self.flush_output_publish();
        } else {
            self.output_dirty = true;
            if self.output_publish_due.is_none() {
                let last = self.last_output_publish.unwrap_or(now);
                self.output_publish_due = Some(last + OUTPUT_PUBLISH_INTERVAL);
            }
        }
    }

    fn flush_output_publish(&mut self) {
        self.output_dirty = false;
        self.output_publish_due = None;
        self.last_output_publish = Some(Instant::now());
        self.persist_and_publish();
    }

    fn persist_and_publish(&mut self) {
        self.output_dirty = false;
        self.output_publish_due = None;
        let now = (self.context.clock)();
        if let Some(stored) = &mut self.stored {
            sync_stored(stored, &self.record);
            let stored_snapshot = stored.clone();
            if let Err(error) = self
                .context
                .database
                .write(move |tx| db_terminals::update_live(tx, &stored_snapshot, now))
            {
                tracing::warn!(terminal_id = %self.record.id, %error, "cannot persist Terminal state");
            }
        } else {
            let record = self.record.clone();
            if let Err(error) = self
                .context
                .database
                .write(move |tx| db_terminals::publish_record(tx, &record, now))
            {
                tracing::warn!(terminal_id = %self.record.id, %error, "cannot publish ephemeral Terminal record");
            }
        }
    }

    fn persist_exit(&mut self, exit_seq: Seq) {
        self.output_dirty = false;
        self.output_publish_due = None;
        let now = (self.context.clock)();
        if let Some(stored) = &mut self.stored {
            sync_stored(stored, &self.record);
            let stored_snapshot = stored.clone();
            let holder_id = self.holder_id.clone();
            if let Err(error) = self.context.database.write(move |tx| {
                holders::set_cursor(tx, &holder_id, exit_seq)?;
                holders::ended(tx, &holder_id, HolderState::Exited)?;
                db_terminals::update_live(tx, &stored_snapshot, now)?;
                Ok(())
            }) {
                tracing::warn!(terminal_id = %self.record.id, %error, "cannot persist Terminal exit");
            }
        } else {
            let record = self.record.clone();
            let _ = self
                .context
                .database
                .write(move |tx| db_terminals::publish_record(tx, &record, now));
        }
    }
}

enum LoopAction {
    Continue,
    Exit(RunnerOutcome),
}

fn sync_stored(stored: &mut StoredTerminal, record: &TerminalRecord) {
    stored.title = record.title.clone();
    stored.cwd = record.cwd.clone();
    stored.foreground_program = record.foreground_program.clone();
    stored.size = record.size;
    stored.state = record.state.clone();
    stored.attachable = record.attachable;
    stored.bell_count = record.bell_count;
    stored.output_count = record.output_count;
}

fn spawn_reader(reader: HolderReader, tx: &Sender<RunnerEvent>) -> io::Result<JoinHandle<()>> {
    let tx = tx.clone();
    thread::Builder::new()
        .name("steady-pty-reader".to_owned())
        .spawn(move || forward_holder(reader, &tx))
}

fn forward_holder(mut reader: HolderReader, tx: &Sender<RunnerEvent>) {
    loop {
        match reader.next_message() {
            Ok(Some(message)) => {
                if tx.send(RunnerEvent::Holder(message)).is_err() {
                    return;
                }
            }
            Ok(None) => break,
            Err(error) => {
                tracing::debug!(%error, "PTY holder reader ended");
                break;
            }
        }
    }
    let _ = tx.send(RunnerEvent::HolderDisconnected);
}

pub(super) fn pty_size(size: TerminalSize) -> PtySize {
    PtySize {
        columns: size.columns,
        rows: size.rows,
    }
}

pub(super) fn terminal_size(size: PtySize) -> TerminalSize {
    TerminalSize {
        columns: size.columns,
        rows: size.rows,
    }
}

fn exit_reason(status: ExitStatus) -> TerminalEndReason {
    match status {
        ExitStatus::Code(code) => TerminalEndReason::Exited { code },
        ExitStatus::Signal(signal) => TerminalEndReason::Signaled { signal },
    }
}

/// Whether a holder connection error indicates that no holder is listening any more.
pub(super) fn is_gone(error: &ClientError) -> bool {
    matches!(error, ClientError::Io(error) if matches!(
        error.kind(),
        io::ErrorKind::NotFound | io::ErrorKind::ConnectionRefused
    ))
}

/// Connects to an existing holder, retrying up to `grace` when it was still starting.
pub(super) fn connect_with_grace(
    socket: &Path,
    grace: Duration,
) -> Result<HolderClient, ClientError> {
    let until = Instant::now() + grace;
    loop {
        match HolderClient::connect(socket) {
            Err(error) if is_gone(&error) && Instant::now() < until => {
                thread::sleep(SPAWN_POLL);
            }
            result => return result,
        }
    }
}

/// Stops a PTY holder (sending `SIGHUP`, escalating to `SIGKILL` after [`CLOSE_GRACE`], then
/// acknowledging its `Exit` record) and removes any leftover socket/spool files.
pub(super) fn stop_pty_holder(holder: &Holder) -> Result<(), ClientError> {
    let grace = match holder.state {
        HolderState::Spawning => SPAWN_GRACE,
        _ => Duration::ZERO,
    };
    let mut client = match connect_with_grace(&holder.paths.socket, grace) {
        Ok(client) => client,
        Err(error) if is_gone(&error) => {
            remove_holder_files(&holder.paths);
            return Ok(());
        }
        Err(error) => return Err(error),
    };
    stop_connected_pty_holder(&mut client, &holder.paths, None)
}

/// Stops a PTY holder by its paths (used for ephemeral shutdown or Restart cleanup).
pub(super) fn stop_pty_holder_socket(
    paths: &HolderPaths,
    known_exit_seq: Option<Seq>,
) -> Result<(), ClientError> {
    let mut client = match HolderClient::connect(&paths.socket) {
        Ok(client) => client,
        Err(error) if is_gone(&error) => {
            remove_holder_files(paths);
            return Ok(());
        }
        Err(error) => return Err(error),
    };
    stop_connected_pty_holder(&mut client, paths, known_exit_seq)
}

fn stop_connected_pty_holder(
    client: &mut HolderClient,
    paths: &HolderPaths,
    known_exit_seq: Option<Seq>,
) -> Result<(), ClientError> {
    if let Some(exit_seq) = known_exit_seq {
        let _ = client.acknowledge(exit_seq);
        let _ = drain_until_eof(client, TEARDOWN_TIMEOUT);
        remove_holder_files(paths);
        return Ok(());
    }
    let _ = client.signal(Signal::Hangup);
    let _ = client.read_from(0);
    let kill_at = Instant::now() + CLOSE_GRACE;
    let mut killed = false;
    let deadline = Instant::now() + CLOSE_GRACE + TEARDOWN_TIMEOUT;
    loop {
        let now = Instant::now();
        if now >= deadline {
            break;
        }
        if !killed && now >= kill_at {
            let _ = client.signal(Signal::Kill);
            killed = true;
        }
        let step_deadline = if !killed { kill_at } else { deadline };
        let wait = step_deadline.saturating_duration_since(now);
        match client.next_message_timeout(wait.max(Duration::from_millis(1))) {
            Ok(Some(HolderMessage::Record(SpooledRecord {
                seq,
                record: Record::Exit { .. },
            }))) => {
                let _ = client.acknowledge(seq);
                let _ = drain_until_eof(client, TEARDOWN_TIMEOUT);
                break;
            }
            Ok(Some(HolderMessage::CursorOutOfRange { acknowledged, .. })) => {
                let _ = client.read_from(acknowledged);
            }
            Ok(Some(_)) => {}
            Ok(None) => break,
            Err(ClientError::TimedOut) => {}
            Err(error) => return Err(error),
        }
    }
    remove_holder_files(paths);
    Ok(())
}

fn drain_until_eof(client: &mut HolderClient, timeout: Duration) -> Result<(), ClientError> {
    let deadline = Instant::now() + timeout;
    while let Some(left) = deadline.checked_duration_since(Instant::now()) {
        match client.next_message_timeout(left) {
            Ok(Some(_)) => {}
            Ok(None) => return Ok(()),
            Err(ClientError::TimedOut) => return Ok(()),
            Err(error) => return Err(error),
        }
    }
    Ok(())
}

/// Removes a holder's socket, spool, and temporary spool files if they still exist on disk.
pub(super) fn remove_holder_files(paths: &HolderPaths) {
    let mut unfinished_spool = paths.spool.clone().into_os_string();
    unfinished_spool.push(".tmp");
    for path in [
        paths.socket.as_os_str(),
        paths.spool.as_os_str(),
        &unfinished_spool,
    ] {
        let _ = fs::remove_file(path);
    }
}

/// Builds the environment variable map and removal list for a Terminal PTY child.
pub(super) fn terminal_environment(
    terminal_id: &TerminalId,
    project_id: Option<&str>,
    thread_id: Option<&str>,
    extra_env: &BTreeMap<String, String>,
) -> (Vec<String>, BTreeMap<String, String>) {
    let remove = vec![
        "TERM_PROGRAM".to_owned(),
        "TERM_PROGRAM_VERSION".to_owned(),
        "STEAD_THREAD".to_owned(),
        "STEAD_PROJECT".to_owned(),
        "STEAD_TERMINAL".to_owned(),
    ];
    let mut env = BTreeMap::new();
    env.insert("TERM".to_owned(), "xterm-256color".to_owned());
    env.insert("COLORTERM".to_owned(), "truecolor".to_owned());
    for (key, value) in extra_env {
        env.insert(key.clone(), value.clone());
    }
    env.insert("TERM_PROGRAM".to_owned(), "stead".to_owned());
    env.insert("STEAD_TERMINAL".to_owned(), terminal_id.as_str().to_owned());
    if let Some(project_id) = project_id {
        env.insert("STEAD_PROJECT".to_owned(), project_id.to_owned());
    }
    if let Some(thread_id) = thread_id {
        env.insert("STEAD_THREAD".to_owned(), thread_id.to_owned());
    }
    (remove, env)
}
