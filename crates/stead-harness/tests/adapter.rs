//! Public-seam tests for the sans-IO [`Adapter`] contract and versioned [`StateBlob`].

mod common;

use std::path::PathBuf;
use std::time::Duration;

use common::TestLineAdapter;
use serde::{Deserialize, Serialize};
use serde_json::json;
use stead_harness::adapter::{
    Adapter, AdapterOutput, ClockTick, ExitRequest, OutputStream, STATE_BLOB_ENVELOPE_VERSION,
    StateBlob, StateError, WriteBytes,
};
use stead_harness::capabilities::NativeSessionSynthesis;
use stead_harness::command::{Command, CommandId};
use stead_harness::event::{Event, EventKind, TurnCause, TurnOutcome};
use stead_harness::launch::{
    LaunchError, LaunchProfile, OneShotLaunchRequest, OutputError, ProbeKind, ProbeLaunchRequest,
    ProbeReport, SignInLaunchRequest,
};
use stead_harness::request::{AnswerError, QuestionAnswer, QuestionId, RequestId};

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
        AdapterOutput::event(Event::new(EventKind::TurnStarted {
            cause: TurnCause::Message,
        })),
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
    let transcript = b"STARTED:sess-42\nDELTA:hello \nDELTA:world\nEND\n";

    // Reference pass with no interruption
    let mut uninterrupted = TestLineAdapter::new();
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
        let mut adapter = TestLineAdapter::new();
        adapter.feed_output(OutputStream::Stdout, first);
        let mut actual = adapter.drain_outputs();

        let blob_bytes = adapter.save_state().unwrap().to_bytes().unwrap();
        let restored_blob = StateBlob::from_bytes(&blob_bytes).unwrap();
        let mut restored = TestLineAdapter::restore_state(&restored_blob).unwrap();

        restored.feed_output(OutputStream::Stdout, second);
        actual.extend(restored.drain_outputs());
        assert_eq!(actual, expected, "mismatch when resuming at byte {split}");
    }
}

#[test]
fn adapter_handles_commands_ticks_and_eof() {
    let mut adapter = TestLineAdapter::new();
    adapter.handle_command(Command::prompt_text(CommandId::new("c1"), "hi"));
    assert_eq!(
        adapter.drain_outputs(),
        vec![AdapterOutput::write_for_command(
            CommandId::new("c1"),
            b"SAY:hi\n"
        )]
    );

    adapter.handle_command(Command::interrupt(CommandId::new("c2")));
    assert_eq!(
        adapter.next_tick(),
        Some(ClockTick::from_unix_millis(10_000))
    );
    assert_eq!(
        adapter.drain_outputs(),
        vec![AdapterOutput::write_for_command(
            CommandId::new("c2"),
            b"STOP\n"
        )]
    );

    // Before deadline: no exit requested.
    adapter.tick(ClockTick::from_unix_millis(9_999));
    assert!(adapter.drain_outputs().is_empty());

    // At deadline: exit requested.
    adapter.tick(ClockTick::from_unix_millis(10_000));
    assert_eq!(
        adapter.drain_outputs(),
        vec![AdapterOutput::RequestExit(ExitRequest {
            reason: "interrupt timeout".to_owned(),
            force: true,
        })]
    );

    // EOF mid-turn emits interrupted TurnFinished.
    adapter.feed_output(OutputStream::Stdout, b"DELTA:partial\n");
    let _ = adapter.drain_outputs();
    adapter.finish_output(OutputStream::Stdout);
    assert_eq!(
        adapter.drain_outputs(),
        vec![AdapterOutput::event(Event::new(EventKind::TurnFinished {
            outcome: TurnOutcome::Interrupted,
        }))]
    );
}

#[test]
fn an_answer_is_checked_against_its_open_question_and_the_adapters_own_rules() {
    let mut adapter = TestLineAdapter::new();
    adapter.feed_output(OutputStream::Stdout, b"ASK_NUMBER:r-1\n");
    let question_id = QuestionId::new("count");
    let check = |request: &str, text: Option<&str>| {
        let answer = QuestionAnswer {
            question_id: QuestionId::new("count"),
            selected: Vec::new(),
            text: text.map(str::to_owned),
        };
        adapter.check_answers(&RequestId::new(request), &[answer])
    };
    assert_eq!(check("r-1", Some("12")), Ok(()));
    assert_eq!(check("r-2", Some("12")), Err(AnswerError::NotOpen));
    assert_eq!(
        check("r-1", None),
        Err(AnswerError::Required {
            question_id: question_id.clone()
        })
    );
    assert_eq!(
        check("r-1", Some("a dozen")),
        Err(AnswerError::Refused {
            question_id,
            reason: "it isn't a number".to_owned()
        })
    );
    assert_eq!(adapter.open_requests().len(), 1);
}

#[test]
fn an_adapter_supports_no_sign_in_one_shot_or_probe_unless_it_says_so() {
    let adapter = TestLineAdapter::new();
    let cwd = PathBuf::from("/repo");
    let profile = LaunchProfile::default();
    let sign_in = adapter.sign_in_launch_spec(&SignInLaunchRequest {
        cwd: cwd.clone(),
        profile: profile.clone(),
    });
    let one_shot = adapter.one_shot_launch_spec(&OneShotLaunchRequest {
        cwd: cwd.clone(),
        model: "small".to_owned(),
        prompt: "hi".to_owned(),
        state_dir: None,
        profile: profile.clone(),
    });
    let probe = adapter.probe_launch_spec(&ProbeLaunchRequest {
        cwd,
        probe: ProbeKind::Version,
        profile,
    });
    for spec in [sign_in, one_shot, probe] {
        assert!(matches!(spec, Err(LaunchError::Unsupported(_))), "{spec:?}");
    }
    assert!(matches!(
        adapter.parse_one_shot(b"hi"),
        Err(OutputError::Unsupported(_))
    ));
    assert!(matches!(
        adapter.parse_probe(ProbeKind::Usage, b"10%"),
        Err(OutputError::Unsupported(_))
    ));
}

#[test]
fn every_adapter_can_parse_a_version_probe() {
    let adapter = TestLineAdapter::new();
    assert_eq!(
        adapter.parse_probe(ProbeKind::Version, b"test-line v1.4.2\n"),
        Ok(ProbeReport::Version {
            version: "1.4.2".to_owned()
        })
    );
    assert!(matches!(
        adapter.parse_probe(ProbeKind::Version, b"\xff no version"),
        Err(OutputError::Malformed(_))
    ));
}
