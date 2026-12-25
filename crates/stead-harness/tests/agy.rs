//! Unit and integration tests for the Antigravity (`agy`) flavor adapter, launch specs, output
//! parsers, tested-version/fallback notices, and `AgyReader` child-work polling.

#[allow(dead_code)]
#[path = "agy_reader/home.rs"]
mod home;

use std::path::Path;

use serde_json::{Value, json};
use stead_harness::adapter::{Adapter, AdapterOutput, OutputStream};
use stead_harness::agy::{AgyAdapter, AgyReader};
use stead_harness::capabilities::{AccessLevel, Capability, HarnessVersion, TestedVersionRange};
use stead_harness::command::{Command, CommandBody, CommandId, ContentBlock};
use stead_harness::event::{
    Anchor, AnchorKind, BackgroundWorkReport, Event, EventKind, NativeSessionId, NoticeLevel,
    SubagentScope, ToolCallId, TurnCause, TurnOutcome,
};
use stead_harness::launch::{
    AgyAuth, HeadlessLaunchRequest, HeadlessSession, LaunchError, LaunchProfile,
    OneShotLaunchRequest, OutputError, ProbeKind, ProbeLaunchRequest, ProbeReport,
};
use stead_harness::request::{OptionId, QuestionAnswer, QuestionId};
use stead_harness::time::Timestamp;

fn feed_json(adapter: &mut AgyAdapter, value: &Value) {
    adapter.feed_output(OutputStream::Stdout, format!("{value}\n").as_bytes());
}

fn drain_events(adapter: &mut AgyAdapter) -> Vec<Event> {
    let mut events = Vec::new();
    while let Some(output) = adapter.poll_output() {
        if let AdapterOutput::Event { event } = output {
            events.push(event);
        }
    }
    events
}

fn drain_writes(adapter: &mut AgyAdapter) -> Vec<Value> {
    let mut writes = Vec::new();
    while let Some(output) = adapter.poll_output() {
        if let AdapterOutput::WriteBytes(write) = output {
            for line in String::from_utf8_lossy(&write.bytes).lines() {
                writes.push(serde_json::from_str(line).unwrap());
            }
        }
    }
    writes
}

fn open_session(
    version: &str,
    antigravity_meta: Option<Value>,
    session_id: &str,
) -> (AgyAdapter, Vec<Event>) {
    let mut adapter = AgyAdapter::new(
        Path::new("/work"),
        HeadlessSession::New { session_id: None },
    )
    .unwrap();
    let init = drain_writes(&mut adapter);
    assert_eq!(init[0]["method"], "initialize");
    assert_eq!(init[0]["params"]["protocolVersion"], 1);
    assert!(init[0]["params"]["clientCapabilities"]["elicitation"]["form"].is_object());

    let mut agent_caps = json!({
        "loadSession": true,
        "promptCapabilities": { "image": true },
        "sessionCapabilities": { "resume": {}, "fork": {} },
    });
    if let Some(meta) = antigravity_meta {
        agent_caps["_meta"] = json!({ "antigravity": meta });
    }
    feed_json(
        &mut adapter,
        &json!({
            "jsonrpc": "2.0",
            "id": init[0]["id"],
            "result": {
                "protocolVersion": 1,
                "agentCapabilities": agent_caps,
                "agentInfo": { "name": "Antigravity ACP Server", "version": version },
                "authMethods": []
            }
        }),
    );
    let open_req = drain_writes(&mut adapter);
    assert_eq!(open_req[0]["method"], "session/new");
    feed_json(
        &mut adapter,
        &json!({
            "jsonrpc": "2.0",
            "id": open_req[0]["id"],
            "result": {
                "sessionId": session_id,
                "modes": {
                    "currentModeId": "default",
                    "availableModes": [
                        { "id": "default", "name": "Default" },
                        { "id": "accept-edits", "name": "Accept edits" },
                        { "id": "plan", "name": "Plan" }
                    ]
                }
            }
        }),
    );
    let events = drain_events(&mut adapter);
    (adapter, events)
}

#[test]
fn static_and_live_capabilities_match_agy_contract() {
    let adapter = AgyAdapter::new(
        Path::new("/work"),
        HeadlessSession::New { session_id: None },
    )
    .unwrap();
    let caps = adapter.static_capabilities();
    assert!(caps.supports(Capability::Steer));
    assert!(caps.supports(Capability::StopEndsBackgroundWork));
    assert!(caps.supports(Capability::Fork));
    assert!(caps.supports(Capability::SystemPrompt));
    assert!(caps.supports(Capability::Questions));
    assert!(!caps.supports(Capability::WithdrawSteer));
    assert!(!caps.supports(Capability::ReportsSteerRead));
    assert!(!caps.supports(Capability::Rewind));
    assert!(!caps.supports(Capability::StopBackgroundWork));

    // Live capability reports SystemPrompt only when `_meta.antigravity.systemPrompt.append` is true.
    let (_, with_sp) = open_session(
        "1.6.4",
        Some(json!({ "systemPrompt": { "append": true } })),
        "s1",
    );
    let started = with_sp
        .iter()
        .find_map(|e| match &e.kind {
            EventKind::SessionStarted { capabilities, .. } => Some(capabilities),
            _ => None,
        })
        .unwrap();
    assert!(started.supports(Capability::SystemPrompt));
    assert!(started.supports(Capability::StopEndsBackgroundWork));
    assert!(!started.supports(Capability::WithdrawSteer));
    assert!(!started.supports(Capability::ReportsSteerRead));

    let (_, without_sp) = open_session(
        "1.6.4",
        Some(json!({ "systemPrompt": { "append": false } })),
        "s2",
    );
    let started = without_sp
        .iter()
        .find_map(|e| match &e.kind {
            EventKind::SessionStarted { capabilities, .. } => Some(capabilities),
            _ => None,
        })
        .unwrap();
    assert!(!started.supports(Capability::SystemPrompt));

    // Generic `sessionCapabilities.systemPrompt` does not satisfy agy's `_meta` flag.
    let mut generic_sp = AgyAdapter::new(
        Path::new("/work"),
        HeadlessSession::New { session_id: None },
    )
    .unwrap();
    let init = drain_writes(&mut generic_sp);
    feed_json(
        &mut generic_sp,
        &json!({
            "jsonrpc": "2.0",
            "id": init[0]["id"],
            "result": {
                "protocolVersion": 1,
                "agentCapabilities": {
                    "sessionCapabilities": { "resume": {}, "systemPrompt": {} }
                },
                "agentInfo": { "name": "Antigravity ACP Server", "version": "1.6.4" },
                "authMethods": []
            }
        }),
    );
    let open_req = drain_writes(&mut generic_sp);
    feed_json(
        &mut generic_sp,
        &json!({ "jsonrpc": "2.0", "id": open_req[0]["id"], "result": { "sessionId": "s3" } }),
    );
    let events = drain_events(&mut generic_sp);
    let started = events
        .iter()
        .find_map(|e| match &e.kind {
            EventKind::SessionStarted { capabilities, .. } => Some(capabilities),
            _ => None,
        })
        .unwrap();
    assert!(!started.supports(Capability::SystemPrompt));
}

#[test]
fn headless_launch_writes_settings_and_env_without_exposing_api_key_in_json() {
    let adapter = AgyAdapter::new(
        Path::new("/work"),
        HeadlessSession::New { session_id: None },
    )
    .unwrap();
    let mut request = HeadlessLaunchRequest::new_session("/work");
    request.profile = LaunchProfile {
        binary: None,
        extra_args: vec!["--verbose".to_owned()],
        env: [("FOO".to_owned(), "bar".to_owned())].into(),
        home_dir: Some("/home/dev/.gemini-work".into()),
        api_key: Some("secret-gemini-key".to_owned()),
        auth_method: Some(AgyAuth::ApiKey),
        gcp_project: Some("my-proj".to_owned()),
        gcp_location: Some("us-central1".to_owned()),
    };
    let spec = adapter.headless_launch_spec(&request).unwrap();
    assert_eq!(spec.binary.as_os_str(), "agy");
    assert_eq!(
        spec.args,
        [
            "acp",
            "--process-per-session",
            "--verbose",
            "--gemini-dir",
            "/home/dev/.gemini-work",
        ]
    );
    assert_eq!(spec.env.get("FOO").map(String::as_str), Some("bar"));
    assert_eq!(
        spec.env.get("GEMINI_API_KEY").map(String::as_str),
        Some("secret-gemini-key")
    );
    assert_eq!(spec.home_files.len(), 1);
    let file = &spec.home_files[0];
    assert_eq!(
        file.relative_path.as_path(),
        Path::new("antigravity-cli/settings.json")
    );
    assert_eq!(file.mode, Some(0o600));
    let json: Value = serde_json::from_slice(&file.contents).unwrap();
    assert_eq!(
        json,
        json!({
            "modelProvider": "gemini",
            "auth": { "type": "gemini-api-key" },
            "gcp": { "project": "my-proj", "location": "us-central1" }
        })
    );
    assert!(
        !String::from_utf8_lossy(&file.contents).contains("secret-gemini-key"),
        "API key must go in GEMINI_API_KEY env, never settings.json"
    );

    // Personal and AgentPlatform auth methods write the expected auth.type values and clear
    // modelProvider + unset gcp keys via `null` so RFC 7396 merge removes stale settings.
    for (auth, expected) in [
        (AgyAuth::Personal, "oauth-personal"),
        (AgyAuth::AgentPlatform, "agent-platform"),
    ] {
        let mut req = HeadlessLaunchRequest::new_session("/work");
        req.profile.home_dir = Some("/home/dev/.gemini".into());
        req.profile.auth_method = Some(auth);
        let spec = adapter.headless_launch_spec(&req).unwrap();
        let json: Value = serde_json::from_slice(&spec.home_files[0].contents).unwrap();
        assert_eq!(json["auth"]["type"], expected);
        assert_eq!(json["modelProvider"], Value::Null);
        assert_eq!(json["gcp"], json!({ "project": null, "location": null }));
    }

    // `business` auth is unsupported in agy 1.5-1.6.
    let mut business = HeadlessLaunchRequest::new_session("/work");
    business.profile.home_dir = Some("/home/dev/.gemini".into());
    business.profile.auth_method = Some(AgyAuth::Business);
    assert!(matches!(
        adapter.headless_launch_spec(&business),
        Err(LaunchError::Unsupported(_))
    ));

    // Settings require a home directory.
    let mut no_home = HeadlessLaunchRequest::new_session("/work");
    no_home.profile.auth_method = Some(AgyAuth::Personal);
    assert!(matches!(
        adapter.headless_launch_spec(&no_home),
        Err(LaunchError::InvalidRequest(_))
    ));

    // A profile with no auth/gcp/api_key fields writes no settings file.
    let plain = HeadlessLaunchRequest::new_session("/work");
    assert!(
        adapter
            .headless_launch_spec(&plain)
            .unwrap()
            .home_files
            .is_empty()
    );
}

#[test]
fn fork_is_restricted_to_the_latest_turn() {
    let parent = NativeSessionId::new("parent-1");
    let at_earlier = HeadlessSession::Fork {
        parent_session_id: parent.clone(),
        at: Some(Anchor::agy_step_index("3")),
        session_id: None,
    };
    assert!(matches!(
        AgyAdapter::new(Path::new("/work"), at_earlier.clone()),
        Err(LaunchError::Unsupported(_))
    ));

    let latest = HeadlessSession::Fork {
        parent_session_id: parent.clone(),
        at: None,
        session_id: None,
    };
    let adapter = AgyAdapter::new(Path::new("/work"), latest.clone()).unwrap();
    let ok_req = HeadlessLaunchRequest::fork("/work", parent.clone(), None);
    assert!(adapter.headless_launch_spec(&ok_req).is_ok());

    let bad_req = HeadlessLaunchRequest::fork("/work", parent, Some(Anchor::agy_step_index("3")));
    assert!(matches!(
        adapter.headless_launch_spec(&bad_req),
        Err(LaunchError::InvalidRequest(_) | LaunchError::Unsupported(_))
    ));
}

#[test]
fn tested_version_range_and_out_of_range_or_fallback_notices() {
    let adapter = AgyAdapter::new(
        Path::new("/work"),
        HeadlessSession::New { session_id: None },
    )
    .unwrap();
    assert_eq!(
        adapter.tested_versions(),
        TestedVersionRange::Range {
            min: HarnessVersion::new(1, 5, 31),
            max: Some(HarnessVersion::new(1, 6, 4)),
        }
    );

    let (_, in_range) = open_session("1.6.4", None, "s1");
    assert!(
        !in_range
            .iter()
            .any(|e| matches!(e.kind, EventKind::Notice { .. }))
    );

    let (out_of_range, events) = open_session("2.0.0", None, "s2");
    assert!(events.iter().any(|e| matches!(
        &e.kind,
        EventKind::Notice {
            level: NoticeLevel::Warning,
            text,
        } if text.contains("2.0.0") && text.contains("Antigravity")
    )));
    // Emitted only once even across save/restore and subsequent session_started events.
    let blob = out_of_range.save_state().unwrap();
    let mut restored = AgyAdapter::restore_state(&blob).unwrap();
    restored.feed_output(OutputStream::Stdout, b"");
    assert!(drain_events(&mut restored).is_empty());

    // Flavor fallback notice if agy ever negotiates ACP v2 instead of v1.
    let mut fallback = AgyAdapter::new(
        Path::new("/work"),
        HeadlessSession::New { session_id: None },
    )
    .unwrap();
    let init = drain_writes(&mut fallback);
    feed_json(
        &mut fallback,
        &json!({
            "jsonrpc": "2.0",
            "id": init[0]["id"],
            "result": {
                "protocolVersion": 2,
                "info": { "name": "Antigravity ACP Server", "version": "2.0.0" },
                "capabilities": { "session": {} }
            }
        }),
    );
    let events = drain_events(&mut fallback);
    assert!(events.iter().any(|e| matches!(
        &e.kind,
        EventKind::Notice {
            level: NoticeLevel::Warning,
            text,
        } if text.contains("falling back to generic ACP")
    )));
}

#[test]
fn steer_sends_second_prompt_and_keeps_turn_open_until_both_finish() {
    let (mut adapter, _) = open_session("1.6.4", None, "s1");
    adapter.handle_command(Command::prompt_text(CommandId::new("c1"), "Run long cmd"));
    let w1 = drain_writes(&mut adapter);
    assert_eq!(w1[0]["method"], "session/prompt");

    feed_json(
        &mut adapter,
        &json!({
            "jsonrpc": "2.0",
            "method": "session/update",
            "params": {
                "sessionId": "s1",
                "update": {
                    "sessionUpdate": "agent_message_chunk",
                    "content": { "type": "text", "text": "Working..." },
                    "messageId": "step-1"
                }
            }
        }),
    );
    let events = drain_events(&mut adapter);
    assert!(events.iter().any(|e| matches!(
        &e.kind,
        EventKind::AssistantMessageStarted { .. }
            if e.anchor == Some(Anchor::agy_step_index("1"))
    )));

    adapter.handle_command(Command::new(
        CommandId::new("c2"),
        CommandBody::Steer {
            content: vec![ContentBlock::text("Adjust course")],
        },
    ));
    let w2 = drain_writes(&mut adapter);
    assert_eq!(w2[0]["method"], "session/prompt");
    assert_eq!(w2[0]["params"]["prompt"][0]["text"], "Adjust course");

    // First prompt answers `end_turn` early while steer is still open.
    feed_json(
        &mut adapter,
        &json!({
            "jsonrpc": "2.0",
            "id": w1[0]["id"],
            "result": {
                "stopReason": "end_turn",
                "usage": { "inputTokens": 10, "outputTokens": 4, "totalTokens": 14 }
            }
        }),
    );
    let mid_events = drain_events(&mut adapter);
    assert!(
        !mid_events
            .iter()
            .any(|e| matches!(e.kind, EventKind::TurnFinished { .. })),
        "Turn must stay open while steer prompt is in flight"
    );

    // Second prompt completes and closes the Turn with summed usage.
    feed_json(
        &mut adapter,
        &json!({
            "jsonrpc": "2.0",
            "id": w2[0]["id"],
            "result": {
                "stopReason": "end_turn",
                "usage": { "inputTokens": 15, "outputTokens": 6, "totalTokens": 21 }
            }
        }),
    );
    let end_events = drain_events(&mut adapter);
    assert!(end_events.iter().any(|e| matches!(
        e.kind,
        EventKind::TurnUsage {
            input_tokens: 25,
            output_tokens: 10,
            ..
        }
    )));
    assert!(end_events.iter().any(|e| matches!(
        e.kind,
        EventKind::TurnFinished {
            outcome: TurnOutcome::Completed
        }
    )));

    // WithdrawSteer is unsupported.
    adapter.handle_command(Command::new(
        CommandId::new("c3"),
        CommandBody::WithdrawSteer {
            steer: CommandId::new("c2"),
        },
    ));
    assert!(drain_writes(&mut adapter).is_empty());

    // If prompt 1 answered `end_turn` early while steer is open and the steer is later refused,
    // the steer is settled as untaken and the Turn still closes with prompt 1's outcome and usage.
    adapter.handle_command(Command::prompt_text(CommandId::new("p1"), "Run cmd 2"));
    let pw1 = drain_writes(&mut adapter);
    feed_json(
        &mut adapter,
        &json!({
            "jsonrpc": "2.0",
            "method": "session/update",
            "params": {
                "sessionId": "s1",
                "update": {
                    "sessionUpdate": "agent_message_chunk",
                    "content": { "type": "text", "text": "Running 2" },
                    "messageId": "step-2"
                }
            }
        }),
    );
    let _ = drain_events(&mut adapter);
    adapter.handle_command(Command::new(
        CommandId::new("s2"),
        CommandBody::Steer {
            content: vec![ContentBlock::text("Rejected steer")],
        },
    ));
    let pw2 = drain_writes(&mut adapter);
    feed_json(
        &mut adapter,
        &json!({
            "jsonrpc": "2.0",
            "id": pw1[0]["id"],
            "result": {
                "stopReason": "end_turn",
                "usage": { "inputTokens": 7, "outputTokens": 3, "totalTokens": 10 }
            }
        }),
    );
    assert!(
        !drain_events(&mut adapter)
            .iter()
            .any(|e| matches!(e.kind, EventKind::TurnFinished { .. }))
    );
    feed_json(
        &mut adapter,
        &json!({
            "jsonrpc": "2.0",
            "id": pw2[0]["id"],
            "error": { "code": -32000, "message": "busy" }
        }),
    );
    let refusal_events = drain_events(&mut adapter);
    assert!(refusal_events.iter().any(|e| matches!(
        &e.kind,
        EventKind::Notice { text, .. } if text.contains("busy")
    )));
    assert!(refusal_events.iter().any(|e| matches!(
        e.kind,
        EventKind::TurnUsage {
            input_tokens: 7,
            output_tokens: 3,
            ..
        }
    )));
    assert!(refusal_events.iter().any(|e| matches!(
        e.kind,
        EventKind::TurnFinished {
            outcome: TurnOutcome::Completed
        }
    )));

    // 1. Prompt 1 returns early end_turn with usage before any session/update while steer is open.
    adapter.handle_command(Command::prompt_text(CommandId::new("u1"), "Immediate"));
    let uw1 = drain_writes(&mut adapter);
    adapter.handle_command(Command::new(
        CommandId::new("u2"),
        CommandBody::Steer {
            content: vec![ContentBlock::text("Follow")],
        },
    ));
    let uw2 = drain_writes(&mut adapter);
    feed_json(
        &mut adapter,
        &json!({
            "jsonrpc": "2.0",
            "id": uw1[0]["id"],
            "result": {
                "stopReason": "end_turn",
                "usage": { "inputTokens": 4, "outputTokens": 2, "totalTokens": 6 }
            }
        }),
    );
    let u_mid = drain_events(&mut adapter);
    let turn_pos = u_mid
        .iter()
        .position(|e| matches!(e.kind, EventKind::TurnStarted { .. }))
        .expect("TurnStarted before UserMessage");
    let msg_pos = u_mid
        .iter()
        .position(|e| matches!(e.kind, EventKind::UserMessage { .. }))
        .expect("UserMessage");
    assert!(turn_pos < msg_pos);
    // 2. Interrupt then refuse steer -> closes as Interrupted (not Completed) and keeps prompt 1 usage.
    adapter.handle_command(Command::new(CommandId::new("ui"), CommandBody::Interrupt));
    let _ = drain_writes(&mut adapter);
    feed_json(
        &mut adapter,
        &json!({
            "jsonrpc": "2.0",
            "id": uw2[0]["id"],
            "error": { "code": -32800, "message": "cancelled" }
        }),
    );
    let u_end = drain_events(&mut adapter);
    assert!(u_end.iter().any(|e| matches!(
        e.kind,
        EventKind::TurnUsage {
            input_tokens: 4,
            output_tokens: 2,
            ..
        }
    )));
    assert!(u_end.iter().any(|e| matches!(
        e.kind,
        EventKind::TurnFinished {
            outcome: TurnOutcome::Interrupted
        }
    )));

    // 3. Single agy prompt completing immediately with usage and no session/update preserves usage.
    adapter.handle_command(Command::prompt_text(CommandId::new("solo"), "Instant"));
    let sw = drain_writes(&mut adapter);
    feed_json(
        &mut adapter,
        &json!({
            "jsonrpc": "2.0",
            "id": sw[0]["id"],
            "result": {
                "stopReason": "end_turn",
                "usage": { "inputTokens": 9, "outputTokens": 5, "totalTokens": 14 }
            }
        }),
    );
    let solo_events = drain_events(&mut adapter);
    assert!(solo_events.iter().any(|e| matches!(
        e.kind,
        EventKind::TurnUsage {
            input_tokens: 9,
            output_tokens: 5,
            ..
        }
    )));

    // 4. Prompt 1 refused after starting output while steer is open, then steer also refused -> closes Turn.
    adapter.handle_command(Command::prompt_text(
        CommandId::new("r1"),
        "Fail after start",
    ));
    let rw1 = drain_writes(&mut adapter);
    feed_json(
        &mut adapter,
        &json!({
            "jsonrpc": "2.0",
            "method": "session/update",
            "params": {
                "sessionId": "s1",
                "update": {
                    "sessionUpdate": "agent_message_chunk",
                    "content": { "type": "text", "text": "Partial" },
                    "messageId": "step-9"
                }
            }
        }),
    );
    let _ = drain_events(&mut adapter);
    adapter.handle_command(Command::new(
        CommandId::new("r2"),
        CommandBody::Steer {
            content: vec![ContentBlock::text("Also fails")],
        },
    ));
    let rw2 = drain_writes(&mut adapter);
    feed_json(
        &mut adapter,
        &json!({
            "jsonrpc": "2.0",
            "id": rw1[0]["id"],
            "error": { "code": -32000, "message": "boom" }
        }),
    );
    assert!(
        !drain_events(&mut adapter)
            .iter()
            .any(|e| matches!(e.kind, EventKind::TurnFinished { .. }))
    );
    feed_json(
        &mut adapter,
        &json!({
            "jsonrpc": "2.0",
            "id": rw2[0]["id"],
            "error": { "code": -32000, "message": "still boom" }
        }),
    );
    let double_refusal = drain_events(&mut adapter);
    assert!(double_refusal.iter().any(|e| matches!(
        e.kind,
        EventKind::TurnFinished {
            outcome: TurnOutcome::Failed { .. }
        }
    )));
}

#[test]
fn promptless_activity_opens_harness_turn_and_ends_at_next_usage_update() {
    let (mut adapter, _) = open_session("1.6.4", None, "s1");

    // Initial zero usage_update must not open a bogus Harness Turn.
    feed_json(
        &mut adapter,
        &json!({
            "jsonrpc": "2.0",
            "method": "session/update",
            "params": {
                "sessionId": "s1",
                "update": { "sessionUpdate": "usage_update", "used": 0, "size": 100000 }
            }
        }),
    );
    let initial = drain_events(&mut adapter);
    assert!(
        !initial
            .iter()
            .any(|e| matches!(e.kind, EventKind::TurnStarted { .. }))
    );

    // Promptless wake starts a Turn with `TurnCause::Harness`.
    feed_json(
        &mut adapter,
        &json!({
            "jsonrpc": "2.0",
            "method": "session/update",
            "params": {
                "sessionId": "s1",
                "update": {
                    "sessionUpdate": "agent_message_chunk",
                    "content": { "type": "text", "text": "Task done" },
                    "messageId": "step-5"
                }
            }
        }),
    );
    let wake_events = drain_events(&mut adapter);
    assert!(wake_events.iter().any(|e| matches!(
        e.kind,
        EventKind::TurnStarted {
            cause: TurnCause::Harness
        }
    )));
    assert!(!wake_events.iter().any(|e| matches!(
        e.kind,
        EventKind::BackgroundWorkChanged {
            report: BackgroundWorkReport::Reported { .. }
        }
    )));

    // Next usage_update ends the Harness Turn.
    feed_json(
        &mut adapter,
        &json!({
            "jsonrpc": "2.0",
            "method": "session/update",
            "params": {
                "sessionId": "s1",
                "update": { "sessionUpdate": "usage_update", "used": 42, "size": 100000 }
            }
        }),
    );
    let end_events = drain_events(&mut adapter);
    assert!(end_events.iter().any(|e| matches!(
        e.kind,
        EventKind::TurnFinished {
            outcome: TurnOutcome::Completed
        }
    )));

    // Interrupting a promptless wake Turn ends it as Interrupted on the next usage_update.
    feed_json(
        &mut adapter,
        &json!({
            "jsonrpc": "2.0",
            "method": "session/update",
            "params": {
                "sessionId": "s1",
                "update": {
                    "sessionUpdate": "agent_message_chunk",
                    "content": { "type": "text", "text": "Wake again" },
                    "messageId": "step-6"
                }
            }
        }),
    );
    let _ = drain_events(&mut adapter);
    adapter.handle_command(Command::new(CommandId::new("wi"), CommandBody::Interrupt));
    let _ = drain_writes(&mut adapter);
    feed_json(
        &mut adapter,
        &json!({
            "jsonrpc": "2.0",
            "method": "session/update",
            "params": {
                "sessionId": "s1",
                "update": { "sessionUpdate": "usage_update", "used": 80, "size": 100000 }
            }
        }),
    );
    assert!(drain_events(&mut adapter).iter().any(|e| matches!(
        e.kind,
        EventKind::TurnFinished {
            outcome: TurnOutcome::Interrupted
        }
    )));
}

#[test]
fn agy_form_pairs_qn_with_qn_other_and_sorts_numerically() {
    let (mut adapter, _) = open_session("1.6.4", None, "s1");
    adapter.handle_command(Command::prompt_text(CommandId::new("c1"), "Ask"));
    let _ = drain_writes(&mut adapter);
    feed_json(
        &mut adapter,
        &json!({
            "jsonrpc": "2.0",
            "id": "req-1",
            "method": "elicitation/create",
            "params": {
                "sessionId": "s1",
                "mode": "form",
                "message": "Three questions.",
                "requestedSchema": {
                    "type": "object",
                    "properties": {
                        "q10": { "type": "string", "title": "Ten?", "oneOf": [{ "const": "1", "title": "A" }] },
                        "q10_other": { "type": "string", "title": "Other" },
                        "q2": { "type": "array", "title": "Two?", "items": { "anyOf": [{ "const": "1", "title": "X" }, { "const": "2", "title": "Y" }] } },
                        "q2_other": { "type": "string", "title": "Other" },
                        "q1": { "type": "string", "title": "One?", "oneOf": [{ "const": "1", "title": "Yes" }, { "const": "2", "title": "No" }] },
                        "q1_other": { "type": "string", "title": "Other" },
                        "q3": { "type": "string", "title": "Three?", "oneOf": [{ "const": "1", "title": "Yes" }] },
                        "q3_other": { "type": "string", "title": "Other", "minLength": 2 },
                        "q4": { "type": "string", "title": "Four?", "oneOf": [{ "const": "1", "title": "Yes" }] },
                        "q4_other": { "type": "string", "title": "Other" },
                        "q5": { "type": "string", "title": "Five?" },
                        "q5_other": { "type": "string", "title": "Other" },
                        "q6": { "type": "string", "title": "Six?", "oneOf": [{ "const": "1", "title": "Yes" }] },
                        "q6_other": { "type": "string", "title": "Other", "default": "fallback" },
                        "q99_other": { "type": "string", "title": "Orphan" }
                    },
                    "required": ["q4"]
                }
            }
        }),
    );
    let events = drain_events(&mut adapter);
    let (req_id, questions) = events
        .iter()
        .find_map(|e| match &e.kind {
            EventKind::QuestionAsked {
                request_id,
                questions,
                ..
            } => Some((request_id.clone(), questions)),
            _ => None,
        })
        .unwrap();
    let ids: Vec<&str> = questions.iter().map(|q| q.id.as_str()).collect();
    assert_eq!(
        ids,
        [
            "q1",
            "q2",
            "q3",
            "q3_other",
            "q4",
            "q4_other",
            "q5",
            "q5_other",
            "q6",
            "q6_other",
            "q10",
            "q99_other"
        ]
    );
    assert_eq!(questions[0].header.as_deref(), Some("One?"));
    assert_eq!(questions[0].text, "Three questions.");
    assert!(questions[0].free_text);
    assert!(questions[1].multi_select);
    assert!(questions[1].free_text);
    assert!(
        !questions[2].free_text,
        "constrained q3_other must stay standalone"
    );
    assert!(
        !questions[4].free_text,
        "required q4 must not fold q4_other into free_text"
    );
    assert!(
        !questions[8].free_text,
        "defaulted q6_other must stay standalone"
    );
    assert!(questions[10].free_text);

    adapter.handle_command(Command::new(
        CommandId::new("c2"),
        CommandBody::AnswerQuestion {
            request_id: req_id,
            answers: vec![
                QuestionAnswer {
                    question_id: QuestionId::new("q1"),
                    selected: vec![OptionId::new("1")],
                    text: Some("custom".to_owned()),
                },
                QuestionAnswer {
                    question_id: QuestionId::new("q2"),
                    selected: vec![OptionId::new("1"), OptionId::new("2")],
                    text: None,
                },
                QuestionAnswer {
                    question_id: QuestionId::new("q3"),
                    selected: vec![OptionId::new("1")],
                    text: None,
                },
                QuestionAnswer {
                    question_id: QuestionId::new("q3_other"),
                    selected: Vec::new(),
                    text: Some("ok".to_owned()),
                },
                QuestionAnswer {
                    question_id: QuestionId::new("q4"),
                    selected: vec![OptionId::new("1")],
                    text: None,
                },
                QuestionAnswer {
                    question_id: QuestionId::new("q4_other"),
                    selected: Vec::new(),
                    text: None,
                },
                QuestionAnswer {
                    question_id: QuestionId::new("q5"),
                    selected: Vec::new(),
                    text: Some("text-only".to_owned()),
                },
                QuestionAnswer {
                    question_id: QuestionId::new("q5_other"),
                    selected: Vec::new(),
                    text: None,
                },
                QuestionAnswer {
                    question_id: QuestionId::new("q6"),
                    selected: vec![OptionId::new("1")],
                    text: None,
                },
                QuestionAnswer {
                    question_id: QuestionId::new("q6_other"),
                    selected: Vec::new(),
                    text: None,
                },
                QuestionAnswer {
                    question_id: QuestionId::new("q10"),
                    selected: Vec::new(),
                    text: Some("free only".to_owned()),
                },
                QuestionAnswer {
                    question_id: QuestionId::new("q99_other"),
                    selected: Vec::new(),
                    text: None,
                },
            ],
        },
    ));
    let replies = drain_writes(&mut adapter);
    assert_eq!(
        replies[0]["result"],
        json!({
            "action": "accept",
            "content": {
                "q1": "1",
                "q1_other": "custom",
                "q2": ["1", "2"],
                "q3": "1",
                "q3_other": "ok",
                "q4": "1",
                "q5": "text-only",
                "q6": "1",
                "q10_other": "free only"
            }
        })
    );
}

#[test]
fn one_shot_and_usage_probe_specs_and_parsers() {
    let adapter = AgyAdapter::new(
        Path::new("/work"),
        HeadlessSession::New { session_id: None },
    )
    .unwrap();
    let mut profile = LaunchProfile {
        api_key: Some("k-secret".to_owned()),
        auth_method: Some(AgyAuth::ApiKey),
        ..LaunchProfile::default()
    };
    let one_shot = adapter
        .one_shot_launch_spec(&OneShotLaunchRequest {
            cwd: "/work".into(),
            prompt: "Summarize this".to_owned(),
            model: "gemini-3.1-flash-lite".to_owned(),
            state_dir: None,
            profile: profile.clone(),
        })
        .unwrap();
    assert_eq!(one_shot.binary.as_os_str(), "agy");
    assert_eq!(
        one_shot.env.get("GEMINI_API_KEY").map(String::as_str),
        Some("k-secret")
    );
    assert!(one_shot.args.contains(&"-p=Summarize this".to_owned()));
    assert!(one_shot.args.contains(&"--output-format".to_owned()));
    assert!(one_shot.args.contains(&"json".to_owned()));
    assert!(one_shot.args.contains(&"--model".to_owned()));
    assert!(one_shot.args.contains(&"gemini-3.1-flash-lite".to_owned()));
    assert!(
        one_shot
            .args
            .contains(&"--disable-slash-commands".to_owned())
    );
    assert!(one_shot.args.contains(&"--settings".to_owned()));

    assert_eq!(
        adapter.parse_one_shot(br#"{"status":"SUCCESS","response":"  Short Title \n"}"#),
        Ok("Short Title".to_owned())
    );
    assert_eq!(
        adapter.parse_one_shot(b"{\n  \"status\": \"SUCCESS\",\n  \"response\": \"Pretty\"\n}\n"),
        Ok("Pretty".to_owned())
    );
    assert_eq!(
        adapter.parse_one_shot(
            b"{\"status\":\"SUCCESS\",\"response\":\"Title\"}\n{\"note\":\"ignored\"}\n"
        ),
        Ok("Title".to_owned())
    );
    assert!(matches!(
        adapter.parse_one_shot(b"{}"),
        Err(OutputError::Malformed(_))
    ));
    assert!(matches!(
        adapter.parse_one_shot(br#"{"status":"ERROR","error":"auth failed"}"#),
        Err(OutputError::Failed(msg)) if msg == "auth failed"
    ));
    assert!(matches!(
        adapter.parse_one_shot(br#"{"status":"SUCCESS","response":"   "}"#),
        Err(OutputError::Malformed(_))
    ));
    assert!(matches!(
        adapter.parse_one_shot(b"not json"),
        Err(OutputError::Malformed(_))
    ));

    profile.home_dir = Some("/home/dev/.gemini".into());
    let usage_spec = adapter
        .probe_launch_spec(&ProbeLaunchRequest {
            cwd: "/work".into(),
            probe: ProbeKind::Usage,
            profile: profile.clone(),
        })
        .unwrap();
    assert_eq!(usage_spec.args, ["usage", "--output-format", "json"]);
    assert_eq!(
        usage_spec.env.get("GEMINI_API_KEY").map(String::as_str),
        Some("k-secret")
    );

    let version_spec = adapter
        .probe_launch_spec(&ProbeLaunchRequest {
            cwd: "/work".into(),
            probe: ProbeKind::Version,
            profile,
        })
        .unwrap();
    assert_eq!(version_spec.args, ["--version"]);
    assert_eq!(
        adapter.parse_probe(ProbeKind::Version, b"agy 1.6.4\n"),
        Ok(ProbeReport::Version {
            version: "1.6.4".to_owned()
        })
    );

    let usage_json = br#"{
        "status": "success",
        "command": {
            "status": "success",
            "data": {
                "groups": [
                    {
                        "id": "gemini",
                        "name": "Gemini",
                        "buckets": [
                            { "id": "5h", "window": "5h", "remaining_fraction": 0.25, "reset_time": "2026-12-20T18:05:08Z" },
                            { "id": "info", "window": "plan" },
                            { "id": "weekly", "window": "weekly", "remaining_fraction": 1.0, "reset_time": "1970-01-01T00:00:00Z" }
                        ]
                    }
                ]
            }
        }
    }"#;
    let parsed = adapter.parse_probe(ProbeKind::Usage, usage_json).unwrap();
    match parsed {
        ProbeReport::Usage { windows } => {
            assert_eq!(windows.len(), 2);
            assert_eq!(windows[0].name, "Gemini (5h)");
            assert_eq!(windows[0].used_percent, 75);
            assert_eq!(
                windows[0].resets_at,
                Some(Timestamp::from_unix_millis(1_797_789_908_000))
            );
            assert_eq!(windows[1].name, "Gemini (weekly)");
            assert_eq!(windows[1].used_percent, 0);
            assert_eq!(windows[1].resets_at, None);
        }
        other => panic!("expected Usage, got {other:?}"),
    }
    assert!(matches!(
        adapter.parse_probe(
            ProbeKind::Usage,
            br#"{"status":"error","error":"Please sign in"}"#
        ),
        Err(OutputError::Failed(msg)) if msg == "Please sign in"
    ));
    assert!(matches!(
        adapter.parse_probe(ProbeKind::Usage, b""),
        Err(OutputError::Malformed(_))
    ));
}

#[test]
fn child_work_polls_subagents_with_per_child_anchors_and_survives_restore() {
    let fixture = home::Home::pinned();
    let reader: AgyReader = fixture.reader();
    let parent = NativeSessionId::new("00000000-0000-4000-8000-000000000001");
    let child = NativeSessionId::new("00000000-0000-4000-8000-000000000002");

    let mut adapter = AgyAdapter::new(
        Path::new("/work"),
        HeadlessSession::Resume {
            session_id: parent.clone(),
        },
    )
    .unwrap()
    .with_access_level(AccessLevel::FullAccess);

    let first = adapter.poll_child_work(&reader).unwrap();
    assert!(!first.is_empty());
    let child_events: Vec<_> = first.iter().filter(|e| e.scope.is_some()).collect();
    assert!(!child_events.is_empty());
    assert!(
        child_events
            .iter()
            .all(|e| e.scope == Some(SubagentScope::new(child.as_str()))),
        "all child events must carry the child's own SubagentScope"
    );
    assert!(!child_events.iter().any(|e| matches!(
        e.kind,
        EventKind::TurnStarted { .. } | EventKind::TurnFinished { .. }
    )));
    assert!(
        first.iter().any(|e| e.scope.is_none()
            && matches!(
                &e.kind,
                EventKind::SubagentFinished { subagent, .. } if subagent.as_str() == child.as_str()
            )),
        "parent transcript SubagentFinished must be surfaced live"
    );
    assert_eq!(
        adapter.subagent_cursor(&child).map(|a| a.kind),
        Some(AnchorKind::AgyStepIndex)
    );

    // Polling again emits no duplicates, even after save/restore.
    let blob = adapter.save_state().unwrap();
    let mut restored = AgyAdapter::restore_state(&blob).unwrap();
    assert_eq!(restored.tracked_subagents(), vec![child.clone()]);
    assert!(restored.poll_child_work(&reader).unwrap().is_empty());

    // A fresh resumed adapter seeded via `with_cursors` emits no duplicates either.
    let mut seeded = AgyAdapter::new(
        Path::new("/work"),
        HeadlessSession::Resume {
            session_id: parent.clone(),
        },
    )
    .unwrap()
    .with_cursors(
        Some(Anchor::agy_step_index("999")),
        [(
            child.clone(),
            adapter.subagent_cursor(&child).unwrap().clone(),
        )]
        .into(),
    );
    assert!(seeded.poll_child_work(&reader).unwrap().is_empty());

    // Staging prevents losing child A's events when child B fails to decode.
    let bad_child = NativeSessionId::new("00000000-0000-4000-8000-000000000099");
    let bad_path = fixture
        .path()
        .join("brain")
        .join(bad_child.as_str())
        .join(".system_generated/logs/transcript_full.jsonl");
    std::fs::create_dir_all(bad_path.parent().unwrap()).unwrap();
    std::fs::write(&bad_path, "{not valid json\n").unwrap();
    let child_transcript = fixture.transcript(child.as_str());
    let mut text = std::fs::read_to_string(&child_transcript).unwrap();
    text.push_str(
        r#"{"step_index":99,"type":"CORTEX_STEP_TYPE_PLANNER_RESPONSE","status":"DONE","created_at":"2026-12-20T18:05:09Z","content":"New step."}"#,
    );
    text.push('\n');
    std::fs::write(&child_transcript, text).unwrap();
    let mut staged = AgyAdapter::new(
        Path::new("/work"),
        HeadlessSession::Resume { session_id: parent },
    )
    .unwrap()
    .with_cursors(
        Some(Anchor::agy_step_index("999")),
        [
            (
                child.clone(),
                adapter.subagent_cursor(&child).unwrap().clone(),
            ),
            (bad_child.clone(), Anchor::agy_step_index("0")),
        ]
        .into(),
    );
    let partial = staged.poll_child_work(&reader).unwrap();
    assert!(
        partial
            .iter()
            .any(|e| e.scope == Some(SubagentScope::new(child.as_str())))
    );
    assert_eq!(
        staged.subagent_cursor(&child),
        Some(&Anchor::agy_step_index("99"))
    );
    assert_eq!(
        staged.subagent_cursor(&bad_child),
        Some(&Anchor::agy_step_index("0"))
    );
    assert!(staged.poll_child_work(&reader).is_err());
    assert_eq!(
        staged.subagent_cursor(&bad_child),
        Some(&Anchor::agy_step_index("0"))
    );

    // Live invoke_subagent result also registers the child subagent and emits SubagentStarted.
    let (mut live, _) = open_session("1.6.4", None, "parent-live");
    feed_json(
        &mut live,
        &json!({
            "jsonrpc": "2.0",
            "method": "session/update",
            "params": {
                "sessionId": "parent-live",
                "update": {
                    "sessionUpdate": "tool_call",
                    "toolCallId": "call-sub",
                    "name": "invoke_subagent",
                    "kind": "other",
                    "status": "in_progress",
                    "title": "Invoke subagent",
                    "rawInput": { "Role": "Researcher", "TypeName": "research", "Prompt": "Look" }
                }
            }
        }),
    );
    feed_json(
        &mut live,
        &json!({
            "jsonrpc": "2.0",
            "method": "session/update",
            "params": {
                "sessionId": "parent-live",
                "update": {
                    "sessionUpdate": "tool_call_update",
                    "toolCallId": "call-sub",
                    "status": "completed",
                    "rawOutput": { "output": "Started {\"conversationId\":\"child-live\"} successfully." }
                }
            }
        }),
    );
    let live_events = drain_events(&mut live);
    assert!(live_events.iter().any(|e| matches!(
        &e.kind,
        EventKind::SubagentStarted {
            subagent,
            call_id: Some(id),
            description,
            agent_type: Some(agent_type),
            prompt: Some(prompt),
        } if subagent.as_str() == "child-live"
            && *id == ToolCallId::new("call-sub")
            && description == "Researcher"
            && agent_type == "research"
            && prompt == "Look"
    )));
    // Non-JSON preamble in ToolOutputDelta does not hide rawOutput JSON on ToolCallFinished.
    feed_json(
        &mut live,
        &json!({
            "jsonrpc": "2.0",
            "method": "session/update",
            "params": {
                "sessionId": "parent-live",
                "update": {
                    "sessionUpdate": "tool_call",
                    "toolCallId": "call-sub-2",
                    "name": "invoke_subagent",
                    "kind": "other",
                    "status": "in_progress",
                    "title": "Invoke subagent",
                    "rawInput": { "Role": "Verifier", "TypeName": "research", "Prompt": "Check" }
                }
            }
        }),
    );
    feed_json(
        &mut live,
        &json!({
            "jsonrpc": "2.0",
            "method": "session/update",
            "params": {
                "sessionId": "parent-live",
                "update": {
                    "sessionUpdate": "tool_call_update",
                    "toolCallId": "call-sub-2",
                    "status": "in_progress",
                    "content": [{ "type": "content", "content": { "type": "text", "text": "Launching...\n" } }]
                }
            }
        }),
    );
    feed_json(
        &mut live,
        &json!({
            "jsonrpc": "2.0",
            "method": "session/update",
            "params": {
                "sessionId": "parent-live",
                "update": {
                    "sessionUpdate": "tool_call_update",
                    "toolCallId": "call-sub-2",
                    "status": "completed",
                    "rawOutput": { "output": "Started {\"conversationId\":\"child-live-2\"} successfully." }
                }
            }
        }),
    );
    let live_events_2 = drain_events(&mut live);
    assert!(live_events_2.iter().any(|e| matches!(
        &e.kind,
        EventKind::SubagentStarted { subagent, .. } if subagent.as_str() == "child-live-2"
    )));
    assert_eq!(
        live.tracked_subagents(),
        vec![
            NativeSessionId::new("child-live"),
            NativeSessionId::new("child-live-2"),
        ]
    );

    // `manage_subagents` kill emits Stopped once; `send_message` resumes tracking for a later kill.
    feed_json(
        &mut live,
        &json!({
            "jsonrpc": "2.0",
            "method": "session/update",
            "params": {
                "sessionId": "parent-live",
                "update": {
                    "sessionUpdate": "tool_call",
                    "toolCallId": "call-kill",
                    "name": "manage_subagents",
                    "kind": "other",
                    "status": "in_progress",
                    "title": "Kill child",
                    "rawInput": { "Action": "kill", "ConversationIds": ["child-live"] }
                }
            }
        }),
    );
    feed_json(
        &mut live,
        &json!({
            "jsonrpc": "2.0",
            "method": "session/update",
            "params": {
                "sessionId": "parent-live",
                "update": {
                    "sessionUpdate": "tool_call_update",
                    "toolCallId": "call-kill",
                    "status": "completed",
                    "rawOutput": { "output": "Killed." }
                }
            }
        }),
    );
    assert!(drain_events(&mut live).iter().any(|e| matches!(
        &e.kind,
        EventKind::SubagentFinished {
            subagent,
            outcome: stead_harness::event::SubagentOutcome::Stopped,
            ..
        } if subagent.as_str() == "child-live"
    )));
    feed_json(
        &mut live,
        &json!({
            "jsonrpc": "2.0",
            "method": "session/update",
            "params": {
                "sessionId": "parent-live",
                "update": {
                    "sessionUpdate": "tool_call",
                    "toolCallId": "call-send",
                    "name": "send_message",
                    "kind": "other",
                    "status": "in_progress",
                    "title": "Resume child",
                    "rawInput": { "Recipient": "child-live", "Message": "Continue" }
                }
            }
        }),
    );
    feed_json(
        &mut live,
        &json!({
            "jsonrpc": "2.0",
            "method": "session/update",
            "params": {
                "sessionId": "parent-live",
                "update": {
                    "sessionUpdate": "tool_call_update",
                    "toolCallId": "call-send",
                    "status": "completed",
                    "rawOutput": { "output": "Sent." }
                }
            }
        }),
    );
    feed_json(
        &mut live,
        &json!({
            "jsonrpc": "2.0",
            "method": "session/update",
            "params": {
                "sessionId": "parent-live",
                "update": {
                    "sessionUpdate": "tool_call",
                    "toolCallId": "call-kill-all",
                    "name": "manage_subagents",
                    "kind": "other",
                    "status": "in_progress",
                    "title": "Kill all",
                    "rawInput": { "Action": "kill_all" }
                }
            }
        }),
    );
    feed_json(
        &mut live,
        &json!({
            "jsonrpc": "2.0",
            "method": "session/update",
            "params": {
                "sessionId": "parent-live",
                "update": {
                    "sessionUpdate": "tool_call_update",
                    "toolCallId": "call-kill-all",
                    "status": "completed",
                    "rawOutput": { "output": "Killed all." }
                }
            }
        }),
    );
    let stopped_ids: Vec<_> = drain_events(&mut live)
        .into_iter()
        .filter_map(|e| match e.kind {
            EventKind::SubagentFinished {
                subagent,
                outcome: stead_harness::event::SubagentOutcome::Stopped,
                ..
            } => Some(subagent.as_str().to_owned()),
            _ => None,
        })
        .collect();
    assert_eq!(stopped_ids, ["child-live", "child-live-2"]);
}
