//! Public-seam tests for the event, command, launch spec, capability, and Migration discovery
//! models.

use std::collections::BTreeMap;
use std::path::PathBuf;

use serde_json::{Value, json};
use stead_harness::capabilities::{
    AccessLevel, Capabilities, Capability, HarnessVersion, InvalidVersionRangeError,
    NativeSessionSynthesis, TestedVersionRange, VersionCheck,
};
use stead_harness::command::{Attachment, Command, CommandBody, CommandId, ContentBlock};
use stead_harness::event::{
    Anchor, AnchorKind, BackgroundWork, BackgroundWorkId, BackgroundWorkKind, BackgroundWorkReport,
    Cost, Event, EventKind, HarnessCommand, HarnessCommandKind, HarnessModel, MessageId,
    NativeSessionId, NoticeLevel, PlanContent, ReasoningId, SubagentOutcome, SubagentScope,
    SwitchCause, TodoItem, TodoStatus, ToolCallId, ToolCallStatus, ToolImage, ToolKind, TurnCause,
    TurnOutcome, WithdrawalOutcome,
};
use stead_harness::launch::{
    HeadlessLaunchRequest, HeadlessSession, HomeFile, LaunchProfile, LaunchSpec,
    OneShotLaunchRequest, ProbeKind, ProbeLaunchRequest, ProbeReport, SignInLaunchRequest,
    StateFile, UsageWindow,
};
use stead_harness::model_option::{
    ModelOption, ModelOptionChoice, ModelOptionValue, ReportedModelOption,
};
use stead_harness::reader::{DiscoveredSession, FlagReason, ForkOrigin, ParentLink, SessionEvent};
use stead_harness::request::{
    AnswerError, ApprovalOption, ApprovalOptionKind, OptionId, Question, QuestionAnswer,
    QuestionDefault, QuestionId, QuestionOption, RequestId, check_answers,
};
use stead_harness::time::Timestamp;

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
    let caps = Capabilities::from_iter([
        Capability::Rewind,
        Capability::AutoAcceptEditsAccess,
        Capability::ReportsSteerRead,
        Capability::WithdrawSteer,
        Capability::StopEndsBackgroundWork,
        Capability::Interrupt,
        Capability::Streaming,
    ]);
    assert_json_roundtrip(
        &caps,
        json!([
            "streaming",
            "interrupt",
            "withdraw_steer",
            "reports_steer_read",
            "auto_accept_edits_access",
            "stop_ends_background_work",
            "rewind"
        ]),
    );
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
fn all_anchor_kinds_serialize_as_kind_and_value() {
    let cases = [
        (Anchor::claude_uuid("u-1"), "claude_uuid", "u-1"),
        (Anchor::pi_entry_id("e-2"), "pi_entry_id", "e-2"),
        (Anchor::agy_step_index("42"), "agy_step_index", "42"),
        (Anchor::acp_message_id("m-9"), "acp_message_id", "m-9"),
        (Anchor::codex_ordinal("7"), "codex_ordinal", "7"),
        (Anchor::copilot_event_id("ev-3"), "copilot_event_id", "ev-3"),
        (Anchor::gemini_message_id("g-3"), "gemini_message_id", "g-3"),
        (
            Anchor::opencode_message_id("msg_1"),
            "opencode_message_id",
            "msg_1",
        ),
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

    let turn_started = Event::new(EventKind::TurnStarted {
        cause: TurnCause::Message,
    })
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
            images: Vec::new(),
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
            images: Vec::new(),
        }),
        json!({
            "type": "tool_call_finished",
            "call_id": "toolu_123",
            "status": "failed"
        }),
    );

    let screenshot = ToolImage {
        data: b"\x89PNG".to_vec(),
    };
    assert_eq!(format!("{screenshot:?}"), "ToolImage(4 bytes)");
    assert_json_roundtrip(
        &Event::new(EventKind::ToolCallFinished {
            call_id: ToolCallId::new("toolu_124"),
            status: ToolCallStatus::Completed,
            result: None,
            images: vec![screenshot],
        }),
        json!({
            "type": "tool_call_finished",
            "call_id": "toolu_124",
            "status": "completed",
            "images": [{ "data": "iVBORw==" }]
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
        state_files: vec![StateFile {
            relative_path: PathBuf::from("pi/stead.ts"),
            contents: "export default 1;".to_owned(),
        }],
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
            }],
            "state_files": [{
                "relative_path": "pi/stead.ts",
                "contents": "export default 1;"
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
            "session": { "type": "new", "session_id": "sess-new" },
            "access_level": "full_access"
        }),
    );

    let resume_req =
        HeadlessLaunchRequest::resume("/workspace/repo", NativeSessionId::new("sess-old"))
            .with_access_level(AccessLevel::Supervised)
            .with_state_dir("/state");
    assert_json_roundtrip(
        &resume_req,
        json!({
            "cwd": "/workspace/repo",
            "session": { "type": "resume", "session_id": "sess-old" },
            "access_level": "supervised",
            "state_dir": "/state"
        }),
    );
}

#[test]
fn approval_and_question_events_carry_a_request_id_and_what_can_be_answered() {
    assert_json_roundtrip(
        &Event::new(EventKind::ApprovalRequested {
            request_id: RequestId::new("req-1"),
            call_id: Some(ToolCallId::new("toolu_1")),
            title: "Run cargo test".to_owned(),
            reason: Some("needs the network".to_owned()),
            input: json!({ "command": "cargo test" }),
            options: vec![
                ApprovalOption {
                    id: OptionId::new("allow"),
                    kind: ApprovalOptionKind::AllowOnce,
                    label: "Allow".to_owned(),
                },
                ApprovalOption {
                    id: OptionId::new("always"),
                    kind: ApprovalOptionKind::AllowAlways,
                    label: "Always allow cargo test".to_owned(),
                },
                ApprovalOption {
                    id: OptionId::new("deny"),
                    kind: ApprovalOptionKind::DenyOnce,
                    label: "Deny".to_owned(),
                },
                ApprovalOption {
                    id: OptionId::new("never"),
                    kind: ApprovalOptionKind::DenyAlways,
                    label: "Never allow".to_owned(),
                },
            ],
        })
        .with_scope(SubagentScope::new("toolu_parent")),
        json!({
            "scope": "toolu_parent",
            "type": "approval_requested",
            "request_id": "req-1",
            "call_id": "toolu_1",
            "title": "Run cargo test",
            "reason": "needs the network",
            "input": { "command": "cargo test" },
            "options": [
                { "id": "allow", "kind": "allow_once", "label": "Allow" },
                { "id": "always", "kind": "allow_always", "label": "Always allow cargo test" },
                { "id": "deny", "kind": "deny_once", "label": "Deny" },
                { "id": "never", "kind": "deny_always", "label": "Never allow" }
            ]
        }),
    );

    assert_json_roundtrip(
        &Event::new(EventKind::QuestionAsked {
            request_id: RequestId::new("req-2"),
            call_id: None,
            questions: vec![
                Question {
                    header: Some("Database".to_owned()),
                    options: vec![QuestionOption {
                        id: OptionId::new("sqlite"),
                        label: "SQLite".to_owned(),
                        description: Some("One file".to_owned()),
                        preview: Some("```sql\nPRAGMA user_version;\n```".to_owned()),
                    }],
                    multi_select: true,
                    required: true,
                    default: Some(QuestionDefault::Options {
                        selected: vec![OptionId::new("sqlite")],
                    }),
                    min_selected: Some(1),
                    max_selected: Some(2),
                    ..question("q-1", "Which database?")
                },
                Question {
                    free_text: true,
                    default: Some(QuestionDefault::Text {
                        text: "stead".to_owned(),
                    }),
                    ..question("q-2", "Which name?")
                },
            ],
            blocking: false,
        }),
        json!({
            "type": "question_asked",
            "request_id": "req-2",
            "questions": [{
                "id": "q-1",
                "header": "Database",
                "text": "Which database?",
                "options": [{
                    "id": "sqlite",
                    "label": "SQLite",
                    "description": "One file",
                    "preview": "```sql\nPRAGMA user_version;\n```"
                }],
                "multi_select": true,
                "free_text": false,
                "required": true,
                "default": { "type": "options", "selected": ["sqlite"] },
                "min_selected": 1,
                "max_selected": 2
            }, {
                "id": "q-2",
                "text": "Which name?",
                "multi_select": false,
                "free_text": true,
                "required": false,
                "default": { "type": "text", "text": "stead" }
            }],
            "blocking": false
        }),
    );

    assert_json_roundtrip(
        &Event::new(EventKind::RequestWithdrawn {
            request_id: RequestId::new("req-2"),
        }),
        json!({ "type": "request_withdrawn", "request_id": "req-2" }),
    );
}

/// A question that offers nothing and takes nothing yet.
fn question(id: &str, text: &str) -> Question {
    Question {
        id: QuestionId::new(id),
        header: None,
        text: text.to_owned(),
        options: Vec::new(),
        multi_select: false,
        free_text: false,
        required: false,
        default: None,
        min_selected: None,
        max_selected: None,
    }
}

/// State saved before a question could say so holds only blocking questions.
#[test]
fn a_question_blocks_unless_it_says_otherwise() {
    let asked = json!({
        "type": "question_asked",
        "request_id": "req-1",
        "questions": [{ "id": "q-1", "text": "Which name?", "free_text": true }]
    });
    assert_eq!(
        serde_json::from_value::<Event>(asked).unwrap(),
        Event::new(EventKind::QuestionAsked {
            request_id: RequestId::new("req-1"),
            call_id: None,
            questions: vec![Question {
                free_text: true,
                ..question("q-1", "Which name?")
            }],
            blocking: true,
        })
    );
}

fn answer(question: &str, selected: &[&str], text: Option<&str>) -> QuestionAnswer {
    QuestionAnswer {
        question_id: QuestionId::new(question),
        selected: selected.iter().copied().map(OptionId::new).collect(),
        text: text.map(str::to_owned),
    }
}

/// A question with the options `a`, `b` and `c`, which all have the same label.
fn choice(id: &str) -> Question {
    let option = |id: &str| QuestionOption {
        id: OptionId::new(id),
        label: "Same".to_owned(),
        description: None,
        preview: None,
    };
    Question {
        options: ["a", "b", "c"].map(option).to_vec(),
        ..question(id, "Which?")
    }
}

#[test]
fn an_answer_that_fits_its_question_passes_the_check() {
    let several = Question {
        multi_select: true,
        min_selected: Some(2),
        max_selected: Some(2),
        ..choice("q")
    };
    let required = Question {
        required: true,
        free_text: true,
        ..choice("q")
    };
    let cases = [
        (choice("q"), answer("q", &["b"], None)),
        (several.clone(), answer("q", &["c", "a"], None)),
        // A skipped question selects nothing, whatever its limits are.
        (choice("q"), answer("q", &[], None)),
        (several.clone(), answer("q", &[], None)),
        // Text can take the place of an option or go beside it.
        (required.clone(), answer("q", &[], Some("mauve"))),
        (required.clone(), answer("q", &["a"], Some("but darker"))),
        // Clearing the text a dialog starts with is an answer too.
        (required, answer("q", &[], Some(""))),
        (
            Question {
                free_text: true,
                ..several
            },
            answer("q", &[], Some("none of them")),
        ),
    ];
    for (question, answer) in cases {
        let checked = check_answers(
            std::slice::from_ref(&question),
            std::slice::from_ref(&answer),
        );
        assert_eq!(checked, Ok(()), "{answer:?} to {question:?}");
    }
    // The answers may come in any order.
    let questions = [choice("q-1"), choice("q-2")];
    let answers = [answer("q-2", &["a"], None), answer("q-1", &[], None)];
    assert_eq!(check_answers(&questions, &answers), Ok(()));
}

#[test]
fn an_answer_that_does_not_fit_its_question_says_why() {
    let several = Question {
        multi_select: true,
        min_selected: Some(2),
        max_selected: Some(2),
        ..choice("q")
    };
    let required = Question {
        required: true,
        ..choice("q")
    };
    let question_id = QuestionId::new("q");
    let cases = [
        (
            choice("q"),
            vec![answer("q", &["Same"], None)],
            AnswerError::UnknownOption {
                question_id: question_id.clone(),
                option_id: OptionId::new("Same"),
            },
        ),
        (
            several.clone(),
            vec![answer("q", &["a", "a"], None)],
            AnswerError::RepeatedOption {
                question_id: question_id.clone(),
                option_id: OptionId::new("a"),
            },
        ),
        (
            required,
            vec![answer("q", &[], None)],
            AnswerError::Required {
                question_id: question_id.clone(),
            },
        ),
        (
            several.clone(),
            vec![answer("q", &["a"], None)],
            AnswerError::TooFewSelected {
                question_id: question_id.clone(),
                min: 2,
            },
        ),
        (
            several,
            vec![answer("q", &["a", "b", "c"], None)],
            AnswerError::TooManySelected {
                question_id: question_id.clone(),
                max: 2,
            },
        ),
        (
            choice("q"),
            vec![answer("q", &["a", "b"], None)],
            AnswerError::TooManySelected {
                question_id: question_id.clone(),
                max: 1,
            },
        ),
        (
            choice("q"),
            vec![answer("q", &["a"], Some("but darker"))],
            AnswerError::FreeTextNotAllowed {
                question_id: question_id.clone(),
            },
        ),
        (
            choice("q"),
            vec![answer("q", &["a"], None), answer("other", &["a"], None)],
            AnswerError::UnknownQuestion {
                question_id: QuestionId::new("other"),
            },
        ),
        (
            choice("q"),
            vec![answer("q", &["a"], None), answer("q", &["b"], None)],
            AnswerError::RepeatedAnswer {
                question_id: question_id.clone(),
            },
        ),
        (
            choice("q"),
            vec![],
            AnswerError::MissingAnswer { question_id },
        ),
    ];
    for (question, answers, error) in cases {
        assert_eq!(
            check_answers(std::slice::from_ref(&question), &answers),
            Err(error),
            "{answers:?} to {question:?}"
        );
    }
}

#[test]
fn plan_todo_and_title_events_carry_the_whole_new_value() {
    assert_json_roundtrip(
        &Event::new(EventKind::PlanUpdated {
            plan: PlanContent::Markdown {
                text: "1. Do it".to_owned(),
            },
        }),
        json!({ "type": "plan_updated", "plan": { "type": "markdown", "text": "1. Do it" } }),
    );
    assert_json_roundtrip(
        &Event::new(EventKind::PlanUpdated {
            plan: PlanContent::Steps {
                steps: vec![TodoItem::new("Read", TodoStatus::Completed)],
            },
        }),
        json!({
            "type": "plan_updated",
            "plan": { "type": "steps", "steps": [{ "text": "Read", "status": "completed" }] }
        }),
    );
    assert_json_roundtrip(
        &Event::new(EventKind::TodoUpdated {
            items: vec![
                TodoItem::new("Write", TodoStatus::InProgress),
                TodoItem::new("Test", TodoStatus::Pending),
            ],
        }),
        json!({
            "type": "todo_updated",
            "items": [
                { "text": "Write", "status": "in_progress" },
                { "text": "Test", "status": "pending" }
            ]
        }),
    );
    assert_json_roundtrip(
        &Event::new(EventKind::TitleChanged {
            title: "Fix the build".to_owned(),
        }),
        json!({ "type": "title_changed", "title": "Fix the build" }),
    );
}

#[test]
fn usage_events_carry_tokens_reset_time_and_cost() {
    assert_json_roundtrip(
        &Event::new(EventKind::ContextUsage {
            used_tokens: 53_000,
            window_tokens: Some(200_000),
        }),
        json!({ "type": "context_usage", "used_tokens": 53_000, "window_tokens": 200_000 }),
    );
    assert_json_roundtrip(
        &Event::new(EventKind::UsageLimit {
            limit: Some("five_hour".to_owned()),
            resets_at: Some(Timestamp::from_unix_millis(1_797_000_000_000)),
        }),
        json!({
            "type": "usage_limit",
            "limit": "five_hour",
            "resets_at": 1_797_000_000_000_i64
        }),
    );
    assert_json_roundtrip(
        &Event::new(EventKind::RateLimits {
            windows: vec![UsageWindow {
                name: "five_hour".to_owned(),
                used_percent: 42,
                resets_at: Some(Timestamp::from_unix_millis(1_797_000_000_000)),
            }],
        }),
        json!({
            "type": "rate_limits",
            "windows": [{
                "name": "five_hour",
                "used_percent": 42,
                "resets_at": 1_797_000_000_000_i64
            }]
        }),
    );
    // The usage and cost of a recorded Claude 2.1.348 Turn.
    assert_json_roundtrip(
        &Event::new(EventKind::TurnUsage {
            input_tokens: 4,
            cache_read_tokens: 2831,
            cache_write_tokens: 462,
            output_tokens: 995,
            model: "claude-haiku-5-5".to_owned(),
            cost: Cost::from_amount(0.000_583_96, "USD"),
            speed: Some("standard".to_owned()),
        }),
        json!({
            "type": "turn_usage",
            "input_tokens": 4,
            "cache_read_tokens": 2831,
            "cache_write_tokens": 462,
            "output_tokens": 995,
            "model": "claude-haiku-5-5",
            "cost": { "nanos": 583_960, "currency": "USD" },
            "speed": "standard"
        }),
    );
    assert_json_roundtrip(
        &Event::new(EventKind::TurnUsage {
            input_tokens: 1,
            cache_read_tokens: 0,
            cache_write_tokens: 0,
            output_tokens: 2,
            model: "local".to_owned(),
            cost: None,
            speed: None,
        }),
        json!({
            "type": "turn_usage",
            "input_tokens": 1,
            "cache_read_tokens": 0,
            "cache_write_tokens": 0,
            "output_tokens": 2,
            "model": "local"
        }),
    );
}

#[test]
fn a_cost_is_only_built_from_an_amount_that_can_be_one() {
    let cost = Cost::from_amount(0.045, "EUR").expect("a valid amount");
    assert_eq!((cost.nanos, cost.currency.as_str()), (45_000_000, "EUR"));
    assert_eq!(
        Cost::from_amount(0.0, "USD").map(|cost| cost.nanos),
        Some(0)
    );
    for amount in [-0.01, f64::NAN, f64::INFINITY, 1e30] {
        assert_eq!(Cost::from_amount(amount, "USD"), None, "{amount}");
    }
}

#[test]
fn subagent_events_name_the_subagent_apart_from_the_scope_that_started_it() {
    assert_json_roundtrip(
        &Event::new(EventKind::SubagentStarted {
            subagent: SubagentScope::new("toolu_child"),
            call_id: Some(ToolCallId::new("toolu_child")),
            description: "Review the diff".to_owned(),
            agent_type: Some("reviewer".to_owned()),
            prompt: Some("Review it".to_owned()),
        })
        .with_scope(SubagentScope::new("toolu_parent")),
        json!({
            "scope": "toolu_parent",
            "type": "subagent_started",
            "subagent": "toolu_child",
            "call_id": "toolu_child",
            "description": "Review the diff",
            "agent_type": "reviewer",
            "prompt": "Review it"
        }),
    );
    for (outcome, expected) in [
        (SubagentOutcome::Completed, json!({ "type": "completed" })),
        (
            SubagentOutcome::Failed {
                error: "no quota".to_owned(),
            },
            json!({ "type": "failed", "error": "no quota" }),
        ),
        (SubagentOutcome::Stopped, json!({ "type": "stopped" })),
    ] {
        assert_json_roundtrip(
            &Event::new(EventKind::SubagentFinished {
                subagent: SubagentScope::new("toolu_child"),
                outcome,
                result: Some("LGTM".to_owned()),
            }),
            json!({
                "type": "subagent_finished",
                "subagent": "toolu_child",
                "outcome": expected,
                "result": "LGTM"
            }),
        );
    }
}

#[test]
fn a_turn_says_what_started_it() {
    let build = BackgroundWork {
        id: BackgroundWorkId::new("task-1"),
        kind: BackgroundWorkKind::Command,
        description: "npm test".to_owned(),
        started_at: Some(Timestamp::from_unix_millis(1_798_148_772_373)),
    };
    let cases = [
        // Left out, so that events from before Turns had causes still decode.
        (TurnCause::Message, json!({ "type": "turn_started" })),
        (
            TurnCause::BackgroundWork {
                finished: vec![build],
            },
            json!({
                "type": "turn_started",
                "cause": {
                    "type": "background_work",
                    "finished": [{
                        "id": "task-1",
                        "kind": "command",
                        "description": "npm test",
                        "started_at": 1_798_148_772_373_u64
                    }]
                }
            }),
        ),
        (
            TurnCause::Harness,
            json!({ "type": "turn_started", "cause": { "type": "harness" } }),
        ),
    ];
    for (cause, expected) in cases {
        assert_json_roundtrip(&Event::new(EventKind::TurnStarted { cause }), expected);
    }
    let explicit: Event =
        serde_json::from_value(json!({ "type": "turn_started", "cause": { "type": "message" } }))
            .unwrap();
    assert_eq!(
        explicit,
        Event::new(EventKind::TurnStarted {
            cause: TurnCause::Message,
        })
    );
}

#[test]
fn background_work_that_isnt_reported_differs_from_none() {
    let changed = |report| Event::new(EventKind::BackgroundWorkChanged { report });
    let entry = |id: &str, kind| BackgroundWork {
        id: BackgroundWorkId::new(id),
        kind,
        description: String::new(),
        started_at: None,
    };
    let entries = vec![
        entry("1", BackgroundWorkKind::Command),
        entry("2", BackgroundWorkKind::Monitor),
        entry("3", BackgroundWorkKind::Subagent),
        entry("4", BackgroundWorkKind::Other),
    ];
    assert_json_roundtrip(
        &changed(BackgroundWorkReport::Reported { entries }),
        json!({
            "type": "background_work_changed",
            "report": {
                "type": "reported",
                "entries": [
                    { "id": "1", "kind": "command", "description": "" },
                    { "id": "2", "kind": "monitor", "description": "" },
                    { "id": "3", "kind": "subagent", "description": "" },
                    { "id": "4", "kind": "other", "description": "" }
                ]
            }
        }),
    );
    let none = BackgroundWorkReport::Reported {
        entries: Vec::new(),
    };
    assert_json_roundtrip(
        &changed(none),
        json!({
            "type": "background_work_changed",
            "report": { "type": "reported", "entries": [] }
        }),
    );
    // What Steady knows until an adapter says something.
    assert_json_roundtrip(
        &changed(BackgroundWorkReport::default()),
        json!({ "type": "background_work_changed", "report": { "type": "not_reported" } }),
    );
}

#[test]
fn a_finished_steer_withdrawal_names_the_steer_and_says_whether_it_was_in_time() {
    for (outcome, expected) in [
        (WithdrawalOutcome::Withdrawn, "withdrawn"),
        (WithdrawalOutcome::AlreadyRead, "already_read"),
    ] {
        assert_json_roundtrip(
            &Event::new(EventKind::SteerWithdrawalFinished {
                steer: CommandId::new("cmd-0"),
                outcome,
            }),
            json!({
                "type": "steer_withdrawal_finished",
                "steer": "cmd-0",
                "outcome": expected
            }),
        );
    }
}

#[test]
fn a_refused_message_carries_the_command_that_sent_it() {
    let command = Command::prompt_text(CommandId::new("cmd-0"), "Hi");
    assert_json_roundtrip(
        &Event::new(EventKind::MessageRefused { command }),
        json!({
            "type": "message_refused",
            "command": {
                "id": "cmd-0",
                "type": "prompt",
                "content": [{ "type": "text", "text": "Hi" }]
            }
        }),
    );
}

#[test]
fn session_mode_model_command_and_notice_events_roundtrip() {
    for (cause, expected) in [
        (SwitchCause::FreshSession, "fresh_session"),
        (SwitchCause::Fork, "fork"),
        (SwitchCause::Harness, "harness"),
    ] {
        assert_json_roundtrip(
            &Event::new(EventKind::SessionSwitched {
                from: NativeSessionId::new("sess-1"),
                to: NativeSessionId::new("sess-2"),
                cause,
            }),
            json!({
                "type": "session_switched",
                "from": "sess-1",
                "to": "sess-2",
                "cause": expected
            }),
        );
    }
    assert_json_roundtrip(
        &Event::new(EventKind::ModeChanged {
            access_level: Some(AccessLevel::AutoAcceptEdits),
            plan_mode: true,
        }),
        json!({
            "type": "mode_changed",
            "access_level": "auto_accept_edits",
            "plan_mode": true
        }),
    );
    assert_json_roundtrip(
        &Event::new(EventKind::ModelChanged {
            model: "claude-opus-5-5".to_owned(),
            effort: Some("high".to_owned()),
        }),
        json!({ "type": "model_changed", "model": "claude-opus-5-5", "effort": "high" }),
    );
    let choice = |value: &str, name: &str| ModelOptionChoice {
        value: value.to_owned(),
        name: name.to_owned(),
    };
    assert_json_roundtrip(
        &Event::new(EventKind::ModelOptionsChanged {
            options: vec![
                ReportedModelOption {
                    option: ModelOption {
                        id: "fast".to_owned(),
                        name: "Fast mode".to_owned(),
                        description: "Faster replies that cost more.".to_owned(),
                        category: Some("speed".to_owned()),
                        choices: Vec::new(),
                    },
                    value: ModelOptionValue::Switch(false),
                    held_back: Some("Rate limited.".to_owned()),
                },
                ReportedModelOption {
                    option: ModelOption {
                        id: "style".to_owned(),
                        name: "Style".to_owned(),
                        description: String::new(),
                        category: None,
                        choices: vec![choice("plain", "Plain"), choice("true", "True")],
                    },
                    value: ModelOptionValue::Choice("true".to_owned()),
                    held_back: None,
                },
            ],
        }),
        json!({
            "type": "model_options_changed",
            "options": [
                {
                    "id": "fast",
                    "name": "Fast mode",
                    "description": "Faster replies that cost more.",
                    "category": "speed",
                    "value": false,
                    "held_back": "Rate limited."
                },
                {
                    "id": "style",
                    "name": "Style",
                    "description": "",
                    "choices": [
                        { "value": "plain", "name": "Plain" },
                        { "value": "true", "name": "True" }
                    ],
                    "value": "true"
                }
            ]
        }),
    );
    assert_json_roundtrip(
        &Event::new(EventKind::CommandsChanged {
            commands: vec![
                HarnessCommand {
                    name: "compact".to_owned(),
                    kind: HarnessCommandKind::Command,
                    description: Some("Compact the conversation".to_owned()),
                    argument_hint: Some("[instructions]".to_owned()),
                },
                HarnessCommand {
                    name: "tdd".to_owned(),
                    kind: HarnessCommandKind::Skill,
                    description: None,
                    argument_hint: None,
                },
            ],
        }),
        json!({
            "type": "commands_changed",
            "commands": [
                {
                    "name": "compact",
                    "kind": "command",
                    "description": "Compact the conversation",
                    "argument_hint": "[instructions]"
                },
                { "name": "tdd", "kind": "skill" }
            ]
        }),
    );
    for (level, expected) in [
        (NoticeLevel::Info, "info"),
        (NoticeLevel::Warning, "warning"),
        (NoticeLevel::Error, "error"),
    ] {
        assert_json_roundtrip(
            &Event::new(EventKind::Notice {
                level,
                text: "careful".to_owned(),
            }),
            json!({ "type": "notice", "level": expected, "text": "careful" }),
        );
    }
}

#[test]
fn m2_commands_roundtrip_with_their_command_id() {
    let request_id = RequestId::new("req-1");
    let subagent = SubagentScope::new("toolu_child");
    let cases = [
        (
            CommandBody::Steer {
                content: vec![ContentBlock::text("also the docs")],
            },
            json!({ "type": "steer", "content": [{ "type": "text", "text": "also the docs" }] }),
        ),
        (
            CommandBody::WithdrawSteer {
                steer: CommandId::new("cmd-0"),
            },
            json!({ "type": "withdraw_steer", "steer": "cmd-0" }),
        ),
        (
            CommandBody::AnswerApproval {
                request_id: request_id.clone(),
                option_id: OptionId::new("deny"),
                message: Some("use bun".to_owned()),
            },
            json!({
                "type": "answer_approval",
                "request_id": "req-1",
                "option_id": "deny",
                "message": "use bun"
            }),
        ),
        (
            CommandBody::AnswerQuestion {
                request_id: request_id.clone(),
                answers: vec![
                    QuestionAnswer {
                        question_id: QuestionId::new("q-1"),
                        selected: vec![OptionId::new("sqlite")],
                        text: None,
                    },
                    QuestionAnswer {
                        question_id: QuestionId::new("q-2"),
                        selected: Vec::new(),
                        text: Some("neither".to_owned()),
                    },
                ],
            },
            json!({
                "type": "answer_question",
                "request_id": "req-1",
                "answers": [
                    { "question_id": "q-1", "selected": ["sqlite"] },
                    { "question_id": "q-2", "text": "neither" }
                ]
            }),
        ),
        (
            CommandBody::DismissQuestion { request_id },
            json!({ "type": "dismiss_question", "request_id": "req-1" }),
        ),
        (
            CommandBody::SetPlanMode { enabled: true },
            json!({ "type": "set_plan_mode", "enabled": true }),
        ),
        (
            CommandBody::SetModel {
                model: "opus".to_owned(),
            },
            json!({ "type": "set_model", "model": "opus" }),
        ),
        (
            CommandBody::SetEffort {
                effort: "high".to_owned(),
            },
            json!({ "type": "set_effort", "effort": "high" }),
        ),
        (
            CommandBody::SetModelOption {
                option: "fast".to_owned(),
                value: ModelOptionValue::Switch(true),
            },
            json!({ "type": "set_model_option", "option": "fast", "value": true }),
        ),
        (
            CommandBody::Compact {
                instructions: Some("keep the plan".to_owned()),
            },
            json!({ "type": "compact", "instructions": "keep the plan" }),
        ),
        (
            CommandBody::Compact { instructions: None },
            json!({ "type": "compact" }),
        ),
        (
            CommandBody::Rename {
                title: "Docs".to_owned(),
            },
            json!({ "type": "rename", "title": "Docs" }),
        ),
        (
            CommandBody::FreshSession,
            json!({ "type": "fresh_session" }),
        ),
        (
            CommandBody::StopSubagent {
                subagent: subagent.clone(),
            },
            json!({ "type": "stop_subagent", "subagent": "toolu_child" }),
        ),
        (
            CommandBody::BackgroundSubagent {
                subagent: subagent.clone(),
            },
            json!({ "type": "background_subagent", "subagent": "toolu_child" }),
        ),
        (
            CommandBody::StopBackgroundWork {
                work: BackgroundWorkId::new("task-1"),
            },
            json!({ "type": "stop_background_work", "work": "task-1" }),
        ),
        (
            CommandBody::SteerSubagent {
                subagent,
                content: vec![ContentBlock::text("stop there")],
            },
            json!({
                "type": "steer_subagent",
                "subagent": "toolu_child",
                "content": [{ "type": "text", "text": "stop there" }]
            }),
        ),
        (
            CommandBody::RewindTo {
                anchor: Anchor::claude_uuid("u-1"),
            },
            json!({ "type": "rewind_to", "anchor": { "kind": "claude_uuid", "value": "u-1" } }),
        ),
    ];
    for (body, mut expected) in cases {
        expected["id"] = json!("cmd-1");
        assert_json_roundtrip(&Command::new(CommandId::new("cmd-1"), body), expected);
    }
}

#[test]
fn set_access_level_takes_each_of_the_four_portable_levels() {
    for (level, expected) in [
        (AccessLevel::Supervised, "supervised"),
        (AccessLevel::AutoAcceptEdits, "auto_accept_edits"),
        (AccessLevel::Auto, "auto"),
        (AccessLevel::FullAccess, "full_access"),
    ] {
        assert_json_roundtrip(
            &Command::new(
                CommandId::new("cmd-1"),
                CommandBody::SetAccessLevel { level },
            ),
            json!({ "id": "cmd-1", "type": "set_access_level", "level": expected }),
        );
    }
}

#[test]
fn a_fork_launch_names_the_parent_session_and_the_anchor() {
    let parent = NativeSessionId::new("sess-old");
    let at_anchor =
        HeadlessLaunchRequest::fork("/repo", parent.clone(), Some(Anchor::claude_uuid("uuid-9")))
            .with_session_id(NativeSessionId::new("sess-new"));
    assert_json_roundtrip(
        &at_anchor,
        json!({
            "cwd": "/repo",
            "session": {
                "type": "fork",
                "parent_session_id": "sess-old",
                "at": { "kind": "claude_uuid", "value": "uuid-9" },
                "session_id": "sess-new"
            },
            "access_level": "full_access"
        }),
    );
    assert_json_roundtrip(
        &HeadlessLaunchRequest::fork("/repo", parent, None),
        json!({
            "cwd": "/repo",
            "session": { "type": "fork", "parent_session_id": "sess-old" },
            "access_level": "full_access"
        }),
    );
}

#[test]
fn sign_in_one_shot_and_probe_requests_carry_the_profile() {
    let profile = LaunchProfile {
        binary: Some(PathBuf::from("/opt/claude")),
        extra_args: vec!["--verbose".to_owned()],
        env: BTreeMap::from([("A".to_owned(), "1".to_owned())]),
        home_dir: Some(PathBuf::from("/homes/work")),
        api_key: None,
        auth_method: None,
        gcp_project: None,
        gcp_location: None,
    };
    assert_json_roundtrip(
        &SignInLaunchRequest {
            cwd: PathBuf::from("/repo"),
            profile: profile.clone(),
        },
        json!({
            "cwd": "/repo",
            "binary": "/opt/claude",
            "extra_args": ["--verbose"],
            "env": { "A": "1" },
            "home_dir": "/homes/work"
        }),
    );
    assert_json_roundtrip(
        &SignInLaunchRequest {
            cwd: PathBuf::from("/repo"),
            profile: LaunchProfile::default(),
        },
        json!({ "cwd": "/repo" }),
    );
    let agy_profile = LaunchProfile {
        auth_method: Some(stead_harness::AgyAuth::AgentPlatform),
        gcp_project: Some("my-proj".to_owned()),
        gcp_location: Some("us-central1".to_owned()),
        api_key: Some("k".to_owned()),
        ..LaunchProfile::default()
    };
    assert_json_roundtrip(
        &SignInLaunchRequest {
            cwd: PathBuf::from("/repo"),
            profile: agy_profile,
        },
        json!({
            "cwd": "/repo",
            "api_key": "k",
            "auth_method": "agent_platform",
            "gcp_project": "my-proj",
            "gcp_location": "us-central1"
        }),
    );
    assert_json_roundtrip(
        &OneShotLaunchRequest {
            cwd: PathBuf::from("/tmp"),
            model: "haiku".to_owned(),
            prompt: "Write a title".to_owned(),
            state_dir: None,
            profile: LaunchProfile::default(),
        },
        json!({ "cwd": "/tmp", "model": "haiku", "prompt": "Write a title" }),
    );
    for (probe, expected) in [
        (ProbeKind::Version, "version"),
        (ProbeKind::Usage, "usage"),
        (ProbeKind::Models, "models"),
    ] {
        assert_json_roundtrip(
            &ProbeLaunchRequest {
                cwd: PathBuf::from("/tmp"),
                probe,
                profile: profile.clone(),
            },
            json!({
                "cwd": "/tmp",
                "probe": expected,
                "binary": "/opt/claude",
                "extra_args": ["--verbose"],
                "env": { "A": "1" },
                "home_dir": "/homes/work"
            }),
        );
    }
}

#[test]
fn probe_reports_roundtrip() {
    assert_json_roundtrip(
        &ProbeReport::Version {
            version: "1.10.0".to_owned(),
        },
        json!({ "type": "version", "version": "1.10.0" }),
    );
    assert_json_roundtrip(
        &ProbeReport::Usage {
            windows: vec![UsageWindow {
                name: "Weekly".to_owned(),
                used_percent: 40,
                resets_at: Some(Timestamp::from_unix_millis(5)),
            }],
        },
        json!({
            "type": "usage",
            "windows": [{ "name": "Weekly", "used_percent": 40, "resets_at": 5 }]
        }),
    );
    let model = HarnessModel {
        id: "opus".to_owned(),
        name: "Opus".to_owned(),
        description: Some("Opus 5.5".to_owned()),
        effort_levels: Some(vec!["low".to_owned(), "high".to_owned()]),
        default_effort: Some("high".to_owned()),
    };
    assert_json_roundtrip(
        &ProbeReport::Models {
            models: vec![model.clone()],
            default_model: Some("opus".to_owned()),
        },
        json!({
            "type": "models",
            "models": [{
                "id": "opus",
                "name": "Opus",
                "description": "Opus 5.5",
                "effort_levels": ["low", "high"],
                "default_effort": "high"
            }],
            "default_model": "opus"
        }),
    );
    assert_json_roundtrip(
        &Event::new(EventKind::ModelsChanged {
            models: vec![model],
            default_model: Some("opus".to_owned()),
        }),
        json!({
            "type": "models_changed",
            "models": [{
                "id": "opus",
                "name": "Opus",
                "description": "Opus 5.5",
                "effort_levels": ["low", "high"],
                "default_effort": "high"
            }],
            "default_model": "opus"
        }),
    );
}

#[test]
fn a_version_is_found_in_what_a_harness_prints() {
    for (output, expected) in [
        ("2.1.348 (Claude Code)\n", Some("2.1.348")),
        ("pi v1.10.0\n", Some("1.10.0")),
        ("agy/1.5.31 linux-x64", Some("1.5.31")),
        ("Version: 0.9.0-beta.2.\n", Some("0.9.0-beta.2")),
        ("requires glibc 2.39\ncodex-cli 0.80.1", Some("0.80.1")),
        ("command not found", None),
        ("", None),
    ] {
        assert_eq!(
            HarnessVersion::find_in(output).map(|version| version.to_string()),
            expected.map(str::to_owned),
            "{output:?}"
        );
    }
}

#[test]
fn session_reader_records_roundtrip() {
    assert_json_roundtrip(
        &SessionEvent {
            timestamp: Some(Timestamp::from_unix_millis(1_700_000_000_123)),
            event: Event::new(EventKind::TurnStarted {
                cause: TurnCause::Message,
            })
            .with_anchor(Anchor::pi_entry_id("e-1")),
        },
        json!({
            "timestamp": 1_700_000_000_123_i64,
            "event": {
                "anchor": { "kind": "pi_entry_id", "value": "e-1" },
                "type": "turn_started"
            }
        }),
    );

    let bare = DiscoveredSession::new(NativeSessionId::new("sess-1"));
    assert_json_roundtrip(
        &bare,
        json!({ "session_id": "sess-1", "being_written": false }),
    );
    assert_json_roundtrip(
        &DiscoveredSession {
            cwd: Some(PathBuf::from("/repo")),
            title: Some("Fix the build".to_owned()),
            created_at: Some(Timestamp::from_unix_millis(1)),
            updated_at: Some(Timestamp::from_unix_millis(2)),
            parent: Some(ParentLink {
                session_id: NativeSessionId::new("sess-0"),
                subagent: Some(SubagentScope::new("toolu_child")),
            }),
            fork: Some(ForkOrigin {
                session_id: NativeSessionId::new("sess-00"),
                at: Some(Anchor::pi_entry_id("e-9")),
            }),
            being_written: true,
            ..bare.clone()
        },
        json!({
            "session_id": "sess-1",
            "cwd": "/repo",
            "title": "Fix the build",
            "created_at": 1,
            "updated_at": 2,
            "parent": { "session_id": "sess-0", "subagent": "toolu_child" },
            "fork": { "session_id": "sess-00", "at": { "kind": "pi_entry_id", "value": "e-9" } },
            "being_written": true
        }),
    );
    for (reason, expected) in [
        (
            FlagReason::MissingTranscript,
            json!({ "type": "missing_transcript" }),
        ),
        (
            FlagReason::Undecodable {
                detail: "not JSON".to_owned(),
            },
            json!({ "type": "undecodable", "detail": "not JSON" }),
        ),
        (
            FlagReason::Unsupported {
                detail: "1.0 wrote it".to_owned(),
            },
            json!({ "type": "unsupported", "detail": "1.0 wrote it" }),
        ),
    ] {
        assert_json_roundtrip(
            &DiscoveredSession {
                flagged: Some(reason),
                ..bare.clone()
            },
            json!({ "session_id": "sess-1", "being_written": false, "flagged": expected }),
        );
    }
}

#[test]
fn a_harness_offers_only_the_access_levels_it_has_the_capability_for() {
    let pi = Capabilities::from_iter([Capability::Steer, Capability::FullAccess]);
    let claude = Capabilities::from_iter([
        Capability::SupervisedAccess,
        Capability::AutoAcceptEditsAccess,
        Capability::AutoAccess,
        Capability::FullAccess,
    ]);
    let offered = |capabilities: &Capabilities| -> Vec<AccessLevel> {
        AccessLevel::ALL
            .into_iter()
            .filter(|level| capabilities.supports(level.capability()))
            .collect()
    };
    assert_eq!(offered(&pi), [AccessLevel::FullAccess]);
    assert_eq!(
        offered(&claude),
        [
            AccessLevel::Supervised,
            AccessLevel::AutoAcceptEdits,
            AccessLevel::Auto,
            AccessLevel::FullAccess,
        ]
    );
}

#[test]
fn a_model_option_takes_only_its_own_values() {
    let switch = ModelOption {
        id: "fast".to_owned(),
        name: "Fast mode".to_owned(),
        description: String::new(),
        category: Some("speed".to_owned()),
        choices: Vec::new(),
    };
    let choice = |value: &str| ModelOptionChoice {
        value: value.to_owned(),
        name: value.to_owned(),
    };
    let one_of = ModelOption {
        category: None,
        choices: vec![choice("plain"), choice("true")],
        ..switch.clone()
    };
    let on = ModelOptionValue::Switch(true);
    let text = |text: &str| ModelOptionValue::Choice(text.to_owned());

    assert_eq!(switch.accept(&on), Some(on.clone()));
    assert_eq!(switch.accept(&text("true")), Some(on.clone()));
    assert_eq!(switch.accept(&text("on")), None);
    // The text `true` is one of its values, and a boolean never is.
    assert_eq!(one_of.accept(&text("true")), Some(text("true")));
    assert_eq!(one_of.accept(&on), None);
    assert_eq!(one_of.accept(&text("fancy")), None);

    assert_eq!(switch.standard(), ModelOptionValue::Switch(false));
    assert_eq!(one_of.standard(), text("plain"));
    assert!(switch.is_speed() && !one_of.is_speed());
}

#[test]
fn suggested_reply_event_and_capability_roundtrip() {
    let caps = Capabilities::from_iter([Capability::SuggestedReplies]);
    assert_json_roundtrip(&caps, json!(["suggested_replies"]));

    assert_json_roundtrip(
        &Event::new(EventKind::SuggestedReply {
            text: "Write tests for hello.txt".to_owned(),
        }),
        json!({
            "type": "suggested_reply",
            "text": "Write tests for hello.txt"
        }),
    );
}

#[test]
fn instructions_launch_field_and_events_roundtrip() {
    let req = HeadlessLaunchRequest::new_session("/workspace/repo")
        .with_instructions("# Stead\n\nHello.");
    assert_json_roundtrip(
        &req,
        json!({
            "cwd": "/workspace/repo",
            "session": { "type": "new" },
            "access_level": "full_access",
            "instructions": "# Stead\n\nHello."
        }),
    );

    assert_json_roundtrip(
        &Event::new(EventKind::Compacted),
        json!({ "type": "compacted" }),
    );

    assert_json_roundtrip(
        &Event::new(EventKind::PromptInstructionsDelivered {
            command_id: CommandId::new("cmd-9"),
            fingerprint: "abc123".to_owned(),
        })
        .with_anchor(Anchor::acp_message_id("msg-9")),
        json!({
            "anchor": { "kind": "acp_message_id", "value": "msg-9" },
            "type": "prompt_instructions_delivered",
            "command_id": "cmd-9",
            "fingerprint": "abc123"
        }),
    );
}
