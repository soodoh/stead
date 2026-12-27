//! The connections the Unix listener admitted, each running a server session.
//!
//! A connection has three threads: one reads frames off the socket, one runs the session, and
//! one writes what it sends. So the session never waits for its client, and a client that stops
//! reading holds up only itself. What it doesn't take waits in the session's
//! [bounded queue](stead_protocol::server#backpressure), and Steady closes a connection whose
//! client has gone [quiet](stead_protocol::keepalive).

use std::collections::{BTreeMap, BTreeSet};
use std::io::{self, Read, Write};
use std::net::Shutdown;
use std::os::unix::net::UnixStream;
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use stead_protocol::Timestamp;
use stead_protocol::codec::{Frame, ProtocolError, length_prefixed};
use stead_protocol::handshake::{Build, Capabilities};
use stead_protocol::request::Outcome;
use stead_protocol::server::{
    DEFAULT_OUTBOUND_QUEUE_BYTES, DEFAULT_SNAPSHOT_CHUNK_BYTES, Listener, Output, ServerConfig,
    ServerSession, TerminalSnapshot, TerminalViewId,
};
use stead_protocol::thread_log::ThreadId;

use crate::database::Database;
use crate::harness_list::HarnessList;
use crate::profile::ProfileSource;
use crate::projects::ProjectContext;
use crate::random;
use crate::session::{BegunRequests, RequestThreads, Requests, SteadyCore, StorageFailure};
use crate::settings::files::SettingsFiles;
use crate::terminals::Terminals;
use crate::threads::withdrawals::Withdrawals;
use crate::upgrade::Upgrader;
use crate::view_activity::ViewActivityTracker;
use crate::worktrees::Worktrees;

/// About how many bytes the session hands the writer at a time.
const BATCH_LEN: usize = 64 * 1024;

/// Tells the time. Steady reads the system's clock, and tests their own.
pub type Clock = Arc<dyn Fn() -> Timestamp + Send + Sync>;

/// Steady's identifier for one live client connection, used to scope per-connection
/// [`TerminalViewId`]s, outer terminal palettes, and open Views.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ConnectionId(u64);

#[cfg(test)]
impl ConnectionId {
    pub(crate) const fn for_test(id: u64) -> Self {
        Self(id)
    }
}

/// Non-blocking handle used by [`Terminals`] to deliver live PTY output and size resyncs to one
/// client connection's session thread.
#[derive(Clone)]
pub struct ViewSink {
    connection_id: ConnectionId,
    inputs: Sender<Input>,
}

impl ViewSink {
    /// Which connection this sink delivers to.
    pub fn connection_id(&self) -> ConnectionId {
        self.connection_id
    }

    /// Delivers raw PTY output bytes for `view`. Never blocks.
    pub fn send_output(&self, view: TerminalViewId, bytes: Vec<u8>) {
        let _ = self.inputs.send(Input::TerminalOutput { view, bytes });
    }

    /// Delivers a post-resize or forced resync snapshot for `view`. Never blocks.
    pub fn send_resync(&self, view: TerminalViewId, snapshot: TerminalSnapshot) {
        let _ = self.inputs.send(Input::TerminalResync { view, snapshot });
    }
}

/// What wakes a connection's session.
enum Input {
    /// The client sent a frame.
    Frame(Frame),
    /// The client broke the protocol.
    Broken(ProtocolError),
    /// The log of this Thread changed.
    LogChanged(ThreadId),
    /// The Environment index changed.
    IndexChanged,
    /// Raw output arrived from a Terminal's PTY holder for one attached View.
    TerminalOutput {
        view: TerminalViewId,
        bytes: Vec<u8>,
    },
    /// A Terminal resized or forced a resync snapshot for one attached View.
    TerminalResync {
        view: TerminalViewId,
        snapshot: TerminalSnapshot,
    },
    /// The client closed its side of the connection, or all of it.
    Closed,
    /// The writer wrote what it was given last, or failed to.
    Written(io::Result<()>),
    /// The outcome of the request with this id, which the session didn't wait for.
    Answered(u64, rusqlite::Result<Outcome>),
}

/// The open connections, which hear of every change to a Thread's log and to the Environment
/// index.
#[derive(Clone, Default)]
pub struct OpenConnections(Arc<Mutex<Registry>>);

#[derive(Default)]
struct Registry {
    next_id: u64,
    open: BTreeMap<u64, (Sender<Input>, Arc<UnixStream>)>,
}

impl OpenConnections {
    /// Tells every session that these Threads' logs changed. It never blocks.
    pub fn logs_changed(&self, thread_ids: &BTreeSet<ThreadId>) {
        for (inputs, _) in self.registry().open.values() {
            for thread_id in thread_ids {
                // It fails only when the connection is closing.
                let _ = inputs.send(Input::LogChanged(thread_id.clone()));
            }
        }
    }

    /// Tells every session that the Environment index changed. It never blocks.
    pub fn index_changed(&self) {
        for (inputs, _) in self.registry().open.values() {
            // It fails only when the connection is closing.
            let _ = inputs.send(Input::IndexChanged);
        }
    }

    fn close_all(&self) {
        for (_, stream) in self.registry().open.values() {
            let _ = stream.shutdown(Shutdown::Both);
        }
    }

    fn register(&self, inputs: Sender<Input>, stream: Arc<UnixStream>) -> Registered {
        let mut registry = self.registry();
        let id = registry.next_id;
        registry.next_id += 1;
        registry.open.insert(id, (inputs, Arc::clone(&stream)));
        Registered {
            connections: self.clone(),
            id,
            stream,
        }
    }

    fn registry(&self) -> MutexGuard<'_, Registry> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// A connection's place among the open ones. Dropping it closes the connection, however its
/// session ended.
struct Registered {
    connections: OpenConnections,
    id: u64,
    stream: Arc<UnixStream>,
}

impl Drop for Registered {
    fn drop(&mut self) {
        // It fails only when the socket is already shut down.
        let _ = self.stream.shutdown(Shutdown::Both);
        self.connections.registry().open.remove(&self.id);
    }
}

/// What every session works with.
pub struct Context {
    /// This Steady's build.
    pub build: Build,
    /// Tells the time.
    pub clock: Clock,
    /// The requests Steady answers.
    pub requests: Arc<dyn Requests>,
    /// The database.
    pub database: Arc<Database>,
    /// `steady.toml` and the secret store.
    pub settings: Arc<SettingsFiles>,
    /// What the requests on Projects reach Steady through.
    pub projects: ProjectContext,
    /// Steady's Terminals manager.
    pub terminals: Arc<Terminals>,
    /// Makes Worktrees.
    pub worktrees: Arc<Worktrees>,
    /// Tracks open Views across connected clients.
    pub view_activity: Arc<ViewActivityTracker>,
    /// The Harness profiles.
    pub profiles: ProfileSource,
    /// Finds out which Harnesses are installed.
    pub harness_list: Arc<HarnessList>,
    /// The open connections, which hear of the database's commits.
    pub connections: OpenConnections,
    /// Says when a Harness has answered about a message that is to be taken back.
    pub withdrawals: Arc<Withdrawals>,
    /// Replaces this Steady when a client asks for it, or is newer.
    pub upgrader: Arc<Upgrader>,
    /// A session ends once its client has been quiet for this long.
    pub dead_after: Duration,
}

/// Runs a server session on each connection it is given. Dropping it closes them all, and
/// waits until their sessions have ended.
pub struct Sessions {
    context: Context,
    /// The requests that go on without their sessions.
    begun: RequestThreads,
    threads: Vec<JoinHandle<()>>,
}

impl Sessions {
    /// Runs its sessions with `context`.
    pub fn new(context: Context) -> Self {
        Self {
            context,
            begun: RequestThreads::default(),
            threads: Vec::new(),
        }
    }

    /// Starts a session on a connection from this Steady's own user.
    pub fn start(&mut self, stream: UnixStream) -> io::Result<()> {
        let context = &self.context;
        let config = ServerConfig {
            environment_id: context.database.environment_id(),
            build: context.build.clone(),
            capabilities: Capabilities::new(),
            listener: Listener::Local,
            snapshot_chunk_bytes: DEFAULT_SNAPSHOT_CHUNK_BYTES,
            outbound_queue_bytes: DEFAULT_OUTBOUND_QUEUE_BYTES,
        };
        let nonce = random::nonce()?;
        let clock = Arc::clone(&context.clock);
        let database = Arc::clone(&context.database);
        let requests = Arc::clone(&context.requests);
        let settings = Arc::clone(&context.settings);
        let projects = context.projects.clone();
        let terminals = Arc::clone(&context.terminals);
        let worktrees = Arc::clone(&context.worktrees);
        let view_activity = Arc::clone(&context.view_activity);
        let begun = self.begun.clone();
        let withdrawals = Arc::clone(&context.withdrawals);
        let profiles = context.profiles.clone();
        let harness_list = Arc::clone(&context.harness_list);
        let build = context.build.clone();
        let upgrader = Arc::clone(&context.upgrader);
        let stream = Arc::new(stream);
        let (inputs, inbox) = mpsc::channel();
        // Registered before the session reads any log or the index, so it hears of every later
        // change.
        let answers = inputs.clone();
        let registered = context
            .connections
            .register(inputs.clone(), Arc::clone(&stream));
        let connection_id = ConnectionId(registered.id);
        let view_sink = ViewSink {
            connection_id,
            inputs: inputs.clone(),
        };
        let activity = Arc::new(Activity::new());
        let (resume, resumed) = mpsc::channel();
        let (batches, to_write) = mpsc::channel();
        let peer = Peer {
            batches,
            resume,
            activity: Arc::clone(&activity),
            dead_after: context.dead_after,
        };
        thread::Builder::new()
            .name("steady-writer".to_owned())
            .spawn({
                let (stream, inputs) = (Arc::clone(&stream), inputs.clone());
                let activity = Arc::clone(&activity);
                move || write_batches(&stream, &to_write, &inputs, &activity)
            })?;
        thread::Builder::new()
            .name("steady-reader".to_owned())
            .spawn({
                let stream = Arc::clone(&stream);
                move || read_frames(&stream, &inputs, &resumed, &activity)
            })?;
        let session = thread::Builder::new()
            .name("steady-session".to_owned())
            .spawn(move || {
                let failure = StorageFailure::default();
                let core = SteadyCore {
                    database,
                    clock: Arc::clone(&clock),
                    requests,
                    settings,
                    projects,
                    terminals,
                    worktrees,
                    view_activity,
                    connection_id,
                    view_sink,
                    begun: BegunRequests::new(begun, move |id, outcome| {
                        // It fails only when the session has ended.
                        let _ = answers.send(Input::Answered(id, outcome));
                    }),
                    withdrawals,
                    profiles,
                    harness_list,
                    failure: failure.clone(),
                    build,
                    upgrader,
                    stream: Arc::clone(&stream),
                };
                let session = ServerSession::new(config, nonce, core);
                let ended = run_session(session, &failure, &clock, &inbox, &peer);
                drop(registered);
                match ended {
                    Ok(()) => tracing::debug!("connection closed"),
                    Err(error) => tracing::debug!(%error, "connection lost"),
                }
            })?;
        self.threads.retain(|thread| !thread.is_finished());
        self.threads.push(session);
        Ok(())
    }
}

impl Drop for Sessions {
    fn drop(&mut self) {
        self.context.connections.close_all();
        // Only once no client can take the outcome of a clone, or of a Worktree, that is cut short
        // for its answer.
        self.context.projects.clones.stop();
        self.context.withdrawals.stop();
        for thread in self.threads.drain(..) {
            let _ = thread.join();
        }
        self.begun.join();
    }
}

/// When a connection last did something, for its [keepalive](stead_protocol::keepalive).
struct Activity {
    /// When the client last sent something.
    heard: Mutex<Instant>,
    /// When the client last took something it was sent, or was sent something to take.
    taken: Mutex<Instant>,
}

impl Activity {
    fn new() -> Self {
        let now = Instant::now();
        Self {
            heard: Mutex::new(now),
            taken: Mutex::new(now),
        }
    }

    fn heard(&self) -> MutexGuard<'_, Instant> {
        self.heard.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn taken(&self) -> MutexGuard<'_, Instant> {
        self.taken.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// What the reader thread is doing, as far as the session knows.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Reader {
    /// It reads.
    Reading,
    /// It handed over a frame, and waits to be told to go on.
    Held,
    /// It is gone: the client closed its side, or broke the protocol.
    Done,
}

/// The session thread's hold on the connection's other two threads.
struct Peer {
    /// Where the writer takes what to send from. It gets the next batch only once it has
    /// written the last, so the rest waits in the session's queue.
    batches: Sender<Vec<u8>>,
    /// Lets a held reader go on.
    resume: Sender<()>,
    activity: Arc<Activity>,
    /// How long the client may be quiet.
    dead_after: Duration,
}

/// Feeds the session until the connection ends, and hands what it asks to send to the writer, in
/// order. It never waits for the client.
fn run_session(
    mut session: ServerSession<SteadyCore>,
    failure: &StorageFailure,
    clock: &Clock,
    inbox: &Receiver<Input>,
    peer: &Peer,
) -> io::Result<()> {
    let mut writing = false;
    let mut reader = Reader::Reading;
    // How the connection ends, once everything before that is written.
    let mut end = None;
    loop {
        if !writing {
            let mut batch = Vec::new();
            if end.is_none() {
                end = fill(&mut batch, &mut session);
            }
            // The session reads storage to fill it.
            if failure.happened() {
                return Ok(());
            }
            if !batch.is_empty() {
                // It fails only when the writer has failed, which it has told the inbox.
                let _ = peer.batches.send(batch);
                *peer.activity.taken() = Instant::now();
                writing = true;
            } else if let Some(end) = end {
                return end;
            } else if reader == Reader::Done && !session.owes_answers() {
                return Ok(());
            }
        }
        if reader == Reader::Held && session.accepts_frames() {
            // The client wasn't quiet while nobody listened.
            *peer.activity.heard() = Instant::now();
            // It fails only when the reader has gone, which it has told the inbox.
            let _ = peer.resume.send(());
            reader = Reader::Reading;
        }
        let heard = *peer.activity.heard();
        let taken = *peer.activity.taken();
        let last_active = match reader {
            // Only taking what is left matters now.
            _ if end.is_some() => taken,
            Reader::Reading => heard,
            Reader::Held | Reader::Done => heard.max(taken),
        };
        let Some(left) = peer.dead_after.checked_sub(last_active.elapsed()) else {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "the client went quiet",
            ));
        };
        let input = match inbox.recv_timeout(left) {
            Ok(input) => input,
            Err(RecvTimeoutError::Timeout) => continue,
            Err(RecvTimeoutError::Disconnected) => return Ok(()),
        };
        match input {
            Input::Frame(frame) => {
                reader = Reader::Held;
                session.handle_frame(frame, clock());
            }
            // A client that closed its side is owed only what came before that.
            Input::LogChanged(_)
            | Input::IndexChanged
            | Input::TerminalOutput { .. }
            | Input::TerminalResync { .. }
                if reader == Reader::Done => {}
            Input::LogChanged(thread_id) => session.thread_log_changed(&thread_id),
            Input::IndexChanged => session.environment_index_changed(),
            Input::TerminalOutput { view, bytes } => session.terminal_output(view, &bytes),
            Input::TerminalResync { view, snapshot } => session.terminal_resync(view, &snapshot),
            Input::Broken(error) => {
                tracing::warn!(%error, "a client broke the protocol");
                reader = Reader::Done;
                session.handle_broken_frame(&error);
            }
            Input::Closed => reader = Reader::Done,
            Input::Written(written) => {
                written?;
                writing = false;
            }
            Input::Answered(id, outcome) => {
                if let Some(outcome) = failure.check(outcome) {
                    session.answer_later(id, outcome);
                }
            }
        }
        if failure.happened() {
            return Ok(());
        }
    }
}

/// Adds what the session has to send to `batch`, up to about [`BATCH_LEN`]. Returns how the
/// connection ends after it, if it does.
fn fill(batch: &mut Vec<u8>, session: &mut ServerSession<SteadyCore>) -> Option<io::Result<()>> {
    while batch.len() < BATCH_LEN {
        let frame = match session.poll_output()? {
            Output::Send(frame) => frame,
            Output::Close => return Some(Ok(())),
        };
        let error = match length_prefixed::encode(&frame) {
            Ok(bytes) => {
                batch.extend(bytes);
                continue;
            }
            Err(error) => error,
        };
        // Leaving the frame out would open a gap the client can't see, so the connection closes
        // with the reason instead.
        tracing::error!(%error, "a frame is too large to send");
        let reason = Frame::Control(error.closing_frame());
        batch.extend(length_prefixed::encode(&reason).unwrap_or_default());
        return Some(Err(io::Error::new(io::ErrorKind::InvalidData, error)));
    }
    None
}

/// Writes each batch, and tells the session once it is written, until one fails or the session
/// ends.
fn write_batches(
    mut stream: &UnixStream,
    batches: &Receiver<Vec<u8>>,
    inputs: &Sender<Input>,
    activity: &Activity,
) {
    for batch in batches {
        // In pieces, so that a client that takes a large frame slowly doesn't look dead.
        let written = batch.chunks(BATCH_LEN).try_for_each(|piece| {
            stream.write_all(piece)?;
            *activity.taken() = Instant::now();
            Ok(())
        });
        let failed = written.is_err();
        if inputs.send(Input::Written(written)).is_err() || failed {
            return;
        }
    }
}

/// Reads frames until the connection closes, and hands them to the session one at a time. After
/// each it waits until it may `resume`, so a client that sends faster than it is answered waits.
fn read_frames(
    mut stream: &UnixStream,
    inputs: &Sender<Input>,
    resume: &Receiver<()>,
    activity: &Activity,
) {
    let mut decoder = length_prefixed::Decoder::new();
    let mut buf = vec![0; 64 * 1024];
    loop {
        let read = match stream.read(&mut buf) {
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Ok(0) | Err(_) => {
                let _ = inputs.send(Input::Closed);
                return;
            }
            Ok(read) => read,
        };
        *activity.heard() = Instant::now();
        decoder.push(&buf[..read]);
        loop {
            match decoder.next_frame() {
                Ok(Some(frame)) => {
                    if inputs.send(Input::Frame(frame)).is_err() || resume.recv().is_err() {
                        return;
                    }
                }
                Ok(None) => break,
                Err(error) => {
                    let _ = inputs.send(Input::Broken(error));
                    return;
                }
            }
        }
    }
}
