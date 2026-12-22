//! Public-seam tests for the M1 event, command, launch spec, and capability models.

use std::collections::BTreeMap;
use std::path::PathBuf;

use serde_json::{Value, json};
use stead_harness::capabilities::{
    Capabilities, Capability, HarnessVersion, InvalidVersionRangeError, NativeSessionSynthesis,
    TestedVersionRange, VersionCheck,
};
use stead_harness::command::{Attachment, Command, CommandBody, CommandId, ContentBlock};
use stead_harness::event::{
    Anchor, AnchorKind, Event, EventKind, MessageId, NativeSessionId, ReasoningId, SubagentScope,
    ToolCallId, ToolCallStatus, ToolKind, TurnOutcome,
};
use stead_harness::launch::{HeadlessLaunchRequest, HeadlessSession, HomeFile, LaunchSpec};

fn assert_json_roundtrip<T>(value: &T, expected_json: Value)
where
    T: serde::Serialize + serde::de::DeserializeOwned + PartialEq + std::fmt::Debug,
{
    let encoded = serde_json::to_value(value).expect("serialize to JSON value");
    assert_eq!(encoded, expected_json);
    let decoded: T = serde_json::from_value(encoded).expect("deserialize from JSON value");
    assert_eq!(&decoded, value);
}

#[test]
fn capabilities_narrowing_intersects_static_and_live_without_widening() {
    let static_caps = Capabilities::from_iter([
        Capability::Streaming,
        Capability::Reasoning,
        Capability::Interrupt,
        Capability::PathAttachments,
    ]);
    // Live session drops `PathAttachments` and advertises `Resume` (which static_caps lacks).
    let live_caps = Capabilities::from_iter([
        Capability::Streaming,
        Capability::Interrupt,
        Capability::Resume,
    ]);

    let narrowed = static_caps.narrow(&live_caps);
    assert!(narrowed.supports(Capability::Streaming));
    assert!(narrowed.supports(Capability::Interrupt));
    assert!(!narrowed.supports(Capability::Reasoning));
    assert!(!narrowed.supports(Capability::PathAttachments));
    assert!(!narrowed.supports(Capability::Resume));
    assert!(narrowed.is_subset_of(&static_caps));
}

#[test]
fn capabilities_serialize_as_sorted_snake_case_list() {
    let caps = Capabilities::from_iter([Capability::Interrupt, Capability::Streaming]);
    assert_json_roundtrip(&caps, json!(["streaming", "interrupt"]));
}

#[test]
fn harness_version_parses_and_orders_per_semver() {
    let alpha: HarnessVersion = "2.1.0-alpha.1".parse().expect("valid prerelease");
    let alpha2: HarnessVersion = "2.1.0-alpha.2".parse().expect("valid prerelease");
    let beta: HarnessVersion = "2.1.0-alpha.10".parse().expect("valid numeric prerelease");
    let release: HarnessVersion = "2.1.0".parse().expect("valid release");
    let with_build: HarnessVersion = "2.1.0+20261221".parse().expect("valid build metadata");
    let next_patch: HarnessVersion = "2.1.1".parse().expect("valid patch");

    assert!(alpha < alpha2);
    assert!(alpha2 < beta);
    assert!(beta < release);
    assert_eq!(release, with_build);
    assert!(release < next_patch);

    assert!("not-a-version".parse::<HarnessVersion>().is_err());
    assert!("1.2".parse::<HarnessVersion>().is_err());
    assert!("1.2.3.4".parse::<HarnessVersion>().is_err());
    assert!("1.2.3-".parse::<HarnessVersion>().is_err());
    assert!("01.2.3".parse::<HarnessVersion>().is_err());
    assert!("1.2.3-01".parse::<HarnessVersion>().is_err());
    assert!("1.2.3-01a".parse::<HarnessVersion>().is_ok());
}

#[test]
fn tested_version_range_evaluates_untested_bounded_and_open_ranges() {
    let untested = TestedVersionRange::untested();
    assert_eq!(untested.check_str("2.1.0"), VersionCheck::Untested);
    assert_json_roundtrip(&untested, json!({ "type": "untested" }));

    let bounded = TestedVersionRange::bounded("2.1.0".parse().unwrap(), "2.1.50".parse().unwrap())
        .expect("valid range");
    assert_eq!(bounded.check_str("2.0.99"), VersionCheck::OutsideRange);
    assert_eq!(bounded.check_str("2.1.0"), VersionCheck::Tested);
    assert_eq!(bounded.check_str("2.1.42"), VersionCheck::Tested);
    assert_eq!(bounded.check_str("2.1.50"), VersionCheck::Tested);
    assert_eq!(bounded.check_str("2.1.51"), VersionCheck::OutsideRange);
    assert_eq!(bounded.check_str("dev"), VersionCheck::Unparseable);
    assert_json_roundtrip(
        &bounded,
        json!({ "type": "range", "min": "2.1.0", "max": "2.1.50" }),
    );

    let inverted =
        TestedVersionRange::bounded(HarnessVersion::new(2, 2, 0), HarnessVersion::new(2, 1, 0));
    assert_eq!(
        inverted,
        Err(InvalidVersionRangeError {
            min: HarnessVersion::new(2, 2, 0),
            max: HarnessVersion::new(2, 1, 0),
        })
    );

    let open = TestedVersionRange::at_least("0.50.0".parse().unwrap());
    assert_eq!(open.check_str("0.49.9"), VersionCheck::OutsideRange);
    assert_eq!(open.check_str("0.50.0"), VersionCheck::Tested);
    assert_eq!(open.check_str("9.0.0"), VersionCheck::Tested);
    assert_json_roundtrip(&open, json!({ "type": "range", "min": "0.50.0" }));
}

#[test]
fn native_session_synthesis_defaults_to_unsupported_and_roundtrips() {
    let default_decl = NativeSessionSynthesis::default();
    assert!(!default_decl.is_supported());
    assert_json_roundtrip(&default_decl, json!({ "type": "unsupported" }));

    let supported = NativeSessionSynthesis::Supported {
        format: "claude-jsonl-v1".to_owned(),
    };
    assert!(supported.is_supported());
    assert_json_roundtrip(
        &supported,
        json!({ "type": "supported", "format": "claude-jsonl-v1" }),
    );
}

#[test]
fn all_four_anchor_kinds_serialize_as_kind_and_value() {
    let cases = [
        (Anchor::claude_uuid("u-1"), "claude_uuid", "u-1"),
        (Anchor::pi_entry_id("e-2"), "pi_entry_id", "e-2"),
        (Anchor::agy_step_index("42"), "agy_step_index", "42"),
        (Anchor::acp_message_id("m-9"), "acp_message_id", "m-9"),
    ];
    for (anchor, kind, value) in cases {
        assert_json_roundtrip(&anchor, json!({ "kind": kind, "value": value }));
    }
    assert_eq!(
        Anchor::new(AnchorKind::ClaudeUuid, "abc"),
        Anchor::claude_uuid("abc")
    );
}

#[test]
fn m1_events_roundtrip_with_scope_and_anchor() {
    let caps = Capabilities::from_iter([Capability::Streaming, Capability::Interrupt]);
    let session_started = Event::new(EventKind::SessionStarted {
        session_id: NativeSessionId::new("sess-1"),
        harness_version: Some("2.1.42".to_owned()),
        capabilities: caps,
    });
    assert_json_roundtrip(
        &session_started,
        json!({
            "type": "session_started",
            "session_id": "sess-1",
            "harness_version": "2.1.42",
            "capabilities": ["streaming", "interrupt"]
        }),
    );

    let turn_started = Event::new(EventKind::TurnStarted)
        .with_scope(SubagentScope::new("toolu_parent"))
        .with_anchor(Anchor::claude_uuid("uuid-1"));
    assert_json_roundtrip(
        &turn_started,
        json!({
            "scope": "toolu_parent",
            "anchor": { "kind": "claude_uuid", "value": "uuid-1" },
            "type": "turn_started"
        }),
    );

    for (outcome, expected_outcome) in [
        (TurnOutcome::Completed, json!({ "type": "completed" })),
        (
            TurnOutcome::Failed {
                error: "rate limited".to_owned(),
            },
            json!({ "type": "failed", "error": "rate limited" }),
        ),
        (TurnOutcome::Interrupted, json!({ "type": "interrupted" })),
    ] {
        assert_json_roundtrip(
            &Event::new(EventKind::TurnFinished { outcome }),
            json!({ "type": "turn_finished", "outcome": expected_outcome }),
        );
    }

    let user_msg = Event::new(EventKind::UserMessage {
        command_id: Some(CommandId::new("cmd-1")),
        content: vec![
            ContentBlock::text("check this"),
            ContentBlock::attachment(Attachment::path_with_media_type("/tmp/a.png", "image/png")),
        ],
    })
    .with_anchor(Anchor::claude_uuid("uuid-user"));
    assert_json_roundtrip(
        &user_msg,
        json!({
            "anchor": { "kind": "claude_uuid", "value": "uuid-user" },
            "type": "user_message",
            "command_id": "cmd-1",
            "content": [
                { "type": "text", "text": "check this" },
                {
                    "type": "attachment",
                    "attachment": {
                        "type": "path",
                        "path": "/tmp/a.png",
                        "media_type": "image/png"
                    }
                }
            ]
        }),
    );

    let msg_id = MessageId::new("msg_01");
    assert_json_roundtrip(
        &Event::new(EventKind::AssistantMessageStarted {
            message_id: msg_id.clone(),
        }),
        json!({ "type": "assistant_message_started", "message_id": "msg_01" }),
    );
    assert_json_roundtrip(
        &Event::new(EventKind::AssistantTextDelta {
            message_id: msg_id.clone(),
            delta: "hello".to_owned(),
        }),
        json!({ "type": "assistant_text_delta", "message_id": "msg_01", "delta": "hello" }),
    );
    assert_json_roundtrip(
        &Event::new(EventKind::AssistantMessageFinished { message_id: msg_id }),
        json!({ "type": "assistant_message_finished", "message_id": "msg_01" }),
    );

    let r_id = ReasoningId::new("msg_01:0");
    assert_json_roundtrip(
        &Event::new(EventKind::ReasoningStarted {
            reasoning_id: r_id.clone(),
        }),
        json!({ "type": "reasoning_started", "reasoning_id": "msg_01:0" }),
    );
    assert_json_roundtrip(
        &Event::new(EventKind::ReasoningDelta {
            reasoning_id: r_id.clone(),
            delta: "thinking...".to_owned(),
        }),
        json!({ "type": "reasoning_delta", "reasoning_id": "msg_01:0", "delta": "thinking..." }),
    );
    assert_json_roundtrip(
        &Event::new(EventKind::ReasoningFinished { reasoning_id: r_id }),
        json!({ "type": "reasoning_finished", "reasoning_id": "msg_01:0" }),
    );

    let call_id = ToolCallId::new("toolu_123");
    for (tool_kind, kind_str) in [
        (ToolKind::Command, "command"),
        (ToolKind::Edit, "edit"),
        (ToolKind::Read, "read"),
        (ToolKind::Search, "search"),
        (ToolKind::Mcp, "mcp"),
        (ToolKind::Other, "other"),
    ] {
        assert_json_roundtrip(
            &Event::new(EventKind::ToolCallStarted {
                call_id: call_id.clone(),
                tool_name: "Bash".to_owned(),
                tool_kind,
                input: json!({ "command": "ls" }),
                title: "Run ls".to_owned(),
            }),
            json!({
                "type": "tool_call_started",
                "call_id": "toolu_123",
                "tool_name": "Bash",
                "tool_kind": kind_str,
                "input": { "command": "ls" },
                "title": "Run ls"
            }),
        );
    }

    assert_json_roundtrip(
        &Event::new(EventKind::ToolOutputDelta {
            call_id: call_id.clone(),
            delta: "file.txt\n".to_owned(),
        }),
        json!({ "type": "tool_output_delta", "call_id": "toolu_123", "delta": "file.txt\n" }),
    );
    assert_json_roundtrip(
        &Event::new(EventKind::ToolCallFinished {
            call_id: call_id.clone(),
            status: ToolCallStatus::Completed,
            result: Some(json!({ "exit_code": 0 })),
        }),
        json!({
            "type": "tool_call_finished",
            "call_id": "toolu_123",
            "status": "completed",
            "result": { "exit_code": 0 }
        }),
    );
    assert_json_roundtrip(
        &Event::new(EventKind::ToolCallFinished {
            call_id,
            status: ToolCallStatus::Failed,
            result: None,
        }),
        json!({
            "type": "tool_call_finished",
            "call_id": "toolu_123",
            "status": "failed"
        }),
    );

    assert_json_roundtrip(
        &Event::new(EventKind::Unrecognized {
            wire_type: Some("future_event".to_owned()),
            raw: json!({ "type": "future_event", "extra": 1 }),
        }),
        json!({
            "type": "unrecognized",
            "wire_type": "future_event",
            "raw": { "type": "future_event", "extra": 1 }
        }),
    );
}

#[test]
fn m1_commands_carry_command_id_and_content_blocks() {
    let prompt = Command::prompt(
        CommandId::new("cmd-1"),
        vec![
            ContentBlock::text("Explain this PDF"),
            ContentBlock::attachment(Attachment::path("/repo/doc.pdf")),
            ContentBlock::attachment(Attachment::native_with_media_type(
                "application/pdf",
                json!({ "type": "document", "source": { "type": "base64", "data": "AA==" } }),
            )),
        ],
    );
    assert_json_roundtrip(
        &prompt,
        json!({
            "id": "cmd-1",
            "type": "prompt",
            "content": [
                { "type": "text", "text": "Explain this PDF" },
                {
                    "type": "attachment",
                    "attachment": { "type": "path", "path": "/repo/doc.pdf" }
                },
                {
                    "type": "attachment",
                    "attachment": {
                        "type": "native",
                        "media_type": "application/pdf",
                        "block": { "type": "document", "source": { "type": "base64", "data": "AA==" } }
                    }
                }
            ]
        }),
    );

    let interrupt = Command::interrupt(CommandId::new("cmd-2"));
    assert_eq!(interrupt.body, CommandBody::Interrupt);
    assert_json_roundtrip(&interrupt, json!({ "id": "cmd-2", "type": "interrupt" }));
}

#[test]
fn launch_spec_and_headless_requests_are_plain_data_and_roundtrip() {
    let mut env = BTreeMap::new();
    env.insert("ANTHROPIC_API_KEY".to_owned(), "redacted".to_owned());
    let spec = LaunchSpec {
        binary: PathBuf::from("claude"),
        args: vec![
            "-p".to_owned(),
            "--output-format".to_owned(),
            "stream-json".to_owned(),
        ],
        env,
        cwd: PathBuf::from("/workspace/repo"),
        home_files: vec![
            HomeFile::utf8(".config/settings.json", r#"{"ok":true}"#).with_mode(0o600),
        ],
    };
    assert_json_roundtrip(
        &spec,
        json!({
            "binary": "claude",
            "args": ["-p", "--output-format", "stream-json"],
            "env": { "ANTHROPIC_API_KEY": "redacted" },
            "cwd": "/workspace/repo",
            "home_files": [{
                "relative_path": ".config/settings.json",
                "contents": r#"{"ok":true}"#.as_bytes(),
                "mode": 0o600
            }]
        }),
    );

    let new_req = HeadlessLaunchRequest::new_session("/workspace/repo")
        .with_session_id(NativeSessionId::new("sess-new"));
    assert_eq!(
        new_req.session,
        HeadlessSession::New {
            session_id: Some(NativeSessionId::new("sess-new"))
        }
    );
    assert_json_roundtrip(
        &new_req,
        json!({
            "cwd": "/workspace/repo",
            "session": { "type": "new", "session_id": "sess-new" }
        }),
    );

    let resume_req =
        HeadlessLaunchRequest::resume("/workspace/repo", NativeSessionId::new("sess-old"));
    assert_json_roundtrip(
        &resume_req,
        json!({
            "cwd": "/workspace/repo",
            "session": { "type": "resume", "session_id": "sess-old" }
        }),
    );
}
