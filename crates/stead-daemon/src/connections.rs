//! The connections the Unix listener admitted, each running a server session.
//!
//! A connection has two threads: one reads frames off the socket, and one runs the
//! session and writes what it sends. So a client that stops reading holds up only itself.

use std::collections::{BTreeMap, BTreeSet};
use std::io::{self, Read, Write};
use std::net::Shutdown;
use std::os::unix::net::UnixStream;
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::thread::{self, JoinHandle};

use stead_protocol::Timestamp;
use stead_protocol::codec::{Frame, ProtocolError, length_prefixed};
use stead_protocol::handshake::{Build, Capabilities};
use stead_protocol::server::{
    DEFAULT_SNAPSHOT_CHUNK_BYTES, Listener, Output, ServerConfig, ServerSession,
};
use stead_protocol::thread_log::ThreadId;

use crate::database::Database;
use crate::random;
use crate::session::{Requests, SteadyCore, StorageFailure};
use crate::upgrade::Upgrader;

/// Tells the time. Steady reads the system's clock, and tests their own.
pub type Clock = Arc<dyn Fn() -> Timestamp + Send + Sync>;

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
    /// The connection closed.
    Closed,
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

/// Runs a server session on each connection it is given. Dropping it closes them all, and
/// waits until their sessions have ended.
pub struct Sessions {
    /// This Steady's build.
    build: Build,
    clock: Clock,
    requests: Arc<dyn Requests>,
    database: Arc<Database>,
    connections: OpenConnections,
    upgrader: Arc<Upgrader>,
    threads: Vec<JoinHandle<()>>,
}

impl Sessions {
    /// Sessions over `database`, whose commits `connections` hears of.
    pub fn new(
        build: Build,
        clock: Clock,
        requests: Arc<dyn Requests>,
        database: Arc<Database>,
        connections: OpenConnections,
        upgrader: Arc<Upgrader>,
    ) -> Self {
        Self {
            build,
            clock,
            requests,
            database,
            connections,
            upgrader,
            threads: Vec::new(),
        }
    }

    /// Starts a session on a connection from this Steady's own user.
    pub fn start(&mut self, stream: UnixStream) -> io::Result<()> {
        let config = ServerConfig {
            environment_id: self.database.environment_id(),
            build: self.build.clone(),
            capabilities: Capabilities::new(),
            listener: Listener::Local,
            snapshot_chunk_bytes: DEFAULT_SNAPSHOT_CHUNK_BYTES,
        };
        let nonce = random::nonce()?;
        let clock = Arc::clone(&self.clock);
        let database = Arc::clone(&self.database);
        let requests = Arc::clone(&self.requests);
        let build = self.build.clone();
        let upgrader = Arc::clone(&self.upgrader);
        let stream = Arc::new(stream);
        let (inputs, inbox) = mpsc::channel();
        // Registered before the session reads any log or the index, so it hears of every later
        // change.
        let registered = self
            .connections
            .register(inputs.clone(), Arc::clone(&stream));
        let reader = Arc::clone(&stream);
        thread::Builder::new()
            .name("steady-reader".to_owned())
            .spawn(move || read_frames(&reader, &inputs))?;
        let session = thread::Builder::new()
            .name("steady-session".to_owned())
            .spawn(move || {
                let failure = StorageFailure::default();
                let core = SteadyCore {
                    database,
                    requests,
                    failure: failure.clone(),
                    build,
                    upgrader,
                    stream: Arc::clone(&stream),
                };
                let session = ServerSession::new(config, nonce, core);
                let ended = run_session(session, &failure, &clock, &inbox, &stream);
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
        self.connections.close_all();
        for thread in self.threads.drain(..) {
            let _ = thread.join();
        }
    }
}

/// Feeds the session until the connection ends, sending what it asks in order.
fn run_session(
    mut session: ServerSession<SteadyCore>,
    failure: &StorageFailure,
    clock: &Clock,
    inbox: &Receiver<Input>,
    stream: &UnixStream,
) -> io::Result<()> {
    loop {
        while let Some(output) = session.poll_output() {
            match output {
                Output::Send(frame) => send(stream, &frame)?,
                Output::Close => return Ok(()),
            }
        }
        match inbox.recv().unwrap_or(Input::Closed) {
            Input::Frame(frame) => session.handle_frame(frame, clock()),
            Input::LogChanged(thread_id) => session.thread_log_changed(&thread_id),
            Input::IndexChanged => session.environment_index_changed(),
            Input::Broken(error) => {
                tracing::warn!(%error, "a client broke the protocol");
                return send(stream, &Frame::Control(error.closing_frame()));
            }
            Input::Closed => return Ok(()),
        }
        if failure.happened() {
            return Ok(());
        }
    }
}

/// Sends `frame`. One that is over the protocol's limit is replaced with the reason, and
/// fails, which ends the connection.
fn send(mut stream: &UnixStream, frame: &Frame) -> io::Result<()> {
    let error = match length_prefixed::encode(frame) {
        Ok(bytes) => return stream.write_all(&bytes),
        Err(error) => error,
    };
    // Leaving the frame out would open a gap the client can't see, so the connection closes.
    tracing::error!(%error, "a frame is too large to send");
    let reason = Frame::Control(error.closing_frame());
    if let Ok(bytes) = length_prefixed::encode(&reason) {
        stream.write_all(&bytes)?;
    }
    Err(io::Error::new(io::ErrorKind::InvalidData, error))
}

/// Reads frames until the connection closes, and hands them to the session.
fn read_frames(mut stream: &UnixStream, inputs: &Sender<Input>) {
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
        decoder.push(&buf[..read]);
        loop {
            let input = match decoder.next_frame() {
                Ok(Some(frame)) => Input::Frame(frame),
                Ok(None) => break,
                Err(error) => {
                    let _ = inputs.send(Input::Broken(error));
                    return;
                }
            };
            if inputs.send(input).is_err() {
                return;
            }
        }
    }
}
