//! A scripted fake Steady: `stead-protocol`'s server session over in-memory storage.
//!
//! A test seeds it, connects to it with [`FakeSteady::client`] (in memory) or through a Unix
//! socket ([`FakeSteady::listen`]), appends to Thread logs and changes Environment index
//! records while clients watch, and asserts on the [requests](FakeSteady::requests) it received.

use std::collections::{BTreeMap, HashMap};
use std::fs;
use std::io::{self, ErrorKind, Read, Write};
use std::net::Shutdown;
use std::os::unix::net::{UnixListener, UnixStream};
use std::panic::resume_unwind;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::thread::{self, JoinHandle};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde::Deserialize;
use serde_json::Value;
use stead_cli::build;
use stead_client::{Backoff, Client, ClientConfig, Connection, Keepalive};
use stead_protocol::codec::{Frame, MAX_FRAME_LEN, length_prefixed};
use stead_protocol::environment_index::{IndexChange, IndexRecord, IndexRecords};
use stead_protocol::handshake::{Build, Capabilities, ClientKind};
use stead_protocol::notification::{CLICKS_CAPABILITY, NotificationClicked};
use stead_protocol::pairing::PairingCode;
use stead_protocol::request::{
    ErrorCode, Outcome, Request, RequestBody, RequestError, ResponseBody,
};
use stead_protocol::server::{
    BuildMismatchDecision, BuildMismatchPolicy, DEFAULT_OUTBOUND_QUEUE_BYTES,
    DEFAULT_SNAPSHOT_CHUNK_BYTES, DedupeKey, DedupeStore, DeviceRegistry, EnvironmentIndexHead,
    EnvironmentIndexSnapshot, EnvironmentIndexSource, Listener, NewDevice, Output,
    PairingCodeStore, Principal, RecordedIndexChange, RecordedResponse, RegisteredDevice,
    RequestHandler, ServerConfig, ServerSession, StoredPairingCode, TerminalSnapshot,
    TerminalSource, TerminalViewId, ThreadLogHead, ThreadLogSnapshot, ThreadLogSource,
};
use stead_protocol::stream::{Cursor, Epoch};
use stead_protocol::terminal::{
    TERMINAL_RECORD_KIND, TerminalEndReason, TerminalId, TerminalRecord, TerminalSize,
    TerminalState as RecordState,
};
use stead_protocol::thread::{AccessLevel, Thread, ThreadState};
use stead_protocol::thread_log::{Entry, Items, ThreadId, fold};
use stead_protocol::{CloseReason, ControlFrame, Nonce, Timestamp, Ulid};

use super::PATIENCE;

pub const ENVIRONMENT_ID: &str = "01ARZ3NDEKTSV4RRFFQ69G5FAV";
/// The epoch of every Thread log and of the Environment index.
const EPOCH: &str = "01KCRT0000EP0CH00000000001";

type Responder = Box<dyn FnMut(&RequestBody, &IndexRecords) -> Option<Outcome> + Send>;

/// Lifecycle state of a scripted Terminal.
#[derive(Clone, Debug, PartialEq, Eq)]
enum TerminalState {
    Running(TerminalSnapshot),
    Ended(TerminalSnapshot),
    NotAttachable(RequestError),
}

impl TerminalState {
    fn snapshot(&self) -> Option<&TerminalSnapshot> {
        match self {
            Self::Running(snapshot) | Self::Ended(snapshot) => Some(snapshot),
            Self::NotAttachable(_) => None,
        }
    }

    fn snapshot_mut(&mut self) -> Option<&mut TerminalSnapshot> {
        match self {
            Self::Running(snapshot) | Self::Ended(snapshot) => Some(snapshot),
            Self::NotAttachable(_) => None,
        }
    }
}

/// One scripted Terminal held by the fake Steady.
struct ScriptedTerminal {
    state: TerminalState,
    /// Attached Views, keyed by `(connection_id, view_id)` because `TerminalViewId` is only
    /// unique within one session.
    views: Vec<(u64, TerminalViewId)>,
}

/// One binary input frame received on a Terminal stream.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RecordedTerminalInput {
    pub terminal_id: TerminalId,
    pub view: TerminalViewId,
    pub bytes: Vec<u8>,
}

/// One `terminal_resize` request handled for an attached Terminal View.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RecordedTerminalResize {
    pub terminal_id: TerminalId,
    pub view: TerminalViewId,
    pub size: TerminalSize,
}

/// Everything the fake Steady holds, shared by every connection.
#[derive(Default)]
struct Storage {
    thread_logs: HashMap<ThreadId, Vec<Entry>>,
    index: IndexRecords,
    /// Every change made to `index`, numbered from seq 1.
    index_changes: Vec<RecordedIndexChange>,
    responders: Vec<Responder>,
    recorded_responses: HashMap<DedupeKey, RecordedResponse>,
    requests: Vec<Request>,
    /// The requests in `requests` that the session has handled, with any snapshot sent.
    handled_requests: Vec<Request>,
    /// Raw JSON of every incoming request frame (`{ id, client_request_id?, body }`), keeping
    /// fields of request types this protocol build decodes as `RequestBody::Unsupported`.
    raw_requests: Vec<Value>,
    terminals: HashMap<TerminalId, ScriptedTerminal>,
    terminal_inputs: Vec<RecordedTerminalInput>,
    terminal_resizes: Vec<RecordedTerminalResize>,
    pending_click: Option<NotificationClicked>,
    hello_capabilities: Vec<Capabilities>,
    /// The build in every `hello`, in order.
    hello_builds: Vec<Build>,
    /// Whether the next `doctor` request finds it stopping on request instead.
    stops_at_doctor: bool,
    /// Connection ids whose `hello` advertised `CLICKS_CAPABILITY`.
    click_clients: Vec<u64>,
    /// The build that the next `steady_restart` restarts into.
    restart_into: Option<Build>,
    /// The build of the fake Steady since it restarted.
    restarted_into: Option<Build>,
}

/// One connection's handle to the shared storage as a server session's Steady core.
struct ConnCore {
    id: u64,
    storage: Arc<Mutex<Storage>>,
    terminal_recorded: Arc<Condvar>,
    ending: Ending,
}

/// How a connection is to end rather than say anything more, once it is to.
#[derive(Clone, Default)]
struct Ending {
    /// It drops, as it would when Steady replaces itself.
    dropped: Arc<AtomicBool>,
    /// It says that Steady stopped on request first.
    stopped: Arc<AtomicBool>,
}

impl ConnCore {
    fn lock(&self) -> MutexGuard<'_, Storage> {
        lock(&self.storage)
    }
}

impl Drop for ConnCore {
    fn drop(&mut self) {
        let mut storage = self.lock();
        for terminal in storage.terminals.values_mut() {
            terminal.views.retain(|(conn_id, _)| *conn_id != self.id);
        }
    }
}

impl BuildMismatchPolicy for ConnCore {
    fn local_build_mismatch(&mut self, _: &Build) -> BuildMismatchDecision {
        BuildMismatchDecision::Refuse
    }
}

impl DeviceRegistry for ConnCore {
    fn device(&mut self, _: Ulid) -> Option<RegisteredDevice> {
        None
    }
}

impl PairingCodeStore for ConnCore {
    fn pairing_code(&mut self, _: &PairingCode) -> Option<StoredPairingCode> {
        None
    }

    fn record_wrong_pairing_attempt(&mut self, _: &PairingCode) {}

    fn pair_device(&mut self, _: &PairingCode, _: NewDevice, _: Timestamp) -> Option<Ulid> {
        None
    }
}

impl DedupeStore for ConnCore {
    fn recorded_response(&mut self, key: &DedupeKey) -> Option<RecordedResponse> {
        self.lock().recorded_responses.get(key).cloned()
    }
}

impl RequestHandler for ConnCore {
    fn handle_request(
        &mut self,
        _: Principal,
        body: RequestBody,
        dedupe_key: Option<DedupeKey>,
        now: Timestamp,
    ) -> Outcome {
        let mut storage = self.lock();
        let storage = &mut *storage;
        if let Some(recorded) = dedupe_key.and_then(|key| storage.recorded_responses.get(&key)) {
            return recorded.outcome.clone();
        }
        // As a real Steady does, it records the answer and then replaces itself, so the client
        // hears it on its next connection.
        if let RequestBody::SteadyRestart { .. } = &body
            && let Some(key) = dedupe_key
            && let Some(build) = storage.restart_into.take()
        {
            let outcome = Outcome::Result(ResponseBody::SteadyRestarted);
            let recorded = RecordedResponse {
                recorded_at: now,
                outcome: outcome.clone(),
            };
            storage.recorded_responses.insert(key, recorded);
            storage.restarted_into = Some(build);
            self.ending.dropped.store(true, Ordering::Release);
            return outcome;
        }
        if body == RequestBody::Doctor && std::mem::take(&mut storage.stops_at_doctor) {
            self.ending.stopped.store(true, Ordering::Release);
            self.ending.dropped.store(true, Ordering::Release);
        }
        let refused = match &body {
            RequestBody::TerminalRestart { terminal_id } => {
                restart_refusal(&storage.index, terminal_id).map(Outcome::Error)
            }
            _ => None,
        };
        let outcome = refused
            .or_else(|| {
                let mut responders = storage.responders.iter_mut();
                responders.find_map(|respond| respond(&body, &storage.index))
            })
            .unwrap_or_else(|| {
                Outcome::Error(RequestError {
                    code: ErrorCode::UnknownRequest,
                    message: format!("the fake Steady has no response for {body:?}"),
                    details: None,
                })
            });
        if let Some(key) = dedupe_key {
            let recorded = RecordedResponse {
                recorded_at: now,
                outcome: outcome.clone(),
            };
            storage.recorded_responses.insert(key, recorded);
        }
        outcome
    }
}

/// Why real Steady would refuse to restart the Terminal that `index` holds, whatever a test
/// would answer. It checks what `Terminals::restart` (`crates/stead-daemon/src/terminals.rs`)
/// checks of a Terminal, in the same order.
fn restart_refusal(index: &IndexRecords, terminal_id: &TerminalId) -> Option<RequestError> {
    let record = index
        .get(TERMINAL_RECORD_KIND, terminal_id.as_str())
        .map(|value| {
            TerminalRecord::deserialize(value).expect("a `terminal` record is a TerminalRecord")
        });
    // Real Steady keeps no ephemeral Terminal where `restart` looks.
    let (code, message) = match record.filter(|record| !record.ephemeral) {
        None => (ErrorCode::UnknownTerminal, "there is no such Terminal"),
        Some(record) if !record.attachable => (
            ErrorCode::TerminalNotAttachable,
            "this Terminal's holder speaks an incompatible protocol version",
        ),
        Some(record) if record.state == RecordState::Running => {
            (ErrorCode::TerminalRunning, "the Terminal is still running")
        }
        Some(_) => return None,
    };
    Some(RequestError {
        code,
        message: message.to_owned(),
        details: None,
    })
}

impl TerminalSource for ConnCore {
    fn attach_terminal(
        &mut self,
        view: TerminalViewId,
        terminal_id: &TerminalId,
        _size: TerminalSize,
    ) -> Result<TerminalSnapshot, RequestError> {
        let mut storage = self.lock();
        let Some(terminal) = storage.terminals.get_mut(terminal_id) else {
            return Err(RequestError {
                code: ErrorCode::UnknownTerminal,
                message: "the fake Steady has no such Terminal".to_owned(),
                details: None,
            });
        };
        let snapshot = match &terminal.state {
            TerminalState::Running(snapshot) | TerminalState::Ended(snapshot) => snapshot.clone(),
            TerminalState::NotAttachable(error) => return Err(error.clone()),
        };
        terminal.views.push((self.id, view));
        Ok(snapshot)
    }

    fn resize_terminal_view(
        &mut self,
        view: TerminalViewId,
        terminal_id: &TerminalId,
        size: TerminalSize,
    ) {
        self.lock().terminal_resizes.push(RecordedTerminalResize {
            terminal_id: terminal_id.clone(),
            view,
            size,
        });
        self.terminal_recorded.notify_all();
    }

    fn terminal_input(&mut self, view: TerminalViewId, terminal_id: &TerminalId, bytes: Vec<u8>) {
        self.lock().terminal_inputs.push(RecordedTerminalInput {
            terminal_id: terminal_id.clone(),
            view,
            bytes,
        });
        self.terminal_recorded.notify_all();
    }

    fn resync_terminal_view(
        &mut self,
        view: TerminalViewId,
        renewed: TerminalViewId,
        terminal_id: &TerminalId,
    ) -> Option<TerminalSnapshot> {
        let mut storage = self.lock();
        let terminal = storage.terminals.get_mut(terminal_id)?;
        let at = terminal
            .views
            .iter()
            .position(|&(conn_id, it)| conn_id == self.id && it == view)?;
        let snapshot = terminal.state.snapshot()?.clone();
        terminal.views[at] = (self.id, renewed);
        Some(snapshot)
    }

    fn detach_terminal(&mut self, view: TerminalViewId, terminal_id: &TerminalId) {
        if let Some(terminal) = self.lock().terminals.get_mut(terminal_id) {
            terminal
                .views
                .retain(|&(conn_id, it)| !(conn_id == self.id && it == view));
        }
    }
}

impl ThreadLogSource for ConnCore {
    fn thread_log_head(&mut self, thread_id: &ThreadId) -> Option<ThreadLogHead> {
        let storage = self.lock();
        let entries = storage.thread_logs.get(thread_id)?;
        Some(ThreadLogHead {
            cursor: end_of(entries),
            retained_from_seq: 1,
        })
    }

    fn thread_log_entries_after(
        &mut self,
        thread_id: &ThreadId,
        cursor: &Cursor,
        limit: usize,
    ) -> Option<Vec<Entry>> {
        let storage = self.lock();
        let entries = storage.thread_logs.get(thread_id)?;
        let after = entries.iter().filter(|entry| entry.seq > cursor.seq);
        (cursor.epoch == epoch()).then(|| after.take(limit).cloned().collect())
    }

    fn thread_log_snapshot(&mut self, thread_id: &ThreadId) -> Option<ThreadLogSnapshot> {
        let storage = self.lock();
        let entries = storage.thread_logs.get(thread_id)?;
        Some(ThreadLogSnapshot {
            cursor: end_of(entries),
            items: entries.iter().fold(Items::new(), fold),
        })
    }

    fn thread_log_items_at(&mut self, thread_id: &ThreadId, cursor: &Cursor) -> Option<Items> {
        let storage = self.lock();
        let entries = storage.thread_logs.get(thread_id)?;
        let sent = entries.iter().filter(|entry| entry.seq <= cursor.seq);
        (cursor.epoch == epoch()).then(|| sent.fold(Items::new(), fold))
    }
}

impl EnvironmentIndexSource for ConnCore {
    fn environment_index_head(&mut self) -> Option<EnvironmentIndexHead> {
        Some(EnvironmentIndexHead {
            cursor: end_of_index(&self.lock().index_changes),
            retained_from_seq: 1,
        })
    }

    fn environment_index_changes_after(
        &mut self,
        cursor: &Cursor,
        limit: usize,
    ) -> Option<Vec<RecordedIndexChange>> {
        let storage = self.lock();
        let changes = storage.index_changes.iter();
        let after = changes.filter(|change| change.seq > cursor.seq);
        (cursor.epoch == epoch()).then(|| after.take(limit).cloned().collect())
    }

    fn environment_index_snapshot(&mut self) -> Option<EnvironmentIndexSnapshot> {
        let storage = self.lock();
        Some(EnvironmentIndexSnapshot {
            cursor: end_of_index(&storage.index_changes),
            records: storage.index.clone(),
        })
    }
}

fn epoch() -> Epoch {
    Epoch(EPOCH.parse().unwrap())
}

/// The cursor of the last of a Thread log's `entries`.
fn end_of(entries: &[Entry]) -> Cursor {
    Cursor {
        epoch: epoch(),
        seq: entries.last().map_or(0, |entry| entry.seq),
    }
}

/// The cursor of the last of the Environment index's `changes`.
fn end_of_index(changes: &[RecordedIndexChange]) -> Cursor {
    Cursor {
        epoch: epoch(),
        seq: changes.last().map_or(0, |change| change.seq),
    }
}

fn record_index_change(storage: &mut Storage, change: IndexChange) {
    let seq = end_of_index(&storage.index_changes).seq + 1;
    storage.index.apply(change.clone());
    storage.index_changes.push(RecordedIndexChange {
        seq,
        recorded_at: now(),
        change,
    });
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    // A failed assertion in a responder poisons the lock. Teardown must still work, and
    // reports it.
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Waits for one of the fake Steady's threads, and fails the test if it panicked, for
/// example on an assertion in a responder.
fn join(thread: JoinHandle<()>) {
    if let Err(panic) = thread.join()
        && !thread::panicking()
    {
        resume_unwind(panic);
    }
}

fn now() -> Timestamp {
    let millis = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_millis();
    Timestamp::from_unix_millis(i64::try_from(millis).unwrap()).unwrap()
}

/// One client's connection.
struct Served {
    id: u64,
    stream: UnixStream,
    session: Mutex<ServerSession<ConnCore>>,
    ending: Ending,
}

impl Served {
    /// Feeds the session with `input`, then does what it asks.
    fn drive(&self, input: impl FnOnce(&mut ServerSession<ConnCore>)) {
        let mut session = lock(&self.session);
        input(&mut session);
        if self.ending.dropped.load(Ordering::Acquire) {
            if self.ending.stopped.load(Ordering::Acquire) {
                let _ = (&self.stream).write_all(&stopped_on_request());
            }
            let _ = self.stream.shutdown(Shutdown::Both);
            return;
        }
        while let Some(output) = session.poll_output() {
            // Either fails only when the client has gone, which ends the reads too.
            let _ = match output {
                Output::Send(frame) => {
                    (&self.stream).write_all(&length_prefixed::encode(&frame).unwrap())
                }
                Output::Close => self.stream.shutdown(Shutdown::Both),
            };
        }
    }
}

/// The open connections, each with the thread that reads it.
type Connections = Vec<(Arc<Served>, JoinHandle<()>)>;

/// Extracts raw JSON payloads from length-prefixed frames in lockstep with
/// [`length_prefixed::Decoder`], so request types that decode as `RequestBody::Unsupported` keep
/// their original JSON for assertions.
#[derive(Default)]
struct RawRequestReader {
    buf: Vec<u8>,
    consumed: usize,
}

impl RawRequestReader {
    fn push(&mut self, bytes: &[u8]) {
        if self.consumed > 0 {
            self.buf.drain(..self.consumed);
            self.consumed = 0;
        }
        self.buf.extend_from_slice(bytes);
    }

    /// Consumes the next complete frame and returns its JSON object (without the envelope's
    /// `"type": "request"`) if it was a control request frame.
    fn next_request(&mut self) -> Option<Value> {
        let pending = &self.buf[self.consumed..];
        let (prefix, rest) = pending.split_first_chunk::<4>()?;
        let len = u32::from_be_bytes(*prefix) as usize;
        if len == 0 || len > MAX_FRAME_LEN || rest.len() < len {
            return None;
        }
        let kind = rest[0];
        let payload = &rest[1..len];
        self.consumed += 4 + len;
        if kind != 0 {
            return None;
        }
        let mut value: Value = serde_json::from_slice(payload).ok()?;
        let map = value.as_object_mut()?;
        if map.get("type").and_then(Value::as_str) != Some("request") {
            return None;
        }
        map.remove("type");
        Some(value)
    }
}

/// What the test's handle, the accept thread and every connection share.
struct Shared {
    build: Build,
    storage: Arc<Mutex<Storage>>,
    next_connection_id: AtomicU64,
    /// Notified after each recorded request.
    request_recorded: Condvar,
    /// Notified after each handled request.
    request_handled: Condvar,
    /// Notified after each recorded Terminal input or resize.
    terminal_recorded: Arc<Condvar>,
    /// `None` once the fake Steady has stopped.
    connections: Mutex<Option<Connections>>,
}

impl Shared {
    fn new(build: Build) -> Arc<Self> {
        Arc::new(Self {
            build,
            storage: Arc::new(Mutex::new(Storage::default())),
            next_connection_id: AtomicU64::new(1),
            request_recorded: Condvar::new(),
            request_handled: Condvar::new(),
            terminal_recorded: Arc::new(Condvar::new()),
            connections: Mutex::new(Some(Vec::new())),
        })
    }

    fn lock(&self) -> MutexGuard<'_, Storage> {
        lock(&self.storage)
    }

    /// Runs a session on `stream` until the client goes or the fake Steady stops.
    fn serve(self: &Arc<Self>, stream: UnixStream) -> io::Result<()> {
        let mut connections = lock(&self.connections);
        let Some(connections) = connections.as_mut() else {
            return Err(ErrorKind::ConnectionRefused.into());
        };
        let restarted_into = self.lock().restarted_into.clone();
        let config = ServerConfig {
            environment_id: ENVIRONMENT_ID.parse().unwrap(),
            build: restarted_into.unwrap_or_else(|| self.build.clone()),
            capabilities: Capabilities::new(),
            listener: Listener::Local,
            snapshot_chunk_bytes: DEFAULT_SNAPSHOT_CHUNK_BYTES,
            outbound_queue_bytes: DEFAULT_OUTBOUND_QUEUE_BYTES,
        };
        let id = self.next_connection_id.fetch_add(1, Ordering::Relaxed);
        let nonce = Nonce::from_bytes([7; Nonce::LEN]);
        let ending = Ending::default();
        let core = ConnCore {
            id,
            ending: ending.clone(),
            storage: Arc::clone(&self.storage),
            terminal_recorded: Arc::clone(&self.terminal_recorded),
        };
        let served = Arc::new(Served {
            id,
            stream,
            session: Mutex::new(ServerSession::new(config, nonce, core)),
            ending,
        });
        let reader = {
            let (shared, served) = (Arc::clone(self), Arc::clone(&served));
            thread::spawn(move || shared.read(&served))
        };
        connections.push((served, reader));
        Ok(())
    }

    fn read(&self, served: &Served) {
        // The server speaks first.
        served.drive(|_| {});
        let mut decoder = length_prefixed::Decoder::new();
        let mut raw_reader = RawRequestReader::default();
        let mut buf = [0; 4096];
        while let Ok(read @ 1..) = (&served.stream).read(&mut buf) {
            decoder.push(&buf[..read]);
            raw_reader.push(&buf[..read]);
            while let Some(frame) = decoder.next_frame().expect("the client's frames decode") {
                let raw_request = raw_reader.next_request();
                if let Frame::Control(ControlFrame::Hello(hello)) = &frame {
                    self.lock().hello_builds.push(hello.build.clone());
                }
                let hello_caps = match &frame {
                    Frame::Control(ControlFrame::Hello(hello)) => Some(hello.capabilities.clone()),
                    _ => None,
                };
                let request = match &frame {
                    Frame::Control(ControlFrame::Request(request)) => Some(request.clone()),
                    _ => None,
                };
                if let Some(request) = &request {
                    let mut storage = self.lock();
                    storage.requests.push(request.clone());
                    if let Some(raw) = raw_request {
                        storage.raw_requests.push(raw);
                    }
                    drop(storage);
                    self.request_recorded.notify_all();
                }
                served.drive(|session| session.handle_frame(frame, now()));
                if let Some(caps) = hello_caps {
                    let pending = {
                        let mut storage = self.lock();
                        let takes_clicks = caps.contains(CLICKS_CAPABILITY);
                        storage.hello_capabilities.push(caps);
                        if takes_clicks {
                            storage.click_clients.push(served.id);
                            storage.pending_click.take()
                        } else {
                            None
                        }
                    };
                    if let Some(click) = pending {
                        served.drive(|session| session.notification_clicked(click));
                    }
                }
                if let Some(request) = request {
                    self.lock().handled_requests.push(request);
                    self.request_handled.notify_all();
                }
            }
        }
    }

    fn close(connections: Connections) {
        for (served, _) in &connections {
            // It fails only when the client closed first.
            let _ = served.stream.shutdown(Shutdown::Both);
        }
        for (_, reader) in connections {
            join(reader);
        }
    }
}

/// The Unix socket a [`FakeSteady`] listens on.
struct Socket {
    path: PathBuf,
    stop: Arc<AtomicBool>,
    accept: JoinHandle<()>,
}

/// A running fake Steady. Dropping it closes every connection, and its socket if it has one.
pub struct FakeSteady {
    shared: Arc<Shared>,
    socket: Option<Socket>,
}

impl FakeSteady {
    /// A fake Steady of this `stead`'s build, reached only through [`client`](Self::client).
    pub fn new() -> Self {
        Self {
            shared: Shared::new(build::current()),
            socket: None,
        }
    }

    /// A fake Steady of `build` that also listens on the Unix socket at `path`.
    pub fn listen(path: PathBuf, build: Build) -> Self {
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        let _ = fs::remove_file(&path);
        let listener = UnixListener::bind(&path).unwrap();
        listener.set_nonblocking(true).unwrap();
        let shared = Shared::new(build);
        let stop = Arc::new(AtomicBool::new(false));
        let accept = {
            let (shared, stop) = (Arc::clone(&shared), Arc::clone(&stop));
            thread::spawn(move || {
                while !stop.load(Ordering::Acquire) {
                    match listener.accept() {
                        Ok((stream, _)) => {
                            stream.set_nonblocking(false).unwrap();
                            // It is refused only once the fake Steady has stopped.
                            let _ = shared.serve(stream);
                        }
                        Err(error) if error.kind() == ErrorKind::WouldBlock => {
                            thread::sleep(Duration::from_millis(5));
                        }
                        Err(error) => panic!("the fake Steady can't accept: {error}"),
                    }
                }
            })
        };
        Self {
            shared,
            socket: Some(Socket { path, stop, accept }),
        }
    }

    /// A `stead-client` connected in memory, which reconnects at once when it is dropped. It
    /// never pings by itself, so that [`requests`](Self::requests) holds only what the app asked.
    pub fn client(&self) -> Client {
        self.client_with_capabilities(Capabilities::new())
    }

    /// Like [`client`](Self::client), advertising [`CLICKS_CAPABILITY`] as the interactive TUI
    /// does.
    pub fn tui_client(&self) -> Client {
        let mut caps = Capabilities::new();
        caps.insert(CLICKS_CAPABILITY.to_owned());
        self.client_with_capabilities(caps)
    }

    fn client_with_capabilities(&self, capabilities: Capabilities) -> Client {
        let shared = Arc::clone(&self.shared);
        let mut config = ClientConfig::local(self.shared.build.clone(), ClientKind::Stead);
        config.capabilities = capabilities;
        let backoff = Backoff {
            initial: Duration::from_millis(5),
            max: Duration::from_millis(50),
        };
        Client::with_dialer(config, backoff, move || {
            let (ours, theirs) = UnixStream::pair()?;
            shared.serve(theirs)?;
            Ok(Connection::unix(ours)?.with_keepalive(Keepalive {
                ping_after: Duration::MAX,
                dead_after: Duration::MAX,
            }))
        })
    }

    /// Buffers a pending notification click to flush right after `welcome` on the next connection
    /// that advertises [`CLICKS_CAPABILITY`].
    pub fn set_pending_click(&self, click: NotificationClicked) {
        self.shared.lock().pending_click = Some(click);
    }

    /// Sends a live `notification_clicked` frame to the last connected client that advertised
    /// [`CLICKS_CAPABILITY`], or buffers it if none is connected.
    pub fn send_notification_clicked(&self, click: NotificationClicked) {
        let target = {
            let mut storage = self.shared.lock();
            match storage.click_clients.last().copied() {
                Some(id) => Some(id),
                None => {
                    storage.pending_click = Some(click);
                    return;
                }
            }
        };
        if let Some(target_id) = target {
            for (served, _) in lock(&self.shared.connections).iter().flatten() {
                if served.id == target_id {
                    served.drive(|session| session.notification_clicked(click.clone()));
                    return;
                }
            }
        }
    }

    /// The capability sets advertised by every `hello` frame received so far.
    pub fn hello_capabilities(&self) -> Vec<Capabilities> {
        self.shared.lock().hello_capabilities.clone()
    }

    /// Appends `entries` to the log of `thread_id`, creating the Thread if it is new, and
    /// delivers them to its subscribers. Use it both to seed a log and to stream into it.
    pub fn append_thread_log(
        &self,
        thread_id: &ThreadId,
        entries: impl IntoIterator<Item = Entry>,
    ) {
        {
            let mut storage = self.shared.lock();
            let log = storage.thread_logs.entry(thread_id.clone()).or_default();
            for entry in entries {
                let next = end_of(log).seq + 1;
                assert_eq!(entry.seq, next, "a Thread log's seqs have no gaps");
                log.push(entry);
            }
        }
        for (served, _) in lock(&self.shared.connections).iter().flatten() {
            served.drive(|session| session.thread_log_changed(thread_id));
        }
    }

    /// Forgets the log of `thread_id`, as a Steady on another database would. A client
    /// learns of it when it next subscribes.
    pub fn remove_thread_log(&self, thread_id: &ThreadId) {
        self.shared.lock().thread_logs.remove(thread_id);
    }

    /// Seeds an attachable Terminal with its current `size` and snapshot `bytes`.
    pub fn seed_terminal(
        &self,
        terminal_id: &TerminalId,
        size: TerminalSize,
        snapshot: impl Into<Vec<u8>>,
    ) {
        let state = TerminalState::Running(TerminalSnapshot {
            size,
            bytes: snapshot.into(),
        });
        let mut storage = self.shared.lock();
        let terminal = storage
            .terminals
            .entry(terminal_id.clone())
            .or_insert_with(|| ScriptedTerminal {
                state: state.clone(),
                views: Vec::new(),
            });
        terminal.state = state;
    }

    /// Marks a seeded Terminal as ended for `reason`.
    ///
    /// The Terminal keeps its last snapshot so late attaches still see its final screen, drops
    /// further [`terminal_output`](Self::terminal_output), and sets the `state` of its
    /// `"terminal"` Environment index record to Steady's ended state, which carries the reason.
    pub fn end_terminal(&self, terminal_id: &TerminalId, reason: TerminalEndReason) {
        let state =
            serde_json::to_value(RecordState::Ended { reason }).expect("a Terminal state is JSON");
        {
            let mut storage = self.shared.lock();
            let terminal = storage
                .terminals
                .get_mut(terminal_id)
                .unwrap_or_else(|| panic!("the fake Steady has no Terminal {terminal_id}"));
            let snapshot = terminal
                .state
                .snapshot()
                .unwrap_or_else(|| panic!("Terminal {terminal_id} is not attachable"))
                .clone();
            terminal.state = TerminalState::Ended(snapshot);
            let mut fields = match storage.index.get("terminal", terminal_id.as_str()) {
                Some(Value::Object(map)) => map.clone(),
                _ => serde_json::Map::new(),
            };
            fields.insert("state".to_owned(), state);
            record_index_change(
                &mut storage,
                IndexChange::Upsert {
                    record: IndexRecord {
                        kind: "terminal".to_owned(),
                        key: terminal_id.as_str().to_owned(),
                        value: Value::Object(fields),
                    },
                },
            );
        }
        self.notify_index_changed();
    }

    /// Marks a Terminal as not attachable, refusing future attaches with `error`.
    pub fn set_terminal_not_attachable(&self, terminal_id: &TerminalId, error: RequestError) {
        let state = TerminalState::NotAttachable(error);
        let mut storage = self.shared.lock();
        let terminal = storage
            .terminals
            .entry(terminal_id.clone())
            .or_insert_with(|| ScriptedTerminal {
                state: state.clone(),
                views: Vec::new(),
            });
        terminal.state = state;
    }

    /// Appends live output `bytes` to a running Terminal and delivers them to every attached
    /// View. Output for an ended or not-attachable Terminal is ignored.
    pub fn terminal_output(&self, terminal_id: &TerminalId, bytes: &[u8]) {
        let views = {
            let mut storage = self.shared.lock();
            let terminal = storage
                .terminals
                .get_mut(terminal_id)
                .unwrap_or_else(|| panic!("the fake Steady has no Terminal {terminal_id}"));
            let TerminalState::Running(snapshot) = &mut terminal.state else {
                return;
            };
            snapshot.bytes.extend_from_slice(bytes);
            terminal.views.clone()
        };
        self.for_terminal_views(&views, |session, view| session.terminal_output(view, bytes));
    }

    /// Replaces a seeded Terminal's snapshot and size, and sends `terminal_resync` to every
    /// attached View.
    pub fn terminal_resync(
        &self,
        terminal_id: &TerminalId,
        size: TerminalSize,
        snapshot: impl Into<Vec<u8>>,
    ) {
        let snapshot = TerminalSnapshot {
            size,
            bytes: snapshot.into(),
        };
        let views = {
            let mut storage = self.shared.lock();
            let terminal = storage
                .terminals
                .get_mut(terminal_id)
                .unwrap_or_else(|| panic!("the fake Steady has no Terminal {terminal_id}"));
            let stored = terminal
                .state
                .snapshot_mut()
                .unwrap_or_else(|| panic!("Terminal {terminal_id} is not attachable"));
            *stored = snapshot.clone();
            terminal.views.clone()
        };
        self.for_terminal_views(&views, |session, view| {
            session.terminal_resync(view, &snapshot);
        });
    }

    fn for_terminal_views(
        &self,
        views: &[(u64, TerminalViewId)],
        mut send: impl FnMut(&mut ServerSession<ConnCore>, TerminalViewId),
    ) {
        for (served, _) in lock(&self.shared.connections).iter().flatten() {
            for &(conn_id, view) in views {
                if conn_id == served.id {
                    served.drive(|session| send(session, view));
                }
            }
        }
    }

    /// Upserts an Environment index record, and delivers the change to the index's
    /// subscribers.
    pub fn upsert_index_record(&self, kind: &str, key: &str, value: Value) {
        self.change_index(IndexChange::Upsert {
            record: IndexRecord {
                kind: kind.to_owned(),
                key: key.to_owned(),
                value,
            },
        });
    }

    /// Deletes an Environment index record, and delivers the change to the index's
    /// subscribers.
    pub fn delete_index_record(&self, kind: &str, key: &str) {
        self.change_index(IndexChange::Delete {
            kind: kind.to_owned(),
            key: key.to_owned(),
        });
    }

    fn change_index(&self, change: IndexChange) {
        record_index_change(&mut self.shared.lock(), change);
        self.notify_index_changed();
    }

    fn notify_index_changed(&self) {
        for (served, _) in lock(&self.shared.connections).iter().flatten() {
            served.drive(ServerSession::environment_index_changed);
        }
    }

    /// Answers the next request equal to `body` with `outcome`, once.
    pub fn respond(&self, body: RequestBody, outcome: Outcome) {
        let mut outcome = Some(outcome);
        self.respond_with(move |asked, _| (*asked == body).then(|| outcome.take()).flatten());
    }

    /// Answers every request that `respond` returns an outcome for. Responses are tried in
    /// the order they were added, and a request none answers fails with `unknown_request`.
    ///
    /// The session answers `ping`, `subscribe` and `unsubscribe` itself, and a
    /// `terminal_restart` that real Steady would refuse is refused before `respond` sees it.
    /// `respond` must not call back into this fake Steady.
    pub fn respond_with(
        &self,
        respond: impl FnMut(&RequestBody, &IndexRecords) -> Option<Outcome> + Send + 'static,
    ) {
        self.shared.lock().responders.push(Box::new(respond));
    }

    /// Every request received so far, in order, re-sends included.
    pub fn requests(&self) -> Vec<Request> {
        self.shared.lock().requests.clone()
    }

    /// Raw JSON of every request received so far (`{ id, client_request_id?, body }`), in order,
    /// preserving payloads even for request types that this protocol build decodes as
    /// `RequestBody::Unsupported`.
    pub fn raw_requests(&self) -> Vec<Value> {
        self.shared.lock().raw_requests.clone()
    }

    /// Every Terminal binary input frame received so far, in order.
    pub fn terminal_inputs(&self) -> Vec<RecordedTerminalInput> {
        self.shared.lock().terminal_inputs.clone()
    }

    /// Every Terminal resize handled for an attached View so far, in order.
    pub fn terminal_resizes(&self) -> Vec<RecordedTerminalResize> {
        self.shared.lock().terminal_resizes.clone()
    }

    /// The first request received whose body matches, waiting for it if need be.
    pub fn wait_for_request(&self, matches: impl Fn(&RequestBody) -> bool) -> Request {
        self.wait_for_recorded(&self.shared.request_recorded, "request", |storage| {
            storage
                .requests
                .iter()
                .find(|request| matches(&request.body))
                .cloned()
        })
    }

    /// Like [`wait_for_request`](Self::wait_for_request), but waits until the request has been
    /// handled. What is appended after a handled subscription is never in its snapshot.
    pub fn wait_for_handled_request(&self, matches: impl Fn(&RequestBody) -> bool) -> Request {
        self.wait_for_recorded(&self.shared.request_handled, "handled request", |storage| {
            let mut requests = storage.handled_requests.iter();
            requests.find(|request| matches(&request.body)).cloned()
        })
    }

    /// The first raw JSON request received whose `"body"` matches, waiting for it if need be.
    pub fn wait_for_raw_request(&self, matches: impl Fn(&Value) -> bool) -> Value {
        self.wait_for_recorded(&self.shared.request_recorded, "raw request", |storage| {
            storage
                .raw_requests
                .iter()
                .find(|request| matches(&request["body"]))
                .cloned()
        })
    }

    /// The first Terminal binary input frame matching `matches`, waiting for it if need be.
    pub fn wait_for_terminal_input(
        &self,
        matches: impl Fn(&RecordedTerminalInput) -> bool,
    ) -> RecordedTerminalInput {
        self.wait_for_recorded(
            &self.shared.terminal_recorded,
            "terminal input",
            |storage| {
                storage
                    .terminal_inputs
                    .iter()
                    .find(|it| matches(it))
                    .cloned()
            },
        )
    }

    /// The first Terminal resize matching `matches`, waiting for it if need be.
    pub fn wait_for_terminal_resize(
        &self,
        matches: impl Fn(&RecordedTerminalResize) -> bool,
    ) -> RecordedTerminalResize {
        self.wait_for_recorded(
            &self.shared.terminal_recorded,
            "terminal resize",
            |storage| {
                storage
                    .terminal_resizes
                    .iter()
                    .find(|it| matches(it))
                    .cloned()
            },
        )
    }

    fn wait_for_recorded<T>(
        &self,
        condvar: &Condvar,
        what: &str,
        find: impl Fn(&Storage) -> Option<T>,
    ) -> T {
        let (storage, _) = condvar
            .wait_timeout_while(self.shared.lock(), PATIENCE, |storage| {
                find(storage).is_none()
            })
            .unwrap_or_else(PoisonError::into_inner);
        find(&storage).unwrap_or_else(|| {
            panic!(
                "the {what} never arrived; requests: {:#?}, raw_requests: {:#?}, inputs: {:#?}, resizes: {:#?}",
                storage.requests,
                storage.raw_requests,
                storage.terminal_inputs,
                storage.terminal_resizes,
            )
        })
    }

    /// Drops every open connection, as a network failure would. Clients may reconnect.
    pub fn disconnect_clients(&self) {
        let dropped = lock(&self.shared.connections)
            .as_mut()
            .map(std::mem::take)
            .unwrap_or_default();
        Shared::close(dropped);
    }
}

impl FakeSteady {
    /// Has the next `doctor` request find it stopping on request instead of answering.
    pub fn stop_at_next_doctor(&self) {
        self.shared.lock().stops_at_doctor = true;
    }

    /// The build in every `hello` so far.
    pub fn hello_builds(&self) -> Vec<Build> {
        self.shared.lock().hello_builds.clone()
    }

    /// Has the next `steady_restart` restart it into `build`.
    pub fn restart_into(&self, build: Build) {
        self.shared.lock().restart_into = Some(build);
    }

    /// Stops as a real Steady does when asked to: it says so on every connection, and then is
    /// gone, with its socket. Dropping it instead is a crash, which says nothing.
    pub fn stop_on_request(self) {
        let close = stopped_on_request();
        for (served, _) in lock(&self.shared.connections).iter().flatten() {
            let _writing = lock(&served.session);
            // It fails only when the client has gone.
            let _ = (&served.stream).write_all(&close);
        }
    }
}

/// The frame by which Steady says that it stopped on request.
pub fn stopped_on_request() -> Vec<u8> {
    let close = Frame::Control(ControlFrame::Close {
        reason: CloseReason::StoppedOnRequest,
    });
    length_prefixed::encode(&close).unwrap()
}

impl Drop for FakeSteady {
    fn drop(&mut self) {
        // Stop listening first, so a client that reconnects at once finds nothing there.
        if let Some(socket) = self.socket.take() {
            socket.stop.store(true, Ordering::Release);
            let _ = fs::remove_file(&socket.path);
            join(socket.accept);
        }
        let connections = lock(&self.shared.connections).take();
        Shared::close(connections.unwrap_or_default());
    }
}

/// A Thread for the fake Steady to answer with.
pub fn a_thread(id: &str, cwd: &str, title: Option<&str>, state: ThreadState) -> Thread {
    Thread {
        id: ThreadId::new(id),
        project_id: None,
        cwd: cwd.to_owned(),
        title: title.map(str::to_owned),
        state,
        profile: "claude".to_owned(),
        model: None,
        effort: None,
        model_options: BTreeMap::new(),
        access_level: AccessLevel::FullAccess,
        plan_mode: false,
        parent: None,
    }
}

/// The first Thread log that the protocol fixture `fixtures/protocol/<name>.jsonl` sets up.
pub fn fixture_thread_log(name: &str) -> (ThreadId, Vec<Entry>) {
    let setup = &fixture_steps(name)[0];
    let log = &setup["thread_logs"][0];
    (
        serde_json::from_value(log["thread_id"].clone()).unwrap(),
        serde_json::from_value(log["entries"].clone()).unwrap(),
    )
}

/// The same Thread log, with what the fixture appends to it later.
pub fn whole_fixture_thread_log(name: &str) -> (ThreadId, Vec<Entry>) {
    let (thread_id, mut entries) = fixture_thread_log(name);
    let steps = fixture_steps(name).into_iter();
    let appended = steps.filter(|step| step["step"] == "append");
    for step in appended.filter(|step| step["thread_id"] == thread_id.as_str()) {
        let more: Vec<Entry> = serde_json::from_value(step["entries"].clone()).unwrap();
        entries.extend(more);
    }
    (thread_id, entries)
}

fn fixture_steps(name: &str) -> Vec<Value> {
    let path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../fixtures/protocol")
        .join(format!("{name}.jsonl"));
    let script = fs::read_to_string(&path)
        .unwrap_or_else(|error| panic!("cannot read {}: {error}", path.display()));
    let steps = script.lines().map(serde_json::from_str);
    steps.collect::<Result<_, _>>().unwrap()
}
