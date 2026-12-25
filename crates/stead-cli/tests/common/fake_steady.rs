//! A scripted fake Steady: `stead-protocol`'s server session over in-memory storage.
//!
//! A test seeds it, connects to it with [`FakeSteady::client`] (in memory) or through a Unix
//! socket ([`FakeSteady::listen`]), appends to Thread logs and changes Environment index
//! records while clients watch, and asserts on the [requests](FakeSteady::requests) it received.

use std::collections::HashMap;
use std::fs;
use std::io::{self, ErrorKind, Read, Write};
use std::net::Shutdown;
use std::os::unix::net::{UnixListener, UnixStream};
use std::panic::resume_unwind;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::thread::{self, JoinHandle};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde_json::Value;
use stead_cli::build;
use stead_client::{Backoff, Client, ClientConfig, Connection, Keepalive};
use stead_protocol::codec::{Frame, length_prefixed};
use stead_protocol::environment_index::{IndexChange, IndexRecord, IndexRecords};
use stead_protocol::handshake::{Build, Capabilities, ClientKind};
use stead_protocol::request::{ErrorCode, Outcome, Request, RequestBody, RequestError};
use stead_protocol::server::{
    BuildMismatchDecision, BuildMismatchPolicy, DEFAULT_OUTBOUND_QUEUE_BYTES,
    DEFAULT_SNAPSHOT_CHUNK_BYTES, DedupeKey, DedupeStore, EnvironmentIndexHead,
    EnvironmentIndexSnapshot, EnvironmentIndexSource, Listener, Output, Principal,
    RecordedIndexChange, RecordedResponse, RequestHandler, ServerConfig, ServerSession,
    TerminalSnapshot, TerminalSource, TerminalViewId, ThreadLogHead, ThreadLogSnapshot,
    ThreadLogSource,
};
use stead_protocol::stream::{Cursor, Epoch};
use stead_protocol::terminal::{TerminalId, TerminalSize};
use stead_protocol::thread::{AccessLevel, Thread, ThreadState};
use stead_protocol::thread_log::{Entry, Items, ThreadId, fold};
use stead_protocol::{ControlFrame, Nonce, Timestamp};

use super::PATIENCE;

pub const ENVIRONMENT_ID: &str = "01ARZ3NDEKTSV4RRFFQ69G5FAV";
/// The epoch of every Thread log and of the Environment index.
const EPOCH: &str = "01KCRT0000EP0CH00000000001";

type Responder = Box<dyn FnMut(&RequestBody, &IndexRecords) -> Option<Outcome> + Send>;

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
}

/// The storage as a server session's Steady core.
#[derive(Clone, Default)]
struct Core(Arc<Mutex<Storage>>);

impl Core {
    fn lock(&self) -> MutexGuard<'_, Storage> {
        lock(&self.0)
    }
}

impl BuildMismatchPolicy for Core {
    fn local_build_mismatch(&mut self, _: &Build) -> BuildMismatchDecision {
        BuildMismatchDecision::Refuse
    }
}

impl DedupeStore for Core {
    fn recorded_response(&mut self, key: &DedupeKey) -> Option<RecordedResponse> {
        self.lock().recorded_responses.get(key).cloned()
    }
}

impl RequestHandler for Core {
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
        let outcome = storage
            .responders
            .iter_mut()
            .find_map(|respond| respond(&body, &storage.index))
            .unwrap_or_else(|| {
                Outcome::Error(RequestError {
                    code: ErrorCode::UnknownRequest,
                    message: format!("the fake Steady has no response for {body:?}"),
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

/// The fake Steady serves no Terminals yet (#255), so it refuses every attach.
impl TerminalSource for Core {
    fn attach_terminal(
        &mut self,
        _: TerminalViewId,
        _: &TerminalId,
        _: TerminalSize,
    ) -> Result<TerminalSnapshot, RequestError> {
        Err(RequestError {
            code: ErrorCode::UnknownTerminal,
            message: "the fake Steady has no Terminals".to_owned(),
        })
    }

    fn resize_terminal_view(&mut self, _: TerminalViewId, _: &TerminalId, _: TerminalSize) {}

    fn terminal_input(&mut self, _: TerminalViewId, _: &TerminalId, _: Vec<u8>) {}

    fn resync_terminal_view(
        &mut self,
        _: TerminalViewId,
        _: TerminalViewId,
        _: &TerminalId,
    ) -> Option<TerminalSnapshot> {
        None
    }

    fn detach_terminal(&mut self, _: TerminalViewId, _: &TerminalId) {}
}

impl ThreadLogSource for Core {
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

impl EnvironmentIndexSource for Core {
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
    stream: UnixStream,
    session: Mutex<ServerSession<Core>>,
}

impl Served {
    /// Feeds the session with `input`, then does what it asks.
    fn drive(&self, input: impl FnOnce(&mut ServerSession<Core>)) {
        let mut session = lock(&self.session);
        input(&mut session);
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

/// What the test's handle, the accept thread and every connection share.
struct Shared {
    build: Build,
    core: Core,
    /// Notified after each recorded request.
    request_recorded: Condvar,
    /// `None` once the fake Steady has stopped.
    connections: Mutex<Option<Connections>>,
}

impl Shared {
    fn new(build: Build) -> Arc<Self> {
        Arc::new(Self {
            build,
            core: Core::default(),
            request_recorded: Condvar::new(),
            connections: Mutex::new(Some(Vec::new())),
        })
    }

    /// Runs a session on `stream` until the client goes or the fake Steady stops.
    fn serve(self: &Arc<Self>, stream: UnixStream) -> io::Result<()> {
        let mut connections = lock(&self.connections);
        let Some(connections) = connections.as_mut() else {
            return Err(ErrorKind::ConnectionRefused.into());
        };
        let config = ServerConfig {
            environment_id: ENVIRONMENT_ID.parse().unwrap(),
            build: self.build.clone(),
            capabilities: Capabilities::new(),
            listener: Listener::Local,
            snapshot_chunk_bytes: DEFAULT_SNAPSHOT_CHUNK_BYTES,
            outbound_queue_bytes: DEFAULT_OUTBOUND_QUEUE_BYTES,
        };
        let nonce = Nonce::from_bytes([7; Nonce::LEN]);
        let served = Arc::new(Served {
            stream,
            session: Mutex::new(ServerSession::new(config, nonce, self.core.clone())),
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
        let mut buf = [0; 4096];
        while let Ok(read @ 1..) = (&served.stream).read(&mut buf) {
            decoder.push(&buf[..read]);
            while let Some(frame) = decoder.next_frame().expect("the client's frames decode") {
                if let Frame::Control(ControlFrame::Request(request)) = &frame {
                    self.core.lock().requests.push(request.clone());
                    self.request_recorded.notify_all();
                }
                served.drive(|session| session.handle_frame(frame, now()));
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
        let shared = Arc::clone(&self.shared);
        let config = ClientConfig::local(self.shared.build.clone(), ClientKind::Stead);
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

    /// Appends `entries` to the log of `thread_id`, creating the Thread if it is new, and
    /// delivers them to its subscribers. Use it both to seed a log and to stream into it.
    pub fn append_thread_log(
        &self,
        thread_id: &ThreadId,
        entries: impl IntoIterator<Item = Entry>,
    ) {
        {
            let mut storage = self.shared.core.lock();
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
        self.shared.core.lock().thread_logs.remove(thread_id);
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
        {
            let mut storage = self.shared.core.lock();
            let seq = end_of_index(&storage.index_changes).seq + 1;
            storage.index.apply(change.clone());
            storage.index_changes.push(RecordedIndexChange {
                seq,
                recorded_at: now(),
                change,
            });
        }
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
    /// The session answers `ping`, `subscribe` and `unsubscribe` itself. `respond` must not
    /// call back into this fake Steady.
    pub fn respond_with(
        &self,
        respond: impl FnMut(&RequestBody, &IndexRecords) -> Option<Outcome> + Send + 'static,
    ) {
        self.shared.core.lock().responders.push(Box::new(respond));
    }

    /// Every request received so far, in order, re-sends included.
    pub fn requests(&self) -> Vec<Request> {
        self.shared.core.lock().requests.clone()
    }

    /// The first request received whose body matches, waiting for it if need be.
    pub fn wait_for_request(&self, matches: impl Fn(&RequestBody) -> bool) -> Request {
        let find = |storage: &Storage| {
            let mut requests = storage.requests.iter();
            requests.find(|request| matches(&request.body)).cloned()
        };
        let (storage, _) = self
            .shared
            .request_recorded
            .wait_timeout_while(self.shared.core.lock(), PATIENCE, |storage| {
                find(storage).is_none()
            })
            .unwrap_or_else(PoisonError::into_inner);
        find(&storage).unwrap_or_else(|| {
            panic!(
                "the request never arrived; received: {:#?}",
                storage.requests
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
