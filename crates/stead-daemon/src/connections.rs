//! The connections that Steady's listeners admitted, each running a server session: those of the
//! Unix socket, and those of `/ws`.
//!
//! A connection has three threads: one reads frames off the socket, one runs the session, and
//! one writes what it sends. So the session never waits for its client, and a client that stops
//! reading holds up only itself. What it doesn't take waits in the session's
//! [bounded queue](stead_protocol::server#backpressure), and Steady closes a connection whose
//! client has gone [quiet](stead_protocol::keepalive).

use std::collections::{BTreeMap, BTreeSet};
use std::io::{self, Read, Write};
use std::mem;
use std::net::{Shutdown, TcpStream};
use std::os::unix::net::UnixStream;
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use stead_protocol::codec::{Frame, ProtocolError};
use stead_protocol::handshake::{Build, Capabilities};
use stead_protocol::notification::NotificationClicked;
use stead_protocol::request::Outcome;
use stead_protocol::server::{
    DEFAULT_OUTBOUND_QUEUE_BYTES, DEFAULT_SNAPSHOT_CHUNK_BYTES, Listener, Output, ServerConfig,
    ServerSession, TerminalSnapshot, TerminalViewId,
};
use stead_protocol::thread_log::ThreadId;
use stead_protocol::{CloseReason, Timestamp, Ulid};

use crate::attachments::AttachmentFiles;
use crate::database::Database;
use crate::devices::Devices;
use crate::diagnostics::Diagnostics;
use crate::model_list::ModelLists;
use crate::notifications::clicks::{ClickRouter, ConnectedClient};
use crate::profile::ProfileSource;
use crate::projects::ProjectContext;
use crate::random;
use crate::session::{BegunRequests, RequestThreads, Requests, SteadyCore, StorageFailure};
use crate::settings::files::SettingsFiles;
use crate::stop::Shutdown as StopController;
use crate::terminals::Terminals;
use crate::threads::withdrawals::Withdrawals;
use crate::upgrade::Upgrader;
use crate::view_activity::ViewActivityTracker;
use crate::worktrees::Worktrees;
use crate::worktrees::cleanup::Cleaner;

mod framing;
pub(crate) mod tcp;

use framing::{Decoder, Encoder, End, Received};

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

/// The socket of a connection, which its threads share.
pub enum Socket {
    /// From the Unix listener.
    Unix(UnixStream),
    /// From the [network listener](crate::web), after the opening handshake of a WebSocket.
    Tcp(TcpStream),
}

impl Socket {
    /// Ends the connection, and every read and write that waits for the client.
    fn close(&self) {
        // It fails only when the socket is already shut down.
        let _ = match self {
            Self::Unix(stream) => stream.shutdown(Shutdown::Both),
            Self::Tcp(stream) => stream.shutdown(Shutdown::Both),
        };
    }

    /// Lets the client read what it was sent last, before the connection is closed.
    fn finish(&self) {
        // Closing a Unix socket never takes anything back.
        if let Self::Tcp(stream) = self {
            tcp::finish(stream);
        }
    }
}

impl Read for &Socket {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        match self {
            Socket::Unix(stream) => (&*stream).read(buf),
            Socket::Tcp(stream) => (&*stream).read(buf),
        }
    }
}

impl Write for &Socket {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        match self {
            Socket::Unix(stream) => (&*stream).write(buf),
            Socket::Tcp(stream) => (&*stream).write(buf),
        }
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// What wakes a connection's session.
enum Input {
    /// The client sent a frame.
    Frame(Frame),
    /// The client sent something that is answered with these bytes, such as a WebSocket's ping.
    Reply(Vec<u8>),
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
    /// The user clicked a notification, and this client is to show what it was about.
    NotificationClicked(NotificationClicked),
    /// A paired Device was revoked; any connection of that Device must close immediately.
    DeviceRevoked(Ulid),
    /// Steady is stopping cleanly and closes this connection with a machine-readable reason.
    Close(CloseReason),
    /// The client closed its side of the connection, or all of it.
    Closed,
    /// The client closed the WebSocket, and gets nothing after these bytes.
    ClosedWebSocket(Vec<u8>),
    /// The writer wrote what it was given last, or failed to.
    Written(io::Result<()>),
    /// The outcome of the request with this id, which the session didn't wait for.
    Answered(u64, rusqlite::Result<Outcome>),
}

/// The open connections, which hear of every change to a Thread's log and to the Environment
/// index.
#[derive(Clone, Default)]
pub struct OpenConnections(Arc<(Mutex<Registry>, Condvar)>);

#[derive(Default)]
struct Registry {
    next_id: u64,
    open: BTreeMap<u64, (Sender<Input>, Arc<Socket>)>,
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

    /// Tells every session that `device_id` was revoked so its active connections close at once.
    /// It never blocks.
    pub fn device_revoked(&self, device_id: Ulid) {
        for (inputs, _) in self.registry().open.values() {
            // It fails only when the connection is closing.
            let _ = inputs.send(Input::DeviceRevoked(device_id));
        }
    }

    /// Tells every open session to send `ControlFrame::Close { reason }` and close cleanly, waits
    /// up to `grace` for them to flush and exit, then force-closes any stalled sockets that remain.
    pub fn close_all_with_reason(&self, reason: CloseReason, grace: Duration) {
        let mut registry = self.registry();
        for (inputs, _) in registry.open.values() {
            let _ = inputs.send(Input::Close(reason));
        }
        let deadline = Instant::now() + grace;
        while !registry.open.is_empty() {
            let Some(left) = deadline.checked_duration_since(Instant::now()) else {
                break;
            };
            if left.is_zero() {
                break;
            }
            let (guard, _) = self
                .0
                .1
                .wait_timeout(registry, left)
                .unwrap_or_else(PoisonError::into_inner);
            registry = guard;
        }
        for (_, socket) in registry.open.values() {
            socket.close();
        }
    }

    fn close_all(&self) {
        for (_, socket) in self.registry().open.values() {
            socket.close();
        }
    }

    fn register(&self, inputs: Sender<Input>, socket: Arc<Socket>) -> Registered {
        let mut registry = self.registry();
        let id = registry.next_id;
        registry.next_id += 1;
        registry.open.insert(id, (inputs, Arc::clone(&socket)));
        Registered {
            connections: self.clone(),
            id,
            socket,
        }
    }

    fn registry(&self) -> MutexGuard<'_, Registry> {
        self.0.0.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// A connection's place among the open ones. Dropping it closes the connection, however its
/// session ended.
struct Registered {
    connections: OpenConnections,
    id: u64,
    socket: Arc<Socket>,
}

impl Drop for Registered {
    fn drop(&mut self) {
        self.socket.close();
        self.connections.registry().open.remove(&self.id);
        self.connections.0.1.notify_all();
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
    /// Paired Devices, pairing codes and throttled last-seen state.
    pub devices: Arc<Devices>,
    /// `steady.toml` and the secret store.
    pub settings: Arc<SettingsFiles>,
    /// What the requests on Projects reach Steady through.
    pub projects: ProjectContext,
    /// Steady's Terminals manager.
    pub terminals: Arc<Terminals>,
    /// Makes Worktrees.
    pub worktrees: Arc<Worktrees>,
    /// Runs on-demand `worktree_prune` sweeps.
    pub cleaner: Arc<Cleaner>,
    /// The Attachments' files.
    pub attachment_files: Arc<AttachmentFiles>,
    /// Tracks open Views across connected clients.
    pub view_activity: Arc<ViewActivityTracker>,
    /// Passes clicks on notifications to the client that the user used last.
    pub clicks: Arc<ClickRouter>,
    /// The Harness profiles.
    pub profiles: ProfileSource,
    /// Cached model lists and effort levels per Harness profile.
    pub model_lists: Arc<ModelLists>,
    /// Answers the requests on Steady itself.
    pub diagnostics: Arc<Diagnostics>,
    /// The open connections, which hear of the database's commits.
    pub connections: OpenConnections,
    /// Says when a Harness has answered about a message that is to be taken back.
    pub withdrawals: Arc<Withdrawals>,
    /// Replaces this Steady when a client asks for it, or is newer.
    pub upgrader: Arc<Upgrader>,
    /// Coordinates requested clean shutdown (`steady stop [--all]`).
    pub shutdown: Arc<StopController>,
    /// A session ends once its client has been quiet for this long.
    pub dead_after: Duration,
}

/// Runs a server session on each connection it is given. Dropping it closes them all, and
/// waits until their sessions have ended.
pub struct Sessions {
    context: Context,
    /// The requests that go on without their sessions.
    begun: RequestThreads,
    threads: Mutex<Vec<JoinHandle<()>>>,
}

impl Sessions {
    /// Runs its sessions with `context`.
    pub fn new(context: Context) -> Self {
        Self {
            context,
            begun: RequestThreads::default(),
            threads: Mutex::default(),
        }
    }

    /// Starts a session on a connection from this Steady's own user.
    pub fn start(&self, stream: UnixStream) -> io::Result<()> {
        self.run(Socket::Unix(stream), None)
    }

    /// Starts a session on a connection to `/ws`, whose opening handshake is done, carrying the
    /// HTTP request's `Host` header if present.
    pub fn start_web_socket(&self, stream: TcpStream, host: Option<String>) -> io::Result<()> {
        self.run(Socket::Tcp(stream), host)
    }

    fn run(&self, socket: Socket, ws_host: Option<String>) -> io::Result<()> {
        let (listener, encoder, decoder) = match &socket {
            Socket::Unix(_) => (
                Listener::Local,
                Encoder::LengthPrefixed,
                Decoder::length_prefixed(),
            ),
            Socket::Tcp(_) => (
                Listener::WebSocket,
                Encoder::web_socket(),
                Decoder::web_socket(),
            ),
        };
        let context = &self.context;
        let config = ServerConfig {
            environment_id: context.database.environment_id(),
            build: context.build.clone(),
            capabilities: Capabilities::new(),
            listener,
            snapshot_chunk_bytes: DEFAULT_SNAPSHOT_CHUNK_BYTES,
            outbound_queue_bytes: DEFAULT_OUTBOUND_QUEUE_BYTES,
        };
        let nonce = random::nonce()?;
        let clock = Arc::clone(&context.clock);
        let database = Arc::clone(&context.database);
        let devices = Arc::clone(&context.devices);
        let requests = Arc::clone(&context.requests);
        let settings = Arc::clone(&context.settings);
        let projects = context.projects.clone();
        let terminals = Arc::clone(&context.terminals);
        let worktrees = Arc::clone(&context.worktrees);
        let cleaner = Arc::clone(&context.cleaner);
        let files = Arc::clone(&context.attachment_files);
        let view_activity = Arc::clone(&context.view_activity);
        let begun = self.begun.clone();
        let withdrawals = Arc::clone(&context.withdrawals);
        let profiles = context.profiles.clone();
        let model_lists = Arc::clone(&context.model_lists);
        let diagnostics = Arc::clone(&context.diagnostics);
        let build = context.build.clone();
        let upgrader = Arc::clone(&context.upgrader);
        let shutdown = Arc::clone(&context.shutdown);
        let socket = Arc::new(socket);
        let (inputs, inbox) = mpsc::channel();
        // Registered before the session reads any log or the index, so it hears of every later
        // change.
        let answers = inputs.clone();
        let registered = context
            .connections
            .register(inputs.clone(), Arc::clone(&socket));
        let connection_id = ConnectionId(registered.id);
        let mut clicks = Clicks {
            router: Arc::clone(&context.clicks),
            inputs: inputs.clone(),
            is_local: matches!(*socket, Socket::Unix(_)),
            connection_id,
            client: None,
        };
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
                let (socket, inputs) = (Arc::clone(&socket), inputs.clone());
                let activity = Arc::clone(&activity);
                move || write_batches(&socket, &to_write, &inputs, &activity)
            })?;
        thread::Builder::new()
            .name("steady-reader".to_owned())
            .spawn({
                let socket = Arc::clone(&socket);
                move || read_frames(&socket, decoder, &inputs, &resumed, &activity)
            })?;
        let session = thread::Builder::new()
            .name("steady-session".to_owned())
            .spawn(move || {
                let failure = StorageFailure::default();
                let core = SteadyCore {
                    database,
                    devices,
                    clock: Arc::clone(&clock),
                    requests,
                    settings,
                    projects,
                    terminals,
                    worktrees,
                    cleaner,
                    attachment_files: files,
                    view_activity,
                    connection_id,
                    view_sink,
                    begun: BegunRequests::new(begun, move |id, outcome| {
                        // It fails only when the session has ended.
                        let _ = answers.send(Input::Answered(id, outcome));
                    }),
                    withdrawals,
                    profiles,
                    model_lists,
                    diagnostics,
                    failure: failure.clone(),
                    build,
                    upgrader,
                    shutdown,
                    socket: Arc::clone(&socket),
                    ws_host,
                };
                let session = ServerSession::new(config, nonce, core);
                let ended = run_session(
                    session,
                    encoder,
                    &failure,
                    &clock,
                    &inbox,
                    &peer,
                    &mut clicks,
                );
                // One that came too late for this client is for the next.
                clicks.client = None;
                for input in inbox.try_iter() {
                    if let Input::NotificationClicked(click) = input {
                        clicks.give_back(click, clock());
                    }
                }
                registered.socket.finish();
                drop(registered);
                match ended {
                    Ok(()) => tracing::debug!("connection closed"),
                    Err(error) => tracing::debug!(%error, "connection lost"),
                }
            })?;
        let mut threads = self.threads.lock().unwrap_or_else(PoisonError::into_inner);
        threads.retain(|thread| !thread.is_finished());
        threads.push(session);
        Ok(())
    }
}

impl Drop for Sessions {
    fn drop(&mut self) {
        self.context.connections.close_all();
        // Only once no client can take the outcome of a clone, or of a Worktree, that is cut short
        // for its answer.
        self.context.projects.clones.stop();
        self.context.cleaner.stop();
        self.context.withdrawals.stop();
        let threads = self.threads.get_mut();
        for thread in threads.unwrap_or_else(PoisonError::into_inner).drain(..) {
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
    /// It waits to be told to go on: at first, and after it hands over what came.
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

/// A session's part in taking clicks on notifications.
struct Clicks {
    router: Arc<ClickRouter>,
    inputs: Sender<Input>,
    /// Whether the client is on this machine, where the click is made.
    is_local: bool,
    connection_id: ConnectionId,
    /// While the client can be passed clicks.
    client: Option<ConnectedClient>,
}

impl Clicks {
    /// The client's session has opened, and it takes clicks from here on.
    fn connect(&mut self, now: Timestamp) {
        if !self.is_local {
            return;
        }
        let inputs = self.inputs.clone();
        let deliver = move |click: &NotificationClicked| {
            inputs
                .send(Input::NotificationClicked(click.clone()))
                .is_ok()
        };
        self.client = Some(self.router.connected(self.connection_id, deliver, now));
    }

    /// Passes a click on to another client, because this one is leaving.
    fn give_back(&mut self, click: NotificationClicked, now: Timestamp) {
        self.client = None;
        self.router.clicked(click, now);
    }
}

/// Feeds the session until the connection ends, and hands what it asks to send to the writer, in
/// order. It never waits for the client.
fn run_session(
    mut session: ServerSession<SteadyCore>,
    mut encoder: Encoder,
    failure: &StorageFailure,
    clock: &Clock,
    inbox: &Receiver<Input>,
    peer: &Peer,
    clicks: &mut Clicks,
) -> io::Result<()> {
    let mut writing = false;
    // The reader starts only once the `server_hello`, which goes first, is written. The client's
    // `hello` can upgrade Steady, which ends this process and whatever it hasn't written.
    let mut reader = Reader::Held;
    let mut greeted = false;
    // How the connection ends, once everything before that is written.
    let mut end = None;
    // What the WebSocket itself has to answer. The reader waits until it goes out, so a client
    // that pings and never reads can't make it grow.
    let mut reply = Vec::new();
    let started = Instant::now();
    let mut has_opened = false;
    loop {
        if !has_opened && session.is_open() {
            has_opened = true;
            if session.takes_notification_clicks() {
                clicks.connect(clock());
            }
        }
        if !writing {
            let mut batch = mem::take(&mut reply);
            if end.is_none() {
                end = fill(&mut batch, &mut session, &mut encoder);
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
        if reader == Reader::Held && greeted && session.accepts_frames() && reply.is_empty() {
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
            // Until the handshake is done, the client can be anyone, and mustn't stay for as long
            // as it likes by sending something else.
            _ if !has_opened => started,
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
            Input::Reply(bytes) => {
                reader = Reader::Held;
                // Nothing may follow a goodbye.
                if end.is_none() {
                    reply = bytes;
                }
            }
            Input::NotificationClicked(click) if reader == Reader::Done || end.is_some() => {
                clicks.give_back(click, clock());
            }
            Input::NotificationClicked(click) => session.notification_clicked(click),
            Input::DeviceRevoked(device_id) => session.device_revoked(device_id),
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
            Input::Close(reason) => {
                reader = Reader::Done;
                if end.is_none() {
                    session.close_with_reason(reason);
                }
            }
            Input::Closed => reader = Reader::Done,
            Input::ClosedWebSocket(bytes) => {
                reader = Reader::Done;
                if end.is_none() {
                    reply.extend(bytes);
                    end = Some(Ok(()));
                }
            }
            Input::Written(written) => {
                written?;
                writing = false;
                greeted = true;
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
fn fill(
    batch: &mut Vec<u8>,
    session: &mut ServerSession<SteadyCore>,
    encoder: &mut Encoder,
) -> Option<io::Result<()>> {
    while batch.len() < BATCH_LEN {
        let frame = match session.poll_output()? {
            Output::Send(frame) => frame,
            Output::Close => {
                batch.extend(encoder.close());
                return Some(Ok(()));
            }
        };
        let error = match encoder.encode(&frame) {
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
        batch.extend(encoder.encode(&reason).unwrap_or_default());
        batch.extend(encoder.close());
        return Some(Err(io::Error::new(io::ErrorKind::InvalidData, error)));
    }
    None
}

/// Writes each batch, and tells the session once it is written, until one fails or the session
/// ends.
fn write_batches(
    mut socket: &Socket,
    batches: &Receiver<Vec<u8>>,
    inputs: &Sender<Input>,
    activity: &Activity,
) {
    for batch in batches {
        // In pieces, so that a client that takes a large frame slowly doesn't look dead.
        let written = batch.chunks(BATCH_LEN).try_for_each(|piece| {
            socket.write_all(piece)?;
            *activity.taken() = Instant::now();
            Ok(())
        });
        let failed = written.is_err();
        if inputs.send(Input::Written(written)).is_err() || failed {
            return;
        }
    }
}

/// Reads frames until the connection closes, and hands them to the session one at a time. Before
/// it first reads, and after each frame, it waits until it may `resume`, so a client that sends
/// faster than it is answered waits.
fn read_frames(
    mut socket: &Socket,
    mut decoder: Decoder,
    inputs: &Sender<Input>,
    resume: &Receiver<()>,
    activity: &Activity,
) {
    let mut buf = vec![0; 64 * 1024];
    if resume.recv().is_err() {
        return;
    }
    loop {
        let read = match socket.read(&mut buf) {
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
            let input = match decoder.next() {
                Ok(Some(Received::Frame(frame))) => Input::Frame(frame),
                Ok(Some(Received::Reply(bytes))) => Input::Reply(bytes),
                Ok(None) => break,
                Err(end) => {
                    let _ = inputs.send(match end {
                        End::Broken(error) => Input::Broken(error),
                        End::Closed(bytes) => Input::ClosedWebSocket(bytes),
                    });
                    return;
                }
            };
            if inputs.send(input).is_err() || resume.recv().is_err() {
                return;
            }
        }
    }
}
