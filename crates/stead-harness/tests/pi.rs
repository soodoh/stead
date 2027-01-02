//! Public-seam tests for the pi adapter: launch requests, commands and RPC records go in; launch
//! specs, Harness events and stdin records come out.
//!
//! The wire lines are trimmed copies of what `pi --mode rpc` 1.10.0 writes. `pi_replay.rs`
//! replays whole transcripts.

use std::path::PathBuf;

use serde_json::{Value, json};
use stead_harness::adapter::{Adapter, AdapterOutput, ClockTick, OutputStream, StateBlob};
use stead_harness::capabilities::{AccessLevel, Capability, VersionCheck};
use stead_harness::command::{Attachment, Command, CommandBody, CommandId, ContentBlock};
use stead_harness::event::{
    Anchor, Cost, Event, EventKind, HarnessModel, MessageId, NativeSessionId, NoticeLevel,
    ReasoningId, SwitchCause, ToolCallId, ToolCallStatus, ToolImage, ToolKind, TurnCause,
    TurnOutcome, WithdrawalOutcome,
};
use stead_harness::launch::{
    HeadlessLaunchRequest, HeadlessSession, LaunchError, LaunchProfile, OneShotLaunchRequest,
    OutputError, ProbeKind, ProbeLaunchRequest, ProbeReport, SignInLaunchRequest,
};
use stead_harness::model_option::{
    DeclaredModelOptions, ModelOption, ModelOptionValue, ReportedModelOption, SPEED_CATEGORY,
};
use stead_harness::pi::PiAdapter;
use stead_harness::request::{AnswerError, OptionId, QuestionAnswer, QuestionId, RequestId};

const SESSION: &str = "7d0c9f5e-3f0b-4c62-9d0e-5a1c8d2b7f11";
const EXTENSION_FLAGS: [&str; 2] = ["--extension", "/state/pi/stead.ts"];

fn new_session() -> HeadlessSession {
    HeadlessSession::New {
        session_id: Some(NativeSessionId::new(SESSION)),
    }
}

fn request(session: HeadlessSession) -> HeadlessLaunchRequest {
    HeadlessLaunchRequest {
        session,
        ..HeadlessLaunchRequest::new_session("/work")
    }
    .with_state_dir("/state")
}

// --- Launch specs -------------------------------------------------------------------------

/// The arguments of a launch for `session`, after the ones that load the extension.
fn session_args(session: HeadlessSession) -> Vec<String> {
    let adapter = PiAdapter::new(session.clone());
    let spec = adapter.headless_launch_spec(&request(session)).unwrap();
    assert_eq!(spec.binary, PathBuf::from("pi"));
    assert_eq!(spec.cwd, PathBuf::from("/work"));
    assert!(spec.home_files.is_empty(), "nothing goes into pi's config");
    let [file] = &spec.state_files[..] else {
        panic!("expected the extension, got {:?}", spec.state_files);
    };
    assert_eq!(file.relative_path, PathBuf::from("pi/stead.ts"));
    assert!(file.contents.contains("export default function stead("));
    assert_eq!(spec.args[..2], EXTENSION_FLAGS);
    assert_eq!(spec.args[2..4], ["--mode", "rpc"]);
    spec.args[4..].to_vec()
}

#[test]
fn every_session_launches_rpc_mode_with_the_stead_extension() {
    assert_eq!(session_args(new_session()), ["--session-id", SESSION]);
    let unnamed = HeadlessSession::New { session_id: None };
    assert!(session_args(unnamed).is_empty());
    let resumed = HeadlessSession::Resume {
        session_id: NativeSessionId::new(SESSION),
    };
    assert_eq!(session_args(resumed), ["--session", SESSION]);
    let forked = HeadlessSession::Fork {
        parent_session_id: NativeSessionId::new("parent"),
        at: Some(Anchor::pi_entry_id("e5")),
        session_id: Some(NativeSessionId::new(SESSION)),
    };
    assert_eq!(
        session_args(forked),
        ["--fork", "parent", "--session-id", SESSION]
    );
}

#[test]
fn a_launch_applies_the_profile_without_letting_it_override_the_wire() {
    let mut request = request(new_session())
        .with_binary("/opt/pi")
        .with_home_dir("/homes/work");
    let own = ["--mode", "json", "--extension", "own.ts"];
    request.profile.extra_args = own.map(str::to_owned).to_vec();
    request.profile.env.insert("FOO".to_owned(), "bar".into());
    let spec = PiAdapter::new(new_session())
        .headless_launch_spec(&request)
        .unwrap();

    assert_eq!(spec.binary, PathBuf::from("/opt/pi"));
    // pi lets the last repeated flag win, but of two tools with the same name it takes the one of
    // the first extension.
    assert_eq!(spec.args[..2], EXTENSION_FLAGS);
    assert_eq!(spec.args[2..6], own);
    assert_eq!(spec.args[6..8], ["--mode", "rpc"]);
    assert_eq!(spec.env["FOO"], "bar");
    assert_eq!(spec.env["PI_CODING_AGENT_DIR"], "/homes/work");
}

#[test]
fn headless_launch_passes_stead_instructions_and_keeps_profile_append_system_prompt() {
    let stead = stead_harness::instructions::build();
    let mut req = request(new_session()).with_instructions(stead.clone());
    req.profile.extra_args = vec![
        "--append-system-prompt".to_owned(),
        "Profile prompt".to_owned(),
    ];
    let spec = PiAdapter::new(new_session())
        .headless_launch_spec(&req)
        .unwrap();
    let expected_flag = format!("--stead-instructions={stead}");
    assert!(
        spec.args.iter().any(|arg| arg == &expected_flag),
        "expected `--stead-instructions=...` form, got: {:?}",
        spec.args
    );
    // Profile's own `--append-system-prompt` stays untouched.
    let profile_pos = spec
        .args
        .iter()
        .position(|arg| arg == "--append-system-prompt")
        .expect("keeps profile --append-system-prompt");
    assert_eq!(spec.args[profile_pos + 1], "Profile prompt");

    // Instructions starting with `-` or `@` use `--stead-instructions=<text>` so pi's CLI parser
    // never interprets them as a separate flag or file reference.
    for tricky in ["- bullet", "@file-like"] {
        let tricky_req = request(new_session()).with_instructions(tricky);
        let tricky_spec = PiAdapter::new(new_session())
            .headless_launch_spec(&tricky_req)
            .unwrap();
        assert!(
            tricky_spec
                .args
                .iter()
                .any(|arg| arg == &format!("--stead-instructions={tricky}")),
            "expected `--stead-instructions={tricky}`, got: {:?}",
            tricky_spec.args
        );
    }

    // Without instructions, the flag is omitted.
    let off = PiAdapter::new(new_session())
        .headless_launch_spec(&request(new_session()))
        .unwrap();
    assert!(
        !off.args
            .iter()
            .any(|arg| arg == "--stead-instructions" || arg.starts_with("--stead-instructions="))
    );

    // Sign-in, one-shot, and probe never pass `--stead-instructions`.
    let sign_in = PiAdapter::new(new_session())
        .sign_in_launch_spec(&SignInLaunchRequest {
            cwd: "/work".into(),
            profile: LaunchProfile::default(),
        })
        .unwrap();
    assert!(
        !sign_in
            .args
            .iter()
            .any(|arg| arg == "--stead-instructions" || arg.starts_with("--stead-instructions="))
    );
    let one_shot_spec = PiAdapter::new(new_session())
        .one_shot_launch_spec(&one_shot("hi"))
        .unwrap();
    assert!(
        !one_shot_spec
            .args
            .iter()
            .any(|arg| arg == "--stead-instructions" || arg.starts_with("--stead-instructions="))
    );
    let probe_spec = PiAdapter::new(new_session())
        .probe_launch_spec(&ProbeLaunchRequest {
            cwd: "/tmp".into(),
            probe: ProbeKind::Models,
            profile: LaunchProfile::default(),
        })
        .unwrap();
    assert!(
        !probe_spec
            .args
            .iter()
            .any(|arg| arg == "--stead-instructions" || arg.starts_with("--stead-instructions="))
    );
}

#[test]
fn headless_launch_passes_approve_or_no_approve_for_new_resumed_and_forked_sessions() {
    let sessions = [
        new_session(),
        HeadlessSession::Resume {
            session_id: NativeSessionId::new(SESSION),
        },
        HeadlessSession::Fork {
            parent_session_id: NativeSessionId::new("parent"),
            at: Some(Anchor::pi_entry_id("e5")),
            session_id: Some(NativeSessionId::new(SESSION)),
        },
    ];

    for session in sessions {
        // Without a project_trust decision, neither flag is passed.
        let undecided = PiAdapter::new(session.clone())
            .headless_launch_spec(&request(session.clone()))
            .unwrap();
        assert!(
            !undecided
                .args
                .iter()
                .any(|arg| arg == "--approve" || arg == "--no-approve"),
            "{session:?}: {:?}",
            undecided.args
        );

        // Trusted passes --approve after profile extra_args so it overrides any profile flag.
        let mut trusted_req = request(session.clone()).with_project_trust(true);
        trusted_req.profile.extra_args = vec!["--no-approve".to_owned()];
        let trusted = PiAdapter::new(session.clone())
            .headless_launch_spec(&trusted_req)
            .unwrap();
        let profile_pos = trusted
            .args
            .iter()
            .position(|arg| arg == "--no-approve")
            .unwrap();
        let approve_pos = trusted
            .args
            .iter()
            .position(|arg| arg == "--approve")
            .expect("expected --approve");
        assert!(approve_pos > profile_pos, "{:?}", trusted.args);

        // Untrusted passes --no-approve after profile extra_args so it overrides any profile flag.
        let mut untrusted_req = request(session.clone()).with_project_trust(false);
        untrusted_req.profile.extra_args = vec!["--approve".to_owned()];
        let untrusted = PiAdapter::new(session.clone())
            .headless_launch_spec(&untrusted_req)
            .unwrap();
        let profile_pos = untrusted
            .args
            .iter()
            .position(|arg| arg == "--approve")
            .unwrap();
        let no_approve_pos = untrusted
            .args
            .iter()
            .position(|arg| arg == "--no-approve")
            .expect("expected --no-approve");
        assert!(no_approve_pos > profile_pos, "{:?}", untrusted.args);
    }
}

#[test]
fn a_launch_needs_steadys_state_directory_and_the_adapters_own_session() {
    let adapter = PiAdapter::new(new_session());
    let mut no_state_dir = request(new_session());
    no_state_dir.state_dir = None;
    let other = request(HeadlessSession::New { session_id: None });
    for request in [no_state_dir, other] {
        assert!(matches!(
            adapter.headless_launch_spec(&request),
            Err(LaunchError::InvalidRequest(_))
        ));
    }
}

#[test]
fn a_launch_names_the_model_and_the_effort_after_the_profiles_own() {
    let mut request = request(new_session());
    request.profile.extra_args = vec!["--model".to_owned(), "haiku".to_owned()];
    request.model = Some("anthropic/opus".to_owned());
    request.effort = Some("high".to_owned());
    let spec = PiAdapter::new(new_session()).headless_launch_spec(&request);
    assert_eq!(
        spec.unwrap().args[4..],
        [
            "--mode",
            "rpc",
            "--model",
            "anthropic/opus",
            "--thinking",
            "high",
            "--session-id",
            SESSION
        ]
    );
}

/// pi never asks, so a launch that wants it to must not go ahead.
#[test]
fn a_launch_with_less_than_full_access_is_refused() {
    let adapter = PiAdapter::new(new_session());
    let launch = |level| {
        let request = request(new_session()).with_access_level(level);
        adapter.headless_launch_spec(&request)
    };
    assert!(launch(AccessLevel::FullAccess).is_ok());
    for level in [
        AccessLevel::Supervised,
        AccessLevel::AutoAcceptEdits,
        AccessLevel::Auto,
    ] {
        let refused = launch(level);
        assert!(
            matches!(refused, Err(LaunchError::Unsupported(_))),
            "{level:?}: {refused:?}"
        );
    }
}

fn one_shot(prompt: &str) -> OneShotLaunchRequest {
    OneShotLaunchRequest {
        cwd: "/tmp".into(),
        model: "anthropic/claude-haiku-5-5".to_owned(),
        prompt: prompt.to_owned(),
        state_dir: Some("/state".into()),
        profile: LaunchProfile::default(),
    }
}

#[test]
fn a_one_shot_asks_the_model_once_and_saves_no_session() {
    let adapter = PiAdapter::new(new_session());
    let spec = adapter
        .one_shot_launch_spec(&one_shot("- a title"))
        .unwrap();
    assert_eq!(spec.args[..2], EXTENSION_FLAGS);
    assert_eq!(spec.state_files.len(), 1);
    for flag in ["--print", "--no-session", "--no-tools"] {
        assert!(spec.args.iter().any(|arg| arg == flag), "{flag}");
    }
    let end = ["--model", "anthropic/claude-haiku-5-5", "--", "- a title"];
    assert!(spec.args.ends_with(&end.map(str::to_owned)));

    // pi would read a file or run a command.
    for (prompt, sent) in [("@you: hi", " @you: hi"), ("/new", " /new")] {
        let spec = adapter.one_shot_launch_spec(&one_shot(prompt)).unwrap();
        assert_eq!(spec.args.last().unwrap(), sent);
    }
}

#[test]
fn a_one_shots_answer_is_the_last_assistant_text() {
    let adapter = PiAdapter::new(new_session());
    let answer = |message: Value| {
        let mut lines = format!("{}\n", json!({"type": "session", "id": "x"}));
        lines += &format!("{}\n", assistant_end(1, "error", json!([])));
        lines += &format!("{message}\n{}\n", json!({"type": "agent_settled"}));
        adapter.parse_one_shot(lines.as_bytes())
    };
    let thinking = json!({"type": "thinking", "thinking": "hm"});
    let content = json!([thinking, {"type": "text", "text": "A title\n"}]);
    assert_eq!(
        answer(assistant_end(2, "stop", content)),
        Ok("A title".to_owned())
    );
    let mut failed = assistant_end(2, "error", json!([]));
    failed["message"]["errorMessage"] = json!("no such model");
    assert_eq!(
        answer(failed),
        Err(OutputError::Failed("no such model".to_owned()))
    );
    for output in ["", "not json\n"] {
        assert!(matches!(
            adapter.parse_one_shot(output.as_bytes()),
            Err(OutputError::Malformed(_))
        ));
    }
}

#[test]
fn the_version_probe_runs_pi_version_and_reads_its_answer() {
    let adapter = PiAdapter::new(new_session());
    let probe = |probe| ProbeLaunchRequest {
        cwd: "/tmp".into(),
        probe,
        profile: LaunchProfile::default(),
    };
    let spec = adapter
        .probe_launch_spec(&probe(ProbeKind::Version))
        .unwrap();
    assert_eq!(spec.binary, PathBuf::from("pi"));
    assert_eq!(spec.args, ["--version"]);
    assert_eq!(
        adapter.parse_probe(ProbeKind::Version, b"1.10.0\n"),
        Ok(ProbeReport::Version {
            version: "1.10.0".to_owned()
        })
    );
    assert!(matches!(
        adapter.probe_launch_spec(&probe(ProbeKind::Usage)),
        Err(LaunchError::Unsupported(_))
    ));
}

#[test]
fn the_models_probe_uses_rpc_without_session_and_applies_pi_effort_rules() {
    let adapter = PiAdapter::new(new_session());
    let spec = adapter
        .probe_launch_spec(&ProbeLaunchRequest {
            cwd: "/tmp".into(),
            probe: ProbeKind::Models,
            profile: LaunchProfile {
                binary: Some("/opt/pi".into()),
                extra_args: vec!["--extension".to_owned(), "custom.ts".to_owned()],
                env: [("FOO".to_owned(), "bar".to_owned())].into(),
                home_dir: Some("/homes/pi".into()),
                ..LaunchProfile::default()
            },
        })
        .unwrap();
    assert_eq!(spec.binary, PathBuf::from("/opt/pi"));
    assert_eq!(spec.env["FOO"], "bar");
    assert_eq!(spec.env["PI_CODING_AGENT_DIR"], "/homes/pi");
    assert!(spec.state_files.is_empty());
    assert_eq!(
        spec.args,
        [
            "--extension",
            "custom.ts",
            "--mode",
            "rpc",
            "--no-session",
            "--no-tools",
            "--no-mcp",
            "--no-skills",
            "--no-prompt-templates",
            "--no-context-files",
        ]
    );

    let stdin = String::from_utf8(adapter.probe_stdin(ProbeKind::Models)).unwrap();
    let cmds: Vec<Value> = stdin
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    assert_eq!(cmds[0]["type"], "get_available_models");
    assert_eq!(cmds[1]["type"], "get_state");

    let recorded = include_bytes!("../fixtures/pi/1.10.0/models.json");
    let ProbeReport::Models {
        models,
        default_model,
    } = adapter.parse_probe(ProbeKind::Models, recorded).unwrap()
    else {
        panic!("expected Models probe report");
    };
    assert_eq!(default_model, None);
    let by_id = |id: &str| -> &HarnessModel {
        models
            .iter()
            .find(|m| m.id == id)
            .unwrap_or_else(|| panic!("missing {id} in {models:?}"))
    };
    // reasoning: false -> only ["off"]
    assert_eq!(
        by_id("openai/gpt-4.1").effort_levels,
        Some(vec!["off".to_owned()])
    );
    assert_eq!(
        by_id("openai/gpt-4.1").default_effort.as_deref(),
        Some("off")
    );
    // reasoning: true, no thinkingLevelMap -> off..=high (no xhigh/max)
    assert_eq!(
        by_id("anthropic/claude-haiku-4-5").effort_levels,
        Some(vec![
            "off".to_owned(),
            "minimal".to_owned(),
            "low".to_owned(),
            "medium".to_owned(),
            "high".to_owned(),
        ])
    );
    assert_eq!(
        by_id("anthropic/claude-haiku-4-5")
            .default_effort
            .as_deref(),
        Some("medium")
    );
    // off: null excluded; xhigh & max included via thinkingLevelMap
    assert_eq!(
        by_id("anthropic/claude-fable-5").effort_levels,
        Some(vec![
            "minimal".to_owned(),
            "low".to_owned(),
            "medium".to_owned(),
            "high".to_owned(),
            "xhigh".to_owned(),
            "max".to_owned(),
        ])
    );
    // minimal: null excluded; xhigh & max included
    assert_eq!(
        by_id("anthropic/claude-haiku-5-5").effort_levels,
        Some(vec![
            "off".to_owned(),
            "low".to_owned(),
            "medium".to_owned(),
            "high".to_owned(),
            "xhigh".to_owned(),
            "max".to_owned(),
        ])
    );
    // only max mapped -> includes max, excludes xhigh
    assert_eq!(
        by_id("anthropic/claude-opus-4-6").effort_levels,
        Some(vec![
            "off".to_owned(),
            "minimal".to_owned(),
            "low".to_owned(),
            "medium".to_owned(),
            "high".to_owned(),
            "max".to_owned(),
        ])
    );
    // both off: null and minimal: null excluded -> low..=max
    assert_eq!(
        by_id("anthropic/claude-opus-5-5").effort_levels,
        Some(vec![
            "low".to_owned(),
            "medium".to_owned(),
            "high".to_owned(),
            "xhigh".to_owned(),
            "max".to_owned(),
        ])
    );

    // Combined NDJSON with `get_state` supplies default_model and clamps configured thinkingLevel.
    let compact: Value = serde_json::from_slice(recorded).unwrap();
    let state = json!({
        "id": "stead-state",
        "type": "response",
        "command": "get_state",
        "success": true,
        "data": {
            "model": { "id": "claude-opus-5-5", "provider": "anthropic", "reasoning": true },
            "thinkingLevel": "xhigh",
        }
    });
    let combined = format!("{compact}\n{state}\n");
    let ProbeReport::Models {
        models,
        default_model,
    } = adapter
        .parse_probe(ProbeKind::Models, combined.as_bytes())
        .unwrap()
    else {
        panic!("expected Models probe report");
    };
    assert_eq!(default_model.as_deref(), Some("anthropic/claude-opus-5-5"));
    assert_eq!(
        models
            .iter()
            .find(|m| m.id == "anthropic/claude-opus-5-5")
            .unwrap()
            .default_effort
            .as_deref(),
        Some("xhigh")
    );
    // Model without xhigh clamps xhigh -> max (if present) or down to high.
    assert_eq!(
        models
            .iter()
            .find(|m| m.id == "anthropic/claude-haiku-4-5")
            .unwrap()
            .default_effort
            .as_deref(),
        Some("high")
    );
    assert_eq!(
        models
            .iter()
            .find(|m| m.id == "openai/gpt-4.1")
            .unwrap()
            .default_effort
            .as_deref(),
        Some("off")
    );

    let failed = br#"{"id":"stead-models","type":"response","command":"get_available_models","success":false,"error":"boom"}"#;
    assert!(matches!(
        adapter.parse_probe(ProbeKind::Models, failed),
        Err(OutputError::Failed(_))
    ));
}

#[test]
fn sign_in_opens_the_tui_without_the_stead_extension() {
    let adapter = PiAdapter::new(new_session());
    let mut request = SignInLaunchRequest {
        cwd: "/work".into(),
        profile: LaunchProfile::default(),
    };
    let spec = adapter.sign_in_launch_spec(&request).unwrap();

    assert_eq!(spec.binary, PathBuf::from("pi"));
    assert_eq!(spec.cwd, PathBuf::from("/work"));
    // No mode and no session: the TUI is what signs in.
    assert!(spec.args.is_empty(), "{:?}", spec.args);
    assert!(spec.env.is_empty(), "{:?}", spec.env);
    assert!(spec.home_files.is_empty() && spec.state_files.is_empty());

    request.profile.binary = Some("/opt/pi".into());
    request.profile.home_dir = Some("/homes/work".into());
    request.profile.extra_args = vec!["--offline".to_owned()];
    request
        .profile
        .env
        .insert("FOO".to_owned(), "bar".to_owned());
    let spec = adapter.sign_in_launch_spec(&request).unwrap();

    assert_eq!(spec.binary, PathBuf::from("/opt/pi"));
    assert_eq!(spec.args, ["--offline"]);
    assert_eq!(spec.env["FOO"], "bar");
    assert_eq!(spec.env["PI_CODING_AGENT_DIR"], "/homes/work");
}

// --- Wire helpers -------------------------------------------------------------------------

fn report(report: &Value) -> Value {
    json!({
        "type": "extension_ui_request",
        "id": "r",
        "method": "setStatus",
        "statusKey": "stead",
        "statusText": report.to_string(),
    })
}

fn session_report(id: &str, version: &str) -> Value {
    report(&json!({"type": "session", "id": id, "version": version}))
}

fn entry(id: &str, role: &str, timestamp: i64) -> Value {
    report(&json!({"type": "entry", "id": id, "role": role, "timestamp": timestamp}))
}

fn response(id: &str, data: Value) -> Value {
    json!({"id": id, "type": "response", "command": "x", "success": true, "data": data})
}

fn refusal(id: &str, error: &str) -> Value {
    json!({"id": id, "type": "response", "command": "x", "success": false, "error": error})
}

fn disposition(id: &str, disposition: &str) -> Value {
    response(id, json!({"disposition": disposition}))
}

fn state(data: &Value) -> Value {
    let mut state = json!({
        "sessionId": SESSION,
        "sessionFile": "/s.jsonl",
        "model": {"id": "small", "reasoning": true, "input": ["text", "image"]},
    });
    for (key, value) in data.as_object().unwrap() {
        state[key] = value.clone();
    }
    response("stead-1", state)
}

fn message(event: &str, message: &Value) -> Value {
    json!({"type": event, "message": message})
}

fn user_end(text: &str, timestamp: i64) -> Value {
    let content = json!([{"type": "text", "text": text}]);
    let user = json!({"role": "user", "content": content, "timestamp": timestamp});
    message("message_end", &user)
}

fn assistant(timestamp: i64, stop_reason: &str, content: Value) -> Value {
    json!({
        "role": "assistant",
        "content": content,
        "provider": "anthropic",
        "model": "haiku",
        "usage": {
            "input": 10, "output": 5, "cacheRead": 100, "cacheWrite": 2,
            "cost": {"total": 0.25},
        },
        "stopReason": stop_reason,
        "timestamp": timestamp,
    })
}

fn assistant_start(timestamp: i64) -> Value {
    message("message_start", &assistant(timestamp, "pending", json!([])))
}

fn assistant_end(timestamp: i64, stop_reason: &str, content: Value) -> Value {
    message("message_end", &assistant(timestamp, stop_reason, content))
}

fn update(event: Value) -> Value {
    json!({"type": "message_update", "assistantMessageEvent": event})
}

fn agent_start() -> Value {
    json!({"type": "agent_start"})
}

fn settled(aborted: bool) -> Value {
    json!({"type": "agent_settled", "aborted": aborted})
}

fn feed(adapter: &mut PiAdapter, lines: &[Value]) {
    for line in lines {
        adapter.feed_output(OutputStream::Stdout, format!("{line}\n").as_bytes());
    }
}

/// Drains the outputs into the events and the records written, each with its command's id.
fn drain(adapter: &mut PiAdapter) -> (Vec<Event>, Vec<(Option<String>, Value)>) {
    let mut events = Vec::new();
    let mut records = Vec::new();
    for output in adapter.drain_outputs() {
        match output {
            AdapterOutput::Event { event } => events.push(event),
            AdapterOutput::WriteBytes(write) => {
                let text = String::from_utf8(write.bytes).unwrap();
                assert!(text.ends_with('\n'));
                for line in text.lines() {
                    let id = write.command_id.as_ref().map(ToString::to_string);
                    records.push((id, serde_json::from_str(line).unwrap()));
                }
            }
            other => panic!("unexpected {other:?}"),
        }
    }
    (events, records)
}

/// Drains the outputs, failing if anything was written.
fn events(adapter: &mut PiAdapter) -> Vec<Event> {
    let (events, records) = drain(adapter);
    assert!(records.is_empty(), "unexpected {records:?}");
    events
}

/// Sends a command and returns the records written for it, failing if there were events.
fn send(adapter: &mut PiAdapter, id: &str, body: CommandBody) -> Vec<Value> {
    adapter.handle_command(Command::new(CommandId::new(id), body));
    let (events, records) = drain(adapter);
    assert!(events.is_empty(), "unexpected {events:?}");
    records
        .into_iter()
        .map(|(command_id, record)| {
            assert_eq!(command_id.as_deref(), Some(id));
            record
        })
        .collect()
}

fn prompt(text: &str) -> CommandBody {
    CommandBody::Prompt {
        content: vec![ContentBlock::text(text)],
    }
}

fn steer(text: &str) -> CommandBody {
    CommandBody::Steer {
        content: vec![ContentBlock::text(text)],
    }
}

fn prompt_record(id: &str, text: &str, behavior: &str) -> Value {
    json!({"id": id, "type": "prompt", "message": text, "streamingBehavior": behavior})
}

/// An adapter whose session has started.
fn started() -> PiAdapter {
    let mut adapter = PiAdapter::new(new_session());
    feed(
        &mut adapter,
        &[session_report(SESSION, "1.10.0"), state(&json!({}))],
    );
    let _ = adapter.drain_outputs();
    adapter
}

/// An adapter in a Turn that the prompt `cmd-1` started, once the model has begun to answer.
fn in_turn() -> PiAdapter {
    let mut adapter = started();
    send(&mut adapter, "cmd-1", prompt("go"));
    let lines = [
        disposition("cmd-1", "started"),
        agent_start(),
        user_end("go", 1),
        entry("e1", "user", 1),
        assistant_start(1),
    ];
    feed(&mut adapter, &lines);
    let _ = adapter.drain_outputs();
    adapter
}

fn event(kind: EventKind) -> Event {
    Event::new(kind)
}

fn at(entry: &str, kind: EventKind) -> Event {
    Event::new(kind).with_anchor(Anchor::pi_entry_id(entry))
}

/// The events with this entry as their anchor.
fn all_at<const N: usize>(entry: &str, events: [Event; N]) -> [Event; N] {
    events.map(|event| event.with_anchor(Anchor::pi_entry_id(entry)))
}

fn echo(id: Option<&str>, text: &str) -> EventKind {
    EventKind::UserMessage {
        command_id: id.map(CommandId::new),
        content: vec![ContentBlock::text(text)],
    }
}

fn finished(outcome: TurnOutcome) -> Event {
    event(EventKind::TurnFinished { outcome })
}

fn failed(error: &str) -> Event {
    finished(TurnOutcome::Failed {
        error: error.to_owned(),
    })
}

fn notice(level: NoticeLevel, text: &str) -> Event {
    let text = text.to_owned();
    event(EventKind::Notice { level, text })
}

fn usage(responses: u64) -> Event {
    event(EventKind::TurnUsage {
        input_tokens: 10 * responses,
        cache_read_tokens: 100 * responses,
        cache_write_tokens: 2 * responses,
        output_tokens: 5 * responses,
        model: "anthropic/haiku".to_owned(),
        cost: Some(Cost {
            nanos: 250_000_000 * responses,
            currency: "USD".to_owned(),
        }),
        speed: None,
    })
}

// --- Session start ------------------------------------------------------------------------

/// The events of a start with this version and state.
fn start(version: &str, data: &Value) -> Vec<Event> {
    let mut adapter = PiAdapter::new(new_session());
    let (none, records) = drain(&mut adapter);
    assert!(none.is_empty());
    assert_eq!(
        records,
        [(None, json!({"id": "stead-1", "type": "get_state"}))]
    );
    feed(
        &mut adapter,
        &[session_report(SESSION, version), state(data)],
    );
    events(&mut adapter)
}

#[test]
fn the_session_starts_with_its_id_version_and_full_access_only() {
    let events = start("1.10.0", &json!({}));
    let [
        Event {
            kind:
                EventKind::SessionStarted {
                    session_id,
                    harness_version,
                    capabilities,
                },
            ..
        },
    ] = &events[..]
    else {
        panic!("unexpected {events:?}");
    };
    assert_eq!(session_id.as_str(), SESSION);
    assert_eq!(harness_version.as_deref(), Some("1.10.0"));
    assert_eq!(
        *capabilities,
        PiAdapter::new(new_session()).static_capabilities()
    );
    for present in [
        Capability::FullAccess,
        Capability::Steer,
        Capability::WithdrawSteer,
        Capability::ReportsSteerRead,
        Capability::Interrupt,
        Capability::Compact,
        Capability::Rename,
        Capability::FreshSession,
        Capability::Fork,
        Capability::Rewind,
        Capability::Questions,
    ] {
        assert!(capabilities.supports(present), "{present:?}");
    }
    for absent in [
        Capability::Approvals,
        Capability::PlanMode,
        Capability::SupervisedAccess,
        Capability::AutoAcceptEditsAccess,
        Capability::AutoAccess,
    ] {
        assert!(!capabilities.supports(absent), "{absent:?}");
    }
}

#[test]
fn pis_state_narrows_the_capabilities() {
    let missing = |data: Value| {
        let events = start("1.10.0", &data);
        let EventKind::SessionStarted { capabilities, .. } = &events[0].kind else {
            panic!("unexpected {events:?}");
        };
        let all = PiAdapter::new(new_session()).static_capabilities();
        all.iter()
            .filter(|&one| !capabilities.supports(one))
            .collect::<Vec<_>>()
    };
    assert_eq!(
        missing(json!({"model": {"reasoning": false, "input": ["text"]}})),
        [Capability::Reasoning, Capability::NativeAttachments]
    );
    assert_eq!(
        missing(json!({"sessionFile": null})),
        [Capability::Resume, Capability::Fork]
    );
}

#[test]
fn a_version_outside_the_tested_range_gets_one_notice() {
    let tested = PiAdapter::new(new_session()).tested_versions();
    assert_eq!(tested.check_str("1.10.0"), VersionCheck::Tested);
    assert_eq!(tested.check_str("2.0.0"), VersionCheck::OutsideRange);

    let events = start("2.0.0", &json!({}));
    assert_eq!(events.len(), 2);
    let EventKind::Notice { level, text } = &events[1].kind else {
        panic!("unexpected {events:?}");
    };
    assert_eq!(*level, NoticeLevel::Warning);
    assert!(text.contains("2.0.0"), "{text}");
}

// --- Turns --------------------------------------------------------------------------------

#[test]
fn a_prompt_becomes_a_turn_with_its_messages_anchored_at_their_entries() {
    let mut adapter = started();
    assert_eq!(
        send(&mut adapter, "cmd-1", prompt("go")),
        [prompt_record("cmd-1", "go", "followUp")]
    );
    let lines = [
        disposition("cmd-1", "started"),
        agent_start(),
        json!({"type": "turn_start"}),
        message("message_end", &json!({"role": "system", "content": ""})),
        entry("e0", "system", 1),
        user_end("go", 1),
    ];
    feed(&mut adapter, &lines);
    // The echo waits for its entry.
    assert_eq!(
        events(&mut adapter),
        [event(EventKind::TurnStarted {
            cause: TurnCause::Message
        })]
    );
    feed(&mut adapter, &[entry("e1", "user", 1)]);
    assert_eq!(events(&mut adapter), [at("e1", echo(Some("cmd-1"), "go"))]);

    let content = json!([
        {"type": "thinking", "thinking": "hm"},
        {"type": "text", "text": "Hello"},
        {"type": "text", "text": "Not streamed"},
    ]);
    let lines = [
        assistant_start(2),
        update(json!({"type": "thinking_start", "contentIndex": 0})),
        update(json!({"type": "thinking_delta", "contentIndex": 0, "delta": "hm"})),
        update(json!({"type": "text_delta", "contentIndex": 1, "delta": "Hel"})),
        update(json!({"type": "text_delta", "contentIndex": 1, "delta": "lo"})),
        update(json!({"type": "text_end", "contentIndex": 1, "content": "Hello"})),
        assistant_end(2, "stop", content),
        entry("e2", "assistant", 2),
        json!({"type": "turn_end"}),
        json!({"type": "agent_end"}),
        settled(false),
    ];
    feed(&mut adapter, &lines);
    let reasoning_id = ReasoningId::new("2:0");
    let (message_id, whole_id) = (MessageId::new("2:1"), MessageId::new("2:2"));
    let text = |message_id: &MessageId, delta: &str| {
        event(EventKind::AssistantTextDelta {
            message_id: message_id.clone(),
            delta: delta.to_owned(),
        })
    };
    let started = |message_id: &MessageId| {
        event(EventKind::AssistantMessageStarted {
            message_id: message_id.clone(),
        })
    };
    assert_eq!(
        events(&mut adapter),
        [
            event(EventKind::ReasoningStarted {
                reasoning_id: reasoning_id.clone()
            }),
            event(EventKind::ReasoningDelta {
                reasoning_id: reasoning_id.clone(),
                delta: "hm".to_owned()
            }),
            started(&message_id),
            text(&message_id, "Hel"),
            text(&message_id, "lo"),
            started(&whole_id),
            text(&whole_id, "Not streamed"),
            at("e2", EventKind::ReasoningFinished { reasoning_id }),
            at("e2", EventKind::AssistantMessageFinished { message_id }),
            at(
                "e2",
                EventKind::AssistantMessageFinished {
                    message_id: whole_id
                }
            ),
            at("e2", usage(1).kind),
            at("e2", finished(TurnOutcome::Completed).kind),
        ]
    );
}

#[test]
fn a_turn_ends_at_the_last_entry_that_was_added_in_it() {
    let mut adapter = in_turn();
    let calls = json!([{"type": "toolCall", "id": "a", "name": "bash", "arguments": {}}]);
    let lines = [
        assistant_end(2, "toolUse", calls),
        entry("e2", "assistant", 2),
        message("message_end", &json!({"role": "toolResult", "content": []})),
        entry("e3", "toolResult", 3),
        // It says nothing, so no other event has its entry.
        assistant_end(4, "aborted", json!([])),
        entry("e4", "assistant", 4),
        settled(true),
    ];
    // A new process of Steady carries on in the middle.
    feed(&mut adapter, &lines[..6]);
    let mut adapter = restart(&adapter);
    let _ = adapter.drain_outputs();
    feed(&mut adapter, &lines[6..]);
    assert_eq!(
        events(&mut adapter),
        all_at("e4", [usage(2), finished(TurnOutcome::Interrupted)])
    );

    // A Turn that adds nothing to the session has no anchor.
    send(&mut adapter, "cmd-2", prompt("/handled"));
    feed(&mut adapter, &[disposition("cmd-2", "handled")]);
    let events = events(&mut adapter);
    assert_eq!(events.last(), Some(&finished(TurnOutcome::Completed)));
}

#[test]
fn a_message_whose_entry_is_never_named_goes_on_without_an_anchor() {
    let mut adapter = started();
    send(&mut adapter, "cmd-1", prompt("go"));
    let lines = [
        disposition("cmd-1", "started"),
        agent_start(),
        user_end("go", 1),
        // Another message's.
        entry("e0", "user", 7),
        assistant_start(2),
    ];
    feed(&mut adapter, &lines);
    assert_eq!(
        events(&mut adapter),
        [
            event(EventKind::TurnStarted {
                cause: TurnCause::Message
            }),
            event(echo(Some("cmd-1"), "go"))
        ]
    );
}

#[test]
fn a_tools_images_come_apart_from_its_result() {
    let mut adapter = in_turn();
    let image = json!({"type": "image", "data": "iVBORw==", "mimeType": "image/png"});
    let result = json!({
        "content": [{"type": "text", "text": "Read image file"}, image],
        // What an extension keeps of an MCP server's answer.
        "details": {"raw": {"content": [image]}, "data": "kept"},
    });
    feed(
        &mut adapter,
        &[
            json!({"type": "tool_execution_start", "toolCallId": "a", "toolName": "read",
                "args": {"path": "shot.png"}}),
            json!({"type": "tool_execution_end", "toolCallId": "a", "result": result,
                "isError": false}),
        ],
    );
    let left = json!({"type": "image", "mimeType": "image/png"});
    assert_eq!(
        events(&mut adapter).pop().unwrap(),
        event(EventKind::ToolCallFinished {
            call_id: ToolCallId::new("a"),
            status: ToolCallStatus::Completed,
            result: Some(json!({
                "content": [{"type": "text", "text": "Read image file"}, left],
                "details": {"raw": {"content": [left]}, "data": "kept"},
            })),
            images: vec![ToolImage {
                data: b"\x89PNG".to_vec(),
            }],
        })
    );
}

#[test]
fn tool_calls_are_anchored_at_their_message_and_stream_what_is_new() {
    let mut adapter = in_turn();
    let calls = json!([{"type": "toolCall", "id": "a", "name": "bash", "arguments": {}}]);
    let text = |text: &str| json!({"content": [{"type": "text", "text": text}]});
    let start = |id: &str, name: &str, args: Value| json!({"type": "tool_execution_start", "toolCallId": id, "toolName": name, "args": args});
    let partial = |id: &str, result: Value| json!({"type": "tool_execution_update", "toolCallId": id, "partialResult": result});
    let end = |id: &str, result: &Value, is_error: bool| json!({"type": "tool_execution_end", "toolCallId": id, "result": result, "isError": is_error});
    let lines = [
        assistant_start(2),
        assistant_end(2, "toolUse", calls),
        entry("e2", "assistant", 2),
        start("a", "bash", json!({"command": "make\nmake test"})),
        start("b", "agent", json!({"path": "x"})),
        partial("a", json!({"content": []})),
        partial("a", text("one\ntwo\n")),
        partial("b", text("1 of 2")),
        partial("b", text("2 of 2")),
        end("b", &text("done"), false),
        partial("a", text("two\nthree\n")),
        end("a", &text("three\n\nexit 1"), true),
    ];
    feed(&mut adapter, &lines);
    let started = |id: &str, tool_name: &str, tool_kind, input, title: &str| {
        at(
            "e2",
            EventKind::ToolCallStarted {
                call_id: ToolCallId::new(id),
                tool_name: tool_name.to_owned(),
                tool_kind,
                input,
                title: title.to_owned(),
            },
        )
    };
    let output = |id: &str, delta: &str| {
        event(EventKind::ToolOutputDelta {
            call_id: ToolCallId::new(id),
            delta: delta.to_owned(),
        })
    };
    let ended = |id: &str, status, result| {
        event(EventKind::ToolCallFinished {
            call_id: ToolCallId::new(id),
            status,
            result: Some(result),
            images: Vec::new(),
        })
    };
    let command = json!({"command": "make\nmake test"});
    assert_eq!(
        events(&mut adapter),
        [
            started("a", "bash", ToolKind::Command, command, "make"),
            started("b", "agent", ToolKind::Other, json!({"path": "x"}), "agent"),
            output("a", "one\ntwo\n"),
            output("b", "1 of 2"),
            output("b", "\ndone"),
            ended("b", ToolCallStatus::Completed, text("done")),
            output("a", "three\n"),
            output("a", "\nexit 1"),
            ended("a", ToolCallStatus::Failed, text("three\n\nexit 1")),
        ]
    );
}

#[test]
fn a_turn_adds_up_what_its_responses_tools_and_compactions_used() {
    let mut adapter = in_turn();
    let used = json!({"input": 10, "output": 5, "cacheRead": 100, "cacheWrite": 2, "cost": {"total": 0.25}});
    let lines = [
        assistant_end(2, "toolUse", json!([])),
        message(
            "message_end",
            &json!({"role": "toolResult", "usage": used, "content": []}),
        ),
        json!({"type": "compaction_end", "reason": "threshold", "result": {"usage": used}}),
        assistant_end(3, "stop", json!([])),
        settled(false),
    ];
    feed(&mut adapter, &lines);
    assert_eq!(
        events(&mut adapter),
        all_at("e1", [usage(4), finished(TurnOutcome::Completed)])
    );
}

#[test]
fn a_compaction_before_the_prompt_counts_for_its_turn_and_one_asked_for_does_not() {
    let used = json!({"usage": {"input": 7}});
    let compacted =
        |reason: &str| json!({"type": "compaction_end", "reason": reason, "result": used});
    let mut adapter = started();
    feed(&mut adapter, &[compacted("manual")]);
    send(&mut adapter, "cmd-1", prompt("go"));
    let lines = [
        compacted("threshold"),
        disposition("cmd-1", "started"),
        agent_start(),
        assistant_end(2, "stop", json!([])),
        settled(false),
    ];
    feed(&mut adapter, &lines);
    let events = events(&mut adapter);
    let input_tokens = events.iter().find_map(|event| match event.kind {
        EventKind::TurnUsage { input_tokens, .. } => Some(input_tokens),
        _ => None,
    });
    assert_eq!(input_tokens, Some(17));
}

#[test]
fn a_turn_ends_the_way_its_last_response_did() {
    for (stop_reason, expected) in [
        ("stop", finished(TurnOutcome::Completed)),
        ("length", finished(TurnOutcome::Completed)),
        ("aborted", finished(TurnOutcome::Interrupted)),
        ("error", failed("overloaded")),
    ] {
        let mut adapter = in_turn();
        let mut last = assistant_end(3, stop_reason, json!([]));
        last["message"]["errorMessage"] = json!("overloaded");
        // A retried error doesn't count.
        let retried = assistant_end(2, "error", json!([]));
        feed(&mut adapter, &[retried, last, settled(false)]);
        let expected = all_at("e1", [usage(2), expected]);
        assert_eq!(events(&mut adapter), expected, "{stop_reason}");
    }
}

#[test]
fn a_message_the_model_never_gets_has_a_turn_of_its_own() {
    // An extension handled it.
    let mut adapter = started();
    send(&mut adapter, "cmd-1", prompt("/hello"));
    feed(&mut adapter, &[disposition("cmd-1", "handled")]);
    let turn = |outcome| {
        let echo = event(echo(Some("cmd-1"), "/hello"));
        [
            event(EventKind::TurnStarted {
                cause: TurnCause::Message,
            }),
            echo,
            outcome,
        ]
    };
    assert_eq!(events(&mut adapter), turn(finished(TurnOutcome::Completed)));

    // A later pi may do something else with it, which has to show.
    let mut adapter = started();
    send(&mut adapter, "cmd-1", prompt("/hello"));
    feed(&mut adapter, &[disposition("cmd-1", "pondered")]);
    let unrecognized = event(EventKind::Unrecognized {
        wire_type: Some("response/prompt".to_owned()),
        raw: json!({"disposition": "pondered"}),
    });
    let events_after = events(&mut adapter);
    assert_eq!(events_after[0], unrecognized);
    assert_eq!(events_after[1..], turn(finished(TurnOutcome::Completed)));

    // pi refused it.
    let mut adapter = started();
    send(&mut adapter, "cmd-1", prompt("/hello"));
    feed(&mut adapter, &[refusal("cmd-1", "no API key")]);
    assert_eq!(events(&mut adapter), turn(failed("no API key")));

    // pi stopped before it got to the message.
    let mut adapter = started();
    send(&mut adapter, "cmd-1", prompt("/hello"));
    feed(
        &mut adapter,
        &[disposition("cmd-1", "started"), settled(false)],
    );
    let outcome = failed("pi stopped before the model answered");
    assert_eq!(events(&mut adapter), turn(outcome));
}

#[test]
fn attachments_are_sent_as_images_and_file_mentions() {
    let mut adapter = started();
    let image = json!({"type": "image", "data": "AA==", "mimeType": "image/png"});
    let content = vec![
        ContentBlock::text("look"),
        ContentBlock::attachment(Attachment::path("/work/a b.txt")),
        ContentBlock::attachment(Attachment::native(image.clone())),
    ];
    let mut expected = prompt_record("cmd-1", "look\n@\"/work/a b.txt\"", "followUp");
    expected["images"] = json!([image]);
    let sent = send(
        &mut adapter,
        "cmd-1",
        CommandBody::Prompt {
            content: content.clone(),
        },
    );
    assert_eq!(sent, [expected]);

    let pdf = Attachment::native(json!({"type": "document"}));
    let content = vec![ContentBlock::attachment(pdf)];
    adapter.handle_command(Command::prompt(CommandId::new("cmd-2"), content));
    let (events, records) = drain(&mut adapter);
    assert!(matches!(
        events[..],
        [Event {
            kind: EventKind::Notice { .. },
            ..
        }]
    ));
    assert_eq!(records[0].1, prompt_record("cmd-2", "", "followUp"));
}

#[test]
fn an_image_is_encoded_only_for_a_model_that_takes_images() {
    let with_model = |model: Value| {
        let mut adapter = PiAdapter::new(new_session());
        drain(&mut adapter);
        assert!(!adapter.knows_native_attachments());
        assert_eq!(adapter.native_attachment("image/png", b"hi"), None);
        feed(
            &mut adapter,
            &[session_report(SESSION, "1.10.0"), state(&model)],
        );
        assert!(adapter.knows_native_attachments());
        adapter
    };
    let sees = with_model(json!({"model": {"input": ["text", "image"]}}));
    assert_eq!(
        sees.native_attachment("image/png", b"hi"),
        Some(Attachment::native_with_media_type(
            "image/png",
            json!({"type": "image", "data": "aGk=", "mimeType": "image/png"})
        ))
    );
    assert_eq!(sees.native_attachment("application/pdf", b"%PDF"), None);
    assert_eq!(sees.native_attachment("image/tiff", b"II"), None);

    let blind = with_model(json!({"model": {"input": ["text"]}}));
    assert_eq!(blind.native_attachment("image/png", b"hi"), None);
}

#[test]
fn a_pi_that_cannot_report_its_state_does_not_hold_up_a_file() {
    let mut adapter = PiAdapter::new(new_session());
    drain(&mut adapter);
    let refused = json!({"type": "response", "id": "stead-1", "command": "get_state",
        "success": false, "error": "no state"});
    feed(&mut adapter, &[refused]);
    assert!(adapter.knows_native_attachments());
    assert_eq!(adapter.native_attachment("image/png", b"hi"), None);
}

// --- Steering and interrupts --------------------------------------------------------------

fn queues(steering: &[&str], follow_up: &[&str]) -> Value {
    json!({"type": "queue_update", "steering": steering, "followUp": follow_up})
}

#[test]
fn messages_sent_into_a_turn_are_echoed_when_pi_takes_them() {
    let mut adapter = in_turn();
    assert_eq!(
        send(&mut adapter, "later", prompt("then this")),
        [prompt_record("later", "then this", "followUp")]
    );
    assert_eq!(
        send(&mut adapter, "steer", steer("/skill:x")),
        [prompt_record("steer", "/skill:x", "steer")]
    );
    let lines = [
        // An extension's own message, before both of these.
        queues(&["from an extension"], &[]),
        queues(&["from an extension"], &["then this"]),
        disposition("later", "queued"),
        queues(&["from an extension", "expanded"], &["then this"]),
        disposition("steer", "queued"),
    ];
    feed(&mut adapter, &lines);
    assert!(events(&mut adapter).is_empty());

    let taken = [
        (
            "from an extension",
            None,
            queues(&["expanded"], &["then this"]),
        ),
        ("expanded", Some("steer"), queues(&[], &["then this"])),
        ("then this", Some("later"), queues(&[], &[])),
    ];
    for (timestamp, (text, command_id, queues)) in (10..).zip(taken) {
        let named = entry("e", "user", timestamp);
        feed(&mut adapter, &[queues, user_end(text, timestamp), named]);
        assert_eq!(events(&mut adapter), [at("e", echo(command_id, text))]);
    }
}

/// pi works on prompts that arrive together at once, so it queues them all before it answers the
/// first. The texts it queues are the prompts' own, or expanded ones.
#[test]
fn messages_queued_together_keep_their_own_command_ids() {
    // What each prompt says, and the text pi queues for it.
    type Prompts = [(&'static str, &'static str); 2];
    let cases: [(&[&str], Prompts); 4] = [
        (&[], [("a", "a"), ("b", "b")]),
        (
            &[],
            [("/skill:a", "expanded a"), ("/skill:b", "expanded b")],
        ),
        (&[], [("/skill:a", "expanded a"), ("b", "b")]),
        (
            &["from an extension"],
            [("/skill:a", "expanded a"), ("/skill:b", "expanded b")],
        ),
    ];
    for (before, [(sent_a, a), (sent_b, b)]) in cases {
        for steers in [false, true] {
            let update = |texts: &[&str]| {
                if steers {
                    queues(texts, &[])
                } else {
                    queues(&[], texts)
                }
            };
            let body = if steers { steer } else { prompt };
            let mut adapter = in_turn();
            feed(&mut adapter, &[update(before)]);
            send(&mut adapter, "cmd-a", body(sent_a));
            send(&mut adapter, "cmd-b", body(sent_b));
            let lines = [
                update(&[before, &[a]].concat()),
                update(&[before, &[a, b]].concat()),
                disposition("cmd-a", "queued"),
                disposition("cmd-b", "queued"),
            ];
            feed(&mut adapter, &lines);
            assert!(events(&mut adapter).is_empty());

            // Interrupted, they are sent again in the order they were in.
            let mut interrupted = restart(&adapter);
            send(&mut interrupted, "stop", CommandBody::Interrupt);
            let mut given_back = json!({"steering": [], "followUp": []});
            let queue = if steers { "steering" } else { "followUp" };
            given_back[queue] = json!([before, &[a, b]].concat());
            let lines = [update(&[]), response("stead-2", given_back), settled(true)];
            feed(&mut interrupted, &lines);
            let behavior = if steers { "steer" } else { "followUp" };
            let sent = records(&mut interrupted);
            assert_eq!(
                sent[before.len()..],
                [
                    prompt_record("cmd-a", sent_a, behavior),
                    prompt_record("cmd-b", sent_b, behavior),
                ]
            );

            // Otherwise pi takes them one by one.
            for (at, text) in before.iter().enumerate() {
                let left = [&before[at + 1..], &[a, b]].concat();
                feed(&mut adapter, &[update(&left), user_end(text, 10)]);
            }
            let lines = [
                update(&[b]),
                user_end(a, 11),
                entry("entry-a", "user", 11),
                update(&[]),
                user_end(b, 12),
                entry("entry-b", "user", 12),
            ];
            feed(&mut adapter, &lines);
            let echoes = events(&mut adapter);
            assert_eq!(
                echoes[before.len()..],
                [
                    at("entry-a", echo(Some("cmd-a"), a)),
                    at("entry-b", echo(Some("cmd-b"), b)),
                ]
            );
        }
    }
}

/// pi adds a message it still has to the session when it is aborted, and never answers it. So the
/// interrupt takes the message back first.
#[test]
fn an_interrupt_ends_the_turn_and_a_message_pi_had_not_taken_starts_the_next() {
    let mut adapter = in_turn();
    send(&mut adapter, "cmd-2", steer("wait"));
    feed(
        &mut adapter,
        &[queues(&["wait"], &[]), disposition("cmd-2", "queued")],
    );
    assert_eq!(
        send(&mut adapter, "stop", CommandBody::Interrupt),
        [clear("stead-2"), abort("stop")]
    );
    // pi would add these to the Turn it is ending.
    assert!(send(&mut adapter, "cmd-3", prompt("next")).is_empty());
    let mut adapter = restart(&adapter);
    feed(&mut adapter, &cleared("stead-2", &["wait"], &[]));
    assert!(send(&mut adapter, "cmd-4", steer("and this")).is_empty());
    let mut adapter = restart(&adapter);
    let lines = [
        assistant_end(2, "aborted", json!([])),
        settled(true),
        response("stop", Value::Null),
    ];
    feed(&mut adapter, &lines);
    let (ended, records) = drain(&mut adapter);
    assert_eq!(
        ended,
        all_at("e1", [usage(1), finished(TurnOutcome::Interrupted)])
    );
    let expected = [
        // A holder writes each command only once.
        (None, prompt_record("cmd-2", "wait", "steer")),
        (
            Some("cmd-3".to_owned()),
            prompt_record("cmd-3", "next", "followUp"),
        ),
        (
            Some("cmd-4".to_owned()),
            prompt_record("cmd-4", "and this", "steer"),
        ),
    ];
    assert_eq!(records, expected);
    let lines = [
        disposition("cmd-2", "started"),
        agent_start(),
        user_end("wait", 5),
        entry("e5", "user", 5),
    ];
    feed(&mut adapter, &lines);
    assert_eq!(
        events(&mut adapter),
        [
            event(EventKind::TurnStarted {
                cause: TurnCause::Message
            }),
            at("e5", echo(Some("cmd-2"), "wait"))
        ]
    );
}

#[test]
fn an_interrupt_waits_until_pi_has_acknowledged_a_steer_but_a_second_one_does_not() {
    let mut adapter = in_turn();
    send(&mut adapter, "cmd-2", steer("wait"));
    feed(
        &mut adapter,
        &[dialog("d1", "input", &json!({"title": "Name?"}))],
    );
    let _ = adapter.drain_outputs();
    // The dialog can hold up the acknowledgement, so it is closed at once.
    adapter.handle_command(Command::interrupt(CommandId::new("stop")));
    let (_, written) = drain(&mut adapter);
    let cancelled = json!({"type": "extension_ui_response", "id": "d1", "cancelled": true});
    assert_eq!(written, [(None, cancelled)]);

    let mut acknowledged = restart(&adapter);
    let lines = [queues(&["wait"], &[]), disposition("cmd-2", "queued")];
    feed(&mut acknowledged, &lines);
    let (_, written) = drain(&mut acknowledged);
    let stop = Some("stop".to_owned());
    let expected = [(stop.clone(), clear("stead-2")), (stop, abort("stop"))];
    assert_eq!(written, expected);

    assert_eq!(
        send(&mut adapter, "again", CommandBody::Interrupt),
        [clear("stead-2"), abort("again")]
    );
}

/// pi has settled, and the messages it left in its queues are on their way back.
#[test]
fn an_interrupt_while_pi_only_gives_messages_back_holds_nothing_up() {
    let mut adapter = with_three_steers();
    feed(&mut adapter, &[assistant_end(2, "error", json!([]))]);
    feed(&mut adapter, &[settled(false)]);
    assert_eq!(records(&mut adapter), [clear("stead-2")]);
    let [emptied, answer] = cleared("stead-2", &["B", "C", "D"], &[]);
    feed(&mut adapter, &[emptied]);
    assert_eq!(
        send(&mut adapter, "stop", CommandBody::Interrupt),
        [abort("stop")]
    );
    feed(&mut adapter, &[answer]);
    assert_eq!(records(&mut adapter).len(), 3);
}

fn tick(adapter: &mut PiAdapter, unix_millis: i64) {
    adapter.tick(ClockTick::from_unix_millis(unix_millis));
}

/// pi acknowledges an extension's command only once its handler returns, and one that waits for pi
/// to be idle returns only after the Turn.
#[test]
fn an_interrupt_does_not_wait_long_for_an_extensions_command() {
    let mut adapter = in_turn();
    send(&mut adapter, "slow", prompt("/my-cmd"));
    send(&mut adapter, "cmd-2", steer("wait"));
    feed(
        &mut adapter,
        &[queues(&["wait"], &[]), disposition("cmd-2", "queued")],
    );
    assert_eq!(adapter.next_tick(), None);
    assert!(send(&mut adapter, "stop", CommandBody::Interrupt).is_empty());
    assert_eq!(adapter.held_commands(), [CommandId::new("stop")]);
    assert!(adapter.next_tick().is_some());
    tick(&mut adapter, 10_000);
    let deadline = adapter.next_tick().unwrap().unix_millis();
    assert!((10_001..=12_000).contains(&deadline), "{deadline}");
    let mut adapter = restart(&adapter);
    tick(&mut adapter, deadline - 1);
    assert!(adapter.drain_outputs().is_empty());
    tick(&mut adapter, deadline);
    let (_, written) = drain(&mut adapter);
    let stop = Some("stop".to_owned());
    let expected = [(stop.clone(), clear("stead-2")), (stop, abort("stop"))];
    assert_eq!(written, expected);
    assert_eq!(adapter.next_tick(), None);
    assert_eq!(adapter.held_commands(), []);

    // The command is still running when the Turn ends, and holds nothing up then either.
    feed(&mut adapter, &cleared("stead-2", &["wait"], &[]));
    feed(&mut adapter, &[settled(true)]);
    assert_eq!(
        records(&mut adapter),
        [prompt_record("cmd-2", "wait", "steer")]
    );
}

#[test]
fn an_acknowledgement_in_time_leaves_no_deadline() {
    let mut adapter = in_turn();
    send(&mut adapter, "cmd-2", steer("wait"));
    send(&mut adapter, "stop", CommandBody::Interrupt);
    tick(&mut adapter, 10_000);
    let lines = [queues(&["wait"], &[]), disposition("cmd-2", "queued")];
    feed(&mut adapter, &lines);
    assert_eq!(records(&mut adapter), [clear("stead-2"), abort("stop")]);
    assert_eq!(adapter.next_tick(), None);
    tick(&mut adapter, 20_000);
    assert!(adapter.drain_outputs().is_empty());
}

/// Two prompts sent together: pi started on the first, and an extension handles the second or pi
/// refuses it. That gets a Turn of its own, whose end isn't the end of what pi is doing.
#[test]
fn an_interrupt_stops_a_started_prompt_although_another_one_ends_first() {
    for second in [
        disposition("cmd-2", "handled"),
        refusal("cmd-2", "no such model"),
    ] {
        let mut adapter = started();
        send(&mut adapter, "cmd-1", prompt("go"));
        send(&mut adapter, "cmd-2", prompt("/my-cmd"));
        feed(&mut adapter, &[disposition("cmd-1", "started")]);
        assert!(send(&mut adapter, "stop", CommandBody::Interrupt).is_empty());
        feed(&mut adapter, &[second]);
        assert_eq!(records(&mut adapter), [abort("stop")]);
        // It is still being interrupted, so what comes now waits for its end.
        assert!(send(&mut adapter, "cmd-3", prompt("next")).is_empty());
        feed(&mut adapter, &[agent_start(), settled(true)]);
        assert_eq!(
            records(&mut adapter),
            [prompt_record("cmd-3", "next", "followUp")]
        );
    }
}

#[test]
fn an_interrupt_that_waits_for_a_turn_that_ends_by_itself_stops_nothing() {
    let mut adapter = in_turn();
    send(&mut adapter, "cmd-2", steer("wait"));
    assert!(send(&mut adapter, "stop", CommandBody::Interrupt).is_empty());
    let lines = [
        assistant_end(2, "stop", json!([])),
        settled(false),
        disposition("cmd-2", "started"),
    ];
    feed(&mut adapter, &lines);
    let (events, written) = drain(&mut adapter);
    assert_eq!(
        events.last(),
        Some(&at("e1", finished(TurnOutcome::Completed).kind))
    );
    assert!(written.is_empty(), "{written:?}");
}

#[test]
fn a_steer_can_be_withdrawn_while_an_interrupt_holds_it() {
    let mut adapter = with_three_steers();
    send(&mut adapter, "stop", CommandBody::Interrupt);
    // One while pi's answer is out, and one after it.
    assert!(send(&mut adapter, "w1", withdraw("b")).is_empty());
    feed(&mut adapter, &cleared("stead-2", &["B", "C", "D"], &[]));
    adapter.handle_command(Command::new(CommandId::new("w2"), withdraw("c")));
    assert_eq!(
        events(&mut adapter),
        [
            withdrawal("b", WithdrawalOutcome::Withdrawn),
            withdrawal("c", WithdrawalOutcome::Withdrawn),
        ]
    );
    feed(&mut adapter, &[settled(true)]);
    assert_eq!(records(&mut adapter), [prompt_record("d", "D", "steer")]);
}

/// pi had taken the message before it compacted, so it adds it to the session although it also
/// gave it back.
#[test]
fn a_message_pi_took_before_an_interrupted_compaction_is_not_sent_again() {
    let mut adapter = in_turn();
    send(&mut adapter, "b", steer("/skill:b"));
    send(&mut adapter, "c", steer("C"));
    let lines = [
        queues(&["expanded"], &[]),
        queues(&["expanded", "C"], &[]),
        disposition("b", "queued"),
        disposition("c", "queued"),
        step("turn_end"),
        json!({"type": "compaction_start", "reason": "threshold"}),
    ];
    feed(&mut adapter, &lines);
    send(&mut adapter, "stop", CommandBody::Interrupt);
    feed(&mut adapter, &cleared("stead-2", &["expanded", "C"], &[]));
    // Until pi goes on, either message may be the one it took.
    assert!(send(&mut adapter, "w", withdraw("b")).is_empty());
    let mut adapter = restart(&adapter);
    let lines = [
        json!({"type": "compaction_end", "reason": "threshold", "aborted": true}),
        step("turn_start"),
        user_start("expanded", 5),
        user_end("expanded", 5),
        entry("e5", "user", 5),
        settled(true),
    ];
    feed(&mut adapter, &lines);
    let (events, written) = drain(&mut adapter);
    assert_eq!(
        events[..2],
        [
            withdrawal("b", WithdrawalOutcome::AlreadyRead),
            at("e5", echo(Some("b"), "expanded")),
        ]
    );
    assert_eq!(written, [(None, prompt_record("c", "C", "steer"))]);
}

#[test]
fn an_extensions_message_alone_starts_no_turn_after_an_interrupt() {
    let mut adapter = in_turn();
    feed(&mut adapter, &[queues(&["from an extension"], &[])]);
    send(&mut adapter, "stop", CommandBody::Interrupt);
    feed(
        &mut adapter,
        &cleared("stead-2", &["from an extension"], &[]),
    );
    feed(&mut adapter, &[settled(true)]);
    assert!(records(&mut adapter).is_empty());
    // As in pi itself, the next prompt takes it along.
    adapter.handle_command(Command::new(CommandId::new("cmd-2"), prompt("next")));
    let expected = [
        prompt_record("cmd-2", "next", "followUp"),
        prompt_record("stead-3", "from an extension", "steer"),
    ];
    assert_eq!(records(&mut adapter), expected);
}

/// The records written since the last drain, without their command ids.
fn records(adapter: &mut PiAdapter) -> Vec<Value> {
    drain(adapter)
        .1
        .into_iter()
        .map(|(_, record)| record)
        .collect()
}

fn abort(id: &str) -> Value {
    json!({"id": id, "type": "abort"})
}

#[test]
fn an_interrupt_that_comes_before_the_turn_is_repeated_once_pi_has_started_it() {
    let mut adapter = started();
    send(&mut adapter, "cmd-1", prompt("go"));
    // It stops a dialog or compaction that comes first, but not the prompt.
    assert_eq!(
        send(&mut adapter, "stop", CommandBody::Interrupt),
        [abort("stop")]
    );
    let name = dialog("d1", "input", &json!({"title": "Name?"}));
    feed(&mut adapter, &[name, disposition("cmd-1", "started")]);
    let cancelled = json!({"type": "extension_ui_response", "id": "d1", "cancelled": true});
    assert_eq!(records(&mut adapter), [cancelled, abort("stead-2")]);

    // It is over with that Turn.
    let lines = [agent_start(), settled(true)];
    feed(&mut adapter, &lines);
    send_ignoring_events(&mut adapter, "cmd-2", prompt("next"));
    feed(&mut adapter, &[disposition("cmd-2", "started")]);
    assert!(records(&mut adapter).is_empty());
}

#[test]
fn an_interrupt_that_waits_while_the_turn_starts_takes_back_what_was_sent_behind_its_prompt() {
    let mut adapter = started();
    send(&mut adapter, "cmd-1", prompt("go"));
    send(&mut adapter, "cmd-2", steer("wait"));
    send(&mut adapter, "stop", CommandBody::Interrupt);
    feed(&mut adapter, &[disposition("cmd-1", "started")]);
    assert!(adapter.drain_outputs().is_empty());
    let mut adapter = restart(&adapter);
    let lines = [
        agent_start(),
        queues(&["wait"], &[]),
        disposition("cmd-2", "queued"),
    ];
    feed(&mut adapter, &lines);
    let (_, written) = drain(&mut adapter);
    let stop = Some("stop".to_owned());
    let expected = [(stop.clone(), clear("stead-2")), (stop, abort("stop"))];
    assert_eq!(written, expected);
    feed(&mut adapter, &cleared("stead-2", &["wait"], &[]));
    feed(&mut adapter, &[settled(true)]);
    assert_eq!(
        records(&mut adapter),
        [prompt_record("cmd-2", "wait", "steer")]
    );
}

/// A prompt that pi still prepares, such as by compacting the context, and a steer that is queued
/// behind it.
fn steered_before_the_start() -> PiAdapter {
    let mut adapter = started();
    send(&mut adapter, "cmd-1", prompt("go"));
    send(&mut adapter, "cmd-2", steer("wait"));
    let lines = [queues(&["wait"], &[]), disposition("cmd-2", "queued")];
    feed(&mut adapter, &lines);
    assert!(adapter.drain_outputs().is_empty());
    adapter
}

/// pi remembers an abort while it prepares a prompt, and carries it out once the run starts. It
/// would take a queued message before that.
#[test]
fn an_interrupt_before_pi_starts_on_a_prompt_takes_back_what_is_queued_behind_it() {
    let mut adapter = steered_before_the_start();
    assert_eq!(
        send(&mut adapter, "stop", CommandBody::Interrupt),
        [clear("stead-2"), abort("stop")]
    );
    assert!(send(&mut adapter, "cmd-3", steer("newer")).is_empty());
    let mut adapter = restart(&adapter);
    feed(&mut adapter, &cleared("stead-2", &["wait"], &[]));
    assert!(adapter.drain_outputs().is_empty());
    assert_eq!(adapter.next_tick(), None);
    let mut adapter = restart(&adapter);
    // pi forgets an abort that comes even before it prepares the prompt, so it gets another one.
    feed(&mut adapter, &[disposition("cmd-1", "started")]);
    assert_eq!(records(&mut adapter), [abort("stead-3")]);
    let lines = [
        agent_start(),
        user_end("go", 1),
        entry("e1", "user", 1),
        assistant_end(2, "aborted", json!([])),
        settled(true),
    ];
    feed(&mut adapter, &lines);
    let (events, written) = drain(&mut adapter);
    let echoes = events.iter().filter(|event| {
        matches!(&event.kind, EventKind::UserMessage { command_id, .. }
            if *command_id != Some(CommandId::new("cmd-1")))
    });
    assert_eq!(echoes.count(), 0, "{events:?}");
    assert_eq!(
        events.last().map(|event| &event.kind),
        Some(&finished(TurnOutcome::Interrupted).kind)
    );
    let again = [
        (None, prompt_record("cmd-2", "wait", "steer")),
        (
            Some("cmd-3".to_owned()),
            prompt_record("cmd-3", "newer", "steer"),
        ),
    ];
    assert_eq!(written, again);
    // The interrupt was for the Turn before.
    feed(&mut adapter, &[disposition("cmd-2", "started")]);
    assert!(records(&mut adapter).is_empty());
}

#[test]
fn what_an_interrupt_took_back_is_sent_again_if_pi_refuses_the_prompt() {
    let [emptied, answer] = cleared("stead-2", &["wait"], &[]);
    let refused = refusal("cmd-1", "compaction cancelled");
    // The refusal can overtake the answer.
    for lines in [
        [emptied.clone(), answer.clone(), refused.clone()],
        [refused, emptied, answer],
    ] {
        let mut adapter = steered_before_the_start();
        send(&mut adapter, "stop", CommandBody::Interrupt);
        assert!(send(&mut adapter, "cmd-3", prompt("newer")).is_empty());
        feed(&mut adapter, &lines[..2]);
        assert!(records(&mut adapter).is_empty());
        let mut adapter = restart(&adapter);
        feed(&mut adapter, &lines[2..]);
        let again = [
            prompt_record("cmd-2", "wait", "steer"),
            prompt_record("cmd-3", "newer", "followUp"),
        ];
        assert_eq!(records(&mut adapter), again);
        // Neither is what was to be interrupted.
        let lines = [
            disposition("cmd-2", "started"),
            agent_start(),
            settled(false),
            disposition("cmd-3", "started"),
        ];
        feed(&mut adapter, &lines);
        assert!(records(&mut adapter).is_empty());
    }
}

/// An abort lets pi go on to start the run, which takes the steer before a later `clear_queue`.
#[test]
fn an_interrupt_before_the_turn_waits_for_a_steer_but_not_for_the_prompt() {
    let mut adapter = started();
    send(&mut adapter, "cmd-1", prompt("go"));
    send(&mut adapter, "cmd-2", steer("wait"));
    assert!(send(&mut adapter, "stop", CommandBody::Interrupt).is_empty());
    let queued = [queues(&["wait"], &[]), disposition("cmd-2", "queued")];
    let stop = Some("stop".to_owned());
    let taken_back = [(stop.clone(), clear("stead-2")), (stop, abort("stop"))];

    let mut acknowledged = restart(&adapter);
    feed(&mut acknowledged, &queued);
    assert_eq!(drain(&mut acknowledged).1, taken_back);
    feed(&mut acknowledged, &cleared("stead-2", &["wait"], &[]));
    assert!(acknowledged.drain_outputs().is_empty());

    // It doesn't wait long. If pi queues a steer only after that, it is taken back then.
    let mut adapter = started();
    send(&mut adapter, "cmd-1", prompt("go"));
    send(&mut adapter, "cmd-2", steer("wait"));
    send(&mut adapter, "cmd-3", steer("me too"));
    assert!(send(&mut adapter, "stop", CommandBody::Interrupt).is_empty());
    tick(&mut adapter, 10_000);
    let deadline = adapter.next_tick().unwrap();
    adapter.tick(deadline);
    assert_eq!(drain(&mut adapter).1, taken_back);
    feed(&mut adapter, &cleared("stead-2", &[], &[]));
    let mut adapter = restart(&adapter);
    feed(&mut adapter, &queued);
    assert_eq!(records(&mut adapter), [clear("stead-3"), abort("stead-4")]);
    feed(&mut adapter, &cleared("stead-3", &["wait"], &[]));
    let queued = [queues(&["me too"], &[]), disposition("cmd-3", "queued")];
    feed(&mut adapter, &queued);
    assert_eq!(records(&mut adapter), [clear("stead-5"), abort("stead-6")]);
    feed(&mut adapter, &cleared("stead-5", &["me too"], &[]));
    let lines = [disposition("cmd-1", "started"), agent_start()];
    feed(&mut adapter, &lines);
    assert_eq!(records(&mut adapter), [abort("stead-7")]);
    feed(&mut adapter, &[settled(true)]);
    let again = [
        prompt_record("cmd-2", "wait", "steer"),
        prompt_record("cmd-3", "me too", "steer"),
    ];
    assert_eq!(records(&mut adapter), again);
}

#[test]
fn a_message_sent_after_an_interrupt_stays_out_of_the_turn_that_pi_has_yet_to_start() {
    let mut adapter = started();
    send(&mut adapter, "cmd-1", prompt("go"));
    send(&mut adapter, "stop", CommandBody::Interrupt);
    assert_eq!(adapter.next_tick(), None);
    assert!(send(&mut adapter, "cmd-2", steer("newer")).is_empty());
    let mut started = restart(&adapter);
    feed(&mut started, &[disposition("cmd-1", "started")]);
    assert_eq!(records(&mut started), [abort("stead-2")]);
    feed(&mut started, &[agent_start(), settled(true)]);
    let newer = [prompt_record("cmd-2", "newer", "steer")];
    assert_eq!(records(&mut started), newer);

    // The prompt can also be an extension's command, which can run for long, so this doesn't wait
    // long either.
    tick(&mut adapter, 10_000);
    let deadline = adapter.next_tick().unwrap();
    adapter.tick(deadline);
    assert_eq!(records(&mut adapter), newer);
    // The interrupt wasn't for it, so it isn't stopped if it starts a Turn itself.
    let mut handled = restart(&adapter);
    feed(&mut handled, &[disposition("cmd-2", "started")]);
    assert!(handled.drain_outputs().is_empty());
    // It is taken back if pi was preparing the prompt after all.
    let queued = [queues(&["newer"], &[]), disposition("cmd-2", "queued")];
    feed(&mut adapter, &queued);
    assert_eq!(records(&mut adapter), [clear("stead-2"), abort("stead-3")]);
    feed(&mut adapter, &cleared("stead-2", &["newer"], &[]));
    feed(&mut adapter, &[disposition("cmd-1", "started")]);
    assert_eq!(records(&mut adapter), [abort("stead-4")]);
    feed(&mut adapter, &[agent_start(), settled(true)]);
    assert_eq!(records(&mut adapter), newer);
}

fn send_ignoring_events(adapter: &mut PiAdapter, id: &str, body: CommandBody) {
    adapter.handle_command(Command::new(CommandId::new(id), body));
    let _ = adapter.drain_outputs();
}

#[test]
fn an_interrupt_also_stops_the_prompt_that_waits_for_a_compaction() {
    let mut adapter = started();
    let compact = CommandBody::Compact { instructions: None };
    send(&mut adapter, "compact", compact);
    assert!(send(&mut adapter, "cmd-1", prompt("go")).is_empty());
    send(&mut adapter, "stop", CommandBody::Interrupt);
    feed(&mut adapter, &[refusal("compact", "cancelled")]);
    assert_eq!(
        records(&mut adapter),
        [prompt_record("cmd-1", "go", "followUp")]
    );
    feed(&mut adapter, &[disposition("cmd-1", "started")]);
    assert_eq!(records(&mut adapter), [abort("stead-2")]);
}

#[test]
fn an_interrupt_with_nothing_to_stop_leaves_the_next_prompt_alone() {
    let mut adapter = started();
    send(&mut adapter, "stop", CommandBody::Interrupt);
    send(&mut adapter, "cmd-1", prompt("go"));
    feed(&mut adapter, &[disposition("cmd-1", "started")]);
    assert!(records(&mut adapter).is_empty());
}

/// An adapter in which the user interrupted while pi, idle, still ran an extension's command.
fn interrupted_in_a_command() -> PiAdapter {
    let mut adapter = started();
    send(&mut adapter, "slow", prompt("/slow"));
    assert_eq!(
        send(&mut adapter, "stop", CommandBody::Interrupt),
        [abort("stop")]
    );
    adapter
}

/// Sends `next` and waits until the adapter has written it.
fn send_next(adapter: &mut PiAdapter) {
    assert!(send(adapter, "next", prompt("next")).is_empty());
    tick(adapter, 10_000);
    let deadline = adapter.next_tick().unwrap();
    adapter.tick(deadline);
    assert_eq!(
        records(adapter),
        [prompt_record("next", "next", "followUp")]
    );
}

/// Fails unless all the adapter did was to cancel the dialog `d1`.
fn assert_only_cancels_d1(adapter: &mut PiAdapter) {
    let cancelled = json!({"type": "extension_ui_response", "id": "d1", "cancelled": true});
    assert_eq!(drain(adapter), (vec![], vec![(None, cancelled)]));
}

#[test]
fn an_interrupt_during_an_extensions_command_leaves_the_next_prompt_alone() {
    let mut adapter = interrupted_in_a_command();
    send_next(&mut adapter);
    feed(&mut adapter, &[disposition("next", "started")]);
    assert!(records(&mut adapter).is_empty());
}

#[test]
fn a_dialog_after_a_message_sent_since_the_interrupt_is_shown() {
    let mut adapter = interrupted_in_a_command();
    send_next(&mut adapter);
    let mut adapter = restart(&adapter);
    feed(
        &mut adapter,
        &[dialog("d1", "input", &json!({"title": "Name?"}))],
    );
    let asked = events(&mut adapter);
    assert!(
        matches!(
            &asked[..],
            [Event {
                kind: EventKind::QuestionAsked { .. },
                ..
            }]
        ),
        "{asked:?}"
    );
    assert_eq!(adapter.open_requests(), asked);
}

#[test]
fn a_dialog_before_any_message_sent_since_the_interrupt_is_cancelled() {
    let mut adapter = interrupted_in_a_command();
    // pi has yet to be sent it.
    assert!(send(&mut adapter, "next", prompt("next")).is_empty());
    feed(
        &mut adapter,
        &[dialog("d1", "input", &json!({"title": "Name?"}))],
    );
    assert_only_cancels_d1(&mut adapter);
}

/// pi starts on the interrupted prompt only after the adapter gave up waiting and sent a newer one.
#[test]
fn a_dialog_is_cancelled_while_pi_is_interrupted_although_a_newer_message_waits() {
    let mut adapter = started();
    send(&mut adapter, "cmd-1", prompt("go"));
    send(&mut adapter, "stop", CommandBody::Interrupt);
    send_next(&mut adapter);
    let name = dialog("d1", "input", &json!({"title": "Name?"}));
    feed(&mut adapter, &[disposition("cmd-1", "started"), name]);
    assert_only_cancels_d1(&mut adapter);
}

#[test]
fn a_message_the_next_prompt_took_along_is_not_sent_again() {
    let mut adapter = in_turn();
    send(&mut adapter, "steer", steer("wait"));
    // pi gets this one after it has settled, but before the adapter asks for the queue back.
    send(&mut adapter, "cmd-2", prompt("next"));
    let lines = [
        queues(&["wait"], &[]),
        disposition("steer", "queued"),
        assistant_end(2, "error", json!([])),
        settled(false),
        disposition("cmd-2", "started"),
    ];
    feed(&mut adapter, &lines);
    // It takes the message with it, so there is nothing left to give back.
    let lines = [
        agent_start(),
        user_end("next", 3),
        queues(&[], &[]),
        user_end("wait", 4),
        assistant_end(5, "stop", json!([])),
        settled(false),
    ];
    feed(&mut adapter, &lines);
    let (events, _) = drain(&mut adapter);
    let echoed: Vec<_> = events
        .iter()
        .filter_map(|event| match &event.kind {
            EventKind::UserMessage { command_id, .. } => command_id.as_ref(),
            _ => None,
        })
        .map(CommandId::as_str)
        .collect();
    assert_eq!(echoed, ["cmd-2", "steer"]);
    assert!(adapter.drain_outputs().is_empty());
}

#[test]
fn messages_with_the_same_text_are_told_apart() {
    let mut adapter = in_turn();
    send(&mut adapter, "first", steer("x"));
    send(&mut adapter, "second", steer("x"));
    let lines = [
        queues(&["x"], &[]),
        disposition("first", "queued"),
        queues(&["x", "x"], &[]),
        disposition("second", "queued"),
    ];
    feed(&mut adapter, &lines);
    for (timestamp, (command_id, left)) in (5..).zip([("first", &["x"][..]), ("second", &[])]) {
        let named = entry("e", "user", timestamp);
        feed(
            &mut adapter,
            &[queues(left, &[]), user_end("x", timestamp), named],
        );
        assert_eq!(events(&mut adapter), [at("e", echo(Some(command_id), "x"))]);
    }
}

#[test]
fn a_message_queued_behind_a_prompt_that_fails_is_sent_again() {
    let mut adapter = started();
    send(&mut adapter, "cmd-1", prompt("go"));
    send(&mut adapter, "cmd-2", prompt("and this"));
    let lines = [
        queues(&[], &["and this"]),
        disposition("cmd-2", "queued"),
        refusal("cmd-1", "compaction failed"),
    ];
    feed(&mut adapter, &lines);
    let (_, written) = drain(&mut adapter);
    assert_eq!(written.len(), 1);
    assert_eq!(written[0].1["type"], "clear_queue");
    let cleared = json!({"steering": [], "followUp": ["and this"]});
    feed(
        &mut adapter,
        &[queues(&[], &[]), response("stead-2", cleared)],
    );
    let again = prompt_record("cmd-2", "and this", "followUp");
    assert_eq!(records(&mut adapter), [again]);
}

// --- Withdrawing a steer ------------------------------------------------------------------

fn withdraw(steer: &str) -> CommandBody {
    CommandBody::WithdrawSteer {
        steer: CommandId::new(steer),
    }
}

fn withdrawal(steer: &str, outcome: WithdrawalOutcome) -> Event {
    event(EventKind::SteerWithdrawalFinished {
        steer: CommandId::new(steer),
        outcome,
    })
}

fn clear(id: &str) -> Value {
    json!({"id": id, "type": "clear_queue"})
}

/// What pi writes for a `clear_queue` that takes these messages out.
fn cleared(id: &str, steering: &[&str], follow_up: &[&str]) -> [Value; 2] {
    let texts = json!({"steering": steering, "followUp": follow_up});
    [queues(&[], &[]), response(id, texts)]
}

/// Steers named `b`, `c` and `d` that say `B`, `C` and `D`, queued in a running Turn.
fn with_three_steers() -> PiAdapter {
    let mut adapter = in_turn();
    for (id, text) in [("b", "B"), ("c", "C"), ("d", "D")] {
        send(&mut adapter, id, steer(text));
    }
    let lines = [
        queues(&["B"], &[]),
        queues(&["B", "C"], &[]),
        queues(&["B", "C", "D"], &[]),
        disposition("b", "queued"),
        disposition("c", "queued"),
        disposition("d", "queued"),
    ];
    feed(&mut adapter, &lines);
    assert!(adapter.drain_outputs().is_empty());
    adapter
}

#[test]
fn a_withdrawn_steer_is_left_out_when_the_others_are_sent_again() {
    let mut adapter = with_three_steers();
    assert_eq!(send(&mut adapter, "w", withdraw("c")), [clear("w")]);
    // What comes before pi's answer goes behind the messages that are sent again.
    assert!(send(&mut adapter, "e", steer("E")).is_empty());
    let mut adapter = restart(&adapter);
    let [emptied, answer] = cleared("w", &["B", "C", "D"], &[]);
    feed(&mut adapter, &[emptied]);
    assert!(adapter.drain_outputs().is_empty());
    let mut adapter = restart(&adapter);
    feed(&mut adapter, &[answer]);
    let (events, written) = drain(&mut adapter);
    assert_eq!(events, [withdrawal("c", WithdrawalOutcome::Withdrawn)]);
    let expected = [
        (None, prompt_record("b", "B", "steer")),
        (None, prompt_record("d", "D", "steer")),
        (Some("e".to_owned()), prompt_record("e", "E", "steer")),
    ];
    assert_eq!(written, expected);

    // They keep their commands.
    let lines = [
        queues(&["B"], &[]),
        queues(&["B", "D"], &[]),
        queues(&["B", "D", "E"], &[]),
        disposition("b", "queued"),
        disposition("d", "queued"),
        disposition("e", "queued"),
    ];
    feed(&mut adapter, &lines);
    for (timestamp, (id, text, left)) in (5..).zip([
        ("b", "B", &["D", "E"][..]),
        ("d", "D", &["E"]),
        ("e", "E", &[]),
    ]) {
        let named = entry("e", "user", timestamp);
        feed(
            &mut adapter,
            &[queues(left, &[]), user_end(text, timestamp), named],
        );
        assert_eq!(self::events(&mut adapter), [at("e", echo(Some(id), text))]);
    }
}

#[test]
fn a_steer_missing_from_what_pi_gives_back_was_read() {
    let mut adapter = with_three_steers();
    send(&mut adapter, "w", withdraw("b"));
    // pi took it before it got the request.
    feed(&mut adapter, &[queues(&["C", "D"], &[]), user_end("B", 5)]);
    feed(&mut adapter, &cleared("w", &["C", "D"], &[]));
    feed(&mut adapter, &[entry("e5", "user", 5)]);
    let (events, written) = drain(&mut adapter);
    assert_eq!(
        events,
        [
            withdrawal("b", WithdrawalOutcome::AlreadyRead),
            at("e5", echo(Some("b"), "B")),
        ]
    );
    let expected = [
        (None, prompt_record("c", "C", "steer")),
        (None, prompt_record("d", "D", "steer")),
    ];
    assert_eq!(written, expected);

    // By now that is known without asking pi.
    adapter.handle_command(Command::new(CommandId::new("w2"), withdraw("b")));
    let too_late = withdrawal("b", WithdrawalOutcome::AlreadyRead);
    assert_eq!(self::events(&mut adapter), [too_late]);
}

/// pi works on what it is sent at once, so a `clear_queue` would overtake the steers.
#[test]
fn a_withdrawal_waits_until_pi_has_acknowledged_every_message() {
    let mut adapter = in_turn();
    send(&mut adapter, "b", steer("B"));
    send(&mut adapter, "c", steer("C"));
    assert!(send(&mut adapter, "w", withdraw("b")).is_empty());
    assert!(send(&mut adapter, "d", steer("D")).is_empty());
    let held = ["d", "w"].map(CommandId::new);
    assert_eq!(adapter.held_commands(), held);
    let lines = [
        queues(&["B"], &[]),
        queues(&["B", "C"], &[]),
        disposition("b", "queued"),
    ];
    feed(&mut adapter, &lines);
    assert!(adapter.drain_outputs().is_empty());
    let mut adapter = restart(&adapter);
    feed(&mut adapter, &[disposition("c", "queued")]);
    let (_, written) = drain(&mut adapter);
    assert_eq!(written, [(Some("w".to_owned()), clear("w"))]);
    assert_eq!(adapter.held_commands(), [CommandId::new("d")]);
    feed(&mut adapter, &cleared("w", &["B", "C"], &[]));
    let (events, written) = drain(&mut adapter);
    assert_eq!(events, [withdrawal("b", WithdrawalOutcome::Withdrawn)]);
    let expected = [
        (None, prompt_record("c", "C", "steer")),
        (Some("d".to_owned()), prompt_record("d", "D", "steer")),
    ];
    assert_eq!(written, expected);
}

fn step(event: &str) -> Value {
    json!({"type": event})
}

fn user_start(text: &str, timestamp: i64) -> Value {
    let content = json!([{"type": "text", "text": text}]);
    let user = json!({"role": "user", "content": content, "timestamp": timestamp});
    message("message_start", &user)
}

/// pi takes messages between two steps and announces them one by one before the model answers. A
/// compaction, an extension or an image can take long in between, when `clear_queue` gives back
/// messages that the agent reads all the same.
#[test]
fn a_withdrawal_waits_while_pi_goes_from_one_step_to_the_next() {
    let mut adapter = with_three_steers();
    let compaction = |event: &str| json!({"type": event, "reason": "threshold"});
    feed(
        &mut adapter,
        &[step("turn_end"), compaction("compaction_start")],
    );
    assert!(send(&mut adapter, "w1", withdraw("b")).is_empty());
    assert!(send(&mut adapter, "w2", withdraw("c")).is_empty());
    let mut adapter = restart(&adapter);
    let lines = [
        compaction("compaction_end"),
        step("turn_start"),
        queues(&["C", "D"], &[]),
        user_start("B", 5),
    ];
    feed(&mut adapter, &lines);
    let too_late = withdrawal("b", WithdrawalOutcome::AlreadyRead);
    assert_eq!(events(&mut adapter), [too_late]);
    feed(&mut adapter, &[user_end("B", 5), assistant_start(6)]);
    let (_, written) = drain(&mut adapter);
    assert_eq!(written, [(Some("w2".to_owned()), clear("w2"))]);
    feed(&mut adapter, &cleared("w2", &["C", "D"], &[]));
    let (events, written) = drain(&mut adapter);
    assert_eq!(events, [withdrawal("c", WithdrawalOutcome::Withdrawn)]);
    assert_eq!(written, [(None, prompt_record("d", "D", "steer"))]);
}

/// Set to `steeringMode: "all"`, pi takes every steer at once, but still counts the ones it hasn't
/// announced as queued. The first one can take long, such as for its image.
#[test]
fn steers_taken_all_at_once_are_neither_withdrawn_nor_sent_again() {
    let announced = [
        queues(&["D"], &[]),
        user_start("C", 6),
        user_end("C", 6),
        entry("e6", "user", 6),
        queues(&[], &[]),
        user_start("D", 7),
        user_end("D", 7),
        entry("e7", "user", 7),
        assistant_start(8),
    ];
    let first = [
        queues(&["C", "D"], &[]),
        user_start("B", 5),
        user_end("B", 5),
        entry("e5", "user", 5),
    ];
    let read = |outcome: Option<Event>| -> Vec<Event> {
        let echoes = [("e5", "b", "B"), ("e6", "c", "C"), ("e7", "d", "D")];
        let mut events: Vec<Event> = echoes
            .map(|(at_entry, id, text)| at(at_entry, echo(Some(id), text)))
            .into();
        if let Some(outcome) = outcome {
            events.insert(1, outcome);
        }
        events
    };
    let too_late = withdrawal("c", WithdrawalOutcome::AlreadyRead);
    // One step to the next, or the start of a run.
    for start in ["turn_end", "agent_start"] {
        // Asked for in between, it waits until the agent has them all.
        let mut adapter = with_three_steers();
        feed(&mut adapter, &[step(start), step("turn_start")]);
        feed(&mut adapter, &first[..1]);
        assert!(send(&mut adapter, "w", withdraw("c")).is_empty());
        let mut adapter = restart(&adapter);
        feed(&mut adapter, &first[1..]);
        feed(&mut adapter, &announced);
        assert_eq!(events(&mut adapter), read(Some(too_late.clone())));

        // Asked for just before, pi gives back the two that it has yet to announce.
        let mut adapter = with_three_steers();
        assert_eq!(send(&mut adapter, "w", withdraw("c")), [clear("w")]);
        feed(&mut adapter, &[step(start), step("turn_start")]);
        feed(&mut adapter, &first[..1]);
        feed(&mut adapter, &cleared("w", &["C", "D"], &[]));
        assert!(adapter.drain_outputs().is_empty(), "{start}");
        let mut adapter = restart(&adapter);
        feed(&mut adapter, &first[1..]);
        // pi's own list is empty by now, so it announces them without another update.
        let is_update = |line: &&Value| line["type"] == "queue_update";
        let unannounced: Vec<Value> = announced
            .iter()
            .filter(|l| !is_update(l))
            .cloned()
            .collect();
        feed(&mut adapter, &unannounced);
        assert_eq!(events(&mut adapter), read(Some(too_late.clone())));
    }

    // An interrupt doesn't wait, but doesn't have them read twice either.
    let mut adapter = with_three_steers();
    feed(&mut adapter, &[step("turn_end"), step("turn_start")]);
    feed(&mut adapter, &first[..1]);
    assert_eq!(
        send(&mut adapter, "stop", CommandBody::Interrupt),
        [clear("stead-2"), abort("stop")]
    );
    feed(&mut adapter, &cleared("stead-2", &["C", "D"], &[]));
    feed(&mut adapter, &first[1..]);
    let is_update = |line: &&Value| line["type"] == "queue_update";
    let unannounced: Vec<Value> = announced
        .iter()
        .filter(|l| !is_update(l))
        .cloned()
        .collect();
    feed(&mut adapter, &unannounced);
    assert_eq!(events(&mut adapter), read(None));
    feed(&mut adapter, &[settled(true)]);
    assert!(records(&mut adapter).is_empty());
}

/// Without a limit, an extension's command that runs until the end of the Turn would hold back
/// every steer, and the withdrawal itself.
#[test]
fn a_withdrawal_does_not_wait_long_for_an_extensions_command() {
    let mut adapter = with_three_steers();
    send(&mut adapter, "slow", prompt("/my-cmd"));
    assert!(send(&mut adapter, "w1", withdraw("c")).is_empty());
    assert!(send(&mut adapter, "e", steer("E")).is_empty());
    tick(&mut adapter, 10_000);
    let deadline = adapter.next_tick().unwrap();
    adapter.tick(deadline);
    assert_eq!(records(&mut adapter), [clear("w1")]);
    feed(&mut adapter, &cleared("w1", &["B", "C", "D"], &[]));
    let (events, written) = drain(&mut adapter);
    assert_eq!(events, [withdrawal("c", WithdrawalOutcome::Withdrawn)]);
    let expected = [
        (None, prompt_record("b", "B", "steer")),
        (None, prompt_record("d", "D", "steer")),
        (Some("e".to_owned()), prompt_record("e", "E", "steer")),
    ];
    assert_eq!(written, expected);
    // New messages are waited for again.
    assert!(send(&mut adapter, "w2", withdraw("e")).is_empty());
    let lines = [
        queues(&["B"], &[]),
        queues(&["B", "D"], &[]),
        queues(&["B", "D", "E"], &[]),
        disposition("b", "queued"),
        disposition("d", "queued"),
        disposition("e", "queued"),
    ];
    feed(&mut adapter, &lines);
    assert_eq!(records(&mut adapter), [clear("w2")]);
}

/// pi can't give back what it hasn't queued yet, so there is nothing to ask for.
#[test]
fn withdrawing_a_message_pi_does_not_acknowledge_holds_up_no_other() {
    let mut adapter = in_turn();
    send(&mut adapter, "slow", steer("slow"));
    assert!(send(&mut adapter, "w", withdraw("slow")).is_empty());
    assert!(send(&mut adapter, "b", steer("B")).is_empty());
    tick(&mut adapter, 10_000);
    let deadline = adapter.next_tick().unwrap();
    adapter.tick(deadline);
    assert_eq!(records(&mut adapter), [prompt_record("b", "B", "steer")]);
    // Once it is there, it can still be withdrawn.
    let lines = [
        queues(&["B"], &[]),
        disposition("b", "queued"),
        queues(&["B", "slow"], &[]),
        disposition("slow", "queued"),
    ];
    feed(&mut adapter, &lines);
    assert_eq!(records(&mut adapter), [clear("w")]);
    feed(&mut adapter, &cleared("w", &["B", "slow"], &[]));
    let (events, _) = drain(&mut adapter);
    assert_eq!(events, [withdrawal("slow", WithdrawalOutcome::Withdrawn)]);
}

/// pi stops after a failed response without taking a message, however long it then waits to try
/// again.
#[test]
fn a_withdrawal_does_not_wait_for_a_retry() {
    let mut adapter = with_three_steers();
    feed(&mut adapter, &[step("turn_end")]);
    assert!(send(&mut adapter, "w", withdraw("b")).is_empty());
    feed(&mut adapter, &[step("agent_end"), step("auto_retry_start")]);
    assert_eq!(records(&mut adapter), [clear("w")]);
}

#[test]
fn a_retry_is_a_notice_in_the_turn() {
    let retry = |attempt: u32, delay: u64, error: &str| {
        json!({
            "type": "auto_retry_start", "attempt": attempt, "maxAttempts": 3, "delayMs": delay,
            "errorMessage": error,
        })
    };
    let mut adapter = with_three_steers();
    let lines = [
        step("turn_end"),
        step("agent_end"),
        retry(1, 2000, "529: {\"message\":\"Overloaded\"}"),
        retry(2, 90_000, "fetch failed"),
        step("auto_retry_start"),
    ];
    feed(&mut adapter, &lines);
    let notices = [
        "The model is overloaded · retrying in 2s",
        "fetch failed · retrying in 1m 30s (attempt 2 of 3)",
        "The model failed · retrying",
    ];
    let notices = notices.map(|text| notice(NoticeLevel::Warning, text));
    assert_eq!(events(&mut adapter), notices);
}

/// The request reaches pi when it has taken the first message, but hasn't said so.
#[test]
fn messages_given_back_between_two_steps_are_sent_again_once_it_is_known_which_was_read() {
    let mut adapter = with_three_steers();
    assert_eq!(send(&mut adapter, "w1", withdraw("b")), [clear("w1")]);
    feed(&mut adapter, &[step("turn_end")]);
    feed(&mut adapter, &cleared("w1", &["B", "C", "D"], &[]));
    assert!(send(&mut adapter, "w2", withdraw("c")).is_empty());
    assert!(send(&mut adapter, "e", steer("E")).is_empty());
    let mut adapter = restart(&adapter);
    // pi can add a note about an image it made smaller.
    let read = "B\n\n[Image resized]";
    let lines = [
        step("turn_start"),
        user_start(read, 5),
        user_end(read, 5),
        entry("e5", "user", 5),
    ];
    feed(&mut adapter, &lines);
    assert_eq!(
        events(&mut adapter),
        [
            withdrawal("b", WithdrawalOutcome::AlreadyRead),
            at("e5", echo(Some("b"), read)),
        ]
    );
    feed(&mut adapter, &[assistant_start(6)]);
    let (events, written) = drain(&mut adapter);
    assert_eq!(events, [withdrawal("c", WithdrawalOutcome::Withdrawn)]);
    let expected = [
        (None, prompt_record("d", "D", "steer")),
        (Some("e".to_owned()), prompt_record("e", "E", "steer")),
    ];
    assert_eq!(written, expected);
}

#[test]
fn a_message_pi_was_never_sent_is_withdrawn_at_once() {
    let mut adapter = started();
    let compact = CommandBody::Compact { instructions: None };
    send(&mut adapter, "compact", compact);
    assert!(send(&mut adapter, "cmd-1", prompt("go")).is_empty());
    adapter.handle_command(Command::new(CommandId::new("w"), withdraw("cmd-1")));
    let withdrawn = withdrawal("cmd-1", WithdrawalOutcome::Withdrawn);
    assert_eq!(events(&mut adapter), [withdrawn]);
    feed(&mut adapter, &[response("compact", json!({}))]);
    assert!(adapter.drain_outputs().is_empty());
}

#[test]
fn several_withdrawals_share_one_answer() {
    let mut adapter = with_three_steers();
    assert_eq!(send(&mut adapter, "w1", withdraw("b")), [clear("w1")]);
    assert!(send(&mut adapter, "w2", withdraw("d")).is_empty());
    feed(&mut adapter, &cleared("w1", &["B", "C", "D"], &[]));
    let (events, written) = drain(&mut adapter);
    assert_eq!(
        events,
        [
            withdrawal("b", WithdrawalOutcome::Withdrawn),
            withdrawal("d", WithdrawalOutcome::Withdrawn),
        ]
    );
    assert_eq!(written, [(None, prompt_record("c", "C", "steer"))]);
}

#[test]
fn follow_ups_images_and_an_extensions_messages_come_back_too() {
    let mut adapter = in_turn();
    let image = json!({"type": "image", "data": "aGk=", "mimeType": "image/png"});
    let look = CommandBody::Steer {
        content: vec![
            ContentBlock::text("look"),
            ContentBlock::attachment(Attachment::native(image.clone())),
        ],
    };
    send(&mut adapter, "look", look);
    send(&mut adapter, "stop", steer("stop"));
    send(&mut adapter, "later", prompt("later"));
    let lines = [
        queues(&["look"], &[]),
        queues(&["look", "from an extension"], &[]),
        queues(&["look", "from an extension", "stop"], &[]),
        queues(&["look", "from an extension", "stop"], &["later"]),
        disposition("look", "queued"),
        disposition("stop", "queued"),
        disposition("later", "queued"),
    ];
    feed(&mut adapter, &lines);
    send(&mut adapter, "w", withdraw("stop"));
    feed(
        &mut adapter,
        &cleared("w", &["look", "from an extension", "stop"], &["later"]),
    );
    let mut looked = prompt_record("look", "look", "steer");
    looked["images"] = json!([image]);
    assert_eq!(
        records(&mut adapter),
        [
            looked,
            prompt_record("stead-2", "from an extension", "steer"),
            prompt_record("later", "later", "followUp"),
        ]
    );
    // The extension's message is still nobody's command.
    let lines = [
        queues(&["look"], &[]),
        queues(&["look", "from an extension"], &[]),
        queues(&["look", "from an extension"], &["later"]),
        disposition("look", "queued"),
        disposition("stead-2", "queued"),
        disposition("later", "queued"),
        queues(&["from an extension"], &["later"]),
        user_end("look", 5),
        entry("e5", "user", 5),
        queues(&[], &["later"]),
        user_end("from an extension", 6),
        entry("e6", "user", 6),
    ];
    feed(&mut adapter, &lines);
    assert_eq!(
        events(&mut adapter),
        [
            at("e5", echo(Some("look"), "look")),
            at("e6", echo(None, "from an extension")),
        ]
    );
}

#[test]
fn messages_given_back_as_the_turn_ends_start_the_next_one() {
    let mut adapter = with_three_steers();
    send(&mut adapter, "w", withdraw("c"));
    feed(&mut adapter, &cleared("w", &["B", "C", "D"], &[]));
    let _ = adapter.drain_outputs();
    let lines = [
        assistant_end(2, "stop", json!([])),
        settled(false),
        disposition("b", "started"),
        agent_start(),
        queues(&["D"], &[]),
        disposition("d", "queued"),
        user_end("B", 5),
    ];
    feed(&mut adapter, &lines);
    let (events, written) = drain(&mut adapter);
    assert_eq!(
        events.last(),
        Some(&event(EventKind::TurnStarted {
            cause: TurnCause::Message
        }))
    );
    assert!(written.is_empty(), "{written:?}");
}

#[test]
fn a_steer_held_back_by_a_withdrawal_does_not_wait_for_the_end_of_the_turn() {
    let mut adapter = with_three_steers();
    let compact = CommandBody::Compact { instructions: None };
    send(&mut adapter, "compact", compact);
    send(&mut adapter, "w", withdraw("c"));
    send(&mut adapter, "e", steer("E"));
    feed(&mut adapter, &cleared("w", &["B", "C", "D"], &[]));
    let sent: Vec<Value> = records(&mut adapter);
    assert_eq!(sent[2..], [prompt_record("e", "E", "steer")]);
}

#[test]
fn a_withdrawal_pi_can_not_carry_out_is_reported_and_asked_for_only_once() {
    let mut adapter = with_three_steers();
    send(&mut adapter, "w", withdraw("b"));
    feed(&mut adapter, &[refusal("w", "Unknown command")]);
    let text = "pi couldn't return the messages it hasn't taken: Unknown command";
    assert_eq!(events(&mut adapter), [notice(NoticeLevel::Error, text)]);
    // Steering goes on, and the message is read like any other.
    assert_eq!(send(&mut adapter, "e", steer("E")).len(), 1);
    feed(&mut adapter, &[queues(&["C", "D"], &[])]);
    let too_late = withdrawal("b", WithdrawalOutcome::AlreadyRead);
    assert_eq!(events(&mut adapter), [too_late]);
}

#[test]
fn a_withdrawal_still_open_when_the_output_ends_succeeded() {
    let mut adapter = with_three_steers();
    send(&mut adapter, "w", withdraw("c"));
    adapter.finish_output(OutputStream::Stdout);
    let (events, _) = drain(&mut adapter);
    assert!(events.contains(&withdrawal("c", WithdrawalOutcome::Withdrawn)));
}

/// A pi process outlives an upgrade of Steady, so the state that the older one saved has to load.
#[test]
fn a_state_saved_before_withdrawals_existed_still_loads() {
    let adapter = with_three_steers();
    let mut blob = adapter.save_state().unwrap();
    let fields = blob.payload.as_object_mut().unwrap();
    for field in [
        "withdrawals",
        "returned",
        "is_taking",
        "interrupted",
        "due_abort",
        "answer_deadline",
    ] {
        assert!(fields.remove(field).is_some(), "{field}");
    }
    for prompt in fields["prompts"].as_array_mut().unwrap() {
        let prompt = prompt.as_object_mut().unwrap();
        assert!(prompt.remove("from_extension").is_some());
        assert!(prompt.remove("queued_as").is_some());
        assert!(prompt.remove("is_overdue").is_some());
    }
    let mut adapter = PiAdapter::restore_state(&blob).unwrap();
    assert_eq!(send(&mut adapter, "w", withdraw("c")), [clear("w")]);
    feed(&mut adapter, &cleared("w", &["B", "C", "D"], &[]));
    assert_eq!(records(&mut adapter).len(), 2);
}

// --- Sessions -----------------------------------------------------------------------------

#[test]
fn a_compaction_waits_for_the_turn_and_holds_back_what_comes_after_it() {
    let mut adapter = in_turn();
    let compact = CommandBody::Compact {
        instructions: Some("the API".to_owned()),
    };
    assert!(send(&mut adapter, "compact", compact).is_empty());
    assert!(send(&mut adapter, "cmd-2", prompt("next")).is_empty());
    // A steer is for the Turn that is running.
    assert_eq!(send(&mut adapter, "steer", steer("hey")).len(), 1);
    let lines = [
        queues(&["hey"], &[]),
        disposition("steer", "queued"),
        queues(&[], &[]),
        user_end("hey", 2),
        assistant_end(3, "stop", json!([])),
        settled(false),
    ];
    feed(&mut adapter, &lines);
    let (_, records) = drain(&mut adapter);
    let compact = json!({"id": "compact", "type": "compact", "customInstructions": "the API"});
    assert_eq!(records, [(Some("compact".to_owned()), compact)]);

    feed(&mut adapter, &[refusal("compact", "too small")]);
    let (events, records) = drain(&mut adapter);
    let text = "pi couldn't compact the context: too small";
    assert_eq!(events, [notice(NoticeLevel::Error, text)]);
    let next = prompt_record("cmd-2", "next", "followUp");
    assert_eq!(records, [(Some("cmd-2".to_owned()), next)]);
}

#[test]
fn a_fresh_session_switches_to_pis_new_one() {
    let mut adapter = started();
    assert_eq!(
        send(&mut adapter, "fresh", CommandBody::FreshSession),
        [json!({"id": "fresh", "type": "new_session"})]
    );
    // pi would still give it to the old session.
    assert!(send(&mut adapter, "cmd-1", prompt("hi")).is_empty());
    let lines = [
        session_report("new-id", "1.10.0"),
        response("fresh", json!({"cancelled": false})),
    ];
    feed(&mut adapter, &lines);
    let (events, records) = drain(&mut adapter);
    let switched = |from: &str, to: &str, cause| {
        event(EventKind::SessionSwitched {
            from: NativeSessionId::new(from),
            to: NativeSessionId::new(to),
            cause,
        })
    };
    assert_eq!(
        events,
        [switched(SESSION, "new-id", SwitchCause::FreshSession)]
    );
    assert_eq!(records.len(), 1);

    // An extension's command can switch too.
    feed(&mut adapter, &[session_report("third", "1.10.0")]);
    let (events, _) = drain(&mut adapter);
    assert_eq!(events, [switched("new-id", "third", SwitchCause::Harness)]);
}

#[test]
fn a_fresh_session_that_an_extension_cancels_gets_a_notice() {
    let mut adapter = started();
    send(&mut adapter, "fresh", CommandBody::FreshSession);
    feed(
        &mut adapter,
        &[response("fresh", json!({"cancelled": true}))],
    );
    let text = "pi couldn't start a new session: an extension cancelled it";
    assert_eq!(events(&mut adapter), [notice(NoticeLevel::Error, text)]);
}

#[test]
fn a_rename_reaches_pi_and_its_new_title_comes_back() {
    let mut adapter = started();
    let title = "A title".to_owned();
    assert_eq!(
        send(
            &mut adapter,
            "rename",
            CommandBody::Rename {
                title: title.clone()
            }
        ),
        [json!({"id": "rename", "type": "set_session_name", "name": "A title"})]
    );
    let lines = [
        json!({"type": "session_info_changed", "name": "A title"}),
        response("rename", Value::Null),
        json!({"type": "session_info_changed"}),
    ];
    feed(&mut adapter, &lines);
    assert_eq!(
        events(&mut adapter),
        [event(EventKind::TitleChanged { title })]
    );
}

fn rewind_error(error: &str) -> Value {
    json!({
        "type": "extension_error",
        "extensionPath": "command:stead-rewind",
        "event": "command",
        "error": error,
    })
}

#[test]
fn a_rewind_runs_the_extensions_command() {
    let mut adapter = started();
    let rewind = CommandBody::RewindTo {
        anchor: Anchor::pi_entry_id("e5"),
    };
    assert_eq!(
        send(&mut adapter, "rewind", rewind.clone()),
        [json!({"id": "rewind", "type": "prompt", "message": "/stead-rewind e5"})]
    );
    assert!(send(&mut adapter, "cmd-1", prompt("hi")).is_empty());
    feed(&mut adapter, &[disposition("rewind", "handled")]);
    let (none, records) = drain(&mut adapter);
    assert!(none.is_empty(), "a Rewind is no Turn: {none:?}");
    assert_eq!(records.len(), 1);

    let mut adapter = started();
    send(&mut adapter, "rewind", rewind);
    let lines = [rewind_error("no entry"), disposition("rewind", "handled")];
    feed(&mut adapter, &lines);
    let text = "pi couldn't rewind the session: no entry";
    assert_eq!(events(&mut adapter), [notice(NoticeLevel::Error, text)]);
}

fn forked(at: Option<&str>) -> PiAdapter {
    PiAdapter::new(HeadlessSession::Fork {
        parent_session_id: NativeSessionId::new("parent"),
        at: at.map(Anchor::pi_entry_id),
        session_id: Some(NativeSessionId::new(SESSION)),
    })
}

#[test]
fn a_fork_at_an_item_is_cut_there_before_anything_else() {
    let mut adapter = forked(Some("e5"));
    let _ = adapter.drain_outputs();
    assert!(send(&mut adapter, "cmd-1", prompt("hi")).is_empty());
    let start = [session_report(SESSION, "1.10.0"), state(&json!({}))];
    feed(&mut adapter, &start);
    let (events, records) = drain(&mut adapter);
    let switched = event(EventKind::SessionSwitched {
        from: NativeSessionId::new("parent"),
        to: NativeSessionId::new(SESSION),
        cause: SwitchCause::Fork,
    });
    assert_eq!(events.last(), Some(&switched));
    let cut = json!({"id": "stead-2", "type": "prompt", "message": "/stead-rewind e5"});
    assert_eq!(records, [(None, cut)]);
    feed(&mut adapter, &[disposition("stead-2", "handled")]);
    let (none, records) = drain(&mut adapter);
    assert!(none.is_empty());
    let first = prompt_record("cmd-1", "hi", "followUp");
    assert_eq!(records, [(Some("cmd-1".to_owned()), first)]);
}

#[test]
fn a_whole_fork_takes_its_first_prompt_at_once() {
    let mut adapter = forked(None);
    let _ = adapter.drain_outputs();
    assert_eq!(send(&mut adapter, "cmd-1", prompt("hi")).len(), 1);
}

#[test]
fn a_fork_that_cannot_be_cut_ends_without_taking_a_prompt() {
    let mut adapter = forked(Some("e5"));
    assert!(!adapter.exit_requested());
    adapter.handle_command(Command::new(CommandId::new("cmd-1"), prompt("hi")));
    feed(&mut adapter, &[state(&json!({}))]);
    let _ = adapter.drain_outputs();
    assert!(!adapter.exit_requested());
    let lines = [rewind_error("no entry"), disposition("stead-2", "handled")];
    feed(&mut adapter, &lines);
    let outputs = adapter.drain_outputs();
    assert!(
        matches!(
            &outputs[..],
            [AdapterOutput::Event { event }, AdapterOutput::RequestExit(exit)]
                if matches!(event.kind, EventKind::Notice { level: NoticeLevel::Error, .. })
                    && exit.reason.contains("no entry")
        ),
        "{outputs:?}"
    );
    assert!(adapter.exit_requested());
    assert!(restart(&adapter).exit_requested());
}

// --- Dialogs ------------------------------------------------------------------------------

fn dialog(id: &str, method: &str, fields: &Value) -> Value {
    let mut dialog = json!({"type": "extension_ui_request", "id": id, "method": method});
    for (key, value) in fields.as_object().unwrap() {
        dialog[key] = value.clone();
    }
    dialog
}

fn restart(adapter: &PiAdapter) -> PiAdapter {
    let bytes = adapter.save_state().unwrap().to_bytes().unwrap();
    PiAdapter::restore_state(&StateBlob::from_bytes(&bytes).unwrap()).unwrap()
}

fn withdrawn(id: &str) -> Event {
    event(EventKind::RequestWithdrawn {
        request_id: RequestId::new(id),
    })
}

fn answer(id: &str, selected: Option<&str>, text: Option<&str>) -> CommandBody {
    CommandBody::AnswerQuestion {
        request_id: RequestId::new(id),
        answers: vec![QuestionAnswer {
            question_id: QuestionId::new("answer"),
            selected: selected.map(OptionId::new).into_iter().collect(),
            text: text.map(str::to_owned),
        }],
    }
}

/// Every dialog pi has, with an answer, what the user is asked and what pi is told.
#[test]
fn a_dialog_can_be_asked_again_and_answered_after_a_restart() {
    let cases = [
        (
            dialog(
                "d1",
                "select",
                &json!({"title": "Color?", "options": ["red", "blue"]}),
            ),
            answer("d1", Some("1"), None),
            json!({"text": "Color?", "options": ["red", "blue"], "free_text": false}),
            json!({"value": "blue"}),
        ),
        (
            dialog(
                "d1",
                "confirm",
                &json!({"title": "Sure?", "message": "It is gone then."}),
            ),
            answer("d1", Some("no"), None),
            json!({"text": "Sure?\n\nIt is gone then.", "options": ["Yes", "No"], "free_text": false}),
            json!({"confirmed": false}),
        ),
        (
            dialog("d1", "input", &json!({"title": "Name?"})),
            answer("d1", None, Some("Bob")),
            json!({"text": "Name?", "options": [], "free_text": true}),
            json!({"value": "Bob"}),
        ),
        (
            dialog("d1", "editor", &json!({"title": "Edit", "prefill": "a\nb"})),
            answer("d1", None, Some("a\nc")),
            json!({
                "text": "Edit",
                "options": [],
                "free_text": true,
                "default": {"type": "text", "text": "a\nb"},
            }),
            json!({"value": "a\nc"}),
        ),
        (
            dialog("d1", "input", &json!({"title": "Name?"})),
            CommandBody::DismissQuestion {
                request_id: RequestId::new("d1"),
            },
            json!({"text": "Name?", "options": [], "free_text": true}),
            json!({"cancelled": true}),
        ),
    ];
    for (dialog, answer, shown, told) in cases {
        let mut adapter = in_turn();
        feed(&mut adapter, &[dialog]);
        let asked = events(&mut adapter);
        let [
            Event {
                kind:
                    EventKind::QuestionAsked {
                        request_id,
                        questions,
                        ..
                    },
                ..
            },
        ] = &asked[..]
        else {
            panic!("unexpected {asked:?}");
        };
        assert_eq!(request_id.as_str(), "d1");
        let options: Vec<&str> = questions[0]
            .options
            .iter()
            .map(|option| option.label.as_str())
            .collect();
        let question = &questions[0];
        let mut seen =
            json!({"text": question.text, "options": options, "free_text": question.free_text});
        if let Some(default) = &question.default {
            seen["default"] = json!(default);
        }
        assert_eq!(seen, shown);

        let mut adapter = restart(&adapter);
        assert_eq!(adapter.open_requests(), asked);
        let mut expected = json!({"type": "extension_ui_response", "id": "d1"});
        for (key, value) in told.as_object().unwrap() {
            expected[key] = value.clone();
        }
        assert_eq!(send(&mut adapter, "cmd-2", answer), [expected]);
        assert!(adapter.open_requests().is_empty());
    }
}

#[test]
fn an_answer_that_fits_no_open_dialog_is_not_sent() {
    let mut adapter = in_turn();
    let select = json!({"title": "Color?", "options": ["red"]});
    feed(&mut adapter, &[dialog("d1", "select", &select)]);
    let _ = adapter.drain_outputs();
    for body in [
        answer("d1", Some("7"), None),
        answer("gone", Some("0"), None),
    ] {
        adapter.handle_command(Command::new(CommandId::new("cmd-2"), body));
        let events = events(&mut adapter);
        assert!(matches!(
            events[..],
            [Event {
                kind: EventKind::Notice { .. },
                ..
            }]
        ));
    }
    assert_eq!(adapter.open_requests().len(), 1);
}

#[test]
fn a_select_without_options_can_only_be_dismissed() {
    let mut adapter = in_turn();
    let select = json!({"title": "Color?", "options": []});
    feed(&mut adapter, &[dialog("d1", "select", &select)]);
    let _ = adapter.drain_outputs();
    let request_id = RequestId::new("d1");
    for (text, error) in [
        (
            Some("red"),
            AnswerError::FreeTextNotAllowed {
                question_id: QuestionId::new("answer"),
            },
        ),
        (
            None,
            AnswerError::Required {
                question_id: QuestionId::new("answer"),
            },
        ),
    ] {
        let CommandBody::AnswerQuestion { answers, .. } = answer("d1", None, text) else {
            unreachable!()
        };
        assert_eq!(adapter.check_answers(&request_id, &answers), Err(error));
        let answer = Command::new(CommandId::new("cmd-2"), answer("d1", None, text));
        adapter.handle_command(answer);
        let events = events(&mut adapter);
        assert!(matches!(
            events[..],
            [Event {
                kind: EventKind::Notice { .. },
                ..
            }]
        ));
    }
    let dismiss = CommandBody::DismissQuestion { request_id };
    assert_eq!(send(&mut adapter, "cmd-3", dismiss).len(), 1);
}

#[test]
fn an_interrupt_cancels_the_dialogs_that_would_keep_pi_from_stopping() {
    let mut adapter = in_turn();
    let name = json!({"title": "Name?"});
    feed(&mut adapter, &[dialog("d1", "input", &name)]);
    let _ = adapter.drain_outputs();
    let interrupt = Command::interrupt(CommandId::new("stop"));
    adapter.handle_command(interrupt);
    let (events, records) = drain(&mut adapter);
    let cancelled =
        |id: &str| json!({"type": "extension_ui_response", "id": id, "cancelled": true});
    assert_eq!(events, [withdrawn("d1")]);
    let stop = || Some("stop".to_owned());
    assert_eq!(
        records,
        [
            (stop(), cancelled("d1")),
            (stop(), json!({"id": "stop", "type": "abort"})),
        ]
    );
    // The tool goes on to its next question.
    feed(&mut adapter, &[dialog("d2", "input", &name)]);
    let (events, records) = drain(&mut adapter);
    assert!(events.is_empty());
    assert_eq!(records, [(None, cancelled("d2"))]);
}

#[test]
fn a_dialog_is_withdrawn_once_pi_stops_waiting() {
    let mut adapter = in_turn();
    let timed = json!({"title": "Sure?", "timeout": 5000});
    feed(&mut adapter, &[dialog("d1", "confirm", &timed)]);
    let _ = adapter.drain_outputs();
    let now = ClockTick::from_unix_millis(1_000_000);
    assert!(adapter.next_tick().is_some_and(|tick| tick <= now));
    adapter.tick(now);
    let mut adapter = restart(&adapter);
    let deadline = ClockTick::from_unix_millis(1_005_000);
    assert_eq!(adapter.next_tick(), Some(deadline));
    adapter.tick(ClockTick::from_unix_millis(1_004_999));
    assert!(events(&mut adapter).is_empty());
    adapter.tick(deadline);
    assert_eq!(events(&mut adapter), [withdrawn("d1")]);
    assert_eq!(adapter.next_tick(), None);
}

// --- The question tool --------------------------------------------------------------------

/// The dialog in which the Stead pi extension asks the questions of the tool call `call`.
fn questions_dialog(id: &str) -> Value {
    let asked = json!({"call_id": "call", "questions": asked_questions()});
    let fields = json!({"title": "stead:questions", "placeholder": asked.to_string()});
    dialog(id, "input", &fields)
}

fn asked_questions() -> Value {
    json!([
        {
            "id": "1",
            "header": "Color",
            "text": "Which color?",
            "options": [
                {"id": "1", "label": "Red", "description": "Stands out", "preview": "`#f00`"},
                {"id": "2", "label": "Blue", "description": "Fits the logo"},
            ],
            "multi_select": false,
            "free_text": true,
            "required": false,
        },
        {
            "id": "2",
            "header": "Sizes",
            "text": "Which sizes?",
            "options": [
                {"id": "1", "label": "Small", "description": "16 px"},
                {"id": "2", "label": "Large", "description": "64 px"},
            ],
            "multi_select": true,
            "free_text": true,
            "required": false,
        },
    ])
}

/// An adapter whose agent waits for the answers to two questions.
fn asked() -> PiAdapter {
    let mut adapter = in_turn();
    let args = json!({"questions": []});
    let start = json!({"type": "tool_execution_start", "toolCallId": "call",
        "toolName": "ask_user_question", "args": args});
    feed(&mut adapter, &[start]);
    let _ = adapter.drain_outputs();
    feed(&mut adapter, &[questions_dialog("q1")]);
    adapter
}

/// What the extension is told about the questions.
fn reply(id: &str, reply: &Value) -> Value {
    let mut reply = reply.clone();
    reply.sort_all_objects();
    json!({"type": "extension_ui_response", "id": id, "value": reply.to_string()})
}

#[test]
fn a_call_of_the_question_tool_is_one_request_that_survives_a_restart() {
    let mut adapter = asked();
    let asked = events(&mut adapter);
    let request_id = RequestId::new("q1");
    let expected = event(EventKind::QuestionAsked {
        request_id: request_id.clone(),
        call_id: Some(ToolCallId::new("call")),
        questions: serde_json::from_value(asked_questions()).unwrap(),
        blocking: true,
    });
    assert_eq!(asked, [expected]);
    assert_eq!(adapter.next_tick(), None, "it has no timeout");

    let mut adapter = restart(&adapter);
    assert_eq!(adapter.open_requests(), asked);
    let answers = json!([
        {"question_id": "1", "selected": ["2"]},
        {"question_id": "2", "selected": ["1", "2"], "text": "and 128 px"},
    ]);
    let body = CommandBody::AnswerQuestion {
        request_id,
        answers: serde_json::from_value(answers.clone()).unwrap(),
    };
    let told = reply("q1", &json!({"type": "answered", "answers": answers}));
    assert_eq!(send(&mut adapter, "cmd-2", body), [told]);
    assert!(adapter.open_requests().is_empty());
}

#[test]
fn the_user_can_skip_a_question_of_the_question_tool_but_not_leave_it_out() {
    let mut adapter = asked();
    let _ = adapter.drain_outputs();
    let request_id = RequestId::new("q1");
    let answer = |answers: &Value| CommandBody::AnswerQuestion {
        request_id: request_id.clone(),
        answers: serde_json::from_value(answers.clone()).unwrap(),
    };
    let incomplete = answer(&json!([{"question_id": "1", "selected": ["2"]}]));
    adapter.handle_command(Command::new(CommandId::new("cmd-2"), incomplete));
    let (refused, records) = drain(&mut adapter);
    assert!(matches!(
        refused[..],
        [Event {
            kind: EventKind::Notice { .. },
            ..
        }]
    ));
    assert_eq!(records, []);
    assert_eq!(adapter.open_requests().len(), 1);

    let skipped = json!([{"question_id": "1", "selected": ["2"]}, {"question_id": "2"}]);
    let told = reply("q1", &json!({"type": "answered", "answers": skipped}));
    assert_eq!(send(&mut adapter, "cmd-3", answer(&skipped)), [told]);
}

#[test]
fn dismissing_the_question_tool_is_told_apart_from_stopping_it() {
    let mut adapter = asked();
    let _ = adapter.drain_outputs();
    let request_id = RequestId::new("q1");
    let dismiss = CommandBody::DismissQuestion { request_id };
    let told = reply("q1", &json!({"type": "dismissed"}));
    assert_eq!(send(&mut adapter, "cmd-2", dismiss), [told]);

    let mut adapter = asked();
    let _ = adapter.drain_outputs();
    adapter.handle_command(Command::interrupt(CommandId::new("stop")));
    let (events, records) = drain(&mut adapter);
    assert_eq!(events, [withdrawn("q1")]);
    let cancelled = json!({"type": "extension_ui_response", "id": "q1", "cancelled": true});
    let records: Vec<Value> = records.into_iter().map(|(_, record)| record).collect();
    assert_eq!(records, [cancelled, abort("stop")]);
}

/// An extension can abort the agent without Stead, which ends the call.
#[test]
fn a_question_is_withdrawn_when_its_tool_call_ends_without_an_answer() {
    let mut adapter = asked();
    let _ = adapter.drain_outputs();
    let end = |id: &str| {
        json!({"type": "tool_execution_end", "toolCallId": id, "result": {"content": []},
            "isError": true})
    };
    feed(&mut adapter, &[end("another")]);
    assert_eq!(adapter.open_requests().len(), 1);
    let _ = adapter.drain_outputs();
    feed(&mut adapter, &[end("call")]);
    assert_eq!(events(&mut adapter)[0], withdrawn("q1"));
    assert!(adapter.open_requests().is_empty());
}

// --- Everything else ----------------------------------------------------------------------

#[test]
fn what_extensions_say_and_get_wrong_become_notices() {
    let mut adapter = started();
    let error = json!({
        "type": "extension_error", "extensionPath": "/x.ts", "event": "tool_call", "error": "oops",
    });
    let lines = [
        dialog("1", "notify", &json!({"message": "hi"})),
        dialog(
            "2",
            "notify",
            &json!({"message": "careful", "notifyType": "warning"}),
        ),
        error,
        json!({"type": "compaction_end", "reason": "threshold", "errorMessage": "too long"}),
        dialog("3", "setTitle", &json!({"title": "pi"})),
        dialog("4", "setStatus", &json!({"statusKey": "other"})),
        dialog("5", "setWidget", &json!({"widgetKey": "w"})),
        dialog("6", "set_editor_text", &json!({"text": "t"})),
    ];
    feed(&mut adapter, &lines);
    assert_eq!(
        events(&mut adapter),
        [
            notice(NoticeLevel::Info, "hi"),
            notice(NoticeLevel::Warning, "careful"),
            notice(NoticeLevel::Warning, "A pi extension failed (/x.ts): oops"),
            notice(NoticeLevel::Warning, "too long"),
        ]
    );
}

#[test]
fn unknown_and_changed_records_are_unrecognized() {
    let mut adapter = started();
    let cases = [
        (json!({"type": "new_thing", "x": 1}), "new_thing"),
        (
            json!({"type": "message_end", "message": {"role": "oracle"}}),
            "message_end/oracle",
        ),
        (
            json!({"type": "tool_execution_start"}),
            "tool_execution_start",
        ),
        (
            dialog("1", "hologram", &json!({})),
            "extension_ui_request/hologram",
        ),
        (
            update(json!({"type": "smell_delta"})),
            "message_update/smell_delta",
        ),
        (response("nobody", json!({})), "response/x"),
        (report(&json!({"type": "future"})), "stead_report"),
    ];
    for (raw, wire_type) in cases {
        feed(&mut adapter, std::slice::from_ref(&raw));
        let wire_type = Some(wire_type.to_owned());
        assert_eq!(
            events(&mut adapter),
            [event(EventKind::Unrecognized { wire_type, raw })]
        );
    }
    adapter.feed_output(OutputStream::Stdout, b"Warning: not JSON\n\n");
    let raw = json!("Warning: not JSON");
    assert_eq!(
        events(&mut adapter),
        [event(EventKind::Unrecognized {
            wire_type: None,
            raw
        })]
    );
    adapter.feed_output(OutputStream::Stderr, b"diagnostics\n");
    assert!(events(&mut adapter).is_empty());
}

#[test]
fn a_command_pi_has_no_answer_to_gets_a_notice() {
    let mut adapter = started();
    let body = CommandBody::SetPlanMode { enabled: true };
    adapter.handle_command(Command::new(CommandId::new("cmd-1"), body));
    assert_eq!(
        events(&mut adapter),
        [notice(NoticeLevel::Warning, "Stead can't do that with pi.")]
    );
}

#[test]
fn the_end_of_the_output_settles_everything_open() {
    let mut adapter = in_turn();
    let start = json!({
        "type": "tool_execution_start", "toolCallId": "a", "toolName": "ask", "args": {},
    });
    let delta = update(json!({"type": "text_delta", "contentIndex": 0, "delta": "Hi"}));
    let lines = [
        start,
        dialog("d1", "input", &json!({"title": "Name?"})),
        assistant_start(2),
        delta,
    ];
    feed(&mut adapter, &lines);
    let _ = adapter.drain_outputs();
    adapter.finish_output(OutputStream::Stdout);
    assert_eq!(
        events(&mut adapter),
        [
            event(EventKind::AssistantMessageFinished {
                message_id: MessageId::new("2:0")
            }),
            withdrawn("d1"),
            at(
                "e1",
                EventKind::ToolCallFinished {
                    call_id: ToolCallId::new("a"),
                    status: ToolCallStatus::Failed,
                    result: None,
                    images: Vec::new(),
                }
            ),
            at(
                "e1",
                failed("pi's output ended before the Turn finished").kind
            ),
        ]
    );
}

#[test]
fn only_a_turn_that_pi_started_marks_the_session_saved() {
    let mut adapter = started();
    assert!(!adapter.has_saved_session());
    send(&mut adapter, "cmd-1", prompt("/cmd"));
    feed(&mut adapter, &[disposition("cmd-1", "handled")]);
    assert!(!adapter.has_saved_session());

    let mut adapter = started();
    send(&mut adapter, "cmd-1", prompt("hi"));
    feed(
        &mut adapter,
        &[
            json!({"id": "cmd-1", "type": "response", "command": "prompt", "success": false, "error": "no key"}),
        ],
    );
    assert!(!adapter.has_saved_session());
    let _ = adapter.drain_outputs();

    send(&mut adapter, "cmd-2", prompt("hi"));
    feed(
        &mut adapter,
        &[disposition("cmd-2", "started"), agent_start()],
    );
    assert!(adapter.has_saved_session());
    let _ = adapter.drain_outputs();
    feed(&mut adapter, &[settled(false)]);
    assert!(adapter.has_saved_session());
    let _ = adapter.drain_outputs();

    // Switching to a new session between Turns clears it again.
    let switched = report(&json!({"type": "session", "id": "other", "version": "1.10.0"}));
    feed(&mut adapter, &[switched]);
    assert!(!adapter.has_saved_session());
}

// --- Refused messages ---------------------------------------------------------------------

/// What pi 1.10.0 answers to a prompt while it compacts the context for an extension, or summarizes
/// a branch.
const COMPACTING: &str = "Cannot submit a prompt while compaction is in progress. Wait for \
                          compaction to finish and retry.";

fn compaction(event: &str, reason: &str) -> Value {
    json!({"type": event, "reason": reason})
}

fn refused(id: &str, body: CommandBody) -> Event {
    let command = Command::new(CommandId::new(id), body);
    event(EventKind::MessageRefused { command })
}

/// Steady gets the message back to keep, and gives it to the adapter again under another id.
#[test]
fn a_message_pi_refuses_while_it_compacts_goes_back_and_is_sent_again_after() {
    let mut adapter = started();
    send(&mut adapter, "cmd-1", prompt("go"));
    feed(
        &mut adapter,
        &[
            compaction("compaction_start", "manual"),
            refusal("cmd-1", COMPACTING),
        ],
    );
    // No Turn, which would say that the message is over.
    assert_eq!(events(&mut adapter), [refused("cmd-1", prompt("go"))]);

    assert!(send(&mut adapter, "cmd-2", prompt("go")).is_empty());
    assert_eq!(adapter.held_commands(), [CommandId::new("cmd-2")]);
    feed(&mut adapter, &[compaction("compaction_end", "manual")]);
    assert_eq!(
        records(&mut adapter),
        [prompt_record("cmd-2", "go", "followUp")]
    );
    assert!(adapter.held_commands().is_empty());
}

#[test]
fn a_steer_pi_refuses_goes_back_as_one() {
    let mut adapter = in_turn();
    send(&mut adapter, "cmd-2", steer("wait"));
    feed(
        &mut adapter,
        &[
            settled(true),
            compaction("compaction_start", "manual"),
            refusal("cmd-2", COMPACTING),
        ],
    );
    let events = events(&mut adapter);
    assert_eq!(events.last(), Some(&refused("cmd-2", steer("wait"))));
}

#[test]
fn only_a_compaction_that_pi_refuses_messages_in_holds_them_back() {
    let mut adapter = started();
    feed(&mut adapter, &[compaction("compaction_start", "manual")]);
    assert!(send(&mut adapter, "cmd-1", prompt("go")).is_empty());

    let mut adapter = in_turn();
    let start = compaction("compaction_start", "threshold");
    feed(&mut adapter, &[start]);
    assert_eq!(
        send(&mut adapter, "cmd-2", steer("wait")),
        [prompt_record("cmd-2", "wait", "steer")]
    );
}

/// The wire doesn't show when pi summarizes a branch for an extension, nor when that is over.
#[test]
fn a_message_refused_for_something_the_wire_does_not_show_is_sent_again_after_a_while() {
    let mut adapter = started();
    send(&mut adapter, "cmd-1", prompt("go"));
    feed(&mut adapter, &[refusal("cmd-1", COMPACTING)]);
    assert_eq!(events(&mut adapter), [refused("cmd-1", prompt("go"))]);
    assert!(send(&mut adapter, "cmd-2", prompt("go")).is_empty());

    tick(&mut adapter, 10_000);
    let retry = adapter.next_tick().unwrap().unix_millis();
    assert!(retry > 10_000);
    tick(&mut adapter, retry - 1);
    assert!(records(&mut adapter).is_empty());
    tick(&mut adapter, retry);
    assert_eq!(
        records(&mut adapter),
        [prompt_record("cmd-2", "go", "followUp")]
    );
    assert_eq!(adapter.next_tick(), None);
}

#[test]
fn a_refused_message_that_the_user_took_back_or_interrupted_is_not_sent_again() {
    let mut adapter = started();
    send(&mut adapter, "cmd-1", prompt("go"));
    assert!(send(&mut adapter, "w", withdraw("cmd-1")).is_empty());
    feed(&mut adapter, &[refusal("cmd-1", COMPACTING)]);
    let withdrawn = withdrawal("cmd-1", WithdrawalOutcome::Withdrawn);
    assert_eq!(events(&mut adapter), [withdrawn]);

    // A Stop does both, and may want the message back in its queue.
    let mut adapter = started();
    send(&mut adapter, "cmd-1", prompt("go"));
    send(&mut adapter, "w", withdraw("cmd-1"));
    send(&mut adapter, "stop", CommandBody::Interrupt);
    feed(&mut adapter, &[refusal("cmd-1", COMPACTING)]);
    let withdrawn = withdrawal("cmd-1", WithdrawalOutcome::Withdrawn);
    assert_eq!(events(&mut adapter), [withdrawn]);

    let mut adapter = started();
    send(&mut adapter, "cmd-1", prompt("go"));
    send(&mut adapter, "stop", CommandBody::Interrupt);
    feed(&mut adapter, &[refusal("cmd-1", COMPACTING)]);
    let events = events(&mut adapter);
    assert_eq!(
        events.last(),
        Some(&event(finished(TurnOutcome::Interrupted).kind)),
        "{events:?}"
    );
}

// --- Fast mode ----------------------------------------------------------------------------

fn fast_option() -> ModelOption {
    ModelOption {
        id: "fast".to_owned(),
        name: "Fast mode".to_owned(),
        description: "Faster replies that cost more per token. Turning it on during a Thread also \
                      pays again for the conversation so far. Compaction runs at standard speed."
            .to_owned(),
        category: Some(SPEED_CATEGORY.to_owned()),
        choices: Vec::new(),
    }
}

fn fast_mode_report(available: bool, enabled: bool) -> Value {
    report(&json!({"type": "fast_mode", "available": available, "enabled": enabled}))
}

fn speed_report(speed: &str) -> Value {
    report(&json!({"type": "speed", "speed": speed}))
}

fn assistant_end_for(
    timestamp: i64,
    provider: &str,
    model: &str,
    stop_reason: &str,
    cost_total: f64,
    error_message: Option<&str>,
) -> Value {
    let mut msg = json!({
        "role": "assistant",
        "content": [],
        "provider": provider,
        "model": model,
        "usage": {
            "input": 10, "output": 5, "cacheRead": 100, "cacheWrite": 2,
            "cost": {"total": cost_total},
        },
        "stopReason": stop_reason,
        "timestamp": timestamp,
    });
    if let Some(error) = error_message {
        msg["errorMessage"] = json!(error);
    }
    message("message_end", &msg)
}

#[test]
fn fast_mode_is_declared_as_a_launch_only_speed_option() {
    let adapter = PiAdapter::new(new_session());
    assert!(adapter.launch_settings().model_options);
    assert!(
        !adapter
            .static_capabilities()
            .supports(Capability::SetModelOption)
    );
    assert_eq!(
        adapter.model_options(),
        DeclaredModelOptions::Known(vec![fast_option()])
    );

    let mut on = request(new_session());
    on.model_options
        .insert("fast".to_owned(), ModelOptionValue::Switch(true));
    let on_args = adapter.headless_launch_spec(&on).unwrap().args;
    assert!(
        on_args.iter().any(|arg| arg == "--stead-fast"),
        "{on_args:?}"
    );

    let mut off = request(new_session());
    off.model_options
        .insert("fast".to_owned(), ModelOptionValue::Switch(false));
    let off_args = adapter.headless_launch_spec(&off).unwrap().args;
    assert!(
        !off_args.iter().any(|arg| arg == "--stead-fast"),
        "{off_args:?}"
    );

    for (key, value) in [
        ("other", ModelOptionValue::Switch(true)),
        ("fast", ModelOptionValue::Choice("fast".to_owned())),
    ] {
        let mut bad = request(new_session());
        bad.model_options.insert(key.to_owned(), value);
        assert!(matches!(
            adapter.headless_launch_spec(&bad),
            Err(LaunchError::Unsupported(_))
        ));
    }
}

#[test]
fn fast_mode_reports_after_session_started_and_updates_on_change() {
    // Report arriving before get_state response is emitted after SessionStarted.
    let mut adapter = PiAdapter::new(new_session());
    let _ = adapter.drain_outputs();
    feed(
        &mut adapter,
        &[
            session_report(SESSION, "1.10.0"),
            fast_mode_report(true, true),
            state(&json!({})),
        ],
    );
    let emitted = events(&mut adapter);
    assert_eq!(emitted.len(), 2, "{emitted:?}");
    assert!(matches!(emitted[0].kind, EventKind::SessionStarted { .. }));
    assert_eq!(
        emitted[1],
        event(EventKind::ModelOptionsChanged {
            options: vec![ReportedModelOption {
                option: fast_option(),
                value: ModelOptionValue::Switch(true),
                held_back: None,
            }],
        })
    );

    // Switching to a model without fast mode emits an empty list.
    feed(&mut adapter, &[fast_mode_report(false, true)]);
    assert_eq!(
        events(&mut adapter),
        [event(EventKind::ModelOptionsChanged { options: vec![] })]
    );

    // Repeating an unchanged fast_mode report (including flipping enabled while unavailable)
    // does not emit another ModelOptionsChanged.
    feed(&mut adapter, &[fast_mode_report(false, true)]);
    assert!(events(&mut adapter).is_empty());
    feed(&mut adapter, &[fast_mode_report(false, false)]);
    assert!(events(&mut adapter).is_empty());
    feed(&mut adapter, &[fast_mode_report(false, true)]);
    assert!(events(&mut adapter).is_empty());

    // Switching back to fast mode emits ModelOptionsChanged again.
    feed(&mut adapter, &[fast_mode_report(true, true)]);
    assert_eq!(
        events(&mut adapter),
        [event(EventKind::ModelOptionsChanged {
            options: vec![ReportedModelOption {
                option: fast_option(),
                value: ModelOptionValue::Switch(true),
                held_back: None,
            }],
        })]
    );

    // Repeating fast_mode(true, true) does not emit another ModelOptionsChanged.
    feed(&mut adapter, &[fast_mode_report(true, true)]);
    assert!(events(&mut adapter).is_empty());

    // First report with no fast mode still emits an empty ModelOptionsChanged.
    let mut unavailable = PiAdapter::new(new_session());
    let _ = unavailable.drain_outputs();
    feed(
        &mut unavailable,
        &[
            session_report(SESSION, "1.10.0"),
            fast_mode_report(false, false),
            state(&json!({})),
        ],
    );
    let emitted = events(&mut unavailable);
    assert_eq!(
        emitted.last(),
        Some(&event(EventKind::ModelOptionsChanged { options: vec![] }))
    );
}

#[test]
fn zero_usage_and_usage_less_replies_do_not_change_speed_or_hold_back() {
    let mut adapter = started();
    feed(&mut adapter, &[fast_mode_report(true, true)]);
    let _ = adapter.drain_outputs();
    send(&mut adapter, "cmd-1", prompt("go"));
    let zero_usage = |timestamp: i64, stop_reason: &str, error: Option<&str>| {
        let mut msg = json!({
            "role": "assistant",
            "content": [],
            "provider": "anthropic",
            "model": "claude-opus-5-5",
            "usage": {"input": 0, "output": 0, "cacheRead": 0, "cacheWrite": 0, "cost": {"total": 0.0}},
            "stopReason": stop_reason,
            "timestamp": timestamp,
        });
        if let Some(error) = error {
            msg["errorMessage"] = json!(error);
        }
        message("message_end", &msg)
    };
    let usage_less = message(
        "message_end",
        &json!({
            "role": "assistant",
            "content": [],
            "provider": "anthropic",
            "model": "claude-opus-5-5",
            "stopReason": "toolUse",
            "timestamp": 4,
        }),
    );
    feed(
        &mut adapter,
        &[
            disposition("cmd-1", "started"),
            agent_start(),
            speed_report("standard"),
            zero_usage(2, "error", Some("boom")),
            speed_report("standard"),
            zero_usage(3, "aborted", None),
            speed_report("standard"),
            usage_less,
            speed_report("fast"),
            assistant_end_for(5, "anthropic", "claude-opus-5-5", "stop", 0.25, None),
            settled(false),
        ],
    );
    let emitted = events(&mut adapter);
    assert!(
        !emitted
            .iter()
            .any(|event| matches!(event.kind, EventKind::ModelOptionsChanged { .. })),
        "{emitted:?}"
    );
    let usage = emitted.iter().find_map(|event| match &event.kind {
        EventKind::TurnUsage { cost, speed, .. } => Some((cost.clone(), speed.clone())),
        _ => None,
    });
    assert_eq!(
        usage,
        Some((
            Some(Cost {
                nanos: 500_000_000,
                currency: "USD".to_owned(),
            }),
            Some("fast".to_owned()),
        ))
    );

    // An unknown speed string is rejected as unrecognized rather than forwarded.
    let raw = speed_report("turbo");
    feed(&mut adapter, std::slice::from_ref(&raw));
    assert_eq!(
        events(&mut adapter),
        [event(EventKind::Unrecognized {
            wire_type: Some("stead_report".to_owned()),
            raw,
        })]
    );
}

#[test]
fn mid_stream_aborted_or_errored_fast_reply_keeps_speed_and_doubles_cost_without_clearing_hold() {
    for stop_reason in ["aborted", "error"] {
        let mut adapter = started();
        feed(&mut adapter, &[fast_mode_report(true, true)]);
        let _ = adapter.drain_outputs();
        send(&mut adapter, "cmd-1", prompt("go"));
        feed(
            &mut adapter,
            &[
                disposition("cmd-1", "started"),
                agent_start(),
                speed_report("standard"),
                assistant_end_for(2, "anthropic", "claude-opus-5-5", "toolUse", 0.25, None),
                speed_report("fast"),
                assistant_end_for(
                    3,
                    "anthropic",
                    "claude-opus-5-5",
                    stop_reason,
                    0.25,
                    (stop_reason == "error").then_some("stream dropped"),
                ),
                settled(stop_reason == "aborted"),
            ],
        );
        let emitted = events(&mut adapter);
        // The completed standard reply set held_back; the aborted/errored fast reply must not clear it.
        let held_back: Vec<_> = emitted
            .iter()
            .filter_map(|event| match &event.kind {
                EventKind::ModelOptionsChanged { options } => Some(options.clone()),
                _ => None,
            })
            .collect();
        assert_eq!(
            held_back,
            [vec![ReportedModelOption {
                option: fast_option(),
                value: ModelOptionValue::Switch(false),
                held_back: Some("the reply ran at standard speed".to_owned()),
            }]],
            "{stop_reason}"
        );
        // The billed mid-stream fast reply still doubles its cost and makes TurnUsage mixed.
        let usage = emitted.iter().find_map(|event| match &event.kind {
            EventKind::TurnUsage { cost, speed, .. } => Some((cost.clone(), speed.clone())),
            _ => None,
        });
        assert_eq!(
            usage,
            Some((
                Some(Cost {
                    // 0.25 (standard) + 0.25 * 2 (fast mid-stream) = 0.75
                    nanos: 750_000_000,
                    currency: "USD".to_owned(),
                }),
                Some("mixed".to_owned()),
            )),
            "{stop_reason}"
        );
    }
}

#[test]
fn leaving_and_re_entering_an_eligible_model_clears_stale_held_back() {
    let mut adapter = started();
    feed(&mut adapter, &[fast_mode_report(true, true)]);
    let _ = adapter.drain_outputs();
    send(&mut adapter, "cmd-1", prompt("go"));
    feed(
        &mut adapter,
        &[
            disposition("cmd-1", "started"),
            agent_start(),
            speed_report("standard"),
            assistant_end_for(2, "anthropic", "claude-opus-5-5", "stop", 0.25, None),
            settled(false),
        ],
    );
    let _ = adapter.drain_outputs();

    // Switching to an ineligible model drops fast mode and clears held_back.
    feed(&mut adapter, &[fast_mode_report(false, true)]);
    assert_eq!(
        events(&mut adapter),
        [event(EventKind::ModelOptionsChanged { options: vec![] })]
    );

    // Returning to an eligible model with --stead-fast still on reports Switch(true) unheld,
    // so Steady can replace the process if the Thread no longer has fast chosen.
    feed(&mut adapter, &[fast_mode_report(true, true)]);
    assert_eq!(
        events(&mut adapter),
        [event(EventKind::ModelOptionsChanged {
            options: vec![ReportedModelOption {
                option: fast_option(),
                value: ModelOptionValue::Switch(true),
                held_back: None,
            }],
        })]
    );
}

#[test]
fn turn_usage_tracks_speed_and_doubles_fast_reply_cost_for_both_models() {
    for model in ["claude-fable-5-2", "claude-opus-5-5"] {
        // Pure fast Turn doubles cost and reports speed: "fast".
        let mut adapter = started();
        feed(&mut adapter, &[fast_mode_report(true, true)]);
        let _ = adapter.drain_outputs();
        send(&mut adapter, "cmd-1", prompt("go"));
        feed(
            &mut adapter,
            &[
                disposition("cmd-1", "started"),
                agent_start(),
                speed_report("fast"),
                assistant_end_for(2, "anthropic", model, "stop", 0.25, None),
                settled(false),
            ],
        );
        assert_eq!(
            events(&mut adapter),
            [
                event(EventKind::TurnStarted {
                    cause: TurnCause::Message
                }),
                event(echo(Some("cmd-1"), "go")),
                event(EventKind::TurnUsage {
                    input_tokens: 10,
                    cache_read_tokens: 100,
                    cache_write_tokens: 2,
                    output_tokens: 5,
                    model: format!("anthropic/{model}"),
                    cost: Some(Cost {
                        nanos: 500_000_000,
                        currency: "USD".to_owned(),
                    }),
                    speed: Some("fast".to_owned()),
                }),
                finished(TurnOutcome::Completed),
            ],
            "{model}"
        );

        // Mixed Turn doubles only the fast reply, leaves standard and compaction at 1x,
        // and reports speed: "mixed".
        let mut adapter = started();
        feed(&mut adapter, &[fast_mode_report(true, true)]);
        let _ = adapter.drain_outputs();
        send(&mut adapter, "cmd-1", prompt("go"));
        let compaction = json!({
            "type": "compaction_end",
            "reason": "threshold",
            "result": {"usage": {"input": 10, "output": 5, "cacheRead": 0, "cacheWrite": 0, "cost": {"total": 0.10}}},
        });
        feed(
            &mut adapter,
            &[
                disposition("cmd-1", "started"),
                agent_start(),
                speed_report("fast"),
                assistant_end_for(2, "anthropic", model, "toolUse", 0.25, None),
                compaction,
                speed_report("standard"),
                assistant_end_for(3, "anthropic", model, "stop", 0.25, None),
                settled(false),
            ],
        );
        let emitted = events(&mut adapter);
        let usage = emitted.iter().find_map(|event| match &event.kind {
            EventKind::TurnUsage { cost, speed, .. } => Some((cost.clone(), speed.clone())),
            _ => None,
        });
        assert_eq!(
            usage,
            Some((
                Some(Cost {
                    // 0.25 * 2 (fast) + 0.10 (compaction) + 0.25 (standard) = 0.85
                    nanos: 850_000_000,
                    currency: "USD".to_owned(),
                }),
                Some("mixed".to_owned()),
            )),
            "{model}"
        );
    }
}

#[test]
fn fast_mode_is_held_back_when_a_reply_runs_at_standard_speed_until_one_runs_fast() {
    let mut adapter = started();
    feed(&mut adapter, &[fast_mode_report(true, true)]);
    let _ = adapter.drain_outputs();
    send(&mut adapter, "cmd-1", prompt("go"));
    feed(
        &mut adapter,
        &[
            disposition("cmd-1", "started"),
            agent_start(),
            speed_report("standard"),
            assistant_end_for(2, "anthropic", "claude-opus-5-5", "stop", 0.25, None),
            settled(false),
        ],
    );
    let emitted = events(&mut adapter);
    let held_back = event(EventKind::ModelOptionsChanged {
        options: vec![ReportedModelOption {
            option: fast_option(),
            value: ModelOptionValue::Switch(false),
            held_back: Some("the reply ran at standard speed".to_owned()),
        }],
    });
    assert!(emitted.contains(&held_back), "{emitted:?}");
    let usage = emitted.iter().find_map(|event| match &event.kind {
        EventKind::TurnUsage { cost, speed, .. } => Some((cost.clone(), speed.clone())),
        _ => None,
    });
    assert_eq!(
        usage,
        Some((
            Some(Cost {
                nanos: 250_000_000,
                currency: "USD".to_owned(),
            }),
            Some("standard".to_owned()),
        ))
    );

    // Another standard reply does not repeat ModelOptionsChanged.
    let mut adapter = restart(&adapter);
    send(&mut adapter, "cmd-2", prompt("again"));
    feed(
        &mut adapter,
        &[
            disposition("cmd-2", "started"),
            agent_start(),
            speed_report("standard"),
            assistant_end_for(3, "anthropic", "claude-opus-5-5", "stop", 0.25, None),
            settled(false),
        ],
    );
    let repeated = events(&mut adapter);
    assert!(
        !repeated
            .iter()
            .any(|event| matches!(event.kind, EventKind::ModelOptionsChanged { .. })),
        "{repeated:?}"
    );

    // A fast reply clears held_back.
    send(&mut adapter, "cmd-3", prompt("now"));
    feed(
        &mut adapter,
        &[
            disposition("cmd-3", "started"),
            agent_start(),
            speed_report("fast"),
            assistant_end_for(4, "anthropic", "claude-opus-5-5", "stop", 0.25, None),
            settled(false),
        ],
    );
    let cleared = event(EventKind::ModelOptionsChanged {
        options: vec![ReportedModelOption {
            option: fast_option(),
            value: ModelOptionValue::Switch(true),
            held_back: None,
        }],
    });
    assert!(events(&mut adapter).contains(&cleared));
}

#[test]
fn anthropic_refusal_with_fast_mode_on_adds_guidance_without_retrying() {
    let mut adapter = started();
    feed(&mut adapter, &[fast_mode_report(true, true)]);
    let _ = adapter.drain_outputs();
    send(&mut adapter, "cmd-1", prompt("go"));
    feed(
        &mut adapter,
        &[
            disposition("cmd-1", "started"),
            agent_start(),
            assistant_end_for(
                2,
                "anthropic",
                "claude-opus-5-5",
                "error",
                0.0,
                Some("Fast mode requires extra usage."),
            ),
            settled(false),
        ],
    );
    let (emitted, written) = drain(&mut adapter);
    assert!(written.is_empty(), "must never retry: {written:?}");
    assert_eq!(
        emitted.last(),
        Some(&failed(
            "Fast mode requires extra usage.\nFast mode was on. Turn it off to continue at standard speed."
        ))
    );

    // When fast mode is off, the error is unchanged.
    let mut off = started();
    feed(&mut off, &[fast_mode_report(true, false)]);
    let _ = off.drain_outputs();
    send(&mut off, "cmd-1", prompt("go"));
    feed(
        &mut off,
        &[
            disposition("cmd-1", "started"),
            agent_start(),
            assistant_end_for(
                2,
                "anthropic",
                "claude-opus-5-5",
                "error",
                0.0,
                Some("overloaded"),
            ),
            settled(false),
        ],
    );
    assert_eq!(events(&mut off).last(), Some(&failed("overloaded")));

    // When fast mode is flagged but the current model doesn't support it, the error is unchanged.
    let mut unavailable = started();
    feed(&mut unavailable, &[fast_mode_report(false, true)]);
    let _ = unavailable.drain_outputs();
    send(&mut unavailable, "cmd-1", prompt("go"));
    feed(
        &mut unavailable,
        &[
            disposition("cmd-1", "started"),
            agent_start(),
            assistant_end_for(
                2,
                "anthropic",
                "claude-sonnet-4-6",
                "error",
                0.0,
                Some("overloaded"),
            ),
            settled(false),
        ],
    );
    assert_eq!(events(&mut unavailable).last(), Some(&failed("overloaded")));
}

#[test]
fn headless_launch_passes_stead_mcp_flag_only_when_enabled() {
    use std::collections::BTreeMap;
    use stead_harness::launch::McpServerSpec;

    let adapter = PiAdapter::new(new_session());
    let with_mcp = request(new_session()).with_mcp_server(McpServerSpec {
        name: "stead".to_owned(),
        command: PathBuf::from("/usr/local/bin/steady"),
        args: vec!["mcp".to_owned()],
        env: BTreeMap::from([("K".to_owned(), "V".to_owned())]),
        pre_approved_tools: vec!["link".to_owned()],
    });
    let spec = adapter.headless_launch_spec(&with_mcp).unwrap();
    let flag_pos = spec
        .args
        .iter()
        .position(|arg| arg == "--stead-mcp")
        .expect("--stead-mcp flag");
    let parsed: Value = serde_json::from_str(&spec.args[flag_pos + 1]).expect("valid JSON");
    assert_eq!(
        parsed,
        json!({
            "name": "stead",
            "command": "/usr/local/bin/steady",
            "args": ["mcp"],
            "env": { "K": "V" },
        })
    );

    let without_mcp = adapter
        .headless_launch_spec(&request(new_session()))
        .unwrap();
    assert!(!without_mcp.args.iter().any(|arg| arg == "--stead-mcp"));

    let shot = adapter.one_shot_launch_spec(&one_shot("hi")).unwrap();
    assert!(!shot.args.iter().any(|arg| arg == "--stead-mcp"));
}

#[test]
fn pi_surfaces_mcp_rejection_from_extension_report_and_mcp_banner() {
    // 1. Extension mcp_rejected report.
    let mut adapter = PiAdapter::new(new_session()).with_mcp_server("stead");
    let _ = adapter.drain_outputs();
    feed(
        &mut adapter,
        &[json!({
            "type": "extension_ui_request",
            "id": "u1",
            "method": "setStatus",
            "statusKey": "stead",
            "statusText": json!({
                "type": "mcp_rejected",
                "server": "stead",
                "reason": "registerMcpServer unavailable",
            }).to_string(),
        })],
    );
    assert_eq!(
        events(&mut adapter),
        vec![Event::new(EventKind::McpServerRejected {
            server: "stead".to_owned(),
            reason: "registerMcpServer unavailable".to_owned(),
        })]
    );

    // 2. pi built-in MCP extension problem notification naming only stead (including pi's
    //    `Run /mcp to fix.` footer) emits only McpServerRejected without a duplicate raw notice.
    let mut adapter = PiAdapter::new(new_session()).with_mcp_server("stead");
    let _ = adapter.drain_outputs();
    feed(
        &mut adapter,
        &[json!({
            "type": "extension_ui_request",
            "id": "u2",
            "method": "notify",
            "notifyType": "warning",
            "message": "MCP servers need attention:\n  stead: connection closed\nRun /mcp to fix.",
        })],
    );
    assert_eq!(
        events(&mut adapter),
        vec![Event::new(EventKind::McpServerRejected {
            server: "stead".to_owned(),
            reason: "pi could not start MCP server \"stead\": connection closed".to_owned(),
        })]
    );

    // 3. Banner naming both stead and another server emits McpServerRejected AND keeps the raw
    //    warning notice so the user still sees the other server's problem.
    let mut adapter = PiAdapter::new(new_session()).with_mcp_server("stead");
    let _ = adapter.drain_outputs();
    let multi = "MCP servers need attention:\n  other: needs auth\n  stead: failed to spawn\nRun /mcp to fix.";
    feed(
        &mut adapter,
        &[json!({
            "type": "extension_ui_request",
            "id": "u3",
            "method": "notify",
            "notifyType": "warning",
            "message": multi,
        })],
    );
    assert_eq!(
        events(&mut adapter),
        vec![
            Event::new(EventKind::McpServerRejected {
                server: "stead".to_owned(),
                reason: "pi could not start MCP server \"stead\": failed to spawn".to_owned(),
            }),
            Event::new(EventKind::Notice {
                level: NoticeLevel::Warning,
                text: multi.to_owned(),
            }),
        ]
    );

    // 4. Non-fatal codemode demotion for stead is NOT treated as server rejection.
    let mut adapter = PiAdapter::new(new_session()).with_mcp_server("stead");
    let _ = adapter.drain_outputs();
    let demoted = "MCP servers need attention:\n  stead: foo only reachable from codemode (parameter names providers reject)\nRun /mcp to fix.";
    feed(
        &mut adapter,
        &[json!({
            "type": "extension_ui_request",
            "id": "u4",
            "method": "notify",
            "notifyType": "warning",
            "message": demoted,
        })],
    );
    assert_eq!(
        events(&mut adapter),
        vec![Event::new(EventKind::Notice {
            level: NoticeLevel::Warning,
            text: demoted.to_owned(),
        })]
    );

    // 5. `extension_error` with `event: "register_mcp_server"` (emitted when `--no-mcp` /
    //    `-builtin:mcp` disables pi's built-in MCP handler) emits McpServerRejected for Stead's
    //    server without a duplicate generic extension warning, while unrelated servers stay warnings.
    let mut adapter = PiAdapter::new(new_session()).with_mcp_server("stead");
    let _ = adapter.drain_outputs();
    let unhandled_msg = "MCP server \"stead\" is registered, but no loaded extension connects MCP servers; another extension may have replaced the built-in MCP support";
    feed(
        &mut adapter,
        &[json!({
            "type": "extension_error",
            "extensionPath": "/state/pi/stead.ts",
            "event": "register_mcp_server",
            "error": unhandled_msg,
        })],
    );
    assert_eq!(
        events(&mut adapter),
        vec![Event::new(EventKind::McpServerRejected {
            server: "stead".to_owned(),
            reason: unhandled_msg.to_owned(),
        })]
    );

    let mut adapter = PiAdapter::new(new_session()).with_mcp_server("stead");
    let _ = adapter.drain_outputs();
    let other_msg =
        "MCP server \"other\" is registered, but no loaded extension connects MCP servers";
    feed(
        &mut adapter,
        &[json!({
            "type": "extension_error",
            "extensionPath": "/user/other-ext.ts",
            "event": "register_mcp_server",
            "error": other_msg,
        })],
    );
    assert_eq!(
        events(&mut adapter),
        vec![Event::new(EventKind::Notice {
            level: NoticeLevel::Warning,
            text: format!("A pi extension failed (/user/other-ext.ts): {other_msg}"),
        })]
    );

    // 6. `"MCP failed to load: <err>"` notify emits McpServerRejected without a duplicate notice.
    let mut adapter = PiAdapter::new(new_session()).with_mcp_server("stead");
    let _ = adapter.drain_outputs();
    feed(
        &mut adapter,
        &[json!({
            "type": "extension_ui_request",
            "id": "u5",
            "method": "notify",
            "notifyType": "error",
            "message": "MCP failed to load: missing native transport",
        })],
    );
    assert_eq!(
        events(&mut adapter),
        vec![Event::new(EventKind::McpServerRejected {
            server: "stead".to_owned(),
            reason: "pi MCP runtime failed to load: missing native transport".to_owned(),
        })]
    );
}
