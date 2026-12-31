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
//! [`local_socket_path`], [`Client::connect_ssh`] a remote one over SSH,
//! [`Client::connect_websocket`] one over the network, and [`Client::connect_environment`] a
//! remote [`Environment`] from `environments.toml` by trying its [`Route`]s in order with
//! failover and Environment id pinning.
//! [`Client::with_dialer`] and [`Client::with_routes`] take any other transport, such as the
//! in-memory one the conformance fixtures use.
#![deny(missing_docs)]

mod device_key;
mod environments;
mod socket;
mod ssh;
mod uuid;
mod websocket;

use std::ffi::OsString;
use std::io::{self, ErrorKind, Read, Write};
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
pub use environments::{
    Environment, EnvironmentConnectError, Environments, EnvironmentsError, Route, environments_path,
};
pub use socket::local_socket_path;
pub use ssh::SshRoute;
pub use stead_protocol::client::{ClientAuth, ClientConfig, ClientEvent, RequestId};
pub use stead_protocol::handshake::{DeviceSigner, Ed25519SigningKey};
pub use websocket::WebSocketRoute;

/// A fresh `client_request_id`, for [`Client::request_with_client_request_id`]. A caller that
/// sends one request again through another [`Client`] keeps it, so that Steady applies the
/// request once.
pub fn new_client_request_id() -> UuidV7 {
    uuid::new_v7()
}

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

/// How long one Route attempt has to complete the handshake when [`Client::connect_environment`]
/// has more than one Route to try before failing over to the next Route.
///
/// This is longer than one WebSocket address's 10 s TCP connect timeout (so dual-stack address
/// fallback still gets a turn) and much shorter than [`keepalive::DEAD_AFTER`] (45 s).
pub const DEFAULT_HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(15);

/// How long a dropped client may take to send what it has queued, before it closes the connection
/// all the same.
const CLOSE_GRACE: Duration = Duration::from_secs(1);

/// One Route that [`Client::with_routes`] can dial.
pub struct RouteDialer {
    label: String,
    auth: Option<ClientAuth>,
    dial: Box<dyn FnMut() -> io::Result<Connection> + Send>,
    observe: Box<dyn FnMut(&ClientEvent) + Send>,
}

impl RouteDialer {
    /// A Route named `label` (shown in failure reasons when multiple Routes fail) opened by
    /// `dial`. Uses the [`ClientConfig`]'s own [`ClientAuth`] unless
    /// [`with_auth`](Self::with_auth) overrides it.
    pub fn new(
        label: impl Into<String>,
        dial: impl FnMut() -> io::Result<Connection> + Send + 'static,
    ) -> Self {
        Self {
            label: label.into(),
            auth: None,
            dial: Box::new(dial),
            observe: Box::new(|_| {}),
        }
    }

    /// Calls `observe` with each event of this Route's connections, on the client's background
    /// thread, before the event reaches [`Client::events`] and before the next dial. A dialer that
    /// decides by what happened, such as why the last connection was closed, hears of it in time.
    #[must_use]
    pub fn with_observer(mut self, observe: impl FnMut(&ClientEvent) + Send + 'static) -> Self {
        self.observe = Box::new(observe);
        self
    }

    /// Overrides the [`ClientAuth`] sent in `hello` over this Route.
    #[must_use]
    pub fn with_auth(mut self, auth: ClientAuth) -> Self {
        self.auth = Some(auth);
        self
    }
}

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
    /// The app wants a connection tried now, not after the backoff.
    DialNow,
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

    /// A client of a remote [`Environment`], trying its [`Route`]s in order with failover and
    /// pinning [`Environment::environment_id`].
    ///
    /// SSH Routes authenticate with [`ClientAuth::Local`], and WebSocket Routes authenticate with
    /// [`ClientAuth::Device`] using [`Environment::device_id`] and `signer` (falling back to any
    /// signer carried by `config.auth`). A signer is required only when `environment` has a
    /// WebSocket Route.
    ///
    /// When `environment` has more than one Route, each handshake attempt is bounded by
    /// [`DEFAULT_HANDSHAKE_TIMEOUT`] so a hung Route fails over promptly.
    pub fn connect_environment(
        config: ClientConfig,
        environment: &Environment,
        signer: Option<Arc<dyn DeviceSigner>>,
    ) -> Result<Self, EnvironmentConnectError> {
        let handshake_timeout = (environment.routes.len() > 1).then_some(DEFAULT_HANDSHAKE_TIMEOUT);
        Self::connect_environment_with(
            config,
            environment,
            signer,
            Backoff::default(),
            handshake_timeout,
        )
    }

    /// Like [`connect_environment`](Self::connect_environment), with custom reconnect `backoff`
    /// and per-attempt `handshake_timeout`.
    pub fn connect_environment_with(
        config: ClientConfig,
        environment: &Environment,
        signer: Option<Arc<dyn DeviceSigner>>,
        backoff: Backoff,
        handshake_timeout: Option<Duration>,
    ) -> Result<Self, EnvironmentConnectError> {
        if environment.routes.is_empty() {
            return Err(EnvironmentConnectError::NoRoutes);
        }
        for route in &environment.routes {
            route
                .validate_config()
                .map_err(EnvironmentConnectError::InvalidRoute)?;
        }
        let has_websocket = environment
            .routes
            .iter()
            .any(|route| matches!(route, Route::WebSocket(_)));
        let device_auth = if has_websocket {
            let device_id = environment
                .device_id
                .ok_or(EnvironmentConnectError::MissingDeviceId)?;
            let signer = signer
                .or_else(|| match &config.auth {
                    ClientAuth::Device { signer, .. } | ClientAuth::Pair { signer, .. } => {
                        Some(Arc::clone(signer))
                    }
                    ClientAuth::Local => None,
                })
                .ok_or(EnvironmentConnectError::MissingDeviceSigner)?;
            Some((device_id, signer))
        } else {
            None
        };

        let build = config.build.clone();
        let mut dialers = Vec::with_capacity(environment.routes.len());
        for route in &environment.routes {
            let label = route.label();
            let dialer = match route {
                Route::Ssh(ssh) => {
                    let ssh = ssh.clone();
                    let build = build.clone();
                    RouteDialer::new(label, move || ssh.connect(&build))
                        .with_auth(ClientAuth::Local)
                }
                Route::WebSocket(ws) => {
                    let ws = ws.clone();
                    let (device_id, signer) = device_auth
                        .as_ref()
                        .expect("validated above for WebSocket Routes");
                    RouteDialer::new(label, move || Ok(ws.connect())).with_auth(
                        ClientAuth::Device {
                            device_id: *device_id,
                            signer: Arc::clone(signer),
                        },
                    )
                }
            };
            dialers.push(dialer);
        }
        let config = config.with_pinned_environment_id(environment.environment_id);
        Ok(Self::with_routes(
            config,
            backoff,
            handshake_timeout,
            dialers,
        ))
    }

    /// A client that opens each connection with `dial`, and waits between attempts as
    /// `backoff` says. It starts connecting at once.
    pub fn with_dialer(
        config: ClientConfig,
        backoff: Backoff,
        dial: impl FnMut() -> io::Result<Connection> + Send + 'static,
    ) -> Self {
        Self::with_routes(config, backoff, None, vec![RouteDialer::new("", dial)])
    }

    /// A client that tries `routes` in order with failover, waiting between full passes as
    /// `backoff` says.
    ///
    /// When `handshake_timeout` is `Some`, a Route attempt that has not completed the handshake
    /// within that duration is closed and treated as a transient failure so failover moves on.
    ///
    /// # Panics
    ///
    /// Panics if `routes` is empty.
    pub fn with_routes(
        config: ClientConfig,
        backoff: Backoff,
        handshake_timeout: Option<Duration>,
        routes: Vec<RouteDialer>,
    ) -> Self {
        assert!(
            !routes.is_empty(),
            "Client::with_routes requires at least one Route"
        );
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
            routes: routes.into_iter().map(RouteState::new).collect(),
            current_route: 0,
            next_route: 0,
            retry: Retry::new(backoff),
            next_dial: Instant::now(),
            handshake_timeout,
            handshake_deadline: None,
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

    /// Tries to connect at once, rather than when the backoff says, and starts the backoff over.
    /// It does nothing while a connection is up.
    pub fn dial_now(&self) {
        // It fails only when the background thread is gone.
        let _ = self.shared.inputs.send(Input::DialNow);
    }

    /// Sends `body`, now or on the next connection, and re-sends it on each new connection
    /// until it is answered with a [`ClientEvent::Response`], except connection-scoped
    /// `view_activity` and `view_close` requests, which are dropped while disconnected and
    /// forgotten on disconnect (callers send them fresh after reconnect). A mutating request gets
    /// a fresh `client_request_id`, which it keeps on every re-send.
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

/// Resolves an XDG-placed file (`$STEAD_HOME/<subdir>/<file>`, `$<xdg_var>/stead/<file>`, or
/// `$HOME/<home_rel>/stead/<file>`). A variable that is set but empty counts as unset.
pub(crate) fn xdg_file_path(
    var: impl Fn(&str) -> Option<OsString>,
    stead_home_subdir: &str,
    xdg_var: &str,
    home_rel: &str,
    file_name: &str,
) -> io::Result<PathBuf> {
    let var = |name: &str| {
        var(name)
            .filter(|value| !value.is_empty())
            .map(PathBuf::from)
    };
    if let Some(stead_home) = var("STEAD_HOME") {
        return Ok(stead_home.join(stead_home_subdir).join(file_name));
    }
    if let Some(xdg_dir) = var(xdg_var) {
        return Ok(xdg_dir.join("stead").join(file_name));
    }
    if let Some(home) = var("HOME") {
        return Ok(home.join(home_rel).join("stead").join(file_name));
    }
    Err(io::Error::new(
        ErrorKind::NotFound,
        format!("neither {xdg_var} nor HOME is set"),
    ))
}

/// The connection the background thread has open.
struct Live {
    writer: Box<dyn Write + Send>,
    encode: Encode,
    shutdown: Shutdown,
    last_alive: LastAlive,
    ping_after: Duration,
    last_sent: Instant,
    /// When a write failed, after which nothing more is written. What the server sent before it
    /// went, such as why it closed, is still to be read.
    unwritable_since: Option<Instant>,
    /// Ends the connection's [`close_when_dead`] when it is dropped.
    _watched: Sender<()>,
}

/// How long a connection that can't be written to may take to bring what the server sent and then
/// end, before the client drops it all the same.
const UNWRITABLE_GRACE: Duration = Duration::from_secs(1);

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

/// One Route owned by [`Worker`] and whether a permanent failure has eliminated it.
struct RouteState {
    dialer: RouteDialer,
    final_failure: Option<String>,
}

impl RouteState {
    fn new(dialer: RouteDialer) -> Self {
        Self {
            dialer,
            final_failure: None,
        }
    }
}

/// The background thread: it owns the transport, and feeds the session.
struct Worker {
    shared: Arc<Shared>,
    inbox: Receiver<Input>,
    events: Sender<ClientEvent>,
    routes: Vec<RouteState>,
    /// Index of the Route currently being attempted or open.
    current_route: usize,
    /// Index where the next attempt in the current failover pass starts.
    next_route: usize,
    retry: Retry,
    next_dial: Instant,
    handshake_timeout: Option<Duration>,
    handshake_deadline: Option<Instant>,
    /// The current connection's generation, so that input from an old one is ignored.
    generation: u64,
    live: Option<Live>,
}

impl Worker {
    fn run(mut self) {
        loop {
            // Drain session outputs from the previous input before checking timers or dialing, so
            // a frame that arrived right at `handshake_deadline` (such as `Welcome` or a
            // mismatched `ServerHello`) is always applied to the Route that received it.
            self.do_outputs();
            if self.next_handshake_timeout() == Some(Duration::ZERO)
                || self.next_unwritable_timeout() == Some(Duration::ZERO)
            {
                self.lose_connection();
            }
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
            let wait = self
                .next_unwritable_timeout()
                .or_else(|| self.next_ping())
                .or_else(|| self.next_handshake_timeout())
                .or_else(next_dial);
            let input = match wait {
                Some(wait) => match self.inbox.recv_timeout(wait) {
                    Ok(input) => input,
                    Err(RecvTimeoutError::Timeout) => continue,
                    Err(RecvTimeoutError::Disconnected) => Input::Stop,
                },
                None => self.inbox.recv().unwrap_or(Input::Stop),
            };
            match input {
                Input::Wake => {}
                Input::DialNow => {
                    self.next_dial = Instant::now();
                    self.retry.reset();
                }
                Input::Frame(generation, frame) if generation == self.generation => {
                    lock(&self.shared.session).handle_frame(frame);
                }
                Input::Reply(generation, bytes) if generation == self.generation => {
                    if let Some(live) = &mut self.live
                        && live.unwritable_since.is_none()
                        && live.reply(&bytes).is_err()
                    {
                        live.unwritable_since = Some(Instant::now());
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
                    self.fail_current_route_permanently(reason);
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
    /// refused it or no viable Route remains.
    fn wants_connection(&self) -> bool {
        self.live.is_none()
            && !lock(&self.shared.session).is_stopped()
            && self.first_viable_from(0).is_some()
    }

    /// The first Route at or after `start` that has not failed permanently.
    fn first_viable_from(&self, start: usize) -> Option<usize> {
        self.routes
            .iter()
            .enumerate()
            .skip(start)
            .find_map(|(index, route)| route.final_failure.is_none().then_some(index))
    }

    /// How long until a ping is due, or `None` while the connection isn't open.
    fn next_ping(&self) -> Option<Duration> {
        let live = self.live.as_ref()?;
        if live.unwritable_since.is_some() {
            return None;
        }
        lock(&self.shared.session)
            .is_open()
            .then(|| live.ping_after.saturating_sub(live.last_sent.elapsed()))
    }

    /// How long until a connection that can't be written to is dropped.
    fn next_unwritable_timeout(&self) -> Option<Duration> {
        let since = self.live.as_ref()?.unwritable_since?;
        Some(UNWRITABLE_GRACE.saturating_sub(since.elapsed()))
    }

    /// How long until the current handshake attempt times out, or `None` when not handshaking or
    /// when no handshake timeout is configured.
    fn next_handshake_timeout(&self) -> Option<Duration> {
        let deadline = self.handshake_deadline?;
        let open = lock(&self.shared.session).is_open();
        (self.live.is_some() && !open).then(|| deadline.saturating_duration_since(Instant::now()))
    }

    fn try_dial(&mut self) {
        let now = Instant::now();
        if now < self.next_dial {
            return;
        }
        let Some(route_index) = self
            .first_viable_from(self.next_route)
            .or_else(|| self.first_viable_from(0))
        else {
            return;
        };
        self.current_route = route_index;
        self.next_route = route_index + 1;
        let dial_result = (self.routes[route_index].dialer.dial)();
        match dial_result {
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
                    unwritable_since: None,
                    _watched: watched,
                });
                self.handshake_deadline = self
                    .handshake_timeout
                    .map(|timeout| Instant::now() + timeout);
                let auth = self.routes[route_index].dialer.auth.clone();
                let mut session = lock(&self.shared.session);
                match auth {
                    Some(auth) => session.connected_with_auth(auth),
                    None => session.connected(),
                }
            }
            Err(_) => self.advance_after_transient_failure(now),
        }
    }

    /// Advances failover after a transient failure before `welcome`: immediately tries the next
    /// viable Route in this pass, or waits backoff before starting a new pass from the first.
    fn advance_after_transient_failure(&mut self, now: Instant) {
        if let Some(next) = self.first_viable_from(self.next_route) {
            self.next_route = next;
            self.next_dial = now;
        } else if let Some(first) = self.first_viable_from(0) {
            self.next_route = first;
            self.next_dial = now + self.retry.next_wait();
        }
    }

    /// Closes the connection, if one is open. Input its reader sends from here on, such as
    /// the end of file the close causes, belongs to an old generation and is ignored.
    fn close_connection(&mut self) {
        self.handshake_deadline = None;
        if let Some(live) = self.live.take() {
            live.close();
        }
        // Only now, because a drop may have to end a flush that blocks in `close`.
        *lock(&self.shared.shutdown) = None;
        self.generation += 1;
    }

    /// The connection is gone: tell the session, and either fail over immediately (if it dropped
    /// before `welcome`) or start a fresh pass from the first viable Route after backoff.
    fn lose_connection(&mut self) {
        let was_open = lock(&self.shared.session).is_open();
        self.close_connection();
        lock(&self.shared.session).disconnected();
        let now = Instant::now();
        if was_open {
            self.next_route = self.first_viable_from(0).unwrap_or(0);
            self.next_dial = now + self.retry.next_wait();
        } else {
            self.advance_after_transient_failure(now);
        }
    }

    /// Eliminates the current Route permanently and moves on to the next viable Route, stopping
    /// the session with [`ClientEvent::Unreachable`] only once no viable Route remains.
    fn fail_current_route_permanently(&mut self, reason: String) {
        let was_open = lock(&self.shared.session).is_open();
        self.close_connection();
        lock(&self.shared.session).disconnected();
        self.routes[self.current_route].final_failure = Some(reason);
        if self.first_viable_from(0).is_none() {
            let combined = self.combined_failure_reason();
            lock(&self.shared.session).unreachable(combined);
            return;
        }
        let now = Instant::now();
        if was_open {
            self.next_route = self.first_viable_from(0).unwrap_or(0);
            self.next_dial = now;
        } else {
            self.advance_after_transient_failure(now);
        }
    }

    fn combined_failure_reason(&self) -> String {
        if let [only] = self.routes.as_slice() {
            return only
                .final_failure
                .clone()
                .unwrap_or_else(|| "no Route could reach the Environment".to_owned());
        }
        let mut out = String::from("no Route could reach the Environment:");
        for route in &self.routes {
            let Some(reason) = &route.final_failure else {
                continue;
            };
            out.push_str("\n- ");
            if !route.dialer.label.is_empty() {
                out.push_str(&route.dialer.label);
                out.push_str(": ");
            }
            let mut lines = reason.lines();
            if let Some(first) = lines.next() {
                out.push_str(first);
            }
            for line in lines {
                out.push_str("\n  ");
                out.push_str(line);
            }
        }
        out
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
                    if live.unwritable_since.is_some() {
                        continue;
                    }
                    // A frame over the 16 MiB limit can't be sent; Steady would refuse it.
                    let Ok(bytes) = (live.encode)(&frame) else {
                        continue;
                    };
                    if live.write(&bytes).is_err() {
                        live.unwritable_since = Some(Instant::now());
                    }
                }
                // The session closes when the server refused it, or when a pinned Environment id
                // didn't match.
                Output::Close => self.close_connection(),
                Output::EnvironmentMismatch { expected, actual } => {
                    let reason = if self.routes.len() == 1
                        && !self.routes[self.current_route].dialer.label.is_empty()
                    {
                        format!(
                            "{}: reached Environment {actual}, expected {expected}",
                            self.routes[self.current_route].dialer.label
                        )
                    } else {
                        format!("reached Environment {actual}, expected {expected}")
                    };
                    self.fail_current_route_permanently(reason);
                }
                Output::Event(event) => {
                    (self.routes[self.current_route].dialer.observe)(&event);
                    if matches!(event, ClientEvent::Connected { .. }) {
                        self.retry.reset();
                        self.handshake_deadline = None;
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
