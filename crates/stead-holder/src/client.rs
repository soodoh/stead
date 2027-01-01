//! Public client for spawning, reconnecting to, reading from, acknowledging, writing to,
//! and signaling a holder over holder protocol v1, for attaching to and resizing a PTY
//! holder's Terminal, and for link shims to exchange frames with Steady through a holder.
//!
//! A PTY holder is one spawned with [`SpawnSpec::pty`]. After [`HolderClient::attach`] its
//! screen arrives as a [`HolderMessage::Snapshot`] and what follows it as
//! [`HolderMessage::TerminalOutput`]. The [`protocol`] module says how they fit
//! together.
//!
//! A link shim's frames reach [`HolderClient`] as [`Record::LinkFrame`] records, which
//! Steady answers with [`HolderClient::reply_link`].
//!
//! [`Record::LinkFrame`]: crate::spool::Record::LinkFrame
//!
//! Takes [`SpawnSpec`] directly so callers do not couple `stead-holder` to `stead-harness`
//! (ADR 0014).

use std::collections::VecDeque;
use std::fmt;
use std::io::{self, Read, Write};
use std::net::Shutdown;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use crate::paths::{HolderId, HolderPaths};
use crate::pipe::{self, HoldConfig, HoldStarted};
use crate::protocol::{
    self, ClientMessage, Decoder, HolderMessage, PROTOCOL_VERSION, Palette, ProtocolError, PtySize,
    Role, Signal,
};
use crate::spool::{CommandId, LinkId, MAX_LINK_FRAME_LEN, Seq};

pub use crate::pipe::SpawnSpec;

/// Read buffer size for decoding frames from a holder socket.
const READ_BUF_LEN: usize = 64 * 1024;

/// How long a holder may take to answer the client's `Hello`.
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(5);

/// How long a holder may take to queue a link shim's frame.
const QUEUE_TIMEOUT: Duration = Duration::from_secs(30);

/// Inputs to spawn a detached holder via `steady hold`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HolderSpawnRequest {
    /// Path to the `steady` binary to invoke as `steady hold`.
    pub steady_binary: PathBuf,
    /// The holder's unique id.
    pub id: HolderId,
    /// Where the holder places its Unix socket and durable spool.
    pub paths: HolderPaths,
    /// Plain-data description of the child process the holder will own.
    pub spawn: SpawnSpec,
}

impl HolderSpawnRequest {
    /// Creates a spawn request for a detached holder.
    pub fn new(
        steady_binary: impl Into<PathBuf>,
        id: HolderId,
        paths: HolderPaths,
        spawn: SpawnSpec,
    ) -> Self {
        Self {
            steady_binary: steady_binary.into(),
            id,
            paths,
            spawn,
        }
    }
}

/// Information about a detached holder that just started.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SpawnedHolder {
    /// The holder's id.
    pub id: HolderId,
    /// The detached holder process's PID.
    pub pid: u32,
    /// The resolved socket and spool paths the holder is using.
    pub paths: HolderPaths,
}

/// Why a holder client operation failed.
#[derive(Debug)]
pub enum ClientError {
    /// An underlying socket, pipe, or process I/O error.
    Io(io::Error),
    /// A protocol framing or decoding error.
    Protocol(ProtocolError),
    /// The holder rejected the client's `Hello` handshake.
    Rejected {
        /// The holder protocol version the holder speaks.
        protocol_version: u32,
        /// The holder's human-readable rejection reason.
        reason: String,
    },
    /// The holder closed the connection before finishing the handshake.
    UnexpectedEof,
    /// `steady hold` failed before the holder became ready.
    SpawnFailed(String),
    /// Waiting for a message exceeded the caller's timeout.
    TimedOut,
    /// A link frame is longer than [`MAX_LINK_FRAME_LEN`].
    LinkFrameTooLarge {
        /// The frame's length in bytes.
        len: usize,
    },
    /// The holder closed a link shim's connection without queuing its frame.
    NotQueued,
}

impl fmt::Display for ClientError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(err) => write!(f, "holder client I/O error: {err}"),
            Self::Protocol(err) => write!(f, "holder protocol error: {err}"),
            Self::Rejected {
                protocol_version,
                reason,
            } => write!(
                f,
                "holder (protocol v{protocol_version}) rejected connection: {reason}"
            ),
            Self::UnexpectedEof => f.write_str("holder closed the connection during handshake"),
            Self::SpawnFailed(msg) => write!(f, "failed to spawn holder: {msg}"),
            Self::TimedOut => f.write_str("timed out waiting for holder message"),
            Self::LinkFrameTooLarge { len } => write!(
                f,
                "link frame of {len} bytes is over the {MAX_LINK_FRAME_LEN}-byte limit"
            ),
            Self::NotQueued => {
                f.write_str("the holder closed the connection without queuing the frame")
            }
        }
    }
}

impl std::error::Error for ClientError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io(err) => Some(err),
            Self::Protocol(err) => Some(err),
            _ => None,
        }
    }
}

impl From<io::Error> for ClientError {
    fn from(err: io::Error) -> Self {
        Self::Io(err)
    }
}

impl From<ProtocolError> for ClientError {
    fn from(err: ProtocolError) -> Self {
        Self::Protocol(err)
    }
}

/// Spawns a detached holder via `steady hold --spec-stdin` without opening a client
/// connection yet.
///
/// When this returns `Ok`, the detached holder has already created its spool, bound its
/// Unix socket, and started the child process.
pub fn spawn_detached(request: &HolderSpawnRequest) -> Result<SpawnedHolder, ClientError> {
    let config = HoldConfig {
        id: request.id.clone(),
        paths: request.paths.clone(),
        spawn: request.spawn.clone(),
    };
    let json = serde_json::to_vec(&config)
        .map_err(|err| ClientError::SpawnFailed(format!("cannot serialize hold config: {err}")))?;

    let mut child = Command::new(&request.steady_binary)
        .arg("hold")
        .arg("--spec-stdin")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;

    if let Some(mut stdin) = child.stdin.take() {
        match stdin.write_all(&json) {
            Ok(()) => {}
            // If `steady hold` exited early, keep going so we reap it and surface stderr.
            Err(err) if err.kind() == io::ErrorKind::BrokenPipe => {}
            Err(err) => {
                drop(stdin);
                let _ = child.wait();
                return Err(err.into());
            }
        }
    }

    let output = child.wait_with_output()?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_owned();
        let detail = if stderr.is_empty() {
            format!("steady hold exited with {}", output.status)
        } else {
            stderr
        };
        return Err(ClientError::SpawnFailed(detail));
    }

    let started: HoldStarted = serde_json::from_slice(&output.stdout).map_err(|err| {
        ClientError::SpawnFailed(format!(
            "steady hold printed invalid startup metadata: {err}"
        ))
    })?;

    Ok(SpawnedHolder {
        id: request.id.clone(),
        pid: started.pid,
        paths: HolderPaths::new(started.socket, started.spool),
    })
}

/// A connected client speaking holder protocol v1 as [`Role::Steady`].
pub struct HolderClient {
    protocol_version: u32,
    reader: HolderReader,
    writer: HolderWriter,
}

/// The reading half of a [`HolderClient`], created by [`HolderClient::split`].
pub struct HolderReader {
    stream: UnixStream,
    decoder: Decoder<HolderMessage>,
    buf: Vec<u8>,
    last_timeout: Option<Duration>,
    /// The parts of a snapshot that arrived so far.
    snapshot: Vec<u8>,
}

/// The writing half of a [`HolderClient`], created by [`HolderClient::split`].
///
/// `Clone + Send + Sync` so callers can send input, acknowledgements, and signals while
/// another thread reads streaming records from [`HolderReader`].
#[derive(Clone)]
pub struct HolderWriter {
    stream: Arc<Mutex<UnixStream>>,
}

impl HolderClient {
    /// Spawns a detached holder and immediately connects to its Unix socket.
    pub fn spawn(request: &HolderSpawnRequest) -> Result<(Self, SpawnedHolder), ClientError> {
        let spawned = spawn_detached(request)?;
        let client = Self::connect(&spawned.paths.socket)?;
        Ok((client, spawned))
    }

    /// Connects (or reconnects) to an existing holder listening at `socket_path` and
    /// completes the `Hello`/`Welcome` handshake as [`Role::Steady`].
    ///
    /// It fails with [`ClientError::TimedOut`] when the holder doesn't answer, as a stopped
    /// one won't.
    pub fn connect(socket_path: impl AsRef<Path>) -> Result<Self, ClientError> {
        let (reader, writer, protocol_version) = handshake(socket_path.as_ref(), Role::Steady)?;
        Ok(Self {
            protocol_version,
            reader,
            writer,
        })
    }

    /// The holder protocol version negotiated during the handshake.
    pub fn protocol_version(&self) -> u32 {
        self.protocol_version
    }

    /// Requests all spool records after `cursor`, followed by live records as they are spooled.
    pub fn read_from(&self, cursor: Seq) -> Result<(), ClientError> {
        self.writer.read_from(cursor)
    }

    /// Acknowledges all spool records up to and including `seq`.
    pub fn acknowledge(&self, seq: Seq) -> Result<(), ClientError> {
        self.writer.acknowledge(seq)
    }

    /// Sends input bytes for `command_id` to the child (written at most once by the
    /// holder regardless of retries).
    pub fn write_input(&self, command_id: CommandId, bytes: &[u8]) -> Result<(), ClientError> {
        self.writer.write_input(command_id, bytes)
    }

    /// Asks the holder to deliver `signal` to its child process.
    pub fn signal(&self, signal: Signal) -> Result<(), ClientError> {
        self.writer.signal(signal)
    }

    /// Sends a frame to the link shim that a [`Record::LinkFrame`] named `link`. The holder
    /// drops it if the shim has disconnected.
    ///
    /// [`Record::LinkFrame`]: crate::spool::Record::LinkFrame
    pub fn reply_link(&self, link: LinkId, bytes: &[u8]) -> Result<(), ClientError> {
        self.writer.reply_link(link, bytes)
    }

    /// Sends a frame to every currently connected link shim and has the holder retain it for
    /// link shims that connect later.
    pub fn broadcast_link(&self, bytes: &[u8]) -> Result<(), ClientError> {
        self.writer.broadcast_link(bytes)
    }

    /// Asks a PTY holder for a [`HolderMessage::Snapshot`] of its Terminal, and for the output
    /// from there on. The snapshot names this `request`, or a later one: each has a higher number
    /// than the one before it on the connection.
    pub fn attach(&self, request: u64) -> Result<(), ClientError> {
        self.writer.attach(request)
    }

    /// Resizes a PTY holder's Terminal and asks for a [`HolderMessage::Snapshot`] taken right
    /// after that, as one step, and for the output from there on. The `request` is numbered as in
    /// [`attach`](Self::attach).
    pub fn resize(&self, size: PtySize, request: u64) -> Result<(), ClientError> {
        self.writer.resize(size, request)
    }

    /// Sets the colours a PTY holder answers its program's queries with.
    /// A program that asked is told when the light or dark scheme changes.
    pub fn set_palette(&self, palette: &Palette) -> Result<(), ClientError> {
        self.writer.set_palette(palette)
    }

    /// Blocks until the next message arrives from the holder, or returns `Ok(None)` when the
    /// holder closes the connection cleanly.
    pub fn next_message(&mut self) -> Result<Option<HolderMessage>, ClientError> {
        self.reader.next_message()
    }

    /// Waits up to `timeout` for the next message from the holder, returning
    /// [`ClientError::TimedOut`] if none arrives in time.
    pub fn next_message_timeout(
        &mut self,
        timeout: Duration,
    ) -> Result<Option<HolderMessage>, ClientError> {
        self.reader.next_message_timeout(timeout)
    }

    /// Splits this client into independent reading and writing halves.
    pub fn split(self) -> (HolderReader, HolderWriter) {
        (self.reader, self.writer)
    }

    /// Shuts down the underlying Unix socket connection cleanly.
    pub fn close(self) {
        self.writer.shutdown();
    }
}

impl HolderWriter {
    /// Requests all spool records after `cursor`, followed by live records as they are spooled.
    pub fn read_from(&self, cursor: Seq) -> Result<(), ClientError> {
        self.send(&ClientMessage::ReadFrom { cursor })
    }

    /// Acknowledges all spool records up to and including `seq`.
    pub fn acknowledge(&self, seq: Seq) -> Result<(), ClientError> {
        self.send(&ClientMessage::Acknowledge { seq })
    }

    /// Sends input bytes for `command_id` to the child (written at most once by the
    /// holder regardless of retries).
    pub fn write_input(&self, command_id: CommandId, bytes: &[u8]) -> Result<(), ClientError> {
        self.send(&ClientMessage::WriteInput {
            command_id,
            bytes: bytes.to_vec(),
        })
    }

    /// Asks the holder to deliver `signal` to its child process.
    pub fn signal(&self, signal: Signal) -> Result<(), ClientError> {
        self.send(&ClientMessage::Signal { signal })
    }

    /// Sends a frame to the link shim that a [`Record::LinkFrame`] named `link`. The holder
    /// drops it if the shim has disconnected.
    ///
    /// [`Record::LinkFrame`]: crate::spool::Record::LinkFrame
    pub fn reply_link(&self, link: LinkId, bytes: &[u8]) -> Result<(), ClientError> {
        self.send(&ClientMessage::LinkReply {
            link,
            bytes: bytes.to_vec(),
        })
    }

    /// Sends a frame to every currently connected link shim and has the holder retain it for
    /// link shims that connect later.
    pub fn broadcast_link(&self, bytes: &[u8]) -> Result<(), ClientError> {
        self.send(&ClientMessage::LinkBroadcast {
            bytes: bytes.to_vec(),
        })
    }

    /// Asks a PTY holder for a [`HolderMessage::Snapshot`] of its Terminal, and for the output
    /// from there on. The snapshot names this `request`, or a later one: each has a higher number
    /// than the one before it on the connection.
    pub fn attach(&self, request: u64) -> Result<(), ClientError> {
        self.send(&ClientMessage::Attach { request })
    }

    /// Resizes a PTY holder's Terminal and asks for a [`HolderMessage::Snapshot`] taken right
    /// after that, as one step, and for the output from there on. The `request` is numbered as in
    /// [`attach`](Self::attach).
    pub fn resize(&self, size: PtySize, request: u64) -> Result<(), ClientError> {
        self.send(&ClientMessage::Resize { size, request })
    }

    /// Sets the colours a PTY holder answers its program's queries with.
    pub fn set_palette(&self, palette: &Palette) -> Result<(), ClientError> {
        self.send(&ClientMessage::SetPalette {
            palette: Box::new(palette.clone()),
        })
    }

    /// Shuts down both directions of the holder socket.
    pub fn shutdown(&self) {
        let stream = self
            .stream
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let _ = stream.shutdown(Shutdown::Both);
    }

    fn send(&self, message: &ClientMessage) -> Result<(), ClientError> {
        let frame = protocol::encode(message)?;
        let mut stream = self
            .stream
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        stream.write_all(&frame)?;
        stream.flush()?;
        Ok(())
    }
}

impl HolderReader {
    /// Blocks until the next message arrives from the holder, or returns `Ok(None)` on EOF.
    pub fn next_message(&mut self) -> Result<Option<HolderMessage>, ClientError> {
        self.read_until(None)
    }

    /// Waits up to `timeout` for the next message from the holder, returning
    /// [`ClientError::TimedOut`] if the deadline expires before a full frame arrives.
    pub fn next_message_timeout(
        &mut self,
        timeout: Duration,
    ) -> Result<Option<HolderMessage>, ClientError> {
        self.read_until(Some(Instant::now() + timeout))
    }

    fn read_until(
        &mut self,
        deadline: Option<Instant>,
    ) -> Result<Option<HolderMessage>, ClientError> {
        if let Some(msg) = self.next_decoded()? {
            return Ok(Some(msg));
        }
        loop {
            match deadline {
                None => self.set_timeout(None)?,
                Some(deadline) => {
                    let Some(remaining) = deadline.checked_duration_since(Instant::now()) else {
                        return Err(ClientError::TimedOut);
                    };
                    if remaining.is_zero() {
                        return Err(ClientError::TimedOut);
                    }
                    self.set_timeout(Some(remaining))?;
                }
            }
            match self.stream.read(&mut self.buf) {
                Ok(0) => return Ok(None),
                Ok(n) => {
                    self.decoder.push(&self.buf[..n]);
                    if let Some(msg) = self.next_decoded()? {
                        return Ok(Some(msg));
                    }
                }
                Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
                Err(err)
                    if deadline.is_some()
                        && matches!(
                            err.kind(),
                            io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
                        ) =>
                {
                    if deadline.is_some_and(|d| Instant::now() >= d) {
                        return Err(ClientError::TimedOut);
                    }
                }
                Err(err) => return Err(err.into()),
            }
        }
    }

    /// The next message that has arrived, with the parts of a snapshot joined.
    fn next_decoded(&mut self) -> Result<Option<HolderMessage>, ClientError> {
        while let Some(message) = self.decoder.next_message()? {
            let HolderMessage::Snapshot {
                size,
                resync,
                more,
                answers,
                bytes: part,
            } = message
            else {
                return Ok(Some(message));
            };
            self.snapshot.extend_from_slice(&part);
            if !more {
                return Ok(Some(HolderMessage::Snapshot {
                    size,
                    resync,
                    more,
                    answers,
                    bytes: std::mem::take(&mut self.snapshot),
                }));
            }
        }
        Ok(None)
    }

    fn set_timeout(&mut self, timeout: Option<Duration>) -> io::Result<()> {
        if self.last_timeout != timeout {
            pipe::set_read_timeout(&self.stream, timeout)?;
            self.last_timeout = timeout;
        }
        Ok(())
    }
}

/// A message received by a link shim from its holder on [`LinkReader`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum LinkMessage {
    /// The holder durably spooled a link frame previously sent by this shim.
    Queued,
    /// Steady sent or broadcast a frame to this link shim.
    Frame(Vec<u8>),
}

/// The reading half of a [`LinkClient`], created by [`LinkClient::split`].
pub struct LinkReader {
    reader: HolderReader,
    /// Frames that arrived before [`LinkClient::split`].
    received: VecDeque<Vec<u8>>,
}

/// The writing half of a [`LinkClient`], created by [`LinkClient::split`].
///
/// `Clone + Send + Sync` so a shim can send link frames while another thread drains
/// [`LinkReader`] continuously.
#[derive(Clone)]
pub struct LinkWriter {
    writer: HolderWriter,
}

/// A link shim's connection to its holder, such as `steady mcp`'s.
///
/// It works whether or not Steady is connected: the holder queues each frame until Steady
/// reads it.
pub struct LinkClient {
    reader: HolderReader,
    writer: HolderWriter,
    /// Frames that arrived while [`send`](LinkClient::send) waited.
    received: VecDeque<Vec<u8>>,
    /// Set once a send fails after writing, so a late `LinkQueued` can never desync later calls.
    broken: bool,
}

impl LinkClient {
    /// Connects to the holder listening at `socket_path`, which a holder's child finds in
    /// [`SOCKET_ENV`](crate::paths::SOCKET_ENV), and completes the handshake as
    /// [`Role::LinkShim`].
    pub fn connect(socket_path: impl AsRef<Path>) -> Result<Self, ClientError> {
        let (reader, writer, _) = handshake(socket_path.as_ref(), Role::LinkShim)?;
        Ok(Self {
            reader,
            writer,
            received: VecDeque::new(),
            broken: false,
        })
    }

    /// Sends Steady a frame, and returns once the holder has queued it durably.
    ///
    /// If waiting for the holder's acknowledgement fails or times out, the connection is closed
    /// so a delayed acknowledgement cannot desynchronize subsequent calls; reconnect to continue.
    pub fn send(&mut self, frame: &[u8]) -> Result<(), ClientError> {
        self.send_with_timeout(frame, QUEUE_TIMEOUT)
    }

    /// Sends Steady a frame and waits up to `timeout` for the holder to confirm it is queued.
    pub fn send_with_timeout(
        &mut self,
        frame: &[u8],
        timeout: Duration,
    ) -> Result<(), ClientError> {
        if self.broken {
            return Err(ClientError::NotQueued);
        }
        if frame.len() > MAX_LINK_FRAME_LEN {
            return Err(ClientError::LinkFrameTooLarge { len: frame.len() });
        }
        if let Err(err) = self.writer.send(&ClientMessage::LinkFrame {
            bytes: frame.to_vec(),
        }) {
            self.fail_connection();
            return Err(err);
        }
        let deadline = Instant::now() + timeout;
        loop {
            match self.reader.read_until(Some(deadline)) {
                Ok(Some(HolderMessage::LinkQueued)) => return Ok(()),
                Ok(Some(HolderMessage::LinkReply { bytes })) => self.received.push_back(bytes),
                Ok(Some(other)) => {
                    self.fail_connection();
                    return Err(unexpected(&other, "LinkQueued"));
                }
                Ok(None) => {
                    self.fail_connection();
                    return Err(ClientError::NotQueued);
                }
                Err(err) => {
                    self.fail_connection();
                    return Err(err);
                }
            }
        }
    }

    /// Waits up to `timeout` for Steady's next frame, or returns `Ok(None)` when the holder
    /// closes the connection.
    pub fn next_frame_timeout(
        &mut self,
        timeout: Duration,
    ) -> Result<Option<Vec<u8>>, ClientError> {
        if self.broken {
            return Err(ClientError::NotQueued);
        }
        if let Some(frame) = self.received.pop_front() {
            return Ok(Some(frame));
        }
        match self.reader.next_message_timeout(timeout)? {
            Some(HolderMessage::LinkReply { bytes }) => Ok(Some(bytes)),
            Some(other) => Err(unexpected(&other, "LinkReply")),
            None => Ok(None),
        }
    }

    /// Splits this link client into independent reading and writing halves.
    pub fn split(self) -> (LinkReader, LinkWriter) {
        (
            LinkReader {
                reader: self.reader,
                received: self.received,
            },
            LinkWriter {
                writer: self.writer,
            },
        )
    }

    /// Shuts down the underlying Unix socket connection cleanly.
    pub fn close(self) {
        self.writer.shutdown();
    }

    fn fail_connection(&mut self) {
        self.broken = true;
        self.received.clear();
        self.writer.shutdown();
    }
}

impl LinkReader {
    /// Blocks until the next message arrives from the holder, or returns `Ok(None)` on EOF.
    pub fn next_message(&mut self) -> Result<Option<LinkMessage>, ClientError> {
        if let Some(frame) = self.received.pop_front() {
            return Ok(Some(LinkMessage::Frame(frame)));
        }
        match self.reader.next_message()? {
            Some(HolderMessage::LinkQueued) => Ok(Some(LinkMessage::Queued)),
            Some(HolderMessage::LinkReply { bytes }) => Ok(Some(LinkMessage::Frame(bytes))),
            Some(other) => Err(unexpected(&other, "LinkQueued or LinkReply")),
            None => Ok(None),
        }
    }

    /// Waits up to `timeout` for the next message from the holder, returning
    /// [`ClientError::TimedOut`] if none arrives in time.
    pub fn next_message_timeout(
        &mut self,
        timeout: Duration,
    ) -> Result<Option<LinkMessage>, ClientError> {
        if let Some(frame) = self.received.pop_front() {
            return Ok(Some(LinkMessage::Frame(frame)));
        }
        match self.reader.next_message_timeout(timeout)? {
            Some(HolderMessage::LinkQueued) => Ok(Some(LinkMessage::Queued)),
            Some(HolderMessage::LinkReply { bytes }) => Ok(Some(LinkMessage::Frame(bytes))),
            Some(other) => Err(unexpected(&other, "LinkQueued or LinkReply")),
            None => Ok(None),
        }
    }
}

impl LinkWriter {
    /// Sends Steady a link frame without waiting for the holder's [`LinkMessage::Queued`]
    /// confirmation, which arrives on [`LinkReader`].
    pub fn send_frame(&self, frame: &[u8]) -> Result<(), ClientError> {
        if frame.len() > MAX_LINK_FRAME_LEN {
            return Err(ClientError::LinkFrameTooLarge { len: frame.len() });
        }
        self.writer.send(&ClientMessage::LinkFrame {
            bytes: frame.to_vec(),
        })
    }

    /// Shuts down both directions of the holder socket, unblocking any concurrent [`LinkReader`].
    pub fn shutdown(&self) {
        self.writer.shutdown();
    }
}

/// Connects to a holder as `role` and completes the `Hello`/`Welcome` handshake. Returns the
/// connection's halves and the holder's protocol version.
fn handshake(
    socket_path: &Path,
    role: Role,
) -> Result<(HolderReader, HolderWriter, u32), ClientError> {
    let stream = UnixStream::connect(socket_path)?;
    let writer_stream = stream.try_clone()?;
    let writer = HolderWriter {
        stream: Arc::new(Mutex::new(writer_stream)),
    };
    let mut reader = HolderReader {
        stream,
        decoder: Decoder::new(),
        buf: vec![0u8; READ_BUF_LEN],
        last_timeout: None,
        snapshot: Vec::new(),
    };

    writer.send(&ClientMessage::Hello {
        protocol_version: PROTOCOL_VERSION,
        role,
    })?;

    match reader.next_message_timeout(HANDSHAKE_TIMEOUT)? {
        Some(HolderMessage::Welcome { protocol_version }) => Ok((reader, writer, protocol_version)),
        Some(HolderMessage::Rejected {
            protocol_version,
            reason,
        }) => Err(ClientError::Rejected {
            protocol_version,
            reason,
        }),
        Some(other) => Err(unexpected(&other, "Welcome or Rejected after Hello")),
        None => Err(ClientError::UnexpectedEof),
    }
}

/// The error for a message the holder shouldn't have sent here.
fn unexpected(message: &HolderMessage, expected: &str) -> ClientError {
    ClientError::Protocol(ProtocolError::Malformed {
        tag: message.tag(),
        detail: format!("expected {expected}, got {message:?}"),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn reader(stream: UnixStream) -> HolderReader {
        HolderReader {
            stream,
            decoder: Decoder::new(),
            buf: vec![0u8; READ_BUF_LEN],
            last_timeout: None,
            snapshot: Vec::new(),
        }
    }

    #[test]
    fn the_parts_of_a_snapshot_arrive_as_one() {
        let part = |more, bytes: &[u8]| HolderMessage::Snapshot {
            size: PtySize::new(80, 24).unwrap(),
            resync: true,
            more,
            answers: 1,
            bytes: bytes.to_vec(),
        };
        let (stream, mut holder) = UnixStream::pair().unwrap();
        let mut reader = reader(stream);
        let mut send = |message| {
            holder
                .write_all(&protocol::encode(&message).unwrap())
                .unwrap();
        };
        send(part(true, b"first, "));
        // Running out of time in between loses nothing.
        assert!(matches!(
            reader.next_message_timeout(Duration::from_millis(10)),
            Err(ClientError::TimedOut)
        ));
        send(part(true, b"second, "));
        send(part(false, b"third"));
        send(part(false, b"another"));
        let timeout = Duration::from_secs(10);
        for expected in [&b"first, second, third"[..], b"another"] {
            assert_eq!(
                reader.next_message_timeout(timeout).unwrap(),
                Some(part(false, expected))
            );
        }
    }

    #[test]
    fn timed_reads_drain_buffered_messages_then_eof_after_the_holder_closes() {
        let (stream, mut holder) = UnixStream::pair().unwrap();
        let message = HolderMessage::Welcome {
            protocol_version: PROTOCOL_VERSION,
        };
        holder
            .write_all(&protocol::encode(&message).unwrap())
            .unwrap();
        drop(holder);

        let mut reader = reader(stream);
        let timeout = Duration::from_secs(10);
        assert_eq!(reader.next_message_timeout(timeout).unwrap(), Some(message));
        assert_eq!(reader.next_message_timeout(timeout).unwrap(), None);
    }

    fn link_client_pair() -> (LinkClient, UnixStream) {
        let (stream, holder) = UnixStream::pair().unwrap();
        let writer_stream = stream.try_clone().unwrap();
        let client = LinkClient {
            reader: reader(stream),
            writer: HolderWriter {
                stream: Arc::new(Mutex::new(writer_stream)),
            },
            received: VecDeque::new(),
            broken: false,
        };
        (client, holder)
    }

    #[test]
    fn link_client_split_allows_concurrent_reads_and_writes_and_preserves_buffered_frames() {
        let (mut client, mut holder) = link_client_pair();
        // Queue a reply before LinkQueued so `send` buffers it in `received`.
        holder
            .write_all(
                &protocol::encode(&HolderMessage::LinkReply {
                    bytes: b"cached".to_vec(),
                })
                .unwrap(),
            )
            .unwrap();
        holder
            .write_all(&protocol::encode(&HolderMessage::LinkQueued).unwrap())
            .unwrap();
        client.send(b"first").unwrap();

        // Drain the first frame sent by client on holder side.
        let mut decoder = Decoder::<ClientMessage>::new();
        let mut buf = [0u8; 256];
        let n = holder.read(&mut buf).unwrap();
        decoder.push(&buf[..n]);
        assert_eq!(
            decoder.next_message().unwrap(),
            Some(ClientMessage::LinkFrame {
                bytes: b"first".to_vec()
            })
        );

        let (mut link_reader, link_writer) = client.split();
        // Buffered frame arrives first without hitting the socket.
        assert_eq!(
            link_reader
                .next_message_timeout(Duration::from_secs(2))
                .unwrap(),
            Some(LinkMessage::Frame(b"cached".to_vec()))
        );

        // Concurrent send via LinkWriter and receive via LinkReader.
        let writer_clone = link_writer.clone();
        let sender = std::thread::spawn(move || {
            writer_clone.send_frame(b"second").unwrap();
        });
        let n = holder.read(&mut buf).unwrap();
        decoder.push(&buf[..n]);
        assert_eq!(
            decoder.next_message().unwrap(),
            Some(ClientMessage::LinkFrame {
                bytes: b"second".to_vec()
            })
        );
        sender.join().unwrap();

        holder
            .write_all(&protocol::encode(&HolderMessage::LinkQueued).unwrap())
            .unwrap();
        holder
            .write_all(
                &protocol::encode(&HolderMessage::LinkReply {
                    bytes: b"reply".to_vec(),
                })
                .unwrap(),
            )
            .unwrap();

        assert_eq!(
            link_reader
                .next_message_timeout(Duration::from_secs(2))
                .unwrap(),
            Some(LinkMessage::Queued)
        );
        assert_eq!(
            link_reader
                .next_message_timeout(Duration::from_secs(2))
                .unwrap(),
            Some(LinkMessage::Frame(b"reply".to_vec()))
        );

        // Oversized frames are rejected without breaking the writer.
        assert!(matches!(
            link_writer.send_frame(&vec![0u8; MAX_LINK_FRAME_LEN + 1]),
            Err(ClientError::LinkFrameTooLarge { .. })
        ));

        // Shutting down the writer unblocks a concurrent reader cleanly.
        drop(holder);
        assert_eq!(link_reader.next_message().unwrap(), None);
    }

    #[test]
    fn link_client_closes_connection_after_send_timeout_to_prevent_protocol_desync() {
        let (mut client, mut holder) = link_client_pair();
        assert!(matches!(
            client.send_with_timeout(b"slow", Duration::from_millis(20)),
            Err(ClientError::TimedOut)
        ));
        // Even if the holder later sends a delayed LinkQueued, reusing the client must fail
        // rather than accepting the stale ack for a subsequent frame.
        let _ = holder.write_all(&protocol::encode(&HolderMessage::LinkQueued).unwrap());
        assert!(client.send(b"after-timeout").is_err());
        assert!(
            client
                .next_frame_timeout(Duration::from_millis(50))
                .is_err()
        );
    }
}
