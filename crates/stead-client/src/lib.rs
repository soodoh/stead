//! The protocol client shared by `stead` and any later app. It never links Steady's internals (ADR 0014).
//!
//! A [`Client`] keeps one Steady connection up on its own. It wraps the sans-IO
//! [`ClientSession`] with a transport and a
//! background thread: it connects, reconnects with backoff whenever the connection drops,
//! and on each new connection resubscribes from every subscription's last committed cursor
//! and re-sends every unanswered request. A mutating request keeps its `client_request_id`,
//! so Steady applies it once however many times it is sent.
//!
//! A connection can die without anything saying so, such as when the network goes away. So the
//! client keeps each one [alive](stead_protocol::keepalive): it pings when it is otherwise
//! quiet, and drops a connection that brings nothing for too long.
//!
//! The app talks to it through a small interface: [`Client::request`],
//! [`Client::subscribe_thread_log`], [`Client::subscribe_thread_log_tail`],
//! [`Client::load_older`], [`Client::subscribe_environment_index`],
//! [`Client::attach_terminal`], [`Client::resize_terminal`] and [`Client::unsubscribe`] go out
//! now or on the next connection, [`Client::terminal_input`] goes out now or never, and
//! everything that happens comes back as [`ClientEvent`]s on [`Client::events`].
//!
//! The client keeps what each Thread log and Environment index subscription has received in
//! memory, up to date with Steady: [`Client::thread_log`] reads a Thread log's items, and
//! [`Client::environment_index`] the Environment index's records.
//!
//! [`Client::connect`] reaches the local Steady through its Unix socket, at
//! [`local_socket_path`], [`Client::connect_ssh`] a remote one over SSH, and
//! [`Client::connect_websocket`] one over the network.
//! [`Client::with_dialer`] takes any other transport, such as the in-memory one the conformance
//! fixtures use.
#![deny(missing_docs)]

mod device_key;
mod socket;
mod ssh;
mod uuid;
mod websocket;

use std::io::{self, Read, Write};
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex, MutexGuard};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use stead_protocol::UuidV7;
use stead_protocol::client::{ClientSession, Output};
use stead_protocol::codec::{Frame, ProtocolError, length_prefixed};
use stead_protocol::environment_index::IndexRecords;
use stead_protocol::keepalive;
use stead_protocol::request::RequestBody;
use stead_protocol::stream::{Cursor, SubscriptionId};
use stead_protocol::terminal::{TerminalId, TerminalSize};
use stead_protocol::thread_log::{Items, ThreadId};

pub use device_key::{DeviceKeyStore, FileDeviceKeyStore, InMemoryDeviceKeyStore, device_key_path};
pub use socket::local_socket_path;
pub use ssh::SshRoute;
pub use stead_protocol::client::{ClientAuth, ClientConfig, ClientEvent, RequestId};
pub use stead_protocol::handshake::{DeviceSigner, Ed25519SigningKey};
pub use websocket::WebSocketRoute;

/// One open transport to Steady: a byte stream that carries frames, length-prefixed or in a
/// WebSocket's messages.
pub struct Connection {
    reader: Box<dyn Read + Send>,
    writer: Box<dyn Write + Send>,
    encode: Encode,
    decoder: Box<dyn Decode>,
    shutdown: Box<dyn FnMut() + Send>,
    why_final: WhyFinal,
    keepalive: Keepalive,
}

impl Connection {
    /// A transport of length-prefixed frames, from its two halves. `shutdown` must make a blocked
    /// read of `reader` and a blocked write to `writer` return, with end of file or an error; the
    /// client calls it when it closes the connection, or finds it dead.
    pub fn new(
        reader: impl Read + Send + 'static,
        writer: impl Write + Send + 'static,
        shutdown: impl FnMut() + Send + 'static,
    ) -> Self {
        Self {
            reader: Box::new(reader),
            writer: Box::new(writer),
            encode: Box::new(length_prefixed::encode),
            decoder: Box::new(length_prefixed::Decoder::new()),
            shutdown: Box::new(shutdown),
            why_final: Box::new(|_| None),
            keepalive: Keepalive::default(),
        }
    }

    /// The same transport with other times for its keepalive.
    #[must_use]
    pub fn with_keepalive(self, keepalive: Keepalive) -> Self {
        Self { keepalive, ..self }
    }

    /// A transport over a connected Unix socket.
    pub fn unix(stream: UnixStream) -> io::Result<Self> {
        let reader = stream.try_clone()?;
        let closer = stream.try_clone()?;
        Ok(Self::new(reader, stream, move || {
            // It fails only when the socket is already shut down or gone.
            let _ = closer.shutdown(std::net::Shutdown::Both);
        }))
    }
}

/// Turns a frame into the bytes that carry it.
type Encode = Box<dyn FnMut(&Frame) -> Result<Vec<u8>, ProtocolError> + Send>;

/// Gets frames out of the bytes that arrive, however the reads split or join them.
trait Decode: Send {
    /// Takes the bytes of one read.
    fn push(&mut self, bytes: &[u8]);

    /// The next whole frame, or `None` when that takes more bytes.
    fn next_frame(&mut self) -> Result<Option<Frame>, End>;

    /// Bytes that the framing itself has to send because of what has arrived.
    fn take_reply(&mut self) -> Vec<u8> {
        Vec::new()
    }
}

/// Why no more frames come out of a connection that still brings bytes.
enum End {
    /// The server broke the protocol.
    Broken(ProtocolError),
    /// The server closed the connection, or broke the framing in a way that has no answer.
    Closed,
}

impl Decode for length_prefixed::Decoder {
    fn push(&mut self, bytes: &[u8]) {
        self.push(bytes);
    }

    fn next_frame(&mut self) -> Result<Option<Frame>, End> {
        self.next_frame().map_err(End::Broken)
    }
}

/// Says why Steady can't be reached however often the client tries, in words for the user, or
/// `None` if another connection might work. The reader calls it when the connection has ended, or
/// when what arrived first isn't a frame. It takes what arrived before the first frame.
type WhyFinal = Box<dyn FnOnce(&[u8]) -> Option<String> + Send>;

/// When the client [pings](stead_protocol::keepalive) over a connection, and when it takes the
/// connection for dead.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Keepalive {
    /// How long the client sends nothing before it pings.
    pub ping_after: Duration,
    /// How long nothing arrives before the client drops the connection. It must be longer than
    /// `ping_after` and the time an answer takes.
    pub dead_after: Duration,
}

impl Default for Keepalive {
    /// The protocol's own times, [`PING_AFTER`](keepalive::PING_AFTER) and
    /// [`DEAD_AFTER`](keepalive::DEAD_AFTER).
    fn default() -> Self {
        Self {
            ping_after: keepalive::PING_AFTER,
            dead_after: keepalive::DEAD_AFTER,
        }
    }
}

/// How long the client waits between attempts to connect: `initial` after the first
/// drop or failed attempt, doubling after each further failure up to `max`, and back to
/// `initial` once a connection is welcomed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Backoff {
    /// The first wait.
    pub initial: Duration,
    /// The longest wait.
    pub max: Duration,
}

impl Default for Backoff {
    /// 100 ms, doubling up to 5 s.
    fn default() -> Self {
        Self {
            initial: Duration::from_millis(100),
            max: Duration::from_secs(5),
        }
    }
}

/// The waits a [`Backoff`] gives, one per drop or failed attempt.
#[derive(Debug)]
struct Retry {
    backoff: Backoff,
    next: Duration,
}

impl Retry {
    fn new(backoff: Backoff) -> Self {
        Self {
            backoff,
            next: backoff.initial,
        }
    }

    /// The wait before the next attempt, after a drop or a failed attempt.
    fn next_wait(&mut self) -> Duration {
        let wait = self.next;
        self.next = (self.next * 2).min(self.backoff.max);
        wait
    }

    /// A connection was welcomed, so the next drop waits only `initial` again.
    fn reset(&mut self) {
        self.next = self.backoff.initial;
    }
}

/// How long a dropped client may take to send what it has queued, before it closes the connection
/// all the same.
const CLOSE_GRACE: Duration = Duration::from_secs(1);

/// A client that keeps one Steady connection up, and gives the app one stream of
/// [`ClientEvent`]s. Dropping it closes the connection, after what is queued for it has gone out
/// or a short grace period has passed.
pub struct Client {
    shared: Arc<Shared>,
    events: Receiver<ClientEvent>,
    worker: Option<JoinHandle<()>>,
    /// Disconnects when the background thread ends.
    ended: Receiver<()>,
}

/// What the app's calls and the background thread share.
struct Shared {
    session: Mutex<ClientSession>,
    inputs: Sender<Input>,
    /// Closes the open connection, for a drop that the background thread is too blocked to hear of.
    shutdown: Mutex<Option<Shutdown>>,
}

/// What wakes the background thread.
enum Input {
    /// The app changed the session, which may have something to send.
    Wake,
    /// A frame arrived on the connection of this generation.
    Frame(u64, Frame),
    /// The framing has these bytes to send on the connection of this generation.
    Reply(u64, Vec<u8>),
    /// The server broke the protocol on the connection of this generation.
    Broken(u64, ProtocolError),
    /// The connection of this generation dropped.
    Lost(u64),
    /// The connection of this generation dropped, and for this reason another would too.
    Unreachable(u64, String),
    /// The client was dropped.
    Stop,
}

impl Client {
    /// A client of the local Steady, through its Unix socket at [`local_socket_path`].
    pub fn connect(config: ClientConfig) -> Self {
        Self::connect_unix(config, local_socket_path())
    }

    /// A client of the Steady listening on the Unix socket at `path`.
    pub fn connect_unix(config: ClientConfig, path: PathBuf) -> Self {
        Self::with_dialer(config, Backoff::default(), move || {
            Connection::unix(UnixStream::connect(&path)?)
        })
    }

    /// A client of the remote Steady that `route` leads to over SSH.
    pub fn connect_ssh(config: ClientConfig, route: SshRoute) -> Self {
        let build = config.build.clone();
        Self::with_dialer(config, Backoff::default(), move || route.connect(&build))
    }

    /// A client of the Steady that `route` leads to over a WebSocket.
    pub fn connect_websocket(config: ClientConfig, route: WebSocketRoute) -> Self {
        Self::with_dialer(config, Backoff::default(), move || Ok(route.connect()))
    }

    /// A client that opens each connection with `dial`, and waits between attempts as
    /// `backoff` says. It starts connecting at once.
    pub fn with_dialer(
        config: ClientConfig,
        backoff: Backoff,
        dial: impl FnMut() -> io::Result<Connection> + Send + 'static,
    ) -> Self {
        let (inputs, inbox) = mpsc::channel();
        let (events_tx, events) = mpsc::channel();
        let shared = Arc::new(Shared {
            session: Mutex::new(ClientSession::new(config)),
            inputs,
            shutdown: Mutex::new(None),
        });
        let (running, ended) = mpsc::channel();
        let worker = Worker {
            shared: Arc::clone(&shared),
            inbox,
            events: events_tx,
            dial: Box::new(dial),
            retry: Retry::new(backoff),
            next_dial: Instant::now(),
            generation: 0,
            live: None,
        };
        let worker = thread::Builder::new()
            .name("stead-client".to_owned())
            .spawn(move || {
                // Dropped when the thread ends, which `ended` tells of.
                let _running: Sender<()> = running;
                worker.run();
            })
            .expect("the OS can start a thread");
        Self {
            shared,
            events,
            worker: Some(worker),
            ended,
        }
    }

    /// Sends `body`, now or on the next connection, and re-sends it on each new connection
    /// until it is answered with a [`ClientEvent::Response`]. A mutating request gets a
    /// fresh `client_request_id`, which it keeps on every re-send.
    pub fn request(&self, body: RequestBody) -> RequestId {
        let client_request_id = body.mutates().then(uuid::new_v7);
        self.request_with_client_request_id(body, client_request_id)
    }

    /// Like [`request`](Self::request), with the `client_request_id` the caller chose,
    /// such as one it kept from before a restart so that Steady still applies the request
    /// once. A mutating request without one is refused by Steady.
    pub fn request_with_client_request_id(
        &self,
        body: RequestBody,
        client_request_id: Option<UuidV7>,
    ) -> RequestId {
        self.with_session(|session| session.request(body, client_request_id))
    }

    /// Subscribes to the log of `thread_id`, resuming from `cursor` if the caller has one
    /// and starting with a snapshot otherwise. The subscription survives reconnects: each
    /// new connection resumes it from its last committed cursor.
    pub fn subscribe_thread_log(
        &self,
        thread_id: ThreadId,
        cursor: Option<Cursor>,
    ) -> SubscriptionId {
        self.with_session(|session| session.subscribe_thread_log(thread_id, cursor))
    }

    /// Subscribes to a tail window of the log of `thread_id`: the snapshot holds only the last
    /// `tail` items, so that a long Thread opens quickly, and [`load_older`](Self::load_older)
    /// gets the ones before them. The subscription survives reconnects like any other, and keeps
    /// the older items it has loaded, unless Steady has to send a new snapshot.
    pub fn subscribe_thread_log_tail(&self, thread_id: ThreadId, tail: u32) -> SubscriptionId {
        self.with_session(|session| session.subscribe_thread_log_tail(thread_id, tail))
    }

    /// Loads up to `limit` items from before the oldest that a Thread log subscription holds,
    /// now or on the next connection. [`ClientEvent::ThreadLogPage`] reports them once the
    /// subscription holds them, and [`ClientEvent::ThreadLogPageFailed`] that Steady refused. A
    /// [`ClientEvent::ThreadLogSnapshot`] that comes first ends the load instead, and one that
    /// Steady still has to send can make it refuse the load just before.
    ///
    /// It does nothing when the subscription holds no items yet or is already loading some.
    pub fn load_older(&self, subscription_id: SubscriptionId, limit: u32) {
        self.with_session(|session| session.load_older(subscription_id, limit));
    }

    /// Subscribes to the Environment index, starting with a snapshot. The subscription
    /// survives reconnects as a Thread log's does, and [`environment_index`] reads what it
    /// holds.
    ///
    /// [`environment_index`]: Self::environment_index
    pub fn subscribe_environment_index(&self) -> SubscriptionId {
        self.with_session(ClientSession::subscribe_environment_index)
    }

    /// Attaches a View of `size` to a Terminal. [`ClientEvent::TerminalAttached`] brings its
    /// snapshot, then [`ClientEvent::TerminalOutput`] its live output. The View survives
    /// reconnects: each new connection attaches it again, with a fresh snapshot.
    pub fn attach_terminal(&self, terminal_id: TerminalId, size: TerminalSize) -> SubscriptionId {
        self.with_session(|session| session.attach_terminal(terminal_id, size))
    }

    /// Sends input to an attached Terminal, at most once. Without an open connection it is
    /// dropped, so keys pressed while Steady is away don't reach the program later.
    pub fn terminal_input(&self, subscription_id: SubscriptionId, bytes: &[u8]) {
        self.with_session(|session| session.terminal_input(subscription_id, bytes));
    }

    /// Changes the size of a View attached to a Terminal, now or when the next connection
    /// attaches it. When that changes the Terminal's own size,
    /// [`ClientEvent::TerminalResync`] follows.
    pub fn resize_terminal(&self, subscription_id: SubscriptionId, size: TerminalSize) {
        self.with_session(|session| session.resize_terminal(subscription_id, size));
    }

    /// Ends a subscription. For a Terminal's, that detaches the View, and the Terminal keeps
    /// running.
    pub fn unsubscribe(&self, subscription_id: SubscriptionId) {
        self.with_session(|session| session.unsubscribe(subscription_id));
    }

    /// A copy of the items a Thread log subscription holds and the cursor committed with
    /// them, or `None` when no such subscription is open.
    pub fn thread_log(&self, subscription_id: SubscriptionId) -> Option<(Option<Cursor>, Items)> {
        let session = lock(&self.shared.session);
        let (cursor, items) = session.thread_log(subscription_id)?;
        Some((cursor, items.clone()))
    }

    /// A copy of the records an Environment index subscription holds and the cursor committed
    /// with them, or `None` when no such subscription is open. There are no records, and no
    /// cursor, until the first snapshot. The records stay while the client reconnects.
    pub fn environment_index(
        &self,
        subscription_id: SubscriptionId,
    ) -> Option<(Option<Cursor>, IndexRecords)> {
        let session = lock(&self.shared.session);
        let (cursor, records) = session.environment_index(subscription_id)?;
        Some((cursor, records.clone()))
    }

    /// The client's one stream of state events, in the order they happened.
    pub fn events(&self) -> &Receiver<ClientEvent> {
        &self.events
    }

    fn with_session<T>(&self, call: impl FnOnce(&mut ClientSession) -> T) -> T {
        let result = call(&mut lock(&self.shared.session));
        // It fails only once the background thread has stopped, which happens only on drop.
        let _ = self.shared.inputs.send(Input::Wake);
        result
    }
}

impl Drop for Client {
    fn drop(&mut self) {
        let _ = self.shared.inputs.send(Input::Stop);
        // A server that takes no more data can block the thread in a write, where it hears nothing.
        if self.ended.recv_timeout(CLOSE_GRACE) == Err(RecvTimeoutError::Timeout) {
            let shutdown = lock(&self.shared.shutdown).clone();
            if let Some(shutdown) = shutdown {
                (lock(&shutdown))();
            }
        }
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    // A panic while holding the lock leaves what it guards no worse than any other state.
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// The connection the background thread has open.
struct Live {
    writer: Box<dyn Write + Send>,
    encode: Encode,
    shutdown: Shutdown,
    last_alive: LastAlive,
    ping_after: Duration,
    last_sent: Instant,
    /// Ends the connection's [`close_when_dead`] when it is dropped.
    _watched: Sender<()>,
}

/// How much of a frame the client writes at a time.
const PIECE_LEN: usize = 64 * 1024;

/// Closes a connection's transport.
type Shutdown = Arc<Mutex<Box<dyn FnMut() + Send>>>;

/// When a connection last showed that it isn't dead.
type LastAlive = Arc<Mutex<Instant>>;

impl Live {
    /// Writes one frame. Each piece of a long one that goes out shows that the connection is
    /// alive. The last doesn't, and so a ping doesn't: a dead connection takes that much too.
    fn write(&mut self, frame: &[u8]) -> io::Result<()> {
        let mut pieces = frame.chunks(PIECE_LEN).peekable();
        while let Some(piece) = pieces.next() {
            self.writer.write_all(piece)?;
            if pieces.peek().is_some() {
                *lock(&self.last_alive) = Instant::now();
            }
        }
        self.writer.flush()?;
        self.last_sent = Instant::now();
        Ok(())
    }

    /// Writes bytes that the framing has to send. They don't put off a ping, because Steady never
    /// hears of them.
    fn reply(&mut self, bytes: &[u8]) -> io::Result<()> {
        self.writer.write_all(bytes)?;
        self.writer.flush()
    }

    fn close(mut self) {
        let _ = self.writer.flush();
        (lock(&self.shutdown))();
    }
}

/// The background thread: it owns the transport, and feeds the session.
struct Worker {
    shared: Arc<Shared>,
    inbox: Receiver<Input>,
    events: Sender<ClientEvent>,
    dial: Box<dyn FnMut() -> io::Result<Connection> + Send>,
    retry: Retry,
    next_dial: Instant,
    /// The current connection's generation, so that input from an old one is ignored.
    generation: u64,
    live: Option<Live>,
}

impl Worker {
    fn run(mut self) {
        loop {
            if self.wants_connection() {
                self.try_dial();
            }
            // Not only when nothing arrives: the server hears nothing while the client only reads.
            if self.next_ping() == Some(Duration::ZERO) {
                lock(&self.shared.session).ping();
            }
            self.do_outputs();
            let next_dial = || {
                self.wants_connection()
                    .then(|| self.next_dial.saturating_duration_since(Instant::now()))
            };
            let input = match self.next_ping().or_else(next_dial) {
                Some(wait) => match self.inbox.recv_timeout(wait) {
                    Ok(input) => input,
                    Err(RecvTimeoutError::Timeout) => continue,
                    Err(RecvTimeoutError::Disconnected) => Input::Stop,
                },
                None => self.inbox.recv().unwrap_or(Input::Stop),
            };
            match input {
                Input::Wake => {}
                Input::Frame(generation, frame) if generation == self.generation => {
                    lock(&self.shared.session).handle_frame(frame);
                }
                Input::Reply(generation, bytes) if generation == self.generation => {
                    if let Some(live) = &mut self.live
                        && live.reply(&bytes).is_err()
                    {
                        self.lose_connection();
                    }
                }
                Input::Broken(generation, error) if generation == self.generation => {
                    if let Some(live) = &mut self.live {
                        let frame = Frame::Control(error.closing_frame());
                        if let Ok(bytes) = (live.encode)(&frame) {
                            let _ = live.writer.write_all(&bytes);
                        }
                    }
                    self.lose_connection();
                }
                Input::Lost(generation) if generation == self.generation => {
                    self.lose_connection();
                }
                Input::Unreachable(generation, reason) if generation == self.generation => {
                    self.close_connection();
                    lock(&self.shared.session).unreachable(reason);
                }
                Input::Frame(..)
                | Input::Reply(..)
                | Input::Broken(..)
                | Input::Lost(_)
                | Input::Unreachable(..) => {}
                Input::Stop => {
                    self.close_connection();
                    return;
                }
            }
        }
    }

    /// Whether the client has no connection and should get one: it does unless the server
    /// refused it or can't be reached.
    fn wants_connection(&self) -> bool {
        self.live.is_none() && !lock(&self.shared.session).is_stopped()
    }

    /// How long until a ping is due, or `None` while the connection isn't open.
    fn next_ping(&self) -> Option<Duration> {
        let live = self.live.as_ref()?;
        lock(&self.shared.session)
            .is_open()
            .then(|| live.ping_after.saturating_sub(live.last_sent.elapsed()))
    }

    fn try_dial(&mut self) {
        let now = Instant::now();
        if now < self.next_dial {
            return;
        }
        match (self.dial)() {
            Ok(connection) => {
                let generation = self.generation;
                let inputs = self.shared.inputs.clone();
                let (reader, decoder) = (connection.reader, connection.decoder);
                let why_final = connection.why_final;
                let last_alive: LastAlive = Arc::new(Mutex::new(Instant::now()));
                let heard = Arc::clone(&last_alive);
                thread::Builder::new()
                    .name("stead-client-reader".to_owned())
                    .spawn(move || {
                        read_frames(reader, decoder, why_final, generation, &inputs, &heard);
                    })
                    .expect("the OS can start a thread");
                let Keepalive {
                    ping_after,
                    dead_after,
                } = connection.keepalive;
                let shutdown: Shutdown = Arc::new(Mutex::new(connection.shutdown));
                let (watched, ended) = mpsc::channel();
                let (alive, to_shut_down) = (Arc::clone(&last_alive), Arc::clone(&shutdown));
                // Not on this thread, which a write to a dead connection can block.
                thread::Builder::new()
                    .name("stead-client-keepalive".to_owned())
                    .spawn(move || close_when_dead(&alive, dead_after, &ended, &to_shut_down))
                    .expect("the OS can start a thread");
                *lock(&self.shared.shutdown) = Some(Arc::clone(&shutdown));
                self.live = Some(Live {
                    writer: connection.writer,
                    encode: connection.encode,
                    shutdown,
                    last_alive,
                    ping_after,
                    last_sent: Instant::now(),
                    _watched: watched,
                });
                lock(&self.shared.session).connected();
            }
            Err(_) => self.next_dial = now + self.retry.next_wait(),
        }
    }

    /// Closes the connection, if one is open. Input its reader sends from here on, such as
    /// the end of file the close causes, belongs to an old generation and is ignored.
    fn close_connection(&mut self) {
        if let Some(live) = self.live.take() {
            live.close();
        }
        // Only now, because a drop may have to end a flush that blocks in `close`.
        *lock(&self.shared.shutdown) = None;
        self.generation += 1;
    }

    /// The connection is gone: tell the session, and dial again after the backoff.
    fn lose_connection(&mut self) {
        self.close_connection();
        lock(&self.shared.session).disconnected();
        self.next_dial = Instant::now() + self.retry.next_wait();
    }

    /// Does everything the session asks, in order: sends frames, closes, and passes events
    /// to the app.
    fn do_outputs(&mut self) {
        loop {
            let Some(output) = lock(&self.shared.session).poll_output() else {
                return;
            };
            match output {
                Output::Send(frame) => {
                    let Some(live) = &mut self.live else { continue };
                    // A frame over the 16 MiB limit can't be sent; Steady would refuse it.
                    let Ok(bytes) = (live.encode)(&frame) else {
                        continue;
                    };
                    if live.write(&bytes).is_err() {
                        self.lose_connection();
                    }
                }
                // The session closes only when the server refused it, so it won't reconnect.
                Output::Close => self.close_connection(),
                Output::Event(event) => {
                    if matches!(event, ClientEvent::Connected { .. }) {
                        self.retry.reset();
                    }
                    // The app may have stopped listening; the client carries on regardless.
                    let _ = self.events.send(event);
                }
            }
        }
    }
}

/// Shuts a connection down once it has shown no life for `dead_after`, which makes its reader
/// report the loss. It returns when the connection has `ended`.
fn close_when_dead(
    last_alive: &LastAlive,
    dead_after: Duration,
    ended: &Receiver<()>,
    shutdown: &Shutdown,
) {
    loop {
        let quiet_for = lock(last_alive).elapsed();
        if quiet_for >= dead_after {
            return (lock(shutdown))();
        }
        match ended.recv_timeout(dead_after - quiet_for) {
            Err(RecvTimeoutError::Timeout) => {}
            Ok(()) | Err(RecvTimeoutError::Disconnected) => return,
        }
    }
}

/// Reads frames from one connection until it drops, and hands them to the background
/// thread. It notes each time that anything arrives.
fn read_frames(
    mut reader: Box<dyn Read + Send>,
    mut decoder: Box<dyn Decode>,
    why_final: WhyFinal,
    generation: u64,
    inputs: &Sender<Input>,
    last_alive: &LastAlive,
) {
    let mut buf = vec![0; 64 * 1024];
    // What has arrived, until that makes a frame.
    let mut before_first_frame = Some(Vec::new());
    let end = loop {
        let read = match reader.read(&mut buf) {
            Ok(0) | Err(_) => break Input::Lost(generation),
            Ok(read) => read,
        };
        *lock(last_alive) = Instant::now();
        decoder.push(&buf[..read]);
        if let Some(bytes) = &mut before_first_frame {
            bytes.extend_from_slice(&buf[..read]);
        }
        let end = loop {
            match decoder.next_frame() {
                Ok(Some(frame)) => {
                    before_first_frame = None;
                    if inputs.send(Input::Frame(generation, frame)).is_err() {
                        return;
                    }
                }
                Ok(None) => break None,
                Err(End::Broken(error)) => break Some(Input::Broken(generation, error)),
                Err(End::Closed) => break Some(Input::Lost(generation)),
            }
        };
        let reply = decoder.take_reply();
        if !reply.is_empty() && inputs.send(Input::Reply(generation, reply)).is_err() {
            return;
        }
        if let Some(end) = end {
            break end;
        }
    };
    // A server that has spoken the protocol and then breaks it is there, so it can be tried again.
    let reason = match (&end, before_first_frame) {
        (Input::Broken(..), None) => None,
        (_, bytes) => why_final(&bytes.unwrap_or_default()),
    };
    let _ = inputs.send(match reason {
        Some(reason) => Input::Unreachable(generation, reason),
        None => end,
    });
}

#[cfg(test)]
mod tests {
    use super::{Backoff, Retry};
    use std::time::Duration;

    #[test]
    fn waits_double_up_to_the_max_and_reset_once_welcomed() {
        let mut retry = Retry::new(Backoff {
            initial: Duration::from_millis(100),
            max: Duration::from_millis(500),
        });
        let waits: Vec<u64> = (0..5)
            .map(|_| retry.next_wait().as_millis() as u64)
            .collect();
        assert_eq!(waits, [100, 200, 400, 500, 500]);
        retry.reset();
        assert_eq!(retry.next_wait(), Duration::from_millis(100));
    }
}
