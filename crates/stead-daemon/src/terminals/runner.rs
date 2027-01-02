//! The per-Terminal PTY holder runner: streams output and resyncs to attached Views, applies
//! latest-activity sizing, forwards palette updates, batches `InputWritten` acknowledgements,
//! publishes holder reports and output counters to the Environment index, and enforces the
//! 10-minute idle timeout on ephemeral Terminals.

use std::collections::{BTreeMap, VecDeque};
use std::fmt;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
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
use stead_protocol::server::{DedupeKey, TerminalSnapshot, TerminalViewId};
use stead_protocol::terminal::{
    ForegroundProgram, TerminalEndReason, TerminalId, TerminalKind, TerminalOnExit, TerminalRecord,
    TerminalSize, TerminalState,
};

use crate::connections::{ConnectionId, ViewSink};
use crate::database::holders::{self, Holder, HolderState};
use crate::database::terminals::{self as db_terminals, StoredTerminal};
use crate::database::{WriteTx, environment_index};
use crate::random;
use stead_protocol::terminal::TERMINAL_RECORD_KIND;

use super::open::remove_file_if_present;
use super::parked::ParkedViews;
use super::{
    Context, END_RETRY_INITIAL, END_RETRY_MAX, EPHEMERAL_IDLE_TIMEOUT, OnEnded, close_outcome,
    not_attachable, record_answer, unknown_terminal,
};

/// How many `InputWritten` records accumulate before flushing a batched `Acknowledge`.
const INPUT_ACK_BATCH: usize = 64;
/// How long an unacknowledged `InputWritten` waits before flushing a batched `Acknowledge`.
const INPUT_ACK_DELAY: Duration = Duration::from_secs(1);
/// How often a Terminal that keeps printing publishes its output count. The Environment index
/// keeps every change for a week, and the first output after a pause is published at once.
const OUTPUT_PUBLISH_INTERVAL: Duration = Duration::from_secs(10);
/// How often a Terminal publishes its title, directory, program, bells and size when they keep
/// changing, as an animated title does.
const REPORT_PUBLISH_INTERVAL: Duration = Duration::from_secs(1);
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
/// How often in a row a holder may drop the connection before it gives a snapshot, as one does
/// that can't take any.
const MAX_RECONNECTS: u32 = 3;
/// How many messages from the holder may wait for the runner. Past that it stops reading, and the
/// holder keeps to its own limit.
const MAX_WAITING_MESSAGES: usize = 16;

/// One View attached to a Terminal.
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
    #[cfg(feature = "test-support")]
    Sync {
        reply: SyncSender<()>,
    },
    ConnectionClosed {
        conn: ConnectionId,
    },
    SetPalette(Box<Palette>),
    Close {
        reason: TerminalEndReason,
        closer: Option<Closer>,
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

/// Someone who asked to close a Terminal.
pub(super) struct Closer {
    /// The request to answer in the transaction that removes the Terminal, if there is one.
    pub(super) request: Option<(DedupeKey, Timestamp)>,
    /// Told once the Terminal is removed and the request answered. When the database fails that,
    /// or the runner ends without it, this is dropped untold.
    pub(super) done: SyncSender<()>,
}

/// Events processed sequentially by one Terminal's runner thread.
pub(super) enum RunnerEvent {
    Command(RunnerCommand),
    Holder(HolderMessage),
    HolderDisconnected,
}

/// Handle held by [`super::Terminals`] for a running or ended-with-holder Terminal.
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

/// A lost PTY holder and the Terminal snapshot to persist with it.
#[derive(Clone)]
pub(super) struct HolderLoss {
    pub(super) stored: StoredTerminal,
    pub(super) holder_id: HolderId,
}

/// A Terminal whose removal failed after its program exited (or its holder disconnected while
/// ephemeral or closing with no closer) and must be retried by the supervisor.
pub(super) struct PendingRemoval {
    pub(super) record: TerminalRecord,
    pub(super) holder_id: HolderId,
    pub(super) holder_paths: HolderPaths,
    pub(super) exit_seq: Option<Seq>,
    pub(super) holder_gone: bool,
}

/// What a runner leaves to [`super::Terminals`] when it ends.
pub(super) enum RunnerOutcome {
    /// The Terminal has ended and its holder is gone. It keeps its Views, which see an empty
    /// screen until a Restart.
    Parked {
        views: ParkedViews,
        /// Told once the Terminal is registered as restarting, if that is why it was parked.
        restart: Option<SyncSender<Result<(), RequestError>>>,
        /// A holder-loss write that failed and must be retried by the supervisor.
        pending_loss: Option<Box<HolderLoss>>,
    },
    /// Its holder is still there, but Steady can't speak to it.
    Unreachable,
    /// The Terminal is gone, or Steady is stopping.
    Removed,
    /// Removing the Terminal failed; the supervisor retries until storage works again.
    RemovalPending(Box<PendingRemoval>),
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
    pub(super) input_file: Option<PathBuf>,
    pub(super) initial_views: Vec<AttachedView>,
    pub(super) detached_since: Option<Timestamp>,
    pub(super) sign_in_profiles: super::SignInProfiles,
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
    let reader = spawn_reader(reader, &tx, init.record.id.clone())?;
    let holder_size = init.record.size;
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
        reader: Some(reader),
        holder_id: init.holder_id,
        holder_paths: init.holder_paths,
        acked_cursor: init.acked_cursor,
        exit_seq: init.exit_seq,
        pending_input_ack: None,
        unacked_inputs: 0,
        input_ack_due: None,
        record: init.record,
        stored: init.stored,
        input_file: init.input_file,
        holder_size,
        owed: None,
        last_request: 0,
        rejected_size: None,
        must_resync: true,
        snapshot_buf: Vec::new(),
        live_views: init.initial_views,
        pending_attaches: Vec::new(),
        pending_resyncs: Vec::new(),
        next_activity,
        input_prefix,
        next_input_seq: 0,
        unwritten: VecDeque::new(),
        palette: None,
        last_publish: None,
        publish_due: None,
        exit_retry: None,
        detached_since: init.detached_since,
        sign_in_profiles: init.sign_in_profiles,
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
    closers: Vec<Closer>,
}

/// The thread that passes on what a holder sends.
struct Reader {
    thread: JoinHandle<()>,
    /// Holds one entry for each message the runner hasn't handled. Dropping it ends the thread.
    waiting: Receiver<()>,
}

/// What became of a holder whose connection dropped.
enum Dropped {
    /// Steady is connected to it again.
    Reconnected,
    /// It has ended.
    Gone,
    /// It is there, but Steady can't speak to it.
    Unreachable(UnreachableReason),
}

/// Why [`PtyRunner::reconnect`] gave up on reaching a PTY holder.
enum UnreachableReason {
    ProtocolVersion {
        got: u32,
    },
    Connect {
        error: ClientError,
        attempts: u32,
        elapsed: Duration,
    },
    TooManyReconnects(u32),
    SpawnReader(io::Error),
}

impl fmt::Display for UnreachableReason {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::ProtocolVersion { got } => write!(
                f,
                "holder speaks protocol v{got}, expected v{PROTOCOL_VERSION}"
            ),
            Self::Connect {
                error,
                attempts,
                elapsed,
            } => {
                write!(
                    f,
                    "connect failed after {attempts} attempt(s) in {elapsed:?}: {error}"
                )?;
                if let ClientError::Io(err) = error {
                    write!(
                        f,
                        " (kind={:?}, raw_os_error={:?})",
                        err.kind(),
                        err.raw_os_error()
                    )?;
                }
                Ok(())
            }
            Self::TooManyReconnects(count) => write!(
                f,
                "reconnected {count} times without receiving a snapshot (limit {MAX_RECONNECTS})"
            ),
            Self::SpawnReader(err) => write!(f, "cannot spawn PTY holder reader thread: {err}"),
        }
    }
}

/// When to try storing the program's exit again, after the database failed to.
struct ExitRetry {
    due: Instant,
    backoff: Duration,
}

/// A snapshot that the holder was asked for.
struct OwedSnapshot {
    /// The request's number.
    request: u64,
    /// The size it asks for, if it is a resize.
    size: Option<TerminalSize>,
}

struct PtyRunner {
    context: Arc<Context>,
    writer: HolderWriter,
    reader: Option<Reader>,
    holder_id: HolderId,
    holder_paths: HolderPaths,
    acked_cursor: Seq,
    exit_seq: Option<Seq>,
    pending_input_ack: Option<Seq>,
    unacked_inputs: usize,
    input_ack_due: Option<Instant>,
    record: TerminalRecord,
    stored: Option<StoredTerminal>,
    input_file: Option<PathBuf>,
    holder_size: TerminalSize,
    /// The snapshot that the runner asked for and that is still to come. It asks for one at a
    /// time.
    owed: Option<OwedSnapshot>,
    /// The number of the runner's last request for a snapshot.
    last_request: u64,
    /// The size the holder last declined, which happens when its emulator has no memory for it.
    /// It isn't asked for again until the Views want another.
    rejected_size: Option<TerminalSize>,
    /// Whether every View has to start over from the next snapshot, because the output before
    /// it doesn't lead up to it.
    must_resync: bool,
    snapshot_buf: Vec<u8>,
    live_views: Vec<AttachedView>,
    pending_attaches: Vec<PendingAttach>,
    pending_resyncs: Vec<PendingResync>,
    next_activity: u64,
    input_prefix: String,
    next_input_seq: u64,
    /// The inputs that the holder hasn't said it wrote, which a new connection sends again.
    unwritten: VecDeque<(CommandId, Vec<u8>)>,
    /// The last palette sent to the holder.
    palette: Option<Box<Palette>>,
    last_publish: Option<Instant>,
    /// When to publish the record, if it changed since it last was.
    publish_due: Option<Instant>,
    /// Set while the program's exit isn't stored. Publishing then stores the whole exit rather
    /// than the Terminal alone, which would leave its holder behind.
    exit_retry: Option<ExitRetry>,
    detached_since: Option<Timestamp>,
    sign_in_profiles: super::SignInProfiles,
    closing: Option<Closing>,
    on_ended: Option<OnEnded>,
    on_finish: Option<OnFinish>,
    /// How often Steady connected anew since the holder last gave a snapshot.
    reconnects: u32,
    /// Feeds `inbox`, for the thread that reads from the holder.
    events: Sender<RunnerEvent>,
    inbox: Receiver<RunnerEvent>,
}

/// Records that a Terminal was closed as the answer to each of `requests`.
fn answer_closed(
    tx: &mut WriteTx<'_>,
    requests: Vec<Option<(DedupeKey, Timestamp)>>,
) -> rusqlite::Result<()> {
    for request in requests {
        record_answer(tx, request, &close_outcome(true))?;
    }
    Ok(())
}

impl PtyRunner {
    fn run(mut self) {
        let mut finish_outcome = RunnerOutcome::Removed;
        // Ask for the initial snapshot before `ReadFrom` so an already-exited holder holds back
        // `Record::Exit` until the snapshot has been sent.
        self.update_holder();
        let _ = self
            .writer
            .read_from(self.exit_seq.unwrap_or(self.acked_cursor));
        loop {
            if let Some(outcome) = self.check_timers() {
                finish_outcome = outcome;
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
                RunnerEvent::Holder(message) => {
                    self.message_taken();
                    match self.handle_holder(message) {
                        LoopAction::Continue => {}
                        LoopAction::Exit(outcome) => {
                            finish_outcome = outcome;
                            break;
                        }
                    }
                }
                RunnerEvent::HolderDisconnected => {
                    tracing::debug!(
                        terminal_id = %self.record.id,
                        holder_id = %self.holder_id,
                        "PTY holder disconnected; attempting reconnect"
                    );
                    match self.reconnect() {
                        Dropped::Reconnected => continue,
                        dropped => finish_outcome = self.handle_disconnected(dropped),
                    }
                    break;
                }
            }
        }
        self.disconnect();
        if let Some(on_finish) = self.on_finish.take() {
            on_finish(finish_outcome, &self.inbox);
        }
    }

    /// Lets the reader pass on another message.
    fn message_taken(&self) {
        if let Some(reader) = &self.reader {
            let _ = reader.waiting.try_recv();
        }
    }

    fn disconnect(&mut self) {
        self.writer.shutdown();
        if let Some(Reader { thread, waiting }) = self.reader.take() {
            drop(waiting);
            let _ = thread.join();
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
        if let Some(due) = self.publish_due {
            consider(due.saturating_duration_since(now));
        }
        if let Some(retry) = &self.exit_retry {
            consider(retry.due.saturating_duration_since(now));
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

    /// Runs periodic timers. Returns `Some(outcome)` when the runner has finished and should exit.
    fn check_timers(&mut self) -> Option<RunnerOutcome> {
        let now = Instant::now();
        if self.input_ack_due.is_some_and(|due| due <= now) {
            self.flush_input_ack();
        }
        if self.publish_due.is_some_and(|due| due <= now)
            || self
                .exit_retry
                .as_ref()
                .is_some_and(|retry| retry.due <= now)
        {
            self.persist_and_publish();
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
        None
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
                    let _ = reply.send(Err(unknown_terminal()));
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
                self.update_holder();
                LoopAction::Continue
            }
            RunnerCommand::ResizeView { conn, view, size } => {
                self.next_activity += 1;
                let activity = self.next_activity;
                if self.update_view(conn, view, |v| {
                    v.size = size;
                    v.last_activity = activity;
                }) {
                    self.update_holder();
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
                    self.update_holder();
                }
                if self.exit_seq.is_none() && self.closing.is_none() && !bytes.is_empty() {
                    self.next_input_seq += 1;
                    let command_id =
                        CommandId::new(format!("{}-{}", self.input_prefix, self.next_input_seq));
                    // If this fails, the next connection sends it again.
                    let _ = self.writer.write_input(command_id.clone(), &bytes);
                    self.unwritten.push_back((command_id, bytes));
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
                    self.update_holder();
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
            #[cfg(feature = "test-support")]
            RunnerCommand::Sync { reply } => {
                let _ = reply.send(());
                LoopAction::Continue
            }
            RunnerCommand::ConnectionClosed { conn } => {
                self.remove_connection_views(conn);
                self.after_view_removed();
                LoopAction::Continue
            }
            RunnerCommand::SetPalette(palette) => {
                // If this fails, the next connection sends it again.
                let _ = self.writer.set_palette(&palette);
                self.palette = Some(palette);
                LoopAction::Continue
            }
            RunnerCommand::Close { reason, closer } => match self.begin_close(reason, closer) {
                Some(outcome) => LoopAction::Exit(outcome),
                None => LoopAction::Continue,
            },
            RunnerCommand::ParkForRestart { reply } => {
                let Some(exit_seq) = self.exit_seq else {
                    let _ = reply.send(Err(RequestError {
                        code: ErrorCode::TerminalRunning,
                        message: "the Terminal is still running".to_owned(),
                        details: None,
                    }));
                    return LoopAction::Continue;
                };
                let _ = self.writer.acknowledge(exit_seq);
                let mut views = self.park_views();
                if self.wait_holder_eof(|command| views.apply(command)) {
                    remove_holder_files(&self.holder_paths);
                }
                LoopAction::Exit(RunnerOutcome::Parked {
                    views,
                    restart: Some(reply),
                    pending_loss: None,
                })
            }
            RunnerCommand::Stop => {
                self.flush_input_ack();
                if self.publish_due.is_some() || self.exit_retry.is_some() {
                    self.persist_and_publish();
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
                answers,
                bytes,
            } => {
                self.snapshot_buf.extend_from_slice(&bytes);
                if !more {
                    let bytes = std::mem::take(&mut self.snapshot_buf);
                    let size = terminal_size(size);
                    self.handle_snapshot(size, resync, answers, bytes);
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
                    self.publish_within(OUTPUT_PUBLISH_INTERVAL);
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

    fn handle_snapshot(&mut self, size: TerminalSize, resync: bool, answers: u64, bytes: Vec<u8>) {
        self.reconnects = 0;
        let size_changed = size != self.holder_size;
        self.holder_size = size;
        if self.record.size != size {
            self.record.size = size;
            self.publish_within(REPORT_PUBLISH_INTERVAL);
        }
        let snapshot = TerminalSnapshot { size, bytes };
        if resync || size_changed || std::mem::take(&mut self.must_resync) {
            self.must_resync = false;
            for view in &self.live_views {
                view.sink.send_resync(view.view, snapshot.clone());
            }
        }
        // The holder also sends one unasked, when Steady read too slowly. It can be from before
        // what the runner asked for, and then the answer is still to come.
        if self
            .owed
            .as_ref()
            .is_some_and(|owed| answers < owed.request)
        {
            return;
        }
        if let Some(owed) = self.owed.take() {
            self.rejected_size = owed.size.filter(|asked| *asked != size);
        }
        // While another resize is due, those that wait get the snapshot after it.
        if self.size_to_ask_for().is_none() {
            for pending in std::mem::take(&mut self.pending_attaches) {
                let _ = pending.reply.send(Ok(snapshot.clone()));
                self.live_views.push(pending.view);
            }
            for pending in std::mem::take(&mut self.pending_resyncs) {
                let _ = pending.reply.send(Some(snapshot.clone()));
                self.live_views.push(pending.view);
            }
        }
        self.update_holder();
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
            self.publish_within(REPORT_PUBLISH_INTERVAL);
        }
    }

    fn handle_record(&mut self, seq: Seq, record: Record) -> LoopAction {
        match record {
            Record::InputWritten { command_id } => {
                // The holder writes them in order, so any before it are written too.
                if let Some(at) = self.unwritten.iter().position(|(id, _)| *id == command_id) {
                    self.unwritten.drain(..=at);
                }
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
                self.unwritten.clear();
                if self.closing.is_some() {
                    return LoopAction::Exit(self.finish_close());
                }
                let reason = exit_reason(status);
                if self.record.on_exit == TerminalOnExit::Close
                    || self.record.kind == TerminalKind::SignIn
                {
                    return LoopAction::Exit(self.end_holder_and_remove(reason, Vec::new()));
                }
                // Keep the holder alive (do NOT acknowledge `exit_seq`) so late attaches and
                // Steady restarts still receive the program's last screen until Restart or close.
                self.remove_input_file();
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

    fn unreachable(&self, reason: UnreachableReason) -> Dropped {
        tracing::debug!(
            terminal_id = %self.record.id,
            holder_id = %self.holder_id,
            %reason,
            "PTY holder reconnect gave up"
        );
        Dropped::Unreachable(reason)
    }

    /// Connects to the holder anew after the connection dropped, if the holder is still there.
    fn reconnect(&mut self) -> Dropped {
        let started = Instant::now();
        let until = started + TEARDOWN_TIMEOUT;
        let mut attempts: u32 = 0;
        let client = loop {
            attempts += 1;
            match HolderClient::connect(&self.holder_paths.socket) {
                Ok(client) if client.protocol_version() == PROTOCOL_VERSION => break client,
                Ok(client) => {
                    return self.unreachable(UnreachableReason::ProtocolVersion {
                        got: client.protocol_version(),
                    });
                }
                Err(error) if is_gone(&error) => {
                    tracing::debug!(
                        terminal_id = %self.record.id,
                        holder_id = %self.holder_id,
                        attempts,
                        elapsed = ?started.elapsed(),
                        %error,
                        "PTY holder is gone"
                    );
                    return Dropped::Gone;
                }
                // One that is ending may still take a connection, and drop it.
                Err(ClientError::Io(_) | ClientError::UnexpectedEof) if Instant::now() < until => {
                    thread::sleep(SPAWN_POLL);
                }
                Err(error) => {
                    return self.unreachable(UnreachableReason::Connect {
                        error,
                        attempts,
                        elapsed: started.elapsed(),
                    });
                }
            }
        };
        self.reconnects += 1;
        if self.reconnects > MAX_RECONNECTS {
            return self.unreachable(UnreachableReason::TooManyReconnects(self.reconnects));
        }
        self.disconnect();
        let (reader, writer) = client.split();
        match spawn_reader(reader, &self.events, self.record.id.clone()) {
            Ok(reader) => self.reader = Some(reader),
            Err(error) => {
                tracing::error!(terminal_id = %self.record.id, %error, "cannot read from a PTY holder");
                return self.unreachable(UnreachableReason::SpawnReader(error));
            }
        }
        tracing::warn!(terminal_id = %self.record.id, "connected to a PTY holder anew");
        self.writer = writer;
        self.snapshot_buf.clear();
        self.owed = None;
        self.must_resync = true;
        if let Some(palette) = &self.palette {
            let _ = self.writer.set_palette(palette);
        }
        // The holder writes each of them once at most, whatever it already got.
        for (command_id, bytes) in &self.unwritten {
            let _ = self.writer.write_input(command_id.clone(), bytes);
        }
        // Ask for a snapshot before `ReadFrom` so an already-exited holder sends its last screen
        // before `Record::Exit`.
        self.update_holder();
        // The exit's record was read, but isn't acknowledged, so it isn't asked for again.
        let read = self.exit_seq.unwrap_or(self.acked_cursor);
        let _ = self.writer.read_from(read);
        if let Some(closing) = &self.closing {
            let signal = match closing.kill_at {
                Some(_) => Signal::Hangup,
                None => Signal::Kill,
            };
            let _ = self.writer.signal(signal);
        }
        Dropped::Reconnected
    }

    fn handle_disconnected(&mut self, dropped: Dropped) -> RunnerOutcome {
        let closing = self.closing.take();
        if closing.is_some() || self.record.ephemeral {
            let (reason, mut closers) = closing.map_or_else(
                || (TerminalEndReason::HolderLost, Vec::new()),
                |closing| (closing.reason, closing.closers),
            );
            let retry_on_failure = closers.is_empty();
            let holder_gone = matches!(dropped, Dropped::Gone);
            self.remove_input_file();
            let removed = self.remove_terminal(&reason, &mut closers);
            if removed {
                let ended = holder_gone
                    || stop_pty_holder_socket(&self.holder_paths, self.exit_seq).is_ok();
                self.forget_holder(ended);
            }
            self.tell_removed(reason, closers);
            if !removed && retry_on_failure {
                return RunnerOutcome::RemovalPending(Box::new(self.pending_removal(holder_gone)));
            }
            return RunnerOutcome::Removed;
        }
        if let Dropped::Unreachable(reason) = dropped {
            return self.leave_holder(&reason);
        }
        let now = (self.context.clock)();
        let already_ended = matches!(self.record.state, TerminalState::Ended { .. });
        self.remove_input_file();
        if !already_ended {
            self.record.state = TerminalState::Ended {
                reason: TerminalEndReason::HolderLost,
            };
        }
        remove_holder_files(&self.holder_paths);
        let holder_id = self.holder_id.clone();
        let outcome = self.update_stored(move |tx, stored| {
            let loss = HolderLoss {
                stored: stored.clone(),
                holder_id,
            };
            persist_holder_loss(tx, &loss, now)
        });
        let pending_loss = match outcome {
            StoreOutcome::Stored => {
                tracing::debug!(
                    terminal_id = %self.record.id,
                    holder_id = %self.holder_id,
                    "recorded Terminal holder loss"
                );
                None
            }
            StoreOutcome::Deleted => {
                tracing::debug!(
                    terminal_id = %self.record.id,
                    holder_id = %self.holder_id,
                    "Terminal was deleted before recording holder loss"
                );
                None
            }
            StoreOutcome::Failed => {
                tracing::debug!(
                    terminal_id = %self.record.id,
                    holder_id = %self.holder_id,
                    "will retry recording Terminal holder loss"
                );
                self.stored.clone().map(|stored| {
                    Box::new(HolderLoss {
                        stored,
                        holder_id: self.holder_id.clone(),
                    })
                })
            }
        };
        if !already_ended {
            self.fire_on_ended(TerminalEndReason::HolderLost);
        }
        if outcome == StoreOutcome::Deleted {
            // Its Project or Thread was deleted.
            self.fail_pending_views(unknown_terminal);
            return RunnerOutcome::Removed;
        }
        RunnerOutcome::Parked {
            views: self.park_views(),
            restart: None,
            pending_loss,
        }
    }

    /// Leaves a holder running that Steady can't speak to, as recovery does. The next Steady
    /// tries it again.
    fn leave_holder(&mut self, reason: &UnreachableReason) -> RunnerOutcome {
        let now = (self.context.clock)();
        self.record.attachable = false;
        let holder_id = self.holder_id.clone();
        let exit_seq = self.exit_seq;
        let outcome = self.update_stored(move |tx, stored| {
            let exists = db_terminals::update_live(tx, stored, now)?;
            if exists {
                holders::incompatible(tx, &holder_id, None)?;
                // The write of the exit may have failed, and recovery takes the cursor of a
                // Terminal stored as exited for its exit's.
                if let Some(exit_seq) = exit_seq {
                    holders::set_cursor(tx, &holder_id, exit_seq)?;
                }
            }
            Ok(exists)
        });
        if outcome == StoreOutcome::Deleted {
            // Its Project or Thread was deleted, and the supervisor ends its holder.
            self.fail_pending_views(unknown_terminal);
            return RunnerOutcome::Removed;
        }
        tracing::error!(
            terminal_id = %self.record.id,
            holder_id = %self.holder_id,
            %reason,
            "cannot speak to a Terminal's holder; leaving it running as not attachable"
        );
        self.fail_pending_views(not_attachable);
        RunnerOutcome::Unreachable
    }

    /// Brings the stored Terminal up to date and hands it to `write`, which says whether it is
    /// still there. An ephemeral one isn't stored.
    fn update_stored(
        &mut self,
        write: impl FnOnce(&mut WriteTx<'_>, &StoredTerminal) -> rusqlite::Result<bool> + Send + 'static,
    ) -> StoreOutcome {
        let Some(stored) = &mut self.stored else {
            return StoreOutcome::Deleted;
        };
        sync_stored(stored, &self.record);
        let stored = stored.clone();
        match self.context.database.write(move |tx| write(tx, &stored)) {
            Ok(true) => StoreOutcome::Stored,
            Ok(false) => StoreOutcome::Deleted,
            Err(error) => {
                tracing::warn!(terminal_id = %self.record.id, %error, "cannot store a Terminal");
                StoreOutcome::Failed
            }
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

    /// Starts closing this Terminal. Returns `Some(outcome)` if the close finished immediately
    /// (already exited), or `None` if waiting for the child to exit after `SIGHUP`.
    fn begin_close(
        &mut self,
        reason: TerminalEndReason,
        closer: Option<Closer>,
    ) -> Option<RunnerOutcome> {
        if let Some(closing) = &mut self.closing {
            closing.closers.extend(closer);
            return None;
        }
        self.closing = Some(Closing {
            reason,
            kill_at: (self.exit_seq.is_none()).then(|| Instant::now() + CLOSE_GRACE),
            closers: closer.into_iter().collect(),
        });
        if self.exit_seq.is_some() {
            return Some(self.finish_close());
        }
        // If the connection has dropped, `HolderDisconnected` comes next and takes it from there.
        let _ = self.writer.signal(Signal::Hangup);
        None
    }

    fn finish_close(&mut self) -> RunnerOutcome {
        let Some(closing) = self.closing.take() else {
            return RunnerOutcome::Removed;
        };
        self.end_holder_and_remove(closing.reason, closing.closers)
    }

    /// Removes a Terminal whose program has exited, and then lets its holder go. In that order,
    /// a crash in between leaves a holder without a Terminal, which the next Steady ends.
    ///
    /// When removal fails and no closer is waiting to retry it, returns
    /// [`RunnerOutcome::RemovalPending`] so the supervisor retries until storage works again.
    fn end_holder_and_remove(
        &mut self,
        reason: TerminalEndReason,
        mut closers: Vec<Closer>,
    ) -> RunnerOutcome {
        let retry_on_failure = closers.is_empty();
        self.remove_input_file();
        let removed = self.remove_terminal(&reason, &mut closers);
        if removed {
            if let Some(exit_seq) = self.exit_seq {
                let _ = self.writer.acknowledge(exit_seq);
            }
            let mut late = Vec::new();
            let ended = self.wait_holder_eof(|command| {
                if let RunnerCommand::Close { closer, .. } = command {
                    late.extend(closer);
                }
            });
            self.forget_holder(ended);
            self.answer_late(&mut late);
            closers.append(&mut late);
        }
        self.tell_removed(reason, closers);
        if !removed && retry_on_failure {
            RunnerOutcome::RemovalPending(Box::new(self.pending_removal(false)))
        } else {
            RunnerOutcome::Removed
        }
    }

    fn pending_removal(&self, holder_gone: bool) -> PendingRemoval {
        PendingRemoval {
            record: self.record.clone(),
            holder_id: self.holder_id.clone(),
            holder_paths: self.holder_paths.clone(),
            exit_seq: self.exit_seq,
            holder_gone,
        }
    }

    /// Publishes why the Terminal ended, and removes its persisted row, Open items entry,
    /// Thread layout Pane/Tab (via `db_terminals::delete`), and index record, leaving only its
    /// holder to be stopped next. The same transaction answers the requests of `closers` and
    /// invalidates any cached model list for a sign-in Terminal's Harness profile.
    ///
    /// Returns whether the database write succeeded. If not, it drops `closers`, and
    /// [`super::Terminals`] handles any remaining removal once this runner has ended.
    fn remove_terminal(&mut self, reason: &TerminalEndReason, closers: &mut Vec<Closer>) -> bool {
        let now = (self.context.clock)();
        self.record.state = TerminalState::Ended {
            reason: reason.clone(),
        };
        let record = self.record.clone();
        let holder_id = self.holder_id.clone();
        let sign_in_profiles = Arc::clone(&self.sign_in_profiles);
        let tid = self.record.id.clone();
        let requests: Vec<_> = closers.iter().map(|closer| closer.request).collect();
        let removed = self.context.database.write(move |tx| {
            let applied = remove_terminal_if_present(tx, &record, &holder_id, now)?;
            if applied
                && let Some(profile) = sign_in_profiles
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .get(&tid)
                    .cloned()
            {
                let slug = super::current_sign_in_profile(&profile);
                crate::database::model_lists::sign_in_ended(tx, &slug)?;
            }
            answer_closed(tx, requests)
        });
        if removed.is_ok() {
            self.sign_in_profiles
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .remove(&self.record.id);
        } else if let Err(error) = &removed {
            tracing::warn!(terminal_id = %self.record.id, %error, "cannot remove a Terminal");
            closers.clear();
        }
        removed.is_ok()
    }

    /// Answers those who asked to close the Terminal after it was removed already. If the
    /// database fails, it drops them, as [`Self::remove_terminal`] does.
    fn answer_late(&self, closers: &mut Vec<Closer>) {
        let requests: Vec<_> = closers.iter().map(|closer| closer.request).collect();
        if requests.is_empty() {
            return;
        }
        let answered = self
            .context
            .database
            .write(move |tx| answer_closed(tx, requests));
        if let Err(error) = answered {
            tracing::warn!(terminal_id = %self.record.id, %error, "cannot answer a close");
            closers.clear();
        }
    }

    /// Forgets the holder if it `ended`. If not, the next Steady ends it.
    fn forget_holder(&self, ended: bool) {
        if !ended {
            tracing::warn!(holder_id = %self.holder_id, "a Terminal's holder hasn't ended");
            return;
        }
        remove_holder_files(&self.holder_paths);
        let holder_id = self.holder_id.clone();
        let _ = self
            .context
            .database
            .write(move |tx| holders::delete(tx, &holder_id));
    }

    fn tell_removed(&mut self, reason: TerminalEndReason, closers: Vec<Closer>) {
        self.fail_pending_views(unknown_terminal);
        self.fire_on_ended(reason);
        for closer in closers {
            let _ = closer.done.send(());
        }
    }

    fn stop_ephemeral_on_shutdown(&mut self) {
        self.disconnect();
        self.remove_input_file();
        let ended = stop_pty_holder_socket(&self.holder_paths, self.exit_seq).is_ok();
        let now = (self.context.clock)();
        let id = self.record.id.clone();
        let sign_in_profiles = Arc::clone(&self.sign_in_profiles);
        let removed = self.context.database.write(move |tx| {
            let had_record =
                environment_index::get(tx, TERMINAL_RECORD_KIND, id.as_str())?.is_some();
            db_terminals::delete_index_record(tx, &id, now)?;
            if had_record
                && let Some(profile) = sign_in_profiles
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .get(&id)
                    .cloned()
            {
                let slug = super::current_sign_in_profile(&profile);
                crate::database::model_lists::sign_in_ended(tx, &slug)?;
            }
            Ok(())
        });
        if removed.is_ok() {
            self.sign_in_profiles
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .remove(&self.record.id);
        }
        self.forget_holder(ended);
        self.fail_pending_views(unknown_terminal);
    }

    /// Waits for the holder to close the connection, once its exit is acknowledged, and hands
    /// the commands that come meanwhile to `command`. Returns whether it did in time.
    fn wait_holder_eof(&mut self, mut command: impl FnMut(RunnerCommand)) -> bool {
        let deadline = Instant::now() + TEARDOWN_TIMEOUT;
        while let Some(left) = deadline.checked_duration_since(Instant::now()) {
            match self.inbox.recv_timeout(left) {
                Ok(RunnerEvent::Command(it)) => command(it),
                Ok(RunnerEvent::Holder(_)) => self.message_taken(),
                Ok(RunnerEvent::HolderDisconnected) => return true,
                Err(_) => break,
            }
        }
        false
    }

    /// Answers the Views that wait for a snapshot that there is none, for the reason `error`.
    fn fail_pending_views(&mut self, error: impl Fn() -> RequestError) {
        for pending in std::mem::take(&mut self.pending_attaches) {
            let _ = pending.reply.send(Err(error()));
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

    /// Deletes any `{file}` input file created for this Terminal and clears it on `stored`.
    fn remove_input_file(&mut self) {
        if let Some(path) = self.input_file.take() {
            remove_file_if_present(&path);
        }
        if let Some(stored) = &mut self.stored {
            stored.input_file = None;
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

    /// The size to resize the holder to, if it should have another.
    fn size_to_ask_for(&self) -> Option<TerminalSize> {
        self.desired_size()
            .filter(|size| *size != self.holder_size && Some(*size) != self.rejected_size)
    }

    /// Asks the holder for the size and the snapshot that the Views need, if they need any.
    /// While it owes a snapshot already, that has to come first, and then this is called again.
    fn update_holder(&mut self) {
        if self.owed.is_some() {
            return;
        }
        let resize = self.size_to_ask_for();
        let views_wait = !self.pending_attaches.is_empty() || !self.pending_resyncs.is_empty();
        if resize.is_none() && !views_wait && !self.must_resync {
            return;
        }
        self.last_request += 1;
        // If this fails, the next connection asks again.
        let _ = match resize {
            Some(size) => self.writer.resize(pty_size(size), self.last_request),
            None => self.writer.attach(self.last_request),
        };
        self.owed = Some(OwedSnapshot {
            request: self.last_request,
            size: resize,
        });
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
            self.update_holder();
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

    /// Publishes the record once `interval` has passed since it last was.
    fn publish_within(&mut self, interval: Duration) {
        let now = Instant::now();
        let due = self.last_publish.map_or(now, |last| last + interval);
        if due <= now {
            self.persist_and_publish();
        } else {
            self.publish_due = Some(self.publish_due.map_or(due, |already| already.min(due)));
        }
    }

    fn persist_and_publish(&mut self) {
        if self.exit_retry.is_some()
            && let Some(exit_seq) = self.exit_seq
        {
            self.persist_exit(exit_seq);
            return;
        }
        self.published();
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
                .write(move |tx| publish_ephemeral_if_present(tx, &record, now))
            {
                tracing::warn!(terminal_id = %self.record.id, %error, "cannot publish ephemeral Terminal record");
            }
        }
    }

    fn published(&mut self) {
        self.last_publish = Some(Instant::now());
        self.publish_due = None;
    }

    fn persist_exit(&mut self, exit_seq: Seq) {
        self.published();
        let now = (self.context.clock)();
        if let Some(stored) = &mut self.stored {
            sync_stored(stored, &self.record);
            let stored_snapshot = stored.clone();
            let holder_id = self.holder_id.clone();
            match self.context.database.write(move |tx| {
                persist_terminal_exit(tx, &stored_snapshot, &holder_id, exit_seq, now)
            }) {
                // Stored, or there is nothing to store it in any more.
                Ok(_) => self.exit_retry = None,
                Err(error) => {
                    tracing::warn!(terminal_id = %self.record.id, %error, "cannot persist Terminal exit");
                    let backoff = self.exit_retry.as_ref().map_or(END_RETRY_INITIAL, |retry| {
                        (retry.backoff * 2).min(END_RETRY_MAX)
                    });
                    self.exit_retry = Some(ExitRetry {
                        due: Instant::now() + backoff,
                        backoff,
                    });
                }
            }
        } else {
            let record = self.record.clone();
            let _ = self
                .context
                .database
                .write(move |tx| publish_ephemeral_if_present(tx, &record, now));
        }
    }
}

fn publish_ephemeral_if_present(
    tx: &mut WriteTx<'_>,
    record: &TerminalRecord,
    now: Timestamp,
) -> rusqlite::Result<()> {
    if environment_index::get(tx, TERMINAL_RECORD_KIND, record.id.as_str())?.is_some() {
        db_terminals::publish_record(tx, record, now)?;
    }
    Ok(())
}

/// Whether the Terminal is still stored and still uses `holder_id`. A deleted Terminal doesn't,
/// nor does a restarted one.
fn uses_holder(
    tx: &mut WriteTx<'_>,
    terminal_id: &TerminalId,
    holder_id: &HolderId,
) -> rusqlite::Result<bool> {
    Ok(db_terminals::get(tx, terminal_id)?
        .is_some_and(|current| current.holder_id.as_ref() == Some(holder_id)))
}

/// Publishes `record`'s final state and removes its persisted row (for non-ephemeral Terminals)
/// or Environment index record (for ephemeral ones). A non-ephemeral Terminal is removed only
/// while it still uses `expected_holder`.
///
/// Returns whether a matching Terminal was still present and removed.
pub(super) fn remove_terminal_if_present(
    tx: &mut WriteTx<'_>,
    record: &TerminalRecord,
    expected_holder: &HolderId,
    now: Timestamp,
) -> rusqlite::Result<bool> {
    if record.ephemeral {
        if environment_index::get(tx, TERMINAL_RECORD_KIND, record.id.as_str())?.is_none() {
            return Ok(false);
        }
        db_terminals::publish_record(tx, record, now)?;
        db_terminals::delete_index_record(tx, &record.id, now)?;
        Ok(true)
    } else {
        if !uses_holder(tx, &record.id, expected_holder)? {
            return Ok(false);
        }
        db_terminals::publish_record(tx, record, now)?;
        db_terminals::delete(tx, &record.id, now)
    }
}

/// Persists a program's exit, its holder's cursor and state together with the Terminal's, in one
/// transaction, without overwriting a restarted Terminal or resurrecting a deleted one.
/// Returns whether the write applied to a matching Terminal row.
fn persist_terminal_exit(
    tx: &mut WriteTx<'_>,
    stored: &StoredTerminal,
    holder_id: &HolderId,
    exit_seq: Seq,
    now: Timestamp,
) -> rusqlite::Result<bool> {
    if !uses_holder(tx, &stored.id, holder_id)? {
        return Ok(false);
    }
    holders::set_cursor(tx, holder_id, exit_seq)?;
    holders::ended(tx, holder_id, HolderState::Exited)?;
    db_terminals::update_live(tx, stored, now)
}

/// Persists a lost PTY holder and its Terminal state in one transaction, without overwriting a
/// restarted Terminal (different holder) or resurrecting a deleted one.
/// Returns whether the write applied to a matching Terminal row.
pub(super) fn persist_holder_loss(
    tx: &mut WriteTx<'_>,
    loss: &HolderLoss,
    now: Timestamp,
) -> rusqlite::Result<bool> {
    if !uses_holder(tx, &loss.stored.id, &loss.holder_id)? {
        return Ok(false);
    }
    holders::ended(tx, &loss.holder_id, HolderState::Lost)?;
    db_terminals::update_live(tx, &loss.stored, now)
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum StoreOutcome {
    Stored,
    Deleted,
    Failed,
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

fn spawn_reader(
    reader: HolderReader,
    events: &Sender<RunnerEvent>,
    terminal_id: TerminalId,
) -> io::Result<Reader> {
    let events = events.clone();
    let (slots, waiting) = mpsc::sync_channel(MAX_WAITING_MESSAGES);
    let thread = thread::Builder::new()
        .name("steady-pty-reader".to_owned())
        .spawn(move || forward_holder(reader, &events, &slots, &terminal_id))?;
    Ok(Reader { thread, waiting })
}

fn forward_holder(
    mut reader: HolderReader,
    tx: &Sender<RunnerEvent>,
    slots: &SyncSender<()>,
    terminal_id: &TerminalId,
) {
    loop {
        match reader.next_message() {
            Ok(Some(message)) => {
                // Waits while the runner has too much to handle.
                if slots.send(()).is_err() || tx.send(RunnerEvent::Holder(message)).is_err() {
                    return;
                }
            }
            Ok(None) => {
                tracing::debug!(%terminal_id, "PTY holder reader reached EOF");
                break;
            }
            Err(error) => {
                tracing::debug!(%terminal_id, %error, "PTY holder reader ended");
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

fn terminal_size(size: PtySize) -> TerminalSize {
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

/// Ends a PTY holder and the program in it, as [`stop_pty_holder_socket`] does.
pub(super) fn stop_pty_holder(holder: &Holder) -> Result<(), ClientError> {
    let grace = match holder.state {
        HolderState::Spawning => SPAWN_GRACE,
        _ => Duration::ZERO,
    };
    end_holder(&holder.paths, grace, None)
}

/// Ends a PTY holder by its paths. The program gets a `SIGHUP`, and a `SIGKILL` after
/// [`CLOSE_GRACE`]. Once this succeeds, the holder is gone and so are its files.
pub(super) fn stop_pty_holder_socket(
    paths: &HolderPaths,
    known_exit_seq: Option<Seq>,
) -> Result<(), ClientError> {
    end_holder(paths, Duration::ZERO, known_exit_seq)
}

fn end_holder(
    paths: &HolderPaths,
    mut grace: Duration,
    mut exit_seq: Option<Seq>,
) -> Result<(), ClientError> {
    // A holder that never answers is given up on then.
    let mut deadline = Instant::now() + grace + CLOSE_GRACE + TEARDOWN_TIMEOUT;
    // Set when the holder first answers, so that a slow one leaves its program the whole grace.
    let mut kill_at = None;
    // The connection also drops when a newer one replaces it, so only a holder that takes none
    // is known to be gone.
    loop {
        match connect_with_grace(&paths.socket, grace) {
            Ok(client) if client.protocol_version() == PROTOCOL_VERSION => {
                let kill_at = *kill_at.get_or_insert_with(|| {
                    let kill_at = Instant::now() + CLOSE_GRACE;
                    deadline = kill_at + TEARDOWN_TIMEOUT;
                    kill_at
                });
                end_connected_holder(client, kill_at, deadline, &mut exit_seq);
            }
            Ok(client) => {
                return Err(ClientError::Rejected {
                    protocol_version: client.protocol_version(),
                    reason: "it speaks another holder protocol version".to_owned(),
                });
            }
            Err(error) if is_gone(&error) => {
                remove_holder_files(paths);
                return Ok(());
            }
            // A busy holder may be slow to answer.
            Err(ClientError::Io(_) | ClientError::UnexpectedEof | ClientError::TimedOut) => {}
            Err(error) => return Err(error),
        }
        if Instant::now() >= deadline {
            return Err(ClientError::TimedOut);
        }
        grace = Duration::ZERO;
        thread::sleep(SPAWN_POLL);
    }
}

/// Ends the program over one connection, until that drops or the `deadline` is past.
fn end_connected_holder(
    mut client: HolderClient,
    kill_at: Instant,
    deadline: Instant,
    exit_seq: &mut Option<Seq>,
) {
    if let Some(seq) = *exit_seq {
        let _ = client.acknowledge(seq);
    } else {
        let _ = client.signal(Signal::Hangup);
        let _ = client.read_from(0);
    }
    let mut kill_at = Some(kill_at);
    loop {
        let now = Instant::now();
        if now >= deadline {
            return;
        }
        if exit_seq.is_none() && kill_at.take_if(|at| *at <= now).is_some() {
            let _ = client.signal(Signal::Kill);
        }
        let until = kill_at.filter(|at| *at > now).unwrap_or(deadline);
        match client.next_message_timeout(until - now) {
            Ok(Some(HolderMessage::Record(SpooledRecord {
                seq,
                record: Record::Exit { .. },
            }))) => {
                *exit_seq = Some(seq);
                let _ = client.acknowledge(seq);
            }
            Ok(Some(HolderMessage::CursorOutOfRange { acknowledged, .. })) => {
                let _ = client.read_from(acknowledged);
            }
            Ok(Some(_)) | Err(ClientError::TimedOut) => {}
            Ok(None) | Err(_) => return,
        }
    }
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
    extra_env_remove: &[String],
    extra_env: &BTreeMap<String, String>,
) -> (Vec<String>, BTreeMap<String, String>) {
    let mut remove = vec!["TERM_PROGRAM".to_owned(), "TERM_PROGRAM_VERSION".to_owned()];
    // A program that sees a multiplexer's variables takes the Terminal for one of its panes.
    remove.extend(
        crate::MULTIPLEXER_ENV_VARS
            .iter()
            .map(|&key| key.to_owned()),
    );
    remove.extend([
        "STEAD_THREAD".to_owned(),
        "STEAD_PROJECT".to_owned(),
        "STEAD_TERMINAL".to_owned(),
    ]);
    for key in extra_env_remove {
        if !remove.contains(key) {
            remove.push(key.clone());
        }
    }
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::database::{Database, MIGRATIONS};
    use std::io::{Read, Write};
    use std::os::unix::net::UnixListener;
    use stead_holder::protocol::{self, ClientMessage};
    use stead_protocol::project::ProjectId;

    #[test]
    fn a_holder_that_is_slow_to_answer_is_tried_again_and_keeps_its_grace() {
        // Short, because a socket's path must be.
        let id = random::uuid().unwrap().to_string();
        let dir = std::env::temp_dir().join(format!("stead-slow-{}", &id[..8]));
        fs::create_dir_all(&dir).unwrap();
        let paths = HolderPaths {
            socket: dir.join("h.sock"),
            spool: dir.join("h.spool"),
        };
        let listener = UnixListener::bind(&paths.socket).unwrap();
        let socket = paths.socket.clone();
        let holder = thread::spawn(move || {
            // It takes the first connection and never answers.
            let silent = listener.accept().unwrap();
            let (mut stream, _) = listener.accept().unwrap();
            // Taken before the answer, so no wait that follows it can look shorter than it was.
            let answered = Instant::now();
            let welcome = HolderMessage::Welcome {
                protocol_version: PROTOCOL_VERSION,
            };
            stream
                .write_all(&protocol::encode(&welcome).unwrap())
                .unwrap();
            let mut decoder = protocol::Decoder::<ClientMessage>::new();
            let mut buf = [0; 4096];
            let mut signals = Vec::new();
            while !signals.contains(&Signal::Kill) {
                let read = stream.read(&mut buf).unwrap();
                assert_ne!(read, 0, "closed after {signals:?}");
                decoder.push(&buf[..read]);
                while let Some(message) = decoder.next_message().unwrap() {
                    if let ClientMessage::Signal { signal } = message {
                        signals.push(signal);
                    }
                }
            }
            let killed_after = answered.elapsed();
            // It has ended by the next connection.
            fs::remove_file(socket).unwrap();
            drop((listener, silent, stream));
            (signals, killed_after)
        });

        stop_pty_holder_socket(&paths, None).unwrap();

        let (signals, killed_after) = holder.join().unwrap();
        assert_eq!(signals, [Signal::Hangup, Signal::Kill]);
        assert!(killed_after >= CLOSE_GRACE, "{killed_after:?}");
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn publish_ephemeral_if_present_never_resurrects_deleted_record() {
        let dir = std::env::temp_dir().join(format!(
            "stead-runner-ephemeral-{}",
            random::uuid().unwrap()
        ));
        fs::create_dir_all(&dir).unwrap();
        let db = Database::open(
            &dir.join("steady.db"),
            &dir.join("progress"),
            MIGRATIONS,
            Timestamp::from_unix_millis(1_000).unwrap(),
            |_| (),
        )
        .unwrap();
        let now = Timestamp::from_unix_millis(2_000).unwrap();
        let mut record = TerminalRecord {
            id: TerminalId::new("term-eph-1"),
            project_id: Some(ProjectId::new("proj-1")),
            thread_id: None,
            kind: TerminalKind::Shell,
            title: Some("popup".to_owned()),
            cwd: "/tmp".to_owned(),
            foreground_program: None,
            size: TerminalSize::new(80, 24).unwrap(),
            state: TerminalState::Running,
            ephemeral: true,
            attachable: true,
            bell_count: 0,
            output_count: 0,
            on_exit: TerminalOnExit::Close,
        };
        let initial = record.clone();
        db.write(move |tx| db_terminals::publish_record(tx, &initial, now))
            .unwrap();

        // While present, updates publish normally.
        record.output_count = 1;
        let updated = record.clone();
        db.write(move |tx| publish_ephemeral_if_present(tx, &updated, now))
            .unwrap();
        let stored = db
            .read(|c| environment_index::get(c, TERMINAL_RECORD_KIND, "term-eph-1"))
            .unwrap()
            .unwrap();
        assert_eq!(stored["output_count"], 1);

        // After deletion, output updates and exits must not resurrect the record.
        db.write(move |tx| {
            db_terminals::delete_index_record(tx, &TerminalId::new("term-eph-1"), now)
        })
        .unwrap();
        record.output_count = 2;
        record.state = TerminalState::Ended {
            reason: TerminalEndReason::Exited { code: 0 },
        };
        let after_delete = record.clone();
        db.write(move |tx| publish_ephemeral_if_present(tx, &after_delete, now))
            .unwrap();
        assert!(
            db.read(|c| environment_index::get(c, TERMINAL_RECORD_KIND, "term-eph-1"))
                .unwrap()
                .is_none()
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn unreachable_reason_formats_io_kind_and_raw_os_error() {
        let io_reason = UnreachableReason::Connect {
            error: ClientError::Io(io::Error::from_raw_os_error(libc::ECONNRESET)),
            attempts: 12,
            elapsed: Duration::from_secs(5),
        }
        .to_string();
        assert!(io_reason.contains("12 attempt(s)"), "{io_reason}");
        assert!(io_reason.contains("kind=ConnectionReset"), "{io_reason}");
        assert!(
            io_reason.contains(&format!("raw_os_error=Some({})", libc::ECONNRESET)),
            "{io_reason}"
        );

        let version_reason = UnreachableReason::ProtocolVersion {
            got: PROTOCOL_VERSION + 1,
        }
        .to_string();
        assert!(
            version_reason.contains(&format!("v{}", PROTOCOL_VERSION + 1)),
            "{version_reason}"
        );

        let reconnects_reason = UnreachableReason::TooManyReconnects(4).to_string();
        assert!(reconnects_reason.contains("4 times"), "{reconnects_reason}");
    }

    fn seed_terminal_and_holder(
        db: &Database,
        dir: &Path,
        terminal_id: &str,
        holder_id: &str,
        now: Timestamp,
    ) -> (StoredTerminal, HolderId) {
        let project_id = ProjectId::new("proj-loss-1");
        let holder_id = HolderId::new(holder_id).unwrap();
        let holder = Holder {
            id: holder_id.clone(),
            kind: crate::database::holders::HolderKind::Pty,
            owner: crate::database::holders::HolderOwner::Terminal(TerminalId::new(terminal_id)),
            paths: HolderPaths::from_dirs(&dir.join("rt"), &dir.join("st"), &holder_id),
            pid: Some(42),
            protocol_version: Some(PROTOCOL_VERSION),
            state: HolderState::Running,
            cursor: 0,
        };
        let stored = StoredTerminal {
            id: TerminalId::new(terminal_id),
            project_id: project_id.clone(),
            thread_id: None,
            kind: TerminalKind::Command,
            on_exit: TerminalOnExit::Keep,
            launch_cwd: "/tmp".to_owned(),
            command: db_terminals::TerminalCommand::Shell,
            title: None,
            cwd: "/tmp".to_owned(),
            foreground_program: None,
            size: TerminalSize::new(80, 24).unwrap(),
            state: TerminalState::Running,
            attachable: true,
            bell_count: 0,
            output_count: 0,
            holder_id: Some(holder_id.clone()),
            input_file: None,
        };
        let stored_insert = stored.clone();
        db.write(move |tx| {
            tx.execute(
                "INSERT INTO projects (id, path, title) VALUES (?1, ?2, ?3)",
                rusqlite::params![project_id.as_str(), "/tmp", "loss test"],
            )?;
            holders::insert(tx, &holder)?;
            db_terminals::insert_and_publish(tx, &stored_insert, now)
        })
        .unwrap();
        (stored, holder_id)
    }

    /// Swaps in a new holder and keeps the Terminal Running, as a Restart does.
    fn restart_with_new_holder(
        db: &Database,
        dir: &Path,
        stored: &StoredTerminal,
        holder_id: &str,
        now: Timestamp,
    ) -> HolderId {
        let holder_id = HolderId::new(holder_id).unwrap();
        let holder = Holder {
            id: holder_id.clone(),
            kind: crate::database::holders::HolderKind::Pty,
            owner: crate::database::holders::HolderOwner::Terminal(stored.id.clone()),
            paths: HolderPaths::from_dirs(&dir.join("rt"), &dir.join("st"), &holder_id),
            pid: Some(43),
            protocol_version: Some(PROTOCOL_VERSION),
            state: HolderState::Running,
            cursor: 0,
        };
        let mut restarted = stored.clone();
        restarted.state = TerminalState::Running;
        restarted.holder_id = Some(holder_id.clone());
        db.write(move |tx| {
            holders::insert(tx, &holder)?;
            db_terminals::update_live(tx, &restarted, now)
        })
        .unwrap();
        holder_id
    }

    fn open_test_db(prefix: &str, now: Timestamp) -> (PathBuf, Database) {
        let dir = std::env::temp_dir().join(format!("{prefix}-{}", random::uuid().unwrap()));
        fs::create_dir_all(&dir).unwrap();
        let db = Database::open(
            &dir.join("steady.db"),
            &dir.join("progress"),
            MIGRATIONS,
            now,
            |_| (),
        )
        .unwrap();
        (dir, db)
    }

    #[test]
    fn persist_holder_loss_commits_terminal_and_holder_together_and_rolls_back_on_error() {
        let now = Timestamp::from_unix_millis(1_000).unwrap();
        let (dir, db) = open_test_db("stead-holder-loss-atomic", now);
        let (mut stored, holder_id) =
            seed_terminal_and_holder(&db, &dir, "term-loss-1", "01HOLD00000000000000000001", now);
        stored.state = TerminalState::Ended {
            reason: TerminalEndReason::HolderLost,
        };
        let loss = HolderLoss {
            stored: stored.clone(),
            holder_id: holder_id.clone(),
        };

        db.write(|tx| {
            tx.execute_batch(
                "CREATE TRIGGER fails BEFORE UPDATE ON terminals \
                 BEGIN SELECT RAISE(ABORT, 'a test fails this'); END",
            )
        })
        .unwrap();

        let failed_loss = loss.clone();
        assert!(
            db.write(move |tx| persist_holder_loss(tx, &failed_loss, now))
                .is_err()
        );
        let (term_row, holder_row) = db
            .read(|c| {
                Ok((
                    db_terminals::get(c, &stored.id)?,
                    holders::get(c, &holder_id)?,
                ))
            })
            .unwrap();
        assert_eq!(term_row.unwrap().state, TerminalState::Running);
        assert_eq!(holder_row.unwrap().state, HolderState::Running);

        db.write(|tx| tx.execute_batch("DROP TRIGGER fails"))
            .unwrap();
        let applied = db
            .write(move |tx| persist_holder_loss(tx, &loss, now))
            .unwrap();
        assert!(applied);
        let (term_row, holder_row, index_row) = db
            .read(|c| {
                Ok((
                    db_terminals::get(c, &stored.id)?,
                    holders::get(c, &holder_id)?,
                    environment_index::get(c, TERMINAL_RECORD_KIND, stored.id.as_str())?,
                ))
            })
            .unwrap();
        assert_eq!(
            term_row.unwrap().state,
            TerminalState::Ended {
                reason: TerminalEndReason::HolderLost,
            }
        );
        assert_eq!(holder_row.unwrap().state, HolderState::Lost);
        let record: TerminalRecord = serde_json::from_value(index_row.unwrap()).unwrap();
        assert_eq!(
            record.state,
            TerminalState::Ended {
                reason: TerminalEndReason::HolderLost,
            }
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn persist_holder_loss_skips_deleted_and_restarted_terminals() {
        let now = Timestamp::from_unix_millis(1_000).unwrap();
        let (dir, db) = open_test_db("stead-holder-loss-guards", now);
        let (mut stored, old_holder_id) =
            seed_terminal_and_holder(&db, &dir, "term-loss-2", "01HOLD00000000000000000002", now);
        stored.state = TerminalState::Ended {
            reason: TerminalEndReason::HolderLost,
        };

        let new_holder_id =
            restart_with_new_holder(&db, &dir, &stored, "01HOLD00000000000000000003", now);

        let stale_loss = HolderLoss {
            stored: stored.clone(),
            holder_id: old_holder_id.clone(),
        };
        assert!(
            !db.write(move |tx| persist_holder_loss(tx, &stale_loss, now))
                .unwrap()
        );
        let (term_row, old_holder_row, new_holder_row) = db
            .read(|c| {
                Ok((
                    db_terminals::get(c, &stored.id)?,
                    holders::get(c, &old_holder_id)?,
                    holders::get(c, &new_holder_id)?,
                ))
            })
            .unwrap();
        let term_row = term_row.unwrap();
        assert_eq!(term_row.state, TerminalState::Running);
        assert_eq!(term_row.holder_id.as_ref(), Some(&new_holder_id));
        assert_eq!(old_holder_row.unwrap().state, HolderState::Running);
        assert_eq!(new_holder_row.unwrap().state, HolderState::Running);

        // Deleting the Terminal prevents the pending loss from resurrecting it.
        let tid = stored.id.clone();
        db.write(move |tx| db_terminals::delete(tx, &tid, now))
            .unwrap();
        let deleted_loss = HolderLoss {
            stored: stored.clone(),
            holder_id: new_holder_id.clone(),
        };
        assert!(
            !db.write(move |tx| persist_holder_loss(tx, &deleted_loss, now))
                .unwrap()
        );
        let (term_row, index_row, new_holder_row) = db
            .read(|c| {
                Ok((
                    db_terminals::get(c, &stored.id)?,
                    environment_index::get(c, TERMINAL_RECORD_KIND, stored.id.as_str())?,
                    holders::get(c, &new_holder_id)?,
                ))
            })
            .unwrap();
        assert!(term_row.is_none());
        assert!(index_row.is_none());
        assert_eq!(new_holder_row.unwrap().state, HolderState::Running);
        let _ = fs::remove_dir_all(&dir);
    }

    fn exited() -> TerminalState {
        TerminalState::Ended {
            reason: TerminalEndReason::Exited { code: 0 },
        }
    }

    #[test]
    fn persist_terminal_exit_commits_cursor_and_states_together_and_rolls_back_on_error() {
        let now = Timestamp::from_unix_millis(1_000).unwrap();
        let (dir, db) = open_test_db("stead-exit-atomic", now);
        let (mut stored, holder_id) =
            seed_terminal_and_holder(&db, &dir, "term-exit-1", "01HOLD00000000000000000004", now);
        stored.state = exited();

        db.write(|tx| {
            tx.execute_batch(
                "CREATE TRIGGER fails BEFORE UPDATE ON terminals \
                 BEGIN SELECT RAISE(ABORT, 'a test fails this'); END",
            )
        })
        .unwrap();

        let (failed, failed_id) = (stored.clone(), holder_id.clone());
        assert!(
            db.write(move |tx| persist_terminal_exit(tx, &failed, &failed_id, 7, now))
                .is_err()
        );
        let (term_row, holder_row) = db
            .read(|c| {
                Ok((
                    db_terminals::get(c, &stored.id)?,
                    holders::get(c, &holder_id)?,
                ))
            })
            .unwrap();
        let holder_row = holder_row.unwrap();
        assert_eq!(term_row.unwrap().state, TerminalState::Running);
        assert_eq!(holder_row.state, HolderState::Running);
        assert_eq!(holder_row.cursor, 0);

        db.write(|tx| tx.execute_batch("DROP TRIGGER fails"))
            .unwrap();
        let (applied, applied_id) = (stored.clone(), holder_id.clone());
        assert!(
            db.write(move |tx| persist_terminal_exit(tx, &applied, &applied_id, 7, now))
                .unwrap()
        );
        let (term_row, holder_row, index_row) = db
            .read(|c| {
                Ok((
                    db_terminals::get(c, &stored.id)?,
                    holders::get(c, &holder_id)?,
                    environment_index::get(c, TERMINAL_RECORD_KIND, stored.id.as_str())?,
                ))
            })
            .unwrap();
        let holder_row = holder_row.unwrap();
        assert_eq!(term_row.unwrap().state, exited());
        assert_eq!(holder_row.state, HolderState::Exited);
        assert_eq!(holder_row.cursor, 7);
        let record: TerminalRecord = serde_json::from_value(index_row.unwrap()).unwrap();
        assert_eq!(record.state, exited());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn persist_terminal_exit_skips_deleted_and_restarted_terminals() {
        let now = Timestamp::from_unix_millis(1_000).unwrap();
        let (dir, db) = open_test_db("stead-exit-guards", now);
        let (mut stored, old_holder_id) =
            seed_terminal_and_holder(&db, &dir, "term-exit-2", "01HOLD00000000000000000005", now);

        restart_with_new_holder(&db, &dir, &stored, "01HOLD00000000000000000006", now);
        stored.state = exited();

        let (stale, stale_id) = (stored.clone(), old_holder_id.clone());
        assert!(
            !db.write(move |tx| persist_terminal_exit(tx, &stale, &stale_id, 7, now))
                .unwrap()
        );
        let (term_row, holder_row) = db
            .read(|c| {
                Ok((
                    db_terminals::get(c, &stored.id)?,
                    holders::get(c, &old_holder_id)?,
                ))
            })
            .unwrap();
        let holder_row = holder_row.unwrap();
        assert_eq!(term_row.unwrap().state, TerminalState::Running);
        assert_eq!(holder_row.state, HolderState::Running);
        assert_eq!(holder_row.cursor, 0);

        let tid = stored.id.clone();
        db.write(move |tx| db_terminals::delete(tx, &tid, now))
            .unwrap();
        let (deleted, deleted_id) = (stored.clone(), old_holder_id.clone());
        assert!(
            !db.write(move |tx| persist_terminal_exit(tx, &deleted, &deleted_id, 7, now))
                .unwrap()
        );
        let (term_row, index_row) = db
            .read(|c| {
                Ok((
                    db_terminals::get(c, &stored.id)?,
                    environment_index::get(c, TERMINAL_RECORD_KIND, stored.id.as_str())?,
                ))
            })
            .unwrap();
        assert!(term_row.is_none());
        assert!(index_row.is_none());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn remove_terminal_if_present_rolls_back_and_skips_deleted_or_restarted_terminals() {
        let now = Timestamp::from_unix_millis(1_000).unwrap();
        let (dir, db) = open_test_db("stead-remove-guards", now);
        let (stored, old_holder_id) =
            seed_terminal_and_holder(&db, &dir, "term-rem-1", "01HOLD00000000000000000007", now);
        let mut ended_record = stored.to_record();
        ended_record.state = exited();

        db.write(|tx| {
            tx.execute_batch(
                "CREATE TRIGGER fails BEFORE DELETE ON terminals \
                 BEGIN SELECT RAISE(ABORT, 'a test fails this'); END",
            )
        })
        .unwrap();

        let (failed_rec, failed_id) = (ended_record.clone(), old_holder_id.clone());
        assert!(
            db.write(move |tx| remove_terminal_if_present(tx, &failed_rec, &failed_id, now))
                .is_err()
        );
        let (term_row, holder_row, index_row) = db
            .read(|c| {
                Ok((
                    db_terminals::get(c, &stored.id)?,
                    holders::get(c, &old_holder_id)?,
                    environment_index::get(c, TERMINAL_RECORD_KIND, stored.id.as_str())?,
                ))
            })
            .unwrap();
        assert_eq!(term_row.unwrap().state, TerminalState::Running);
        assert_eq!(holder_row.unwrap().state, HolderState::Running);
        let record: TerminalRecord = serde_json::from_value(index_row.unwrap()).unwrap();
        assert_eq!(record.state, TerminalState::Running);

        db.write(|tx| tx.execute_batch("DROP TRIGGER fails"))
            .unwrap();

        // A stale holder must not remove a Terminal that has been restarted with a new holder.
        let new_holder_id =
            restart_with_new_holder(&db, &dir, &stored, "01HOLD00000000000000000008", now);
        let (stale_rec, stale_id) = (ended_record.clone(), old_holder_id);
        assert!(
            !db.write(move |tx| remove_terminal_if_present(tx, &stale_rec, &stale_id, now))
                .unwrap()
        );
        assert!(
            db.read(|c| db_terminals::get(c, &stored.id))
                .unwrap()
                .is_some()
        );

        // Matching holder removes both the Terminal row and its index record.
        let (applied_rec, applied_id) = (ended_record.clone(), new_holder_id.clone());
        assert!(
            db.write(move |tx| { remove_terminal_if_present(tx, &applied_rec, &applied_id, now) })
                .unwrap()
        );
        let (term_row, index_row) = db
            .read(|c| {
                Ok((
                    db_terminals::get(c, &stored.id)?,
                    environment_index::get(c, TERMINAL_RECORD_KIND, stored.id.as_str())?,
                ))
            })
            .unwrap();
        assert!(term_row.is_none());
        assert!(index_row.is_none());

        // Retrying after deletion is a no-op and never resurrects the index record.
        assert!(
            !db.write(move |tx| {
                remove_terminal_if_present(tx, &ended_record, &new_holder_id, now)
            })
            .unwrap()
        );
        assert!(
            db.read(|c| environment_index::get(c, TERMINAL_RECORD_KIND, stored.id.as_str()))
                .unwrap()
                .is_none()
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn remove_terminal_if_present_handles_ephemeral_index_record_and_rollback() {
        let now = Timestamp::from_unix_millis(1_000).unwrap();
        let (dir, db) = open_test_db("stead-remove-ephemeral", now);
        let holder_id = HolderId::new("01HOLD00000000000000000009").unwrap();
        let mut record = TerminalRecord {
            id: TerminalId::new("term-rem-eph-1"),
            project_id: None,
            thread_id: None,
            kind: TerminalKind::SignIn,
            title: None,
            cwd: "/tmp".to_owned(),
            foreground_program: None,
            size: TerminalSize::new(80, 24).unwrap(),
            state: TerminalState::Running,
            ephemeral: true,
            attachable: true,
            bell_count: 0,
            output_count: 0,
            on_exit: TerminalOnExit::Close,
        };
        let initial = record.clone();
        db.write(move |tx| db_terminals::publish_record(tx, &initial, now))
            .unwrap();
        record.state = exited();

        db.write(|tx| {
            tx.execute_batch(
                "CREATE TRIGGER fails BEFORE DELETE ON index_records \
                 BEGIN SELECT RAISE(ABORT, 'a test fails this'); END",
            )
        })
        .unwrap();
        let (failed_rec, failed_id) = (record.clone(), holder_id.clone());
        assert!(
            db.write(move |tx| remove_terminal_if_present(tx, &failed_rec, &failed_id, now))
                .is_err()
        );
        let index_row = db
            .read(|c| environment_index::get(c, TERMINAL_RECORD_KIND, record.id.as_str()))
            .unwrap()
            .unwrap();
        let stored_record: TerminalRecord = serde_json::from_value(index_row).unwrap();
        assert_eq!(stored_record.state, TerminalState::Running);

        db.write(|tx| tx.execute_batch("DROP TRIGGER fails"))
            .unwrap();
        let (applied_rec, applied_id) = (record.clone(), holder_id.clone());
        assert!(
            db.write(move |tx| { remove_terminal_if_present(tx, &applied_rec, &applied_id, now) })
                .unwrap()
        );
        assert!(
            db.read(|c| environment_index::get(c, TERMINAL_RECORD_KIND, record.id.as_str()))
                .unwrap()
                .is_none()
        );
        let id = record.id.clone();
        assert!(
            !db.write(move |tx| remove_terminal_if_present(tx, &record, &holder_id, now))
                .unwrap()
        );
        assert!(
            db.read(|c| environment_index::get(c, TERMINAL_RECORD_KIND, id.as_str()))
                .unwrap()
                .is_none()
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn terminal_environment_merges_and_deduplicates_extra_env_remove() {
        let terminal_id = TerminalId::new("term-42");
        let extra_remove = vec![
            "PI_CODING_AGENT_DIR".to_owned(),
            "TMUX".to_owned(),
            "PI_CODING_AGENT_DIR".to_owned(),
            "CUSTOM".to_owned(),
        ];
        let extra_env = BTreeMap::from([("CUSTOM".to_owned(), "kept".to_owned())]);
        let (remove, env) = terminal_environment(
            &terminal_id,
            Some("proj-7"),
            Some("thread-9"),
            &extra_remove,
            &extra_env,
        );
        assert_eq!(
            remove
                .iter()
                .filter(|key| key.as_str() == "PI_CODING_AGENT_DIR")
                .count(),
            1
        );
        assert_eq!(
            remove.iter().filter(|key| key.as_str() == "TMUX").count(),
            1
        );
        assert_eq!(env.get("CUSTOM").map(String::as_str), Some("kept"));
        assert_eq!(env.get("TERM").map(String::as_str), Some("xterm-256color"));
        assert_eq!(env.get("COLORTERM").map(String::as_str), Some("truecolor"));
        assert_eq!(env.get("TERM_PROGRAM").map(String::as_str), Some("stead"));
        assert_eq!(
            env.get("STEAD_TERMINAL").map(String::as_str),
            Some("term-42")
        );
        assert_eq!(env.get("STEAD_PROJECT").map(String::as_str), Some("proj-7"));
        assert_eq!(
            env.get("STEAD_THREAD").map(String::as_str),
            Some("thread-9")
        );
    }
}
