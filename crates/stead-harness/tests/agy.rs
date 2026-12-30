//! Unit and integration tests for the Antigravity (`agy`) flavor adapter, launch specs, output
//! parsers, tested-version/fallback notices, and `AgyReader` child-work polling.

#[allow(dead_code)]
#[path = "agy_reader/home.rs"]
mod home;

use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering};

use serde_json::{Value, json};
use stead_harness::adapter::{Adapter, AdapterOutput, OutputStream};
use stead_harness::agy::{AgyAdapter, AgyReader};
use stead_harness::capabilities::{AccessLevel, Capability, HarnessVersion, TestedVersionRange};
use stead_harness::command::{Command, CommandBody, CommandId, ContentBlock};
use stead_harness::event::{
    Anchor, AnchorKind, BackgroundWorkReport, Event, EventKind, NativeSessionId, NoticeLevel,
    SubagentScope, ToolCallId, ToolCallStatus, TurnCause, TurnOutcome,
};
use stead_harness::launch::{
    AgyAuth, HeadlessLaunchRequest, HeadlessSession, LaunchError, LaunchProfile,
    OneShotLaunchRequest, OutputError, ProbeKind, ProbeLaunchRequest, ProbeReport,
    SignInLaunchRequest,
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
fn sign_in_opens_the_tui_in_the_profiles_home_with_its_settings() {
    let adapter = AgyAdapter::new(
        Path::new("/work"),
        HeadlessSession::New { session_id: None },
    )
    .unwrap();
    // The sign-in Terminal needn't be where the adapter's session is.
    let mut request = SignInLaunchRequest {
        cwd: "/home/dev".into(),
        profile: LaunchProfile::default(),
    };
    let spec = adapter.sign_in_launch_spec(&request).unwrap();

    assert_eq!(spec.binary.as_os_str(), "agy");
    assert_eq!(spec.cwd, Path::new("/home/dev"));
    assert!(spec.args.is_empty(), "{:?}", spec.args);
    assert!(spec.env.is_empty(), "{:?}", spec.env);
    assert!(spec.home_files.is_empty() && spec.state_files.is_empty());

    request.profile = LaunchProfile {
        binary: Some("/opt/agy".into()),
        // Arguments of `agy acp`, which the TUI refuses to start with.
        extra_args: vec!["--include-default-customizations".to_owned()],
        env: [("FOO".to_owned(), "bar".to_owned())].into(),
        home_dir: Some("/home/dev/.gemini-work".into()),
        api_key: Some("secret-gemini-key".to_owned()),
        auth_method: Some(AgyAuth::ApiKey),
        gcp_project: None,
        gcp_location: None,
    };
    let spec = adapter.sign_in_launch_spec(&request).unwrap();

    assert_eq!(spec.binary.as_os_str(), "/opt/agy");
    // The TUI spells the flag another way than `agy acp`, and refuses `--gemini-dir`.
    assert_eq!(spec.args, ["--gemini_dir", "/home/dev/.gemini-work"]);
    assert_eq!(spec.env["FOO"], "bar");
    assert_eq!(spec.env["GEMINI_API_KEY"], "secret-gemini-key");
    let [file] = &spec.home_files[..] else {
        panic!("expected agy's settings, got {:?}", spec.home_files);
    };
    assert_eq!(
        file.relative_path,
        Path::new("antigravity-cli/settings.json")
    );
    assert_eq!(file.mode, Some(0o600));
    let json: Value = serde_json::from_slice(&file.contents).unwrap();
    assert_eq!(
        json,
        json!({
            "modelProvider": "gemini",
            "auth": { "type": "gemini-api-key" },
            "gcp": { "project": null, "location": null }
        })
    );

    // Settings require a home directory.
    request.profile.home_dir = None;
    assert!(matches!(
        adapter.sign_in_launch_spec(&request),
        Err(LaunchError::InvalidRequest(_))
    ));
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

    // Flavor fallback notice if agy ever negotiates ACP v2 instead of v1, without widening
    // live capabilities (such as `Rewind`) past `AgyAdapter::static_capabilities()`.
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
    let mut fallback_events = Vec::new();
    let mut open_fallback = Vec::new();
    while let Some(output) = fallback.poll_output() {
        match output {
            AdapterOutput::Event { event } => fallback_events.push(event),
            AdapterOutput::WriteBytes(write) => {
                for line in String::from_utf8_lossy(&write.bytes).lines() {
                    open_fallback.push(serde_json::from_str::<Value>(line).unwrap());
                }
            }
            _ => {}
        }
    }
    assert_eq!(open_fallback[0]["method"], "session/new");
    feed_json(
        &mut fallback,
        &json!({
            "jsonrpc": "2.0",
            "id": open_fallback[0]["id"],
            "result": { "sessionId": "s-fallback" }
        }),
    );
    feed_json(
        &mut fallback,
        &json!({
            "jsonrpc": "2.0",
            "method": "session/update",
            "params": {
                "sessionId": "s-fallback",
                "update": {
                    "sessionUpdate": "agent_message",
                    "messageId": "agent-1",
                    "content": [{ "type": "text", "text": "Hi" }]
                }
            }
        }),
    );
    feed_json(
        &mut fallback,
        &json!({
            "jsonrpc": "2.0",
            "method": "session/update",
            "params": {
                "sessionId": "s-fallback",
                "update": {
                    "sessionUpdate": "cursor_update",
                    "cursorId": "cur-1",
                    "anchor": { "position": "after", "type": "agent_message", "messageId": "agent-1" },
                    "capabilities": { "fork": {}, "rewind": {} }
                }
            }
        }),
    );
    fallback_events.extend(drain_events(&mut fallback));
    assert!(fallback_events.iter().any(|e| matches!(
        &e.kind,
        EventKind::Notice {
            level: NoticeLevel::Warning,
            text,
        } if text.contains("falling back to generic ACP")
    )));
    let fallback_caps: Vec<_> = fallback_events
        .iter()
        .filter_map(|e| match &e.kind {
            EventKind::SessionStarted { capabilities, .. } => Some(capabilities),
            _ => None,
        })
        .collect();
    assert!(!fallback_caps.is_empty());
    for caps in fallback_caps {
        assert!(
            !caps.supports(Capability::Rewind),
            "ACP v2 fallback must not widen live capabilities with Rewind"
        );
        assert!(caps.is_subset_of(&fallback.static_capabilities()));
    }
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

    // Interrupting a promptless wake Turn ends it as Interrupted, once.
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
    let ends: Vec<_> = drain_events(&mut adapter)
        .into_iter()
        .filter(|e| matches!(e.kind, EventKind::TurnFinished { .. }))
        .map(|e| e.kind)
        .collect();
    assert_eq!(
        ends,
        [EventKind::TurnFinished {
            outcome: TurnOutcome::Interrupted
        }]
    );

    // An interrupt ends all that agy does, so only a new process or a message makes it wake again.
    let (mut adapter, _) = open_session("1.6.4", None, "s1");

    // Refusing a Steer or Prompt sent during a promptless wake Turn must not wedge the Turn
    // open, whether the wake's `usage_update` comes after the refusal or before it.
    let steer = CommandBody::Steer {
        content: vec![ContentBlock::text("Steer wake")],
    };
    let prompt = CommandBody::Prompt {
        content: vec![ContentBlock::text("Prompt during wake")],
    };
    for (index, (body, usage_first)) in [
        (steer.clone(), false),
        (prompt.clone(), false),
        (steer, true),
        (prompt, true),
    ]
    .into_iter()
    .enumerate()
    {
        let update = |update: Value| {
            json!({
                "jsonrpc": "2.0",
                "method": "session/update",
                "params": { "sessionId": "s1", "update": update }
            })
        };
        let finished = |events: &[Event]| -> Vec<TurnOutcome> {
            let outcomes = events.iter().filter_map(|event| match &event.kind {
                EventKind::TurnFinished { outcome } => Some(outcome.clone()),
                _ => None,
            });
            outcomes.collect()
        };
        feed_json(
            &mut adapter,
            &update(json!({
                "sessionUpdate": "agent_message_chunk",
                "content": { "type": "text", "text": "Waking" },
                "messageId": "step-7"
            })),
        );
        assert!(drain_events(&mut adapter).iter().any(|e| matches!(
            e.kind,
            EventKind::TurnStarted {
                cause: TurnCause::Harness
            }
        )));
        let command_id = CommandId::new(format!("wake-refused-{index}"));
        adapter.handle_command(Command::new(command_id, body));
        let sent = drain_writes(&mut adapter);
        assert_eq!(sent[0]["method"], "session/prompt");

        let usage = update(json!({ "sessionUpdate": "usage_update", "used": 90, "size": 100000 }));
        let refusal = json!({
            "jsonrpc": "2.0",
            "id": sent[0]["id"],
            "error": { "code": -32000, "message": "busy" }
        });
        let (first, last) = if usage_first {
            (usage, refusal)
        } else {
            (refusal, usage)
        };
        feed_json(&mut adapter, &first);
        assert_eq!(finished(&drain_events(&mut adapter)), [], "case {index}");
        feed_json(&mut adapter, &last);
        assert_eq!(
            finished(&drain_events(&mut adapter)),
            [TurnOutcome::Completed],
            "case {index}"
        );
    }
}

#[test]
fn a_message_after_an_interrupted_wake_turn_goes_out_at_once_in_its_own_turn() {
    let content = vec![ContentBlock::text("Instead")];
    let prompt = CommandBody::Prompt {
        content: content.clone(),
    };
    let steer = CommandBody::Steer { content };
    let update = |update: Value| {
        json!({
            "jsonrpc": "2.0",
            "method": "session/update",
            "params": { "sessionId": "s1", "update": update }
        })
    };
    let interrupted = EventKind::TurnFinished {
        outcome: TurnOutcome::Interrupted,
    };
    for (body, late_usage) in [
        (prompt.clone(), false),
        (prompt, true),
        (steer.clone(), false),
        (steer, true),
    ] {
        let (mut adapter, _) = open_session("1.6.4", None, "s1");
        feed_json(
            &mut adapter,
            &update(json!({
                "sessionUpdate": "agent_message_chunk",
                "content": { "type": "text", "text": "Task done" },
                "messageId": "step-5"
            })),
        );
        drain_events(&mut adapter);
        adapter.handle_command(Command::interrupt(CommandId::new("i1")));
        let ended = drain_events(&mut adapter);
        assert!(ended.iter().any(|event| event.kind == interrupted));

        // No answer is owed for the wake's Turn, so the message can't wait for one.
        adapter.handle_command(Command::new(CommandId::new("c1"), body));
        assert_eq!(adapter.held_commands(), []);
        let [sent] = drain_writes(&mut adapter).try_into().unwrap();
        assert_eq!(sent["method"], "session/prompt");

        if late_usage {
            let usage = json!({ "sessionUpdate": "usage_update", "used": 90, "size": 100000 });
            feed_json(&mut adapter, &update(usage));
        }
        feed_json(
            &mut adapter,
            &json!({
                "jsonrpc": "2.0",
                "id": sent["id"],
                "result": { "stopReason": "end_turn" }
            }),
        );
        let events = drain_events(&mut adapter).into_iter();
        let kinds: Vec<_> = events
            .map(|event| event.kind)
            .filter(|kind| !matches!(kind, EventKind::ContextUsage { .. }))
            .collect();
        assert_eq!(
            kinds,
            [
                EventKind::TurnStarted {
                    cause: TurnCause::Message
                },
                EventKind::UserMessage {
                    command_id: Some(CommandId::new("c1")),
                    content: vec![ContentBlock::text("Instead")],
                },
                EventKind::TurnFinished {
                    outcome: TurnOutcome::Completed
                },
            ],
            "late usage: {late_usage}"
        );
    }
}

/// Opens a session in which agy wakes by itself and runs a tool, whose model call it has already
/// reported the usage of.
fn wake_with_a_tool() -> AgyAdapter {
    let (mut adapter, _) = open_session("1.6.4", None, "s1");
    let call = json!({
        "sessionUpdate": "tool_call",
        "toolCallId": "call-1",
        "status": "in_progress",
        "kind": "execute",
        "title": "sleep 30",
        "rawInput": { "CommandLine": "sleep 30" }
    });
    feed_update(&mut adapter, &call);
    let started = EventKind::TurnStarted {
        cause: TurnCause::Harness,
    };
    let events = drain_events(&mut adapter);
    assert!(events.iter().any(|event| event.kind == started));
    adapter
}

fn feed_update(adapter: &mut AgyAdapter, update: &Value) {
    feed_json(
        adapter,
        &json!({
            "jsonrpc": "2.0",
            "method": "session/update",
            "params": { "sessionId": "s1", "update": update }
        }),
    );
}

/// The starts and ends of Turns, and the ends of tool calls.
fn turns_and_results(adapter: &mut AgyAdapter) -> Vec<EventKind> {
    let kinds = drain_events(adapter).into_iter().map(|event| event.kind);
    kinds
        .filter(|kind| {
            matches!(
                kind,
                EventKind::TurnStarted { .. }
                    | EventKind::TurnFinished { .. }
                    | EventKind::ToolCallFinished { .. }
            )
        })
        .collect()
}

const INTERRUPTED: EventKind = EventKind::TurnFinished {
    outcome: TurnOutcome::Interrupted,
};

#[test]
fn an_interrupted_wake_turn_ends_at_once_and_what_is_left_over_starts_no_other() {
    let mut adapter = wake_with_a_tool();
    adapter.handle_command(Command::interrupt(CommandId::new("i1")));
    let failed = EventKind::ToolCallFinished {
        call_id: ToolCallId::new("call-1"),
        status: ToolCallStatus::Failed,
        result: None,
    };
    assert_eq!(turns_and_results(&mut adapter), [failed, INTERRUPTED]);

    // All that agy 1.6.4 sends for it, with no `usage_update`.
    let end = |output: Value| {
        json!({
            "sessionUpdate": "tool_call_update",
            "toolCallId": "call-1",
            "status": "failed",
            "rawOutput": output
        })
    };
    feed_update(&mut adapter, &end(Value::Null));
    feed_update(&mut adapter, &end(json!({ "output": "canceled" })));
    assert_eq!(turns_and_results(&mut adapter), []);

    // What agy had sent before it read the interrupt.
    let text = json!({
        "sessionUpdate": "agent_message_chunk",
        "content": { "type": "text", "text": "And" },
        "messageId": "step-7"
    });
    feed_update(&mut adapter, &text);
    let call = json!({
        "sessionUpdate": "tool_call",
        "toolCallId": "call-2",
        "status": "in_progress",
        "title": "ls"
    });
    feed_update(&mut adapter, &call);
    let usage = json!({ "sessionUpdate": "usage_update", "used": 90, "size": 100000 });
    feed_update(&mut adapter, &usage);
    assert_eq!(turns_and_results(&mut adapter), []);

    // Nobody waits for the answer to what it asked by then either.
    feed_json(
        &mut adapter,
        &json!({
            "jsonrpc": "2.0",
            "id": "p1",
            "method": "session/request_permission",
            "params": {
                "sessionId": "s1",
                "toolCall": { "toolCallId": "call-2", "title": "ls" },
                "options": [{ "optionId": "allow", "name": "Allow", "kind": "allow_once" }]
            }
        }),
    );
    feed_json(
        &mut adapter,
        &json!({
            "jsonrpc": "2.0",
            "id": "q1",
            "method": "elicitation/create",
            "params": {
                "sessionId": "s1",
                "mode": "form",
                "message": "Which?",
                "requestedSchema": {
                    "type": "object",
                    "properties": { "q1": { "type": "string", "title": "Which?" } }
                }
            }
        }),
    );
    assert_eq!(adapter.open_requests(), []);
    let answers: Vec<Value> = drain_writes(&mut adapter)
        .into_iter()
        .map(|answer| answer["result"].clone())
        .collect();
    let cancelled = json!({ "outcome": { "outcome": "cancelled" } });
    assert_eq!(answers, [cancelled, json!({ "action": "cancel" })]);

    // After the next message, agy can wake again.
    adapter.handle_command(Command::new(
        CommandId::new("c1"),
        CommandBody::Prompt {
            content: vec![ContentBlock::text("Go on")],
        },
    ));
    let [sent] = drain_writes(&mut adapter).try_into().unwrap();
    let answer = json!({
        "jsonrpc": "2.0",
        "id": sent["id"],
        "result": { "stopReason": "end_turn" }
    });
    feed_json(&mut adapter, &answer);
    drain_events(&mut adapter);
    feed_update(&mut adapter, &text);
    let woken = EventKind::TurnStarted {
        cause: TurnCause::Harness,
    };
    assert_eq!(turns_and_results(&mut adapter), [woken]);
}

#[test]
fn an_interrupted_wake_turn_with_a_refused_steer_ends_with_the_refusal() {
    let mut adapter = wake_with_a_tool();
    adapter.handle_command(Command::new(
        CommandId::new("c1"),
        CommandBody::Steer {
            content: vec![ContentBlock::text("Faster")],
        },
    ));
    let [sent] = drain_writes(&mut adapter).try_into().unwrap();
    adapter.handle_command(Command::interrupt(CommandId::new("i1")));
    // The answer to the steer is still to come.
    assert_eq!(turns_and_results(&mut adapter), []);

    let refusal = json!({
        "jsonrpc": "2.0",
        "id": sent["id"],
        "error": { "code": -32000, "message": "busy" }
    });
    feed_json(&mut adapter, &refusal);
    let ends = turns_and_results(&mut adapter);
    assert_eq!(ends.last(), Some(&INTERRUPTED));
    let is_end = |kind: &&EventKind| matches!(kind, EventKind::TurnFinished { .. });
    assert_eq!(ends.iter().filter(is_end).count(), 1);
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
    // `agy` refuses to start with a flag that only `agy acp` has.
    profile.extra_args = vec!["--include-default-customizations".to_owned()];
    let usage_spec = adapter
        .probe_launch_spec(&ProbeLaunchRequest {
            cwd: "/work".into(),
            probe: ProbeKind::Usage,
            profile: profile.clone(),
        })
        .unwrap();
    assert_eq!(
        usage_spec.args,
        [
            "--gemini_dir",
            "/home/dev/.gemini",
            "usage",
            "--output-format",
            "json",
        ]
    );
    assert_eq!(
        usage_spec.env.get("GEMINI_API_KEY").map(String::as_str),
        Some("k-secret")
    );
    // `agy usage` has no `--settings`, so it reads them from its home.
    let [file] = &usage_spec.home_files[..] else {
        panic!("expected agy's settings, got {:?}", usage_spec.home_files);
    };
    assert_eq!(
        file.relative_path,
        Path::new("antigravity-cli/settings.json")
    );
    assert_eq!(file.mode, Some(0o600));
    let json: Value = serde_json::from_slice(&file.contents).unwrap();
    assert_eq!(json["auth"]["type"], "gemini-api-key");
    assert_eq!(json["modelProvider"], "gemini");

    // Without a home, a profile with an API key still asks for its usage.
    let no_home = adapter
        .probe_launch_spec(&ProbeLaunchRequest {
            cwd: "/work".into(),
            probe: ProbeKind::Usage,
            profile: LaunchProfile {
                home_dir: None,
                ..profile.clone()
            },
        })
        .unwrap();
    assert_eq!(no_home.args, ["usage", "--output-format", "json"]);
    assert!(no_home.home_files.is_empty(), "{:?}", no_home.home_files);

    let version_spec = adapter
        .probe_launch_spec(&ProbeLaunchRequest {
            cwd: "/work".into(),
            probe: ProbeKind::Version,
            profile,
        })
        .unwrap();
    assert_eq!(version_spec.args, ["--version"]);
    assert!(version_spec.home_files.is_empty());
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
fn one_shot_runs_in_the_profiles_home_without_the_acp_arguments() {
    let adapter = AgyAdapter::new(
        Path::new("/work"),
        HeadlessSession::New { session_id: None },
    )
    .unwrap();
    let mut request = OneShotLaunchRequest {
        cwd: "/work".into(),
        prompt: "Summarize this".to_owned(),
        model: "gemini-3.1-flash-lite".to_owned(),
        state_dir: None,
        profile: LaunchProfile {
            // `agy -p` refuses to start with a flag that only `agy acp` has.
            extra_args: vec!["--include-default-customizations".to_owned()],
            home_dir: Some("/home/dev/.gemini-work".into()),
            auth_method: Some(AgyAuth::Personal),
            ..LaunchProfile::default()
        },
    };
    let prompt_args = [
        "-p=Summarize this",
        "--output-format",
        "json",
        "--model",
        "gemini-3.1-flash-lite",
        "--disable-slash-commands",
    ];
    let settings = ["--settings", r#"{"auth":{"type":"oauth-personal"}}"#];

    let spec = adapter.one_shot_launch_spec(&request).unwrap();
    let home = ["--gemini_dir", "/home/dev/.gemini-work"];
    assert_eq!(spec.args, [&home[..], &settings, &prompt_args].concat());

    // Inline settings need no home.
    request.profile.home_dir = None;
    let spec = adapter.one_shot_launch_spec(&request).unwrap();
    assert_eq!(spec.args, [&settings[..], &prompt_args].concat());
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

    // Live output never reports steps from before this process, so nothing waits for it here.
    let first = adapter.finish_child_work(&reader).unwrap();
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

#[test]
fn poll_child_work_orders_child_events_before_parent_finished_and_guards_parent_anchor() {
    use std::fs;

    let temp = home::Home::empty();
    let parent = "00000000-0000-4000-8000-000000000010";
    let child = "00000000-0000-4000-8000-000000000011";
    let grandchild = "00000000-0000-4000-8000-000000000012";

    let write_transcript = |conv: &str, lines: &[Value]| {
        let path = temp.transcript(conv);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        let body: String = lines.iter().map(|v| format!("{v}\n")).collect();
        fs::write(&path, body).unwrap();
    };

    // Parent transcript: invokes child (steps 0-1), child finishes at step 5, parent replies at step 6.
    write_transcript(
        parent,
        &[
            json!({
                "step_index": 0,
                "type": "PLANNER_RESPONSE",
                "status": "DONE",
                "created_at": "2026-12-20T18:00:00Z",
                "tool_calls": [{ "name": "invoke_subagent", "args": { "Role": "Worker", "TypeName": "research", "Prompt": "Go" } }]
            }),
            json!({
                "step_index": 1,
                "type": "GENERIC",
                "status": "DONE",
                "created_at": "2026-12-20T18:00:01Z",
                "content": format!("Started {{\"conversationId\":\"{child}\"}} successfully.")
            }),
            json!({
                "step_index": 5,
                "type": "SYSTEM_MESSAGE",
                "status": "DONE",
                "created_at": "2026-12-20T18:00:05Z",
                "content": format!("<SYSTEM_MESSAGE>[Message] sender={child} content=Child summary</SYSTEM_MESSAGE>")
            }),
            json!({
                "step_index": 6,
                "type": "PLANNER_RESPONSE",
                "status": "DONE",
                "created_at": "2026-12-20T18:00:06Z",
                "content": "Parent reply"
            }),
        ],
    );
    // Child transcript: invokes grandchild (steps 1-2), grandchild finishes (step 3), replies (step 4).
    write_transcript(
        child,
        &[
            json!({
                "step_index": 0,
                "type": "SYSTEM_MESSAGE",
                "status": "DONE",
                "created_at": "2026-12-20T18:00:01Z",
                "content": format!("<SYSTEM_MESSAGE>[Message] sender={parent} content=Go</SYSTEM_MESSAGE>")
            }),
            json!({
                "step_index": 1,
                "type": "PLANNER_RESPONSE",
                "status": "DONE",
                "created_at": "2026-12-20T18:00:02Z",
                "tool_calls": [{ "name": "invoke_subagent", "args": { "Role": "Sub", "TypeName": "research", "Prompt": "Deep" } }]
            }),
            json!({
                "step_index": 2,
                "type": "GENERIC",
                "status": "DONE",
                "created_at": "2026-12-20T18:00:02Z",
                "content": format!("Started {{\"conversationId\":\"{grandchild}\"}} successfully.")
            }),
            json!({
                "step_index": 3,
                "type": "SYSTEM_MESSAGE",
                "status": "DONE",
                "created_at": "2026-12-20T18:00:03Z",
                "content": format!("<SYSTEM_MESSAGE>[Message] sender={grandchild} content=Deep done</SYSTEM_MESSAGE>")
            }),
            json!({
                "step_index": 4,
                "type": "PLANNER_RESPONSE",
                "status": "DONE",
                "created_at": "2026-12-20T18:00:04Z",
                "content": "Child real answer"
            }),
        ],
    );
    // Grandchild transcript.
    write_transcript(
        grandchild,
        &[
            json!({
                "step_index": 0,
                "type": "SYSTEM_MESSAGE",
                "status": "DONE",
                "created_at": "2026-12-20T18:00:02Z",
                "content": format!("<SYSTEM_MESSAGE>[Message] sender={child} content=Deep</SYSTEM_MESSAGE>")
            }),
            json!({
                "step_index": 1,
                "type": "PLANNER_RESPONSE",
                "status": "DONE",
                "created_at": "2026-12-20T18:00:03Z",
                "content": "Grandchild real answer"
            }),
        ],
    );

    let db = rusqlite::Connection::open(temp.path().join("conversation_summaries.db")).unwrap();
    db.execute_batch(
        "CREATE TABLE conversation_summaries (
            conversation_id TEXT PRIMARY KEY,
            title TEXT NOT NULL,
            workspace_uris TEXT NOT NULL,
            parent_conversation_id TEXT NOT NULL,
            last_modified_time TEXT NOT NULL,
            status TEXT NOT NULL,
            not_fully_idle INTEGER NOT NULL
        );",
    )
    .unwrap();
    for (id, par) in [(child, parent), (grandchild, child)] {
        db.execute(
            "INSERT INTO conversation_summaries VALUES (?1, 'T', '[]', ?2, '2026-12-20T18:00:05Z', 'CASCADE_RUN_STATUS_IDLE', 0)",
            [id, par],
        )
        .unwrap();
    }
    drop(db);

    let (mut adapter, _) = open_session("1.6.4", None, parent);
    // Live ACP already streamed parent's step-6 reply before the 250ms poll runs.
    feed_json(
        &mut adapter,
        &json!({
            "jsonrpc": "2.0",
            "method": "session/update",
            "params": {
                "sessionId": parent,
                "update": {
                    "sessionUpdate": "agent_message_chunk",
                    "content": { "type": "text", "text": "Parent reply" },
                    "messageId": "step-6"
                }
            }
        }),
    );
    let _ = drain_events(&mut adapter);

    let reader = temp.reader();
    let polled = adapter.poll_child_work(&reader).unwrap();

    // Child and grandchild AssistantMessage events must precede their SubagentFinished events.
    let grandchild_msg_pos = polled
        .iter()
        .position(|e| {
            e.scope == Some(SubagentScope::new(grandchild))
                && matches!(e.kind, EventKind::AssistantMessageStarted { .. })
        })
        .expect("grandchild assistant message");
    let grandchild_fin_pos = polled
        .iter()
        .position(|e| {
            matches!(
                &e.kind,
                EventKind::SubagentFinished { subagent, .. } if subagent.as_str() == grandchild
            )
        })
        .expect("grandchild finished");
    let child_msg_pos = polled
        .iter()
        .position(|e| {
            e.scope == Some(SubagentScope::new(child))
                && matches!(e.kind, EventKind::AssistantMessageStarted { .. })
        })
        .expect("child assistant message");
    let child_fin_pos = polled
        .iter()
        .position(|e| {
            e.scope.is_none()
                && matches!(
                    &e.kind,
                    EventKind::SubagentFinished { subagent, .. } if subagent.as_str() == child
                )
        })
        .expect("parent SubagentFinished for child");
    assert!(grandchild_msg_pos < grandchild_fin_pos);
    assert!(child_msg_pos < child_fin_pos);
    assert!(grandchild_fin_pos < child_fin_pos);

    // Step 5 <= live highest parent step 6, so parent SubagentFinished must clear its anchor
    // rather than regressing `harness_sessions.last_anchor` backwards from 6 to 5.
    assert_eq!(polled[child_fin_pos].anchor, None);

    // A later SubagentFinished at step 8 (> highest 6) keeps its advancing anchor.
    let mut parent_text = fs::read_to_string(temp.transcript(parent)).unwrap();
    parent_text.push_str(&format!(
        "{}\n",
        json!({
            "step_index": 8,
            "type": "SYSTEM_MESSAGE",
            "status": "DONE",
            "created_at": "2026-12-20T18:00:08Z",
            "content": format!("<SYSTEM_MESSAGE>[Message] sender={child} content=Round 2</SYSTEM_MESSAGE>")
        })
    ));
    fs::write(temp.transcript(parent), parent_text).unwrap();
    let polled_2 = adapter.poll_child_work(&reader).unwrap();
    let second_fin = polled_2
        .iter()
        .find(|e| {
            e.scope.is_none()
                && matches!(
                    &e.kind,
                    EventKind::SubagentFinished { subagent, .. } if subagent.as_str() == child
                )
        })
        .expect("second parent SubagentFinished");
    assert_eq!(second_fin.anchor, Some(Anchor::agy_step_index("8")));
}

#[test]
fn running_subagents_stay_in_sync_across_kill_finish_send_message_and_interrupt() {
    use std::fs;

    use stead_harness::event::SubagentOutcome;

    let temp = home::Home::empty();
    let parent = "00000000-0000-4000-8000-000000000020";
    let child = "00000000-0000-4000-8000-000000000021";
    let parent_path = temp.transcript(parent);
    fs::create_dir_all(parent_path.parent().unwrap()).unwrap();
    let append_parent = |lines: &[Value]| {
        let mut text = fs::read_to_string(&parent_path).unwrap_or_default();
        for line in lines {
            text.push_str(&format!("{line}\n"));
        }
        fs::write(&parent_path, text).unwrap();
    };
    let live_tool = |adapter: &mut AgyAdapter, id: &str, name: &str, input: Value, output: &str| {
        feed_json(
            adapter,
            &json!({
                "jsonrpc": "2.0",
                "method": "session/update",
                "params": {
                    "sessionId": parent,
                    "update": {
                        "sessionUpdate": "tool_call",
                        "toolCallId": id,
                        "name": name,
                        "kind": "other",
                        "status": "in_progress",
                        "title": name,
                        "rawInput": input
                    }
                }
            }),
        );
        feed_json(
            adapter,
            &json!({
                "jsonrpc": "2.0",
                "method": "session/update",
                "params": {
                    "sessionId": parent,
                    "update": {
                        "sessionUpdate": "tool_call_update",
                        "toolCallId": id,
                        "status": "completed",
                        "rawOutput": { "output": output }
                    }
                }
            }),
        );
    };

    let reader = temp.reader();

    // Case 1: Kill -> send_message -> poll within 250ms must not emit a duplicate Stopped or
    // drop the resumed subagent from `running_subagents`.
    let (mut adapter, _) = open_session("1.6.4", None, parent);
    live_tool(
        &mut adapter,
        "c-inv",
        "invoke_subagent",
        json!({ "Role": "Worker", "TypeName": "research", "Prompt": "Go" }),
        &format!("Started {{\"conversationId\":\"{child}\"}} successfully."),
    );
    let _ = drain_events(&mut adapter);
    live_tool(
        &mut adapter,
        "c-kill-1",
        "manage_subagents",
        json!({ "Action": "kill", "ConversationIds": [child] }),
        "Killed.",
    );
    assert!(drain_events(&mut adapter).iter().any(|e| matches!(
        &e.kind,
        EventKind::SubagentFinished { subagent, outcome: SubagentOutcome::Stopped, .. }
            if subagent.as_str() == child
    )));
    live_tool(
        &mut adapter,
        "c-send-1",
        "send_message",
        json!({ "Recipient": child, "Message": "Resume" }),
        "Sent.",
    );
    let _ = drain_events(&mut adapter);
    append_parent(&[
        json!({
            "step_index": 0,
            "type": "PLANNER_RESPONSE",
            "status": "DONE",
            "created_at": "2026-12-20T18:00:00Z",
            "tool_calls": [{ "name": "invoke_subagent", "args": { "Role": "Worker", "TypeName": "research", "Prompt": "Go" } }]
        }),
        json!({
            "step_index": 1,
            "type": "GENERIC",
            "status": "DONE",
            "created_at": "2026-12-20T18:00:01Z",
            "content": format!("Started {{\"conversationId\":\"{child}\"}} successfully.")
        }),
        json!({
            "step_index": 2,
            "type": "PLANNER_RESPONSE",
            "status": "DONE",
            "created_at": "2026-12-20T18:00:02Z",
            "tool_calls": [{ "name": "manage_subagents", "args": { "Action": "kill", "ConversationIds": [child] } }]
        }),
        json!({
            "step_index": 3,
            "type": "GENERIC",
            "status": "DONE",
            "created_at": "2026-12-20T18:00:03Z",
            "content": "Killed."
        }),
        json!({
            "step_index": 4,
            "type": "PLANNER_RESPONSE",
            "status": "DONE",
            "created_at": "2026-12-20T18:00:04Z",
            "tool_calls": [{ "name": "send_message", "args": { "Recipient": child, "Message": "Resume" } }]
        }),
        json!({
            "step_index": 5,
            "type": "GENERIC",
            "status": "DONE",
            "created_at": "2026-12-20T18:00:05Z",
            "content": "Sent."
        }),
    ]);
    let polled_kill_resume = adapter.poll_child_work(&reader).unwrap();
    assert!(
        !polled_kill_resume
            .iter()
            .any(|e| matches!(e.kind, EventKind::SubagentFinished { .. })),
        "parent transcript Stopped must not duplicate live kill or stop resumed child"
    );
    // Child is still tracked as running, so a subsequent live kill emits Stopped.
    live_tool(
        &mut adapter,
        "c-kill-2",
        "manage_subagents",
        json!({ "Action": "kill", "ConversationIds": [child] }),
        "Killed.",
    );
    assert!(drain_events(&mut adapter).iter().any(|e| matches!(
        &e.kind,
        EventKind::SubagentFinished { subagent, outcome: SubagentOutcome::Stopped, .. }
            if subagent.as_str() == child
    )));

    // Case 2: Finish -> send_message -> poll within 250ms keeps child in `running_subagents`
    // while `send_message` is ahead of disk cursor, and clears it once run 2 finishes.
    live_tool(
        &mut adapter,
        "c-send-2",
        "send_message",
        json!({ "Recipient": child, "Message": "Work 1" }),
        "Sent.",
    );
    let _ = drain_events(&mut adapter);
    // Write previous kill + send_message (work 1) + completion of work 1 on disk.
    append_parent(&[
        json!({
            "step_index": 6,
            "type": "PLANNER_RESPONSE",
            "status": "DONE",
            "created_at": "2026-12-20T18:00:06Z",
            "tool_calls": [{ "name": "manage_subagents", "args": { "Action": "kill", "ConversationIds": [child] } }]
        }),
        json!({
            "step_index": 7,
            "type": "GENERIC",
            "status": "DONE",
            "created_at": "2026-12-20T18:00:07Z",
            "content": "Killed."
        }),
        json!({
            "step_index": 8,
            "type": "PLANNER_RESPONSE",
            "status": "DONE",
            "created_at": "2026-12-20T18:00:08Z",
            "tool_calls": [{ "name": "send_message", "args": { "Recipient": child, "Message": "Work 1" } }]
        }),
        json!({
            "step_index": 9,
            "type": "GENERIC",
            "status": "DONE",
            "created_at": "2026-12-20T18:00:09Z",
            "content": "Sent."
        }),
        json!({
            "step_index": 10,
            "type": "SYSTEM_MESSAGE",
            "status": "DONE",
            "created_at": "2026-12-20T18:00:10Z",
            "content": format!("<SYSTEM_MESSAGE>[Message] sender={child} content=Work 1 done</SYSTEM_MESSAGE>")
        }),
    ]);
    // Before polling step 10, parent sends another live `send_message` (Work 2).
    live_tool(
        &mut adapter,
        "c-send-3",
        "send_message",
        json!({ "Recipient": child, "Message": "Work 2" }),
        "Sent.",
    );
    let _ = drain_events(&mut adapter);
    // Also split Work 2's PlannerResponse (step 11) and Generic result (step 12) across two polls.
    // The first one waits for the result.
    append_parent(&[json!({
        "step_index": 11,
        "type": "PLANNER_RESPONSE",
        "status": "DONE",
        "created_at": "2026-12-20T18:00:11Z",
        "tool_calls": [{ "name": "send_message", "args": { "Recipient": child, "Message": "Work 2" } }]
    })]);
    assert!(adapter.poll_child_work(&reader).unwrap().is_empty());
    // Now step 12 (send_message Work 2 result) arrives in a later poll.
    append_parent(&[json!({
        "step_index": 12,
        "type": "GENERIC",
        "status": "DONE",
        "created_at": "2026-12-20T18:00:12Z",
        "content": "Sent."
    })]);
    assert_eq!(
        finished(&adapter.poll_child_work(&reader).unwrap()),
        [(child.to_owned(), SubagentOutcome::Completed)]
    );

    // Case 3: Interrupting the Turn while `child` is still running (Work 2) drains
    // `running_subagents` and emits `SubagentFinished(Stopped)` before `TurnFinished(Interrupted)`.
    adapter.handle_command(Command::prompt_text(CommandId::new("p-int"), "Wait"));
    let p_write = drain_writes(&mut adapter);
    adapter.handle_command(Command::new(
        CommandId::new("cmd-int"),
        CommandBody::Interrupt,
    ));
    let _ = drain_writes(&mut adapter);
    feed_json(
        &mut adapter,
        &json!({
            "jsonrpc": "2.0",
            "id": p_write[0]["id"],
            "result": { "stopReason": "cancelled" }
        }),
    );
    let int_events = drain_events(&mut adapter);
    let stopped_pos = int_events
        .iter()
        .position(|e| {
            matches!(
                &e.kind,
                EventKind::SubagentFinished {
                    subagent,
                    outcome: SubagentOutcome::Stopped,
                    result: None,
                } if subagent.as_str() == child
            )
        })
        .expect("interrupted Turn must emit Stopped for running subagent");
    let turn_fin_pos = int_events
        .iter()
        .position(|e| {
            matches!(
                e.kind,
                EventKind::TurnFinished {
                    outcome: TurnOutcome::Interrupted
                }
            )
        })
        .expect("TurnFinished(Interrupted)");
    assert!(stopped_pos < turn_fin_pos);

    // Next prompt writes agy's delayed "All your subagents..." notice to disk; polling must not
    // emit a duplicate Stopped.
    append_parent(&[
        json!({
            "step_index": 13,
            "type": "USER_INPUT",
            "status": "DONE",
            "created_at": "2026-12-20T18:00:13Z",
            "content": "<USER_REQUEST>Next</USER_REQUEST>"
        }),
        json!({
            "step_index": 14,
            "type": "SYSTEM_MESSAGE",
            "status": "DONE",
            "created_at": "2026-12-20T18:00:14Z",
            "content": "<SYSTEM_MESSAGE>[Message] sender=system content=All your subagents were stopped.</SYSTEM_MESSAGE>"
        }),
    ]);
    assert!(adapter.poll_child_work(&reader).unwrap().is_empty());

    // Case 4: Finish -> send_message -> kill -> poll within 250ms emits the earlier Completed, and
    // Stopped again once the transcript has the kill of the later run.
    live_tool(
        &mut adapter,
        "c-send-4",
        "send_message",
        json!({ "Recipient": child, "Message": "Work 3" }),
        "Sent.",
    );
    let _ = drain_events(&mut adapter);
    append_parent(&[
        json!({
            "step_index": 15,
            "type": "PLANNER_RESPONSE",
            "status": "DONE",
            "created_at": "2026-12-20T18:00:15Z",
            "tool_calls": [{ "name": "send_message", "args": { "Recipient": child, "Message": "Work 3" } }]
        }),
        json!({
            "step_index": 16,
            "type": "GENERIC",
            "status": "DONE",
            "created_at": "2026-12-20T18:00:16Z",
            "content": "Sent."
        }),
        json!({
            "step_index": 17,
            "type": "SYSTEM_MESSAGE",
            "status": "DONE",
            "created_at": "2026-12-20T18:00:17Z",
            "content": format!("<SYSTEM_MESSAGE>[Message] sender={child} content=Work 3 done</SYSTEM_MESSAGE>")
        }),
    ]);
    // Before step 17 is polled, parent resumes child (Work 4) and then immediately kills it live.
    live_tool(
        &mut adapter,
        "c-send-5",
        "send_message",
        json!({ "Recipient": child, "Message": "Work 4" }),
        "Sent.",
    );
    let _ = drain_events(&mut adapter);
    live_tool(
        &mut adapter,
        "c-kill-3",
        "manage_subagents",
        json!({ "Action": "kill", "ConversationIds": [child] }),
        "Killed.",
    );
    assert!(drain_events(&mut adapter).iter().any(|e| matches!(
        &e.kind,
        EventKind::SubagentFinished { subagent, outcome: SubagentOutcome::Stopped, .. }
            if subagent.as_str() == child
    )));
    append_parent(&[
        json!({
            "step_index": 18,
            "type": "PLANNER_RESPONSE",
            "status": "DONE",
            "created_at": "2026-12-20T18:00:18Z",
            "tool_calls": [{ "name": "send_message", "args": { "Recipient": child, "Message": "Work 4" } }]
        }),
        json!({
            "step_index": 19,
            "type": "GENERIC",
            "status": "DONE",
            "created_at": "2026-12-20T18:00:19Z",
            "content": "Sent."
        }),
    ]);
    assert_eq!(
        finished(&adapter.poll_child_work(&reader).unwrap()),
        [(child.to_owned(), SubagentOutcome::Completed)]
    );
    append_parent(&[
        json!({
            "step_index": 20,
            "type": "PLANNER_RESPONSE",
            "status": "DONE",
            "created_at": "2026-12-20T18:00:20Z",
            "tool_calls": [{ "name": "manage_subagents", "args": { "Action": "kill", "ConversationIds": [child] } }]
        }),
        json!({
            "step_index": 21,
            "type": "GENERIC",
            "status": "DONE",
            "created_at": "2026-12-20T18:00:21Z",
            "content": "Killed."
        }),
    ]);
    assert_eq!(
        finished(&adapter.poll_child_work(&reader).unwrap()),
        [(child.to_owned(), SubagentOutcome::Stopped)]
    );
}

#[test]
fn interrupting_stops_nested_subagents_too() {
    use std::fs;

    use stead_harness::event::SubagentOutcome;

    let temp = home::Home::empty();
    let parent = "00000000-0000-4000-8000-000000000040";
    let child = "00000000-0000-4000-8000-000000000041";
    let done = "00000000-0000-4000-8000-000000000042";
    let running = "00000000-0000-4000-8000-000000000043";
    let write_transcript = |conversation: &str, lines: &[Value]| {
        let path = temp.transcript(conversation);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(
            path,
            lines.iter().map(|v| format!("{v}\n")).collect::<String>(),
        )
        .unwrap();
    };
    let invoke = |step: u64| {
        json!({
            "step_index": step,
            "type": "PLANNER_RESPONSE",
            "status": "DONE",
            "tool_calls": [{ "name": "invoke_subagent", "args": { "Role": "R", "Prompt": "Go" } }]
        })
    };
    let started = |step: u64, id: &str| {
        json!({
            "step_index": step,
            "type": "GENERIC",
            "status": "DONE",
            "content": format!("Started {{\"conversationId\":\"{id}\"}} successfully.")
        })
    };
    let message = |step: u64, sender: &str| {
        json!({
            "step_index": step,
            "type": "SYSTEM_MESSAGE",
            "status": "DONE",
            "content": format!("<SYSTEM_MESSAGE>[Message] sender={sender} content=Text</SYSTEM_MESSAGE>")
        })
    };
    write_transcript(parent, &[invoke(0), started(1, child)]);
    write_transcript(
        child,
        &[
            message(0, parent),
            invoke(1),
            started(2, done),
            invoke(3),
            started(4, running),
            message(5, done),
        ],
    );

    let (mut adapter, _) = open_session("1.6.4", None, parent);
    let args = json!({ "Role": "R", "Prompt": "Go" });
    feed_live_tool(&mut adapter, parent, "inv", "invoke_subagent", &args, "");
    let _ = drain_events(&mut adapter);
    adapter.poll_child_work(&temp.reader()).unwrap();
    adapter.handle_command(Command::prompt_text(CommandId::new("p"), "Wait"));
    let prompt = drain_writes(&mut adapter);
    adapter.handle_command(Command::new(CommandId::new("stop"), CommandBody::Interrupt));
    feed_json(
        &mut adapter,
        &json!({
            "jsonrpc": "2.0",
            "id": prompt[0]["id"],
            "result": { "stopReason": "cancelled" }
        }),
    );
    let events = drain_events(&mut adapter);
    let stopped: Vec<&str> = events
        .iter()
        .filter_map(|event| match &event.kind {
            EventKind::SubagentFinished {
                subagent,
                outcome: SubagentOutcome::Stopped,
                ..
            } => Some(subagent.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(stopped, [running, child]);
}

#[test]
fn poll_child_work_multi_poll_bfs_orders_parent_before_smaller_grandchild_uuid() {
    use std::fs;

    let temp = home::Home::empty();
    let parent = "00000000-0000-4000-8000-000000000050";
    // Grandchild UUID sorts lexicographically BEFORE child UUID; great-grandchild sorts AFTER.
    let grandchild = "00000000-0000-4000-8000-000000000001";
    let child = "00000000-0000-4000-8000-000000000002";
    let greatgrandchild = "00000000-0000-4000-8000-000000000003";

    let write_transcript = |conv: &str, lines: &[Value]| {
        let path = temp.transcript(conv);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(
            path,
            lines.iter().map(|v| format!("{v}\n")).collect::<String>(),
        )
        .unwrap();
    };
    let invoke = |step: u64| {
        json!({
            "step_index": step,
            "type": "PLANNER_RESPONSE",
            "status": "DONE",
            "created_at": "2026-12-20T18:00:00Z",
            "tool_calls": [{ "name": "invoke_subagent", "args": { "Role": "Worker", "TypeName": "research", "Prompt": "Go" } }]
        })
    };
    let started = |step: u64, id: &str| {
        json!({
            "step_index": step,
            "type": "GENERIC",
            "status": "DONE",
            "created_at": "2026-12-20T18:00:01Z",
            "content": format!("Started {{\"conversationId\":\"{id}\"}} successfully.")
        })
    };
    let msg = |step: u64, sender: &str, text: &str| {
        json!({
            "step_index": step,
            "type": "SYSTEM_MESSAGE",
            "status": "DONE",
            "created_at": "2026-12-20T18:00:02Z",
            "content": format!("<SYSTEM_MESSAGE>[Message] sender={sender} content={text}</SYSTEM_MESSAGE>")
        })
    };
    let reply = |step: u64, text: &str| {
        json!({
            "step_index": step,
            "type": "PLANNER_RESPONSE",
            "status": "DONE",
            "created_at": "2026-12-20T18:00:03Z",
            "content": text
        })
    };

    let db = rusqlite::Connection::open(temp.path().join("conversation_summaries.db")).unwrap();
    db.execute_batch(
        "CREATE TABLE conversation_summaries (
            conversation_id TEXT PRIMARY KEY,
            title TEXT NOT NULL,
            workspace_uris TEXT NOT NULL,
            parent_conversation_id TEXT NOT NULL,
            last_modified_time TEXT NOT NULL,
            status TEXT NOT NULL,
            not_fully_idle INTEGER NOT NULL
        );",
    )
    .unwrap();
    for (id, par) in [(child, parent), (grandchild, child)] {
        db.execute(
            "INSERT INTO conversation_summaries VALUES (?1, 'T', '[]', ?2, '2026-12-20T18:00:01Z', 'CASCADE_RUN_STATUS_RUNNING', 1)",
            [id, par],
        )
        .unwrap();
    }
    drop(db);

    // Poll 1: `child` and `grandchild` are already in `conversation_summaries.db` (so both enter
    // `active_subagents`), before `child`'s `invoke_subagent` result step flushes to disk.
    write_transcript(parent, &[invoke(0), started(1, child)]);
    write_transcript(child, &[msg(0, parent, "Go"), invoke(1)]);

    let (mut adapter, _) = open_session("1.6.4", None, parent);
    let args = json!({ "Role": "Worker", "TypeName": "research", "Prompt": "Go" });
    feed_live_tool(&mut adapter, parent, "inv", "invoke_subagent", &args, "");
    let _ = drain_events(&mut adapter);
    let reader = temp.reader();
    let _ = adapter.poll_child_work(&reader).unwrap();
    assert_eq!(
        adapter.tracked_subagents(),
        vec![
            NativeSessionId::new(grandchild),
            NativeSessionId::new(child)
        ]
    );

    // Poll 2: `child` flushes `invoke_subagent -> grandchild` and `SubagentFinished(grandchild)`;
    // `grandchild` flushes its reply + `greatgrandchild` start/finish; `greatgrandchild` replies.
    write_transcript(
        child,
        &[
            msg(0, parent, "Go"),
            invoke(1),
            started(2, grandchild),
            msg(3, grandchild, "Grandchild report"),
            reply(4, "Child answer"),
        ],
    );
    write_transcript(
        grandchild,
        &[
            msg(0, child, "Go"),
            invoke(1),
            started(2, greatgrandchild),
            msg(3, greatgrandchild, "Leaf report"),
            reply(4, "Grandchild answer"),
        ],
    );
    write_transcript(
        greatgrandchild,
        &[msg(0, grandchild, "Go"), reply(1, "Greatgrandchild answer")],
    );

    let poll2 = adapter.poll_child_work(&reader).unwrap();
    let gc_start = poll2
        .iter()
        .position(|e| {
            matches!(
                &e.kind,
                EventKind::SubagentStarted { subagent, .. } if subagent.as_str() == grandchild
            )
        })
        .expect("SubagentStarted(grandchild)");
    let gc_msg = poll2
        .iter()
        .position(|e| {
            e.scope == Some(SubagentScope::new(grandchild))
                && matches!(e.kind, EventKind::AssistantMessageStarted { .. })
        })
        .expect("grandchild AssistantMessageStarted");
    let ggc_start = poll2
        .iter()
        .position(|e| {
            matches!(
                &e.kind,
                EventKind::SubagentStarted { subagent, .. } if subagent.as_str() == greatgrandchild
            )
        })
        .expect("SubagentStarted(greatgrandchild)");
    let ggc_msg = poll2
        .iter()
        .position(|e| {
            e.scope == Some(SubagentScope::new(greatgrandchild))
                && matches!(e.kind, EventKind::AssistantMessageStarted { .. })
        })
        .expect("greatgrandchild AssistantMessageStarted");
    let ggc_fin = poll2
        .iter()
        .position(|e| {
            matches!(
                &e.kind,
                EventKind::SubagentFinished { subagent, .. } if subagent.as_str() == greatgrandchild
            )
        })
        .expect("SubagentFinished(greatgrandchild)");
    let gc_fin = poll2
        .iter()
        .position(|e| {
            matches!(
                &e.kind,
                EventKind::SubagentFinished { subagent, .. } if subagent.as_str() == grandchild
            )
        })
        .expect("SubagentFinished(grandchild)");

    assert!(
        gc_start < gc_msg,
        "child must emit SubagentStarted(grandchild) before grandchild's messages"
    );
    assert!(
        ggc_start < ggc_msg,
        "grandchild must emit SubagentStarted(greatgrandchild) before greatgrandchild's messages"
    );
    assert!(
        ggc_msg < ggc_fin && gc_msg < gc_fin,
        "real child messages must precede their SubagentFinished"
    );
    assert!(
        ggc_fin < gc_fin,
        "3-level deferred_finished must finish greatgrandchild before grandchild"
    );
}

#[test]
fn live_acp_text_and_reasoning_close_do_not_emit_older_step_anchor_after_higher_poll() {
    use std::fs;

    let temp = home::Home::empty();
    let parent = "00000000-0000-4000-8000-000000000055";
    let child = "00000000-0000-4000-8000-000000000056";
    let parent_path = temp.transcript(parent);
    fs::create_dir_all(parent_path.parent().unwrap()).unwrap();
    fs::write(
        &parent_path,
        [
            json!({
                "step_index": 0,
                "type": "PLANNER_RESPONSE",
                "status": "DONE",
                "created_at": "2026-12-20T18:00:00Z",
                "tool_calls": [{ "name": "invoke_subagent", "args": { "Role": "W", "Prompt": "Go" } }]
            }),
            json!({
                "step_index": 1,
                "type": "GENERIC",
                "status": "DONE",
                "created_at": "2026-12-20T18:00:01Z",
                "content": format!("Started {{\"conversationId\":\"{child}\"}} successfully.")
            }),
            json!({
                "step_index": 5,
                "type": "SYSTEM_MESSAGE",
                "status": "DONE",
                "created_at": "2026-12-20T18:00:05Z",
                "content": format!("<SYSTEM_MESSAGE>[Message] sender={child} content=Done</SYSTEM_MESSAGE>")
            }),
        ]
        .iter()
        .map(|v| format!("{v}\n"))
        .collect::<String>(),
    )
    .unwrap();

    let (mut adapter, _) = open_session("1.6.4", None, parent);
    adapter.handle_command(Command::prompt_text(CommandId::new("p1"), "Run"));
    let p_write = drain_writes(&mut adapter);

    // Stream text anchored at step-4 while subagent runs (leaving `transcript.open` at step-4).
    feed_json(
        &mut adapter,
        &json!({
            "jsonrpc": "2.0",
            "method": "session/update",
            "params": {
                "sessionId": parent,
                "update": {
                    "sessionUpdate": "agent_message_chunk",
                    "content": { "type": "text", "text": "Working..." },
                    "messageId": "step-4"
                }
            }
        }),
    );
    let step4_events = drain_events(&mut adapter);
    assert!(step4_events.iter().any(|e| matches!(
        e.kind,
        EventKind::AssistantMessageStarted { .. }
    ) && e.anchor == Some(Anchor::agy_step_index("4"))));

    // Subagent finishes on disk at parent step 5, advancing `highest_parent_step` to 5.
    let polled = adapter.poll_child_work(&temp.reader()).unwrap();
    assert!(polled.iter().any(|e| {
        matches!(e.kind, EventKind::SubagentFinished { .. })
            && e.anchor == Some(Anchor::agy_step_index("5"))
    }));

    // Buffered live delta for step-4 and Turn end (`Transcript::close_text`) must clear their
    // stale step-4 anchors rather than regressing `last_anchor` backwards from 5 to 4.
    feed_json(
        &mut adapter,
        &json!({
            "jsonrpc": "2.0",
            "method": "session/update",
            "params": {
                "sessionId": parent,
                "update": {
                    "sessionUpdate": "agent_message_chunk",
                    "content": { "type": "text", "text": " still working" },
                    "messageId": "step-4"
                }
            }
        }),
    );
    feed_json(
        &mut adapter,
        &json!({
            "jsonrpc": "2.0",
            "id": p_write[0]["id"],
            "result": { "stopReason": "end_turn" }
        }),
    );
    let closing = drain_events(&mut adapter);
    let delta = closing
        .iter()
        .find(|e| matches!(e.kind, EventKind::AssistantTextDelta { .. }))
        .expect("late AssistantTextDelta");
    let finished = closing
        .iter()
        .find(|e| matches!(e.kind, EventKind::AssistantMessageFinished { .. }))
        .expect("AssistantMessageFinished from close_text");
    assert_eq!(delta.anchor, None);
    assert_eq!(finished.anchor, None);

    // Late-arriving reasoning at step-3 (after highest step 5): ReasoningStarted keeps its own
    // item anchor ("3"), while ReasoningDelta and ReasoningFinished clear theirs.
    feed_json(
        &mut adapter,
        &json!({
            "jsonrpc": "2.0",
            "method": "session/update",
            "params": {
                "sessionId": parent,
                "update": {
                    "sessionUpdate": "agent_thought_chunk",
                    "content": { "type": "text", "text": "Late thought" },
                    "messageId": "step-3"
                }
            }
        }),
    );
    feed_json(
        &mut adapter,
        &json!({
            "jsonrpc": "2.0",
            "method": "session/update",
            "params": {
                "sessionId": parent,
                "update": { "sessionUpdate": "usage_update", "used": 10, "size": 100000 }
            }
        }),
    );
    let late_thought = drain_events(&mut adapter);
    let r_started = late_thought
        .iter()
        .find(|e| matches!(e.kind, EventKind::ReasoningStarted { .. }))
        .expect("ReasoningStarted");
    let r_delta = late_thought
        .iter()
        .find(|e| matches!(e.kind, EventKind::ReasoningDelta { .. }))
        .expect("ReasoningDelta");
    let r_finished = late_thought
        .iter()
        .find(|e| matches!(e.kind, EventKind::ReasoningFinished { .. }))
        .expect("ReasoningFinished");
    assert_eq!(r_started.anchor, Some(Anchor::agy_step_index("3")));
    assert_eq!(r_delta.anchor, None);
    assert_eq!(r_finished.anchor, None);
}

#[test]
fn manage_subagents_and_child_send_message_track_nested_descendants() {
    use std::fs;

    use stead_harness::event::SubagentOutcome;

    let temp = home::Home::empty();
    let parent = "00000000-0000-4000-8000-000000000070";
    let child = "00000000-0000-4000-8000-000000000071";
    let grandchild = "00000000-0000-4000-8000-000000000072";
    let greatgrandchild = "00000000-0000-4000-8000-000000000073";

    let write_transcript = |conv: &str, lines: &[Value]| {
        let path = temp.transcript(conv);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(
            path,
            lines.iter().map(|v| format!("{v}\n")).collect::<String>(),
        )
        .unwrap();
    };
    let invoke = |step: u64| {
        json!({
            "step_index": step,
            "type": "PLANNER_RESPONSE",
            "status": "DONE",
            "tool_calls": [{ "name": "invoke_subagent", "args": { "Role": "R", "Prompt": "Go" } }]
        })
    };
    let started = |step: u64, id: &str| {
        json!({
            "step_index": step,
            "type": "GENERIC",
            "status": "DONE",
            "content": format!("Started {{\"conversationId\":\"{id}\"}} successfully.")
        })
    };
    let message = |step: u64, sender: &str, text: &str| {
        json!({
            "step_index": step,
            "type": "SYSTEM_MESSAGE",
            "status": "DONE",
            "content": format!("<SYSTEM_MESSAGE>[Message] sender={sender} content={text}</SYSTEM_MESSAGE>")
        })
    };
    let live_tool = |adapter: &mut AgyAdapter, id: &str, name: &str, input: Value, output: &str| {
        feed_json(
            adapter,
            &json!({
                "jsonrpc": "2.0",
                "method": "session/update",
                "params": {
                    "sessionId": parent,
                    "update": {
                        "sessionUpdate": "tool_call",
                        "toolCallId": id,
                        "name": name,
                        "kind": "other",
                        "status": "in_progress",
                        "title": name,
                        "rawInput": input
                    }
                }
            }),
        );
        feed_json(
            adapter,
            &json!({
                "jsonrpc": "2.0",
                "method": "session/update",
                "params": {
                    "sessionId": parent,
                    "update": {
                        "sessionUpdate": "tool_call_update",
                        "toolCallId": id,
                        "status": "completed",
                        "rawOutput": { "output": output }
                    }
                }
            }),
        );
    };

    let (mut adapter, _) = open_session("1.6.4", None, parent);
    live_tool(
        &mut adapter,
        "inv-1",
        "invoke_subagent",
        json!({ "Role": "R", "Prompt": "Go" }),
        &format!("Started {{\"conversationId\":\"{child}\"}} successfully."),
    );
    let _ = drain_events(&mut adapter);

    write_transcript(parent, &[invoke(0), started(1, child)]);
    write_transcript(
        child,
        &[message(0, parent, "Go"), invoke(1), started(2, grandchild)],
    );
    write_transcript(
        grandchild,
        &[
            message(0, child, "Go"),
            invoke(1),
            started(2, greatgrandchild),
        ],
    );
    let reader = temp.reader();
    let _ = adapter.poll_child_work(&reader).unwrap();

    // Parent calling `manage_subagents(kill([child]))` stops descendants deepest first.
    live_tool(
        &mut adapter,
        "kill-child",
        "manage_subagents",
        json!({ "Action": "kill", "ConversationIds": [child] }),
        "Killed.",
    );
    let stopped_on_kill: Vec<String> = drain_events(&mut adapter)
        .into_iter()
        .filter_map(|e| match e.kind {
            EventKind::SubagentFinished {
                subagent,
                outcome: SubagentOutcome::Stopped,
                ..
            } => Some(subagent.as_str().to_owned()),
            _ => None,
        })
        .collect();
    assert_eq!(stopped_on_kill, [greatgrandchild, grandchild, child]);

    // A later unrelated interrupted Turn must not emit spurious Stopped for already-killed nested
    // subagents.
    adapter.handle_command(Command::prompt_text(CommandId::new("p1"), "Wait"));
    let pw1 = drain_writes(&mut adapter);
    adapter.handle_command(Command::new(CommandId::new("int1"), CommandBody::Interrupt));
    let _ = drain_writes(&mut adapter);
    feed_json(
        &mut adapter,
        &json!({ "jsonrpc": "2.0", "id": pw1[0]["id"], "result": { "stopReason": "cancelled" } }),
    );
    assert!(
        !drain_events(&mut adapter)
            .iter()
            .any(|e| matches!(e.kind, EventKind::SubagentFinished { .. })),
        "killed nested subagents must not re-emit Stopped on a later interrupted Turn"
    );

    // Parent resumes `child` before `child` resumes `grandchild` via `send_message` (split across
    // two polls). `grandchild` re-enters `running_nested`, so `kill_all` stops `grandchild`
    // before `child`.
    live_tool(
        &mut adapter,
        "resume-child-r2",
        "send_message",
        json!({ "Recipient": child, "Message": "Resume for round 2" }),
        "Sent.",
    );
    let _ = drain_events(&mut adapter);
    write_transcript(
        parent,
        &[
            invoke(0),
            started(1, child),
            json!({
                "step_index": 2,
                "type": "PLANNER_RESPONSE",
                "status": "DONE",
                "tool_calls": [{ "name": "manage_subagents", "args": { "Action": "kill", "ConversationIds": [child] } }]
            }),
            json!({
                "step_index": 3,
                "type": "GENERIC",
                "status": "DONE",
                "content": "Killed."
            }),
            json!({
                "step_index": 4,
                "type": "PLANNER_RESPONSE",
                "status": "DONE",
                "tool_calls": [{ "name": "send_message", "args": { "Recipient": child, "Message": "Resume for round 2" } }]
            }),
            json!({
                "step_index": 5,
                "type": "GENERIC",
                "status": "DONE",
                "content": "Sent."
            }),
        ],
    );
    write_transcript(
        child,
        &[
            message(0, parent, "Go"),
            invoke(1),
            started(2, grandchild),
            json!({
                "step_index": 3,
                "type": "PLANNER_RESPONSE",
                "status": "DONE",
                "tool_calls": [{ "name": "send_message", "args": { "Recipient": grandchild, "Message": "Round 2" } }]
            }),
        ],
    );
    let _ = adapter.poll_child_work(&reader).unwrap();
    write_transcript(
        child,
        &[
            message(0, parent, "Go"),
            invoke(1),
            started(2, grandchild),
            json!({
                "step_index": 3,
                "type": "PLANNER_RESPONSE",
                "status": "DONE",
                "tool_calls": [{ "name": "send_message", "args": { "Recipient": grandchild, "Message": "Round 2" } }]
            }),
            json!({
                "step_index": 4,
                "type": "GENERIC",
                "status": "DONE",
                "content": "Sent."
            }),
        ],
    );
    let _ = adapter.poll_child_work(&reader).unwrap();

    live_tool(
        &mut adapter,
        "kill-all",
        "manage_subagents",
        json!({ "Action": "kill_all" }),
        "Killed all.",
    );
    let stopped_on_kill_all: Vec<String> = drain_events(&mut adapter)
        .into_iter()
        .filter_map(|e| match e.kind {
            EventKind::SubagentFinished {
                subagent,
                outcome: SubagentOutcome::Stopped,
                ..
            } => Some(subagent.as_str().to_owned()),
            _ => None,
        })
        .collect();
    assert_eq!(stopped_on_kill_all, [grandchild, child]);

    // Parent resumes `child` again, then `child` resumes and kills `grandchild` on disk via
    // `manage_subagents(kill)` while `leaf` is running; polling emits `Stopped` for `leaf`
    // before `grandchild`.
    live_tool(
        &mut adapter,
        "resume-child-r3",
        "send_message",
        json!({ "Recipient": child, "Message": "Resume for round 3" }),
        "Sent.",
    );
    let _ = drain_events(&mut adapter);
    write_transcript(
        parent,
        &[
            invoke(0),
            started(1, child),
            json!({
                "step_index": 2,
                "type": "PLANNER_RESPONSE",
                "status": "DONE",
                "tool_calls": [{ "name": "manage_subagents", "args": { "Action": "kill", "ConversationIds": [child] } }]
            }),
            json!({
                "step_index": 3,
                "type": "GENERIC",
                "status": "DONE",
                "content": "Killed."
            }),
            json!({
                "step_index": 4,
                "type": "PLANNER_RESPONSE",
                "status": "DONE",
                "tool_calls": [{ "name": "send_message", "args": { "Recipient": child, "Message": "Resume for round 2" } }]
            }),
            json!({
                "step_index": 5,
                "type": "GENERIC",
                "status": "DONE",
                "content": "Sent."
            }),
            json!({
                "step_index": 6,
                "type": "PLANNER_RESPONSE",
                "status": "DONE",
                "tool_calls": [{ "name": "manage_subagents", "args": { "Action": "kill_all" } }]
            }),
            json!({
                "step_index": 7,
                "type": "GENERIC",
                "status": "DONE",
                "content": "Killed all."
            }),
            json!({
                "step_index": 8,
                "type": "PLANNER_RESPONSE",
                "status": "DONE",
                "tool_calls": [{ "name": "send_message", "args": { "Recipient": child, "Message": "Resume for round 3" } }]
            }),
            json!({
                "step_index": 9,
                "type": "GENERIC",
                "status": "DONE",
                "content": "Sent."
            }),
        ],
    );
    let leaf = "00000000-0000-4000-8000-000000000074";
    write_transcript(
        child,
        &[
            message(0, parent, "Go"),
            invoke(1),
            started(2, grandchild),
            json!({
                "step_index": 3,
                "type": "PLANNER_RESPONSE",
                "status": "DONE",
                "tool_calls": [{ "name": "send_message", "args": { "Recipient": grandchild, "Message": "Round 2" } }]
            }),
            json!({
                "step_index": 4,
                "type": "GENERIC",
                "status": "DONE",
                "content": "Sent."
            }),
            json!({
                "step_index": 5,
                "type": "PLANNER_RESPONSE",
                "status": "DONE",
                "tool_calls": [{ "name": "send_message", "args": { "Recipient": grandchild, "Message": "Round 3" } }]
            }),
            json!({
                "step_index": 6,
                "type": "GENERIC",
                "status": "DONE",
                "content": "Sent."
            }),
            json!({
                "step_index": 7,
                "type": "PLANNER_RESPONSE",
                "status": "DONE",
                "tool_calls": [{ "name": "manage_subagents", "args": { "Action": "kill", "ConversationIds": [grandchild] } }]
            }),
            json!({
                "step_index": 8,
                "type": "GENERIC",
                "status": "DONE",
                "content": "Killed."
            }),
        ],
    );
    write_transcript(
        grandchild,
        &[
            message(0, child, "Go"),
            invoke(1),
            started(2, greatgrandchild),
            invoke(3),
            started(4, leaf),
        ],
    );
    let polled_child_kill = adapter.poll_child_work(&reader).unwrap();
    let child_kill_stopped: Vec<String> = polled_child_kill
        .into_iter()
        .filter_map(|e| match e.kind {
            EventKind::SubagentFinished {
                subagent,
                outcome: SubagentOutcome::Stopped,
                ..
            } => Some(subagent.as_str().to_owned()),
            _ => None,
        })
        .collect();
    assert_eq!(child_kill_stopped, [leaf, grandchild]);
}

#[test]
fn send_message_sync_handles_disk_ahead_omitted_result_and_double_resume_around_kill() {
    use std::fs;

    use stead_harness::event::SubagentOutcome;

    let temp = home::Home::empty();
    let parent = "00000000-0000-4000-8000-000000000080";
    let child = "00000000-0000-4000-8000-000000000081";
    let parent_path = temp.transcript(parent);
    fs::create_dir_all(parent_path.parent().unwrap()).unwrap();
    let append_parent = |lines: &[Value]| {
        let mut text = fs::read_to_string(&parent_path).unwrap_or_default();
        for line in lines {
            text.push_str(&format!("{line}\n"));
        }
        fs::write(&parent_path, text).unwrap();
    };
    let live_tool = |adapter: &mut AgyAdapter, id: &str, name: &str, input: Value, output: &str| {
        feed_json(
            adapter,
            &json!({
                "jsonrpc": "2.0",
                "method": "session/update",
                "params": {
                    "sessionId": parent,
                    "update": {
                        "sessionUpdate": "tool_call",
                        "toolCallId": id,
                        "name": name,
                        "kind": "other",
                        "status": "in_progress",
                        "title": name,
                        "rawInput": input
                    }
                }
            }),
        );
        feed_json(
            adapter,
            &json!({
                "jsonrpc": "2.0",
                "method": "session/update",
                "params": {
                    "sessionId": parent,
                    "update": {
                        "sessionUpdate": "tool_call_update",
                        "toolCallId": id,
                        "status": "completed",
                        "rawOutput": { "output": output }
                    }
                }
            }),
        );
    };

    let reader = temp.reader();
    let (mut adapter, _) = open_session("1.6.4", None, parent);
    live_tool(
        &mut adapter,
        "inv-0",
        "invoke_subagent",
        json!({ "Role": "W", "Prompt": "Go" }),
        &format!("Started {{\"conversationId\":\"{child}\"}} successfully."),
    );
    let _ = drain_events(&mut adapter);
    append_parent(&[
        json!({
            "step_index": 0,
            "type": "PLANNER_RESPONSE",
            "status": "DONE",
            "tool_calls": [{ "name": "invoke_subagent", "args": { "Role": "W", "Prompt": "Go" } }]
        }),
        json!({
            "step_index": 1,
            "type": "GENERIC",
            "status": "DONE",
            "content": format!("Started {{\"conversationId\":\"{child}\"}} successfully.")
        }),
        json!({
            "step_index": 2,
            "type": "SYSTEM_MESSAGE",
            "status": "DONE",
            "content": format!("<SYSTEM_MESSAGE>[Message] sender={child} content=Run 0 done</SYSTEM_MESSAGE>")
        }),
    ]);
    assert_eq!(adapter.poll_child_work(&reader).unwrap().len(), 1);

    // Case 3a + 4a: Disk has BOTH `send_message` and its `SubagentFinished(Completed)` before live
    // ACP delivers `ToolCallFinished(send_message)`. Nothing is read until it does, and a
    // subsequent `kill_all` must emit no bogus Stopped.
    append_parent(&[
        json!({
            "step_index": 3,
            "type": "PLANNER_RESPONSE",
            "status": "DONE",
            "tool_calls": [{ "name": "send_message", "args": { "Recipient": child, "Message": "Disk ahead" } }]
        }),
        json!({
            "step_index": 4,
            "type": "GENERIC",
            "status": "DONE",
            "content": "Sent."
        }),
        json!({
            "step_index": 5,
            "type": "SYSTEM_MESSAGE",
            "status": "DONE",
            "content": format!("<SYSTEM_MESSAGE>[Message] sender={child} content=Disk ahead done</SYSTEM_MESSAGE>")
        }),
    ]);
    assert!(adapter.poll_child_work(&reader).unwrap().is_empty());
    live_tool(
        &mut adapter,
        "send-disk-ahead",
        "send_message",
        json!({ "Recipient": child, "Message": "Disk ahead" }),
        "Sent.",
    );
    let _ = drain_events(&mut adapter);
    let disk_ahead_polled = adapter.poll_child_work(&reader).unwrap();
    assert!(disk_ahead_polled.iter().any(|e| matches!(
        &e.kind,
        EventKind::SubagentFinished { subagent, outcome: SubagentOutcome::Completed, .. }
            if subagent.as_str() == child
    )));
    live_tool(
        &mut adapter,
        "kill-all-noop",
        "manage_subagents",
        json!({ "Action": "kill_all" }),
        "None.",
    );
    assert!(
        !drain_events(&mut adapter)
            .iter()
            .any(|e| matches!(e.kind, EventKind::SubagentFinished { .. })),
        "already-completed disk-ahead send_message must not re-enter running_subagents"
    );

    // Case 3b: `agy` omits the Generic result step for `send_message` on disk (causing AgyReader
    // to emit `ToolCallFinished { status: Failed }`), while live reports Completed. After a kill
    // and a later send_message, the later run's Completed must NOT be dropped.
    live_tool(
        &mut adapter,
        "send-omitted",
        "send_message",
        json!({ "Recipient": child, "Message": "Omitted result" }),
        "Sent.",
    );
    let _ = drain_events(&mut adapter);
    append_parent(&[
        json!({
            "step_index": 6,
            "type": "PLANNER_RESPONSE",
            "status": "DONE",
            "tool_calls": [{ "name": "send_message", "args": { "Recipient": child, "Message": "Omitted result" } }]
        }),
        // Step 7 is a PLANNER_RESPONSE instead of a GENERIC result, so AgyReader fails step 7's call.
        json!({
            "step_index": 8,
            "type": "PLANNER_RESPONSE",
            "status": "DONE",
            "content": "Continuing"
        }),
    ]);
    let _ = adapter.poll_child_work(&reader).unwrap();
    live_tool(
        &mut adapter,
        "kill-after-omitted",
        "manage_subagents",
        json!({ "Action": "kill", "ConversationIds": [child] }),
        "Killed.",
    );
    assert!(drain_events(&mut adapter).iter().any(|e| matches!(
        &e.kind,
        EventKind::SubagentFinished { subagent, outcome: SubagentOutcome::Stopped, .. }
            if subagent.as_str() == child
    )));
    // Subsequent run must complete normally (pending counter was not stuck > 0).
    live_tool(
        &mut adapter,
        "send-after-omitted",
        "send_message",
        json!({ "Recipient": child, "Message": "Run 1" }),
        "Sent.",
    );
    let _ = drain_events(&mut adapter);
    append_parent(&[
        json!({
            "step_index": 9,
            "type": "PLANNER_RESPONSE",
            "status": "DONE",
            "tool_calls": [{ "name": "send_message", "args": { "Recipient": child, "Message": "Run 1" } }]
        }),
        json!({
            "step_index": 10,
            "type": "GENERIC",
            "status": "DONE",
            "content": "Sent."
        }),
    ]);
    assert!(adapter.poll_child_work(&reader).unwrap().is_empty());

    // Case 4b: `finish(Run 1) -> send_message(Run 2) -> kill -> send_message(Run 3) -> poll`
    // within 250ms: Run 1's Completed is emitted, then Run 2's Stopped again, and Run 3's later
    // Completed must still be emitted.
    append_parent(&[json!({
        "step_index": 11,
        "type": "SYSTEM_MESSAGE",
        "status": "DONE",
        "content": format!("<SYSTEM_MESSAGE>[Message] sender={child} content=Run 1 done</SYSTEM_MESSAGE>")
    })]);
    live_tool(
        &mut adapter,
        "send-run2",
        "send_message",
        json!({ "Recipient": child, "Message": "Run 2" }),
        "Sent.",
    );
    let _ = drain_events(&mut adapter);
    live_tool(
        &mut adapter,
        "kill-run2",
        "manage_subagents",
        json!({ "Action": "kill", "ConversationIds": [child] }),
        "Killed.",
    );
    assert!(drain_events(&mut adapter).iter().any(|e| matches!(
        &e.kind,
        EventKind::SubagentFinished { subagent, outcome: SubagentOutcome::Stopped, .. }
            if subagent.as_str() == child
    )));
    live_tool(
        &mut adapter,
        "send-run3",
        "send_message",
        json!({ "Recipient": child, "Message": "Run 3" }),
        "Sent.",
    );
    let _ = drain_events(&mut adapter);

    // Poll scans Run 1's Completed + Run 2's send + Run 2's kill + Run 3's send.
    append_parent(&[
        json!({
            "step_index": 12,
            "type": "PLANNER_RESPONSE",
            "status": "DONE",
            "tool_calls": [{ "name": "send_message", "args": { "Recipient": child, "Message": "Run 2" } }]
        }),
        json!({
            "step_index": 13,
            "type": "GENERIC",
            "status": "DONE",
            "content": "Sent."
        }),
        json!({
            "step_index": 14,
            "type": "PLANNER_RESPONSE",
            "status": "DONE",
            "tool_calls": [{ "name": "manage_subagents", "args": { "Action": "kill", "ConversationIds": [child] } }]
        }),
        json!({
            "step_index": 15,
            "type": "GENERIC",
            "status": "DONE",
            "content": "Killed."
        }),
        json!({
            "step_index": 16,
            "type": "PLANNER_RESPONSE",
            "status": "DONE",
            "tool_calls": [{ "name": "send_message", "args": { "Recipient": child, "Message": "Run 3" } }]
        }),
        json!({
            "step_index": 17,
            "type": "GENERIC",
            "status": "DONE",
            "content": "Sent."
        }),
    ]);
    assert_eq!(
        finished(&adapter.poll_child_work(&reader).unwrap()),
        [
            (child.to_owned(), SubagentOutcome::Completed),
            (child.to_owned(), SubagentOutcome::Stopped)
        ]
    );

    // Now Run 3 completes on disk: its Completed MUST be emitted and clear running_subagents.
    append_parent(&[json!({
        "step_index": 18,
        "type": "SYSTEM_MESSAGE",
        "status": "DONE",
        "content": format!("<SYSTEM_MESSAGE>[Message] sender={child} content=Run 3 real</SYSTEM_MESSAGE>")
    })]);
    let run3 = adapter.poll_child_work(&reader).unwrap();
    assert!(run3.iter().any(|e| matches!(
        &e.kind,
        EventKind::SubagentFinished {
            subagent,
            outcome: SubagentOutcome::Completed,
            result: Some(text),
        } if subagent.as_str() == child && text == "Run 3 real"
    )));
    // Run 3 finished cleanly, so a subsequent kill_all emits nothing.
    live_tool(
        &mut adapter,
        "kill-after-run3",
        "manage_subagents",
        json!({ "Action": "kill_all" }),
        "None.",
    );
    assert!(
        !drain_events(&mut adapter)
            .iter()
            .any(|e| matches!(e.kind, EventKind::SubagentFinished { .. }))
    );
}

#[test]
fn unpolled_pre_kill_descendants_and_send_message_from_stopped_ancestors_are_settled() {
    use std::fs;

    use stead_harness::event::SubagentOutcome;

    let temp = home::Home::empty();
    let parent = "00000000-0000-4000-8000-000000000095";
    let child = "00000000-0000-4000-8000-000000000096";
    let grandchild = "00000000-0000-4000-8000-000000000097";
    let greatgrandchild = "00000000-0000-4000-8000-000000000098";
    let unpolled_sibling = "00000000-0000-4000-8000-000000000099";

    let write_transcript = |conv: &str, lines: &[Value]| {
        let path = temp.transcript(conv);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(
            path,
            lines.iter().map(|v| format!("{v}\n")).collect::<String>(),
        )
        .unwrap();
    };
    let invoke = |step: u64| {
        json!({
            "step_index": step,
            "type": "PLANNER_RESPONSE",
            "status": "DONE",
            "tool_calls": [{ "name": "invoke_subagent", "args": { "Role": "R", "Prompt": "Go" } }]
        })
    };
    let started = |step: u64, id: &str| {
        json!({
            "step_index": step,
            "type": "GENERIC",
            "status": "DONE",
            "content": format!("Started {{\"conversationId\":\"{id}\"}} successfully.")
        })
    };
    let message = |step: u64, sender: &str, text: &str| {
        json!({
            "step_index": step,
            "type": "SYSTEM_MESSAGE",
            "status": "DONE",
            "content": format!("<SYSTEM_MESSAGE>[Message] sender={sender} content={text}</SYSTEM_MESSAGE>")
        })
    };
    let reply = |step: u64, text: &str| {
        json!({
            "step_index": step,
            "type": "PLANNER_RESPONSE",
            "status": "DONE",
            "content": text
        })
    };
    let live_tool = |adapter: &mut AgyAdapter, id: &str, name: &str, input: Value, output: &str| {
        feed_json(
            adapter,
            &json!({
                "jsonrpc": "2.0",
                "method": "session/update",
                "params": {
                    "sessionId": parent,
                    "update": {
                        "sessionUpdate": "tool_call",
                        "toolCallId": id,
                        "name": name,
                        "kind": "other",
                        "status": "in_progress",
                        "title": name,
                        "rawInput": input
                    }
                }
            }),
        );
        feed_json(
            adapter,
            &json!({
                "jsonrpc": "2.0",
                "method": "session/update",
                "params": {
                    "sessionId": parent,
                    "update": {
                        "sessionUpdate": "tool_call_update",
                        "toolCallId": id,
                        "status": "completed",
                        "rawOutput": { "output": output }
                    }
                }
            }),
        );
    };

    let reader = temp.reader();
    let (mut adapter, _) = open_session("1.6.4", None, parent);
    live_tool(
        &mut adapter,
        "inv-child",
        "invoke_subagent",
        json!({ "Role": "R", "Prompt": "Go" }),
        &format!("Started {{\"conversationId\":\"{child}\"}} successfully."),
    );
    let _ = drain_events(&mut adapter);

    // Case (3a): `child` spawns `grandchild`, which spawns `greatgrandchild` on disk BEFORE any
    // poll runs, and `parent` kills `child` live BEFORE the poll runs (even with `kill` flushed
    // to parent's transcript). Polling must emit SubagentStarted + transcript items and then
    // immediately emit Stopped deepest-first (`greatgrandchild`, `grandchild`), leaking nothing.
    write_transcript(
        parent,
        &[
            invoke(0),
            started(1, child),
            json!({
                "step_index": 2,
                "type": "PLANNER_RESPONSE",
                "status": "DONE",
                "tool_calls": [{ "name": "manage_subagents", "args": { "Action": "kill", "ConversationIds": [child] } }]
            }),
            json!({
                "step_index": 3,
                "type": "GENERIC",
                "status": "DONE",
                "content": "Killed."
            }),
        ],
    );
    write_transcript(
        child,
        &[message(0, parent, "Go"), invoke(1), started(2, grandchild)],
    );
    write_transcript(
        grandchild,
        &[
            message(0, child, "Go"),
            invoke(1),
            started(2, greatgrandchild),
            reply(3, "Grandchild work"),
        ],
    );
    write_transcript(
        greatgrandchild,
        &[
            message(0, grandchild, "Go"),
            reply(1, "Greatgrandchild work"),
        ],
    );
    live_tool(
        &mut adapter,
        "kill-child-before-poll",
        "manage_subagents",
        json!({ "Action": "kill", "ConversationIds": [child] }),
        "Killed.",
    );
    let live_stopped: Vec<String> = drain_events(&mut adapter)
        .into_iter()
        .filter_map(|e| match e.kind {
            EventKind::SubagentFinished {
                subagent,
                outcome: SubagentOutcome::Stopped,
                ..
            } => Some(subagent.as_str().to_owned()),
            _ => None,
        })
        .collect();
    assert_eq!(live_stopped, [child]);

    let polled = adapter.poll_child_work(&reader).unwrap();
    let gc_start = polled
        .iter()
        .position(|e| {
            matches!(
                &e.kind,
                EventKind::SubagentStarted { subagent, .. } if subagent.as_str() == grandchild
            )
        })
        .expect("SubagentStarted(grandchild)");
    let ggc_msg = polled
        .iter()
        .position(|e| {
            e.scope == Some(SubagentScope::new(greatgrandchild))
                && matches!(e.kind, EventKind::AssistantMessageStarted { .. })
        })
        .expect("greatgrandchild AssistantMessageStarted");
    let polled_stopped: Vec<String> = polled
        .iter()
        .filter_map(|e| match &e.kind {
            EventKind::SubagentFinished {
                subagent,
                outcome: SubagentOutcome::Stopped,
                ..
            } => Some(subagent.as_str().to_owned()),
            _ => None,
        })
        .collect();
    assert_eq!(polled_stopped, [greatgrandchild, grandchild]);
    let ggc_stop = polled
        .iter()
        .position(|e| {
            matches!(
                &e.kind,
                EventKind::SubagentFinished { subagent, outcome: SubagentOutcome::Stopped, .. }
                    if subagent.as_str() == greatgrandchild
            )
        })
        .unwrap();
    assert!(gc_start < ggc_msg && ggc_msg < ggc_stop);

    // Case (3b): `child` had an unpolled pre-kill `send_message(grandchild)` and pre-kill
    // `SubagentFinished(grandchild, Completed)` while `child` remains killed (never resumed),
    // plus an unpolled `invoke_subagent -> unpolled_sibling` discovered in a later poll.
    write_transcript(
        child,
        &[
            message(0, parent, "Go"),
            invoke(1),
            started(2, grandchild),
            json!({
                "step_index": 3,
                "type": "PLANNER_RESPONSE",
                "status": "DONE",
                "tool_calls": [{ "name": "send_message", "args": { "Recipient": grandchild, "Message": "Pre-kill ping" } }]
            }),
            json!({
                "step_index": 4,
                "type": "GENERIC",
                "status": "DONE",
                "content": "Sent."
            }),
            message(5, grandchild, "Pre-kill report"),
            invoke(6),
            started(7, unpolled_sibling),
        ],
    );
    let poll2 = adapter.poll_child_work(&reader).unwrap();
    assert!(
        poll2.iter().any(|e| matches!(
            &e.kind,
            EventKind::SubagentFinished {
                subagent,
                outcome: SubagentOutcome::Completed,
                result: Some(text),
            } if subagent.as_str() == grandchild && text == "Pre-kill report"
        )),
        "unread pre-kill answer of grandchild must be emitted: {poll2:?}"
    );
    assert!(
        poll2.iter().any(|e| matches!(
            &e.kind,
            EventKind::SubagentFinished { subagent, outcome: SubagentOutcome::Stopped, .. }
                if subagent.as_str() == unpolled_sibling
        )),
        "late-polled descendant of already-stopped child must immediately emit Stopped"
    );

    // A later `kill_all` must emit NO Stopped events (neither grandchild nor unpolled_sibling leaked).
    live_tool(
        &mut adapter,
        "kill-all-after-3ab",
        "manage_subagents",
        json!({ "Action": "kill_all" }),
        "None.",
    );
    assert!(
        !drain_events(&mut adapter)
            .iter()
            .any(|e| matches!(e.kind, EventKind::SubagentFinished { .. })),
        "no killed or pre-kill descendant may remain in running_nested"
    );
}

#[test]
fn agy_reader_last_step_anchor_reads_tail_and_handles_missing_or_empty_transcripts() {
    use std::fs;

    use stead_harness::reader::ReaderError;

    let temp = home::Home::empty();
    let reader = temp.reader();
    let missing = NativeSessionId::new("00000000-0000-4000-8000-0000000000a0");
    assert!(matches!(
        reader.last_step_anchor(&missing),
        Err(ReaderError::SessionNotFound(_))
    ));

    let empty = NativeSessionId::new("00000000-0000-4000-8000-0000000000a1");
    let empty_path = temp.transcript(empty.as_str());
    fs::create_dir_all(empty_path.parent().unwrap()).unwrap();
    fs::write(&empty_path, "{\"step_index\":0").unwrap();
    assert_eq!(reader.last_step_anchor(&empty).unwrap(), None);

    let populated = NativeSessionId::new("00000000-0000-4000-8000-0000000000a2");
    let pop_path = temp.transcript(populated.as_str());
    fs::create_dir_all(pop_path.parent().unwrap()).unwrap();
    fs::write(
        &pop_path,
        concat!(
            "{\"step_index\":0,\"type\":\"USER_INPUT\",\"content\":\"hi\"}\n",
            "{\"step_index\":7,\"type\":\"GENERIC\",\"status\":\"DONE\",\"content\":\"ok\"}\n",
        ),
    )
    .unwrap();
    assert_eq!(
        reader.last_step_anchor(&populated).unwrap(),
        Some(Anchor::agy_step_index("7"))
    );
}

#[test]
fn disk_ahead_stop_and_post_kill_send_survive_delayed_live_kill() {
    use std::fs;

    use stead_harness::event::SubagentOutcome;

    let temp = home::Home::empty();
    let parent = "00000000-0000-4000-8000-0000000000a3";
    let child = "00000000-0000-4000-8000-0000000000a4";
    let gc_r1 = "00000000-0000-4000-8000-0000000000a5";
    let gc_r2 = "00000000-0000-4000-8000-0000000000a6";
    let gc_r2_child = "00000000-0000-4000-8000-0000000000a7";
    let child2 = "00000000-0000-4000-8000-0000000000a8";
    let gc_b = "00000000-0000-4000-8000-0000000000a9";

    let append = |conv: &str, lines: &[Value]| {
        let path = temp.transcript(conv);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        let mut text = fs::read_to_string(&path).unwrap_or_default();
        for line in lines {
            text.push_str(&format!("{line}\n"));
        }
        fs::write(path, text).unwrap();
    };
    let live_tool = |adapter: &mut AgyAdapter, id: &str, name: &str, input: Value, output: &str| {
        feed_json(
            adapter,
            &json!({
                "jsonrpc": "2.0",
                "method": "session/update",
                "params": {
                    "sessionId": parent,
                    "update": {
                        "sessionUpdate": "tool_call",
                        "toolCallId": id,
                        "name": name,
                        "kind": "other",
                        "status": "in_progress",
                        "title": name,
                        "rawInput": input
                    }
                }
            }),
        );
        feed_json(
            adapter,
            &json!({
                "jsonrpc": "2.0",
                "method": "session/update",
                "params": {
                    "sessionId": parent,
                    "update": {
                        "sessionUpdate": "tool_call_update",
                        "toolCallId": id,
                        "status": "completed",
                        "rawOutput": { "output": output }
                    }
                }
            }),
        );
    };

    let reader = temp.reader();
    let (mut adapter, _) = open_session("1.6.4", None, parent);

    // Scenario A: `child` is running in Round 1 with a polled nested `gc_r1`. Disk flushes
    // `manage_subagents(kill, [child])` (`Stopped`) AND post-kill `send_message(child)` (Round 2)
    // AND Round 2's nested `gc_r2` before live ACP delivers either `kill` or `send_message`.
    live_tool(
        &mut adapter,
        "inv-a",
        "invoke_subagent",
        json!({ "Role": "W", "Prompt": "R1" }),
        &format!("Started {{\"conversationId\":\"{child}\"}} successfully."),
    );
    let _ = drain_events(&mut adapter);
    append(
        parent,
        &[
            json!({
                "step_index": 0,
                "type": "PLANNER_RESPONSE",
                "status": "DONE",
                "tool_calls": [{ "name": "invoke_subagent", "args": { "Role": "W", "Prompt": "R1" } }]
            }),
            json!({
                "step_index": 1,
                "type": "GENERIC",
                "status": "DONE",
                "content": format!("Started {{\"conversationId\":\"{child}\"}} successfully.")
            }),
        ],
    );
    append(
        child,
        &[
            json!({
                "step_index": 0,
                "type": "SYSTEM_MESSAGE",
                "status": "DONE",
                "content": format!("<SYSTEM_MESSAGE>[Message] sender={parent} content=R1</SYSTEM_MESSAGE>")
            }),
            json!({
                "step_index": 1,
                "type": "PLANNER_RESPONSE",
                "status": "DONE",
                "tool_calls": [{ "name": "invoke_subagent", "args": { "Role": "GC1", "Prompt": "Work" } }]
            }),
            json!({
                "step_index": 2,
                "type": "GENERIC",
                "status": "DONE",
                "content": format!("Started {{\"conversationId\":\"{gc_r1}\"}} successfully.")
            }),
        ],
    );
    let _ = adapter.poll_child_work(&reader).unwrap();

    // Disk flushes Round 1 kill + Round 2 send_message + Round 2 nested `gc_r2` ahead of live.
    append(
        parent,
        &[
            json!({
                "step_index": 2,
                "type": "PLANNER_RESPONSE",
                "status": "DONE",
                "tool_calls": [{ "name": "manage_subagents", "args": { "Action": "kill", "ConversationIds": [child] } }]
            }),
            json!({
                "step_index": 3,
                "type": "GENERIC",
                "status": "DONE",
                "content": "Killed."
            }),
            json!({
                "step_index": 4,
                "type": "PLANNER_RESPONSE",
                "status": "DONE",
                "tool_calls": [{ "name": "send_message", "args": { "Recipient": child, "Message": "R2" } }]
            }),
            json!({
                "step_index": 5,
                "type": "GENERIC",
                "status": "DONE",
                "content": "Sent."
            }),
        ],
    );
    append(
        child,
        &[
            json!({
                "step_index": 3,
                "type": "SYSTEM_MESSAGE",
                "status": "DONE",
                "content": format!("<SYSTEM_MESSAGE>[Message] sender={parent} content=R2</SYSTEM_MESSAGE>")
            }),
            json!({
                "step_index": 4,
                "type": "PLANNER_RESPONSE",
                "status": "DONE",
                "tool_calls": [{ "name": "invoke_subagent", "args": { "Role": "GC2", "Prompt": "R2 Work" } }]
            }),
            json!({
                "step_index": 5,
                "type": "GENERIC",
                "status": "DONE",
                "content": format!("Started {{\"conversationId\":\"{gc_r2}\"}} successfully.")
            }),
        ],
    );
    // Neither Round 1's end nor Round 2 is read before live output reports them.
    assert!(adapter.poll_child_work(&reader).unwrap().is_empty());
    let blob = adapter.save_state().unwrap();
    let mut adapter = AgyAdapter::restore_state(&blob).unwrap();

    // Delayed live `kill([child])` stops Round 1, whose nested `gc_r1` was already polled.
    live_tool(
        &mut adapter,
        "delayed-kill-r1",
        "manage_subagents",
        json!({ "Action": "kill", "ConversationIds": [child] }),
        "Killed.",
    );
    assert_eq!(
        finished(&drain_events(&mut adapter)),
        [
            (gc_r1.to_owned(), SubagentOutcome::Stopped),
            (child.to_owned(), SubagentOutcome::Stopped)
        ]
    );
    // The transcript is still ahead by Round 2.
    assert!(adapter.poll_child_work(&reader).unwrap().is_empty());

    // Delayed live `send_message(child)` (Round 2) arrives and restores `child` to running.
    live_tool(
        &mut adapter,
        "delayed-send-r2",
        "send_message",
        json!({ "Recipient": child, "Message": "R2" }),
        "Sent.",
    );
    let _ = drain_events(&mut adapter);

    // A subsequent poll while Round 2 spawns `gc_r2_child` must NOT falsely treat `child` as
    // stopped or stop Round 2 descendants.
    append(
        gc_r2,
        &[
            json!({
                "step_index": 0,
                "type": "SYSTEM_MESSAGE",
                "status": "DONE",
                "content": format!("<SYSTEM_MESSAGE>[Message] sender={child} content=R2 Work</SYSTEM_MESSAGE>")
            }),
            json!({
                "step_index": 1,
                "type": "PLANNER_RESPONSE",
                "status": "DONE",
                "tool_calls": [{ "name": "invoke_subagent", "args": { "Role": "GGC2", "Prompt": "Sub" } }]
            }),
            json!({
                "step_index": 2,
                "type": "GENERIC",
                "status": "DONE",
                "content": format!("Started {{\"conversationId\":\"{gc_r2_child}\"}} successfully.")
            }),
        ],
    );
    let r2_mid_poll = adapter.poll_child_work(&reader).unwrap();
    assert!(
        r2_mid_poll.iter().any(|e| matches!(
            &e.kind,
            EventKind::SubagentStarted { subagent, .. } if subagent.as_str() == gc_r2
        )),
        "Round 2 is read once live output reported its start: {r2_mid_poll:?}"
    );
    assert!(
        !r2_mid_poll
            .iter()
            .any(|e| matches!(e.kind, EventKind::SubagentFinished { .. })),
        "Round 2 descendants must remain running on subsequent polls: {r2_mid_poll:?}"
    );

    // Round 2's real `SubagentFinished(child, Completed)` must be emitted (not suppressed).
    append(
        parent,
        &[json!({
            "step_index": 6,
            "type": "SYSTEM_MESSAGE",
            "status": "DONE",
            "content": format!("<SYSTEM_MESSAGE>[Message] sender={child} content=R2 real done</SYSTEM_MESSAGE>")
        })],
    );
    let r2_done = adapter.poll_child_work(&reader).unwrap();
    assert!(
        r2_done.iter().any(|e| matches!(
            &e.kind,
            EventKind::SubagentFinished {
                subagent,
                outcome: SubagentOutcome::Completed,
                result: Some(text),
            } if subagent.as_str() == child && text == "R2 real done"
        )),
        "Round 2 real Completed must be emitted after delayed live kill + send: {r2_done:?}"
    );

    // Scenario B: Pre-kill `D_send_1` -> `D_stop_1` -> `D_send_2` all on disk ahead of live on an
    // idle `child2`, with Round 2 spawning `gc_b` and later killed live.
    live_tool(
        &mut adapter,
        "inv-b",
        "invoke_subagent",
        json!({ "Role": "W2", "Prompt": "Init" }),
        &format!("Started {{\"conversationId\":\"{child2}\"}} successfully."),
    );
    let _ = drain_events(&mut adapter);
    append(
        parent,
        &[
            json!({
                "step_index": 7,
                "type": "PLANNER_RESPONSE",
                "status": "DONE",
                "tool_calls": [{ "name": "invoke_subagent", "args": { "Role": "W2", "Prompt": "Init" } }]
            }),
            json!({
                "step_index": 8,
                "type": "GENERIC",
                "status": "DONE",
                "content": format!("Started {{\"conversationId\":\"{child2}\"}} successfully.")
            }),
            json!({
                "step_index": 9,
                "type": "SYSTEM_MESSAGE",
                "status": "DONE",
                "content": format!("<SYSTEM_MESSAGE>[Message] sender={child2} content=Init done</SYSTEM_MESSAGE>")
            }),
        ],
    );
    assert_eq!(adapter.poll_child_work(&reader).unwrap().len(), 1);

    // Disk flushes D_send_1 -> D_stop_1 -> D_send_2 and Round 2's nested `gc_b` ahead of live.
    append(
        parent,
        &[
            json!({
                "step_index": 10,
                "type": "PLANNER_RESPONSE",
                "status": "DONE",
                "tool_calls": [{ "name": "send_message", "args": { "Recipient": child2, "Message": "B1" } }]
            }),
            json!({
                "step_index": 11,
                "type": "GENERIC",
                "status": "DONE",
                "content": "Sent."
            }),
            json!({
                "step_index": 12,
                "type": "PLANNER_RESPONSE",
                "status": "DONE",
                "tool_calls": [{ "name": "manage_subagents", "args": { "Action": "kill", "ConversationIds": [child2] } }]
            }),
            json!({
                "step_index": 13,
                "type": "GENERIC",
                "status": "DONE",
                "content": "Killed."
            }),
            json!({
                "step_index": 14,
                "type": "PLANNER_RESPONSE",
                "status": "DONE",
                "tool_calls": [{ "name": "send_message", "args": { "Recipient": child2, "Message": "B2" } }]
            }),
            json!({
                "step_index": 15,
                "type": "GENERIC",
                "status": "DONE",
                "content": "Sent."
            }),
        ],
    );
    append(
        child2,
        &[
            json!({
                "step_index": 0,
                "type": "SYSTEM_MESSAGE",
                "status": "DONE",
                "content": format!("<SYSTEM_MESSAGE>[Message] sender={parent} content=B2</SYSTEM_MESSAGE>")
            }),
            json!({
                "step_index": 1,
                "type": "PLANNER_RESPONSE",
                "status": "DONE",
                "tool_calls": [{ "name": "invoke_subagent", "args": { "Role": "GCB", "Prompt": "Work" } }]
            }),
            json!({
                "step_index": 2,
                "type": "GENERIC",
                "status": "DONE",
                "content": format!("Started {{\"conversationId\":\"{gc_b}\"}} successfully.")
            }),
        ],
    );
    let _ = adapter.poll_child_work(&reader).unwrap();

    // Delayed live send_1 -> delayed live kill_1 -> delayed live send_2.
    live_tool(
        &mut adapter,
        "b-send-1",
        "send_message",
        json!({ "Recipient": child2, "Message": "B1" }),
        "Sent.",
    );
    live_tool(
        &mut adapter,
        "b-kill-1",
        "manage_subagents",
        json!({ "Action": "kill", "ConversationIds": [child2] }),
        "Killed.",
    );
    assert_eq!(
        finished(&drain_events(&mut adapter)),
        [(child2.to_owned(), SubagentOutcome::Stopped)]
    );
    live_tool(
        &mut adapter,
        "b-send-2",
        "send_message",
        json!({ "Recipient": child2, "Message": "B2" }),
        "Sent.",
    );
    let _ = drain_events(&mut adapter);
    let _ = adapter.poll_child_work(&reader).unwrap();

    // Later real live kill of Round 2 stops `gc_b` and `child2` deepest-first.
    live_tool(
        &mut adapter,
        "b-kill-2",
        "manage_subagents",
        json!({ "Action": "kill", "ConversationIds": [child2] }),
        "Killed.",
    );
    let b2_stopped: Vec<String> = drain_events(&mut adapter)
        .into_iter()
        .filter_map(|e| match e.kind {
            EventKind::SubagentFinished {
                subagent,
                outcome: SubagentOutcome::Stopped,
                ..
            } => Some(subagent.as_str().to_owned()),
            _ => None,
        })
        .collect();
    assert_eq!(b2_stopped, [gc_b, child2]);
}

#[test]
fn failed_parent_transcript_send_message_does_not_unsuppress_stopped_subagent() {
    use std::fs;

    use stead_harness::event::SubagentOutcome;

    let temp = home::Home::empty();
    let parent = "00000000-0000-4000-8000-0000000000aa";
    let child = "00000000-0000-4000-8000-0000000000ab";
    let gc = "00000000-0000-4000-8000-0000000000ac";
    let unpolled_gc = "00000000-0000-4000-8000-0000000000ad";

    let append = |conv: &str, lines: &[Value]| {
        let path = temp.transcript(conv);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        let mut text = fs::read_to_string(&path).unwrap_or_default();
        for line in lines {
            text.push_str(&format!("{line}\n"));
        }
        fs::write(path, text).unwrap();
    };
    let live_tool = |adapter: &mut AgyAdapter,
                     id: &str,
                     name: &str,
                     input: Value,
                     status: &str,
                     output: &str| {
        feed_json(
            adapter,
            &json!({
                "jsonrpc": "2.0",
                "method": "session/update",
                "params": {
                    "sessionId": parent,
                    "update": {
                        "sessionUpdate": "tool_call",
                        "toolCallId": id,
                        "name": name,
                        "kind": "other",
                        "status": "in_progress",
                        "title": name,
                        "rawInput": input
                    }
                }
            }),
        );
        feed_json(
            adapter,
            &json!({
                "jsonrpc": "2.0",
                "method": "session/update",
                "params": {
                    "sessionId": parent,
                    "update": {
                        "sessionUpdate": "tool_call_update",
                        "toolCallId": id,
                        "status": status,
                        "rawOutput": { "output": output }
                    }
                }
            }),
        );
    };

    let reader = temp.reader();
    let (mut adapter, _) = open_session("1.6.4", None, parent);
    live_tool(
        &mut adapter,
        "inv-0",
        "invoke_subagent",
        json!({ "Role": "W", "Prompt": "Go" }),
        "completed",
        &format!("Started {{\"conversationId\":\"{child}\"}} successfully."),
    );
    let _ = drain_events(&mut adapter);
    append(
        parent,
        &[
            json!({
                "step_index": 0,
                "type": "PLANNER_RESPONSE",
                "status": "DONE",
                "tool_calls": [{ "name": "invoke_subagent", "args": { "Role": "W", "Prompt": "Go" } }]
            }),
            json!({
                "step_index": 1,
                "type": "GENERIC",
                "status": "DONE",
                "content": format!("Started {{\"conversationId\":\"{child}\"}} successfully.")
            }),
        ],
    );
    append(
        child,
        &[
            json!({
                "step_index": 0,
                "type": "SYSTEM_MESSAGE",
                "status": "DONE",
                "content": format!("<SYSTEM_MESSAGE>[Message] sender={parent} content=Go</SYSTEM_MESSAGE>")
            }),
            json!({
                "step_index": 1,
                "type": "PLANNER_RESPONSE",
                "status": "DONE",
                "tool_calls": [{ "name": "invoke_subagent", "args": { "Role": "GC", "Prompt": "Sub" } }]
            }),
            json!({
                "step_index": 2,
                "type": "GENERIC",
                "status": "DONE",
                "content": format!("Started {{\"conversationId\":\"{gc}\"}} successfully.")
            }),
        ],
    );
    let _ = adapter.poll_child_work(&reader).unwrap();

    // Parent kills `child` live (`gc` and `child` both become Stopped).
    live_tool(
        &mut adapter,
        "kill-0",
        "manage_subagents",
        json!({ "Action": "kill", "ConversationIds": [child] }),
        "completed",
        "Killed.",
    );
    let live_stopped: Vec<String> = drain_events(&mut adapter)
        .into_iter()
        .filter_map(|e| match e.kind {
            EventKind::SubagentFinished {
                subagent,
                outcome: SubagentOutcome::Stopped,
                ..
            } => Some(subagent.as_str().to_owned()),
            _ => None,
        })
        .collect();
    assert_eq!(live_stopped, [gc, child]);

    // Disk flushes a FAILED parent `send_message(child)`, followed by a stale
    // pre-kill `SubagentFinished(child, Completed)` and pre-kill child steps (send_message(gc) +
    // stale gc Completed + unpolled `unpolled_gc`).
    append(
        parent,
        &[
            json!({
                "step_index": 2,
                "type": "PLANNER_RESPONSE",
                "status": "DONE",
                "tool_calls": [{ "name": "manage_subagents", "args": { "Action": "kill", "ConversationIds": [child] } }]
            }),
            json!({
                "step_index": 3,
                "type": "GENERIC",
                "status": "DONE",
                "content": "Killed."
            }),
            json!({
                "step_index": 4,
                "type": "PLANNER_RESPONSE",
                "status": "DONE",
                "tool_calls": [{ "name": "send_message", "args": { "Recipient": child, "Message": "Bad" } }]
            }),
            json!({
                "step_index": 5,
                "type": "GENERIC",
                "status": "ERROR",
                "content": "Recipient stopped"
            }),
            json!({
                "step_index": 6,
                "type": "SYSTEM_MESSAGE",
                "status": "DONE",
                "content": format!("<SYSTEM_MESSAGE>[Message] sender={child} content=Stale pre-kill</SYSTEM_MESSAGE>")
            }),
        ],
    );
    append(
        child,
        &[
            json!({
                "step_index": 3,
                "type": "PLANNER_RESPONSE",
                "status": "DONE",
                "tool_calls": [{ "name": "send_message", "args": { "Recipient": gc, "Message": "Pre-kill" } }]
            }),
            json!({
                "step_index": 4,
                "type": "GENERIC",
                "status": "DONE",
                "content": "Sent."
            }),
            json!({
                "step_index": 5,
                "type": "SYSTEM_MESSAGE",
                "status": "DONE",
                "content": format!("<SYSTEM_MESSAGE>[Message] sender={gc} content=Stale gc</SYSTEM_MESSAGE>")
            }),
            json!({
                "step_index": 6,
                "type": "PLANNER_RESPONSE",
                "status": "DONE",
                "tool_calls": [{ "name": "invoke_subagent", "args": { "Role": "Unpolled", "Prompt": "Pre-kill" } }]
            }),
            json!({
                "step_index": 7,
                "type": "GENERIC",
                "status": "DONE",
                "content": format!("Started {{\"conversationId\":\"{unpolled_gc}\"}} successfully.")
            }),
        ],
    );

    live_tool(
        &mut adapter,
        "send-failed-live",
        "send_message",
        json!({ "Recipient": child, "Message": "Bad" }),
        "failed",
        "Recipient stopped",
    );
    let _ = drain_events(&mut adapter);

    let polled = adapter.poll_child_work(&reader).unwrap();
    assert!(
        !polled.iter().any(|e| matches!(
            &e.kind,
            EventKind::SubagentFinished {
                subagent,
                outcome: SubagentOutcome::Completed,
                ..
            } if subagent.as_str() == child
        )),
        "failed parent send_message must not clear post-kill suppression for child: {polled:?}"
    );
    assert!(
        polled.iter().any(|e| matches!(
            &e.kind,
            EventKind::SubagentFinished {
                subagent,
                outcome: SubagentOutcome::Completed,
                result: Some(text),
            } if subagent.as_str() == gc && text == "Stale gc"
        )),
        "unread pre-kill answer of gc in child's transcript must be emitted: {polled:?}"
    );
    assert!(
        polled.iter().any(|e| matches!(
            &e.kind,
            EventKind::SubagentFinished {
                subagent,
                outcome: SubagentOutcome::Stopped,
                ..
            } if subagent.as_str() == unpolled_gc
        )),
        "unpolled pre-kill descendant must still be settled after failed parent send_message: {polled:?}"
    );

    // The same when live output reports the failed send_message before it is on disk.
    live_tool(
        &mut adapter,
        "send-failed-live-first",
        "send_message",
        json!({ "Recipient": child, "Message": "Bad 2" }),
        "failed",
        "Still stopped",
    );
    let _ = drain_events(&mut adapter);
    append(
        parent,
        &[
            json!({
                "step_index": 7,
                "type": "PLANNER_RESPONSE",
                "status": "DONE",
                "tool_calls": [{ "name": "send_message", "args": { "Recipient": child, "Message": "Bad 2" } }]
            }),
            json!({
                "step_index": 8,
                "type": "GENERIC",
                "status": "ERROR",
                "content": "Still stopped"
            }),
            json!({
                "step_index": 9,
                "type": "SYSTEM_MESSAGE",
                "status": "DONE",
                "content": format!("<SYSTEM_MESSAGE>[Message] sender={child} content=Still stale</SYSTEM_MESSAGE>")
            }),
        ],
    );
    assert!(adapter.poll_child_work(&reader).unwrap().is_empty());

    // Confirm nothing leaked into running_subagents/running_nested.
    live_tool(
        &mut adapter,
        "kill-all-check",
        "manage_subagents",
        json!({ "Action": "kill_all" }),
        "completed",
        "None.",
    );
    assert!(
        !drain_events(&mut adapter)
            .iter()
            .any(|e| matches!(e.kind, EventKind::SubagentFinished { .. }))
    );

    // A later successful `send_message` resumes cleanly and emits its real Completed.
    live_tool(
        &mut adapter,
        "send-real-resume",
        "send_message",
        json!({ "Recipient": child, "Message": "Resume" }),
        "completed",
        "Sent.",
    );
    let _ = drain_events(&mut adapter);
    append(
        parent,
        &[
            json!({
                "step_index": 10,
                "type": "PLANNER_RESPONSE",
                "status": "DONE",
                "tool_calls": [{ "name": "send_message", "args": { "Recipient": child, "Message": "Resume" } }]
            }),
            json!({
                "step_index": 11,
                "type": "GENERIC",
                "status": "DONE",
                "content": "Sent."
            }),
            json!({
                "step_index": 12,
                "type": "SYSTEM_MESSAGE",
                "status": "DONE",
                "content": format!("<SYSTEM_MESSAGE>[Message] sender={child} content=Real resumed done</SYSTEM_MESSAGE>")
            }),
        ],
    );
    let resumed = adapter.poll_child_work(&reader).unwrap();
    assert!(resumed.iter().any(|e| matches!(
        &e.kind,
        EventKind::SubagentFinished {
            subagent,
            outcome: SubagentOutcome::Completed,
            result: Some(text),
        } if subagent.as_str() == child && text == "Real resumed done"
    )));
}

const STOPPED_NOTICE: &str = "<SYSTEM_MESSAGE>[Message] sender=system content=All your subagents were stopped.</SYSTEM_MESSAGE>";

/// Feeds a finished live tool call of `session`.
fn feed_live_tool(
    adapter: &mut AgyAdapter,
    session: &str,
    id: &str,
    name: &str,
    input: &Value,
    output: &str,
) {
    for update in [
        json!({
            "sessionUpdate": "tool_call",
            "toolCallId": id,
            "name": name,
            "kind": "other",
            "status": "in_progress",
            "title": name,
            "rawInput": input
        }),
        json!({
            "sessionUpdate": "tool_call_update",
            "toolCallId": id,
            "status": "completed",
            "rawOutput": { "output": output }
        }),
    ] {
        feed_json(
            adapter,
            &json!({
                "jsonrpc": "2.0",
                "method": "session/update",
                "params": { "sessionId": session, "update": update }
            }),
        );
    }
}

/// Appends steps to a conversation's transcript, numbered from its current end.
fn append_steps(home: &home::Home, conversation: &str, steps: &[Value]) {
    let path = home.transcript(conversation);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    let mut text = std::fs::read_to_string(&path).unwrap_or_default();
    for step in steps {
        let mut step = step.clone();
        step["step_index"] = json!(text.lines().count());
        text.push_str(&format!("{step}\n"));
    }
    std::fs::write(path, text).unwrap();
}

/// The planner response and result of one tool call in a transcript.
fn tool_steps(name: &str, args: &Value, output: &str) -> [Value; 2] {
    [
        json!({
            "type": "PLANNER_RESPONSE",
            "status": "DONE",
            "tool_calls": [{ "name": name, "args": args }]
        }),
        json!({ "type": "GENERIC", "status": "DONE", "content": output }),
    ]
}

fn message_step(sender: &str, text: &str) -> Value {
    json!({
        "type": "SYSTEM_MESSAGE",
        "status": "DONE",
        "content": format!("<SYSTEM_MESSAGE>[Message] sender={sender} content={text}</SYSTEM_MESSAGE>")
    })
}

fn idle_report_step(subagent: &str, response: &str) -> Value {
    let text = format!(
        "Subagent {subagent} has gone idle. This was the subagent's most recent response: {response}"
    );
    json!({
        "type": "SYSTEM_MESSAGE",
        "status": "DONE",
        "content": format!(
            "The following is a <SYSTEM_MESSAGE> not actually sent by the user. It is provided by \
             the system as important information to pay attention to.\n\n<SYSTEM_MESSAGE>\n\
             [Message] timestamp=2026-12-28T12:03:21Z sender=system priority=MESSAGE_PRIORITY_HIGH \
             content={text}\n</SYSTEM_MESSAGE>"
        )
    })
}

/// The prompt after everything was stopped, and the notice that agy writes only then.
fn prompt_after_stop_steps() -> [Value; 2] {
    [
        json!({ "type": "USER_INPUT", "status": "DONE", "content": "Go on" }),
        json!({ "type": "SYSTEM_MESSAGE", "status": "DONE", "content": STOPPED_NOTICE }),
    ]
}

fn started_output(subagent: &str) -> String {
    format!("Started {{\"conversationId\":\"{subagent}\"}} successfully.")
}

fn interrupt_live(adapter: &mut AgyAdapter, id: &str) -> Vec<Event> {
    adapter.handle_command(Command::prompt_text(CommandId::new(id), "Wait"));
    let prompt = drain_writes(adapter);
    adapter.handle_command(Command::new(
        CommandId::new(format!("{id}-interrupt")),
        CommandBody::Interrupt,
    ));
    let _ = drain_writes(adapter);
    feed_json(
        adapter,
        &json!({ "jsonrpc": "2.0", "id": prompt[0]["id"], "result": { "stopReason": "cancelled" } }),
    );
    drain_events(adapter)
}

/// The Subagents that `events` finish, with how they ended.
fn finished(events: &[Event]) -> Vec<(String, stead_harness::event::SubagentOutcome)> {
    events
        .iter()
        .filter_map(|event| match &event.kind {
            EventKind::SubagentFinished {
                subagent, outcome, ..
            } => Some((subagent.as_str().to_owned(), outcome.clone())),
            _ => None,
        })
        .collect()
}

#[test]
fn deferred_stop_notice_of_a_previous_process_does_not_pair_with_a_later_live_stop() {
    use stead_harness::event::SubagentOutcome::{Completed, Stopped};

    #[derive(Debug, Clone, Copy, PartialEq)]
    enum End {
        Interrupt,
        Crash,
    }
    #[derive(Debug, Clone, Copy)]
    enum Order {
        NoticeThenLiveSend,
        LiveSendThenNotice,
        BothThenLiveSend,
    }
    #[derive(Debug, Clone, Copy, PartialEq)]
    enum Stop {
        Kill,
        KillAll,
        Interrupt,
    }

    let parent = "00000000-0000-4000-8000-0000000000b0";
    let child = "00000000-0000-4000-8000-0000000000b1";
    let nested = |round: usize| format!("00000000-0000-4000-8000-0000000000c{round}");
    let invoke = json!({ "Role": "W", "Prompt": "Go" });
    let send = json!({ "Recipient": child, "Message": "More" });

    let mut cases = Vec::new();
    for end in [End::Interrupt, End::Crash] {
        for order in [
            Order::NoticeThenLiveSend,
            Order::LiveSendThenNotice,
            Order::BothThenLiveSend,
        ] {
            for stop in [Stop::Kill, Stop::KillAll, Stop::Interrupt] {
                cases.push((end, order, stop));
            }
        }
    }
    for case @ (end, order, stop) in cases {
        let temp = home::Home::empty();
        let reader = temp.reader();

        // Process 1 starts `child` and ends while it runs.
        let (mut first, _) = open_session("1.6.4", None, parent);
        feed_live_tool(
            &mut first,
            parent,
            "invoke",
            "invoke_subagent",
            &invoke,
            &started_output(child),
        );
        let _ = drain_events(&mut first);
        append_steps(
            &temp,
            parent,
            &tool_steps("invoke_subagent", &invoke, &started_output(child)),
        );
        append_steps(&temp, child, &[message_step(parent, "Go")]);
        let _ = first.poll_child_work(&reader).unwrap();
        if end == End::Interrupt {
            assert_eq!(
                finished(&interrupt_live(&mut first, "first")),
                [(child.to_owned(), Stopped)]
            );
        }
        drop(first);

        // Process 2 resumes the session as `launch::prepare` seeds it.
        let child_id = NativeSessionId::new(child);
        let mut adapter = AgyAdapter::new(
            Path::new("/work"),
            HeadlessSession::Resume {
                session_id: NativeSessionId::new(parent),
            },
        )
        .unwrap()
        .with_cursors(
            Some(Anchor::agy_step_index("1")),
            [(child_id.clone(), Anchor::agy_step_index("0"))].into(),
        )
        .with_tracked_subagents([child_id]);
        let init = drain_writes(&mut adapter);
        feed_json(
            &mut adapter,
            &json!({
                "jsonrpc": "2.0",
                "id": init[0]["id"],
                "result": {
                    "protocolVersion": 1,
                    "agentCapabilities": { "sessionCapabilities": { "resume": {} } },
                    "agentInfo": { "name": "Antigravity ACP Server", "version": "1.6.4" },
                    "authMethods": []
                }
            }),
        );
        let open = drain_writes(&mut adapter);
        feed_json(
            &mut adapter,
            &json!({ "jsonrpc": "2.0", "id": open[0]["id"], "result": {} }),
        );
        let _ = drain_events(&mut adapter);

        let live_send = |adapter: &mut AgyAdapter, round: usize| {
            let id = format!("send-{round}");
            feed_live_tool(adapter, parent, &id, "send_message", &send, "Sent.");
            assert_eq!(finished(&drain_events(adapter)), [], "{case:?}");
        };
        let poll = |adapter: &mut AgyAdapter| {
            let events = adapter.poll_child_work(&reader).unwrap();
            assert_eq!(finished(&events), [], "{case:?}: {events:?}");
        };
        let send_steps = tool_steps("send_message", &send, "Sent.");
        match order {
            Order::NoticeThenLiveSend => {
                append_steps(&temp, parent, &prompt_after_stop_steps());
                poll(&mut adapter);
                live_send(&mut adapter, 0);
                append_steps(&temp, parent, &send_steps);
            }
            Order::LiveSendThenNotice => {
                live_send(&mut adapter, 0);
                append_steps(&temp, parent, &prompt_after_stop_steps());
                poll(&mut adapter);
                append_steps(&temp, parent, &send_steps);
            }
            Order::BothThenLiveSend => {
                append_steps(&temp, parent, &prompt_after_stop_steps());
                append_steps(&temp, parent, &send_steps);
                poll(&mut adapter);
                live_send(&mut adapter, 0);
            }
        }

        // Each live stop must also stop the nested Subagent, and leave nothing behind that a
        // later one could pair with.
        for round in 0..3 {
            if round > 0 {
                live_send(&mut adapter, round);
                append_steps(&temp, parent, &send_steps);
            }
            let grandchild = nested(round);
            append_steps(&temp, child, &[message_step(parent, "More")]);
            append_steps(
                &temp,
                child,
                &tool_steps("invoke_subagent", &invoke, &started_output(&grandchild)),
            );
            poll(&mut adapter);

            let manage = match stop {
                Stop::Kill => json!({ "Action": "kill", "ConversationIds": [child] }),
                Stop::KillAll | Stop::Interrupt => json!({ "Action": "kill_all" }),
            };
            let id = format!("stop-{round}");
            let stopped = if stop == Stop::Interrupt {
                interrupt_live(&mut adapter, &id)
            } else {
                feed_live_tool(
                    &mut adapter,
                    parent,
                    &id,
                    "manage_subagents",
                    &manage,
                    "Killed.",
                );
                drain_events(&mut adapter)
            };
            assert_eq!(
                finished(&stopped),
                [(grandchild, Stopped), (child.to_owned(), Stopped)],
                "{case:?}, round {round}"
            );

            // An answer from before the stop replaces `Stopped`.
            let mut answered = Vec::new();
            if round == 1 {
                append_steps(&temp, parent, &[message_step(child, "Answer")]);
                answered.push((child.to_owned(), Completed));
            }
            if stop == Stop::Interrupt {
                append_steps(&temp, parent, &prompt_after_stop_steps());
            } else {
                append_steps(
                    &temp,
                    parent,
                    &tool_steps("manage_subagents", &manage, "Killed."),
                );
            }
            let events = adapter.poll_child_work(&reader).unwrap();
            assert_eq!(finished(&events), answered, "{case:?}, round {round}");
        }
    }
}

#[test]
fn stopping_an_idle_subagent_leaves_nothing_behind() {
    use stead_harness::event::SubagentOutcome::Stopped;

    let parent = "00000000-0000-4000-8000-0000000000e0";
    let child = "00000000-0000-4000-8000-0000000000e1";
    let grandchild = "00000000-0000-4000-8000-0000000000e2";
    let invoke = json!({ "Role": "W", "Prompt": "Go" });
    let send = json!({ "Recipient": child, "Message": "More" });
    let kill = json!({ "Action": "kill", "ConversationIds": [child] });
    let temp = home::Home::empty();
    let reader = temp.reader();
    let (mut adapter, _) = open_session("1.6.4", None, parent);
    feed_live_tool(
        &mut adapter,
        parent,
        "invoke",
        "invoke_subagent",
        &invoke,
        &started_output(child),
    );
    feed_live_tool(
        &mut adapter,
        parent,
        "kill-1",
        "manage_subagents",
        &kill,
        "Killed.",
    );
    assert_eq!(
        finished(&drain_events(&mut adapter)),
        [(child.to_owned(), Stopped)]
    );

    // `child` is already stopped, so agy writes no step for these.
    assert_eq!(finished(&interrupt_live(&mut adapter, "idle-1")), []);
    assert_eq!(finished(&interrupt_live(&mut adapter, "idle-2")), []);

    append_steps(
        &temp,
        parent,
        &tool_steps("invoke_subagent", &invoke, &started_output(child)),
    );
    append_steps(
        &temp,
        parent,
        &tool_steps("manage_subagents", &kill, "Killed."),
    );
    assert_eq!(finished(&adapter.poll_child_work(&reader).unwrap()), []);
    let saved = serde_json::to_value(adapter.save_state().unwrap()).unwrap();
    assert!(
        saved.to_string().contains(r#"unread_live\":[]"#)
            || saved.to_string().contains(r#"unread_live":[]"#),
        "no live stop may still wait for a step on disk: {saved}"
    );

    // A resumed run is still stopped as a whole.
    feed_live_tool(&mut adapter, parent, "send", "send_message", &send, "Sent.");
    let _ = drain_events(&mut adapter);
    append_steps(&temp, parent, &tool_steps("send_message", &send, "Sent."));
    append_steps(&temp, child, &[message_step(parent, "More")]);
    append_steps(
        &temp,
        child,
        &tool_steps("invoke_subagent", &invoke, &started_output(grandchild)),
    );
    let _ = adapter.poll_child_work(&reader).unwrap();
    feed_live_tool(
        &mut adapter,
        parent,
        "kill-2",
        "manage_subagents",
        &kill,
        "Killed.",
    );
    assert_eq!(
        finished(&drain_events(&mut adapter)),
        [
            (grandchild.to_owned(), Stopped),
            (child.to_owned(), Stopped)
        ]
    );
}

/// One call of the parent, with what its Subagents write right after it.
struct Step {
    tool: &'static str,
    input: Value,
    output: String,
    after: Vec<(&'static str, Vec<Value>)>,
}

/// Its name, whether `child` ran and finished before, the steps, and what `child` and `nested` did
/// in them.
type Scenario = (
    &'static str,
    bool,
    Vec<Step>,
    Vec<&'static str>,
    Vec<&'static str>,
);

/// What agy did with Subagents, one entry per started or finished one.
fn lifecycle(events: &[Event]) -> Vec<String> {
    use stead_harness::event::SubagentOutcome;

    events
        .iter()
        .filter_map(|event| match &event.kind {
            EventKind::SubagentStarted { subagent, .. } => Some(format!("{subagent} started")),
            EventKind::SubagentFinished {
                subagent, outcome, ..
            } => Some(match outcome {
                SubagentOutcome::Completed => format!("{subagent} completed"),
                SubagentOutcome::Stopped => format!("{subagent} stopped"),
                other => format!("{subagent} {other:?}"),
            }),
            _ => None,
        })
        .collect()
}

/// Agy reports a call live and writes its result to the transcript at about the same time, and
/// polls come at any time between them. However far one is ahead of the other, the same must come
/// out, also when the first stop comes before the runs that are already in the transcript.
#[test]
fn a_transcript_ahead_of_live_output_never_changes_what_a_stop_ends() {
    const PARENT: &str = "parent";
    const CHILD: &str = "child";
    const NESTED: &str = "nested";

    let start = json!({ "Role": "W", "Prompt": "Go" });
    let more = json!({ "Recipient": CHILD, "Message": "More" });
    let kill = json!({ "Action": "kill", "ConversationIds": [CHILD] });
    let kill_all = json!({ "Action": "kill_all" });
    let start_nested = || {
        let [call, result] = tool_steps("invoke_subagent", &start, &started_output(NESTED));
        (CHILD, vec![message_step(PARENT, "More"), call, result])
    };
    let step = |tool, input: &Value, output: &str| Step {
        tool,
        input: input.clone(),
        output: output.to_owned(),
        after: Vec::new(),
    };
    let send = || step("send_message", &more, "Sent.");
    let send_then_nested = || Step {
        after: vec![start_nested()],
        ..send()
    };
    let stop_all = || step("manage_subagents", &kill_all, "Killed.");
    let stop = || step("manage_subagents", &kill, "Killed.");
    let invoke = || step("invoke_subagent", &start, &started_output(CHILD));

    let scenarios: Vec<Scenario> = vec![
        (
            "kill_all of an idle Subagent, then a new run",
            true,
            vec![stop_all(), send()],
            vec![],
            vec![],
        ),
        (
            "kill_all, then a start, its stop and a second run",
            false,
            vec![stop_all(), invoke(), stop(), send_then_nested()],
            vec!["child started", "child stopped"],
            vec!["nested started"],
        ),
        (
            "kill_all of an idle Subagent, then a run, its stop and another run",
            true,
            vec![stop_all(), send(), stop(), send_then_nested()],
            vec!["child stopped"],
            vec!["nested started"],
        ),
        (
            "kill_all of an idle Subagent, then a run with a nested one",
            true,
            vec![stop_all(), send_then_nested()],
            vec![],
            vec!["nested started"],
        ),
        (
            "kill_all, then a start with a nested one",
            false,
            vec![
                stop_all(),
                Step {
                    after: vec![start_nested()],
                    ..invoke()
                },
            ],
            vec!["child started"],
            vec!["nested started"],
        ),
        (
            "two messages in one run, then its stop and another run",
            true,
            vec![send(), send(), stop(), send()],
            vec!["child stopped"],
            vec![],
        ),
    ];

    for (name, ran_before, steps, child_did, nested_did) in &scenarios {
        let count = steps.len();
        // Each bit says whether the transcript or live output moves next.
        for order in 0u32..1 << (2 * count) {
            if order.count_ones() as usize != count {
                continue;
            }
            for named in [true, false] {
                let case = format!("{name}, order {order:b}, named {named}");
                let temp = home::Home::empty();
                let reader = temp.reader();
                let (mut adapter, _) = open_session("1.6.4", None, PARENT);
                let live = |adapter: &mut AgyAdapter, id: &str, step: &Step| {
                    // agy doesn't name the Subagent it started, but could.
                    let output = if named { step.output.as_str() } else { "" };
                    feed_live_tool(adapter, PARENT, id, step.tool, &step.input, output);
                    drain_events(adapter)
                };
                if *ran_before {
                    live(&mut adapter, "before", &invoke());
                    append_steps(
                        &temp,
                        PARENT,
                        &tool_steps("invoke_subagent", &start, &started_output(CHILD)),
                    );
                    append_steps(&temp, PARENT, &[message_step(CHILD, "Done")]);
                    adapter.poll_child_work(&reader).unwrap();
                }

                let mut events = Vec::new();
                let (mut written, mut reported) = (0, 0);
                for turn in 0..2 * count {
                    if order >> turn & 1 == 1 {
                        let step = &steps[written];
                        append_steps(
                            &temp,
                            PARENT,
                            &tool_steps(step.tool, &step.input, &step.output),
                        );
                        for (conversation, steps) in &step.after {
                            append_steps(&temp, conversation, steps);
                        }
                        written += 1;
                    } else {
                        let id = format!("call-{reported}");
                        events.extend(live(&mut adapter, &id, &steps[reported]));
                        reported += 1;
                    }
                    events.extend(adapter.poll_child_work(&reader).unwrap());
                    let blob = adapter.save_state().unwrap();
                    adapter = AgyAdapter::restore_state(&blob).unwrap();
                }
                let did = |events: &[Event], id: &str| -> Vec<String> {
                    let mut lifecycle = lifecycle(events);
                    lifecycle.retain(|entry| entry.starts_with(id));
                    lifecycle
                };
                assert_eq!(did(&events, CHILD), *child_did, "{case}");
                assert_eq!(did(&events, NESTED), *nested_did, "{case}");

                // The last run is still there to finish or stop.
                let has_nested = !nested_did.is_empty();
                let events = live(&mut adapter.clone(), "last", &stop_all());
                let expected: &[&str] = if has_nested {
                    &["nested stopped", "child stopped"]
                } else {
                    &["child stopped"]
                };
                assert_eq!(lifecycle(&events), expected, "{case}");

                if has_nested {
                    append_steps(&temp, CHILD, &[message_step(NESTED, "Done")]);
                }
                append_steps(&temp, PARENT, &[message_step(CHILD, "Done")]);
                let polled = lifecycle(&adapter.poll_child_work(&reader).unwrap());
                let expected: &[&str] = if has_nested {
                    &["nested completed", "child completed"]
                } else {
                    &["child completed"]
                };
                assert_eq!(polled, expected, "{case}");
                let events = live(&mut adapter, "last", &stop_all());
                assert_eq!(lifecycle(&events), [""; 0], "{case}");
            }
        }
    }
}

#[test]
fn an_interrupt_before_the_transcript_names_a_subagent_still_stops_it() {
    let args = json!({ "Role": "W", "Prompt": "Go" });
    let temp = home::Home::empty();
    let reader = temp.reader();
    let (mut adapter, _) = open_session("1.6.4", None, "parent");
    assert!(!adapter.has_child_work());
    feed_live_tool(&mut adapter, "parent", "call", "invoke_subagent", &args, "");
    let _ = drain_events(&mut adapter);
    assert!(adapter.has_child_work());
    assert_eq!(finished(&interrupt_live(&mut adapter, "stop")), []);

    append_steps(
        &temp,
        "parent",
        &tool_steps("invoke_subagent", &args, &started_output("child")),
    );
    let events = adapter.poll_child_work(&reader).unwrap();
    assert_eq!(lifecycle(&events), ["child started", "child stopped"]);
    assert!(matches!(
        &events[0].kind,
        EventKind::SubagentStarted { call_id: Some(id), .. } if id.as_str() == "call"
    ));
}

#[test]
fn a_call_that_live_output_never_reports_waits_for_a_later_step_or_the_end() {
    let args = json!({ "Role": "W", "Prompt": "Go" });
    let temp = home::Home::empty();
    let reader = temp.reader();
    append_steps(
        &temp,
        "parent",
        &tool_steps("invoke_subagent", &args, &started_output("child")),
    );
    append_steps(&temp, "parent", &[message_step("child", "Done")]);

    let (mut adapter, _) = open_session("1.6.4", None, "parent");
    assert_eq!(adapter.poll_child_work(&reader).unwrap(), []);
    let mut ended = adapter.clone();
    assert_eq!(
        lifecycle(&ended.finish_child_work(&reader).unwrap()),
        ["child started", "child completed"]
    );

    feed_live_text(&mut adapter, "parent", 3);
    let events = adapter.poll_child_work(&reader).unwrap();
    assert_eq!(lifecycle(&events), ["child started", "child completed"]);
    // No live call has the id that the transcript gives this one.
    assert!(matches!(
        &events[0].kind,
        EventKind::SubagentStarted { call_id: None, .. }
    ));
}

/// Feeds live text of the parent's step `number`.
fn feed_live_text(adapter: &mut AgyAdapter, session: &str, number: u64) {
    feed_json(
        adapter,
        &json!({
            "jsonrpc": "2.0",
            "method": "session/update",
            "params": {
                "sessionId": session,
                "update": {
                    "sessionUpdate": "agent_message_chunk",
                    "content": { "type": "text", "text": "Text." },
                    "messageId": format!("step-{number}")
                }
            }
        }),
    );
    let _ = drain_events(adapter);
}

/// Lists `child` in agy's index of conversations.
fn index_child(home: &home::Home, child: &str, parent: &str) {
    let database = home::open(&home.path().join("conversation_summaries.db"));
    database
        .execute_batch(
            "CREATE TABLE IF NOT EXISTS conversation_summaries (
                conversation_id TEXT PRIMARY KEY,
                title TEXT NOT NULL,
                workspace_uris TEXT NOT NULL,
                parent_conversation_id TEXT NOT NULL,
                last_modified_time TEXT NOT NULL,
                status TEXT NOT NULL,
                not_fully_idle INTEGER NOT NULL
            )",
        )
        .unwrap();
    database
        .execute(
            "INSERT INTO conversation_summaries VALUES (?1, 'T', '[]', ?2, '2026-12-20T18:00:05Z', 'CASCADE_RUN_STATUS_RUNNING', 1)",
            [child, parent],
        )
        .unwrap();
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum LiveStop {
    Kill,
    KillAll,
    Interrupt,
}

impl LiveStop {
    const ALL: [Self; 3] = [Self::Kill, Self::KillAll, Self::Interrupt];

    fn args(self) -> Value {
        match self {
            Self::Kill => json!({ "Action": "kill", "ConversationIds": ["child"] }),
            Self::KillAll | Self::Interrupt => json!({ "Action": "kill_all" }),
        }
    }

    /// Stops everything in the session `parent` live, and returns what came of it.
    fn feed(self, adapter: &mut AgyAdapter, id: &str) -> Vec<String> {
        if self == Self::Interrupt {
            return lifecycle(&interrupt_live(adapter, id));
        }
        feed_live_tool(
            adapter,
            "parent",
            id,
            "manage_subagents",
            &self.args(),
            "Killed.",
        );
        lifecycle(&drain_events(adapter))
    }

    /// What the transcript of `parent` says about it, for an interrupt after the next prompt.
    fn steps(self) -> [Value; 2] {
        if self == Self::Interrupt {
            prompt_after_stop_steps()
        } else {
            tool_steps("manage_subagents", &self.args(), "Killed.")
        }
    }
}

/// Live output doesn't name `child`, so that it can't say what the stop ended. The transcript says
/// that `child` had already answered. A run that a message resumed is stopped once the transcript
/// has the message and, unless the stop is an interrupt, the stop's call.
#[test]
fn a_stop_after_an_unnamed_subagent_finished_keeps_its_result() {
    let start = json!({ "Role": "W", "Prompt": "Go" });
    let more = json!({ "Recipient": "child", "Message": "More" });
    let send_steps = tool_steps("send_message", &more, "Sent.");
    for stop in LiveStop::ALL {
        for resumes in [false, true] {
            // How many of the steps after the answer the first poll finds.
            for written in 0..=2 {
                let case = format!("{stop:?}, resumes {resumes}, written {written}");
                let temp = home::Home::empty();
                let reader = temp.reader();
                let (mut adapter, _) = open_session("1.6.4", None, "parent");
                feed_live_tool(
                    &mut adapter,
                    "parent",
                    "call",
                    "invoke_subagent",
                    &start,
                    "",
                );
                let start_steps = tool_steps("invoke_subagent", &start, &started_output("child"));
                append_steps(&temp, "parent", &start_steps);
                append_steps(&temp, "parent", &[message_step("child", "Answer")]);
                if resumes {
                    feed_live_tool(
                        &mut adapter,
                        "parent",
                        "send",
                        "send_message",
                        &more,
                        "Sent.",
                    );
                }
                let _ = drain_events(&mut adapter);
                assert_eq!(stop.feed(&mut adapter, "stop"), [""; 0], "{case}");

                let mut later = Vec::new();
                if resumes {
                    later.push(send_steps.clone());
                }
                later.push(stop.steps());
                let (first, second) = later.split_at(written.min(later.len()));
                append_steps(&temp, "parent", &first.concat());
                let events = adapter.poll_child_work(&reader).unwrap();
                let is_reached =
                    resumes && (written == 2 || written == 1 && stop == LiveStop::Interrupt);
                let mut expected = vec!["child started", "child completed"];
                if is_reached {
                    expected.push("child stopped");
                }
                assert_eq!(lifecycle(&events), expected, "{case}");
                assert!(
                    events.iter().any(|event| matches!(
                        &event.kind,
                        EventKind::SubagentFinished { result: Some(text), .. } if text == "Answer"
                    )),
                    "{case}"
                );

                append_steps(&temp, "parent", &second.concat());
                let events = adapter.poll_child_work(&reader).unwrap();
                let expected: &[&str] = if resumes && !is_reached {
                    &["child stopped"]
                } else {
                    &[]
                };
                assert_eq!(lifecycle(&events), expected, "{case}");
                // Nothing is left to report or to stop.
                assert_eq!(stop.feed(&mut adapter, "again"), [""; 0], "{case}");
            }
        }
    }
}

/// The `lifecycle` entries of `events`, with the answers of those that completed.
fn lifecycle_with_answers(events: &[Event]) -> Vec<String> {
    let answers = events.iter().filter_map(|event| match &event.kind {
        EventKind::SubagentFinished { result, .. } => Some(result.clone()),
        EventKind::SubagentStarted { .. } => Some(None),
        _ => None,
    });
    lifecycle(events)
        .into_iter()
        .zip(answers)
        .map(|(entry, answer)| match answer {
            Some(answer) => format!("{entry}: {answer}"),
            None => entry,
        })
        .collect()
}

/// Polls, and then carries the adapter over to a new one through its saved state.
fn poll_and_restore(adapter: &mut AgyAdapter, reader: &AgyReader) -> Vec<String> {
    let events = adapter.poll_child_work(reader).unwrap();
    let blob = adapter.save_state().unwrap();
    *adapter = AgyAdapter::restore_state(&blob).unwrap();
    lifecycle_with_answers(&events)
}

/// Live output is ahead of the transcript by a whole run and the stop that came after it.
#[test]
fn a_stop_waits_for_the_transcript_so_that_an_earlier_answer_is_kept() {
    let start = json!({ "Role": "W", "Prompt": "Go" });
    for stop in [LiveStop::Kill, LiveStop::KillAll] {
        let temp = home::Home::empty();
        let reader = temp.reader();
        let (mut adapter, _) = open_session("1.6.4", None, "parent");
        feed_live_tool(
            &mut adapter,
            "parent",
            "call",
            "invoke_subagent",
            &start,
            "",
        );
        let _ = drain_events(&mut adapter);
        assert_eq!(stop.feed(&mut adapter, "stop"), [""; 0], "{stop:?}");

        let start_steps = tool_steps("invoke_subagent", &start, &started_output("child"));
        append_steps(&temp, "parent", &start_steps);
        assert_eq!(
            poll_and_restore(&mut adapter, &reader),
            ["child started"],
            "{stop:?}"
        );
        append_steps(&temp, "parent", &[message_step("child", "Answer")]);
        append_steps(&temp, "parent", &stop.steps());
        assert_eq!(
            poll_and_restore(&mut adapter, &reader),
            ["child completed: Answer"],
            "{stop:?}"
        );
    }
}

/// Live output reports a start, a message that resumes the Subagent and a stop before the
/// transcript has any of the last two.
#[test]
fn a_resumed_run_keeps_every_answer_that_the_transcript_has_before_its_stop() {
    let start = json!({ "Role": "W", "Prompt": "Go" });
    let more = json!({ "Recipient": "child", "Message": "More" });
    for stop in LiveStop::ALL {
        // Whether the first poll finds the first answer.
        for first_answered in [false, true] {
            for second_answered in [false, true] {
                let case = format!(
                    "{stop:?}, first answer polled {first_answered}, answered again {second_answered}"
                );
                let temp = home::Home::empty();
                let reader = temp.reader();
                let (mut adapter, _) = open_session("1.6.4", None, "parent");
                feed_live_tool(
                    &mut adapter,
                    "parent",
                    "call",
                    "invoke_subagent",
                    &start,
                    "",
                );
                feed_live_tool(
                    &mut adapter,
                    "parent",
                    "send",
                    "send_message",
                    &more,
                    "Sent.",
                );
                let _ = drain_events(&mut adapter);
                assert_eq!(stop.feed(&mut adapter, "stop"), [""; 0], "{case}");

                let start_steps = tool_steps("invoke_subagent", &start, &started_output("child"));
                append_steps(&temp, "parent", &start_steps);
                let answer = message_step("child", "First");
                if first_answered {
                    append_steps(&temp, "parent", std::slice::from_ref(&answer));
                }
                let mut events = poll_and_restore(&mut adapter, &reader);

                if !first_answered {
                    append_steps(&temp, "parent", &[answer]);
                }
                append_steps(&temp, "parent", &tool_steps("send_message", &more, "Sent."));
                if second_answered {
                    append_steps(&temp, "parent", &[message_step("child", "Second")]);
                }
                append_steps(&temp, "parent", &stop.steps());
                events.extend(poll_and_restore(&mut adapter, &reader));

                let last = if second_answered {
                    "child completed: Second"
                } else {
                    "child stopped"
                };
                assert_eq!(
                    events,
                    ["child started", "child completed: First", last],
                    "{case}"
                );
                assert_eq!(poll_and_restore(&mut adapter, &reader), [""; 0], "{case}");
                assert_eq!(stop.feed(&mut adapter, "again"), [""; 0], "{case}");
            }
        }
    }
}

/// Steady knows that `child` runs when it is stopped live, but no poll has read yet what `child`
/// answered before that. The stop is shown at once, and each answer replaces it once a poll reads
/// that it came first. How the polls split the transcript changes neither the answers nor the last
/// status.
#[test]
fn a_live_stop_of_a_known_run_keeps_the_answers_from_before_it() {
    let start = json!({ "Role": "W", "Prompt": "Go" });
    let more = json!({ "Recipient": "child", "Message": "More" });
    // The answers to the start and to the message that resumes `child`, if one does, and what
    // the polls report.
    let cases: [(bool, Option<bool>, &[&str]); 6] = [
        (false, None, &[]),
        (true, None, &["child completed: First"]),
        (false, Some(false), &[]),
        (false, Some(true), &["child completed: Second"]),
        (
            true,
            Some(false),
            &["child completed: First", "child stopped"],
        ),
        (
            true,
            Some(true),
            &["child completed: First", "child completed: Second"],
        ),
    ];
    for stop in LiveStop::ALL {
        for (first, second, expected) in cases {
            let mut steps = Vec::new();
            if first {
                steps.push(message_step("child", "First"));
            }
            if let Some(answers) = second {
                steps.extend(tool_steps("send_message", &more, "Sent."));
                if answers {
                    steps.push(message_step("child", "Second"));
                }
            }
            steps.extend(stop.steps());
            steps.push(message_step("child", "Late"));
            // Each bit says whether a poll comes before that step.
            for polls in 0u32..1 << steps.len() {
                let case = format!("{stop:?}, {first}, {second:?}, polls {polls:b}");
                let temp = home::Home::empty();
                let reader = temp.reader();
                let (mut adapter, _) = open_session("1.6.4", None, "parent");
                feed_live_tool(
                    &mut adapter,
                    "parent",
                    "call",
                    "invoke_subagent",
                    &start,
                    "",
                );
                let _ = drain_events(&mut adapter);
                let start_steps = tool_steps("invoke_subagent", &start, &started_output("child"));
                append_steps(&temp, "parent", &start_steps);
                assert_eq!(poll_and_restore(&mut adapter, &reader), ["child started"]);

                if second.is_some() {
                    feed_live_tool(
                        &mut adapter,
                        "parent",
                        "send",
                        "send_message",
                        &more,
                        "Sent.",
                    );
                    let _ = drain_events(&mut adapter);
                }
                assert_eq!(stop.feed(&mut adapter, "stop"), ["child stopped"], "{case}");
                if stop == LiveStop::Interrupt {
                    send_prompt(&mut adapter, "next", "Go on");
                    let _ = drain_events(&mut adapter);
                }

                let mut events = Vec::new();
                for (number, step) in steps.iter().enumerate() {
                    if polls >> number & 1 == 1 {
                        events.extend(poll_and_restore(&mut adapter, &reader));
                    }
                    append_steps(&temp, "parent", std::slice::from_ref(step));
                }
                events.extend(poll_and_restore(&mut adapter, &reader));
                if stop == LiveStop::Interrupt {
                    // No step stands for an interrupt, so a poll between the message and the
                    // second answer shows the stop of the resumed run first.
                    let mut left = events.len();
                    events.retain(|event| {
                        left -= 1;
                        left == 0 || event != "child stopped"
                    });
                }
                assert_eq!(events, expected, "{case}");
                assert_eq!(stop.feed(&mut adapter, "again"), [""; 0], "{case}");
            }
        }
    }
}

/// Sends `text` as a prompt, or as a steer of the running Turn, and returns its request id.
fn send_prompt(adapter: &mut AgyAdapter, id: &str, text: &str) -> Value {
    adapter.handle_command(Command::prompt_text(CommandId::new(id), text));
    drain_writes(adapter)[0]["id"].clone()
}

/// Interrupts the Turn of the prompts with the request ids `prompts`, and returns what came of it.
fn interrupt_prompts(adapter: &mut AgyAdapter, prompts: &[Value]) -> Vec<String> {
    let id = CommandId::new(format!("interrupt-{}", prompts[0]));
    adapter.handle_command(Command::new(id, CommandBody::Interrupt));
    let _ = drain_writes(adapter);
    for prompt in prompts {
        let result = json!({ "stopReason": "cancelled" });
        feed_json(
            adapter,
            &json!({ "jsonrpc": "2.0", "id": prompt, "result": result }),
        );
    }
    lifecycle(&drain_events(adapter))
}

/// The record of a prompt in the parent transcript.
fn prompt_step(text: &str) -> Value {
    let content = format!("<USER_REQUEST>\n{text}\n</USER_REQUEST>");
    json!({ "type": "USER_INPUT", "status": "DONE", "content": content })
}

/// Turn 2 starts or resumes a Subagent before any poll saw the interrupt of Turn 1, and live
/// output leaves that call out. Both Turns have the same prompt.
#[test]
fn an_interrupt_stops_no_run_of_a_later_turn() {
    let start = json!({ "Role": "W", "Prompt": "Go" });
    let more = json!({ "Recipient": "child", "Message": "More" });
    for resumes in [false, true] {
        let case = format!("resumes {resumes}");
        let temp = home::Home::empty();
        let reader = temp.reader();
        let (mut adapter, _) = open_session("1.6.4", None, "parent");
        let start_steps = tool_steps("invoke_subagent", &start, &started_output("child"));
        let first = send_prompt(&mut adapter, "first", "Go on");
        if resumes {
            feed_live_tool(
                &mut adapter,
                "parent",
                "call",
                "invoke_subagent",
                &start,
                "",
            );
            let _ = drain_events(&mut adapter);
            append_steps(&temp, "parent", &[prompt_step("Go on")]);
            append_steps(&temp, "parent", &start_steps);
            append_steps(&temp, "parent", &[message_step("child", "First")]);
            assert_eq!(
                poll_and_restore(&mut adapter, &reader),
                ["child started", "child completed: First"]
            );
        }
        assert_eq!(interrupt_prompts(&mut adapter, &[first]), [""; 0]);
        send_prompt(&mut adapter, "second", "Go on");
        let _ = drain_events(&mut adapter);

        if !resumes {
            append_steps(&temp, "parent", &[prompt_step("Go on")]);
        }
        append_steps(&temp, "parent", &[prompt_step("Go on")]);
        if resumes {
            append_steps(&temp, "parent", &tool_steps("send_message", &more, "Sent."));
        } else {
            append_steps(&temp, "parent", &start_steps);
        }
        // Live text of a later step says that the call won't be reported anymore.
        feed_live_text(&mut adapter, "parent", 20);
        let expected: &[&str] = if resumes { &[] } else { &["child started"] };
        assert_eq!(poll_and_restore(&mut adapter, &reader), expected, "{case}");

        append_steps(&temp, "parent", &[message_step("child", "Second")]);
        assert_eq!(
            poll_and_restore(&mut adapter, &reader),
            ["child completed: Second"],
            "{case}"
        );
    }
}

/// The interrupted Turn's own prompt and a steer of it are no sign of a later Turn.
#[test]
fn a_prompt_of_the_interrupted_turn_leaves_the_interrupt_waiting() {
    let start = json!({ "Role": "W", "Prompt": "Go" });
    let temp = home::Home::empty();
    let reader = temp.reader();
    let (mut adapter, _) = open_session("1.6.4", None, "parent");
    let first = send_prompt(&mut adapter, "first", "Go");
    feed_live_tool(
        &mut adapter,
        "parent",
        "call",
        "invoke_subagent",
        &start,
        "",
    );
    let _ = drain_events(&mut adapter);
    let steer = send_prompt(&mut adapter, "steer", "Also this");
    assert_eq!(interrupt_prompts(&mut adapter, &[first, steer]), [""; 0]);

    append_steps(&temp, "parent", &[prompt_step("Go")]);
    let start_steps = tool_steps("invoke_subagent", &start, &started_output("child"));
    append_steps(&temp, "parent", &start_steps);
    append_steps(&temp, "parent", &[prompt_step("Also this")]);
    append_steps(&temp, "parent", &[message_step("child", "Answer")]);
    assert_eq!(
        poll_and_restore(&mut adapter, &reader),
        ["child started", "child completed: Answer"]
    );
}

/// Live output leaves out the start, so that the interrupt has no call before it in the queue
/// when the interrupted Turn's prompt is read.
#[test]
fn an_interrupt_stops_a_run_of_its_turn_that_live_output_never_reported() {
    let start = json!({ "Role": "W", "Prompt": "Go" });
    // Whether another Turn was interrupted before this one, with no poll in between.
    for is_second in [false, true] {
        let temp = home::Home::empty();
        let reader = temp.reader();
        let (mut adapter, _) = open_session("1.6.4", None, "parent");
        if is_second {
            let earlier = send_prompt(&mut adapter, "earlier", "Wait");
            assert_eq!(interrupt_prompts(&mut adapter, &[earlier]), [""; 0]);
            append_steps(&temp, "parent", &[prompt_step("Wait")]);
        }
        let first = send_prompt(&mut adapter, "first", "Go");
        feed_live_text(&mut adapter, "parent", 20);
        assert_eq!(interrupt_prompts(&mut adapter, &[first]), [""; 0]);

        append_steps(&temp, "parent", &[prompt_step("Go")]);
        let start_steps = tool_steps("invoke_subagent", &start, &started_output("child"));
        append_steps(&temp, "parent", &start_steps);
        assert_eq!(
            poll_and_restore(&mut adapter, &reader),
            ["child started", "child stopped"],
            "second {is_second}"
        );
    }
}

/// Polls a session whose `child` started `nested`, which has answered unless `is_running`.
fn session_with_nested(temp: &home::Home, is_running: bool) -> (AgyAdapter, AgyReader) {
    let start = json!({ "Role": "W", "Prompt": "Go" });
    let reader = temp.reader();
    let (mut adapter, _) = open_session("1.6.4", None, "parent");
    feed_live_tool(
        &mut adapter,
        "parent",
        "call",
        "invoke_subagent",
        &start,
        "",
    );
    let _ = drain_events(&mut adapter);
    let start_steps = tool_steps("invoke_subagent", &start, &started_output("child"));
    append_steps(temp, "parent", &start_steps);
    append_steps(temp, "child", &[message_step("parent", "Go")]);
    let nested_steps = tool_steps("invoke_subagent", &start, &started_output("nested"));
    append_steps(temp, "child", &nested_steps);
    let mut expected = vec!["child started", "nested started"];
    if !is_running {
        append_steps(temp, "child", &[message_step("nested", "Done")]);
        expected.push("nested completed: Done");
    }
    assert_eq!(poll_and_restore(&mut adapter, &reader), expected);
    (adapter, reader)
}

/// A stop of `child` also stops the Subagent it started, which the parent messaged while it ran or
/// after it finished.
#[test]
fn stopping_an_ancestor_stops_a_messaged_nested_subagent_once() {
    #[derive(Debug, Clone, Copy, PartialEq)]
    enum Send {
        PolledBeforeStop,
        ReportedBeforeStop,
        LeftOutByLive,
    }
    let more = json!({ "Recipient": "nested", "Message": "More" });
    let send_steps = tool_steps("send_message", &more, "Sent.");
    let sends = [
        Send::PolledBeforeStop,
        Send::ReportedBeforeStop,
        Send::LeftOutByLive,
    ];
    let cases = sends.into_iter().flat_map(|send| {
        LiveStop::ALL.into_iter().flat_map(move |stop| {
            [LiveStop::KillAll, LiveStop::Interrupt]
                .into_iter()
                .flat_map(move |again| [false, true].map(|running| (send, stop, again, running)))
        })
    });
    for (send, stop, again, is_running) in cases {
        let case = format!("{send:?}, {stop:?}, then {again:?}, running {is_running}");
        let temp = home::Home::empty();
        let (mut adapter, reader) = session_with_nested(&temp, is_running);
        if send != Send::LeftOutByLive {
            feed_live_tool(
                &mut adapter,
                "parent",
                "send",
                "send_message",
                &more,
                "Sent.",
            );
            let _ = drain_events(&mut adapter);
        }
        if send != Send::ReportedBeforeStop {
            append_steps(&temp, "parent", &send_steps);
        }
        if send == Send::PolledBeforeStop {
            assert_eq!(poll_and_restore(&mut adapter, &reader), [""; 0], "{case}");
        }

        // Live output can't say that a run it never reported is stopped.
        let is_unknown = send == Send::LeftOutByLive && !is_running;
        let (told, late): (&[&str], &[&str]) = if is_unknown {
            (&["child stopped"], &["nested stopped"])
        } else {
            (&["nested stopped", "child stopped"], &[])
        };
        assert_eq!(stop.feed(&mut adapter, "stop"), told, "{case}");
        if send == Send::ReportedBeforeStop {
            append_steps(&temp, "parent", &send_steps);
        }
        append_steps(&temp, "parent", &stop.steps());
        feed_live_text(&mut adapter, "parent", 20);
        assert_eq!(poll_and_restore(&mut adapter, &reader), late, "{case}");

        assert_eq!(again.feed(&mut adapter, "again"), [""; 0], "{case}");
        append_steps(&temp, "parent", &again.steps());
        assert_eq!(poll_and_restore(&mut adapter, &reader), [""; 0], "{case}");
    }
}

/// Live output reports the parent's message to `nested`, and in one case also the stop, before a
/// poll has read that `nested` started.
#[test]
fn a_nested_subagent_messaged_before_its_start_was_read_is_stopped_once() {
    let start = json!({ "Role": "W", "Prompt": "Go" });
    let more = json!({ "Recipient": "nested", "Message": "More" });
    let kill_nested = json!({ "Action": "kill", "ConversationIds": ["nested"] });
    // `None` kills only `nested`.
    let stops = LiveStop::ALL.map(Some).into_iter().chain([None]);
    for (stop, stops_first) in stops.flat_map(|stop| [(stop, false), (stop, true)]) {
        let case = format!("{stop:?}, before the start was read {stops_first}");
        let feed_stop = |adapter: &mut AgyAdapter| match stop {
            Some(stop) => stop.feed(adapter, "stop"),
            None => {
                feed_live_tool(
                    adapter,
                    "parent",
                    "stop",
                    "manage_subagents",
                    &kill_nested,
                    "Killed.",
                );
                lifecycle(&drain_events(adapter))
            }
        };
        let temp = home::Home::empty();
        let reader = temp.reader();
        let (mut adapter, _) = open_session("1.6.4", None, "parent");
        for (id, name, input) in [
            ("call", "invoke_subagent", &start),
            ("send", "send_message", &more),
        ] {
            feed_live_tool(&mut adapter, "parent", id, name, input, "");
        }
        let _ = drain_events(&mut adapter);
        if stops_first {
            assert_eq!(feed_stop(&mut adapter), [""; 0], "{case}");
        }
        let start_steps = tool_steps("invoke_subagent", &start, &started_output("child"));
        append_steps(&temp, "parent", &start_steps);
        append_steps(&temp, "child", &[message_step("parent", "Go")]);
        let nested_steps = tool_steps("invoke_subagent", &start, &started_output("nested"));
        append_steps(&temp, "child", &nested_steps);
        assert_eq!(
            poll_and_restore(&mut adapter, &reader),
            ["child started", "nested started"],
            "{case}"
        );

        let (stopped, left): (&[&str], &[&str]) = if stop.is_some() {
            (&["nested stopped", "child stopped"], &[])
        } else {
            (&["nested stopped"], &["child stopped"])
        };
        if !stops_first {
            assert_eq!(feed_stop(&mut adapter), stopped, "{case}");
        }
        append_steps(&temp, "parent", &tool_steps("send_message", &more, "Sent."));
        let stop_steps = match stop {
            Some(stop) => stop.steps(),
            None => tool_steps("manage_subagents", &kill_nested, "Killed."),
        };
        append_steps(&temp, "parent", &stop_steps);
        let late: &[&str] = if stops_first { stopped } else { &[] };
        assert_eq!(poll_and_restore(&mut adapter, &reader), late, "{case}");
        assert_eq!(
            LiveStop::KillAll.feed(&mut adapter, "again"),
            left,
            "{case}"
        );
    }
}

/// After an interrupt, `parent` resumes `child` and `child` resumes `nested` (clearing its cut-off
/// state so a later root `send_message` works again), which ends `nested`'s earlier run once and
/// keeps its new answer and descendants.
#[test]
fn a_nested_subagent_that_the_parent_resumes_after_an_interrupt_keeps_its_answer() {
    let more_child = json!({ "Recipient": "child", "Message": "More" });
    let send_child = tool_steps("send_message", &more_child, "Sent.");
    let more = json!({ "Recipient": "nested", "Message": "More" });
    let send_steps = tool_steps("send_message", &more, "Sent.");
    // Polls know that `nested` runs when it is interrupted, or only the transcript says so later.
    for (is_known, child_answered, same_poll, is_live) in all_cases() {
        for answers in [false, true] {
            let case = format!(
                "known {is_known}, child answered {child_answered}, same poll {same_poll}, \
                 live {is_live}, answers {answers}"
            );
            let temp = home::Home::empty();
            let (mut adapter, reader) = if is_known {
                session_with_nested(&temp, true)
            } else {
                session_with_nested_stopped_first(&temp, &more)
            };
            if child_answered {
                append_steps(&temp, "parent", &[message_step("child", "Bye")]);
                assert_eq!(
                    poll_and_restore(&mut adapter, &reader),
                    ["child completed: Bye"],
                    "{case}"
                );
            }
            let stopped: &[&str] = if child_answered {
                &["nested stopped"]
            } else {
                &["nested stopped", "child stopped"]
            };
            let mut late = stopped;
            if is_known {
                let told = LiveStop::Interrupt.feed(&mut adapter, "stop");
                assert_eq!(told, stopped, "{case}");
                late = &[];
            } else {
                append_steps(&temp, "parent", &send_steps);
            }
            send_prompt(&mut adapter, "next", "Go on");
            let _ = drain_events(&mut adapter);
            append_steps(&temp, "parent", &LiveStop::Interrupt.steps());
            if !same_poll {
                assert_eq!(poll_and_restore(&mut adapter, &reader), late, "{case}");
                late = &[];
            }

            // `parent` resumes `child` and `child` resumes `nested`, which starts one of its own.
            if is_live {
                feed_live_tool(
                    &mut adapter,
                    "parent",
                    "resume-child",
                    "send_message",
                    &more_child,
                    "Sent.",
                );
                let _ = drain_events(&mut adapter);
            } else {
                feed_live_text(&mut adapter, "parent", 40);
            }
            append_steps(&temp, "parent", &send_child);
            append_steps(&temp, "child", &send_steps);
            assert_eq!(poll_and_restore(&mut adapter, &reader), late, "{case}");
            // Once `child` has messaged `nested`, a root `send_message` reaches `nested` again.
            if is_live {
                feed_live_tool(
                    &mut adapter,
                    "parent",
                    "again",
                    "send_message",
                    &more,
                    "Sent.",
                );
                let _ = drain_events(&mut adapter);
            } else {
                feed_live_text(&mut adapter, "parent", 60);
            }
            append_steps(&temp, "parent", &send_steps);
            assert_eq!(poll_and_restore(&mut adapter, &reader), [""; 0], "{case}");
            let start = json!({ "Role": "W", "Prompt": "Go" });
            let start_steps = tool_steps("invoke_subagent", &start, &started_output("deepest"));
            append_steps(&temp, "nested", &start_steps);
            assert_eq!(
                poll_and_restore(&mut adapter, &reader),
                ["deepest started"],
                "{case}"
            );

            if !answers {
                assert_eq!(
                    LiveStop::KillAll.feed(&mut adapter, "kill"),
                    ["deepest stopped", "nested stopped", "child stopped"],
                    "{case}"
                );
                append_steps(&temp, "parent", &LiveStop::KillAll.steps());
                // `nested` had started it before the stop.
                let late_steps = tool_steps("invoke_subagent", &start, &started_output("late"));
                append_steps(&temp, "nested", &late_steps);
                assert_eq!(
                    poll_and_restore(&mut adapter, &reader),
                    ["late started", "late stopped"],
                    "{case}"
                );
                continue;
            }
            append_steps(&temp, "child", &[message_step("nested", "New")]);
            assert_eq!(
                poll_and_restore(&mut adapter, &reader),
                ["nested completed: New"],
                "{case}"
            );
            append_steps(&temp, "nested", &[message_step("deepest", "Deep")]);
            assert_eq!(
                poll_and_restore(&mut adapter, &reader),
                ["deepest completed: Deep"],
                "{case}"
            );
        }
    }
}

/// A session whose `child` started `nested`, which answered `answers`. The transcripts say so, but
/// no poll has read them.
fn session_with_unread_start(temp: &home::Home, answers: &[&str]) -> (AgyAdapter, AgyReader) {
    let start = json!({ "Role": "W", "Prompt": "Go" });
    let (mut adapter, _) = open_session("1.6.4", None, "parent");
    feed_live_tool(
        &mut adapter,
        "parent",
        "call",
        "invoke_subagent",
        &start,
        "",
    );
    let _ = drain_events(&mut adapter);
    let start_steps = tool_steps("invoke_subagent", &start, &started_output("child"));
    append_steps(temp, "parent", &start_steps);
    append_steps(temp, "child", &[message_step("parent", "Go")]);
    let nested_steps = tool_steps("invoke_subagent", &start, &started_output("nested"));
    append_steps(temp, "child", &nested_steps);
    for answer in answers {
        append_steps(temp, "child", &[message_step("nested", answer)]);
    }
    (adapter, temp.reader())
}

/// Like [`session_with_unread_start`], and then the parent messaged `nested`. Live output reports
/// that only if `is_live`.
fn session_with_unread_message(
    temp: &home::Home,
    answers: &[&str],
    is_live: bool,
) -> (AgyAdapter, AgyReader) {
    let (mut adapter, reader) = session_with_unread_start(temp, answers);
    if is_live {
        message_from_parent(&mut adapter, temp, "nested");
    } else {
        let more = json!({ "Recipient": "nested", "Message": "More" });
        append_steps(temp, "parent", &tool_steps("send_message", &more, "Sent."));
        // Live text of a later step says that the message won't be reported anymore.
        feed_live_text(&mut adapter, "parent", 4);
    }
    (adapter, reader)
}

/// Stops everything once more, which must have nothing left to stop.
fn assert_nothing_runs(
    adapter: &mut AgyAdapter,
    reader: &AgyReader,
    temp: &home::Home,
    case: &str,
) {
    static NEXT_CALL: AtomicUsize = AtomicUsize::new(0);
    let n = NEXT_CALL.fetch_add(1, Ordering::Relaxed);
    let call_id = format!("again-{n}");
    feed_live_tool(
        adapter,
        "parent",
        &call_id,
        "manage_subagents",
        &LiveStop::KillAll.args(),
        "Killed.",
    );
    let events = drain_events(adapter);
    assert!(
        events.iter().any(|event| matches!(
            &event.kind,
            EventKind::ToolCallFinished {
                call_id: finished,
                status: ToolCallStatus::Completed,
                ..
            } if finished.as_str() == call_id
        )),
        "live kill_all {call_id} did not finish in {events:?}: {case}"
    );
    assert_eq!(lifecycle(&events), [""; 0], "{case}");
    append_steps(temp, "parent", &LiveStop::KillAll.steps());
    assert_eq!(poll_and_restore(adapter, reader), [""; 0], "{case}");
}

#[test]
#[should_panic(expected = "child stopped")]
fn assert_nothing_runs_catches_a_running_subagent_on_a_second_call() {
    let start = json!({ "Role": "W", "Prompt": "Go" });
    let temp = home::Home::empty();
    let reader = temp.reader();
    let (mut adapter, _) = open_session("1.6.4", None, "parent");
    assert_nothing_runs(&mut adapter, &reader, &temp, "first");

    feed_live_tool(
        &mut adapter,
        "parent",
        "call",
        "invoke_subagent",
        &start,
        "",
    );
    let _ = drain_events(&mut adapter);
    append_steps(
        &temp,
        "parent",
        &tool_steps("invoke_subagent", &start, &started_output("child")),
    );
    assert_eq!(poll_and_restore(&mut adapter, &reader), ["child started"]);

    assert_nothing_runs(&mut adapter, &reader, &temp, "second");
}

/// One poll reads that `nested` started and answered, and that the parent then messaged it.
#[test]
fn a_nested_subagent_messaged_in_the_poll_that_reads_its_start_is_stopped_once() {
    for (stop, is_live) in LiveStop::ALL
        .into_iter()
        .flat_map(|stop| [(stop, false), (stop, true)])
    {
        let case = format!("{stop:?}, live {is_live}");
        let temp = home::Home::empty();
        let (mut adapter, reader) = session_with_unread_message(&temp, &["Done"], is_live);
        assert_eq!(
            poll_and_restore(&mut adapter, &reader),
            ["child started", "nested started", "nested completed: Done"],
            "{case}"
        );
        assert_eq!(
            stop.feed(&mut adapter, "stop"),
            ["nested stopped", "child stopped"],
            "{case}"
        );
        append_steps(&temp, "parent", &stop.steps());
        assert_eq!(poll_and_restore(&mut adapter, &reader), [""; 0], "{case}");
        assert_nothing_runs(&mut adapter, &reader, &temp, &case);
    }
}

/// `nested` hasn't answered, has answered only before the message, or has answered the message too
/// when a stop comes. Only in the last case is there no run of it left to stop. The first poll
/// comes before the stop, or already knows of it from live output, the parent transcript or both.
#[test]
fn a_stop_after_a_message_read_with_the_start_ends_only_an_unanswered_run() {
    #[derive(Debug, Clone, Copy, PartialEq)]
    enum Known {
        Nowhere,
        Live,
        Transcript,
        Both,
    }
    let all_known = [Known::Nowhere, Known::Live, Known::Transcript, Known::Both];
    let all_answers: [&[&str]; 3] = [&[], &["Done"], &["Done", "New"]];
    let cases = LiveStop::ALL.into_iter().flat_map(|stop| {
        all_known.into_iter().flat_map(move |known| {
            all_answers.into_iter().flat_map(move |answers| {
                [false, true].map(|is_live| (stop, known, answers, is_live))
            })
        })
    });
    for (stop, known, answers, is_live) in cases {
        // An interrupt is not a call that live output could leave out.
        if stop == LiveStop::Interrupt && known == Known::Transcript {
            continue;
        }
        let case = format!("{stop:?}, known {known:?}, answers {answers:?}, live {is_live}");
        let temp = home::Home::empty();
        let (mut adapter, reader) = session_with_unread_message(&temp, answers, is_live);
        let mut events = Vec::new();
        if known == Known::Nowhere {
            events.extend(poll_and_restore(&mut adapter, &reader));
        }
        if known != Known::Transcript {
            events.extend(stop.feed(&mut adapter, "stop"));
        }
        if known == Known::Live {
            events.extend(poll_and_restore(&mut adapter, &reader));
        }
        append_steps(&temp, "parent", &stop.steps());
        feed_live_text(&mut adapter, "parent", 20);
        events.extend(poll_and_restore(&mut adapter, &reader));

        let mut expected = vec!["child started".to_owned(), "nested started".to_owned()];
        expected.extend(answers.iter().map(|it| format!("nested completed: {it}")));
        if answers.len() < 2 {
            expected.push("nested stopped".to_owned());
        }
        expected.push("child stopped".to_owned());
        assert_eq!(events, expected, "{case}");
        assert_nothing_runs(&mut adapter, &reader, &temp, &case);
    }
}

/// `nested` answers twice before the parent's last message, as another message from the parent or
/// from `child` resumed it in between. One poll reads all of it.
#[test]
fn a_nested_subagent_resumed_twice_before_its_start_was_read_is_stopped_once() {
    let more = json!({ "Recipient": "nested", "Message": "More" });
    for by_child in [false, true] {
        let case = format!("by child {by_child}");
        let temp = home::Home::empty();
        let (mut adapter, reader) = session_with_unread_message(&temp, &["Done"], true);
        let by = if by_child { "child" } else { "parent" };
        append_steps(&temp, by, &tool_steps("send_message", &more, "Sent."));
        if !by_child {
            feed_live_tool(&mut adapter, by, "second", "send_message", &more, "Sent.");
            let _ = drain_events(&mut adapter);
        }
        append_steps(&temp, "child", &[message_step("nested", "New")]);
        assert_eq!(
            poll_and_restore(&mut adapter, &reader),
            [
                "child started",
                "nested started",
                "nested completed: Done",
                "nested completed: New"
            ],
            "{case}"
        );
        assert_eq!(
            LiveStop::Kill.feed(&mut adapter, "stop"),
            ["nested stopped", "child stopped"],
            "{case}"
        );
    }
}

/// One poll reads all that `child` and the parent did with `nested`, so only the number of answers,
/// and who was stopped, tell whether the last stop came after the last answer.
#[test]
fn a_poll_that_reads_a_messaged_nested_subagents_whole_life_ends_it_as_its_last_run_did() {
    struct Life<'a> {
        /// The first answers of `nested`.
        answers: &'a [&'a str],
        /// What `child`'s transcript has after them.
        by_child: &'a [Value],
        /// Whether the parent resumes `child` after the stop.
        resumes_child: bool,
        ended: &'a [&'a str],
    }
    let more = |id| json!({ "Recipient": id, "Message": "More" });
    let kill_nested = json!({ "Action": "kill", "ConversationIds": ["nested"] });
    let send = |id| tool_steps("send_message", &more(id), "Sent.");
    let kill_by_child = tool_steps("manage_subagents", &kill_nested, "Killed.");
    let new = message_step("nested", "New");
    for stop in LiveStop::ALL {
        let resumed = [&send("nested")[..], std::slice::from_ref(&new)].concat();
        let killed = [&kill_by_child[..], std::slice::from_ref(&new)].concat();
        let answered_twice = [&send("nested")[..], &[new.clone(), new.clone()]].concat();
        let answered_first = [std::slice::from_ref(&new), &send("nested")].concat();
        let cases = [
            // The message from `child` came while `nested` still ran, so it began no other run.
            Life {
                answers: &[],
                by_child: &answered_twice,
                resumes_child: false,
                ended: &[
                    "nested completed: New",
                    "nested completed: New",
                    "child stopped",
                ],
            },
            Life {
                answers: &["Done"],
                by_child: &answered_first,
                resumes_child: false,
                ended: &[
                    "nested completed: Done",
                    "nested completed: New",
                    "nested stopped",
                    "child stopped",
                ],
            },
            Life {
                answers: &[],
                by_child: &killed,
                resumes_child: false,
                ended: &["nested stopped", "child stopped"],
            },
            Life {
                answers: &["Done"],
                by_child: &resumed,
                resumes_child: false,
                ended: &[
                    "nested completed: Done",
                    "nested completed: New",
                    "nested stopped",
                    "child stopped",
                ],
            },
            Life {
                answers: &["Done"],
                by_child: &resumed,
                resumes_child: true,
                ended: &[
                    "nested completed: Done",
                    "nested completed: New",
                    "child stopped",
                ],
            },
        ];
        for life in cases {
            let Life {
                answers,
                by_child,
                resumes_child,
                ended,
            } = life;
            let case = format!("{stop:?}, {answers:?}, resumes child {resumes_child}, {ended:?}");
            let temp = home::Home::empty();
            let (mut adapter, reader) = session_with_unread_message(&temp, answers, true);
            append_steps(&temp, "child", by_child);
            assert_eq!(stop.feed(&mut adapter, "stop"), [""; 0], "{case}");
            if resumes_child {
                send_prompt(&mut adapter, "next", "Go on");
            }
            append_steps(&temp, "parent", &stop.steps());
            if resumes_child {
                message_from_parent(&mut adapter, &temp, "child");
            }
            let expected = [&["child started", "nested started"], ended].concat();
            assert_eq!(poll_and_restore(&mut adapter, &reader), expected, "{case}");
            let left: &[&str] = if resumes_child {
                &["child stopped"]
            } else {
                &[]
            };
            assert_eq!(
                LiveStop::KillAll.feed(&mut adapter, "again"),
                left,
                "{case}"
            );
        }
    }
}

/// The parent kills `nested` itself. One poll reads that, the message before it and every start.
#[test]
fn a_stop_of_a_messaged_nested_subagent_read_with_its_start_ends_what_it_started() {
    let start = json!({ "Role": "W", "Prompt": "Go" });
    let kill = json!({ "Action": "kill", "ConversationIds": ["nested"] });
    let temp = home::Home::empty();
    let (mut adapter, reader) = session_with_unread_message(&temp, &["Done"], true);
    let deep_steps = tool_steps("invoke_subagent", &start, &started_output("deep"));
    append_steps(&temp, "nested", &deep_steps);
    let name = "manage_subagents";
    feed_live_tool(&mut adapter, "parent", "kill", name, &kill, "Killed.");
    append_steps(&temp, "parent", &tool_steps(name, &kill, "Killed."));
    assert_eq!(lifecycle(&drain_events(&mut adapter)), [""; 0]);
    assert_eq!(
        poll_and_restore(&mut adapter, &reader),
        [
            "child started",
            "nested started",
            "deep started",
            "deep stopped",
            "nested completed: Done",
            "nested stopped"
        ]
    );
    assert_eq!(
        LiveStop::KillAll.feed(&mut adapter, "again"),
        ["child stopped"]
    );
}

/// `child` also messaged `nested`, which can only be from before the parent killed `nested` itself.
/// One poll reads the kill and that message, and in some cases also every start.
#[test]
fn a_message_from_before_a_direct_kill_of_a_nested_subagent_resumes_nothing() {
    let start = json!({ "Role": "W", "Prompt": "Go" });
    let more = json!({ "Recipient": "nested", "Message": "More" });
    let kill = json!({ "Action": "kill", "ConversationIds": ["nested"] });
    // The answers of `nested` before and after the message from `child`.
    let all_answers: [(&[&str], &[&str]); 4] = [
        (&[], &[]),
        (&[], &["Done"]),
        (&["Done"], &[]),
        (&["Done"], &["Mid"]),
    ];
    let cases = all_answers.into_iter().flat_map(|answers| {
        [(false, false), (false, true), (true, false), (true, true)]
            .map(|(is_known, has_deep)| (answers, is_known, has_deep))
    });
    for ((before, after), is_known, has_deep) in cases {
        let case = format!("{before:?}, {after:?}, known {is_known}, deep {has_deep}");
        let temp = home::Home::empty();
        let mut expected = Vec::new();
        let (mut adapter, reader) = if is_known {
            let known = session_with_nested(&temp, before.is_empty());
            let (mut adapter, reader) = known;
            message_from_parent(&mut adapter, &temp, "nested");
            (adapter, reader)
        } else {
            expected.extend(["child started".to_owned(), "nested started".to_owned()]);
            session_with_unread_message(&temp, before, true)
        };
        append_steps(&temp, "child", &tool_steps("send_message", &more, "Sent."));
        for answer in after {
            append_steps(&temp, "child", &[message_step("nested", answer)]);
        }
        if has_deep {
            let deep_steps = tool_steps("invoke_subagent", &start, &started_output("deep"));
            append_steps(&temp, "nested", &deep_steps);
            expected.extend(["deep started".to_owned(), "deep stopped".to_owned()]);
        }
        let name = "manage_subagents";
        feed_live_tool(&mut adapter, "parent", "kill", name, &kill, "Killed.");
        append_steps(&temp, "parent", &tool_steps(name, &kill, "Killed."));
        let told = lifecycle(&drain_events(&mut adapter));

        let unread = if is_known {
            after.to_vec()
        } else {
            [before, after].concat()
        };
        expected.extend(unread.iter().map(|it| format!("nested completed: {it}")));
        // Live output already told of the stop of a run that it knew of; if an earlier answer is
        // emitted now, `Stopped` follows again for the unanswered run that the kill ended.
        let stopped: &[&str] = if is_known { &["nested stopped"] } else { &[] };
        assert_eq!(told, stopped, "{case}");
        if !is_known || !after.is_empty() {
            expected.push("nested stopped".to_owned());
        }
        assert_eq!(poll_and_restore(&mut adapter, &reader), expected, "{case}");
        assert_eq!(
            LiveStop::KillAll.feed(&mut adapter, "again"),
            ["child stopped"],
            "{case}"
        );
    }
}

/// The same for a kill of `nested`, after both it and the parent messaged `deep`, which it started.
#[test]
fn a_message_from_before_a_kill_of_its_sender_resumes_nothing() {
    let start = json!({ "Role": "W", "Prompt": "Go" });
    let more = json!({ "Recipient": "deep", "Message": "More" });
    let kill = json!({ "Action": "kill", "ConversationIds": ["nested"] });
    let name = "manage_subagents";
    let temp = home::Home::empty();
    let (mut adapter, reader) = session_with_unread_message(&temp, &[], true);
    let deep_steps = tool_steps("invoke_subagent", &start, &started_output("deep"));
    append_steps(&temp, "nested", &deep_steps);
    message_from_parent(&mut adapter, &temp, "deep");
    append_steps(&temp, "nested", &tool_steps("send_message", &more, "Sent."));
    feed_live_tool(&mut adapter, "parent", "kill", name, &kill, "Killed.");
    append_steps(&temp, "parent", &tool_steps(name, &kill, "Killed."));
    assert_eq!(lifecycle(&drain_events(&mut adapter)), [""; 0]);
    assert_eq!(
        poll_and_restore(&mut adapter, &reader),
        [
            "child started",
            "nested started",
            "deep started",
            "deep stopped",
            "nested stopped"
        ]
    );
    assert_eq!(
        LiveStop::KillAll.feed(&mut adapter, "again"),
        ["child stopped"]
    );
}

/// Live `kill ["nested"]` puts a known running `nested` only in `stopped_nested` when the parent
/// did not message `nested` live. A pre-kill `send_message("nested")` from `child` must keep
/// `nested` stopped so `deep` (and any late-polled child of `nested`) is reported stopped.
#[test]
fn a_live_direct_kill_stops_descendants_without_a_live_parent_message() {
    let start = json!({ "Role": "W", "Prompt": "Go" });
    let more = json!({ "Recipient": "nested", "Message": "More" });
    let kill = json!({ "Action": "kill", "ConversationIds": ["nested"] });
    let name = "manage_subagents";
    for (parent_messaged, kill_in_transcript, after) in [false, true]
        .into_iter()
        .flat_map(|pm| [false, true].map(move |kt| (pm, kt)))
        .flat_map(|(pm, kt)| [&[][..], &["Done"][..]].map(move |after| (pm, kt, after)))
    {
        let case = format!(
            "parent_messaged {parent_messaged}, kill_in_transcript {kill_in_transcript}, \
             after {after:?}"
        );
        let temp = home::Home::empty();
        let (mut adapter, reader) = session_with_nested(&temp, true);
        if parent_messaged {
            // Left out by live output: only the parent transcript has it.
            append_steps(&temp, "parent", &tool_steps("send_message", &more, "Sent."));
        }
        append_steps(&temp, "child", &tool_steps("send_message", &more, "Sent."));
        for answer in after {
            append_steps(&temp, "child", &[message_step("nested", answer)]);
        }
        let deep_steps = tool_steps("invoke_subagent", &start, &started_output("deep"));
        append_steps(&temp, "nested", &deep_steps);

        feed_live_tool(&mut adapter, "parent", "kill", name, &kill, "Killed.");
        assert_eq!(
            lifecycle(&drain_events(&mut adapter)),
            ["nested stopped"],
            "{case}"
        );
        if kill_in_transcript {
            append_steps(&temp, "parent", &tool_steps(name, &kill, "Killed."));
        }
        if parent_messaged {
            // Advance live text past the left-out `send_message` so `poll` does not wait for it.
            feed_live_text(&mut adapter, "parent", 4);
        }

        let mut expected = vec!["deep started".to_owned(), "deep stopped".to_owned()];
        expected.extend(after.iter().map(|it| format!("nested completed: {it}")));
        let re_emits_stop = parent_messaged && !after.is_empty();
        if re_emits_stop && kill_in_transcript {
            expected.push("nested stopped".to_owned());
        }
        assert_eq!(poll_and_restore(&mut adapter, &reader), expected, "{case}");

        if !kill_in_transcript {
            append_steps(&temp, "parent", &tool_steps(name, &kill, "Killed."));
            let late_stop: &[&str] = if re_emits_stop {
                &["nested stopped"]
            } else {
                &[]
            };
            assert_eq!(poll_and_restore(&mut adapter, &reader), late_stop, "{case}");
        }
        let late_steps = tool_steps("invoke_subagent", &start, &started_output("late"));
        append_steps(&temp, "nested", &late_steps);
        assert_eq!(
            poll_and_restore(&mut adapter, &reader),
            ["late started", "late stopped"],
            "{case}"
        );
        assert_eq!(
            LiveStop::KillAll.feed(&mut adapter, "again"),
            ["child stopped"],
            "{case}"
        );
    }
}

/// `child` started `nested`, messaged it, and completed `"Bye"` before the parent messaged
/// `nested` and stopped via `kill ["child"]`, `kill_all`, or an interrupt. `child`'s earlier
/// message must not drop `nested stopped`, leak `nested`, or drop a running `deep`'s stop.
#[test]
fn a_message_from_before_a_stop_after_the_sender_completed_resumes_nothing() {
    let start = json!({ "Role": "W", "Prompt": "Go" });
    let more = json!({ "Recipient": "nested", "Message": "More" });
    let all_answers: [(&[&str], &[&str]); 4] = [
        (&[], &[]),
        (&[], &["Done"]),
        (&["Done"], &[]),
        (&["Done"], &["Mid"]),
    ];
    let cases = LiveStop::ALL.into_iter().flat_map(|stop| {
        all_answers.into_iter().flat_map(move |answers| {
            [(false, false), (false, true), (true, false), (true, true)]
                .map(move |(is_known, has_deep)| (stop, answers, is_known, has_deep))
        })
    });
    for (stop, (before, after), is_known, has_deep) in cases {
        let case = format!("{stop:?}, {before:?}, {after:?}, known {is_known}, deep {has_deep}");
        let temp = home::Home::empty();
        let mut expected = Vec::new();
        let (mut adapter, reader) = if is_known {
            let (mut adapter, reader) = session_with_nested(&temp, before.is_empty());
            append_steps(&temp, "parent", &[message_step("child", "Bye")]);
            assert_eq!(
                poll_and_restore(&mut adapter, &reader),
                ["child completed: Bye"],
                "{case}"
            );
            message_from_parent(&mut adapter, &temp, "nested");
            (adapter, reader)
        } else {
            expected.extend(["child started".to_owned(), "nested started".to_owned()]);
            let (mut adapter, reader) = session_with_unread_start(&temp, before);
            append_steps(&temp, "parent", &[message_step("child", "Bye")]);
            message_from_parent(&mut adapter, &temp, "nested");
            (adapter, reader)
        };
        append_steps(&temp, "child", &tool_steps("send_message", &more, "Sent."));
        for answer in after {
            append_steps(&temp, "child", &[message_step("nested", answer)]);
        }
        if has_deep {
            let deep_steps = tool_steps("invoke_subagent", &start, &started_output("deep"));
            append_steps(&temp, "nested", &deep_steps);
            expected.extend(["deep started".to_owned(), "deep stopped".to_owned()]);
        }
        let told = stop.feed(&mut adapter, "stop");
        append_steps(&temp, "parent", &stop.steps());

        let unread = if is_known {
            after.to_vec()
        } else {
            [before, after].concat()
        };
        expected.extend(unread.iter().map(|it| format!("nested completed: {it}")));
        let live_stopped: &[&str] = if is_known { &["nested stopped"] } else { &[] };
        assert_eq!(told, live_stopped, "{case}");
        if !is_known {
            expected.extend([
                "child completed: Bye".to_owned(),
                "nested stopped".to_owned(),
            ]);
        } else if !after.is_empty() {
            expected.push("nested stopped".to_owned());
        }
        assert_eq!(poll_and_restore(&mut adapter, &reader), expected, "{case}");
        assert_nothing_runs(&mut adapter, &reader, &temp, &case);
    }
}

/// One poll reads a stop (`kill ["nested"]`, `kill_all`, or an interrupt) after `nested`
/// completed `"Done"` (and for whole-session stops, `child` also completed `"Bye"`), having
/// started and messaged `deep` while `deep` started `deeper` and the parent messaged `deep`.
#[test]
fn a_message_from_before_a_stop_of_a_completed_nested_sender_resumes_nothing() {
    #[derive(Debug, Clone, Copy)]
    enum DeepStop {
        KillNested,
        KillAll,
        Interrupt,
    }
    let start = json!({ "Role": "W", "Prompt": "Go" });
    let more = json!({ "Recipient": "deep", "Message": "More" });
    let kill_nested = json!({ "Action": "kill", "ConversationIds": ["nested"] });
    let all_answers: [(&[&str], &[&str]); 4] = [
        (&[], &[]),
        (&[], &["First"]),
        (&["First"], &[]),
        (&["First"], &["Second"]),
    ];
    for stop in [DeepStop::KillNested, DeepStop::KillAll, DeepStop::Interrupt] {
        for (before, after) in all_answers {
            let case = format!("{stop:?}, {before:?}, {after:?}");
            let temp = home::Home::empty();
            let (mut adapter, reader) = session_with_unread_start(&temp, &["Done"]);
            let deep_steps = tool_steps("invoke_subagent", &start, &started_output("deep"));
            append_steps(&temp, "nested", &deep_steps);
            for answer in before {
                append_steps(&temp, "nested", &[message_step("deep", answer)]);
            }
            append_steps(&temp, "nested", &tool_steps("send_message", &more, "Sent."));
            for answer in after {
                append_steps(&temp, "nested", &[message_step("deep", answer)]);
            }
            let deeper_steps = tool_steps("invoke_subagent", &start, &started_output("deeper"));
            append_steps(&temp, "deep", &deeper_steps);

            let child_completed = !matches!(stop, DeepStop::KillNested);
            if child_completed {
                append_steps(&temp, "parent", &[message_step("child", "Bye")]);
            }
            message_from_parent(&mut adapter, &temp, "deep");
            match stop {
                DeepStop::KillNested => {
                    feed_live_tool(
                        &mut adapter,
                        "parent",
                        "kill",
                        "manage_subagents",
                        &kill_nested,
                        "Killed.",
                    );
                    assert_eq!(lifecycle(&drain_events(&mut adapter)), [""; 0], "{case}");
                    append_steps(
                        &temp,
                        "parent",
                        &tool_steps("manage_subagents", &kill_nested, "Killed."),
                    );
                }
                DeepStop::KillAll => {
                    assert_eq!(
                        LiveStop::KillAll.feed(&mut adapter, "stop"),
                        [""; 0],
                        "{case}"
                    );
                    append_steps(&temp, "parent", &LiveStop::KillAll.steps());
                }
                DeepStop::Interrupt => {
                    assert_eq!(
                        LiveStop::Interrupt.feed(&mut adapter, "stop"),
                        [""; 0],
                        "{case}"
                    );
                    append_steps(&temp, "parent", &LiveStop::Interrupt.steps());
                }
            }

            let mut expected = vec![
                "child started".to_owned(),
                "nested started".to_owned(),
                "deep started".to_owned(),
                "deeper started".to_owned(),
                "deeper stopped".to_owned(),
            ];
            for answer in [before, after].concat() {
                expected.push(format!("deep completed: {answer}"));
            }
            expected.push("nested completed: Done".to_owned());
            if child_completed {
                expected.push("child completed: Bye".to_owned());
            }
            expected.push("deep stopped".to_owned());
            assert_eq!(poll_and_restore(&mut adapter, &reader), expected, "{case}");

            let left: &[&str] = if child_completed {
                &[]
            } else {
                &["child stopped"]
            };
            assert_eq!(
                LiveStop::KillAll.feed(&mut adapter, "again"),
                left,
                "{case}"
            );
            append_steps(&temp, "parent", &LiveStop::KillAll.steps());
            assert_eq!(poll_and_restore(&mut adapter, &reader), [""; 0], "{case}");
        }
    }
}

/// A Subagent started after an interrupt in the same poll can resume its own children without
/// being mistaken for a pre-interrupt sender.
#[test]
fn a_subagent_started_after_an_interrupt_in_the_same_poll_can_resume_its_children() {
    let start = json!({ "Role": "W", "Prompt": "Go" });
    let start2 = json!({ "Role": "W", "Prompt": "Go again" });
    let more_nested = json!({ "Recipient": "nested2", "Message": "More" });
    let more_deep = json!({ "Recipient": "deep2", "Message": "More" });
    let temp = home::Home::empty();
    let (mut adapter, reader) = session_with_unread_start(&temp, &[]);

    assert_eq!(LiveStop::Interrupt.feed(&mut adapter, "stop"), [""; 0]);
    send_prompt(&mut adapter, "next", "Go on");
    let _ = drain_events(&mut adapter);
    append_steps(&temp, "parent", &LiveStop::Interrupt.steps());

    feed_live_tool(
        &mut adapter,
        "parent",
        "call2",
        "invoke_subagent",
        &start2,
        "",
    );
    let _ = drain_events(&mut adapter);
    append_steps(
        &temp,
        "parent",
        &tool_steps("invoke_subagent", &start2, &started_output("child2")),
    );
    append_steps(
        &temp,
        "child2",
        &tool_steps("invoke_subagent", &start, &started_output("nested2")),
    );
    append_steps(&temp, "child2", &[message_step("nested2", "Done")]);
    append_steps(
        &temp,
        "child2",
        &tool_steps("send_message", &more_nested, "Sent."),
    );
    append_steps(
        &temp,
        "nested2",
        &tool_steps("invoke_subagent", &start, &started_output("deep2")),
    );
    append_steps(&temp, "nested2", &[message_step("deep2", "Done")]);
    append_steps(
        &temp,
        "nested2",
        &tool_steps("send_message", &more_deep, "Sent."),
    );

    assert_eq!(
        poll_and_restore(&mut adapter, &reader),
        [
            "child started",
            "child2 started",
            "nested started",
            "nested2 started",
            "deep2 started",
            "nested stopped",
            "deep2 completed: Done",
            "nested2 completed: Done",
            "child stopped",
        ]
    );
    assert_eq!(
        LiveStop::KillAll.feed(&mut adapter, "again"),
        ["deep2 stopped", "nested2 stopped", "child2 stopped"]
    );
    append_steps(&temp, "parent", &LiveStop::KillAll.steps());
    assert_eq!(poll_and_restore(&mut adapter, &reader), [""; 0]);
}

/// A Subagent started by a Subagent that was resumed after an interrupt in the same poll can
/// resume its own children without being mistaken for a pre-interrupt sender, whether the parent
/// resumed `child` (in the transcript or still unread in live output) or `child` resumed `nested`.
#[test]
fn a_subagent_started_by_a_resumed_subagent_after_an_interrupt_can_resume_its_children() {
    #[derive(Debug, Clone, Copy)]
    enum ResumePath {
        ParentResumesChild { in_transcript: bool },
        ChildResumesNested { in_transcript: bool },
    }
    let start = json!({ "Role": "W", "Prompt": "Go" });
    for path in [
        ResumePath::ParentResumesChild {
            in_transcript: true,
        },
        ResumePath::ParentResumesChild {
            in_transcript: false,
        },
        ResumePath::ChildResumesNested {
            in_transcript: true,
        },
        ResumePath::ChildResumesNested {
            in_transcript: false,
        },
    ] {
        let case = format!("{path:?}");
        let temp = home::Home::empty();
        let (mut adapter, reader, stopped_on_interrupt, resumed_root, chain) = match path {
            ResumePath::ParentResumesChild { .. } => {
                let reader = temp.reader();
                let (mut adapter, _) = open_session("1.6.4", None, "parent");
                feed_live_tool(
                    &mut adapter,
                    "parent",
                    "call",
                    "invoke_subagent",
                    &start,
                    "",
                );
                let _ = drain_events(&mut adapter);
                append_steps(
                    &temp,
                    "parent",
                    &tool_steps("invoke_subagent", &start, &started_output("child")),
                );
                assert_eq!(
                    poll_and_restore(&mut adapter, &reader),
                    ["child started"],
                    "{case}"
                );
                (
                    adapter,
                    reader,
                    vec!["child stopped"],
                    "child",
                    ("nested", "deep"),
                )
            }
            ResumePath::ChildResumesNested { .. } => {
                let (adapter, reader) = session_with_nested(&temp, true);
                (
                    adapter,
                    reader,
                    vec!["nested stopped", "child stopped"],
                    "nested",
                    ("deep", "deeper"),
                )
            }
        };

        assert_eq!(
            LiveStop::Interrupt.feed(&mut adapter, "stop"),
            stopped_on_interrupt,
            "{case}"
        );
        send_prompt(&mut adapter, "next", "Go on");
        let _ = drain_events(&mut adapter);

        let more_child = json!({ "Recipient": "child", "Message": "More" });
        let in_transcript = match path {
            ResumePath::ParentResumesChild { in_transcript }
            | ResumePath::ChildResumesNested { in_transcript } => in_transcript,
        };
        if in_transcript {
            append_steps(&temp, "parent", &LiveStop::Interrupt.steps());
        }

        match path {
            ResumePath::ParentResumesChild { in_transcript } => {
                if in_transcript {
                    message_from_parent(&mut adapter, &temp, "child");
                } else {
                    feed_live_tool(
                        &mut adapter,
                        "parent",
                        "send-child",
                        "send_message",
                        &more_child,
                        "Sent.",
                    );
                    let _ = drain_events(&mut adapter);
                }
            }
            ResumePath::ChildResumesNested { in_transcript } => {
                if in_transcript {
                    message_from_parent(&mut adapter, &temp, "child");
                } else {
                    feed_live_tool(
                        &mut adapter,
                        "parent",
                        "send-child",
                        "send_message",
                        &more_child,
                        "Sent.",
                    );
                    let _ = drain_events(&mut adapter);
                }
                let more_nested = json!({ "Recipient": "nested", "Message": "More" });
                append_steps(
                    &temp,
                    "child",
                    &tool_steps("send_message", &more_nested, "Sent."),
                );
            }
        }

        let (mid, leaf) = chain;
        append_steps(
            &temp,
            resumed_root,
            &tool_steps("invoke_subagent", &start, &started_output(mid)),
        );
        append_steps(
            &temp,
            mid,
            &tool_steps("invoke_subagent", &start, &started_output(leaf)),
        );
        append_steps(&temp, mid, &[message_step(leaf, "Done")]);
        let more_leaf = json!({ "Recipient": leaf, "Message": "More" });
        append_steps(&temp, mid, &tool_steps("send_message", &more_leaf, "Sent."));

        assert_eq!(
            poll_and_restore(&mut adapter, &reader),
            [
                format!("{mid} started"),
                format!("{leaf} started"),
                format!("{leaf} completed: Done"),
            ],
            "{case}"
        );

        let expected_stopped: Vec<&str> = match path {
            ResumePath::ParentResumesChild { .. } => {
                vec!["deep stopped", "nested stopped", "child stopped"]
            }
            ResumePath::ChildResumesNested { .. } => vec![
                "deeper stopped",
                "deep stopped",
                "nested stopped",
                "child stopped",
            ],
        };
        assert_eq!(
            LiveStop::KillAll.feed(&mut adapter, "again"),
            expected_stopped,
            "{case}"
        );
        if !in_transcript {
            append_steps(&temp, "parent", &LiveStop::Interrupt.steps());
            append_steps(
                &temp,
                "parent",
                &tool_steps("send_message", &more_child, "Sent."),
            );
        }
        append_steps(&temp, "parent", &LiveStop::KillAll.steps());
        assert_eq!(poll_and_restore(&mut adapter, &reader), [""; 0], "{case}");
    }
}

/// Only `child`'s transcript says that `nested` is killed. The same poll reads that the parent
/// messaged `deep`, which `nested` started, and an answer of `deep` from before.
#[test]
fn a_transcript_stop_ends_a_messaged_subagent_below_it_whose_start_the_poll_reads() {
    let start = json!({ "Role": "W", "Prompt": "Go" });
    let kill_nested = json!({ "Action": "kill", "ConversationIds": ["nested"] });
    let kill_all = LiveStop::KillAll.args();
    for kill in [&kill_nested, &kill_all] {
        for (is_known, messages_nested, is_live, has_deeper) in all_cases() {
            let case = format!(
                "{kill}, known {is_known}, messages nested {messages_nested}, live {is_live}, \
                 deeper {has_deeper}"
            );
            let temp = home::Home::empty();
            let mut expected = Vec::new();
            let (mut adapter, reader) = if is_known {
                session_with_nested(&temp, true)
            } else {
                expected.extend(["child started", "nested started"]);
                session_with_unread_start(&temp, &[])
            };
            // The parent messages the last one.
            let mut chain = vec![("nested", "deep")];
            chain.extend(has_deeper.then_some(("deep", "deeper")));
            let (by, last) = chain[chain.len() - 1];
            for (by, id) in chain {
                let steps = tool_steps("invoke_subagent", &start, &started_output(id));
                append_steps(&temp, by, &steps);
            }
            append_steps(&temp, by, &[message_step(last, "Done")]);
            if messages_nested {
                message_from_parent(&mut adapter, &temp, "nested");
            }
            if is_live {
                message_from_parent(&mut adapter, &temp, last);
            } else {
                let more = json!({ "Recipient": last, "Message": "More" });
                append_steps(&temp, "parent", &tool_steps("send_message", &more, "Sent."));
                feed_live_text(&mut adapter, "parent", 20);
            }
            append_steps(
                &temp,
                "child",
                &tool_steps("manage_subagents", kill, "Killed."),
            );

            let events = poll_and_restore(&mut adapter, &reader);
            expected.push("deep started");
            let ended: &[&str] = if has_deeper {
                expected.push("deeper started");
                &["deeper completed: Done", "deeper stopped", "nested stopped"]
            } else {
                &["deep completed: Done", "deep stopped", "nested stopped"]
            };
            expected.extend(ended);
            // `deep` still ran if it isn't the last one. Its own stop has no order with the
            // answers of what it started.
            let mut events = events;
            if has_deeper {
                let stops = events.extract_if(.., |event| event == "deep stopped");
                assert_eq!(stops.count(), 1, "{case}");
            }
            assert_eq!(events, expected, "{case}");
            assert_eq!(
                LiveStop::KillAll.feed(&mut adapter, "again"),
                ["child stopped"],
                "{case}"
            );
        }
    }
}

/// Only the transcripts say that the parent killed `child` and resumed it, and that `child` then
/// resumed `nested`, whose start an earlier poll read.
#[test]
fn an_answer_from_after_an_older_stop_of_a_known_nested_subagent_comes_last() {
    let temp = home::Home::empty();
    let (mut adapter, reader) = session_with_nested(&temp, true);
    append_steps(&temp, "parent", &LiveStop::Kill.steps());
    for (by, id) in [("parent", "child"), ("child", "nested")] {
        let more = json!({ "Recipient": id, "Message": "More" });
        append_steps(&temp, by, &tool_steps("send_message", &more, "Sent."));
    }
    append_steps(&temp, "child", &[message_step("nested", "New")]);
    feed_live_text(&mut adapter, "parent", 20);
    assert_eq!(
        poll_and_restore(&mut adapter, &reader),
        ["nested stopped", "nested completed: New", "child stopped"]
    );
}

/// The parent messages `deep`, which `nested` started, before a poll has read any start.
#[test]
fn a_deep_subagent_messaged_before_any_start_was_read_is_stopped_once() {
    let start = json!({ "Role": "W", "Prompt": "Go" });
    for (stop, stops_first) in LiveStop::ALL
        .into_iter()
        .flat_map(|stop| [(stop, false), (stop, true)])
    {
        let case = format!("{stop:?}, stops first {stops_first}");
        let temp = home::Home::empty();
        let (mut adapter, reader) = session_with_unread_message(&temp, &[], true);
        let deep_steps = tool_steps("invoke_subagent", &start, &started_output("deep"));
        append_steps(&temp, "nested", &deep_steps);
        append_steps(&temp, "nested", &[message_step("deep", "Done")]);
        message_from_parent(&mut adapter, &temp, "deep");
        let started = [
            "child started",
            "nested started",
            "deep started",
            "deep completed: Done",
        ];
        let stopped = ["deep stopped", "nested stopped", "child stopped"];
        if stops_first {
            assert_eq!(stop.feed(&mut adapter, "stop"), [""; 0], "{case}");
            append_steps(&temp, "parent", &stop.steps());
            let expected = [&started[..], &stopped].concat();
            assert_eq!(poll_and_restore(&mut adapter, &reader), expected, "{case}");
        } else {
            assert_eq!(poll_and_restore(&mut adapter, &reader), started, "{case}");
            assert_eq!(stop.feed(&mut adapter, "stop"), stopped, "{case}");
            append_steps(&temp, "parent", &stop.steps());
        }
        assert_eq!(poll_and_restore(&mut adapter, &reader), [""; 0], "{case}");
        assert_nothing_runs(&mut adapter, &reader, &temp, &case);
    }
}

/// Only a transcript says that `nested`, which `child` resumed after an interrupt (and which the
/// parent then messaged again), is stopped again: `child` kills it, or the parent kills `child`
/// after `nested` answered.
#[test]
fn a_transcript_stop_of_a_resumed_nested_subagent_ends_what_it_started() {
    let start = json!({ "Role": "W", "Prompt": "Go" });
    let kill_nested = json!({ "Action": "kill", "ConversationIds": ["nested"] });
    let more_nested = json!({ "Recipient": "nested", "Message": "More" });
    for by_child in [false, true] {
        let case = format!("by child {by_child}");
        let temp = home::Home::empty();
        let (mut adapter, reader) = session_with_nested(&temp, true);
        assert_eq!(
            LiveStop::Interrupt.feed(&mut adapter, "stop"),
            ["nested stopped", "child stopped"],
            "{case}"
        );
        send_prompt(&mut adapter, "next", "Go on");
        let _ = drain_events(&mut adapter);
        append_steps(&temp, "parent", &LiveStop::Interrupt.steps());
        message_from_parent(&mut adapter, &temp, "child");
        append_steps(
            &temp,
            "child",
            &tool_steps("send_message", &more_nested, "Sent."),
        );
        assert_eq!(poll_and_restore(&mut adapter, &reader), [""; 0], "{case}");
        // Once `child` has resumed `nested`, a root `send_message` reaches `nested` again.
        message_from_parent(&mut adapter, &temp, "nested");
        assert_eq!(poll_and_restore(&mut adapter, &reader), [""; 0], "{case}");

        let expected: &[&str] = if by_child {
            let kill = tool_steps("manage_subagents", &kill_nested, "Killed.");
            append_steps(&temp, "child", &kill);
            &["late started", "late stopped", "nested stopped"]
        } else {
            append_steps(&temp, "child", &[message_step("nested", "New")]);
            assert_eq!(
                poll_and_restore(&mut adapter, &reader),
                ["nested completed: New"]
            );
            append_steps(&temp, "parent", &LiveStop::Kill.steps());
            feed_live_text(&mut adapter, "parent", 40);
            &["late started", "late stopped", "child stopped"]
        };
        let late_steps = tool_steps("invoke_subagent", &start, &started_output("late"));
        append_steps(&temp, "nested", &late_steps);
        assert_eq!(poll_and_restore(&mut adapter, &reader), expected, "{case}");
    }
}

/// Polls a session whose `child` started `nested`, and `nested` started `deep`, which has answered
/// unless `is_running`.
fn session_with_deep(temp: &home::Home, is_running: bool) -> (AgyAdapter, AgyReader) {
    let start = json!({ "Role": "W", "Prompt": "Go" });
    let (mut adapter, reader) = session_with_nested(temp, true);
    let deep_steps = tool_steps("invoke_subagent", &start, &started_output("deep"));
    append_steps(temp, "nested", &deep_steps);
    let mut expected = vec!["deep started"];
    if !is_running {
        append_steps(temp, "nested", &[message_step("deep", "Done")]);
        expected.push("deep completed: Done");
    }
    assert_eq!(poll_and_restore(&mut adapter, &reader), expected);
    (adapter, reader)
}

/// Sends a message from the parent to `id`, live and in its transcript.
fn message_from_parent(adapter: &mut AgyAdapter, temp: &home::Home, id: &str) -> ToolCallId {
    static NEXT_CALL: AtomicUsize = AtomicUsize::new(0);
    let n = NEXT_CALL.fetch_add(1, Ordering::Relaxed);
    let more = json!({ "Recipient": id, "Message": "More" });
    let call_id = format!("send-{id}-{n}");
    feed_live_tool(adapter, "parent", &call_id, "send_message", &more, "Sent.");
    let events = drain_events(adapter);
    assert!(
        events.iter().any(|event| matches!(
            &event.kind,
            EventKind::ToolCallFinished {
                call_id: finished,
                status: ToolCallStatus::Completed,
                ..
            } if finished.as_str() == call_id
        )),
        "live send_message {call_id} did not finish in {events:?}"
    );
    append_steps(temp, "parent", &tool_steps("send_message", &more, "Sent."));
    ToolCallId::new(call_id)
}

#[test]
fn message_from_parent_delivers_both_live_calls_for_the_same_subagent() {
    let start = json!({ "Role": "W", "Prompt": "Go" });
    let temp = home::Home::empty();
    let reader = temp.reader();
    let (mut adapter, _) = open_session("1.6.4", None, "parent");
    feed_live_tool(
        &mut adapter,
        "parent",
        "call",
        "invoke_subagent",
        &start,
        "",
    );
    let _ = drain_events(&mut adapter);
    append_steps(
        &temp,
        "parent",
        &tool_steps("invoke_subagent", &start, &started_output("child")),
    );
    append_steps(&temp, "parent", &[message_step("child", "First")]);
    assert_eq!(
        poll_and_restore(&mut adapter, &reader),
        ["child started", "child completed: First"]
    );

    let first_call = message_from_parent(&mut adapter, &temp, "child");
    append_steps(&temp, "parent", &[message_step("child", "Second")]);
    assert_eq!(
        poll_and_restore(&mut adapter, &reader),
        ["child completed: Second"]
    );

    let second_call = message_from_parent(&mut adapter, &temp, "child");
    assert_eq!(LiveStop::Kill.feed(&mut adapter, "stop"), ["child stopped"]);
    assert_ne!(first_call, second_call);
    append_steps(&temp, "parent", &LiveStop::Kill.steps());
    assert_eq!(poll_and_restore(&mut adapter, &reader), [""; 0]);
    assert_nothing_runs(&mut adapter, &reader, &temp, "after stop");
}

/// `child` kills `nested` (with `kill` or `kill_all`) while `nested` is idle and `deep` still
/// runs, or after an interrupt already stopped `nested` and the parent messaged `child` and `deep`.
/// Already-finished Subagents and siblings outside `nested`'s subtree get no new stop.
#[test]
fn a_child_kill_of_an_idle_or_stopped_target_ends_what_it_started_once() {
    let start = json!({ "Role": "W", "Prompt": "Go" });
    let kill_nested = json!({ "Action": "kill", "ConversationIds": ["nested"] });
    let kill_all = LiveStop::KillAll.args();
    let setup = |temp: &home::Home, case: &str| {
        let (mut adapter, reader) = session_with_deep(temp, true);
        let other_steps = tool_steps("invoke_subagent", &start, &started_output("other"));
        append_steps(temp, "child", &other_steps);
        let done_steps = tool_steps("invoke_subagent", &start, &started_output("done"));
        append_steps(temp, "nested", &done_steps);
        append_steps(temp, "nested", &[message_step("done", "Finished")]);
        let sibling_steps = tool_steps("invoke_subagent", &start, &started_output("sibling"));
        append_steps(temp, "parent", &sibling_steps);
        feed_live_text(&mut adapter, "parent", 10);
        assert_eq!(
            poll_and_restore(&mut adapter, &reader),
            [
                "sibling started",
                "other started",
                "done started",
                "done completed: Finished"
            ],
            "{case}"
        );
        (adapter, reader)
    };
    let assert_kill = |adapter: &mut AgyAdapter,
                       reader: &AgyReader,
                       temp: &home::Home,
                       kill: &Value,
                       expected: &[&str],
                       left: &[&str],
                       case: &str| {
        append_steps(
            temp,
            "child",
            &tool_steps("manage_subagents", kill, "Killed."),
        );
        assert_eq!(poll_and_restore(adapter, reader), expected, "{case}");
        assert_eq!(poll_and_restore(adapter, reader), [""; 0], "{case}");
        assert_eq!(LiveStop::KillAll.feed(adapter, "again"), left, "{case}");
    };
    for (name, kill, is_all) in [("kill", &kill_nested, false), ("kill_all", &kill_all, true)] {
        // Case 1: target is idle while `deep` still runs; `done`, `sibling`, and (for `kill`)
        // `other` get no new stop.
        let case = format!("idle target, {name}");
        let temp = home::Home::empty();
        let (mut adapter, reader) = setup(&temp, &case);
        append_steps(&temp, "child", &[message_step("nested", "Done")]);
        assert_eq!(
            poll_and_restore(&mut adapter, &reader),
            ["nested completed: Done"],
            "{case}"
        );
        let (expected, left): (&[&str], &[&str]) = if is_all {
            (
                &["deep stopped", "other stopped"],
                &["child stopped", "sibling stopped"],
            )
        } else {
            (
                &["deep stopped"],
                &["other stopped", "child stopped", "sibling stopped"],
            )
        };
        assert_kill(&mut adapter, &reader, &temp, kill, expected, left, &case);

        // Case 2: target was already stopped by an interrupt; parent resumes `child`, `child`
        // resumes `other` (leaving `nested` and `deep` cut off), parent sends an undelivered
        // message to cut-off `deep`, then `child` kills `nested` (or runs `kill_all`).
        let case = format!("already stopped target, {name}");
        let temp = home::Home::empty();
        let (mut adapter, reader) = setup(&temp, &case);
        assert_eq!(
            LiveStop::Interrupt.feed(&mut adapter, "stop"),
            [
                "deep stopped",
                "nested stopped",
                "other stopped",
                "child stopped",
                "sibling stopped"
            ],
            "{case}"
        );
        send_prompt(&mut adapter, "next", "Go on");
        let _ = drain_events(&mut adapter);
        append_steps(&temp, "parent", &LiveStop::Interrupt.steps());
        message_from_parent(&mut adapter, &temp, "child");
        let more_other = json!({ "Recipient": "other", "Message": "More" });
        append_steps(
            &temp,
            "child",
            &tool_steps("send_message", &more_other, "Sent."),
        );
        message_from_parent(&mut adapter, &temp, "deep");
        assert_eq!(poll_and_restore(&mut adapter, &reader), [""; 0], "{case}");
        let (expected, left): (&[&str], &[&str]) = if is_all {
            (&["other stopped"], &["child stopped"])
        } else {
            (&[], &["other stopped", "child stopped"])
        };
        assert_kill(&mut adapter, &reader, &temp, kill, expected, left, &case);
    }
}

/// A `kill_all` in `child`'s transcript must not stop a `nested2` (or its `deep2`) started after
/// the `kill_all`, even when `register_messaged_starts` or `children_of` discovered `nested2`
/// before `child`'s transcript walk reached `SubagentStarted("nested2")`.
#[test]
fn a_child_kill_all_does_not_stop_children_started_after_it() {
    let start = json!({ "Role": "W", "Prompt": "Go" });
    let kill_all = LiveStop::KillAll.args();

    // Subcase A: `child` runs `kill_all`, then starts `nested2`, which `parent` messages.
    let temp = home::Home::empty();
    let (mut adapter, reader) = session_with_nested(&temp, true);
    append_steps(
        &temp,
        "child",
        &tool_steps("manage_subagents", &kill_all, "Killed."),
    );
    let nested2_steps = tool_steps("invoke_subagent", &start, &started_output("nested2"));
    append_steps(&temp, "child", &nested2_steps);
    message_from_parent(&mut adapter, &temp, "nested2");
    assert_eq!(
        poll_and_restore(&mut adapter, &reader),
        ["nested2 started", "nested stopped"],
        "messaged nested2 started after kill_all"
    );
    assert_eq!(
        LiveStop::KillAll.feed(&mut adapter, "again"),
        ["nested2 stopped", "child stopped"],
        "messaged nested2 stays running after kill_all"
    );

    // Subcase B: same, and `nested2` starts `deep2`, which `parent` messages.
    let temp = home::Home::empty();
    let (mut adapter, reader) = session_with_nested(&temp, true);
    append_steps(
        &temp,
        "child",
        &tool_steps("manage_subagents", &kill_all, "Killed."),
    );
    append_steps(&temp, "child", &nested2_steps);
    let deep2_steps = tool_steps("invoke_subagent", &start, &started_output("deep2"));
    append_steps(&temp, "nested2", &deep2_steps);
    message_from_parent(&mut adapter, &temp, "deep2");
    assert_eq!(
        poll_and_restore(&mut adapter, &reader),
        ["nested2 started", "deep2 started", "nested stopped"],
        "messaged deep2 under nested2 started after kill_all"
    );
    assert_eq!(
        LiveStop::KillAll.feed(&mut adapter, "again"),
        ["deep2 stopped", "nested2 stopped", "child stopped"],
        "messaged deep2 stays running after kill_all"
    );

    // Subcase C: `children_of` lists `nested2` and `nested2` has started `deep2` before `child`
    // flushes `SubagentStarted("nested2")`.
    let temp = home::Home::empty();
    let (mut adapter, reader) = session_with_nested(&temp, true);
    append_steps(
        &temp,
        "child",
        &tool_steps("manage_subagents", &kill_all, "Killed."),
    );
    append_steps(&temp, "nested2", &deep2_steps);
    let db = rusqlite::Connection::open(temp.path().join("conversation_summaries.db")).unwrap();
    db.execute_batch(
        "CREATE TABLE conversation_summaries (
            conversation_id TEXT PRIMARY KEY,
            title TEXT NOT NULL,
            workspace_uris TEXT NOT NULL,
            parent_conversation_id TEXT NOT NULL,
            last_modified_time TEXT NOT NULL,
            status TEXT NOT NULL,
            not_fully_idle INTEGER NOT NULL
        );",
    )
    .unwrap();
    db.execute(
        "INSERT INTO conversation_summaries VALUES ('nested2', 'T', '[]', 'child', '2026-12-20T18:00:05Z', 'CASCADE_RUN_STATUS_IDLE', 0)",
        [],
    )
    .unwrap();
    drop(db);
    assert_eq!(
        poll_and_restore(&mut adapter, &reader),
        ["deep2 started", "nested stopped"],
        "deep2 under children_of nested2 not stopped by earlier kill_all"
    );
    append_steps(&temp, "child", &nested2_steps);
    assert_eq!(
        poll_and_restore(&mut adapter, &reader),
        ["nested2 started"],
        "late SubagentStarted for nested2"
    );
    append_steps(&temp, "nested2", &[message_step("deep2", "Finished")]);
    assert_eq!(
        poll_and_restore(&mut adapter, &reader),
        ["deep2 completed: Finished"],
        "deep2 completion not dropped"
    );

    // Subcase D: `child` starts `nested2` BEFORE `kill_all`, with `parent` messaging `nested2`.
    let temp = home::Home::empty();
    let (mut adapter, reader) = session_with_nested(&temp, true);
    append_steps(&temp, "child", &nested2_steps);
    append_steps(
        &temp,
        "child",
        &tool_steps("manage_subagents", &kill_all, "Killed."),
    );
    message_from_parent(&mut adapter, &temp, "nested2");
    assert_eq!(
        poll_and_restore(&mut adapter, &reader),
        ["nested2 started", "nested stopped", "nested2 stopped"],
        "nested2 started before kill_all is still stopped"
    );
}

/// A live-omitted `kill_all` in `parent`'s transcript must not stop a `child2` started after it
/// whose live `invoke_subagent` output already named `child2` (putting it in `started_subagents`
/// ahead of the transcript walk).
#[test]
fn a_live_omitted_parent_kill_all_does_not_stop_a_child_started_after_it() {
    let start = json!({ "Role": "W", "Prompt": "Go" });
    let kill_all = LiveStop::KillAll.args();

    for finish_early in [false, true] {
        let case = format!("finish_early {finish_early}");
        let temp = home::Home::empty();
        let reader = temp.reader();
        let (mut adapter, _) = open_session("1.6.4", None, "parent");
        let child_steps = tool_steps("invoke_subagent", &start, &started_output("child"));
        append_steps(&temp, "parent", &child_steps);
        feed_live_text(&mut adapter, "parent", 10);
        assert_eq!(
            poll_and_restore(&mut adapter, &reader),
            ["child started"],
            "{case}"
        );

        append_steps(
            &temp,
            "parent",
            &tool_steps("manage_subagents", &kill_all, "Killed."),
        );
        feed_live_text(&mut adapter, "parent", 20);
        feed_live_tool(
            &mut adapter,
            "parent",
            "start-child2",
            "invoke_subagent",
            &start,
            &started_output("child2"),
        );
        assert_eq!(
            lifecycle(&drain_events(&mut adapter)),
            ["child2 started"],
            "{case}"
        );
        if !finish_early {
            let child2_steps = tool_steps("invoke_subagent", &start, &started_output("child2"));
            append_steps(&temp, "parent", &child2_steps);
        }

        let events = if finish_early {
            lifecycle(&adapter.finish_child_work(&reader).unwrap())
        } else {
            poll_and_restore(&mut adapter, &reader)
        };
        assert_eq!(events, ["child stopped"], "{case}");

        if finish_early {
            assert_eq!(
                LiveStop::KillAll.feed(&mut adapter, "again"),
                ["child2 stopped"],
                "{case}"
            );
        } else {
            append_steps(&temp, "parent", &[message_step("child2", "Done")]);
            assert_eq!(
                poll_and_restore(&mut adapter, &reader),
                ["child2 completed: Done"],
                "{case}"
            );
        }
    }
}

/// The parent messaged `deep`, and in some cases `nested`, before a transcript alone says that
/// `nested` or `child` is killed.
#[test]
fn a_transcript_stop_ends_the_messaged_subagents_below_it_once() {
    let start = json!({ "Role": "W", "Prompt": "Go" });
    let kill_nested = json!({ "Action": "kill", "ConversationIds": ["nested"] });
    let kill_all = LiveStop::KillAll.args();
    let kill_child = LiveStop::Kill.args();
    // Whose transcript holds the kill, and what else it stops and leaves running.
    let cases: [(&str, &Value, &[&str], &[&str]); 3] = [
        (
            "child",
            &kill_nested,
            &["nested stopped"],
            &["child stopped"],
        ),
        ("child", &kill_all, &["nested stopped"], &["child stopped"]),
        (
            "parent",
            &kill_child,
            &["nested stopped", "child stopped"],
            &[],
        ),
    ];
    for (by, kill, stopped, left) in cases {
        for (is_running, messages_nested) in
            [(false, false), (false, true), (true, false), (true, true)]
        {
            let case =
                format!("{by} {kill}, running {is_running}, messages nested {messages_nested}");
            let temp = home::Home::empty();
            let (mut adapter, reader) = session_with_deep(&temp, is_running);
            if messages_nested {
                message_from_parent(&mut adapter, &temp, "nested");
            }
            message_from_parent(&mut adapter, &temp, "deep");
            assert_eq!(poll_and_restore(&mut adapter, &reader), [""; 0], "{case}");

            append_steps(&temp, by, &tool_steps("manage_subagents", kill, "Killed."));
            feed_live_text(&mut adapter, "parent", 40);
            let expected = [&["deep stopped"], stopped].concat();
            assert_eq!(poll_and_restore(&mut adapter, &reader), expected, "{case}");

            // Both had started these before the stop.
            for (id, late) in [("nested", "late"), ("deep", "later")] {
                let late_steps = tool_steps("invoke_subagent", &start, &started_output(late));
                append_steps(&temp, id, &late_steps);
                assert_eq!(
                    poll_and_restore(&mut adapter, &reader),
                    [format!("{late} started"), format!("{late} stopped")],
                    "{case}"
                );
            }
            assert_eq!(
                LiveStop::KillAll.feed(&mut adapter, "again"),
                left,
                "{case}"
            );
        }
    }
}

/// `child` resumes `nested`, which the parent had messaged before the interrupt of an earlier Turn.
#[test]
fn an_interrupt_stops_nothing_that_a_subagent_resumed_by_its_own_parent_starts() {
    let start = json!({ "Role": "W", "Prompt": "Go" });
    let more = json!({ "Recipient": "nested", "Message": "More" });
    // Whether `nested` resumes a Subagent from before the interrupt instead of starting one.
    for resumes in [false, true] {
        let case = format!("resumes {resumes}");
        let temp = home::Home::empty();
        let (mut adapter, reader) = if resumes {
            session_with_deep(&temp, false)
        } else {
            session_with_nested(&temp, true)
        };
        message_from_parent(&mut adapter, &temp, "nested");
        assert_eq!(poll_and_restore(&mut adapter, &reader), [""; 0], "{case}");
        assert_eq!(
            LiveStop::Interrupt.feed(&mut adapter, "stop"),
            ["nested stopped", "child stopped"],
            "{case}"
        );

        send_prompt(&mut adapter, "next", "Go on");
        let _ = drain_events(&mut adapter);
        append_steps(&temp, "parent", &LiveStop::Interrupt.steps());
        message_from_parent(&mut adapter, &temp, "child");
        append_steps(&temp, "child", &tool_steps("send_message", &more, "Sent."));
        assert_eq!(poll_and_restore(&mut adapter, &reader), [""; 0], "{case}");

        let (steps, expected): (_, &[&str]) = if resumes {
            let more = json!({ "Recipient": "deep", "Message": "More" });
            (tool_steps("send_message", &more, "Sent."), &[])
        } else {
            let output = started_output("deep");
            (
                tool_steps("invoke_subagent", &start, &output),
                &["deep started"],
            )
        };
        append_steps(&temp, "nested", &steps);
        assert_eq!(poll_and_restore(&mut adapter, &reader), expected, "{case}");
        append_steps(&temp, "nested", &[message_step("deep", "Deep")]);
        assert_eq!(
            poll_and_restore(&mut adapter, &reader),
            ["deep completed: Deep"],
            "{case}"
        );
        append_steps(&temp, "child", &[message_step("nested", "New")]);
        assert_eq!(
            poll_and_restore(&mut adapter, &reader),
            ["nested completed: New"],
            "{case}"
        );
        assert_eq!(
            LiveStop::KillAll.feed(&mut adapter, "again"),
            ["child stopped"],
            "{case}"
        );
    }
}

/// A live kill of `nested` that the parent transcript hasn't reached yet still stops what `nested`
/// starts, also after a poll read a message from `child` to it.
#[test]
fn a_waiting_stop_outlasts_a_message_from_the_subagents_own_parent() {
    let start = json!({ "Role": "W", "Prompt": "Go" });
    let more = json!({ "Recipient": "nested", "Message": "More" });
    let kill_nested = json!({ "Action": "kill", "ConversationIds": ["nested"] });
    let temp = home::Home::empty();
    let (mut adapter, reader) = session_with_nested(&temp, true);
    message_from_parent(&mut adapter, &temp, "nested");
    assert_eq!(poll_and_restore(&mut adapter, &reader), [""; 0]);
    append_steps(&temp, "child", &tool_steps("send_message", &more, "Sent."));
    feed_live_tool(
        &mut adapter,
        "parent",
        "kill",
        "manage_subagents",
        &kill_nested,
        "Killed.",
    );
    assert_eq!(lifecycle(&drain_events(&mut adapter)), ["nested stopped"]);
    assert_eq!(poll_and_restore(&mut adapter, &reader), [""; 0]);

    let kill_steps = tool_steps("manage_subagents", &kill_nested, "Killed.");
    append_steps(&temp, "parent", &kill_steps);
    let late_steps = tool_steps("invoke_subagent", &start, &started_output("late"));
    append_steps(&temp, "nested", &late_steps);
    assert_eq!(
        poll_and_restore(&mut adapter, &reader),
        ["late started", "late stopped"]
    );
}

/// A poll reads the first answer, but neither the message that resumed `child` nor the stop of that
/// run. Another message and stop come before the next poll, which then has nothing new to tell.
#[test]
fn a_stop_after_an_answer_replaced_the_last_one_is_reported_once() {
    let start = json!({ "Role": "W", "Prompt": "Go" });
    let more = json!({ "Recipient": "child", "Message": "More" });
    for stop in [LiveStop::Kill, LiveStop::KillAll] {
        let temp = home::Home::empty();
        let reader = temp.reader();
        let (mut adapter, _) = open_session("1.6.4", None, "parent");
        feed_live_tool(
            &mut adapter,
            "parent",
            "call",
            "invoke_subagent",
            &start,
            "",
        );
        let _ = drain_events(&mut adapter);
        let start_steps = tool_steps("invoke_subagent", &start, &started_output("child"));
        append_steps(&temp, "parent", &start_steps);
        assert_eq!(poll_and_restore(&mut adapter, &reader), ["child started"]);

        append_steps(&temp, "parent", &[message_step("child", "First")]);
        // The transcript gets what live output reports only after the poll.
        let later = home::Home::empty();
        for round in ["first", "second"] {
            let id = format!("send-{round}");
            feed_live_tool(&mut adapter, "parent", &id, "send_message", &more, "Sent.");
            let _ = drain_events(&mut adapter);
            append_steps(
                &later,
                "parent",
                &tool_steps("send_message", &more, "Sent."),
            );
            assert_eq!(
                stop.feed(&mut adapter, round),
                ["child stopped"],
                "{stop:?}"
            );
            append_steps(&later, "parent", &stop.steps());
            if round == "first" {
                assert_eq!(
                    poll_and_restore(&mut adapter, &reader),
                    ["child completed: First"],
                    "{stop:?}"
                );
            }
        }
        let later = std::fs::read_to_string(later.transcript("parent")).unwrap();
        let later = later
            .lines()
            .map(|line| serde_json::from_str(line).unwrap());
        append_steps(&temp, "parent", &later.collect::<Vec<Value>>());
        assert_eq!(poll_and_restore(&mut adapter, &reader), [""; 0], "{stop:?}");
    }
}

/// The transcript gets the answer, and the prompt of the second Turn after it, only after a poll
/// that already knows of both interrupts.
#[test]
fn an_answer_from_before_two_interrupts_is_kept() {
    let temp = home::Home::empty();
    let reader = temp.reader();
    let (mut adapter, _) = open_session("1.6.4", None, "parent");
    let start = json!({ "Role": "W", "Prompt": "Go" });
    feed_live_tool(
        &mut adapter,
        "parent",
        "call",
        "invoke_subagent",
        &start,
        "",
    );
    let _ = drain_events(&mut adapter);
    let start_steps = tool_steps("invoke_subagent", &start, &started_output("child"));
    append_steps(&temp, "parent", &start_steps);
    assert_eq!(poll_and_restore(&mut adapter, &reader), ["child started"]);

    let stop = LiveStop::Interrupt;
    assert_eq!(stop.feed(&mut adapter, "first"), ["child stopped"]);
    assert_eq!(stop.feed(&mut adapter, "second"), [""; 0]);
    assert_eq!(poll_and_restore(&mut adapter, &reader), [""; 0]);
    append_steps(&temp, "parent", &[message_step("child", "Answer")]);
    append_steps(&temp, "parent", &[prompt_step("Wait")]);
    assert_eq!(
        poll_and_restore(&mut adapter, &reader),
        ["child completed: Answer"]
    );
}

/// Every combination of four conditions.
fn all_cases() -> impl Iterator<Item = (bool, bool, bool, bool)> {
    (0..16).map(|bits| (bits & 1 > 0, bits & 2 > 0, bits & 4 > 0, bits & 8 > 0))
}

/// Polls a session whose `child` started `nested`, after live output reported the parent's message
/// `more` to `nested` and an interrupt.
fn session_with_nested_stopped_first(temp: &home::Home, more: &Value) -> (AgyAdapter, AgyReader) {
    let start = json!({ "Role": "W", "Prompt": "Go" });
    let reader = temp.reader();
    let (mut adapter, _) = open_session("1.6.4", None, "parent");
    for (id, name, input) in [
        ("call", "invoke_subagent", &start),
        ("send", "send_message", more),
    ] {
        feed_live_tool(&mut adapter, "parent", id, name, input, "");
    }
    let _ = drain_events(&mut adapter);
    assert_eq!(LiveStop::Interrupt.feed(&mut adapter, "stop"), [""; 0]);
    let start_steps = tool_steps("invoke_subagent", &start, &started_output("child"));
    append_steps(temp, "parent", &start_steps);
    let nested_steps = tool_steps("invoke_subagent", &start, &started_output("nested"));
    append_steps(temp, "child", &nested_steps);
    assert_eq!(
        poll_and_restore(&mut adapter, &reader),
        ["child started", "nested started"]
    );
    (adapter, reader)
}

/// `child` kills `nested`, which the parent messaged, before the parent kills `child`. One poll
/// reads both transcripts, the parent's first. No poll had read of either Subagent when live output
/// reported the parent's kill.
#[test]
fn a_nested_stop_in_the_transcripts_of_both_parents_is_reported_once() {
    let start = json!({ "Role": "W", "Prompt": "Go" });
    let more = json!({ "Recipient": "nested", "Message": "More" });
    let kill_nested = json!({ "Action": "kill", "ConversationIds": ["nested"] });
    let temp = home::Home::empty();
    let reader = temp.reader();
    let (mut adapter, _) = open_session("1.6.4", None, "parent");
    for (id, name, input) in [
        ("call", "invoke_subagent", &start),
        ("send", "send_message", &more),
    ] {
        feed_live_tool(&mut adapter, "parent", id, name, input, "");
    }
    let _ = drain_events(&mut adapter);
    assert_eq!(LiveStop::Kill.feed(&mut adapter, "stop"), [""; 0]);
    let start_steps = tool_steps("invoke_subagent", &start, &started_output("child"));
    append_steps(&temp, "parent", &start_steps);
    let nested_steps = tool_steps("invoke_subagent", &start, &started_output("nested"));
    append_steps(&temp, "child", &nested_steps);
    assert_eq!(
        poll_and_restore(&mut adapter, &reader),
        ["child started", "nested started"]
    );

    append_steps(&temp, "parent", &tool_steps("send_message", &more, "Sent."));
    let kill = tool_steps("manage_subagents", &kill_nested, "Killed.");
    append_steps(&temp, "child", &kill);
    append_steps(&temp, "parent", &LiveStop::Kill.steps());
    assert_eq!(
        poll_and_restore(&mut adapter, &reader),
        ["nested stopped", "child stopped"]
    );
    assert_eq!(LiveStop::KillAll.feed(&mut adapter, "again"), [""; 0]);
}

/// A transcript alone says that a running nested Subagent, which the parent messaged, is stopped:
/// the parent's, of a kill that live output left out, or the one of its own parent.
#[test]
fn a_nested_stop_from_a_transcript_is_not_reported_again() {
    let more = json!({ "Recipient": "nested", "Message": "More" });
    let kill_nested = json!({ "Action": "kill", "ConversationIds": ["nested"] });
    for by_child in [false, true] {
        let case = format!("by child {by_child}");
        let temp = home::Home::empty();
        let (mut adapter, reader) = session_with_nested(&temp, true);
        feed_live_tool(
            &mut adapter,
            "parent",
            "send",
            "send_message",
            &more,
            "Sent.",
        );
        let _ = drain_events(&mut adapter);
        append_steps(&temp, "parent", &tool_steps("send_message", &more, "Sent."));
        assert_eq!(poll_and_restore(&mut adapter, &reader), [""; 0], "{case}");

        let (stopped, left): (&[&str], &[&str]) = if by_child {
            let kill = tool_steps("manage_subagents", &kill_nested, "Killed.");
            append_steps(&temp, "child", &kill);
            (&["nested stopped"], &["child stopped"])
        } else {
            append_steps(&temp, "parent", &LiveStop::Kill.steps());
            feed_live_text(&mut adapter, "parent", 20);
            (&["nested stopped", "child stopped"], &[])
        };
        assert_eq!(poll_and_restore(&mut adapter, &reader), stopped, "{case}");
        assert_eq!(
            LiveStop::KillAll.feed(&mut adapter, "again"),
            left,
            "{case}"
        );
    }
}

/// Live output stops a resumed run while an interrupt before it still waits for the transcript.
#[test]
fn an_earlier_stop_that_the_transcript_reaches_late_is_not_reported_again() {
    let start = json!({ "Role": "W", "Prompt": "Go" });
    let more = json!({ "Recipient": "child", "Message": "More" });
    let send_steps = tool_steps("send_message", &more, "Sent.");
    let temp = home::Home::empty();
    let reader = temp.reader();
    let (mut adapter, _) = open_session("1.6.4", None, "parent");
    feed_live_tool(
        &mut adapter,
        "parent",
        "call",
        "invoke_subagent",
        &start,
        "",
    );
    feed_live_tool(
        &mut adapter,
        "parent",
        "send-1",
        "send_message",
        &more,
        "Sent.",
    );
    let _ = drain_events(&mut adapter);
    assert_eq!(LiveStop::Interrupt.feed(&mut adapter, "stop"), [""; 0]);
    let start_steps = tool_steps("invoke_subagent", &start, &started_output("child"));
    append_steps(&temp, "parent", &start_steps);
    assert_eq!(poll_and_restore(&mut adapter, &reader), ["child started"]);

    feed_live_tool(
        &mut adapter,
        "parent",
        "send-2",
        "send_message",
        &more,
        "Sent.",
    );
    let _ = drain_events(&mut adapter);
    assert_eq!(LiveStop::Kill.feed(&mut adapter, "kill"), ["child stopped"]);

    append_steps(&temp, "parent", &send_steps);
    append_steps(&temp, "parent", &prompt_after_stop_steps());
    append_steps(&temp, "parent", &send_steps);
    append_steps(&temp, "parent", &LiveStop::Kill.steps());
    assert_eq!(poll_and_restore(&mut adapter, &reader), [""; 0]);
}

/// A nested Subagent that the parent messages counts as its own and as nested.
#[test]
fn a_nested_subagent_that_the_parent_messaged_is_stopped_once() {
    let start = json!({ "Role": "W", "Prompt": "Go" });
    let more = json!({ "Recipient": "nested", "Message": "More" });
    for stop in [LiveStop::Kill, LiveStop::KillAll] {
        let temp = home::Home::empty();
        let reader = temp.reader();
        let (mut adapter, _) = open_session("1.6.4", None, "parent");
        feed_live_tool(
            &mut adapter,
            "parent",
            "call",
            "invoke_subagent",
            &start,
            "",
        );
        let _ = drain_events(&mut adapter);
        let start_steps = tool_steps("invoke_subagent", &start, &started_output("child"));
        append_steps(&temp, "parent", &start_steps);
        append_steps(&temp, "child", &[message_step("parent", "Go")]);
        let nested_steps = tool_steps("invoke_subagent", &start, &started_output("nested"));
        append_steps(&temp, "child", &nested_steps);
        assert_eq!(
            poll_and_restore(&mut adapter, &reader),
            ["child started", "nested started"]
        );

        feed_live_tool(
            &mut adapter,
            "parent",
            "send",
            "send_message",
            &more,
            "Sent.",
        );
        let _ = drain_events(&mut adapter);
        assert_eq!(
            stop.feed(&mut adapter, "kill"),
            ["nested stopped", "child stopped"],
            "{stop:?}"
        );
        append_steps(&temp, "parent", &tool_steps("send_message", &more, "Sent."));
        append_steps(&temp, "parent", &stop.steps());
        assert_eq!(poll_and_restore(&mut adapter, &reader), [""; 0], "{stop:?}");

        assert_eq!(LiveStop::KillAll.feed(&mut adapter, "again"), [""; 0]);
        append_steps(&temp, "parent", &LiveStop::KillAll.steps());
        assert_eq!(poll_and_restore(&mut adapter, &reader), [""; 0], "{stop:?}");
    }
}

/// Live output leaves out the parent's message to a finished nested Subagent, so only the
/// transcript says that a later stop ends its new run.
#[test]
fn a_nested_run_that_live_output_never_reported_is_stopped_with_the_rest() {
    let start = json!({ "Role": "W", "Prompt": "Go" });
    let more = json!({ "Recipient": "nested", "Message": "More" });
    let temp = home::Home::empty();
    let reader = temp.reader();
    let (mut adapter, _) = open_session("1.6.4", None, "parent");
    feed_live_tool(
        &mut adapter,
        "parent",
        "call",
        "invoke_subagent",
        &start,
        "",
    );
    let _ = drain_events(&mut adapter);
    let start_steps = tool_steps("invoke_subagent", &start, &started_output("child"));
    append_steps(&temp, "parent", &start_steps);
    append_steps(&temp, "child", &[message_step("parent", "Go")]);
    let nested_steps = tool_steps("invoke_subagent", &start, &started_output("nested"));
    append_steps(&temp, "child", &nested_steps);
    append_steps(&temp, "child", &[message_step("nested", "Done")]);
    assert_eq!(
        poll_and_restore(&mut adapter, &reader),
        ["child started", "nested started", "nested completed: Done"]
    );

    assert_eq!(
        LiveStop::KillAll.feed(&mut adapter, "kill"),
        ["child stopped"]
    );
    append_steps(&temp, "parent", &tool_steps("send_message", &more, "Sent."));
    append_steps(&temp, "parent", &LiveStop::KillAll.steps());
    // Live text of a later step says that the message won't be reported anymore.
    feed_live_text(&mut adapter, "parent", 20);
    assert_eq!(poll_and_restore(&mut adapter, &reader), ["nested stopped"]);
}

/// A canceled planner response holds its calls together with their failure, and live text of that
/// response comes before the live end of the calls.
#[test]
fn a_canceled_response_waits_for_the_live_end_of_its_own_calls() {
    let kill_all = json!({ "Action": "kill_all" });
    let start = json!({ "Role": "W", "Prompt": "Go" });
    for text_first in [false, true] {
        let temp = home::Home::empty();
        let reader = temp.reader();
        let (mut adapter, _) = open_session("1.6.4", None, "parent");
        feed_live_tool(
            &mut adapter,
            "parent",
            "call",
            "invoke_subagent",
            &start,
            "",
        );
        let start_steps = tool_steps("invoke_subagent", &start, &started_output("child"));
        append_steps(&temp, "parent", &start_steps);
        let _ = drain_events(&mut adapter);
        assert_eq!(
            lifecycle(&adapter.poll_child_work(&reader).unwrap()),
            ["child started"]
        );

        append_steps(
            &temp,
            "parent",
            &[json!({
                "type": "PLANNER_RESPONSE",
                "status": "CANCELED",
                "tool_calls": [{ "name": "manage_subagents", "args": kill_all }]
            })],
        );
        if text_first {
            feed_live_text(&mut adapter, "parent", 2);
        }
        assert_eq!(adapter.poll_child_work(&reader).unwrap(), []);
        for update in [
            json!({
                "sessionUpdate": "tool_call",
                "toolCallId": "canceled",
                "name": "manage_subagents",
                "kind": "other",
                "status": "in_progress",
                "title": "manage_subagents",
                "rawInput": kill_all
            }),
            json!({
                "sessionUpdate": "tool_call_update",
                "toolCallId": "canceled",
                "status": "failed"
            }),
        ] {
            feed_json(
                &mut adapter,
                &json!({
                    "jsonrpc": "2.0",
                    "method": "session/update",
                    "params": { "sessionId": "parent", "update": update }
                }),
            );
        }
        let _ = drain_events(&mut adapter);
        assert_eq!(adapter.poll_child_work(&reader).unwrap(), []);

        // The same call in the next Turn must not pair with the failed one.
        append_steps(
            &temp,
            "parent",
            &tool_steps("manage_subagents", &kill_all, "Killed."),
        );
        assert_eq!(adapter.poll_child_work(&reader).unwrap(), []);
        assert_eq!(
            LiveStop::KillAll.feed(&mut adapter, "kill"),
            ["child stopped"]
        );
        assert_eq!(adapter.poll_child_work(&reader).unwrap(), []);
    }
}

/// A call that live output only failed isn't the one that succeeded in the transcript.
#[test]
fn a_failed_live_call_never_pairs_with_one_that_succeeded() {
    let start = json!({ "Role": "W", "Prompt": "Go" });
    let temp = home::Home::empty();
    let reader = temp.reader();
    let (mut adapter, _) = open_session("1.6.4", None, "parent");
    for update in [
        json!({
            "sessionUpdate": "tool_call",
            "toolCallId": "failed",
            "name": "invoke_subagent",
            "kind": "other",
            "status": "in_progress",
            "title": "invoke_subagent",
            "rawInput": start
        }),
        json!({ "sessionUpdate": "tool_call_update", "toolCallId": "failed", "status": "failed" }),
    ] {
        feed_json(
            &mut adapter,
            &json!({
                "jsonrpc": "2.0",
                "method": "session/update",
                "params": { "sessionId": "parent", "update": update }
            }),
        );
    }
    let _ = drain_events(&mut adapter);
    append_steps(
        &temp,
        "parent",
        &tool_steps("invoke_subagent", &start, &started_output("child")),
    );
    assert_eq!(adapter.poll_child_work(&reader).unwrap(), []);
    feed_live_tool(
        &mut adapter,
        "parent",
        "call",
        "invoke_subagent",
        &start,
        "",
    );
    let _ = drain_events(&mut adapter);
    let events = adapter.poll_child_work(&reader).unwrap();
    assert_eq!(lifecycle(&events), ["child started"]);
    assert!(matches!(
        &events[0].kind,
        EventKind::SubagentStarted { call_id: Some(id), .. } if id.as_str() == "call"
    ));
}

/// The transcript holds a call before its result, and the Subagent can act on it in between.
#[test]
fn children_are_not_read_while_a_call_of_the_parent_has_no_result_yet() {
    let start = json!({ "Role": "W", "Prompt": "Go" });
    let more = json!({ "Recipient": "child", "Message": "More" });
    let temp = home::Home::empty();
    let reader = temp.reader();
    let (mut adapter, _) = open_session("1.6.4", None, "parent");

    // The index already lists the child, in every state before the result is written.
    index_child(&temp, "child", "parent");
    append_steps(&temp, "child", &[message_step("parent", "Go")]);
    let [call, result] = tool_steps("invoke_subagent", &start, &started_output("child"));
    let mut call_not_written = adapter.clone();
    feed_live_tool(
        &mut call_not_written,
        "parent",
        "call",
        "invoke_subagent",
        &start,
        "",
    );
    let _ = drain_events(&mut call_not_written);
    assert_eq!(call_not_written.poll_child_work(&reader).unwrap(), []);
    append_steps(&temp, "parent", &[call]);
    assert_eq!(adapter.poll_child_work(&reader).unwrap(), []);
    feed_live_tool(
        &mut adapter,
        "parent",
        "call",
        "invoke_subagent",
        &start,
        "",
    );
    let _ = drain_events(&mut adapter);
    assert_eq!(adapter.poll_child_work(&reader).unwrap(), []);
    append_steps(&temp, "parent", &[result]);
    for mut adapter in [adapter.clone(), call_not_written] {
        let events = adapter.poll_child_work(&reader).unwrap();
        assert_eq!(lifecycle(&events), ["child started"]);
        assert!(matches!(events[0].kind, EventKind::SubagentStarted { .. }));
        assert!(events.len() > 1, "the child's task follows: {events:?}");
    }
    let _ = adapter.poll_child_work(&reader).unwrap();

    // An interrupted child that a message wakes up starts another one before the result.
    assert_eq!(
        LiveStop::Interrupt.feed(&mut adapter, "stop"),
        ["child stopped"]
    );
    append_steps(&temp, "parent", &prompt_after_stop_steps());
    assert_eq!(
        lifecycle(&adapter.poll_child_work(&reader).unwrap()),
        [""; 0]
    );
    let [call, result] = tool_steps("send_message", &more, "Sent.");
    append_steps(&temp, "parent", &[call]);
    append_steps(&temp, "child", &[message_step("parent", "More")]);
    append_steps(
        &temp,
        "child",
        &tool_steps("invoke_subagent", &start, &started_output("nested")),
    );
    assert_eq!(adapter.poll_child_work(&reader).unwrap(), []);
    feed_live_tool(
        &mut adapter,
        "parent",
        "send",
        "send_message",
        &more,
        "Sent.",
    );
    let _ = drain_events(&mut adapter);
    append_steps(&temp, "parent", &[result]);
    assert_eq!(
        lifecycle(&adapter.poll_child_work(&reader).unwrap()),
        ["nested started"]
    );
    append_steps(&temp, "child", &[message_step("nested", "Done")]);
    assert_eq!(
        lifecycle(&adapter.poll_child_work(&reader).unwrap()),
        ["nested completed"]
    );
}

/// Without a live report, only the transcript says that a Subagent runs. A live stop still ends
/// it, whether it comes before or after the poll that finds the run.
#[test]
fn a_live_stop_ends_a_run_that_live_output_never_reported() {
    let start = json!({ "Role": "W", "Prompt": "Go" });
    let more = json!({ "Recipient": "child", "Message": "More" });
    for stop in LiveStop::ALL {
        for resumes in [false, true] {
            for polls_first in [false, true] {
                let case = format!("{stop:?}, resumes {resumes}, polls first {polls_first}");
                let temp = home::Home::empty();
                let reader = temp.reader();
                let (mut adapter, _) = open_session("1.6.4", None, "parent");
                let start_steps = tool_steps("invoke_subagent", &start, &started_output("child"));
                append_steps(&temp, "parent", &start_steps);
                feed_live_text(&mut adapter, "parent", 2);
                let mut expected = vec!["child started"];
                if resumes {
                    append_steps(&temp, "parent", &[message_step("child", "Done")]);
                    let events = adapter.poll_child_work(&reader).unwrap();
                    assert_eq!(
                        lifecycle(&events),
                        ["child started", "child completed"],
                        "{case}"
                    );
                    append_steps(&temp, "parent", &tool_steps("send_message", &more, "Sent."));
                    feed_live_text(&mut adapter, "parent", 5);
                    expected.clear();
                }
                if polls_first {
                    let events = adapter.poll_child_work(&reader).unwrap();
                    assert_eq!(lifecycle(&events), expected, "{case}");
                    assert_eq!(stop.feed(&mut adapter, "stop"), ["child stopped"], "{case}");
                    expected.clear();
                } else {
                    assert_eq!(stop.feed(&mut adapter, "stop"), [""; 0], "{case}");
                    expected.push("child stopped");
                }
                append_steps(&temp, "parent", &stop.steps());
                let events = adapter.poll_child_work(&reader).unwrap();
                assert_eq!(lifecycle(&events), expected, "{case}");
                assert_eq!(stop.feed(&mut adapter, "again"), [""; 0], "{case}");
            }
        }
    }
}

/// Everything that lets a poll wait for live output: agy reports each Subagent call live, in the
/// transcript's order, with the same arguments and outcome, but doesn't name the Subagent it
/// started.
#[test]
fn recorded_live_output_reports_every_subagent_step_of_the_transcript() {
    const SESSION: &str = "00000000-0000-4000-8000-000000000001";
    const FIRST: &str = "00000000-0000-4000-8000-000000000004";
    const SECOND: &str = "00000000-0000-4000-8000-000000000009";
    const THIRD: &str = "00000000-0000-4000-8000-000000000011";

    let recorded = Path::new(env!("CARGO_MANIFEST_DIR")).join("fixtures/agy/1.6.4");
    let wire = std::fs::read_to_string(recorded.join("subagents.jsonl")).unwrap();
    let wire: Vec<Value> = wire
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    // The scrubber numbers ids in each file on its own.
    let mut steps = std::fs::read_to_string(recorded.join(format!(
        "home/brain/{SESSION}/.system_generated/logs/transcript_full.jsonl"
    )))
    .unwrap();
    for (scrubbed, id) in [
        ("00000000-0000-4000-8000-000000000001", FIRST),
        ("00000000-0000-4000-8000-000000000002", SECOND),
        ("00000000-0000-4000-8000-000000000003", THIRD),
    ] {
        steps = steps.replace(scrubbed, id);
    }
    let steps: Vec<Value> = steps
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();

    let finishes_call = |record: &Value| {
        let update = &record["stdout"]["params"]["update"];
        update["sessionUpdate"] == "tool_call_update"
            && (update["status"] == "completed" || update["status"] == "failed")
    };
    let live_calls: Vec<Value> = wire
        .iter()
        .filter(|record| finishes_call(record))
        .map(|record| &record["stdout"]["params"]["update"])
        .map(|update| json!([update["name"], update["rawInput"], update["status"]]))
        .collect();
    let transcript_calls: Vec<Value> = steps
        .iter()
        .filter_map(|step| Some((step["step_index"].as_u64()?, step["tool_calls"].as_array()?)))
        .flat_map(|(step, calls)| (step + 1..).zip(calls))
        .map(|(result, call)| {
            let result = steps.iter().find(|step| step["step_index"] == result);
            let done = result.unwrap()["status"] == "DONE";
            json!([
                call["name"],
                call["args"],
                if done { "completed" } else { "failed" }
            ])
        })
        .collect();
    assert_eq!(live_calls.len(), 7);
    assert_eq!(live_calls, transcript_calls);

    // Wherever the first poll finds them, the same comes out.
    let cuts = (0..wire.len()).filter(|&record| finishes_call(&wire[record]));
    for reported in cuts.flat_map(|record| [record, record + 1]) {
        for written in 0..=steps.len() {
            let case = format!("{reported} records, {written} steps");
            let temp = home::Home::empty();
            let mut adapter = AgyAdapter::new(
                Path::new("/work"),
                HeadlessSession::New { session_id: None },
            )
            .unwrap();
            let mut events = Vec::new();
            for (reported, written) in [(0..reported, written), (reported..wire.len(), steps.len())]
            {
                for record in &wire[reported] {
                    if let Some(output) = record.get("stdout") {
                        feed_json(&mut adapter, output);
                    } else if let Some(command) = record.get("command") {
                        adapter.handle_command(serde_json::from_value(command.clone()).unwrap());
                    }
                    events.extend(drain_events(&mut adapter));
                }
                temp.write_transcript(SESSION, &steps[..written]);
                events.extend(adapter.poll_child_work(&temp.reader()).unwrap());
            }
            let events = lifecycle(&events);
            assert_eq!(events.len(), 6, "{case}: {events:?}");
            for child in [FIRST, SECOND, THIRD] {
                let of_child = events.iter().filter(|event| event.starts_with(child));
                let of_child: Vec<&str> = of_child
                    .map(|event| event.rsplit(' ').next().unwrap())
                    .collect();
                assert_eq!(of_child, ["started", "stopped"], "{case}: {events:?}");
            }
        }
    }
}

#[test]
fn idle_subagent_completes_with_response_and_is_not_stopped_later() {
    let start = json!({ "Role": "W", "Prompt": "Go" });
    for stop in LiveStop::ALL {
        for wrapped in [true, false] {
            let case = format!("{stop:?}, wrapped {wrapped}");
            let temp = home::Home::empty();
            let reader = temp.reader();
            let (mut adapter, _) = open_session("1.6.4", None, "parent");
            feed_live_tool(
                &mut adapter,
                "parent",
                "call",
                "invoke_subagent",
                &start,
                "",
            );
            let _ = drain_events(&mut adapter);
            let start_steps = tool_steps("invoke_subagent", &start, &started_output("child"));
            append_steps(&temp, "parent", &start_steps);
            append_steps(&temp, "child", &[message_step("parent", "Go")]);
            assert_eq!(
                poll_and_restore(&mut adapter, &reader),
                ["child started"],
                "{case}"
            );

            let report = if wrapped {
                idle_report_step("child", "All done.")
            } else {
                message_step(
                    "system",
                    "Subagent child has gone idle. This was the subagent's most recent response: All done.",
                )
            };
            append_steps(&temp, "parent", &[report]);
            assert_eq!(
                poll_and_restore(&mut adapter, &reader),
                ["child completed: All done."],
                "{case}"
            );

            assert_eq!(stop.feed(&mut adapter, "stop"), [""; 0], "{case}");
            append_steps(&temp, "parent", &stop.steps());
            assert_eq!(poll_and_restore(&mut adapter, &reader), [""; 0], "{case}");
        }
    }
}

fn start_nested_idle_session(temp: &home::Home) -> (AgyAdapter, AgyReader) {
    let (mut adapter, reader) = session_with_nested(temp, true);
    append_steps(temp, "child", &[idle_report_step("nested", "NESTED-1")]);
    assert_eq!(
        poll_and_restore(&mut adapter, &reader),
        ["nested completed: NESTED-1"]
    );
    (adapter, reader)
}

#[test]
fn nested_idle_subagent_completes_and_is_not_stopped_later() {
    for stop in LiveStop::ALL {
        let case = format!("{stop:?}");
        let temp = home::Home::empty();
        let (mut adapter, reader) = start_nested_idle_session(&temp);

        assert_eq!(stop.feed(&mut adapter, "stop"), ["child stopped"], "{case}");
        append_steps(&temp, "parent", &stop.steps());
        assert_eq!(poll_and_restore(&mut adapter, &reader), [""; 0], "{case}");
    }
}

#[test]
fn root_messaged_nested_subagent_reports_idle_again() {
    let followup = json!({ "Recipient": "nested", "Message": "Follow up" });
    let temp = home::Home::empty();
    let (mut adapter, reader) = start_nested_idle_session(&temp);

    // Root messages the idle nested Subagent; its plain-text answer goes to `child` as a second
    // idle report even though `child` never saw the `send_message`.
    feed_live_tool(
        &mut adapter,
        "parent",
        "send",
        "send_message",
        &followup,
        "Sent.",
    );
    let _ = drain_events(&mut adapter);
    append_steps(
        &temp,
        "parent",
        &tool_steps("send_message", &followup, "Sent."),
    );
    append_steps(&temp, "nested", &[message_step("parent", "Follow up")]);
    append_steps(&temp, "child", &[idle_report_step("nested", "NESTED-2")]);
    assert_eq!(
        poll_and_restore(&mut adapter, &reader),
        ["nested completed: NESTED-2"]
    );
}

#[test]
fn direct_message_followed_by_idle_report_does_not_complete_twice_across_polls() {
    let start = json!({ "Role": "W", "Prompt": "Go" });
    let temp = home::Home::empty();
    let reader = temp.reader();
    let (mut adapter, _) = open_session("1.6.4", None, "parent");
    feed_live_tool(
        &mut adapter,
        "parent",
        "call",
        "invoke_subagent",
        &start,
        "",
    );
    let _ = drain_events(&mut adapter);
    append_steps(
        &temp,
        "parent",
        &tool_steps("invoke_subagent", &start, &started_output("child")),
    );
    append_steps(&temp, "child", &[message_step("parent", "Go")]);
    assert_eq!(poll_and_restore(&mut adapter, &reader), ["child started"]);

    append_steps(&temp, "parent", &[message_step("child", "Direct answer")]);
    assert_eq!(
        poll_and_restore(&mut adapter, &reader),
        ["child completed: Direct answer"]
    );

    append_steps(&temp, "parent", &[idle_report_step("child", "Trailing")]);
    assert_eq!(poll_and_restore(&mut adapter, &reader), [""; 0]);
    assert_eq!(LiveStop::KillAll.feed(&mut adapter, "stop"), [""; 0]);
}

/// A nested Subagent that answered before a live stop (`kill`, `kill_all` or interrupt) — via a
/// direct `send_message` or an idle report — has its unread answer emitted by a later poll, even
/// after state save/restore and regardless of whether the answer or the parent's stop steps reach
/// disk first. The same holds when live output omits the stop and only the parent transcript has it.
#[test]
fn a_stop_keeps_the_unread_answer_of_a_nested_subagent() {
    #[derive(Debug, Clone, Copy, PartialEq)]
    enum AnswerTiming {
        BeforePoll,
        AfterParentStopPoll,
        BeforeParentStopSteps,
    }
    let timings = [
        AnswerTiming::BeforePoll,
        AnswerTiming::AfterParentStopPoll,
        AnswerTiming::BeforeParentStopSteps,
    ];
    for stop in LiveStop::ALL {
        for idle_report in [false, true] {
            for timing in timings {
                let case = format!("{stop:?}, idle_report {idle_report}, {timing:?}");
                let temp = home::Home::empty();
                let (mut adapter, reader) = session_with_nested(&temp, true);
                let answer = if idle_report {
                    idle_report_step("nested", "Done")
                } else {
                    message_step("nested", "Done")
                };
                if timing != AnswerTiming::AfterParentStopPoll {
                    append_steps(&temp, "child", std::slice::from_ref(&answer));
                }

                assert_eq!(
                    stop.feed(&mut adapter, "stop"),
                    ["nested stopped", "child stopped"],
                    "{case}"
                );
                // Save and restore between the live stop and the polls.
                let blob = adapter.save_state().unwrap();
                adapter = AgyAdapter::restore_state(&blob).unwrap();

                match timing {
                    AnswerTiming::BeforePoll => {
                        append_steps(&temp, "parent", &stop.steps());
                        assert_eq!(
                            poll_and_restore(&mut adapter, &reader),
                            ["nested completed: Done"],
                            "{case}"
                        );
                    }
                    AnswerTiming::AfterParentStopPoll => {
                        append_steps(&temp, "parent", &stop.steps());
                        assert_eq!(poll_and_restore(&mut adapter, &reader), [""; 0], "{case}");
                        append_steps(&temp, "child", std::slice::from_ref(&answer));
                        assert_eq!(
                            poll_and_restore(&mut adapter, &reader),
                            ["nested completed: Done"],
                            "{case}"
                        );
                    }
                    AnswerTiming::BeforeParentStopSteps => {
                        assert_eq!(
                            poll_and_restore(&mut adapter, &reader),
                            ["nested completed: Done"],
                            "{case}"
                        );
                        append_steps(&temp, "parent", &stop.steps());
                        assert_eq!(poll_and_restore(&mut adapter, &reader), [""; 0], "{case}");
                    }
                }
                assert_nothing_runs(&mut adapter, &reader, &temp, &case);
            }
        }
    }

    // Transcript-only stops (`kill` and `kill_all` left out by live output) keep the unread nested
    // answer too, both when read in the same poll and when the answer flushes in a later poll.
    for stop in [LiveStop::Kill, LiveStop::KillAll] {
        for same_poll in [true, false] {
            let case = format!("transcript-only {stop:?}, same_poll {same_poll}");
            let temp = home::Home::empty();
            let (mut adapter, reader) = session_with_nested(&temp, true);
            if same_poll {
                append_steps(&temp, "child", &[message_step("nested", "Done")]);
            }
            append_steps(&temp, "parent", &stop.steps());
            feed_live_text(&mut adapter, "parent", 20);
            if same_poll {
                assert_eq!(
                    poll_and_restore(&mut adapter, &reader),
                    ["nested completed: Done", "child stopped"],
                    "{case}"
                );
            } else {
                assert_eq!(
                    poll_and_restore(&mut adapter, &reader),
                    ["nested stopped", "child stopped"],
                    "{case}"
                );
                append_steps(&temp, "child", &[message_step("nested", "Done")]);
                assert_eq!(
                    poll_and_restore(&mut adapter, &reader),
                    ["nested completed: Done"],
                    "{case}"
                );
            }
            assert_nothing_runs(&mut adapter, &reader, &temp, &case);
        }
    }
}

/// An earlier run's unread answer must not replace the `Stopped` of a later run started by either
/// `child` or `parent` before a live stop (`kill`, `kill_all` or interrupt), across poll splits.
/// When the later run also answered before the stop, both answers are emitted with no trailing
/// `Stopped`.
#[test]
fn an_earlier_nested_answer_does_not_replace_the_stopped_of_a_later_run() {
    let more = json!({ "Recipient": "nested", "Message": "More" });
    let send_steps = tool_steps("send_message", &more, "Sent.");

    // Case 1: `child` starts Run 2 via `send_message(nested)` after Run 1 answered `"First"`.
    for stop in LiveStop::ALL {
        for second_answered in [false, true] {
            for split_child in [false, true] {
                let case = format!(
                    "child resume, {stop:?}, second {second_answered}, split {split_child}"
                );
                let temp = home::Home::empty();
                let (mut adapter, reader) = session_with_nested(&temp, true);
                append_steps(&temp, "child", &[message_step("nested", "First")]);
                if !split_child {
                    append_steps(&temp, "child", &send_steps);
                    if second_answered {
                        append_steps(&temp, "child", &[message_step("nested", "Second")]);
                    }
                }
                assert_eq!(
                    stop.feed(&mut adapter, "stop"),
                    ["nested stopped", "child stopped"],
                    "{case}"
                );
                append_steps(&temp, "parent", &stop.steps());

                let mut polled = poll_and_restore(&mut adapter, &reader);
                if split_child {
                    append_steps(&temp, "child", &send_steps);
                    polled.extend(poll_and_restore(&mut adapter, &reader));
                    if second_answered {
                        append_steps(&temp, "child", &[message_step("nested", "Second")]);
                        polled.extend(poll_and_restore(&mut adapter, &reader));
                    }
                }

                let expected: &[&str] = if second_answered {
                    if split_child {
                        &[
                            "nested completed: First",
                            "nested stopped",
                            "nested completed: Second",
                        ]
                    } else {
                        &["nested completed: First", "nested completed: Second"]
                    }
                } else {
                    &["nested completed: First", "nested stopped"]
                };
                assert_eq!(polled, expected, "{case}");
                assert_nothing_runs(&mut adapter, &reader, &temp, &case);
            }
        }
    }

    // Case 2: `parent` starts Run 2 via `send_message(nested)` after Run 1 answered `"First"`.
    #[derive(Debug, Clone, Copy)]
    enum ParentSplit {
        AllTogether,
        ChildBeforeParent,
        ParentBeforeChild,
        SendBeforeStop,
    }
    for stop in LiveStop::ALL {
        for second_answered in [false, true] {
            for split in [
                ParentSplit::AllTogether,
                ParentSplit::ChildBeforeParent,
                ParentSplit::ParentBeforeChild,
                ParentSplit::SendBeforeStop,
            ] {
                let case = format!("parent resume, {stop:?}, second {second_answered}, {split:?}");
                let temp = home::Home::empty();
                let (mut adapter, reader) = session_with_nested(&temp, true);
                feed_live_tool(
                    &mut adapter,
                    "parent",
                    "send-r2",
                    "send_message",
                    &more,
                    "Sent.",
                );
                let _ = drain_events(&mut adapter);
                assert_eq!(
                    stop.feed(&mut adapter, "stop"),
                    ["nested stopped", "child stopped"],
                    "{case}"
                );
                if stop == LiveStop::Interrupt {
                    send_prompt(&mut adapter, "next", "Go on");
                    let _ = drain_events(&mut adapter);
                }

                let mut child_answers = vec![message_step("nested", "First")];
                if second_answered {
                    child_answers.push(message_step("nested", "Second"));
                }

                let mut polled = Vec::new();
                match split {
                    ParentSplit::AllTogether => {
                        append_steps(&temp, "child", &child_answers);
                        append_steps(&temp, "parent", &send_steps);
                        append_steps(&temp, "parent", &stop.steps());
                        polled.extend(poll_and_restore(&mut adapter, &reader));
                    }
                    ParentSplit::ChildBeforeParent => {
                        append_steps(&temp, "child", &child_answers);
                        polled.extend(poll_and_restore(&mut adapter, &reader));
                        append_steps(&temp, "parent", &send_steps);
                        append_steps(&temp, "parent", &stop.steps());
                        polled.extend(poll_and_restore(&mut adapter, &reader));
                    }
                    ParentSplit::ParentBeforeChild => {
                        append_steps(&temp, "parent", &send_steps);
                        append_steps(&temp, "parent", &stop.steps());
                        polled.extend(poll_and_restore(&mut adapter, &reader));
                        append_steps(&temp, "child", &child_answers);
                        polled.extend(poll_and_restore(&mut adapter, &reader));
                    }
                    ParentSplit::SendBeforeStop => {
                        append_steps(&temp, "child", &child_answers);
                        append_steps(&temp, "parent", &send_steps);
                        polled.extend(poll_and_restore(&mut adapter, &reader));
                        append_steps(&temp, "parent", &stop.steps());
                        polled.extend(poll_and_restore(&mut adapter, &reader));
                    }
                }

                let expected: &[&str] = if second_answered {
                    &["nested completed: First", "nested completed: Second"]
                } else {
                    &["nested completed: First", "nested stopped"]
                };
                assert_eq!(polled, expected, "{case}");
                assert_nothing_runs(&mut adapter, &reader, &temp, &case);
            }
        }
    }

    // Case 3: `nested` was already idle before `parent` started Run 2 and Run 2 answered before
    // the live stop — `child` polled before `parent` reaches `send_message` + `stop`.
    for stop in LiveStop::ALL {
        let case = format!("idle nested parent resume, {stop:?}");
        let temp = home::Home::empty();
        let (mut adapter, reader) = session_with_nested(&temp, false);
        feed_live_tool(
            &mut adapter,
            "parent",
            "send-r2",
            "send_message",
            &more,
            "Sent.",
        );
        let _ = drain_events(&mut adapter);
        assert_eq!(
            stop.feed(&mut adapter, "stop"),
            ["nested stopped", "child stopped"],
            "{case}"
        );
        append_steps(&temp, "child", &[message_step("nested", "Second")]);
        assert_eq!(
            poll_and_restore(&mut adapter, &reader),
            ["nested completed: Second"],
            "{case}"
        );
        append_steps(&temp, "parent", &send_steps);
        append_steps(&temp, "parent", &stop.steps());
        assert_eq!(poll_and_restore(&mut adapter, &reader), [""; 0], "{case}");
        assert_nothing_runs(&mut adapter, &reader, &temp, &case);
    }
}

/// A stop report written by `agy` in `child`'s transcript (`manage_subagents` kill/kill_all or a
/// stop notice) does not emit a second `Stopped` after a live stop already reported it, and any
/// `Completed` after `child`'s own kill in `child`'s transcript stays suppressed.
#[test]
fn a_nested_stop_report_in_child_transcript_does_not_produce_a_second_stopped() {
    let kill_nested = json!({ "Action": "kill", "ConversationIds": ["nested"] });
    let kill_all = LiveStop::KillAll.args();
    let more = json!({ "Recipient": "nested", "Message": "More" });
    let stop_notice = message_step("system", "All your subagents were stopped.");

    for stop in LiveStop::ALL {
        for (label, child_stop) in [
            (
                "child kill",
                tool_steps("manage_subagents", &kill_nested, "Killed.").to_vec(),
            ),
            (
                "child kill_all",
                tool_steps("manage_subagents", &kill_all, "Killed.").to_vec(),
            ),
            ("stop notice", vec![stop_notice.clone()]),
        ] {
            let case = format!("{stop:?}, {label}");
            let temp = home::Home::empty();
            let (mut adapter, reader) = session_with_nested(&temp, true);
            assert_eq!(
                stop.feed(&mut adapter, "stop"),
                ["nested stopped", "child stopped"],
                "{case}"
            );
            append_steps(&temp, "parent", &stop.steps());
            append_steps(&temp, "child", &child_stop);
            // A stray report after `child`'s own stop in `child`'s transcript is ignored.
            append_steps(
                &temp,
                "child",
                &[message_step("nested", "After child stop")],
            );
            assert_eq!(poll_and_restore(&mut adapter, &reader), [""; 0], "{case}");
            assert_nothing_runs(&mut adapter, &reader, &temp, &case);
        }

        // If `nested` answered `"First"`, `child` resumed it and then killed it before the live
        // stop, polling emits `"First"` followed by one `"nested stopped"`.
        let case = format!("{stop:?}, answer then child resume then child kill");
        let temp = home::Home::empty();
        let (mut adapter, reader) = session_with_nested(&temp, true);
        assert_eq!(
            stop.feed(&mut adapter, "stop"),
            ["nested stopped", "child stopped"],
            "{case}"
        );
        append_steps(&temp, "parent", &stop.steps());
        append_steps(&temp, "child", &[message_step("nested", "First")]);
        append_steps(&temp, "child", &tool_steps("send_message", &more, "Sent."));
        append_steps(
            &temp,
            "child",
            &tool_steps("manage_subagents", &kill_nested, "Killed."),
        );
        assert_eq!(
            poll_and_restore(&mut adapter, &reader),
            ["nested completed: First", "nested stopped"],
            "{case}"
        );
        assert_nothing_runs(&mut adapter, &reader, &temp, &case);
    }
}

/// Two levels down (`deep` under `nested` under `child`): unread answers before a parent live stop
/// or before `child`'s transcript kill of `nested` are emitted, while a later unanswered run of
/// `deep` still ends `Stopped`.
#[test]
fn a_stop_keeps_the_unread_answer_of_a_deep_subagent() {
    let more_deep = json!({ "Recipient": "deep", "Message": "More" });
    let kill_nested = json!({ "Action": "kill", "ConversationIds": ["nested"] });

    for stop in LiveStop::ALL {
        let case = format!("deep live {stop:?}");
        let temp = home::Home::empty();
        let (mut adapter, reader) = session_with_deep(&temp, true);
        append_steps(&temp, "nested", &[message_step("deep", "Deep done")]);
        assert_eq!(
            stop.feed(&mut adapter, "stop"),
            ["deep stopped", "nested stopped", "child stopped"],
            "{case}"
        );
        append_steps(&temp, "parent", &stop.steps());
        assert_eq!(
            poll_and_restore(&mut adapter, &reader),
            ["deep completed: Deep done"],
            "{case}"
        );
        assert_nothing_runs(&mut adapter, &reader, &temp, &case);
    }

    // `child` kills `nested` in `child`'s transcript before `nested`'s transcript flushes `deep`'s
    // pre-kill answer (and an optional later unanswered `send_message(deep)`).
    for has_second_run in [false, true] {
        let case = format!("child kills nested, second run {has_second_run}");
        let temp = home::Home::empty();
        let (mut adapter, reader) = session_with_deep(&temp, true);
        append_steps(
            &temp,
            "child",
            &tool_steps("manage_subagents", &kill_nested, "Killed."),
        );
        assert_eq!(
            poll_and_restore(&mut adapter, &reader),
            ["deep stopped", "nested stopped"],
            "{case}"
        );
        append_steps(&temp, "nested", &[message_step("deep", "Deep 1")]);
        if has_second_run {
            append_steps(
                &temp,
                "nested",
                &tool_steps("send_message", &more_deep, "Sent."),
            );
        }
        let expected: &[&str] = if has_second_run {
            &["deep completed: Deep 1", "deep stopped"]
        } else {
            &["deep completed: Deep 1"]
        };
        assert_eq!(poll_and_restore(&mut adapter, &reader), expected, "{case}");
        assert_eq!(
            LiveStop::KillAll.feed(&mut adapter, "again"),
            ["child stopped"],
            "{case}"
        );
    }
}

/// Two consecutive live stops with an unread Run 1 answer before Stop 1:
/// - When `parent` sends an undelivered `send_message(nested)` directly after Stop 1 (while
///   `nested` is cut off), Stop 2 emits nothing and Run 1's unread answer stays `Completed` with
///   no trailing `Stopped` (`stopped_nested_runs` is not incremented).
/// - When `parent` resumes `child` and `child` genuinely resumes `nested` for Run 2 before
///   Stop 2, Run 1's answer still emits before Run 2's `Stopped`.
#[test]
fn two_consecutive_live_stops_keep_later_stopped_after_earlier_nested_answer() {
    let more_nested = json!({ "Recipient": "nested", "Message": "Run 2" });

    // Undelivered root `send_message(nested)` after Stop 1: starts no run and increments no
    // `stopped_nested_runs` balance.
    let temp = home::Home::empty();
    let (mut adapter, reader) = session_with_nested(&temp, true);
    assert_eq!(
        LiveStop::Interrupt.feed(&mut adapter, "stop-1"),
        ["nested stopped", "child stopped"]
    );
    send_prompt(&mut adapter, "next", "Go on");
    let _ = drain_events(&mut adapter);
    feed_live_tool(
        &mut adapter,
        "parent",
        "send-r2",
        "send_message",
        &more_nested,
        "Sent.",
    );
    let _ = drain_events(&mut adapter);
    assert_eq!(LiveStop::KillAll.feed(&mut adapter, "stop-2"), [""; 0]);
    append_steps(&temp, "parent", &LiveStop::Interrupt.steps());
    append_steps(
        &temp,
        "parent",
        &tool_steps("send_message", &more_nested, "Sent."),
    );
    append_steps(&temp, "parent", &LiveStop::KillAll.steps());
    append_steps(&temp, "child", &[message_step("nested", "Run 1")]);
    assert_eq!(
        poll_and_restore(&mut adapter, &reader),
        ["nested completed: Run 1"]
    );
    assert_nothing_runs(&mut adapter, &reader, &temp, "after ignored root send");

    // Genuine Run 2 started by `child` after Stop 1: Run 1's unread answer does not replace
    // Stop 2's `Stopped`.
    let temp = home::Home::empty();
    let (mut adapter, reader) = session_with_nested(&temp, true);
    assert_eq!(
        LiveStop::Interrupt.feed(&mut adapter, "stop-1"),
        ["nested stopped", "child stopped"]
    );
    send_prompt(&mut adapter, "next", "Go on");
    let _ = drain_events(&mut adapter);
    append_steps(&temp, "parent", &LiveStop::Interrupt.steps());
    message_from_parent(&mut adapter, &temp, "child");
    append_steps(&temp, "child", &[message_step("nested", "Run 1")]);
    append_steps(
        &temp,
        "child",
        &tool_steps("send_message", &more_nested, "Sent."),
    );
    assert_eq!(
        poll_and_restore(&mut adapter, &reader),
        ["nested completed: Run 1"]
    );
    assert_eq!(
        LiveStop::KillAll.feed(&mut adapter, "stop-2"),
        ["nested stopped", "child stopped"]
    );
    append_steps(&temp, "parent", &LiveStop::KillAll.steps());
    assert_eq!(poll_and_restore(&mut adapter, &reader), [""; 0]);
    assert_nothing_runs(&mut adapter, &reader, &temp, "after genuine two live stops");
}

/// Idle `nested` is messaged live by `parent`, answers `"Second"`, is killed while idle by
/// `child`, and `parent` live-stops. Reading `child`'s transcript before `parent` flushes
/// `send_message` + `stop` must preserve the negative balance so Poll 2 emits no second stop.
#[test]
fn starter_kill_after_answered_live_parent_message_emits_no_second_stop() {
    let more_nested = json!({ "Recipient": "nested", "Message": "Run 2" });
    let kill_nested = json!({ "Action": "kill", "ConversationIds": ["nested"] });
    for stop in LiveStop::ALL {
        let case = format!("starter kill after answered live parent message, {stop:?}");
        let temp = home::Home::empty();
        let (mut adapter, reader) = session_with_nested(&temp, false);
        feed_live_tool(
            &mut adapter,
            "parent",
            "send-r2",
            "send_message",
            &more_nested,
            "Sent.",
        );
        let _ = drain_events(&mut adapter);
        assert_eq!(
            stop.feed(&mut adapter, "stop"),
            ["nested stopped", "child stopped"],
            "{case}"
        );
        append_steps(&temp, "child", &[message_step("nested", "Second")]);
        append_steps(
            &temp,
            "child",
            &tool_steps("manage_subagents", &kill_nested, "Killed."),
        );
        assert_eq!(
            poll_and_restore(&mut adapter, &reader),
            ["nested completed: Second"],
            "{case}"
        );
        append_steps(
            &temp,
            "parent",
            &tool_steps("send_message", &more_nested, "Sent."),
        );
        append_steps(&temp, "parent", &stop.steps());
        assert_eq!(poll_and_restore(&mut adapter, &reader), [""; 0], "{case}");
        assert_nothing_runs(&mut adapter, &reader, &temp, &case);
    }
}

/// One poll reads `nested`'s start, Run 1's answer, `parent`'s `send_message`(s), and `parent`'s
/// stop (`messaged_with_start` ends with `begun > answered` and `nested` stopped).
#[test]
fn messaged_with_start_keeps_nested_stop_tracking_across_polls() {
    let more_nested = json!({ "Recipient": "nested", "Message": "Run 2" });
    let kill_nested = json!({ "Action": "kill", "ConversationIds": ["nested"] });
    for stop in LiveStop::ALL {
        let case = format!("messaged_with_start followed by child stop report, {stop:?}");
        let temp = home::Home::empty();
        let (mut adapter, reader) = session_with_unread_message(&temp, &["First"], true);
        assert_eq!(stop.feed(&mut adapter, "stop"), [""; 0], "{case}");
        append_steps(&temp, "parent", &stop.steps());
        assert_eq!(
            poll_and_restore(&mut adapter, &reader),
            [
                "child started",
                "nested started",
                "nested completed: First",
                "nested stopped",
                "child stopped",
            ],
            "{case}"
        );
        append_steps(
            &temp,
            "child",
            &tool_steps("send_message", &more_nested, "Sent."),
        );
        append_steps(
            &temp,
            "child",
            &tool_steps("manage_subagents", &kill_nested, "Killed."),
        );
        assert_eq!(poll_and_restore(&mut adapter, &reader), [""; 0], "{case}");
        assert_nothing_runs(&mut adapter, &reader, &temp, &case);

        let case = format!("messaged_with_start keeps balance=2 across polls, {stop:?}");
        let temp = home::Home::empty();
        let (mut adapter, reader) = session_with_unread_message(&temp, &["First"], true);
        message_from_parent(&mut adapter, &temp, "nested");
        assert_eq!(stop.feed(&mut adapter, "stop"), [""; 0], "{case}");
        append_steps(&temp, "parent", &stop.steps());
        assert_eq!(
            poll_and_restore(&mut adapter, &reader),
            [
                "child started",
                "nested started",
                "nested completed: First",
                "nested stopped",
                "child stopped",
            ],
            "{case}"
        );
        append_steps(&temp, "child", &[message_step("nested", "Second")]);
        assert_eq!(
            poll_and_restore(&mut adapter, &reader),
            ["nested completed: Second", "nested stopped"],
            "{case}"
        );
        assert_nothing_runs(&mut adapter, &reader, &temp, &case);
    }
}

/// Like [`messaged_with_start_keeps_nested_stop_tracking_across_polls`], except the parent live
/// stop (`kill` or `kill_all`, whose transcript steps have not flushed yet) stays in `unread_live`
/// across Poll 1 and flushes in a later poll. (`Interrupt` has no transcript steps after a flushed
/// `send_message`, so it reaches in Poll 1; an unread `Interrupt` behind an unflushed
/// `send_message` is covered in
/// [`live_send_before_unread_nested_start_keeps_tracking_across_live_stop`].)
#[test]
fn messaged_with_start_with_unflushed_live_stop_keeps_tracking_across_polls() {
    let more_nested = json!({ "Recipient": "nested", "Message": "Run 2" });
    let kill_nested = json!({ "Action": "kill", "ConversationIds": ["nested"] });

    for stop in [LiveStop::Kill, LiveStop::KillAll] {
        // 1 send + "First" in Poll 1, stop.steps() in Poll 2, starter send + kill in Poll 3 -> no
        // duplicate `Stopped`.
        let case = format!("unflushed live stop, 1 send then child kill, {stop:?}");
        let temp = home::Home::empty();
        let (mut adapter, reader) = session_with_unread_message(&temp, &["First"], true);
        assert_eq!(stop.feed(&mut adapter, "stop"), [""; 0], "{case}");
        assert_eq!(
            poll_and_restore(&mut adapter, &reader),
            ["child started", "nested started", "nested completed: First"],
            "{case}"
        );
        append_steps(&temp, "parent", &stop.steps());
        assert_eq!(
            poll_and_restore(&mut adapter, &reader),
            ["nested stopped", "child stopped"],
            "{case}"
        );
        append_steps(
            &temp,
            "child",
            &tool_steps("send_message", &more_nested, "Sent."),
        );
        append_steps(
            &temp,
            "child",
            &tool_steps("manage_subagents", &kill_nested, "Killed."),
        );
        assert_eq!(poll_and_restore(&mut adapter, &reader), [""; 0], "{case}");
        assert_nothing_runs(&mut adapter, &reader, &temp, &case);

        // 2 sends + "First" in Poll 1, stop.steps() in Poll 2, "Second" in Poll 3 -> Run 3 stays
        // `Stopped`.
        let case = format!("unflushed live stop, 2 sends then Second after stop, {stop:?}");
        let temp = home::Home::empty();
        let (mut adapter, reader) = session_with_unread_message(&temp, &["First"], true);
        message_from_parent(&mut adapter, &temp, "nested");
        assert_eq!(stop.feed(&mut adapter, "stop"), [""; 0], "{case}");
        assert_eq!(
            poll_and_restore(&mut adapter, &reader),
            ["child started", "nested started", "nested completed: First"],
            "{case}"
        );
        append_steps(&temp, "parent", &stop.steps());
        assert_eq!(
            poll_and_restore(&mut adapter, &reader),
            ["nested stopped", "child stopped"],
            "{case}"
        );
        append_steps(&temp, "child", &[message_step("nested", "Second")]);
        assert_eq!(
            poll_and_restore(&mut adapter, &reader),
            ["nested completed: Second", "nested stopped"],
            "{case}"
        );
        assert_nothing_runs(&mut adapter, &reader, &temp, &case);

        // 2 sends + "First" in Poll 1, "Second" in Poll 2 before stop.steps() flushes in Poll 3 ->
        // Run 3 still emits `nested stopped` in Poll 3.
        let case = format!("unflushed live stop, 2 sends then Second before stop, {stop:?}");
        let temp = home::Home::empty();
        let (mut adapter, reader) = session_with_unread_message(&temp, &["First"], true);
        message_from_parent(&mut adapter, &temp, "nested");
        assert_eq!(stop.feed(&mut adapter, "stop"), [""; 0], "{case}");
        assert_eq!(
            poll_and_restore(&mut adapter, &reader),
            ["child started", "nested started", "nested completed: First"],
            "{case}"
        );
        append_steps(&temp, "child", &[message_step("nested", "Second")]);
        assert_eq!(
            poll_and_restore(&mut adapter, &reader),
            ["nested completed: Second"],
            "{case}"
        );
        append_steps(&temp, "parent", &stop.steps());
        assert_eq!(
            poll_and_restore(&mut adapter, &reader),
            ["nested stopped", "child stopped"],
            "{case}"
        );
        assert_nothing_runs(&mut adapter, &reader, &temp, &case);

        // 1 send + no "First" in Poll 1 (balance=2), stop.steps() in Poll 2, "First" in Poll 3 ->
        // Run 2 stays `Stopped`.
        let case = format!("unflushed live stop, 1 send no First in Poll 1, {stop:?}");
        let temp = home::Home::empty();
        let (mut adapter, reader) = session_with_unread_message(&temp, &[], true);
        assert_eq!(stop.feed(&mut adapter, "stop"), [""; 0], "{case}");
        assert_eq!(
            poll_and_restore(&mut adapter, &reader),
            ["child started", "nested started"],
            "{case}"
        );
        append_steps(&temp, "parent", &stop.steps());
        assert_eq!(
            poll_and_restore(&mut adapter, &reader),
            ["nested stopped", "child stopped"],
            "{case}"
        );
        append_steps(&temp, "child", &[message_step("nested", "First")]);
        assert_eq!(
            poll_and_restore(&mut adapter, &reader),
            ["nested completed: First", "nested stopped"],
            "{case}"
        );
        assert_nothing_runs(&mut adapter, &reader, &temp, &case);

        // 1 send + no "First" in Poll 1, starter kill in Poll 2 before stop.steps() in Poll 3 ->
        // `nested stopped` is emitted once in Poll 2 and not duplicated in Poll 3.
        let case = format!("unflushed live stop, starter kill before stop steps, {stop:?}");
        let temp = home::Home::empty();
        let (mut adapter, reader) = session_with_unread_message(&temp, &[], true);
        assert_eq!(stop.feed(&mut adapter, "stop"), [""; 0], "{case}");
        assert_eq!(
            poll_and_restore(&mut adapter, &reader),
            ["child started", "nested started"],
            "{case}"
        );
        append_steps(
            &temp,
            "child",
            &tool_steps("manage_subagents", &kill_nested, "Killed."),
        );
        assert_eq!(
            poll_and_restore(&mut adapter, &reader),
            ["nested stopped"],
            "{case}"
        );
        append_steps(&temp, "parent", &stop.steps());
        assert_eq!(
            poll_and_restore(&mut adapter, &reader),
            ["child stopped"],
            "{case}"
        );
        assert_nothing_runs(&mut adapter, &reader, &temp, &case);

        // 1 send + "First" in Poll 1, starter kill (without mapper SubagentFinished::Stopped) in
        // Poll 2 before stop.steps() in Poll 3 -> emitted once in Poll 2, not duplicated in Poll 3.
        let case =
            format!("unflushed live stop, starter kill after First before stop steps, {stop:?}");
        let temp = home::Home::empty();
        let (mut adapter, reader) = session_with_unread_message(&temp, &["First"], true);
        assert_eq!(stop.feed(&mut adapter, "stop"), [""; 0], "{case}");
        assert_eq!(
            poll_and_restore(&mut adapter, &reader),
            ["child started", "nested started", "nested completed: First"],
            "{case}"
        );
        append_steps(
            &temp,
            "child",
            &tool_steps("manage_subagents", &kill_nested, "Killed."),
        );
        assert_eq!(
            poll_and_restore(&mut adapter, &reader),
            ["nested stopped"],
            "{case}"
        );
        append_steps(&temp, "parent", &stop.steps());
        assert_eq!(
            poll_and_restore(&mut adapter, &reader),
            ["child stopped"],
            "{case}"
        );
        assert_nothing_runs(&mut adapter, &reader, &temp, &case);
    }
}

/// 100%-live `send_message(nested)` and live stop arrive before `Start(nested)` is polled and
/// before `parent` flushes them: Poll 1 reads `Start(nested)` + `"First"` via
/// `register_messaged_starts`, Poll 2 reads `send_message`(s) + `stop.steps()`, and Poll 3 must
/// neither duplicate `Stopped` nor drop a later run's `Stopped`.
#[test]
fn live_send_before_unread_nested_start_keeps_tracking_across_live_stop() {
    let more = json!({ "Recipient": "nested", "Message": "More" });
    let kill_nested = json!({ "Action": "kill", "ConversationIds": ["nested"] });
    let send_steps = tool_steps("send_message", &more, "Sent.");

    for stop in LiveStop::ALL {
        // 1 unflushed live send: Poll 3 starter stop report must not emit a duplicate `Stopped`.
        let case = format!("1 unflushed live send before Start(nested), {stop:?}");
        let temp = home::Home::empty();
        let (mut adapter, reader) = session_with_unread_start(&temp, &["First"]);
        feed_live_tool(
            &mut adapter,
            "parent",
            "send-1",
            "send_message",
            &more,
            "Sent.",
        );
        let _ = drain_events(&mut adapter);
        assert_eq!(stop.feed(&mut adapter, "stop"), [""; 0], "{case}");
        assert_eq!(
            poll_and_restore(&mut adapter, &reader),
            ["child started", "nested started", "nested completed: First"],
            "{case}"
        );
        append_steps(&temp, "parent", &send_steps);
        append_steps(&temp, "parent", &stop.steps());
        assert_eq!(
            poll_and_restore(&mut adapter, &reader),
            ["nested stopped", "child stopped"],
            "{case}"
        );
        append_steps(&temp, "child", &send_steps);
        append_steps(
            &temp,
            "child",
            &tool_steps("manage_subagents", &kill_nested, "Killed."),
        );
        assert_eq!(poll_and_restore(&mut adapter, &reader), [""; 0], "{case}");
        assert_nothing_runs(&mut adapter, &reader, &temp, &case);

        // 2 unflushed live sends: Poll 3 reading Run 2's "Second" must keep Run 3's `Stopped`.
        let case = format!("2 unflushed live sends before Start(nested), {stop:?}");
        let temp = home::Home::empty();
        let (mut adapter, reader) = session_with_unread_start(&temp, &["First"]);
        feed_live_tool(
            &mut adapter,
            "parent",
            "send-1",
            "send_message",
            &more,
            "Sent.",
        );
        let _ = drain_events(&mut adapter);
        feed_live_tool(
            &mut adapter,
            "parent",
            "send-2",
            "send_message",
            &more,
            "Sent.",
        );
        let _ = drain_events(&mut adapter);
        assert_eq!(stop.feed(&mut adapter, "stop"), [""; 0], "{case}");
        assert_eq!(
            poll_and_restore(&mut adapter, &reader),
            ["child started", "nested started", "nested completed: First"],
            "{case}"
        );
        append_steps(&temp, "parent", &send_steps);
        append_steps(&temp, "parent", &send_steps);
        append_steps(&temp, "parent", &stop.steps());
        assert_eq!(
            poll_and_restore(&mut adapter, &reader),
            ["nested stopped", "child stopped"],
            "{case}"
        );
        append_steps(&temp, "child", &[message_step("nested", "Second")]);
        assert_eq!(
            poll_and_restore(&mut adapter, &reader),
            ["nested completed: Second", "nested stopped"],
            "{case}"
        );
        assert_nothing_runs(&mut adapter, &reader, &temp, &case);

        // 1 unflushed live send already answered in Poll 1 ("First" + "Second", balance = -1):
        // Poll 2 reading send + stop must not emit a spurious `nested stopped`.
        let case = format!("1 unflushed live send already answered in Poll 1, {stop:?}");
        let temp = home::Home::empty();
        let (mut adapter, reader) = session_with_unread_start(&temp, &["First", "Second"]);
        feed_live_tool(
            &mut adapter,
            "parent",
            "send-1",
            "send_message",
            &more,
            "Sent.",
        );
        let _ = drain_events(&mut adapter);
        assert_eq!(stop.feed(&mut adapter, "stop"), [""; 0], "{case}");
        assert_eq!(
            poll_and_restore(&mut adapter, &reader),
            [
                "child started",
                "nested started",
                "nested completed: First",
                "nested completed: Second",
            ],
            "{case}"
        );
        append_steps(&temp, "parent", &send_steps);
        append_steps(&temp, "parent", &stop.steps());
        assert_eq!(
            poll_and_restore(&mut adapter, &reader),
            ["child stopped"],
            "{case}"
        );
        assert_nothing_runs(&mut adapter, &reader, &temp, &case);
    }
}

/// Parent `send_message(nested)` call(s) on an idle `nested` are omitted from live output before a
/// live stop: Poll 1 reads `send_message`(s) + `stop.steps()`, and a later poll reading either a
/// starter stop report or an earlier run's answer must preserve nested-stop accounting.
#[test]
fn left_out_parent_send_message_before_live_stop_keeps_tracking_across_polls() {
    let more = json!({ "Recipient": "nested", "Message": "More" });
    let kill_nested = json!({ "Action": "kill", "ConversationIds": ["nested"] });
    let send_steps = tool_steps("send_message", &more, "Sent.");

    for stop in LiveStop::ALL {
        // 1 left-out send: Poll 2 starter stop report must not produce a duplicate `Stopped`.
        let case = format!("1 left-out send then live stop, {stop:?}");
        let temp = home::Home::empty();
        let (mut adapter, reader) = session_with_nested(&temp, false);
        append_steps(&temp, "parent", &send_steps);
        assert_eq!(stop.feed(&mut adapter, "stop"), ["child stopped"], "{case}");
        append_steps(&temp, "parent", &stop.steps());
        feed_live_text(&mut adapter, "parent", 20);
        assert_eq!(
            poll_and_restore(&mut adapter, &reader),
            ["nested stopped"],
            "{case}"
        );
        append_steps(&temp, "child", &send_steps);
        append_steps(
            &temp,
            "child",
            &tool_steps("manage_subagents", &kill_nested, "Killed."),
        );
        assert_eq!(poll_and_restore(&mut adapter, &reader), [""; 0], "{case}");
        assert_nothing_runs(&mut adapter, &reader, &temp, &case);

        // 2 left-out sends: Poll 2 reading Run 2's "Second" must keep Run 3's `Stopped`.
        let case = format!("2 left-out sends then live stop, {stop:?}");
        let temp = home::Home::empty();
        let (mut adapter, reader) = session_with_nested(&temp, false);
        append_steps(&temp, "parent", &send_steps);
        append_steps(&temp, "parent", &send_steps);
        assert_eq!(stop.feed(&mut adapter, "stop"), ["child stopped"], "{case}");
        append_steps(&temp, "parent", &stop.steps());
        feed_live_text(&mut adapter, "parent", 20);
        assert_eq!(
            poll_and_restore(&mut adapter, &reader),
            ["nested stopped"],
            "{case}"
        );
        append_steps(&temp, "child", &[message_step("nested", "Second")]);
        assert_eq!(
            poll_and_restore(&mut adapter, &reader),
            ["nested completed: Second", "nested stopped"],
            "{case}"
        );
        assert_nothing_runs(&mut adapter, &reader, &temp, &case);

        // 1 left-out send flushed with "Second" in Poll 1 while live stop is still unflushed:
        // Poll 1 emits "Second" and Poll 2 reading stop.steps() emits no spurious `nested stopped`.
        let case = format!("1 left-out send answered before stop steps flush, {stop:?}");
        let temp = home::Home::empty();
        let (mut adapter, reader) = session_with_nested(&temp, false);
        append_steps(&temp, "parent", &send_steps);
        assert_eq!(stop.feed(&mut adapter, "stop"), ["child stopped"], "{case}");
        feed_live_text(&mut adapter, "parent", 20);
        append_steps(&temp, "child", &[message_step("nested", "Second")]);
        assert_eq!(
            poll_and_restore(&mut adapter, &reader),
            ["nested completed: Second"],
            "{case}"
        );
        append_steps(&temp, "parent", &stop.steps());
        assert_eq!(poll_and_restore(&mut adapter, &reader), [""; 0], "{case}");
        assert_nothing_runs(&mut adapter, &reader, &temp, &case);
    }
}

/// Regression tests for `messaged_with_start` settling with `count.is_over()` under a pending
/// live stop:
/// - Zero-balance poll split (`"First"` in Poll 1, `"Second"` in Poll 2, `send + stop` in Poll 3)
///   must preserve balance tracking so Poll 3 emits no spurious `nested stopped`.
/// - Same-poll starter `SubagentFinished(Stopped)` with `count.answered > count.begun` must
///   preserve `told_steady == true` so Poll 2 emits no duplicate `nested stopped`.
/// - Same-poll idle starter kill whose synthetic `Stopped` was pruned by `count.is_over()` must
///   record `told_steady == false` so a second unflushed parent `send_message` still emits
///   `nested stopped` in Poll 2.
#[test]
fn messaged_with_start_zero_balance_and_same_poll_starter_stop_under_live_stop() {
    let more = json!({ "Recipient": "nested", "Message": "More" });
    let kill_nested = json!({ "Action": "kill", "ConversationIds": ["nested"] });
    let send_steps = tool_steps("send_message", &more, "Sent.");
    let kill_steps = tool_steps("manage_subagents", &kill_nested, "Killed.");

    for stop in LiveStop::ALL {
        // Zero-balance poll split: Poll 1 reads Start + "First" (balance 0), Poll 2 reads
        // "Second" (balance -1), Poll 3 reads send + stop (balance 0) -> no spurious `Stopped`.
        let case = format!("zero-balance poll split, {stop:?}");
        let temp = home::Home::empty();
        let (mut adapter, reader) = session_with_unread_start(&temp, &["First"]);
        feed_live_tool(
            &mut adapter,
            "parent",
            "send-1",
            "send_message",
            &more,
            "Sent.",
        );
        let _ = drain_events(&mut adapter);
        assert_eq!(stop.feed(&mut adapter, "stop"), [""; 0], "{case}");
        assert_eq!(
            poll_and_restore(&mut adapter, &reader),
            ["child started", "nested started", "nested completed: First"],
            "{case}"
        );
        append_steps(&temp, "child", &[message_step("nested", "Second")]);
        assert_eq!(
            poll_and_restore(&mut adapter, &reader),
            ["nested completed: Second"],
            "{case}"
        );
        append_steps(&temp, "parent", &send_steps);
        append_steps(&temp, "parent", &stop.steps());
        assert_eq!(
            poll_and_restore(&mut adapter, &reader),
            ["child stopped"],
            "{case}"
        );
        assert_nothing_runs(&mut adapter, &reader, &temp, &case);

        // Same-poll starter SubagentFinished(Stopped) with `count.answered > count.begun`:
        // Poll 1 already emits `nested stopped`, so Poll 2 must emit only `child stopped`.
        let case = format!("same-poll starter stop with negative balance, {stop:?}");
        let temp = home::Home::empty();
        let (mut adapter, reader) = session_with_unread_start(&temp, &["First", "Second", "Third"]);
        append_steps(&temp, "child", &send_steps);
        append_steps(&temp, "child", &kill_steps);
        feed_live_tool(
            &mut adapter,
            "parent",
            "send-1",
            "send_message",
            &more,
            "Sent.",
        );
        let _ = drain_events(&mut adapter);
        feed_live_tool(
            &mut adapter,
            "parent",
            "send-2",
            "send_message",
            &more,
            "Sent.",
        );
        let _ = drain_events(&mut adapter);
        assert_eq!(stop.feed(&mut adapter, "stop"), [""; 0], "{case}");
        assert_eq!(
            poll_and_restore(&mut adapter, &reader),
            [
                "child started",
                "nested started",
                "nested completed: First",
                "nested completed: Second",
                "nested completed: Third",
                "nested stopped",
            ],
            "{case}"
        );
        append_steps(&temp, "parent", &send_steps);
        append_steps(&temp, "parent", &send_steps);
        append_steps(&temp, "parent", &stop.steps());
        assert_eq!(
            poll_and_restore(&mut adapter, &reader),
            ["child stopped"],
            "{case}"
        );
        assert_nothing_runs(&mut adapter, &reader, &temp, &case);

        // Poll 1 reads flushed send-1 + Start + "First" + "Second" + idle starter kill (whose
        // premature synthetic `Stopped` is pruned because send-1 was answered), while send-2 +
        // live stop stay unflushed: Poll 2 must still emit `nested stopped` for send-2.
        let case = format!("pruned synthetic starter kill before second live send, {stop:?}");
        let temp = home::Home::empty();
        let (mut adapter, reader) = session_with_unread_message(&temp, &["First", "Second"], true);
        append_steps(&temp, "child", &kill_steps);
        feed_live_tool(
            &mut adapter,
            "parent",
            "send-2",
            "send_message",
            &more,
            "Sent.",
        );
        let _ = drain_events(&mut adapter);
        assert_eq!(stop.feed(&mut adapter, "stop"), [""; 0], "{case}");
        assert_eq!(
            poll_and_restore(&mut adapter, &reader),
            [
                "child started",
                "nested started",
                "nested completed: First",
                "nested completed: Second",
            ],
            "{case}"
        );
        append_steps(&temp, "parent", &send_steps);
        append_steps(&temp, "parent", &stop.steps());
        assert_eq!(
            poll_and_restore(&mut adapter, &reader),
            ["nested stopped", "child stopped"],
            "{case}"
        );
        assert_nothing_runs(&mut adapter, &reader, &temp, &case);
    }
}

/// An idle-to-starter `manage_subagents(kill ["nested"])` read before `parent`'s Run 2
/// `send_message(nested)` and live stop flush must preserve the `stopped_nested` invariant so
/// Run 2's `nested stopped` is still emitted across all `LiveStop::ALL` — and a genuinely idle
/// kill with no parent `send_message` emits no spurious `nested stopped`.
#[test]
fn idle_starter_kill_before_parent_send_message_keeps_nested_stopped() {
    let more = json!({ "Recipient": "nested", "Message": "More" });
    let kill_nested = json!({ "Action": "kill", "ConversationIds": ["nested"] });
    let send_steps = tool_steps("send_message", &more, "Sent.");
    let kill_steps = tool_steps("manage_subagents", &kill_nested, "Killed.");

    for stop in LiveStop::ALL {
        // Sequence (A): left-out parent `send_message` on idle `nested`; Poll 1 reads `child`'s
        // kill, Poll 2 flushes `parent`'s `send_message` + `stop.steps()`.
        let case = format!("sequence A, left-out send, {stop:?}");
        let temp = home::Home::empty();
        let (mut adapter, reader) = session_with_nested(&temp, false);
        append_steps(&temp, "child", &kill_steps);
        assert_eq!(stop.feed(&mut adapter, "stop"), ["child stopped"], "{case}");
        assert_eq!(poll_and_restore(&mut adapter, &reader), [""; 0], "{case}");
        append_steps(&temp, "parent", &send_steps);
        append_steps(&temp, "parent", &stop.steps());
        feed_live_text(&mut adapter, "parent", 20);
        assert_eq!(
            poll_and_restore(&mut adapter, &reader),
            ["nested stopped"],
            "{case}"
        );
        assert_nothing_runs(&mut adapter, &reader, &temp, &case);

        // Sequence (B): 100%-live `send_message` + live stop before `Start(nested)` is polled;
        // Poll 1 reads `Start` + `"First"`, Poll 2 reads `child`'s kill, Poll 3 reads `parent`'s
        // `send_message` + `stop.steps()`.
        let case = format!("sequence B, live send with kill in Poll 2, {stop:?}");
        let temp = home::Home::empty();
        let (mut adapter, reader) = session_with_unread_start(&temp, &["First"]);
        feed_live_tool(
            &mut adapter,
            "parent",
            "send-1",
            "send_message",
            &more,
            "Sent.",
        );
        let _ = drain_events(&mut adapter);
        assert_eq!(stop.feed(&mut adapter, "stop"), [""; 0], "{case}");
        assert_eq!(
            poll_and_restore(&mut adapter, &reader),
            ["child started", "nested started", "nested completed: First"],
            "{case}"
        );
        append_steps(&temp, "child", &kill_steps);
        assert_eq!(poll_and_restore(&mut adapter, &reader), [""; 0], "{case}");
        append_steps(&temp, "parent", &send_steps);
        append_steps(&temp, "parent", &stop.steps());
        assert_eq!(
            poll_and_restore(&mut adapter, &reader),
            ["nested stopped", "child stopped"],
            "{case}"
        );
        assert_nothing_runs(&mut adapter, &reader, &temp, &case);

        // Sequence (C): same as (B), with `child`'s kill already flushed in Poll 1 alongside
        // `Start(nested)` + `"First"`.
        let case = format!("sequence C, live send with kill in Poll 1, {stop:?}");
        let temp = home::Home::empty();
        let (mut adapter, reader) = session_with_unread_start(&temp, &["First"]);
        append_steps(&temp, "child", &kill_steps);
        feed_live_tool(
            &mut adapter,
            "parent",
            "send-1",
            "send_message",
            &more,
            "Sent.",
        );
        let _ = drain_events(&mut adapter);
        assert_eq!(stop.feed(&mut adapter, "stop"), [""; 0], "{case}");
        assert_eq!(
            poll_and_restore(&mut adapter, &reader),
            ["child started", "nested started", "nested completed: First"],
            "{case}"
        );
        append_steps(&temp, "parent", &send_steps);
        append_steps(&temp, "parent", &stop.steps());
        assert_eq!(
            poll_and_restore(&mut adapter, &reader),
            ["nested stopped", "child stopped"],
            "{case}"
        );
        assert_nothing_runs(&mut adapter, &reader, &temp, &case);

        // Genuinely idle starter kill with no parent `send_message`: must emit no spurious
        // `nested stopped`.
        let case = format!("genuinely idle starter kill, {stop:?}");
        let temp = home::Home::empty();
        let (mut adapter, reader) = session_with_nested(&temp, false);
        append_steps(&temp, "child", &kill_steps);
        assert_eq!(stop.feed(&mut adapter, "stop"), ["child stopped"], "{case}");
        assert_eq!(poll_and_restore(&mut adapter, &reader), [""; 0], "{case}");
        append_steps(&temp, "parent", &stop.steps());
        assert_eq!(poll_and_restore(&mut adapter, &reader), [""; 0], "{case}");
        assert_nothing_runs(&mut adapter, &reader, &temp, &case);
    }
}

/// When a left-out parent `send_message(nested)` on an idle `nested` answers `"Second"` in Poll 1
/// while a live stop (`kill` or `kill_all`) stays unflushed in `unread_live`, Poll 1 must record
/// the negative balance so Poll 2 flushing `send_message` + `stop.steps()` does not overwrite
/// `"Second"` with a spurious `nested stopped` (and a second unanswered `send_message` still emits
/// `nested stopped`).
#[test]
fn left_out_parent_send_message_answered_in_earlier_poll_under_live_stop() {
    let more = json!({ "Recipient": "nested", "Message": "More" });
    let send_steps = tool_steps("send_message", &more, "Sent.");

    for stop in [LiveStop::Kill, LiveStop::KillAll] {
        // 1 left-out send answered in Poll 1: Poll 2 emits no spurious `nested stopped`.
        let case = format!("1 left-out send answered in Poll 1, {stop:?}");
        let temp = home::Home::empty();
        let (mut adapter, reader) = session_with_nested(&temp, false);
        assert_eq!(stop.feed(&mut adapter, "stop"), ["child stopped"], "{case}");
        append_steps(&temp, "child", &[message_step("nested", "Second")]);
        assert_eq!(
            poll_and_restore(&mut adapter, &reader),
            ["nested completed: Second"],
            "{case}"
        );
        append_steps(&temp, "parent", &send_steps);
        append_steps(&temp, "parent", &stop.steps());
        feed_live_text(&mut adapter, "parent", 20);
        assert_eq!(poll_and_restore(&mut adapter, &reader), [""; 0], "{case}");
        assert_nothing_runs(&mut adapter, &reader, &temp, &case);

        // 2 left-out sends where Run 2 answered in Poll 1 and Run 3 did not: Poll 2 emits
        // `nested stopped` for Run 3.
        let case = format!("2 left-out sends, 1 answered in Poll 1, {stop:?}");
        let temp = home::Home::empty();
        let (mut adapter, reader) = session_with_nested(&temp, false);
        assert_eq!(stop.feed(&mut adapter, "stop"), ["child stopped"], "{case}");
        append_steps(&temp, "child", &[message_step("nested", "Second")]);
        assert_eq!(
            poll_and_restore(&mut adapter, &reader),
            ["nested completed: Second"],
            "{case}"
        );
        append_steps(&temp, "parent", &send_steps);
        append_steps(&temp, "parent", &send_steps);
        append_steps(&temp, "parent", &stop.steps());
        feed_live_text(&mut adapter, "parent", 20);
        assert_eq!(
            poll_and_restore(&mut adapter, &reader),
            ["nested stopped"],
            "{case}"
        );
        assert_nothing_runs(&mut adapter, &reader, &temp, &case);
    }
}

/// A pre-stop starter `send_message` + answer round-trip on an idle nested Subagent while a live
/// stop (`kill` or `kill_all`) stays unflushed in `unread_live` must count both the starter's
/// send (+1) and its answer (-1) so `balance` settles at 0 instead of -1 and never swallows a
/// later unanswered run's `Stopped` (from either a left-out parent `send_message` or a later
/// starter `send_message`, across poll splits and two levels deep).
#[test]
fn pre_stop_starter_round_trip_under_pending_live_stop_keeps_later_stopped() {
    let more_nested = json!({ "Recipient": "nested", "Message": "More" });
    let send_nested = tool_steps("send_message", &more_nested, "Sent.");
    let more_deep = json!({ "Recipient": "deep", "Message": "More" });
    let send_deep = tool_steps("send_message", &more_deep, "Sent.");

    for stop in [LiveStop::Kill, LiveStop::KillAll] {
        // Case 1a: Run 2 starter `send_message` + `"Second"` in Poll 1, left-out parent Run 3
        // `send_message` + `stop.steps()` in Poll 2 -> Run 3 emits `nested stopped`.
        let case = format!("case 1a, single-poll round-trip then left-out parent send, {stop:?}");
        let temp = home::Home::empty();
        let (mut adapter, reader) = session_with_nested(&temp, false);
        append_steps(&temp, "child", &send_nested);
        append_steps(&temp, "child", &[message_step("nested", "Second")]);
        assert_eq!(stop.feed(&mut adapter, "stop"), ["child stopped"], "{case}");
        assert_eq!(
            poll_and_restore(&mut adapter, &reader),
            ["nested completed: Second"],
            "{case}"
        );
        append_steps(&temp, "parent", &send_nested);
        append_steps(&temp, "parent", &stop.steps());
        feed_live_text(&mut adapter, "parent", 20);
        assert_eq!(
            poll_and_restore(&mut adapter, &reader),
            ["nested stopped"],
            "{case}"
        );
        assert_nothing_runs(&mut adapter, &reader, &temp, &case);

        // Case 1b: Poll 1 reads Run 2 starter `send_message`, Poll 2 reads `"Second"`, Poll 3
        // flushes left-out parent Run 3 `send_message` + `stop.steps()`.
        let case = format!("case 1b, poll split between send_message and Second, {stop:?}");
        let temp = home::Home::empty();
        let (mut adapter, reader) = session_with_nested(&temp, false);
        append_steps(&temp, "child", &send_nested);
        assert_eq!(stop.feed(&mut adapter, "stop"), ["child stopped"], "{case}");
        assert_eq!(
            poll_and_restore(&mut adapter, &reader),
            ["nested stopped"],
            "{case}"
        );
        append_steps(&temp, "child", &[message_step("nested", "Second")]);
        assert_eq!(
            poll_and_restore(&mut adapter, &reader),
            ["nested completed: Second"],
            "{case}"
        );
        append_steps(&temp, "parent", &send_nested);
        append_steps(&temp, "parent", &stop.steps());
        feed_live_text(&mut adapter, "parent", 20);
        assert_eq!(
            poll_and_restore(&mut adapter, &reader),
            ["nested stopped"],
            "{case}"
        );
        assert_nothing_runs(&mut adapter, &reader, &temp, &case);

        // Case 1c: two levels deep (`deep` under `nested` under `child`) with left-out parent
        // Run 3 `send_message(deep)`.
        let case = format!("case 1c, deep round-trip then left-out parent send, {stop:?}");
        let temp = home::Home::empty();
        let (mut adapter, reader) = session_with_deep(&temp, false);
        append_steps(&temp, "nested", &send_deep);
        append_steps(&temp, "nested", &[message_step("deep", "Deep 2")]);
        assert_eq!(
            stop.feed(&mut adapter, "stop"),
            ["nested stopped", "child stopped"],
            "{case}"
        );
        assert_eq!(
            poll_and_restore(&mut adapter, &reader),
            ["deep completed: Deep 2"],
            "{case}"
        );
        append_steps(&temp, "parent", &send_deep);
        append_steps(&temp, "parent", &stop.steps());
        feed_live_text(&mut adapter, "parent", 20);
        assert_eq!(
            poll_and_restore(&mut adapter, &reader),
            ["deep stopped"],
            "{case}"
        );
        assert_nothing_runs(&mut adapter, &reader, &temp, &case);

        // Control: Run 2 starter `send_message` + `"Second"` with no Run 3 emits no spurious
        // `nested stopped` once `stop.steps()` flushes.
        let case = format!("control, answered round-trip with no Run 3, {stop:?}");
        let temp = home::Home::empty();
        let (mut adapter, reader) = session_with_nested(&temp, false);
        append_steps(&temp, "child", &send_nested);
        append_steps(&temp, "child", &[message_step("nested", "Second")]);
        assert_eq!(stop.feed(&mut adapter, "stop"), ["child stopped"], "{case}");
        assert_eq!(
            poll_and_restore(&mut adapter, &reader),
            ["nested completed: Second"],
            "{case}"
        );
        append_steps(&temp, "parent", &stop.steps());
        assert_eq!(poll_and_restore(&mut adapter, &reader), [""; 0], "{case}");
        assert_nothing_runs(&mut adapter, &reader, &temp, &case);

        // Case 2a: pure live stop (no left-out call): Run 2 starter `send_message` + `"Second"` +
        // unanswered starter Run 3 `send_message` in Poll 1 -> Poll 1 emits `"Second"` and
        // `nested stopped`, and Poll 2 (`stop.steps()`) emits nothing.
        let case = format!("case 2a, round-trip + unanswered starter Run 3 in Poll 1, {stop:?}");
        let temp = home::Home::empty();
        let (mut adapter, reader) = session_with_nested(&temp, false);
        append_steps(&temp, "child", &send_nested);
        append_steps(&temp, "child", &[message_step("nested", "Second")]);
        append_steps(&temp, "child", &send_nested);
        assert_eq!(stop.feed(&mut adapter, "stop"), ["child stopped"], "{case}");
        assert_eq!(
            poll_and_restore(&mut adapter, &reader),
            ["nested completed: Second", "nested stopped"],
            "{case}"
        );
        append_steps(&temp, "parent", &stop.steps());
        assert_eq!(poll_and_restore(&mut adapter, &reader), [""; 0], "{case}");
        assert_nothing_runs(&mut adapter, &reader, &temp, &case);

        // Case 2b: poll split between Run 2 (`send_message` + `"Second"` in Poll 1) and unanswered
        // starter Run 3 `send_message` (Poll 2) before `stop.steps()` (Poll 3).
        let case = format!("case 2b, round-trip in Poll 1 + starter Run 3 in Poll 2, {stop:?}");
        let temp = home::Home::empty();
        let (mut adapter, reader) = session_with_nested(&temp, false);
        append_steps(&temp, "child", &send_nested);
        append_steps(&temp, "child", &[message_step("nested", "Second")]);
        assert_eq!(stop.feed(&mut adapter, "stop"), ["child stopped"], "{case}");
        assert_eq!(
            poll_and_restore(&mut adapter, &reader),
            ["nested completed: Second"],
            "{case}"
        );
        append_steps(&temp, "child", &send_nested);
        assert_eq!(
            poll_and_restore(&mut adapter, &reader),
            ["nested stopped"],
            "{case}"
        );
        append_steps(&temp, "parent", &stop.steps());
        assert_eq!(poll_and_restore(&mut adapter, &reader), [""; 0], "{case}");
        assert_nothing_runs(&mut adapter, &reader, &temp, &case);

        // Case 2c: two levels deep (`deep` under `nested` under `child`), pure live stop with
        // Run 2 round-trip + unanswered starter Run 3 `send_message(deep)`.
        let case = format!("case 2c, deep round-trip + unanswered starter Run 3, {stop:?}");
        let temp = home::Home::empty();
        let (mut adapter, reader) = session_with_deep(&temp, false);
        append_steps(&temp, "nested", &send_deep);
        append_steps(&temp, "nested", &[message_step("deep", "Deep 2")]);
        append_steps(&temp, "nested", &send_deep);
        assert_eq!(
            stop.feed(&mut adapter, "stop"),
            ["nested stopped", "child stopped"],
            "{case}"
        );
        assert_eq!(
            poll_and_restore(&mut adapter, &reader),
            ["deep completed: Deep 2", "deep stopped"],
            "{case}"
        );
        append_steps(&temp, "parent", &stop.steps());
        assert_eq!(poll_and_restore(&mut adapter, &reader), [""; 0], "{case}");
        assert_nothing_runs(&mut adapter, &reader, &temp, &case);
    }
}

/// Same-poll `SubagentStarted` + pre-stop starter `send_message` under an unflushed live stop must
/// remove the child from `running_nested` when recording `stopped_nested` so `more_descendants`
/// does not emit a duplicate `Stopped` (and still emits deepest-first stops for a descendant
/// started in the same poll, or no `Stopped` when the single run also answered in that poll).
#[test]
fn same_poll_subagent_started_and_pre_stop_send_message_emits_no_duplicate_stopped() {
    let start = json!({ "Role": "W", "Prompt": "Go" });
    let more_nested = json!({ "Recipient": "nested", "Message": "More" });
    let send_nested = tool_steps("send_message", &more_nested, "Sent.");

    let start_child = |temp: &home::Home| {
        let reader = temp.reader();
        let (mut adapter, _) = open_session("1.6.4", None, "parent");
        feed_live_tool(
            &mut adapter,
            "parent",
            "call",
            "invoke_subagent",
            &start,
            "",
        );
        let _ = drain_events(&mut adapter);
        append_steps(
            temp,
            "parent",
            &tool_steps("invoke_subagent", &start, &started_output("child")),
        );
        append_steps(temp, "child", &[message_step("parent", "Go")]);
        assert_eq!(poll_and_restore(&mut adapter, &reader), ["child started"]);
        (adapter, reader)
    };

    for stop in [LiveStop::Kill, LiveStop::KillAll] {
        // Without an answer: emits `nested started` and exactly one `nested stopped`.
        let case = format!("same-poll start + pre-stop send_message, {stop:?}");
        let temp = home::Home::empty();
        let (mut adapter, reader) = start_child(&temp);
        append_steps(
            &temp,
            "child",
            &tool_steps("invoke_subagent", &start, &started_output("nested")),
        );
        append_steps(&temp, "child", &send_nested);
        assert_eq!(stop.feed(&mut adapter, "stop"), ["child stopped"], "{case}");
        assert_eq!(
            poll_and_restore(&mut adapter, &reader),
            ["nested started", "nested stopped"],
            "{case}"
        );
        append_steps(&temp, "parent", &stop.steps());
        assert_eq!(poll_and_restore(&mut adapter, &reader), [""; 0], "{case}");
        assert_nothing_runs(&mut adapter, &reader, &temp, &case);

        // With an answer in the same poll: Start + send_message while awaited is one run, so
        // `"First"` finishes it without emitting `nested stopped`.
        let case = format!("same-poll start + pre-stop send_message + First, {stop:?}");
        let temp = home::Home::empty();
        let (mut adapter, reader) = start_child(&temp);
        append_steps(
            &temp,
            "child",
            &tool_steps("invoke_subagent", &start, &started_output("nested")),
        );
        append_steps(&temp, "child", &send_nested);
        append_steps(&temp, "child", &[message_step("nested", "First")]);
        assert_eq!(stop.feed(&mut adapter, "stop"), ["child stopped"], "{case}");
        assert_eq!(
            poll_and_restore(&mut adapter, &reader),
            ["nested started", "nested completed: First"],
            "{case}"
        );
        append_steps(&temp, "parent", &stop.steps());
        assert_eq!(poll_and_restore(&mut adapter, &reader), [""; 0], "{case}");
        assert_nothing_runs(&mut adapter, &reader, &temp, &case);

        // With a `deep` descendant started in the same poll: stops deepest-first without
        // duplicating `nested stopped`.
        let case = format!("same-poll start + pre-stop send_message + deep start, {stop:?}");
        let temp = home::Home::empty();
        let (mut adapter, reader) = start_child(&temp);
        append_steps(
            &temp,
            "child",
            &tool_steps("invoke_subagent", &start, &started_output("nested")),
        );
        append_steps(&temp, "child", &send_nested);
        append_steps(
            &temp,
            "nested",
            &tool_steps("invoke_subagent", &start, &started_output("deep")),
        );
        assert_eq!(stop.feed(&mut adapter, "stop"), ["child stopped"], "{case}");
        assert_eq!(
            poll_and_restore(&mut adapter, &reader),
            [
                "nested started",
                "deep started",
                "deep stopped",
                "nested stopped",
            ],
            "{case}"
        );
        append_steps(&temp, "parent", &stop.steps());
        assert_eq!(poll_and_restore(&mut adapter, &reader), [""; 0], "{case}");
        assert_nothing_runs(&mut adapter, &reader, &temp, &case);
    }
}

/// When a starter-idle nested Subagent has an unread pre-stop starter Run 2 round-trip
/// (`send_message` + `"Second"`) and an unanswered parent Run 3 `send_message`, a transcript-only
/// `Kill`/`KillAll` (omitted from live output or polled via `finish_child_work`) must seed
/// `is_awaited: false` rather than polluting `running_nested` (`is_awaited: true`), so Run 2's
/// `"Second"` does not swallow Run 3's `nested stopped` — across single-poll, poll splits, and
/// `resumed_later` on `child`.
#[test]
fn transcript_only_parent_stop_keeps_parent_resumed_nested_stopped_after_earlier_round_trip() {
    let more_nested = json!({ "Recipient": "nested", "Message": "More" });
    let send_nested = tool_steps("send_message", &more_nested, "Sent.");

    for stop in [LiveStop::Kill, LiveStop::KillAll] {
        // Single-poll with transcript-only Kill/KillAll (omitted from live output) and parent
        // Run 3 in the same poll.
        let case = format!("single-poll omitted stop with same-poll Run 3, {stop:?}");
        let temp = home::Home::empty();
        let (mut adapter, reader) = session_with_nested(&temp, false);
        append_steps(&temp, "child", &send_nested);
        append_steps(&temp, "child", &[message_step("nested", "Second")]);
        append_steps(&temp, "parent", &send_nested);
        append_steps(&temp, "parent", &stop.steps());
        feed_live_text(&mut adapter, "parent", 20);
        assert_eq!(
            poll_and_restore(&mut adapter, &reader),
            [
                "nested completed: Second",
                "nested stopped",
                "child stopped"
            ],
            "{case}"
        );
        assert_nothing_runs(&mut adapter, &reader, &temp, &case);

        // Poll split A: Poll 1 reads parent Run 3 `send_message("nested")`, Poll 2 reads child
        // Run 2 round-trip + transcript-only Kill/KillAll.
        let case = format!("poll split A (Run 3 in Poll 1, Run 2 + stop in Poll 2), {stop:?}");
        let temp = home::Home::empty();
        let (mut adapter, reader) = session_with_nested(&temp, false);
        message_from_parent(&mut adapter, &temp, "nested");
        assert_eq!(poll_and_restore(&mut adapter, &reader), [""; 0], "{case}");
        append_steps(&temp, "child", &send_nested);
        append_steps(&temp, "child", &[message_step("nested", "Second")]);
        append_steps(&temp, "parent", &stop.steps());
        feed_live_text(&mut adapter, "parent", 20);
        assert_eq!(
            poll_and_restore(&mut adapter, &reader),
            [
                "nested completed: Second",
                "nested stopped",
                "child stopped"
            ],
            "{case}"
        );
        assert_nothing_runs(&mut adapter, &reader, &temp, &case);

        // Poll split B: Poll 1 reads parent Run 3 + transcript-only Kill/KillAll, Poll 2 reads
        // child Run 2 round-trip.
        let case = format!("poll split B (Run 3 + stop in Poll 1, Run 2 in Poll 2), {stop:?}");
        let temp = home::Home::empty();
        let (mut adapter, reader) = session_with_nested(&temp, false);
        append_steps(&temp, "parent", &send_nested);
        append_steps(&temp, "parent", &stop.steps());
        feed_live_text(&mut adapter, "parent", 20);
        assert_eq!(
            poll_and_restore(&mut adapter, &reader),
            ["nested stopped", "child stopped"],
            "{case}"
        );
        append_steps(&temp, "child", &send_nested);
        append_steps(&temp, "child", &[message_step("nested", "Second")]);
        assert_eq!(
            poll_and_restore(&mut adapter, &reader),
            ["nested completed: Second", "nested stopped"],
            "{case}"
        );
        assert_nothing_runs(&mut adapter, &reader, &temp, &case);

        // Process exit (`finish_child_work`) single-poll: parent Run 3 + stop and child Run 2
        // round-trip are read without live reports.
        let case = format!("finish_child_work single-poll, {stop:?}");
        let temp = home::Home::empty();
        let (mut adapter, reader) = session_with_nested(&temp, false);
        append_steps(&temp, "child", &send_nested);
        append_steps(&temp, "child", &[message_step("nested", "Second")]);
        append_steps(&temp, "parent", &send_nested);
        append_steps(&temp, "parent", &stop.steps());
        assert_eq!(
            lifecycle_with_answers(&adapter.finish_child_work(&reader).unwrap()),
            [
                "nested completed: Second",
                "nested stopped",
                "child stopped"
            ],
            "{case}"
        );
        assert_nothing_runs(&mut adapter, &reader, &temp, &case);

        // Process exit (`finish_child_work`) poll split: Poll 1 reads Run 3, then
        // `finish_child_work` reads Run 2 round-trip + stop.
        let case = format!("finish_child_work poll split (Run 3 in Poll 1), {stop:?}");
        let temp = home::Home::empty();
        let (mut adapter, reader) = session_with_nested(&temp, false);
        message_from_parent(&mut adapter, &temp, "nested");
        assert_eq!(poll_and_restore(&mut adapter, &reader), [""; 0], "{case}");
        append_steps(&temp, "child", &send_nested);
        append_steps(&temp, "child", &[message_step("nested", "Second")]);
        append_steps(&temp, "parent", &stop.steps());
        assert_eq!(
            lifecycle_with_answers(&adapter.finish_child_work(&reader).unwrap()),
            [
                "nested completed: Second",
                "nested stopped",
                "child stopped"
            ],
            "{case}"
        );
        assert_nothing_runs(&mut adapter, &reader, &temp, &case);
    }

    // `resumed_later` in `stop_parent_subagent`: when `child` is resumed later in `unread_live`
    // while `parent`'s transcript holds a pre-interrupt left-out `send_message("nested")` before
    // `STOPPED_NOTICE`, `nested` must not leak into `running_nested` (`is_awaited: true`).
    let temp = home::Home::empty();
    let (mut adapter, reader) = session_with_nested(&temp, false);
    assert_eq!(
        LiveStop::Interrupt.feed(&mut adapter, "stop"),
        ["child stopped"]
    );
    assert_eq!(poll_and_restore(&mut adapter, &reader), [""; 0]);
    send_prompt(&mut adapter, "next", "Go on");
    let _ = drain_events(&mut adapter);
    let resume_child = json!({ "Recipient": "child", "Message": "Resume" });
    feed_live_tool(
        &mut adapter,
        "parent",
        "resume-child",
        "send_message",
        &resume_child,
        "Sent.",
    );
    let _ = drain_events(&mut adapter);
    append_steps(&temp, "parent", &send_nested);
    append_steps(
        &temp,
        "parent",
        &[json!({ "type": "SYSTEM_MESSAGE", "status": "DONE", "content": STOPPED_NOTICE })],
    );
    append_steps(
        &temp,
        "parent",
        &[json!({ "type": "USER_INPUT", "status": "DONE", "content": "Go on" })],
    );
    append_steps(
        &temp,
        "parent",
        &tool_steps("send_message", &resume_child, "Sent."),
    );
    feed_live_text(&mut adapter, "parent", 20);
    assert_eq!(
        poll_and_restore(&mut adapter, &reader),
        ["nested stopped"],
        "pre-interrupt parent-resumed nested stops once when child is resumed later"
    );
    // `nested` must not have leaked into `running_nested`; only `child` is still running.
    assert_eq!(
        LiveStop::KillAll.feed(&mut adapter, "final"),
        ["child stopped"],
        "nested did not leak into running_nested after resumed_later stop_parent_subagent"
    );
}

/// When `deep` is starter-idle and parent-resumed (Run 3) with an unread pre-kill `nested` Run 2
/// round-trip (`send_message` + `"Deep 2"`), `child` killing `nested` (`kill` or `kill_all`,
/// whether `nested` is running or idle in `child`) must preserve `balance: 1, is_awaited: false`
/// across both two-poll splits and single-poll reads so Run 2's `"Deep 2"` does not swallow
/// Run 3's `deep stopped`.
#[test]
fn child_kill_of_nested_keeps_parent_resumed_deep_stopped_after_earlier_round_trip() {
    let more_deep = json!({ "Recipient": "deep", "Message": "More" });
    let send_deep = tool_steps("send_message", &more_deep, "Sent.");
    let kill_nested = json!({ "Action": "kill", "ConversationIds": ["nested"] });
    let kill_all = LiveStop::KillAll.args();

    for (name, kill) in [("kill", &kill_nested), ("kill_all", &kill_all)] {
        let kill_steps = tool_steps("manage_subagents", kill, "Killed.");

        // Two-poll split (running `nested`): Poll 1 reads parent's Run 3 `send_message("deep")`
        // and `child`'s kill of `nested`; Poll 2 reads `nested`'s unread pre-kill Run 2 round-trip.
        let case = format!("two-poll split, running nested, {name}");
        let temp = home::Home::empty();
        let (mut adapter, reader) = session_with_deep(&temp, false);
        message_from_parent(&mut adapter, &temp, "deep");
        append_steps(&temp, "child", &kill_steps);
        assert_eq!(
            poll_and_restore(&mut adapter, &reader),
            ["deep stopped", "nested stopped"],
            "{case}"
        );
        append_steps(&temp, "nested", &send_deep);
        append_steps(&temp, "nested", &[message_step("deep", "Deep 2")]);
        assert_eq!(
            poll_and_restore(&mut adapter, &reader),
            ["deep completed: Deep 2", "deep stopped"],
            "{case}"
        );
        assert_eq!(
            LiveStop::KillAll.feed(&mut adapter, "final"),
            ["child stopped"],
            "{case}"
        );

        // Single-poll (running `nested`): Poll 1 reads parent's Run 3, `child`'s kill of `nested`,
        // AND `nested`'s unread pre-kill Run 2 round-trip in the same poll.
        let case = format!("single-poll, running nested, {name}");
        let temp = home::Home::empty();
        let (mut adapter, reader) = session_with_deep(&temp, false);
        message_from_parent(&mut adapter, &temp, "deep");
        append_steps(&temp, "child", &kill_steps);
        append_steps(&temp, "nested", &send_deep);
        append_steps(&temp, "nested", &[message_step("deep", "Deep 2")]);
        assert_eq!(
            poll_and_restore(&mut adapter, &reader),
            ["deep completed: Deep 2", "deep stopped", "nested stopped"],
            "{case}"
        );
        assert_eq!(
            LiveStop::KillAll.feed(&mut adapter, "final"),
            ["child stopped"],
            "{case}"
        );

        // Earlier-polled Run 3 (running `nested`): Poll 1 reads parent's Run 3 (persisting
        // `resumed_nested` across save/restore), Poll 2 reads `child`'s kill + `nested`'s Run 2.
        let case = format!("earlier-polled Run 3 then kill + Run 2, running nested, {name}");
        let temp = home::Home::empty();
        let (mut adapter, reader) = session_with_deep(&temp, false);
        message_from_parent(&mut adapter, &temp, "deep");
        assert_eq!(poll_and_restore(&mut adapter, &reader), [""; 0], "{case}");
        append_steps(&temp, "child", &kill_steps);
        append_steps(&temp, "nested", &send_deep);
        append_steps(&temp, "nested", &[message_step("deep", "Deep 2")]);
        assert_eq!(
            poll_and_restore(&mut adapter, &reader),
            ["deep completed: Deep 2", "deep stopped", "nested stopped"],
            "{case}"
        );
        assert_eq!(
            LiveStop::KillAll.feed(&mut adapter, "final"),
            ["child stopped"],
            "{case}"
        );

        // Idle `nested` target (both two-poll split and single-poll): `child`'s kill takes the
        // `!mapper_stopped` path in `ToolCallFinished(manage_subagents)`.
        let case = format!("two-poll split, idle nested, {name}");
        let temp = home::Home::empty();
        let (mut adapter, reader) = session_with_deep(&temp, false);
        append_steps(&temp, "child", &[message_step("nested", "Nested done")]);
        assert_eq!(
            poll_and_restore(&mut adapter, &reader),
            ["nested completed: Nested done"],
            "{case}"
        );
        message_from_parent(&mut adapter, &temp, "deep");
        append_steps(&temp, "child", &kill_steps);
        assert_eq!(
            poll_and_restore(&mut adapter, &reader),
            ["deep stopped"],
            "{case}"
        );
        append_steps(&temp, "nested", &send_deep);
        append_steps(&temp, "nested", &[message_step("deep", "Deep 2")]);
        assert_eq!(
            poll_and_restore(&mut adapter, &reader),
            ["deep completed: Deep 2", "deep stopped"],
            "{case}"
        );
        assert_eq!(
            LiveStop::KillAll.feed(&mut adapter, "final"),
            ["child stopped"],
            "{case}"
        );

        let case = format!("single-poll, idle nested, {name}");
        let temp = home::Home::empty();
        let (mut adapter, reader) = session_with_deep(&temp, false);
        append_steps(&temp, "child", &[message_step("nested", "Nested done")]);
        assert_eq!(
            poll_and_restore(&mut adapter, &reader),
            ["nested completed: Nested done"],
            "{case}"
        );
        message_from_parent(&mut adapter, &temp, "deep");
        append_steps(&temp, "child", &kill_steps);
        append_steps(&temp, "nested", &send_deep);
        append_steps(&temp, "nested", &[message_step("deep", "Deep 2")]);
        assert_eq!(
            poll_and_restore(&mut adapter, &reader),
            ["deep completed: Deep 2", "deep stopped"],
            "{case}"
        );
        assert_eq!(
            LiveStop::KillAll.feed(&mut adapter, "final"),
            ["child stopped"],
            "{case}"
        );

        // Control: starter-running `deep` that finishes its single run before `child` kills
        // `nested` emits only `"Deep 1"` and `nested stopped` (and with an unanswered starter
        // Run 2 after `"Deep 1"`, emits `"Deep 1"`, `deep stopped`, `nested stopped`).
        let case = format!("control, starter-running deep finished before kill, {name}");
        let temp = home::Home::empty();
        let (mut adapter, reader) = session_with_deep(&temp, true);
        append_steps(&temp, "child", &kill_steps);
        append_steps(&temp, "nested", &[message_step("deep", "Deep 1")]);
        assert_eq!(
            poll_and_restore(&mut adapter, &reader),
            ["deep completed: Deep 1", "nested stopped"],
            "{case}"
        );
        assert_eq!(
            LiveStop::KillAll.feed(&mut adapter, "final"),
            ["child stopped"],
            "{case}"
        );

        let case = format!("control, starter-running deep finished + unanswered Run 2, {name}");
        let temp = home::Home::empty();
        let (mut adapter, reader) = session_with_deep(&temp, true);
        append_steps(&temp, "child", &kill_steps);
        append_steps(&temp, "nested", &[message_step("deep", "Deep 1")]);
        append_steps(&temp, "nested", &send_deep);
        assert_eq!(
            poll_and_restore(&mut adapter, &reader),
            ["deep completed: Deep 1", "deep stopped", "nested stopped"],
            "{case}"
        );
        assert_eq!(
            LiveStop::KillAll.feed(&mut adapter, "final"),
            ["child stopped"],
            "{case}"
        );
    }
}

/// After an ancestor kill, `kill_all`, or Turn interrupt (live or transcript-only, split-poll or
/// same-poll), or a starter kill in a child transcript, a `send_message` from the session's own
/// agent to a nested Subagent (finished or running before the stop, live or left out by live)
/// does not start a new run; a later `kill_all` or interrupt emits no `Stopped` for it.
#[test]
fn root_message_to_cut_off_nested_subagent_starts_no_run() {
    let more = json!({ "Recipient": "nested", "Message": "More" });
    let send_steps = tool_steps("send_message", &more, "Sent.");

    for is_running in [false, true] {
        for stop in LiveStop::ALL {
            for again in [LiveStop::KillAll, LiveStop::Interrupt] {
                for is_live in [true, false] {
                    for poll_between in [true, false] {
                        let case = format!(
                            "running {is_running}, stop {stop:?}, again {again:?}, live {is_live}, \
                             poll_between {poll_between}"
                        );
                        let temp = home::Home::empty();
                        let (mut adapter, reader) = session_with_nested(&temp, is_running);

                        let expected_stop: &[&str] = if is_running {
                            &["nested stopped", "child stopped"]
                        } else {
                            &["child stopped"]
                        };
                        assert_eq!(stop.feed(&mut adapter, "stop"), expected_stop, "{case}");
                        if stop == LiveStop::Interrupt {
                            send_prompt(&mut adapter, "next", "Go on");
                            let _ = drain_events(&mut adapter);
                        }
                        append_steps(&temp, "parent", &stop.steps());
                        if poll_between {
                            assert_eq!(poll_and_restore(&mut adapter, &reader), [""; 0], "{case}");
                        }

                        if is_live {
                            message_from_parent(&mut adapter, &temp, "nested");
                        } else {
                            append_steps(&temp, "parent", &send_steps);
                            feed_live_text(&mut adapter, "parent", 40);
                        }
                        if poll_between {
                            assert_eq!(poll_and_restore(&mut adapter, &reader), [""; 0], "{case}");
                        }

                        assert_eq!(again.feed(&mut adapter, "again"), [""; 0], "{case}");
                        append_steps(&temp, "parent", &again.steps());
                        assert_eq!(poll_and_restore(&mut adapter, &reader), [""; 0], "{case}");
                    }
                }
            }
        }
    }

    // Transcript-only (left-out) parent `Kill` / `KillAll` cuts off an idle nested Subagent even
    // when the root's subsequent `send_message(nested)` arrives live before the poll reads the kill.
    for stop in [LiveStop::Kill, LiveStop::KillAll] {
        for is_live in [true, false] {
            let case = format!("transcript-only parent {stop:?}, live send {is_live}");
            let temp = home::Home::empty();
            let (mut adapter, reader) = session_with_nested(&temp, false);
            append_steps(&temp, "parent", &stop.steps());
            if is_live {
                message_from_parent(&mut adapter, &temp, "nested");
            } else {
                append_steps(&temp, "parent", &send_steps);
            }
            feed_live_text(&mut adapter, "parent", 40);
            assert_eq!(
                poll_and_restore(&mut adapter, &reader),
                ["child stopped"],
                "{case}"
            );
            assert_nothing_runs(&mut adapter, &reader, &temp, &case);
        }
    }

    // Starter transcript `kill` / `kill_all` cuts off already-finished `nested` and its finished
    // `deep` child so subsequent root `send_message` calls start neither.
    let kill_nested = json!({ "Action": "kill", "ConversationIds": ["nested"] });
    let kill_all = LiveStop::KillAll.args();
    let more_deep = json!({ "Recipient": "deep", "Message": "More" });
    let send_deep = tool_steps("send_message", &more_deep, "Sent.");
    for (name, kill) in [("kill", &kill_nested), ("kill_all", &kill_all)] {
        for is_live in [true, false] {
            let case = format!("child transcript {name} on idle nested+deep, live {is_live}");
            let temp = home::Home::empty();
            let (mut adapter, reader) = session_with_deep(&temp, false);
            append_steps(&temp, "child", &[message_step("nested", "Nested done")]);
            assert_eq!(
                poll_and_restore(&mut adapter, &reader),
                ["nested completed: Nested done"],
                "{case}"
            );
            append_steps(
                &temp,
                "child",
                &tool_steps("manage_subagents", kill, "Killed."),
            );
            assert_eq!(poll_and_restore(&mut adapter, &reader), [""; 0], "{case}");
            if is_live {
                message_from_parent(&mut adapter, &temp, "nested");
                message_from_parent(&mut adapter, &temp, "deep");
            } else {
                append_steps(&temp, "parent", &send_steps);
                append_steps(&temp, "parent", &send_deep);
                feed_live_text(&mut adapter, "parent", 40);
            }
            assert_eq!(poll_and_restore(&mut adapter, &reader), [""; 0], "{case}");
            assert_eq!(
                LiveStop::KillAll.feed(&mut adapter, "final"),
                ["child stopped"],
                "{case}"
            );
            append_steps(&temp, "parent", &LiveStop::KillAll.steps());
            assert_eq!(poll_and_restore(&mut adapter, &reader), [""; 0], "{case}");
        }
    }

    // Unpolled `nested` started and finished before a parent stop is also cut off, whether the
    // root's `send_message(nested)` is read in the same poll or in the next poll.
    for stop in LiveStop::ALL {
        for same_poll in [false, true] {
            let case = format!("unpolled finished nested, {stop:?}, same_poll {same_poll}");
            let temp = home::Home::empty();
            let (mut adapter, reader) = session_with_unread_start(&temp, &["Done"]);
            assert_eq!(stop.feed(&mut adapter, "stop"), [""; 0], "{case}");
            if stop == LiveStop::Interrupt {
                send_prompt(&mut adapter, "next", "Go on");
                let _ = drain_events(&mut adapter);
            }
            append_steps(&temp, "parent", &stop.steps());
            if same_poll {
                message_from_parent(&mut adapter, &temp, "nested");
            }
            assert_eq!(
                poll_and_restore(&mut adapter, &reader),
                [
                    "child started",
                    "nested started",
                    "nested completed: Done",
                    "child stopped",
                ],
                "{case}"
            );
            if !same_poll {
                message_from_parent(&mut adapter, &temp, "nested");
                assert_eq!(poll_and_restore(&mut adapter, &reader), [""; 0], "{case}");
            }
            assert_nothing_runs(&mut adapter, &reader, &temp, &case);
        }
    }
}

/// A root `send_message` still starts an unstopped nested Subagent; after an interrupt, resuming
/// only `child` leaves `nested` cut off, while `child` messaging `nested` clears `nested`'s
/// cut-off state (leaving `deep` cut off until `nested` messages it) so later root messages to
/// `nested` run again. Also ensures an undelivered live root `send_message(nested)` in
/// `unread_live` does not mark `nested` resumed in `resumed_after_stop_all`.
#[test]
fn starter_message_clears_cut_off_so_later_root_messages_run_again() {
    let more_nested = json!({ "Recipient": "nested", "Message": "More" });
    let send_nested = tool_steps("send_message", &more_nested, "Sent.");
    let more_deep = json!({ "Recipient": "deep", "Message": "More" });
    let send_deep = tool_steps("send_message", &more_deep, "Sent.");

    // Control: no stop has reached finished `nested`, so root `send_message` starts it.
    for is_live in [true, false] {
        let case = format!("unstopped control, live {is_live}");
        let temp = home::Home::empty();
        let (mut adapter, reader) = session_with_nested(&temp, false);
        if is_live {
            message_from_parent(&mut adapter, &temp, "nested");
        } else {
            append_steps(&temp, "parent", &send_nested);
            feed_live_text(&mut adapter, "parent", 20);
        }
        assert_eq!(poll_and_restore(&mut adapter, &reader), [""; 0], "{case}");
        assert_eq!(
            LiveStop::KillAll.feed(&mut adapter, "stop"),
            ["nested stopped", "child stopped"],
            "{case}"
        );
        append_steps(&temp, "parent", &LiveStop::KillAll.steps());
        assert_eq!(poll_and_restore(&mut adapter, &reader), [""; 0], "{case}");
    }

    // After an interrupt: resuming `child` alone does not unblock `nested`; once `child` messages
    // `nested`, `nested` runs and later root `send_message(nested)` works again, while `deep`
    // stays cut off until `nested` messages it.
    for is_live in [true, false] {
        let case = format!("starter clears cut_off, later root send live {is_live}");
        let temp = home::Home::empty();
        let (mut adapter, reader) = session_with_deep(&temp, false);
        assert_eq!(
            LiveStop::Interrupt.feed(&mut adapter, "stop"),
            ["nested stopped", "child stopped"],
            "{case}"
        );
        send_prompt(&mut adapter, "next", "Go on");
        let _ = drain_events(&mut adapter);
        append_steps(&temp, "parent", &LiveStop::Interrupt.steps());
        assert_eq!(poll_and_restore(&mut adapter, &reader), [""; 0], "{case}");

        // Resuming `child` alone does not deliver a root message to `nested`.
        message_from_parent(&mut adapter, &temp, "child");
        message_from_parent(&mut adapter, &temp, "nested");
        assert_eq!(poll_and_restore(&mut adapter, &reader), [""; 0], "{case}");

        // `child` messages `nested`: clears cut-off on `nested`, not on `deep`.
        append_steps(&temp, "child", &send_nested);
        append_steps(&temp, "child", &[message_step("nested", "After starter")]);
        assert_eq!(
            poll_and_restore(&mut adapter, &reader),
            ["nested completed: After starter"],
            "{case}"
        );

        // Now root `send_message(nested)` starts `nested` again, while root `send_message(deep)`
        // is still ignored because `nested` has not messaged `deep`.
        if is_live {
            message_from_parent(&mut adapter, &temp, "nested");
            message_from_parent(&mut adapter, &temp, "deep");
        } else {
            append_steps(&temp, "parent", &send_nested);
            append_steps(&temp, "parent", &send_deep);
            feed_live_text(&mut adapter, "parent", 60);
        }
        assert_eq!(poll_and_restore(&mut adapter, &reader), [""; 0], "{case}");
        assert_eq!(
            LiveStop::KillAll.feed(&mut adapter, "final"),
            ["nested stopped", "child stopped"],
            "{case}"
        );
        append_steps(&temp, "parent", &LiveStop::KillAll.steps());
        assert_eq!(poll_and_restore(&mut adapter, &reader), [""; 0], "{case}");
        assert_nothing_runs(&mut adapter, &reader, &temp, &case);
    }

    // Undelivered live `send_message(nested)` sitting in `unread_live` after an `Interrupt`
    // (both when `reach_interrupts` pops `Interrupt` and when an earlier unflushed live call keeps
    // `Interrupt` in `unread_live` so `note_unread_live_stops` walks it directly) must not mark
    // `nested` resumed in `resumed_after_stop_all`, so a pre-interrupt `send_message(deep)` in
    // `nested`'s transcript stays pre-stop instead of starting `deep`.
    let more_child = json!({ "Recipient": "child", "Message": "Pre-stop" });
    let send_child = tool_steps("send_message", &more_child, "Sent.");
    for keep_interrupt_unread in [false, true] {
        let case = format!("keep_interrupt_unread {keep_interrupt_unread}");
        let temp = home::Home::empty();
        let (mut adapter, reader) = session_with_deep(&temp, false);
        if keep_interrupt_unread {
            feed_live_tool(
                &mut adapter,
                "parent",
                "pre-stop-child",
                "send_message",
                &more_child,
                "Sent.",
            );
            let _ = drain_events(&mut adapter);
        }
        assert_eq!(
            LiveStop::Interrupt.feed(&mut adapter, "stop"),
            ["nested stopped", "child stopped"],
            "{case}"
        );
        send_prompt(&mut adapter, "next", "Go on");
        let _ = drain_events(&mut adapter);
        feed_live_tool(
            &mut adapter,
            "parent",
            "ignored-nested",
            "send_message",
            &more_nested,
            "Sent.",
        );
        let _ = drain_events(&mut adapter);
        // Pre-interrupt `send_message(deep)` written by `nested` before the interrupt, while
        // `parent` has not flushed `Interrupt.steps()` or `ignored-nested` yet.
        append_steps(&temp, "nested", &send_deep);
        assert_eq!(
            poll_and_restore(&mut adapter, &reader),
            ["deep stopped"],
            "{case}: pre-interrupt send_message(deep) must stay pre-stop"
        );
        if keep_interrupt_unread {
            append_steps(&temp, "parent", &send_child);
        }
        append_steps(&temp, "parent", &LiveStop::Interrupt.steps());
        append_steps(&temp, "parent", &send_nested);
        assert_eq!(poll_and_restore(&mut adapter, &reader), [""; 0], "{case}");
        assert_nothing_runs(&mut adapter, &reader, &temp, &case);
    }
}

/// Regression tests for review edge cases:
/// 1. A transcript-only Turn interrupt when `child` is already idle cuts off idle `nested`.
/// 2. Resuming `nested` via `child` while `Interrupt 1` stays in `unread_live`, followed by a
///    valid root `send_message(nested)` and `Interrupt 2`, keeps the valid run alive past
///    `Interrupt 1` rather than re-cutting it off from `step.stopped_nested`.
/// 3. A prior-poll child kill of `nested` followed by a pending live stop cuts off a newly
///    discovered pre-kill `deep` immediately in `cut_off_nested`.
/// 4. When `child` was idle, a pre-interrupt left-out `send_message(nested)` followed by a second
///    live stop before `TurnFinished(Interrupted)` flushes emits `nested stopped` only once.
#[test]
fn cut_off_nested_handles_transcript_interrupts_double_interrupt_resume_and_prior_child_kill() {
    let start = json!({ "Role": "W", "Prompt": "Go" });
    let more_child = json!({ "Recipient": "child", "Message": "Resume" });
    let more_nested = json!({ "Recipient": "nested", "Message": "More" });
    let more_deep = json!({ "Recipient": "deep", "Message": "More" });
    let kill_nested = json!({ "Action": "kill", "ConversationIds": ["nested"] });
    let send_child = tool_steps("send_message", &more_child, "Sent.");
    let send_nested = tool_steps("send_message", &more_nested, "Sent.");
    let send_deep = tool_steps("send_message", &more_deep, "Sent.");

    // Case 1: transcript-only Turn interrupt while `child` and `nested` are both already idle.
    let temp = home::Home::empty();
    let (mut adapter, reader) = session_with_nested(&temp, false);
    append_steps(&temp, "parent", &[message_step("child", "Bye")]);
    assert_eq!(
        poll_and_restore(&mut adapter, &reader),
        ["child completed: Bye"]
    );
    append_steps(&temp, "parent", &LiveStop::Interrupt.steps());
    append_steps(&temp, "parent", &send_nested);
    feed_live_text(&mut adapter, "parent", 40);
    assert_eq!(poll_and_restore(&mut adapter, &reader), [""; 0]);
    assert_nothing_runs(
        &mut adapter,
        &reader,
        &temp,
        "transcript-only interrupt idle",
    );

    // Case 2: `child` resumes `nested` after `Interrupt 1` while `Interrupt 1` stays in
    // `unread_live` (behind an unflushed pre-stop call), then `nested` answers `"After child"`,
    // root sends two valid `send_message(nested)` calls (the first answered `"Valid 1"` unread in
    // `child`, the second stopped by `Interrupt 2`, which repopulates `self.stopped_nested`).
    // Flushing `Interrupt 1` must not re-cut-off `nested` from `step.stopped_nested`, so both
    // valid runs are accounted for and `"Valid 1"` does not swallow `Interrupt 2`'s `Stopped`.
    let temp = home::Home::empty();
    let (mut adapter, reader) = session_with_nested(&temp, true);
    let pre_stop_child = json!({ "Recipient": "child", "Message": "Pre-stop" });
    let send_pre_stop = tool_steps("send_message", &pre_stop_child, "Sent.");
    feed_live_tool(
        &mut adapter,
        "parent",
        "pre-stop",
        "send_message",
        &pre_stop_child,
        "Sent.",
    );
    let _ = drain_events(&mut adapter);
    assert_eq!(
        LiveStop::Interrupt.feed(&mut adapter, "stop-1"),
        ["nested stopped", "child stopped"]
    );
    let p1 = send_prompt(&mut adapter, "p1", "Go on");
    let _ = drain_events(&mut adapter);
    feed_live_tool(
        &mut adapter,
        "parent",
        "send-child",
        "send_message",
        &more_child,
        "Sent.",
    );
    let _ = drain_events(&mut adapter);
    // Keep `pre-stop` + `Interrupt 1` + `Prompt` + `send-child` unread in `parent` while `child`
    // resumes `nested` and `nested` answers `"After child"`.
    append_steps(&temp, "child", &send_nested);
    append_steps(&temp, "child", &[message_step("nested", "After child")]);
    assert_eq!(
        poll_and_restore(&mut adapter, &reader),
        ["nested completed: After child"]
    );
    // Now root sends two valid `send_message(nested)` calls and `Interrupt 2` stops the second.
    for call_id in ["send-nested-1", "send-nested-2"] {
        feed_live_tool(
            &mut adapter,
            "parent",
            call_id,
            "send_message",
            &more_nested,
            "Sent.",
        );
        let _ = drain_events(&mut adapter);
    }
    assert_eq!(
        interrupt_prompts(&mut adapter, &[p1]),
        ["nested stopped", "child stopped"]
    );
    send_prompt(&mut adapter, "p2", "After 2");
    let _ = drain_events(&mut adapter);
    // Flush everything; `"Valid 1"` answered the first valid root message, and the second was
    // stopped by `Interrupt 2`.
    append_steps(&temp, "child", &[message_step("nested", "Valid 1")]);
    append_steps(&temp, "parent", &send_pre_stop);
    append_steps(&temp, "parent", &LiveStop::Interrupt.steps());
    append_steps(&temp, "parent", &send_child);
    append_steps(&temp, "parent", &send_nested);
    append_steps(&temp, "parent", &send_nested);
    append_steps(&temp, "parent", &LiveStop::Interrupt.steps());
    assert_eq!(
        poll_and_restore(&mut adapter, &reader),
        ["nested completed: Valid 1", "nested stopped"]
    );
    assert_nothing_runs(
        &mut adapter,
        &reader,
        &temp,
        "after double interrupt resume",
    );

    // Case 3: prior-poll child kill of `nested`, then a pending live `KillAll`, then Poll 2
    // discovers pre-kill `deep` (finished) under killed `nested`; a root `send_message(deep)`
    // before `KillAll` flushes must NOT start `deep`.
    let temp = home::Home::empty();
    let (mut adapter, reader) = session_with_nested(&temp, false);
    append_steps(
        &temp,
        "child",
        &tool_steps("manage_subagents", &kill_nested, "Killed."),
    );
    assert_eq!(poll_and_restore(&mut adapter, &reader), [""; 0]);
    assert_eq!(
        LiveStop::KillAll.feed(&mut adapter, "stop"),
        ["child stopped"]
    );
    append_steps(
        &temp,
        "nested",
        &tool_steps("invoke_subagent", &start, &started_output("deep")),
    );
    append_steps(&temp, "nested", &[message_step("deep", "Deep done")]);
    assert_eq!(
        poll_and_restore(&mut adapter, &reader),
        ["deep started", "deep completed: Deep done"]
    );
    // Even before `KillAll` flushes in `parent`, `deep` is already cut off from `nested`'s
    // prior-poll kill, so a left-out root `send_message(deep)` ahead of `KillAll` starts no run.
    append_steps(&temp, "parent", &send_deep);
    append_steps(&temp, "parent", &LiveStop::KillAll.steps());
    feed_live_text(&mut adapter, "parent", 40);
    assert_eq!(poll_and_restore(&mut adapter, &reader), [""; 0]);
    assert_nothing_runs(&mut adapter, &reader, &temp, "prior-poll child kill + deep");

    // Case 4: `child` finished before `Interrupt 1`; Poll 1 pops `Interrupt 1` via
    // `reach_interrupts`, Poll 2 reads a pre-interrupt left-out `send_message(nested)` before
    // `STOPPED_NOTICE` flushes, then `KillAll` emits `nested stopped` live before Poll 3 reads
    // `STOPPED_NOTICE` (`TurnFinished(Interrupted)`): must not emit a duplicate `nested stopped`.
    let temp = home::Home::empty();
    let (mut adapter, reader) = session_with_nested(&temp, false);
    append_steps(&temp, "parent", &[message_step("child", "Bye")]);
    assert_eq!(
        poll_and_restore(&mut adapter, &reader),
        ["child completed: Bye"]
    );
    assert_eq!(LiveStop::Interrupt.feed(&mut adapter, "stop-1"), [""; 0]);
    assert_eq!(poll_and_restore(&mut adapter, &reader), [""; 0]);
    append_steps(&temp, "parent", &send_nested);
    feed_live_text(&mut adapter, "parent", 20);
    assert_eq!(poll_and_restore(&mut adapter, &reader), [""; 0]);
    assert_eq!(
        LiveStop::KillAll.feed(&mut adapter, "stop-2"),
        ["nested stopped"]
    );
    append_steps(&temp, "parent", &LiveStop::Interrupt.steps());
    append_steps(&temp, "parent", &LiveStop::KillAll.steps());
    assert_eq!(poll_and_restore(&mut adapter, &reader), [""; 0]);
    assert_nothing_runs(
        &mut adapter,
        &reader,
        &temp,
        "no duplicate stop on interrupt",
    );
}

/// After an idle poll pops a live `Interrupt` via `reach_interrupts`, a post-interrupt resume of
/// `nested`, a newly started `nested2` under `child`, or a newly started `nested2` under a new
/// `child2` polled before `parent` flushes `Prompt + STOPPED_NOTICE` must not be re-cut-off or
/// stripped from `running_subagents` when `parent` later flushes `USER_INPUT + STOPPED_NOTICE`.
#[test]
fn already_popped_interrupt_does_not_recut_off_post_interrupt_nested_subagents() {
    let start = json!({ "Role": "W", "Prompt": "Go" });
    let more_child = json!({ "Recipient": "child", "Message": "Resume" });
    let more_nested = json!({ "Recipient": "nested", "Message": "More" });
    let more_nested2 = json!({ "Recipient": "nested2", "Message": "More" });
    let send_child = tool_steps("send_message", &more_child, "Sent.");
    let send_nested = tool_steps("send_message", &more_nested, "Sent.");
    let send_nested2 = tool_steps("send_message", &more_nested2, "Sent.");

    // Subcase 1: `child` resumes `nested` in Poll 3 before `parent` flushes `Prompt + STOPPED_NOTICE`
    // in Poll 4; `nested` stays un-cut-off so a root `send_message(nested)` works and `KillAll`
    // stops it.
    let temp = home::Home::empty();
    let (mut adapter, reader) = session_with_nested(&temp, false);
    assert_eq!(
        LiveStop::Interrupt.feed(&mut adapter, "stop-1"),
        ["child stopped"]
    );
    assert_eq!(poll_and_restore(&mut adapter, &reader), [""; 0]);
    send_prompt(&mut adapter, "p1", "Go on");
    let _ = drain_events(&mut adapter);
    feed_live_tool(
        &mut adapter,
        "parent",
        "resume-child",
        "send_message",
        &more_child,
        "Sent.",
    );
    let _ = drain_events(&mut adapter);
    append_steps(&temp, "child", &send_nested);
    append_steps(&temp, "child", &[message_step("nested", "After resume")]);
    assert_eq!(
        poll_and_restore(&mut adapter, &reader),
        ["nested completed: After resume"]
    );
    // Poll 4 flushes `parent`'s `Prompt("Go on") + STOPPED_NOTICE` + `send_child`.
    append_steps(&temp, "parent", &LiveStop::Interrupt.steps());
    append_steps(&temp, "parent", &send_child);
    assert_eq!(poll_and_restore(&mut adapter, &reader), [""; 0]);
    // Root `send_message(nested)` must now start a run.
    message_from_parent(&mut adapter, &temp, "nested");
    assert_eq!(poll_and_restore(&mut adapter, &reader), [""; 0]);
    assert_eq!(
        LiveStop::KillAll.feed(&mut adapter, "final"),
        ["nested stopped", "child stopped"]
    );
    append_steps(&temp, "parent", &LiveStop::KillAll.steps());
    assert_eq!(poll_and_restore(&mut adapter, &reader), [""; 0]);
    assert_nothing_runs(
        &mut adapter,
        &reader,
        &temp,
        "popped interrupt resume nested",
    );

    // Subcase 2: `child` starts a new `nested2` (running, AND root messages `nested2` after it
    // finishes) in Poll 3 before `parent` flushes `Prompt + STOPPED_NOTICE` in Poll 4.
    let temp = home::Home::empty();
    let (mut adapter, reader) = session_with_nested(&temp, false);
    assert_eq!(
        LiveStop::Interrupt.feed(&mut adapter, "stop-1"),
        ["child stopped"]
    );
    assert_eq!(poll_and_restore(&mut adapter, &reader), [""; 0]);
    send_prompt(&mut adapter, "p1", "Go on");
    let _ = drain_events(&mut adapter);
    feed_live_tool(
        &mut adapter,
        "parent",
        "resume-child",
        "send_message",
        &more_child,
        "Sent.",
    );
    let _ = drain_events(&mut adapter);
    append_steps(
        &temp,
        "child",
        &tool_steps("invoke_subagent", &start, &started_output("nested2")),
    );
    append_steps(&temp, "child", &[message_step("nested2", "New done")]);
    assert_eq!(
        poll_and_restore(&mut adapter, &reader),
        ["nested2 started", "nested2 completed: New done"]
    );
    // Root sends a live `send_message(nested2)` BEFORE Poll 4 flushes `Prompt + STOPPED_NOTICE`.
    feed_live_tool(
        &mut adapter,
        "parent",
        "msg-nested2",
        "send_message",
        &more_nested2,
        "Sent.",
    );
    let _ = drain_events(&mut adapter);
    append_steps(&temp, "parent", &LiveStop::Interrupt.steps());
    append_steps(&temp, "parent", &send_child);
    append_steps(&temp, "parent", &send_nested2);
    assert_eq!(poll_and_restore(&mut adapter, &reader), [""; 0]);
    assert_eq!(
        LiveStop::KillAll.feed(&mut adapter, "final"),
        ["nested2 stopped", "child stopped"]
    );
    append_steps(&temp, "parent", &LiveStop::KillAll.steps());
    assert_eq!(poll_and_restore(&mut adapter, &reader), [""; 0]);
    assert_nothing_runs(
        &mut adapter,
        &reader,
        &temp,
        "popped interrupt new nested2 under child",
    );

    // Subcase 3: a new `child2` starts `nested2` in Poll 3 before `parent` flushes
    // `Prompt + STOPPED_NOTICE` in Poll 4 (while `child` is NOT resumed).
    let temp = home::Home::empty();
    let (mut adapter, reader) = session_with_nested(&temp, false);
    assert_eq!(
        LiveStop::Interrupt.feed(&mut adapter, "stop-1"),
        ["child stopped"]
    );
    assert_eq!(poll_and_restore(&mut adapter, &reader), [""; 0]);
    send_prompt(&mut adapter, "p1", "Go on");
    let _ = drain_events(&mut adapter);
    feed_live_tool(
        &mut adapter,
        "parent",
        "start-child2",
        "invoke_subagent",
        &start,
        &started_output("child2"),
    );
    assert_eq!(lifecycle(&drain_events(&mut adapter)), ["child2 started"]);
    append_steps(
        &temp,
        "child2",
        &tool_steps("invoke_subagent", &start, &started_output("nested2")),
    );
    append_steps(&temp, "child2", &[message_step("nested2", "From child2")]);
    assert_eq!(
        poll_and_restore(&mut adapter, &reader),
        ["nested2 started", "nested2 completed: From child2"]
    );
    // Root sends a live `send_message(nested2)` BEFORE Poll 4 flushes `Prompt + STOPPED_NOTICE`.
    feed_live_tool(
        &mut adapter,
        "parent",
        "msg-nested2",
        "send_message",
        &more_nested2,
        "Sent.",
    );
    let _ = drain_events(&mut adapter);
    append_steps(&temp, "parent", &LiveStop::Interrupt.steps());
    append_steps(
        &temp,
        "parent",
        &tool_steps("invoke_subagent", &start, &started_output("child2")),
    );
    append_steps(&temp, "parent", &send_nested2);
    assert_eq!(poll_and_restore(&mut adapter, &reader), [""; 0]);
    assert_eq!(
        LiveStop::KillAll.feed(&mut adapter, "final"),
        ["nested2 stopped", "child2 stopped"]
    );
    append_steps(&temp, "parent", &LiveStop::KillAll.steps());
    assert_eq!(poll_and_restore(&mut adapter, &reader), [""; 0]);
    assert_nothing_runs(
        &mut adapter,
        &reader,
        &temp,
        "popped interrupt new nested2 under child2",
    );
}

/// A genuinely transcript-only Turn interrupt while `child` is already idle must emit `Stopped`
/// for a running `nested` (whether parent-messaged in `resumed_nested ∩ transcript_running` or
/// starter-running in `running_nested`), clear its running state, and cut it off.
#[test]
fn transcript_only_interrupt_stops_running_nested_when_child_is_idle() {
    let more_nested = json!({ "Recipient": "nested", "Message": "More" });
    let send_nested = tool_steps("send_message", &more_nested, "Sent.");

    // Case 1: `child` finished `"Bye"`, root messaged idle `nested` and Poll 1 committed, then
    // a transcript-only Turn interrupt flushes (emitting `TurnFinished(Interrupted)` with no
    // `SubagentFinished(child, Stopped)`).
    let temp = home::Home::empty();
    let (mut adapter, reader) = session_with_nested(&temp, false);
    append_steps(&temp, "parent", &[message_step("child", "Bye")]);
    assert_eq!(
        poll_and_restore(&mut adapter, &reader),
        ["child completed: Bye"]
    );
    message_from_parent(&mut adapter, &temp, "nested");
    assert_eq!(poll_and_restore(&mut adapter, &reader), [""; 0]);
    append_steps(&temp, "parent", &LiveStop::Interrupt.steps());
    feed_live_text(&mut adapter, "parent", 40);
    assert_eq!(
        poll_and_restore(&mut adapter, &reader),
        ["nested stopped"],
        "transcript-only interrupt stops parent-messaged nested when child is idle"
    );
    // `nested` is now cut off, so a follow-up root message starts nothing.
    message_from_parent(&mut adapter, &temp, "nested");
    assert_eq!(poll_and_restore(&mut adapter, &reader), [""; 0]);
    assert_nothing_runs(
        &mut adapter,
        &reader,
        &temp,
        "transcript-only interrupt parent-messaged nested",
    );

    // Case 2: `child` finished `"Bye"` while `nested` was still starter-running (`running_nested`),
    // then a transcript-only Turn interrupt flushes.
    let temp = home::Home::empty();
    let (mut adapter, reader) = session_with_nested(&temp, true);
    append_steps(&temp, "parent", &[message_step("child", "Bye")]);
    assert_eq!(
        poll_and_restore(&mut adapter, &reader),
        ["child completed: Bye"]
    );
    append_steps(&temp, "parent", &LiveStop::Interrupt.steps());
    append_steps(&temp, "parent", &send_nested);
    feed_live_text(&mut adapter, "parent", 40);
    assert_eq!(
        poll_and_restore(&mut adapter, &reader),
        ["nested stopped"],
        "transcript-only interrupt stops starter-running nested when child is idle"
    );
    assert_nothing_runs(
        &mut adapter,
        &reader,
        &temp,
        "transcript-only interrupt starter-running nested",
    );
}

/// Preserves exact chronological order across `unread_live` stops, starter resumes, undelivered
/// root messages, and child-transcript kills without erasing earlier/later `cut_off_nested` or
/// stamping earlier stops ahead of valid runs.
#[test]
fn unread_live_cut_off_order_preserved_across_resume_double_interrupt_and_child_kill() {
    let pre_stop_child = json!({ "Recipient": "child", "Message": "Pre-stop" });
    let more_child = json!({ "Recipient": "child", "Message": "Resume" });
    let more_child_2 = json!({ "Recipient": "child", "Message": "Resume 2" });
    let more_nested = json!({ "Recipient": "nested", "Message": "More" });
    let more_deep = json!({ "Recipient": "deep", "Message": "More" });
    let kill_nested = json!({ "Action": "kill", "ConversationIds": ["nested"] });
    let send_pre_stop = tool_steps("send_message", &pre_stop_child, "Sent.");
    let send_child = tool_steps("send_message", &more_child, "Sent.");
    let send_child_2 = tool_steps("send_message", &more_child_2, "Sent.");
    let send_nested = tool_steps("send_message", &more_nested, "Sent.");
    let send_deep = tool_steps("send_message", &more_deep, "Sent.");
    let kill_nested_steps = tool_steps("manage_subagents", &kill_nested, "Killed.");

    // Case 1: `unread_live = [pre-stop, Interrupt 1, Prompt 1, send_message(nested) (undelivered),
    // send_message(child)]`. Poll 2 reads `child` resuming `nested` + `"After child"`. Poll 3
    // flushes `parent` -> earlier undelivered `send_message(nested)` stays ignored and `KillAll`
    // emits NO bogus `nested stopped`, while a new root message after Poll 3 runs.
    let temp = home::Home::empty();
    let (mut adapter, reader) = session_with_nested(&temp, false);
    feed_live_tool(
        &mut adapter,
        "parent",
        "pre-stop",
        "send_message",
        &pre_stop_child,
        "Sent.",
    );
    let _ = drain_events(&mut adapter);
    assert_eq!(
        LiveStop::Interrupt.feed(&mut adapter, "stop-1"),
        ["child stopped"]
    );
    send_prompt(&mut adapter, "p1", "Go on");
    let _ = drain_events(&mut adapter);
    // Undelivered root `send_message(nested)` BEFORE `send_message(child)`.
    feed_live_tool(
        &mut adapter,
        "parent",
        "undelivered-nested",
        "send_message",
        &more_nested,
        "Sent.",
    );
    let _ = drain_events(&mut adapter);
    feed_live_tool(
        &mut adapter,
        "parent",
        "resume-child",
        "send_message",
        &more_child,
        "Sent.",
    );
    let _ = drain_events(&mut adapter);
    // Poll 2 reads `child` resuming `nested` + `"After child"` while `unread_live` stays unread.
    append_steps(&temp, "child", &send_nested);
    append_steps(&temp, "child", &[message_step("nested", "After child")]);
    assert_eq!(
        poll_and_restore(&mut adapter, &reader),
        ["nested completed: After child"]
    );
    // Poll 3 flushes `parent`.
    append_steps(&temp, "parent", &send_pre_stop);
    append_steps(&temp, "parent", &LiveStop::Interrupt.steps());
    append_steps(&temp, "parent", &send_nested);
    append_steps(&temp, "parent", &send_child);
    assert_eq!(poll_and_restore(&mut adapter, &reader), [""; 0]);
    assert_eq!(
        LiveStop::KillAll.feed(&mut adapter, "final"),
        ["child stopped"],
        "earlier undelivered send_message(nested) must not overwrite After child with Stopped"
    );
    append_steps(&temp, "parent", &LiveStop::KillAll.steps());
    assert_eq!(poll_and_restore(&mut adapter, &reader), [""; 0]);
    assert_nothing_runs(&mut adapter, &reader, &temp, "case 1 earlier undelivered");

    // Case 2: double interrupt with `unread_live = [Prompt 2, send_child #1, Interrupt 2, Prompt 3,
    // send_child #2, send_message(nested) (undelivered)]` while `child` wrote a pre-Interrupt-2
    // `send_message(nested)` + `"Run 2"` read in Poll 2. Poll 3 flushes `parent` -> post-Interrupt-2
    // undelivered `send_message(nested)` stays ignored and `KillAll` emits NO bogus `nested stopped`.
    let temp = home::Home::empty();
    let (mut adapter, reader) = session_with_nested(&temp, false);
    assert_eq!(
        LiveStop::Interrupt.feed(&mut adapter, "stop-1"),
        ["child stopped"]
    );
    assert_eq!(poll_and_restore(&mut adapter, &reader), [""; 0]);
    let p2 = send_prompt(&mut adapter, "p2", "Prompt 2");
    let _ = drain_events(&mut adapter);
    feed_live_tool(
        &mut adapter,
        "parent",
        "send-child-1",
        "send_message",
        &more_child,
        "Sent.",
    );
    let _ = drain_events(&mut adapter);
    assert_eq!(interrupt_prompts(&mut adapter, &[p2]), ["child stopped"]);
    send_prompt(&mut adapter, "p3", "Prompt 3");
    let _ = drain_events(&mut adapter);
    feed_live_tool(
        &mut adapter,
        "parent",
        "send-child-2",
        "send_message",
        &more_child_2,
        "Sent.",
    );
    let _ = drain_events(&mut adapter);
    feed_live_tool(
        &mut adapter,
        "parent",
        "undelivered-after-2",
        "send_message",
        &more_nested,
        "Sent.",
    );
    let _ = drain_events(&mut adapter);
    // Poll 2 reads `child`'s pre-Interrupt-2 `send_message(nested)` + `"Run 2"`.
    append_steps(&temp, "child", &send_nested);
    append_steps(&temp, "child", &[message_step("nested", "Run 2")]);
    assert_eq!(
        poll_and_restore(&mut adapter, &reader),
        ["nested completed: Run 2"]
    );
    // Poll 3 flushes `parent`.
    append_steps(
        &temp,
        "parent",
        &[
            prompt_step("Prompt 2"),
            json!({ "type": "SYSTEM_MESSAGE", "status": "DONE", "content": STOPPED_NOTICE }),
        ],
    );
    append_steps(&temp, "parent", &send_child);
    append_steps(
        &temp,
        "parent",
        &[
            prompt_step("Prompt 3"),
            json!({ "type": "SYSTEM_MESSAGE", "status": "DONE", "content": STOPPED_NOTICE }),
        ],
    );
    append_steps(&temp, "parent", &send_child_2);
    append_steps(&temp, "parent", &send_nested);
    assert_eq!(poll_and_restore(&mut adapter, &reader), [""; 0]);
    assert_eq!(
        LiveStop::KillAll.feed(&mut adapter, "final"),
        ["child stopped"],
        "post-Interrupt-2 undelivered send_message(nested) must not overwrite Run 2 with Stopped"
    );
    append_steps(&temp, "parent", &LiveStop::KillAll.steps());
    assert_eq!(poll_and_restore(&mut adapter, &reader), [""; 0]);
    assert_nothing_runs(&mut adapter, &reader, &temp, "case 2 double interrupt");

    // Case 3: `unread_live = [pre-stop, Interrupt 1, Prompt 2, send_child]`. Poll 2 reads `child`
    // resuming `nested` + `"Run 2"`, root sends valid live `send_message(nested)`, then `child`
    // kills `nested` aborting that run; Poll 3 reads `child`'s kill while `Interrupt 1` is still
    // in `unread_live` -> `nested stopped` is emitted in Poll 3, Poll 4 flushes `parent` cleanly,
    // and `nested` stays cut off.
    let temp = home::Home::empty();
    let (mut adapter, reader) = session_with_nested(&temp, false);
    feed_live_tool(
        &mut adapter,
        "parent",
        "pre-stop",
        "send_message",
        &pre_stop_child,
        "Sent.",
    );
    let _ = drain_events(&mut adapter);
    assert_eq!(
        LiveStop::Interrupt.feed(&mut adapter, "stop-1"),
        ["child stopped"]
    );
    send_prompt(&mut adapter, "p2", "Go on");
    let _ = drain_events(&mut adapter);
    feed_live_tool(
        &mut adapter,
        "parent",
        "resume-child",
        "send_message",
        &more_child,
        "Sent.",
    );
    let _ = drain_events(&mut adapter);
    append_steps(&temp, "child", &send_nested);
    append_steps(&temp, "child", &[message_step("nested", "Run 2")]);
    assert_eq!(
        poll_and_restore(&mut adapter, &reader),
        ["nested completed: Run 2"]
    );
    // Valid live root `send_message(nested)` after Poll 2.
    feed_live_tool(
        &mut adapter,
        "parent",
        "valid-nested",
        "send_message",
        &more_nested,
        "Sent.",
    );
    let _ = drain_events(&mut adapter);
    // `child` kills `nested` while `Interrupt 1` is still in `unread_live`.
    append_steps(&temp, "child", &kill_nested_steps);
    assert_eq!(
        poll_and_restore(&mut adapter, &reader),
        ["nested stopped"],
        "child kill must stop unflushed live parent send_message(nested)"
    );
    // Poll 4 flushes `parent`; must not resurrect `nested` or emit a duplicate stop.
    append_steps(&temp, "parent", &send_pre_stop);
    append_steps(&temp, "parent", &LiveStop::Interrupt.steps());
    append_steps(&temp, "parent", &send_child);
    append_steps(&temp, "parent", &send_nested);
    assert_eq!(poll_and_restore(&mut adapter, &reader), [""; 0]);
    // A subsequent root `send_message(nested)` stays ignored because `child` killed `nested`.
    message_from_parent(&mut adapter, &temp, "nested");
    assert_eq!(poll_and_restore(&mut adapter, &reader), [""; 0]);
    assert_eq!(
        LiveStop::KillAll.feed(&mut adapter, "final"),
        ["child stopped"]
    );
    append_steps(&temp, "parent", &LiveStop::KillAll.steps());
    assert_eq!(poll_and_restore(&mut adapter, &reader), [""; 0]);
    assert_nothing_runs(&mut adapter, &reader, &temp, "case 3 child kill live run");

    // Case 4 (deep descendant variant of Case 3): `child` resumes `nested`, `nested` resumes
    // `deep` + `"Deep 2"`, `nested` finishes `"Nested 2"`, root sends valid live
    // `send_message(deep)`, then `child` kills `nested` while `Interrupt 1` is still in
    // `unread_live` -> Poll 3 emits `["deep stopped"]`, Poll 4 flushes cleanly, `deep` stays
    // cut off.
    let temp = home::Home::empty();
    let (mut adapter, reader) = session_with_deep(&temp, false);
    feed_live_tool(
        &mut adapter,
        "parent",
        "pre-stop",
        "send_message",
        &pre_stop_child,
        "Sent.",
    );
    let _ = drain_events(&mut adapter);
    assert_eq!(
        LiveStop::Interrupt.feed(&mut adapter, "stop-1"),
        ["nested stopped", "child stopped"]
    );
    send_prompt(&mut adapter, "p2", "Go on");
    let _ = drain_events(&mut adapter);
    feed_live_tool(
        &mut adapter,
        "parent",
        "resume-child",
        "send_message",
        &more_child,
        "Sent.",
    );
    let _ = drain_events(&mut adapter);
    append_steps(&temp, "child", &send_nested);
    append_steps(&temp, "nested", &send_deep);
    append_steps(&temp, "nested", &[message_step("deep", "Deep 2")]);
    append_steps(&temp, "child", &[message_step("nested", "Nested 2")]);
    assert_eq!(
        poll_and_restore(&mut adapter, &reader),
        ["deep completed: Deep 2", "nested completed: Nested 2"]
    );
    feed_live_tool(
        &mut adapter,
        "parent",
        "valid-deep",
        "send_message",
        &more_deep,
        "Sent.",
    );
    let _ = drain_events(&mut adapter);
    append_steps(&temp, "child", &kill_nested_steps);
    assert_eq!(
        poll_and_restore(&mut adapter, &reader),
        ["deep stopped"],
        "child kill of nested must stop unflushed live parent send_message(deep)"
    );
    append_steps(&temp, "parent", &send_pre_stop);
    append_steps(&temp, "parent", &LiveStop::Interrupt.steps());
    append_steps(&temp, "parent", &send_child);
    append_steps(&temp, "parent", &send_deep);
    assert_eq!(poll_and_restore(&mut adapter, &reader), [""; 0]);
    message_from_parent(&mut adapter, &temp, "deep");
    assert_eq!(poll_and_restore(&mut adapter, &reader), [""; 0]);
    assert_eq!(
        LiveStop::KillAll.feed(&mut adapter, "final"),
        ["child stopped"]
    );
    append_steps(&temp, "parent", &LiveStop::KillAll.steps());
    assert_eq!(poll_and_restore(&mut adapter, &reader), [""; 0]);
    assert_nothing_runs(
        &mut adapter,
        &reader,
        &temp,
        "case 4 deep child kill live run",
    );
}

/// When a live `Interrupt` was popped by `reach_interrupts` and a pre-interrupt left-out
/// `send_message(nested)` is read before `STOPPED_NOTICE`, crossing `pass_prompt` (e.g.
/// `USER_INPUT` written before `STOPPED_NOTICE`) or `pass_live_call` must settle
/// `interrupted_nested` and emit `nested stopped` instead of leaving `nested` stuck running.
#[test]
fn pass_prompt_and_pass_live_call_settle_interrupted_nested_runs() {
    let more_child = json!({ "Recipient": "child", "Message": "Resume" });
    let more_nested = json!({ "Recipient": "nested", "Message": "More" });
    let send_child = tool_steps("send_message", &more_child, "Sent.");
    let send_nested = tool_steps("send_message", &more_nested, "Sent.");

    // Case 1: `USER_INPUT("Prompt 2")` arrives in Poll 3 BEFORE `STOPPED_NOTICE` (which arrives
    // in Poll 4, where `AgyReader` replays `USER_INPUT` with `later=[STOPPED_NOTICE]` so
    // `STOPPED_NOTICE` emits no `TurnFinished(Interrupted)`).
    let temp = home::Home::empty();
    let (mut adapter, reader) = session_with_nested(&temp, false);
    append_steps(&temp, "parent", &[message_step("child", "Bye")]);
    assert_eq!(
        poll_and_restore(&mut adapter, &reader),
        ["child completed: Bye"]
    );
    assert_eq!(LiveStop::Interrupt.feed(&mut adapter, "stop-1"), [""; 0]);
    assert_eq!(poll_and_restore(&mut adapter, &reader), [""; 0]);
    send_prompt(&mut adapter, "p2", "Prompt 2");
    let _ = drain_events(&mut adapter);
    // Poll 3 reads pre-interrupt left-out `send_message(nested)` and `USER_INPUT("Prompt 2")`
    // before `STOPPED_NOTICE` is written.
    append_steps(&temp, "parent", &send_nested);
    append_steps(&temp, "parent", &[prompt_step("Prompt 2")]);
    feed_live_text(&mut adapter, "parent", 20);
    assert_eq!(
        poll_and_restore(&mut adapter, &reader),
        ["nested stopped"],
        "pass_prompt must settle interrupted_nested and emit nested stopped"
    );
    // Poll 4 reads `STOPPED_NOTICE`; must not emit a duplicate stop or leave `nested` running.
    append_steps(
        &temp,
        "parent",
        &[json!({ "type": "SYSTEM_MESSAGE", "status": "DONE", "content": STOPPED_NOTICE })],
    );
    assert_eq!(poll_and_restore(&mut adapter, &reader), [""; 0]);
    assert_nothing_runs(
        &mut adapter,
        &reader,
        &temp,
        "pass_prompt settles interrupted",
    );

    // Case 2: a post-interrupt live call (`pass_live_call`) is read without `TurnFinished(Interrupted)`
    // or a matching `pass_prompt` ahead of it.
    let temp = home::Home::empty();
    let (mut adapter, reader) = session_with_nested(&temp, false);
    append_steps(&temp, "parent", &[message_step("child", "Bye")]);
    assert_eq!(
        poll_and_restore(&mut adapter, &reader),
        ["child completed: Bye"]
    );
    assert_eq!(LiveStop::Interrupt.feed(&mut adapter, "stop-1"), [""; 0]);
    assert_eq!(poll_and_restore(&mut adapter, &reader), [""; 0]);
    feed_live_tool(
        &mut adapter,
        "parent",
        "resume-child",
        "send_message",
        &more_child,
        "Sent.",
    );
    let _ = drain_events(&mut adapter);
    append_steps(&temp, "parent", &send_nested);
    append_steps(&temp, "parent", &send_child);
    feed_live_text(&mut adapter, "parent", 20);
    assert_eq!(
        poll_and_restore(&mut adapter, &reader),
        ["nested stopped"],
        "pass_live_call must settle interrupted_nested and emit nested stopped"
    );
    assert_eq!(
        LiveStop::KillAll.feed(&mut adapter, "final"),
        ["child stopped"]
    );
    append_steps(&temp, "parent", &LiveStop::KillAll.steps());
    assert_eq!(poll_and_restore(&mut adapter, &reader), [""; 0]);
    assert_nothing_runs(
        &mut adapter,
        &reader,
        &temp,
        "pass_live_call settles interrupted",
    );
}

/// Restoring a legacy v1 `StateBlob` (without `cut_off_nested`) must seed `cut_off_nested` for:
/// (1) `stopped_by_starter` nested Subagents even when an unread live stop is also present,
/// (2) idle nested descendants of `stopped_subagents` when no unread live resume covers their
/// ancestor, and
/// (3) idle nested descendants of unread live stop steps when no later unread live step resumes
/// their ancestor.
#[test]
fn legacy_v1_state_blob_migration_seeds_cut_off_nested_for_stopped_by_starter_and_idle_descendants()
{
    let more_nested2 = json!({ "Recipient": "nested2", "Message": "More" });
    let send_nested2 = tool_steps("send_message", &more_nested2, "Sent.");
    let more_nested = json!({ "Recipient": "nested", "Message": "More" });
    let send_nested = tool_steps("send_message", &more_nested, "Sent.");
    let kill_nested2 = json!({ "Action": "kill", "ConversationIds": ["nested2"] });

    let strip_cut_off = |adapter: &AgyAdapter| -> AgyAdapter {
        let mut blob = adapter.save_state().unwrap();
        let payload = blob.payload.as_object_mut().unwrap();
        payload.remove("cut_off_nested");
        payload.remove("interrupted_nested");
        payload.remove("pending_popped_interrupts");
        payload.remove("popped_interrupt_awaiting_boundary");
        if let Some(steps) = payload.get_mut("unread_live").and_then(Value::as_array_mut) {
            for step in steps {
                if let Some(obj) = step.as_object_mut() {
                    obj.remove("cut_off_nested");
                    obj.remove("cleared_cut_off_nested");
                    obj.remove("seen_by_poll");
                    if let Some(call) = obj.get_mut("call").and_then(Value::as_object_mut) {
                        call.remove("settled_by_child");
                        call.remove("ignored_cut_off");
                    }
                }
            }
        }
        AgyAdapter::restore_state(&blob).unwrap()
    };

    // Case 1: `nested2` is in `stopped_by_starter` while an unread live `KillAll` is also pending.
    // After legacy restore, a left-out root `send_message(nested2)` ahead of `KillAll` must be
    // ignored (because `stopped_by_starter` seeded `self.cut_off_nested`).
    let temp = home::Home::empty();
    let (mut adapter, reader) = session_with_nested(&temp, false);
    let start = json!({ "Role": "W", "Prompt": "Go" });
    append_steps(
        &temp,
        "child",
        &tool_steps("invoke_subagent", &start, &started_output("nested2")),
    );
    append_steps(&temp, "child", &[message_step("nested2", "Done 2")]);
    assert_eq!(
        poll_and_restore(&mut adapter, &reader),
        ["nested2 started", "nested2 completed: Done 2"]
    );
    append_steps(
        &temp,
        "child",
        &tool_steps("manage_subagents", &kill_nested2, "Killed."),
    );
    assert_eq!(poll_and_restore(&mut adapter, &reader), [""; 0]);
    assert_eq!(
        LiveStop::KillAll.feed(&mut adapter, "stop"),
        ["child stopped"]
    );
    let mut restored = strip_cut_off(&adapter);
    append_steps(&temp, "parent", &send_nested2);
    append_steps(&temp, "parent", &LiveStop::KillAll.steps());
    feed_live_text(&mut restored, "parent", 40);
    assert_eq!(
        poll_and_restore(&mut restored, &reader),
        [""; 0],
        "legacy stopped_by_starter must seed self.cut_off_nested even with unread live stop"
    );
    assert_nothing_runs(&mut restored, &reader, &temp, "legacy stopped_by_starter");

    // Case 2: idle `nested` under `stopped_subagents` (absent from `stopped_nested`, no unread
    // live resume): after legacy restore, root `send_message(nested)` starts no run.
    let temp = home::Home::empty();
    let (mut adapter, reader) = session_with_nested(&temp, false);
    assert_eq!(LiveStop::Kill.feed(&mut adapter, "kill"), ["child stopped"]);
    append_steps(&temp, "parent", &LiveStop::Kill.steps());
    assert_eq!(poll_and_restore(&mut adapter, &reader), [""; 0]);
    let mut restored = strip_cut_off(&adapter);
    message_from_parent(&mut restored, &temp, "nested");
    assert_eq!(poll_and_restore(&mut restored, &reader), [""; 0]);
    assert_eq!(LiveStop::KillAll.feed(&mut restored, "final"), [""; 0]);
    append_steps(&temp, "parent", &LiveStop::KillAll.steps());
    assert_eq!(poll_and_restore(&mut restored, &reader), [""; 0]);
    assert_nothing_runs(&mut restored, &reader, &temp, "legacy stopped_subagents");

    // Case 3: idle `nested` under an unread live `KillAll` (absent from `stopped_nested`, no
    // later unread live resume): after legacy restore, live root `send_message(nested)` starts no
    // run.
    let temp = home::Home::empty();
    let (mut adapter, reader) = session_with_nested(&temp, false);
    assert_eq!(
        LiveStop::KillAll.feed(&mut adapter, "stop"),
        ["child stopped"]
    );
    let mut restored = strip_cut_off(&adapter);
    feed_live_tool(
        &mut restored,
        "parent",
        "msg-nested",
        "send_message",
        &more_nested,
        "Sent.",
    );
    let _ = drain_events(&mut restored);
    append_steps(&temp, "parent", &LiveStop::KillAll.steps());
    append_steps(&temp, "parent", &send_nested);
    assert_eq!(poll_and_restore(&mut restored, &reader), [""; 0]);
    assert_eq!(LiveStop::KillAll.feed(&mut restored, "final"), [""; 0]);
    append_steps(&temp, "parent", &LiveStop::KillAll.steps());
    assert_eq!(poll_and_restore(&mut restored, &reader), [""; 0]);
    assert_nothing_runs(&mut restored, &reader, &temp, "legacy unread live stop");
}

/// When a `CANCELED` planner response or tool result precedes `USER_INPUT + STOPPED_NOTICE` (or
/// standalone `STOPPED_NOTICE`), `handle_transcript_interrupt` must keep suppressing descendant
/// re-cut-off until `pass_prompt`/`pass_live_call` crosses the post-interrupt boundary and must
/// not clear `interrupted_subagents` early so pre-interrupt completions between `CANCELED` and
/// `USER_INPUT` are preserved.
#[test]
fn canceled_record_before_stopped_notice_preserves_post_interrupt_nested_and_pre_interrupt_completion()
 {
    let start = json!({ "Role": "W", "Prompt": "Go" });
    let pre_child = json!({ "Recipient": "child", "Message": "Pre-stop" });
    let more_child = json!({ "Recipient": "child", "Message": "Resume" });
    let more_nested2 = json!({ "Recipient": "nested2", "Message": "More" });
    let send_pre_child = tool_steps("send_message", &pre_child, "Sent.");
    let send_child = tool_steps("send_message", &more_child, "Sent.");
    let send_nested2 = tool_steps("send_message", &more_nested2, "Sent.");
    let canceled_planner = json!({
        "type": "PLANNER_RESPONSE",
        "status": "CANCELED",
        "content": "partial",
        "tool_calls": []
    });
    let canceled_tool = [
        json!({
            "type": "PLANNER_RESPONSE",
            "status": "DONE",
            "tool_calls": [{ "name": "run_command", "args": { "CommandLine": "sleep 5" } }]
        }),
        json!({ "type": "GENERIC", "status": "CANCELED", "content": "canceled" }),
    ];

    // Subcase 1: already-popped live interrupt + `PlannerResponse(CANCELED)` + `USER_INPUT +
    // STOPPED_NOTICE` must not re-cut off `nested2` started after `child` resumed.
    let temp = home::Home::empty();
    let (mut adapter, reader) = session_with_nested(&temp, false);
    assert_eq!(
        LiveStop::Interrupt.feed(&mut adapter, "stop-1"),
        ["child stopped"]
    );
    assert_eq!(poll_and_restore(&mut adapter, &reader), [""; 0]);
    send_prompt(&mut adapter, "p1", "Go on");
    let _ = drain_events(&mut adapter);
    feed_live_tool(
        &mut adapter,
        "parent",
        "resume-child",
        "send_message",
        &more_child,
        "Sent.",
    );
    let _ = drain_events(&mut adapter);
    append_steps(
        &temp,
        "child",
        &tool_steps("invoke_subagent", &start, &started_output("nested2")),
    );
    append_steps(&temp, "child", &[message_step("nested2", "New done")]);
    assert_eq!(
        poll_and_restore(&mut adapter, &reader),
        ["nested2 started", "nested2 completed: New done"]
    );
    feed_live_tool(
        &mut adapter,
        "parent",
        "msg-nested2",
        "send_message",
        &more_nested2,
        "Sent.",
    );
    let _ = drain_events(&mut adapter);
    append_steps(&temp, "parent", &[canceled_planner]);
    append_steps(&temp, "parent", &LiveStop::Interrupt.steps());
    append_steps(&temp, "parent", &send_child);
    append_steps(&temp, "parent", &send_nested2);
    assert_eq!(poll_and_restore(&mut adapter, &reader), [""; 0]);
    assert_eq!(
        LiveStop::KillAll.feed(&mut adapter, "final"),
        ["nested2 stopped", "child stopped"]
    );
    append_steps(&temp, "parent", &LiveStop::KillAll.steps());
    assert_eq!(poll_and_restore(&mut adapter, &reader), [""; 0]);
    assert_nothing_runs(
        &mut adapter,
        &reader,
        &temp,
        "popped interrupt with canceled planner",
    );

    // Subcase 2: already-popped live interrupt + `Generic(CANCELED)` in Poll 4a (persisted across
    // restore), then pre-interrupt `child2` completion + standalone `STOPPED_NOTICE` + `USER_INPUT`
    // in Poll 4b must emit `child2`'s completion and keep `nested2` running.
    let temp = home::Home::empty();
    let (mut adapter, reader) = session_with_nested(&temp, false);
    feed_live_tool(
        &mut adapter,
        "parent",
        "start-child2",
        "invoke_subagent",
        &start,
        &started_output("child2"),
    );
    assert_eq!(lifecycle(&drain_events(&mut adapter)), ["child2 started"]);
    append_steps(
        &temp,
        "parent",
        &tool_steps("invoke_subagent", &start, &started_output("child2")),
    );
    assert_eq!(poll_and_restore(&mut adapter, &reader), [""; 0]);
    assert_eq!(
        LiveStop::Interrupt.feed(&mut adapter, "stop-1"),
        ["child stopped", "child2 stopped"]
    );
    assert_eq!(poll_and_restore(&mut adapter, &reader), [""; 0]);
    send_prompt(&mut adapter, "p1", "Go on");
    let _ = drain_events(&mut adapter);
    feed_live_tool(
        &mut adapter,
        "parent",
        "resume-child",
        "send_message",
        &more_child,
        "Sent.",
    );
    let _ = drain_events(&mut adapter);
    append_steps(
        &temp,
        "child",
        &tool_steps("invoke_subagent", &start, &started_output("nested2")),
    );
    append_steps(&temp, "child", &[message_step("nested2", "New done")]);
    assert_eq!(
        poll_and_restore(&mut adapter, &reader),
        ["nested2 started", "nested2 completed: New done"]
    );
    feed_live_tool(
        &mut adapter,
        "parent",
        "msg-nested2",
        "send_message",
        &more_nested2,
        "Sent.",
    );
    let _ = drain_events(&mut adapter);
    // Poll 4a: only `Generic(CANCELED)` is flushed (tests persisted boundary flag across restore).
    append_steps(&temp, "parent", &canceled_tool);
    assert_eq!(poll_and_restore(&mut adapter, &reader), [""; 0]);
    // Poll 4b: pre-interrupt `child2` completion, standalone `STOPPED_NOTICE`, then `USER_INPUT`.
    append_steps(
        &temp,
        "parent",
        &[
            message_step("child2", "Early done"),
            json!({ "type": "SYSTEM_MESSAGE", "status": "DONE", "content": STOPPED_NOTICE }),
            prompt_step("Go on"),
        ],
    );
    append_steps(&temp, "parent", &send_child);
    append_steps(&temp, "parent", &send_nested2);
    assert_eq!(
        poll_and_restore(&mut adapter, &reader),
        ["child2 completed: Early done"]
    );
    assert_eq!(
        LiveStop::KillAll.feed(&mut adapter, "final"),
        ["nested2 stopped", "child stopped"]
    );
    append_steps(&temp, "parent", &LiveStop::KillAll.steps());
    assert_eq!(poll_and_restore(&mut adapter, &reader), [""; 0]);
    assert_nothing_runs(
        &mut adapter,
        &reader,
        &temp,
        "popped interrupt split canceled and standalone notice",
    );

    // Subcase 3: unread live interrupt behind a pre-interrupt live call + `Generic(CANCELED)` +
    // pre-interrupt `child2` completion + `USER_INPUT + STOPPED_NOTICE` must emit `child2`'s
    // completion (not clear `interrupted_subagents` early) and keep `nested2` running.
    let temp = home::Home::empty();
    let (mut adapter, reader) = session_with_nested(&temp, false);
    feed_live_tool(
        &mut adapter,
        "parent",
        "start-child2",
        "invoke_subagent",
        &start,
        &started_output("child2"),
    );
    assert_eq!(lifecycle(&drain_events(&mut adapter)), ["child2 started"]);
    append_steps(
        &temp,
        "parent",
        &tool_steps("invoke_subagent", &start, &started_output("child2")),
    );
    assert_eq!(poll_and_restore(&mut adapter, &reader), [""; 0]);
    feed_live_tool(
        &mut adapter,
        "parent",
        "pre-call",
        "send_message",
        &pre_child,
        "Sent.",
    );
    let _ = drain_events(&mut adapter);
    assert_eq!(
        LiveStop::Interrupt.feed(&mut adapter, "stop-1"),
        ["child stopped", "child2 stopped"]
    );
    send_prompt(&mut adapter, "p1", "Go on");
    let _ = drain_events(&mut adapter);
    feed_live_tool(
        &mut adapter,
        "parent",
        "resume-child",
        "send_message",
        &more_child,
        "Sent.",
    );
    let _ = drain_events(&mut adapter);
    append_steps(
        &temp,
        "child",
        &tool_steps("invoke_subagent", &start, &started_output("nested2")),
    );
    append_steps(&temp, "child", &[message_step("nested2", "New done")]);
    assert_eq!(
        poll_and_restore(&mut adapter, &reader),
        ["nested2 started", "nested2 completed: New done"]
    );
    feed_live_tool(
        &mut adapter,
        "parent",
        "msg-nested2",
        "send_message",
        &more_nested2,
        "Sent.",
    );
    let _ = drain_events(&mut adapter);
    append_steps(&temp, "parent", &send_pre_child);
    append_steps(&temp, "parent", &canceled_tool);
    append_steps(&temp, "parent", &[message_step("child2", "Early done")]);
    append_steps(&temp, "parent", &LiveStop::Interrupt.steps());
    append_steps(&temp, "parent", &send_child);
    append_steps(&temp, "parent", &send_nested2);
    assert_eq!(
        poll_and_restore(&mut adapter, &reader),
        ["child2 completed: Early done"]
    );
    assert_eq!(
        LiveStop::KillAll.feed(&mut adapter, "final"),
        ["nested2 stopped", "child stopped"]
    );
    append_steps(&temp, "parent", &LiveStop::KillAll.steps());
    assert_eq!(poll_and_restore(&mut adapter, &reader), [""; 0]);
    assert_nothing_runs(
        &mut adapter,
        &reader,
        &temp,
        "unread interrupt with canceled tool and early completion",
    );
}

/// A genuinely transcript-only Turn 1 interrupt must still cut off idle `nested` even when a
/// later Turn 2 live interrupt sits in `unread_live` behind an unread `LiveCall` (or behind Turn
/// 2's prompt), so Turn 2's left-out undelivered `send_message(nested)` starts no run and Turn
/// 2's live interrupt emits no bogus `nested stopped`.
#[test]
fn transcript_only_turn_1_interrupt_cuts_off_nested_ahead_of_turn_2_live_interrupt() {
    let more_child = json!({ "Recipient": "child", "Message": "Resume" });
    let more_nested = json!({ "Recipient": "nested", "Message": "More" });
    let send_child = tool_steps("send_message", &more_child, "Sent.");
    let send_nested = tool_steps("send_message", &more_nested, "Sent.");

    // Case 1: `unread_live = [Prompt("P2"), send_message(child), Interrupt 2]`.
    let temp = home::Home::empty();
    let (mut adapter, reader) = session_with_nested(&temp, false);
    append_steps(&temp, "parent", &[message_step("child", "Bye")]);
    assert_eq!(
        poll_and_restore(&mut adapter, &reader),
        ["child completed: Bye"]
    );
    let p2 = send_prompt(&mut adapter, "p2", "P2");
    let _ = drain_events(&mut adapter);
    feed_live_tool(
        &mut adapter,
        "parent",
        "resume-child",
        "send_message",
        &more_child,
        "Sent.",
    );
    let _ = drain_events(&mut adapter);
    assert_eq!(interrupt_prompts(&mut adapter, &[p2]), ["child stopped"]);
    // Turn 1 transcript-only interrupt (`USER_INPUT("P2") + STOPPED_NOTICE`), followed by Turn 2's
    // left-out undelivered `send_message(nested)` and live `send_message(child)`.
    append_steps(
        &temp,
        "parent",
        &[
            prompt_step("P2"),
            json!({ "type": "SYSTEM_MESSAGE", "status": "DONE", "content": STOPPED_NOTICE }),
        ],
    );
    append_steps(&temp, "parent", &send_nested);
    append_steps(&temp, "parent", &send_child);
    feed_live_text(&mut adapter, "parent", 40);
    assert_eq!(
        poll_and_restore(&mut adapter, &reader),
        [""; 0],
        "Turn 1 transcript-only interrupt must cut off nested so Turn 2 left-out send starts no run"
    );
    append_steps(&temp, "parent", &LiveStop::Interrupt.steps());
    assert_eq!(poll_and_restore(&mut adapter, &reader), [""; 0]);
    assert_nothing_runs(
        &mut adapter,
        &reader,
        &temp,
        "transcript-only turn 1 interrupt behind live call",
    );

    // Case 2: `unread_live = [Prompt("P2"), Interrupt 2]` (no `LiveCall` before `Interrupt 2`).
    let temp = home::Home::empty();
    let (mut adapter, reader) = session_with_nested(&temp, false);
    append_steps(&temp, "parent", &[message_step("child", "Bye")]);
    assert_eq!(
        poll_and_restore(&mut adapter, &reader),
        ["child completed: Bye"]
    );
    let p2 = send_prompt(&mut adapter, "p2", "P2");
    let _ = drain_events(&mut adapter);
    assert_eq!(interrupt_prompts(&mut adapter, &[p2]), [""; 0]);
    append_steps(
        &temp,
        "parent",
        &[
            prompt_step("P2"),
            json!({ "type": "SYSTEM_MESSAGE", "status": "DONE", "content": STOPPED_NOTICE }),
        ],
    );
    append_steps(&temp, "parent", &send_nested);
    feed_live_text(&mut adapter, "parent", 40);
    assert_eq!(poll_and_restore(&mut adapter, &reader), [""; 0]);
    append_steps(&temp, "parent", &LiveStop::Interrupt.steps());
    assert_eq!(poll_and_restore(&mut adapter, &reader), [""; 0]);
    assert_nothing_runs(
        &mut adapter,
        &reader,
        &temp,
        "transcript-only turn 1 interrupt behind prompt",
    );
}

/// Polling `unread_live` while `child`/`nested` have not yet resumed a cut-off nested Subagent
/// records the poll frontier so:
/// (1) an already-polled undelivered root `send_message(nested)` (or depth-2 `send_message(deep)`)
///     after `send_message(child)` is never resurrected when `child`/`nested` later messages it;
/// (2) in a double interrupt where `child` only resumes `nested` in Turn 3, `clear_nested_stop`
///     attaches `cleared_cut_off_nested` onto Turn 3's `send_child #2` rather than pre-Interrupt-2
///     `send_child #1`; and
/// (3) a second starter `send_message(nested)` before `parent` flushes does not erase
///     `self.cut_off_nested` and resurrect an earlier undelivered `send_message(nested)`.
#[test]
fn poll_frontier_preserves_order_for_undelivered_sends_and_double_interrupt_turn_3_resume() {
    let more_child = json!({ "Recipient": "child", "Message": "Resume" });
    let more_child_2 = json!({ "Recipient": "child", "Message": "Resume 2" });
    let more_nested = json!({ "Recipient": "nested", "Message": "More" });
    let more_nested_2 = json!({ "Recipient": "nested", "Message": "More 2" });
    let more_deep = json!({ "Recipient": "deep", "Message": "More" });
    let send_child = tool_steps("send_message", &more_child, "Sent.");
    let send_child_2 = tool_steps("send_message", &more_child_2, "Sent.");
    let send_nested = tool_steps("send_message", &more_nested, "Sent.");
    let send_nested_2 = tool_steps("send_message", &more_nested_2, "Sent.");
    let send_deep = tool_steps("send_message", &more_deep, "Sent.");

    // Case 1: undelivered root `send_message(nested)` after `send_message(child)`, observed by
    // Poll 2.5 while `child` has written nothing, must stay ignored after `child` resumes `nested`.
    let temp = home::Home::empty();
    let (mut adapter, reader) = session_with_nested(&temp, false);
    assert_eq!(
        LiveStop::Interrupt.feed(&mut adapter, "stop-1"),
        ["child stopped"]
    );
    assert_eq!(poll_and_restore(&mut adapter, &reader), [""; 0]);
    send_prompt(&mut adapter, "p1", "Go on");
    let _ = drain_events(&mut adapter);
    feed_live_tool(
        &mut adapter,
        "parent",
        "resume-child",
        "send_message",
        &more_child,
        "Sent.",
    );
    let _ = drain_events(&mut adapter);
    feed_live_tool(
        &mut adapter,
        "parent",
        "undelivered-nested",
        "send_message",
        &more_nested,
        "Sent.",
    );
    let _ = drain_events(&mut adapter);
    // Poll 2.5: `child` has written nothing yet -> proves `send_message(nested)` was undelivered.
    assert_eq!(poll_and_restore(&mut adapter, &reader), [""; 0]);
    // Now `child` resumes `nested` + `"After child"`; Poll 3 reads `child` before `parent` flushes.
    append_steps(&temp, "child", &send_nested);
    append_steps(&temp, "child", &[message_step("nested", "After child")]);
    assert_eq!(
        poll_and_restore(&mut adapter, &reader),
        ["nested completed: After child"]
    );
    // Poll 4 flushes `parent`; must NOT resurrect the earlier undelivered `send_message(nested)`.
    append_steps(&temp, "parent", &LiveStop::Interrupt.steps());
    append_steps(&temp, "parent", &send_child);
    append_steps(&temp, "parent", &send_nested);
    assert_eq!(poll_and_restore(&mut adapter, &reader), [""; 0]);
    assert_eq!(
        LiveStop::KillAll.feed(&mut adapter, "final"),
        ["child stopped"],
        "polled undelivered send_message(nested) after send_child must not overwrite After child"
    );
    append_steps(&temp, "parent", &LiveStop::KillAll.steps());
    assert_eq!(poll_and_restore(&mut adapter, &reader), [""; 0]);
    assert_nothing_runs(&mut adapter, &reader, &temp, "case 1 depth-1 poll frontier");

    // Case 2: depth-2 variant with undelivered `send_message(deep)` after `send_message(child)`
    // observed in Poll 2.5 before `child` messages `nested` and `nested` messages `deep`.
    let temp = home::Home::empty();
    let (mut adapter, reader) = session_with_deep(&temp, false);
    assert_eq!(
        LiveStop::Interrupt.feed(&mut adapter, "stop-1"),
        ["nested stopped", "child stopped"]
    );
    assert_eq!(poll_and_restore(&mut adapter, &reader), [""; 0]);
    send_prompt(&mut adapter, "p1", "Go on");
    let _ = drain_events(&mut adapter);
    feed_live_tool(
        &mut adapter,
        "parent",
        "resume-child",
        "send_message",
        &more_child,
        "Sent.",
    );
    let _ = drain_events(&mut adapter);
    feed_live_tool(
        &mut adapter,
        "parent",
        "undelivered-deep",
        "send_message",
        &more_deep,
        "Sent.",
    );
    let _ = drain_events(&mut adapter);
    assert_eq!(poll_and_restore(&mut adapter, &reader), [""; 0]);
    append_steps(&temp, "child", &send_nested);
    append_steps(&temp, "nested", &send_deep);
    append_steps(&temp, "nested", &[message_step("deep", "After nested")]);
    append_steps(&temp, "child", &[message_step("nested", "Nested done")]);
    assert_eq!(
        poll_and_restore(&mut adapter, &reader),
        [
            "deep completed: After nested",
            "nested completed: Nested done"
        ]
    );
    append_steps(&temp, "parent", &LiveStop::Interrupt.steps());
    append_steps(&temp, "parent", &send_child);
    append_steps(&temp, "parent", &send_deep);
    assert_eq!(poll_and_restore(&mut adapter, &reader), [""; 0]);
    assert_eq!(
        LiveStop::KillAll.feed(&mut adapter, "final"),
        ["child stopped"],
        "polled undelivered send_message(deep) after send_child must not overwrite After nested"
    );
    append_steps(&temp, "parent", &LiveStop::KillAll.steps());
    assert_eq!(poll_and_restore(&mut adapter, &reader), [""; 0]);
    assert_nothing_runs(&mut adapter, &reader, &temp, "case 2 depth-2 poll frontier");

    // Case 3: double interrupt where `child` only resumes `nested` in Turn 3 (Poll 2.5 saw
    // `Interrupt 2` while `child` had written nothing). Turn 3's clear must attach onto
    // `send_child #2`, so live and post-flush Turn 3 root `send_message(nested)` work.
    let temp = home::Home::empty();
    let (mut adapter, reader) = session_with_nested(&temp, false);
    assert_eq!(
        LiveStop::Interrupt.feed(&mut adapter, "stop-1"),
        ["child stopped"]
    );
    assert_eq!(poll_and_restore(&mut adapter, &reader), [""; 0]);
    let p2 = send_prompt(&mut adapter, "p2", "Prompt 2");
    let _ = drain_events(&mut adapter);
    feed_live_tool(
        &mut adapter,
        "parent",
        "send-child-1",
        "send_message",
        &more_child,
        "Sent.",
    );
    let _ = drain_events(&mut adapter);
    assert_eq!(interrupt_prompts(&mut adapter, &[p2]), ["child stopped"]);
    // Poll 2.5: marks `Prompt 2`, `send_child #1`, and `Interrupt 2` as `seen_by_poll`.
    assert_eq!(poll_and_restore(&mut adapter, &reader), [""; 0]);
    send_prompt(&mut adapter, "p3", "Prompt 3");
    let _ = drain_events(&mut adapter);
    feed_live_tool(
        &mut adapter,
        "parent",
        "send-child-2",
        "send_message",
        &more_child_2,
        "Sent.",
    );
    let _ = drain_events(&mut adapter);
    // In Turn 3, `child` writes `send_message(nested)` + `"After Resume 2"`.
    append_steps(&temp, "child", &send_nested);
    append_steps(&temp, "child", &[message_step("nested", "After Resume 2")]);
    assert_eq!(
        poll_and_restore(&mut adapter, &reader),
        ["nested completed: After Resume 2"]
    );
    // Valid live Turn 3 root `send_message(nested)` BEFORE Poll 4 flushes `parent`.
    feed_live_tool(
        &mut adapter,
        "parent",
        "valid-turn-3-nested",
        "send_message",
        &more_nested_2,
        "Sent.",
    );
    let _ = drain_events(&mut adapter);
    // Poll 4 flushes `parent`.
    append_steps(
        &temp,
        "parent",
        &[
            prompt_step("Prompt 2"),
            json!({ "type": "SYSTEM_MESSAGE", "status": "DONE", "content": STOPPED_NOTICE }),
        ],
    );
    append_steps(&temp, "parent", &send_child);
    append_steps(
        &temp,
        "parent",
        &[
            prompt_step("Prompt 3"),
            json!({ "type": "SYSTEM_MESSAGE", "status": "DONE", "content": STOPPED_NOTICE }),
        ],
    );
    append_steps(&temp, "parent", &send_child_2);
    append_steps(&temp, "parent", &send_nested_2);
    assert_eq!(poll_and_restore(&mut adapter, &reader), [""; 0]);
    assert_eq!(
        LiveStop::KillAll.feed(&mut adapter, "final"),
        ["nested stopped", "child stopped"],
        "Turn 3 child resume after seen Interrupt 2 must un-cut-off nested for Turn 3 root send"
    );
    append_steps(&temp, "parent", &LiveStop::KillAll.steps());
    assert_eq!(poll_and_restore(&mut adapter, &reader), [""; 0]);
    assert_nothing_runs(
        &mut adapter,
        &reader,
        &temp,
        "case 3 double interrupt turn 3 resume",
    );

    // Case 4: `child` sends two `send_message(nested)` calls before `parent` flushes
    // `[Prompt, undelivered send_message(nested), send_message(child)]`; the second
    // `clear_nested_stop` must not erase `self.cut_off_nested` and resurrect the earlier
    // undelivered `send_message(nested)`.
    let temp = home::Home::empty();
    let (mut adapter, reader) = session_with_nested(&temp, false);
    assert_eq!(
        LiveStop::Interrupt.feed(&mut adapter, "stop-1"),
        ["child stopped"]
    );
    assert_eq!(poll_and_restore(&mut adapter, &reader), [""; 0]);
    send_prompt(&mut adapter, "p1", "Go on");
    let _ = drain_events(&mut adapter);
    feed_live_tool(
        &mut adapter,
        "parent",
        "undelivered-nested",
        "send_message",
        &more_nested,
        "Sent.",
    );
    let _ = drain_events(&mut adapter);
    feed_live_tool(
        &mut adapter,
        "parent",
        "resume-child",
        "send_message",
        &more_child,
        "Sent.",
    );
    let _ = drain_events(&mut adapter);
    append_steps(&temp, "child", &send_nested);
    append_steps(&temp, "child", &[message_step("nested", "First")]);
    append_steps(&temp, "child", &send_nested_2);
    append_steps(&temp, "child", &[message_step("nested", "Second")]);
    assert_eq!(
        poll_and_restore(&mut adapter, &reader),
        ["nested completed: First", "nested completed: Second"]
    );
    append_steps(&temp, "parent", &LiveStop::Interrupt.steps());
    append_steps(&temp, "parent", &send_nested);
    append_steps(&temp, "parent", &send_child);
    assert_eq!(poll_and_restore(&mut adapter, &reader), [""; 0]);
    assert_eq!(
        LiveStop::KillAll.feed(&mut adapter, "final"),
        ["child stopped"],
        "repeated starter resume before flush must not resurrect earlier undelivered root send"
    );
    append_steps(&temp, "parent", &LiveStop::KillAll.steps());
    assert_eq!(poll_and_restore(&mut adapter, &reader), [""; 0]);
    assert_nothing_runs(
        &mut adapter,
        &reader,
        &temp,
        "case 4 repeated starter resume",
    );
}

/// When `pass_live_call` reaches a post-interrupt `send_message(child)` carrying
/// `cleared_cut_off_nested = {nested}`, it must settle pre-interrupt left-out `send_message(nested)`
/// runs admitted via `interrupted_nested` BEFORE `reach_through` removes `nested` from
/// `interrupted_nested`, and `reach_live_step` must then clear the stale pre-interrupt
/// `stopped_nested`/`stopped_nested_runs` state so subsequent runs after `"After"` are clean.
#[test]
fn pass_live_call_settles_interrupted_nested_before_cleared_cut_off_nested() {
    let more_child = json!({ "Recipient": "child", "Message": "Resume" });
    let more_nested = json!({ "Recipient": "nested", "Message": "More" });
    let more_nested_2 = json!({ "Recipient": "nested", "Message": "More 2" });
    let send_child = tool_steps("send_message", &more_child, "Sent.");
    let send_nested = tool_steps("send_message", &more_nested, "Sent.");
    let send_nested_2 = tool_steps("send_message", &more_nested_2, "Sent.");

    let temp = home::Home::empty();
    let (mut adapter, reader) = session_with_nested(&temp, false);
    append_steps(&temp, "parent", &[message_step("child", "Bye")]);
    assert_eq!(
        poll_and_restore(&mut adapter, &reader),
        ["child completed: Bye"]
    );
    assert_eq!(LiveStop::Interrupt.feed(&mut adapter, "stop-1"), [""; 0]);
    assert_eq!(poll_and_restore(&mut adapter, &reader), [""; 0]);
    // Post-interrupt live `send_message(child)` with no matching prompt ahead.
    feed_live_tool(
        &mut adapter,
        "parent",
        "resume-child",
        "send_message",
        &more_child,
        "Sent.",
    );
    let _ = drain_events(&mut adapter);
    // Poll 3 reads `child` resuming `nested` + `"After"` before `parent` flushes, attaching
    // `cleared_cut_off_nested = {nested}` onto `unread_live[0]` (`send_message(child)`).
    append_steps(&temp, "child", &send_nested);
    append_steps(&temp, "child", &[message_step("nested", "After")]);
    assert_eq!(
        poll_and_restore(&mut adapter, &reader),
        ["nested completed: After"]
    );
    // Poll 4 flushes pre-interrupt left-out `send_message(nested)` followed by `send_message(child)`.
    append_steps(&temp, "parent", &send_nested);
    append_steps(&temp, "parent", &send_child);
    feed_live_text(&mut adapter, "parent", 20);
    assert_eq!(
        poll_and_restore(&mut adapter, &reader),
        ["nested stopped"],
        "pass_live_call must settle interrupted_nested before reach_through clears it"
    );
    // Now a subsequent valid root `send_message(nested)` that finishes `"After 2"` before a live
    // `KillAll` must not inherit stale `stopped_nested_runs` from the settled pre-interrupt run.
    feed_live_tool(
        &mut adapter,
        "parent",
        "valid-after",
        "send_message",
        &more_nested_2,
        "Sent.",
    );
    let _ = drain_events(&mut adapter);
    append_steps(&temp, "parent", &send_nested_2);
    append_steps(&temp, "child", &[message_step("nested", "After 2")]);
    assert_eq!(
        LiveStop::KillAll.feed(&mut adapter, "final"),
        ["nested stopped", "child stopped"]
    );
    assert_eq!(
        poll_and_restore(&mut adapter, &reader),
        ["nested completed: After 2"],
        "After 2 must replace live nested stopped without a bogus extra Stopped from stale balance"
    );
    append_steps(&temp, "parent", &LiveStop::KillAll.steps());
    assert_eq!(poll_and_restore(&mut adapter, &reader), [""; 0]);
    assert_nothing_runs(
        &mut adapter,
        &reader,
        &temp,
        "pass_live_call settles interrupted before cleared cut off",
    );
}

/// Popped live interrupts are bound to the prompt texts popped ahead of them so a transcript-only
/// Turn 1 interrupt cannot steal Turn 2's popped interrupt (or unread live interrupt behind
/// `Prompt("P2")` when `step_prompt` is `None` on `CANCELED` or standalone `STOPPED_NOTICE`) and
/// leave Turn 2's interrupt to cut off Turn 3's `nested2`.
#[test]
fn turn_1_transcript_interrupt_cannot_steal_turn_2_popped_or_unread_live_interrupt() {
    let start = json!({ "Role": "W", "Prompt": "Go" });
    let pre_child = json!({ "Recipient": "child", "Message": "Pre-stop" });
    let more_child = json!({ "Recipient": "child", "Message": "Resume" });
    let more_nested2 = json!({ "Recipient": "nested2", "Message": "More" });
    let send_pre_child = tool_steps("send_message", &pre_child, "Sent.");
    let send_child = tool_steps("send_message", &more_child, "Sent.");
    let send_nested2 = tool_steps("send_message", &more_nested2, "Sent.");
    let canceled_planner = json!({
        "type": "PLANNER_RESPONSE",
        "status": "CANCELED",
        "content": "partial",
        "tool_calls": []
    });
    let canceled_tool = [
        json!({
            "type": "PLANNER_RESPONSE",
            "status": "DONE",
            "tool_calls": [{ "name": "run_command", "args": { "CommandLine": "sleep 5" } }]
        }),
        json!({ "type": "GENERIC", "status": "CANCELED", "content": "canceled" }),
    ];

    // Case 1: Turn 1 interrupted transcript-only (`USER_INPUT("P2") + STOPPED_NOTICE`), Turn 2
    // runs live `Prompt("P2")` + live `Interrupt 2` popped in Poll 2, Turn 3 sends live
    // `Prompt("P3")` + `send_child` -> `child` starts `nested2` ("New done", read in Poll 3) +
    // live `send_message(nested2)`. Tested both unsplit and split across polls (including with
    // `nested2` still running in `running_nested` when Turn 1 flushes).
    for split_and_running in [false, true] {
        let temp = home::Home::empty();
        let (mut adapter, reader) = session_with_nested(&temp, false);
        append_steps(&temp, "parent", &[message_step("child", "Bye")]);
        assert_eq!(
            poll_and_restore(&mut adapter, &reader),
            ["child completed: Bye"]
        );
        // Turn 2 live prompt + live interrupt popped in Poll 2 before parent flushes.
        let p2 = send_prompt(&mut adapter, "p2", "P2");
        let _ = drain_events(&mut adapter);
        assert_eq!(interrupt_prompts(&mut adapter, &[p2]), [""; 0]);
        assert_eq!(poll_and_restore(&mut adapter, &reader), [""; 0]);
        // Turn 3 live prompt + `send_child`; `child` starts `nested2`.
        send_prompt(&mut adapter, "p3", "P3");
        let _ = drain_events(&mut adapter);
        feed_live_tool(
            &mut adapter,
            "parent",
            "resume-child",
            "send_message",
            &more_child,
            "Sent.",
        );
        let _ = drain_events(&mut adapter);
        append_steps(
            &temp,
            "child",
            &tool_steps("invoke_subagent", &start, &started_output("nested2")),
        );
        if split_and_running {
            assert_eq!(poll_and_restore(&mut adapter, &reader), ["nested2 started"]);
        } else {
            append_steps(&temp, "child", &[message_step("nested2", "New done")]);
            assert_eq!(
                poll_and_restore(&mut adapter, &reader),
                ["nested2 started", "nested2 completed: New done"]
            );
            feed_live_tool(
                &mut adapter,
                "parent",
                "msg-nested2",
                "send_message",
                &more_nested2,
                "Sent.",
            );
            let _ = drain_events(&mut adapter);
        }
        // Poll 4(a): flush Turn 1's `[USER_INPUT("P2"), STOPPED_NOTICE]`.
        append_steps(
            &temp,
            "parent",
            &[
                prompt_step("P2"),
                json!({ "type": "SYSTEM_MESSAGE", "status": "DONE", "content": STOPPED_NOTICE }),
            ],
        );
        if split_and_running {
            assert_eq!(
                poll_and_restore(&mut adapter, &reader),
                [""; 0],
                "Turn 1 transcript-only interrupt must not stop Turn 3's running nested2"
            );
        }
        // Turn 2's `[USER_INPUT("P3"), STOPPED_NOTICE]` + Turn 3's calls.
        append_steps(
            &temp,
            "parent",
            &[
                prompt_step("P3"),
                json!({ "type": "SYSTEM_MESSAGE", "status": "DONE", "content": STOPPED_NOTICE }),
            ],
        );
        append_steps(&temp, "parent", &send_child);
        if !split_and_running {
            append_steps(&temp, "parent", &send_nested2);
        }
        assert_eq!(poll_and_restore(&mut adapter, &reader), [""; 0]);
        assert_eq!(
            LiveStop::KillAll.feed(&mut adapter, "final"),
            ["nested2 stopped", "child stopped"],
            "split_and_running={split_and_running}: Turn 3 nested2 must stay running"
        );
        append_steps(&temp, "parent", &LiveStop::KillAll.steps());
        assert_eq!(poll_and_restore(&mut adapter, &reader), [""; 0]);
        assert_nothing_runs(
            &mut adapter,
            &reader,
            &temp,
            "scoped popped interrupt with turn 1 transcript-only interrupt",
        );
    }

    // Case 2: `step_prompt == None` (`PlannerResponse(CANCELED)`, `Generic(CANCELED)`, and
    // standalone `SYSTEM_MESSAGE(STOPPED_NOTICE)` before `USER_INPUT("P2")`), both unsplit and
    // split across polls, must not skip `Prompt("P2")` and steal Turn 2's unread live interrupt.
    #[derive(Clone, Copy)]
    enum Turn1Record {
        CanceledPlanner,
        CanceledTool,
        StandaloneNotice,
    }
    for (record_kind, split_poll) in [
        (Turn1Record::CanceledPlanner, false),
        (Turn1Record::CanceledTool, false),
        (Turn1Record::StandaloneNotice, false),
        (Turn1Record::CanceledPlanner, true),
        (Turn1Record::StandaloneNotice, true),
    ] {
        let temp = home::Home::empty();
        let (mut adapter, reader) = session_with_nested(&temp, false);
        append_steps(&temp, "parent", &[message_step("child", "Bye")]);
        assert_eq!(
            poll_and_restore(&mut adapter, &reader),
            ["child completed: Bye"]
        );
        // Turn 1 live `send_pre` blocks `reach_interrupts` in Poll 2.
        feed_live_tool(
            &mut adapter,
            "parent",
            "pre-call",
            "send_message",
            &pre_child,
            "Sent.",
        );
        let _ = drain_events(&mut adapter);
        // Turn 2 live `Prompt("P2")` + live `Interrupt 2`.
        let p2 = send_prompt(&mut adapter, "p2", "P2");
        let _ = drain_events(&mut adapter);
        assert_eq!(interrupt_prompts(&mut adapter, &[p2]), ["child stopped"]);
        // Turn 3 live `Prompt("P3")` + live `send_child` -> `child` starts `nested2`.
        send_prompt(&mut adapter, "p3", "P3");
        let _ = drain_events(&mut adapter);
        feed_live_tool(
            &mut adapter,
            "parent",
            "resume-child",
            "send_message",
            &more_child,
            "Sent.",
        );
        let _ = drain_events(&mut adapter);
        append_steps(
            &temp,
            "child",
            &tool_steps("invoke_subagent", &start, &started_output("nested2")),
        );
        append_steps(&temp, "child", &[message_step("nested2", "New done")]);
        assert_eq!(
            poll_and_restore(&mut adapter, &reader),
            ["nested2 started", "nested2 completed: New done"]
        );
        feed_live_tool(
            &mut adapter,
            "parent",
            "msg-nested2",
            "send_message",
            &more_nested2,
            "Sent.",
        );
        let _ = drain_events(&mut adapter);
        // Poll 3(a): flush `send_pre` + Turn 1 `step_prompt == None` interrupt record.
        append_steps(&temp, "parent", &send_pre_child);
        match record_kind {
            Turn1Record::CanceledPlanner => {
                append_steps(&temp, "parent", std::slice::from_ref(&canceled_planner));
            }
            Turn1Record::CanceledTool => append_steps(&temp, "parent", &canceled_tool),
            Turn1Record::StandaloneNotice => append_steps(
                &temp,
                "parent",
                &[json!({ "type": "SYSTEM_MESSAGE", "status": "DONE", "content": STOPPED_NOTICE })],
            ),
        }
        if split_poll {
            assert_eq!(poll_and_restore(&mut adapter, &reader), [""; 0]);
        }
        append_steps(
            &temp,
            "parent",
            &[
                prompt_step("P2"),
                prompt_step("P3"),
                json!({ "type": "SYSTEM_MESSAGE", "status": "DONE", "content": STOPPED_NOTICE }),
            ],
        );
        append_steps(&temp, "parent", &send_child);
        append_steps(&temp, "parent", &send_nested2);
        assert_eq!(poll_and_restore(&mut adapter, &reader), [""; 0]);
        assert_eq!(
            LiveStop::KillAll.feed(&mut adapter, "final"),
            ["nested2 stopped", "child stopped"],
            "step_prompt=None must not steal Turn 2's unread live interrupt (split={split_poll})"
        );
        append_steps(&temp, "parent", &LiveStop::KillAll.steps());
        assert_eq!(poll_and_restore(&mut adapter, &reader), [""; 0]);
        assert_nothing_runs(
            &mut adapter,
            &reader,
            &temp,
            "step_prompt none does not steal turn 2 interrupt",
        );
    }
}

/// When a child transcript clears a cut-off nested Subagent while the ancestor resume
/// (`send_message(child)`) is either left out of live output or still in flight in
/// `pending_calls`, `clear_nested_stop` defers clearing `cut_off_nested` via
/// `pending_cleared_cut_off_nested` so:
/// (1) `[send_nested, send_child]` keeps an earlier undelivered live `send_message(nested)` (or
///     depth-2 `send_message(deep)`) ignored rather than resurrecting it;
/// (2) `[send_child, send_nested]` delivers `send_message(nested)` once the left-out ancestor
///     resume precedes it in the parent transcript;
/// (3) an in-flight `send_message(child)` in `pending_calls` receives `cleared_cut_off_nested`
///     when its `ToolCallFinished` arrives; and
/// (4) new live root `send_message(nested)` calls after Poll 3 work immediately while deferred.
#[test]
fn deferred_cut_off_clear_preserves_order_for_left_out_and_in_flight_ancestor_resumes() {
    let more_child = json!({ "Recipient": "child", "Message": "Resume" });
    let more_nested = json!({ "Recipient": "nested", "Message": "More" });
    let more_nested_2 = json!({ "Recipient": "nested", "Message": "More 2" });
    let more_deep = json!({ "Recipient": "deep", "Message": "More" });
    let send_child = tool_steps("send_message", &more_child, "Sent.");
    let send_nested = tool_steps("send_message", &more_nested, "Sent.");
    let send_nested_2 = tool_steps("send_message", &more_nested_2, "Sent.");
    let send_deep = tool_steps("send_message", &more_deep, "Sent.");

    // Case 1 & 2: `[P2 + STOPPED_NOTICE, undelivered send_nested, send_child]` with `send_child`
    // either left out of live output or in flight in `pending_calls` during Poll 3.
    for in_flight in [false, true] {
        let temp = home::Home::empty();
        let (mut adapter, reader) = session_with_nested(&temp, false);
        append_steps(&temp, "parent", &[message_step("child", "Bye")]);
        assert_eq!(
            poll_and_restore(&mut adapter, &reader),
            ["child completed: Bye"]
        );
        assert_eq!(LiveStop::Interrupt.feed(&mut adapter, "stop-1"), [""; 0]);
        assert_eq!(poll_and_restore(&mut adapter, &reader), [""; 0]);
        send_prompt(&mut adapter, "p2", "Go on");
        let _ = drain_events(&mut adapter);
        feed_live_tool(
            &mut adapter,
            "parent",
            "undelivered-nested",
            "send_message",
            &more_nested,
            "Sent.",
        );
        let _ = drain_events(&mut adapter);
        if in_flight {
            // Start `send_message(child)` live without finishing it yet (`pending_calls`).
            feed_json(
                &mut adapter,
                &json!({
                    "jsonrpc": "2.0",
                    "method": "session/update",
                    "params": {
                        "sessionId": "parent",
                        "update": {
                            "sessionUpdate": "tool_call",
                            "toolCallId": "in-flight-child",
                            "name": "send_message",
                            "kind": "other",
                            "status": "in_progress",
                            "title": "send_message",
                            "rawInput": more_child
                        }
                    }
                }),
            );
            let _ = drain_events(&mut adapter);
        }
        append_steps(&temp, "child", &send_nested);
        append_steps(&temp, "child", &[message_step("nested", "After child")]);
        // Poll 3 reads `child` while `send_child` is absent from `unread_live`.
        assert_eq!(
            poll_and_restore(&mut adapter, &reader),
            ["nested completed: After child"]
        );
        if in_flight {
            // `send_message(child)` finishes live -> attaches `cleared_cut_off_nested = {nested}`.
            feed_json(
                &mut adapter,
                &json!({
                    "jsonrpc": "2.0",
                    "method": "session/update",
                    "params": {
                        "sessionId": "parent",
                        "update": {
                            "sessionUpdate": "tool_call_update",
                            "toolCallId": "in-flight-child",
                            "status": "completed",
                            "rawOutput": { "output": "Sent." }
                        }
                    }
                }),
            );
            let _ = drain_events(&mut adapter);
        }
        append_steps(&temp, "parent", &LiveStop::Interrupt.steps());
        append_steps(&temp, "parent", &send_nested);
        append_steps(&temp, "parent", &send_child);
        if !in_flight {
            feed_live_text(&mut adapter, "parent", 30);
        }
        assert_eq!(poll_and_restore(&mut adapter, &reader), [""; 0]);
        assert_eq!(
            LiveStop::KillAll.feed(&mut adapter, "final"),
            ["child stopped"],
            "in_flight={in_flight}: earlier undelivered send_nested must not overwrite After child"
        );
        append_steps(&temp, "parent", &LiveStop::KillAll.steps());
        assert_eq!(poll_and_restore(&mut adapter, &reader), [""; 0]);
        assert_nothing_runs(
            &mut adapter,
            &reader,
            &temp,
            "deferred clear keeps earlier undelivered send ignored",
        );
    }

    // Case 3: left-out `send_child` precedes live `send_nested` (`[P2 + STOPPED_NOTICE,
    // send_child, send_nested]`): deferred clear skips `ignored_cut_off` in Poll 3 and delivers
    // `send_nested` once `send_child` is reached in Poll 4.
    let temp = home::Home::empty();
    let (mut adapter, reader) = session_with_nested(&temp, false);
    append_steps(&temp, "parent", &[message_step("child", "Bye")]);
    assert_eq!(
        poll_and_restore(&mut adapter, &reader),
        ["child completed: Bye"]
    );
    assert_eq!(LiveStop::Interrupt.feed(&mut adapter, "stop-1"), [""; 0]);
    assert_eq!(poll_and_restore(&mut adapter, &reader), [""; 0]);
    send_prompt(&mut adapter, "p2", "Go on");
    let _ = drain_events(&mut adapter);
    feed_live_tool(
        &mut adapter,
        "parent",
        "delivered-nested",
        "send_message",
        &more_nested,
        "Sent.",
    );
    let _ = drain_events(&mut adapter);
    append_steps(&temp, "child", &send_nested);
    append_steps(&temp, "child", &[message_step("nested", "After child")]);
    assert_eq!(
        poll_and_restore(&mut adapter, &reader),
        ["nested completed: After child"]
    );
    append_steps(&temp, "parent", &LiveStop::Interrupt.steps());
    append_steps(&temp, "parent", &send_child);
    append_steps(&temp, "parent", &send_nested);
    feed_live_text(&mut adapter, "parent", 30);
    assert_eq!(poll_and_restore(&mut adapter, &reader), [""; 0]);
    assert_eq!(
        LiveStop::KillAll.feed(&mut adapter, "final"),
        ["nested stopped", "child stopped"],
        "send_nested after left-out send_child must deliver and run"
    );
    append_steps(&temp, "parent", &LiveStop::KillAll.steps());
    assert_eq!(poll_and_restore(&mut adapter, &reader), [""; 0]);
    assert_nothing_runs(
        &mut adapter,
        &reader,
        &temp,
        "left-out send_child before send_nested",
    );

    // Case 4: new live `send_nested_2` sent AFTER Poll 3 while `nested` is deferred in
    // `pending_cleared_cut_off_nested` works immediately, while the earlier undelivered
    // `send_nested` before left-out `send_child` stays ignored.
    let temp = home::Home::empty();
    let (mut adapter, reader) = session_with_nested(&temp, false);
    append_steps(&temp, "parent", &[message_step("child", "Bye")]);
    assert_eq!(
        poll_and_restore(&mut adapter, &reader),
        ["child completed: Bye"]
    );
    assert_eq!(LiveStop::Interrupt.feed(&mut adapter, "stop-1"), [""; 0]);
    assert_eq!(poll_and_restore(&mut adapter, &reader), [""; 0]);
    send_prompt(&mut adapter, "p2", "Go on");
    let _ = drain_events(&mut adapter);
    feed_live_tool(
        &mut adapter,
        "parent",
        "undelivered-nested",
        "send_message",
        &more_nested,
        "Sent.",
    );
    let _ = drain_events(&mut adapter);
    append_steps(&temp, "child", &send_nested);
    append_steps(&temp, "child", &[message_step("nested", "After child")]);
    assert_eq!(
        poll_and_restore(&mut adapter, &reader),
        ["nested completed: After child"]
    );
    // Valid live post-clear send while `send_child` is still left out.
    feed_live_tool(
        &mut adapter,
        "parent",
        "valid-nested-2",
        "send_message",
        &more_nested_2,
        "Sent.",
    );
    let _ = drain_events(&mut adapter);
    append_steps(&temp, "parent", &LiveStop::Interrupt.steps());
    append_steps(&temp, "parent", &send_nested);
    append_steps(&temp, "parent", &send_child);
    append_steps(&temp, "parent", &send_nested_2);
    feed_live_text(&mut adapter, "parent", 40);
    assert_eq!(poll_and_restore(&mut adapter, &reader), [""; 0]);
    assert_eq!(
        LiveStop::KillAll.feed(&mut adapter, "final"),
        ["nested stopped", "child stopped"]
    );
    append_steps(&temp, "parent", &LiveStop::KillAll.steps());
    assert_eq!(poll_and_restore(&mut adapter, &reader), [""; 0]);
    assert_nothing_runs(
        &mut adapter,
        &reader,
        &temp,
        "post-clear live send while deferred",
    );

    // Case 5: depth-2 variant (`child` -> `nested` -> `deep`) with left-out `send_child` after
    // undelivered live `send_message(deep)`.
    let temp = home::Home::empty();
    let (mut adapter, reader) = session_with_deep(&temp, false);
    append_steps(&temp, "child", &[message_step("nested", "Nested bye")]);
    append_steps(&temp, "parent", &[message_step("child", "Bye")]);
    assert_eq!(
        poll_and_restore(&mut adapter, &reader),
        ["nested completed: Nested bye", "child completed: Bye"]
    );
    assert_eq!(LiveStop::Interrupt.feed(&mut adapter, "stop-1"), [""; 0]);
    assert_eq!(poll_and_restore(&mut adapter, &reader), [""; 0]);
    send_prompt(&mut adapter, "p2", "Go on");
    let _ = drain_events(&mut adapter);
    feed_live_tool(
        &mut adapter,
        "parent",
        "undelivered-deep",
        "send_message",
        &more_deep,
        "Sent.",
    );
    let _ = drain_events(&mut adapter);
    append_steps(&temp, "child", &send_nested);
    append_steps(&temp, "nested", &send_deep);
    append_steps(&temp, "nested", &[message_step("deep", "After nested")]);
    append_steps(&temp, "child", &[message_step("nested", "Nested after")]);
    assert_eq!(
        poll_and_restore(&mut adapter, &reader),
        [
            "deep completed: After nested",
            "nested completed: Nested after"
        ]
    );
    append_steps(&temp, "parent", &LiveStop::Interrupt.steps());
    append_steps(&temp, "parent", &send_deep);
    append_steps(&temp, "parent", &send_child);
    feed_live_text(&mut adapter, "parent", 40);
    assert_eq!(poll_and_restore(&mut adapter, &reader), [""; 0]);
    assert_eq!(
        LiveStop::KillAll.feed(&mut adapter, "final"),
        ["child stopped"],
        "depth-2 earlier undelivered send_deep must not overwrite After nested"
    );
    append_steps(&temp, "parent", &LiveStop::KillAll.steps());
    assert_eq!(poll_and_restore(&mut adapter, &reader), [""; 0]);
    assert_nothing_runs(&mut adapter, &reader, &temp, "depth-2 deferred clear");
}

/// Settling pre-interrupt left-out `send_message(nested)` runs (via `settle_interrupted_nested`,
/// transcript-only `handle_transcript_interrupt`, or `live_ended`) and resetting stale pre-clear
/// `stopped_nested_runs` at `cleared_cut_off_nested` must be scoped to the stop boundary so a
/// later Turn 2 live `KillAll` in `unread_live` does not prevent settling Turn 1 or leak Turn 1's
/// run balance across the clear boundary to overwrite Turn 2's `"After 2"` with a bogus `Stopped`.
#[test]
fn post_clear_live_stop_does_not_block_pre_clear_settling_or_leak_balance() {
    let more_child = json!({ "Recipient": "child", "Message": "Resume" });
    let more_nested = json!({ "Recipient": "nested", "Message": "More" });
    let more_nested_2 = json!({ "Recipient": "nested", "Message": "More 2" });
    let send_child = tool_steps("send_message", &more_child, "Sent.");
    let send_nested = tool_steps("send_message", &more_nested, "Sent.");
    let send_nested_2 = tool_steps("send_message", &more_nested_2, "Sent.");

    // Case 1: Popped Turn 1 `Interrupt 1` + Turn 2 `send_child(cleared={nested})` +
    // `send_nested_2` + unpolled `"After 2"` + live `KillAll`, across:
    // - `with_prompt` (boundary via `P2 + STOPPED_NOTICE` vs `pass_live_call(send_child)`),
    // - `kill_all_in_poll_4` (KillAll flushed in Poll 4 vs Poll 5).
    for with_prompt in [true, false] {
        for kill_all_in_poll_4 in [true, false] {
            let temp = home::Home::empty();
            let (mut adapter, reader) = session_with_nested(&temp, false);
            append_steps(&temp, "parent", &[message_step("child", "Bye")]);
            assert_eq!(
                poll_and_restore(&mut adapter, &reader),
                ["child completed: Bye"]
            );
            assert_eq!(LiveStop::Interrupt.feed(&mut adapter, "stop-1"), [""; 0]);
            assert_eq!(poll_and_restore(&mut adapter, &reader), [""; 0]);
            if with_prompt {
                send_prompt(&mut adapter, "p2", "Go on");
                let _ = drain_events(&mut adapter);
            }
            feed_live_tool(
                &mut adapter,
                "parent",
                "resume-child",
                "send_message",
                &more_child,
                "Sent.",
            );
            let _ = drain_events(&mut adapter);
            append_steps(&temp, "child", &send_nested);
            append_steps(&temp, "child", &[message_step("nested", "After")]);
            assert_eq!(
                poll_and_restore(&mut adapter, &reader),
                ["nested completed: After"]
            );
            // Valid Turn 2 root send + unpolled `"After 2"` + live `KillAll` before parent flushes.
            feed_live_tool(
                &mut adapter,
                "parent",
                "send-nested-2",
                "send_message",
                &more_nested_2,
                "Sent.",
            );
            let _ = drain_events(&mut adapter);
            append_steps(&temp, "child", &[message_step("nested", "After 2")]);
            assert_eq!(
                LiveStop::KillAll.feed(&mut adapter, "stop-2"),
                ["nested stopped", "child stopped"]
            );
            // Poll 4 flushes Turn 1's left-out `pre_send_nested`, Turn 2's calls, and `"After 2"`.
            append_steps(&temp, "parent", &send_nested);
            if with_prompt {
                append_steps(&temp, "parent", &LiveStop::Interrupt.steps());
            }
            append_steps(&temp, "parent", &send_child);
            append_steps(&temp, "parent", &send_nested_2);
            if kill_all_in_poll_4 {
                append_steps(&temp, "parent", &LiveStop::KillAll.steps());
            }
            feed_live_text(&mut adapter, "parent", 40);
            assert_eq!(
                poll_and_restore(&mut adapter, &reader),
                ["nested completed: After 2"],
                "with_prompt={with_prompt} kill_all_in_poll_4={kill_all_in_poll_4}: \
                 After 2 must not be overwritten by a bogus 2nd nested stopped"
            );
            if !kill_all_in_poll_4 {
                append_steps(&temp, "parent", &LiveStop::KillAll.steps());
                assert_eq!(
                    poll_and_restore(&mut adapter, &reader),
                    [""; 0],
                    "Poll 5 KillAll must not emit a bogus 2nd nested stopped"
                );
            }
            assert_nothing_runs(
                &mut adapter,
                &reader,
                &temp,
                "scoped pending live stop across clear",
            );
        }
    }

    // Case 2: Transcript-only Turn 1 interrupt (no live `Interrupt 1`) + Turn 2 `Prompt("P2")` +
    // `send_child(cleared={nested})` + `send_nested_2` + `"After 2"` + live `KillAll` in
    // `unread_live`. `begin_run` must not skip `resumed_nested` and `handle_transcript_interrupt`
    // must settle Turn 1 ahead of Turn 2's clear boundary.
    let temp = home::Home::empty();
    let (mut adapter, reader) = session_with_nested(&temp, false);
    append_steps(&temp, "parent", &[message_step("child", "Bye")]);
    assert_eq!(
        poll_and_restore(&mut adapter, &reader),
        ["child completed: Bye"]
    );
    send_prompt(&mut adapter, "p2", "Go on");
    let _ = drain_events(&mut adapter);
    feed_live_tool(
        &mut adapter,
        "parent",
        "resume-child",
        "send_message",
        &more_child,
        "Sent.",
    );
    let _ = drain_events(&mut adapter);
    append_steps(&temp, "child", &send_nested);
    append_steps(&temp, "child", &[message_step("nested", "After")]);
    assert_eq!(
        poll_and_restore(&mut adapter, &reader),
        ["nested completed: After"]
    );
    feed_live_tool(
        &mut adapter,
        "parent",
        "send-nested-2",
        "send_message",
        &more_nested_2,
        "Sent.",
    );
    let _ = drain_events(&mut adapter);
    append_steps(&temp, "child", &[message_step("nested", "After 2")]);
    assert_eq!(
        LiveStop::KillAll.feed(&mut adapter, "stop-2"),
        ["nested stopped", "child stopped"]
    );
    append_steps(&temp, "parent", &send_nested);
    append_steps(&temp, "parent", &LiveStop::Interrupt.steps());
    append_steps(&temp, "parent", &send_child);
    append_steps(&temp, "parent", &send_nested_2);
    append_steps(&temp, "parent", &LiveStop::KillAll.steps());
    feed_live_text(&mut adapter, "parent", 40);
    assert_eq!(
        poll_and_restore(&mut adapter, &reader),
        ["nested completed: After 2"],
        "transcript-only Turn 1 interrupt must not leak balance across Turn 2 clear into KillAll"
    );
    assert_nothing_runs(
        &mut adapter,
        &reader,
        &temp,
        "transcript-only turn 1 interrupt before turn 2 live kill_all",
    );

    // Case 3: `finish_child_work` (`live_ended = true`) with Turn 1 left-out `pre_send_nested`,
    // Turn 2 `send_child(cleared={nested})`, `send_nested_2`, `"After 2"`, and live `KillAll`
    // remaining in `unread_live`.
    let temp = home::Home::empty();
    let (mut adapter, reader) = session_with_nested(&temp, false);
    append_steps(&temp, "parent", &[message_step("child", "Bye")]);
    assert_eq!(
        poll_and_restore(&mut adapter, &reader),
        ["child completed: Bye"]
    );
    assert_eq!(LiveStop::Interrupt.feed(&mut adapter, "stop-1"), [""; 0]);
    assert_eq!(poll_and_restore(&mut adapter, &reader), [""; 0]);
    send_prompt(&mut adapter, "p2", "Go on");
    let _ = drain_events(&mut adapter);
    feed_live_tool(
        &mut adapter,
        "parent",
        "resume-child",
        "send_message",
        &more_child,
        "Sent.",
    );
    let _ = drain_events(&mut adapter);
    append_steps(&temp, "child", &send_nested);
    append_steps(&temp, "child", &[message_step("nested", "After")]);
    assert_eq!(
        poll_and_restore(&mut adapter, &reader),
        ["nested completed: After"]
    );
    feed_live_tool(
        &mut adapter,
        "parent",
        "send-nested-2",
        "send_message",
        &more_nested_2,
        "Sent.",
    );
    let _ = drain_events(&mut adapter);
    append_steps(&temp, "child", &[message_step("nested", "After 2")]);
    assert_eq!(
        LiveStop::KillAll.feed(&mut adapter, "stop-2"),
        ["nested stopped", "child stopped"]
    );
    append_steps(&temp, "parent", &send_nested);
    let finished = lifecycle_with_answers(&adapter.finish_child_work(&reader).unwrap());
    assert_eq!(
        finished,
        ["nested completed: After 2"],
        "finish_child_work must settle Turn 1 and preserve After 2 without a bogus 2nd Stopped"
    );

    // Case 4: Split poll where Poll 4 reads `"After 2"` (setting negative balance `-1`) before
    // Poll 5 flushes `P2 + STOPPED_NOTICE`, `send_child(cleared={nested})`, `send_nested_2`, and
    // `KillAll`: `reset_cleared_nested_stop` must preserve negative balance so `send_nested_2`
    // increments `-1 -> 0` and `KillAll` emits no bogus `nested stopped`.
    let temp = home::Home::empty();
    let (mut adapter, reader) = session_with_nested(&temp, false);
    append_steps(&temp, "parent", &[message_step("child", "Bye")]);
    assert_eq!(
        poll_and_restore(&mut adapter, &reader),
        ["child completed: Bye"]
    );
    assert_eq!(LiveStop::Interrupt.feed(&mut adapter, "stop-1"), [""; 0]);
    assert_eq!(poll_and_restore(&mut adapter, &reader), [""; 0]);
    send_prompt(&mut adapter, "p2", "Go on");
    let _ = drain_events(&mut adapter);
    feed_live_tool(
        &mut adapter,
        "parent",
        "resume-child",
        "send_message",
        &more_child,
        "Sent.",
    );
    let _ = drain_events(&mut adapter);
    append_steps(&temp, "child", &send_nested);
    append_steps(&temp, "child", &[message_step("nested", "After")]);
    assert_eq!(
        poll_and_restore(&mut adapter, &reader),
        ["nested completed: After"]
    );
    feed_live_tool(
        &mut adapter,
        "parent",
        "send-nested-2",
        "send_message",
        &more_nested_2,
        "Sent.",
    );
    let _ = drain_events(&mut adapter);
    append_steps(&temp, "child", &[message_step("nested", "After 2")]);
    assert_eq!(
        LiveStop::KillAll.feed(&mut adapter, "stop-2"),
        ["nested stopped", "child stopped"]
    );
    // Poll 4 reads `"After 2"` before parent flushes anything.
    assert_eq!(
        poll_and_restore(&mut adapter, &reader),
        ["nested completed: After 2"]
    );
    // Poll 5 flushes `parent`.
    append_steps(&temp, "parent", &LiveStop::Interrupt.steps());
    append_steps(&temp, "parent", &send_child);
    append_steps(&temp, "parent", &send_nested_2);
    append_steps(&temp, "parent", &LiveStop::KillAll.steps());
    assert_eq!(
        poll_and_restore(&mut adapter, &reader),
        [""; 0],
        "Poll 5 must preserve negative post-clear balance across cleared_cut_off_nested"
    );
    assert_nothing_runs(
        &mut adapter,
        &reader,
        &temp,
        "split poll negative balance across clear",
    );
}

fn report_step(idle_report: bool, subagent: &str, text: &str) -> Value {
    if idle_report {
        idle_report_step(subagent, text)
    } else {
        message_step(subagent, text)
    }
}

fn child_lifecycle_events(events: &[String]) -> Vec<&str> {
    events
        .iter()
        .map(String::as_str)
        .filter(|event| event.starts_with("child "))
        .collect()
}

#[test]
fn a_subagent_woken_by_its_own_subagents_report_is_shown_as_stopped() {
    for idle_report in [false, true] {
        for stop in LiveStop::ALL {
            let case = format!("idle_report={idle_report}, stop={stop:?}");
            let temp = home::Home::empty();
            let (mut adapter, reader) = if idle_report {
                start_nested_idle_session(&temp)
            } else {
                session_with_nested(&temp, false)
            };
            append_steps(&temp, "parent", &[report_step(idle_report, "child", "Bye")]);
            assert_eq!(
                poll_and_restore(&mut adapter, &reader),
                ["child completed: Bye"],
                "{case}"
            );

            message_from_parent(&mut adapter, &temp, "nested");
            append_steps(&temp, "child", &[report_step(idle_report, "nested", "New")]);
            assert_eq!(
                poll_and_restore(&mut adapter, &reader),
                ["nested completed: New"],
                "{case}"
            );

            // Live stop must report `child stopped` (ignore `nested stopped` from open #813).
            let stopped = stop.feed(&mut adapter, "stop");
            assert_eq!(
                child_lifecycle_events(&stopped),
                ["child stopped"],
                "{case}"
            );

            append_steps(&temp, "parent", &stop.steps());
            assert_eq!(poll_and_restore(&mut adapter, &reader), [""; 0], "{case}");
            assert_nothing_runs(&mut adapter, &reader, &temp, &case);
        }
    }
}

#[test]
fn direct_subagent_woken_by_running_child_stops_or_completes_for_both_report_forms() {
    for idle_report in [false, true] {
        // Case 1: Live stops (`Kill`, `KillAll`, `Interrupt`) emit exact `["child stopped"]`.
        for stop in LiveStop::ALL {
            let case = format!("live stop, idle_report={idle_report}, stop={stop:?}");
            let temp = home::Home::empty();
            let (mut adapter, reader) = session_with_nested(&temp, true);
            append_steps(&temp, "parent", &[report_step(idle_report, "child", "Bye")]);
            assert_eq!(
                poll_and_restore(&mut adapter, &reader),
                ["child completed: Bye"],
                "{case}"
            );

            append_steps(&temp, "child", &[report_step(idle_report, "nested", "New")]);
            assert_eq!(
                poll_and_restore(&mut adapter, &reader),
                ["nested completed: New"],
                "{case}"
            );

            assert_eq!(stop.feed(&mut adapter, "stop"), ["child stopped"], "{case}");
            append_steps(&temp, "parent", &stop.steps());
            assert_eq!(poll_and_restore(&mut adapter, &reader), [""; 0], "{case}");
            assert_nothing_runs(&mut adapter, &reader, &temp, &case);
        }

        // Case 2: Transcript-only stops (left-out `Kill`, `KillAll`, and `Interrupt`) emit exact
        // `["child stopped"]`.
        for stop in LiveStop::ALL {
            let case = format!("transcript stop, idle_report={idle_report}, stop={stop:?}");
            let temp = home::Home::empty();
            let (mut adapter, reader) = session_with_nested(&temp, true);
            append_steps(&temp, "parent", &[report_step(idle_report, "child", "Bye")]);
            assert_eq!(
                poll_and_restore(&mut adapter, &reader),
                ["child completed: Bye"],
                "{case}"
            );
            append_steps(&temp, "child", &[report_step(idle_report, "nested", "New")]);
            assert_eq!(
                poll_and_restore(&mut adapter, &reader),
                ["nested completed: New"],
                "{case}"
            );

            append_steps(&temp, "parent", &stop.steps());
            feed_live_text(&mut adapter, "parent", 40);
            assert_eq!(
                poll_and_restore(&mut adapter, &reader),
                ["child stopped"],
                "{case}"
            );
            assert_nothing_runs(&mut adapter, &reader, &temp, &case);
        }

        // Case 3: Woken `child` finishes its second run with an answer -> subsequent stops emit
        // nothing.
        let case = format!("woken completes, idle_report={idle_report}");
        let temp = home::Home::empty();
        let (mut adapter, reader) = session_with_nested(&temp, true);
        append_steps(&temp, "parent", &[report_step(idle_report, "child", "Bye")]);
        assert_eq!(
            poll_and_restore(&mut adapter, &reader),
            ["child completed: Bye"],
            "{case}"
        );
        append_steps(&temp, "child", &[report_step(idle_report, "nested", "New")]);
        assert_eq!(
            poll_and_restore(&mut adapter, &reader),
            ["nested completed: New"],
            "{case}"
        );
        append_steps(
            &temp,
            "parent",
            &[report_step(idle_report, "child", "After")],
        );
        assert_eq!(
            poll_and_restore(&mut adapter, &reader),
            ["child completed: After"],
            "{case}"
        );
        assert_nothing_runs(&mut adapter, &reader, &temp, &case);
    }
}

#[test]
fn nested_subagent_woken_by_deep_report_stops_and_wakes_chain_for_both_report_forms() {
    let kill_nested = json!({ "Action": "kill", "ConversationIds": ["nested"] });
    let kill_all = json!({ "Action": "kill_all" });

    for idle_report in [false, true] {
        // Case 1: Both `nested` and `child` are idle while `deep` runs; `deep`'s answer wakes
        // `nested` only, so live `Kill`/`KillAll`/`Interrupt` stops ONLY `nested`.
        for stop in LiveStop::ALL {
            let case = format!("nested live stop, idle_report={idle_report}, stop={stop:?}");
            let temp = home::Home::empty();
            let (mut adapter, reader) = session_with_deep(&temp, true);
            append_steps(
                &temp,
                "child",
                &[report_step(idle_report, "nested", "Nested 1")],
            );
            assert_eq!(
                poll_and_restore(&mut adapter, &reader),
                ["nested completed: Nested 1"],
                "{case}"
            );
            append_steps(
                &temp,
                "parent",
                &[report_step(idle_report, "child", "Child 1")],
            );
            assert_eq!(
                poll_and_restore(&mut adapter, &reader),
                ["child completed: Child 1"],
                "{case}"
            );
            append_steps(
                &temp,
                "nested",
                &[report_step(idle_report, "deep", "Deep 1")],
            );
            assert_eq!(
                poll_and_restore(&mut adapter, &reader),
                ["deep completed: Deep 1"],
                "{case}"
            );

            assert_eq!(
                stop.feed(&mut adapter, "stop"),
                ["nested stopped"],
                "{case}"
            );
            append_steps(&temp, "parent", &stop.steps());
            assert_eq!(poll_and_restore(&mut adapter, &reader), [""; 0], "{case}");
            assert_nothing_runs(&mut adapter, &reader, &temp, &case);
        }

        // Case 2: `child` transcript kills woken `nested` via `kill` or `kill_all` even though
        // `child`'s Mapper thought `nested` was idle.
        for (name, args) in [("kill", &kill_nested), ("kill_all", &kill_all)] {
            let case = format!("child {name}, idle_report={idle_report}");
            let temp = home::Home::empty();
            let (mut adapter, reader) = session_with_deep(&temp, true);
            append_steps(
                &temp,
                "child",
                &[report_step(idle_report, "nested", "Nested 1")],
            );
            assert_eq!(
                poll_and_restore(&mut adapter, &reader),
                ["nested completed: Nested 1"],
                "{case}"
            );
            append_steps(
                &temp,
                "nested",
                &[report_step(idle_report, "deep", "Deep 1")],
            );
            assert_eq!(
                poll_and_restore(&mut adapter, &reader),
                ["deep completed: Deep 1"],
                "{case}"
            );
            append_steps(
                &temp,
                "child",
                &tool_steps("manage_subagents", args, "Killed."),
            );
            assert_eq!(
                poll_and_restore(&mut adapter, &reader),
                ["nested stopped"],
                "{case}"
            );
            assert_eq!(
                LiveStop::KillAll.feed(&mut adapter, "final"),
                ["child stopped"],
                "{case}"
            );
            append_steps(&temp, "parent", &LiveStop::KillAll.steps());
            assert_eq!(poll_and_restore(&mut adapter, &reader), [""; 0], "{case}");
            assert_nothing_runs(&mut adapter, &reader, &temp, &case);
        }

        // Case 3: Chain wake: `deep` wakes `nested`, then `nested` answers `child` waking `child`,
        // so live stop reports ONLY `child stopped`.
        let case = format!("chain wake, idle_report={idle_report}");
        let temp = home::Home::empty();
        let (mut adapter, reader) = session_with_deep(&temp, true);
        append_steps(
            &temp,
            "child",
            &[report_step(idle_report, "nested", "Nested 1")],
        );
        assert_eq!(
            poll_and_restore(&mut adapter, &reader),
            ["nested completed: Nested 1"],
            "{case}"
        );
        append_steps(
            &temp,
            "parent",
            &[report_step(idle_report, "child", "Child 1")],
        );
        assert_eq!(
            poll_and_restore(&mut adapter, &reader),
            ["child completed: Child 1"],
            "{case}"
        );
        append_steps(
            &temp,
            "nested",
            &[report_step(idle_report, "deep", "Deep 1")],
        );
        assert_eq!(
            poll_and_restore(&mut adapter, &reader),
            ["deep completed: Deep 1"],
            "{case}"
        );
        append_steps(
            &temp,
            "child",
            &[report_step(idle_report, "nested", "Nested 2")],
        );
        assert_eq!(
            poll_and_restore(&mut adapter, &reader),
            ["nested completed: Nested 2"],
            "{case}"
        );
        assert_eq!(
            LiveStop::KillAll.feed(&mut adapter, "final"),
            ["child stopped"],
            "{case}"
        );
        append_steps(&temp, "parent", &LiveStop::KillAll.steps());
        assert_eq!(poll_and_restore(&mut adapter, &reader), [""; 0], "{case}");
        assert_nothing_runs(&mut adapter, &reader, &temp, &case);

        // Case 4: Chained wake BEFORE stop is polled in one poll (`deep` -> `nested` -> `child`
        // all before `KillAll`): `child` is stopped, `nested` finished `Nested 2`, `deep` finished
        // `Deep 1`.
        let case = format!("chained wake before stop, idle_report={idle_report}");
        let temp = home::Home::empty();
        let (mut adapter, reader) = session_with_deep(&temp, true);
        append_steps(
            &temp,
            "child",
            &[report_step(idle_report, "nested", "Nested 1")],
        );
        append_steps(
            &temp,
            "parent",
            &[report_step(idle_report, "child", "Child 1")],
        );
        assert_eq!(
            poll_and_restore(&mut adapter, &reader),
            ["nested completed: Nested 1", "child completed: Child 1"],
            "{case}"
        );
        append_steps(
            &temp,
            "nested",
            &[report_step(idle_report, "deep", "Deep 1")],
        );
        append_steps(
            &temp,
            "child",
            &[report_step(idle_report, "nested", "Nested 2")],
        );
        assert_eq!(
            LiveStop::KillAll.feed(&mut adapter, "stop"),
            ["deep stopped"],
            "{case}"
        );
        append_steps(&temp, "parent", &LiveStop::KillAll.steps());
        assert_eq!(
            poll_and_restore(&mut adapter, &reader),
            [
                "deep completed: Deep 1",
                "nested completed: Nested 2",
                "child stopped",
            ],
            "{case}"
        );
        assert_nothing_runs(&mut adapter, &reader, &temp, &case);
    }
}

#[test]
fn stop_before_unread_waking_report_and_stale_report_guards() {
    let kill_nested = json!({ "Action": "kill", "ConversationIds": ["nested"] });
    let more_child = json!({ "Recipient": "child", "Message": "Resume" });
    let more_nested = json!({ "Recipient": "nested", "Message": "More" });
    let send_nested = tool_steps("send_message", &more_nested, "Sent.");

    for idle_report in [false, true] {
        // Case 1: Stop arrives while `child` is idle and `nested`'s pre-stop answer is still
        // unread; split poll across save/restore emits `nested completed` + `child stopped` once.
        for stop in LiveStop::ALL {
            let case = format!("split stop before wake, idle_report={idle_report}, stop={stop:?}");
            let temp = home::Home::empty();
            let (mut adapter, reader) = session_with_nested(&temp, true);
            append_steps(&temp, "parent", &[report_step(idle_report, "child", "Bye")]);
            assert_eq!(
                poll_and_restore(&mut adapter, &reader),
                ["child completed: Bye"],
                "{case}"
            );

            assert_eq!(
                stop.feed(&mut adapter, "stop"),
                ["nested stopped"],
                "{case}"
            );
            append_steps(&temp, "parent", &stop.steps());
            assert_eq!(poll_and_restore(&mut adapter, &reader), [""; 0], "{case}");

            append_steps(
                &temp,
                "child",
                &[report_step(idle_report, "nested", "Done")],
            );
            assert_eq!(
                poll_and_restore(&mut adapter, &reader),
                ["nested completed: Done", "child stopped"],
                "{case}"
            );
            assert_nothing_runs(&mut adapter, &reader, &temp, &case);
        }

        // Case 2: Pending live `KillAll` in `unread_live` while Poll 1 reads `nested`'s answer;
        // Poll 2 either reaches `KillAll` directly (`child stopped`) or reads `child`'s follow-up
        // answer before `KillAll` (`child completed: Bye 2` with no `child stopped`).
        for child_answered_before_stop in [false, true] {
            let case = format!(
                "pending live stop, idle_report={idle_report}, answered={child_answered_before_stop}"
            );
            let temp = home::Home::empty();
            let (mut adapter, reader) = session_with_nested(&temp, true);
            append_steps(&temp, "parent", &[report_step(idle_report, "child", "Bye")]);
            assert_eq!(
                poll_and_restore(&mut adapter, &reader),
                ["child completed: Bye"],
                "{case}"
            );
            assert_eq!(
                LiveStop::KillAll.feed(&mut adapter, "stop"),
                ["nested stopped"],
                "{case}"
            );
            append_steps(
                &temp,
                "child",
                &[report_step(idle_report, "nested", "Done")],
            );
            assert_eq!(
                poll_and_restore(&mut adapter, &reader),
                ["nested completed: Done"],
                "{case}"
            );

            if child_answered_before_stop {
                append_steps(
                    &temp,
                    "parent",
                    &[report_step(idle_report, "child", "Bye 2")],
                );
            }
            append_steps(&temp, "parent", &LiveStop::KillAll.steps());
            let expected: &[&str] = if child_answered_before_stop {
                &["child completed: Bye 2"]
            } else {
                &["child stopped"]
            };
            assert_eq!(poll_and_restore(&mut adapter, &reader), expected, "{case}");
            assert_nothing_runs(&mut adapter, &reader, &temp, &case);
        }

        // Case 3: `child` was ALREADY running when stopped (so Steady already received `child
        // stopped` live); reading `nested`'s pre-stop report afterward must not re-wake `child`
        // or emit a duplicate `child stopped`.
        for stop in LiveStop::ALL {
            let case =
                format!("running child stale report, idle_report={idle_report}, stop={stop:?}");
            let temp = home::Home::empty();
            let (mut adapter, reader) = session_with_nested(&temp, true);
            assert_eq!(
                stop.feed(&mut adapter, "stop"),
                ["nested stopped", "child stopped"],
                "{case}"
            );
            append_steps(&temp, "parent", &stop.steps());
            assert_eq!(poll_and_restore(&mut adapter, &reader), [""; 0], "{case}");
            append_steps(
                &temp,
                "child",
                &[report_step(idle_report, "nested", "Stale")],
            );
            assert_eq!(
                poll_and_restore(&mut adapter, &reader),
                ["nested completed: Stale"],
                "{case}"
            );
            assert_nothing_runs(&mut adapter, &reader, &temp, &case);
        }

        // Case 4: `child` kills idle `nested` in `child`'s transcript before Poll reads `deep`'s
        // pre-kill waking answer in `nested`'s transcript -> emits `deep completed` + `nested stopped`.
        let case = format!("child kill before deep wake, idle_report={idle_report}");
        let temp = home::Home::empty();
        let (mut adapter, reader) = session_with_deep(&temp, true);
        append_steps(
            &temp,
            "child",
            &[report_step(idle_report, "nested", "Nested 1")],
        );
        assert_eq!(
            poll_and_restore(&mut adapter, &reader),
            ["nested completed: Nested 1"],
            "{case}"
        );
        append_steps(
            &temp,
            "child",
            &tool_steps("manage_subagents", &kill_nested, "Killed."),
        );
        append_steps(
            &temp,
            "nested",
            &[report_step(idle_report, "deep", "Deep 1")],
        );
        assert_eq!(
            poll_and_restore(&mut adapter, &reader),
            ["deep completed: Deep 1", "nested stopped"],
            "{case}"
        );
        assert_eq!(
            LiveStop::KillAll.feed(&mut adapter, "final"),
            ["child stopped"],
            "{case}"
        );
        append_steps(&temp, "parent", &LiveStop::KillAll.steps());
        assert_eq!(poll_and_restore(&mut adapter, &reader), [""; 0], "{case}");
        assert_nothing_runs(&mut adapter, &reader, &temp, &case);

        // Case 5: Live `KillAll` replaces `child`'s Run 1 with early `child stopped`, Poll 2 reads
        // `child`'s Run 1 answer (`answered_since_told`), Poll 3 reads `nested`'s waking answer
        // while `KillAll` is still in `unread_live`, Poll 4 flushes `KillAll` -> emits `child
        // stopped` for the woken run.
        let case = format!("direct wake after replaced live stop, idle_report={idle_report}");
        let temp = home::Home::empty();
        let (mut adapter, reader) = session_with_nested(&temp, true);
        assert_eq!(
            LiveStop::KillAll.feed(&mut adapter, "stop"),
            ["nested stopped", "child stopped"],
            "{case}"
        );
        append_steps(&temp, "parent", &[report_step(idle_report, "child", "Bye")]);
        assert_eq!(
            poll_and_restore(&mut adapter, &reader),
            ["child completed: Bye"],
            "{case}"
        );
        append_steps(
            &temp,
            "child",
            &[report_step(idle_report, "nested", "Done")],
        );
        assert_eq!(
            poll_and_restore(&mut adapter, &reader),
            ["nested completed: Done"],
            "{case}"
        );
        append_steps(&temp, "parent", &LiveStop::KillAll.steps());
        assert_eq!(
            poll_and_restore(&mut adapter, &reader),
            ["child stopped"],
            "{case}"
        );
        assert_nothing_runs(&mut adapter, &reader, &temp, &case);

        // Case 6: Nested equivalent — live `KillAll` emits `nested stopped`, Poll 2 reaches
        // `KillAll` and reads `nested`'s pre-stop answer (`Nested 1`), Poll 3 reads `deep`'s
        // pre-stop waking answer (`Deep 1`) -> emits `deep completed: Deep 1`, `nested stopped`.
        let case = format!("nested wake after replaced live stop, idle_report={idle_report}");
        let temp = home::Home::empty();
        let (mut adapter, reader) = session_with_deep(&temp, true);
        assert_eq!(
            LiveStop::KillAll.feed(&mut adapter, "stop"),
            ["deep stopped", "nested stopped", "child stopped"],
            "{case}"
        );
        append_steps(&temp, "parent", &LiveStop::KillAll.steps());
        append_steps(
            &temp,
            "child",
            &[report_step(idle_report, "nested", "Nested 1")],
        );
        assert_eq!(
            poll_and_restore(&mut adapter, &reader),
            ["nested completed: Nested 1"],
            "{case}"
        );
        append_steps(
            &temp,
            "nested",
            &[report_step(idle_report, "deep", "Deep 1")],
        );
        assert_eq!(
            poll_and_restore(&mut adapter, &reader),
            ["deep completed: Deep 1", "nested stopped"],
            "{case}"
        );
        assert_nothing_runs(&mut adapter, &reader, &temp, &case);

        // Case 7: Split-poll `from_idle_starter_send` — `child` in `stopped_while_idle` from Turn
        // 1's `Interrupt`, Turn 2 has live `Send(child)` + live `KillAll` (already emitted `child
        // stopped`!) in `unread_live`, Poll 3 reads `child`'s `send_message(nested)` alone, Poll 4
        // reads `nested`'s answer -> must NOT emit a duplicate `child stopped`.
        let case = format!("split-poll from_idle_starter_send, idle_report={idle_report}");
        let temp = home::Home::empty();
        let (mut adapter, reader) = if idle_report {
            start_nested_idle_session(&temp)
        } else {
            session_with_nested(&temp, false)
        };
        append_steps(&temp, "parent", &[report_step(idle_report, "child", "Bye")]);
        assert_eq!(
            poll_and_restore(&mut adapter, &reader),
            ["child completed: Bye"],
            "{case}"
        );
        assert_eq!(
            LiveStop::Interrupt.feed(&mut adapter, "stop-1"),
            [""; 0],
            "{case}"
        );
        assert_eq!(poll_and_restore(&mut adapter, &reader), [""; 0], "{case}");
        send_prompt(&mut adapter, "p2", "Go on");
        let _ = drain_events(&mut adapter);
        feed_live_tool(
            &mut adapter,
            "parent",
            "resume-child",
            "send_message",
            &more_child,
            "Sent.",
        );
        let _ = drain_events(&mut adapter);
        assert_eq!(
            LiveStop::KillAll.feed(&mut adapter, "stop-2"),
            ["child stopped"],
            "{case}"
        );
        append_steps(&temp, "child", &send_nested);
        assert_eq!(
            poll_and_restore(&mut adapter, &reader),
            ["nested stopped"],
            "{case}"
        );
        append_steps(
            &temp,
            "child",
            &[report_step(idle_report, "nested", "After")],
        );
        assert_eq!(
            poll_and_restore(&mut adapter, &reader),
            ["nested completed: After"],
            "{case}"
        );
        append_steps(&temp, "parent", &LiveStop::Interrupt.steps());
        append_steps(
            &temp,
            "parent",
            &tool_steps("send_message", &more_child, "Sent."),
        );
        append_steps(&temp, "parent", &LiveStop::KillAll.steps());
        assert_eq!(poll_and_restore(&mut adapter, &reader), [""; 0], "{case}");
        assert_nothing_runs(&mut adapter, &reader, &temp, &case);
    }

    // Case 8: Legacy v1 blob saved before `stopped_while_idle` existed migrates cleanly on
    // `restore_state` and still emits `child stopped` when `nested`'s pre-stop answer arrives.
    let temp = home::Home::empty();
    let (mut adapter, reader) = session_with_nested(&temp, true);
    append_steps(&temp, "parent", &[idle_report_step("child", "Bye")]);
    assert_eq!(
        poll_and_restore(&mut adapter, &reader),
        ["child completed: Bye"]
    );
    assert_eq!(
        LiveStop::Interrupt.feed(&mut adapter, "stop"),
        ["nested stopped"]
    );
    assert_eq!(poll_and_restore(&mut adapter, &reader), [""; 0]);
    let mut blob = adapter.save_state().unwrap();
    blob.payload
        .as_object_mut()
        .unwrap()
        .remove("stopped_while_idle");
    adapter = AgyAdapter::restore_state(&blob).unwrap();
    append_steps(&temp, "child", &[idle_report_step("nested", "Done")]);
    assert_eq!(
        poll_and_restore(&mut adapter, &reader),
        ["nested completed: Done", "child stopped"]
    );
    assert_nothing_runs(&mut adapter, &reader, &temp, "legacy v1 stopped_while_idle");
}

#[test]
fn same_poll_parent_and_child_answers_order_woken_state_correctly() {
    let more_nested = json!({ "Recipient": "nested", "Message": "While running" });

    for idle_report in [false, true] {
        // Case 1: Normal same-poll completion (`nested` answers and `child` answers in one poll):
        // `child` ends idle and is not stopped later.
        let case = format!("normal same-poll completion, idle_report={idle_report}");
        let temp = home::Home::empty();
        let (mut adapter, reader) = session_with_nested(&temp, true);
        append_steps(
            &temp,
            "child",
            &[report_step(idle_report, "nested", "Done")],
        );
        append_steps(&temp, "parent", &[report_step(idle_report, "child", "Bye")]);
        assert_eq!(
            poll_and_restore(&mut adapter, &reader),
            ["nested completed: Done", "child completed: Bye"],
            "{case}"
        );
        assert_nothing_runs(&mut adapter, &reader, &temp, &case);

        // Case 2: Same poll reads `child` completing `Bye`, followed in `parent` by a root
        // `send_message` to already-idle `nested`, and `child`'s transcript has `nested`'s answer
        // `New` (with no later `child` answer): proves `New` came after `Bye` and woke `child`.
        let case = format!("same-poll proven wake after Bye, idle_report={idle_report}");
        let temp = home::Home::empty();
        let (mut adapter, reader) = if idle_report {
            start_nested_idle_session(&temp)
        } else {
            session_with_nested(&temp, false)
        };
        append_steps(&temp, "parent", &[report_step(idle_report, "child", "Bye")]);
        message_from_parent(&mut adapter, &temp, "nested");
        append_steps(&temp, "child", &[report_step(idle_report, "nested", "New")]);
        assert_eq!(
            poll_and_restore(&mut adapter, &reader),
            ["nested completed: New", "child completed: Bye"],
            "{case}"
        );
        let stopped = LiveStop::KillAll.feed(&mut adapter, "stop");
        assert_eq!(
            child_lifecycle_events(&stopped),
            ["child stopped"],
            "{case}"
        );
        append_steps(&temp, "parent", &LiveStop::KillAll.steps());
        assert_eq!(poll_and_restore(&mut adapter, &reader), [""; 0], "{case}");
        assert_nothing_runs(&mut adapter, &reader, &temp, &case);

        // Case 3: Same poll reads `child` sending `send_message(nested)` while `nested` is ALREADY
        // running, `nested` answering Run 1, `child` answering `Bye`, root messaging idle `nested`,
        // and `nested` answering Run 2 (`New`): `child`'s extra `send_message` while `nested` was
        // awaited must not overcount runs and swallow `New`'s wake.
        let case = format!("same-poll child send while awaited, idle_report={idle_report}");
        let temp = home::Home::empty();
        let (mut adapter, reader) = session_with_nested(&temp, true);
        append_steps(
            &temp,
            "child",
            &tool_steps("send_message", &more_nested, "Sent."),
        );
        append_steps(
            &temp,
            "child",
            &[report_step(idle_report, "nested", "Done")],
        );
        append_steps(&temp, "parent", &[report_step(idle_report, "child", "Bye")]);
        message_from_parent(&mut adapter, &temp, "nested");
        append_steps(&temp, "child", &[report_step(idle_report, "nested", "New")]);
        assert_eq!(
            poll_and_restore(&mut adapter, &reader),
            [
                "nested completed: Done",
                "nested completed: New",
                "child completed: Bye",
            ],
            "{case}"
        );
        let stopped = LiveStop::KillAll.feed(&mut adapter, "stop");
        assert_eq!(
            child_lifecycle_events(&stopped),
            ["child stopped"],
            "{case}"
        );
        append_steps(&temp, "parent", &LiveStop::KillAll.steps());
        assert_eq!(poll_and_restore(&mut adapter, &reader), [""; 0], "{case}");
        assert_nothing_runs(&mut adapter, &reader, &temp, &case);

        // Case 4: Same poll reads `child` completing `Bye 1`, root `send_message` to idle `nested`,
        // `nested`'s answer `New`, AND `child`'s second answer `Bye 2` after `send_message`:
        // `child` finished `Bye 2` and ends idle.
        let case = format!("same-poll wake and second answer, idle_report={idle_report}");
        let temp = home::Home::empty();
        let (mut adapter, reader) = if idle_report {
            start_nested_idle_session(&temp)
        } else {
            session_with_nested(&temp, false)
        };
        append_steps(
            &temp,
            "parent",
            &[report_step(idle_report, "child", "Bye 1")],
        );
        message_from_parent(&mut adapter, &temp, "nested");
        append_steps(
            &temp,
            "parent",
            &[report_step(idle_report, "child", "Bye 2")],
        );
        append_steps(&temp, "child", &[report_step(idle_report, "nested", "New")]);
        assert_eq!(
            poll_and_restore(&mut adapter, &reader),
            [
                "nested completed: New",
                "child completed: Bye 1",
                "child completed: Bye 2"
            ],
            "{case}"
        );
        let stopped = LiveStop::KillAll.feed(&mut adapter, "stop");
        assert_eq!(child_lifecycle_events(&stopped), [""; 0], "{case}");
        append_steps(&temp, "parent", &LiveStop::KillAll.steps());
        assert_eq!(poll_and_restore(&mut adapter, &reader), [""; 0], "{case}");
        assert_nothing_runs(&mut adapter, &reader, &temp, &case);
    }
}

#[test]
fn mixed_message_and_idle_report_wakes_are_not_dropped_by_mapper() {
    // Case 1: Direct Subagent finishes Run 1 via `send_message`, is woken by `nested`, and
    // finishes Run 2 via plain-text `sender=system` idle report across separate polls.
    let temp = home::Home::empty();
    let (mut adapter, reader) = session_with_nested(&temp, true);
    append_steps(&temp, "parent", &[message_step("child", "Bye")]);
    assert_eq!(
        poll_and_restore(&mut adapter, &reader),
        ["child completed: Bye"]
    );
    append_steps(&temp, "child", &[message_step("nested", "Done")]);
    assert_eq!(
        poll_and_restore(&mut adapter, &reader),
        ["nested completed: Done"]
    );
    append_steps(&temp, "parent", &[idle_report_step("child", "After")]);
    assert_eq!(
        poll_and_restore(&mut adapter, &reader),
        ["child completed: After"]
    );
    assert_nothing_runs(&mut adapter, &reader, &temp, "direct mixed cross-poll");

    // Case 2: Direct Subagent Run 2 `idle_report_step` and `nested`'s waking report arrive in the
    // same poll (after Run 1 `message_step` was read in Poll 1).
    let temp = home::Home::empty();
    let (mut adapter, reader) = session_with_nested(&temp, true);
    append_steps(&temp, "parent", &[message_step("child", "Bye")]);
    assert_eq!(
        poll_and_restore(&mut adapter, &reader),
        ["child completed: Bye"]
    );
    append_steps(&temp, "child", &[message_step("nested", "Done")]);
    append_steps(&temp, "parent", &[idle_report_step("child", "After")]);
    assert_eq!(
        poll_and_restore(&mut adapter, &reader),
        ["nested completed: Done", "child completed: After"]
    );
    assert_nothing_runs(&mut adapter, &reader, &temp, "direct mixed same-poll");

    // Case 3: Run 1 `message_step`, `nested`'s waking report, and Run 2 `idle_report_step` all
    // arrive in one poll.
    let temp = home::Home::empty();
    let (mut adapter, reader) = session_with_nested(&temp, true);
    append_steps(
        &temp,
        "parent",
        &[
            message_step("child", "Bye"),
            idle_report_step("child", "After"),
        ],
    );
    append_steps(&temp, "child", &[message_step("nested", "Done")]);
    assert_eq!(
        poll_and_restore(&mut adapter, &reader),
        [
            "nested completed: Done",
            "child completed: Bye",
            "child completed: After",
        ]
    );
    assert_nothing_runs(&mut adapter, &reader, &temp, "direct mixed all-in-one poll");

    // Case 4: 3-level chain (`deep` -> `nested` -> `child`) where both `nested` and `child`
    // finished Run 1 via `message_step` and finish Run 2 via `idle_report_step`, both across
    // separate polls and in a single poll.
    for same_poll in [false, true] {
        let case = format!("nested mixed chain, same_poll={same_poll}");
        let temp = home::Home::empty();
        let (mut adapter, reader) = session_with_deep(&temp, true);
        append_steps(&temp, "child", &[message_step("nested", "Nested 1")]);
        append_steps(&temp, "parent", &[message_step("child", "Child 1")]);
        assert_eq!(
            poll_and_restore(&mut adapter, &reader),
            ["nested completed: Nested 1", "child completed: Child 1"],
            "{case}"
        );
        append_steps(&temp, "nested", &[message_step("deep", "Deep 1")]);
        if !same_poll {
            assert_eq!(
                poll_and_restore(&mut adapter, &reader),
                ["deep completed: Deep 1"],
                "{case}"
            );
        }
        append_steps(&temp, "child", &[idle_report_step("nested", "Nested 2")]);
        if !same_poll {
            assert_eq!(
                poll_and_restore(&mut adapter, &reader),
                ["nested completed: Nested 2"],
                "{case}"
            );
        }
        append_steps(&temp, "parent", &[idle_report_step("child", "Child 2")]);
        let expected = if same_poll {
            vec![
                "deep completed: Deep 1",
                "nested completed: Nested 2",
                "child completed: Child 2",
            ]
        } else {
            vec!["child completed: Child 2"]
        };
        assert_eq!(poll_and_restore(&mut adapter, &reader), expected, "{case}");
        assert_nothing_runs(&mut adapter, &reader, &temp, &case);
    }

    // Case 5: Root `send_message` to `nested` after `nested` finished Run 1 via `message_step`
    // allows `nested`'s Run 2 plain-text `idle_report_step` through and wakes `child`.
    let temp = home::Home::empty();
    let (mut adapter, reader) = session_with_nested(&temp, false);
    append_steps(&temp, "parent", &[message_step("child", "Bye")]);
    assert_eq!(
        poll_and_restore(&mut adapter, &reader),
        ["child completed: Bye"]
    );
    message_from_parent(&mut adapter, &temp, "nested");
    append_steps(&temp, "child", &[idle_report_step("nested", "New")]);
    assert_eq!(
        poll_and_restore(&mut adapter, &reader),
        ["nested completed: New"]
    );
    let stopped = LiveStop::KillAll.feed(&mut adapter, "stop");
    assert_eq!(child_lifecycle_events(&stopped), ["child stopped"]);
    append_steps(&temp, "parent", &LiveStop::KillAll.steps());
    assert_eq!(poll_and_restore(&mut adapter, &reader), [""; 0]);
    assert_nothing_runs(
        &mut adapter,
        &reader,
        &temp,
        "root resume mixed idle report",
    );

    // Case 6: Pre-stop Run 2 `idle_report_step` for woken `nested` (after Run 1 `message_step`)
    // arriving in a later poll after live `KillAll` is preserved and wakes idle `child` into
    // `child stopped`.
    let temp = home::Home::empty();
    let (mut adapter, reader) = session_with_deep(&temp, true);
    append_steps(&temp, "child", &[message_step("nested", "Nested 1")]);
    append_steps(&temp, "parent", &[message_step("child", "Child 1")]);
    assert_eq!(
        poll_and_restore(&mut adapter, &reader),
        ["nested completed: Nested 1", "child completed: Child 1"]
    );
    append_steps(&temp, "nested", &[message_step("deep", "Deep 1")]);
    assert_eq!(
        poll_and_restore(&mut adapter, &reader),
        ["deep completed: Deep 1"]
    );
    assert_eq!(
        LiveStop::KillAll.feed(&mut adapter, "stop"),
        ["nested stopped"]
    );
    append_steps(&temp, "parent", &LiveStop::KillAll.steps());
    assert_eq!(poll_and_restore(&mut adapter, &reader), [""; 0]);
    append_steps(&temp, "child", &[idle_report_step("nested", "Nested 2")]);
    assert_eq!(
        poll_and_restore(&mut adapter, &reader),
        ["nested completed: Nested 2", "child stopped"]
    );
    assert_nothing_runs(
        &mut adapter,
        &reader,
        &temp,
        "pre-stop nested Run 2 idle report",
    );

    // Case 7 (Bug 1): Run 1 `message_step("child", "Bye")` and `nested` `"Done"` arrive in Poll 2,
    // and `child`'s Run 2 `idle_report_step("child", "After")` arrives in Poll 3.
    let temp = home::Home::empty();
    let (mut adapter, reader) = session_with_nested(&temp, true);
    append_steps(&temp, "parent", &[message_step("child", "Bye")]);
    append_steps(&temp, "child", &[message_step("nested", "Done")]);
    assert_eq!(
        poll_and_restore(&mut adapter, &reader),
        ["nested completed: Done", "child completed: Bye"]
    );
    append_steps(&temp, "parent", &[idle_report_step("child", "After")]);
    assert_eq!(
        poll_and_restore(&mut adapter, &reader),
        ["child completed: After"]
    );
    assert_nothing_runs(
        &mut adapter,
        &reader,
        &temp,
        "split-poll after same-poll Bye+Done",
    );

    // Case 8 (Bug 2): Run 2 `idle_report_step` + Run 3 `send_message` arrive in the same poll as
    // `nested`'s waking `"Done"` (both direct `child` and nested `nested`).
    let more_child = json!({ "Recipient": "child", "Message": "Run 3" });
    let temp = home::Home::empty();
    let (mut adapter, reader) = session_with_nested(&temp, true);
    append_steps(&temp, "parent", &[message_step("child", "Bye")]);
    assert_eq!(
        poll_and_restore(&mut adapter, &reader),
        ["child completed: Bye"]
    );
    feed_live_tool(
        &mut adapter,
        "parent",
        "send-child-r3",
        "send_message",
        &more_child,
        "Sent.",
    );
    let _ = drain_events(&mut adapter);
    append_steps(&temp, "child", &[message_step("nested", "Done")]);
    append_steps(&temp, "parent", &[idle_report_step("child", "After")]);
    append_steps(
        &temp,
        "parent",
        &tool_steps("send_message", &more_child, "Sent."),
    );
    assert_eq!(
        poll_and_restore(&mut adapter, &reader),
        ["nested completed: Done", "child completed: After"]
    );
    assert_eq!(
        LiveStop::KillAll.feed(&mut adapter, "stop"),
        ["child stopped"]
    );
    append_steps(&temp, "parent", &LiveStop::KillAll.steps());
    assert_eq!(poll_and_restore(&mut adapter, &reader), [""; 0]);
    assert_nothing_runs(
        &mut adapter,
        &reader,
        &temp,
        "same-poll idle report + Run 3 send",
    );

    // Case 9 (Bug 3): Live root `send_message(nested)` before `parent` flushes it allows
    // `nested`'s Run 2 `idle_report_step` in `child` even when another record follows in `child`.
    let more_nested = json!({ "Recipient": "nested", "Message": "Run 2" });
    let temp = home::Home::empty();
    let (mut adapter, reader) = session_with_nested(&temp, false);
    append_steps(&temp, "parent", &[message_step("child", "Bye")]);
    assert_eq!(
        poll_and_restore(&mut adapter, &reader),
        ["child completed: Bye"]
    );
    feed_live_tool(
        &mut adapter,
        "parent",
        "send-nested-r2",
        "send_message",
        &more_nested,
        "Sent.",
    );
    let _ = drain_events(&mut adapter);
    append_steps(
        &temp,
        "child",
        &[
            idle_report_step("nested", "New"),
            json!({
                "type": "PLANNER_RESPONSE",
                "status": "DONE",
                "content": "Got it.",
                "tool_calls": []
            }),
        ],
    );
    assert_eq!(
        poll_and_restore(&mut adapter, &reader),
        ["nested completed: New"]
    );
    let stopped = LiveStop::KillAll.feed(&mut adapter, "stop");
    assert_eq!(child_lifecycle_events(&stopped), ["child stopped"]);
    append_steps(
        &temp,
        "parent",
        &tool_steps("send_message", &more_nested, "Sent."),
    );
    append_steps(&temp, "parent", &LiveStop::KillAll.steps());
    assert_eq!(poll_and_restore(&mut adapter, &reader), [""; 0]);
    assert_nothing_runs(
        &mut adapter,
        &reader,
        &temp,
        "unflushed live root send + idle report",
    );

    // Case 10 (Bug 4): Split-poll pre-stop `deep` `Deep 1` (Poll 3) then `nested` Run 2
    // `idle_report_step` (Poll 4) while both `nested` and `child` were `stopped_while_idle`.
    let temp = home::Home::empty();
    let (mut adapter, reader) = session_with_deep(&temp, true);
    append_steps(&temp, "child", &[message_step("nested", "Nested 1")]);
    append_steps(&temp, "parent", &[message_step("child", "Child 1")]);
    assert_eq!(
        poll_and_restore(&mut adapter, &reader),
        ["nested completed: Nested 1", "child completed: Child 1"]
    );
    assert_eq!(
        LiveStop::KillAll.feed(&mut adapter, "stop"),
        ["deep stopped"]
    );
    append_steps(&temp, "parent", &LiveStop::KillAll.steps());
    assert_eq!(poll_and_restore(&mut adapter, &reader), [""; 0]);
    append_steps(&temp, "nested", &[message_step("deep", "Deep 1")]);
    assert_eq!(
        poll_and_restore(&mut adapter, &reader),
        ["deep completed: Deep 1", "nested stopped"]
    );
    append_steps(&temp, "child", &[idle_report_step("nested", "Nested 2")]);
    assert_eq!(
        poll_and_restore(&mut adapter, &reader),
        ["nested completed: Nested 2", "child stopped"]
    );
    assert_nothing_runs(
        &mut adapter,
        &reader,
        &temp,
        "split-poll stopped_while_idle chained idle report",
    );
}

#[test]
fn transcript_only_stop_notice_stops_woken_subagents_after_parent_text_reply() {
    #[derive(Debug, Clone, Copy)]
    enum NoticeOrder {
        PromptThenNotice,
        NoticeThenPrompt,
        StandaloneNotice,
    }
    let planner_reply = json!({
        "type": "PLANNER_RESPONSE",
        "status": "DONE",
        "content": "Waiting for updates.",
        "tool_calls": []
    });
    let stop_steps = |order: NoticeOrder| -> Vec<Value> {
        let prompt = json!({ "type": "USER_INPUT", "status": "DONE", "content": "Next" });
        let notice =
            json!({ "type": "SYSTEM_MESSAGE", "status": "DONE", "content": STOPPED_NOTICE });
        match order {
            NoticeOrder::PromptThenNotice => vec![prompt, notice],
            NoticeOrder::NoticeThenPrompt => vec![notice, prompt],
            NoticeOrder::StandaloneNotice => vec![notice],
        }
    };

    for order in [
        NoticeOrder::PromptThenNotice,
        NoticeOrder::NoticeThenPrompt,
        NoticeOrder::StandaloneNotice,
    ] {
        // Direct `child` woken after parent plain-text reply (`Mapper::turn_active == false`).
        let case = format!("direct woken, {order:?}");
        let temp = home::Home::empty();
        let (mut adapter, reader) = session_with_nested(&temp, true);
        append_steps(
            &temp,
            "parent",
            &[message_step("child", "Bye"), planner_reply.clone()],
        );
        assert_eq!(
            poll_and_restore(&mut adapter, &reader),
            ["child completed: Bye"],
            "{case}"
        );
        append_steps(&temp, "child", &[message_step("nested", "Done")]);
        assert_eq!(
            poll_and_restore(&mut adapter, &reader),
            ["nested completed: Done"],
            "{case}"
        );
        append_steps(&temp, "parent", &stop_steps(order));
        assert_eq!(
            poll_and_restore(&mut adapter, &reader),
            ["child stopped"],
            "{case}"
        );
        assert_nothing_runs(&mut adapter, &reader, &temp, &case);

        // Nested `nested` woken by `deep` after parent plain-text reply.
        let case = format!("nested woken, {order:?}");
        let temp = home::Home::empty();
        let (mut adapter, reader) = session_with_deep(&temp, true);
        append_steps(&temp, "child", &[message_step("nested", "Nested 1")]);
        append_steps(
            &temp,
            "parent",
            &[message_step("child", "Child 1"), planner_reply.clone()],
        );
        assert_eq!(
            poll_and_restore(&mut adapter, &reader),
            ["nested completed: Nested 1", "child completed: Child 1"],
            "{case}"
        );
        append_steps(&temp, "nested", &[message_step("deep", "Deep 1")]);
        assert_eq!(
            poll_and_restore(&mut adapter, &reader),
            ["deep completed: Deep 1"],
            "{case}"
        );
        append_steps(&temp, "parent", &stop_steps(order));
        assert_eq!(
            poll_and_restore(&mut adapter, &reader),
            ["nested stopped"],
            "{case}"
        );
        assert_nothing_runs(&mut adapter, &reader, &temp, &case);

        // Idle `child` with unread waking report from `nested` after parent plain-text reply:
        // stop notice records `stopped_while_idle`, so the later unread `Done` emits `child stopped`.
        let case = format!("unread wake stopped_while_idle, {order:?}");
        let temp = home::Home::empty();
        let (mut adapter, reader) = session_with_nested(&temp, true);
        append_steps(
            &temp,
            "parent",
            &[message_step("child", "Bye"), planner_reply.clone()],
        );
        assert_eq!(
            poll_and_restore(&mut adapter, &reader),
            ["child completed: Bye"],
            "{case}"
        );
        append_steps(&temp, "parent", &stop_steps(order));
        assert_eq!(
            poll_and_restore(&mut adapter, &reader),
            ["nested stopped"],
            "{case}"
        );
        append_steps(&temp, "child", &[message_step("nested", "Done")]);
        assert_eq!(
            poll_and_restore(&mut adapter, &reader),
            ["nested completed: Done", "child stopped"],
            "{case}"
        );
        assert_nothing_runs(&mut adapter, &reader, &temp, &case);
    }

    // Bug 5: Empty `CANCELED` `PLANNER_RESPONSE` between `USER_INPUT("Prompt 2")` and
    // `STOPPED_NOTICE` must NOT be treated as a `SYSTEM_MESSAGE` step that pulls Turn 2's stop
    // notice ahead of `pass_prompt("Prompt 2")` (which would miss Turn 2's popped live interrupt
    // and spuriously stop Turn 3's resumed `nested`).
    let more_child = json!({ "Recipient": "child", "Message": "Turn 3" });
    let more_nested = json!({ "Recipient": "nested", "Message": "Turn 3 nested" });
    let temp = home::Home::empty();
    let (mut adapter, reader) = session_with_nested(&temp, true);
    append_steps(&temp, "parent", &[message_step("child", "Bye")]);
    assert_eq!(
        poll_and_restore(&mut adapter, &reader),
        ["child completed: Bye"]
    );
    let p2 = send_prompt(&mut adapter, "p2", "Prompt 2");
    let _ = drain_events(&mut adapter);
    assert_eq!(interrupt_prompts(&mut adapter, &[p2]), ["nested stopped"]);
    assert_eq!(poll_and_restore(&mut adapter, &reader), [""; 0]);
    send_prompt(&mut adapter, "p3", "Prompt 3");
    let _ = drain_events(&mut adapter);
    feed_live_tool(
        &mut adapter,
        "parent",
        "send-child-t3",
        "send_message",
        &more_child,
        "Sent.",
    );
    let _ = drain_events(&mut adapter);
    append_steps(
        &temp,
        "child",
        &tool_steps("send_message", &more_nested, "Sent."),
    );
    assert_eq!(poll_and_restore(&mut adapter, &reader), [""; 0]);
    append_steps(
        &temp,
        "parent",
        &[
            json!({ "type": "USER_INPUT", "status": "DONE", "content": "Prompt 2" }),
            json!({
                "type": "PLANNER_RESPONSE",
                "status": "CANCELED",
                "content": "",
                "tool_calls": []
            }),
            json!({ "type": "SYSTEM_MESSAGE", "status": "DONE", "content": STOPPED_NOTICE }),
        ],
    );
    assert_eq!(poll_and_restore(&mut adapter, &reader), [""; 0]);
    assert_eq!(
        LiveStop::KillAll.feed(&mut adapter, "final"),
        ["nested stopped", "child stopped"]
    );
    append_steps(
        &temp,
        "parent",
        &[json!({ "type": "USER_INPUT", "status": "DONE", "content": "Prompt 3" })],
    );
    append_steps(
        &temp,
        "parent",
        &tool_steps("send_message", &more_child, "Sent."),
    );
    append_steps(&temp, "parent", &LiveStop::KillAll.steps());
    assert_eq!(poll_and_restore(&mut adapter, &reader), [""; 0]);
    assert_nothing_runs(
        &mut adapter,
        &reader,
        &temp,
        "empty canceled planner response before stop notice",
    );
}

#[test]
fn transcript_only_stop_emits_turn1_stop_when_turn2_live_send_is_unread() {
    let more_child = json!({ "Recipient": "child", "Message": "Turn 2" });
    let kill_child = json!({ "Action": "kill", "ConversationIds": ["child"] });

    // Case 1: Woken `child` in Turn 1, transcript-only Turn 1 interrupt (`USER_INPUT("Prompt 2")`
    // + `STOPPED_NOTICE`), with Turn 2's live `Prompt 2` + `send_message(child)` (and optionally
    // Turn 2's live `Kill(child)` after `send_message`) sitting in `unread_live`.
    for turn2_kill in [false, true] {
        let case = format!("transcript interrupt + Turn 2 live send, turn2_kill={turn2_kill}");
        let temp = home::Home::empty();
        let (mut adapter, reader) = session_with_nested(&temp, true);
        append_steps(&temp, "parent", &[message_step("child", "Bye")]);
        assert_eq!(
            poll_and_restore(&mut adapter, &reader),
            ["child completed: Bye"],
            "{case}"
        );
        append_steps(&temp, "child", &[message_step("nested", "Done")]);
        assert_eq!(
            poll_and_restore(&mut adapter, &reader),
            ["nested completed: Done"],
            "{case}"
        );
        send_prompt(&mut adapter, "p2", "Prompt 2");
        let _ = drain_events(&mut adapter);
        feed_live_tool(
            &mut adapter,
            "parent",
            "send-child-t2",
            "send_message",
            &more_child,
            "Sent.",
        );
        let _ = drain_events(&mut adapter);
        if turn2_kill {
            assert_eq!(
                LiveStop::Kill.feed(&mut adapter, "kill-t2"),
                ["child stopped"],
                "{case}"
            );
        }
        append_steps(
            &temp,
            "parent",
            &[
                json!({ "type": "USER_INPUT", "status": "DONE", "content": "Prompt 2" }),
                json!({ "type": "SYSTEM_MESSAGE", "status": "DONE", "content": STOPPED_NOTICE }),
            ],
        );
        assert_eq!(
            poll_and_restore(&mut adapter, &reader),
            ["child stopped"],
            "{case}"
        );
        append_steps(
            &temp,
            "parent",
            &tool_steps("send_message", &more_child, "Sent."),
        );
        if turn2_kill {
            append_steps(&temp, "parent", &LiveStop::Kill.steps());
            assert_eq!(poll_and_restore(&mut adapter, &reader), [""; 0], "{case}");
        } else {
            assert_eq!(poll_and_restore(&mut adapter, &reader), [""; 0], "{case}");
            assert_eq!(
                LiveStop::KillAll.feed(&mut adapter, "final"),
                ["child stopped"],
                "{case}"
            );
            append_steps(&temp, "parent", &LiveStop::KillAll.steps());
            assert_eq!(poll_and_restore(&mut adapter, &reader), [""; 0], "{case}");
        }
        assert_nothing_runs(&mut adapter, &reader, &temp, &case);
    }

    // Case 2: Idle `child` at Turn 1 transcript-only interrupt while `nested`'s Turn 1 waking
    // answer is still unread, with Turn 2's live `Prompt 2` + `send_message(child)` in
    // `unread_live`.
    let temp = home::Home::empty();
    let (mut adapter, reader) = session_with_nested(&temp, true);
    append_steps(&temp, "parent", &[message_step("child", "Bye")]);
    assert_eq!(
        poll_and_restore(&mut adapter, &reader),
        ["child completed: Bye"]
    );
    send_prompt(&mut adapter, "p2", "Prompt 2");
    let _ = drain_events(&mut adapter);
    feed_live_tool(
        &mut adapter,
        "parent",
        "send-child-t2",
        "send_message",
        &more_child,
        "Sent.",
    );
    let _ = drain_events(&mut adapter);
    append_steps(
        &temp,
        "parent",
        &[
            json!({ "type": "USER_INPUT", "status": "DONE", "content": "Prompt 2" }),
            json!({ "type": "SYSTEM_MESSAGE", "status": "DONE", "content": STOPPED_NOTICE }),
        ],
    );
    append_steps(&temp, "child", &[message_step("nested", "Done")]);
    assert_eq!(
        poll_and_restore(&mut adapter, &reader),
        ["nested completed: Done", "child stopped"]
    );
    append_steps(
        &temp,
        "parent",
        &tool_steps("send_message", &more_child, "Sent."),
    );
    assert_eq!(poll_and_restore(&mut adapter, &reader), [""; 0]);
    assert_eq!(
        LiveStop::KillAll.feed(&mut adapter, "final"),
        ["child stopped"]
    );
    append_steps(&temp, "parent", &LiveStop::KillAll.steps());
    assert_eq!(poll_and_restore(&mut adapter, &reader), [""; 0]);
    assert_nothing_runs(
        &mut adapter,
        &reader,
        &temp,
        "unread wake + Turn 2 live send",
    );

    // Case 3: Left-out `manage_subagents` `kill ["child"]` on woken `child` followed by a live
    // `send_message(child)` in `unread_live` (`stop_parent_subagent` sibling path).
    let temp = home::Home::empty();
    let (mut adapter, reader) = session_with_nested(&temp, true);
    append_steps(&temp, "parent", &[message_step("child", "Bye")]);
    assert_eq!(
        poll_and_restore(&mut adapter, &reader),
        ["child completed: Bye"]
    );
    append_steps(&temp, "child", &[message_step("nested", "Done")]);
    assert_eq!(
        poll_and_restore(&mut adapter, &reader),
        ["nested completed: Done"]
    );
    feed_live_tool(
        &mut adapter,
        "parent",
        "send-child-t2",
        "send_message",
        &more_child,
        "Sent.",
    );
    let _ = drain_events(&mut adapter);
    append_steps(
        &temp,
        "parent",
        &tool_steps("manage_subagents", &kill_child, "Killed."),
    );
    feed_live_text(&mut adapter, "parent", 20);
    assert_eq!(poll_and_restore(&mut adapter, &reader), ["child stopped"]);
    append_steps(
        &temp,
        "parent",
        &tool_steps("send_message", &more_child, "Sent."),
    );
    assert_eq!(poll_and_restore(&mut adapter, &reader), [""; 0]);
    assert_eq!(
        LiveStop::KillAll.feed(&mut adapter, "final"),
        ["child stopped"]
    );
    append_steps(&temp, "parent", &LiveStop::KillAll.steps());
    assert_eq!(poll_and_restore(&mut adapter, &reader), [""; 0]);
    assert_nothing_runs(
        &mut adapter,
        &reader,
        &temp,
        "left-out kill + Turn 2 live send",
    );

    // Case 4: Left-out `kill ["child"]` on idle `child` followed by live `KillAll` (which emits
    // `nested stopped` live, not `child stopped`): `stop_parent_subagent` still records
    // `stopped_while_idle` for `child` so `nested`'s pre-kill `Done` emits `child stopped`
    // regardless of whether `Done` arrives before or after `KillAll` flushes.
    for done_before_kill_all_flush in [true, false] {
        let case = format!(
            "left-out kill + live KillAll, done_before_kill_all_flush={done_before_kill_all_flush}"
        );
        let temp = home::Home::empty();
        let (mut adapter, reader) = session_with_nested(&temp, true);
        append_steps(&temp, "parent", &[message_step("child", "Bye")]);
        assert_eq!(
            poll_and_restore(&mut adapter, &reader),
            ["child completed: Bye"],
            "{case}"
        );
        assert_eq!(
            LiveStop::KillAll.feed(&mut adapter, "stop-all"),
            ["nested stopped"],
            "{case}"
        );
        append_steps(
            &temp,
            "parent",
            &tool_steps("manage_subagents", &kill_child, "Killed."),
        );
        feed_live_text(&mut adapter, "parent", 20);
        if done_before_kill_all_flush {
            append_steps(&temp, "child", &[message_step("nested", "Done")]);
            assert_eq!(
                poll_and_restore(&mut adapter, &reader),
                ["nested completed: Done", "child stopped"],
                "{case}"
            );
            append_steps(&temp, "parent", &LiveStop::KillAll.steps());
            assert_eq!(poll_and_restore(&mut adapter, &reader), [""; 0], "{case}");
        } else {
            assert_eq!(poll_and_restore(&mut adapter, &reader), [""; 0], "{case}");
            append_steps(&temp, "parent", &LiveStop::KillAll.steps());
            assert_eq!(poll_and_restore(&mut adapter, &reader), [""; 0], "{case}");
            append_steps(&temp, "child", &[message_step("nested", "Done")]);
            assert_eq!(
                poll_and_restore(&mut adapter, &reader),
                ["nested completed: Done", "child stopped"],
                "{case}"
            );
        }
        assert_nothing_runs(&mut adapter, &reader, &temp, &case);
    }
}

#[test]
fn woken_nested_with_negative_stop_balance_preserves_balance() {
    let more_nested = json!({ "Recipient": "nested", "Message": "More" });

    for answered_before_kill in [true, false] {
        let case = format!("answered_before_kill={answered_before_kill}");
        let temp = home::Home::empty();
        let (mut adapter, reader) = session_with_deep(&temp, true);
        append_steps(&temp, "child", &[message_step("nested", "Nested 1")]);
        assert_eq!(
            poll_and_restore(&mut adapter, &reader),
            ["nested completed: Nested 1"],
            "{case}"
        );
        // Root sends live `send_message(nested)` (kept unread in `parent`) and executes live
        // `KillAll`.
        feed_live_tool(
            &mut adapter,
            "parent",
            "send-nested",
            "send_message",
            &more_nested,
            "Sent.",
        );
        let _ = drain_events(&mut adapter);
        assert_eq!(
            LiveStop::KillAll.feed(&mut adapter, "stop"),
            ["deep stopped", "nested stopped", "child stopped"],
            "{case}"
        );
        // Poll 2 reads `Nested 2` ahead of `parent`'s `send_message(nested)` -> `balance = -1`.
        append_steps(&temp, "child", &[message_step("nested", "Nested 2")]);
        assert_eq!(
            poll_and_restore(&mut adapter, &reader),
            ["nested completed: Nested 2"],
            "{case}"
        );
        // Poll 3 reads `Deep 1` (waking `nested`) -> increments `balance: -1 -> 0` instead of
        // clobbering it to `+1`.
        append_steps(&temp, "nested", &[message_step("deep", "Deep 1")]);
        assert_eq!(
            poll_and_restore(&mut adapter, &reader),
            ["deep completed: Deep 1"],
            "{case}"
        );
        // Poll 4 reads `parent`'s `send_message(nested)` + `KillAll` (and `Nested 3` when
        // `nested` finished its woken run before `KillAll`).
        append_steps(
            &temp,
            "parent",
            &tool_steps("send_message", &more_nested, "Sent."),
        );
        append_steps(&temp, "parent", &LiveStop::KillAll.steps());
        if answered_before_kill {
            append_steps(&temp, "child", &[message_step("nested", "Nested 3")]);
            assert_eq!(
                poll_and_restore(&mut adapter, &reader),
                ["nested completed: Nested 3"],
                "{case}"
            );
        } else {
            assert_eq!(
                poll_and_restore(&mut adapter, &reader),
                ["nested stopped"],
                "{case}"
            );
        }
        assert_nothing_runs(&mut adapter, &reader, &temp, &case);
    }
}

#[test]
fn split_poll_stopped_while_idle_stops_flushed_nested_and_never_resurrects_child() {
    let start = json!({ "Role": "W", "Prompt": "Go" });
    for stop in LiveStop::ALL {
        for nested_answered in [false, true] {
            let case = format!("{stop:?}, nested_answered={nested_answered}");
            let temp = home::Home::empty();
            let reader = temp.reader();
            let (mut adapter, _) = open_session("1.6.4", None, "parent");
            feed_live_tool(
                &mut adapter,
                "parent",
                "c-child",
                "invoke_subagent",
                &start,
                "",
            );
            let _ = drain_events(&mut adapter);
            append_steps(
                &temp,
                "parent",
                &tool_steps("invoke_subagent", &start, &started_output("child")),
            );
            append_steps(&temp, "parent", &[message_step("child", "Bye")]);
            // Poll 1 reads `child started` + `child completed: Bye` while `child`'s transcript is
            // still missing.
            assert_eq!(
                poll_and_restore(&mut adapter, &reader),
                ["child started", "child completed: Bye"],
                "{case}"
            );
            // Poll 2 reads the stop while `child` is idle (`stopped_while_idle = {child}`).
            assert_eq!(stop.feed(&mut adapter, "stop"), [""; 0], "{case}");
            append_steps(&temp, "parent", &stop.steps());
            assert_eq!(poll_and_restore(&mut adapter, &reader), [""; 0], "{case}");
            // Poll 3 flushes `child`'s pre-stop transcript (`Start(nested)`, optionally + `Done`).
            append_steps(&temp, "child", &[message_step("parent", "Go")]);
            append_steps(
                &temp,
                "child",
                &tool_steps("invoke_subagent", &start, &started_output("nested")),
            );
            append_steps(&temp, "nested", &[message_step("child", "Go")]);
            if nested_answered {
                append_steps(&temp, "child", &[message_step("nested", "Done")]);
                assert_eq!(
                    poll_and_restore(&mut adapter, &reader),
                    ["nested started", "nested completed: Done"],
                    "{case}"
                );
            } else {
                assert_eq!(
                    poll_and_restore(&mut adapter, &reader),
                    ["nested started", "nested stopped"],
                    "{case}"
                );
            }
            assert_nothing_runs(&mut adapter, &reader, &temp, &case);
        }
    }
}

#[test]
fn same_poll_child_send_while_parent_resumed_nested_runs_preserves_wake() {
    let more_nested = json!({ "Recipient": "nested", "Message": "While parent resumed" });
    let temp = home::Home::empty();
    let (mut adapter, reader) = session_with_nested(&temp, false);
    // Poll 1 leaves `child` running and `nested` running via root `send_message` (`running_nested`
    // empty, `transcript_running` contains both `child` and `nested`).
    message_from_parent(&mut adapter, &temp, "nested");
    assert_eq!(poll_and_restore(&mut adapter, &reader), [""; 0]);
    // Before Poll 2: `child` sends `send_message(nested)` while `nested` is already running,
    // `nested` answers `Done 1`, `child` answers `Bye`, root messages `nested` again, and `nested`
    // answers `Done 2` (waking `child`).
    append_steps(
        &temp,
        "child",
        &tool_steps("send_message", &more_nested, "Sent."),
    );
    append_steps(&temp, "child", &[message_step("nested", "Done 1")]);
    append_steps(&temp, "parent", &[message_step("child", "Bye")]);
    message_from_parent(&mut adapter, &temp, "nested");
    append_steps(&temp, "child", &[message_step("nested", "Done 2")]);
    assert_eq!(
        poll_and_restore(&mut adapter, &reader),
        [
            "nested completed: Done 1",
            "nested completed: Done 2",
            "child completed: Bye",
        ]
    );
    let stopped = LiveStop::KillAll.feed(&mut adapter, "stop");
    assert_eq!(child_lifecycle_events(&stopped), ["child stopped"]);
    append_steps(&temp, "parent", &LiveStop::KillAll.steps());
    assert_eq!(poll_and_restore(&mut adapter, &reader), [""; 0]);
    assert_nothing_runs(
        &mut adapter,
        &reader,
        &temp,
        "same-poll parent-resumed nested wake",
    );
}

#[test]
fn legacy_v1_stopped_while_idle_migration_avoids_false_positives() {
    let start = json!({ "Role": "W", "Prompt": "Go" });
    let kill_a = json!({ "Action": "kill", "ConversationIds": ["nested_a"] });
    let more_child = json!({ "Recipient": "child", "Message": "Resume child" });
    let more_b = json!({ "Recipient": "nested_b", "Message": "Resume b" });

    // Case 1: Internal `stopped_by_starter` kill of `nested_a` (with running `deep`) while
    // `nested_b` continues running; `child` completes `Bye` with no stop ever hitting `child`.
    let temp = home::Home::empty();
    let reader = temp.reader();
    let (mut adapter, _) = open_session("1.6.4", None, "parent");
    feed_live_tool(
        &mut adapter,
        "parent",
        "c-child",
        "invoke_subagent",
        &start,
        "",
    );
    let _ = drain_events(&mut adapter);
    append_steps(
        &temp,
        "parent",
        &tool_steps("invoke_subagent", &start, &started_output("child")),
    );
    append_steps(&temp, "child", &[message_step("parent", "Go")]);
    append_steps(
        &temp,
        "child",
        &tool_steps("invoke_subagent", &start, &started_output("nested_a")),
    );
    append_steps(&temp, "nested_a", &[message_step("child", "Go")]);
    append_steps(
        &temp,
        "nested_a",
        &tool_steps("invoke_subagent", &start, &started_output("deep")),
    );
    append_steps(&temp, "deep", &[message_step("nested_a", "Go")]);
    append_steps(
        &temp,
        "child",
        &tool_steps("invoke_subagent", &start, &started_output("nested_b")),
    );
    append_steps(&temp, "nested_b", &[message_step("child", "Go")]);
    assert_eq!(
        poll_and_restore(&mut adapter, &reader),
        [
            "child started",
            "nested_a started",
            "nested_b started",
            "deep started",
        ]
    );
    append_steps(
        &temp,
        "child",
        &tool_steps("manage_subagents", &kill_a, "Killed."),
    );
    append_steps(&temp, "parent", &[message_step("child", "Bye")]);
    assert_eq!(
        poll_and_restore(&mut adapter, &reader),
        ["deep stopped", "nested_a stopped", "child completed: Bye"]
    );
    let mut blob = adapter.save_state().unwrap();
    blob.payload
        .as_object_mut()
        .unwrap()
        .remove("stopped_while_idle");
    adapter = AgyAdapter::restore_state(&blob).unwrap();
    append_steps(&temp, "child", &[message_step("nested_b", "Done")]);
    assert_eq!(
        poll_and_restore(&mut adapter, &reader),
        ["nested_b completed: Done"]
    );
    assert_eq!(
        LiveStop::KillAll.feed(&mut adapter, "final"),
        ["child stopped"]
    );
    append_steps(&temp, "parent", &LiveStop::KillAll.steps());
    assert_eq!(poll_and_restore(&mut adapter, &reader), [""; 0]);
    assert_nothing_runs(
        &mut adapter,
        &reader,
        &temp,
        "legacy migration after stopped_by_starter",
    );

    // Case 2: Turn 1 `Interrupt` stops `child`, `nested_a`, and `nested_b`; Turn 2 resumes
    // `child` and `nested_b` (leaving `nested_a` in `stopped_nested`), then `child` completes
    // `Bye` while `nested_b` still runs.
    let temp = home::Home::empty();
    let reader = temp.reader();
    let (mut adapter, _) = open_session("1.6.4", None, "parent");
    feed_live_tool(
        &mut adapter,
        "parent",
        "c-child",
        "invoke_subagent",
        &start,
        "",
    );
    let _ = drain_events(&mut adapter);
    append_steps(
        &temp,
        "parent",
        &tool_steps("invoke_subagent", &start, &started_output("child")),
    );
    append_steps(&temp, "child", &[message_step("parent", "Go")]);
    append_steps(
        &temp,
        "child",
        &tool_steps("invoke_subagent", &start, &started_output("nested_a")),
    );
    append_steps(&temp, "nested_a", &[message_step("child", "Go")]);
    append_steps(
        &temp,
        "child",
        &tool_steps("invoke_subagent", &start, &started_output("nested_b")),
    );
    append_steps(&temp, "nested_b", &[message_step("child", "Go")]);
    assert_eq!(
        poll_and_restore(&mut adapter, &reader),
        ["child started", "nested_a started", "nested_b started"]
    );
    assert_eq!(
        LiveStop::Interrupt.feed(&mut adapter, "stop-1"),
        ["nested_a stopped", "nested_b stopped", "child stopped"]
    );
    send_prompt(&mut adapter, "p2", "Go on");
    let _ = drain_events(&mut adapter);
    feed_live_tool(
        &mut adapter,
        "parent",
        "resume-child",
        "send_message",
        &more_child,
        "Sent.",
    );
    let _ = drain_events(&mut adapter);
    append_steps(&temp, "parent", &LiveStop::Interrupt.steps());
    append_steps(
        &temp,
        "parent",
        &tool_steps("send_message", &more_child, "Sent."),
    );
    append_steps(
        &temp,
        "child",
        &tool_steps("send_message", &more_b, "Sent."),
    );
    append_steps(&temp, "parent", &[message_step("child", "Bye")]);
    assert_eq!(
        poll_and_restore(&mut adapter, &reader),
        ["child completed: Bye"]
    );
    let mut blob = adapter.save_state().unwrap();
    blob.payload
        .as_object_mut()
        .unwrap()
        .remove("stopped_while_idle");
    adapter = AgyAdapter::restore_state(&blob).unwrap();
    append_steps(&temp, "child", &[message_step("nested_b", "Done")]);
    assert_eq!(
        poll_and_restore(&mut adapter, &reader),
        ["nested_b completed: Done"]
    );
    assert_eq!(
        LiveStop::KillAll.feed(&mut adapter, "final"),
        ["child stopped"]
    );
    append_steps(&temp, "parent", &LiveStop::KillAll.steps());
    assert_eq!(poll_and_restore(&mut adapter, &reader), [""; 0]);
    assert_nothing_runs(
        &mut adapter,
        &reader,
        &temp,
        "legacy migration with leftover stopped_nested",
    );
}

#[test]
fn mixed_idle_report_wakes_survive_already_running_stops_popped_interrupts_and_unread_starts() {
    let start = json!({ "Role": "W", "Prompt": "Go" });
    let more_child = json!({ "Recipient": "child", "Message": "Run 3" });
    let more_nested = json!({ "Recipient": "nested", "Message": "Run 2" });
    let send_child = tool_steps("send_message", &more_child, "Sent.");
    let send_nested = tool_steps("send_message", &more_nested, "Sent.");

    // Case 1 (R1-1.1): `wake_starter_from_answer` `already_running` branch with unflushed live
    // `send_message("child", "Run 3")` keeps `child` in `woken_for_idle_report` for Poll 3.
    let temp = home::Home::empty();
    let (mut adapter, reader) = session_with_nested(&temp, true);
    append_steps(&temp, "parent", &[message_step("child", "Bye")]);
    assert_eq!(
        poll_and_restore(&mut adapter, &reader),
        ["child completed: Bye"]
    );
    feed_live_tool(
        &mut adapter,
        "parent",
        "send-child-r3",
        "send_message",
        &more_child,
        "Sent.",
    );
    let _ = drain_events(&mut adapter);
    append_steps(&temp, "child", &[message_step("nested", "Done")]);
    assert_eq!(
        poll_and_restore(&mut adapter, &reader),
        ["nested completed: Done"]
    );
    append_steps(&temp, "parent", &[idle_report_step("child", "After")]);
    append_steps(&temp, "parent", &send_child);
    assert_eq!(
        poll_and_restore(&mut adapter, &reader),
        ["child completed: After"]
    );
    assert_eq!(
        LiveStop::KillAll.feed(&mut adapter, "stop"),
        ["child stopped"]
    );
    append_steps(&temp, "parent", &LiveStop::KillAll.steps());
    assert_eq!(poll_and_restore(&mut adapter, &reader), [""; 0]);
    assert_nothing_runs(
        &mut adapter,
        &reader,
        &temp,
        "already_running unflushed Run 3 send preserves Run 2 idle report",
    );

    // Case 2 (R1-1.2a): Run 1 `message_step` -> `nested` `"Done"` -> Run 2 `idle_report_step` ->
    // live `send_message("child", "Run 3")` + live `KillAll`/`Kill(child)` in `unread_live`,
    // both split-poll (`pending_live_stop && !needs_pending_stop`) and same-poll
    // (`already_stopped` with `!stopped_while_idle.remove`).
    for stop in [LiveStop::KillAll, LiveStop::Kill] {
        for split_poll in [true, false] {
            let case = format!("run3_send_plus_stop {stop:?}, split_poll={split_poll}");
            let temp = home::Home::empty();
            let (mut adapter, reader) = session_with_nested(&temp, true);
            append_steps(&temp, "parent", &[message_step("child", "Bye")]);
            assert_eq!(
                poll_and_restore(&mut adapter, &reader),
                ["child completed: Bye"],
                "{case}"
            );
            feed_live_tool(
                &mut adapter,
                "parent",
                "send-child-r3",
                "send_message",
                &more_child,
                "Sent.",
            );
            let _ = drain_events(&mut adapter);
            assert_eq!(
                stop.feed(&mut adapter, "stop"),
                ["nested stopped", "child stopped"],
                "{case}"
            );
            append_steps(&temp, "child", &[message_step("nested", "Done")]);
            if split_poll {
                assert_eq!(
                    poll_and_restore(&mut adapter, &reader),
                    ["nested completed: Done"],
                    "{case}"
                );
            }
            append_steps(&temp, "parent", &[idle_report_step("child", "After")]);
            append_steps(&temp, "parent", &send_child);
            append_steps(&temp, "parent", &stop.steps());
            let expected = if split_poll {
                vec!["child completed: After", "child stopped"]
            } else {
                vec![
                    "nested completed: Done",
                    "child completed: After",
                    "child stopped",
                ]
            };
            assert_eq!(poll_and_restore(&mut adapter, &reader), expected, "{case}");
            assert_nothing_runs(&mut adapter, &reader, &temp, &case);
        }
    }

    // Case 3 (R1-1.2b): Same-poll Run 2 `idle_report_step("child", "After")` + `Interrupt` +
    // Turn 2 `send_message("child", "Run 3")` + `Kill(child)`.
    let temp = home::Home::empty();
    let (mut adapter, reader) = session_with_nested(&temp, true);
    append_steps(&temp, "parent", &[message_step("child", "Bye")]);
    assert_eq!(
        poll_and_restore(&mut adapter, &reader),
        ["child completed: Bye"]
    );
    assert_eq!(
        LiveStop::Interrupt.feed(&mut adapter, "stop-1"),
        ["nested stopped"]
    );
    send_prompt(&mut adapter, "p2", "Go on");
    let _ = drain_events(&mut adapter);
    feed_live_tool(
        &mut adapter,
        "parent",
        "send-child-t2",
        "send_message",
        &more_child,
        "Sent.",
    );
    let _ = drain_events(&mut adapter);
    assert_eq!(
        LiveStop::Kill.feed(&mut adapter, "stop-2"),
        ["child stopped"]
    );
    append_steps(&temp, "child", &[message_step("nested", "Done")]);
    append_steps(&temp, "parent", &[idle_report_step("child", "After")]);
    append_steps(&temp, "parent", &LiveStop::Interrupt.steps());
    append_steps(&temp, "parent", &send_child);
    append_steps(&temp, "parent", &LiveStop::Kill.steps());
    assert_eq!(
        poll_and_restore(&mut adapter, &reader),
        [
            "nested completed: Done",
            "child completed: After",
            "child stopped",
        ]
    );
    assert_nothing_runs(
        &mut adapter,
        &reader,
        &temp,
        "same-poll After + Interrupt + Turn 2 Send + Kill",
    );

    // Case 4 (R1-1.2c): Poll 1 reads `Start(child)` + Run 1 `message_step("child", "Bye")` while
    // `child`'s transcript is missing (`nested` unknown); Poll 2 reads `parent`'s `[After, stop]`
    // and `child`'s `[Start(nested), Done]` (`child_was_stopped == false`).
    for stop in LiveStop::ALL {
        let case = format!("unknown_nested_same_poll {stop:?}");
        let temp = home::Home::empty();
        let reader = temp.reader();
        let (mut adapter, _) = open_session("1.6.4", None, "parent");
        feed_live_tool(
            &mut adapter,
            "parent",
            "c-child",
            "invoke_subagent",
            &start,
            "",
        );
        let _ = drain_events(&mut adapter);
        append_steps(
            &temp,
            "parent",
            &tool_steps("invoke_subagent", &start, &started_output("child")),
        );
        append_steps(&temp, "parent", &[message_step("child", "Bye")]);
        assert_eq!(
            poll_and_restore(&mut adapter, &reader),
            ["child started", "child completed: Bye"],
            "{case}"
        );
        assert_eq!(stop.feed(&mut adapter, "stop"), [""; 0], "{case}");
        append_steps(&temp, "parent", &[idle_report_step("child", "After")]);
        append_steps(&temp, "parent", &stop.steps());
        append_steps(&temp, "child", &[message_step("parent", "Go")]);
        append_steps(
            &temp,
            "child",
            &tool_steps("invoke_subagent", &start, &started_output("nested")),
        );
        append_steps(&temp, "nested", &[message_step("child", "Go")]);
        append_steps(&temp, "child", &[message_step("nested", "Done")]);
        assert_eq!(
            poll_and_restore(&mut adapter, &reader),
            [
                "nested started",
                "nested completed: Done",
                "child completed: After",
            ],
            "{case}"
        );
        assert_nothing_runs(&mut adapter, &reader, &temp, &case);
    }

    // Case 5 (R1-1.2c nested->deep, both same-poll and split-poll): Poll 1 reads `Start(child)`,
    // `Start(nested)`, and `message_step("nested", "Nested 1")` while `nested`'s transcript is
    // missing (`deep` unknown); `deep` starts and answers `"Deep 1"`, `nested` writes
    // `idle_report_step("nested", "Nested 2")`, and `KillAll` stops everything.
    for split_poll in [false, true] {
        let case = format!("unknown_deep_nested_idle_report split_poll={split_poll}");
        let temp = home::Home::empty();
        let reader = temp.reader();
        let (mut adapter, _) = open_session("1.6.4", None, "parent");
        feed_live_tool(
            &mut adapter,
            "parent",
            "c-child",
            "invoke_subagent",
            &start,
            "",
        );
        let _ = drain_events(&mut adapter);
        append_steps(
            &temp,
            "parent",
            &tool_steps("invoke_subagent", &start, &started_output("child")),
        );
        append_steps(&temp, "child", &[message_step("parent", "Go")]);
        append_steps(
            &temp,
            "child",
            &tool_steps("invoke_subagent", &start, &started_output("nested")),
        );
        append_steps(&temp, "child", &[message_step("nested", "Nested 1")]);
        append_steps(&temp, "parent", &[message_step("child", "Child 1")]);
        assert_eq!(
            poll_and_restore(&mut adapter, &reader),
            [
                "child started",
                "nested started",
                "nested completed: Nested 1",
                "child completed: Child 1",
            ],
            "{case}"
        );
        assert_eq!(
            LiveStop::KillAll.feed(&mut adapter, "stop"),
            [""; 0],
            "{case}"
        );
        append_steps(&temp, "parent", &LiveStop::KillAll.steps());
        append_steps(&temp, "nested", &[message_step("child", "Go")]);
        append_steps(
            &temp,
            "nested",
            &tool_steps("invoke_subagent", &start, &started_output("deep")),
        );
        append_steps(&temp, "deep", &[message_step("nested", "Go")]);
        append_steps(&temp, "nested", &[message_step("deep", "Deep 1")]);
        if split_poll {
            assert_eq!(
                poll_and_restore(&mut adapter, &reader),
                ["deep started", "deep completed: Deep 1"],
                "{case}"
            );
            append_steps(&temp, "child", &[idle_report_step("nested", "Nested 2")]);
            assert_eq!(
                poll_and_restore(&mut adapter, &reader),
                ["nested completed: Nested 2", "child stopped"],
                "{case}"
            );
        } else {
            append_steps(&temp, "child", &[idle_report_step("nested", "Nested 2")]);
            assert_eq!(
                poll_and_restore(&mut adapter, &reader),
                [
                    "deep started",
                    "deep completed: Deep 1",
                    "nested completed: Nested 2",
                    "child stopped",
                ],
                "{case}"
            );
        }
        assert_nothing_runs(&mut adapter, &reader, &temp, &case);
    }

    // Case 6 (R1-1.3 & sibling `answered_in_poll` under popped interrupt):
    // (a) Direct `child` whose left-out start and Run 1 `Bye` flush after live `Interrupt` was
    //     already popped (`popped_interrupts` non-empty, `child` not in `stopped_while_idle`),
    //     then `nested` `"Done"` wakes `child` in the implicit fallback branch: both
    //     `woken_for_idle_report` and `woken_in_poll` are populated so Run 2 `idle_report_step`
    //     is not dropped (tested both split-poll and same-poll).
    for same_poll in [false, true] {
        let case = format!("popped_interrupt_fallback same_poll={same_poll}");
        let temp = home::Home::empty();
        let reader = temp.reader();
        let (mut adapter, _) = open_session("1.6.4", None, "parent");
        feed_live_text(&mut adapter, "parent", 20);
        assert_eq!(
            LiveStop::Interrupt.feed(&mut adapter, "stop-1"),
            [""; 0],
            "{case}"
        );
        assert_eq!(poll_and_restore(&mut adapter, &reader), [""; 0], "{case}");
        append_steps(
            &temp,
            "parent",
            &tool_steps("invoke_subagent", &start, &started_output("child")),
        );
        append_steps(&temp, "parent", &[message_step("child", "Bye")]);
        append_steps(&temp, "child", &[message_step("parent", "Go")]);
        append_steps(
            &temp,
            "child",
            &tool_steps("invoke_subagent", &start, &started_output("nested")),
        );
        append_steps(&temp, "nested", &[message_step("child", "Go")]);
        assert_eq!(
            poll_and_restore(&mut adapter, &reader),
            ["child started", "nested started", "child completed: Bye"],
            "{case}"
        );
        append_steps(&temp, "child", &[message_step("nested", "Done")]);
        if same_poll {
            append_steps(&temp, "parent", &[idle_report_step("child", "After")]);
            assert_eq!(
                poll_and_restore(&mut adapter, &reader),
                ["nested completed: Done", "child completed: After"],
                "{case}"
            );
        } else {
            assert_eq!(
                poll_and_restore(&mut adapter, &reader),
                ["nested completed: Done"],
                "{case}"
            );
            append_steps(&temp, "parent", &[idle_report_step("child", "After")]);
            assert_eq!(
                poll_and_restore(&mut adapter, &reader),
                ["child completed: After"],
                "{case}"
            );
        }
        append_steps(&temp, "parent", &LiveStop::Interrupt.steps());
        assert_eq!(poll_and_restore(&mut adapter, &reader), [""; 0], "{case}");
        assert_nothing_runs(&mut adapter, &reader, &temp, &case);
    }

    // (b) Direct `child` finishes Run 1 `message_step("child", "Bye")` in Poll 2 while a live
    //     `Interrupt` is popped (`stopped_subagents = {child}`, `interrupted_subagents = {child}`)
    //     and `nested` `"Done"` hits `answered_in_poll`; Poll 3 flushes pre-interrupt Run 2
    //     `idle_report_step("child", "After")` ahead of `Prompt 2 + STOPPED_NOTICE`.
    let temp = home::Home::empty();
    let (mut adapter, reader) = session_with_nested(&temp, true);
    assert_eq!(
        LiveStop::Interrupt.feed(&mut adapter, "stop-1"),
        ["nested stopped", "child stopped"]
    );
    append_steps(&temp, "parent", &[message_step("child", "Bye")]);
    append_steps(&temp, "child", &[message_step("nested", "Done")]);
    assert_eq!(
        poll_and_restore(&mut adapter, &reader),
        ["nested completed: Done", "child completed: Bye"]
    );
    append_steps(&temp, "parent", &[idle_report_step("child", "After")]);
    append_steps(&temp, "parent", &LiveStop::Interrupt.steps());
    assert_eq!(
        poll_and_restore(&mut adapter, &reader),
        ["child completed: After"]
    );
    assert_nothing_runs(
        &mut adapter,
        &reader,
        &temp,
        "answered_in_poll with interrupted_subagents preserves Run 2 idle report",
    );

    // Case 7 (R1-1.4): Live root `send_message("nested", "Run 2")` while `Start(nested)` is
    // unread in `child`, tested in three timings:
    // - same poll (`R1` and `R2` both in `child`, `send_message` unflushed in `parent`);
    // - split poll (`R1` in Poll 2, `R2` in Poll 3, `send_message` still unflushed in `parent`);
    // - split poll with `send_message` flushed in `parent` in Poll 2 (`R2` in Poll 3).
    #[derive(Debug, Clone, Copy)]
    enum UnreadStartTiming {
        SamePollUnflushed,
        SplitPollUnflushed,
        SplitPollFlushed,
    }
    for timing in [
        UnreadStartTiming::SamePollUnflushed,
        UnreadStartTiming::SplitPollUnflushed,
        UnreadStartTiming::SplitPollFlushed,
    ] {
        let case = format!("live_root_send_with_unread_start {timing:?}");
        let temp = home::Home::empty();
        let reader = temp.reader();
        let (mut adapter, _) = open_session("1.6.4", None, "parent");
        feed_live_tool(
            &mut adapter,
            "parent",
            "c-child",
            "invoke_subagent",
            &start,
            "",
        );
        let _ = drain_events(&mut adapter);
        append_steps(
            &temp,
            "parent",
            &tool_steps("invoke_subagent", &start, &started_output("child")),
        );
        append_steps(&temp, "parent", &[message_step("child", "Bye")]);
        assert_eq!(
            poll_and_restore(&mut adapter, &reader),
            ["child started", "child completed: Bye"],
            "{case}"
        );
        feed_live_tool(
            &mut adapter,
            "parent",
            "send-nested-r2",
            "send_message",
            &more_nested,
            "Sent.",
        );
        let _ = drain_events(&mut adapter);
        append_steps(&temp, "child", &[message_step("parent", "Go")]);
        append_steps(
            &temp,
            "child",
            &tool_steps("invoke_subagent", &start, &started_output("nested")),
        );
        append_steps(&temp, "nested", &[message_step("child", "Go")]);
        append_steps(&temp, "child", &[message_step("nested", "R1")]);
        match timing {
            UnreadStartTiming::SamePollUnflushed => {
                append_steps(&temp, "child", &[idle_report_step("nested", "R2")]);
                assert_eq!(
                    poll_and_restore(&mut adapter, &reader),
                    [
                        "nested started",
                        "nested completed: R1",
                        "nested completed: R2",
                    ],
                    "{case}"
                );
                append_steps(&temp, "parent", &send_nested);
                assert_eq!(poll_and_restore(&mut adapter, &reader), [""; 0], "{case}");
            }
            UnreadStartTiming::SplitPollUnflushed => {
                assert_eq!(
                    poll_and_restore(&mut adapter, &reader),
                    ["nested started", "nested completed: R1"],
                    "{case}"
                );
                append_steps(&temp, "child", &[idle_report_step("nested", "R2")]);
                assert_eq!(
                    poll_and_restore(&mut adapter, &reader),
                    ["nested completed: R2"],
                    "{case}"
                );
                append_steps(&temp, "parent", &send_nested);
                assert_eq!(poll_and_restore(&mut adapter, &reader), [""; 0], "{case}");
            }
            UnreadStartTiming::SplitPollFlushed => {
                append_steps(&temp, "parent", &send_nested);
                assert_eq!(
                    poll_and_restore(&mut adapter, &reader),
                    ["nested started", "nested completed: R1"],
                    "{case}"
                );
                append_steps(&temp, "child", &[idle_report_step("nested", "R2")]);
                assert_eq!(
                    poll_and_restore(&mut adapter, &reader),
                    ["nested completed: R2"],
                    "{case}"
                );
            }
        }
        let stopped = LiveStop::KillAll.feed(&mut adapter, "stop");
        assert_eq!(
            child_lifecycle_events(&stopped),
            ["child stopped"],
            "{case}"
        );
        append_steps(&temp, "parent", &LiveStop::KillAll.steps());
        assert_eq!(poll_and_restore(&mut adapter, &reader), [""; 0], "{case}");
        assert_nothing_runs(&mut adapter, &reader, &temp, &case);
    }
}

#[test]
fn popped_interrupt_with_queued_prompt_still_stops_flushed_nested_and_blocks_resurrection() {
    let start = json!({ "Role": "W", "Prompt": "Go" });

    // Case 1 (R1-5, 2-level): Idle `child` stopped by live `Interrupt` (popped in Poll 2), then
    // user queues live `Prompt 2` before Poll 3 flushes `child`'s pre-interrupt `Start(nested)`.
    // Poll 3 must stop `nested` rather than leaking it into `running_nested`.
    let temp = home::Home::empty();
    let reader = temp.reader();
    let (mut adapter, _) = open_session("1.6.4", None, "parent");
    feed_live_tool(
        &mut adapter,
        "parent",
        "c-child",
        "invoke_subagent",
        &start,
        "",
    );
    let _ = drain_events(&mut adapter);
    append_steps(
        &temp,
        "parent",
        &tool_steps("invoke_subagent", &start, &started_output("child")),
    );
    append_steps(&temp, "parent", &[message_step("child", "Bye")]);
    assert_eq!(
        poll_and_restore(&mut adapter, &reader),
        ["child started", "child completed: Bye"]
    );
    assert_eq!(LiveStop::Interrupt.feed(&mut adapter, "stop-1"), [""; 0]);
    assert_eq!(poll_and_restore(&mut adapter, &reader), [""; 0]);
    send_prompt(&mut adapter, "p2", "Go on");
    let _ = drain_events(&mut adapter);
    append_steps(&temp, "child", &[message_step("parent", "Go")]);
    append_steps(
        &temp,
        "child",
        &tool_steps("invoke_subagent", &start, &started_output("nested")),
    );
    append_steps(&temp, "nested", &[message_step("child", "Go")]);
    assert_eq!(
        poll_and_restore(&mut adapter, &reader),
        ["nested started", "nested stopped"]
    );
    append_steps(&temp, "parent", &LiveStop::Interrupt.steps());
    assert_eq!(poll_and_restore(&mut adapter, &reader), [""; 0]);
    assert_nothing_runs(
        &mut adapter,
        &reader,
        &temp,
        "popped interrupt + queued Prompt 2 stops flushed Start(nested)",
    );

    // Case 2 (R1-5, 3-level): Idle `nested` stopped by live `Interrupt` (popped in Poll 2), then
    // user queues live `Prompt 2` before Poll 3 flushes `nested`'s pre-interrupt `Start(deep)`
    // (with or without `Done`). `nested` must never be resurrected into `running_nested`.
    for deep_answered in [false, true] {
        let case = format!("popped_interrupt_3level deep_answered={deep_answered}");
        let temp = home::Home::empty();
        let reader = temp.reader();
        let (mut adapter, _) = open_session("1.6.4", None, "parent");
        feed_live_tool(
            &mut adapter,
            "parent",
            "c-child",
            "invoke_subagent",
            &start,
            "",
        );
        let _ = drain_events(&mut adapter);
        append_steps(
            &temp,
            "parent",
            &tool_steps("invoke_subagent", &start, &started_output("child")),
        );
        append_steps(&temp, "child", &[message_step("parent", "Go")]);
        append_steps(
            &temp,
            "child",
            &tool_steps("invoke_subagent", &start, &started_output("nested")),
        );
        append_steps(&temp, "child", &[message_step("nested", "Nested 1")]);
        append_steps(&temp, "parent", &[message_step("child", "Child 1")]);
        assert_eq!(
            poll_and_restore(&mut adapter, &reader),
            [
                "child started",
                "nested started",
                "nested completed: Nested 1",
                "child completed: Child 1",
            ],
            "{case}"
        );
        assert_eq!(
            LiveStop::Interrupt.feed(&mut adapter, "stop-1"),
            [""; 0],
            "{case}"
        );
        assert_eq!(poll_and_restore(&mut adapter, &reader), [""; 0], "{case}");
        send_prompt(&mut adapter, "p2", "Go on");
        let _ = drain_events(&mut adapter);
        append_steps(&temp, "nested", &[message_step("child", "Go")]);
        append_steps(
            &temp,
            "nested",
            &tool_steps("invoke_subagent", &start, &started_output("deep")),
        );
        append_steps(&temp, "deep", &[message_step("nested", "Go")]);
        if deep_answered {
            append_steps(&temp, "nested", &[message_step("deep", "Deep 1")]);
            assert_eq!(
                poll_and_restore(&mut adapter, &reader),
                ["deep started", "deep completed: Deep 1"],
                "{case}"
            );
        } else {
            assert_eq!(
                poll_and_restore(&mut adapter, &reader),
                ["deep started", "deep stopped"],
                "{case}"
            );
        }
        append_steps(&temp, "parent", &LiveStop::Interrupt.steps());
        assert_eq!(poll_and_restore(&mut adapter, &reader), [""; 0], "{case}");
        assert_nothing_runs(&mut adapter, &reader, &temp, &case);
    }

    // Case 3 (R1-5 sibling isolation): Under popped `Interrupt` + queued `Prompt 2` + post-prompt
    // `send_message(child_b)`, unrelated idle-stopped `child_a` remains stopped so its flushed
    // pre-interrupt `Start(nested_a)` still stops cleanly.
    let more_b = json!({ "Recipient": "child_b", "Message": "Turn 2" });
    let temp = home::Home::empty();
    let reader = temp.reader();
    let (mut adapter, _) = open_session("1.6.4", None, "parent");
    feed_live_tool(&mut adapter, "parent", "c-a", "invoke_subagent", &start, "");
    feed_live_tool(&mut adapter, "parent", "c-b", "invoke_subagent", &start, "");
    let _ = drain_events(&mut adapter);
    append_steps(
        &temp,
        "parent",
        &tool_steps("invoke_subagent", &start, &started_output("child_a")),
    );
    append_steps(
        &temp,
        "parent",
        &tool_steps("invoke_subagent", &start, &started_output("child_b")),
    );
    append_steps(
        &temp,
        "parent",
        &[
            message_step("child_a", "A bye"),
            message_step("child_b", "B bye"),
        ],
    );
    assert_eq!(
        poll_and_restore(&mut adapter, &reader),
        [
            "child_a started",
            "child_b started",
            "child_a completed: A bye",
            "child_b completed: B bye",
        ]
    );
    assert_eq!(LiveStop::Interrupt.feed(&mut adapter, "stop-1"), [""; 0]);
    assert_eq!(poll_and_restore(&mut adapter, &reader), [""; 0]);
    send_prompt(&mut adapter, "p2", "Go on");
    let _ = drain_events(&mut adapter);
    feed_live_tool(
        &mut adapter,
        "parent",
        "send-b",
        "send_message",
        &more_b,
        "Sent.",
    );
    let _ = drain_events(&mut adapter);
    append_steps(&temp, "child_a", &[message_step("parent", "Go")]);
    append_steps(
        &temp,
        "child_a",
        &tool_steps("invoke_subagent", &start, &started_output("nested_a")),
    );
    append_steps(&temp, "nested_a", &[message_step("child_a", "Go")]);
    assert_eq!(
        poll_and_restore(&mut adapter, &reader),
        ["nested_a started", "nested_a stopped"]
    );
    append_steps(&temp, "parent", &LiveStop::Interrupt.steps());
    append_steps(
        &temp,
        "parent",
        &tool_steps("send_message", &more_b, "Sent."),
    );
    assert_eq!(poll_and_restore(&mut adapter, &reader), [""; 0]);
    assert_eq!(
        LiveStop::KillAll.feed(&mut adapter, "final"),
        ["child_b stopped"]
    );
    append_steps(&temp, "parent", &LiveStop::KillAll.steps());
    assert_eq!(poll_and_restore(&mut adapter, &reader), [""; 0]);
    assert_nothing_runs(
        &mut adapter,
        &reader,
        &temp,
        "post-prompt send to child_b does not unstop child_a",
    );
}

#[test]
fn woken_idle_direct_subagent_stopped_under_popped_interrupt_keeps_pre_interrupt_run2_answer() {
    for run2_idle_report in [false, true] {
        for with_preceding_prompt in [false, true] {
            let case = format!(
                "run2_idle_report={run2_idle_report}, with_preceding_prompt={with_preceding_prompt}"
            );
            let temp = home::Home::empty();
            let (mut adapter, reader) = session_with_nested(&temp, true);
            append_steps(&temp, "parent", &[message_step("child", "Answer 1")]);
            assert_eq!(
                poll_and_restore(&mut adapter, &reader),
                ["child completed: Answer 1"],
                "{case}"
            );
            if with_preceding_prompt {
                let p2 = send_prompt(&mut adapter, "p2", "Turn 2");
                let _ = drain_events(&mut adapter);
                assert_eq!(
                    interrupt_prompts(&mut adapter, &[p2]),
                    ["nested stopped"],
                    "{case}"
                );
            } else {
                assert_eq!(
                    LiveStop::Interrupt.feed(&mut adapter, "stop-1"),
                    ["nested stopped"],
                    "{case}"
                );
            }
            // Poll 2: `reach_interrupts()` pops live `Interrupt` into `popped_interrupts` with
            // `stopped_while_idle = {child}`; `child` flushes `nested`'s `"Answer 2"` while
            // `parent` has not yet flushed Run 2 `"Answer 3"` or the stop notice.
            append_steps(&temp, "child", &[message_step("nested", "Answer 2")]);
            assert_eq!(
                poll_and_restore(&mut adapter, &reader),
                ["nested completed: Answer 2", "child stopped"],
                "{case}"
            );
            // Poll 3: `parent` flushes pre-interrupt Run 2 `"Answer 3"` ahead of the next prompt
            // + `STOPPED_NOTICE`.
            if with_preceding_prompt {
                append_steps(
                    &temp,
                    "parent",
                    &[json!({ "type": "USER_INPUT", "status": "DONE", "content": "Turn 2" })],
                );
            }
            let run2 = if run2_idle_report {
                idle_report_step("child", "Answer 3")
            } else {
                message_step("child", "Answer 3")
            };
            append_steps(&temp, "parent", &[run2]);
            assert_eq!(
                poll_and_restore(&mut adapter, &reader),
                ["child completed: Answer 3"],
                "{case}"
            );
            // Poll 4: `parent` flushes the post-interrupt prompt + `STOPPED_NOTICE`.
            append_steps(&temp, "parent", &LiveStop::Interrupt.steps());
            assert_eq!(poll_and_restore(&mut adapter, &reader), [""; 0], "{case}");
            assert_nothing_runs(&mut adapter, &reader, &temp, &case);
        }
    }
}

#[test]
fn split_poll_trailing_stop_notice_does_not_steal_later_live_interrupt() {
    let more_child = json!({ "Recipient": "child", "Message": "Turn 2" });
    let temp = home::Home::empty();
    let (mut adapter, reader) = session_with_nested(&temp, true);

    // Turn 1 live Interrupt + live Prompt 2; Poll 2 reads only `USER_INPUT("Prompt 2")` before
    // `STOPPED_NOTICE` is written.
    assert_eq!(
        LiveStop::Interrupt.feed(&mut adapter, "stop-1"),
        ["nested stopped", "child stopped"]
    );
    let p2 = send_prompt(&mut adapter, "p2", "Prompt 2");
    let _ = drain_events(&mut adapter);
    append_steps(
        &temp,
        "parent",
        &[json!({ "type": "USER_INPUT", "status": "DONE", "content": "Prompt 2" })],
    );
    assert_eq!(poll_and_restore(&mut adapter, &reader), [""; 0]);

    // Turn 2 left-out `send_message("child")` followed by Turn 2 live `Interrupt`.
    feed_live_text(&mut adapter, "parent", 20);
    assert_eq!(interrupt_prompts(&mut adapter, &[p2]), [""; 0]);

    // Poll 3 reads Turn 1's trailing `STOPPED_NOTICE` and Turn 2's left-out `send_message`.
    // The trailing `STOPPED_NOTICE` belongs to the already-read `Prompt 2` and must not steal
    // Turn 2's unread live `Interrupt`.
    append_steps(
        &temp,
        "parent",
        &[json!({ "type": "SYSTEM_MESSAGE", "status": "DONE", "content": STOPPED_NOTICE })],
    );
    append_steps(
        &temp,
        "parent",
        &tool_steps("send_message", &more_child, "Sent."),
    );
    assert_eq!(poll_and_restore(&mut adapter, &reader), ["child stopped"]);

    // Turn 3 prompt + interrupt must not spuriously stop `child` again.
    let p3 = send_prompt(&mut adapter, "p3", "Prompt 3");
    let _ = drain_events(&mut adapter);
    assert_eq!(interrupt_prompts(&mut adapter, &[p3]), [""; 0]);
    append_steps(
        &temp,
        "parent",
        &[
            json!({ "type": "USER_INPUT", "status": "DONE", "content": "Prompt 3" }),
            json!({ "type": "SYSTEM_MESSAGE", "status": "DONE", "content": STOPPED_NOTICE }),
        ],
    );
    assert_eq!(poll_and_restore(&mut adapter, &reader), [""; 0]);
    assert_nothing_runs(
        &mut adapter,
        &reader,
        &temp,
        "split-poll trailing stop notice does not steal later live interrupt",
    );
}

#[test]
fn cut_off_post_prompt_nested_send_does_not_unstop_idle_ancestor_for_unrelated_child_events() {
    let start = json!({ "Role": "W", "Prompt": "Go" });
    let more_nested = json!({ "Recipient": "nested", "Message": "Cut off" });
    let send_nested = tool_steps("send_message", &more_nested, "Sent.");

    // Case 1 (Repro 1A & 1C): Under popped `Interrupt` + `Prompt 2` + cut-off live
    // `send_message(nested)` (and optionally a trailing `KillAll`), `child` stays stopped in
    // `stopped_in_poll`, so flushing pre-interrupt `Start(nested_b)` emits `nested_b stopped`
    // and never leaks `nested_b` into `running_nested`.
    for trailing_kill_all in [false, true] {
        let case = format!("cut_off_send_start_nested_b trailing_kill_all={trailing_kill_all}");
        let temp = home::Home::empty();
        let (mut adapter, reader) = session_with_nested(&temp, false);
        append_steps(&temp, "parent", &[message_step("child", "Bye")]);
        assert_eq!(
            poll_and_restore(&mut adapter, &reader),
            ["child completed: Bye"],
            "{case}"
        );
        assert_eq!(
            LiveStop::Interrupt.feed(&mut adapter, "stop-1"),
            [""; 0],
            "{case}"
        );
        assert_eq!(poll_and_restore(&mut adapter, &reader), [""; 0], "{case}");
        send_prompt(&mut adapter, "p2", "Go on");
        let _ = drain_events(&mut adapter);
        feed_live_tool(
            &mut adapter,
            "parent",
            "send-nested-t2",
            "send_message",
            &more_nested,
            "Sent.",
        );
        let _ = drain_events(&mut adapter);
        if trailing_kill_all {
            assert_eq!(
                LiveStop::KillAll.feed(&mut adapter, "stop-2"),
                [""; 0],
                "{case}"
            );
        }
        append_steps(
            &temp,
            "child",
            &tool_steps("invoke_subagent", &start, &started_output("nested_b")),
        );
        append_steps(&temp, "nested_b", &[message_step("child", "Go")]);
        assert_eq!(
            poll_and_restore(&mut adapter, &reader),
            ["nested_b started", "nested_b stopped"],
            "{case}"
        );
        append_steps(&temp, "parent", &LiveStop::Interrupt.steps());
        append_steps(&temp, "parent", &send_nested);
        if trailing_kill_all {
            append_steps(&temp, "parent", &LiveStop::KillAll.steps());
        }
        assert_eq!(poll_and_restore(&mut adapter, &reader), [""; 0], "{case}");
        assert_nothing_runs(&mut adapter, &reader, &temp, &case);
    }

    // Case 2 (Repro 1B): Under popped `Interrupt` + `Prompt 2` + cut-off live
    // `send_message(nested)`, an already-known running `nested_b`'s pre-interrupt `"Done b"`
    // still finds `child` in `stopped_while_idle` and emits `child stopped`.
    let temp = home::Home::empty();
    let (mut adapter, reader) = session_with_nested(&temp, false);
    append_steps(
        &temp,
        "child",
        &tool_steps("invoke_subagent", &start, &started_output("nested_b")),
    );
    append_steps(&temp, "nested_b", &[message_step("child", "Go")]);
    append_steps(&temp, "parent", &[message_step("child", "Bye")]);
    assert_eq!(
        poll_and_restore(&mut adapter, &reader),
        ["nested_b started", "child completed: Bye"]
    );
    assert_eq!(
        LiveStop::Interrupt.feed(&mut adapter, "stop-1"),
        ["nested_b stopped"]
    );
    assert_eq!(poll_and_restore(&mut adapter, &reader), [""; 0]);
    send_prompt(&mut adapter, "p2", "Go on");
    let _ = drain_events(&mut adapter);
    feed_live_tool(
        &mut adapter,
        "parent",
        "send-nested-t2",
        "send_message",
        &more_nested,
        "Sent.",
    );
    let _ = drain_events(&mut adapter);
    append_steps(&temp, "child", &[message_step("nested_b", "Done b")]);
    assert_eq!(
        poll_and_restore(&mut adapter, &reader),
        ["nested_b completed: Done b", "child stopped"]
    );
    append_steps(&temp, "parent", &LiveStop::Interrupt.steps());
    append_steps(&temp, "parent", &send_nested);
    assert_eq!(poll_and_restore(&mut adapter, &reader), [""; 0]);
    assert_nothing_runs(
        &mut adapter,
        &reader,
        &temp,
        "cut-off post-prompt send keeps child in stopped_while_idle for nested_b wake",
    );
}

#[test]
fn split_poll_transcript_only_stop_notice_stops_turn1_without_stealing_turn2_interrupt() {
    let more_child = json!({ "Recipient": "child", "Message": "Turn 2" });

    // Case 1: Split-poll transcript-only interrupt (`USER_INPUT("Prompt 2")` in Poll 1,
    // `STOPPED_NOTICE` in Poll 2) still stops running and woken Turn 1 Subagents.
    for woken_child in [false, true] {
        let case = format!("split_poll_transcript_only woken_child={woken_child}");
        let temp = home::Home::empty();
        let (mut adapter, reader) = session_with_nested(&temp, true);
        if woken_child {
            append_steps(&temp, "parent", &[message_step("child", "Bye")]);
            assert_eq!(
                poll_and_restore(&mut adapter, &reader),
                ["child completed: Bye"],
                "{case}"
            );
            append_steps(&temp, "child", &[message_step("nested", "Done")]);
            assert_eq!(
                poll_and_restore(&mut adapter, &reader),
                ["nested completed: Done"],
                "{case}"
            );
        }
        send_prompt(&mut adapter, "p2", "Prompt 2");
        let _ = drain_events(&mut adapter);
        append_steps(
            &temp,
            "parent",
            &[json!({ "type": "USER_INPUT", "status": "DONE", "content": "Prompt 2" })],
        );
        assert_eq!(poll_and_restore(&mut adapter, &reader), [""; 0], "{case}");
        append_steps(
            &temp,
            "parent",
            &[json!({ "type": "SYSTEM_MESSAGE", "status": "DONE", "content": STOPPED_NOTICE })],
        );
        let expected = if woken_child {
            vec!["child stopped"]
        } else {
            vec!["nested stopped", "child stopped"]
        };
        assert_eq!(poll_and_restore(&mut adapter, &reader), expected, "{case}");
        assert_nothing_runs(&mut adapter, &reader, &temp, &case);
    }

    // Case 2a: Split-poll transcript-only Turn 1 interrupt on woken `child` followed by Turn 2
    // live `send_message("child")` and Turn 2 live `Interrupt`: Turn 1's trailing `STOPPED_NOTICE`
    // emits Turn 1's `child stopped` without stealing Turn 2's live `Interrupt`.
    let temp = home::Home::empty();
    let (mut adapter, reader) = session_with_nested(&temp, true);
    append_steps(&temp, "parent", &[message_step("child", "Bye")]);
    assert_eq!(
        poll_and_restore(&mut adapter, &reader),
        ["child completed: Bye"]
    );
    append_steps(&temp, "child", &[message_step("nested", "Done")]);
    assert_eq!(
        poll_and_restore(&mut adapter, &reader),
        ["nested completed: Done"]
    );
    let p2 = send_prompt(&mut adapter, "p2", "Prompt 2");
    let _ = drain_events(&mut adapter);
    append_steps(
        &temp,
        "parent",
        &[json!({ "type": "USER_INPUT", "status": "DONE", "content": "Prompt 2" })],
    );
    assert_eq!(poll_and_restore(&mut adapter, &reader), [""; 0]);
    feed_live_tool(
        &mut adapter,
        "parent",
        "send-child-t2",
        "send_message",
        &more_child,
        "Sent.",
    );
    let _ = drain_events(&mut adapter);
    assert_eq!(interrupt_prompts(&mut adapter, &[p2]), ["child stopped"]);
    append_steps(
        &temp,
        "parent",
        &[json!({ "type": "SYSTEM_MESSAGE", "status": "DONE", "content": STOPPED_NOTICE })],
    );
    assert_eq!(poll_and_restore(&mut adapter, &reader), ["child stopped"]);
    append_steps(
        &temp,
        "parent",
        &tool_steps("send_message", &more_child, "Sent."),
    );
    let p3 = send_prompt(&mut adapter, "p3", "Prompt 3");
    let _ = drain_events(&mut adapter);
    assert_eq!(interrupt_prompts(&mut adapter, &[p3]), [""; 0]);
    append_steps(
        &temp,
        "parent",
        &[
            json!({ "type": "USER_INPUT", "status": "DONE", "content": "Prompt 3" }),
            json!({ "type": "SYSTEM_MESSAGE", "status": "DONE", "content": STOPPED_NOTICE }),
        ],
    );
    assert_eq!(poll_and_restore(&mut adapter, &reader), [""; 0]);
    assert_nothing_runs(
        &mut adapter,
        &reader,
        &temp,
        "split-poll transcript-only notice stops Turn 1 woken child and preserves Turn 2 live interrupt",
    );

    // Case 2b: Split-poll transcript-only Turn 1 interrupt while `child` is idle, followed by
    // Turn 2 left-out `send_message("child")` and Turn 2 live `Interrupt`: Turn 1's trailing
    // `STOPPED_NOTICE` must not steal Turn 2's live `Interrupt`, so Turn 2 emits `child stopped`.
    let temp = home::Home::empty();
    let (mut adapter, reader) = session_with_nested(&temp, false);
    append_steps(&temp, "parent", &[message_step("child", "Bye")]);
    assert_eq!(
        poll_and_restore(&mut adapter, &reader),
        ["child completed: Bye"]
    );
    let p2 = send_prompt(&mut adapter, "p2", "Prompt 2");
    let _ = drain_events(&mut adapter);
    append_steps(
        &temp,
        "parent",
        &[json!({ "type": "USER_INPUT", "status": "DONE", "content": "Prompt 2" })],
    );
    assert_eq!(poll_and_restore(&mut adapter, &reader), [""; 0]);
    feed_live_text(&mut adapter, "parent", 20);
    assert_eq!(interrupt_prompts(&mut adapter, &[p2]), [""; 0]);
    append_steps(
        &temp,
        "parent",
        &[json!({ "type": "SYSTEM_MESSAGE", "status": "DONE", "content": STOPPED_NOTICE })],
    );
    append_steps(
        &temp,
        "parent",
        &tool_steps("send_message", &more_child, "Sent."),
    );
    assert_eq!(poll_and_restore(&mut adapter, &reader), ["child stopped"]);
    let p3 = send_prompt(&mut adapter, "p3", "Prompt 3");
    let _ = drain_events(&mut adapter);
    assert_eq!(interrupt_prompts(&mut adapter, &[p3]), [""; 0]);
    append_steps(
        &temp,
        "parent",
        &[
            json!({ "type": "USER_INPUT", "status": "DONE", "content": "Prompt 3" }),
            json!({ "type": "SYSTEM_MESSAGE", "status": "DONE", "content": STOPPED_NOTICE }),
        ],
    );
    assert_eq!(poll_and_restore(&mut adapter, &reader), [""; 0]);
    assert_nothing_runs(
        &mut adapter,
        &reader,
        &temp,
        "split-poll transcript-only notice on idle child preserves Turn 2 live interrupt",
    );
}

#[test]
fn post_clear_nested_woken_before_unread_live_kill_all_emits_nested_stopped() {
    let start = json!({ "Role": "W", "Prompt": "Go" });
    let more_child = json!({ "Recipient": "child", "Message": "Turn 2" });
    let more_nested = json!({ "Recipient": "nested", "Message": "Turn 2 nested" });
    let more_deep = json!({ "Recipient": "deep", "Message": "Turn 2 deep" });
    let send_child = tool_steps("send_message", &more_child, "Sent.");
    let send_nested = tool_steps("send_message", &more_nested, "Sent.");
    let send_deep = tool_steps("send_message", &more_deep, "Sent.");

    for child_idle_at_kill in [false, true] {
        for nested_answers_after_wake in [false, true] {
            let case = format!(
                "child_idle={child_idle_at_kill}, nested_answers={nested_answers_after_wake}"
            );
            let temp = home::Home::empty();
            let (mut adapter, reader) = session_with_deep(&temp, false);
            // Also start a second child `deep_b` under `nested` in Turn 2 to verify a second
            // post-clear answer does not emit a duplicate `nested stopped`.
            append_steps(&temp, "child", &[message_step("nested", "Nested 1")]);
            append_steps(&temp, "parent", &[message_step("child", "Child 1")]);
            assert_eq!(
                poll_and_restore(&mut adapter, &reader),
                ["nested completed: Nested 1", "child completed: Child 1"],
                "{case}"
            );
            assert_eq!(
                LiveStop::Interrupt.feed(&mut adapter, "stop-1"),
                [""; 0],
                "{case}"
            );
            assert_eq!(poll_and_restore(&mut adapter, &reader), [""; 0], "{case}");
            send_prompt(&mut adapter, "p2", "Go on");
            let _ = drain_events(&mut adapter);
            feed_live_tool(
                &mut adapter,
                "parent",
                "send-child-t2",
                "send_message",
                &more_child,
                "Sent.",
            );
            let _ = drain_events(&mut adapter);
            // Poll 3: `child` resumes `nested` (attaching `cleared_cut_off_nested` to
            // `Send(child)` in `unread_live`), `nested` completes `"Nested 2"`, and `nested`
            // resumes `deep` and starts `deep_b` (both running).
            append_steps(&temp, "child", &send_nested);
            append_steps(&temp, "child", &[message_step("nested", "Nested 2")]);
            append_steps(&temp, "nested", &send_deep);
            append_steps(
                &temp,
                "nested",
                &tool_steps("invoke_subagent", &start, &started_output("deep_b")),
            );
            append_steps(&temp, "deep_b", &[message_step("nested", "Go")]);
            assert_eq!(
                poll_and_restore(&mut adapter, &reader),
                ["deep_b started", "nested completed: Nested 2"],
                "{case}"
            );
            if child_idle_at_kill {
                append_steps(&temp, "parent", &LiveStop::Interrupt.steps());
                append_steps(&temp, "parent", &send_child);
                append_steps(&temp, "parent", &[message_step("child", "Child 2")]);
                // Keep `parent` unflushed before `KillAll`? No, if `parent` flushed `send_child`
                // then `cleared_cut_off_nested` is already consumed. Test the unread `Send(child)`
                // variant by leaving `parent` unflushed and only testing `child_idle == false`
                // with unread `Send(child)` vs `child` completing in `parent` after `KillAll`.
                assert_eq!(
                    poll_and_restore(&mut adapter, &reader),
                    ["child completed: Child 2"],
                    "{case}"
                );
                assert_eq!(
                    LiveStop::KillAll.feed(&mut adapter, "stop-2"),
                    ["deep stopped", "deep_b stopped"],
                    "{case}"
                );
            } else {
                assert_eq!(
                    LiveStop::KillAll.feed(&mut adapter, "stop-2"),
                    ["deep stopped", "deep_b stopped", "child stopped"],
                    "{case}"
                );
            }
            // Poll 4: `nested` flushes `deep`'s `"Deep 2"` while `Send(child) + KillAll` (or
            // `KillAll`) is still unread in `parent`.
            append_steps(&temp, "nested", &[message_step("deep", "Deep 2")]);
            let expected_poll4 = if child_idle_at_kill {
                // `Send(child)` was already reached above, so `pending_live_stop` handles
                // `nested` via `transcript_running` and emits `nested stopped` when `KillAll`
                // flushes in Poll 5.
                vec!["deep completed: Deep 2"]
            } else {
                vec!["deep completed: Deep 2", "nested stopped"]
            };
            assert_eq!(
                poll_and_restore(&mut adapter, &reader),
                expected_poll4,
                "{case}"
            );
            // Poll 5: `parent` flushes Turn 2 steps (`KillAll`), and optionally `child` flushes
            // `nested`'s pre-stop Run 3 `idle_report_step("nested", "Nested 3")`.
            if !child_idle_at_kill {
                append_steps(&temp, "parent", &LiveStop::Interrupt.steps());
                append_steps(&temp, "parent", &send_child);
            }
            append_steps(&temp, "parent", &LiveStop::KillAll.steps());
            if nested_answers_after_wake {
                append_steps(&temp, "child", &[idle_report_step("nested", "Nested 3")]);
                let expected_poll5 = if child_idle_at_kill {
                    // `child` was idle when `KillAll` ran, so `Nested 3` wakes `child` into
                    // `child stopped` too.
                    vec!["nested completed: Nested 3", "child stopped"]
                } else {
                    vec!["nested completed: Nested 3"]
                };
                assert_eq!(
                    poll_and_restore(&mut adapter, &reader),
                    expected_poll5,
                    "{case}"
                );
            } else if child_idle_at_kill {
                assert_eq!(
                    poll_and_restore(&mut adapter, &reader),
                    ["nested stopped"],
                    "{case}"
                );
            } else {
                assert_eq!(poll_and_restore(&mut adapter, &reader), [""; 0], "{case}");
            }
            // Poll 6: `deep_b`'s `"Deep B"` arrives after `KillAll` flushed — must NOT emit a
            // duplicate `nested stopped` when `nested` already stayed stopped!
            append_steps(&temp, "nested", &[message_step("deep_b", "Deep B")]);
            let expected_poll6 = if nested_answers_after_wake {
                // `Nested 3` replaced `nested stopped` (and left `nested` in `stopped_while_idle`),
                // so a second waking report `Deep B` emits `nested stopped` once.
                vec!["deep_b completed: Deep B", "nested stopped"]
            } else {
                vec!["deep_b completed: Deep B"]
            };
            assert_eq!(
                poll_and_restore(&mut adapter, &reader),
                expected_poll6,
                "{case}"
            );
            assert_nothing_runs(&mut adapter, &reader, &temp, &case);
        }
    }
}

/// Sets up a Turn 2 post-clear session: Turn 1 `session_with_deep` + idle `nested`/`child` ->
/// live `Interrupt` popped -> Turn 2 `Prompt 2` + live `send_message(child)` (unread in `parent`)
/// -> Poll 3 reads `child` resuming `nested` (and optionally completing `Nested 2`) and `nested`
/// resuming `deep`, attaching `cleared_cut_off_nested = {nested, deep}` to `Send(child)`.
fn post_clear_deep_session(
    temp: &home::Home,
    complete_nested_in_poll3: bool,
) -> (AgyAdapter, AgyReader, [Value; 2]) {
    let more_child = json!({ "Recipient": "child", "Message": "Turn 2" });
    let more_nested = json!({ "Recipient": "nested", "Message": "Turn 2 nested" });
    let more_deep = json!({ "Recipient": "deep", "Message": "Turn 2 deep" });
    let send_child = tool_steps("send_message", &more_child, "Sent.");
    let send_nested = tool_steps("send_message", &more_nested, "Sent.");
    let send_deep = tool_steps("send_message", &more_deep, "Sent.");

    let (mut adapter, reader) = session_with_deep(temp, false);
    append_steps(temp, "child", &[message_step("nested", "Nested 1")]);
    append_steps(temp, "parent", &[message_step("child", "Child 1")]);
    assert_eq!(
        poll_and_restore(&mut adapter, &reader),
        ["nested completed: Nested 1", "child completed: Child 1"]
    );
    assert_eq!(LiveStop::Interrupt.feed(&mut adapter, "stop-1"), [""; 0]);
    assert_eq!(poll_and_restore(&mut adapter, &reader), [""; 0]);
    send_prompt(&mut adapter, "p2", "Go on");
    let _ = drain_events(&mut adapter);
    feed_live_tool(
        &mut adapter,
        "parent",
        "send-child-t2",
        "send_message",
        &more_child,
        "Sent.",
    );
    let _ = drain_events(&mut adapter);
    append_steps(temp, "child", &send_nested);
    if complete_nested_in_poll3 {
        append_steps(temp, "child", &[message_step("nested", "Nested 2")]);
    }
    append_steps(temp, "nested", &send_deep);
    let expected_poll3: Vec<&str> = if complete_nested_in_poll3 {
        vec!["nested completed: Nested 2"]
    } else {
        vec![]
    };
    assert_eq!(poll_and_restore(&mut adapter, &reader), expected_poll3);
    (adapter, reader, send_child)
}

#[test]
fn nested_negative_balance_prevents_spurious_stopped_on_wakes() {
    // Case 1a (R3-1(1)): Post-clear `Deep 2` wakes `nested`, `nested` finishes `Nested 3`, then
    // live `KillAll` runs. Poll 4 flushes `child: [Nested 3]` ahead of `nested: [Deep 2]` and
    // `parent`. Poll 5 flushes `nested: [Deep 2]` while `Send(child) + KillAll` is still unread —
    // must cancel the `-1` balance rather than clobbering it to `+1` and emitting a spurious
    // `nested stopped`.
    // Case 1b: Same setup, except Poll 5 flushes `parent: [P2, STOPPED_NOTICE, Send(child),
    // KillAll]` BEFORE Poll 6 flushes `nested: [Deep 2]` — `reset_cleared_nested_stop` must
    // preserve the post-clear `-1` balance so Poll 6 still emits no spurious `nested stopped`.
    for parent_before_deep in [false, true] {
        let case = format!("post_clear_negative_balance parent_before_deep={parent_before_deep}");
        let temp = home::Home::empty();
        let (mut adapter, reader, send_child) = post_clear_deep_session(&temp, true);
        assert_eq!(
            LiveStop::KillAll.feed(&mut adapter, "stop-2"),
            ["deep stopped", "child stopped"],
            "{case}"
        );
        append_steps(&temp, "child", &[message_step("nested", "Nested 3")]);
        assert_eq!(
            poll_and_restore(&mut adapter, &reader),
            ["nested completed: Nested 3"],
            "{case}"
        );
        if parent_before_deep {
            append_steps(&temp, "parent", &LiveStop::Interrupt.steps());
            append_steps(&temp, "parent", &send_child);
            append_steps(&temp, "parent", &LiveStop::KillAll.steps());
            assert_eq!(poll_and_restore(&mut adapter, &reader), [""; 0], "{case}");
            append_steps(&temp, "nested", &[message_step("deep", "Deep 2")]);
            assert_eq!(
                poll_and_restore(&mut adapter, &reader),
                ["deep completed: Deep 2"],
                "{case}"
            );
        } else {
            append_steps(&temp, "nested", &[message_step("deep", "Deep 2")]);
            assert_eq!(
                poll_and_restore(&mut adapter, &reader),
                ["deep completed: Deep 2"],
                "{case}"
            );
            append_steps(&temp, "parent", &LiveStop::Interrupt.steps());
            append_steps(&temp, "parent", &send_child);
            append_steps(&temp, "parent", &LiveStop::KillAll.steps());
            assert_eq!(poll_and_restore(&mut adapter, &reader), [""; 0], "{case}");
        }
        assert_nothing_runs(&mut adapter, &reader, &temp, &case);
    }

    // Case 1c (pre-clear Turn 1 sibling): `nested` idle with `deep` running, `Deep 2` wakes
    // `nested`, `nested` finishes `Nested 2`, live `KillAll` runs. Poll 2 reads `child:
    // [Nested 2]` (`balance = -1`), Poll 3 reads `parent: [KillAll]`, Poll 4 reads `nested:
    // [Deep 2]` — must cancel `-1 -> 0` and never emit a spurious `nested stopped`.
    let temp = home::Home::empty();
    let (mut adapter, reader) = session_with_deep(&temp, true);
    append_steps(&temp, "child", &[message_step("nested", "Nested 1")]);
    assert_eq!(
        poll_and_restore(&mut adapter, &reader),
        ["nested completed: Nested 1"]
    );
    assert_eq!(
        LiveStop::KillAll.feed(&mut adapter, "stop-1"),
        ["deep stopped", "child stopped"]
    );
    append_steps(&temp, "child", &[message_step("nested", "Nested 2")]);
    assert_eq!(
        poll_and_restore(&mut adapter, &reader),
        ["nested completed: Nested 2"]
    );
    append_steps(&temp, "parent", &LiveStop::KillAll.steps());
    assert_eq!(poll_and_restore(&mut adapter, &reader), [""; 0]);
    append_steps(&temp, "nested", &[message_step("deep", "Deep 2")]);
    assert_eq!(
        poll_and_restore(&mut adapter, &reader),
        ["deep completed: Deep 2"]
    );
    assert_nothing_runs(
        &mut adapter,
        &reader,
        &temp,
        "pre-clear negative balance cancels wake after KillAll flushes",
    );
}

#[test]
fn waking_stopped_nested_told_by_root_send_preserves_stopped_across_poll_orders() {
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    enum Flush {
        Nested,
        Parent,
        Child,
    }
    let orders = [
        [Flush::Nested, Flush::Parent, Flush::Child],
        [Flush::Nested, Flush::Child, Flush::Parent],
        [Flush::Parent, Flush::Nested, Flush::Child],
        [Flush::Parent, Flush::Child, Flush::Nested],
        [Flush::Child, Flush::Nested, Flush::Parent],
        [Flush::Child, Flush::Parent, Flush::Nested],
    ];
    let more_nested_root = json!({ "Recipient": "nested", "Message": "Run 3 from root" });
    let send_nested_root = tool_steps("send_message", &more_nested_root, "Sent.");

    // Case 2a (R3-1(2a), pre-clear): `nested` idle, `deep` running -> `Deep 2` wakes `nested`
    // -> `Nested 2` finishes -> root sends live `Send(nested)` -> live `KillAll` emits
    // `['deep stopped', 'nested stopped', 'child stopped']`. Across all 6 poll permutations,
    // `nested` must end as `Stopped` (never left at `Completed: Nested 2`).
    for order in orders {
        let case = format!("pre_clear_root_send order={order:?}");
        let temp = home::Home::empty();
        let (mut adapter, reader) = session_with_deep(&temp, true);
        append_steps(&temp, "child", &[message_step("nested", "Nested 1")]);
        assert_eq!(
            poll_and_restore(&mut adapter, &reader),
            ["nested completed: Nested 1"],
            "{case}"
        );
        feed_live_tool(
            &mut adapter,
            "parent",
            "send-nested-r3",
            "send_message",
            &more_nested_root,
            "Sent.",
        );
        let _ = drain_events(&mut adapter);
        assert_eq!(
            LiveStop::KillAll.feed(&mut adapter, "stop-1"),
            ["deep stopped", "nested stopped", "child stopped"],
            "{case}"
        );
        let mut all_events = Vec::new();
        for flush in order {
            match flush {
                Flush::Nested => {
                    append_steps(&temp, "nested", &[message_step("deep", "Deep 2")]);
                }
                Flush::Parent => {
                    append_steps(&temp, "parent", &send_nested_root);
                    append_steps(&temp, "parent", &LiveStop::KillAll.steps());
                }
                Flush::Child => {
                    append_steps(&temp, "child", &[message_step("nested", "Nested 2")]);
                }
            }
            all_events.extend(poll_and_restore(&mut adapter, &reader));
        }
        let nested_events: Vec<&str> = all_events
            .iter()
            .map(String::as_str)
            .filter(|ev| ev.starts_with("nested "))
            .collect();
        assert_eq!(
            nested_events,
            ["nested completed: Nested 2", "nested stopped"],
            "{case}: all={all_events:?}"
        );
        assert_nothing_runs(&mut adapter, &reader, &temp, &case);
    }

    // Sibling of 2a: `parent` flushes `Send(nested)` BEFORE `nested` flushes `Deep 2` and BEFORE
    // `parent` flushes `KillAll` (`nested` is in `transcript_running` from `Send(nested)` when
    // `Deep 2` arrives).
    let temp = home::Home::empty();
    let (mut adapter, reader) = session_with_deep(&temp, true);
    append_steps(&temp, "child", &[message_step("nested", "Nested 1")]);
    assert_eq!(
        poll_and_restore(&mut adapter, &reader),
        ["nested completed: Nested 1"]
    );
    feed_live_tool(
        &mut adapter,
        "parent",
        "send-nested-r3",
        "send_message",
        &more_nested_root,
        "Sent.",
    );
    let _ = drain_events(&mut adapter);
    assert_eq!(
        LiveStop::KillAll.feed(&mut adapter, "stop-1"),
        ["deep stopped", "nested stopped", "child stopped"]
    );
    append_steps(&temp, "parent", &send_nested_root);
    assert_eq!(poll_and_restore(&mut adapter, &reader), [""; 0]);
    append_steps(&temp, "nested", &[message_step("deep", "Deep 2")]);
    assert_eq!(
        poll_and_restore(&mut adapter, &reader),
        ["deep completed: Deep 2"]
    );
    append_steps(&temp, "parent", &LiveStop::KillAll.steps());
    append_steps(&temp, "child", &[message_step("nested", "Nested 2")]);
    assert_eq!(
        poll_and_restore(&mut adapter, &reader),
        ["nested completed: Nested 2", "nested stopped"]
    );
    assert_nothing_runs(
        &mut adapter,
        &reader,
        &temp,
        "split parent Send(nested) before Deep 2 and KillAll",
    );

    // Case 2b (R3-1(2b), post-clear): Same Turn 2 `Send(child)` setup followed by `Deep 2` ->
    // `Nested 3` -> live root `Send(nested)` -> live `KillAll` (`['deep stopped',
    // 'nested stopped', 'child stopped']`). Across all 6 poll permutations, `nested` must end as
    // `Stopped`.
    for order in orders {
        let case = format!("post_clear_root_send order={order:?}");
        let temp = home::Home::empty();
        let (mut adapter, reader, send_child) = post_clear_deep_session(&temp, true);
        feed_live_tool(
            &mut adapter,
            "parent",
            "send-nested-r3",
            "send_message",
            &more_nested_root,
            "Sent.",
        );
        let _ = drain_events(&mut adapter);
        assert_eq!(
            LiveStop::KillAll.feed(&mut adapter, "stop-2"),
            ["deep stopped", "nested stopped", "child stopped"],
            "{case}"
        );
        let mut all_events = Vec::new();
        for flush in order {
            match flush {
                Flush::Nested => {
                    append_steps(&temp, "nested", &[message_step("deep", "Deep 2")]);
                }
                Flush::Parent => {
                    append_steps(&temp, "parent", &LiveStop::Interrupt.steps());
                    append_steps(&temp, "parent", &send_child);
                    append_steps(&temp, "parent", &send_nested_root);
                    append_steps(&temp, "parent", &LiveStop::KillAll.steps());
                }
                Flush::Child => {
                    append_steps(&temp, "child", &[message_step("nested", "Nested 3")]);
                }
            }
            all_events.extend(poll_and_restore(&mut adapter, &reader));
        }
        let nested_events: Vec<&str> = all_events
            .iter()
            .map(String::as_str)
            .filter(|ev| ev.starts_with("nested "))
            .collect();
        assert_eq!(
            nested_events,
            ["nested completed: Nested 3", "nested stopped"],
            "{case}: all={all_events:?}"
        );
        assert_nothing_runs(&mut adapter, &reader, &temp, &case);
    }
}

#[test]
fn post_clear_answer_under_unread_live_kill_all_does_not_enter_stopped_while_idle() {
    // R3-1(3): Turn 2 `Send(child)` setup with `nested` still in `running_nested` at live
    // `KillAll` (`Nested 2` -> `Deep 2` -> `Nested 3` -> live root `Send(nested)` -> `KillAll`).
    // Poll 4 reads `child: [Nested 2]` (`balance: 1 -> 0`) while post-clear `KillAll` is still
    // unread — must NOT insert `nested` into `stopped_while_idle`, so Poll 5 (`Deep 2`) bumps
    // `balance: 0 -> 1` and Poll 7 (`Nested 3`) still emits `nested stopped` for Run 3.
    let more_nested_root = json!({ "Recipient": "nested", "Message": "Run 3 from root" });
    let send_nested_root = tool_steps("send_message", &more_nested_root, "Sent.");

    let temp = home::Home::empty();
    let (mut adapter, reader, send_child) = post_clear_deep_session(&temp, false);
    feed_live_tool(
        &mut adapter,
        "parent",
        "send-nested-r3",
        "send_message",
        &more_nested_root,
        "Sent.",
    );
    let _ = drain_events(&mut adapter);
    assert_eq!(
        LiveStop::KillAll.feed(&mut adapter, "stop-2"),
        ["deep stopped", "nested stopped", "child stopped"]
    );
    // Poll 4: `child: [Nested 2]` (`balance: 1 -> 0`).
    append_steps(&temp, "child", &[message_step("nested", "Nested 2")]);
    assert_eq!(
        poll_and_restore(&mut adapter, &reader),
        ["nested completed: Nested 2"]
    );
    // Poll 5: `nested: [Deep 2]` (post-clear wake bumps `balance: 0 -> 1` and restores `Stopped`).
    append_steps(&temp, "nested", &[message_step("deep", "Deep 2")]);
    assert_eq!(
        poll_and_restore(&mut adapter, &reader),
        ["deep completed: Deep 2", "nested stopped"]
    );
    // Poll 6: `parent: [P2, STOPPED_NOTICE, Send(child), Send(nested), KillAll]`.
    append_steps(&temp, "parent", &LiveStop::Interrupt.steps());
    append_steps(&temp, "parent", &send_child);
    append_steps(&temp, "parent", &send_nested_root);
    append_steps(&temp, "parent", &LiveStop::KillAll.steps());
    assert_eq!(poll_and_restore(&mut adapter, &reader), [""; 0]);
    // Poll 7: `child: [Nested 3]` (`balance: 2 -> 1`, re-emits `nested stopped` for Run 3).
    append_steps(&temp, "child", &[message_step("nested", "Nested 3")]);
    assert_eq!(
        poll_and_restore(&mut adapter, &reader),
        ["nested completed: Nested 3", "nested stopped"]
    );
    assert_nothing_runs(
        &mut adapter,
        &reader,
        &temp,
        "post-clear answer under unread live KillAll preserves Run 3 stop",
    );
}

#[test]
fn post_clear_stopped_nested_runs_survive_reset_cleared_nested_stop() {
    let more_nested_r4 = json!({ "Recipient": "nested", "Message": "Run 4" });
    let send_nested_r4 = tool_steps("send_message", &more_nested_r4, "Sent.");

    // Case 4a (R3-1(4) original order): Turn 2 `Send(child)` setup, `Deep 2` wakes `nested`,
    // `nested` finishes `Nested 3`, `child` sends `Send(nested, "Run 4")`, live `KillAll` stops
    // Run 4. Poll 4 reads `nested: [Deep 2]`, Poll 5 reads `parent: [P2, STOPPED_NOTICE,
    // Send(child), KillAll]` and `child: [Nested 3, Send(nested, "Run 4")]`.
    let temp = home::Home::empty();
    let (mut adapter, reader, send_child) = post_clear_deep_session(&temp, true);
    assert_eq!(
        LiveStop::KillAll.feed(&mut adapter, "stop-2"),
        ["deep stopped", "child stopped"]
    );
    append_steps(&temp, "nested", &[message_step("deep", "Deep 2")]);
    assert_eq!(
        poll_and_restore(&mut adapter, &reader),
        ["deep completed: Deep 2", "nested stopped"]
    );
    append_steps(&temp, "parent", &LiveStop::Interrupt.steps());
    append_steps(&temp, "parent", &send_child);
    append_steps(&temp, "parent", &LiveStop::KillAll.steps());
    append_steps(&temp, "child", &[message_step("nested", "Nested 3")]);
    append_steps(&temp, "child", &send_nested_r4);
    assert_eq!(
        poll_and_restore(&mut adapter, &reader),
        ["nested completed: Nested 3", "nested stopped"]
    );
    assert_nothing_runs(&mut adapter, &reader, &temp, "R3-1(4) original order");

    // Case 4b (R3-1(4) split order B): `child: [Nested 3]` -> `nested: [Deep 2]` ->
    // `child: [Send(nested, "Run 4")]` -> `parent: [P2, STOPPED_NOTICE, Send(child), KillAll]`.
    let temp = home::Home::empty();
    let (mut adapter, reader, send_child) = post_clear_deep_session(&temp, true);
    assert_eq!(
        LiveStop::KillAll.feed(&mut adapter, "stop-2"),
        ["deep stopped", "child stopped"]
    );
    append_steps(&temp, "child", &[message_step("nested", "Nested 3")]);
    assert_eq!(
        poll_and_restore(&mut adapter, &reader),
        ["nested completed: Nested 3"]
    );
    append_steps(&temp, "nested", &[message_step("deep", "Deep 2")]);
    assert_eq!(
        poll_and_restore(&mut adapter, &reader),
        ["deep completed: Deep 2"]
    );
    append_steps(&temp, "child", &send_nested_r4);
    assert_eq!(poll_and_restore(&mut adapter, &reader), ["nested stopped"]);
    append_steps(&temp, "parent", &LiveStop::Interrupt.steps());
    append_steps(&temp, "parent", &send_child);
    append_steps(&temp, "parent", &LiveStop::KillAll.steps());
    assert_eq!(poll_and_restore(&mut adapter, &reader), [""; 0]);
    assert_nothing_runs(&mut adapter, &reader, &temp, "R3-1(4) split order B");

    // Case 4c (R3-1(4) split order C): `child: [Nested 3, Send(nested, "Run 4")]` ->
    // `parent: [P2, STOPPED_NOTICE, Send(child), KillAll]` -> `nested: [Deep 2]`.
    let temp = home::Home::empty();
    let (mut adapter, reader, send_child) = post_clear_deep_session(&temp, true);
    assert_eq!(
        LiveStop::KillAll.feed(&mut adapter, "stop-2"),
        ["deep stopped", "child stopped"]
    );
    append_steps(&temp, "child", &[message_step("nested", "Nested 3")]);
    append_steps(&temp, "child", &send_nested_r4);
    assert_eq!(
        poll_and_restore(&mut adapter, &reader),
        ["nested completed: Nested 3"]
    );
    append_steps(&temp, "parent", &LiveStop::Interrupt.steps());
    append_steps(&temp, "parent", &send_child);
    append_steps(&temp, "parent", &LiveStop::KillAll.steps());
    assert_eq!(poll_and_restore(&mut adapter, &reader), [""; 0]);
    append_steps(&temp, "nested", &[message_step("deep", "Deep 2")]);
    assert_eq!(
        poll_and_restore(&mut adapter, &reader),
        ["deep completed: Deep 2", "nested stopped"]
    );
    assert_nothing_runs(&mut adapter, &reader, &temp, "R3-1(4) split order C");

    // Case 4d (sibling without `deep` wake): `nested` is still in `running_nested` at Turn 2
    // live `KillAll` (`stop_live_subagents` seeds post-clear `balance = 1`), then Poll 4 reads
    // `parent: [P2, STOPPED_NOTICE, Send(child), KillAll]` and `child: [Nested 2, Send(nested,
    // "Run 4")]`.
    let temp = home::Home::empty();
    let (mut adapter, reader, send_child) = post_clear_deep_session(&temp, false);
    assert_eq!(
        LiveStop::KillAll.feed(&mut adapter, "stop-2"),
        ["deep stopped", "nested stopped", "child stopped"]
    );
    append_steps(&temp, "parent", &LiveStop::Interrupt.steps());
    append_steps(&temp, "parent", &send_child);
    append_steps(&temp, "parent", &LiveStop::KillAll.steps());
    append_steps(&temp, "child", &[message_step("nested", "Nested 2")]);
    append_steps(&temp, "child", &send_nested_r4);
    assert_eq!(
        poll_and_restore(&mut adapter, &reader),
        ["nested completed: Nested 2", "nested stopped"]
    );
    assert_nothing_runs(
        &mut adapter,
        &reader,
        &temp,
        "post-clear running_nested balance survives reset_cleared_nested_stop",
    );

    // Case 4e (sibling where `KillAll` did NOT tell Steady about `nested`): Poll 4 reads
    // post-clear `child: [Send(nested, "Run 4")]` ahead of `parent: [Send(child), KillAll]`,
    // then Poll 6 reads `child: [Nested 4, Send(nested, "Run 5")]`.
    let more_nested_r5 = json!({ "Recipient": "nested", "Message": "Run 5" });
    let send_nested_r5 = tool_steps("send_message", &more_nested_r5, "Sent.");
    let temp = home::Home::empty();
    let (mut adapter, reader, send_child) = post_clear_deep_session(&temp, true);
    assert_eq!(
        LiveStop::KillAll.feed(&mut adapter, "stop-2"),
        ["deep stopped", "child stopped"]
    );
    append_steps(&temp, "child", &send_nested_r4);
    assert_eq!(poll_and_restore(&mut adapter, &reader), ["nested stopped"]);
    append_steps(&temp, "parent", &LiveStop::Interrupt.steps());
    append_steps(&temp, "parent", &send_child);
    append_steps(&temp, "parent", &LiveStop::KillAll.steps());
    assert_eq!(poll_and_restore(&mut adapter, &reader), [""; 0]);
    append_steps(&temp, "child", &[message_step("nested", "Nested 4")]);
    append_steps(&temp, "child", &send_nested_r5);
    assert_eq!(
        poll_and_restore(&mut adapter, &reader),
        ["nested completed: Nested 4", "nested stopped"]
    );
    assert_nothing_runs(
        &mut adapter,
        &reader,
        &temp,
        "post-clear untold starter send survives reset_cleared_nested_stop",
    );

    // Case 4f (non-post-clear `stopped_while_idle` sibling): `KillAll` flushes while `nested` is
    // idle (`stopped_while_idle`), Poll 2 reads `nested: [Deep 2]` (must seed `balance = 1` not
    // `0`), Poll 3 reads `child: [Nested 2, Send(nested, "Run 4")]` -> must emit `nested stopped`.
    let temp = home::Home::empty();
    let (mut adapter, reader) = session_with_deep(&temp, true);
    append_steps(&temp, "child", &[message_step("nested", "Nested 1")]);
    assert_eq!(
        poll_and_restore(&mut adapter, &reader),
        ["nested completed: Nested 1"]
    );
    assert_eq!(
        LiveStop::KillAll.feed(&mut adapter, "stop-1"),
        ["deep stopped", "child stopped"]
    );
    append_steps(&temp, "parent", &LiveStop::KillAll.steps());
    assert_eq!(poll_and_restore(&mut adapter, &reader), [""; 0]);
    append_steps(&temp, "nested", &[message_step("deep", "Deep 2")]);
    assert_eq!(
        poll_and_restore(&mut adapter, &reader),
        ["deep completed: Deep 2", "nested stopped"]
    );
    append_steps(&temp, "child", &[message_step("nested", "Nested 2")]);
    append_steps(&temp, "child", &send_nested_r4);
    assert_eq!(
        poll_and_restore(&mut adapter, &reader),
        ["nested completed: Nested 2", "nested stopped"]
    );
    assert_nothing_runs(
        &mut adapter,
        &reader,
        &temp,
        "stopped_while_idle wake seeds balance 1 for later child answer + send",
    );
}

#[test]
fn split_poll_steer_then_stop_notice_consumes_ready_popped_interrupt() {
    let more_child = json!({ "Recipient": "child", "Message": "Turn 2" });
    let temp = home::Home::empty();
    let (mut adapter, reader) = session_with_nested(&temp, true);
    append_steps(&temp, "parent", &[message_step("child", "Bye")]);
    assert_eq!(
        poll_and_restore(&mut adapter, &reader),
        ["child completed: Bye"]
    );
    // Live steer followed by live `Interrupt`: Poll 2 pops `[Prompt("Steer"), Interrupt]` into
    // `popped_interrupts` while `child` is recorded in `stopped_while_idle`.
    let steer = send_prompt(&mut adapter, "steer", "Steer");
    let _ = drain_events(&mut adapter);
    assert_eq!(
        interrupt_prompts(&mut adapter, &[steer]),
        ["nested stopped"]
    );
    assert_eq!(poll_and_restore(&mut adapter, &reader), [""; 0]);

    // Poll 3 reads only `USER_INPUT("Steer")`, draining `popped_interrupts[0].preceding_prompts`
    // while leaving `last_prompt_handled_interrupt = false`.
    append_steps(
        &temp,
        "parent",
        &[json!({ "type": "USER_INPUT", "status": "DONE", "content": "Steer" })],
    );
    assert_eq!(poll_and_restore(&mut adapter, &reader), [""; 0]);

    // Poll 4 reads the trailing `STOPPED_NOTICE` right after `Steer`: must consume the ready
    // `PoppedInterrupt` (not run `apply_transcript_only_interrupt`), so `child` stays eligible
    // for pre-interrupt wake/completion and no stale `PoppedInterrupt` remains for Turn 2.
    append_steps(
        &temp,
        "parent",
        &[json!({ "type": "SYSTEM_MESSAGE", "status": "DONE", "content": STOPPED_NOTICE })],
    );
    assert_eq!(poll_and_restore(&mut adapter, &reader), [""; 0]);

    // Pre-interrupt wake of `child` from `nested` + pre-interrupt Run 2 answer in `parent`.
    append_steps(&temp, "child", &[message_step("nested", "Done")]);
    assert_eq!(
        poll_and_restore(&mut adapter, &reader),
        ["nested completed: Done", "child stopped"]
    );
    append_steps(&temp, "parent", &[message_step("child", "After")]);
    assert_eq!(
        poll_and_restore(&mut adapter, &reader),
        ["child completed: After"]
    );

    // Turn 2 starts with `Prompt 2`, resumes `child` via a left-out `send_message`, and ends
    // with a transcript-only `STOPPED_NOTICE`: must emit `child stopped` (proving Turn 1's
    // `PoppedInterrupt` was consumed in Poll 4 rather than swallowing Turn 2's interrupt).
    send_prompt(&mut adapter, "p2", "Prompt 2");
    let _ = drain_events(&mut adapter);
    feed_live_text(&mut adapter, "parent", 20);
    append_steps(
        &temp,
        "parent",
        &[json!({ "type": "USER_INPUT", "status": "DONE", "content": "Prompt 2" })],
    );
    append_steps(
        &temp,
        "parent",
        &tool_steps("send_message", &more_child, "Sent."),
    );
    assert_eq!(poll_and_restore(&mut adapter, &reader), [""; 0]);
    append_steps(
        &temp,
        "parent",
        &[
            json!({ "type": "USER_INPUT", "status": "DONE", "content": "Prompt 3" }),
            json!({ "type": "SYSTEM_MESSAGE", "status": "DONE", "content": STOPPED_NOTICE }),
        ],
    );
    assert_eq!(poll_and_restore(&mut adapter, &reader), ["child stopped"]);
    assert_nothing_runs(
        &mut adapter,
        &reader,
        &temp,
        "split-poll steer + stop notice consumes ready PoppedInterrupt",
    );
}

#[test]
fn state_blob_persists_stopped_while_idle_post_clear_woken_and_prompt_interrupt_fields() {
    let start = json!({ "Role": "W", "Prompt": "Go" });
    let parent = "00000000-0000-4000-8000-000000000040";
    let child_a = "00000000-0000-4000-8000-000000000041";
    let nested_a = "00000000-0000-4000-8000-000000000042";
    let child_b = "00000000-0000-4000-8000-000000000043";
    let nested_b = "00000000-0000-4000-8000-000000000044";
    let deep_b = "00000000-0000-4000-8000-000000000045";
    let deep_b_stale = "00000000-0000-4000-8000-000000000046";

    let temp = home::Home::empty();
    let reader = temp.reader();
    let (mut adapter, _) = open_session("1.6.4", None, parent);
    feed_live_tool(
        &mut adapter,
        parent,
        "c-invoke-1",
        "invoke_subagent",
        &start,
        "",
    );
    feed_live_tool(
        &mut adapter,
        parent,
        "c-invoke-2",
        "invoke_subagent",
        &start,
        "",
    );
    let _ = drain_events(&mut adapter);

    append_steps(
        &temp,
        parent,
        &tool_steps("invoke_subagent", &start, &started_output(child_a)),
    );
    append_steps(
        &temp,
        parent,
        &tool_steps("invoke_subagent", &start, &started_output(child_b)),
    );
    append_steps(&temp, child_a, &[message_step(parent, "Go")]);
    append_steps(
        &temp,
        child_a,
        &tool_steps("invoke_subagent", &start, &started_output(nested_a)),
    );
    append_steps(&temp, nested_a, &[message_step(child_a, "Go")]);
    append_steps(&temp, child_a, &[message_step(nested_a, "A1")]);
    append_steps(&temp, parent, &[message_step(child_a, "CA1")]);

    append_steps(&temp, child_b, &[message_step(parent, "Go")]);
    append_steps(
        &temp,
        child_b,
        &tool_steps("invoke_subagent", &start, &started_output(nested_b)),
    );
    append_steps(&temp, nested_b, &[message_step(child_b, "Go")]);
    append_steps(
        &temp,
        nested_b,
        &tool_steps("invoke_subagent", &start, &started_output(deep_b)),
    );
    append_steps(&temp, deep_b, &[message_step(nested_b, "Go")]);
    append_steps(
        &temp,
        nested_b,
        &tool_steps("invoke_subagent", &start, &started_output(deep_b_stale)),
    );
    append_steps(&temp, deep_b_stale, &[message_step(nested_b, "Go")]);
    append_steps(&temp, nested_b, &[message_step(deep_b, "DB1")]);
    append_steps(&temp, nested_b, &[message_step(deep_b_stale, "DS1")]);
    append_steps(&temp, child_b, &[message_step(nested_b, "NB1")]);
    append_steps(&temp, parent, &[message_step(child_b, "CB1")]);
    let _ = poll_and_restore(&mut adapter, &reader);

    // Turn 1 live Interrupt popped while all Subagents are idle.
    let p1 = send_prompt(&mut adapter, "p1", "Start");
    let _ = drain_events(&mut adapter);
    assert_eq!(interrupt_prompts(&mut adapter, &[p1]), [""; 0]);
    assert_eq!(poll_and_restore(&mut adapter, &reader), [""; 0]);

    // Turn 2: `parent` reads pre-interrupt unawaited `CA2` for idle-stopped `child_a`
    // (`unawaited_direct_answers`) followed by `Prompt 2 + STOPPED_NOTICE`
    // (`last_prompt_handled_interrupt = true`), and `child_a` flushes a lagged
    // `send_message(nested_a)` (`from_idle_starter_send = true`).
    send_prompt(&mut adapter, "p2", "Go on");
    let _ = drain_events(&mut adapter);
    append_steps(
        &temp,
        parent,
        &[
            message_step(child_a, "CA2"),
            json!({ "type": "USER_INPUT", "status": "DONE", "content": "Go on" }),
            json!({ "type": "SYSTEM_MESSAGE", "status": "DONE", "content": STOPPED_NOTICE }),
        ],
    );
    let send_na = json!({ "Recipient": nested_a, "Message": "Lagged" });
    append_steps(
        &temp,
        child_a,
        &tool_steps("send_message", &send_na, "Sent."),
    );
    assert_eq!(
        poll_and_restore(&mut adapter, &reader),
        [
            format!("{nested_a} stopped"),
            format!("{child_a} completed: CA2"),
        ]
    );

    // Live `send_message(child_b)` stays unread in `parent` (preserving
    // `last_prompt_handled_interrupt = true`). Poll 4 attaches `cleared_cut_off_nested`, live
    // `KillAll` runs, and Poll 5 reads `deep_b`'s post-clear wake of `nested_b` (`post_clear =
    // true` and `woken_for_idle_report` containing `nested_b`).
    let send_cb = json!({ "Recipient": child_b, "Message": "Turn 2" });
    feed_live_tool(
        &mut adapter,
        parent,
        "c-send-b",
        "send_message",
        &send_cb,
        "Sent.",
    );
    let _ = drain_events(&mut adapter);
    let send_nb = json!({ "Recipient": nested_b, "Message": "Turn 2 nested" });
    let send_db = json!({ "Recipient": deep_b, "Message": "Turn 2 deep" });
    append_steps(
        &temp,
        child_b,
        &tool_steps("send_message", &send_nb, "Sent."),
    );
    append_steps(&temp, child_b, &[message_step(nested_b, "NB2")]);
    append_steps(
        &temp,
        nested_b,
        &tool_steps("send_message", &send_db, "Sent."),
    );
    assert_eq!(
        poll_and_restore(&mut adapter, &reader),
        [format!("{nested_b} completed: NB2")]
    );
    let kill_all = json!({ "Action": "kill_all" });
    feed_live_tool(
        &mut adapter,
        parent,
        "c-kill",
        "manage_subagents",
        &kill_all,
        "Killed.",
    );
    let _ = drain_events(&mut adapter);
    append_steps(&temp, nested_b, &[message_step(deep_b, "DB2")]);
    assert_eq!(
        poll_and_restore(&mut adapter, &reader),
        [
            format!("{deep_b} completed: DB2"),
            format!("{nested_b} stopped"),
        ]
    );

    let blob = adapter.save_state().unwrap();
    let payload = &blob.payload;
    assert_eq!(payload["last_prompt_handled_interrupt"], json!(true));
    assert_eq!(
        payload["stopped_while_idle"],
        json!([child_a, deep_b_stale])
    );
    assert_eq!(payload["unawaited_direct_answers"], json!({ child_a: 1 }));
    assert_eq!(payload["stale_for_starter_wake"], json!([deep_b_stale]));
    assert_eq!(payload["woken_for_idle_report"], json!([child_b, nested_b]));
    assert_eq!(
        payload["stopped_nested_runs"][nested_a]["from_idle_starter_send"],
        json!(true)
    );
    assert_eq!(
        payload["stopped_nested_runs"][nested_b]["post_clear"],
        json!(true)
    );
    let restored = AgyAdapter::restore_state(&blob).unwrap();
    assert_eq!(restored.save_state().unwrap().payload, blob.payload);
}
#[test]
fn same_poll_child_and_nested_flush_reconciles_stopped_nested_wakes() {
    let more_nested_r3 = json!({ "Recipient": "nested", "Message": "Run 3" });
    let send_nested_r3 = tool_steps("send_message", &more_nested_r3, "Sent.");
    let more_nested_root = json!({ "Recipient": "nested", "Message": "Run 3 from root" });
    let send_nested_root = tool_steps("send_message", &more_nested_root, "Sent.");

    // B1 Trace 1a (single-Turn pre-clear): `child: [Nested 2, Send(nested, "Run 3")]` and
    // `nested: [Deep 2]` flush in the same poll while `KillAll` is unread; Poll 3 flushes
    // `parent: [KillAll]` and must emit `nested stopped` for Run 3.
    let temp = home::Home::empty();
    let (mut adapter, reader) = session_with_deep(&temp, true);
    append_steps(&temp, "child", &[message_step("nested", "Nested 1")]);
    assert_eq!(
        poll_and_restore(&mut adapter, &reader),
        ["nested completed: Nested 1"]
    );
    assert_eq!(
        LiveStop::KillAll.feed(&mut adapter, "stop-1"),
        ["deep stopped", "child stopped"]
    );
    append_steps(&temp, "child", &[message_step("nested", "Nested 2")]);
    append_steps(&temp, "child", &send_nested_r3);
    append_steps(&temp, "nested", &[message_step("deep", "Deep 2")]);
    assert_eq!(
        poll_and_restore(&mut adapter, &reader),
        ["deep completed: Deep 2", "nested completed: Nested 2"]
    );
    append_steps(&temp, "parent", &LiveStop::KillAll.steps());
    assert_eq!(poll_and_restore(&mut adapter, &reader), ["nested stopped"]);
    assert_nothing_runs(
        &mut adapter,
        &reader,
        &temp,
        "same-poll pre-clear child answer+send with nested wake",
    );

    // B1 Trace 1b (post-clear): same-poll `child: [Nested 3, Send(nested, "Run 3")]` and
    // `nested: [Deep 2]` while Turn 2 `Send(child) + KillAll` is unread.
    let temp = home::Home::empty();
    let (mut adapter, reader, send_child) = post_clear_deep_session(&temp, true);
    assert_eq!(
        LiveStop::KillAll.feed(&mut adapter, "stop-2"),
        ["deep stopped", "child stopped"]
    );
    append_steps(&temp, "child", &[message_step("nested", "Nested 3")]);
    append_steps(&temp, "child", &send_nested_r3);
    append_steps(&temp, "nested", &[message_step("deep", "Deep 2")]);
    assert_eq!(
        poll_and_restore(&mut adapter, &reader),
        [
            "deep completed: Deep 2",
            "nested completed: Nested 3",
            "nested stopped",
        ]
    );
    append_steps(&temp, "parent", &LiveStop::Interrupt.steps());
    append_steps(&temp, "parent", &send_child);
    append_steps(&temp, "parent", &LiveStop::KillAll.steps());
    assert_eq!(poll_and_restore(&mut adapter, &reader), [""; 0]);
    assert_nothing_runs(
        &mut adapter,
        &reader,
        &temp,
        "same-poll post-clear child answer+send with nested wake",
    );

    // B1 Trace 2a & 2b (both pre-clear and post-clear root `Send(nested)` + `KillAll`):
    // - `child + nested` flushed in Poll A, then `parent` in Poll B;
    // - all three (`parent + child + nested`) flushed in one poll.
    for post_clear in [false, true] {
        for all_in_one_poll in [false, true] {
            let case = format!(
                "same_poll_root_send post_clear={post_clear}, all_in_one_poll={all_in_one_poll}"
            );
            let temp = home::Home::empty();
            let (mut adapter, reader, send_child_opt) = if post_clear {
                let (adapter, reader, send_child) = post_clear_deep_session(&temp, true);
                (adapter, reader, Some(send_child))
            } else {
                let (mut adapter, reader) = session_with_deep(&temp, true);
                append_steps(&temp, "child", &[message_step("nested", "Nested 1")]);
                assert_eq!(
                    poll_and_restore(&mut adapter, &reader),
                    ["nested completed: Nested 1"],
                    "{case}"
                );
                (adapter, reader, None)
            };
            feed_live_tool(
                &mut adapter,
                "parent",
                "send-nested-root",
                "send_message",
                &more_nested_root,
                "Sent.",
            );
            let _ = drain_events(&mut adapter);
            assert_eq!(
                LiveStop::KillAll.feed(&mut adapter, "stop"),
                ["deep stopped", "nested stopped", "child stopped"],
                "{case}"
            );
            let mut all_events = Vec::new();
            append_steps(&temp, "child", &[message_step("nested", "Nested 2")]);
            append_steps(&temp, "nested", &[message_step("deep", "Deep 2")]);
            if all_in_one_poll {
                if let Some(send_child) = &send_child_opt {
                    append_steps(&temp, "parent", &LiveStop::Interrupt.steps());
                    append_steps(&temp, "parent", send_child);
                }
                append_steps(&temp, "parent", &send_nested_root);
                append_steps(&temp, "parent", &LiveStop::KillAll.steps());
                all_events.extend(poll_and_restore(&mut adapter, &reader));
            } else {
                all_events.extend(poll_and_restore(&mut adapter, &reader));
                if let Some(send_child) = &send_child_opt {
                    append_steps(&temp, "parent", &LiveStop::Interrupt.steps());
                    append_steps(&temp, "parent", send_child);
                }
                append_steps(&temp, "parent", &send_nested_root);
                append_steps(&temp, "parent", &LiveStop::KillAll.steps());
                all_events.extend(poll_and_restore(&mut adapter, &reader));
            }
            let nested_events: Vec<&str> = all_events
                .iter()
                .map(String::as_str)
                .filter(|ev| ev.starts_with("nested "))
                .collect();
            assert_eq!(
                nested_events,
                ["nested completed: Nested 2", "nested stopped"],
                "{case}: all={all_events:?}"
            );
            assert_nothing_runs(&mut adapter, &reader, &temp, &case);
        }
    }

    // Counter-case: `Deep 2` -> `Nested 2` -> `KillAll` (idle at `KillAll`, no `Send`), flushed
    // together in one poll (`child: [Nested 2]` + `nested: [Deep 2]`) must NOT emit a spurious
    // `nested stopped`.
    for parent_in_same_poll in [false, true] {
        let case = format!("same_poll_idle_nested parent_in_same_poll={parent_in_same_poll}");
        let temp = home::Home::empty();
        let (mut adapter, reader) = session_with_deep(&temp, true);
        append_steps(&temp, "child", &[message_step("nested", "Nested 1")]);
        assert_eq!(
            poll_and_restore(&mut adapter, &reader),
            ["nested completed: Nested 1"],
            "{case}"
        );
        assert_eq!(
            LiveStop::KillAll.feed(&mut adapter, "stop"),
            ["deep stopped", "child stopped"],
            "{case}"
        );
        append_steps(&temp, "child", &[message_step("nested", "Nested 2")]);
        append_steps(&temp, "nested", &[message_step("deep", "Deep 2")]);
        if parent_in_same_poll {
            append_steps(&temp, "parent", &LiveStop::KillAll.steps());
        }
        assert_eq!(
            poll_and_restore(&mut adapter, &reader),
            ["deep completed: Deep 2", "nested completed: Nested 2"],
            "{case}"
        );
        if !parent_in_same_poll {
            append_steps(&temp, "parent", &LiveStop::KillAll.steps());
            assert_eq!(poll_and_restore(&mut adapter, &reader), [""; 0], "{case}");
        }
        assert_nothing_runs(&mut adapter, &reader, &temp, &case);
    }

    // B1 sibling: pre-stop `child: [Nested 2, Send(nested, "Run 3"), Nested 3]` and `nested:
    // [Deep 2]` flushed in one poll (before root `Send(nested, "Run 4") + KillAll` flushes, or
    // all in one poll). The pre-stop `Send(nested, "Run 3")` + awaited `Nested 3` net to 0 and
    // must not discard `Nested 2`'s `unawaited_stopped_answers` credit before `Deep 2` arrives.
    for all_in_one_poll in [false, true] {
        let case = format!("same_poll_pre_stop_send_then_answer all_in_one={all_in_one_poll}");
        let temp = home::Home::empty();
        let (mut adapter, reader) = session_with_deep(&temp, true);
        append_steps(&temp, "child", &[message_step("nested", "Nested 1")]);
        assert_eq!(
            poll_and_restore(&mut adapter, &reader),
            ["nested completed: Nested 1"],
            "{case}"
        );
        feed_live_tool(
            &mut adapter,
            "parent",
            "send-nested-r4",
            "send_message",
            &more_nested_root,
            "Sent.",
        );
        let _ = drain_events(&mut adapter);
        assert_eq!(
            LiveStop::KillAll.feed(&mut adapter, "stop"),
            ["deep stopped", "nested stopped", "child stopped"],
            "{case}"
        );
        append_steps(&temp, "child", &[message_step("nested", "Nested 2")]);
        append_steps(&temp, "child", &send_nested_r3);
        append_steps(&temp, "child", &[message_step("nested", "Nested 3")]);
        append_steps(&temp, "nested", &[message_step("deep", "Deep 2")]);
        let mut all_events = Vec::new();
        if all_in_one_poll {
            append_steps(&temp, "parent", &send_nested_root);
            append_steps(&temp, "parent", &LiveStop::KillAll.steps());
            all_events.extend(poll_and_restore(&mut adapter, &reader));
        } else {
            all_events.extend(poll_and_restore(&mut adapter, &reader));
            append_steps(&temp, "parent", &send_nested_root);
            append_steps(&temp, "parent", &LiveStop::KillAll.steps());
            all_events.extend(poll_and_restore(&mut adapter, &reader));
        }
        let nested_events: Vec<&str> = all_events
            .iter()
            .map(String::as_str)
            .filter(|ev| ev.starts_with("nested "))
            .collect();
        assert_eq!(
            nested_events,
            [
                "nested completed: Nested 2",
                "nested completed: Nested 3",
                "nested stopped",
            ],
            "{case}: all={all_events:?}"
        );
        assert_nothing_runs(&mut adapter, &reader, &temp, &case);
    }
}

#[test]
fn post_clear_wake_with_earlier_unread_pre_clear_interrupt_routes_to_post_clear_stop() {
    // B2: `unread_live` holds an unpoppable Turn 1 `Send(child, "T1") + Interrupt_1` ahead of
    // Turn 2 `Prompt 2 + Send(child, "T2", cleared={nested, deep}) + KillAll_2`. When `nested`
    // flushes Turn 2's `Deep 2` while `nested` is idle (no `stopped_nested_runs` entry yet), it
    // must route to the post-clear `KillAll_2` stop rather than Turn 1's `Interrupt_1`.
    let more_child_t1 = json!({ "Recipient": "child", "Message": "T1" });
    let more_child_t2 = json!({ "Recipient": "child", "Message": "T2" });
    let more_nested_t2 = json!({ "Recipient": "nested", "Message": "T2 nested" });
    let more_deep_t2 = json!({ "Recipient": "deep", "Message": "T2 deep" });
    let send_child_t1 = tool_steps("send_message", &more_child_t1, "Sent.");
    let send_child_t2 = tool_steps("send_message", &more_child_t2, "Sent.");
    let send_nested_t2 = tool_steps("send_message", &more_nested_t2, "Sent.");
    let send_deep_t2 = tool_steps("send_message", &more_deep_t2, "Sent.");

    let temp = home::Home::empty();
    let (mut adapter, reader) = session_with_deep(&temp, true);
    feed_live_tool(
        &mut adapter,
        "parent",
        "send-child-t1",
        "send_message",
        &more_child_t1,
        "Sent.",
    );
    let _ = drain_events(&mut adapter);
    assert_eq!(
        LiveStop::Interrupt.feed(&mut adapter, "stop-1"),
        ["deep stopped", "nested stopped", "child stopped"]
    );
    // Poll 1 marks `[Send(child, T1), Interrupt_1]` `seen_by_poll` without popping `Interrupt_1`.
    assert_eq!(poll_and_restore(&mut adapter, &reader), [""; 0]);

    send_prompt(&mut adapter, "p2", "Go on");
    let _ = drain_events(&mut adapter);
    feed_live_tool(
        &mut adapter,
        "parent",
        "send-child-t2",
        "send_message",
        &more_child_t2,
        "Sent.",
    );
    let _ = drain_events(&mut adapter);
    append_steps(&temp, "child", &send_nested_t2);
    append_steps(&temp, "child", &[message_step("nested", "Nested 2")]);
    append_steps(&temp, "nested", &send_deep_t2);
    assert_eq!(
        poll_and_restore(&mut adapter, &reader),
        ["nested completed: Nested 2"]
    );
    assert_eq!(
        LiveStop::KillAll.feed(&mut adapter, "stop-2"),
        ["deep stopped", "child stopped"]
    );
    // Poll 3: Turn 2 `Deep 2` wakes idle `nested` before `KillAll_2` -> must emit `nested stopped`.
    append_steps(&temp, "nested", &[message_step("deep", "Deep 2")]);
    assert_eq!(
        poll_and_restore(&mut adapter, &reader),
        ["deep completed: Deep 2", "nested stopped"]
    );
    // Poll 4: `parent` flushes both Turn 1 and Turn 2 steps without dropping or duplicating stop.
    append_steps(&temp, "parent", &send_child_t1);
    append_steps(&temp, "parent", &LiveStop::Interrupt.steps());
    append_steps(&temp, "parent", &send_child_t2);
    append_steps(&temp, "parent", &LiveStop::KillAll.steps());
    assert_eq!(poll_and_restore(&mut adapter, &reader), [""; 0]);
    assert_nothing_runs(
        &mut adapter,
        &reader,
        &temp,
        "post-clear wake with earlier unread Turn 1 interrupt emits Turn 2 nested stopped",
    );

    // B2b: Turn 2 is STILL RUNNING (no `KillAll_2` yet) when `Deep 2` wakes idle `nested` while
    // `Send(child, "T2")` is still unread in `parent` — both with an earlier unread Turn 1
    // `Interrupt_1` and with an already-popped Turn 1 `Interrupt_1` (`stopped_subagents =
    // {child}`). `nested` must re-enter `running_nested` so a subsequent live `KillAll_2` emits
    // `nested stopped`.
    for popped_turn1_interrupt in [false, true] {
        let case = format!("post_clear_live_wake_before_kill_all popped={popped_turn1_interrupt}");
        let temp = home::Home::empty();
        let (mut adapter, reader) = session_with_deep(&temp, true);
        if !popped_turn1_interrupt {
            feed_live_tool(
                &mut adapter,
                "parent",
                "send-child-t1",
                "send_message",
                &more_child_t1,
                "Sent.",
            );
            let _ = drain_events(&mut adapter);
        }
        assert_eq!(
            LiveStop::Interrupt.feed(&mut adapter, "stop-1"),
            ["deep stopped", "nested stopped", "child stopped"],
            "{case}"
        );
        assert_eq!(poll_and_restore(&mut adapter, &reader), [""; 0], "{case}");
        send_prompt(&mut adapter, "p2", "Go on");
        let _ = drain_events(&mut adapter);
        feed_live_tool(
            &mut adapter,
            "parent",
            "send-child-t2",
            "send_message",
            &more_child_t2,
            "Sent.",
        );
        let _ = drain_events(&mut adapter);
        append_steps(&temp, "child", &send_nested_t2);
        append_steps(&temp, "child", &[message_step("nested", "Nested 2")]);
        append_steps(&temp, "nested", &send_deep_t2);
        assert_eq!(
            poll_and_restore(&mut adapter, &reader),
            ["nested completed: Nested 2"],
            "{case}"
        );
        // Turn 2 still running: `Deep 2` wakes `nested` into `running_nested`.
        append_steps(&temp, "nested", &[message_step("deep", "Deep 2")]);
        assert_eq!(
            poll_and_restore(&mut adapter, &reader),
            ["deep completed: Deep 2"],
            "{case}"
        );
        assert_eq!(
            LiveStop::KillAll.feed(&mut adapter, "stop-2"),
            ["nested stopped", "child stopped"],
            "{case}"
        );
        if !popped_turn1_interrupt {
            append_steps(&temp, "parent", &send_child_t1);
        }
        append_steps(&temp, "parent", &LiveStop::Interrupt.steps());
        append_steps(&temp, "parent", &send_child_t2);
        append_steps(&temp, "parent", &LiveStop::KillAll.steps());
        assert_eq!(poll_and_restore(&mut adapter, &reader), [""; 0], "{case}");
        assert_nothing_runs(&mut adapter, &reader, &temp, &case);
    }
}

#[test]
fn child_kill_under_unread_post_clear_kill_all_does_not_duplicate_descendant_stopped() {
    // B3: 4-level hierarchy `child -> nested -> deep -> {leaf_a, leaf_b}` under unread Turn 2
    // `Send(child, cleared={nested, deep, leaf_a, leaf_b}) + KillAll`. When `child` flushes
    // `manage_subagents(kill, [nested])` while `deep` is idle, `record_child_stop` must not put
    // `deep` into `stopped_while_idle`, so `Leaf A` marks `KillAll` and `post_clear = true` and
    // `Leaf B` after `parent` flushes does not emit a duplicate `deep stopped`.
    let start = json!({ "Role": "W", "Prompt": "Go" });
    let more_child = json!({ "Recipient": "child", "Message": "Turn 2" });
    let more_nested = json!({ "Recipient": "nested", "Message": "Turn 2 nested" });
    let more_deep = json!({ "Recipient": "deep", "Message": "Turn 2 deep" });
    let more_leaf_a = json!({ "Recipient": "leaf_a", "Message": "Turn 2 leaf_a" });
    let more_leaf_b = json!({ "Recipient": "leaf_b", "Message": "Turn 2 leaf_b" });
    let kill_nested = json!({ "Action": "kill", "ConversationIds": ["nested"] });
    let send_child = tool_steps("send_message", &more_child, "Sent.");

    let temp = home::Home::empty();
    let (mut adapter, reader) = session_with_deep(&temp, true);
    append_steps(&temp, "deep", &[message_step("nested", "Go")]);
    append_steps(
        &temp,
        "deep",
        &tool_steps("invoke_subagent", &start, &started_output("leaf_a")),
    );
    append_steps(&temp, "leaf_a", &[message_step("deep", "Go")]);
    append_steps(
        &temp,
        "deep",
        &tool_steps("invoke_subagent", &start, &started_output("leaf_b")),
    );
    append_steps(&temp, "leaf_b", &[message_step("deep", "Go")]);
    append_steps(
        &temp,
        "deep",
        &[message_step("leaf_a", "LA1"), message_step("leaf_b", "LB1")],
    );
    append_steps(&temp, "nested", &[message_step("deep", "D1")]);
    append_steps(&temp, "child", &[message_step("nested", "N1")]);
    append_steps(&temp, "parent", &[message_step("child", "C1")]);
    assert_eq!(
        poll_and_restore(&mut adapter, &reader),
        [
            "leaf_a started",
            "leaf_b started",
            "leaf_a completed: LA1",
            "leaf_b completed: LB1",
            "deep completed: D1",
            "nested completed: N1",
            "child completed: C1",
        ]
    );

    assert_eq!(LiveStop::Interrupt.feed(&mut adapter, "stop-1"), [""; 0]);
    assert_eq!(poll_and_restore(&mut adapter, &reader), [""; 0]);
    send_prompt(&mut adapter, "p2", "Go on");
    let _ = drain_events(&mut adapter);
    feed_live_tool(
        &mut adapter,
        "parent",
        "send-child-t2",
        "send_message",
        &more_child,
        "Sent.",
    );
    let _ = drain_events(&mut adapter);
    append_steps(
        &temp,
        "child",
        &tool_steps("send_message", &more_nested, "Sent."),
    );
    append_steps(
        &temp,
        "nested",
        &tool_steps("send_message", &more_deep, "Sent."),
    );
    append_steps(&temp, "nested", &[message_step("deep", "D2")]);
    append_steps(
        &temp,
        "deep",
        &tool_steps("send_message", &more_leaf_a, "Sent."),
    );
    append_steps(
        &temp,
        "deep",
        &tool_steps("send_message", &more_leaf_b, "Sent."),
    );
    assert_eq!(
        poll_and_restore(&mut adapter, &reader),
        ["deep completed: D2"]
    );
    assert_eq!(
        LiveStop::KillAll.feed(&mut adapter, "stop-2"),
        [
            "leaf_a stopped",
            "leaf_b stopped",
            "nested stopped",
            "child stopped",
        ]
    );
    // Poll 4: `child` flushes `manage_subagents(kill, [nested])` while `deep` is idle.
    append_steps(
        &temp,
        "child",
        &tool_steps("manage_subagents", &kill_nested, "Killed."),
    );
    assert_eq!(poll_and_restore(&mut adapter, &reader), [""; 0]);
    // Poll 5: `deep` flushes `Leaf A` -> emits `deep stopped` once and marks `KillAll`.
    append_steps(&temp, "deep", &[message_step("leaf_a", "LA2")]);
    assert_eq!(
        poll_and_restore(&mut adapter, &reader),
        ["leaf_a completed: LA2", "deep stopped"]
    );
    // Poll 6: `parent` flushes `[P2, STOPPED_NOTICE, Send(child), KillAll]`.
    append_steps(&temp, "parent", &LiveStop::Interrupt.steps());
    append_steps(&temp, "parent", &send_child);
    append_steps(&temp, "parent", &LiveStop::KillAll.steps());
    assert_eq!(poll_and_restore(&mut adapter, &reader), [""; 0]);
    // Poll 7: `deep` flushes `Leaf B` -> must NOT emit a duplicate `deep stopped`.
    append_steps(&temp, "deep", &[message_step("leaf_b", "LB2")]);
    assert_eq!(
        poll_and_restore(&mut adapter, &reader),
        ["leaf_b completed: LB2"]
    );
    assert_nothing_runs(
        &mut adapter,
        &reader,
        &temp,
        "child kill under unread post-clear KillAll emits no duplicate deep stopped",
    );
}

#[test]
fn pre_clear_root_send_to_nested_superseded_by_post_clear_turn2_emits_no_spurious_stopped() {
    let more_nested_t1 = json!({ "Recipient": "nested", "Message": "T1" });
    let more_child_t2 = json!({ "Recipient": "child", "Message": "T2" });
    let more_nested_t2 = json!({ "Recipient": "nested", "Message": "T2 nested" });
    let more_deep_t2 = json!({ "Recipient": "deep", "Message": "T2 deep" });
    let send_nested_t1 = tool_steps("send_message", &more_nested_t1, "Sent.");
    let send_child_t2 = tool_steps("send_message", &more_child_t2, "Sent.");
    let send_nested_t2 = tool_steps("send_message", &more_nested_t2, "Sent.");
    let send_deep_t2 = tool_steps("send_message", &more_deep_t2, "Sent.");

    // Case 1 (R4-1(1), 2-level live): Turn 1 live `Send(nested, T1)` + live `Interrupt_1` ahead
    // of Turn 2 `Prompt 2` + live `Send(child, T2)` -> `child: Send(nested, T2)` -> Turn 2 live
    // `KillAll_2` (`balance = 1, post_clear = true`) -> Poll 3 `child: [Nested 2]` -> Poll 4
    // `parent` flush must not insert `nested` into `transcript_running` or steal Turn 2's
    // `answered_since_told` to emit a spurious `nested stopped`.
    let temp = home::Home::empty();
    let (mut adapter, reader) = session_with_nested(&temp, false);
    append_steps(&temp, "parent", &[message_step("child", "Child 1")]);
    assert_eq!(
        poll_and_restore(&mut adapter, &reader),
        ["child completed: Child 1"]
    );
    feed_live_tool(
        &mut adapter,
        "parent",
        "send-nested-t1",
        "send_message",
        &more_nested_t1,
        "Sent.",
    );
    let _ = drain_events(&mut adapter);
    assert_eq!(
        LiveStop::Interrupt.feed(&mut adapter, "stop-1"),
        ["nested stopped"]
    );
    assert_eq!(poll_and_restore(&mut adapter, &reader), [""; 0]);
    send_prompt(&mut adapter, "p2", "Go on");
    let _ = drain_events(&mut adapter);
    feed_live_tool(
        &mut adapter,
        "parent",
        "send-child-t2",
        "send_message",
        &more_child_t2,
        "Sent.",
    );
    let _ = drain_events(&mut adapter);
    append_steps(&temp, "child", &send_nested_t2);
    assert_eq!(poll_and_restore(&mut adapter, &reader), [""; 0]);
    assert_eq!(
        LiveStop::KillAll.feed(&mut adapter, "stop-2"),
        ["nested stopped", "child stopped"]
    );
    append_steps(&temp, "child", &[message_step("nested", "Nested 2")]);
    assert_eq!(
        poll_and_restore(&mut adapter, &reader),
        ["nested completed: Nested 2"]
    );
    append_steps(&temp, "parent", &send_nested_t1);
    append_steps(&temp, "parent", &LiveStop::Interrupt.steps());
    append_steps(&temp, "parent", &send_child_t2);
    append_steps(&temp, "parent", &LiveStop::KillAll.steps());
    assert_eq!(poll_and_restore(&mut adapter, &reader), [""; 0]);
    assert_nothing_runs(
        &mut adapter,
        &reader,
        &temp,
        "2-level live Turn 1 Send(nested) ahead of post-clear Turn 2 completion",
    );

    // Case 2 (R4-1(2), 3-level negative-balance sibling): Turn 1 live `Send(nested, T1)` + live
    // `Interrupt_1` ahead of Turn 2 `Send(child, T2)` + `Nested 2` + `Send(deep, T2)` + live
    // `KillAll_2` + Poll 3 `child: [Nested 3]` (`balance = -1, post_clear = true`) -> Poll 4
    // `parent` flush must emit no spurious `nested stopped` and Poll 5 `nested: [Deep 2]` must
    // cancel `-1 -> 0` cleanly.
    let temp = home::Home::empty();
    let (mut adapter, reader) = session_with_deep(&temp, false);
    append_steps(&temp, "child", &[message_step("nested", "Nested 1")]);
    append_steps(&temp, "parent", &[message_step("child", "Child 1")]);
    assert_eq!(
        poll_and_restore(&mut adapter, &reader),
        ["nested completed: Nested 1", "child completed: Child 1"]
    );
    feed_live_tool(
        &mut adapter,
        "parent",
        "send-nested-t1",
        "send_message",
        &more_nested_t1,
        "Sent.",
    );
    let _ = drain_events(&mut adapter);
    assert_eq!(
        LiveStop::Interrupt.feed(&mut adapter, "stop-1"),
        ["nested stopped"]
    );
    assert_eq!(poll_and_restore(&mut adapter, &reader), [""; 0]);
    send_prompt(&mut adapter, "p2", "Go on");
    let _ = drain_events(&mut adapter);
    feed_live_tool(
        &mut adapter,
        "parent",
        "send-child-t2",
        "send_message",
        &more_child_t2,
        "Sent.",
    );
    let _ = drain_events(&mut adapter);
    append_steps(&temp, "child", &send_nested_t2);
    append_steps(&temp, "child", &[message_step("nested", "Nested 2")]);
    append_steps(&temp, "nested", &send_deep_t2);
    assert_eq!(
        poll_and_restore(&mut adapter, &reader),
        ["nested completed: Nested 2"]
    );
    assert_eq!(
        LiveStop::KillAll.feed(&mut adapter, "stop-2"),
        ["deep stopped", "child stopped"]
    );
    append_steps(&temp, "child", &[message_step("nested", "Nested 3")]);
    assert_eq!(
        poll_and_restore(&mut adapter, &reader),
        ["nested completed: Nested 3"]
    );
    append_steps(&temp, "parent", &send_nested_t1);
    append_steps(&temp, "parent", &LiveStop::Interrupt.steps());
    append_steps(&temp, "parent", &send_child_t2);
    append_steps(&temp, "parent", &LiveStop::KillAll.steps());
    assert_eq!(poll_and_restore(&mut adapter, &reader), [""; 0]);
    append_steps(&temp, "nested", &[message_step("deep", "Deep 2")]);
    assert_eq!(
        poll_and_restore(&mut adapter, &reader),
        ["deep completed: Deep 2"]
    );
    assert_nothing_runs(
        &mut adapter,
        &reader,
        &temp,
        "3-level negative-balance Turn 1 Send(nested) ahead of post-clear Turn 2",
    );

    // Case 3: Left-out Turn 1 `Send(nested, T1)` ahead of an unpopped Turn 1 `Interrupt_1` (kept
    // unpopped by a live Turn 1 `Send(child, T1)`), a popped Turn 1 `Interrupt_1` with a Turn 2
    // `KillAll_2`, or a transcript-only Turn 1 `Interrupt_1`, followed by Turn 2 `Send(child, T2)`
    // + `Nested 2`: none may emit a stale Turn 1 `nested stopped` after Turn 2's `Nested 2`.
    #[derive(Debug, Clone, Copy)]
    enum LeftOutTurn1 {
        UnpoppedLive,
        PoppedLiveWithTurn2KillAll,
        TranscriptOnly,
    }
    let more_child_t1 = json!({ "Recipient": "child", "Message": "T1 child" });
    let send_child_t1 = tool_steps("send_message", &more_child_t1, "Sent.");
    for kind in [
        LeftOutTurn1::UnpoppedLive,
        LeftOutTurn1::PoppedLiveWithTurn2KillAll,
        LeftOutTurn1::TranscriptOnly,
    ] {
        let case = format!("left_out_turn1_send_nested kind={kind:?}");
        let temp = home::Home::empty();
        let (mut adapter, reader) = session_with_nested(&temp, false);
        append_steps(&temp, "parent", &[message_step("child", "Child 1")]);
        assert_eq!(
            poll_and_restore(&mut adapter, &reader),
            ["child completed: Child 1"],
            "{case}"
        );
        match kind {
            LeftOutTurn1::UnpoppedLive => {
                feed_live_tool(
                    &mut adapter,
                    "parent",
                    "send-child-t1",
                    "send_message",
                    &more_child_t1,
                    "Sent.",
                );
                let _ = drain_events(&mut adapter);
                assert_eq!(
                    LiveStop::Interrupt.feed(&mut adapter, "stop-1"),
                    ["child stopped"],
                    "{case}"
                );
                assert_eq!(poll_and_restore(&mut adapter, &reader), [""; 0], "{case}");
            }
            LeftOutTurn1::PoppedLiveWithTurn2KillAll => {
                assert_eq!(
                    LiveStop::Interrupt.feed(&mut adapter, "stop-1"),
                    [""; 0],
                    "{case}"
                );
                assert_eq!(poll_and_restore(&mut adapter, &reader), [""; 0], "{case}");
            }
            LeftOutTurn1::TranscriptOnly => {}
        }
        send_prompt(&mut adapter, "p2", "Go on");
        let _ = drain_events(&mut adapter);
        feed_live_tool(
            &mut adapter,
            "parent",
            "send-child-t2",
            "send_message",
            &more_child_t2,
            "Sent.",
        );
        let _ = drain_events(&mut adapter);
        append_steps(&temp, "child", &send_nested_t2);
        if matches!(kind, LeftOutTurn1::PoppedLiveWithTurn2KillAll) {
            assert_eq!(poll_and_restore(&mut adapter, &reader), [""; 0], "{case}");
            assert_eq!(
                LiveStop::KillAll.feed(&mut adapter, "stop-2"),
                ["nested stopped", "child stopped"],
                "{case}"
            );
            append_steps(&temp, "child", &[message_step("nested", "Nested 2")]);
            assert_eq!(
                poll_and_restore(&mut adapter, &reader),
                ["nested completed: Nested 2"],
                "{case}"
            );
        } else {
            append_steps(&temp, "child", &[message_step("nested", "Nested 2")]);
            assert_eq!(
                poll_and_restore(&mut adapter, &reader),
                ["nested completed: Nested 2"],
                "{case}"
            );
        }
        feed_live_text(&mut adapter, "parent", 30);
        if matches!(kind, LeftOutTurn1::UnpoppedLive) {
            append_steps(&temp, "parent", &send_child_t1);
        }
        append_steps(&temp, "parent", &send_nested_t1);
        append_steps(&temp, "parent", &LiveStop::Interrupt.steps());
        append_steps(&temp, "parent", &send_child_t2);
        if matches!(kind, LeftOutTurn1::PoppedLiveWithTurn2KillAll) {
            append_steps(&temp, "parent", &LiveStop::KillAll.steps());
            assert_eq!(poll_and_restore(&mut adapter, &reader), [""; 0], "{case}");
        } else {
            assert_eq!(poll_and_restore(&mut adapter, &reader), [""; 0], "{case}");
            assert_eq!(
                LiveStop::KillAll.feed(&mut adapter, "stop-final"),
                ["child stopped"],
                "{case}"
            );
            append_steps(&temp, "parent", &LiveStop::KillAll.steps());
            assert_eq!(poll_and_restore(&mut adapter, &reader), [""; 0], "{case}");
        }
        assert_nothing_runs(&mut adapter, &reader, &temp, &case);
    }
}

#[test]
fn unawaited_nested_answer_after_reached_or_child_stop_cancels_subsequent_wake() {
    let kill_nested = json!({ "Action": "kill", "ConversationIds": ["nested"] });

    // Case 1a (R4-2(1a)): Pre-clear `KillAll` flushed in Poll 2 (`stopped_while_idle = {nested}`),
    // Poll 3 flushes `child: [Nested 2]` (`balance = -1`), Poll 4 flushes `nested: [Deep 2]` ->
    // cancels `-1 -> 0` and emits no spurious `nested stopped`.
    let temp = home::Home::empty();
    let (mut adapter, reader) = session_with_deep(&temp, true);
    append_steps(&temp, "child", &[message_step("nested", "Nested 1")]);
    assert_eq!(
        poll_and_restore(&mut adapter, &reader),
        ["nested completed: Nested 1"]
    );
    assert_eq!(
        LiveStop::KillAll.feed(&mut adapter, "stop-1"),
        ["deep stopped", "child stopped"]
    );
    append_steps(&temp, "parent", &LiveStop::KillAll.steps());
    assert_eq!(poll_and_restore(&mut adapter, &reader), [""; 0]);
    append_steps(&temp, "child", &[message_step("nested", "Nested 2")]);
    assert_eq!(
        poll_and_restore(&mut adapter, &reader),
        ["nested completed: Nested 2"]
    );
    append_steps(&temp, "nested", &[message_step("deep", "Deep 2")]);
    assert_eq!(
        poll_and_restore(&mut adapter, &reader),
        ["deep completed: Deep 2"]
    );
    assert_nothing_runs(&mut adapter, &reader, &temp, "R4-2(1a) pre-clear KillAll");

    // Case 1b (R4-2(1b)): Post-clear Turn 2 sibling: Poll 4 flushes `parent: [P2, STOPPED_NOTICE,
    // Send(child), KillAll_2]` before Poll 5 `child: [Nested 3]` and Poll 6 `nested: [Deep 2]`.
    let temp = home::Home::empty();
    let (mut adapter, reader, send_child) = post_clear_deep_session(&temp, true);
    assert_eq!(
        LiveStop::KillAll.feed(&mut adapter, "stop-2"),
        ["deep stopped", "child stopped"]
    );
    append_steps(&temp, "parent", &LiveStop::Interrupt.steps());
    append_steps(&temp, "parent", &send_child);
    append_steps(&temp, "parent", &LiveStop::KillAll.steps());
    assert_eq!(poll_and_restore(&mut adapter, &reader), [""; 0]);
    append_steps(&temp, "child", &[message_step("nested", "Nested 3")]);
    assert_eq!(
        poll_and_restore(&mut adapter, &reader),
        ["nested completed: Nested 3"]
    );
    append_steps(&temp, "nested", &[message_step("deep", "Deep 2")]);
    assert_eq!(
        poll_and_restore(&mut adapter, &reader),
        ["deep completed: Deep 2"]
    );
    assert_nothing_runs(&mut adapter, &reader, &temp, "R4-2(1b) post-clear KillAll");

    // Case 1c (R4-2(1c)): Transcript-only `Interrupt`, popped live `Interrupt`, and left-out
    // `KillAll` reached before `child: [Nested 2]` then `nested: [Deep 2]`.
    #[derive(Debug, Clone, Copy)]
    enum ReachedStop {
        TranscriptOnlyInterrupt,
        PoppedLiveInterrupt,
        LeftOutKillAll,
    }
    for kind in [
        ReachedStop::TranscriptOnlyInterrupt,
        ReachedStop::PoppedLiveInterrupt,
        ReachedStop::LeftOutKillAll,
    ] {
        let case = format!("R4-2(1c) kind={kind:?}");
        let temp = home::Home::empty();
        let (mut adapter, reader) = session_with_deep(&temp, true);
        append_steps(&temp, "child", &[message_step("nested", "Nested 1")]);
        assert_eq!(
            poll_and_restore(&mut adapter, &reader),
            ["nested completed: Nested 1"],
            "{case}"
        );
        match kind {
            ReachedStop::TranscriptOnlyInterrupt => {
                append_steps(&temp, "parent", &LiveStop::Interrupt.steps());
                assert_eq!(
                    poll_and_restore(&mut adapter, &reader),
                    ["deep stopped", "child stopped"],
                    "{case}"
                );
            }
            ReachedStop::PoppedLiveInterrupt => {
                assert_eq!(
                    LiveStop::Interrupt.feed(&mut adapter, "stop-1"),
                    ["deep stopped", "child stopped"],
                    "{case}"
                );
                assert_eq!(poll_and_restore(&mut adapter, &reader), [""; 0], "{case}");
            }
            ReachedStop::LeftOutKillAll => {
                feed_live_text(&mut adapter, "parent", 20);
                append_steps(&temp, "parent", &LiveStop::KillAll.steps());
                assert_eq!(
                    poll_and_restore(&mut adapter, &reader),
                    ["deep stopped", "child stopped"],
                    "{case}"
                );
            }
        }
        append_steps(&temp, "child", &[message_step("nested", "Nested 2")]);
        assert_eq!(
            poll_and_restore(&mut adapter, &reader),
            ["nested completed: Nested 2"],
            "{case}"
        );
        append_steps(&temp, "nested", &[message_step("deep", "Deep 2")]);
        assert_eq!(
            poll_and_restore(&mut adapter, &reader),
            ["deep completed: Deep 2"],
            "{case}"
        );
        assert_nothing_runs(&mut adapter, &reader, &temp, &case);
    }

    // Case 1d (R4-2(1d)): Child-transcript kill (`child` flushes `[Nested 2, manage_subagents(
    // kill, [nested])]` in Poll 2 before `nested` flushes `[Deep 2]` in Poll 3, or both in Poll 2).
    for same_poll in [false, true] {
        let case = format!("R4-2(1d) child_kill same_poll={same_poll}");
        let temp = home::Home::empty();
        let (mut adapter, reader) = session_with_deep(&temp, true);
        append_steps(&temp, "child", &[message_step("nested", "Nested 1")]);
        assert_eq!(
            poll_and_restore(&mut adapter, &reader),
            ["nested completed: Nested 1"],
            "{case}"
        );
        append_steps(&temp, "child", &[message_step("nested", "Nested 2")]);
        append_steps(
            &temp,
            "child",
            &tool_steps("manage_subagents", &kill_nested, "Killed."),
        );
        if same_poll {
            append_steps(&temp, "nested", &[message_step("deep", "Deep 2")]);
            assert_eq!(
                poll_and_restore(&mut adapter, &reader),
                ["deep completed: Deep 2", "nested completed: Nested 2"],
                "{case}"
            );
        } else {
            assert_eq!(
                poll_and_restore(&mut adapter, &reader),
                ["deep stopped", "nested completed: Nested 2"],
                "{case}"
            );
            append_steps(&temp, "nested", &[message_step("deep", "Deep 2")]);
            assert_eq!(
                poll_and_restore(&mut adapter, &reader),
                ["deep completed: Deep 2"],
                "{case}"
            );
        }
        assert_eq!(
            LiveStop::KillAll.feed(&mut adapter, "stop-child"),
            ["child stopped"],
            "{case}"
        );
        append_steps(&temp, "parent", &LiveStop::KillAll.steps());
        assert_eq!(poll_and_restore(&mut adapter, &reader), [""; 0], "{case}");
        assert_nothing_runs(&mut adapter, &reader, &temp, &case);
    }
}

#[test]
fn unawaited_direct_answer_cancels_subsequent_wake_across_stop_orders() {
    let more_child = json!({ "Recipient": "child", "Message": "Turn 2" });
    let send_child = tool_steps("send_message", &more_child, "Sent.");

    // Case 2a (R4-2(2a)): Popped live `Interrupt` inserts `child` into `stopped_while_idle`,
    // Poll 3 flushes `parent: [Child 2]` (recording direct debt), Poll 4 flushes `child:
    // [Nested 2]` -> cancels debt and emits no spurious `child stopped`.
    let temp = home::Home::empty();
    let (mut adapter, reader) = session_with_nested(&temp, true);
    append_steps(&temp, "parent", &[message_step("child", "Child 1")]);
    assert_eq!(
        poll_and_restore(&mut adapter, &reader),
        ["child completed: Child 1"]
    );
    assert_eq!(
        LiveStop::Interrupt.feed(&mut adapter, "stop-1"),
        ["nested stopped"]
    );
    assert_eq!(poll_and_restore(&mut adapter, &reader), [""; 0]);
    append_steps(&temp, "parent", &[message_step("child", "Child 2")]);
    assert_eq!(
        poll_and_restore(&mut adapter, &reader),
        ["child completed: Child 2"]
    );
    append_steps(&temp, "child", &[message_step("nested", "Nested 2")]);
    assert_eq!(
        poll_and_restore(&mut adapter, &reader),
        ["nested completed: Nested 2"]
    );
    // Turning around and resuming `child` in Turn 2 clears any direct debt cleanly.
    append_steps(&temp, "parent", &LiveStop::Interrupt.steps());
    assert_eq!(poll_and_restore(&mut adapter, &reader), [""; 0]);
    feed_live_tool(
        &mut adapter,
        "parent",
        "send-child-t2",
        "send_message",
        &more_child,
        "Sent.",
    );
    let _ = drain_events(&mut adapter);
    append_steps(&temp, "parent", &send_child);
    assert_eq!(poll_and_restore(&mut adapter, &reader), [""; 0]);
    assert_eq!(
        LiveStop::KillAll.feed(&mut adapter, "stop-2"),
        ["child stopped"]
    );
    append_steps(&temp, "parent", &LiveStop::KillAll.steps());
    assert_eq!(poll_and_restore(&mut adapter, &reader), [""; 0]);
    assert_nothing_runs(&mut adapter, &reader, &temp, "R4-2(2a) popped interrupt");

    // Case 2b (R4-2(2b)): Flushed live `KillAll`: Poll 2 flushes `parent: [Child 2, KillAll]`
    // (both split poll and same poll with mixed `idle_report_step`).
    for same_poll_idle in [false, true] {
        let case = format!("R4-2(2b) flushed_kill_all same_poll_idle={same_poll_idle}");
        let temp = home::Home::empty();
        let (mut adapter, reader) = session_with_nested(&temp, true);
        append_steps(&temp, "parent", &[message_step("child", "Child 1")]);
        assert_eq!(
            poll_and_restore(&mut adapter, &reader),
            ["child completed: Child 1"],
            "{case}"
        );
        assert_eq!(
            LiveStop::KillAll.feed(&mut adapter, "stop-1"),
            ["nested stopped"],
            "{case}"
        );
        let child_2 = if same_poll_idle {
            idle_report_step("child", "Child 2")
        } else {
            message_step("child", "Child 2")
        };
        append_steps(&temp, "parent", &[child_2]);
        append_steps(&temp, "parent", &LiveStop::KillAll.steps());
        if same_poll_idle {
            append_steps(&temp, "child", &[message_step("nested", "Nested 2")]);
            assert_eq!(
                poll_and_restore(&mut adapter, &reader),
                ["nested completed: Nested 2", "child completed: Child 2"],
                "{case}"
            );
        } else {
            assert_eq!(
                poll_and_restore(&mut adapter, &reader),
                ["child completed: Child 2"],
                "{case}"
            );
            append_steps(&temp, "child", &[message_step("nested", "Nested 2")]);
            assert_eq!(
                poll_and_restore(&mut adapter, &reader),
                ["nested completed: Nested 2"],
                "{case}"
            );
        }
        assert_nothing_runs(&mut adapter, &reader, &temp, &case);
    }

    // Case 2c (R4-2(2c)): Unread live `KillAll`: Poll 2 flushes `parent: [Child 2]`, Poll 3
    // flushes `child: [Nested 2]` (must cancel debt rather than inserting `child` into
    // `transcript_running`), Poll 4 flushes `parent: [KillAll]` -> emits no `child stopped`.
    let temp = home::Home::empty();
    let (mut adapter, reader) = session_with_nested(&temp, true);
    append_steps(&temp, "parent", &[message_step("child", "Child 1")]);
    assert_eq!(
        poll_and_restore(&mut adapter, &reader),
        ["child completed: Child 1"]
    );
    assert_eq!(
        LiveStop::KillAll.feed(&mut adapter, "stop-1"),
        ["nested stopped"]
    );
    append_steps(&temp, "parent", &[message_step("child", "Child 2")]);
    assert_eq!(
        poll_and_restore(&mut adapter, &reader),
        ["child completed: Child 2"]
    );
    append_steps(&temp, "child", &[message_step("nested", "Nested 2")]);
    assert_eq!(
        poll_and_restore(&mut adapter, &reader),
        ["nested completed: Nested 2"]
    );
    append_steps(&temp, "parent", &LiveStop::KillAll.steps());
    assert_eq!(poll_and_restore(&mut adapter, &reader), [""; 0]);
    assert_nothing_runs(&mut adapter, &reader, &temp, "R4-2(2c) unread KillAll");

    // Case 2d (R4-2(2d)): Transcript-only `Interrupt` and left-out `KillAll`: Poll 2 flushes
    // `parent: [Child 2, stop]` converting same-poll direct debt into persisted debt, Poll 3
    // flushes `child: [Nested 2]` -> emits no spurious `child stopped`.
    for left_out_kill_all in [false, true] {
        let case = format!("R4-2(2d) left_out_kill_all={left_out_kill_all}");
        let temp = home::Home::empty();
        let (mut adapter, reader) = session_with_nested(&temp, true);
        append_steps(&temp, "parent", &[message_step("child", "Child 1")]);
        assert_eq!(
            poll_and_restore(&mut adapter, &reader),
            ["child completed: Child 1"],
            "{case}"
        );
        append_steps(&temp, "parent", &[message_step("child", "Child 2")]);
        if left_out_kill_all {
            feed_live_text(&mut adapter, "parent", 20);
            append_steps(&temp, "parent", &LiveStop::KillAll.steps());
        } else {
            append_steps(&temp, "parent", &LiveStop::Interrupt.steps());
        }
        assert_eq!(
            poll_and_restore(&mut adapter, &reader),
            ["nested stopped", "child completed: Child 2"],
            "{case}"
        );
        append_steps(&temp, "child", &[message_step("nested", "Nested 2")]);
        assert_eq!(
            poll_and_restore(&mut adapter, &reader),
            ["nested completed: Nested 2"],
            "{case}"
        );
        assert_nothing_runs(&mut adapter, &reader, &temp, &case);
    }
}

#[test]
fn stale_pre_clear_deep_answer_does_not_stop_post_clear_nested_while_new_turn2_child_still_wakes() {
    let start = json!({ "Role": "W", "Prompt": "Go" });
    let more_child_t1 = json!({ "Recipient": "child", "Message": "Turn 1" });
    let more_child_t2 = json!({ "Recipient": "child", "Message": "Turn 2" });
    let more_nested_t2 = json!({ "Recipient": "nested", "Message": "Turn 2 nested" });
    let send_child_t1 = tool_steps("send_message", &more_child_t1, "Sent.");
    let send_child_t2 = tool_steps("send_message", &more_child_t2, "Sent.");
    let send_nested_t2 = tool_steps("send_message", &more_nested_t2, "Sent.");

    // Case 1 (R4-3(1)): Popped Turn 1 `Interrupt_1` + Turn 2 `Send(child, T2)` + `child:
    // [Send(nested, T2), Nested 2]` (without resuming `deep`) + Turn 2 live `KillAll_2` ->
    // Poll 3 flushes stale Turn 1 `nested: [Deep 1]` -> must not trigger Turn 2 `nested stopped`.
    let temp = home::Home::empty();
    let (mut adapter, reader) = session_with_deep(&temp, true);
    assert_eq!(
        LiveStop::Interrupt.feed(&mut adapter, "stop-1"),
        ["deep stopped", "nested stopped", "child stopped"]
    );
    assert_eq!(poll_and_restore(&mut adapter, &reader), [""; 0]);
    send_prompt(&mut adapter, "p2", "Go on");
    let _ = drain_events(&mut adapter);
    feed_live_tool(
        &mut adapter,
        "parent",
        "send-child-t2",
        "send_message",
        &more_child_t2,
        "Sent.",
    );
    let _ = drain_events(&mut adapter);
    append_steps(&temp, "child", &send_nested_t2);
    append_steps(&temp, "child", &[message_step("nested", "Nested 2")]);
    assert_eq!(
        poll_and_restore(&mut adapter, &reader),
        ["nested completed: Nested 2"]
    );
    assert_eq!(
        LiveStop::KillAll.feed(&mut adapter, "stop-2"),
        ["child stopped"]
    );
    append_steps(&temp, "nested", &[message_step("deep", "Deep 1")]);
    assert_eq!(
        poll_and_restore(&mut adapter, &reader),
        ["deep completed: Deep 1"]
    );
    append_steps(&temp, "parent", &LiveStop::Interrupt.steps());
    append_steps(&temp, "parent", &send_child_t2);
    append_steps(&temp, "parent", &LiveStop::KillAll.steps());
    assert_eq!(poll_and_restore(&mut adapter, &reader), [""; 0]);
    assert_nothing_runs(
        &mut adapter,
        &reader,
        &temp,
        "R4-3(1) popped T1 + KillAll_2",
    );

    // Case 2 (R4-3(2)): Unpopped Turn 1 `Interrupt_1` (where `nested` was idle in Turn 1, `deep`
    // running) + Turn 2 `Send(child, T2)` + `child: [Send(nested, T2), Nested 2]` (NO Turn 2 stop)
    // -> Poll 3 flushes stale Turn 1 `nested: [Deep 1]` -> Poll 4 `parent` flushes through
    // `Interrupt_1` + `Send(child, T2)` -> must not emit a stale `nested stopped`.
    let temp = home::Home::empty();
    let (mut adapter, reader) = session_with_deep(&temp, true);
    append_steps(&temp, "child", &[message_step("nested", "Nested 1")]);
    assert_eq!(
        poll_and_restore(&mut adapter, &reader),
        ["nested completed: Nested 1"]
    );
    feed_live_tool(
        &mut adapter,
        "parent",
        "send-child-t1",
        "send_message",
        &more_child_t1,
        "Sent.",
    );
    let _ = drain_events(&mut adapter);
    assert_eq!(
        LiveStop::Interrupt.feed(&mut adapter, "stop-1"),
        ["deep stopped", "child stopped"]
    );
    assert_eq!(poll_and_restore(&mut adapter, &reader), [""; 0]);
    send_prompt(&mut adapter, "p2", "Go on");
    let _ = drain_events(&mut adapter);
    feed_live_tool(
        &mut adapter,
        "parent",
        "send-child-t2",
        "send_message",
        &more_child_t2,
        "Sent.",
    );
    let _ = drain_events(&mut adapter);
    append_steps(&temp, "child", &send_nested_t2);
    append_steps(&temp, "child", &[message_step("nested", "Nested 2")]);
    assert_eq!(
        poll_and_restore(&mut adapter, &reader),
        ["nested completed: Nested 2"]
    );
    append_steps(&temp, "nested", &[message_step("deep", "Deep 1")]);
    assert_eq!(
        poll_and_restore(&mut adapter, &reader),
        ["deep completed: Deep 1"]
    );
    append_steps(&temp, "parent", &send_child_t1);
    append_steps(&temp, "parent", &LiveStop::Interrupt.steps());
    append_steps(&temp, "parent", &send_child_t2);
    assert_eq!(poll_and_restore(&mut adapter, &reader), [""; 0]);
    assert_eq!(
        LiveStop::KillAll.feed(&mut adapter, "stop-final"),
        ["child stopped"]
    );
    append_steps(&temp, "parent", &LiveStop::KillAll.steps());
    assert_eq!(poll_and_restore(&mut adapter, &reader), [""; 0]);
    assert_nothing_runs(
        &mut adapter,
        &reader,
        &temp,
        "R4-3(2) unpopped T1 no T2 stop",
    );

    // Case 3 (R4-3(3)): Same as Case 1 except `nested` is still in `running_nested` at Turn 2's
    // `KillAll_2` (`balance = 1, post_clear = true`), Poll 3 flushes `child: [Nested 2]`
    // (`balance = 0, post_clear = true`), Poll 4 flushes stale Turn 1 `nested: [Deep 1]` -> must
    // not bump balance `0 -> 1` or emit spurious `nested stopped`.
    let temp = home::Home::empty();
    let (mut adapter, reader) = session_with_deep(&temp, true);
    assert_eq!(
        LiveStop::Interrupt.feed(&mut adapter, "stop-1"),
        ["deep stopped", "nested stopped", "child stopped"]
    );
    assert_eq!(poll_and_restore(&mut adapter, &reader), [""; 0]);
    send_prompt(&mut adapter, "p2", "Go on");
    let _ = drain_events(&mut adapter);
    feed_live_tool(
        &mut adapter,
        "parent",
        "send-child-t2",
        "send_message",
        &more_child_t2,
        "Sent.",
    );
    let _ = drain_events(&mut adapter);
    append_steps(&temp, "child", &send_nested_t2);
    assert_eq!(poll_and_restore(&mut adapter, &reader), [""; 0]);
    assert_eq!(
        LiveStop::KillAll.feed(&mut adapter, "stop-2"),
        ["nested stopped", "child stopped"]
    );
    append_steps(&temp, "child", &[message_step("nested", "Nested 2")]);
    assert_eq!(
        poll_and_restore(&mut adapter, &reader),
        ["nested completed: Nested 2"]
    );
    append_steps(&temp, "nested", &[message_step("deep", "Deep 1")]);
    assert_eq!(
        poll_and_restore(&mut adapter, &reader),
        ["deep completed: Deep 1"]
    );
    append_steps(&temp, "parent", &LiveStop::Interrupt.steps());
    append_steps(&temp, "parent", &send_child_t2);
    append_steps(&temp, "parent", &LiveStop::KillAll.steps());
    assert_eq!(poll_and_restore(&mut adapter, &reader), [""; 0]);
    assert_nothing_runs(
        &mut adapter,
        &reader,
        &temp,
        "R4-3(3) post_clear run ignores stale T1 Deep 1",
    );

    // Case 4 (R4-3 part 2): Brand-new child `deep_new` newly started by `is_cleared_later`
    // `nested` during Turn 2 — both discovered before Turn 2 `KillAll_2` and discovered after
    // Turn 2 `KillAll_2` — still yields `child_is_post_clear == true` and wakes/stops `nested`.
    for discover_after_kill in [false, true] {
        let case = format!("R4-3(new_child) discover_after_kill={discover_after_kill}");
        let temp = home::Home::empty();
        let (mut adapter, reader) = session_with_nested(&temp, false);
        append_steps(&temp, "parent", &[message_step("child", "Child 1")]);
        assert_eq!(
            poll_and_restore(&mut adapter, &reader),
            ["child completed: Child 1"],
            "{case}"
        );
        assert_eq!(
            LiveStop::Interrupt.feed(&mut adapter, "stop-1"),
            [""; 0],
            "{case}"
        );
        assert_eq!(poll_and_restore(&mut adapter, &reader), [""; 0], "{case}");
        send_prompt(&mut adapter, "p2", "Go on");
        let _ = drain_events(&mut adapter);
        feed_live_tool(
            &mut adapter,
            "parent",
            "send-child-t2",
            "send_message",
            &more_child_t2,
            "Sent.",
        );
        let _ = drain_events(&mut adapter);
        append_steps(&temp, "child", &send_nested_t2);
        append_steps(&temp, "child", &[message_step("nested", "Nested 2")]);
        if !discover_after_kill {
            append_steps(
                &temp,
                "nested",
                &tool_steps("invoke_subagent", &start, &started_output("deep_new")),
            );
            append_steps(&temp, "deep_new", &[message_step("nested", "Go")]);
            assert_eq!(
                poll_and_restore(&mut adapter, &reader),
                ["deep_new started", "nested completed: Nested 2"],
                "{case}"
            );
            assert_eq!(
                LiveStop::KillAll.feed(&mut adapter, "stop-2"),
                ["deep_new stopped", "child stopped"],
                "{case}"
            );
            append_steps(&temp, "nested", &[message_step("deep_new", "New 1")]);
            assert_eq!(
                poll_and_restore(&mut adapter, &reader),
                ["deep_new completed: New 1", "nested stopped"],
                "{case}"
            );
        } else {
            assert_eq!(
                poll_and_restore(&mut adapter, &reader),
                ["nested completed: Nested 2"],
                "{case}"
            );
            assert_eq!(
                LiveStop::KillAll.feed(&mut adapter, "stop-2"),
                ["child stopped"],
                "{case}"
            );
            append_steps(
                &temp,
                "nested",
                &tool_steps("invoke_subagent", &start, &started_output("deep_new")),
            );
            append_steps(&temp, "deep_new", &[message_step("nested", "Go")]);
            assert_eq!(
                poll_and_restore(&mut adapter, &reader),
                ["deep_new started", "deep_new stopped"],
                "{case}"
            );
            append_steps(&temp, "nested", &[message_step("deep_new", "New 1")]);
            assert_eq!(
                poll_and_restore(&mut adapter, &reader),
                ["deep_new completed: New 1", "nested stopped"],
                "{case}"
            );
        }
        append_steps(&temp, "parent", &LiveStop::Interrupt.steps());
        append_steps(&temp, "parent", &send_child_t2);
        append_steps(&temp, "parent", &LiveStop::KillAll.steps());
        assert_eq!(poll_and_restore(&mut adapter, &reader), [""; 0], "{case}");
        assert_nothing_runs(&mut adapter, &reader, &temp, &case);
    }
}

#[test]
fn split_poll_steer_flushed_before_live_interrupt_and_stop_notice_keeps_pre_interrupt_completion() {
    let more_child = json!({ "Recipient": "child", "Message": "Turn 2" });
    for use_idle_report in [false, true] {
        let case = format!("R4-4 steer_before_interrupt use_idle_report={use_idle_report}");
        let temp = home::Home::empty();
        let (mut adapter, reader) = session_with_nested(&temp, true);
        append_steps(&temp, "parent", &[message_step("child", "Bye")]);
        assert_eq!(
            poll_and_restore(&mut adapter, &reader),
            ["child completed: Bye"],
            "{case}"
        );
        // Live steer flushed in Poll 2 BEFORE live `Interrupt` fires.
        let steer = send_prompt(&mut adapter, "steer", "Steer");
        let _ = drain_events(&mut adapter);
        append_steps(
            &temp,
            "parent",
            &[json!({ "type": "USER_INPUT", "status": "DONE", "content": "Steer" })],
        );
        assert_eq!(poll_and_restore(&mut adapter, &reader), [""; 0], "{case}");
        assert_eq!(
            interrupt_prompts(&mut adapter, &[steer]),
            ["nested stopped"],
            "{case}"
        );

        // Poll 3 reads trailing `STOPPED_NOTICE` while `Interrupt` is still at `unread_live[0]`:
        // must consume `unread_live[0]` via `handle_transcript_interrupt` (leaving `child` in
        // `stopped_while_idle`, NOT `stopped_subagents`, and leaving no stale `PoppedInterrupt`).
        append_steps(
            &temp,
            "parent",
            &[json!({ "type": "SYSTEM_MESSAGE", "status": "DONE", "content": STOPPED_NOTICE })],
        );
        assert_eq!(poll_and_restore(&mut adapter, &reader), [""; 0], "{case}");

        // Poll 4: pre-interrupt wake `Nested 2` emits `child stopped` and records `child` in
        // `interrupted_subagents` (and `woken_for_idle_report`).
        let nested_done = if use_idle_report {
            idle_report_step("nested", "Done")
        } else {
            message_step("nested", "Done")
        };
        append_steps(&temp, "child", &[nested_done]);
        assert_eq!(
            poll_and_restore(&mut adapter, &reader),
            ["nested completed: Done", "child stopped"],
            "{case}"
        );

        // Poll 5: pre-interrupt Run 2 completion `Child 2` must NOT be dropped.
        let child_after = if use_idle_report {
            idle_report_step("child", "After")
        } else {
            message_step("child", "After")
        };
        append_steps(&temp, "parent", &[child_after]);
        assert_eq!(
            poll_and_restore(&mut adapter, &reader),
            ["child completed: After"],
            "{case}"
        );

        // Turn 2 starts with `Prompt 2`, resumes `child` via left-out `send_message`, and ends
        // with a transcript-only `STOPPED_NOTICE`: must emit `child stopped` (proving no stale
        // `PoppedInterrupt` remained from Poll 3).
        send_prompt(&mut adapter, "p2", "Prompt 2");
        let _ = drain_events(&mut adapter);
        feed_live_text(&mut adapter, "parent", 20);
        append_steps(
            &temp,
            "parent",
            &[json!({ "type": "USER_INPUT", "status": "DONE", "content": "Prompt 2" })],
        );
        append_steps(
            &temp,
            "parent",
            &tool_steps("send_message", &more_child, "Sent."),
        );
        assert_eq!(poll_and_restore(&mut adapter, &reader), [""; 0], "{case}");
        append_steps(
            &temp,
            "parent",
            &[
                json!({ "type": "USER_INPUT", "status": "DONE", "content": "Prompt 3" }),
                json!({ "type": "SYSTEM_MESSAGE", "status": "DONE", "content": STOPPED_NOTICE }),
            ],
        );
        assert_eq!(
            poll_and_restore(&mut adapter, &reader),
            ["child stopped"],
            "{case}"
        );
        assert_nothing_runs(&mut adapter, &reader, &temp, &case);
    }
}

#[test]
fn pre_clear_left_out_send_nested_does_not_leak_running_subagents_across_split_or_active_turn2() {
    let more_nested_t1 = json!({ "Recipient": "nested", "Message": "T1" });
    let more_child_t2 = json!({ "Recipient": "child", "Message": "T2" });
    let more_nested_t2 = json!({ "Recipient": "nested", "Message": "T2 nested" });
    let kill_child = json!({ "Action": "kill", "ConversationIds": ["child"] });
    let send_nested_t1 = tool_steps("send_message", &more_nested_t1, "Sent.");
    let send_child_t2 = tool_steps("send_message", &more_child_t2, "Sent.");
    let send_nested_t2 = tool_steps("send_message", &more_nested_t2, "Sent.");

    // Bug 1 Trace A (split poll, Turn 2 `nested` idle): Poll 3a flushes ONLY left-out Turn 1
    // `Send(nested, T1)` before `Prompt 2` / `Send(child, T2)`, then live `KillAll_2` fires
    // while Turn 2 `nested` is idle -> must not emit a spurious live `nested stopped`, and
    // Poll 3b flushing Turn 1 stop + Turn 2 steps must also emit no spurious `nested stopped`.
    for popped_turn1 in [false, true] {
        let case = format!("bug1_trace_a popped_turn1={popped_turn1}");
        let temp = home::Home::empty();
        let (mut adapter, reader) = session_with_nested(&temp, false);
        append_steps(&temp, "parent", &[message_step("child", "Child 1")]);
        assert_eq!(
            poll_and_restore(&mut adapter, &reader),
            ["child completed: Child 1"],
            "{case}"
        );
        if popped_turn1 {
            assert_eq!(
                LiveStop::Interrupt.feed(&mut adapter, "stop-1"),
                [""; 0],
                "{case}"
            );
            assert_eq!(poll_and_restore(&mut adapter, &reader), [""; 0], "{case}");
        }
        send_prompt(&mut adapter, "p2", "Go on");
        let _ = drain_events(&mut adapter);
        feed_live_tool(
            &mut adapter,
            "parent",
            "send-child-t2",
            "send_message",
            &more_child_t2,
            "Sent.",
        );
        let _ = drain_events(&mut adapter);
        append_steps(&temp, "child", &send_nested_t2);
        append_steps(&temp, "child", &[message_step("nested", "Nested 2")]);
        assert_eq!(
            poll_and_restore(&mut adapter, &reader),
            ["nested completed: Nested 2"],
            "{case}"
        );
        // Poll 3a: only left-out Turn 1 `Send(nested, T1)` flushes.
        feed_live_text(&mut adapter, "parent", 20);
        append_steps(&temp, "parent", &send_nested_t1);
        assert_eq!(poll_and_restore(&mut adapter, &reader), [""; 0], "{case}");
        // Live `KillAll_2` while `nested` is idle must emit only `child stopped`.
        assert_eq!(
            LiveStop::KillAll.feed(&mut adapter, "stop-2"),
            ["child stopped"],
            "{case}"
        );
        // Poll 3b: remaining parent steps flush without emitting a spurious `nested stopped`.
        append_steps(&temp, "parent", &LiveStop::Interrupt.steps());
        append_steps(&temp, "parent", &send_child_t2);
        append_steps(&temp, "parent", &LiveStop::KillAll.steps());
        assert_eq!(poll_and_restore(&mut adapter, &reader), [""; 0], "{case}");
        assert_nothing_runs(&mut adapter, &reader, &temp, &case);
    }

    // Bug 1 Trace B (Turn 2 `nested` still in `running_nested` during `parent` flush): covers
    // popped live `Interrupt_1`, transcript-only `Interrupt_1`, and left-out Turn 1 `Kill(child)`
    // (`stop_parent_subagent`). After `Nested 2` finishes, `nested` must not be stuck in
    // `running_subagents`, so a later `KillAll_2` emits only `child stopped`.
    #[derive(Debug, Clone, Copy)]
    enum Turn1Stop {
        PoppedInterrupt,
        TranscriptOnlyInterrupt,
        LeftOutKillChild,
    }
    for kind in [
        Turn1Stop::PoppedInterrupt,
        Turn1Stop::TranscriptOnlyInterrupt,
        Turn1Stop::LeftOutKillChild,
    ] {
        let case = format!("bug1_trace_b kind={kind:?}");
        let temp = home::Home::empty();
        let (mut adapter, reader) = session_with_nested(&temp, false);
        append_steps(&temp, "parent", &[message_step("child", "Child 1")]);
        assert_eq!(
            poll_and_restore(&mut adapter, &reader),
            ["child completed: Child 1"],
            "{case}"
        );
        if matches!(kind, Turn1Stop::PoppedInterrupt) {
            assert_eq!(
                LiveStop::Interrupt.feed(&mut adapter, "stop-1"),
                [""; 0],
                "{case}"
            );
            assert_eq!(poll_and_restore(&mut adapter, &reader), [""; 0], "{case}");
        }
        send_prompt(&mut adapter, "p2", "Go on");
        let _ = drain_events(&mut adapter);
        feed_live_tool(
            &mut adapter,
            "parent",
            "send-child-t2",
            "send_message",
            &more_child_t2,
            "Sent.",
        );
        let _ = drain_events(&mut adapter);
        // Turn 2 `nested` stays in `running_nested` during Poll 3.
        append_steps(&temp, "child", &send_nested_t2);
        assert_eq!(poll_and_restore(&mut adapter, &reader), [""; 0], "{case}");
        feed_live_text(&mut adapter, "parent", 30);
        append_steps(&temp, "parent", &send_nested_t1);
        match kind {
            Turn1Stop::PoppedInterrupt | Turn1Stop::TranscriptOnlyInterrupt => {
                append_steps(&temp, "parent", &LiveStop::Interrupt.steps());
            }
            Turn1Stop::LeftOutKillChild => {
                append_steps(
                    &temp,
                    "parent",
                    &tool_steps("manage_subagents", &kill_child, "Killed."),
                );
                append_steps(
                    &temp,
                    "parent",
                    &[json!({ "type": "USER_INPUT", "status": "DONE", "content": "Go on" })],
                );
            }
        }
        append_steps(&temp, "parent", &send_child_t2);
        assert_eq!(poll_and_restore(&mut adapter, &reader), [""; 0], "{case}");
        append_steps(&temp, "child", &[message_step("nested", "Nested 2")]);
        assert_eq!(
            poll_and_restore(&mut adapter, &reader),
            ["nested completed: Nested 2"],
            "{case}"
        );
        assert_eq!(
            LiveStop::KillAll.feed(&mut adapter, "stop-2"),
            ["child stopped"],
            "{case}"
        );
        append_steps(&temp, "parent", &LiveStop::KillAll.steps());
        assert_eq!(poll_and_restore(&mut adapter, &reader), [""; 0], "{case}");
        assert_nothing_runs(&mut adapter, &reader, &temp, &case);
    }
}

#[test]
fn parent_resumed_nested_answered_before_child_kill_still_emits_stopped_on_deep_wake() {
    // Bug 2: `parent` resumes idle `nested` (`transcript_running`), then `child` flushes
    // `[Nested 2, manage_subagents(kill, [nested])]` while `Deep 2` also woke `nested` before the
    // kill (split-poll and same-poll). `Nested 2` consumed `transcript_running` (net balance 0,
    // not -1), so `Deep 2` must bump `0 -> 1` and emit `nested stopped`.
    let more_nested = json!({ "Recipient": "nested", "Message": "Work" });
    let send_nested = tool_steps("send_message", &more_nested, "Sent.");
    let kill_nested = json!({ "Action": "kill", "ConversationIds": ["nested"] });

    for same_poll in [false, true] {
        let case = format!("bug2_parent_resumed_nested_child_kill same_poll={same_poll}");
        let temp = home::Home::empty();
        let (mut adapter, reader) = session_with_deep(&temp, true);
        append_steps(&temp, "child", &[message_step("nested", "Nested 1")]);
        assert_eq!(
            poll_and_restore(&mut adapter, &reader),
            ["nested completed: Nested 1"],
            "{case}"
        );
        feed_live_tool(
            &mut adapter,
            "parent",
            "send-nested-work",
            "send_message",
            &more_nested,
            "Sent.",
        );
        let _ = drain_events(&mut adapter);
        append_steps(&temp, "parent", &send_nested);
        assert_eq!(poll_and_restore(&mut adapter, &reader), [""; 0], "{case}");

        append_steps(&temp, "child", &[message_step("nested", "Nested 2")]);
        append_steps(
            &temp,
            "child",
            &tool_steps("manage_subagents", &kill_nested, "Killed."),
        );
        if same_poll {
            append_steps(&temp, "nested", &[message_step("deep", "Deep 2")]);
            assert_eq!(
                poll_and_restore(&mut adapter, &reader),
                [
                    "deep completed: Deep 2",
                    "nested completed: Nested 2",
                    "nested stopped",
                ],
                "{case}"
            );
        } else {
            assert_eq!(
                poll_and_restore(&mut adapter, &reader),
                ["deep stopped", "nested completed: Nested 2"],
                "{case}"
            );
            append_steps(&temp, "nested", &[message_step("deep", "Deep 2")]);
            assert_eq!(
                poll_and_restore(&mut adapter, &reader),
                ["deep completed: Deep 2", "nested stopped"],
                "{case}"
            );
        }
        assert_eq!(
            LiveStop::KillAll.feed(&mut adapter, "stop-child"),
            ["child stopped"],
            "{case}"
        );
        append_steps(&temp, "parent", &LiveStop::KillAll.steps());
        assert_eq!(poll_and_restore(&mut adapter, &reader), [""; 0], "{case}");
        assert_nothing_runs(&mut adapter, &reader, &temp, &case);
    }
}

#[test]
fn unawaited_direct_debt_survives_same_turn_resume_and_counts_exact_wakes() {
    let start = json!({ "Role": "W", "Prompt": "Go" });
    let more_child = json!({ "Recipient": "child", "Message": "Run 2" });
    let send_child = tool_steps("send_message", &more_child, "Sent.");

    // Bug 3 Case A: `[Child 2, Send(child, "Run 2"), Child 3, KillAll]` flushed before lagged
    // `child: [Nested 2]` (both split-poll and same-poll) must preserve `Child 2`'s direct debt
    // across `Send(child, "Run 2")` and emit no spurious `child stopped`.
    for same_poll in [false, true] {
        let case = format!("bug3_same_turn_resume same_poll={same_poll}");
        let temp = home::Home::empty();
        let (mut adapter, reader) = session_with_nested(&temp, true);
        append_steps(&temp, "parent", &[message_step("child", "Child 1")]);
        assert_eq!(
            poll_and_restore(&mut adapter, &reader),
            ["child completed: Child 1"],
            "{case}"
        );
        feed_live_tool(
            &mut adapter,
            "parent",
            "send-child-r2",
            "send_message",
            &more_child,
            "Sent.",
        );
        let _ = drain_events(&mut adapter);
        assert_eq!(
            LiveStop::KillAll.feed(&mut adapter, "stop-1"),
            ["nested stopped", "child stopped"],
            "{case}"
        );
        append_steps(&temp, "parent", &[message_step("child", "Child 2")]);
        append_steps(&temp, "parent", &send_child);
        append_steps(&temp, "parent", &[message_step("child", "Child 3")]);
        append_steps(&temp, "parent", &LiveStop::KillAll.steps());
        if same_poll {
            append_steps(&temp, "child", &[message_step("nested", "Nested 2")]);
            assert_eq!(
                poll_and_restore(&mut adapter, &reader),
                [
                    "nested completed: Nested 2",
                    "child completed: Child 2",
                    "child completed: Child 3",
                ],
                "{case}"
            );
        } else {
            assert_eq!(
                poll_and_restore(&mut adapter, &reader),
                ["child completed: Child 2", "child completed: Child 3"],
                "{case}"
            );
            append_steps(&temp, "child", &[message_step("nested", "Nested 2")]);
            assert_eq!(
                poll_and_restore(&mut adapter, &reader),
                ["nested completed: Nested 2"],
                "{case}"
            );
        }
        assert_nothing_runs(&mut adapter, &reader, &temp, &case);
    }

    // Bug 3 Case B: `parent` flushes `[Child 2, Send(child, "Run 2")]` -> `child` flushes lagged
    // `Nested 2` while `child` is running `"Run 2"` (must consume `Child 2`'s debt!) -> `parent`
    // flushes `[Child 3, KillAll]` -> a SECOND child `nested_b` flushes `NestedB 1` that genuinely
    // woke `child` after `Child 3` -> must still emit `child stopped`.
    let temp = home::Home::empty();
    let (mut adapter, reader) = session_with_nested(&temp, true);
    append_steps(
        &temp,
        "child",
        &tool_steps("invoke_subagent", &start, &started_output("nested_b")),
    );
    append_steps(&temp, "nested_b", &[message_step("child", "Go")]);
    append_steps(&temp, "parent", &[message_step("child", "Child 1")]);
    assert_eq!(
        poll_and_restore(&mut adapter, &reader),
        ["nested_b started", "child completed: Child 1"]
    );
    feed_live_tool(
        &mut adapter,
        "parent",
        "send-child-r2",
        "send_message",
        &more_child,
        "Sent.",
    );
    let _ = drain_events(&mut adapter);
    assert_eq!(
        LiveStop::KillAll.feed(&mut adapter, "stop-1"),
        ["nested stopped", "nested_b stopped", "child stopped"]
    );
    append_steps(&temp, "parent", &[message_step("child", "Child 2")]);
    append_steps(&temp, "parent", &send_child);
    assert_eq!(
        poll_and_restore(&mut adapter, &reader),
        ["child completed: Child 2"]
    );
    append_steps(&temp, "child", &[message_step("nested", "Nested 2")]);
    assert_eq!(
        poll_and_restore(&mut adapter, &reader),
        ["nested completed: Nested 2"]
    );
    append_steps(&temp, "parent", &[message_step("child", "Child 3")]);
    append_steps(&temp, "parent", &LiveStop::KillAll.steps());
    assert_eq!(
        poll_and_restore(&mut adapter, &reader),
        ["child completed: Child 3"]
    );
    append_steps(&temp, "child", &[message_step("nested_b", "NestedB 1")]);
    assert_eq!(
        poll_and_restore(&mut adapter, &reader),
        ["nested_b completed: NestedB 1", "child stopped"]
    );
    assert_nothing_runs(
        &mut adapter,
        &reader,
        &temp,
        "Bug 3 Case B debt consumed while running",
    );

    // Multi-wake direct debt: 1 unawaited `Child 2` cancels only the 1st wake (`Nested 2`), so a
    // 2nd pre-stop wake (`NestedB 1`) still emits `child stopped`.
    let temp = home::Home::empty();
    let (mut adapter, reader) = session_with_nested(&temp, true);
    append_steps(
        &temp,
        "child",
        &tool_steps("invoke_subagent", &start, &started_output("nested_b")),
    );
    append_steps(&temp, "nested_b", &[message_step("child", "Go")]);
    append_steps(&temp, "parent", &[message_step("child", "Child 1")]);
    assert_eq!(
        poll_and_restore(&mut adapter, &reader),
        ["nested_b started", "child completed: Child 1"]
    );
    assert_eq!(
        LiveStop::KillAll.feed(&mut adapter, "stop-1"),
        ["nested stopped", "nested_b stopped"]
    );
    append_steps(&temp, "parent", &[message_step("child", "Child 2")]);
    append_steps(&temp, "parent", &LiveStop::KillAll.steps());
    assert_eq!(
        poll_and_restore(&mut adapter, &reader),
        ["child completed: Child 2"]
    );
    append_steps(&temp, "child", &[message_step("nested", "Nested 2")]);
    assert_eq!(
        poll_and_restore(&mut adapter, &reader),
        ["nested completed: Nested 2"]
    );
    append_steps(&temp, "child", &[message_step("nested_b", "NestedB 1")]);
    assert_eq!(
        poll_and_restore(&mut adapter, &reader),
        ["nested_b completed: NestedB 1", "child stopped"]
    );
    assert_nothing_runs(&mut adapter, &reader, &temp, "multi-wake direct debt");
}

#[test]
fn stale_turn1_child_ignored_after_turn2_resume_flushes_and_unstopped_or_inflight_child_wakes() {
    let start = json!({ "Role": "W", "Prompt": "Go" });
    let more_child_t2 = json!({ "Recipient": "child", "Message": "Turn 2" });
    let more_nested_t2 = json!({ "Recipient": "nested", "Message": "Turn 2 nested" });
    let send_child_t2 = tool_steps("send_message", &more_child_t2, "Sent.");
    let send_nested_t2 = tool_steps("send_message", &more_nested_t2, "Sent.");

    // Bug 4 (nested `nested` <- `deep`): `parent` flushes `[Prompt 2, STOPPED_NOTICE,
    // Send(child, T2)]` BEFORE Turn 2 `KillAll_2`, then lagged Turn 1 `nested: [Deep 1]` arrives
    // (both Case A: after `KillAll_2` flushes, and Case B: while `KillAll_2` is still unread) ->
    // must NOT emit spurious Turn 2 `nested stopped`.
    for kill_flushed_first in [true, false] {
        let case = format!("bug4_nested kill_flushed_first={kill_flushed_first}");
        let temp = home::Home::empty();
        let (mut adapter, reader) = session_with_deep(&temp, true);
        assert_eq!(
            LiveStop::Interrupt.feed(&mut adapter, "stop-1"),
            ["deep stopped", "nested stopped", "child stopped"],
            "{case}"
        );
        assert_eq!(poll_and_restore(&mut adapter, &reader), [""; 0], "{case}");
        send_prompt(&mut adapter, "p2", "Go on");
        let _ = drain_events(&mut adapter);
        feed_live_tool(
            &mut adapter,
            "parent",
            "send-child-t2",
            "send_message",
            &more_child_t2,
            "Sent.",
        );
        let _ = drain_events(&mut adapter);
        append_steps(&temp, "child", &send_nested_t2);
        append_steps(&temp, "child", &[message_step("nested", "Nested 2")]);
        assert_eq!(
            poll_and_restore(&mut adapter, &reader),
            ["nested completed: Nested 2"],
            "{case}"
        );
        // Poll 4: `parent` flushes Turn 2 resume before Turn 2 `KillAll_2`.
        append_steps(&temp, "parent", &LiveStop::Interrupt.steps());
        append_steps(&temp, "parent", &send_child_t2);
        assert_eq!(poll_and_restore(&mut adapter, &reader), [""; 0], "{case}");
        assert_eq!(
            LiveStop::KillAll.feed(&mut adapter, "stop-2"),
            ["child stopped"],
            "{case}"
        );
        if kill_flushed_first {
            append_steps(&temp, "parent", &LiveStop::KillAll.steps());
            assert_eq!(poll_and_restore(&mut adapter, &reader), [""; 0], "{case}");
            append_steps(&temp, "nested", &[message_step("deep", "Deep 1")]);
            assert_eq!(
                poll_and_restore(&mut adapter, &reader),
                ["deep completed: Deep 1"],
                "{case}"
            );
        } else {
            append_steps(&temp, "nested", &[message_step("deep", "Deep 1")]);
            assert_eq!(
                poll_and_restore(&mut adapter, &reader),
                ["deep completed: Deep 1"],
                "{case}"
            );
            append_steps(&temp, "parent", &LiveStop::KillAll.steps());
            assert_eq!(poll_and_restore(&mut adapter, &reader), [""; 0], "{case}");
        }
        assert_nothing_runs(&mut adapter, &reader, &temp, &case);
    }

    // Bug 4 (direct `child` <- `nested`): Turn 1 `Interrupt_1` stops `child` + `nested`; Turn 2
    // `parent` flushes `[Prompt 2, STOPPED_NOTICE, Send(child, T2), Child 2]` (`nested` never
    // resumed); Turn 2 `KillAll_2` + lagged Turn 1 `child: [Nested 1]` (flushed or unread
    // `KillAll_2`) must NOT emit spurious Turn 2 `child stopped`.
    for kill_flushed_first in [true, false] {
        let case = format!("bug4_direct kill_flushed_first={kill_flushed_first}");
        let temp = home::Home::empty();
        let (mut adapter, reader) = session_with_nested(&temp, true);
        assert_eq!(
            LiveStop::Interrupt.feed(&mut adapter, "stop-1"),
            ["nested stopped", "child stopped"],
            "{case}"
        );
        assert_eq!(poll_and_restore(&mut adapter, &reader), [""; 0], "{case}");
        send_prompt(&mut adapter, "p2", "Go on");
        let _ = drain_events(&mut adapter);
        feed_live_tool(
            &mut adapter,
            "parent",
            "send-child-t2",
            "send_message",
            &more_child_t2,
            "Sent.",
        );
        let _ = drain_events(&mut adapter);
        append_steps(&temp, "parent", &LiveStop::Interrupt.steps());
        append_steps(&temp, "parent", &send_child_t2);
        append_steps(&temp, "parent", &[message_step("child", "Child 2")]);
        assert_eq!(
            poll_and_restore(&mut adapter, &reader),
            ["child completed: Child 2"],
            "{case}"
        );
        assert_eq!(
            LiveStop::KillAll.feed(&mut adapter, "stop-2"),
            [""; 0],
            "{case}"
        );
        if kill_flushed_first {
            append_steps(&temp, "parent", &LiveStop::KillAll.steps());
            assert_eq!(poll_and_restore(&mut adapter, &reader), [""; 0], "{case}");
            append_steps(&temp, "child", &[message_step("nested", "Nested 1")]);
            assert_eq!(
                poll_and_restore(&mut adapter, &reader),
                ["nested completed: Nested 1"],
                "{case}"
            );
        } else {
            append_steps(&temp, "child", &[message_step("nested", "Nested 1")]);
            assert_eq!(
                poll_and_restore(&mut adapter, &reader),
                ["nested completed: Nested 1"],
                "{case}"
            );
            append_steps(&temp, "parent", &LiveStop::KillAll.steps());
            assert_eq!(poll_and_restore(&mut adapter, &reader), [""; 0], "{case}");
        }
        assert_nothing_runs(&mut adapter, &reader, &temp, &case);
    }

    // Coverage gap: brand-new `deep_new` started while `Send(child, T2)` is still in flight in
    // `pending_calls` (`pending_cleared_cut_off_nested`) still wakes `nested` in Turn 2.
    let temp = home::Home::empty();
    let (mut adapter, reader) = session_with_nested(&temp, false);
    append_steps(&temp, "parent", &[message_step("child", "Child 1")]);
    assert_eq!(
        poll_and_restore(&mut adapter, &reader),
        ["child completed: Child 1"]
    );
    assert_eq!(LiveStop::Interrupt.feed(&mut adapter, "stop-1"), [""; 0]);
    assert_eq!(poll_and_restore(&mut adapter, &reader), [""; 0]);
    send_prompt(&mut adapter, "p2", "Go on");
    let _ = drain_events(&mut adapter);
    // Start `send_message(child)` live WITHOUT finishing it yet (`pending_calls`).
    feed_json(
        &mut adapter,
        &json!({
            "jsonrpc": "2.0",
            "method": "session/update",
            "params": {
                "sessionId": "parent",
                "update": {
                    "sessionUpdate": "tool_call",
                    "toolCallId": "send-child-inflight",
                    "name": "send_message",
                    "title": "send_message",
                    "kind": "other",
                    "status": "in_progress",
                    "rawInput": more_child_t2,
                }
            }
        }),
    );
    let _ = drain_events(&mut adapter);
    append_steps(&temp, "child", &send_nested_t2);
    append_steps(&temp, "child", &[message_step("nested", "Nested 2")]);
    append_steps(
        &temp,
        "nested",
        &tool_steps("invoke_subagent", &start, &started_output("deep_new")),
    );
    append_steps(&temp, "deep_new", &[message_step("nested", "Go")]);
    assert_eq!(
        poll_and_restore(&mut adapter, &reader),
        ["deep_new started", "nested completed: Nested 2"]
    );
    // Now `deep_new` completes while `Send(child, T2)` is still in flight -> wakes `nested`.
    append_steps(&temp, "nested", &[message_step("deep_new", "New 1")]);
    assert_eq!(
        poll_and_restore(&mut adapter, &reader),
        ["deep_new completed: New 1"]
    );
    feed_json(
        &mut adapter,
        &json!({
            "jsonrpc": "2.0",
            "method": "session/update",
            "params": {
                "sessionId": "parent",
                "update": {
                    "sessionUpdate": "tool_call_update",
                    "toolCallId": "send-child-inflight",
                    "status": "completed",
                    "rawOutput": { "output": "Sent." },
                }
            }
        }),
    );
    let _ = drain_events(&mut adapter);
    assert_eq!(
        LiveStop::KillAll.feed(&mut adapter, "stop-2"),
        ["nested stopped", "child stopped"]
    );
    append_steps(&temp, "parent", &LiveStop::Interrupt.steps());
    append_steps(&temp, "parent", &send_child_t2);
    append_steps(&temp, "parent", &LiveStop::KillAll.steps());
    assert_eq!(poll_and_restore(&mut adapter, &reader), [""; 0]);
    assert_nothing_runs(
        &mut adapter,
        &reader,
        &temp,
        "deep_new under pending_cleared_cut_off_nested wakes nested",
    );

    // Coverage gap: unstopped Turn 1 `deep` still running across a non-interrupted Turn 2
    // boundary (`Prompt 2` + `Send(child, T2)` -> `Send(nested, T2)` + `Nested 2`) still wakes
    // `nested` when `Deep 2` completes.
    let temp = home::Home::empty();
    let (mut adapter, reader) = session_with_deep(&temp, true);
    append_steps(&temp, "child", &[message_step("nested", "Nested 1")]);
    append_steps(&temp, "parent", &[message_step("child", "Child 1")]);
    assert_eq!(
        poll_and_restore(&mut adapter, &reader),
        ["nested completed: Nested 1", "child completed: Child 1"]
    );
    send_prompt(&mut adapter, "p2", "Next turn");
    let _ = drain_events(&mut adapter);
    feed_live_tool(
        &mut adapter,
        "parent",
        "send-child-t2",
        "send_message",
        &more_child_t2,
        "Sent.",
    );
    let _ = drain_events(&mut adapter);
    append_steps(&temp, "child", &send_nested_t2);
    append_steps(&temp, "child", &[message_step("nested", "Nested 2")]);
    assert_eq!(
        poll_and_restore(&mut adapter, &reader),
        ["nested completed: Nested 2"]
    );
    // Unstopped Turn 1 `deep` finishes `Deep 2` -> must wake `nested` into `running_nested`.
    append_steps(&temp, "nested", &[message_step("deep", "Deep 2")]);
    assert_eq!(
        poll_and_restore(&mut adapter, &reader),
        ["deep completed: Deep 2"]
    );
    assert_eq!(
        LiveStop::KillAll.feed(&mut adapter, "stop-final"),
        ["nested stopped", "child stopped"]
    );
    append_steps(
        &temp,
        "parent",
        &[json!({ "type": "USER_INPUT", "status": "DONE", "content": "Next turn" })],
    );
    append_steps(&temp, "parent", &send_child_t2);
    append_steps(&temp, "parent", &LiveStop::KillAll.steps());
    assert_eq!(poll_and_restore(&mut adapter, &reader), [""; 0]);
    assert_nothing_runs(
        &mut adapter,
        &reader,
        &temp,
        "unstopped Turn 1 deep across non-interrupted Turn 2 still wakes nested",
    );
}

/// A parent transcript-only `manage_subagents` `kill_all` or `kill` (omitted from live output,
/// read via `finish_child_work` or via `poll_child_work` after a later live text step) after
/// `child` already completed stops still-running and parent-resumed descendants deepest-first
/// without double-emitting stops that `events.rs` emitted in the same step for running direct
/// Subagents, and emits no extra `Stopped` for already-finished or out-of-subtree Subagents.
#[test]
fn parent_transcript_only_stop_after_child_completed_stops_nested_once() {
    let start = json!({ "Role": "W", "Prompt": "Go" });
    let start_finished = json!({ "Role": "F", "Prompt": "Finish" });
    let start_sibling = json!({ "Role": "S", "Prompt": "Sibling" });
    let start_after = json!({ "Role": "After", "Prompt": "After" });
    let more_nested = json!({ "Recipient": "nested", "Message": "More" });
    let send_nested = tool_steps("send_message", &more_nested, "Sent.");

    let setup_idle_child = |temp: &home::Home, nested_running: bool, case: &str| {
        let (mut adapter, reader) = session_with_nested(temp, nested_running);
        append_steps(temp, "parent", &[message_step("child", "Bye")]);
        assert_eq!(
            poll_and_restore(&mut adapter, &reader),
            ["child completed: Bye"],
            "{case}"
        );
        (adapter, reader)
    };

    let poll_omitted_steps = |adapter: &mut AgyAdapter,
                              reader: &AgyReader,
                              via_finish: bool,
                              expected: &[&str],
                              case: &str| {
        let polled = if via_finish {
            lifecycle_with_answers(&adapter.finish_child_work(reader).unwrap())
        } else {
            assert_eq!(
                poll_and_restore(adapter, reader),
                [""; 0],
                "poll_child_work waits until live output moves past omitted stop: {case}"
            );
            feed_live_text(adapter, "parent", 40);
            poll_and_restore(adapter, reader)
        };
        assert_eq!(polled, expected, "{case}");
        assert_eq!(poll_and_restore(adapter, reader), [""; 0], "{case}");
    };

    let assert_omitted_stop = |adapter: &mut AgyAdapter,
                               reader: &AgyReader,
                               temp: &home::Home,
                               stop: LiveStop,
                               via_finish: bool,
                               expected: &[&str],
                               case: &str| {
        append_steps(temp, "parent", &stop.steps());
        poll_omitted_steps(adapter, reader, via_finish, expected, case);
    };

    // Case 1: direct repro from #845 — `session_with_nested(&temp, true)` + `child` completed
    // `"Bye"` + parent transcript-only `KillAll` or `Kill(["child"])` via both
    // `finish_child_work` and `poll_child_work` after a later live text step.
    for stop in [LiveStop::KillAll, LiveStop::Kill] {
        for via_finish in [true, false] {
            let case = format!("direct repro, {stop:?}, via_finish {via_finish}");
            let temp = home::Home::empty();
            let (mut adapter, reader) = setup_idle_child(&temp, true, &case);

            assert_omitted_stop(
                &mut adapter,
                &reader,
                &temp,
                stop,
                via_finish,
                &["nested stopped"],
                &case,
            );
            // `nested` was removed from `running_nested`/`running_subagents` and cut off from
            // later root `send_message` calls.
            message_from_parent(&mut adapter, &temp, "nested");
            assert_eq!(poll_and_restore(&mut adapter, &reader), [""; 0], "{case}");
            assert_nothing_runs(&mut adapter, &reader, &temp, &case);
        }
    }

    // Case 2: deepest-first descendant ordering (`deep` -> `nested`), already-finished Subagents
    // (`child`, `done`, `finished`), and an out-of-subtree running direct `sibling` (with
    // `sibling_nested`), verifying `kill_all` does not double-emit `sibling stopped` (which
    // `Mapper::manage_subagents` emits in the same step) while `kill(["child"])` leaves `sibling`
    // and `sibling_nested` running.
    for stop in [LiveStop::KillAll, LiveStop::Kill] {
        for via_finish in [true, false] {
            let case = format!("subtree and finished, {stop:?}, via_finish {via_finish}");
            let temp = home::Home::empty();
            let (mut adapter, reader) = session_with_nested(&temp, true);

            append_steps(
                &temp,
                "nested",
                &tool_steps("invoke_subagent", &start, &started_output("deep")),
            );
            append_steps(
                &temp,
                "nested",
                &tool_steps("invoke_subagent", &start, &started_output("done")),
            );
            append_steps(&temp, "nested", &[message_step("done", "Finished")]);

            feed_live_tool(
                &mut adapter,
                "parent",
                "start-finished",
                "invoke_subagent",
                &start_finished,
                "",
            );
            feed_live_tool(
                &mut adapter,
                "parent",
                "start-sibling",
                "invoke_subagent",
                &start_sibling,
                "",
            );
            let _ = drain_events(&mut adapter);
            append_steps(
                &temp,
                "parent",
                &tool_steps(
                    "invoke_subagent",
                    &start_finished,
                    &started_output("finished"),
                ),
            );
            append_steps(&temp, "parent", &[message_step("finished", "All done")]);
            append_steps(
                &temp,
                "parent",
                &tool_steps(
                    "invoke_subagent",
                    &start_sibling,
                    &started_output("sibling"),
                ),
            );
            append_steps(
                &temp,
                "sibling",
                &tool_steps("invoke_subagent", &start, &started_output("sibling_nested")),
            );
            assert_eq!(
                poll_and_restore(&mut adapter, &reader),
                [
                    "finished started",
                    "sibling started",
                    "sibling_nested started",
                    "deep started",
                    "done started",
                    "done completed: Finished",
                    "finished completed: All done",
                ],
                "{case}"
            );

            append_steps(&temp, "parent", &[message_step("child", "Bye")]);
            assert_eq!(
                poll_and_restore(&mut adapter, &reader),
                ["child completed: Bye"],
                "{case}"
            );

            let expected: &[&str] = match stop {
                LiveStop::KillAll => &[
                    "deep stopped",
                    "nested stopped",
                    "sibling_nested stopped",
                    "sibling stopped",
                ],
                LiveStop::Kill => &["deep stopped", "nested stopped"],
                LiveStop::Interrupt => unreachable!(),
            };
            assert_omitted_stop(
                &mut adapter,
                &reader,
                &temp,
                stop,
                via_finish,
                expected,
                &case,
            );

            if stop == LiveStop::Kill {
                assert_eq!(
                    LiveStop::KillAll.feed(&mut adapter, "cleanup"),
                    ["sibling_nested stopped", "sibling stopped"],
                    "{case}"
                );
                append_steps(&temp, "parent", &LiveStop::KillAll.steps());
                assert_eq!(poll_and_restore(&mut adapter, &reader), [""; 0], "{case}");
            }
            assert_nothing_runs(&mut adapter, &reader, &temp, &case);
        }
    }

    // Case 3: parent-resumed nested Subagent (`resumed_nested`) under already-idle `child`, both
    // when the parent's `send_message` was polled earlier and when it was omitted in the same poll.
    for stop in [LiveStop::KillAll, LiveStop::Kill] {
        for polled_send in [true, false] {
            for via_finish in [true, false] {
                let case = format!(
                    "resumed_nested, {stop:?}, polled_send {polled_send}, via_finish {via_finish}"
                );
                let temp = home::Home::empty();
                let (mut adapter, reader) = setup_idle_child(&temp, false, &case);
                if polled_send {
                    message_from_parent(&mut adapter, &temp, "nested");
                    assert_eq!(poll_and_restore(&mut adapter, &reader), [""; 0], "{case}");
                } else {
                    append_steps(&temp, "parent", &send_nested);
                }

                assert_omitted_stop(
                    &mut adapter,
                    &reader,
                    &temp,
                    stop,
                    via_finish,
                    &["nested stopped"],
                    &case,
                );
                assert_nothing_runs(&mut adapter, &reader, &temp, &case);
            }
        }
    }

    // Case 4: unread live `kill_all` already reported `nested stopped` live ahead of a left-out
    // parent `kill(["child"])` in the transcript — must read past both stops (proved by `child2`
    // starting after them) without emitting a second `nested stopped`.
    for via_finish in [true, false] {
        let case = format!("unread live kill_all guard, via_finish {via_finish}");
        let temp = home::Home::empty();
        let (mut adapter, reader) = setup_idle_child(&temp, true, &case);
        append_steps(&temp, "parent", &LiveStop::Kill.steps());
        assert_eq!(
            LiveStop::KillAll.feed(&mut adapter, "live-kill-all"),
            ["nested stopped"],
            "{case}"
        );
        append_steps(&temp, "parent", &LiveStop::KillAll.steps());
        append_steps(
            &temp,
            "parent",
            &tool_steps("invoke_subagent", &start_after, &started_output("child2")),
        );
        poll_omitted_steps(
            &mut adapter,
            &reader,
            via_finish,
            &["child2 started"],
            &case,
        );
        assert_eq!(
            LiveStop::KillAll.feed(&mut adapter, "cleanup"),
            ["child2 stopped"],
            "{case}"
        );
        append_steps(&temp, "parent", &LiveStop::KillAll.steps());
        assert_eq!(poll_and_restore(&mut adapter, &reader), [""; 0], "{case}");
        assert_nothing_runs(&mut adapter, &reader, &temp, &case);
    }

    // Case 5: unread `nested` start discovered via `register_messaged_starts` (`messaged_with_start`)
    // when `child` already completed and `parent` has omitted `send_message("nested")` + omitted
    // `KillAll` / `Kill(["child"])` in the same poll.
    for stop in [LiveStop::KillAll, LiveStop::Kill] {
        for via_finish in [true, false] {
            let case = format!("messaged_with_start, {stop:?}, via_finish {via_finish}");
            let temp = home::Home::empty();
            let reader = temp.reader();
            let (mut adapter, _) = open_session("1.6.4", None, "parent");
            feed_live_tool(
                &mut adapter,
                "parent",
                "call",
                "invoke_subagent",
                &start,
                "",
            );
            let _ = drain_events(&mut adapter);
            append_steps(
                &temp,
                "parent",
                &tool_steps("invoke_subagent", &start, &started_output("child")),
            );
            append_steps(&temp, "child", &[message_step("parent", "Go")]);
            assert_eq!(
                poll_and_restore(&mut adapter, &reader),
                ["child started"],
                "{case}"
            );
            append_steps(&temp, "parent", &[message_step("child", "Bye")]);
            assert_eq!(
                poll_and_restore(&mut adapter, &reader),
                ["child completed: Bye"],
                "{case}"
            );

            append_steps(
                &temp,
                "child",
                &tool_steps("invoke_subagent", &start, &started_output("nested")),
            );
            append_steps(&temp, "parent", &send_nested);
            assert_omitted_stop(
                &mut adapter,
                &reader,
                &temp,
                stop,
                via_finish,
                &["nested started", "nested stopped"],
                &case,
            );
            assert_nothing_runs(&mut adapter, &reader, &temp, &case);
        }
    }
}

/// Finding 1.1 of #903 (`already-popped-interrupt-recuts-off-nested`):
/// `handle_transcript_interrupt` must not skip a later Turn's unread live `Prompt("P2")` and
/// steal Turn 2's live `Interrupt 2` just because an earlier Turn's delayed steer `"S1"` is still
/// in `pending_parent_prompts`.
#[test]
fn handle_transcript_interrupt_does_not_skip_later_turn_prompt_to_steal_interrupt() {
    let start = json!({ "Role": "W", "Prompt": "Go" });
    let pre_child = json!({ "Recipient": "child", "Message": "Pre" });
    let more_child = json!({ "Recipient": "child", "Message": "Turn 2" });
    let more_child_3 = json!({ "Recipient": "child", "Message": "Turn 3" });
    let more_nested2 = json!({ "Recipient": "nested2", "Message": "Turn 3 nested2" });
    let send_pre_child = tool_steps("send_message", &pre_child, "Sent.");
    let send_child = tool_steps("send_message", &more_child, "Sent.");
    let send_child_3 = tool_steps("send_message", &more_child_3, "Sent.");
    let send_nested2 = tool_steps("send_message", &more_nested2, "Sent.");
    let canceled_planner = json!({
        "type": "PLANNER_RESPONSE",
        "status": "CANCELED",
        "content": "partial",
        "tool_calls": []
    });

    for notice_form in [false, true] {
        for with_turn_3_nested2 in [false, true] {
            let case =
                format!("case 1.1 notice_form={notice_form} turn3_nested2={with_turn_3_nested2}");
            let temp = home::Home::empty();
            let (mut adapter, reader) = session_with_nested(&temp, false);
            append_steps(&temp, "parent", &[message_step("child", "Bye")]);
            assert_eq!(
                poll_and_restore(&mut adapter, &reader),
                ["child completed: Bye"],
                "{case}"
            );

            // Turn 1: steer `Prompt("S1")` + live `send_pre(child)`, ending without a live
            // `Interrupt` (transcript-only interrupt in Turn 1).
            let s1 = send_prompt(&mut adapter, "s1", "S1");
            let _ = drain_events(&mut adapter);
            feed_live_tool(
                &mut adapter,
                "parent",
                "send-pre",
                "send_message",
                &pre_child,
                "Sent.",
            );
            feed_json(
                &mut adapter,
                &json!({ "jsonrpc": "2.0", "id": s1, "result": { "stopReason": "end_turn" } }),
            );
            let _ = drain_events(&mut adapter);

            // Turn 2: live `Prompt("P2")` + left-out `send_message(child)` + live `Interrupt 2`.
            let p2 = send_prompt(&mut adapter, "p2", "P2");
            let _ = drain_events(&mut adapter);
            assert_eq!(
                interrupt_prompts(&mut adapter, &[p2]),
                ["child stopped"],
                "{case}"
            );

            if with_turn_3_nested2 {
                // Turn 3: live `Prompt("P3")` + live `send_child_3` -> `child` starts `nested2`
                // and finishes `"New done"`, followed by live `send_message(nested2)`.
                send_prompt(&mut adapter, "p3", "P3");
                let _ = drain_events(&mut adapter);
                feed_live_tool(
                    &mut adapter,
                    "parent",
                    "resume-child-3",
                    "send_message",
                    &more_child_3,
                    "Sent.",
                );
                let _ = drain_events(&mut adapter);
                append_steps(
                    &temp,
                    "child",
                    &tool_steps("invoke_subagent", &start, &started_output("nested2")),
                );
                append_steps(&temp, "child", &[message_step("nested2", "New done")]);
                assert_eq!(
                    poll_and_restore(&mut adapter, &reader),
                    ["nested2 started", "nested2 completed: New done"],
                    "{case}"
                );
                feed_live_tool(
                    &mut adapter,
                    "parent",
                    "msg-nested2",
                    "send_message",
                    &more_nested2,
                    "Sent.",
                );
                let _ = drain_events(&mut adapter);
            }

            // Poll 3 flushes Turn 1 (`[send_pre, CANCELED, USER_INPUT("S1")]` or
            // `[send_pre, USER_INPUT("S1"), STOPPED_NOTICE]`) before `"P2"` flushes.
            append_steps(&temp, "parent", &send_pre_child);
            if notice_form {
                append_steps(
                    &temp,
                    "parent",
                    &[
                        prompt_step("S1"),
                        json!({
                            "type": "SYSTEM_MESSAGE",
                            "status": "DONE",
                            "content": STOPPED_NOTICE
                        }),
                    ],
                );
            } else {
                append_steps(&temp, "parent", std::slice::from_ref(&canceled_planner));
                append_steps(&temp, "parent", &[prompt_step("S1")]);
            }
            assert_eq!(poll_and_restore(&mut adapter, &reader), [""; 0], "{case}");

            // Poll 4 flushes Turn 2 (`[USER_INPUT("P2"), left-out send_message(child),
            // USER_INPUT("P3"), STOPPED_NOTICE]`) plus Turn 3 calls when present.
            append_steps(&temp, "parent", &[prompt_step("P2")]);
            append_steps(&temp, "parent", &send_child);
            append_steps(
                &temp,
                "parent",
                &[
                    prompt_step("P3"),
                    json!({
                        "type": "SYSTEM_MESSAGE",
                        "status": "DONE",
                        "content": STOPPED_NOTICE
                    }),
                ],
            );
            if with_turn_3_nested2 {
                append_steps(&temp, "parent", &send_child_3);
                append_steps(&temp, "parent", &send_nested2);
            }
            feed_live_text(&mut adapter, "parent", 40);
            assert_eq!(
                poll_and_restore(&mut adapter, &reader),
                [""; 0],
                "{case}: Poll 4 must not emit duplicate child stopped"
            );

            if with_turn_3_nested2 {
                assert_eq!(
                    LiveStop::KillAll.feed(&mut adapter, "final"),
                    ["nested2 stopped", "child stopped"],
                    "{case}: Turn 3 nested2 must remain active and not be cut off"
                );
                append_steps(&temp, "parent", &LiveStop::KillAll.steps());
                assert_eq!(poll_and_restore(&mut adapter, &reader), [""; 0], "{case}");
            }
            assert_nothing_runs(&mut adapter, &reader, &temp, &case);
        }
    }

    // Sibling of Case 1.1 where Turn 1's live `send_pre` targets `child2`, so live `Interrupt 2`
    // only reports `child2 stopped` (not `child stopped`): Poll 4's Turn 2 left-out
    // `send_message(child)` must be settled as `child stopped` once at `[P3, STOPPED_NOTICE]`
    // rather than staying stuck running in `running_subagents`.
    let temp = home::Home::empty();
    let (mut adapter, reader) = session_with_nested(&temp, false);
    let start_child2 = json!({ "Role": "W2", "Prompt": "Go 2" });
    let pre_child2 = json!({ "Recipient": "child2", "Message": "Pre 2" });
    let send_pre_child2 = tool_steps("send_message", &pre_child2, "Sent.");
    feed_live_tool(
        &mut adapter,
        "parent",
        "start-child2",
        "invoke_subagent",
        &start_child2,
        &started_output("child2"),
    );
    assert_eq!(lifecycle(&drain_events(&mut adapter)), ["child2 started"]);
    append_steps(
        &temp,
        "parent",
        &tool_steps("invoke_subagent", &start_child2, &started_output("child2")),
    );
    append_steps(&temp, "parent", &[message_step("child", "Bye")]);
    append_steps(&temp, "parent", &[message_step("child2", "Bye 2")]);
    assert_eq!(
        poll_and_restore(&mut adapter, &reader),
        ["child completed: Bye", "child2 completed: Bye 2"]
    );
    let s1 = send_prompt(&mut adapter, "s1", "S1");
    let _ = drain_events(&mut adapter);
    feed_live_tool(
        &mut adapter,
        "parent",
        "send-pre-2",
        "send_message",
        &pre_child2,
        "Sent.",
    );
    feed_json(
        &mut adapter,
        &json!({ "jsonrpc": "2.0", "id": s1, "result": { "stopReason": "end_turn" } }),
    );
    let _ = drain_events(&mut adapter);
    let p2 = send_prompt(&mut adapter, "p2", "P2");
    let _ = drain_events(&mut adapter);
    assert_eq!(interrupt_prompts(&mut adapter, &[p2]), ["child2 stopped"]);
    append_steps(&temp, "parent", &send_pre_child2);
    append_steps(&temp, "parent", std::slice::from_ref(&canceled_planner));
    append_steps(&temp, "parent", &[prompt_step("S1")]);
    assert_eq!(poll_and_restore(&mut adapter, &reader), [""; 0]);
    append_steps(&temp, "parent", &[prompt_step("P2")]);
    append_steps(&temp, "parent", &send_child);
    append_steps(
        &temp,
        "parent",
        &[
            prompt_step("P3"),
            json!({
                "type": "SYSTEM_MESSAGE",
                "status": "DONE",
                "content": STOPPED_NOTICE
            }),
        ],
    );
    feed_live_text(&mut adapter, "parent", 40);
    assert_eq!(
        poll_and_restore(&mut adapter, &reader),
        ["child stopped"],
        "case 1.1 untold child2 sibling: Turn 2 left-out send_message(child) must stop once"
    );
    assert_nothing_runs(&mut adapter, &reader, &temp, "case 1.1 untold sibling");
}

/// Finding 1.2 of #903 (`already-popped-interrupt-recuts-off-nested`):
/// `pass_prompt` must not match an earlier Turn's `USER_INPUT("Go on")` to a later Turn's live
/// `Prompt("Go on")` in `unread_live` while `popped_interrupts` still has an unpassed preceding
/// prompt (`"P2"`) or another `"Go on"` occurrence ahead in `pending_parent_prompts`.
#[test]
fn pass_prompt_does_not_match_earlier_prompt_to_later_turn_same_text_prompt() {
    let more_nested = json!({ "Recipient": "nested", "Message": "Turn 1 nested" });
    let send_nested = tool_steps("send_message", &more_nested, "Sent.");

    for with_left_out_nested in [false, true] {
        let case = format!("case 1.2 with_left_out_nested={with_left_out_nested}");
        let temp = home::Home::empty();
        let (mut adapter, reader) = session_with_nested(&temp, false);
        // Turn 2 live `Prompt("P2")` + live `Interrupt 2` popped in Poll 2 while Turn 1's
        // `USER_INPUT("Go on")` + `child completed: Turn 1 bye` are still unflushed.
        let p2 = send_prompt(&mut adapter, "p2", "P2");
        let _ = drain_events(&mut adapter);
        assert_eq!(
            interrupt_prompts(&mut adapter, &[p2]),
            ["child stopped"],
            "{case}"
        );
        assert_eq!(poll_and_restore(&mut adapter, &reader), [""; 0], "{case}");

        // Turn 3 sends live `Prompt("Go on")` — same text as Turn 1's unflushed prompt!
        send_prompt(&mut adapter, "p3", "Go on");
        let _ = drain_events(&mut adapter);

        // Poll 3 flushes Turn 1, Turn 2's prompt, and Turn 3's prompt + notice.
        append_steps(&temp, "parent", &[prompt_step("Go on")]);
        append_steps(&temp, "parent", &[message_step("child", "Turn 1 bye")]);
        if with_left_out_nested {
            append_steps(&temp, "parent", &send_nested);
        }
        append_steps(&temp, "parent", &[prompt_step("P2")]);
        append_steps(
            &temp,
            "parent",
            &[
                prompt_step("Go on"),
                json!({
                    "type": "SYSTEM_MESSAGE",
                    "status": "DONE",
                    "content": STOPPED_NOTICE
                }),
            ],
        );
        feed_live_text(&mut adapter, "parent", 40);
        let expected: &[&str] = if with_left_out_nested {
            &["nested stopped", "child completed: Turn 1 bye"]
        } else {
            &["child completed: Turn 1 bye"]
        };
        assert_eq!(
            poll_and_restore(&mut adapter, &reader),
            expected,
            "{case}: Turn 1's Go on must not match Turn 3's Go on and drop Turn 1 events"
        );
        assert_nothing_runs(&mut adapter, &reader, &temp, &case);
    }

    // Sibling (Spec review Bug #1): even with `popped_interrupts = [{}]` (no unpassed preceding
    // prompts) and two `Prompt("Go on")` entries in `unread_live` separated by a live call, Turn
    // 1's delayed steer `USER_INPUT("Go on")` must not match Turn 2's `unread_live[0]` while
    // Turn 2's `USER_INPUT("Go on")` is still ahead in `pending_parent_prompts`.
    {
        let temp = home::Home::empty();
        let (mut adapter, reader) = session_with_nested(&temp, true);
        let start_other = json!({ "Role": "W", "Prompt": "Other" });
        feed_live_tool(
            &mut adapter,
            "parent",
            "invoke-other",
            "invoke_subagent",
            &start_other,
            "",
        );
        let _ = drain_events(&mut adapter);
        append_steps(
            &temp,
            "parent",
            &tool_steps("invoke_subagent", &start_other, &started_output("other")),
        );
        append_steps(&temp, "other", &[message_step("parent", "Other")]);
        append_steps(&temp, "parent", &[message_step("other", "Other 1")]);
        assert_eq!(
            poll_and_restore(&mut adapter, &reader),
            ["other started", "other completed: Other 1"]
        );

        let more_other_1 = json!({ "Recipient": "other", "Message": "Other T1" });
        let more_other_2 = json!({ "Recipient": "other", "Message": "Other T2" });
        let send_other_1 = tool_steps("send_message", &more_other_1, "Sent.");
        let send_other_2 = tool_steps("send_message", &more_other_2, "Sent.");
        feed_live_tool(
            &mut adapter,
            "parent",
            "send-other-1",
            "send_message",
            &more_other_1,
            "Sent.",
        );
        let _ = drain_events(&mut adapter);
        append_steps(&temp, "parent", &send_other_1);
        append_steps(&temp, "parent", &[message_step("other", "Other T1 done")]);
        assert_eq!(
            poll_and_restore(&mut adapter, &reader),
            ["other completed: Other T1 done"]
        );

        // Turn 1 live Interrupt 1 fires and pops (`popped_interrupts = [{}]`,
        // `interrupted_subagents = {child}`).
        let p1 = send_prompt(&mut adapter, "p1", "Start");
        let _ = drain_events(&mut adapter);
        append_steps(&temp, "parent", &[prompt_step("Start")]);
        assert_eq!(
            interrupt_prompts(&mut adapter, &[p1]),
            ["nested stopped", "child stopped"]
        );
        assert_eq!(poll_and_restore(&mut adapter, &reader), [""; 0]);

        // Turn 2 sends `Prompt("Go on")` + `send_other_2`; Turn 3 sends `Prompt("Go on")`
        // (`unread_live = [Prompt("Go on"), send_other_2, Prompt("Go on")]`).
        send_prompt(&mut adapter, "p2", "Go on");
        let _ = drain_events(&mut adapter);
        feed_live_tool(
            &mut adapter,
            "parent",
            "send-other-2",
            "send_message",
            &more_other_2,
            "Sent.",
        );
        let _ = drain_events(&mut adapter);
        send_prompt(&mut adapter, "p3", "Go on");
        let _ = drain_events(&mut adapter);

        // Poll 3 flushes Turn 1 `[USER_INPUT("Go on"), child completed: Turn 1 bye]` + Turn 2
        // `[USER_INPUT("Go on"), STOPPED_NOTICE, send_other_2]`.
        append_steps(
            &temp,
            "parent",
            &[
                prompt_step("Go on"),
                message_step("child", "Turn 1 bye"),
                prompt_step("Go on"),
                json!({
                    "type": "SYSTEM_MESSAGE",
                    "status": "DONE",
                    "content": STOPPED_NOTICE
                }),
            ],
        );
        append_steps(&temp, "parent", &send_other_2);
        feed_live_text(&mut adapter, "parent", 40);
        assert_eq!(
            poll_and_restore(&mut adapter, &reader),
            ["child completed: Turn 1 bye"],
            "Turn 1 delayed steer Go on must not cross popped interrupt into Turn 2's Go on"
        );
        assert_eq!(
            LiveStop::KillAll.feed(&mut adapter, "final"),
            ["other stopped"]
        );
        append_steps(&temp, "parent", &LiveStop::KillAll.steps());
        assert_eq!(poll_and_restore(&mut adapter, &reader), [""; 0]);
        assert_nothing_runs(&mut adapter, &reader, &temp, "pass_prompt cross-interrupt");
    }
}

/// Finding 2.1 of #903 (`unread-live-cut-off-mutation-breaks-order`):
/// `stop_live_subagents` and `record_child_cut_off` must not delete `pending_cleared_cut_off_nested`
/// ahead of an unflushed left-out ancestor resume; `is_cut_off_live` still returns `true` after
/// the later stop, while `apply_pending_cleared_under` still clears `cut_off_nested` at the
/// earlier left-out `send_child` so the valid `send_nested` runs and stops once.
#[test]
fn later_live_or_child_stop_preserves_pending_clear_for_earlier_left_out_ancestor_resume() {
    let more_child = json!({ "Recipient": "child", "Message": "Resume" });
    let more_nested = json!({ "Recipient": "nested", "Message": "More" });
    let more_nested_after_stop = json!({ "Recipient": "nested", "Message": "After stop" });
    let kill_nested = json!({ "Action": "kill", "ConversationIds": ["nested"] });
    let send_child = tool_steps("send_message", &more_child, "Sent.");
    let send_nested = tool_steps("send_message", &more_nested, "Sent.");
    let send_nested_after_stop = tool_steps("send_message", &more_nested_after_stop, "Sent.");
    let child_kill_nested = tool_steps("manage_subagents", &kill_nested, "Killed.");

    // Subcase 2.1a: live `KillAll` or `Interrupt 2` after Poll 3 (with live pre-Poll-3
    // `send_nested` after popped `Interrupt 1`, or left-out `send_nested` after `child` killed
    // `nested` and finished `"Bye"`, and with or without an intermediate Poll 3.5).
    for stop in [LiveStop::KillAll, LiveStop::Interrupt] {
        for live_send_nested in [true, false] {
            for intermediate_poll in [false, true] {
                let case = format!(
                    "case 2.1a stop={stop:?} live_send_nested={live_send_nested} \
                     intermediate_poll={intermediate_poll}"
                );
                let temp = home::Home::empty();
                let (mut adapter, reader) = session_with_nested(&temp, false);
                if live_send_nested {
                    append_steps(&temp, "parent", &[message_step("child", "Bye")]);
                    assert_eq!(
                        poll_and_restore(&mut adapter, &reader),
                        ["child completed: Bye"],
                        "{case}"
                    );
                    assert_eq!(
                        LiveStop::Interrupt.feed(&mut adapter, "stop-1"),
                        [""; 0],
                        "{case}"
                    );
                    assert_eq!(poll_and_restore(&mut adapter, &reader), [""; 0], "{case}");
                } else {
                    append_steps(&temp, "child", &child_kill_nested);
                    append_steps(&temp, "parent", &[message_step("child", "Bye")]);
                    assert_eq!(
                        poll_and_restore(&mut adapter, &reader),
                        ["child completed: Bye"],
                        "{case}"
                    );
                }

                // Turn 2: `Prompt("Go on")`, left-out `send_child` -> `child` writes
                // `send_nested` + `"After child"`, plus valid live (pre-Poll-3) or left-out
                // `send_nested`.
                let p2 = send_prompt(&mut adapter, "p2", "Go on");
                let _ = drain_events(&mut adapter);
                if live_send_nested {
                    feed_live_tool(
                        &mut adapter,
                        "parent",
                        "valid-nested",
                        "send_message",
                        &more_nested,
                        "Sent.",
                    );
                    let _ = drain_events(&mut adapter);
                }
                append_steps(&temp, "child", &send_nested);
                append_steps(&temp, "child", &[message_step("nested", "After child")]);
                assert_eq!(
                    poll_and_restore(&mut adapter, &reader),
                    ["nested completed: After child"],
                    "{case}"
                );

                // Before Poll 4 flushes `parent`, live `KillAll` or `Interrupt 2` arrives.
                // When `!live_send_nested` (no popped interrupt), `"After child"` woke `child`, so
                // the live stop reports `child stopped` immediately and Poll 4 reports only
                // `nested stopped`.
                let expected_live: &[&str] = if live_send_nested {
                    &[]
                } else {
                    &["child stopped"]
                };
                if stop == LiveStop::Interrupt {
                    assert_eq!(
                        interrupt_prompts(&mut adapter, &[p2]),
                        expected_live,
                        "{case}"
                    );
                } else {
                    assert_eq!(stop.feed(&mut adapter, "stop-2"), expected_live, "{case}");
                }
                if intermediate_poll {
                    assert_eq!(poll_and_restore(&mut adapter, &reader), [""; 0], "{case}");
                }

                // A post-stop live `send_message(nested)` must still see `is_cut_off_live == true`
                // and must NOT put `nested` into `running_subagents`.
                if stop == LiveStop::KillAll {
                    feed_live_tool(
                        &mut adapter,
                        "parent",
                        "cut-off-after-kill",
                        "send_message",
                        &more_nested_after_stop,
                        "Sent.",
                    );
                    let _ = drain_events(&mut adapter);
                }

                // Poll 4 flushes `parent`.
                if live_send_nested {
                    append_steps(&temp, "parent", &LiveStop::Interrupt.steps());
                } else {
                    append_steps(&temp, "parent", &[prompt_step("Go on")]);
                }
                append_steps(&temp, "parent", &send_child);
                append_steps(&temp, "parent", &send_nested);
                if stop == LiveStop::Interrupt {
                    append_steps(
                        &temp,
                        "parent",
                        &[
                            prompt_step("P3"),
                            json!({
                                "type": "SYSTEM_MESSAGE",
                                "status": "DONE",
                                "content": STOPPED_NOTICE
                            }),
                        ],
                    );
                } else {
                    append_steps(&temp, "parent", &stop.steps());
                    append_steps(&temp, "parent", &send_nested_after_stop);
                }
                feed_live_text(&mut adapter, "parent", 50);
                let expected_poll4: &[&str] = if live_send_nested {
                    &["nested stopped", "child stopped"]
                } else {
                    &["nested stopped"]
                };
                assert_eq!(
                    poll_and_restore(&mut adapter, &reader),
                    expected_poll4,
                    "{case}: valid Turn 2 send_nested after left-out send_child must stop once"
                );
                assert_nothing_runs(&mut adapter, &reader, &temp, &case);
            }
        }
    }

    // Subcase 2.1b: `child` kills `nested` in Poll 3.5 before `parent` flushes `[left-out
    // send_child, send_nested]` (both with and without a later `KillAll`).
    for with_kill_all in [false, true] {
        for live_send_nested in [true, false] {
            let case = format!(
                "case 2.1b with_kill_all={with_kill_all} live_send_nested={live_send_nested}"
            );
            let temp = home::Home::empty();
            let (mut adapter, reader) = session_with_nested(&temp, false);
            if live_send_nested {
                append_steps(&temp, "parent", &[message_step("child", "Bye")]);
                assert_eq!(
                    poll_and_restore(&mut adapter, &reader),
                    ["child completed: Bye"],
                    "{case}"
                );
                assert_eq!(
                    LiveStop::Interrupt.feed(&mut adapter, "stop-1"),
                    [""; 0],
                    "{case}"
                );
                assert_eq!(poll_and_restore(&mut adapter, &reader), [""; 0], "{case}");
            } else {
                append_steps(&temp, "child", &child_kill_nested);
                append_steps(&temp, "parent", &[message_step("child", "Bye")]);
                assert_eq!(
                    poll_and_restore(&mut adapter, &reader),
                    ["child completed: Bye"],
                    "{case}"
                );
            }
            send_prompt(&mut adapter, "p2", "Go on");
            let _ = drain_events(&mut adapter);
            if live_send_nested {
                feed_live_tool(
                    &mut adapter,
                    "parent",
                    "valid-nested",
                    "send_message",
                    &more_nested,
                    "Sent.",
                );
                let _ = drain_events(&mut adapter);
            }
            append_steps(&temp, "child", &send_nested);
            append_steps(&temp, "child", &[message_step("nested", "After child")]);
            assert_eq!(
                poll_and_restore(&mut adapter, &reader),
                ["nested completed: After child"],
                "{case}"
            );

            if with_kill_all {
                let expected_live: &[&str] = if live_send_nested {
                    &[]
                } else {
                    &["child stopped"]
                };
                assert_eq!(
                    LiveStop::KillAll.feed(&mut adapter, "stop-2"),
                    expected_live,
                    "{case}"
                );
            }
            // Poll 3.5: `child` kills `nested` before `parent` flushes.
            append_steps(&temp, "child", &child_kill_nested);
            assert_eq!(poll_and_restore(&mut adapter, &reader), [""; 0], "{case}");

            // Poll 4 flushes `parent`.
            if live_send_nested {
                append_steps(&temp, "parent", &LiveStop::Interrupt.steps());
            } else {
                append_steps(&temp, "parent", &[prompt_step("Go on")]);
            }
            append_steps(&temp, "parent", &send_child);
            append_steps(&temp, "parent", &send_nested);
            if with_kill_all {
                append_steps(&temp, "parent", &LiveStop::KillAll.steps());
            }
            feed_live_text(&mut adapter, "parent", 50);
            let expected: &[&str] = if with_kill_all && live_send_nested {
                &["nested stopped", "child stopped"]
            } else {
                &["nested stopped"]
            };
            assert_eq!(
                poll_and_restore(&mut adapter, &reader),
                expected,
                "{case}: child kill before parent flush must preserve Turn 2 nested stopped"
            );
            if !with_kill_all {
                assert_eq!(
                    LiveStop::KillAll.feed(&mut adapter, "cleanup"),
                    ["child stopped"],
                    "{case}: nested must stay stopped and cut off after Poll 4"
                );
                append_steps(&temp, "parent", &LiveStop::KillAll.steps());
                assert_eq!(poll_and_restore(&mut adapter, &reader), [""; 0], "{case}");
            }
            assert_nothing_runs(&mut adapter, &reader, &temp, &case);
        }
    }

    // Sibling (Spec review Bug #2): popping `Interrupt 2` with `re_cut_off_pending_clear =
    // {nested}` must not insert `nested` into `interrupted_nested` BEFORE the earlier left-out
    // `send_child` is reached; otherwise an undelivered `send_nested` ahead of `send_child` is
    // resurrected and overwrites `"After child"` with a bogus `nested stopped`.
    {
        let temp = home::Home::empty();
        let (mut adapter, reader) = session_with_nested(&temp, false);
        append_steps(
            &temp,
            "child",
            &tool_steps("manage_subagents", &kill_nested, "Killed."),
        );
        append_steps(&temp, "parent", &[message_step("child", "Bye")]);
        assert_eq!(
            poll_and_restore(&mut adapter, &reader),
            ["child completed: Bye"]
        );

        // Turn 2: left-out undelivered `send_nested`, then left-out `send_child` -> `child`
        // resumes `nested` and receives `"After child"`. Poll 2 sets `pending_cleared_cut_off_nested`.
        let p2 = send_prompt(&mut adapter, "p2", "Go on");
        let _ = drain_events(&mut adapter);
        append_steps(&temp, "child", &send_nested);
        append_steps(&temp, "child", &[message_step("nested", "After child")]);
        assert_eq!(
            poll_and_restore(&mut adapter, &reader),
            ["nested completed: After child"]
        );

        // Live `Interrupt 2` fires and pops in Poll 3 (`re_cut_off_pending_clear = {nested}`).
        // `child` was woken by `"After child"`, so `Interrupt 2` reports `child stopped` now.
        assert_eq!(interrupt_prompts(&mut adapter, &[p2]), ["child stopped"]);
        assert_eq!(poll_and_restore(&mut adapter, &reader), [""; 0]);

        // Poll 4 flushes Turn 2 `[USER_INPUT("Go on"), left-out UNDELIVERED send_nested,
        // left-out send_child]` + Turn 3 `[USER_INPUT("P3"), STOPPED_NOTICE]`.
        send_prompt(&mut adapter, "p3", "P3");
        let _ = drain_events(&mut adapter);
        append_steps(&temp, "parent", &[prompt_step("Go on")]);
        append_steps(&temp, "parent", &send_nested);
        append_steps(&temp, "parent", &send_child);
        append_steps(
            &temp,
            "parent",
            &[
                prompt_step("P3"),
                json!({
                    "type": "SYSTEM_MESSAGE",
                    "status": "DONE",
                    "content": STOPPED_NOTICE
                }),
            ],
        );
        feed_live_text(&mut adapter, "parent", 50);
        assert_eq!(
            poll_and_restore(&mut adapter, &reader),
            [""; 0],
            "popped Interrupt 2 must not resurrect undelivered send_nested ahead of send_child"
        );
        assert_nothing_runs(&mut adapter, &reader, &temp, "case 2.1 popped interrupt");
    }
}

/// Finding 2.2 of #903 (`unread-live-cut-off-mutation-breaks-order`):
/// `finish_live_call` must not eagerly steal `pending_cleared_cut_off_nested` onto a later
/// finishing live ancestor send (`send_child_2` at depth 1 or `send_nested` at depth 2), starving
/// an earlier left-out `send_child_1` ahead of a pre-Poll-3 live `send_nested` / `send_deep`.
#[test]
fn later_live_ancestor_send_does_not_steal_pending_clear_from_earlier_left_out_resume() {
    let more_child_1 = json!({ "Recipient": "child", "Message": "Resume 1" });
    let more_child_2 = json!({ "Recipient": "child", "Message": "Resume 2" });
    let more_nested = json!({ "Recipient": "nested", "Message": "More" });
    let more_nested_2 = json!({ "Recipient": "nested", "Message": "More 2" });
    let more_deep = json!({ "Recipient": "deep", "Message": "More deep" });
    let send_child_1 = tool_steps("send_message", &more_child_1, "Sent.");
    let send_child_2 = tool_steps("send_message", &more_child_2, "Sent.");
    let send_nested = tool_steps("send_message", &more_nested, "Sent.");
    let send_nested_2 = tool_steps("send_message", &more_nested_2, "Sent.");
    let send_deep = tool_steps("send_message", &more_deep, "Sent.");

    // Depth 1: left-out `send_child_1` + pre-Poll-3 live `send_nested`, followed after Poll 3 by
    // a later live `send_child_2`.
    let temp = home::Home::empty();
    let (mut adapter, reader) = session_with_nested(&temp, false);
    append_steps(&temp, "parent", &[message_step("child", "Bye")]);
    assert_eq!(
        poll_and_restore(&mut adapter, &reader),
        ["child completed: Bye"]
    );
    assert_eq!(LiveStop::Interrupt.feed(&mut adapter, "stop-1"), [""; 0]);
    assert_eq!(poll_and_restore(&mut adapter, &reader), [""; 0]);
    send_prompt(&mut adapter, "p2", "Go on");
    let _ = drain_events(&mut adapter);
    feed_live_tool(
        &mut adapter,
        "parent",
        "valid-nested",
        "send_message",
        &more_nested,
        "Sent.",
    );
    let _ = drain_events(&mut adapter);
    append_steps(&temp, "child", &send_nested);
    append_steps(&temp, "child", &[message_step("nested", "After child")]);
    assert_eq!(
        poll_and_restore(&mut adapter, &reader),
        ["nested completed: After child"]
    );
    // Later live `send_child_2` after Poll 3 must NOT steal `nested` from pending clear.
    feed_live_tool(
        &mut adapter,
        "parent",
        "later-send-child-2",
        "send_message",
        &more_child_2,
        "Sent.",
    );
    let _ = drain_events(&mut adapter);
    append_steps(&temp, "parent", &LiveStop::Interrupt.steps());
    append_steps(&temp, "parent", &send_child_1);
    append_steps(&temp, "parent", &send_nested);
    append_steps(&temp, "parent", &send_child_2);
    feed_live_text(&mut adapter, "parent", 50);
    assert_eq!(poll_and_restore(&mut adapter, &reader), [""; 0]);
    assert_eq!(
        LiveStop::KillAll.feed(&mut adapter, "final"),
        ["nested stopped", "child stopped"],
        "depth 1: later live send_child_2 must not starve left-out send_child_1"
    );
    append_steps(&temp, "parent", &LiveStop::KillAll.steps());
    assert_eq!(poll_and_restore(&mut adapter, &reader), [""; 0]);
    assert_nothing_runs(&mut adapter, &reader, &temp, "case 2.2 depth 1");

    // Depth 2: left-out `send_child_1` + pre-Poll-3 live `send_deep`, followed after Poll 3 by a
    // later live `send_nested_2`.
    let temp = home::Home::empty();
    let (mut adapter, reader) = session_with_deep(&temp, false);
    append_steps(&temp, "child", &[message_step("nested", "Nested bye")]);
    append_steps(&temp, "parent", &[message_step("child", "Bye")]);
    assert_eq!(
        poll_and_restore(&mut adapter, &reader),
        ["nested completed: Nested bye", "child completed: Bye"]
    );
    assert_eq!(LiveStop::Interrupt.feed(&mut adapter, "stop-1"), [""; 0]);
    assert_eq!(poll_and_restore(&mut adapter, &reader), [""; 0]);
    send_prompt(&mut adapter, "p2", "Go on");
    let _ = drain_events(&mut adapter);
    feed_live_tool(
        &mut adapter,
        "parent",
        "valid-deep",
        "send_message",
        &more_deep,
        "Sent.",
    );
    let _ = drain_events(&mut adapter);
    append_steps(&temp, "child", &send_nested);
    append_steps(&temp, "nested", &send_deep);
    append_steps(&temp, "nested", &[message_step("deep", "After nested")]);
    append_steps(&temp, "child", &[message_step("nested", "Nested after")]);
    assert_eq!(
        poll_and_restore(&mut adapter, &reader),
        [
            "deep completed: After nested",
            "nested completed: Nested after"
        ]
    );
    // Later live `send_nested_2` after Poll 3 must NOT steal `deep` from pending clear.
    feed_live_tool(
        &mut adapter,
        "parent",
        "later-send-nested-2",
        "send_message",
        &more_nested_2,
        "Sent.",
    );
    let _ = drain_events(&mut adapter);
    append_steps(&temp, "parent", &LiveStop::Interrupt.steps());
    append_steps(&temp, "parent", &send_child_1);
    append_steps(&temp, "parent", &send_deep);
    append_steps(&temp, "parent", &send_nested_2);
    feed_live_text(&mut adapter, "parent", 50);
    assert_eq!(poll_and_restore(&mut adapter, &reader), [""; 0]);
    assert_eq!(
        LiveStop::KillAll.feed(&mut adapter, "final"),
        ["deep stopped", "nested stopped", "child stopped"],
        "depth 2: later live send_nested_2 must not starve left-out send_child_1 for send_deep"
    );
    append_steps(&temp, "parent", &LiveStop::KillAll.steps());
    assert_eq!(poll_and_restore(&mut adapter, &reader), [""; 0]);
    assert_nothing_runs(&mut adapter, &reader, &temp, "case 2.2 depth 2");

    // Sibling (Spec review Bug #3): a later live `send_nested_2` after Poll 3 must NOT stamp
    // `cleared_cut_off_nested = {nested}` onto itself; otherwise `send_nested_1` is treated as
    // `superseded_by_later_clear` and `send_nested_2`'s `nested stopped` is dropped after
    // `"Answer 1"` settles `send_nested_1`.
    {
        let temp = home::Home::empty();
        let (mut adapter, reader) = session_with_nested(&temp, false);
        append_steps(&temp, "parent", &[message_step("child", "Child 1")]);
        assert_eq!(
            poll_and_restore(&mut adapter, &reader),
            ["child completed: Child 1"]
        );
        assert_eq!(LiveStop::Interrupt.feed(&mut adapter, "stop-1"), [""; 0]);
        assert_eq!(poll_and_restore(&mut adapter, &reader), [""; 0]);

        send_prompt(&mut adapter, "p2", "Go on");
        let _ = drain_events(&mut adapter);
        feed_live_tool(
            &mut adapter,
            "parent",
            "pre-poll3-send-nested-1",
            "send_message",
            &more_nested,
            "Sent.",
        );
        let _ = drain_events(&mut adapter);
        append_steps(&temp, "child", &send_nested);
        append_steps(&temp, "child", &[message_step("nested", "After child")]);
        assert_eq!(
            poll_and_restore(&mut adapter, &reader),
            ["nested completed: After child"]
        );

        // Post-Poll-3 live `send_nested_2`, then live `KillAll`, then Poll 4 reads `"Answer 1"`
        // for `send_nested_1`.
        feed_live_tool(
            &mut adapter,
            "parent",
            "post-poll3-send-nested-2",
            "send_message",
            &more_nested_2,
            "Sent.",
        );
        let _ = drain_events(&mut adapter);
        assert_eq!(
            LiveStop::KillAll.feed(&mut adapter, "kill-2"),
            ["nested stopped"]
        );
        append_steps(&temp, "child", &[message_step("nested", "Answer 1")]);
        assert_eq!(
            poll_and_restore(&mut adapter, &reader),
            ["nested completed: Answer 1"]
        );

        // Poll 5 flushes `[P2 + STOPPED_NOTICE, left-out send_child_1, send_nested_1,
        // send_nested_2, KillAll]` -> must emit `nested stopped` (for `send_nested_2`) and
        // `child stopped`.
        append_steps(&temp, "parent", &LiveStop::Interrupt.steps());
        append_steps(&temp, "parent", &send_child_1);
        append_steps(&temp, "parent", &send_nested);
        append_steps(&temp, "parent", &send_nested_2);
        append_steps(&temp, "parent", &LiveStop::KillAll.steps());
        feed_live_text(&mut adapter, "parent", 50);
        assert_eq!(
            poll_and_restore(&mut adapter, &reader),
            ["nested stopped", "child stopped"],
            "later live send_nested_2 must not mark send_nested_1 superseded_by_later_clear"
        );
        assert_nothing_runs(&mut adapter, &reader, &temp, "case 2.2 later send_nested_2");
    }
}

/// Finding 2.3 of #903 (`unread-live-cut-off-mutation-breaks-order`):
/// After a flushed stop leaves `unread_live = []` and `popped_interrupts = []`, `clear_nested_stop`
/// must still defer clearing `cut_off_nested` when `ancestor_not_running`, so a subsequent flush
/// of `[left-out undelivered send_nested, left-out send_child]` keeps `send_nested` ignored.
#[test]
fn clear_nested_stop_defers_for_left_out_sends_after_flushed_stop() {
    let more_child = json!({ "Recipient": "child", "Message": "Resume" });
    let more_nested = json!({ "Recipient": "nested", "Message": "More" });
    let kill_nested = json!({ "Action": "kill", "ConversationIds": ["nested"] });
    let send_child = tool_steps("send_message", &more_child, "Sent.");
    let send_nested = tool_steps("send_message", &more_nested, "Sent.");
    let child_kill_nested = tool_steps("manage_subagents", &kill_nested, "Killed.");

    for child_killed in [false, true] {
        let case = format!("case 2.3 child_killed={child_killed}");
        let temp = home::Home::empty();
        let (mut adapter, reader) = session_with_nested(&temp, false);
        if child_killed {
            append_steps(&temp, "child", &child_kill_nested);
            append_steps(&temp, "parent", &[message_step("child", "Bye")]);
            assert_eq!(
                poll_and_restore(&mut adapter, &reader),
                ["child completed: Bye"],
                "{case}"
            );
        } else {
            append_steps(&temp, "parent", &[message_step("child", "Bye")]);
            assert_eq!(
                poll_and_restore(&mut adapter, &reader),
                ["child completed: Bye"],
                "{case}"
            );
            assert_eq!(
                LiveStop::Interrupt.feed(&mut adapter, "stop-1"),
                [""; 0],
                "{case}"
            );
            send_prompt(&mut adapter, "p2", "Go on");
            let _ = drain_events(&mut adapter);
            append_steps(&temp, "parent", &LiveStop::Interrupt.steps());
            assert_eq!(poll_and_restore(&mut adapter, &reader), [""; 0], "{case}");
        }

        // Poll 3 reads `child` resuming `nested` + `"After child"` before `parent` flushes
        // `[left-out undelivered send_nested, left-out send_child]`.
        append_steps(&temp, "child", &send_nested);
        append_steps(&temp, "child", &[message_step("nested", "After child")]);
        assert_eq!(
            poll_and_restore(&mut adapter, &reader),
            ["nested completed: After child"],
            "{case}"
        );

        // Poll 4 flushes `[left-out undelivered send_nested, left-out send_child]`.
        append_steps(&temp, "parent", &send_nested);
        append_steps(&temp, "parent", &send_child);
        feed_live_text(&mut adapter, "parent", 40);
        assert_eq!(poll_and_restore(&mut adapter, &reader), [""; 0], "{case}");
        assert_eq!(
            LiveStop::KillAll.feed(&mut adapter, "final"),
            ["child stopped"],
            "{case}: left-out undelivered send_nested before left-out send_child must not \
             overwrite After child"
        );
        append_steps(&temp, "parent", &LiveStop::KillAll.steps());
        assert_eq!(poll_and_restore(&mut adapter, &reader), [""; 0], "{case}");
        assert_nothing_runs(&mut adapter, &reader, &temp, &case);
    }

    // Sibling (Spec review Bug #4): even after an unrelated Turn 2 `send_child_1 + Child 2` (or
    // restoring a legacy v1 blob without `cut_off_awaiting_ancestor_resume`), Turn 3's
    // `[left-out undelivered send_nested, left-out send_child_2]` must still defer in
    // `clear_nested_stop` and keep `send_nested` ignored.
    for restore_legacy_blob in [false, true] {
        let case = format!("case 2.3 post-unrelated-turn legacy_blob={restore_legacy_blob}");
        let temp = home::Home::empty();
        let (mut adapter, reader) = session_with_nested(&temp, false);
        append_steps(&temp, "parent", &[message_step("child", "Child 1")]);
        assert_eq!(
            poll_and_restore(&mut adapter, &reader),
            ["child completed: Child 1"],
            "{case}"
        );
        assert_eq!(
            LiveStop::Interrupt.feed(&mut adapter, "stop-1"),
            [""; 0],
            "{case}"
        );
        assert_eq!(poll_and_restore(&mut adapter, &reader), [""; 0], "{case}");
        send_prompt(&mut adapter, "p2", "Go on");
        let _ = drain_events(&mut adapter);
        append_steps(&temp, "parent", &LiveStop::Interrupt.steps());
        assert_eq!(poll_and_restore(&mut adapter, &reader), [""; 0], "{case}");

        if restore_legacy_blob {
            let mut blob = adapter.save_state().unwrap();
            blob.payload
                .as_object_mut()
                .unwrap()
                .remove("cut_off_awaiting_ancestor_resume");
            adapter = AgyAdapter::restore_state(&blob).unwrap();
        } else {
            // Unrelated Turn 2 `send_child_1 + Child 2` (does NOT resume `nested`).
            let other_child = json!({ "Recipient": "child", "Message": "Unrelated" });
            feed_live_tool(
                &mut adapter,
                "parent",
                "send-child-unrelated",
                "send_message",
                &other_child,
                "Sent.",
            );
            let _ = drain_events(&mut adapter);
            append_steps(
                &temp,
                "parent",
                &tool_steps("send_message", &other_child, "Sent."),
            );
            append_steps(&temp, "parent", &[message_step("child", "Child 2")]);
            assert_eq!(
                poll_and_restore(&mut adapter, &reader),
                ["child completed: Child 2"],
                "{case}"
            );
        }

        // Turn 3: `child` resumes `nested` + `"After child"` before `parent` flushes
        // `[left-out undelivered send_nested, left-out send_child]`.
        append_steps(&temp, "child", &send_nested);
        append_steps(&temp, "child", &[message_step("nested", "After child")]);
        assert_eq!(
            poll_and_restore(&mut adapter, &reader),
            ["nested completed: After child"],
            "{case}"
        );
        append_steps(&temp, "parent", &send_nested);
        append_steps(&temp, "parent", &send_child);
        feed_live_text(&mut adapter, "parent", 40);
        assert_eq!(poll_and_restore(&mut adapter, &reader), [""; 0], "{case}");
        assert_eq!(
            LiveStop::KillAll.feed(&mut adapter, "final"),
            ["child stopped"],
            "{case}: undelivered send_nested must not overwrite After child"
        );
        append_steps(&temp, "parent", &LiveStop::KillAll.steps());
        assert_eq!(poll_and_restore(&mut adapter, &reader), [""; 0], "{case}");
        assert_nothing_runs(&mut adapter, &reader, &temp, &case);
    }
}

/// Finding 2.4 of #903 (`unread-live-cut-off-mutation-breaks-order`):
/// `apply_pending_cleared_under` must refuse to apply a pending clear while an earlier popped
/// interrupt (`popped_interrupts` / `popped_interrupt_awaiting_boundary`) is still unpassed, so
/// Turn 1's left-out `send_child_1` ahead of `P2 + STOPPED_NOTICE` cannot clear `cut_off_nested`
/// and resurrect Turn 2's undelivered `send_nested`.
#[test]
fn apply_pending_cleared_under_waits_for_popped_interrupt_boundary() {
    let more_child_1 = json!({ "Recipient": "child", "Message": "Turn 1" });
    let more_child_2 = json!({ "Recipient": "child", "Message": "Turn 2" });
    let more_nested = json!({ "Recipient": "nested", "Message": "More" });
    let send_child_1 = tool_steps("send_message", &more_child_1, "Sent.");
    let send_child_2 = tool_steps("send_message", &more_child_2, "Sent.");
    let send_nested = tool_steps("send_message", &more_nested, "Sent.");

    let temp = home::Home::empty();
    let (mut adapter, reader) = session_with_nested(&temp, false);
    let p1 = send_prompt(&mut adapter, "p1", "P1");
    let _ = drain_events(&mut adapter);
    append_steps(&temp, "parent", &[prompt_step("P1")]);
    append_steps(&temp, "parent", &[message_step("child", "Bye")]);
    assert_eq!(
        poll_and_restore(&mut adapter, &reader),
        ["child completed: Bye"]
    );
    // Turn 1 has unflushed left-out `send_child_1` + live `Interrupt 1` popped in Poll 2
    // (`popped_interrupts = [{ preceding_prompts: [] }]`, `cut_off_nested = {nested}`).
    assert_eq!(interrupt_prompts(&mut adapter, &[p1]), [""; 0]);
    assert_eq!(poll_and_restore(&mut adapter, &reader), [""; 0]);

    // Turn 2: `Prompt("Go on")`, undelivered live `send_nested`, left-out `send_child_2` ->
    // `child` writes `send_nested` + `"After child"` (polled in Poll 3).
    send_prompt(&mut adapter, "p2", "Go on");
    let _ = drain_events(&mut adapter);
    feed_live_tool(
        &mut adapter,
        "parent",
        "undelivered-nested",
        "send_message",
        &more_nested,
        "Sent.",
    );
    let _ = drain_events(&mut adapter);
    append_steps(&temp, "child", &send_nested);
    append_steps(&temp, "child", &[message_step("nested", "After child")]);
    assert_eq!(
        poll_and_restore(&mut adapter, &reader),
        ["nested completed: After child"]
    );

    // Poll 4 flushes `[left-out send_child_1, P2 + STOPPED_NOTICE, send_nested, left-out
    // send_child_2]`.
    append_steps(&temp, "parent", &send_child_1);
    append_steps(&temp, "parent", &LiveStop::Interrupt.steps());
    append_steps(&temp, "parent", &send_nested);
    append_steps(&temp, "parent", &send_child_2);
    feed_live_text(&mut adapter, "parent", 50);
    assert_eq!(
        poll_and_restore(&mut adapter, &reader),
        ["child stopped"],
        "Turn 1 left-out send_child_1 stops once at P2 + STOPPED_NOTICE without clearing Turn 2's \
         pending clear"
    );
    assert_eq!(
        LiveStop::KillAll.feed(&mut adapter, "final"),
        ["child stopped"],
        "Turn 2 undelivered send_nested must not be resurrected by Turn 1's send_child_1"
    );
    append_steps(&temp, "parent", &LiveStop::KillAll.steps());
    assert_eq!(poll_and_restore(&mut adapter, &reader), [""; 0]);
    assert_nothing_runs(&mut adapter, &reader, &temp, "case 2.4 popped interrupt");
}

/// Finding 3.1 of #903 (`pass-prompt-and-call-drop-interrupted-nested-runs`):
/// `reset_cleared_nested_stop` must preserve negative post-clear run balance under an unread
/// post-clear live stop even when that live stop did not tell Steady about `nested` (including
/// when restored from a legacy v1 StateBlob that predates `StoppedNestedRun::post_clear`).
#[test]
fn reset_cleared_nested_stop_preserves_negative_balance_for_untold_post_clear_live_stop() {
    let more_child = json!({ "Recipient": "child", "Message": "Resume" });
    let more_nested = json!({ "Recipient": "nested", "Message": "More" });
    let more_nested_2 = json!({ "Recipient": "nested", "Message": "More 2" });
    let send_child = tool_steps("send_message", &more_child, "Sent.");
    let send_nested = tool_steps("send_message", &more_nested, "Sent.");
    let send_nested_2 = tool_steps("send_message", &more_nested_2, "Sent.");

    for legacy_blob in [false, true] {
        let case = format!("case 3.1 legacy_blob={legacy_blob}");
        let temp = home::Home::empty();
        let (mut adapter, reader) = session_with_nested(&temp, false);
        append_steps(&temp, "parent", &[message_step("child", "Bye")]);
        assert_eq!(
            poll_and_restore(&mut adapter, &reader),
            ["child completed: Bye"],
            "{case}"
        );
        assert_eq!(
            LiveStop::Interrupt.feed(&mut adapter, "stop-1"),
            [""; 0],
            "{case}"
        );
        assert_eq!(poll_and_restore(&mut adapter, &reader), [""; 0], "{case}");
        send_prompt(&mut adapter, "p2", "Go on");
        let _ = drain_events(&mut adapter);
        feed_live_tool(
            &mut adapter,
            "parent",
            "resume-child",
            "send_message",
            &more_child,
            "Sent.",
        );
        let _ = drain_events(&mut adapter);
        append_steps(&temp, "child", &send_nested);
        append_steps(&temp, "child", &[message_step("nested", "After")]);
        assert_eq!(
            poll_and_restore(&mut adapter, &reader),
            ["nested completed: After"],
            "{case}"
        );
        // Turn 2's valid `send_nested_2` is LEFT OUT of live output, so live `KillAll` emits only
        // `["child stopped"]` (`is_told_later(&nested) == false`, `has_pending_live_stop == true`).
        append_steps(&temp, "child", &[message_step("nested", "After 2")]);
        assert_eq!(
            LiveStop::KillAll.feed(&mut adapter, "stop-2"),
            ["child stopped"],
            "{case}"
        );
        // Poll 4 reads `"After 2"` -> sets `stopped_nested_runs[nested] = { balance: -1 }`.
        assert_eq!(
            poll_and_restore(&mut adapter, &reader),
            ["nested completed: After 2"],
            "{case}"
        );
        if legacy_blob {
            // Simulate a v1 StateBlob saved before `StoppedNestedRun::post_clear` existed.
            let mut blob = adapter.save_state().unwrap();
            blob.payload["stopped_nested_runs"]["nested"]
                .as_object_mut()
                .unwrap()
                .remove("post_clear");
            adapter = AgyAdapter::restore_state(&blob).unwrap();
        }
        // Poll 5 flushes `parent`: `[P2 + STOPPED_NOTICE, send_child(cleared={nested}),
        // left-out send_nested_2, KillAll]`.
        append_steps(&temp, "parent", &LiveStop::Interrupt.steps());
        append_steps(&temp, "parent", &send_child);
        append_steps(&temp, "parent", &send_nested_2);
        append_steps(&temp, "parent", &LiveStop::KillAll.steps());
        feed_live_text(&mut adapter, "parent", 50);
        assert_eq!(
            poll_and_restore(&mut adapter, &reader),
            [""; 0],
            "{case}: KillAll must not emit a bogus nested stopped overwriting After 2"
        );
        assert_nothing_runs(&mut adapter, &reader, &temp, &case);
    }
}

/// Finding 3.2 of #903 (`pass-prompt-and-call-drop-interrupted-nested-runs`):
/// When Turn 1's live stop is still unread ahead of Turn 2's clear + live stop, `begin_run` and
/// `settle_or_defer_nested_stop` must not corrupt Turn 2's post-clear `stopped_nested_runs` /
/// `answered_since_told` for a pre-clear Turn 1 run.
#[test]
fn pre_clear_run_ahead_of_unread_turn_1_stop_does_not_corrupt_turn_2_post_clear_balance() {
    let pre_child = json!({ "Recipient": "child", "Message": "Pre" });
    let more_child = json!({ "Recipient": "child", "Message": "Resume" });
    let more_nested = json!({ "Recipient": "nested", "Message": "More" });
    let more_nested_2 = json!({ "Recipient": "nested", "Message": "More 2" });
    let send_pre_child = tool_steps("send_message", &pre_child, "Sent.");
    let send_child = tool_steps("send_message", &more_child, "Sent.");
    let send_nested = tool_steps("send_message", &more_nested, "Sent.");
    let send_nested_2 = tool_steps("send_message", &more_nested_2, "Sent.");

    let temp = home::Home::empty();
    let (mut adapter, reader) = session_with_nested(&temp, false);
    append_steps(&temp, "parent", &[message_step("child", "Bye")]);
    assert_eq!(
        poll_and_restore(&mut adapter, &reader),
        ["child completed: Bye"]
    );
    // Turn 1: live `send_pre` (blocks `reach_interrupts`), left-out `pre_send_nested`, live
    // `Interrupt 1`.
    feed_live_tool(
        &mut adapter,
        "parent",
        "send-pre",
        "send_message",
        &pre_child,
        "Sent.",
    );
    let _ = drain_events(&mut adapter);
    assert_eq!(
        LiveStop::Interrupt.feed(&mut adapter, "stop-1"),
        ["child stopped"]
    );
    // Turn 2: `Prompt("Go on")`, live `send_child` -> `child` writes `send_nested` + `"After"`.
    send_prompt(&mut adapter, "p2", "Go on");
    let _ = drain_events(&mut adapter);
    feed_live_tool(
        &mut adapter,
        "parent",
        "resume-child",
        "send_message",
        &more_child,
        "Sent.",
    );
    let _ = drain_events(&mut adapter);
    append_steps(&temp, "child", &send_nested);
    append_steps(&temp, "child", &[message_step("nested", "After")]);
    assert_eq!(
        poll_and_restore(&mut adapter, &reader),
        ["nested completed: After"]
    );
    // Turn 2 valid live `send_nested_2` + unpolled `"After 2"` + live `KillAll`.
    feed_live_tool(
        &mut adapter,
        "parent",
        "send-nested-2",
        "send_message",
        &more_nested_2,
        "Sent.",
    );
    let _ = drain_events(&mut adapter);
    append_steps(&temp, "child", &[message_step("nested", "After 2")]);
    assert_eq!(
        LiveStop::KillAll.feed(&mut adapter, "stop-2"),
        ["nested stopped", "child stopped"]
    );
    // Poll 4 reads `"After 2"` (`balance = -1`, `answered_since_told = {nested}`).
    assert_eq!(
        poll_and_restore(&mut adapter, &reader),
        ["nested completed: After 2"]
    );
    // Poll 5 flushes `[send_pre, left-out pre_send_nested, P2 + STOPPED_NOTICE, send_child,
    // send_nested_2, KillAll]`.
    append_steps(&temp, "parent", &send_pre_child);
    append_steps(&temp, "parent", &send_nested);
    append_steps(&temp, "parent", &LiveStop::Interrupt.steps());
    append_steps(&temp, "parent", &send_child);
    append_steps(&temp, "parent", &send_nested_2);
    append_steps(&temp, "parent", &LiveStop::KillAll.steps());
    feed_live_text(&mut adapter, "parent", 60);
    assert_eq!(
        poll_and_restore(&mut adapter, &reader),
        [""; 0],
        "Turn 1 pre_send_nested ahead of unread Interrupt 1 must not corrupt Turn 2's balance"
    );
    assert_nothing_runs(&mut adapter, &reader, &temp, "case 3.2");
}

/// Finding 3.3 of #903 (`pass-prompt-and-call-drop-interrupted-nested-runs`):
/// `has_later_clear_and_stop` must check from the FIRST `cleared_cut_off_nested` step (`position`)
/// rather than the last (`rposition`), so two clears in `unread_live` with a live stop between
/// them (`[send_child_T2(cleared), ..., Interrupt 2, ..., send_child_T3(cleared)]`) still recognize
/// the post-clear live stop and do not emit a stale Turn 1 `nested stopped` overwriting Turn 3's
/// `"After 3"`.
#[test]
fn has_later_clear_and_stop_checks_from_first_clear_across_multiple_clears() {
    let more_child_2 = json!({ "Recipient": "child", "Message": "Turn 2" });
    let more_child_3 = json!({ "Recipient": "child", "Message": "Turn 3" });
    let more_nested = json!({ "Recipient": "nested", "Message": "More" });
    let more_nested_2 = json!({ "Recipient": "nested", "Message": "More 2" });
    let more_nested_3 = json!({ "Recipient": "nested", "Message": "More 3" });
    let send_child_2 = tool_steps("send_message", &more_child_2, "Sent.");
    let send_child_3 = tool_steps("send_message", &more_child_3, "Sent.");
    let send_nested = tool_steps("send_message", &more_nested, "Sent.");
    let send_nested_2 = tool_steps("send_message", &more_nested_2, "Sent.");
    let send_nested_3 = tool_steps("send_message", &more_nested_3, "Sent.");

    let temp = home::Home::empty();
    let (mut adapter, reader) = session_with_nested(&temp, false);
    let p1 = send_prompt(&mut adapter, "p1", "P1");
    let _ = drain_events(&mut adapter);
    append_steps(&temp, "parent", &[prompt_step("P1")]);
    append_steps(&temp, "parent", &[message_step("child", "Bye")]);
    assert_eq!(
        poll_and_restore(&mut adapter, &reader),
        ["child completed: Bye"]
    );
    // Turn 1: live `Interrupt 1` popped in Poll 2 (`popped_interrupts = [{ preceding_prompts: [] }]`,
    // `interrupted_nested = {nested}`).
    assert_eq!(interrupt_prompts(&mut adapter, &[p1]), [""; 0]);
    assert_eq!(poll_and_restore(&mut adapter, &reader), [""; 0]);

    // Turn 2: `Prompt("P2")`, live `send_child_T2` -> `child` writes `send_nested_2` + `"After 2"`
    // (Poll 3 attaches `cleared_cut_off_nested = {nested}` onto `send_child_T2`), then live
    // `Interrupt 2`.
    let p2 = send_prompt(&mut adapter, "p2", "P2");
    let _ = drain_events(&mut adapter);
    feed_live_tool(
        &mut adapter,
        "parent",
        "send-child-2",
        "send_message",
        &more_child_2,
        "Sent.",
    );
    let _ = drain_events(&mut adapter);
    append_steps(&temp, "child", &send_nested_2);
    append_steps(&temp, "child", &[message_step("nested", "After 2")]);
    assert_eq!(
        poll_and_restore(&mut adapter, &reader),
        ["nested completed: After 2"]
    );
    assert_eq!(interrupt_prompts(&mut adapter, &[p2]), ["child stopped"]);

    // Turn 3: `Prompt("P3")`, live `send_child_T3` -> `child` writes `send_nested_3` + `"After 3"`
    // (Poll 4 attaches a SECOND `cleared_cut_off_nested = {nested}` onto `send_child_T3`).
    // Now `unread_live` holds `[P2, send_child_T2(cleared={nested}), Interrupt 2, P3,
    // send_child_T3(cleared={nested})]`.
    send_prompt(&mut adapter, "p3", "P3");
    let _ = drain_events(&mut adapter);
    feed_live_tool(
        &mut adapter,
        "parent",
        "send-child-3",
        "send_message",
        &more_child_3,
        "Sent.",
    );
    let _ = drain_events(&mut adapter);
    append_steps(&temp, "child", &send_nested_3);
    append_steps(&temp, "child", &[message_step("nested", "After 3")]);
    assert_eq!(
        poll_and_restore(&mut adapter, &reader),
        ["nested completed: After 3"]
    );

    // Poll 5 flushes Turn 1's left-out `pre_send_nested`, Turn 2, and Turn 3: Turn 1's
    // `pre_send_nested` must NOT emit a stale `nested stopped` overwriting `"After 3"`.
    append_steps(&temp, "parent", &send_nested);
    append_steps(
        &temp,
        "parent",
        &[
            prompt_step("P2"),
            json!({
                "type": "SYSTEM_MESSAGE",
                "status": "DONE",
                "content": STOPPED_NOTICE
            }),
        ],
    );
    append_steps(&temp, "parent", &send_child_2);
    append_steps(
        &temp,
        "parent",
        &[
            prompt_step("P3"),
            json!({
                "type": "SYSTEM_MESSAGE",
                "status": "DONE",
                "content": STOPPED_NOTICE
            }),
        ],
    );
    append_steps(&temp, "parent", &send_child_3);
    feed_live_text(&mut adapter, "parent", 60);
    assert_eq!(
        poll_and_restore(&mut adapter, &reader),
        [""; 0],
        "Turn 1 left-out send must not overwrite Turn 3 After 3 when Interrupt 2 sits between \
         two clears"
    );
    assert_eq!(
        LiveStop::KillAll.feed(&mut adapter, "final"),
        ["child stopped"]
    );
    append_steps(&temp, "parent", &LiveStop::KillAll.steps());
    assert_eq!(poll_and_restore(&mut adapter, &reader), [""; 0]);
    assert_nothing_runs(&mut adapter, &reader, &temp, "case 3.3 two clears");
}

/// R6-1 of #903: `ChildPollState::begin_run` must early-return whenever `superseded_by_later_clear`
/// holds and `!interrupted_nested.contains(&id)`, so non-interrupted Turn 1 `Send(nested, T1)`
/// (live with Turn 2 `KillAll`, live without `KillAll`, or left-out without `KillAll`) and
/// split-poll transcript-only Turn 1 interrupts ahead of Turn 2's clear boundary never leak
/// `nested` into `transcript_running` or `running_subagents`.
#[test]
fn superseded_turn_1_nested_send_does_not_leak_across_turn_2_clear() {
    let more_child = json!({ "Recipient": "child", "Message": "Turn 2" });
    let more_nested_1 = json!({ "Recipient": "nested", "Message": "Turn 1" });
    let more_nested_2 = json!({ "Recipient": "nested", "Message": "Turn 2" });
    let send_child = tool_steps("send_message", &more_child, "Sent.");
    let send_nested_1 = tool_steps("send_message", &more_nested_1, "Sent.");
    let send_nested_2 = tool_steps("send_message", &more_nested_2, "Sent.");

    // Case R6-1(1): Non-interrupted Turn 1 live `Send(nested, T1)` -> Turn 2 `Prompt 2` + live
    // `Send(child, T2)` -> Poll 2 `child: [Nested 2, Send(nested, T2)]` -> live `KillAll_2` ->
    // Poll 3 `child: [Nested 3]` -> Poll 4 `parent: [Send(nested, T1), Prompt 2, Send(child, T2),
    // KillAll_2]` must emit no spurious `nested stopped`.
    let temp = home::Home::empty();
    let (mut adapter, reader) = session_with_nested(&temp, false);
    append_steps(&temp, "parent", &[message_step("child", "Child 1")]);
    assert_eq!(
        poll_and_restore(&mut adapter, &reader),
        ["child completed: Child 1"]
    );
    feed_live_tool(
        &mut adapter,
        "parent",
        "send-nested-t1",
        "send_message",
        &more_nested_1,
        "Sent.",
    );
    let _ = drain_events(&mut adapter);
    send_prompt(&mut adapter, "p2", "Prompt 2");
    let _ = drain_events(&mut adapter);
    feed_live_tool(
        &mut adapter,
        "parent",
        "send-child-t2",
        "send_message",
        &more_child,
        "Sent.",
    );
    let _ = drain_events(&mut adapter);
    append_steps(&temp, "child", &[message_step("nested", "Nested 2")]);
    append_steps(&temp, "child", &send_nested_2);
    assert_eq!(
        poll_and_restore(&mut adapter, &reader),
        ["nested completed: Nested 2"]
    );
    assert_eq!(
        LiveStop::KillAll.feed(&mut adapter, "kill-2"),
        ["nested stopped", "child stopped"]
    );
    append_steps(&temp, "child", &[message_step("nested", "Nested 3")]);
    assert_eq!(
        poll_and_restore(&mut adapter, &reader),
        ["nested completed: Nested 3"]
    );
    append_steps(&temp, "parent", &send_nested_1);
    append_steps(&temp, "parent", &[prompt_step("Prompt 2")]);
    append_steps(&temp, "parent", &send_child);
    append_steps(&temp, "parent", &LiveStop::KillAll.steps());
    assert_eq!(
        poll_and_restore(&mut adapter, &reader),
        [""; 0],
        "R6-1(1): KillAll_2 must not emit spurious nested stopped after Nested 3"
    );
    assert_nothing_runs(&mut adapter, &reader, &temp, "R6-1(1)");

    // Case R6-1(2): Non-interrupted Turn 1 `Send(nested, T1)` (both left-out and live) + Turn 2
    // `Prompt 2` + live `Send(child, T2)` + Poll 2 `child: [Nested 2, Send(nested, T2), Nested 3]`
    // -> Poll 3 `parent: [Send(nested, T1), Prompt 2, Send(child, T2)]` -> subsequent `KillAll`
    // must emit only `["child stopped"]`.
    for live_t1_send in [false, true] {
        let case = format!("R6-1(2) live_t1_send={live_t1_send}");
        let temp = home::Home::empty();
        let (mut adapter, reader) = session_with_nested(&temp, false);
        append_steps(&temp, "parent", &[message_step("child", "Child 1")]);
        assert_eq!(
            poll_and_restore(&mut adapter, &reader),
            ["child completed: Child 1"],
            "{case}"
        );
        if live_t1_send {
            feed_live_tool(
                &mut adapter,
                "parent",
                "send-nested-t1",
                "send_message",
                &more_nested_1,
                "Sent.",
            );
            let _ = drain_events(&mut adapter);
        }
        send_prompt(&mut adapter, "p2", "Prompt 2");
        let _ = drain_events(&mut adapter);
        feed_live_tool(
            &mut adapter,
            "parent",
            "send-child-t2",
            "send_message",
            &more_child,
            "Sent.",
        );
        let _ = drain_events(&mut adapter);
        append_steps(&temp, "child", &[message_step("nested", "Nested 2")]);
        append_steps(&temp, "child", &send_nested_2);
        append_steps(&temp, "child", &[message_step("nested", "Nested 3")]);
        assert_eq!(
            poll_and_restore(&mut adapter, &reader),
            ["nested completed: Nested 2", "nested completed: Nested 3"],
            "{case}"
        );
        append_steps(&temp, "parent", &send_nested_1);
        append_steps(&temp, "parent", &[prompt_step("Prompt 2")]);
        append_steps(&temp, "parent", &send_child);
        if !live_t1_send {
            feed_live_text(&mut adapter, "parent", 40);
        }
        assert_eq!(poll_and_restore(&mut adapter, &reader), [""; 0], "{case}");
        assert_eq!(
            LiveStop::KillAll.feed(&mut adapter, "kill-later"),
            ["child stopped"],
            "{case}: nested must not leak into transcript_running or running_subagents"
        );
        append_steps(&temp, "parent", &LiveStop::KillAll.steps());
        assert_eq!(
            poll_and_restore(&mut adapter, &reader),
            [""; 0],
            "{case}: KillAll flush must not emit spurious nested stopped"
        );
        assert_nothing_runs(&mut adapter, &reader, &temp, &case);
    }

    // Case R6-1(3): Split-poll transcript-only Turn 1 interrupt where Poll 4a flushes left-out
    // `Send(nested, T1)` ahead of Poll 4b's `[Prompt 2, STOPPED_NOTICE, Send(child, T2)]`.
    let temp = home::Home::empty();
    let (mut adapter, reader) = session_with_nested(&temp, false);
    append_steps(&temp, "parent", &[message_step("child", "Child 1")]);
    assert_eq!(
        poll_and_restore(&mut adapter, &reader),
        ["child completed: Child 1"]
    );
    send_prompt(&mut adapter, "p2", "Prompt 2");
    let _ = drain_events(&mut adapter);
    feed_live_tool(
        &mut adapter,
        "parent",
        "send-child-t2",
        "send_message",
        &more_child,
        "Sent.",
    );
    let _ = drain_events(&mut adapter);
    append_steps(&temp, "child", &send_nested_2);
    append_steps(&temp, "child", &[message_step("nested", "Nested 3")]);
    assert_eq!(
        poll_and_restore(&mut adapter, &reader),
        ["nested completed: Nested 3"]
    );
    // Poll 4a: left-out `Send(nested, T1)` flushes ahead of `Prompt 2 + STOPPED_NOTICE`.
    append_steps(&temp, "parent", &send_nested_1);
    feed_live_text(&mut adapter, "parent", 40);
    assert_eq!(poll_and_restore(&mut adapter, &reader), [""; 0]);
    // Poll 4b: `[Prompt 2, STOPPED_NOTICE, Send(child, T2)]` flushes.
    append_steps(
        &temp,
        "parent",
        &[
            prompt_step("Prompt 2"),
            json!({
                "type": "SYSTEM_MESSAGE",
                "status": "DONE",
                "content": STOPPED_NOTICE
            }),
        ],
    );
    append_steps(&temp, "parent", &send_child);
    assert_eq!(
        poll_and_restore(&mut adapter, &reader),
        [""; 0],
        "R6-1(3): split-poll Turn 1 left-out send must not leak across Turn 2 clear"
    );
    assert_eq!(
        LiveStop::KillAll.feed(&mut adapter, "kill-later"),
        ["child stopped"]
    );
    append_steps(&temp, "parent", &LiveStop::KillAll.steps());
    assert_eq!(poll_and_restore(&mut adapter, &reader), [""; 0]);
    assert_nothing_runs(&mut adapter, &reader, &temp, "R6-1(3)");
}

/// R6-2 of #903: Turn 1's `running_subagents` entry for a nested Subagent (from a polled Turn 1
/// `Send(nested, T1)`) must not survive a Turn 1 transcript-only interrupt or left-out
/// `Kill(child)` when `nested` is actively running in Turn 2 (`running_nested` contains `nested`)
/// ahead of Turn 2's `Send(child, T2)` clear boundary.
#[test]
fn turn_1_nested_running_entry_does_not_survive_turn_2_resume() {
    let more_child = json!({ "Recipient": "child", "Message": "Turn 2" });
    let more_nested_1 = json!({ "Recipient": "nested", "Message": "Turn 1" });
    let more_nested_2 = json!({ "Recipient": "nested", "Message": "Turn 2" });
    let send_child = tool_steps("send_message", &more_child, "Sent.");
    let send_nested_1 = tool_steps("send_message", &more_nested_1, "Sent.");
    let send_nested_2 = tool_steps("send_message", &more_nested_2, "Sent.");

    for use_left_out_kill in [false, true] {
        let case = format!("R6-2 use_left_out_kill={use_left_out_kill}");
        let temp = home::Home::empty();
        let (mut adapter, reader) = session_with_nested(&temp, false);
        append_steps(&temp, "parent", &[message_step("child", "Child 1")]);
        assert_eq!(
            poll_and_restore(&mut adapter, &reader),
            ["child completed: Child 1"],
            "{case}"
        );
        // Poll 2 flushes left-out Turn 1 `Send(nested, T1)`: `resumed_nested = {nested}`,
        // `transcript_running = {nested}`, `running_subagents = {nested}`.
        append_steps(&temp, "parent", &send_nested_1);
        feed_live_text(&mut adapter, "parent", 20);
        assert_eq!(poll_and_restore(&mut adapter, &reader), [""; 0], "{case}");

        // Turn 2: `Prompt 2` + live `Send(child, T2)`.
        send_prompt(&mut adapter, "p2", "Prompt 2");
        let _ = drain_events(&mut adapter);
        feed_live_tool(
            &mut adapter,
            "parent",
            "send-child-t2",
            "send_message",
            &more_child,
            "Sent.",
        );
        let _ = drain_events(&mut adapter);

        // Poll 3 flushes `child: [Send(nested, T2)]` (still running -> `running_nested = {nested}`,
        // `cleared_cut_off_nested = {nested}` attached onto `Send(child, T2)`).
        append_steps(&temp, "child", &send_nested_2);
        assert_eq!(poll_and_restore(&mut adapter, &reader), [""; 0], "{case}");

        // Poll 4 flushes Turn 1 stop (transcript-only interrupt or left-out `Kill(child)`) +
        // Turn 2's `Send(child, T2)`.
        if use_left_out_kill {
            append_steps(&temp, "parent", &LiveStop::Kill.steps());
            append_steps(&temp, "parent", &[prompt_step("Prompt 2")]);
        } else {
            append_steps(
                &temp,
                "parent",
                &[
                    prompt_step("Prompt 2"),
                    json!({
                        "type": "SYSTEM_MESSAGE",
                        "status": "DONE",
                        "content": STOPPED_NOTICE
                    }),
                ],
            );
        }
        append_steps(&temp, "parent", &send_child);
        feed_live_text(&mut adapter, "parent", 50);
        assert_eq!(poll_and_restore(&mut adapter, &reader), [""; 0], "{case}");

        // Poll 5 flushes `child: [Nested 2]` (`running_nested` becomes empty).
        append_steps(&temp, "child", &[message_step("nested", "Nested 2")]);
        assert_eq!(
            poll_and_restore(&mut adapter, &reader),
            ["nested completed: Nested 2"],
            "{case}"
        );

        // Live `KillAll_2` must emit ONLY `["child stopped"]` — no spurious `nested stopped`.
        assert_eq!(
            LiveStop::KillAll.feed(&mut adapter, "kill-2"),
            ["child stopped"],
            "{case}: Turn 1 running_subagents entry for nested must not survive Turn 2 resume"
        );
        append_steps(&temp, "parent", &LiveStop::KillAll.steps());
        assert_eq!(poll_and_restore(&mut adapter, &reader), [""; 0], "{case}");
        assert_nothing_runs(&mut adapter, &reader, &temp, &case);
    }
}

/// R6-3 of #903:
/// (1) Stale Turn 1 `unawaited_direct_answers` must be cleared on post-stop direct resumes
///     (even when Turn 2 already has a pending live stop in `unread_live`), so Turn 2's real
///     waking report does not consume Turn 1's debt and drop Turn 2's real `child stopped`.
/// (2) `wake_starter_from_answer`'s `pending_live_stop && !was_stopped_while_idle` `else` branch
///     must consume one unit of `unawaited_direct_answers` for `!nested` so a subsequent real
///     wake from another child still reports `child stopped`.
#[test]
fn stale_unawaited_direct_answers_do_not_survive_post_stop_resume_or_untold_wake() {
    let start = json!({ "Role": "W", "Prompt": "Go" });
    let more_child = json!({ "Recipient": "child", "Message": "Turn 2" });
    let more_nested = json!({ "Recipient": "nested", "Message": "Turn 2 nested" });
    let send_child = tool_steps("send_message", &more_child, "Sent.");
    let send_nested = tool_steps("send_message", &more_nested, "Sent.");

    // Case R6-3(1a) & (1b): Turn 1 popped `Interrupt 1` (`stopped_while_idle = {child}`), Poll 3
    // flushes Turn 1 lagged `parent: [Child 2]` (or lagged `Child 2` arrives in Poll 5 ahead of
    // `Prompt 2 + STOPPED_NOTICE`), Turn 2 runs `Prompt 2` + live `Send(child, T2)` -> Poll 4
    // reads `child: [Start(nested_2)]` (or `child: [Send(nested, T2)]`) -> `child` finishes
    // `Child 3`, `nested_2`/`nested` finishes waking `child` -> live `KillAll_2` fires -> Poll 5
    // flushes `parent`, Poll 6 flushes `child`: Turn 2's real wake MUST emit `child stopped`.
    for resume_existing_nested in [false, true] {
        for child_2_in_poll_3 in [true, false] {
            let case = format!(
                "R6-3(1) resume_existing={resume_existing_nested} child2_poll3={child_2_in_poll_3}"
            );
            let temp = home::Home::empty();
            let (mut adapter, reader) = session_with_nested(&temp, true);
            append_steps(&temp, "parent", &[message_step("child", "Child 1")]);
            assert_eq!(
                poll_and_restore(&mut adapter, &reader),
                ["child completed: Child 1"],
                "{case}"
            );
            // Turn 1 stops idle `child` (`stopped_while_idle = {child}`, `cut_off_nested = {nested}`).
            assert_eq!(
                LiveStop::Interrupt.feed(&mut adapter, "stop-1"),
                ["nested stopped"],
                "{case}"
            );
            assert_eq!(poll_and_restore(&mut adapter, &reader), [""; 0], "{case}");
            if child_2_in_poll_3 {
                // Poll 3 flushes Turn 1 lagged `Child 2`.
                append_steps(&temp, "parent", &[message_step("child", "Child 2")]);
                assert_eq!(
                    poll_and_restore(&mut adapter, &reader),
                    ["child completed: Child 2"],
                    "{case}"
                );
            }
            // Turn 2: `Prompt 2` + live `Send(child, T2)`.
            send_prompt(&mut adapter, "p2", "Go on");
            let _ = drain_events(&mut adapter);
            feed_live_tool(
                &mut adapter,
                "parent",
                "send-child-t2",
                "send_message",
                &more_child,
                "Sent.",
            );
            let _ = drain_events(&mut adapter);
            // Poll 4: `child` starts `nested_2` or resumes `nested`.
            if resume_existing_nested {
                append_steps(&temp, "child", &send_nested);
                assert_eq!(poll_and_restore(&mut adapter, &reader), [""; 0], "{case}");
            } else {
                append_steps(
                    &temp,
                    "child",
                    &tool_steps("invoke_subagent", &start, &started_output("nested_2")),
                );
                assert_eq!(
                    poll_and_restore(&mut adapter, &reader),
                    ["nested_2 started"],
                    "{case}"
                );
            }
            // Live `KillAll_2` arrives before `parent` flushes Turn 2.
            let expected_live: &[&str] = if resume_existing_nested {
                &["nested stopped", "child stopped"]
            } else {
                &["nested_2 stopped", "child stopped"]
            };
            assert_eq!(
                LiveStop::KillAll.feed(&mut adapter, "kill-2"),
                expected_live,
                "{case}"
            );
            // Poll 5 flushes `parent`: `[Child 2 (if not Poll 3), Prompt 2, STOPPED_NOTICE,
            // Send(child, T2), Child 3, KillAll_2]`.
            if !child_2_in_poll_3 {
                append_steps(&temp, "parent", &[message_step("child", "Child 2")]);
            }
            append_steps(&temp, "parent", &LiveStop::Interrupt.steps());
            append_steps(&temp, "parent", &send_child);
            append_steps(&temp, "parent", &[message_step("child", "Child 3")]);
            append_steps(&temp, "parent", &LiveStop::KillAll.steps());
            let expected_poll5: &[&str] = if child_2_in_poll_3 {
                &["child completed: Child 3"]
            } else {
                &["child completed: Child 2", "child completed: Child 3"]
            };
            assert_eq!(
                poll_and_restore(&mut adapter, &reader),
                expected_poll5,
                "{case}"
            );
            // Poll 6 flushes `child`: lagged Turn 1 `Nested 1` (if `nested_2` case) + Turn 2's
            // real wake -> MUST emit `child stopped`.
            if resume_existing_nested {
                append_steps(&temp, "child", &[message_step("nested", "Nested 2")]);
                assert_eq!(
                    poll_and_restore(&mut adapter, &reader),
                    ["nested completed: Nested 2", "child stopped"],
                    "{case}: Turn 2 Nested 2 wake must not be eaten by Turn 1 Child 2 debt"
                );
            } else {
                append_steps(&temp, "child", &[message_step("nested", "Nested 1")]);
                append_steps(&temp, "child", &[message_step("nested_2", "Nested2 1")]);
                assert_eq!(
                    poll_and_restore(&mut adapter, &reader),
                    [
                        "nested completed: Nested 1",
                        "nested_2 completed: Nested2 1",
                        "child stopped",
                    ],
                    "{case}: Turn 2 Nested2 1 wake must not be eaten by Turn 1 Child 2 debt"
                );
            }
            assert_nothing_runs(&mut adapter, &reader, &temp, &case);
        }
    }

    // Case R6-3(1c): Transcript-only Turn 1 `Interrupt 1` flushed in Poll 3 ahead of Turn 2's
    // `Send(child, T2)` while Turn 2's `KillAll_2` is unread in `unread_live`.
    let temp = home::Home::empty();
    let (mut adapter, reader) = session_with_nested(&temp, true);
    append_steps(&temp, "parent", &[message_step("child", "Child 1")]);
    assert_eq!(
        poll_and_restore(&mut adapter, &reader),
        ["child completed: Child 1"]
    );
    send_prompt(&mut adapter, "p2", "Go on");
    let _ = drain_events(&mut adapter);
    feed_live_tool(
        &mut adapter,
        "parent",
        "send-child-t2",
        "send_message",
        &more_child,
        "Sent.",
    );
    let _ = drain_events(&mut adapter);
    append_steps(
        &temp,
        "child",
        &tool_steps("invoke_subagent", &start, &started_output("nested_2")),
    );
    assert_eq!(
        poll_and_restore(&mut adapter, &reader),
        ["nested_2 started"]
    );
    assert_eq!(
        LiveStop::KillAll.feed(&mut adapter, "kill-2"),
        ["nested stopped", "nested_2 stopped", "child stopped"]
    );
    append_steps(&temp, "parent", &[message_step("child", "Child 2")]);
    append_steps(&temp, "parent", &LiveStop::Interrupt.steps());
    append_steps(&temp, "parent", &send_child);
    append_steps(&temp, "parent", &[message_step("child", "Child 3")]);
    append_steps(&temp, "parent", &LiveStop::KillAll.steps());
    assert_eq!(
        poll_and_restore(&mut adapter, &reader),
        ["child completed: Child 2", "child completed: Child 3"]
    );
    append_steps(&temp, "child", &[message_step("nested", "Nested 1")]);
    append_steps(&temp, "child", &[message_step("nested_2", "Nested2 1")]);
    assert_eq!(
        poll_and_restore(&mut adapter, &reader),
        [
            "nested completed: Nested 1",
            "nested_2 completed: Nested2 1",
            "child stopped",
        ],
        "R6-3(1c): transcript-only Turn 1 interrupt + Turn 2 resume must clear Turn 1 debt"
    );
    assert_nothing_runs(&mut adapter, &reader, &temp, "R6-3(1c)");

    // Case R6-3(2): `wake_starter_from_answer`'s `pending_live_stop && !was_stopped_while_idle`
    // `else` branch must consume `unawaited_direct_answers` when `is_told_later_before_clear` is
    // true so a subsequent real wake from `nested_b` still emits `child stopped`.
    let temp = home::Home::empty();
    let (mut adapter, reader) = session_with_nested(&temp, true);
    append_steps(
        &temp,
        "child",
        &tool_steps("invoke_subagent", &start, &started_output("nested_b")),
    );
    append_steps(&temp, "nested_b", &[message_step("child", "Go")]);
    append_steps(&temp, "parent", &[message_step("child", "Child 1")]);
    assert_eq!(
        poll_and_restore(&mut adapter, &reader),
        ["nested_b started", "child completed: Child 1"]
    );
    // Poll 2 flushes unawaited `Child 2` (before any stop arrives) -> persists debt = 1.
    append_steps(&temp, "parent", &[message_step("child", "Child 2")]);
    assert_eq!(
        poll_and_restore(&mut adapter, &reader),
        ["child completed: Child 2"]
    );
    // Live `Send(child, "Run 2")` + live `KillAll` (`is_told_later_before_clear(&child) == true`,
    // `answered_since_told` empty!).
    feed_live_tool(
        &mut adapter,
        "parent",
        "send-child-r2",
        "send_message",
        &more_child,
        "Sent.",
    );
    let _ = drain_events(&mut adapter);
    assert_eq!(
        LiveStop::KillAll.feed(&mut adapter, "kill-1"),
        ["nested stopped", "nested_b stopped", "child stopped"]
    );
    // Poll 3 flushes `child: [Nested 2]` while `Send(child)` and `KillAll` are still unread:
    // enters `pending_live_stop && !was_stopped_while_idle` `else` branch and MUST consume debt.
    append_steps(&temp, "child", &[message_step("nested", "Nested 2")]);
    assert_eq!(
        poll_and_restore(&mut adapter, &reader),
        ["nested completed: Nested 2"]
    );
    // Poll 4 flushes `parent: [Send(child), Child 3, KillAll]`.
    append_steps(&temp, "parent", &send_child);
    append_steps(&temp, "parent", &[message_step("child", "Child 3")]);
    append_steps(&temp, "parent", &LiveStop::KillAll.steps());
    assert_eq!(
        poll_and_restore(&mut adapter, &reader),
        ["child completed: Child 3"]
    );
    // Poll 5 flushes `child: [NestedB 1]` (a real wake after `Child 3`) -> MUST emit `child stopped`.
    append_steps(&temp, "child", &[message_step("nested_b", "NestedB 1")]);
    assert_eq!(
        poll_and_restore(&mut adapter, &reader),
        ["nested_b completed: NestedB 1", "child stopped"],
        "R6-3(2): Nested 2 must have consumed Child 2's debt so NestedB 1 still emits child stopped"
    );
    assert_nothing_runs(&mut adapter, &reader, &temp, "R6-3(2)");
}

/// R6-4 of #903: Pre-stop unawaited direct (`Child 2`) and nested (`Nested 2`) answers read in a
/// poll before any stop arrives must persist across polls so all 8 cross-poll members (1a-1d
/// direct, 2a-2d nested) neither emit a spurious `Stopped` nor leave the idle Subagent stuck
/// running.
#[test]
fn pre_stop_unawaited_direct_and_nested_answers_persist_across_polls() {
    let more_child = json!({ "Recipient": "child", "Message": "Run 2" });
    let send_child = tool_steps("send_message", &more_child, "Sent.");
    let kill_nested = json!({ "Action": "kill", "ConversationIds": ["nested"] });
    let child_kill_nested = tool_steps("manage_subagents", &kill_nested, "Killed.");

    // Direct 1a: Poll 2 flushes `parent: [Child 2]` alone -> live `KillAll`/`Interrupt` -> Poll 3
    // `child: [Nested 2]` -> Poll 4 `parent: [stop]` -> no spurious `child stopped`.
    for stop in [LiveStop::KillAll, LiveStop::Interrupt] {
        let case = format!("R6-4 direct 1a stop={stop:?}");
        let temp = home::Home::empty();
        let (mut adapter, reader) = session_with_nested(&temp, true);
        append_steps(&temp, "parent", &[message_step("child", "Child 1")]);
        assert_eq!(
            poll_and_restore(&mut adapter, &reader),
            ["child completed: Child 1"],
            "{case}"
        );
        append_steps(&temp, "parent", &[message_step("child", "Child 2")]);
        assert_eq!(
            poll_and_restore(&mut adapter, &reader),
            ["child completed: Child 2"],
            "{case}"
        );
        assert_eq!(
            stop.feed(&mut adapter, "stop-1"),
            ["nested stopped"],
            "{case}"
        );
        append_steps(&temp, "child", &[message_step("nested", "Nested 2")]);
        assert_eq!(
            poll_and_restore(&mut adapter, &reader),
            ["nested completed: Nested 2"],
            "{case}"
        );
        append_steps(&temp, "parent", &stop.steps());
        assert_eq!(
            poll_and_restore(&mut adapter, &reader),
            [""; 0],
            "{case}: Poll 4 stop must not emit spurious child stopped"
        );
        assert_nothing_runs(&mut adapter, &reader, &temp, &case);
    }

    // Direct 1b: Poll 2 flushes `parent: [Child 2]` alone -> Poll 3 flushes live `KillAll` (or
    // transcript-only `Interrupt`) -> Poll 4 flushes `child: [Nested 2]` -> no spurious
    // `child stopped`.
    for transcript_only_interrupt in [false, true] {
        let case = format!("R6-4 direct 1b transcript_only={transcript_only_interrupt}");
        let temp = home::Home::empty();
        let (mut adapter, reader) = session_with_nested(&temp, true);
        append_steps(&temp, "parent", &[message_step("child", "Child 1")]);
        assert_eq!(
            poll_and_restore(&mut adapter, &reader),
            ["child completed: Child 1"],
            "{case}"
        );
        append_steps(&temp, "parent", &[message_step("child", "Child 2")]);
        assert_eq!(
            poll_and_restore(&mut adapter, &reader),
            ["child completed: Child 2"],
            "{case}"
        );
        if transcript_only_interrupt {
            append_steps(&temp, "parent", &LiveStop::Interrupt.steps());
            assert_eq!(
                poll_and_restore(&mut adapter, &reader),
                ["nested stopped"],
                "{case}"
            );
        } else {
            assert_eq!(
                LiveStop::KillAll.feed(&mut adapter, "stop-1"),
                ["nested stopped"],
                "{case}"
            );
            append_steps(&temp, "parent", &LiveStop::KillAll.steps());
            assert_eq!(poll_and_restore(&mut adapter, &reader), [""; 0], "{case}");
        }
        append_steps(&temp, "child", &[message_step("nested", "Nested 2")]);
        assert_eq!(
            poll_and_restore(&mut adapter, &reader),
            ["nested completed: Nested 2"],
            "{case}: Poll 4 Nested 2 must cancel Child 2 debt without emitting child stopped"
        );
        assert_nothing_runs(&mut adapter, &reader, &temp, &case);
    }

    // Direct 1c: Poll 2 flushes `parent: [Child 2]` alone -> NO stop yet -> Poll 3 flushes
    // `child: [Nested 2]` -> later live `KillAll` must emit `[]` (child not stuck running).
    let temp = home::Home::empty();
    let (mut adapter, reader) = session_with_nested(&temp, true);
    append_steps(&temp, "parent", &[message_step("child", "Child 1")]);
    assert_eq!(
        poll_and_restore(&mut adapter, &reader),
        ["child completed: Child 1"]
    );
    append_steps(&temp, "parent", &[message_step("child", "Child 2")]);
    assert_eq!(
        poll_and_restore(&mut adapter, &reader),
        ["child completed: Child 2"]
    );
    append_steps(&temp, "child", &[message_step("nested", "Nested 2")]);
    assert_eq!(
        poll_and_restore(&mut adapter, &reader),
        ["nested completed: Nested 2"]
    );
    assert_eq!(
        LiveStop::KillAll.feed(&mut adapter, "stop-later"),
        [""; 0],
        "R6-4 direct 1c: idle child must not be marked running by already-answered Nested 2"
    );
    append_steps(&temp, "parent", &LiveStop::KillAll.steps());
    assert_eq!(poll_and_restore(&mut adapter, &reader), [""; 0]);
    assert_nothing_runs(&mut adapter, &reader, &temp, "R6-4 direct 1c");

    // Direct 1d: Poll 2 flushes `parent: [Child 2, Send(child, "Run 2")]` -> Poll 3 flushes
    // `parent: [Child 3, transcript-only Interrupt]` -> Poll 4 flushes `child: [Nested 2]` -> no
    // spurious `child stopped`.
    let temp = home::Home::empty();
    let (mut adapter, reader) = session_with_nested(&temp, true);
    append_steps(&temp, "parent", &[message_step("child", "Child 1")]);
    assert_eq!(
        poll_and_restore(&mut adapter, &reader),
        ["child completed: Child 1"]
    );
    feed_live_tool(
        &mut adapter,
        "parent",
        "send-child-r2",
        "send_message",
        &more_child,
        "Sent.",
    );
    let _ = drain_events(&mut adapter);
    append_steps(&temp, "parent", &[message_step("child", "Child 2")]);
    append_steps(&temp, "parent", &send_child);
    assert_eq!(
        poll_and_restore(&mut adapter, &reader),
        ["child completed: Child 2"]
    );
    append_steps(&temp, "parent", &[message_step("child", "Child 3")]);
    append_steps(&temp, "parent", &LiveStop::Interrupt.steps());
    assert_eq!(
        poll_and_restore(&mut adapter, &reader),
        ["nested stopped", "child completed: Child 3"]
    );
    append_steps(&temp, "child", &[message_step("nested", "Nested 2")]);
    assert_eq!(
        poll_and_restore(&mut adapter, &reader),
        ["nested completed: Nested 2"],
        "R6-4 direct 1d: Child 2 debt must survive same-Turn Send(child) across polls"
    );
    assert_nothing_runs(&mut adapter, &reader, &temp, "R6-4 direct 1d");

    // Nested 2a: `session_with_deep(&temp, true)` + `Nested 1` -> Poll 2 flushes `child: [Nested 2]`
    // alone -> live `KillAll`/`Interrupt` -> Poll 3 `nested: [Deep 2]` -> Poll 4 `parent: [stop]`
    // -> no spurious `nested stopped`.
    for stop in [LiveStop::KillAll, LiveStop::Interrupt] {
        let case = format!("R6-4 nested 2a stop={stop:?}");
        let temp = home::Home::empty();
        let (mut adapter, reader) = session_with_deep(&temp, true);
        append_steps(&temp, "child", &[message_step("nested", "Nested 1")]);
        assert_eq!(
            poll_and_restore(&mut adapter, &reader),
            ["nested completed: Nested 1"],
            "{case}"
        );
        append_steps(&temp, "child", &[message_step("nested", "Nested 2")]);
        assert_eq!(
            poll_and_restore(&mut adapter, &reader),
            ["nested completed: Nested 2"],
            "{case}"
        );
        assert_eq!(
            stop.feed(&mut adapter, "stop-1"),
            ["deep stopped", "child stopped"],
            "{case}"
        );
        append_steps(&temp, "nested", &[message_step("deep", "Deep 2")]);
        assert_eq!(
            poll_and_restore(&mut adapter, &reader),
            ["deep completed: Deep 2"],
            "{case}"
        );
        append_steps(&temp, "parent", &stop.steps());
        assert_eq!(
            poll_and_restore(&mut adapter, &reader),
            [""; 0],
            "{case}: Poll 4 stop must not emit spurious nested stopped"
        );
        assert_nothing_runs(&mut adapter, &reader, &temp, &case);
    }

    // Nested 2b: Poll 2 flushes `child: [Nested 2]` alone -> Poll 3 flushes live `KillAll` (or
    // transcript-only `Interrupt`) -> Poll 4 flushes `nested: [Deep 2]` -> no spurious
    // `nested stopped`.
    for transcript_only_interrupt in [false, true] {
        let case = format!("R6-4 nested 2b transcript_only={transcript_only_interrupt}");
        let temp = home::Home::empty();
        let (mut adapter, reader) = session_with_deep(&temp, true);
        append_steps(&temp, "child", &[message_step("nested", "Nested 1")]);
        assert_eq!(
            poll_and_restore(&mut adapter, &reader),
            ["nested completed: Nested 1"],
            "{case}"
        );
        append_steps(&temp, "child", &[message_step("nested", "Nested 2")]);
        assert_eq!(
            poll_and_restore(&mut adapter, &reader),
            ["nested completed: Nested 2"],
            "{case}"
        );
        if transcript_only_interrupt {
            append_steps(&temp, "parent", &LiveStop::Interrupt.steps());
            assert_eq!(
                poll_and_restore(&mut adapter, &reader),
                ["deep stopped", "child stopped"],
                "{case}"
            );
        } else {
            assert_eq!(
                LiveStop::KillAll.feed(&mut adapter, "stop-1"),
                ["deep stopped", "child stopped"],
                "{case}"
            );
            append_steps(&temp, "parent", &LiveStop::KillAll.steps());
            assert_eq!(poll_and_restore(&mut adapter, &reader), [""; 0], "{case}");
        }
        append_steps(&temp, "nested", &[message_step("deep", "Deep 2")]);
        assert_eq!(
            poll_and_restore(&mut adapter, &reader),
            ["deep completed: Deep 2"],
            "{case}: Poll 4 Deep 2 must cancel Nested 2 debt without emitting nested stopped"
        );
        assert_nothing_runs(&mut adapter, &reader, &temp, &case);
    }

    // Nested 2c: Poll 2 flushes `child: [Nested 2]` alone -> Poll 3 flushes `child:
    // [manage_subagents(kill, [nested])]` -> Poll 4 flushes `nested: [Deep 2]` -> no spurious
    // `nested stopped`.
    let temp = home::Home::empty();
    let (mut adapter, reader) = session_with_deep(&temp, true);
    append_steps(&temp, "child", &[message_step("nested", "Nested 1")]);
    assert_eq!(
        poll_and_restore(&mut adapter, &reader),
        ["nested completed: Nested 1"]
    );
    append_steps(&temp, "child", &[message_step("nested", "Nested 2")]);
    assert_eq!(
        poll_and_restore(&mut adapter, &reader),
        ["nested completed: Nested 2"]
    );
    append_steps(&temp, "child", &child_kill_nested);
    assert_eq!(poll_and_restore(&mut adapter, &reader), ["deep stopped"]);
    append_steps(&temp, "nested", &[message_step("deep", "Deep 2")]);
    assert_eq!(
        poll_and_restore(&mut adapter, &reader),
        ["deep completed: Deep 2"],
        "R6-4 nested 2c: child kill must seed balance=-1 from persisted Nested 2 debt"
    );
    assert_eq!(
        LiveStop::KillAll.feed(&mut adapter, "cleanup"),
        ["child stopped"]
    );
    append_steps(&temp, "parent", &LiveStop::KillAll.steps());
    assert_eq!(poll_and_restore(&mut adapter, &reader), [""; 0]);
    assert_nothing_runs(&mut adapter, &reader, &temp, "R6-4 nested 2c");

    // Nested 2d: Poll 2 flushes `child: [Nested 2]` alone -> NO stop yet -> Poll 3 flushes
    // `nested: [Deep 2]` -> later live `KillAll` emits only `["child stopped"]`.
    let temp = home::Home::empty();
    let (mut adapter, reader) = session_with_deep(&temp, true);
    append_steps(&temp, "child", &[message_step("nested", "Nested 1")]);
    assert_eq!(
        poll_and_restore(&mut adapter, &reader),
        ["nested completed: Nested 1"]
    );
    append_steps(&temp, "child", &[message_step("nested", "Nested 2")]);
    assert_eq!(
        poll_and_restore(&mut adapter, &reader),
        ["nested completed: Nested 2"]
    );
    append_steps(&temp, "nested", &[message_step("deep", "Deep 2")]);
    assert_eq!(
        poll_and_restore(&mut adapter, &reader),
        ["deep completed: Deep 2"]
    );
    assert_eq!(
        LiveStop::KillAll.feed(&mut adapter, "stop-later"),
        ["child stopped"],
        "R6-4 nested 2d: idle nested must not be left in running_nested by already-answered Deep 2"
    );
    append_steps(&temp, "parent", &LiveStop::KillAll.steps());
    assert_eq!(poll_and_restore(&mut adapter, &reader), [""; 0]);
    assert_nothing_runs(&mut adapter, &reader, &temp, "R6-4 nested 2d");
}

/// R6-5 of #903: Child-transcript `send_message` in the `if is_pre_stop` branch when `!from_idle`
/// must remove `recipient` from `stale_for_starter_wake` and propagate `sender`'s clear boundary
/// to `recipient`, so both 2-level (`child <- nested`) and 3-level (`nested <- deep`) Turn 2
/// starter resumes under unread Turn 2 live stops still emit the woken starter's real `Stopped`.
#[test]
fn pre_stop_child_send_from_active_starter_clears_stale_wake_and_propagates_clear_boundary() {
    let more_child = json!({ "Recipient": "child", "Message": "Turn 2" });
    let more_nested = json!({ "Recipient": "nested", "Message": "Turn 2 nested" });
    let more_deep = json!({ "Recipient": "deep", "Message": "Turn 2 deep" });
    let send_child = tool_steps("send_message", &more_child, "Sent.");
    let send_nested = tool_steps("send_message", &more_nested, "Sent.");
    let send_deep = tool_steps("send_message", &more_deep, "Sent.");

    // Case R6-5(1): 2-level (`child <- nested`), across all live stop kinds (`KillAll`,
    // `Interrupt` kept unread behind an unrelated live call, and `Kill`) and both same-poll and
    // split-poll flush orders.
    let start_other = json!({ "Role": "W2", "Prompt": "Other" });
    let more_other = json!({ "Recipient": "other", "Message": "Ping" });
    let send_other = tool_steps("send_message", &more_other, "Sent.");
    for stop in LiveStop::ALL {
        for split_answer_poll in [false, true] {
            let case = format!("R6-5(1) 2-level stop={stop:?} split={split_answer_poll}");
            let temp = home::Home::empty();
            let (mut adapter, reader) = session_with_nested(&temp, false);
            if stop == LiveStop::Interrupt {
                feed_live_tool(
                    &mut adapter,
                    "parent",
                    "start-other",
                    "invoke_subagent",
                    &start_other,
                    &started_output("other"),
                );
                assert_eq!(lifecycle(&drain_events(&mut adapter)), ["other started"]);
                append_steps(
                    &temp,
                    "parent",
                    &tool_steps("invoke_subagent", &start_other, &started_output("other")),
                );
                append_steps(&temp, "parent", &[message_step("other", "Other 1")]);
            }
            append_steps(&temp, "parent", &[message_step("child", "Child 1")]);
            let expected_poll1: &[&str] = if stop == LiveStop::Interrupt {
                &["other completed: Other 1", "child completed: Child 1"]
            } else {
                &["child completed: Child 1"]
            };
            assert_eq!(
                poll_and_restore(&mut adapter, &reader),
                expected_poll1,
                "{case}"
            );
            assert_eq!(
                LiveStop::Interrupt.feed(&mut adapter, "stop-1"),
                [""; 0],
                "{case}"
            );
            assert_eq!(poll_and_restore(&mut adapter, &reader), [""; 0], "{case}");

            // Turn 2: `Prompt 2` + live `Send(child, T2)`.
            let p2 = send_prompt(&mut adapter, "p2", "Go on");
            let _ = drain_events(&mut adapter);
            feed_live_tool(
                &mut adapter,
                "parent",
                "send-child-t2",
                "send_message",
                &more_child,
                "Sent.",
            );
            let _ = drain_events(&mut adapter);
            // Poll 3 flushes `parent: [Prompt 2, STOPPED_NOTICE, Send(child, T2)]` -> inserts
            // `nested` into `stale_for_starter_wake`.
            append_steps(&temp, "parent", &LiveStop::Interrupt.steps());
            append_steps(&temp, "parent", &send_child);
            assert_eq!(poll_and_restore(&mut adapter, &reader), [""; 0], "{case}");
            // Poll 4 flushes `parent: [Child 2]` (`child` idle after sending `Send(nested, T2)`).
            append_steps(&temp, "parent", &[message_step("child", "Child 2")]);
            assert_eq!(
                poll_and_restore(&mut adapter, &reader),
                ["child completed: Child 2"],
                "{case}"
            );

            // Live Turn 2 stop fires while `Send(nested, T2)` and `Nested 2` are still unread.
            // For `Interrupt`, an unrelated unread live call on `other` keeps `Interrupt_2` unread
            // in `unread_live` during Poll 5 (`from_idle == false`).
            if stop == LiveStop::Interrupt {
                feed_live_tool(
                    &mut adapter,
                    "parent",
                    "send-other-t2",
                    "send_message",
                    &more_other,
                    "Sent.",
                );
                let _ = drain_events(&mut adapter);
                assert_eq!(
                    interrupt_prompts(&mut adapter, &[p2]),
                    ["other stopped"],
                    "{case}"
                );
            } else {
                assert_eq!(stop.feed(&mut adapter, "stop-2"), [""; 0], "{case}");
            }

            if split_answer_poll {
                // Poll 5 reads `child: [Send(nested, T2)]` alone while `stop` is unread.
                append_steps(&temp, "child", &send_nested);
                assert_eq!(
                    poll_and_restore(&mut adapter, &reader),
                    ["nested stopped"],
                    "{case}"
                );
                // Poll 6 flushes `parent: [stop]` (plus `send_other` for `Interrupt`).
                if stop == LiveStop::Interrupt {
                    append_steps(&temp, "parent", &send_other);
                }
                append_steps(&temp, "parent", &stop.steps());
                assert_eq!(poll_and_restore(&mut adapter, &reader), [""; 0], "{case}");
                // Poll 7 reads `child: [Nested 2]` -> MUST wake `child` and emit `child stopped`.
                append_steps(&temp, "child", &[message_step("nested", "Nested 2")]);
                assert_eq!(
                    poll_and_restore(&mut adapter, &reader),
                    ["nested completed: Nested 2", "child stopped"],
                    "{case}: split-poll Turn 2 Nested 2 must emit child stopped"
                );
            } else {
                // Poll 5 reads `child: [Send(nested, T2), Nested 2]` while `stop` is unread.
                append_steps(&temp, "child", &send_nested);
                append_steps(&temp, "child", &[message_step("nested", "Nested 2")]);
                assert_eq!(
                    poll_and_restore(&mut adapter, &reader),
                    ["nested completed: Nested 2"],
                    "{case}"
                );
                // Poll 6 flushes `parent: [stop]` -> MUST emit `child stopped`.
                if stop == LiveStop::Interrupt {
                    append_steps(&temp, "parent", &send_other);
                }
                append_steps(&temp, "parent", &stop.steps());
                assert_eq!(
                    poll_and_restore(&mut adapter, &reader),
                    ["child stopped"],
                    "{case}: Turn 2 stop must emit child stopped after Nested 2 wake"
                );
            }
            assert_nothing_runs(&mut adapter, &reader, &temp, &case);
        }
    }

    // Case R6-5(2): 3-level (`nested <- deep`), both when `Send(child, T2)` is still unread in
    // `unread_live` and when `parent` already flushed `Send(child, T2)` before `KillAll_2`.
    for parent_flushed_send_child in [false, true] {
        let case = format!("R6-5(2) 3-level parent_flushed={parent_flushed_send_child}");
        let temp = home::Home::empty();
        let (mut adapter, reader) = session_with_deep(&temp, false);
        append_steps(&temp, "child", &[message_step("nested", "Nested 1")]);
        append_steps(&temp, "parent", &[message_step("child", "Child 1")]);
        assert_eq!(
            poll_and_restore(&mut adapter, &reader),
            ["nested completed: Nested 1", "child completed: Child 1"],
            "{case}"
        );
        assert_eq!(
            LiveStop::Interrupt.feed(&mut adapter, "stop-1"),
            [""; 0],
            "{case}"
        );
        assert_eq!(poll_and_restore(&mut adapter, &reader), [""; 0], "{case}");

        // Turn 2: `Prompt 2` + live `Send(child, T2)`.
        send_prompt(&mut adapter, "p2", "Go on");
        let _ = drain_events(&mut adapter);
        feed_live_tool(
            &mut adapter,
            "parent",
            "send-child-t2",
            "send_message",
            &more_child,
            "Sent.",
        );
        let _ = drain_events(&mut adapter);
        if parent_flushed_send_child {
            append_steps(&temp, "parent", &LiveStop::Interrupt.steps());
            append_steps(&temp, "parent", &send_child);
        }
        // Poll 3 reads `child: [Send(nested, T2), Nested 2]` -> marks `deep` stale and attaches
        // `cleared_cut_off_nested = {nested}` onto `Send(child, T2)` when unread.
        append_steps(&temp, "child", &send_nested);
        append_steps(&temp, "child", &[message_step("nested", "Nested 2")]);
        assert_eq!(
            poll_and_restore(&mut adapter, &reader),
            ["nested completed: Nested 2"],
            "{case}"
        );

        // Live `KillAll_2` fires -> emits `["child stopped"]`.
        assert_eq!(
            LiveStop::KillAll.feed(&mut adapter, "kill-2"),
            ["child stopped"],
            "{case}"
        );

        // Poll 4 reads `nested: [Send(deep, T2), Deep 2]`.
        append_steps(&temp, "nested", &send_deep);
        append_steps(&temp, "nested", &[message_step("deep", "Deep 2")]);
        if !parent_flushed_send_child {
            assert_eq!(
                poll_and_restore(&mut adapter, &reader),
                ["deep completed: Deep 2", "nested stopped"],
                "{case}: post-clear Deep 2 wake must emit nested stopped"
            );
            append_steps(&temp, "parent", &LiveStop::Interrupt.steps());
            append_steps(&temp, "parent", &send_child);
            append_steps(&temp, "parent", &LiveStop::KillAll.steps());
            assert_eq!(poll_and_restore(&mut adapter, &reader), [""; 0], "{case}");
        } else {
            assert_eq!(
                poll_and_restore(&mut adapter, &reader),
                ["deep completed: Deep 2"],
                "{case}"
            );
            append_steps(&temp, "parent", &LiveStop::KillAll.steps());
            assert_eq!(
                poll_and_restore(&mut adapter, &reader),
                ["nested stopped"],
                "{case}: Turn 2 KillAll_2 flush must emit nested stopped"
            );
        }
        assert_nothing_runs(&mut adapter, &reader, &temp, &case);
    }

    // Sibling (Spec review Bug #5): 3-level (`nested <- deep`) when Turn 2's `Send(child, T2)` is
    // left out of live output so `nested` clears via `pending_cleared_cut_off_nested` and
    // `KillAll_2` records `re_cut_off_pending_clear`.
    {
        let case = "R6-5(2) 3-level left-out Send(child, T2) pending_cleared_cut_off_nested";
        let temp = home::Home::empty();
        let (mut adapter, reader) = session_with_deep(&temp, false);
        let kill_nested = json!({ "Action": "kill", "ConversationIds": ["nested"] });
        append_steps(
            &temp,
            "child",
            &tool_steps("manage_subagents", &kill_nested, "Killed."),
        );
        append_steps(&temp, "parent", &[message_step("child", "Child 1")]);
        assert_eq!(
            poll_and_restore(&mut adapter, &reader),
            ["nested stopped", "child completed: Child 1"],
            "{case}"
        );

        // Turn 2: `Prompt 2` + left-out `Send(child, T2)`. Poll 3 reads
        // `child: [Send(nested, T2), Nested 2]` -> puts `nested` into
        // `pending_cleared_cut_off_nested` and marks `deep` stale.
        send_prompt(&mut adapter, "p2", "Go on");
        let _ = drain_events(&mut adapter);
        append_steps(&temp, "child", &send_nested);
        append_steps(&temp, "child", &[message_step("nested", "Nested 2")]);
        assert_eq!(
            poll_and_restore(&mut adapter, &reader),
            ["nested completed: Nested 2"],
            "{case}"
        );

        // Live `KillAll_2` fires -> records `re_cut_off_pending_clear = {nested}` and stops
        // `child` (woken by `Nested 2`).
        assert_eq!(
            LiveStop::KillAll.feed(&mut adapter, "kill-2"),
            ["child stopped"],
            "{case}"
        );

        // Poll 4 reads `nested: [Send(deep, T2), Deep 2]` -> must propagate pending clear and emit
        // `nested stopped` via `post_clear_live_stop` on `re_cut_off_pending_clear`.
        append_steps(&temp, "nested", &send_deep);
        append_steps(&temp, "nested", &[message_step("deep", "Deep 2")]);
        assert_eq!(
            poll_and_restore(&mut adapter, &reader),
            ["deep completed: Deep 2", "nested stopped"],
            "{case}: post-clear Deep 2 wake under pending clear must emit nested stopped"
        );
        append_steps(&temp, "parent", &[prompt_step("Go on")]);
        append_steps(&temp, "parent", &send_child);
        append_steps(&temp, "parent", &LiveStop::KillAll.steps());
        assert_eq!(poll_and_restore(&mut adapter, &reader), [""; 0], "{case}");
        assert_nothing_runs(&mut adapter, &reader, &temp, case);
    }
}

#[test]
fn state_blob_persists_deferred_clear_and_unawaited_nested_fields() {
    let start = json!({ "Role": "W", "Prompt": "Go" });
    let parent = "00000000-0000-4000-8000-000000000050";
    let child_b = "00000000-0000-4000-8000-000000000051";
    let nested_b = "00000000-0000-4000-8000-000000000052";
    let child_c = "00000000-0000-4000-8000-000000000053";
    let nested_c = "00000000-0000-4000-8000-000000000054";
    let child_a = "00000000-0000-4000-8000-000000000055";
    let nested_a = "00000000-0000-4000-8000-000000000056";
    let deep_a = "00000000-0000-4000-8000-000000000057";
    let child_d = "00000000-0000-4000-8000-000000000058";
    let nested_d = "00000000-0000-4000-8000-000000000059";

    let temp = home::Home::empty();
    let reader = temp.reader();
    let (mut adapter, _) = open_session("1.6.4", None, parent);

    // Start `child_a -> nested_a -> deep_a` (completing Turn 1) and `child_b/c/d -> nested_b/c/d`
    // (each killed by its starter so `nested_b/c/d` enter `cut_off_nested` and
    // `cut_off_awaiting_ancestor_resume`).
    for (call_id, child) in [
        ("c-invoke-a", child_a),
        ("c-invoke-b", child_b),
        ("c-invoke-c", child_c),
        ("c-invoke-d", child_d),
    ] {
        feed_live_tool(&mut adapter, parent, call_id, "invoke_subagent", &start, "");
        append_steps(
            &temp,
            parent,
            &tool_steps("invoke_subagent", &start, &started_output(child)),
        );
    }
    let _ = drain_events(&mut adapter);

    append_steps(&temp, child_a, &[message_step(parent, "Go")]);
    append_steps(
        &temp,
        child_a,
        &tool_steps("invoke_subagent", &start, &started_output(nested_a)),
    );
    append_steps(&temp, nested_a, &[message_step(child_a, "Go")]);
    append_steps(
        &temp,
        nested_a,
        &tool_steps("invoke_subagent", &start, &started_output(deep_a)),
    );
    append_steps(&temp, deep_a, &[message_step(nested_a, "Go")]);
    append_steps(&temp, nested_a, &[message_step(deep_a, "DA1")]);
    append_steps(&temp, child_a, &[message_step(nested_a, "NA1")]);
    append_steps(&temp, parent, &[message_step(child_a, "CA1")]);

    for (child, nested) in [
        (child_b, nested_b),
        (child_c, nested_c),
        (child_d, nested_d),
    ] {
        append_steps(&temp, child, &[message_step(parent, "Go")]);
        append_steps(
            &temp,
            child,
            &tool_steps("invoke_subagent", &start, &started_output(nested)),
        );
        append_steps(&temp, nested, &[message_step(child, "Go")]);
        append_steps(
            &temp,
            child,
            &tool_steps(
                "manage_subagents",
                &json!({ "Action": "kill", "ConversationIds": [nested] }),
                "Killed.",
            ),
        );
        append_steps(&temp, parent, &[message_step(child, "Bye")]);
    }
    let _ = poll_and_restore(&mut adapter, &reader);

    // Left-out resume of `child_b` writes `send_message(nested_b)` -> `pending_cleared_cut_off_nested`.
    let send_nb = json!({ "Recipient": nested_b, "Message": "Again" });
    append_steps(
        &temp,
        child_b,
        &tool_steps("send_message", &send_nb, "Sent."),
    );
    assert_eq!(poll_and_restore(&mut adapter, &reader), [""; 0]);

    // Turn 1 live Interrupt fires and pops -> `popped_interrupts[0].re_cut_off_pending_clear`
    // records `nested_b`.
    let p1 = send_prompt(&mut adapter, "p1", "Start");
    let _ = drain_events(&mut adapter);
    assert_eq!(
        interrupt_prompts(&mut adapter, &[p1]),
        [format!("{nested_b} stopped")]
    );
    assert_eq!(poll_and_restore(&mut adapter, &reader), [""; 0]);

    // Turn 2: open `p2` (kept unread so `popped_interrupts[0]` remains intact).
    send_prompt(&mut adapter, "p2", "Continue");
    let _ = drain_events(&mut adapter);

    // Live unread `send_message(child_a)`: `child_a` resumes `nested_a`, receives `NA2`, then
    // receives an unawaited `NA3` -> `unawaited_nested_answers[nested_a] = 1`.
    let send_ca = json!({ "Recipient": child_a, "Message": "Turn 2 A" });
    feed_live_tool(
        &mut adapter,
        parent,
        "c-send-a",
        "send_message",
        &send_ca,
        "Sent.",
    );
    // Live cut-off `send_message(nested_d)` after `p2` lets `child_d`'s left-out resume defer
    // `nested_d` into `pending_cleared_cut_off_nested`.
    let send_nd_live = json!({ "Recipient": nested_d, "Message": "Live D" });
    feed_live_tool(
        &mut adapter,
        parent,
        "c-send-nd",
        "send_message",
        &send_nd_live,
        "Sent.",
    );
    let _ = drain_events(&mut adapter);

    let send_na = json!({ "Recipient": nested_a, "Message": "Again A" });
    append_steps(
        &temp,
        child_a,
        &tool_steps("send_message", &send_na, "Sent."),
    );
    append_steps(&temp, child_a, &[message_step(nested_a, "NA2")]);
    append_steps(&temp, child_a, &[message_step(nested_a, "NA3")]);

    let send_nd = json!({ "Recipient": nested_d, "Message": "Again D" });
    append_steps(
        &temp,
        child_d,
        &tool_steps("send_message", &send_nd, "Sent."),
    );
    append_steps(&temp, child_d, &[message_step(nested_d, "ND2")]);
    assert_eq!(
        poll_and_restore(&mut adapter, &reader),
        [
            format!("{nested_d} completed: ND2"),
            format!("{nested_a} completed: NA2"),
            format!("{nested_a} completed: NA3"),
        ]
    );

    // `child_d` kills idle `nested_d` while `pending_cleared_cut_off_nested` holds `nested_d` ->
    // `pending_clear_child_killed` records `nested_d`.
    append_steps(
        &temp,
        child_d,
        &tool_steps(
            "manage_subagents",
            &json!({ "Action": "kill", "ConversationIds": [nested_d] }),
            "Killed.",
        ),
    );
    // In-flight live `send_message(child_c)` stays open in `pending_calls` while `child_c` writes
    // `send_message(nested_c)` -> `in_flight_cleared_cut_off["c-send-c"]` records `nested_c`.
    let send_cc = json!({ "Recipient": child_c, "Message": "Turn 2 C" });
    feed_json(
        &mut adapter,
        &json!({
            "jsonrpc": "2.0",
            "method": "session/update",
            "params": {
                "sessionId": parent,
                "update": {
                    "sessionUpdate": "tool_call",
                    "toolCallId": "c-send-c",
                    "name": "send_message",
                    "title": "send_message",
                    "kind": "other",
                    "status": "in_progress",
                    "rawInput": send_cc
                }
            }
        }),
    );
    let _ = drain_events(&mut adapter);
    let send_nc = json!({ "Recipient": nested_c, "Message": "Turn 2 NC" });
    append_steps(
        &temp,
        child_c,
        &tool_steps("send_message", &send_nc, "Sent."),
    );
    assert_eq!(poll_and_restore(&mut adapter, &reader), [""; 0]);

    // Live `Kill(child_b)` stays unread in `unread_live` -> `LiveStep::re_cut_off_pending_clear`
    // records `nested_b`.
    feed_live_tool(
        &mut adapter,
        parent,
        "c-kill-b",
        "manage_subagents",
        &json!({ "Action": "kill", "ConversationIds": [child_b] }),
        "Killed.",
    );
    let _ = drain_events(&mut adapter);

    let blob = adapter.save_state().unwrap();
    let payload = &blob.payload;
    assert_eq!(payload["unawaited_nested_answers"], json!({ nested_a: 1 }));
    assert_eq!(
        payload["in_flight_cleared_cut_off"],
        json!({ "c-send-c": [nested_c] })
    );
    assert_eq!(payload["pending_clear_child_killed"], json!([nested_d]));
    assert_eq!(
        payload["cut_off_awaiting_ancestor_resume"],
        json!([nested_b, nested_c, nested_a, deep_a, nested_d])
    );
    assert_eq!(
        payload["popped_interrupts"][0]["re_cut_off_pending_clear"],
        json!([nested_b])
    );
    assert_eq!(
        payload["unread_live"].as_array().unwrap().last().unwrap()["re_cut_off_pending_clear"],
        json!([nested_b])
    );
    let restored = AgyAdapter::restore_state(&blob).unwrap();
    assert_eq!(restored.save_state().unwrap().payload, blob.payload);
}

#[test]
fn deferred_clear_and_prompt_matching_multi_turn_edge_cases() {
    let more_child = json!({ "Recipient": "child", "Message": "More child" });
    let more_nested = json!({ "Recipient": "nested", "Message": "More nested" });
    let more_deep = json!({ "Recipient": "deep", "Message": "More deep" });
    let send_child = tool_steps("send_message", &more_child, "Sent.");
    let send_nested = tool_steps("send_message", &more_nested, "Sent.");
    let send_deep = tool_steps("send_message", &more_deep, "Sent.");

    // Edge 1: Two consecutive same-text prompts separated by an unread `Interrupt 2` after a
    // popped `Interrupt 1`. The first `USER_INPUT("Go on") + STOPPED_NOTICE(T1)` must consume
    // `unread_live[0]` so the second `USER_INPUT("Go on") + STOPPED_NOTICE(T2)` consumes
    // `Interrupt 2` cleanly.
    {
        let temp = home::Home::empty();
        let (mut adapter, reader) = session_with_nested(&temp, false);
        append_steps(&temp, "parent", &[message_step("child", "Child 1")]);
        assert_eq!(
            poll_and_restore(&mut adapter, &reader),
            ["child completed: Child 1"]
        );
        let p1 = send_prompt(&mut adapter, "p1", "Start");
        let _ = drain_events(&mut adapter);
        append_steps(&temp, "parent", &[prompt_step("Start")]);
        assert_eq!(interrupt_prompts(&mut adapter, &[p1]), [""; 0]);
        assert_eq!(poll_and_restore(&mut adapter, &reader), [""; 0]);

        // Queue `Prompt("Go on")`, `Interrupt 2`, `Prompt("Go on")` in `unread_live`.
        let p2 = send_prompt(&mut adapter, "p2", "Go on");
        let _ = drain_events(&mut adapter);
        assert_eq!(interrupt_prompts(&mut adapter, &[p2]), [""; 0]);
        send_prompt(&mut adapter, "p3", "Go on");
        let _ = drain_events(&mut adapter);

        append_steps(
            &temp,
            "parent",
            &[
                prompt_step("Go on"),
                json!({
                    "type": "SYSTEM_MESSAGE",
                    "status": "DONE",
                    "content": STOPPED_NOTICE
                }),
                prompt_step("Go on"),
                json!({
                    "type": "SYSTEM_MESSAGE",
                    "status": "DONE",
                    "content": STOPPED_NOTICE
                }),
            ],
        );
        feed_live_text(&mut adapter, "parent", 40);
        assert_eq!(poll_and_restore(&mut adapter, &reader), [""; 0]);
        let payload = adapter.save_state().unwrap().payload;
        assert_eq!(payload["unread_live"], json!([]));
        assert_eq!(payload["popped_interrupts"], json!([]));
        assert_nothing_runs(&mut adapter, &reader, &temp, "edge 1 consecutive Go on");
    }

    // Edge 2: Live `send_nested` after a left-out `send_child` deferred `nested` into
    // `pending_cleared_cut_off_nested` must mark `nested` resumed in `note_unread_live_stops` so
    // `nested: [send_deep]` starts `deep` and live `KillAll_2` emits `deep stopped`.
    {
        let temp = home::Home::empty();
        let (mut adapter, reader) = session_with_deep(&temp, false);
        let kill_nested = json!({ "Action": "kill", "ConversationIds": ["nested"] });
        append_steps(
            &temp,
            "child",
            &tool_steps("manage_subagents", &kill_nested, "Killed."),
        );
        append_steps(&temp, "parent", &[message_step("child", "Child 1")]);
        assert_eq!(
            poll_and_restore(&mut adapter, &reader),
            ["nested stopped", "child completed: Child 1"]
        );
        // Left-out `send_child`: `child` writes `send_nested + Nested 2` ->
        // `pending_cleared_cut_off_nested = {nested}`.
        append_steps(&temp, "child", &send_nested);
        append_steps(&temp, "child", &[message_step("nested", "Nested 2")]);
        assert_eq!(
            poll_and_restore(&mut adapter, &reader),
            ["nested completed: Nested 2"]
        );
        // Live `send_nested` runs while `send_child` is still unread; `nested` sends `send_deep`.
        feed_live_tool(
            &mut adapter,
            "parent",
            "send-nested-t2",
            "send_message",
            &more_nested,
            "Sent.",
        );
        let _ = drain_events(&mut adapter);
        append_steps(&temp, "nested", &send_deep);
        assert_eq!(poll_and_restore(&mut adapter, &reader), [""; 0]);
        assert_eq!(
            LiveStop::KillAll.feed(&mut adapter, "kill-2"),
            ["deep stopped", "nested stopped", "child stopped"]
        );
        append_steps(&temp, "parent", &send_child);
        append_steps(&temp, "parent", &send_nested);
        append_steps(&temp, "parent", &LiveStop::KillAll.steps());
        feed_live_text(&mut adapter, "parent", 50);
        assert_eq!(poll_and_restore(&mut adapter, &reader), [""; 0]);
        assert_nothing_runs(
            &mut adapter,
            &reader,
            &temp,
            "edge 2 note_unread_live_stops",
        );
    }

    // Edge 3a: 3-level (`nested` kills `deep`), T2 `parent` messages `nested` directly and
    // `nested` resumes `deep` in a later poll; T3 `send_deep` must not stay deadlocked by
    // `cut_off_awaiting_ancestor_resume`.
    {
        let temp = home::Home::empty();
        let (mut adapter, reader) = session_with_deep(&temp, false);
        let kill_deep = json!({ "Action": "kill", "ConversationIds": ["deep"] });
        append_steps(
            &temp,
            "nested",
            &tool_steps("manage_subagents", &kill_deep, "Killed."),
        );
        append_steps(&temp, "child", &[message_step("nested", "Nested 1")]);
        append_steps(&temp, "parent", &[message_step("child", "Child 1")]);
        assert_eq!(
            poll_and_restore(&mut adapter, &reader),
            ["nested completed: Nested 1", "child completed: Child 1"]
        );
        // T2: parent messages `nested` directly and `nested` finishes before `nested`'s
        // transcript flushes `send_deep`.
        feed_live_tool(
            &mut adapter,
            "parent",
            "send-nested-direct",
            "send_message",
            &more_nested,
            "Sent.",
        );
        let _ = drain_events(&mut adapter);
        append_steps(&temp, "parent", &send_nested);
        append_steps(&temp, "child", &[message_step("nested", "Nested 2")]);
        assert_eq!(
            poll_and_restore(&mut adapter, &reader),
            ["nested completed: Nested 2"]
        );
        append_steps(&temp, "nested", &send_deep);
        append_steps(&temp, "nested", &[message_step("deep", "Deep 2")]);
        assert_eq!(
            poll_and_restore(&mut adapter, &reader),
            ["deep completed: Deep 2"]
        );
        // T3: parent sends `send_deep` + `KillAll` -> must emit `deep stopped`.
        feed_live_tool(
            &mut adapter,
            "parent",
            "send-deep-t3",
            "send_message",
            &more_deep,
            "Sent.",
        );
        let _ = drain_events(&mut adapter);
        append_steps(&temp, "parent", &send_deep);
        assert_eq!(poll_and_restore(&mut adapter, &reader), [""; 0]);
        assert_eq!(
            LiveStop::KillAll.feed(&mut adapter, "kill-t3"),
            ["deep stopped", "nested stopped", "child stopped"]
        );
        append_steps(&temp, "parent", &LiveStop::KillAll.steps());
        assert_eq!(poll_and_restore(&mut adapter, &reader), [""; 0]);
        assert_nothing_runs(&mut adapter, &reader, &temp, "edge 3a 3-level direct");
    }

    // Edge 3b: After T2 `send_child + Child 2` and lagged `child: [send_nested, Nested 2]`
    // defers `nested`, T3 live `[send_nested, send_child]` flushed together must NOT block
    // `send_nested` via the later `send_child`.
    {
        let temp = home::Home::empty();
        let (mut adapter, reader) = session_with_nested(&temp, false);
        append_steps(&temp, "parent", &[message_step("child", "Child 1")]);
        assert_eq!(
            poll_and_restore(&mut adapter, &reader),
            ["child completed: Child 1"]
        );
        assert_eq!(LiveStop::Interrupt.feed(&mut adapter, "stop-1"), [""; 0]);
        assert_eq!(poll_and_restore(&mut adapter, &reader), [""; 0]);
        send_prompt(&mut adapter, "p2", "Go on");
        let _ = drain_events(&mut adapter);
        append_steps(&temp, "parent", &LiveStop::Interrupt.steps());
        feed_live_tool(
            &mut adapter,
            "parent",
            "send-child-t2",
            "send_message",
            &more_child,
            "Sent.",
        );
        let _ = drain_events(&mut adapter);
        append_steps(&temp, "parent", &send_child);
        append_steps(&temp, "parent", &[message_step("child", "Child 2")]);
        assert_eq!(
            poll_and_restore(&mut adapter, &reader),
            ["child completed: Child 2"]
        );
        // Lagged `child` flushes `send_nested + Nested 2`.
        append_steps(&temp, "child", &send_nested);
        append_steps(&temp, "child", &[message_step("nested", "Nested 2")]);
        assert_eq!(
            poll_and_restore(&mut adapter, &reader),
            ["nested completed: Nested 2"]
        );
        // T3: live `send_nested` followed by live `send_child`, flushed together.
        feed_live_tool(
            &mut adapter,
            "parent",
            "send-nested-t3",
            "send_message",
            &more_nested,
            "Sent.",
        );
        feed_live_tool(
            &mut adapter,
            "parent",
            "send-child-t3",
            "send_message",
            &more_child,
            "Sent.",
        );
        let _ = drain_events(&mut adapter);
        append_steps(&temp, "parent", &send_nested);
        append_steps(&temp, "parent", &send_child);
        assert_eq!(poll_and_restore(&mut adapter, &reader), [""; 0]);
        assert_eq!(
            LiveStop::KillAll.feed(&mut adapter, "kill-t3"),
            ["nested stopped", "child stopped"]
        );
        append_steps(&temp, "parent", &LiveStop::KillAll.steps());
        assert_eq!(poll_and_restore(&mut adapter, &reader), [""; 0]);
        assert_nothing_runs(&mut adapter, &reader, &temp, "edge 3b live sibling send");
    }

    // Edge 4: Popped `Interrupt 2` (`re_cut_off_pending_clear = {nested}`) when `nested:
    // [send_deep, Deep 2]` flushes BEFORE `parent` flushes Turn 2's left-out `send_child` must
    // emit Turn 2's `nested stopped` via `popped_interrupts[*].re_cut_off_pending_clear`.
    {
        let temp = home::Home::empty();
        let (mut adapter, reader) = session_with_deep(&temp, false);
        let kill_nested = json!({ "Action": "kill", "ConversationIds": ["nested"] });
        append_steps(
            &temp,
            "child",
            &tool_steps("manage_subagents", &kill_nested, "Killed."),
        );
        append_steps(&temp, "parent", &[message_step("child", "Child 1")]);
        assert_eq!(
            poll_and_restore(&mut adapter, &reader),
            ["nested stopped", "child completed: Child 1"]
        );
        let p2 = send_prompt(&mut adapter, "p2", "Go on");
        let _ = drain_events(&mut adapter);
        append_steps(&temp, "child", &send_nested);
        append_steps(&temp, "child", &[message_step("nested", "Nested 2")]);
        assert_eq!(
            poll_and_restore(&mut adapter, &reader),
            ["nested completed: Nested 2"]
        );
        assert_eq!(interrupt_prompts(&mut adapter, &[p2]), ["child stopped"]);
        assert_eq!(poll_and_restore(&mut adapter, &reader), [""; 0]);
        // Poll 4 reads `nested: [send_deep, Deep 2]` BEFORE `parent` flushes Turn 2.
        append_steps(&temp, "nested", &send_deep);
        append_steps(&temp, "nested", &[message_step("deep", "Deep 2")]);
        assert_eq!(
            poll_and_restore(&mut adapter, &reader),
            ["deep completed: Deep 2", "nested stopped"]
        );
        // Poll 5 flushes `parent: [USER_INPUT("Go on"), left-out send_child, P3 + STOPPED_NOTICE]`
        // and must not re-emit `nested stopped`.
        send_prompt(&mut adapter, "p3", "P3");
        let _ = drain_events(&mut adapter);
        append_steps(&temp, "parent", &[prompt_step("Go on")]);
        append_steps(&temp, "parent", &send_child);
        append_steps(
            &temp,
            "parent",
            &[
                prompt_step("P3"),
                json!({
                    "type": "SYSTEM_MESSAGE",
                    "status": "DONE",
                    "content": STOPPED_NOTICE
                }),
            ],
        );
        feed_live_text(&mut adapter, "parent", 50);
        assert_eq!(poll_and_restore(&mut adapter, &reader), [""; 0]);
        assert_nothing_runs(
            &mut adapter,
            &reader,
            &temp,
            "edge 4 popped re_cut_off wake",
        );
    }

    // Edge 5: Popped `Interrupt 2` (`re_cut_off_pending_clear = {nested}`) skips
    // `stopped_while_idle.insert(nested)` on pop, so `flush_one_pending_clear` must restore
    // `stopped_while_idle` when Turn 2's left-out `send_child` flushes; a subsequent Poll
    // reading `nested: [Deep 2]` (from `nested`'s pre-interrupt `send_deep`) then emits Turn 2's
    // `nested stopped`.
    {
        let temp = home::Home::empty();
        let (mut adapter, reader) = session_with_deep(&temp, false);
        let kill_nested = json!({ "Action": "kill", "ConversationIds": ["nested"] });
        append_steps(
            &temp,
            "child",
            &tool_steps("manage_subagents", &kill_nested, "Killed."),
        );
        append_steps(&temp, "parent", &[message_step("child", "Child 1")]);
        assert_eq!(
            poll_and_restore(&mut adapter, &reader),
            ["nested stopped", "child completed: Child 1"]
        );
        let p2 = send_prompt(&mut adapter, "p2", "Go on");
        let _ = drain_events(&mut adapter);
        append_steps(&temp, "child", &send_nested);
        append_steps(&temp, "child", &[message_step("nested", "Nested 2")]);
        append_steps(&temp, "nested", &send_deep);
        assert_eq!(
            poll_and_restore(&mut adapter, &reader),
            ["nested completed: Nested 2"]
        );
        assert_eq!(
            interrupt_prompts(&mut adapter, &[p2]),
            ["deep stopped", "child stopped"]
        );
        assert_eq!(poll_and_restore(&mut adapter, &reader), [""; 0]);
        // Poll 4 flushes `parent: [USER_INPUT("Go on"), left-out send_child, P3 + STOPPED_NOTICE]`
        // BEFORE `nested` flushes `Deep 2`.
        send_prompt(&mut adapter, "p3", "P3");
        let _ = drain_events(&mut adapter);
        append_steps(&temp, "parent", &[prompt_step("Go on")]);
        append_steps(&temp, "parent", &send_child);
        append_steps(
            &temp,
            "parent",
            &[
                prompt_step("P3"),
                json!({
                    "type": "SYSTEM_MESSAGE",
                    "status": "DONE",
                    "content": STOPPED_NOTICE
                }),
            ],
        );
        feed_live_text(&mut adapter, "parent", 50);
        assert_eq!(poll_and_restore(&mut adapter, &reader), [""; 0]);
        // Poll 5 reads `nested: [Deep 2]` -> must emit Turn 2 `nested stopped`.
        append_steps(&temp, "nested", &[message_step("deep", "Deep 2")]);
        assert_eq!(
            poll_and_restore(&mut adapter, &reader),
            ["deep completed: Deep 2", "nested stopped"]
        );
        assert_nothing_runs(&mut adapter, &reader, &temp, "edge 5 stopped_while_idle");
    }
}

/// Review 1 of PR #930 (`pending-clear-outlives-flushed-ancestor-resume`):
/// After `parent` already flushed `[P2, STOPPED_NOTICE, Send(child), Child 2]` and Poll 3 reads
/// lagged `child: [Send(nested), Nested 2]` into `pending_cleared_cut_off_nested`, a subsequent
/// stop must not leave the pending clear alive: (a) live `Interrupt 2` (both popped before
/// `[P3, STOPPED_NOTICE]` and reached directly from `unread_live`), (b) transcript-only
/// interrupt (with and without an unrelated Turn 3 `Send(child)`), and (c) left-out `Kill(child)`
/// / `KillAll`. In every member, a following undelivered live `Send(nested)` + live `KillAll`
/// must not emit a false `nested stopped` over `Nested 2`.
#[test]
fn pending_clear_does_not_outlive_subsequent_stop() {
    #[derive(Clone, Copy, Debug)]
    enum NextStop {
        LiveInterruptPopped,
        LiveInterruptDirect,
        TranscriptOnlyInterrupt,
        TranscriptOnlyInterruptWithTurn3SendChild,
        LeftOutKillChild,
        LeftOutKillAll,
    }

    let more_child = json!({ "Recipient": "child", "Message": "More child" });
    let more_nested = json!({ "Recipient": "nested", "Message": "More nested" });
    let send_child = tool_steps("send_message", &more_child, "Sent.");
    let send_nested = tool_steps("send_message", &more_nested, "Sent.");
    let kill_child = tool_steps(
        "manage_subagents",
        &json!({ "Action": "kill", "ConversationIds": ["child"] }),
        "Killed.",
    );

    for next_stop in [
        NextStop::LiveInterruptPopped,
        NextStop::LiveInterruptDirect,
        NextStop::TranscriptOnlyInterrupt,
        NextStop::TranscriptOnlyInterruptWithTurn3SendChild,
        NextStop::LeftOutKillChild,
        NextStop::LeftOutKillAll,
    ] {
        let case = format!("pending-clear-outlives next_stop={next_stop:?}");
        let temp = home::Home::empty();
        let (mut adapter, reader) = session_with_nested(&temp, false);
        append_steps(&temp, "parent", &[message_step("child", "Child 1")]);
        assert_eq!(
            poll_and_restore(&mut adapter, &reader),
            ["child completed: Child 1"],
            "{case}"
        );

        // Step 1: Live Interrupt 1 popped by a poll -> `cut_off_nested = {nested}`.
        assert_eq!(
            LiveStop::Interrupt.feed(&mut adapter, "stop-1"),
            [""; 0],
            "{case}"
        );
        assert_eq!(poll_and_restore(&mut adapter, &reader), [""; 0], "{case}");

        // Step 2: Live P2 and Send(child). Parent flushes `[P2, STOPPED_NOTICE, Send(child),
        // Child 2]`.
        let p2 = send_prompt(&mut adapter, "p2", "Go on");
        let _ = drain_events(&mut adapter);
        feed_live_tool(
            &mut adapter,
            "parent",
            "send-child-t2",
            "send_message",
            &more_child,
            "Sent.",
        );
        let _ = drain_events(&mut adapter);
        append_steps(&temp, "parent", &LiveStop::Interrupt.steps());
        append_steps(&temp, "parent", &send_child);
        append_steps(&temp, "parent", &[message_step("child", "Child 2")]);
        assert_eq!(
            poll_and_restore(&mut adapter, &reader),
            ["child completed: Child 2"],
            "{case}"
        );

        // Step 3: Next poll reads lagged `child: [Send(nested), Nested 2]`.
        append_steps(&temp, "child", &send_nested);
        append_steps(&temp, "child", &[message_step("nested", "Nested 2")]);
        assert_eq!(
            poll_and_restore(&mut adapter, &reader),
            ["nested completed: Nested 2"],
            "{case}"
        );

        // Step 4: Subsequent stop arrives and flushes (`Nested 2` woke `child`, so stopping it
        // emits `child stopped`).
        let mut child_running_after_step4 = false;
        match next_stop {
            NextStop::LiveInterruptPopped => {
                assert_eq!(
                    interrupt_prompts(&mut adapter, &[p2]),
                    ["child stopped"],
                    "{case}"
                );
                assert_eq!(poll_and_restore(&mut adapter, &reader), [""; 0], "{case}");
                send_prompt(&mut adapter, "p3", "P3");
                let _ = drain_events(&mut adapter);
                append_steps(
                    &temp,
                    "parent",
                    &[
                        prompt_step("P3"),
                        json!({
                            "type": "SYSTEM_MESSAGE",
                            "status": "DONE",
                            "content": STOPPED_NOTICE
                        }),
                    ],
                );
                assert_eq!(poll_and_restore(&mut adapter, &reader), [""; 0], "{case}");
            }
            NextStop::LiveInterruptDirect => {
                assert_eq!(
                    interrupt_prompts(&mut adapter, &[p2]),
                    ["child stopped"],
                    "{case}"
                );
                send_prompt(&mut adapter, "p3", "P3");
                let _ = drain_events(&mut adapter);
                append_steps(
                    &temp,
                    "parent",
                    &[
                        prompt_step("P3"),
                        json!({
                            "type": "SYSTEM_MESSAGE",
                            "status": "DONE",
                            "content": STOPPED_NOTICE
                        }),
                    ],
                );
                assert_eq!(poll_and_restore(&mut adapter, &reader), [""; 0], "{case}");
            }
            NextStop::TranscriptOnlyInterrupt => {
                feed_json(
                    &mut adapter,
                    &json!({ "jsonrpc": "2.0", "id": p2, "result": { "stopReason": "end_turn" } }),
                );
                let _ = drain_events(&mut adapter);
                append_steps(
                    &temp,
                    "parent",
                    &[
                        prompt_step("P3"),
                        json!({
                            "type": "SYSTEM_MESSAGE",
                            "status": "DONE",
                            "content": STOPPED_NOTICE
                        }),
                    ],
                );
                feed_live_text(&mut adapter, "parent", 40);
                assert_eq!(
                    poll_and_restore(&mut adapter, &reader),
                    ["child stopped"],
                    "{case}"
                );
            }
            NextStop::TranscriptOnlyInterruptWithTurn3SendChild => {
                feed_json(
                    &mut adapter,
                    &json!({ "jsonrpc": "2.0", "id": p2, "result": { "stopReason": "end_turn" } }),
                );
                let _ = drain_events(&mut adapter);
                append_steps(
                    &temp,
                    "parent",
                    &[
                        prompt_step("P3"),
                        json!({
                            "type": "SYSTEM_MESSAGE",
                            "status": "DONE",
                            "content": STOPPED_NOTICE
                        }),
                    ],
                );
                append_steps(&temp, "parent", &send_child);
                feed_live_text(&mut adapter, "parent", 40);
                assert_eq!(
                    poll_and_restore(&mut adapter, &reader),
                    ["child stopped"],
                    "{case}"
                );
                child_running_after_step4 = true;
            }
            NextStop::LeftOutKillChild => {
                append_steps(&temp, "parent", &kill_child);
                feed_live_text(&mut adapter, "parent", 40);
                assert_eq!(
                    poll_and_restore(&mut adapter, &reader),
                    ["child stopped"],
                    "{case}"
                );
            }
            NextStop::LeftOutKillAll => {
                append_steps(&temp, "parent", &LiveStop::KillAll.steps());
                feed_live_text(&mut adapter, "parent", 40);
                assert_eq!(
                    poll_and_restore(&mut adapter, &reader),
                    ["child stopped"],
                    "{case}"
                );
            }
        }

        // Step 5: Undelivered live `Send(nested)` after the cancel/kill.
        feed_live_tool(
            &mut adapter,
            "parent",
            "undelivered-send-nested",
            "send_message",
            &more_nested,
            "Sent.",
        );
        let _ = drain_events(&mut adapter);

        // Step 6: Live `KillAll` must NOT emit a false `nested stopped` over `Nested 2`.
        let expected_kill: &[&str] = if child_running_after_step4 {
            &["child stopped"]
        } else {
            &[]
        };
        assert_eq!(
            LiveStop::KillAll.feed(&mut adapter, "kill-final"),
            expected_kill,
            "{case}: undelivered live Send(nested) after stop must not emit false nested stopped"
        );
        append_steps(&temp, "parent", &send_nested);
        append_steps(&temp, "parent", &LiveStop::KillAll.steps());
        assert_eq!(poll_and_restore(&mut adapter, &reader), [""; 0], "{case}");
        assert_nothing_runs(&mut adapter, &reader, &temp, &case);
    }
}

/// Review 1 of PR #930 (`already-told-drops-stop-after-late-answer`):
/// When a popped live `Interrupt` already told Steady `child stopped`, and the parent transcript
/// later reads `[child: "First", left-out Send(child), P2, STOPPED_NOTICE]` (in one poll or
/// split after `"First"`, with or without a `CANCELED` record), `"First"` replaces the told
/// stop so the second run ended by the interrupt must emit `child stopped` once. Without
/// `"First"`, no second `child stopped` may be emitted; and without a second run, the replaced
/// marker must not leak into Turn 2.
#[test]
fn popped_interrupt_after_late_direct_answer_still_stops_subsequent_left_out_run() {
    let more_child = json!({ "Recipient": "child", "Message": "Second run" });
    let send_child = tool_steps("send_message", &more_child, "Sent.");
    let canceled_planner = json!({
        "type": "PLANNER_RESPONSE",
        "status": "CANCELED",
        "content": "partial",
        "tool_calls": []
    });

    for with_first in [true, false] {
        for split_after_first in [false, true] {
            if !with_first && split_after_first {
                continue;
            }
            for with_canceled in [false, true] {
                let case = format!(
                    "already-told with_first={with_first} split={split_after_first} \
                     canceled={with_canceled}"
                );
                let temp = home::Home::empty();
                let (mut adapter, reader) = session_with_nested(&temp, true);
                // Make `nested` idle so only `child` is running when Interrupt 1 fires.
                append_steps(&temp, "child", &[message_step("nested", "Nested 1")]);
                assert_eq!(
                    poll_and_restore(&mut adapter, &reader),
                    ["nested completed: Nested 1"],
                    "{case}"
                );

                // Live `Interrupt 1` emits `child stopped` and is popped before `parent` flushes.
                let p1 = send_prompt(&mut adapter, "p1", "Start");
                let _ = drain_events(&mut adapter);
                append_steps(&temp, "parent", &[prompt_step("Start")]);
                assert_eq!(
                    interrupt_prompts(&mut adapter, &[p1]),
                    ["child stopped"],
                    "{case}"
                );
                assert_eq!(poll_and_restore(&mut adapter, &reader), [""; 0], "{case}");

                // Turn 2 live `P2`.
                send_prompt(&mut adapter, "p2", "Go on");
                let _ = drain_events(&mut adapter);

                if with_first {
                    append_steps(&temp, "parent", &[message_step("child", "First")]);
                    if split_after_first {
                        assert_eq!(
                            poll_and_restore(&mut adapter, &reader),
                            ["child completed: First"],
                            "{case}"
                        );
                    }
                }
                append_steps(&temp, "parent", &send_child);
                if with_canceled {
                    append_steps(&temp, "parent", std::slice::from_ref(&canceled_planner));
                }
                append_steps(
                    &temp,
                    "parent",
                    &[
                        prompt_step("Go on"),
                        json!({
                            "type": "SYSTEM_MESSAGE",
                            "status": "DONE",
                            "content": STOPPED_NOTICE
                        }),
                    ],
                );
                feed_live_text(&mut adapter, "parent", 50);

                let expected: &[&str] = match (with_first, split_after_first) {
                    (true, false) => &["child completed: First", "child stopped"],
                    (true, true) => &["child stopped"],
                    (false, false) => &[],
                    (false, true) => unreachable!(),
                };
                assert_eq!(
                    poll_and_restore(&mut adapter, &reader),
                    expected,
                    "{case}: late direct answer before left-out run must emit child stopped once"
                );
                assert_nothing_runs(&mut adapter, &reader, &temp, &case);
            }
        }
    }

    // Without a second run, `answered_since_told` recorded by `"First"` must clear when crossing
    // the interrupt boundary and not leak into Turn 2.
    {
        let temp = home::Home::empty();
        let (mut adapter, reader) = session_with_nested(&temp, true);
        append_steps(&temp, "child", &[message_step("nested", "Nested 1")]);
        assert_eq!(
            poll_and_restore(&mut adapter, &reader),
            ["nested completed: Nested 1"]
        );
        let p1 = send_prompt(&mut adapter, "p1", "Start");
        let _ = drain_events(&mut adapter);
        append_steps(&temp, "parent", &[prompt_step("Start")]);
        assert_eq!(interrupt_prompts(&mut adapter, &[p1]), ["child stopped"]);
        assert_eq!(poll_and_restore(&mut adapter, &reader), [""; 0]);
        send_prompt(&mut adapter, "p2", "Go on");
        let _ = drain_events(&mut adapter);
        append_steps(
            &temp,
            "parent",
            &[
                message_step("child", "First"),
                prompt_step("Go on"),
                json!({
                    "type": "SYSTEM_MESSAGE",
                    "status": "DONE",
                    "content": STOPPED_NOTICE
                }),
            ],
        );
        assert_eq!(
            poll_and_restore(&mut adapter, &reader),
            ["child completed: First"]
        );
        let payload = adapter.save_state().unwrap().payload;
        assert_eq!(
            payload["answered_since_told"],
            json!([]),
            "answered_since_told must clear at the interrupt boundary"
        );
        assert_nothing_runs(&mut adapter, &reader, &temp, "already-told no leak");
    }
}

/// Review 1 of PR #930 (`pass-prompt-blocks-repeated-prompt-after-handled-interrupt`):
/// When an already-handled interrupt (`STOPPED_NOTICE` or `CANCELED` before the prompt) leaves
/// `popped_interrupt_awaiting_boundary` set with `popped_interrupts` empty, `pass_prompt` must
/// use the live-count comparison (`remaining_transcript_matches >= leading_live_matches`) rather
/// than blocking whenever `remaining_transcript_matches > 0`, so repeated same-text prompts
/// across consecutive Turns consume their matching live steps and leave no false `Stopped`.
#[test]
fn pass_prompt_matches_repeated_prompt_after_handled_interrupt_notice_or_canceled() {
    let more_child = json!({ "Recipient": "child", "Message": "Turn 3 run" });
    let send_child = tool_steps("send_message", &more_child, "Sent.");
    let canceled_planner = json!({
        "type": "PLANNER_RESPONSE",
        "status": "CANCELED",
        "content": "partial",
        "tool_calls": []
    });

    for pop_first in [true, false] {
        for leading_canceled in [false, true] {
            let case = format!(
                "repeated-prompt pop_first={pop_first} leading_canceled={leading_canceled}"
            );
            let temp = home::Home::empty();
            let (mut adapter, reader) = session_with_nested(&temp, false);
            append_steps(&temp, "parent", &[message_step("child", "Child 1")]);
            assert_eq!(
                poll_and_restore(&mut adapter, &reader),
                ["child completed: Child 1"],
                "{case}"
            );

            // Turn 1: flush `Start` first, then `Interrupt 1` (either already popped or still
            // first in `unread_live`).
            let p1 = send_prompt(&mut adapter, "p1", "Start");
            let _ = drain_events(&mut adapter);
            append_steps(&temp, "parent", &[prompt_step("Start")]);
            assert_eq!(poll_and_restore(&mut adapter, &reader), [""; 0], "{case}");
            assert_eq!(interrupt_prompts(&mut adapter, &[p1]), [""; 0], "{case}");
            if pop_first {
                assert_eq!(poll_and_restore(&mut adapter, &reader), [""; 0], "{case}");
            }

            // Live: `P "Go on"`, `Interrupt 2`, `P "Go on"`.
            let p2 = send_prompt(&mut adapter, "p2", "Go on");
            let _ = drain_events(&mut adapter);
            assert_eq!(interrupt_prompts(&mut adapter, &[p2]), [""; 0], "{case}");
            send_prompt(&mut adapter, "p3", "Go on");
            let _ = drain_events(&mut adapter);

            // One poll reads `[STOPPED_NOTICE|CANCELED, "Go on", "Go on", STOPPED_NOTICE,
            // left-out Send(child)]`.
            let first_interrupt_record = if leading_canceled {
                canceled_planner.clone()
            } else {
                json!({
                    "type": "SYSTEM_MESSAGE",
                    "status": "DONE",
                    "content": STOPPED_NOTICE
                })
            };
            append_steps(
                &temp,
                "parent",
                &[
                    first_interrupt_record,
                    prompt_step("Go on"),
                    prompt_step("Go on"),
                    json!({
                        "type": "SYSTEM_MESSAGE",
                        "status": "DONE",
                        "content": STOPPED_NOTICE
                    }),
                ],
            );
            append_steps(&temp, "parent", &send_child);
            feed_live_text(&mut adapter, "parent", 50);
            assert_eq!(
                poll_and_restore(&mut adapter, &reader),
                [""; 0],
                "{case}: repeated prompt after handled interrupt must not leave Interrupt 2 unread"
            );
            assert_eq!(
                LiveStop::KillAll.feed(&mut adapter, "kill-final"),
                ["child stopped"],
                "{case}: Turn 3's child must stay running and stop once on KillAll"
            );
            append_steps(&temp, "parent", &LiveStop::KillAll.steps());
            assert_eq!(poll_and_restore(&mut adapter, &reader), [""; 0], "{case}");
            assert_nothing_runs(&mut adapter, &reader, &temp, &case);
        }
    }
}

/// Review 1 of PR #930 advisory (`stale-children-clear-same-turn-debt`):
/// `mark_stopped_children_stale_for_wake` must return `true` only when a child was newly added
/// to `stale_for_starter_wake`, so an already-stale Turn 1 sibling (`nested_a`) does not wipe
/// Turn 2's same-Turn `unawaited_direct_answers` debt when `child` is resumed again in Turn 2
/// after `nested_b` woke it (R6-4 case 1d variant).
#[test]
fn already_stale_turn_1_sibling_does_not_clear_turn_2_same_turn_unawaited_debt() {
    let start = json!({ "Role": "W", "Prompt": "Go" });
    let more_child = json!({ "Recipient": "child", "Message": "Run 2" });
    let send_child = tool_steps("send_message", &more_child, "Sent.");

    let temp = home::Home::empty();
    let (mut adapter, reader) = session_with_nested(&temp, false);
    append_steps(&temp, "parent", &[message_step("child", "Child 1")]);
    assert_eq!(
        poll_and_restore(&mut adapter, &reader),
        ["child completed: Child 1"]
    );

    // Turn 1 `Interrupt 1` cuts off `nested` (`nested_a`).
    assert_eq!(LiveStop::Interrupt.feed(&mut adapter, "stop-1"), [""; 0]);
    assert_eq!(poll_and_restore(&mut adapter, &reader), [""; 0]);

    // Turn 2: `child` resumes (marking `nested` stale), starts `nested_b`, and finishes `Child 2`.
    send_prompt(&mut adapter, "p2", "Go on");
    let _ = drain_events(&mut adapter);
    feed_live_tool(
        &mut adapter,
        "parent",
        "send-child-t2-start",
        "send_message",
        &more_child,
        "Sent.",
    );
    let _ = drain_events(&mut adapter);
    append_steps(&temp, "parent", &LiveStop::Interrupt.steps());
    append_steps(&temp, "parent", &send_child);
    append_steps(
        &temp,
        "child",
        &tool_steps("invoke_subagent", &start, &started_output("nested_b")),
    );
    append_steps(&temp, "nested_b", &[message_step("child", "Go")]);
    append_steps(&temp, "parent", &[message_step("child", "Child 2")]);
    assert_eq!(
        poll_and_restore(&mut adapter, &reader),
        ["nested_b started", "child completed: Child 2"]
    );

    // `nested_b` wakes `child`, `child` writes unawaited `Child 3`, and parent sends same-Turn
    // `Send(child, "Run 2")` before `child`'s transcript flushes `Nested_b 1`.
    append_steps(&temp, "parent", &[message_step("child", "Child 3")]);
    append_steps(&temp, "parent", &send_child);
    feed_live_text(&mut adapter, "parent", 50);
    assert_eq!(
        poll_and_restore(&mut adapter, &reader),
        ["child completed: Child 3"]
    );

    // Poll 3: `parent` flushes `Child 4` and a transcript-only interrupt.
    append_steps(
        &temp,
        "parent",
        &[
            message_step("child", "Child 4"),
            prompt_step("P3"),
            json!({
                "type": "SYSTEM_MESSAGE",
                "status": "DONE",
                "content": STOPPED_NOTICE
            }),
        ],
    );
    assert_eq!(
        poll_and_restore(&mut adapter, &reader),
        ["nested_b stopped", "child completed: Child 4"]
    );

    // Poll 4: `child` flushes `Nested_b 1` -> must cancel against Turn 2's preserved unawaited
    // debt and NOT emit a false `child stopped`.
    append_steps(&temp, "child", &[message_step("nested_b", "Nested_b 1")]);
    assert_eq!(
        poll_and_restore(&mut adapter, &reader),
        ["nested_b completed: Nested_b 1"],
        "already-stale Turn 1 nested sibling must not wipe Turn 2's same-Turn unawaited debt"
    );
    assert_nothing_runs(&mut adapter, &reader, &temp, "already-stale sibling");
}

#[test]
fn reach_boundary_through_clears_re_cut_off_before_reach_through() {
    let more_child = json!({ "Recipient": "child", "Message": "More child" });
    let more_child_t3 = json!({ "Recipient": "child", "Message": "Turn 3 child" });
    let more_nested = json!({ "Recipient": "nested", "Message": "More nested" });
    let send_child = tool_steps("send_message", &more_child, "Sent.");
    let send_child_t3 = tool_steps("send_message", &more_child_t3, "Sent.");
    let send_nested = tool_steps("send_message", &more_nested, "Sent.");

    // Both unpopped (Interrupt 2 still in `unread_live`) and popped (`popped_interrupts` holds
    // Interrupt 2) forms: `reach_boundary_through` must drop Turn 2's `re_cut_off_pending_clear`
    // BEFORE `reach_through` runs `begin_run(child)` for Turn 3's `Send(child, T3)`. Otherwise
    // `clear_re_cut_off_pending_clear` runs AFTER `begin_run(child)` and re-inserts `nested` into
    // `cut_off_awaiting_ancestor_resume`, blocking `maybe_flush_pending_clear_for_send` on a valid
    // Turn 3 left-out `Send(nested)` and dropping `nested stopped`.
    for pop_interrupt_2 in [false, true] {
        let case = format!("reach_boundary_through pop_interrupt_2={pop_interrupt_2}");
        let temp = home::Home::empty();
        let (mut adapter, reader) = session_with_nested(&temp, false);
        append_steps(&temp, "parent", &[message_step("child", "Child 1")]);
        assert_eq!(
            poll_and_restore(&mut adapter, &reader),
            ["child completed: Child 1"],
            "{case}"
        );
        assert_eq!(
            LiveStop::Interrupt.feed(&mut adapter, "stop-1"),
            [""; 0],
            "{case}"
        );
        assert_eq!(poll_and_restore(&mut adapter, &reader), [""; 0], "{case}");

        let p2 = send_prompt(&mut adapter, "p2", "Go on");
        let _ = drain_events(&mut adapter);
        feed_live_tool(
            &mut adapter,
            "parent",
            "send-child-t2",
            "send_message",
            &more_child,
            "Sent.",
        );
        let _ = drain_events(&mut adapter);
        append_steps(&temp, "parent", &LiveStop::Interrupt.steps());
        append_steps(&temp, "parent", &send_child);
        append_steps(&temp, "parent", &[message_step("child", "Child 2")]);
        assert_eq!(
            poll_and_restore(&mut adapter, &reader),
            ["child completed: Child 2"],
            "{case}"
        );
        // Poll 3: lagged `child: [Send(nested), Nested 2]` -> `pending_cleared_cut_off_nested`.
        append_steps(&temp, "child", &send_nested);
        append_steps(&temp, "child", &[message_step("nested", "Nested 2")]);
        assert_eq!(
            poll_and_restore(&mut adapter, &reader),
            ["nested completed: Nested 2"],
            "{case}"
        );
        assert_eq!(
            interrupt_prompts(&mut adapter, &[p2]),
            ["child stopped"],
            "{case}"
        );
        if pop_interrupt_2 {
            assert_eq!(poll_and_restore(&mut adapter, &reader), [""; 0], "{case}");
        }
        send_prompt(&mut adapter, "p3", "P3");
        let _ = drain_events(&mut adapter);
        feed_live_tool(
            &mut adapter,
            "parent",
            "send-child-t3",
            "send_message",
            &more_child_t3,
            "Sent.",
        );
        let _ = drain_events(&mut adapter);
        // Poll 4: parent flushes `Send(child, T3)` + `Child 3`, crossing Interrupt 2 via
        // `pass_live_call` -> `reach_boundary_through`.
        append_steps(&temp, "parent", &send_child_t3);
        append_steps(&temp, "parent", &[message_step("child", "Child 3")]);
        assert_eq!(
            poll_and_restore(&mut adapter, &reader),
            ["child completed: Child 3"],
            "{case}"
        );
        // Poll 5: lagged Turn 3 `child: [Send(nested)]` puts `nested` in
        // `pending_cleared_cut_off_nested`.
        append_steps(&temp, "child", &send_nested);
        assert_eq!(poll_and_restore(&mut adapter, &reader), [""; 0], "{case}");
        // Poll 6: parent flushes valid left-out Turn 3 `Send(nested)` while `child` finishes
        // `Nested 3`. Because `Send(child, T3)` already cleared `cut_off_awaiting_ancestor_resume`,
        // `maybe_flush_pending_clear_for_send` must flush the clear so `Send(nested)` runs and
        // `KillAll` reports `nested stopped`.
        append_steps(&temp, "parent", &send_nested);
        append_steps(&temp, "child", &[message_step("nested", "Nested 3")]);
        feed_live_text(&mut adapter, "parent", 50);
        assert_eq!(
            poll_and_restore(&mut adapter, &reader),
            ["nested completed: Nested 3"],
            "{case}"
        );
        assert_eq!(
            LiveStop::KillAll.feed(&mut adapter, "kill-t3"),
            ["nested stopped", "child stopped"],
            "{case}: reach_boundary_through must not re-insert cut_off_awaiting_ancestor_resume \
             after Send(child, T3)"
        );
        append_steps(&temp, "parent", &LiveStop::KillAll.steps());
        assert_eq!(poll_and_restore(&mut adapter, &reader), [""; 0], "{case}");
        assert_nothing_runs(&mut adapter, &reader, &temp, &case);
    }
}

#[test]
fn clear_nested_stop_strips_stale_popped_re_cut_off_markers() {
    let more_child = json!({ "Recipient": "child", "Message": "More child" });
    let more_child_t3 = json!({ "Recipient": "child", "Message": "Turn 3 child" });
    let more_nested = json!({ "Recipient": "nested", "Message": "More nested" });
    let send_child = tool_steps("send_message", &more_child, "Sent.");
    let send_child_t3 = tool_steps("send_message", &more_child_t3, "Sent.");
    let send_nested = tool_steps("send_message", &more_nested, "Sent.");

    let temp = home::Home::empty();
    let (mut adapter, reader) = session_with_nested(&temp, false);
    append_steps(&temp, "parent", &[message_step("child", "Child 1")]);
    assert_eq!(
        poll_and_restore(&mut adapter, &reader),
        ["child completed: Child 1"]
    );
    assert_eq!(LiveStop::Interrupt.feed(&mut adapter, "stop-1"), [""; 0]);
    assert_eq!(poll_and_restore(&mut adapter, &reader), [""; 0]);
    let p2 = send_prompt(&mut adapter, "p2", "Go on");
    let _ = drain_events(&mut adapter);
    feed_live_tool(
        &mut adapter,
        "parent",
        "send-child-t2",
        "send_message",
        &more_child,
        "Sent.",
    );
    let _ = drain_events(&mut adapter);
    append_steps(&temp, "parent", &LiveStop::Interrupt.steps());
    append_steps(&temp, "parent", &send_child);
    append_steps(&temp, "parent", &[message_step("child", "Child 2")]);
    assert_eq!(
        poll_and_restore(&mut adapter, &reader),
        ["child completed: Child 2"]
    );
    // Poll 3 reads lagged `child: [Send(nested), Nested 2]`, then `Child 2b` makes `child`
    // idle before Interrupt 2 pops (`re_cut_off_pending_clear = {nested}`).
    append_steps(&temp, "child", &send_nested);
    append_steps(&temp, "child", &[message_step("nested", "Nested 2")]);
    assert_eq!(
        poll_and_restore(&mut adapter, &reader),
        ["nested completed: Nested 2"]
    );
    append_steps(&temp, "parent", &[message_step("child", "Child 2b")]);
    assert_eq!(
        poll_and_restore(&mut adapter, &reader),
        ["child completed: Child 2b"]
    );
    assert_eq!(interrupt_prompts(&mut adapter, &[p2]), [""; 0]);
    assert_eq!(poll_and_restore(&mut adapter, &reader), [""; 0]);

    // Turn 3: `P3` + in-flight `Send(child, T3)` -> Poll 5 reads `child: [Send(nested, T3),
    // Nested 3]` -> records Turn 3's deferred/in-flight clear.
    send_prompt(&mut adapter, "p3", "P3");
    feed_json(
        &mut adapter,
        &json!({
            "jsonrpc": "2.0",
            "method": "session/update",
            "params": {
                "sessionId": "parent",
                "update": {
                    "sessionUpdate": "tool_call",
                    "toolCallId": "c-send-child-t3",
                    "name": "send_message",
                    "title": "send_message",
                    "kind": "other",
                    "status": "in_progress",
                    "rawInput": more_child_t3
                }
            }
        }),
    );
    let _ = drain_events(&mut adapter);
    append_steps(&temp, "child", &send_nested);
    append_steps(&temp, "child", &[message_step("nested", "Nested 3")]);
    assert_eq!(
        poll_and_restore(&mut adapter, &reader),
        ["nested completed: Nested 3"]
    );
    // Finish `Send(child, T3)` AFTER Poll 6 reads `[P3, STOPPED_NOTICE]`.
    append_steps(
        &temp,
        "parent",
        &[
            prompt_step("P3"),
            json!({
                "type": "SYSTEM_MESSAGE",
                "status": "DONE",
                "content": STOPPED_NOTICE
            }),
        ],
    );
    assert_eq!(poll_and_restore(&mut adapter, &reader), [""; 0]);
    feed_json(
        &mut adapter,
        &json!({
            "jsonrpc": "2.0",
            "method": "session/update",
            "params": {
                "sessionId": "parent",
                "update": {
                    "sessionUpdate": "tool_call_update",
                    "toolCallId": "c-send-child-t3",
                    "status": "completed",
                    "rawOutput": { "output": "Sent." }
                }
            }
        }),
    );
    feed_live_tool(
        &mut adapter,
        "parent",
        "send-nested-t3",
        "send_message",
        &more_nested,
        "Sent.",
    );
    let _ = drain_events(&mut adapter);
    append_steps(&temp, "parent", &send_child_t3);
    append_steps(&temp, "parent", &send_nested);
    assert_eq!(poll_and_restore(&mut adapter, &reader), [""; 0]);
    assert_eq!(
        LiveStop::KillAll.feed(&mut adapter, "kill-t3"),
        ["nested stopped", "child stopped"],
        "Turn 2 re_cut_off_pending_clear must not wipe Turn 3's deferred clear"
    );
    append_steps(&temp, "parent", &LiveStop::KillAll.steps());
    assert_eq!(poll_and_restore(&mut adapter, &reader), [""; 0]);
    assert_nothing_runs(&mut adapter, &reader, &temp, "strip stale re_cut_off");
}

#[test]
fn reach_live_step_removes_re_cut_off_before_stopped_while_idle_check() {
    let more_child = json!({ "Recipient": "child", "Message": "More child" });
    let more_nested = json!({ "Recipient": "nested", "Message": "More nested" });
    let more_deep = json!({ "Recipient": "deep", "Message": "More deep" });
    let send_child = tool_steps("send_message", &more_child, "Sent.");
    let send_nested = tool_steps("send_message", &more_nested, "Sent.");
    let send_deep = tool_steps("send_message", &more_deep, "Sent.");

    let temp = home::Home::empty();
    let (mut adapter, reader) = session_with_deep(&temp, false);
    append_steps(&temp, "nested", &[message_step("deep", "Deep 1")]);
    append_steps(&temp, "child", &[message_step("nested", "Nested 1")]);
    append_steps(&temp, "parent", &[message_step("child", "Child 1")]);
    assert_eq!(
        poll_and_restore(&mut adapter, &reader),
        [
            "deep completed: Deep 1",
            "nested completed: Nested 1",
            "child completed: Child 1"
        ]
    );
    assert_eq!(LiveStop::Interrupt.feed(&mut adapter, "stop-1"), [""; 0]);
    assert_eq!(poll_and_restore(&mut adapter, &reader), [""; 0]);
    send_prompt(&mut adapter, "p2", "Go on");
    let _ = drain_events(&mut adapter);
    feed_live_tool(
        &mut adapter,
        "parent",
        "send-child-t2",
        "send_message",
        &more_child,
        "Sent.",
    );
    let _ = drain_events(&mut adapter);
    append_steps(&temp, "parent", &LiveStop::Interrupt.steps());
    append_steps(&temp, "parent", &send_child);
    append_steps(&temp, "parent", &[message_step("child", "Child 2")]);
    assert_eq!(
        poll_and_restore(&mut adapter, &reader),
        ["child completed: Child 2"]
    );
    // Poll 3 reads lagged `child: [Send(nested), Nested 2]` + `nested: [Send(deep)]` ->
    // `nested` is in `pending_cleared_cut_off_nested` and idle while `deep` is running.
    append_steps(&temp, "child", &send_nested);
    append_steps(&temp, "child", &[message_step("nested", "Nested 2")]);
    append_steps(&temp, "nested", &send_deep);
    assert_eq!(
        poll_and_restore(&mut adapter, &reader),
        ["nested completed: Nested 2"]
    );
    // Live `KillAll` fires (stops `deep` and `child`, re-cuts off `nested`) and flushes.
    assert_eq!(
        LiveStop::KillAll.feed(&mut adapter, "kill-t2"),
        ["deep stopped", "child stopped"]
    );
    append_steps(&temp, "parent", &LiveStop::KillAll.steps());
    assert_eq!(poll_and_restore(&mut adapter, &reader), [""; 0]);
    // Poll 5 reads `nested: [Deep 2]` -> must emit real `nested stopped`.
    append_steps(&temp, "nested", &[message_step("deep", "Deep 2")]);
    assert_eq!(
        poll_and_restore(&mut adapter, &reader),
        ["deep completed: Deep 2", "nested stopped"],
        "flushed KillAll must mark idle re-cut-off nested in stopped_while_idle"
    );
    assert_nothing_runs(
        &mut adapter,
        &reader,
        &temp,
        "re_cut_off stopped_while_idle",
    );
}

#[test]
fn child_killed_pending_clear_blocks_maybe_flush_for_send() {
    let more_child = json!({ "Recipient": "child", "Message": "More child" });
    let more_nested = json!({ "Recipient": "nested", "Message": "More nested" });
    let send_child = tool_steps("send_message", &more_child, "Sent.");
    let send_nested = tool_steps("send_message", &more_nested, "Sent.");

    let temp = home::Home::empty();
    let (mut adapter, reader) = session_with_nested(&temp, false);
    append_steps(&temp, "parent", &[message_step("child", "Child 1")]);
    assert_eq!(
        poll_and_restore(&mut adapter, &reader),
        ["child completed: Child 1"]
    );
    assert_eq!(LiveStop::Interrupt.feed(&mut adapter, "stop-1"), [""; 0]);
    assert_eq!(poll_and_restore(&mut adapter, &reader), [""; 0]);
    send_prompt(&mut adapter, "p2", "Go on");
    let _ = drain_events(&mut adapter);
    feed_live_tool(
        &mut adapter,
        "parent",
        "send-child-t2",
        "send_message",
        &more_child,
        "Sent.",
    );
    let _ = drain_events(&mut adapter);
    append_steps(&temp, "parent", &LiveStop::Interrupt.steps());
    append_steps(&temp, "parent", &send_child);
    append_steps(&temp, "parent", &[message_step("child", "Child 2")]);
    assert_eq!(
        poll_and_restore(&mut adapter, &reader),
        ["child completed: Child 2"]
    );
    append_steps(&temp, "child", &send_nested);
    append_steps(&temp, "child", &[message_step("nested", "Nested 2")]);
    assert_eq!(
        poll_and_restore(&mut adapter, &reader),
        ["nested completed: Nested 2"]
    );
    // Poll 4: `child` kills idle `nested`.
    append_steps(
        &temp,
        "child",
        &tool_steps(
            "manage_subagents",
            &json!({ "Action": "kill", "ConversationIds": ["nested"] }),
            "Killed.",
        ),
    );
    assert_eq!(poll_and_restore(&mut adapter, &reader), [""; 0]);
    // Poll 5: left-out undelivered `Send(nested)` must stay ignored.
    append_steps(&temp, "parent", &send_nested);
    feed_live_text(&mut adapter, "parent", 50);
    assert_eq!(
        poll_and_restore(&mut adapter, &reader),
        [""; 0],
        "pending_clear_child_killed must block maybe_flush_pending_clear_for_send"
    );
    assert_eq!(
        LiveStop::KillAll.feed(&mut adapter, "kill-final"),
        ["child stopped"]
    );
    append_steps(&temp, "parent", &LiveStop::KillAll.steps());
    assert_eq!(poll_and_restore(&mut adapter, &reader), [""; 0]);
    assert_nothing_runs(&mut adapter, &reader, &temp, "child killed pending clear");
}

#[test]
fn turn_2b_stop_ahead_of_turn_3_left_out_send_keeps_running_nested_pending_clear() {
    let more_child = json!({ "Recipient": "child", "Message": "More child" });
    let more_child_t3 = json!({ "Recipient": "child", "Message": "Turn 3 child" });
    let more_nested = json!({ "Recipient": "nested", "Message": "More nested" });
    let send_child = tool_steps("send_message", &more_child, "Sent.");
    let send_child_t3 = tool_steps("send_message", &more_child_t3, "Sent.");
    let send_nested = tool_steps("send_message", &more_nested, "Sent.");

    for left_out_kill_all in [false, true] {
        let case = format!("turn 2b stop ahead of turn 3 left_out_kill_all={left_out_kill_all}");
        let temp = home::Home::empty();
        let (mut adapter, reader) = session_with_nested(&temp, false);
        append_steps(&temp, "parent", &[message_step("child", "Child 1")]);
        assert_eq!(
            poll_and_restore(&mut adapter, &reader),
            ["child completed: Child 1"],
            "{case}"
        );
        assert_eq!(
            LiveStop::Interrupt.feed(&mut adapter, "stop-1"),
            [""; 0],
            "{case}"
        );
        assert_eq!(poll_and_restore(&mut adapter, &reader), [""; 0], "{case}");
        let p2 = send_prompt(&mut adapter, "p2", "Go on");
        let _ = drain_events(&mut adapter);
        feed_live_tool(
            &mut adapter,
            "parent",
            "send-child-t2a",
            "send_message",
            &more_child,
            "Sent.",
        );
        let _ = drain_events(&mut adapter);
        append_steps(&temp, "parent", &LiveStop::Interrupt.steps());
        append_steps(&temp, "parent", &send_child);
        append_steps(&temp, "parent", &[message_step("child", "Child 2a")]);
        assert_eq!(
            poll_and_restore(&mut adapter, &reader),
            ["child completed: Child 2a"],
            "{case}"
        );
        feed_json(
            &mut adapter,
            &json!({ "jsonrpc": "2.0", "id": p2, "result": { "stopReason": "end_turn" } }),
        );
        let _ = drain_events(&mut adapter);

        // Poll 3 reads Turn 3 `child: [Send(nested, T3)]` (`running_nested = {nested}`).
        append_steps(&temp, "child", &send_nested);
        assert_eq!(poll_and_restore(&mut adapter, &reader), [""; 0], "{case}");

        // Poll 4 flushes `[Interrupt 2 | left-out KillAll, left-out Send(child, T3)]`.
        if left_out_kill_all {
            append_steps(&temp, "parent", &LiveStop::KillAll.steps());
        } else {
            append_steps(
                &temp,
                "parent",
                &[
                    prompt_step("P3"),
                    json!({
                        "type": "SYSTEM_MESSAGE",
                        "status": "DONE",
                        "content": STOPPED_NOTICE
                    }),
                ],
            );
        }
        append_steps(&temp, "parent", &send_child_t3);
        feed_live_text(&mut adapter, "parent", 50);
        assert_eq!(
            poll_and_restore(&mut adapter, &reader),
            [""; 0],
            "{case}: Turn 2b stop ahead of Turn 3 left-out Send(child) must not stop Turn 3 nested"
        );
        assert_eq!(
            LiveStop::KillAll.feed(&mut adapter, "kill-t3"),
            ["nested stopped", "child stopped"],
            "{case}"
        );
        append_steps(&temp, "parent", &LiveStop::KillAll.steps());
        assert_eq!(poll_and_restore(&mut adapter, &reader), [""; 0], "{case}");
        assert_nothing_runs(&mut adapter, &reader, &temp, &case);
    }
}

#[test]
fn interrupted_direct_answered_since_told_does_not_leak_to_later_untold_kill_all() {
    let temp = home::Home::empty();
    let (mut adapter, reader) = session_with_nested(&temp, true);
    let p1 = send_prompt(&mut adapter, "p1", "Start");
    let _ = drain_events(&mut adapter);
    append_steps(&temp, "parent", &[prompt_step("Start")]);
    assert_eq!(
        interrupt_prompts(&mut adapter, &[p1]),
        ["nested stopped", "child stopped"]
    );
    assert_eq!(poll_and_restore(&mut adapter, &reader), [""; 0]);

    // Turn 2: live `P2` + live `KillAll` (`stopped = {}`).
    send_prompt(&mut adapter, "p2", "Go on");
    let _ = drain_events(&mut adapter);
    assert_eq!(LiveStop::KillAll.feed(&mut adapter, "kill-t2"), [""; 0]);

    // Poll 2a reads `parent: [child: "First"]`, Poll 2b reads `child: [Nested 1]`, Poll 2c
    // reads `parent: [P2, STOPPED_NOTICE, KillAll]` -> must NOT emit false `child stopped`.
    append_steps(&temp, "parent", &[message_step("child", "First")]);
    assert_eq!(
        poll_and_restore(&mut adapter, &reader),
        ["child completed: First"]
    );
    append_steps(&temp, "child", &[message_step("nested", "Nested 1")]);
    assert_eq!(
        poll_and_restore(&mut adapter, &reader),
        ["nested completed: Nested 1"]
    );
    append_steps(&temp, "parent", &LiveStop::Interrupt.steps());
    append_steps(&temp, "parent", &LiveStop::KillAll.steps());
    assert_eq!(
        poll_and_restore(&mut adapter, &reader),
        [""; 0],
        "Turn 1 interrupted_subagents answered_since_told must not cause Turn 2 \
         KillAll to emit false child stopped over First"
    );
    assert_nothing_runs(
        &mut adapter,
        &reader,
        &temp,
        "untold kill_all after interrupted answer",
    );
}

#[test]
fn live_ended_applies_popped_re_cut_off_pending_clear_for_stopped_while_idle() {
    let more_child = json!({ "Recipient": "child", "Message": "More child" });
    let more_nested = json!({ "Recipient": "nested", "Message": "More nested" });
    let more_deep = json!({ "Recipient": "deep", "Message": "More deep" });
    let send_child = tool_steps("send_message", &more_child, "Sent.");
    let send_nested = tool_steps("send_message", &more_nested, "Sent.");
    let send_deep = tool_steps("send_message", &more_deep, "Sent.");

    let temp = home::Home::empty();
    let (mut adapter, reader) = session_with_deep(&temp, false);
    append_steps(&temp, "nested", &[message_step("deep", "Deep 1")]);
    append_steps(&temp, "child", &[message_step("nested", "Nested 1")]);
    append_steps(&temp, "parent", &[message_step("child", "Child 1")]);
    assert_eq!(
        poll_and_restore(&mut adapter, &reader),
        [
            "deep completed: Deep 1",
            "nested completed: Nested 1",
            "child completed: Child 1"
        ]
    );
    assert_eq!(LiveStop::Interrupt.feed(&mut adapter, "stop-1"), [""; 0]);
    assert_eq!(poll_and_restore(&mut adapter, &reader), [""; 0]);
    let p2 = send_prompt(&mut adapter, "p2", "Go on");
    let _ = drain_events(&mut adapter);
    feed_live_tool(
        &mut adapter,
        "parent",
        "send-child-t2",
        "send_message",
        &more_child,
        "Sent.",
    );
    let _ = drain_events(&mut adapter);
    append_steps(&temp, "parent", &LiveStop::Interrupt.steps());
    append_steps(&temp, "parent", &send_child);
    append_steps(&temp, "parent", &[message_step("child", "Child 2")]);
    assert_eq!(
        poll_and_restore(&mut adapter, &reader),
        ["child completed: Child 2"]
    );
    append_steps(&temp, "child", &send_nested);
    append_steps(&temp, "child", &[message_step("nested", "Nested 2")]);
    append_steps(&temp, "nested", &send_deep);
    assert_eq!(
        poll_and_restore(&mut adapter, &reader),
        ["nested completed: Nested 2"]
    );
    // Live Interrupt 2 fires and is popped before process exit; `nested` stays in
    // `pending_cleared_cut_off_nested` with `popped_interrupts[0].re_cut_off_pending_clear`.
    assert_eq!(
        interrupt_prompts(&mut adapter, &[p2]),
        ["deep stopped", "child stopped"]
    );
    assert_eq!(poll_and_restore(&mut adapter, &reader), [""; 0]);
    // Process exits after `deep` wrote `Deep 2` into `nested`'s transcript.
    append_steps(&temp, "nested", &[message_step("deep", "Deep 2")]);
    assert_eq!(
        lifecycle_with_answers(&adapter.finish_child_work(&reader).unwrap()),
        ["deep completed: Deep 2", "nested stopped"],
        "live_ended must apply popped re_cut_off_pending_clear so idle nested emits nested stopped"
    );
}

#[test]
fn child_kill_drops_stale_pending_clear_before_later_left_out_parent_sends() {
    let more_child = json!({ "Recipient": "child", "Message": "More child" });
    let more_nested = json!({ "Recipient": "nested", "Message": "More nested" });
    let send_child = tool_steps("send_message", &more_child, "Sent.");
    let send_nested = tool_steps("send_message", &more_nested, "Sent.");

    let temp = home::Home::empty();
    let (mut adapter, reader) = session_with_nested(&temp, false);
    append_steps(&temp, "parent", &[message_step("child", "Child 1")]);
    assert_eq!(
        poll_and_restore(&mut adapter, &reader),
        ["child completed: Child 1"]
    );
    assert_eq!(LiveStop::Interrupt.feed(&mut adapter, "stop-1"), [""; 0]);
    assert_eq!(poll_and_restore(&mut adapter, &reader), [""; 0]);
    send_prompt(&mut adapter, "p2", "Go on");
    let _ = drain_events(&mut adapter);
    feed_live_tool(
        &mut adapter,
        "parent",
        "send-child-t2",
        "send_message",
        &more_child,
        "Sent.",
    );
    let _ = drain_events(&mut adapter);
    append_steps(&temp, "parent", &LiveStop::Interrupt.steps());
    append_steps(&temp, "parent", &send_child);
    append_steps(&temp, "parent", &[message_step("child", "Child 2")]);
    assert_eq!(
        poll_and_restore(&mut adapter, &reader),
        ["child completed: Child 2"]
    );
    append_steps(&temp, "child", &send_nested);
    append_steps(&temp, "child", &[message_step("nested", "Nested 2")]);
    assert_eq!(
        poll_and_restore(&mut adapter, &reader),
        ["nested completed: Nested 2"]
    );
    // Poll 4: `child` kills idle `nested` after Turn 2's ancestor resume already flushed.
    append_steps(
        &temp,
        "child",
        &tool_steps(
            "manage_subagents",
            &json!({ "Action": "kill", "ConversationIds": ["nested"] }),
            "Killed.",
        ),
    );
    assert_eq!(poll_and_restore(&mut adapter, &reader), [""; 0]);
    // Poll 5: unrelated left-out `Send(child)` + undelivered left-out `Send(nested)` must NOT
    // resurrect `nested` or emit a false `nested stopped` over `Nested 2`.
    append_steps(&temp, "parent", &send_child);
    append_steps(&temp, "parent", &send_nested);
    feed_live_text(&mut adapter, "parent", 50);
    assert_eq!(
        poll_and_restore(&mut adapter, &reader),
        [""; 0],
        "child kill with no pending ancestor resume must drop pending_cleared_cut_off_nested"
    );
    assert_eq!(
        LiveStop::KillAll.feed(&mut adapter, "kill-final"),
        ["child stopped"]
    );
    append_steps(&temp, "parent", &LiveStop::KillAll.steps());
    assert_eq!(poll_and_restore(&mut adapter, &reader), [""; 0]);
    assert_nothing_runs(
        &mut adapter,
        &reader,
        &temp,
        "child kill drops stale pending clear",
    );
}

#[test]
fn clear_nested_stop_strips_stale_re_cut_off_for_left_out_turn_3_resume() {
    let more_child = json!({ "Recipient": "child", "Message": "More child" });
    let more_child_t3 = json!({ "Recipient": "child", "Message": "Turn 3 child" });
    let more_nested = json!({ "Recipient": "nested", "Message": "More nested" });
    let send_child = tool_steps("send_message", &more_child, "Sent.");
    let send_child_t3 = tool_steps("send_message", &more_child_t3, "Sent.");
    let send_nested = tool_steps("send_message", &more_nested, "Sent.");

    let temp = home::Home::empty();
    let (mut adapter, reader) = session_with_nested(&temp, false);
    append_steps(&temp, "parent", &[message_step("child", "Child 1")]);
    assert_eq!(
        poll_and_restore(&mut adapter, &reader),
        ["child completed: Child 1"]
    );
    assert_eq!(LiveStop::Interrupt.feed(&mut adapter, "stop-1"), [""; 0]);
    assert_eq!(poll_and_restore(&mut adapter, &reader), [""; 0]);
    let p2 = send_prompt(&mut adapter, "p2", "Go on");
    let _ = drain_events(&mut adapter);
    feed_live_tool(
        &mut adapter,
        "parent",
        "send-child-t2",
        "send_message",
        &more_child,
        "Sent.",
    );
    let _ = drain_events(&mut adapter);
    append_steps(&temp, "parent", &LiveStop::Interrupt.steps());
    append_steps(&temp, "parent", &send_child);
    append_steps(&temp, "parent", &[message_step("child", "Child 2")]);
    assert_eq!(
        poll_and_restore(&mut adapter, &reader),
        ["child completed: Child 2"]
    );
    append_steps(&temp, "child", &send_nested);
    append_steps(&temp, "child", &[message_step("nested", "Nested 2")]);
    assert_eq!(
        poll_and_restore(&mut adapter, &reader),
        ["nested completed: Nested 2"]
    );
    append_steps(&temp, "parent", &[message_step("child", "Child 2b")]);
    assert_eq!(
        poll_and_restore(&mut adapter, &reader),
        ["child completed: Child 2b"]
    );
    assert_eq!(interrupt_prompts(&mut adapter, &[p2]), [""; 0]);
    assert_eq!(poll_and_restore(&mut adapter, &reader), [""; 0]);

    // Turn 3: live `P3`, LEFT-OUT `Send(child, T3)` (not live or in-flight), live `Send(nested, T3)`.
    send_prompt(&mut adapter, "p3", "P3");
    let _ = drain_events(&mut adapter);
    feed_live_tool(
        &mut adapter,
        "parent",
        "send-nested-t3",
        "send_message",
        &more_nested,
        "Sent.",
    );
    let _ = drain_events(&mut adapter);
    // Poll 5 reads Turn 3 `child: [Send(nested, T3), Nested 3]` ahead of `parent`.
    append_steps(&temp, "child", &send_nested);
    append_steps(&temp, "child", &[message_step("nested", "Nested 3")]);
    assert_eq!(
        poll_and_restore(&mut adapter, &reader),
        ["nested completed: Nested 3"]
    );
    // Poll 6 flushes `parent: [P3, STOPPED_NOTICE, left-out Send(child, T3), Send(nested, T3)]`.
    append_steps(
        &temp,
        "parent",
        &[
            prompt_step("P3"),
            json!({
                "type": "SYSTEM_MESSAGE",
                "status": "DONE",
                "content": STOPPED_NOTICE
            }),
        ],
    );
    append_steps(&temp, "parent", &send_child_t3);
    append_steps(&temp, "parent", &send_nested);
    feed_live_text(&mut adapter, "parent", 50);
    assert_eq!(poll_and_restore(&mut adapter, &reader), [""; 0]);
    assert_eq!(
        LiveStop::KillAll.feed(&mut adapter, "kill-t3"),
        ["nested stopped", "child stopped"],
        "left-out Turn 3 resume must strip Turn 2's popped re_cut_off_pending_clear"
    );
    append_steps(&temp, "parent", &LiveStop::KillAll.steps());
    assert_eq!(poll_and_restore(&mut adapter, &reader), [""; 0]);
    assert_nothing_runs(
        &mut adapter,
        &reader,
        &temp,
        "left-out turn 3 strips re_cut_off",
    );
}

#[test]
fn split_poll_deep_answer_before_kill_all_or_interrupt_flush_stops_nested() {
    let more_child = json!({ "Recipient": "child", "Message": "More child" });
    let more_nested = json!({ "Recipient": "nested", "Message": "More nested" });
    let more_deep = json!({ "Recipient": "deep", "Message": "More deep" });
    let send_child = tool_steps("send_message", &more_child, "Sent.");
    let send_nested = tool_steps("send_message", &more_nested, "Sent.");
    let send_deep = tool_steps("send_message", &more_deep, "Sent.");

    for use_interrupt in [false, true] {
        let case = format!("split-poll deep answer use_interrupt={use_interrupt}");
        let temp = home::Home::empty();
        let (mut adapter, reader) = session_with_deep(&temp, false);
        append_steps(&temp, "nested", &[message_step("deep", "Deep 1")]);
        append_steps(&temp, "child", &[message_step("nested", "Nested 1")]);
        append_steps(&temp, "parent", &[message_step("child", "Child 1")]);
        assert_eq!(
            poll_and_restore(&mut adapter, &reader),
            [
                "deep completed: Deep 1",
                "nested completed: Nested 1",
                "child completed: Child 1"
            ],
            "{case}"
        );
        assert_eq!(
            LiveStop::Interrupt.feed(&mut adapter, "stop-1"),
            [""; 0],
            "{case}"
        );
        assert_eq!(poll_and_restore(&mut adapter, &reader), [""; 0], "{case}");
        let p2 = send_prompt(&mut adapter, "p2", "Go on");
        let _ = drain_events(&mut adapter);
        feed_live_tool(
            &mut adapter,
            "parent",
            "send-child-t2",
            "send_message",
            &more_child,
            "Sent.",
        );
        let _ = drain_events(&mut adapter);
        append_steps(&temp, "parent", &LiveStop::Interrupt.steps());
        append_steps(&temp, "parent", &send_child);
        append_steps(&temp, "parent", &[message_step("child", "Child 2")]);
        assert_eq!(
            poll_and_restore(&mut adapter, &reader),
            ["child completed: Child 2"],
            "{case}"
        );
        append_steps(&temp, "child", &send_nested);
        append_steps(&temp, "child", &[message_step("nested", "Nested 2")]);
        append_steps(&temp, "nested", &send_deep);
        assert_eq!(
            poll_and_restore(&mut adapter, &reader),
            ["nested completed: Nested 2"],
            "{case}"
        );
        if use_interrupt {
            assert_eq!(
                interrupt_prompts(&mut adapter, &[p2]),
                ["deep stopped", "child stopped"],
                "{case}"
            );
            assert_eq!(poll_and_restore(&mut adapter, &reader), [""; 0], "{case}");
        } else {
            assert_eq!(
                LiveStop::KillAll.feed(&mut adapter, "kill-t2"),
                ["deep stopped", "child stopped"],
                "{case}"
            );
        }
        // Poll 4 reads `nested: [Deep 2]` BEFORE `KillAll` or `[P3, STOPPED_NOTICE]` flushes.
        append_steps(&temp, "nested", &[message_step("deep", "Deep 2")]);
        assert_eq!(
            poll_and_restore(&mut adapter, &reader),
            ["deep completed: Deep 2", "nested stopped"],
            "{case}: Deep 2 read before stop flushes must emit nested stopped"
        );
        if use_interrupt {
            send_prompt(&mut adapter, "p3", "P3");
            let _ = drain_events(&mut adapter);
            append_steps(
                &temp,
                "parent",
                &[
                    prompt_step("P3"),
                    json!({
                        "type": "SYSTEM_MESSAGE",
                        "status": "DONE",
                        "content": STOPPED_NOTICE
                    }),
                ],
            );
        } else {
            append_steps(&temp, "parent", &LiveStop::KillAll.steps());
        }
        assert_eq!(
            poll_and_restore(&mut adapter, &reader),
            [""; 0],
            "{case}: flushing stop after nested stopped must not duplicate"
        );
        assert_nothing_runs(&mut adapter, &reader, &temp, &case);
    }
}

#[test]
fn dropping_pending_clear_on_stop_clears_stale_post_clear_flag() {
    let more_child = json!({ "Recipient": "child", "Message": "More child" });
    let more_nested = json!({ "Recipient": "nested", "Message": "More nested" });
    let more_deep = json!({ "Recipient": "deep", "Message": "More deep" });
    let send_child = tool_steps("send_message", &more_child, "Sent.");
    let send_nested = tool_steps("send_message", &more_nested, "Sent.");
    let send_deep = tool_steps("send_message", &more_deep, "Sent.");

    let temp = home::Home::empty();
    let (mut adapter, reader) = session_with_deep(&temp, false);
    append_steps(&temp, "nested", &[message_step("deep", "Deep 1")]);
    append_steps(&temp, "child", &[message_step("nested", "Nested 1")]);
    append_steps(&temp, "parent", &[message_step("child", "Child 1")]);
    assert_eq!(
        poll_and_restore(&mut adapter, &reader),
        [
            "deep completed: Deep 1",
            "nested completed: Nested 1",
            "child completed: Child 1"
        ]
    );
    assert_eq!(LiveStop::Interrupt.feed(&mut adapter, "stop-1"), [""; 0]);
    assert_eq!(poll_and_restore(&mut adapter, &reader), [""; 0]);
    send_prompt(&mut adapter, "p2", "Go on");
    let _ = drain_events(&mut adapter);
    feed_live_tool(
        &mut adapter,
        "parent",
        "send-child-t2",
        "send_message",
        &more_child,
        "Sent.",
    );
    let _ = drain_events(&mut adapter);
    append_steps(&temp, "parent", &LiveStop::Interrupt.steps());
    append_steps(&temp, "parent", &send_child);
    append_steps(&temp, "parent", &[message_step("child", "Child 2")]);
    assert_eq!(
        poll_and_restore(&mut adapter, &reader),
        ["child completed: Child 2"]
    );
    // Poll 3 reads lagged `child: [Send(nested)]` (no `Nested 2` yet) -> `pending_cleared` +
    // `running_nested = {nested}`.
    append_steps(&temp, "child", &send_nested);
    assert_eq!(poll_and_restore(&mut adapter, &reader), [""; 0]);
    // Live `KillAll` stops `nested` (`stopped_nested_runs[nested].post_clear = true`), then flushes
    // in Poll 4 (dropping `nested` from `pending_cleared_cut_off_nested`).
    assert_eq!(
        LiveStop::KillAll.feed(&mut adapter, "kill-t2"),
        ["nested stopped"]
    );
    append_steps(&temp, "parent", &LiveStop::KillAll.steps());
    assert_eq!(poll_and_restore(&mut adapter, &reader), [""; 0]);
    // Poll 5 reads lagged pre-KillAll `nested: [Send(deep)]`.
    append_steps(&temp, "nested", &send_deep);
    assert_eq!(poll_and_restore(&mut adapter, &reader), [""; 0]);
    // Poll 6 reads `child: [Nested 2]` (`nested` becomes idle in `stopped_while_idle`), then
    // Poll 7 reads `nested: [Deep 2]` -> `Deep 2` must wake `nested` and re-emit `nested stopped`
    // (not blocked by a stale `stopped_nested_runs[nested].post_clear = true`).
    append_steps(&temp, "child", &[message_step("nested", "Nested 2")]);
    assert_eq!(
        poll_and_restore(&mut adapter, &reader),
        ["nested completed: Nested 2", "child stopped"]
    );
    append_steps(&temp, "nested", &[message_step("deep", "Deep 2")]);
    assert_eq!(
        poll_and_restore(&mut adapter, &reader),
        ["deep completed: Deep 2", "nested stopped"],
        "dropping pending clear on KillAll must clear stale stopped_nested_runs[nested].post_clear"
    );
    assert_nothing_runs(
        &mut adapter,
        &reader,
        &temp,
        "dropping pending clear clears post_clear",
    );
}

#[test]
fn interrupted_direct_answered_since_told_does_not_leak_to_popped_untold_interrupt() {
    let temp = home::Home::empty();
    let (mut adapter, reader) = session_with_nested(&temp, true);
    let p1 = send_prompt(&mut adapter, "p1", "Start");
    let _ = drain_events(&mut adapter);
    append_steps(&temp, "parent", &[prompt_step("Start")]);
    assert_eq!(
        interrupt_prompts(&mut adapter, &[p1]),
        ["nested stopped", "child stopped"]
    );
    assert_eq!(poll_and_restore(&mut adapter, &reader), [""; 0]);

    // Turn 2: live `P2` + live untold `Interrupt 2` (`stopped = {}`).
    let p2 = send_prompt(&mut adapter, "p2", "Go on");
    let _ = drain_events(&mut adapter);
    assert_eq!(interrupt_prompts(&mut adapter, &[p2]), [""; 0]);

    // Poll 2a reads `parent: [child: "First"]` and pops `Interrupt 2`; Poll 2b reads
    // `child: [Nested 1]` -> must NOT emit false `child stopped` over `"First"`.
    append_steps(&temp, "parent", &[message_step("child", "First")]);
    assert_eq!(
        poll_and_restore(&mut adapter, &reader),
        ["child completed: First"]
    );
    append_steps(&temp, "child", &[message_step("nested", "Nested 1")]);
    assert_eq!(
        poll_and_restore(&mut adapter, &reader),
        ["nested completed: Nested 1"],
        "untold Interrupt 2 must not mark already-stopped child in stopped_while_idle from Turn 1 \
         answered_since_told"
    );
    append_steps(&temp, "parent", &LiveStop::Interrupt.steps());
    append_steps(
        &temp,
        "parent",
        &[
            prompt_step("P3"),
            json!({
                "type": "SYSTEM_MESSAGE",
                "status": "DONE",
                "content": STOPPED_NOTICE
            }),
        ],
    );
    assert_eq!(poll_and_restore(&mut adapter, &reader), [""; 0]);
    assert_nothing_runs(
        &mut adapter,
        &reader,
        &temp,
        "popped untold interrupt after late answer",
    );
}

#[test]
fn popped_re_cut_off_nested_answer_cancels_deep_wake_across_same_split_and_live_ended() {
    let more_child = json!({ "Recipient": "child", "Message": "More child" });
    let more_nested = json!({ "Recipient": "nested", "Message": "More nested" });
    let more_deep = json!({ "Recipient": "deep", "Message": "More deep" });
    let send_child = tool_steps("send_message", &more_child, "Sent.");
    let send_nested = tool_steps("send_message", &more_nested, "Sent.");
    let send_deep = tool_steps("send_message", &more_deep, "Sent.");

    #[derive(Clone, Copy, Debug)]
    enum Mode {
        SamePoll,
        SplitBeforeFlush,
        PostLiveEnded,
    }

    for mode in [Mode::SamePoll, Mode::SplitBeforeFlush, Mode::PostLiveEnded] {
        let case = format!("popped re_cut_off answer cancels wake {mode:?}");
        let temp = home::Home::empty();
        let (mut adapter, reader) = session_with_deep(&temp, false);
        append_steps(&temp, "nested", &[message_step("deep", "Deep 1")]);
        append_steps(&temp, "child", &[message_step("nested", "Nested 1")]);
        append_steps(&temp, "parent", &[message_step("child", "Child 1")]);
        assert_eq!(
            poll_and_restore(&mut adapter, &reader),
            [
                "deep completed: Deep 1",
                "nested completed: Nested 1",
                "child completed: Child 1",
            ],
            "{case}"
        );
        assert_eq!(
            LiveStop::Interrupt.feed(&mut adapter, "stop-1"),
            [""; 0],
            "{case}"
        );
        assert_eq!(poll_and_restore(&mut adapter, &reader), [""; 0], "{case}");
        let p2 = send_prompt(&mut adapter, "p2", "Go on");
        let _ = drain_events(&mut adapter);
        feed_live_tool(
            &mut adapter,
            "parent",
            "send-child-t2",
            "send_message",
            &more_child,
            "Sent.",
        );
        let _ = drain_events(&mut adapter);
        append_steps(&temp, "parent", &LiveStop::Interrupt.steps());
        append_steps(&temp, "parent", &send_child);
        append_steps(&temp, "parent", &[message_step("child", "Child 2")]);
        assert_eq!(
            poll_and_restore(&mut adapter, &reader),
            ["child completed: Child 2"],
            "{case}"
        );
        append_steps(&temp, "child", &send_nested);
        append_steps(&temp, "child", &[message_step("nested", "Nested 2")]);
        append_steps(&temp, "nested", &send_deep);
        assert_eq!(
            poll_and_restore(&mut adapter, &reader),
            ["nested completed: Nested 2"],
            "{case}"
        );
        // Live Interrupt 2 pops (`re_cut_off_pending_clear = {nested, deep}`).
        assert_eq!(
            interrupt_prompts(&mut adapter, &[p2]),
            ["deep stopped", "child stopped"],
            "{case}"
        );
        assert_eq!(poll_and_restore(&mut adapter, &reader), [""; 0], "{case}");

        // Before Interrupt 2, `deep` replied `Deep 2` -> woke `nested` -> `nested` replied
        // `Nested 2b` to `child`. Neither `Deep 2` nor `Nested 2b` may emit a false `nested
        // stopped` over `Nested 2b`.
        match mode {
            Mode::SamePoll => {
                append_steps(&temp, "child", &[message_step("nested", "Nested 2b")]);
                append_steps(&temp, "nested", &[message_step("deep", "Deep 2")]);
                assert_eq!(
                    poll_and_restore(&mut adapter, &reader),
                    ["deep completed: Deep 2", "nested completed: Nested 2b"],
                    "{case}: same-poll Deep 2 must not emit false nested stopped over Nested 2b"
                );
            }
            Mode::SplitBeforeFlush => {
                append_steps(&temp, "child", &[message_step("nested", "Nested 2b")]);
                assert_eq!(
                    poll_and_restore(&mut adapter, &reader),
                    ["nested completed: Nested 2b"],
                    "{case}"
                );
                append_steps(&temp, "nested", &[message_step("deep", "Deep 2")]);
                assert_eq!(
                    poll_and_restore(&mut adapter, &reader),
                    ["deep completed: Deep 2"],
                    "{case}: split-poll Deep 2 must not emit false nested stopped over Nested 2b"
                );
            }
            Mode::PostLiveEnded => {
                append_steps(&temp, "child", &[message_step("nested", "Nested 2b")]);
                assert_eq!(
                    poll_and_restore(&mut adapter, &reader),
                    ["nested completed: Nested 2b"],
                    "{case}"
                );
                append_steps(&temp, "nested", &[message_step("deep", "Deep 2")]);
                assert_eq!(
                    lifecycle_with_answers(&adapter.finish_child_work(&reader).unwrap()),
                    ["deep completed: Deep 2"],
                    "{case}: finish_child_work Deep 2 must not emit false nested stopped over Nested 2b"
                );
                continue;
            }
        }
        send_prompt(&mut adapter, "p3", "P3");
        let _ = drain_events(&mut adapter);
        append_steps(
            &temp,
            "parent",
            &[
                prompt_step("P3"),
                json!({
                    "type": "SYSTEM_MESSAGE",
                    "status": "DONE",
                    "content": STOPPED_NOTICE
                }),
            ],
        );
        assert_eq!(poll_and_restore(&mut adapter, &reader), [""; 0], "{case}");
        assert_nothing_runs(&mut adapter, &reader, &temp, &case);
    }
}

#[test]
fn parent_resumed_nested_under_untold_kill_all_still_enters_stopped_while_idle() {
    let more_nested = json!({ "Recipient": "nested", "Message": "Direct to nested" });
    let more_deep = json!({ "Recipient": "deep", "Message": "More deep" });
    let send_nested = tool_steps("send_message", &more_nested, "Sent.");
    let send_deep = tool_steps("send_message", &more_deep, "Sent.");

    let temp = home::Home::empty();
    let (mut adapter, reader) = session_with_deep(&temp, false);
    append_steps(&temp, "nested", &[message_step("deep", "Deep 1")]);
    append_steps(&temp, "child", &[message_step("nested", "Nested 1")]);
    append_steps(&temp, "parent", &[message_step("child", "Child 1")]);
    assert_eq!(
        poll_and_restore(&mut adapter, &reader),
        [
            "deep completed: Deep 1",
            "nested completed: Nested 1",
            "child completed: Child 1",
        ]
    );
    let p1 = send_prompt(&mut adapter, "p1", "Work");
    let _ = drain_events(&mut adapter);
    feed_live_tool(
        &mut adapter,
        "parent",
        "send-nested-direct",
        "send_message",
        &more_nested,
        "Sent.",
    );
    let _ = drain_events(&mut adapter);
    append_steps(&temp, "parent", &[prompt_step("Work")]);
    append_steps(&temp, "parent", &send_nested);
    append_steps(&temp, "nested", &send_deep);
    assert_eq!(poll_and_restore(&mut adapter, &reader), [""; 0]);
    // Live Interrupt 1 stops `nested` (parent-resumed) and `deep`, and pops into
    // `popped_interrupts` (`stopped_subagents = {nested}`).
    assert_eq!(
        interrupt_prompts(&mut adapter, &[p1]),
        ["deep stopped", "nested stopped"]
    );
    assert_eq!(poll_and_restore(&mut adapter, &reader), [""; 0]);

    // Turn 2: live `P2` + untold live `KillAll` (`stopped = {}`).
    send_prompt(&mut adapter, "p2", "Go on");
    let _ = drain_events(&mut adapter);
    assert_eq!(LiveStop::KillAll.feed(&mut adapter, "kill-t2"), [""; 0]);

    // Poll 2a reads pre-Interrupt-1 `child: [Nested 2]` (`answered_since_told.insert(nested)`).
    append_steps(&temp, "child", &[message_step("nested", "Nested 2")]);
    assert_eq!(
        poll_and_restore(&mut adapter, &reader),
        ["nested completed: Nested 2", "child stopped"]
    );
    // Poll 2b flushes `parent: [P2, STOPPED_NOTICE, KillAll]` (`KillAll` must mark `nested` in
    // `stopped_while_idle` even though `stopped_subagents` contains `nested` and `!step.is_told`).
    append_steps(&temp, "parent", &LiveStop::Interrupt.steps());
    append_steps(&temp, "parent", &LiveStop::KillAll.steps());
    assert_eq!(poll_and_restore(&mut adapter, &reader), [""; 0]);
    // Poll 2c reads `nested: [Deep 2]` -> must emit `nested stopped` in Poll 2c itself (not a
    // poll later).
    append_steps(&temp, "nested", &[message_step("deep", "Deep 2")]);
    assert_eq!(
        poll_and_restore(&mut adapter, &reader),
        ["deep completed: Deep 2", "nested stopped"],
        "parent-resumed nested in stopped_subagents must enter stopped_while_idle on untold KillAll"
    );
    assert_eq!(poll_and_restore(&mut adapter, &reader), [""; 0]);
    assert_nothing_runs(
        &mut adapter,
        &reader,
        &temp,
        "parent-resumed nested untold kill_all",
    );
}
