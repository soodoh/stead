//! Public-seam tests for the generic async [`Driver`] over `AsyncRead` and `AsyncWrite`.

use std::collections::VecDeque;
use std::io;
use std::pin::Pin;
use std::task::{Context, Poll};

use serde::{Deserialize, Serialize};
use stead_harness::adapter::{
    Adapter, AdapterOutput, ClockTick, ExitRequest, OutputStream, StateBlob, StateError,
};
use stead_harness::capabilities::{Capabilities, Capability, TestedVersionRange};
use stead_harness::command::{Command, CommandBody, CommandId, ContentBlock};
use stead_harness::driver::{Driver, DriverError, DriverEvent};
use stead_harness::event::{Event, EventKind, MessageId, NativeSessionId, TurnOutcome};
use stead_harness::launch::{HeadlessLaunchRequest, LaunchError, LaunchSpec};
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncWrite, AsyncWriteExt, BufReader, ReadBuf};

/// Toy adapter that queues a startup handshake on construction, parses line-delimited
/// responses, tracks a turn and a deadline, and supports full state round-trips.
#[derive(Debug, Clone, Serialize, Deserialize)]
struct HandshakeLineAdapter {
    partial: String,
    active_turn: bool,
    deadline: Option<ClockTick>,
    pending: VecDeque<AdapterOutput>,
}

impl HandshakeLineAdapter {
    fn new() -> Self {
        let mut pending = VecDeque::new();
        pending.push_back(AdapterOutput::write_protocol(b"INIT\n"));
        Self {
            partial: String::new(),
            active_turn: false,
            deadline: None,
            pending,
        }
    }

    fn handle_line(&mut self, line: &str) {
        if let Some(id) = line.strip_prefix("STARTED:") {
            self.pending.push_back(AdapterOutput::event(Event::new(
                EventKind::SessionStarted {
                    session_id: NativeSessionId::new(id),
                    harness_version: Some("1.0.0".to_owned()),
                    capabilities: self.static_capabilities(),
                },
            )));
        } else if let Some(delta) = line.strip_prefix("DELTA:") {
            if !self.active_turn {
                self.active_turn = true;
                self.pending
                    .push_back(AdapterOutput::event(Event::new(EventKind::TurnStarted)));
            }
            self.pending.push_back(AdapterOutput::event(Event::new(
                EventKind::AssistantTextDelta {
                    message_id: MessageId::new("msg-1"),
                    delta: delta.to_owned(),
                },
            )));
        } else if line == "END" {
            self.active_turn = false;
            self.deadline = None;
            self.pending
                .push_back(AdapterOutput::event(Event::new(EventKind::TurnFinished {
                    outcome: TurnOutcome::Completed,
                })));
        }
    }
}

impl Adapter for HandshakeLineAdapter {
    const ID: &'static str = "test-driver-adapter";
    const STATE_VERSION: u32 = 1;

    fn static_capabilities(&self) -> Capabilities {
        Capabilities::from_iter([Capability::Streaming, Capability::Interrupt])
    }

    fn tested_versions(&self) -> TestedVersionRange {
        TestedVersionRange::untested()
    }

    fn headless_launch_spec(
        &self,
        request: &HeadlessLaunchRequest,
    ) -> Result<LaunchSpec, LaunchError> {
        Ok(LaunchSpec::new("fake", request.cwd.clone()))
    }

    fn feed_output(&mut self, stream: OutputStream, bytes: &[u8]) {
        if stream != OutputStream::Stdout {
            return;
        }
        self.partial.push_str(&String::from_utf8_lossy(bytes));
        while let Some(pos) = self.partial.find('\n') {
            let line: String = self.partial.drain(..=pos).collect();
            self.handle_line(line.trim_end_matches(['\r', '\n']));
        }
    }

    fn handle_command(&mut self, command: Command) {
        match command.body {
            CommandBody::Prompt { content } => {
                let mut text = String::new();
                for block in content {
                    if let ContentBlock::Text { text: t } = block {
                        text.push_str(&t);
                    }
                }
                self.pending.push_back(AdapterOutput::write_for_command(
                    command.id,
                    format!("SAY:{text}\n"),
                ));
            }
            CommandBody::Interrupt => {
                self.deadline = Some(ClockTick::from_unix_millis(10_000));
                self.pending
                    .push_back(AdapterOutput::write_for_command(command.id, b"STOP\n"));
            }
            _ => {}
        }
    }

    fn tick(&mut self, now: ClockTick) {
        if let Some(deadline) = self.deadline
            && now >= deadline
        {
            self.deadline = None;
            self.pending
                .push_back(AdapterOutput::request_exit("hung after interrupt", true));
        }
    }

    fn finish_output(&mut self, stream: OutputStream) {
        if stream == OutputStream::Stdout && self.active_turn {
            self.active_turn = false;
            self.pending
                .push_back(AdapterOutput::event(Event::new(EventKind::TurnFinished {
                    outcome: TurnOutcome::Interrupted,
                })));
        }
    }

    fn poll_output(&mut self) -> Option<AdapterOutput> {
        self.pending.pop_front()
    }

    fn save_state(&self) -> Result<StateBlob, StateError> {
        StateBlob::encode(Self::ID, Self::STATE_VERSION, self)
    }

    fn restore_state(blob: &StateBlob) -> Result<Self, StateError> {
        blob.decode(Self::ID, Self::STATE_VERSION)
    }
}

/// Custom `AsyncWrite` that accepts at most `max_chunk` bytes per write call, verifying
/// that [`Driver`] loops until every byte is written and flushed.
struct ChunkedWriter {
    max_chunk: usize,
    written: Vec<u8>,
    flushes: usize,
}

impl ChunkedWriter {
    fn new(max_chunk: usize) -> Self {
        Self {
            max_chunk,
            written: Vec::new(),
            flushes: 0,
        }
    }
}

impl AsyncWrite for ChunkedWriter {
    fn poll_write(
        mut self: Pin<&mut Self>,
        _cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        let take = buf.len().min(self.max_chunk);
        self.written.extend_from_slice(&buf[..take]);
        Poll::Ready(Ok(take))
    }

    fn poll_flush(mut self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        self.flushes += 1;
        Poll::Ready(Ok(()))
    }

    fn poll_shutdown(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Poll::Ready(Ok(()))
    }
}

/// Custom `AsyncWrite` that returns `Ok(0)` to verify `DriverError::WriteZero`.
struct ZeroWriter;

impl AsyncWrite for ZeroWriter {
    fn poll_write(
        self: Pin<&mut Self>,
        _cx: &mut Context<'_>,
        _buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        Poll::Ready(Ok(0))
    }

    fn poll_flush(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Poll::Ready(Ok(()))
    }

    fn poll_shutdown(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Poll::Ready(Ok(()))
    }
}

/// Custom `AsyncRead` that immediately fails with a fixed I/O error.
struct FailingReader;

impl AsyncRead for FailingReader {
    fn poll_read(
        self: Pin<&mut Self>,
        _cx: &mut Context<'_>,
        _buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        Poll::Ready(Err(io::Error::new(io::ErrorKind::BrokenPipe, "pipe broke")))
    }
}

#[tokio::test]
async fn driver_runs_handshake_commands_streaming_and_eof_over_duplex_streams() {
    let (harness_stdout_tx, driver_reader) = tokio::io::duplex(256);
    let (driver_writer, harness_stdin_rx) = tokio::io::duplex(256);

    // Spawn a simulated remote harness task talking over the duplex pipes.
    let remote = tokio::spawn(async move {
        let mut stdin = BufReader::new(harness_stdin_rx);
        let mut stdout = harness_stdout_tx;
        let mut line = String::new();

        // 1. Expect startup INIT handshake
        stdin.read_line(&mut line).await.unwrap();
        assert_eq!(line, "INIT\n");
        stdout.write_all(b"STARTED:sess-99\n").await.unwrap();
        stdout.flush().await.unwrap();

        // 2. Expect prompt command, reply in fragmented chunks
        line.clear();
        stdin.read_line(&mut line).await.unwrap();
        assert_eq!(line, "SAY:hello harness\n");
        for chunk in [b"DEL".as_slice(), b"TA:hi\nDE", b"LTA:!\nEND\n"] {
            stdout.write_all(chunk).await.unwrap();
            stdout.flush().await.unwrap();
        }

        // 3. Close stdout (EOF)
        drop(stdout);
    });

    // Use a tiny 3-byte read buffer to exercise split/partial reads.
    let mut driver =
        Driver::with_read_buffer_size(HandshakeLineAdapter::new(), driver_reader, driver_writer, 3);

    // First next() flushes startup INIT and reads STARTED.
    let first = driver.next().await.unwrap().expect("session started");
    assert_eq!(
        first,
        DriverEvent::Event(Event::new(EventKind::SessionStarted {
            session_id: NativeSessionId::new("sess-99"),
            harness_version: Some("1.0.0".to_owned()),
            capabilities: Capabilities::from_iter([Capability::Streaming, Capability::Interrupt]),
        }))
    );

    // Send a prompt command and drain all streamed events through EOF.
    driver
        .send_command(Command::prompt_text(
            CommandId::new("cmd-1"),
            "hello harness",
        ))
        .await
        .unwrap();

    let mut received = Vec::new();
    while let Some(ev) = driver.next().await.unwrap() {
        received.push(ev);
    }

    assert_eq!(
        received,
        vec![
            DriverEvent::Event(Event::new(EventKind::TurnStarted)),
            DriverEvent::Event(Event::new(EventKind::AssistantTextDelta {
                message_id: MessageId::new("msg-1"),
                delta: "hi".to_owned(),
            })),
            DriverEvent::Event(Event::new(EventKind::AssistantTextDelta {
                message_id: MessageId::new("msg-1"),
                delta: "!".to_owned(),
            })),
            DriverEvent::Event(Event::new(EventKind::TurnFinished {
                outcome: TurnOutcome::Completed,
            })),
        ]
    );

    // Calling next() again after EOF keeps returning Ok(None).
    assert_eq!(driver.next().await.unwrap(), None);
    remote.await.unwrap();
}

#[tokio::test]
async fn driver_handles_chunked_writes_ticks_and_eof_mid_turn() {
    let reader: &[u8] = b"DELTA:partial\n";
    let writer = ChunkedWriter::new(2);
    let mut driver = Driver::new(HandshakeLineAdapter::new(), reader, writer);

    // Flush startup handshake with 2-byte chunked writes.
    driver.flush_writes().await.unwrap();

    // Send interrupt and advance clock past deadline.
    driver
        .send_command(Command::interrupt(CommandId::new("cmd-int")))
        .await
        .unwrap();
    driver
        .tick(ClockTick::from_unix_millis(10_000))
        .await
        .unwrap();

    let exit_ev = driver.next().await.unwrap().expect("exit requested");
    assert_eq!(
        exit_ev,
        DriverEvent::ExitRequested(ExitRequest {
            reason: "hung after interrupt".to_owned(),
            force: true,
        })
    );

    // Drain streamed delta and EOF-triggered interrupted turn finish.
    let mut rest = Vec::new();
    while let Some(ev) = driver.next().await.unwrap() {
        rest.push(ev);
    }
    assert_eq!(
        rest,
        vec![
            DriverEvent::Event(Event::new(EventKind::TurnStarted)),
            DriverEvent::Event(Event::new(EventKind::AssistantTextDelta {
                message_id: MessageId::new("msg-1"),
                delta: "partial".to_owned(),
            })),
            DriverEvent::Event(Event::new(EventKind::TurnFinished {
                outcome: TurnOutcome::Interrupted,
            })),
        ]
    );

    let (_adapter, _reader, writer) = driver.into_parts();
    assert_eq!(writer.written, b"INIT\nSTOP\n");
    assert!(writer.flushes >= 2);
}

#[tokio::test]
async fn driver_save_and_restore_resumes_mid_line_on_new_stream() {
    let first_half: &[u8] = b"STARTED:s1\nDEL";
    let mut driver1 = Driver::new(
        HandshakeLineAdapter::new(),
        first_half,
        ChunkedWriter::new(64),
    );
    let ev1 = driver1.next().await.unwrap().expect("session started");
    assert!(matches!(
        ev1,
        DriverEvent::Event(Event {
            kind: EventKind::SessionStarted { .. },
            ..
        })
    ));
    // Read until EOF of the first chunk (captures "DEL" into adapter's partial buffer).
    assert_eq!(driver1.next().await.unwrap(), None);

    let saved_bytes = driver1.save_state().unwrap().to_bytes().unwrap();
    let restored_adapter =
        HandshakeLineAdapter::restore_state(&StateBlob::from_bytes(&saved_bytes).unwrap()).unwrap();

    let second_half: &[u8] = b"TA:resumed\nEND\n";
    let mut driver2 = Driver::new(restored_adapter, second_half, ChunkedWriter::new(64));

    let mut resumed_events = Vec::new();
    while let Some(ev) = driver2.next().await.unwrap() {
        resumed_events.push(ev);
    }
    assert_eq!(
        resumed_events,
        vec![
            DriverEvent::Event(Event::new(EventKind::TurnStarted)),
            DriverEvent::Event(Event::new(EventKind::AssistantTextDelta {
                message_id: MessageId::new("msg-1"),
                delta: "resumed".to_owned(),
            })),
            DriverEvent::Event(Event::new(EventKind::TurnFinished {
                outcome: TurnOutcome::Completed,
            })),
        ]
    );
}

#[tokio::test]
async fn driver_save_state_between_coalesced_events_preserves_remaining_events() {
    let coalesced: &[u8] = b"DELTA:one\nDELTA:two\nEND\n";
    let mut driver1 = Driver::new(
        HandshakeLineAdapter::new(),
        coalesced,
        ChunkedWriter::new(64),
    );

    // First next() reads the entire coalesced chunk, yielding TurnStarted while leaving
    // DELTA:one, DELTA:two, and END inside the adapter's own queue.
    let first = driver1.next().await.unwrap().expect("turn started");
    assert_eq!(
        first,
        DriverEvent::Event(Event::new(EventKind::TurnStarted))
    );
    assert!(!driver1.has_pending_events());

    let saved = driver1.save_state().unwrap().to_bytes().unwrap();
    let restored =
        HandshakeLineAdapter::restore_state(&StateBlob::from_bytes(&saved).unwrap()).unwrap();

    // Resume on an empty stream: the remaining queued events must still be emitted.
    let empty: &[u8] = b"";
    let mut driver2 = Driver::new(restored, empty, ChunkedWriter::new(64));
    let mut rest = Vec::new();
    while let Some(ev) = driver2.next().await.unwrap() {
        rest.push(ev);
    }
    assert_eq!(
        rest,
        vec![
            DriverEvent::Event(Event::new(EventKind::AssistantTextDelta {
                message_id: MessageId::new("msg-1"),
                delta: "one".to_owned(),
            })),
            DriverEvent::Event(Event::new(EventKind::AssistantTextDelta {
                message_id: MessageId::new("msg-1"),
                delta: "two".to_owned(),
            })),
            DriverEvent::Event(Event::new(EventKind::TurnFinished {
                outcome: TurnOutcome::Completed,
            })),
        ]
    );
}

#[tokio::test]
async fn driver_surfaces_read_and_write_zero_errors() {
    let reader: &[u8] = b"";
    let mut zero_driver = Driver::new(HandshakeLineAdapter::new(), reader, ZeroWriter);
    let err = zero_driver.flush_writes().await.unwrap_err();
    assert!(matches!(err, DriverError::WriteZero));

    let mut failing_driver = Driver::new(
        HandshakeLineAdapter::new(),
        FailingReader,
        ChunkedWriter::new(64),
    );
    let err = failing_driver.next().await.unwrap_err();
    assert!(matches!(err, DriverError::Read(_)));
}
