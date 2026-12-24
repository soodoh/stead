//! An in-memory transport: each connection the client dials is a pair of channels, whose
//! server end goes to the script runner.

use std::fmt;
use std::io::{self, Read, Write};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::time::Duration;

use serde_json::Value;
use stead_client::{Connection, Keepalive};

/// The scripts have no pings, and say themselves when a connection dies. So the client must not
/// act on its own, however long a busy machine takes to play one.
const NO_KEEPALIVE: Keepalive = Keepalive {
    ping_after: Duration::MAX,
    dead_after: Duration::MAX,
};

/// The client's side of a connection, read as a byte stream. An empty chunk is end of
/// file, which is how either end closes it.
struct ChannelReader {
    chunks: Receiver<Vec<u8>>,
    chunk: Vec<u8>,
    at: usize,
}

impl Read for ChannelReader {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if self.at == self.chunk.len() {
            match self.chunks.recv() {
                Ok(chunk) if !chunk.is_empty() => {
                    self.chunk = chunk;
                    self.at = 0;
                }
                _ => return Ok(0),
            }
        }
        let read = buf.len().min(self.chunk.len() - self.at);
        buf[..read].copy_from_slice(&self.chunk[self.at..self.at + read]);
        self.at += read;
        Ok(read)
    }
}

struct ChannelWriter(Sender<Vec<u8>>);

impl Write for ChannelWriter {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        self.0
            .send(buf.to_vec())
            .map_err(|_| io::Error::from(io::ErrorKind::BrokenPipe))?;
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// The server's end of one connection, as the script runner sees it.
pub struct ServerEnd {
    to_client: Sender<Vec<u8>>,
    from_client: Receiver<Vec<u8>>,
    buf: Vec<u8>,
}

/// What the client did on a connection, as far as the runner waited.
#[derive(Debug, PartialEq)]
pub enum Received {
    Frame(Value),
    /// A binary stream frame: its stream id and bytes.
    Stream(u32, Vec<u8>),
    Nothing,
    Closed,
}

impl fmt::Display for Received {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Frame(frame) => write!(f, "sent {frame}"),
            Self::Stream(stream_id, bytes) => {
                write!(f, "sent {bytes:02x?} on the stream {stream_id}")
            }
            Self::Nothing => f.write_str("sent nothing"),
            Self::Closed => f.write_str("closed the connection"),
        }
    }
}

impl ServerEnd {
    /// Sends one JSON control frame, exactly as the script spells it.
    pub fn send(&self, frame: &Value) {
        self.send_frame(0, &serde_json::to_vec(frame).unwrap());
    }

    /// Sends one binary stream frame.
    pub fn send_stream(&self, stream_id: u32, bytes: &[u8]) {
        self.send_frame(1, &[&stream_id.to_be_bytes(), bytes].concat());
    }

    fn send_frame(&self, kind: u8, payload: &[u8]) {
        let len = u32::try_from(payload.len() + 1).unwrap();
        let mut bytes = len.to_be_bytes().to_vec();
        bytes.push(kind);
        bytes.extend_from_slice(payload);
        // The client may already have closed its end; the script then fails on its next
        // expected frame.
        let _ = self.to_client.send(bytes);
    }

    /// The next frame the client sent, a control frame as raw JSON, waiting up to `timeout`.
    pub fn receive(&mut self, timeout: Duration) -> Result<Received, String> {
        loop {
            if let Some(frame) = self.take_frame()? {
                return Ok(frame);
            }
            match self.from_client.recv_timeout(timeout) {
                Ok(chunk) => self.buf.extend_from_slice(&chunk),
                Err(RecvTimeoutError::Timeout) => return Ok(Received::Nothing),
                Err(RecvTimeoutError::Disconnected) => return Ok(Received::Closed),
            }
        }
    }

    fn take_frame(&mut self) -> Result<Option<Received>, String> {
        let Some((prefix, rest)) = self.buf.split_first_chunk::<4>() else {
            return Ok(None);
        };
        let len = u32::from_be_bytes(*prefix) as usize;
        let Some(frame) = rest.get(..len) else {
            return Ok(None);
        };
        let (&kind, payload) = frame
            .split_first()
            .ok_or("the client sent an empty frame")?;
        let received = match kind {
            0 => serde_json::from_slice(payload)
                .map(Received::Frame)
                .map_err(|err| format!("the client sent a frame that isn't JSON: {err}"))?,
            1 => {
                let (stream_id, bytes) = payload
                    .split_first_chunk::<4>()
                    .ok_or("the client sent a stream frame without a stream id")?;
                Received::Stream(u32::from_be_bytes(*stream_id), bytes.to_vec())
            }
            kind => return Err(format!("the client sent a frame of kind {kind}")),
        };
        self.buf.drain(..4 + len);
        Ok(Some(received))
    }

    /// Closes the connection: the client reads end of file.
    pub fn close(self) {
        let _ = self.to_client.send(Vec::new());
    }
}

/// A dialer for the client, and where the server end of each connection it dials arrives.
pub fn dialer() -> (
    impl FnMut() -> io::Result<Connection> + Send + 'static,
    Receiver<ServerEnd>,
) {
    let (accepted, connections) = mpsc::channel();
    let dial = move || {
        let (to_client, client_reads) = mpsc::channel();
        let (client_writes, from_client) = mpsc::channel();
        let closer = to_client.clone();
        let server_end = ServerEnd {
            to_client,
            from_client,
            buf: Vec::new(),
        };
        accepted
            .send(server_end)
            .map_err(|_| io::Error::from(io::ErrorKind::ConnectionRefused))?;
        let reader = ChannelReader {
            chunks: client_reads,
            chunk: Vec::new(),
            at: 0,
        };
        Ok(
            Connection::new(reader, ChannelWriter(client_writes), move || {
                let _ = closer.send(Vec::new());
            })
            .with_keepalive(NO_KEEPALIVE),
        )
    };
    (dial, connections)
}
