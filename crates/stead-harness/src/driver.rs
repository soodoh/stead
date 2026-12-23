//! Thin async stream driver generic over [`AsyncRead`] and [`AsyncWrite`].
//!
//! [`Driver`] connects any sans-IO [`Adapter`] to real async byte streams (for example
//! holder streams in Steady or in-memory `tokio::io::duplex` streams in tests) without
//! ever spawning processes (ADR 0014).

use std::collections::VecDeque;
use std::fmt;
use std::io;

use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

use crate::adapter::{
    Adapter, AdapterOutput, ClockTick, ExitRequest, OutputStream, StateBlob, StateError,
};
use crate::command::Command;
use crate::event::Event;
use crate::pi::PiEntries;

/// Default read buffer size used by [`Driver::new`]: 8 KiB.
pub const DEFAULT_READ_BUFFER_SIZE: usize = 8 * 1024;

/// One item yielded by [`Driver::next`].
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum DriverEvent {
    /// A normalized Harness [`Event`] emitted by the adapter.
    Event(Event),
    /// The adapter requested that the Harness process be terminated.
    ExitRequested(ExitRequest),
    /// A running pi's session entries, which the pi adapter was asked for.
    Entries(PiEntries),
}

/// Error returned by [`Driver`] operations.
#[derive(Debug)]
#[non_exhaustive]
pub enum DriverError {
    /// Reading from the Harness output stream failed.
    Read(io::Error),
    /// Writing to or flushing the Harness input stream failed.
    Write(io::Error),
    /// The Harness input stream returned `Ok(0)` before all pending bytes were written.
    WriteZero,
    /// Saving state was attempted while the driver still held buffered events or unwritten
    /// bytes that would be omitted from the adapter's serialized [`StateBlob`].
    PendingOutput,
    /// Serializing the underlying adapter's state failed.
    State(StateError),
}

impl fmt::Display for DriverError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Read(err) => write!(f, "failed to read from harness output stream: {err}"),
            Self::Write(err) => write!(f, "failed to write to harness input stream: {err}"),
            Self::WriteZero => f.write_str("harness input stream closed before write completed"),
            Self::PendingOutput => f.write_str(
                "cannot save state while driver holds unflushed writes or pending events",
            ),
            Self::State(err) => write!(f, "failed to serialize adapter state: {err}"),
        }
    }
}

impl std::error::Error for DriverError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Read(err) | Self::Write(err) => Some(err),
            Self::State(err) => Some(err),
            Self::WriteZero | Self::PendingOutput => None,
        }
    }
}

/// Async stream driver that runs any sans-IO [`Adapter`] over an [`AsyncRead`] (stdout)
/// and an [`AsyncWrite`] (stdin).
///
/// All write operations buffer pending bytes internally so [`Driver::next`] remains
/// cancel-safe when polled inside `tokio::select!`.
#[derive(Debug)]
pub struct Driver<A, R, W> {
    adapter: A,
    reader: R,
    writer: W,
    read_buf: Vec<u8>,
    write_buf: Vec<u8>,
    write_offset: usize,
    needs_flush: bool,
    pending_events: VecDeque<DriverEvent>,
    eof: bool,
}

impl<A, R, W> Driver<A, R, W>
where
    A: Adapter,
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin,
{
    /// Creates a new driver with [`DEFAULT_READ_BUFFER_SIZE`].
    pub fn new(adapter: A, reader: R, writer: W) -> Self {
        Self::with_read_buffer_size(adapter, reader, writer, DEFAULT_READ_BUFFER_SIZE)
    }

    /// Creates a new driver with a custom read buffer capacity (clamped to at least 1 byte).
    pub fn with_read_buffer_size(adapter: A, reader: R, writer: W, buffer_size: usize) -> Self {
        Self {
            adapter,
            reader,
            writer,
            read_buf: vec![0; buffer_size.max(1)],
            write_buf: Vec::new(),
            write_offset: 0,
            needs_flush: false,
            pending_events: VecDeque::new(),
            eof: false,
        }
    }

    /// Returns a shared reference to the underlying adapter.
    pub fn adapter(&self) -> &A {
        &self.adapter
    }

    /// Returns a mutable reference to the underlying adapter.
    pub fn adapter_mut(&mut self) -> &mut A {
        &mut self.adapter
    }

    /// Saves the underlying adapter's state into a versioned [`StateBlob`].
    ///
    /// Returns [`DriverError::PendingOutput`] if the driver currently holds buffered
    /// [`DriverEvent`]s or unwritten stdin bytes that are no longer inside the adapter's
    /// own queue, preventing silent state loss.
    pub fn save_state(&self) -> Result<StateBlob, DriverError> {
        if self.has_pending_events() || self.write_offset < self.write_buf.len() || self.needs_flush
        {
            return Err(DriverError::PendingOutput);
        }
        self.adapter.save_state().map_err(DriverError::State)
    }

    /// Returns `true` if the driver holds buffered [`DriverEvent`]s not yet returned by
    /// [`next`](Self::next).
    pub fn has_pending_events(&self) -> bool {
        !self.pending_events.is_empty()
    }

    /// Consumes the driver and returns its `(adapter, reader, writer)` parts.
    pub fn into_parts(self) -> (A, R, W) {
        (self.adapter, self.reader, self.writer)
    }

    /// Feeds stderr bytes into the adapter. Any outputs produced will be flushed and
    /// delivered on the next [`flush_writes`](Self::flush_writes) or [`next`](Self::next).
    pub fn feed_stderr(&mut self, bytes: &[u8]) {
        self.adapter.feed_output(OutputStream::Stderr, bytes);
    }

    /// Drains all currently queued adapter outputs, buffering any events for
    /// [`next`](Self::next) and writing + flushing every queued stdin write.
    pub async fn flush_writes(&mut self) -> Result<(), DriverError> {
        while let Some(output) = self.adapter.poll_output() {
            let _ = self.dispatch_output(output);
        }
        self.flush_write_buf().await
    }

    /// Delivers a [`Command`] to the adapter and flushes any resulting bytes to `writer`.
    pub async fn send_command(&mut self, command: Command) -> Result<(), DriverError> {
        self.adapter.handle_command(command);
        self.flush_writes().await
    }

    /// Advances the adapter's clock to `now` and flushes any resulting bytes to `writer`.
    pub async fn tick(&mut self, now: ClockTick) -> Result<(), DriverError> {
        self.adapter.tick(now);
        self.flush_writes().await
    }

    /// Drives the adapter forward until it emits the next [`DriverEvent`] or the input
    /// stream reaches EOF and no further events remain.
    ///
    /// Any pending stdin writes (including startup handshake bytes) are flushed before
    /// awaiting reads from the Harness output stream.
    pub async fn next(&mut self) -> Result<Option<DriverEvent>, DriverError> {
        loop {
            self.flush_write_buf().await?;

            if let Some(event) = self.pending_events.pop_front() {
                return Ok(Some(event));
            }

            while let Some(output) = self.adapter.poll_output() {
                if self.dispatch_output(output) {
                    break;
                }
            }

            self.flush_write_buf().await?;

            if let Some(event) = self.pending_events.pop_front() {
                return Ok(Some(event));
            }

            if self.eof {
                return Ok(None);
            }

            let read = self
                .reader
                .read(&mut self.read_buf)
                .await
                .map_err(DriverError::Read)?;
            if read == 0 {
                self.eof = true;
                self.adapter.finish_output(OutputStream::Stdout);
            } else {
                self.adapter
                    .feed_output(OutputStream::Stdout, &self.read_buf[..read]);
            }
        }
    }

    /// Routes one [`AdapterOutput`] into the write buffer or pending-event queue, returning
    /// `true` when a [`DriverEvent`] was queued.
    fn dispatch_output(&mut self, output: AdapterOutput) -> bool {
        match output {
            AdapterOutput::WriteBytes(write) => {
                self.queue_write(&write.bytes);
                false
            }
            AdapterOutput::Event { event } => {
                self.pending_events.push_back(DriverEvent::Event(event));
                true
            }
            AdapterOutput::RequestExit(request) => {
                self.pending_events
                    .push_back(DriverEvent::ExitRequested(request));
                true
            }
            AdapterOutput::Entries(entries) => {
                self.pending_events.push_back(DriverEvent::Entries(entries));
                true
            }
        }
    }

    fn queue_write(&mut self, bytes: &[u8]) {
        if !bytes.is_empty() {
            self.write_buf.extend_from_slice(bytes);
            self.needs_flush = true;
        }
    }

    async fn flush_write_buf(&mut self) -> Result<(), DriverError> {
        while self.write_offset < self.write_buf.len() {
            let written = self
                .writer
                .write(&self.write_buf[self.write_offset..])
                .await
                .map_err(DriverError::Write)?;
            if written == 0 {
                return Err(DriverError::WriteZero);
            }
            self.write_offset += written;
        }
        self.write_buf.clear();
        self.write_offset = 0;
        if self.needs_flush {
            self.writer.flush().await.map_err(DriverError::Write)?;
            self.needs_flush = false;
        }
        Ok(())
    }
}
