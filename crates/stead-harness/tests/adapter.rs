//! Public-seam tests for the sans-IO [`Adapter`] contract and versioned [`StateBlob`].

use std::collections::VecDeque;
use std::time::Duration;

use serde::{Deserialize, Serialize};
use serde_json::json;
use stead_harness::adapter::{
    Adapter, AdapterOutput, ClockTick, ExitRequest, OutputStream, STATE_BLOB_ENVELOPE_VERSION,
    StateBlob, StateError, WriteBytes,
};
use stead_harness::capabilities::{
    Capabilities, Capability, HarnessVersion, NativeSessionSynthesis, TestedVersionRange,
};
use stead_harness::command::{Command, CommandBody, CommandId, ContentBlock};
use stead_harness::event::{Event, EventKind, MessageId, NativeSessionId, TurnOutcome};
use stead_harness::launch::{HeadlessLaunchRequest, HeadlessSession, LaunchError, LaunchSpec};

/// Minimal line-oriented adapter used to verify the sans-IO contract and resume property
/// purely through the public [`Adapter`] trait.
#[derive(Debug, Clone, Serialize, Deserialize)]
struct LineEchoAdapter {
    partial_line: String,
    active_turn: bool,
    deadline: Option<ClockTick>,
    pending: VecDeque<AdapterOutput>,
}

impl LineEchoAdapter {
    fn new() -> Self {
        Self {
            partial_line: String::new(),
            active_turn: false,
            deadline: None,
            pending: VecDeque::new(),
        }
    }

    fn process_line(&mut self, line: &str) {
        if let Some(id) = line.strip_prefix("READY:") {
            self.pending.push_back(AdapterOutput::event(Event::new(
                EventKind::SessionStarted {
                    session_id: NativeSessionId::new(id),
                    harness_version: Some("1.0.0".to_owned()),
                    capabilities: self.static_capabilities(),
                },
            )));
        } else if let Some(text) = line.strip_prefix("TEXT:") {
            if !self.active_turn {
                self.active_turn = true;
                self.pending
                    .push_back(AdapterOutput::event(Event::new(EventKind::TurnStarted)));
            }
            self.pending.push_back(AdapterOutput::event(Event::new(
                EventKind::AssistantTextDelta {
                    message_id: MessageId::new("m1"),
                    delta: text.to_owned(),
                },
            )));
        } else if line == "DONE" {
            self.active_turn = false;
            self.deadline = None;
            self.pending
                .push_back(AdapterOutput::event(Event::new(EventKind::TurnFinished {
                    outcome: TurnOutcome::Completed,
                })));
        } else if !line.is_empty() {
            self.pending
                .push_back(AdapterOutput::event(Event::new(EventKind::Unrecognized {
                    wire_type: None,
                    raw: json!(line),
                })));
        }
    }
}

impl Adapter for LineEchoAdapter {
    const ID: &'static str = "test-line-echo";
    const STATE_VERSION: u32 = 1;

    fn static_capabilities(&self) -> Capabilities {
        Capabilities::from_iter([Capability::Streaming, Capability::Interrupt])
    }

    fn tested_versions(&self) -> TestedVersionRange {
        TestedVersionRange::bounded(HarnessVersion::new(1, 0, 0), HarnessVersion::new(1, 9, 0))
    }

    fn headless_launch_spec(
        &self,
        request: &HeadlessLaunchRequest,
    ) -> Result<LaunchSpec, LaunchError> {
        let mut spec = LaunchSpec::new(
            request.binary.clone().unwrap_or_else(|| "line-echo".into()),
            request.cwd.clone(),
        );
        match &request.session {
            HeadlessSession::New { session_id } => {
                if let Some(id) = session_id {
                    spec.args.push(format!("--session-id={id}"));
                }
            }
            HeadlessSession::Resume { session_id } => {
                spec.args.push(format!("--resume={session_id}"));
            }
        }
        spec.env = request.env.clone();
        Ok(spec)
    }

    fn feed_output(&mut self, stream: OutputStream, bytes: &[u8]) {
        if stream != OutputStream::Stdout {
            return;
        }
        let text = String::from_utf8_lossy(bytes);
        self.partial_line.push_str(&text);
        while let Some(newline) = self.partial_line.find('\n') {
            let line: String = self.partial_line.drain(..=newline).collect();
            let line = line.trim_end_matches(['\r', '\n']);
            self.process_line(line);
        }
    }

    fn handle_command(&mut self, command: Command) {
        match command.body {
            CommandBody::Prompt { content } => {
                let mut payload = String::from("PROMPT:");
                for block in content {
                    if let ContentBlock::Text { text } = block {
                        payload.push_str(&text);
                    }
                }
                payload.push('\n');
                self.pending
                    .push_back(AdapterOutput::write_for_command(command.id, payload));
            }
            CommandBody::Interrupt => {
                self.deadline = Some(ClockTick::from_unix_millis(5_000));
                self.pending
                    .push_back(AdapterOutput::write_for_command(command.id, b"INTERRUPT\n"));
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
                .push_back(AdapterOutput::RequestExit(ExitRequest {
                    reason: "interrupt timeout".to_owned(),
                    force: true,
                }));
        }
    }

    fn next_tick(&self) -> Option<ClockTick> {
        self.deadline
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

#[test]
fn state_blob_roundtrips_and_validates_envelope_adapter_and_version() {
    #[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
    struct SampleState {
        partial: String,
        pending_ids: Vec<u64>,
    }

    let original = SampleState {
        partial: "{\"type\":\"ass".to_owned(),
        pending_ids: vec![1, 2],
    };

    let blob = StateBlob::encode("claude", 1, &original).expect("encode state");
    assert_eq!(blob.envelope_version, STATE_BLOB_ENVELOPE_VERSION);
    assert_eq!(blob.adapter_id, "claude");
    assert_eq!(blob.state_version, 1);

    let bytes = blob.to_bytes().expect("serialize blob to bytes");
    let parsed = StateBlob::from_bytes(&bytes).expect("parse blob from bytes");
    assert_eq!(parsed, blob);

    let decoded: SampleState = parsed.decode("claude", 1).expect("decode state");
    assert_eq!(decoded, original);

    // Mismatched adapter id
    assert_eq!(
        parsed.decode::<SampleState>("pi", 1),
        Err(StateError::AdapterMismatch {
            expected: "pi".to_owned(),
            found: "claude".to_owned(),
        })
    );

    // Unsupported state version
    assert_eq!(
        parsed.decode::<SampleState>("claude", 2),
        Err(StateError::UnsupportedStateVersion {
            adapter_id: "claude".to_owned(),
            expected: 2,
            found: 1,
        })
    );

    // Unsupported envelope version
    let mut bad_envelope = parsed.clone();
    bad_envelope.envelope_version = STATE_BLOB_ENVELOPE_VERSION + 1;
    let bad_bytes = serde_json::to_vec(&bad_envelope).unwrap();
    assert_eq!(
        StateBlob::from_bytes(&bad_bytes),
        Err(StateError::UnsupportedEnvelopeVersion {
            expected: STATE_BLOB_ENVELOPE_VERSION,
            found: STATE_BLOB_ENVELOPE_VERSION + 1,
        })
    );

    // Corrupt bytes
    assert!(matches!(
        StateBlob::from_bytes(b"not-json"),
        Err(StateError::InvalidFormat(_))
    ));

    // Corrupt payload shape
    let mut bad_payload = parsed;
    bad_payload.payload = json!({ "unexpected": true });
    assert!(matches!(
        bad_payload.decode::<SampleState>("claude", 1),
        Err(StateError::InvalidPayload(_))
    ));
}

#[test]
fn adapter_output_and_clock_tick_roundtrip() {
    let tick = ClockTick::from_unix_millis(1_700_000_000_000);
    let later = tick
        .checked_add(Duration::from_secs(30))
        .expect("no overflow");
    assert_eq!(later.duration_since(tick), Some(Duration::from_secs(30)));
    assert_eq!(tick.duration_since(later), None);

    let encoded_tick = serde_json::to_value(tick).unwrap();
    assert_eq!(encoded_tick, json!(1_700_000_000_000_i64));
    assert_eq!(
        serde_json::from_value::<ClockTick>(encoded_tick).unwrap(),
        tick
    );

    let outputs = [
        AdapterOutput::event(Event::new(EventKind::TurnStarted)),
        AdapterOutput::WriteBytes(WriteBytes {
            command_id: Some(CommandId::new("cmd-9")),
            bytes: b"hello\n".to_vec(),
        }),
        AdapterOutput::write_protocol(b"init\n"),
        AdapterOutput::RequestExit(ExitRequest {
            reason: "timed out".to_owned(),
            force: true,
        }),
    ];
    for output in outputs {
        let value = serde_json::to_value(&output).expect("serialize output");
        let decoded: AdapterOutput = serde_json::from_value(value).expect("deserialize output");
        assert_eq!(decoded, output);
    }
}

#[test]
fn adapter_resume_across_every_byte_boundary_matches_uninterrupted_pass() {
    let transcript = b"READY:sess-42\nTEXT:hello \nTEXT:world\nDONE\n";

    // Reference pass with no interruption
    let mut uninterrupted = LineEchoAdapter::new();
    assert_eq!(
        uninterrupted.native_session_synthesis(),
        NativeSessionSynthesis::Unsupported
    );
    uninterrupted.feed_output(OutputStream::Stdout, transcript);
    let expected = uninterrupted.drain_outputs();
    assert_eq!(expected.len(), 5);

    // Cut at every single byte offset, serialize to bytes, restore, and continue.
    for split in 0..=transcript.len() {
        let (first, second) = transcript.split_at(split);
        let mut adapter = LineEchoAdapter::new();
        adapter.feed_output(OutputStream::Stdout, first);
        let mut actual = adapter.drain_outputs();

        let blob_bytes = adapter.save_state().unwrap().to_bytes().unwrap();
        let restored_blob = StateBlob::from_bytes(&blob_bytes).unwrap();
        let mut restored = LineEchoAdapter::restore_state(&restored_blob).unwrap();

        restored.feed_output(OutputStream::Stdout, second);
        actual.extend(restored.drain_outputs());
        assert_eq!(actual, expected, "mismatch when resuming at byte {split}");
    }
}

#[test]
fn adapter_handles_commands_ticks_and_eof() {
    let mut adapter = LineEchoAdapter::new();
    adapter.handle_command(Command::prompt_text(CommandId::new("c1"), "hi"));
    assert_eq!(
        adapter.drain_outputs(),
        vec![AdapterOutput::write_for_command(
            CommandId::new("c1"),
            b"PROMPT:hi\n"
        )]
    );

    adapter.handle_command(Command::interrupt(CommandId::new("c2")));
    assert_eq!(
        adapter.next_tick(),
        Some(ClockTick::from_unix_millis(5_000))
    );
    assert_eq!(
        adapter.drain_outputs(),
        vec![AdapterOutput::write_for_command(
            CommandId::new("c2"),
            b"INTERRUPT\n"
        )]
    );

    // Before deadline: no exit requested.
    adapter.tick(ClockTick::from_unix_millis(4_999));
    assert!(adapter.drain_outputs().is_empty());

    // At deadline: exit requested.
    adapter.tick(ClockTick::from_unix_millis(5_000));
    assert_eq!(
        adapter.drain_outputs(),
        vec![AdapterOutput::RequestExit(ExitRequest {
            reason: "interrupt timeout".to_owned(),
            force: true,
        })]
    );

    // EOF mid-turn emits interrupted TurnFinished.
    adapter.feed_output(OutputStream::Stdout, b"TEXT:partial\n");
    let _ = adapter.drain_outputs();
    adapter.finish_output(OutputStream::Stdout);
    assert_eq!(
        adapter.drain_outputs(),
        vec![AdapterOutput::event(Event::new(EventKind::TurnFinished {
            outcome: TurnOutcome::Interrupted,
        }))]
    );
}
