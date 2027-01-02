//! Public-seam tests for the generic ACP adapter: launch requests, commands and JSON-RPC bytes
//! go in; launch specs, Harness events and stdin bytes come out.
//!
//! The messages follow the examples in the ACP v1 and v2 documentation.

use std::path::PathBuf;

use serde_json::{Value, json};
use stead_harness::acp::AcpAdapter;
use stead_harness::adapter::{Adapter, AdapterOutput, OutputStream, StateBlob};
use stead_harness::agy::AgyAdapter;
use stead_harness::capabilities::{AccessLevel, Capabilities, Capability, VersionCheck};
use stead_harness::command::{Attachment, Command, CommandBody, CommandId, ContentBlock};
use stead_harness::event::{
    Anchor, BackgroundWork, BackgroundWorkId, BackgroundWorkKind, BackgroundWorkReport, Cost,
    Event, EventKind, HarnessCommand, HarnessCommandKind, HarnessModel, MessageId, NativeSessionId,
    NoticeLevel, PlanContent, ReasoningId, SubagentOutcome, SubagentScope, SwitchCause, TodoItem,
    TodoStatus, ToolCallId, ToolCallStatus, ToolKind, TurnCause, TurnOutcome, WithdrawalOutcome,
};
use stead_harness::launch::{
    HeadlessLaunchRequest, HeadlessSession, LaunchError, LaunchProfile, OutputError, ProbeKind,
    ProbeLaunchRequest, ProbeReport, SignInLaunchRequest,
};
use stead_harness::request::{
    AnswerError, ApprovalOption, ApprovalOptionKind, OptionId, Question, QuestionAnswer,
    QuestionDefault, QuestionId, QuestionOption,
};
use stead_harness::{
    DeclaredModelOptions, ModelOption, ModelOptionChoice, ModelOptionValue, ReportedModelOption,
};

fn new_session() -> HeadlessSession {
    HeadlessSession::New { session_id: None }
}

fn resumed(session_id: &str) -> HeadlessSession {
    HeadlessSession::Resume {
        session_id: NativeSessionId::new(session_id),
    }
}

fn adapter(session: HeadlessSession) -> AcpAdapter {
    AcpAdapter::new("/work", session).unwrap()
}

/// Feeds each value to `adapter` as one stdout line.
fn feed(adapter: &mut AcpAdapter, lines: &[Value]) {
    for line in lines {
        adapter.feed_output(OutputStream::Stdout, format!("{line}\n").as_bytes());
    }
}

/// What an adapter put out, with its writes parsed.
#[derive(Debug, Default)]
struct Drained {
    events: Vec<Event>,
    writes: Vec<(Option<CommandId>, Value)>,
    exits: Vec<String>,
}

fn drain(adapter: &mut AcpAdapter) -> Drained {
    let mut drained = Drained::default();
    for output in adapter.drain_outputs() {
        match output {
            AdapterOutput::Event { event } => drained.events.push(event),
            AdapterOutput::WriteBytes(write) => {
                let line = write.bytes.strip_suffix(b"\n").expect("a complete line");
                assert!(!line.contains(&b'\n'), "one message per line");
                let message = serde_json::from_slice(line).unwrap();
                drained.writes.push((write.command_id, message));
            }
            AdapterOutput::RequestExit(exit) => drained.exits.push(exit.reason),
            other => panic!("unexpected {other:?}"),
        }
    }
    drained
}

/// Drains the events, failing on any other output.
fn events(adapter: &mut AcpAdapter) -> Vec<Event> {
    let drained = drain(adapter);
    assert!(drained.writes.is_empty(), "{:?}", drained.writes);
    assert!(drained.exits.is_empty(), "{:?}", drained.exits);
    drained.events
}

/// Drains the single message the adapter wrote of its own accord.
fn written(adapter: &mut AcpAdapter) -> Value {
    let drained = drain(adapter);
    assert!(drained.events.is_empty(), "{:?}", drained.events);
    let [(None, message)] = drained.writes.as_slice() else {
        panic!("expected one write, got {:?}", drained.writes);
    };
    message.clone()
}

fn result(request: &Value, result: &Value) -> Value {
    json!({"jsonrpc": "2.0", "id": request["id"], "result": result})
}

fn error(request: &Value, code: i32, message: &str) -> Value {
    json!({"jsonrpc": "2.0", "id": request["id"], "error": {"code": code, "message": message}})
}

fn v1_agent() -> Value {
    json!({
        "protocolVersion": 1,
        "agentCapabilities": {"loadSession": true},
        "agentInfo": {"name": "old-agent", "title": "Old Agent", "version": "0.3.0"},
        "authMethods": [],
    })
}

fn v2_agent() -> Value {
    json!({
        "protocolVersion": 2,
        "info": {"name": "new-agent", "title": "New Agent", "version": "1.2.3"},
        "capabilities": {"session": {}},
    })
}

fn capabilities(events: &[Event]) -> Capabilities {
    let started = events.iter().find_map(|event| match &event.kind {
        EventKind::SessionStarted { capabilities, .. } => Some(capabilities.clone()),
        _ => None,
    });
    started.unwrap_or_else(|| panic!("no session started in {events:?}"))
}

// --- Launch -------------------------------------------------------------------------------

#[test]
fn the_profile_says_what_to_launch() {
    let mut request = HeadlessLaunchRequest::new_session("/work").with_binary("some-agent");
    request.profile.extra_args = vec!["--acp".to_owned()];
    request.profile.env.insert("FOO".to_owned(), "1".to_owned());
    let spec = adapter(new_session())
        .headless_launch_spec(&request)
        .unwrap();

    assert_eq!(spec.binary, PathBuf::from("some-agent"));
    assert_eq!(spec.args, ["--acp"]);
    assert_eq!(spec.env["FOO"], "1");
    assert_eq!(spec.cwd, PathBuf::from("/work"));
}

/// The adapter can't tell which agent it has, or how to start that one's TUI: a profile's binary
/// and arguments start its ACP server.
#[test]
fn an_acp_agent_has_no_tui_to_sign_in_with() {
    let mut request = SignInLaunchRequest {
        cwd: "/work".into(),
        profile: LaunchProfile::default(),
    };
    let sign_in =
        |request: &SignInLaunchRequest| adapter(new_session()).sign_in_launch_spec(request);
    let unsupported = Err(LaunchError::Unsupported("sign-in".to_owned()));
    assert_eq!(sign_in(&request), unsupported);

    request.profile.binary = Some("some-agent".into());
    request.profile.extra_args = vec!["--acp".to_owned()];
    assert_eq!(sign_in(&request), unsupported);
}

#[test]
fn the_version_probe_asks_the_profiles_binary_and_takes_dates_too() {
    let adapter = adapter(new_session());
    let mut request = ProbeLaunchRequest {
        cwd: "/tmp".into(),
        probe: ProbeKind::Version,
        profile: LaunchProfile::default(),
    };
    assert_eq!(
        adapter.probe_launch_spec(&request),
        Err(LaunchError::MissingBinary)
    );
    request.profile.binary = Some("npx".into());
    request.profile.extra_args = vec!["some-agent".to_owned()];
    request.profile.env = [("FOO".to_owned(), "bar".to_owned())].into();
    let spec = adapter.probe_launch_spec(&request).unwrap();
    assert_eq!(spec.binary, PathBuf::from("npx"));
    assert_eq!(spec.args, ["some-agent", "--version"]);
    assert_eq!(spec.env, request.profile.env);
    request.probe = ProbeKind::Usage;
    assert!(matches!(
        adapter.probe_launch_spec(&request),
        Err(LaunchError::Unsupported(_))
    ));
    request.probe = ProbeKind::Models;
    assert!(matches!(
        adapter.probe_launch_spec(&request),
        Err(LaunchError::Unsupported(_))
    ));
    assert!(matches!(
        adapter.parse_probe(ProbeKind::Models, b""),
        Err(OutputError::Unsupported(_))
    ));

    for (output, version) in [
        ("0.74.1\n", "0.74.1"),
        ("kiro-cli 1.20.0\n", "1.20.0"),
        ("2026.09.23-045d656\n", "2026.09.23-045d656"),
    ] {
        assert_eq!(
            adapter.parse_probe(ProbeKind::Version, output.as_bytes()),
            Ok(ProbeReport::Version {
                version: version.to_owned()
            })
        );
    }
    assert!(matches!(
        adapter.parse_probe(ProbeKind::Version, b"Usage: agent [options]\n"),
        Err(OutputError::Malformed(_))
    ));
}

#[test]
fn a_launch_needs_a_binary_and_the_adapters_own_session() {
    let adapter = adapter(resumed("sess-1"));
    let spec = |request: HeadlessLaunchRequest| adapter.headless_launch_spec(&request);
    let resume = HeadlessLaunchRequest::resume("/work", NativeSessionId::new("sess-1"));

    assert!(spec(resume.clone().with_binary("some-agent")).is_ok());
    assert_eq!(spec(resume.clone()), Err(LaunchError::MissingBinary));
    // No ACP agent is told its home directory the same way.
    assert!(matches!(
        spec(
            resume
                .with_binary("some-agent")
                .with_home_dir("/homes/work")
        ),
        Err(LaunchError::Unsupported(_))
    ));
    for other in [
        HeadlessLaunchRequest::new_session("/work"),
        HeadlessLaunchRequest::resume("/work", NativeSessionId::new("sess-2")),
        HeadlessLaunchRequest::resume("/elsewhere", NativeSessionId::new("sess-1")),
    ] {
        assert!(matches!(
            spec(other.with_binary("some-agent")),
            Err(LaunchError::InvalidRequest(_))
        ));
    }
}

#[test]
fn a_session_acp_cannot_open_is_refused_before_anything_is_launched() {
    // The agent chooses the id of a new or forked session.
    let chosen_id = HeadlessSession::New {
        session_id: Some(NativeSessionId::new("mine")),
    };
    assert!(matches!(
        AcpAdapter::new("/work", chosen_id),
        Err(LaunchError::InvalidRequest(_))
    ));
    assert!(matches!(
        AcpAdapter::new("work", new_session()),
        Err(LaunchError::InvalidRequest(_))
    ));
    let fork_chosen_id = HeadlessSession::Fork {
        parent_session_id: NativeSessionId::new("sess-1"),
        at: None,
        session_id: Some(NativeSessionId::new("fork-1")),
    };
    assert!(matches!(
        AcpAdapter::new("/work", fork_chosen_id),
        Err(LaunchError::InvalidRequest(_))
    ));
    let fork_wrong_anchor = HeadlessSession::Fork {
        parent_session_id: NativeSessionId::new("sess-1"),
        at: Some(Anchor::claude_uuid("u-1")),
        session_id: None,
    };
    assert!(matches!(
        AcpAdapter::new("/work", fork_wrong_anchor),
        Err(LaunchError::Unsupported(_))
    ));
}

// --- Negotiation --------------------------------------------------------------------------

#[test]
fn initialize_offers_v2_and_a_v2_agent_gets_a_v2_session() {
    let mut adapter = adapter(new_session());
    let initialize = written(&mut adapter);
    assert_eq!(initialize["jsonrpc"], "2.0");
    assert_eq!(initialize["method"], "initialize");
    assert_eq!(initialize["params"]["protocolVersion"], 2);
    assert_eq!(initialize["params"]["info"]["name"], "stead");
    assert_eq!(
        initialize["params"]["capabilities"],
        json!({"elicitation": {"form": {}}, "session": {"rewind": {}}})
    );
    assert!(initialize["params"]["capabilities"]["elicitation"]["url"].is_null());

    feed(&mut adapter, &[result(&initialize, &v2_agent())]);
    let new = written(&mut adapter);
    assert_eq!(new["method"], "session/new");
    assert_eq!(new["params"]["cwd"], "/work");

    feed(
        &mut adapter,
        &[result(&new, &json!({"sessionId": "sess-1"}))],
    );
    let started = events(&mut adapter);
    let [
        Event {
            kind:
                EventKind::SessionStarted {
                    session_id,
                    harness_version,
                    ..
                },
            ..
        },
    ] = started.as_slice()
    else {
        panic!("{started:?}");
    };
    assert_eq!(session_id.as_str(), "sess-1");
    assert_eq!(harness_version.as_deref(), Some("1.2.3"));
}

#[test]
fn an_agent_that_answers_with_v1_is_driven_with_v1() {
    let mut adapter = adapter(new_session());
    let initialize = written(&mut adapter);
    feed(&mut adapter, &[result(&initialize, &v1_agent())]);
    let new = written(&mut adapter);
    assert_eq!(new["method"], "session/new");
    // v1 agents need the list even when it is empty.
    assert_eq!(new["params"], json!({"cwd": "/work", "mcpServers": []}));

    feed(
        &mut adapter,
        &[result(&new, &json!({"sessionId": "sess-1"}))],
    );
    assert!(matches!(
        events(&mut adapter).as_slice(),
        [Event { kind: EventKind::SessionStarted { harness_version: Some(version), .. }, .. }]
            if version == "0.3.0"
    ));
}

#[test]
fn the_v2_offer_also_says_what_stead_takes_in_v1() {
    let mut adapter = adapter(new_session());
    let initialize = written(&mut adapter);
    // A v1 agent that accepts the offer reads only these, and is offered nothing again.
    assert_eq!(initialize["params"]["clientInfo"]["name"], "stead");
    assert_eq!(
        initialize["params"]["clientCapabilities"],
        json!({
            "fs": {"readTextFile": false, "writeTextFile": false},
            "terminal": false,
            "auth": {"terminal": false},
            "elicitation": {"form": {}},
            "plan": {},
            "subagents": {},
            "session": {"compaction": {}, "configOptions": {"boolean": {}}},
        })
    );

    feed(&mut adapter, &[result(&initialize, &v1_agent())]);
    assert_eq!(written(&mut adapter)["method"], "session/new");
}

#[test]
fn an_agent_that_refuses_the_v2_offer_is_offered_v1_without_fs_or_terminal() {
    let mut adapter = adapter(new_session());
    let first = written(&mut adapter);
    feed(&mut adapter, &[error(&first, -32602, "Invalid params")]);
    let second = written(&mut adapter);
    assert_ne!(first["id"], second["id"]);
    assert_eq!(second["method"], "initialize");
    assert_eq!(second["params"]["protocolVersion"], 1);
    assert_eq!(second["params"]["clientInfo"]["name"], "stead");
    let client = &second["params"]["clientCapabilities"];
    assert_eq!(client["fs"]["readTextFile"], false);
    assert_eq!(client["fs"]["writeTextFile"], false);
    assert_eq!(client["terminal"], false);
    assert_eq!(client["elicitation"], json!({"form": {}}));
    assert!(client["elicitation"]["url"].is_null());
    assert_eq!(client["plan"], json!({}));
    assert_eq!(client["subagents"], json!({}));
    // Compaction updates are requested in v1; cursors and rewinds are v2-only.
    assert_eq!(
        client["session"],
        json!({"compaction": {}, "configOptions": {"boolean": {}}})
    );

    feed(&mut adapter, &[result(&second, &v1_agent())]);
    assert_eq!(written(&mut adapter)["method"], "session/new");
}

/// Asserts that the adapter gave up: one error notice, which names the reason, and a request
/// to end the process.
fn assert_gave_up(adapter: &mut AcpAdapter, reason: &str) {
    let drained = drain(adapter);
    let [
        Event {
            kind:
                EventKind::Notice {
                    level: NoticeLevel::Error,
                    text,
                },
            ..
        },
    ] = drained.events.as_slice()
    else {
        panic!("{drained:?}");
    };
    assert!(text.contains(reason), "{text}");
    assert_eq!(drained.exits.len(), 1, "{drained:?}");
}

#[test]
fn an_agent_with_no_version_in_common_is_given_up_with_a_reason() {
    let mut refusing = adapter(new_session());
    for _ in 0..2 {
        let initialize = written(&mut refusing);
        feed(&mut refusing, &[error(&initialize, -32603, "no way in")]);
    }
    assert_gave_up(&mut refusing, "no way in");

    let mut newer = adapter(new_session());
    for _ in 0..2 {
        let initialize = written(&mut newer);
        feed(
            &mut newer,
            &[result(&initialize, &json!({"protocolVersion": 7}))],
        );
    }
    assert_gave_up(&mut newer, "version 7");
}

#[test]
fn a_session_that_cannot_open_is_given_up_with_the_agents_reason() {
    let mut adapter = adapter(new_session());
    let initialize = written(&mut adapter);
    feed(&mut adapter, &[result(&initialize, &v2_agent())]);
    let new = written(&mut adapter);
    // The TypeScript SDK puts what went wrong in `data`.
    feed(
        &mut adapter,
        &[json!({"jsonrpc": "2.0", "id": new["id"], "error": {
            "code": -32603, "message": "Internal error", "data": {"details": "no API key"},
        }})],
    );
    assert_gave_up(&mut adapter, "Internal error: no API key");
}

#[test]
fn an_agent_without_sessions_is_given_up() {
    let mut adapter = adapter(new_session());
    let answer = json!({
        "protocolVersion": 2, "info": {"name": "x", "version": "1"}, "capabilities": {},
    });
    for _ in 0..2 {
        let initialize = written(&mut adapter);
        feed(&mut adapter, &[result(&initialize, &answer)]);
    }
    assert_gave_up(&mut adapter, "sessions");
}

// --- Resuming and capabilities ------------------------------------------------------------

/// Resumes `sess-1` with an agent that answers `initialize` with `agent`, and returns the
/// adapter with the request it opens the session with.
fn resume_with(agent: &Value) -> (AcpAdapter, Value) {
    let mut adapter = adapter(resumed("sess-1"));
    let initialize = written(&mut adapter);
    feed(&mut adapter, &[result(&initialize, agent)]);
    let open = written(&mut adapter);
    (adapter, open)
}

#[test]
fn a_session_is_resumed_in_the_way_the_agent_offers() {
    let (_, v2) = resume_with(&v2_agent());
    assert_eq!(v2["method"], "session/resume");
    // Without `replayFrom`: the Thread log has the conversation already.
    let params = json!({"sessionId": "sess-1", "cwd": "/work"});
    assert_eq!(v2["params"], params);

    let mut agent = v1_agent();
    let (_, load) = resume_with(&agent);
    assert_eq!(load["method"], "session/load");
    let with_servers = json!({"sessionId": "sess-1", "cwd": "/work", "mcpServers": []});
    assert_eq!(load["params"], with_servers);

    agent["agentCapabilities"]["sessionCapabilities"] = json!({"resume": {}});
    let (mut adapter, resume) = resume_with(&agent);
    assert_eq!(resume["method"], "session/resume");
    assert_eq!(resume["params"], params);
    feed(&mut adapter, &[result(&resume, &json!({}))]);
    assert!(matches!(
        events(&mut adapter).as_slice(),
        [Event { kind: EventKind::SessionStarted { session_id, .. }, .. }]
            if session_id.as_str() == "sess-1"
    ));
}

#[test]
fn an_agent_that_cannot_resume_is_given_up_rather_than_starting_over() {
    let mut adapter = adapter(resumed("sess-1"));
    let initialize = written(&mut adapter);
    feed(
        &mut adapter,
        &[result(&initialize, &json!({"protocolVersion": 1}))],
    );
    assert_gave_up(&mut adapter, "resume");
}

/// The capabilities of a new session with an agent that answers `initialize` with `agent` and
/// `session/new` with `opened`.
fn live_capabilities_with(agent: &Value, opened: &Value) -> Capabilities {
    let mut adapter = adapter(new_session());
    let initialize = written(&mut adapter);
    feed(&mut adapter, &[result(&initialize, agent)]);
    let new = written(&mut adapter);
    feed(&mut adapter, &[result(&new, opened)]);
    let live = capabilities(&events(&mut adapter));
    assert!(live.is_subset_of(&adapter.static_capabilities()));
    live
}

fn live_capabilities(agent: &Value) -> Capabilities {
    live_capabilities_with(agent, &json!({"sessionId": "sess-1"}))
}

#[test]
fn live_capabilities_are_what_the_agent_advertises() {
    let bare = Capabilities::from_iter([
        Capability::Streaming,
        Capability::Reasoning,
        Capability::Interrupt,
        Capability::PathAttachments,
        Capability::Approvals,
        Capability::Questions,
    ]);
    assert_eq!(live_capabilities(&json!({"protocolVersion": 1})), bare);

    let mut loads = bare.clone();
    loads.insert(Capability::Resume);
    assert_eq!(live_capabilities(&v1_agent()), loads);
    assert_eq!(live_capabilities(&v2_agent()), loads);

    let mut full = loads.clone();
    full.insert(Capability::NativeAttachments);
    let mut agent = v1_agent();
    agent["agentCapabilities"]["promptCapabilities"] = json!({"image": true});
    assert_eq!(live_capabilities(&agent), full);
    let mut agent = v2_agent();
    agent["capabilities"]["session"]["prompt"] = json!({"audio": {}});
    assert_eq!(live_capabilities(&agent), full);

    // Optional session capabilities remain absent unless advertised.
    let mut v1_rich = v1_agent();
    v1_rich["agentCapabilities"]["sessionCapabilities"] = json!({
        "fork": {},
        "title": {},
        "systemPrompt": {},
    });
    let v1_opened = json!({
        "sessionId": "sess-1",
        "modes": {
            "currentModeId": "default",
            "availableModes": [
                {"id": "default", "name": "Default"},
                {"id": "acceptEdits", "name": "Accept Edits"},
                {"id": "plan", "name": "Plan"},
            ],
        },
        "models": {"currentModelId": "m-1", "availableModels": [{"modelId": "m-1", "name": "M1"}]},
    });
    let v1_live = live_capabilities_with(&v1_rich, &v1_opened);
    for cap in [
        Capability::Fork,
        Capability::Rename,
        Capability::SystemPrompt,
        Capability::SupervisedAccess,
        Capability::AutoAcceptEditsAccess,
        Capability::PlanMode,
        Capability::SetModel,
    ] {
        assert!(v1_live.supports(cap), "expected {cap:?} in {v1_live:?}");
    }
    for cap in [
        Capability::AutoAccess,
        Capability::FullAccess,
        Capability::SetEffort,
        Capability::StopSubagent,
        Capability::Rewind,
    ] {
        assert!(!v1_live.supports(cap), "unexpected {cap:?} in {v1_live:?}");
    }

    let mut v2_rich = v2_agent();
    v2_rich["capabilities"]["session"] = json!({
        "fork": {},
        "title": {},
        "systemPrompt": {},
    });
    let v2_opened = json!({
        "sessionId": "sess-1",
        "configOptions": [
            {
                "configId": "mode", "name": "Mode", "category": "mode", "type": "select",
                "currentValue": "auto",
                "options": [
                    {"value": "auto", "name": "Auto"},
                    {"value": "full-access", "name": "Full Access"},
                ],
            },
            {
                "configId": "model", "name": "Model", "category": "model", "type": "select",
                "currentValue": "big-1",
                "options": [{"value": "big-1", "name": "Big"}],
            },
            {
                "configId": "effort", "name": "Effort", "category": "thought_level", "type": "select",
                "currentValue": "high",
                "options": [{"value": "low", "name": "Low"}, {"value": "high", "name": "High"}],
            },
        ],
    });
    let v2_live = live_capabilities_with(&v2_rich, &v2_opened);
    for cap in [
        Capability::Fork,
        Capability::Rename,
        Capability::SystemPrompt,
        Capability::AutoAccess,
        Capability::FullAccess,
        Capability::SetModel,
        Capability::SetEffort,
    ] {
        assert!(v2_live.supports(cap), "expected {cap:?} in {v2_live:?}");
    }
    for cap in [
        Capability::SupervisedAccess,
        Capability::AutoAcceptEditsAccess,
        Capability::PlanMode,
        Capability::Rewind,
        Capability::StopSubagent,
    ] {
        assert!(!v2_live.supports(cap), "unexpected {cap:?} in {v2_live:?}");
    }
}

#[test]
fn no_agent_version_is_tested_yet() {
    let tested = adapter(new_session()).tested_versions();
    assert_eq!(tested.check_str("1.0.0"), VersionCheck::Untested);
}

// --- Turns --------------------------------------------------------------------------------

/// A new session, `sess-1`, with an agent that answers `initialize` with `agent`.
fn ready(agent: &Value) -> AcpAdapter {
    let mut adapter = adapter(new_session());
    let initialize = written(&mut adapter);
    feed(&mut adapter, &[result(&initialize, agent)]);
    let new = written(&mut adapter);
    feed(
        &mut adapter,
        &[result(&new, &json!({"sessionId": "sess-1"}))],
    );
    events(&mut adapter);
    adapter
}

fn update_in(session: &str, update: &Value) -> Value {
    json!({
        "jsonrpc": "2.0",
        "method": "session/update",
        "params": {"sessionId": session, "update": update},
    })
}

fn update(update: &Value) -> Value {
    update_in("sess-1", update)
}

fn state(state: &str) -> Value {
    update(&json!({"sessionUpdate": "state_update", "state": state}))
}

fn idle(stop_reason: &str) -> Value {
    update(&json!({"sessionUpdate": "state_update", "state": "idle", "stopReason": stop_reason}))
}

/// A chunk of a message without an id, as v1 agents write it.
fn chunk(kind: &str, text: &str) -> Value {
    update(&json!({"sessionUpdate": kind, "content": {"type": "text", "text": text}}))
}

fn chunk_of(id: &str, kind: &str, text: &str) -> Value {
    let content = json!({"type": "text", "text": text});
    update(&json!({"sessionUpdate": kind, "messageId": id, "content": content}))
}

/// Sends a command, and returns what the adapter writes for it.
fn send(adapter: &mut AcpAdapter, command: Command) -> Value {
    let id = command.id.clone();
    adapter.handle_command(command);
    let drained = drain(adapter);
    assert!(drained.events.is_empty(), "{:?}", drained.events);
    let [(Some(command_id), message)] = drained.writes.as_slice() else {
        panic!("expected one write for {id}, got {:?}", drained.writes);
    };
    assert_eq!(*command_id, id);
    message.clone()
}

fn prompt(adapter: &mut AcpAdapter, id: &str, text: &str) -> Value {
    send(adapter, Command::prompt_text(CommandId::new(id), text))
}

fn interrupt(adapter: &mut AcpAdapter) -> Value {
    send(adapter, Command::interrupt(CommandId::new("stop")))
}

fn turn_started() -> Event {
    Event::new(EventKind::TurnStarted {
        cause: TurnCause::Message,
    })
}

fn turn_finished(outcome: TurnOutcome) -> Event {
    Event::new(EventKind::TurnFinished { outcome })
}

fn failed(error: &str) -> TurnOutcome {
    TurnOutcome::Failed {
        error: error.to_owned(),
    }
}

fn user_message(command_id: Option<&str>, text: &str) -> Event {
    Event::new(EventKind::UserMessage {
        command_id: command_id.map(CommandId::new),
        content: vec![ContentBlock::text(text)],
    })
}

/// The events of one streamed part of an assistant message.
fn message(id: &str, deltas: &[&str]) -> Vec<Event> {
    let message_id = MessageId::new(id);
    let mut kinds = vec![EventKind::AssistantMessageStarted {
        message_id: message_id.clone(),
    }];
    kinds.extend(deltas.iter().map(|delta| EventKind::AssistantTextDelta {
        message_id: message_id.clone(),
        delta: (*delta).to_owned(),
    }));
    kinds.push(EventKind::AssistantMessageFinished { message_id });
    kinds.into_iter().map(Event::new).collect()
}

/// The events of one streamed part of the visible reasoning.
fn reasoning(id: &str, deltas: &[&str]) -> Vec<Event> {
    let reasoning_id = ReasoningId::new(id);
    let mut kinds = vec![EventKind::ReasoningStarted {
        reasoning_id: reasoning_id.clone(),
    }];
    kinds.extend(deltas.iter().map(|delta| EventKind::ReasoningDelta {
        reasoning_id: reasoning_id.clone(),
        delta: (*delta).to_owned(),
    }));
    kinds.push(EventKind::ReasoningFinished { reasoning_id });
    kinds.into_iter().map(Event::new).collect()
}

fn anchored(id: &str, events: Vec<Event>) -> Vec<Event> {
    let anchor = Anchor::acp_message_id(id);
    let events = events.into_iter();
    events
        .map(|event| event.with_anchor(anchor.clone()))
        .collect()
}

#[test]
fn a_v1_prompt_is_one_turn_that_its_answer_ends() {
    let mut adapter = ready(&v1_agent());
    let prompt = prompt(&mut adapter, "cmd-1", "hello");
    assert_eq!(prompt["method"], "session/prompt");
    assert_eq!(
        prompt["params"],
        json!({"sessionId": "sess-1", "prompt": [{"type": "text", "text": "hello"}]})
    );

    feed(
        &mut adapter,
        &[
            // Some agents repeat the prompt.
            chunk("user_message_chunk", "hello"),
            chunk("agent_thought_chunk", "Let me"),
            chunk("agent_thought_chunk", " think"),
            chunk("agent_message_chunk", "Hi"),
            chunk("agent_message_chunk", " there"),
            result(&prompt, &json!({"stopReason": "end_turn"})),
        ],
    );
    let expected = [
        vec![turn_started(), user_message(Some("cmd-1"), "hello")],
        reasoning("message-1", &["Let me", " think"]),
        message("message-2", &["Hi", " there"]),
        vec![turn_finished(TurnOutcome::Completed)],
    ];
    assert_eq!(events(&mut adapter), expected.concat());
}

#[test]
fn a_changed_v1_message_id_starts_a_new_message_but_is_no_anchor() {
    let mut adapter = ready(&v1_agent());
    let prompt = prompt(&mut adapter, "cmd-1", "hello");
    feed(
        &mut adapter,
        &[
            chunk_of("a", "agent_message_chunk", "one"),
            chunk_of("b", "agent_message_chunk", "two"),
            result(&prompt, &json!({"stopReason": "end_turn"})),
        ],
    );
    let expected = [
        vec![turn_started(), user_message(Some("cmd-1"), "hello")],
        message("a", &["one"]),
        message("b", &["two"]),
        vec![turn_finished(TurnOutcome::Completed)],
    ];
    assert_eq!(events(&mut adapter), expected.concat());
}

#[test]
fn a_v1_turn_ends_as_its_answer_says() {
    let outcome = |answer: fn(&Value) -> Value| {
        let mut adapter = ready(&v1_agent());
        let prompt = prompt(&mut adapter, "cmd-1", "hello");
        feed(&mut adapter, &[answer(&prompt)]);
        let events = events(&mut adapter);
        assert_eq!(
            events[..2],
            [turn_started(), user_message(Some("cmd-1"), "hello")]
        );
        events[2..].to_vec()
    };

    assert_eq!(
        outcome(|prompt| result(prompt, &json!({"stopReason": "cancelled"}))),
        [turn_finished(TurnOutcome::Interrupted)]
    );
    assert_eq!(
        outcome(|prompt| result(prompt, &json!({"stopReason": "max_tokens"}))),
        [turn_finished(failed("The Harness reached its token limit"))]
    );
    assert_eq!(
        outcome(|prompt| error(prompt, -32603, "overloaded")),
        [turn_finished(failed("overloaded"))]
    );
}

#[test]
fn an_answer_that_makes_no_sense_still_ends_the_turn() {
    let mut adapter = ready(&v1_agent());
    let prompt = prompt(&mut adapter, "cmd-1", "hello");
    feed(
        &mut adapter,
        &[result(&prompt, &json!({"stopReason": "tuesday"}))],
    );
    let events = events(&mut adapter);
    assert!(matches!(events[0].kind, EventKind::Unrecognized { .. }));
    assert!(matches!(
        &events.last().unwrap().kind,
        EventKind::TurnFinished { outcome: TurnOutcome::Failed { error } }
            if error.contains("tuesday")
    ));
}

#[test]
fn an_interrupt_cancels_the_turn_even_if_a_v1_agent_reports_it_as_an_error() {
    let mut adapter = ready(&v1_agent());
    let first = prompt(&mut adapter, "cmd-1", "hello");
    let cancel = interrupt(&mut adapter);
    assert_eq!(
        cancel,
        json!({"jsonrpc": "2.0", "method": "session/cancel", "params": {"sessionId": "sess-1"}})
    );
    feed(&mut adapter, &[error(&first, -32603, "aborted")]);
    assert_eq!(
        events(&mut adapter).last(),
        Some(&turn_finished(TurnOutcome::Interrupted))
    );

    // The next Turn has nothing to do with it.
    let second = prompt(&mut adapter, "cmd-2", "again");
    feed(&mut adapter, &[error(&second, -32603, "overloaded")]);
    assert_eq!(
        events(&mut adapter).last(),
        Some(&turn_finished(failed("overloaded")))
    );
}

#[test]
fn a_message_after_an_interrupt_waits_until_a_v1_agent_has_answered_for_the_turn() {
    let mut adapter = ready(&v1_agent());
    let first = prompt(&mut adapter, "cmd-1", "hello");
    interrupt(&mut adapter);
    adapter.handle_command(Command::prompt_text(CommandId::new("cmd-2"), "instead"));
    assert!(drain(&mut adapter).writes.is_empty());
    assert_eq!(adapter.held_commands(), [CommandId::new("cmd-2")]);

    let mut adapter = round_trip(&adapter);
    feed(
        &mut adapter,
        &[result(&first, &json!({"stopReason": "cancelled"}))],
    );
    let drained = drain(&mut adapter);
    assert_eq!(
        drained.events.last(),
        Some(&turn_finished(TurnOutcome::Interrupted))
    );
    let [(Some(id), second)] = drained.writes.as_slice() else {
        panic!("expected the message, got {:?}", drained.writes);
    };
    assert_eq!(id.as_str(), "cmd-2");
    assert_eq!(adapter.held_commands(), []);

    feed(
        &mut adapter,
        &[result(second, &json!({"stopReason": "end_turn"}))],
    );
    assert_eq!(
        events(&mut adapter),
        [
            turn_started(),
            user_message(Some("cmd-2"), "instead"),
            turn_finished(TurnOutcome::Completed),
        ]
    );
}

#[test]
fn a_second_interrupt_leaves_the_message_that_still_waits_to_go_out() {
    let mut adapter = ready(&v1_agent());
    let first = prompt(&mut adapter, "cmd-1", "hello");
    interrupt(&mut adapter);
    adapter.handle_command(Command::prompt_text(CommandId::new("cmd-2"), "instead"));
    adapter.handle_command(Command::interrupt(CommandId::new("stop-2")));
    adapter.handle_command(Command::prompt_text(CommandId::new("cmd-3"), "and then"));
    assert_eq!(
        adapter.held_commands(),
        [CommandId::new("cmd-2"), CommandId::new("cmd-3")]
    );
    feed(
        &mut adapter,
        &[result(&first, &json!({"stopReason": "cancelled"}))],
    );
    let drained = drain(&mut adapter);
    let prompts = |writes: &[(Option<CommandId>, Value)]| -> Vec<(String, Value)> {
        let prompts = writes
            .iter()
            .filter(|(_, message)| message["method"] == "session/prompt");
        prompts
            .map(|(id, message)| (id.as_ref().unwrap().to_string(), message.clone()))
            .collect()
    };
    // Gemini CLI drops the prompt it has when another comes, so they go out one by one.
    let [(id, second)] = prompts(&drained.writes).try_into().unwrap();
    assert_eq!(id, "cmd-2");
    assert_eq!(adapter.held_commands(), [CommandId::new("cmd-3")]);
    // Neither is read in the Turn that was interrupted.
    assert!(
        !drained
            .events
            .iter()
            .any(|event| matches!(event.kind, EventKind::UserMessage { command_id: Some(ref id), .. } if id.as_str() != "cmd-1"))
    );
    let last = drained.events.last();
    assert_eq!(last, Some(&turn_finished(TurnOutcome::Interrupted)));

    let mut adapter = round_trip(&adapter);
    feed(&mut adapter, &[chunk("agent_message_chunk", "Hi")]);
    assert_eq!(drain(&mut adapter).writes, []);
    // An interrupt still waits for the answer, although the agent has begun with the prompt.
    interrupt(&mut adapter);
    adapter.handle_command(Command::prompt_text(CommandId::new("cmd-4"), "at last"));
    assert_eq!(drain(&mut adapter).writes, []);
    feed(
        &mut adapter,
        &[result(&second, &json!({"stopReason": "cancelled"}))],
    );
    let drained = drain(&mut adapter);
    assert_eq!(
        drained.events.last(),
        Some(&turn_finished(TurnOutcome::Interrupted))
    );
    let [(id, third)] = prompts(&drained.writes).try_into().unwrap();
    assert_eq!(id, "cmd-3");
    feed(
        &mut adapter,
        &[result(&third, &json!({"stopReason": "end_turn"}))],
    );
    let drained = drain(&mut adapter);
    assert_eq!(
        drained.events,
        [
            turn_started(),
            user_message(Some("cmd-3"), "and then"),
            turn_finished(TurnOutcome::Completed),
        ]
    );
    let [(id, _)] = prompts(&drained.writes).try_into().unwrap();
    assert_eq!(id, "cmd-4");
    assert_eq!(adapter.held_commands(), []);
}

#[test]
fn a_message_that_still_waits_can_be_taken_back() {
    let mut adapter = ready(&v1_agent());
    let first = prompt(&mut adapter, "cmd-1", "hello");
    interrupt(&mut adapter);
    adapter.handle_command(Command::prompt_text(CommandId::new("cmd-2"), "instead"));
    events(&mut adapter);
    let withdraw = |adapter: &mut AcpAdapter, id: &str, steer: &str| {
        let steer = CommandId::new(steer);
        let body = CommandBody::WithdrawSteer { steer };
        adapter.handle_command(Command::new(CommandId::new(id), body));
    };
    let finished = |steer: &str, outcome| {
        let steer = CommandId::new(steer);
        Event::new(EventKind::SteerWithdrawalFinished { steer, outcome })
    };
    withdraw(&mut adapter, "cmd-3", "cmd-2");
    assert_eq!(
        events(&mut adapter),
        [finished("cmd-2", WithdrawalOutcome::Withdrawn)]
    );
    assert_eq!(adapter.held_commands(), []);
    // One that has gone out can't be.
    withdraw(&mut adapter, "cmd-4", "cmd-1");
    assert_eq!(
        events(&mut adapter),
        [finished("cmd-1", WithdrawalOutcome::AlreadyRead)]
    );
    feed(
        &mut adapter,
        &[result(&first, &json!({"stopReason": "cancelled"}))],
    );
    assert_eq!(drain(&mut adapter).writes, []);
}

#[test]
fn commands_wait_for_the_session_and_go_out_in_order() {
    let mut adapter = adapter(new_session());
    let initialize = written(&mut adapter);
    adapter.handle_command(Command::prompt_text(CommandId::new("cmd-1"), "hello"));
    adapter.handle_command(Command::interrupt(CommandId::new("cmd-2")));
    let held = ["cmd-1", "cmd-2"].map(CommandId::new);
    assert_eq!(adapter.held_commands(), held);
    feed(&mut adapter, &[result(&initialize, &v2_agent())]);
    let new = written(&mut adapter);

    feed(
        &mut adapter,
        &[result(&new, &json!({"sessionId": "sess-1"}))],
    );
    let drained = drain(&mut adapter);
    let sent: Vec<_> = drained
        .writes
        .iter()
        .map(|(id, message)| (id.as_ref().unwrap().as_str(), message["method"].as_str()))
        .collect();
    assert_eq!(
        sent,
        [
            ("cmd-1", Some("session/prompt")),
            ("cmd-2", Some("session/cancel")),
        ]
    );
    assert_eq!(adapter.held_commands(), []);
}

#[test]
fn a_message_for_a_session_that_never_opened_fails_with_the_reason() {
    let mut adapter = adapter(new_session());
    adapter.handle_command(Command::prompt_text(CommandId::new("cmd-1"), "hello"));
    for _ in 0..2 {
        let drained = drain(&mut adapter);
        let [(None, initialize)] = drained.writes.as_slice() else {
            panic!("{drained:?}");
        };
        feed(&mut adapter, &[error(initialize, -32000, "sign in first")]);
    }
    let error = "The Harness can't be driven: sign in first";
    let failed_turn = |command_id| {
        [
            turn_started(),
            user_message(Some(command_id), "hello"),
            turn_finished(failed(error)),
        ]
    };
    let drained = drain(&mut adapter);
    assert_eq!(drained.events[1..], failed_turn("cmd-1"));
    assert_eq!(drained.exits, [error]);
    assert_eq!(adapter.held_commands(), []);

    adapter.handle_command(Command::prompt_text(CommandId::new("cmd-2"), "hello"));
    assert_eq!(events(&mut adapter), failed_turn("cmd-2"));
}

#[test]
fn v2_state_updates_start_and_end_a_turn_and_ids_anchor_its_messages() {
    let mut adapter = ready(&v2_agent());
    let prompt = prompt(&mut adapter, "cmd-1", "hello");
    assert_eq!(
        prompt["params"],
        json!({
            "sessionId": "sess-1",
            "prompt": [{"type": "text", "text": "hello"}],
            "idempotencyKey": "cmd-1",
        })
    );
    feed(
        &mut adapter,
        &[
            result(&prompt, &json!({"messageId": "user-1"})),
            update(&json!({
                "sessionUpdate": "user_message",
                "messageId": "user-1",
                "content": [{"type": "text", "text": "hello"}],
            })),
            state("running"),
            state("running"),
            chunk_of("think-1", "agent_thought_chunk", "Hm"),
            chunk_of("agent-1", "agent_message_chunk", "Hi"),
            state("requires_action"),
            chunk_of("agent-1", "agent_message_chunk", " there"),
            idle("end_turn"),
            idle("end_turn"),
        ],
    );
    let expected = [
        anchored("user-1", vec![user_message(Some("cmd-1"), "hello")]),
        vec![turn_started()],
        anchored("think-1", reasoning("think-1", &["Hm"])),
        anchored("agent-1", message("agent-1", &["Hi", " there"])),
        vec![turn_finished(TurnOutcome::Completed)],
    ];
    assert_eq!(events(&mut adapter), expected.concat());
}

#[test]
fn a_v2_prompt_can_be_answered_after_its_turn_is_over() {
    let mut adapter = ready(&v2_agent());
    let prompt = prompt(&mut adapter, "cmd-1", "/clear");
    feed(
        &mut adapter,
        &[
            state("running"),
            chunk_of("user-1", "user_message_chunk", "/clear"),
            idle("end_turn"),
        ],
    );
    // The Turn isn't over before it is known whose message is in it.
    assert_eq!(events(&mut adapter), [turn_started()]);
    feed(
        &mut adapter,
        &[result(&prompt, &json!({"messageId": "user-1"}))],
    );
    let expected = [
        anchored("user-1", vec![user_message(Some("cmd-1"), "/clear")]),
        vec![turn_finished(TurnOutcome::Completed)],
    ];
    assert_eq!(events(&mut adapter), expected.concat());
}

#[test]
fn a_v2_turn_waits_for_the_answer_to_the_prompt_that_started_it() {
    let mut adapter = ready(&v2_agent());
    let first = prompt(&mut adapter, "cmd-1", "hello");
    feed(&mut adapter, &[state("running"), idle("end_turn")]);
    assert_eq!(events(&mut adapter), [turn_started()]);
    feed(
        &mut adapter,
        &[
            result(&first, &json!({"messageId": "user-1"})),
            chunk_of("user-1", "user_message_chunk", "hello"),
        ],
    );
    let expected = [
        anchored("user-1", vec![user_message(Some("cmd-1"), "hello")]),
        vec![turn_finished(TurnOutcome::Completed)],
    ];
    assert_eq!(events(&mut adapter), expected.concat());

    // A prompt sent during a Turn doesn't hold up its end. The agent may not have seen it yet.
    feed(&mut adapter, &[state("running")]);
    prompt_during(&mut adapter);
    feed(&mut adapter, &[idle("end_turn")]);
    assert_eq!(
        events(&mut adapter),
        [turn_finished(TurnOutcome::Completed)]
    );
}

#[test]
fn a_v2_user_message_nobody_here_sent_is_reported_without_a_command() {
    let mut adapter = ready(&v2_agent());
    feed(
        &mut adapter,
        &[
            chunk_of("user-9", "user_message_chunk", "from "),
            // Not about any message, so this one can still go on.
            update(&json!({"sessionUpdate": "usage_update", "size": 200_000})),
            chunk_of("user-9", "user_message_chunk", "elsewhere"),
            state("running"),
            idle("cancelled"),
        ],
    );
    let from_elsewhere = Event::new(EventKind::UserMessage {
        command_id: None,
        content: vec![ContentBlock::text("from "), ContentBlock::text("elsewhere")],
    });
    let expected = [
        anchored("user-9", vec![from_elsewhere]),
        vec![turn_started(), turn_finished(TurnOutcome::Interrupted)],
    ];
    assert_eq!(events(&mut adapter), expected.concat());
}

#[test]
fn a_v2_prompt_the_agent_refuses_is_settled_without_ending_the_running_turn() {
    let mut adapter = ready(&v2_agent());
    let first = prompt(&mut adapter, "cmd-1", "hello");
    feed(&mut adapter, &[error(&first, -32602, "too long")]);
    assert_eq!(
        events(&mut adapter),
        [
            turn_started(),
            user_message(Some("cmd-1"), "hello"),
            turn_finished(failed("too long")),
        ]
    );

    feed(&mut adapter, &[state("running")]);
    let second = prompt_during(&mut adapter);
    feed(&mut adapter, &[error(&second, -32602, "too long")]);
    assert_eq!(
        events(&mut adapter),
        [
            user_message(Some("cmd-2"), "more"),
            Event::new(EventKind::Notice {
                level: NoticeLevel::Error,
                text: "too long".to_owned(),
            }),
        ]
    );
    feed(&mut adapter, &[idle("end_turn")]);
    assert_eq!(
        events(&mut adapter),
        [turn_finished(TurnOutcome::Completed)]
    );
}

#[test]
fn a_v2_prompt_refused_after_an_interrupt_still_says_why() {
    let mut adapter = ready(&v2_agent());
    feed(&mut adapter, &[state("running")]);
    assert_eq!(events(&mut adapter), [turn_started()]);
    interrupt(&mut adapter);
    // The interrupt doesn't cover what is sent after it.
    let later = prompt(&mut adapter, "cmd-2", "more");
    feed(
        &mut adapter,
        &[error(&later, -32602, "too long"), idle("cancelled")],
    );
    assert_eq!(
        events(&mut adapter),
        [
            user_message(Some("cmd-2"), "more"),
            Event::new(EventKind::Notice {
                level: NoticeLevel::Error,
                text: "too long".to_owned(),
            }),
            turn_finished(TurnOutcome::Interrupted),
        ]
    );

    // What it does cover is cancelled, which is no error.
    let covered = prompt(&mut adapter, "cmd-3", "again");
    interrupt(&mut adapter);
    feed(
        &mut adapter,
        &[error(&covered, -32800, "Request cancelled")],
    );
    assert_eq!(
        events(&mut adapter),
        [
            turn_started(),
            user_message(Some("cmd-3"), "again"),
            turn_finished(TurnOutcome::Interrupted),
        ]
    );
}

#[test]
fn a_v1_prompt_during_another_ones_turn_waits_for_its_own() {
    let mut adapter = ready(&v1_agent());
    let first = prompt(&mut adapter, "cmd-1", "hello");
    feed(&mut adapter, &[chunk("agent_message_chunk", "Hi")]);
    events(&mut adapter);
    adapter.handle_command(Command::prompt_text(CommandId::new("cmd-2"), "more"));
    assert_eq!(drain(&mut adapter).writes, []);
    assert_eq!(adapter.held_commands(), [CommandId::new("cmd-2")]);

    feed(
        &mut adapter,
        &[
            chunk("agent_message_chunk", " there"),
            result(&first, &json!({"stopReason": "end_turn"})),
        ],
    );
    let drained = drain(&mut adapter);
    let message_id = MessageId::new("message-1");
    assert_eq!(
        drained.events,
        [
            Event::new(EventKind::AssistantTextDelta {
                message_id: message_id.clone(),
                delta: " there".to_owned(),
            }),
            Event::new(EventKind::AssistantMessageFinished { message_id }),
            turn_finished(TurnOutcome::Completed),
        ]
    );
    let [(_, second)] = drained.writes.as_slice() else {
        panic!("expected the message, got {:?}", drained.writes);
    };
    feed(&mut adapter, &[error(second, -32603, "busy")]);
    assert_eq!(
        events(&mut adapter),
        [
            turn_started(),
            user_message(Some("cmd-2"), "more"),
            turn_finished(failed("busy")),
        ]
    );
}

/// Sends `cmd-2` while a Turn that just started runs.
fn prompt_during(adapter: &mut AcpAdapter) -> Value {
    assert_eq!(events(adapter), [turn_started()]);
    prompt(adapter, "cmd-2", "more")
}

#[test]
fn a_v2_turn_ends_as_its_stop_reason_says() {
    let outcome = |update: Value| {
        let mut adapter = ready(&v2_agent());
        feed(&mut adapter, &[state("running"), update]);
        match events(&mut adapter).pop().unwrap().kind {
            EventKind::TurnFinished { outcome } => outcome,
            other => panic!("{other:?}"),
        }
    };
    assert_eq!(outcome(state("idle")), TurnOutcome::Completed);
    assert_eq!(outcome(idle("cancelled")), TurnOutcome::Interrupted);
    assert_eq!(
        outcome(idle("refusal")),
        failed("The Harness refused to continue")
    );
    assert_eq!(
        outcome(idle("_budget")),
        failed("The Harness stopped: _budget")
    );
    let error = json!({
        "sessionUpdate": "state_update", "state": "idle", "stopReason": "error",
        "error": {"code": -32603, "message": "overloaded"},
    });
    assert_eq!(outcome(update(&error)), failed("overloaded"));
}

#[test]
fn a_snapshot_while_resuming_is_reported_after_the_session() {
    let (mut adapter, resume) = resume_with(&v2_agent());
    feed(
        &mut adapter,
        &[state("running"), result(&resume, &json!({}))],
    );
    let events = events(&mut adapter);
    assert!(matches!(events[0].kind, EventKind::SessionStarted { .. }));
    assert_eq!(events[1..], [turn_started()]);
}

#[test]
fn the_conversation_v1_replays_while_loading_is_left_out() {
    let (mut adapter, load) = resume_with(&v1_agent());
    feed(
        &mut adapter,
        &[
            chunk("user_message_chunk", "old question"),
            chunk("agent_message_chunk", "old answer"),
            result(&load, &Value::Null),
        ],
    );
    let events = events(&mut adapter);
    assert!(
        matches!(
            events.as_slice(),
            [Event {
                kind: EventKind::SessionStarted { .. },
                ..
            }]
        ),
        "{events:?}"
    );
}

#[test]
fn the_end_of_the_output_settles_everything_that_is_open() {
    let mut adapter = ready(&v1_agent());
    prompt(&mut adapter, "cmd-1", "hello");
    feed(
        &mut adapter,
        &[
            update(&json!({
                "sessionUpdate": "tool_call", "toolCallId": "call-1", "title": "Run it",
                "kind": "execute", "status": "in_progress",
            })),
            chunk("agent_message_chunk", "Mean"),
        ],
    );
    events(&mut adapter);
    // The last line has no newline.
    let last = chunk("agent_message_chunk", "while").to_string();
    adapter.feed_output(OutputStream::Stdout, last.as_bytes());
    adapter.finish_output(OutputStream::Stdout);
    let message_id = MessageId::new("message-1");
    assert_eq!(
        events(&mut adapter),
        [
            Event::new(EventKind::AssistantTextDelta {
                message_id: message_id.clone(),
                delta: "while".to_owned(),
            }),
            Event::new(EventKind::AssistantMessageFinished { message_id }),
            call_finished("call-1", ToolCallStatus::Failed, None),
            turn_finished(failed(
                "The Harness's output ended before the Turn finished"
            )),
        ]
    );
}

#[test]
fn a_user_message_that_is_the_last_thing_in_the_output_is_still_reported() {
    let mut adapter = ready(&v2_agent());
    feed(
        &mut adapter,
        &[chunk_of("user-9", "user_message_chunk", "from elsewhere")],
    );
    adapter.finish_output(OutputStream::Stdout);
    assert_eq!(
        events(&mut adapter),
        anchored("user-9", vec![user_message(None, "from elsewhere")])
    );
}

fn call_finished(id: &str, status: ToolCallStatus, result: Option<Value>) -> Event {
    Event::new(EventKind::ToolCallFinished {
        call_id: ToolCallId::new(id),
        status,
        result,
        images: Vec::new(),
    })
}

fn output(id: &str, delta: &str) -> Event {
    Event::new(EventKind::ToolOutputDelta {
        call_id: ToolCallId::new(id),
        delta: delta.to_owned(),
    })
}

// --- Tool calls ---------------------------------------------------------------------------

/// A v1 session in the middle of a Turn.
fn working_v1() -> (AcpAdapter, Value) {
    let mut adapter = ready(&v1_agent());
    let prompt = prompt(&mut adapter, "cmd-1", "hello");
    feed(&mut adapter, &[chunk("agent_message_chunk", "Looking")]);
    events(&mut adapter);
    (adapter, prompt)
}

/// A v2 session in the middle of a Turn.
fn working_v2() -> AcpAdapter {
    let mut adapter = ready(&v2_agent());
    feed(&mut adapter, &[state("running")]);
    assert_eq!(events(&mut adapter), [turn_started()]);
    adapter
}

fn text_content(text: &str) -> Value {
    json!({"type": "content", "content": {"type": "text", "text": text}})
}

#[test]
fn a_v1_tool_call_is_reported_once_it_runs_and_its_output_as_it_grows() {
    let (mut adapter, _) = working_v1();
    // The input is still streaming.
    feed(
        &mut adapter,
        &[update(&json!({
            "sessionUpdate": "tool_call", "toolCallId": "call-1", "title": "Terminal",
            "kind": "execute", "status": "pending", "rawInput": {"command": "car"},
        }))],
    );
    assert_eq!(events(&mut adapter), []);

    feed(
        &mut adapter,
        &[
            update(&json!({
                "sessionUpdate": "tool_call_update", "toolCallId": "call-1",
                "title": "cargo test", "name": "Bash", "rawInput": {"command": "cargo test"},
            })),
            // v1 sends the whole output again with every addition.
            update(&json!({
                "sessionUpdate": "tool_call_update", "toolCallId": "call-1",
                "status": "in_progress", "content": [text_content("one\n")],
            })),
            update(&json!({
                "sessionUpdate": "tool_call_update", "toolCallId": "call-1",
                "content": [text_content("one\ntwo\n")],
            })),
            update(&json!({
                "sessionUpdate": "tool_call_update", "toolCallId": "call-1",
                "status": "completed", "content": [text_content("one\ntwo\n")],
                "rawOutput": {"exitCode": 0},
            })),
            // Too late.
            update(&json!({
                "sessionUpdate": "tool_call_update", "toolCallId": "call-1", "title": "done",
            })),
        ],
    );
    assert_eq!(
        events(&mut adapter),
        [
            Event::new(EventKind::AssistantMessageFinished {
                message_id: MessageId::new("message-1"),
            }),
            Event::new(EventKind::ToolCallStarted {
                call_id: ToolCallId::new("call-1"),
                tool_name: "Bash".to_owned(),
                tool_kind: ToolKind::Command,
                input: json!({"command": "cargo test"}),
                title: "cargo test".to_owned(),
            }),
            output("call-1", "one\n"),
            output("call-1", "two\n"),
            call_finished(
                "call-1",
                ToolCallStatus::Completed,
                Some(json!({"exitCode": 0}))
            ),
        ]
    );
}

#[test]
fn a_tool_calls_diff_is_its_result_and_replaced_output_is_shown_in_full() {
    let mut adapter = working_v2();
    let diff = json!({
        "type": "diff",
        "changes": [{"operation": "modify", "path": "/work/a.rs"}],
    });
    feed(
        &mut adapter,
        &[
            update(&json!({
                "sessionUpdate": "tool_call_update", "toolCallId": "call-1", "kind": "edit",
                "title": "Edit a.rs", "status": "in_progress",
                "content": [text_content("Editing")],
            })),
            update(&json!({
                "sessionUpdate": "tool_call_content_chunk", "toolCallId": "call-1",
                "content": text_content("..."),
            })),
            update(&json!({
                "sessionUpdate": "tool_call_update", "toolCallId": "call-1",
                "status": "failed", "content": [text_content("No such file"), diff],
            })),
        ],
    );
    assert_eq!(
        events(&mut adapter),
        [
            Event::new(EventKind::ToolCallStarted {
                call_id: ToolCallId::new("call-1"),
                // The agent didn't name the tool.
                tool_name: "edit".to_owned(),
                tool_kind: ToolKind::Edit,
                input: Value::Null,
                title: "Edit a.rs".to_owned(),
            }),
            output("call-1", "Editing"),
            output("call-1", "..."),
            output("call-1", "\nNo such file"),
            call_finished("call-1", ToolCallStatus::Failed, Some(json!([diff]))),
        ]
    );
}

#[test]
fn a_v2_message_that_goes_on_after_a_tool_call_gets_another_part() {
    let mut adapter = working_v2();
    let call = json!({
        "sessionUpdate": "tool_call_update", "toolCallId": "call-1", "title": "Read",
        "kind": "read", "status": "completed",
    });
    let whole = |text: &str| {
        update(&json!({
            "sessionUpdate": "agent_message", "messageId": "agent-1",
            "content": [{"type": "text", "text": text}],
        }))
    };
    feed(
        &mut adapter,
        &[
            chunk_of("agent-1", "agent_message_chunk", "First"),
            update(&call),
            whole("First, second"),
            whole("First, second"),
            // The agent takes it back, which events can't.
            whole("Neither"),
            idle("end_turn"),
        ],
    );
    let started = |call_id: &str| {
        Event::new(EventKind::ToolCallStarted {
            call_id: ToolCallId::new(call_id),
            tool_name: "read".to_owned(),
            tool_kind: ToolKind::Read,
            input: Value::Null,
            title: "Read".to_owned(),
        })
    };
    let expected = [
        anchored("agent-1", message("agent-1", &["First"])),
        vec![
            started("call-1"),
            call_finished("call-1", ToolCallStatus::Completed, None),
        ],
        anchored("agent-1", message("agent-1#2", &[", second"])),
        anchored("agent-1", message("agent-1#3", &["Neither"])),
        vec![turn_finished(TurnOutcome::Completed)],
    ];
    assert_eq!(events(&mut adapter), expected.concat());
}

#[test]
fn a_v2_terminals_output_belongs_to_the_call_that_shows_it() {
    let mut adapter = working_v2();
    let terminal = json!({"type": "terminal", "terminalId": "term-1"});
    let output_chunk = |data: &str| {
        update(&json!({
            "sessionUpdate": "terminal_output_chunk", "terminalId": "term-1", "data": data,
        }))
    };
    feed(
        &mut adapter,
        &[
            // "ok ", and the first byte of a check mark, before any call shows the terminal.
            output_chunk("b2sg4g=="),
            update(&json!({
                "sessionUpdate": "tool_call_update", "toolCallId": "call-1", "kind": "execute",
                "title": "cargo test", "status": "in_progress", "content": [terminal],
            })),
            output_chunk("nJM="),
            // The whole output, with "\n" more.
            update(&json!({
                "sessionUpdate": "terminal_update", "terminalId": "term-1",
                "output": {"data": "b2sg4pyTCg=="}, "exitStatus": {"exitCode": 0},
            })),
            update(&json!({
                "sessionUpdate": "tool_call_update", "toolCallId": "call-1",
                "status": "completed",
            })),
            output_chunk("bGF0ZQ=="),
        ],
    );
    let events = events(&mut adapter);
    assert!(matches!(events[0].kind, EventKind::ToolCallStarted { .. }));
    assert_eq!(
        events[1..],
        [
            output("call-1", "ok "),
            output("call-1", "\u{2713}"),
            output("call-1", "\n"),
            call_finished("call-1", ToolCallStatus::Completed, Some(json!([terminal]))),
        ]
    );
}

#[test]
fn calls_go_on_after_a_turn_whose_end_does_not_say_what_is_in_the_background() {
    let mut adapter = working_v2();
    let call = |status: &str| {
        update(&json!({
            "sessionUpdate": "tool_call_update", "toolCallId": "call-1", "title": "Watch",
            "status": status,
        }))
    };
    feed(&mut adapter, &[call("in_progress"), idle("end_turn")]);
    assert_eq!(
        events(&mut adapter)[1..],
        [turn_finished(TurnOutcome::Completed)]
    );
    feed(&mut adapter, &[call("completed")]);
    assert_eq!(
        events(&mut adapter),
        [call_finished("call-1", ToolCallStatus::Completed, None)]
    );
}

#[test]
fn a_call_goes_on_while_its_terminal_is_in_the_background() {
    let mut adapter = working_v2();
    let terminal = json!({"type": "terminal", "terminalId": "term-1"});
    let idle_with = |background: Value| {
        update(&json!({
            "sessionUpdate": "state_update", "state": "idle", "background": background,
        }))
    };
    feed(
        &mut adapter,
        &[
            update(&json!({
                "sessionUpdate": "tool_call_update", "toolCallId": "call-1", "title": "Serve",
                "status": "in_progress", "content": [terminal],
            })),
            idle_with(json!([terminal])),
            update(&json!({
                "sessionUpdate": "terminal_output_chunk", "terminalId": "term-1", "data": "b2s=",
            })),
        ],
    );
    assert_eq!(
        events(&mut adapter)[1..],
        [
            Event::new(EventKind::BackgroundWorkChanged {
                report: BackgroundWorkReport::Reported {
                    entries: vec![BackgroundWork {
                        id: BackgroundWorkId::new("term-1"),
                        kind: BackgroundWorkKind::Command,
                        description: "Serve".to_owned(),
                        started_at: None,
                    }],
                },
            }),
            turn_finished(TurnOutcome::Completed),
            output("call-1", "ok"),
        ]
    );
    // The terminal is gone, and nobody said how the call went.
    feed(&mut adapter, &[idle_with(json!([]))]);
    assert_eq!(
        events(&mut adapter),
        [
            call_finished("call-1", ToolCallStatus::Failed, Some(json!([terminal]))),
            Event::new(EventKind::BackgroundWorkChanged {
                report: BackgroundWorkReport::Reported {
                    entries: Vec::new(),
                },
            }),
        ]
    );
}

#[test]
fn updates_that_come_after_their_turn_repeat_nothing_and_leave_nothing_open() {
    let mut adapter = working_v2();
    let whole = |text: &str| {
        update(&json!({
            "sessionUpdate": "agent_message", "messageId": "agent-1",
            "content": [{"type": "text", "text": text}],
        }))
    };
    let call = json!({
        "sessionUpdate": "tool_call_update", "toolCallId": "call-1", "title": "Read",
        "status": "completed",
    });
    feed(
        &mut adapter,
        &[whole("Hi"), update(&call), idle("end_turn")],
    );
    events(&mut adapter);

    feed(&mut adapter, &[whole("Hi there")]);
    assert_eq!(
        events(&mut adapter),
        anchored("agent-1", message("agent-1#2", &[" there"]))
    );
    feed(
        &mut adapter,
        &[state("running"), whole("Hi there"), update(&call)],
    );
    assert_eq!(events(&mut adapter), [turn_started()]);
}

#[test]
fn a_turns_end_fails_its_open_calls_but_not_those_in_the_background() {
    let mut adapter = working_v2();
    let call = |id: &str, status: &str| {
        update(&json!({
            "sessionUpdate": "tool_call_update", "toolCallId": id, "title": id, "status": status,
        }))
    };
    feed(
        &mut adapter,
        &[
            call("watch", "in_progress"),
            call("stuck", "in_progress"),
            update(&json!({
                "sessionUpdate": "state_update", "state": "idle", "stopReason": "end_turn",
                "background": [{"type": "tool_call", "toolCallId": "watch"}],
            })),
        ],
    );
    assert_eq!(
        events(&mut adapter)[2..],
        [
            call_finished("stuck", ToolCallStatus::Failed, None),
            Event::new(EventKind::BackgroundWorkChanged {
                report: BackgroundWorkReport::Reported {
                    entries: vec![BackgroundWork {
                        id: BackgroundWorkId::new("watch"),
                        kind: BackgroundWorkKind::Other,
                        description: "watch".to_owned(),
                        started_at: None,
                    }],
                },
            }),
            turn_finished(TurnOutcome::Completed),
        ]
    );
    feed(&mut adapter, &[call("watch", "completed")]);
    assert_eq!(
        events(&mut adapter),
        [call_finished("watch", ToolCallStatus::Completed, None)]
    );
}

// --- Attachments --------------------------------------------------------------------------

fn image() -> Value {
    json!({"type": "image", "mimeType": "image/png", "data": "iVBORw0KGgo="})
}

fn prompt_with(attachment: Attachment) -> Command {
    let content = vec![
        ContentBlock::text("look"),
        ContentBlock::attachment(attachment),
    ];
    Command::prompt(CommandId::new("cmd-1"), content)
}

#[test]
fn a_file_is_linked_since_every_agent_takes_links() {
    for agent in [v1_agent(), v2_agent()] {
        let file = Attachment::path_with_media_type("/work/a b\u{e9}.png", "image/png");
        let prompt = send(&mut ready(&agent), prompt_with(file));
        assert_eq!(
            prompt["params"]["prompt"],
            json!([
                {"type": "text", "text": "look"},
                {
                    "type": "resource_link",
                    "name": "a b\u{e9}.png",
                    "uri": "file:///work/a%20b%C3%A9.png",
                    "mimeType": "image/png",
                },
            ])
        );
    }
}

#[test]
fn a_native_block_is_sent_only_to_an_agent_that_takes_its_kind() {
    let mut v1 = v1_agent();
    v1["agentCapabilities"]["promptCapabilities"] = json!({"image": true});
    let mut v2 = v2_agent();
    v2["capabilities"]["session"]["prompt"] = json!({"image": {}});
    for agent in [&v1, &v2] {
        let prompt = send(&mut ready(agent), prompt_with(Attachment::native(image())));
        assert_eq!(prompt["params"]["prompt"][1], image());
    }

    let audio = json!({"type": "audio", "mimeType": "audio/wav", "data": "UklGRg=="});
    let file = json!({"type": "resource", "resource": {"uri": "file:///a", "text": "a"}});
    let claudes = json!({"type": "document", "source": {}});
    for agent in [&v1, &v2] {
        for (block, reason) in [
            (&audio, "doesn't take audio"),
            (&file, "doesn't take embedded files"),
            (&claudes, "isn't a kind of ACP content"),
        ] {
            let mut adapter = ready(agent);
            adapter.handle_command(prompt_with(Attachment::native(block.clone())));
            // Nothing is sent, so the message has a Turn that says why.
            let events = events(&mut adapter);
            let [started, message, finished] = events.as_slice() else {
                panic!("{events:?}");
            };
            assert_eq!(*started, turn_started());
            assert!(
                matches!(&message.kind, EventKind::UserMessage { command_id: Some(id), .. }
                if id.as_str() == "cmd-1")
            );
            assert!(
                matches!(&finished.kind, EventKind::TurnFinished {
                    outcome: TurnOutcome::Failed { error },
                } if error.contains(reason)),
                "{finished:?}"
            );
        }
    }
}

#[test]
fn a_file_is_encoded_only_for_an_agent_that_takes_its_kind() {
    let mut agent = v2_agent();
    agent["capabilities"]["session"]["prompt"] = json!({"image": {}});
    let mut adapter = ready(&agent);
    let encoded = adapter.native_attachment("image/png", b"\x89PNG\r\n\x1a\n");
    let encoded = encoded.expect("the agent takes images");
    let prompt = send(&mut adapter, prompt_with(encoded));
    assert_eq!(prompt["params"]["prompt"][1], image());

    assert_eq!(adapter.native_attachment("audio/wav", b"RIFF"), None);
    assert_eq!(adapter.native_attachment("text/plain", b"hi"), None);
    assert_eq!(ready(&v1_agent()).native_attachment("image/png", b""), None);
}

#[test]
fn what_an_agent_takes_is_known_once_it_has_answered_initialize() {
    assert!(ready(&v1_agent()).knows_native_attachments());
    assert!(!adapter(HeadlessSession::New { session_id: None }).knows_native_attachments());
}

// --- Usage --------------------------------------------------------------------------------

struct Usage {
    input: u64,
    cache_read: u64,
    cache_write: u64,
    output: u64,
    model: &'static str,
    cost_nanos: Option<u64>,
}

impl Usage {
    fn event(self) -> Event {
        Event::new(EventKind::TurnUsage {
            input_tokens: self.input,
            cache_read_tokens: self.cache_read,
            cache_write_tokens: self.cache_write,
            output_tokens: self.output,
            model: self.model.to_owned(),
            cost: self.cost_nanos.map(|nanos| Cost {
                nanos,
                currency: "USD".to_owned(),
            }),
            speed: None,
        })
    }
}

fn usage_update(used: u64, cost: f64) -> Value {
    update(&json!({
        "sessionUpdate": "usage_update", "used": used, "size": 200_000,
        "cost": {"amount": cost, "currency": "USD"},
    }))
}

fn context_usage(used_tokens: u64) -> Event {
    Event::new(EventKind::ContextUsage {
        used_tokens,
        window_tokens: Some(200_000),
    })
}

#[test]
fn a_v1_turns_usage_has_its_own_share_of_the_running_cost_and_the_sessions_model() {
    let mut adapter = adapter(new_session());
    let initialize = written(&mut adapter);
    feed(&mut adapter, &[result(&initialize, &v1_agent())]);
    let new = written(&mut adapter);
    let session = json!({
        "sessionId": "sess-1",
        "configOptions": [{
            "id": "model", "name": "Model", "category": "model", "type": "select",
            "currentValue": "big-1", "options": [{"value": "big-1", "name": "Big"}],
        }],
    });
    feed(&mut adapter, &[result(&new, &session)]);
    events(&mut adapter);

    let first = prompt(&mut adapter, "cmd-1", "hello");
    feed(
        &mut adapter,
        &[
            usage_update(1_000, 0.25),
            result(
                &first,
                &json!({
                    "stopReason": "end_turn",
                    // The cached tokens are counted apart from the input.
                    "usage": {
                        "totalTokens": 1_075, "inputTokens": 20, "outputTokens": 55,
                        "cachedReadTokens": 900, "cachedWriteTokens": 100,
                    },
                }),
            ),
        ],
    );
    let usage = Usage {
        input: 20,
        cache_read: 900,
        cache_write: 100,
        output: 55,
        model: "big-1",
        cost_nanos: Some(250_000_000),
    };
    assert_eq!(
        events(&mut adapter),
        [
            turn_started(),
            user_message(Some("cmd-1"), "hello"),
            context_usage(1_000),
            usage.event(),
            turn_finished(TurnOutcome::Completed),
        ]
    );

    let second = prompt(&mut adapter, "cmd-2", "again");
    feed(
        &mut adapter,
        &[
            chunk("agent_message_chunk", "Hi"),
            usage_update(2_000, 0.75),
            result(
                &second,
                &json!({
                    "stopReason": "end_turn",
                    // The cached tokens are part of the input, and the reasoning of the output.
                    "usage": {
                        "totalTokens": 1_100, "inputTokens": 1_000, "outputTokens": 100,
                        "cachedReadTokens": 900, "thoughtTokens": 40,
                    },
                }),
            ),
        ],
    );
    let usage = Usage {
        input: 100,
        cache_read: 900,
        cache_write: 0,
        output: 100,
        model: "big-1",
        cost_nanos: Some(500_000_000),
    };
    let events = events(&mut adapter);
    assert_eq!(events[events.len() - 2], usage.event());
}

#[test]
fn a_v2_turns_usage_is_the_sum_of_its_model_calls_or_what_its_end_says() {
    let mut adapter = working_v2();
    let call = |input: u64, output: u64| {
        update(&json!({
            "sessionUpdate": "token_usage", "model": "big-2",
            "usage": {
                "totalTokens": input + output, "inputTokens": input, "outputTokens": output,
            },
        }))
    };
    feed(
        &mut adapter,
        &[call(100, 10), call(200, 20), idle("end_turn")],
    );
    let usage = Usage {
        input: 300,
        cache_read: 0,
        cache_write: 0,
        output: 30,
        model: "big-2",
        cost_nanos: None,
    };
    assert_eq!(
        events(&mut adapter),
        [usage.event(), turn_finished(TurnOutcome::Completed)]
    );

    feed(
        &mut adapter,
        &[
            state("running"),
            update(&json!({
                "sessionUpdate": "state_update", "state": "idle", "stopReason": "end_turn",
                "usage": {
                    "totalTokens": 160, "inputTokens": 100, "outputTokens": 10,
                    "thoughtTokens": 50,
                },
            })),
        ],
    );
    let usage = Usage {
        input: 100,
        cache_read: 0,
        cache_write: 0,
        output: 60,
        // Neither the agent nor the session says which model it was.
        model: "",
        cost_nanos: None,
    };
    assert_eq!(events(&mut adapter)[1], usage.event());
}

#[test]
fn a_first_message_the_agent_never_took_does_not_hide_what_the_next_turn_cost() {
    // The adapter doesn't send it.
    let mut unsent = ready(&v1_agent());
    unsent.handle_command(prompt_with(Attachment::native(image())));
    // The agent refuses it.
    let mut refused = [ready(&v1_agent()), ready(&v2_agent())];
    for adapter in &mut refused {
        let first = prompt(adapter, "cmd-1", "hello");
        feed(adapter, &[error(&first, -32602, "too long")]);
    }
    let [refused_v1, refused_v2] = refused;

    let usage = json!({"totalTokens": 3, "inputTokens": 1, "outputTokens": 2});
    let turn_usage = Usage {
        input: 1,
        cache_read: 0,
        cache_write: 0,
        output: 2,
        model: "",
        cost_nanos: Some(250_000_000),
    }
    .event();
    for mut adapter in [unsent, refused_v1] {
        events(&mut adapter);
        let prompt = prompt(&mut adapter, "cmd-2", "again");
        let answer = json!({"stopReason": "end_turn", "usage": usage});
        feed(
            &mut adapter,
            &[usage_update(1_000, 0.25), result(&prompt, &answer)],
        );
        assert!(events(&mut adapter).contains(&turn_usage));
    }

    let mut adapter = refused_v2;
    events(&mut adapter);
    let token_usage = json!({"sessionUpdate": "token_usage", "usage": usage});
    feed(
        &mut adapter,
        &[
            state("running"),
            usage_update(1_000, 0.25),
            update(&token_usage),
            idle("end_turn"),
        ],
    );
    assert!(events(&mut adapter).contains(&turn_usage));
}

#[test]
fn a_message_that_is_not_sent_leaves_the_calls_in_the_background_alone() {
    let mut adapter = working_v2();
    let call = |status: &str| {
        update(&json!({
            "sessionUpdate": "tool_call_update", "toolCallId": "watch", "title": "Watch",
            "status": status,
        }))
    };
    let background = json!([{"type": "tool_call", "toolCallId": "watch"}]);
    let idle = update(&json!({
        "sessionUpdate": "state_update", "state": "idle", "background": background,
    }));
    feed(&mut adapter, &[call("in_progress"), idle]);
    events(&mut adapter);

    adapter.handle_command(prompt_with(Attachment::native(image())));
    assert_eq!(events(&mut adapter).len(), 3, "only the message's own Turn");
    feed(&mut adapter, &[call("completed")]);
    assert_eq!(
        events(&mut adapter),
        [call_finished("watch", ToolCallStatus::Completed, None)]
    );
}

#[test]
fn a_resumed_sessions_earlier_cost_is_not_taken_for_the_first_turns() {
    let (mut adapter, load) = resume_with(&v1_agent());
    feed(&mut adapter, &[result(&load, &json!({}))]);
    events(&mut adapter);
    let mut cost = |number: u32, total: f64| {
        let prompt = prompt(&mut adapter, &format!("cmd-{number}"), "hello");
        let usage = json!({"totalTokens": 3, "inputTokens": 1, "outputTokens": 2});
        let answer = json!({"stopReason": "end_turn", "usage": usage});
        feed(
            &mut adapter,
            &[
                chunk("agent_message_chunk", "Hi"),
                usage_update(1_000, total),
                result(&prompt, &answer),
            ],
        );
        let usage = events(&mut adapter)
            .into_iter()
            .find_map(|event| match event.kind {
                EventKind::TurnUsage { cost, .. } => Some(cost),
                _ => None,
            });
        usage.unwrap().map(|cost| cost.nanos)
    };
    assert_eq!(cost(1, 5.0), None);
    assert_eq!(cost(2, 5.5), Some(500_000_000));
}

// --- Everything else ----------------------------------------------------------------------

#[test]
fn what_the_adapter_does_not_know_is_reported_as_unrecognized() {
    let unrecognized = |adapter: &mut AcpAdapter, message: &Value| {
        feed(adapter, std::slice::from_ref(message));
        match events(adapter).pop().map(|event| event.kind) {
            Some(EventKind::Unrecognized { wire_type, .. }) => wire_type,
            other => panic!("{message}: {other:?}"),
        }
    };
    for agent in [v1_agent(), v2_agent()] {
        let adapter = &mut ready(&agent);
        for (message, wire_type) in [
            (json!("log line"), None),
            (json!({"jsonrpc": "2.0", "id": 99, "result": {}}), None),
            (
                json!({"jsonrpc": "2.0", "method": "_vendor/ping"}),
                Some("_vendor/ping"),
            ),
            (
                update(&json!({"sessionUpdate": "_mood", "mood": "good"})),
                Some("session/update/_mood"),
            ),
            (
                update(&json!({
                    "sessionUpdate": "agent_message_chunk", "messageId": "m", "content": image(),
                })),
                Some("session/update/agent_message_chunk/image"),
            ),
        ] {
            assert_eq!(unrecognized(adapter, &message).as_deref(), wire_type);
        }
        // JavaScript can cut a character of two UTF-16 units in half.
        adapter.feed_output(
            OutputStream::Stdout,
            br#"{"jsonrpc":"2.0","method":"_vendor/\ud83d"}"#,
        );
        adapter.feed_output(OutputStream::Stdout, b"\n");
        assert!(matches!(
            &events(adapter)[0].kind,
            EventKind::Unrecognized { wire_type: Some(method), .. } if method == "_vendor/\u{fffd}"
        ));
        adapter.feed_output(OutputStream::Stdout, b"Starting up...\n");
        assert_eq!(
            events(adapter),
            [Event::new(EventKind::Unrecognized {
                wire_type: None,
                raw: json!("Starting up..."),
            })]
        );
    }
}

#[test]
fn a_request_from_the_agent_is_refused_so_that_it_does_not_wait_forever() {
    let mut adapter = ready(&v1_agent());
    for id in [json!(7), json!("seven")] {
        let method = "fs/read_text_file";
        let params = json!({"sessionId": "sess-1", "path": "/work/a"});
        let request = json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params});
        feed(&mut adapter, std::slice::from_ref(&request));
        let drained = drain(&mut adapter);
        let [(None, answer)] = drained.writes.as_slice() else {
            panic!("{drained:?}");
        };
        assert_eq!(answer["id"], id);
        assert_eq!(answer["error"]["code"], -32601);
        assert_eq!(
            drained.events,
            [Event::new(EventKind::Unrecognized {
                wire_type: Some(method.to_owned()),
                raw: request,
            })]
        );
    }
}

#[test]
fn another_sessions_updates_are_not_taken_for_this_ones() {
    let mut adapter = working_v2();
    let content = json!({"type": "text", "text": "from the child"});
    let chunk =
        json!({"sessionUpdate": "agent_message_chunk", "messageId": "m", "content": content});
    let idle = json!({"sessionUpdate": "state_update", "state": "idle"});
    feed(
        &mut adapter,
        &[update_in("child-1", &chunk), update_in("child-1", &idle)],
    );
    assert_eq!(events(&mut adapter), []);
}

#[test]
fn an_agents_notice_reaches_the_user() {
    let mut adapter = ready(&v2_agent());
    let notice = json!({
        "sessionUpdate": "notice", "severity": "warning", "title": "MCP server down",
        "description": "docs didn't start",
    });
    feed(&mut adapter, &[update(&notice)]);
    assert_eq!(
        events(&mut adapter),
        [Event::new(EventKind::Notice {
            level: NoticeLevel::Warning,
            text: "MCP server down: docs didn't start".to_owned(),
        })]
    );
}

/// v1 can't withdraw a steer and never says when it read one. v2 can say both, but the adapter
/// doesn't steer yet.
#[test]
fn no_agent_withdraws_a_steer_or_reports_that_it_read_one() {
    for agent in [v1_agent(), v2_agent()] {
        let live = live_capabilities(&agent);
        assert!(!live.supports(Capability::WithdrawSteer));
        assert!(!live.supports(Capability::ReportsSteerRead));
        let mut adapter = ready(&agent);
        let steer = CommandId::new("cmd-1");
        let withdraw = CommandBody::WithdrawSteer { steer };
        adapter.handle_command(Command::new(CommandId::new("cmd-2"), withdraw));
        let events = events(&mut adapter);
        assert!(
            matches!(
                &events[..],
                [Event {
                    kind: EventKind::Notice { .. },
                    ..
                }]
            ),
            "{events:?}"
        );
    }
}

#[test]
fn a_command_the_adapter_does_not_support_writes_nothing_and_says_so() {
    let mut adapter = ready(&v2_agent());
    adapter.handle_command(Command::new(
        CommandId::new("cmd-1"),
        CommandBody::FreshSession,
    ));
    assert_eq!(
        events(&mut adapter),
        [Event::new(EventKind::Notice {
            level: NoticeLevel::Warning,
            text: "Stead can't do that with New Agent yet.".to_owned(),
        })]
    );
}

// --- Permissions & approvals --------------------------------------------------------------

fn round_trip(adapter: &AcpAdapter) -> AcpAdapter {
    let blob = adapter.save_state().unwrap();
    let bytes = blob.to_bytes().unwrap();
    let restored = StateBlob::from_bytes(&bytes).unwrap();
    AcpAdapter::restore_state(&restored).unwrap()
}

#[test]
fn v1_and_v2_permission_requests_start_pending_calls_and_survive_restarts() {
    // v1: pending tool call + session/request_permission with allow/deny options.
    let (mut v1, _) = working_v1();
    feed(
        &mut v1,
        &[
            update(&json!({
                "sessionUpdate": "tool_call", "toolCallId": "call-1", "title": "Run cargo",
                "kind": "execute", "status": "pending", "rawInput": {"command": "cargo test"},
            })),
            json!({
                "jsonrpc": "2.0", "id": 11, "method": "session/request_permission",
                "params": {
                    "sessionId": "sess-1",
                    "toolCall": {
                        "toolCallId": "call-1",
                        "title": "Run cargo test",
                        "kind": "execute",
                        "rawInput": {"command": "cargo test"},
                    },
                    "options": [
                        {"optionId": "allow-1", "name": "Allow once", "kind": "allow_once"},
                        {"optionId": "allow-all", "name": "Always allow", "kind": "allow_always"},
                        {"optionId": "deny-1", "name": "Deny", "kind": "reject_once"},
                        {"optionId": "deny-all", "name": "Never", "kind": "reject_always"},
                    ],
                },
            }),
        ],
    );
    let evs = events(&mut v1);
    let [_, started, asked] = evs.as_slice() else {
        panic!("expected message finished, call started, approval asked: {evs:?}");
    };
    assert!(matches!(
        &started.kind,
        EventKind::ToolCallStarted { call_id, .. } if call_id.as_str() == "call-1"
    ));
    let EventKind::ApprovalRequested {
        request_id,
        call_id,
        title,
        input,
        options,
        ..
    } = &asked.kind
    else {
        panic!("expected ApprovalRequested, got {asked:?}");
    };
    assert_eq!(call_id.as_ref().map(ToolCallId::as_str), Some("call-1"));
    assert_eq!(title, "Run cargo test");
    assert_eq!(*input, json!({"command": "cargo test"}));
    assert_eq!(
        options,
        &vec![
            ApprovalOption {
                id: OptionId::new("allow-1"),
                kind: ApprovalOptionKind::AllowOnce,
                label: "Allow once".to_owned(),
            },
            ApprovalOption {
                id: OptionId::new("allow-all"),
                kind: ApprovalOptionKind::AllowAlways,
                label: "Always allow".to_owned(),
            },
            ApprovalOption {
                id: OptionId::new("deny-1"),
                kind: ApprovalOptionKind::DenyOnce,
                label: "Deny".to_owned(),
            },
            ApprovalOption {
                id: OptionId::new("deny-all"),
                kind: ApprovalOptionKind::DenyAlways,
                label: "Never".to_owned(),
            },
        ]
    );
    assert_eq!(v1.open_requests(), vec![asked.clone()]);

    // Restart preserves the exact RequestId and open_requests.
    let mut v1 = round_trip(&v1);
    assert_eq!(v1.open_requests(), vec![asked.clone()]);

    // Unknown option emits warning and keeps request open.
    v1.handle_command(Command::new(
        CommandId::new("cmd-bad"),
        CommandBody::AnswerApproval {
            request_id: request_id.clone(),
            option_id: OptionId::new("nope"),
            message: None,
        },
    ));
    assert!(matches!(
        &events(&mut v1)[..],
        [Event {
            kind: EventKind::Notice {
                level: NoticeLevel::Warning,
                ..
            },
            ..
        }]
    ));
    assert_eq!(v1.open_requests().len(), 1);

    // Valid option writes v1 selected outcome and clears open_requests.
    v1.handle_command(Command::new(
        CommandId::new("cmd-ok"),
        CommandBody::AnswerApproval {
            request_id: request_id.clone(),
            option_id: OptionId::new("allow-1"),
            message: None,
        },
    ));
    let drained = drain(&mut v1);
    assert!(drained.events.is_empty());
    assert_eq!(
        drained.writes,
        [(
            Some(CommandId::new("cmd-ok")),
            json!({
                "jsonrpc": "2.0", "id": 11,
                "result": {"outcome": {"outcome": "selected", "optionId": "allow-1"}},
            })
        )]
    );
    assert!(v1.open_requests().is_empty());

    // Answering again emits an info notice and writes nothing.
    v1.handle_command(Command::new(
        CommandId::new("cmd-late"),
        CommandBody::AnswerApproval {
            request_id: request_id.clone(),
            option_id: OptionId::new("allow-1"),
            message: None,
        },
    ));
    assert!(matches!(
        &events(&mut v1)[..],
        [Event {
            kind: EventKind::Notice {
                level: NoticeLevel::Info,
                ..
            },
            ..
        }]
    ));

    // v2 names what it asks about, and can use a string as the id.
    let mut v2 = working_v2();
    feed(
        &mut v2,
        &[json!({
            "jsonrpc": "2.0", "id": "perm-2", "method": "session/request_permission",
            "params": {
                "sessionId": "sess-1",
                "title": "Edit main.rs",
                "description": "Applies a patch",
                "subject": {
                    "type": "tool_call",
                    "toolCall": {
                        "toolCallId": "call-2",
                        "title": "Edit main.rs",
                        "kind": "edit",
                        "rawInput": {"path": "src/main.rs"},
                    },
                },
                "options": [
                    {"optionId": "yes", "name": "Allow", "kind": "allow_once"},
                    {"optionId": "no", "name": "Deny", "kind": "reject_once"},
                ],
            },
        })],
    );
    let evs = events(&mut v2);
    let EventKind::ApprovalRequested {
        request_id, reason, ..
    } = &evs[1].kind
    else {
        panic!("{evs:?}");
    };
    assert_eq!(reason.as_deref(), Some("Applies a patch"));
    let mut v2 = round_trip(&v2);
    v2.handle_command(Command::new(
        CommandId::new("cmd-v2"),
        CommandBody::AnswerApproval {
            request_id: request_id.clone(),
            option_id: OptionId::new("yes"),
            message: None,
        },
    ));
    let drained = drain(&mut v2);
    assert_eq!(
        drained.writes,
        [(
            Some(CommandId::new("cmd-v2")),
            json!({
                "jsonrpc": "2.0", "id": "perm-2",
                "result": {"outcome": {"outcome": "selected", "optionId": "yes"}},
            })
        )]
    );
}

#[test]
fn permission_requests_withdraw_on_cancel_request_and_interrupt() {
    let mut adapter = working_v2();
    // Command subject tied to a pending tool call.
    feed(
        &mut adapter,
        &[
            update(&json!({
                "sessionUpdate": "tool_call_update", "toolCallId": "call-cmd",
                "title": "Shell", "kind": "execute", "status": "pending",
            })),
            json!({
                "jsonrpc": "2.0", "id": 21, "method": "session/request_permission",
                "params": {
                    "sessionId": "sess-1",
                    "title": "Run rm",
                    "subject": {
                        "type": "command",
                        "command": "rm -rf target",
                        "cwd": "/work",
                        "toolCallId": "call-cmd",
                    },
                    "options": [{"optionId": "allow", "name": "Allow", "kind": "allow_once"}],
                },
            }),
        ],
    );
    let evs = events(&mut adapter);
    assert!(matches!(
        &evs[0].kind,
        EventKind::ToolCallStarted { call_id, .. } if call_id.as_str() == "call-cmd"
    ));
    let EventKind::ApprovalRequested {
        request_id: req1,
        call_id,
        input,
        ..
    } = &evs[1].kind
    else {
        panic!("{evs:?}");
    };
    assert_eq!(call_id.as_ref().map(ToolCallId::as_str), Some("call-cmd"));
    assert_eq!(input["command"], "rm -rf target");

    // Agent cancels via $/cancel_request.
    feed(
        &mut adapter,
        &[json!({
            "jsonrpc": "2.0", "method": "$/cancel_request", "params": {"requestId": 21},
        })],
    );
    let drained = drain(&mut adapter);
    assert_eq!(
        drained.writes,
        [(
            None,
            json!({"jsonrpc": "2.0", "id": 21, "result": {"outcome": {"outcome": "cancelled"}}})
        )]
    );
    assert_eq!(
        drained.events,
        [Event::new(EventKind::RequestWithdrawn {
            request_id: req1.clone(),
        })]
    );
    assert!(adapter.open_requests().is_empty());

    // Open a second permission and interrupt the Turn.
    feed(
        &mut adapter,
        &[json!({
            "jsonrpc": "2.0", "id": 22, "method": "session/request_permission",
            "params": {
                "sessionId": "sess-1",
                "title": "Continue?",
                "options": [{"optionId": "allow", "name": "Allow", "kind": "allow_once"}],
            },
        })],
    );
    let EventKind::ApprovalRequested {
        request_id: req2, ..
    } = &events(&mut adapter)[0].kind
    else {
        panic!("expected approval");
    };
    let req2 = req2.clone();
    adapter.handle_command(Command::new(
        CommandId::new("cmd-stop"),
        CommandBody::Interrupt,
    ));
    let drained = drain(&mut adapter);
    assert_eq!(
        drained.writes,
        [
            (
                Some(CommandId::new("cmd-stop")),
                json!({"jsonrpc": "2.0", "method": "session/cancel", "params": {"sessionId": "sess-1"}})
            ),
            (
                None,
                json!({"jsonrpc": "2.0", "id": 22, "result": {"outcome": {"outcome": "cancelled"}}})
            ),
        ]
    );
    assert_eq!(
        drained.events,
        [Event::new(EventKind::RequestWithdrawn { request_id: req2 })]
    );

    // Late $/cancel_request for already-cancelled id is a clean no-op.
    feed(
        &mut adapter,
        &[json!({
            "jsonrpc": "2.0", "method": "$/cancel_request", "params": {"requestId": 22},
        })],
    );
    let drained = drain(&mut adapter);
    assert!(drained.writes.is_empty());
    assert!(drained.events.is_empty());
}

// --- Form elicitation / questions ---------------------------------------------------------

#[test]
fn form_elicitation_maps_all_supported_field_types_and_validates_numbers() {
    let mut adapter = working_v2();
    feed(
        &mut adapter,
        &[json!({
            "jsonrpc": "2.0", "id": 31, "method": "elicitation/create",
            "params": {
                "sessionId": "sess-1",
                "mode": "form",
                "message": "Configure deployment",
                "requestedSchema": {
                    "type": "object",
                    "properties": {
                        "name": {
                            "type": "string",
                            "title": "Service name",
                            "description": "Short slug",
                            "minLength": 2,
                            "maxLength": 10,
                            "default": "api",
                        },
                        "env": {
                            "type": "string",
                            "title": "Environment",
                            "enum": ["dev", "prod"],
                            "default": "dev",
                        },
                        "region": {
                            "type": "string",
                            "title": "Region",
                            "oneOf": [
                                {"const": "us-east", "title": "Primary", "description": "Virginia"},
                                {"const": "eu-west", "title": "Primary", "description": "Ireland"},
                            ],
                            "default": "eu-west",
                        },
                        "features": {
                            "type": "array",
                            "title": "Features",
                            "minItems": 1,
                            "maxItems": 2,
                            "items": {
                                "anyOf": [
                                    {"const": "tls", "title": "TLS"},
                                    {"const": "metrics", "title": "Metrics"},
                                    {"const": "tracing", "title": "Tracing"},
                                ],
                            },
                            "default": ["tls"],
                        },
                        "tags": {
                            "type": "array",
                            "title": "Tags",
                            "minItems": 0,
                            "items": {"type": "string", "enum": ["blue", "green"]},
                        },
                        "dry_run": {
                            "type": "boolean",
                            "title": "Dry run",
                            "default": false,
                        },
                        "threshold": {
                            "type": "number",
                            "title": "Threshold",
                            "minimum": 0.0,
                            "maximum": 10.0,
                            "default": 2.5,
                        },
                        "retries": {
                            "type": "integer",
                            "title": "Retries",
                            "minimum": 1,
                            "maximum": 5,
                        },
                    },
                    "required": ["name", "region", "features", "tags", "dry_run", "threshold"],
                },
            },
        })],
    );
    let evs = events(&mut adapter);
    let [asked] = evs.as_slice() else {
        panic!("{evs:?}");
    };
    let EventKind::QuestionAsked {
        request_id,
        questions,
        blocking,
        ..
    } = &asked.kind
    else {
        panic!("{asked:?}");
    };
    assert!(*blocking);
    assert_eq!(questions.len(), 8);

    // Text field
    assert_eq!(
        questions[0],
        Question {
            id: QuestionId::new("name"),
            header: Some("Service name".to_owned()),
            text: "Configure deployment\n\nShort slug".to_owned(),
            options: Vec::new(),
            multi_select: false,
            free_text: true,
            required: true,
            default: Some(QuestionDefault::Text {
                text: "api".to_owned(),
            }),
            min_selected: None,
            max_selected: None,
        }
    );
    // Single-choice enum (optional)
    assert!(!questions[1].required);
    assert!(!questions[1].free_text);
    assert_eq!(
        questions[1].default,
        Some(QuestionDefault::Options {
            selected: vec![OptionId::new("1")],
        })
    );
    // Single-choice titled oneOf with duplicate labels gets unique option ids.
    assert_eq!(
        questions[2].options,
        vec![
            QuestionOption {
                id: OptionId::new("1"),
                label: "Primary".to_owned(),
                description: Some("Virginia".to_owned()),
                preview: None,
            },
            QuestionOption {
                id: OptionId::new("2"),
                label: "Primary".to_owned(),
                description: Some("Ireland".to_owned()),
                preview: None,
            },
        ]
    );
    assert_eq!(
        questions[2].default,
        Some(QuestionDefault::Options {
            selected: vec![OptionId::new("2")],
        })
    );
    // Multi-choice with selection limits.
    assert!(questions[3].multi_select);
    assert!(questions[3].required);
    assert_eq!(questions[3].min_selected, Some(1));
    assert_eq!(questions[3].max_selected, Some(2));
    // Required array with minItems: 0 maps to required: false so skipping sends [].
    assert!(!questions[4].required);
    assert_eq!(questions[4].min_selected, None);
    // Boolean maps to Yes/No single choice.
    assert_eq!(
        questions[5].options,
        vec![
            QuestionOption {
                id: OptionId::new("yes"),
                label: "Yes".to_owned(),
                description: None,
                preview: None,
            },
            QuestionOption {
                id: OptionId::new("no"),
                label: "No".to_owned(),
                description: None,
                preview: None,
            },
        ]
    );
    assert_eq!(
        questions[5].default,
        Some(QuestionDefault::Options {
            selected: vec![OptionId::new("no")],
        })
    );
    // Number & integer map to free_text questions.
    assert!(questions[6].free_text);
    assert_eq!(
        questions[6].default,
        Some(QuestionDefault::Text {
            text: "2.5".to_owned(),
        })
    );
    assert!(questions[7].free_text);
    assert!(!questions[7].required);

    // Survives restart with the exact same RequestId.
    let mut adapter = round_trip(&adapter);
    assert_eq!(adapter.open_requests(), vec![asked.clone()]);

    let base_answers = |name: &str, threshold: &str, retries: Option<&str>| {
        vec![
            QuestionAnswer {
                question_id: QuestionId::new("name"),
                selected: Vec::new(),
                text: Some(name.to_owned()),
            },
            QuestionAnswer {
                question_id: QuestionId::new("env"),
                selected: Vec::new(),
                text: None,
            },
            QuestionAnswer {
                question_id: QuestionId::new("region"),
                selected: vec![OptionId::new("2")],
                text: None,
            },
            QuestionAnswer {
                question_id: QuestionId::new("features"),
                selected: vec![OptionId::new("1"), OptionId::new("3")],
                text: None,
            },
            QuestionAnswer {
                question_id: QuestionId::new("tags"),
                selected: Vec::new(),
                text: None,
            },
            QuestionAnswer {
                question_id: QuestionId::new("dry_run"),
                selected: vec![OptionId::new("yes")],
                text: None,
            },
            QuestionAnswer {
                question_id: QuestionId::new("threshold"),
                selected: Vec::new(),
                text: Some(threshold.to_owned()),
            },
            QuestionAnswer {
                question_id: QuestionId::new("retries"),
                selected: Vec::new(),
                text: retries.map(str::to_owned),
            },
        ]
    };

    // Validation catches bad number, out-of-range number, non-integer, and short text.
    assert!(matches!(
        adapter.check_answers(request_id, &base_answers("api", "not-a-number", None)),
        Err(AnswerError::Refused { question_id, .. }) if question_id.as_str() == "threshold"
    ));
    assert!(matches!(
        adapter.check_answers(request_id, &base_answers("api", "12.5", None)),
        Err(AnswerError::Refused { question_id, .. }) if question_id.as_str() == "threshold"
    ));
    assert!(matches!(
        adapter.check_answers(request_id, &base_answers("api", "5", Some("2.5"))),
        Err(AnswerError::Refused { question_id, .. }) if question_id.as_str() == "retries"
    ));
    assert!(matches!(
        adapter.check_answers(request_id, &base_answers("x", "5", None)),
        Err(AnswerError::Refused { question_id, .. }) if question_id.as_str() == "name"
    ));

    // Sending a bad answer through handle_command leaves the question open with a warning.
    adapter.handle_command(Command::new(
        CommandId::new("cmd-bad"),
        CommandBody::AnswerQuestion {
            request_id: request_id.clone(),
            answers: base_answers("api", "NaN", None),
        },
    ));
    let drained = drain(&mut adapter);
    assert!(drained.writes.is_empty());
    assert!(matches!(
        &drained.events[..],
        [Event {
            kind: EventKind::Notice {
                level: NoticeLevel::Warning,
                ..
            },
            ..
        }]
    ));
    assert_eq!(adapter.open_requests().len(), 1);

    // Valid answer omits skipped optional fields (env, retries) and sends [] for required tags.
    adapter.handle_command(Command::new(
        CommandId::new("cmd-answer"),
        CommandBody::AnswerQuestion {
            request_id: request_id.clone(),
            answers: base_answers("web", "3.5", None),
        },
    ));
    let drained = drain(&mut adapter);
    assert!(drained.events.is_empty());
    assert_eq!(
        drained.writes,
        [(
            Some(CommandId::new("cmd-answer")),
            json!({
                "jsonrpc": "2.0", "id": 31,
                "result": {
                    "action": "accept",
                    "content": {
                        "name": "web",
                        "region": "eu-west",
                        "features": ["tls", "tracing"],
                        "tags": [],
                        "dry_run": true,
                        "threshold": 3.5,
                    },
                },
            })
        )]
    );
    assert!(adapter.open_requests().is_empty());
}

#[test]
fn form_elicitation_dismiss_interrupt_cancel_and_unrecognized_forms() {
    let mut adapter = working_v2();
    let simple_form = |id: u64| {
        json!({
            "jsonrpc": "2.0", "id": id, "method": "elicitation/create",
            "params": {
                "sessionId": "sess-1",
                "mode": "form",
                "message": "Enter token",
                "requestedSchema": {
                    "type": "object",
                    "properties": {"token": {"type": "string"}},
                    "required": ["token"],
                },
            },
        })
    };

    // Dismissing sends decline.
    feed(&mut adapter, &[simple_form(41)]);
    let EventKind::QuestionAsked { request_id, .. } = &events(&mut adapter)[0].kind else {
        panic!("expected QuestionAsked");
    };
    let req1 = request_id.clone();
    adapter.handle_command(Command::new(
        CommandId::new("cmd-dismiss"),
        CommandBody::DismissQuestion { request_id: req1 },
    ));
    let drained = drain(&mut adapter);
    assert_eq!(
        drained.writes,
        [(
            Some(CommandId::new("cmd-dismiss")),
            json!({"jsonrpc": "2.0", "id": 41, "result": {"action": "decline"}})
        )]
    );
    assert!(adapter.open_requests().is_empty());

    // Interrupting the Turn sends cancel and withdraws the open question.
    feed(&mut adapter, &[simple_form(42)]);
    let EventKind::QuestionAsked { request_id, .. } = &events(&mut adapter)[0].kind else {
        panic!("expected QuestionAsked");
    };
    let req2 = request_id.clone();
    adapter.handle_command(Command::new(
        CommandId::new("cmd-int"),
        CommandBody::Interrupt,
    ));
    let drained = drain(&mut adapter);
    assert_eq!(
        drained.writes,
        [
            (
                Some(CommandId::new("cmd-int")),
                json!({"jsonrpc": "2.0", "method": "session/cancel", "params": {"sessionId": "sess-1"}})
            ),
            (
                None,
                json!({"jsonrpc": "2.0", "id": 42, "result": {"action": "cancel"}})
            ),
        ]
    );
    assert_eq!(
        drained.events,
        [Event::new(EventKind::RequestWithdrawn { request_id: req2 })]
    );

    // $/cancel_request sends cancel and withdraws the open question.
    feed(&mut adapter, &[simple_form(43)]);
    let EventKind::QuestionAsked { request_id, .. } = &events(&mut adapter)[0].kind else {
        panic!("expected QuestionAsked");
    };
    let req3 = request_id.clone();
    feed(
        &mut adapter,
        &[json!({
            "jsonrpc": "2.0", "method": "$/cancel_request", "params": {"requestId": 43},
        })],
    );
    let drained = drain(&mut adapter);
    assert_eq!(
        drained.writes,
        [(
            None,
            json!({"jsonrpc": "2.0", "id": 43, "result": {"action": "cancel"}})
        )]
    );
    assert_eq!(
        drained.events,
        [Event::new(EventKind::RequestWithdrawn { request_id: req3 })]
    );

    // Unrecognized forms (URL mode, unsupported field type, unsupported constraint, empty schema)
    // are declined immediately with a warning Notice.
    for (id, params) in [
        (
            51,
            json!({
                "sessionId": "sess-1", "mode": "url", "elicitationId": "e-1",
                "url": "https://example.com/auth", "message": "Sign in",
            }),
        ),
        (
            52,
            json!({
                "sessionId": "sess-1", "mode": "form", "message": "Nested",
                "requestedSchema": {
                    "type": "object",
                    "properties": {"nested": {"type": "object"}},
                },
            }),
        ),
        (
            53,
            json!({
                "sessionId": "sess-1", "mode": "form", "message": "Pattern",
                "requestedSchema": {
                    "type": "object",
                    "properties": {"code": {"type": "string", "pattern": "^[A-Z]+$"}},
                },
            }),
        ),
        (
            55,
            json!({
                "sessionId": "sess-1", "mode": "form", "message": "Choice",
                "requestedSchema": {
                    "type": "object",
                    "properties": {"color": {"type": "string", "oneOf": [
                        {"const": "red", "title": "Red", "deprecated": true},
                    ]}},
                },
            }),
        ),
        (
            54,
            json!({
                "sessionId": "sess-1", "mode": "form", "message": "Empty",
                "requestedSchema": {"type": "object", "properties": {}},
            }),
        ),
    ] {
        feed(
            &mut adapter,
            &[json!({
                "jsonrpc": "2.0", "id": id, "method": "elicitation/create", "params": params,
            })],
        );
        let drained = drain(&mut adapter);
        assert_eq!(
            drained.writes,
            [(
                None,
                json!({"jsonrpc": "2.0", "id": id, "result": {"action": "decline"}})
            )],
            "id {id}"
        );
        assert!(
            matches!(
                &drained.events[..],
                [Event {
                    kind: EventKind::Notice {
                        level: NoticeLevel::Warning,
                        ..
                    },
                    ..
                }]
            ),
            "id {id}: {:?}",
            drained.events
        );
    }
    assert!(adapter.open_requests().is_empty());
}

/// A form with one field, `x`, whose schema also has `more`.
fn form_of(field: &Value, more: &Value) -> Value {
    let mut schema = json!({"type": "object", "properties": {"x": field}});
    let more = more.as_object().unwrap().clone();
    schema.as_object_mut().unwrap().extend(more);
    json!({
        "jsonrpc": "2.0", "id": 1, "method": "elicitation/create", "params": {
            "sessionId": "sess-1", "mode": "form", "message": "Fill in", "requestedSchema": schema,
        },
    })
}

#[test]
fn a_form_is_shown_only_if_every_rule_in_it_is_kept() {
    let choices = |more: Value| {
        let mut field = json!({"type": "array", "items": {"type": "string", "enum": ["a", "b"]}});
        field
            .as_object_mut()
            .unwrap()
            .extend(more.as_object().unwrap().clone());
        field
    };
    let titled = json!([{"const": "a", "title": "A"}]);
    let none = json!({});
    let text = json!({"type": "string"});
    for (field, more, is_shown) in [
        (choices(json!({"uniqueItems": true})), &none, true),
        (choices(json!({"uniqueItems": false})), &none, false),
        (choices(json!({"uniqueItems": "yes"})), &none, false),
        (choices(json!({"items": {"anyOf": titled}})), &none, true),
        (
            choices(json!({"items": {"type": "string", "enum": ["a"], "anyOf": titled}})),
            &none,
            false,
        ),
        (text.clone(), &json!({"additionalProperties": false}), true),
        (text.clone(), &json!({"additionalProperties": true}), true),
        (
            text,
            &json!({"additionalProperties": {"type": "string"}}),
            false,
        ),
        (json!({"type": "string", "format": "email"}), &none, true),
        (
            json!({"type": "string", "format": "password"}),
            &none,
            false,
        ),
        (json!({"type": "string", "format": "_custom"}), &none, false),
        (
            json!({"type": "string", "format": "email", "enum": ["a@b.c"]}),
            &none,
            false,
        ),
    ] {
        let mut adapter = working_v2();
        feed(&mut adapter, &[form_of(&field, more)]);
        let drained = drain(&mut adapter);
        let is_open = !adapter.open_requests().is_empty();
        assert_eq!(is_open, is_shown, "{field} {more}");
        if !is_shown {
            assert_eq!(drained.writes[0].1["result"], json!({"action": "decline"}));
            assert_eq!(notices(&drained.events)[0].0, NoticeLevel::Warning);
        }
    }
}

#[test]
fn a_text_has_to_have_the_format_that_its_field_asks_for() {
    for (format, right, wrong) in [
        ("email", "me@example.com", "not-an-email"),
        ("email", "a@b", "me @example.com"),
        ("uri", "https://example.com/a?b", "example.com"),
        ("uri", "mailto:me@example.com", "https://example.com/a b"),
        ("date", "2024-02-29", "2026-02-29"),
        ("date-time", "2026-12-31T18:00:00+01:00", "2026-12-31"),
    ] {
        let mut adapter = working_v2();
        let field = json!({"type": "string", "format": format});
        feed(&mut adapter, &[form_of(&field, &json!({}))]);
        let asked = events(&mut adapter).remove(0);
        let EventKind::QuestionAsked { request_id, .. } = asked.kind else {
            panic!("{asked:?}");
        };
        let check = |text: &str| {
            let answer = QuestionAnswer {
                question_id: QuestionId::new("x"),
                selected: Vec::new(),
                text: Some(text.to_owned()),
            };
            adapter.check_answers(&request_id, &[answer])
        };
        assert_eq!(check(right), Ok(()), "{format} {right}");
        assert!(
            matches!(check(wrong), Err(AnswerError::Refused { .. })),
            "{format} {wrong}"
        );
    }
}

// --- Plans, commands, titles --------------------------------------------------------------

#[test]
fn plans_map_legacy_v1_and_id_addressed_updates_and_removals() {
    let (mut v1, _) = working_v1();
    feed(
        &mut v1,
        &[update(&json!({
            "sessionUpdate": "plan",
            "entries": [
                {"content": "Read code", "priority": "high", "status": "completed"},
                {"content": "Write tests", "priority": "medium", "status": "in_progress"},
                {"content": "Ship", "priority": "low", "status": "pending"},
            ],
        }))],
    );
    assert_eq!(
        events(&mut v1),
        [Event::new(EventKind::PlanUpdated {
            plan: PlanContent::Steps {
                steps: vec![
                    TodoItem {
                        text: "Read code".to_owned(),
                        status: TodoStatus::Completed,
                    },
                    TodoItem {
                        text: "Write tests".to_owned(),
                        status: TodoStatus::InProgress,
                    },
                    TodoItem {
                        text: "Ship".to_owned(),
                        status: TodoStatus::Pending,
                    },
                ],
            },
        })]
    );

    let mut v2 = working_v2();
    feed(
        &mut v2,
        &[
            update(&json!({
                "sessionUpdate": "plan_update",
                "plan": {
                    "type": "items",
                    "planId": "p-1",
                    "entries": [
                        {"content": "Step 1", "priority": "high", "status": "completed"},
                        {"content": "Cancelled step", "priority": "low", "status": "cancelled"},
                        {"content": "Step 2", "priority": "medium", "status": "pending"},
                    ],
                },
            })),
            update(&json!({
                "sessionUpdate": "plan_update",
                "plan": {
                    "type": "markdown",
                    "planId": "p-2",
                    "content": "# Plan\n\n- Refactor",
                },
            })),
            // Removing an unknown plan id emits nothing.
            update(&json!({"sessionUpdate": "plan_removed", "planId": "nope"})),
            // Removing active p-2 falls back to p-1.
            update(&json!({"sessionUpdate": "plan_removed", "planId": "p-2"})),
            // Removing last plan clears with empty checklist.
            update(&json!({"sessionUpdate": "plan_removed", "planId": "p-1"})),
        ],
    );
    let p1 = PlanContent::Steps {
        steps: vec![
            TodoItem {
                text: "Step 1".to_owned(),
                status: TodoStatus::Completed,
            },
            TodoItem {
                text: "Step 2".to_owned(),
                status: TodoStatus::Pending,
            },
        ],
    };
    assert_eq!(
        events(&mut v2),
        [
            Event::new(EventKind::PlanUpdated { plan: p1.clone() }),
            Event::new(EventKind::PlanUpdated {
                plan: PlanContent::Markdown {
                    text: "# Plan\n\n- Refactor".to_owned(),
                },
            }),
            Event::new(EventKind::PlanUpdated { plan: p1 }),
            Event::new(EventKind::PlanUpdated {
                plan: PlanContent::Steps { steps: Vec::new() },
            }),
        ]
    );
}

#[test]
fn commands_and_titles_map_and_rename_is_gated_on_advertisement() {
    let mut agent = v2_agent();
    agent["capabilities"]["session"]["title"] = json!({});
    let mut adapter = adapter(new_session());
    let init = written(&mut adapter);
    feed(&mut adapter, &[result(&init, &agent)]);
    let new = written(&mut adapter);
    feed(
        &mut adapter,
        &[result(
            &new,
            &json!({
                "sessionId": "sess-1",
                "availableCommands": [
                    {"type": "command", "name": "/review", "description": "Review diff", "input": {"type": "text", "hint": "<ref>"}},
                    {"type": "command", "name": "status", "description": "Show status"},
                ],
            }),
        )],
    );
    let evs = events(&mut adapter);
    assert!(capabilities(&evs).supports(Capability::Rename));
    assert_eq!(
        evs[1],
        Event::new(EventKind::CommandsChanged {
            commands: vec![
                HarnessCommand {
                    name: "review".to_owned(),
                    kind: HarnessCommandKind::Command,
                    description: Some("Review diff".to_owned()),
                    argument_hint: Some("<ref>".to_owned()),
                },
                HarnessCommand {
                    name: "status".to_owned(),
                    kind: HarnessCommandKind::Command,
                    description: Some("Show status".to_owned()),
                    argument_hint: None,
                },
            ],
        })
    );

    // Duplicate command list is suppressed; new command list emits.
    feed(
        &mut adapter,
        &[
            update(&json!({
                "sessionUpdate": "available_commands_update",
                "availableCommands": [
                    {"type": "command", "name": "review", "description": "Review diff", "input": {"type": "text", "hint": "<ref>"}},
                    {"type": "command", "name": "status", "description": "Show status"},
                ],
            })),
            update(&json!({
                "sessionUpdate": "available_commands_update",
                "availableCommands": [{"type": "command", "name": "clear", "description": "Reset"}],
            })),
        ],
    );
    assert_eq!(
        events(&mut adapter),
        [Event::new(EventKind::CommandsChanged {
            commands: vec![HarnessCommand {
                name: "clear".to_owned(),
                kind: HarnessCommandKind::Command,
                description: Some("Reset".to_owned()),
                argument_hint: None,
            }],
        })]
    );

    // Rename sends session/set_title and deduplicates normalized answer vs notification.
    let set_title = send(
        &mut adapter,
        Command::new(
            CommandId::new("cmd-rename"),
            CommandBody::Rename {
                title: "Auth refactor".to_owned(),
            },
        ),
    );
    assert_eq!(set_title["method"], "session/set_title");
    assert_eq!(
        set_title["params"],
        json!({"sessionId": "sess-1", "title": "Auth refactor"})
    );
    feed(
        &mut adapter,
        &[
            update(&json!({
                "sessionUpdate": "session_info_update", "title": "Auth refactor",
            })),
            result(&set_title, &json!({"title": "Auth refactor"})),
        ],
    );
    assert_eq!(
        events(&mut adapter),
        [Event::new(EventKind::TitleChanged {
            title: "Auth refactor".to_owned(),
        })]
    );

    // Without title capability, Rename is refused, while agent-sent session_info_update still works.
    let mut bare = ready(&v2_agent());
    bare.handle_command(Command::new(
        CommandId::new("cmd-no-rename"),
        CommandBody::Rename {
            title: "Ignored".to_owned(),
        },
    ));
    let drained = drain(&mut bare);
    assert!(drained.writes.is_empty());
    assert!(matches!(
        &drained.events[..],
        [Event {
            kind: EventKind::Notice {
                level: NoticeLevel::Warning,
                ..
            },
            ..
        }]
    ));
    feed(
        &mut bare,
        &[update(&json!({
            "sessionUpdate": "session_info_update", "title": "Auto title",
        }))],
    );
    assert_eq!(
        events(&mut bare),
        [Event::new(EventKind::TitleChanged {
            title: "Auto title".to_owned(),
        })]
    );
}

// --- Modes, config options, models, effort ------------------------------------------------

#[test]
fn config_options_drive_live_capabilities_plan_mode_model_and_effort() {
    let mut adapter = adapter(new_session());
    let init = written(&mut adapter);
    feed(&mut adapter, &[result(&init, &v2_agent())]);
    let new = written(&mut adapter);
    let config_options = |mode: &str, model: &str, effort: &str| {
        json!([
            {
                "configId": "mode", "name": "Mode", "category": "mode", "type": "select",
                "currentValue": mode,
                "options": [
                    {"value": "default", "name": "Ask"},
                    {"value": "acceptEdits", "name": "Accept Edits"},
                    {"value": "bypassPermissions", "name": "Full Access"},
                    {"value": "plan", "name": "Plan"},
                ],
            },
            {
                "configId": "model", "name": "Model", "category": "model", "type": "select",
                "currentValue": model,
                "options": [
                    {"value": "fast-1", "name": "Fast"},
                    {"value": "pro-1", "name": "Pro"},
                ],
            },
            {
                "configId": "effort", "name": "Effort", "category": "thought_level", "type": "select",
                "currentValue": effort,
                "options": [
                    {"value": "low", "name": "Low"},
                    {"value": "high", "name": "High"},
                ],
            },
        ])
    };
    feed(
        &mut adapter,
        &[result(
            &new,
            &json!({
                "sessionId": "sess-1",
                "configOptions": config_options("default", "fast-1", "low"),
            }),
        )],
    );
    let evs = events(&mut adapter);
    let live = capabilities(&evs);
    for present in [
        Capability::SupervisedAccess,
        Capability::AutoAcceptEditsAccess,
        Capability::FullAccess,
        Capability::PlanMode,
        Capability::SetModel,
        Capability::SetEffort,
    ] {
        assert!(live.supports(present), "{present:?}");
    }
    assert!(!live.supports(Capability::AutoAccess));
    assert_eq!(
        evs[1..],
        [
            Event::new(EventKind::ModeChanged {
                access_level: Some(AccessLevel::Supervised),
                plan_mode: false,
            }),
            Event::new(EventKind::ModelChanged {
                model: "fast-1".to_owned(),
                effort: Some("low".to_owned()),
            }),
            Event::new(EventKind::ModelsChanged {
                models: vec![
                    HarnessModel {
                        id: "fast-1".to_owned(),
                        name: "Fast".to_owned(),
                        description: None,
                        effort_levels: Some(vec!["low".to_owned(), "high".to_owned()]),
                        default_effort: Some("low".to_owned()),
                    },
                    HarnessModel {
                        id: "pro-1".to_owned(),
                        name: "Pro".to_owned(),
                        description: None,
                        effort_levels: None,
                        default_effort: None,
                    },
                ],
                default_model: Some("fast-1".to_owned()),
            }),
        ]
    );

    // Enter plan mode.
    let plan = send(
        &mut adapter,
        Command::new(
            CommandId::new("cmd-plan"),
            CommandBody::SetPlanMode { enabled: true },
        ),
    );
    assert_eq!(plan["method"], "session/set_config_option");
    assert_eq!(
        plan["params"],
        json!({"sessionId": "sess-1", "configId": "mode", "type": "id", "value": "plan"})
    );
    feed(
        &mut adapter,
        &[result(
            &plan,
            &json!({"configOptions": config_options("plan", "fast-1", "low")}),
        )],
    );
    assert_eq!(
        events(&mut adapter),
        [Event::new(EventKind::ModeChanged {
            access_level: Some(AccessLevel::Supervised),
            plan_mode: true,
        })]
    );

    // Changing access level while in plan mode is deferred and survives a restart.
    adapter.handle_command(Command::new(
        CommandId::new("cmd-defer"),
        CommandBody::SetAccessLevel {
            level: AccessLevel::AutoAcceptEdits,
        },
    ));
    let drained = drain(&mut adapter);
    assert!(drained.writes.is_empty());
    assert_eq!(
        drained.events,
        [Event::new(EventKind::ModeChanged {
            access_level: Some(AccessLevel::AutoAcceptEdits),
            plan_mode: true,
        })]
    );

    let mut adapter = round_trip(&adapter);
    let leave = send(
        &mut adapter,
        Command::new(
            CommandId::new("cmd-leave"),
            CommandBody::SetPlanMode { enabled: false },
        ),
    );
    assert_eq!(
        leave["params"],
        json!({"sessionId": "sess-1", "configId": "mode", "type": "id", "value": "acceptEdits"})
    );
    feed(
        &mut adapter,
        &[result(
            &leave,
            &json!({"configOptions": config_options("acceptEdits", "fast-1", "low")}),
        )],
    );
    assert_eq!(
        events(&mut adapter),
        [Event::new(EventKind::ModeChanged {
            access_level: Some(AccessLevel::AutoAcceptEdits),
            plan_mode: false,
        })]
    );

    // Unadvertised access level is refused with a warning notice.
    adapter.handle_command(Command::new(
        CommandId::new("cmd-auto"),
        CommandBody::SetAccessLevel {
            level: AccessLevel::Auto,
        },
    ));
    assert!(matches!(
        &events(&mut adapter)[..],
        [Event {
            kind: EventKind::Notice {
                level: NoticeLevel::Warning,
                ..
            },
            ..
        }]
    ));

    // SetModel and SetEffort update ModelChanged.
    let set_model = send(
        &mut adapter,
        Command::new(
            CommandId::new("cmd-model"),
            CommandBody::SetModel {
                model: "pro-1".to_owned(),
            },
        ),
    );
    assert_eq!(
        set_model["params"],
        json!({"sessionId": "sess-1", "configId": "model", "type": "id", "value": "pro-1"})
    );
    feed(
        &mut adapter,
        &[result(
            &set_model,
            &json!({"configOptions": config_options("acceptEdits", "pro-1", "low")}),
        )],
    );
    assert_eq!(
        events(&mut adapter),
        [
            Event::new(EventKind::ModelChanged {
                model: "pro-1".to_owned(),
                effort: Some("low".to_owned()),
            }),
            Event::new(EventKind::ModelsChanged {
                models: vec![
                    HarnessModel {
                        id: "fast-1".to_owned(),
                        name: "Fast".to_owned(),
                        description: None,
                        effort_levels: Some(vec!["low".to_owned(), "high".to_owned()]),
                        default_effort: Some("low".to_owned()),
                    },
                    HarnessModel {
                        id: "pro-1".to_owned(),
                        name: "Pro".to_owned(),
                        description: None,
                        effort_levels: Some(vec!["low".to_owned(), "high".to_owned()]),
                        default_effort: None,
                    },
                ],
                default_model: Some("fast-1".to_owned()),
            }),
        ]
    );

    let set_effort = send(
        &mut adapter,
        Command::new(
            CommandId::new("cmd-effort"),
            CommandBody::SetEffort {
                effort: "high".to_owned(),
            },
        ),
    );
    assert_eq!(
        set_effort["params"],
        json!({"sessionId": "sess-1", "configId": "effort", "type": "id", "value": "high"})
    );
    feed(
        &mut adapter,
        &[result(
            &set_effort,
            &json!({"configOptions": config_options("acceptEdits", "pro-1", "high")}),
        )],
    );
    assert_eq!(
        events(&mut adapter),
        [Event::new(EventKind::ModelChanged {
            model: "pro-1".to_owned(),
            effort: Some("high".to_owned()),
        })]
    );
}

#[test]
fn v1_legacy_modes_models_and_session_load_metadata_work() {
    let mut adapter = adapter(new_session());
    let init = written(&mut adapter);
    feed(&mut adapter, &[result(&init, &v1_agent())]);
    let new = written(&mut adapter);
    feed(
        &mut adapter,
        &[result(
            &new,
            &json!({
                "sessionId": "sess-1",
                "modes": {
                    "currentModeId": "default",
                    "availableModes": [
                        {"id": "default", "name": "Ask"},
                        {"id": "plan", "name": "Plan"},
                        {"id": "yolo", "name": "YOLO"},
                    ],
                },
                "models": {
                    "currentModelId": "small-1",
                    "availableModels": [
                        {"modelId": "small-1", "name": "Small"},
                        {"modelId": "large-1", "name": "Large"},
                    ],
                },
            }),
        )],
    );
    let evs = events(&mut adapter);
    let live = capabilities(&evs);
    assert!(live.supports(Capability::SupervisedAccess));
    assert!(live.supports(Capability::FullAccess));
    assert!(live.supports(Capability::PlanMode));
    assert!(live.supports(Capability::SetModel));
    assert!(!live.supports(Capability::AutoAcceptEditsAccess));
    assert!(!live.supports(Capability::SetEffort));

    let set_mode = send(
        &mut adapter,
        Command::new(
            CommandId::new("cmd-mode"),
            CommandBody::SetAccessLevel {
                level: AccessLevel::FullAccess,
            },
        ),
    );
    assert_eq!(set_mode["method"], "session/set_mode");
    assert_eq!(
        set_mode["params"],
        json!({"sessionId": "sess-1", "modeId": "yolo"})
    );
    feed(&mut adapter, &[result(&set_mode, &json!({}))]);
    assert_eq!(
        events(&mut adapter),
        [Event::new(EventKind::ModeChanged {
            access_level: Some(AccessLevel::FullAccess),
            plan_mode: false,
        })]
    );

    feed(
        &mut adapter,
        &[update(&json!({
            "sessionUpdate": "current_mode_update", "currentModeId": "plan",
        }))],
    );
    assert_eq!(
        events(&mut adapter),
        [Event::new(EventKind::ModeChanged {
            access_level: Some(AccessLevel::FullAccess),
            plan_mode: true,
        })]
    );

    let set_model = send(
        &mut adapter,
        Command::new(
            CommandId::new("cmd-model"),
            CommandBody::SetModel {
                model: "large-1".to_owned(),
            },
        ),
    );
    assert_eq!(set_model["method"], "session/set_model");
    assert_eq!(
        set_model["params"],
        json!({"sessionId": "sess-1", "modelId": "large-1"})
    );
    feed(&mut adapter, &[result(&set_model, &json!({}))]);
    assert_eq!(
        events(&mut adapter),
        [Event::new(EventKind::ModelChanged {
            model: "large-1".to_owned(),
            effort: None,
        })]
    );

    // During v1 session/load, conversation chunks are dropped while metadata survives.
    let (mut resumed, load) = resume_with(&v1_agent());
    feed(
        &mut resumed,
        &[
            chunk("user_message_chunk", "old prompt"),
            chunk("agent_message_chunk", "old reply"),
            update(&json!({
                "sessionUpdate": "available_commands_update",
                "availableCommands": [{"name": "help", "description": "Help"}],
            })),
            update(&json!({
                "sessionUpdate": "session_info_update", "title": "Loaded title",
            })),
            update(&json!({
                "sessionUpdate": "config_option_update",
                "configOptions": [{
                    "id": "model", "name": "Model", "category": "model", "type": "select",
                    "currentValue": "large-1", "options": [{"value": "large-1", "name": "Large"}],
                }],
            })),
            result(&load, &json!({})),
        ],
    );
    let evs = events(&mut resumed);
    assert!(capabilities(&evs).supports(Capability::SetModel));
    assert_eq!(
        evs[1..],
        [
            Event::new(EventKind::ModelChanged {
                model: "large-1".to_owned(),
                effort: None,
            }),
            Event::new(EventKind::ModelsChanged {
                models: vec![HarnessModel {
                    id: "large-1".to_owned(),
                    name: "Large".to_owned(),
                    description: None,
                    effort_levels: None,
                    default_effort: None,
                }],
                default_model: None,
            }),
            Event::new(EventKind::CommandsChanged {
                commands: vec![HarnessCommand {
                    name: "help".to_owned(),
                    kind: HarnessCommandKind::Command,
                    description: Some("Help".to_owned()),
                    argument_hint: None,
                }],
            }),
            Event::new(EventKind::TitleChanged {
                title: "Loaded title".to_owned(),
            }),
        ]
    );
}

/// A session whose agent offers `modes` and starts in the first, and is to start at `level`.
fn started_at(level: AccessLevel, modes: &[&str]) -> AcpAdapter {
    let adapter = AcpAdapter::new("/work", new_session()).unwrap();
    let mut adapter = adapter.with_access_level(level);
    let init = written(&mut adapter);
    feed(&mut adapter, &[result(&init, &v2_agent())]);
    let new = written(&mut adapter);
    let opened = json!({"sessionId": "sess-1", "configOptions": [mode_option(modes[0], modes)]});
    feed(&mut adapter, &[result(&new, &opened)]);
    adapter
}

fn mode_option(current: &str, modes: &[&str]) -> Value {
    let options = modes
        .iter()
        .map(|mode| json!({"value": mode, "name": mode}));
    json!({
        "configId": "mode", "name": "Mode", "category": "mode", "type": "select",
        "currentValue": current, "options": options.collect::<Vec<_>>(),
    })
}

fn mode_changed(access_level: Option<AccessLevel>, plan_mode: bool) -> Event {
    Event::new(EventKind::ModeChanged {
        access_level,
        plan_mode,
    })
}

#[test]
fn a_session_starts_at_its_access_level_if_the_agent_has_a_mode_for_it() {
    // Even one that was left in plan mode, which a command turns on again if it is wanted.
    for first in ["default", "plan"] {
        let modes = [first, "bypassPermissions"];
        let mut adapter = started_at(AccessLevel::FullAccess, &modes);
        let drained = drain(&mut adapter);
        let [(None, request)] = drained.writes.as_slice() else {
            panic!("{:?}", drained.writes);
        };
        assert_eq!(request["params"]["value"], "bypassPermissions");
        let set = json!({"configOptions": [mode_option("bypassPermissions", &modes)]});
        feed(&mut adapter, &[result(request, &set)]);
        assert_eq!(
            events(&mut adapter),
            [mode_changed(Some(AccessLevel::FullAccess), false)]
        );
    }

    let mut there_already = started_at(AccessLevel::Supervised, &["default", "yolo"]);
    assert_eq!(notices(&events(&mut there_already)), []);
    // It asks more than it has to, which the user will see.
    let mut asks = started_at(AccessLevel::FullAccess, &["default"]);
    assert_eq!(notices(&events(&mut asks)), []);
    // `ask` has no edits at all in some agents, so it doesn't count as supervised.
    let mut unsupervised = started_at(AccessLevel::Supervised, &["code", "ask"]);
    let evs = events(&mut unsupervised);
    assert_eq!(notices(&evs)[0].0, NoticeLevel::Warning);
    assert!(!capabilities(&evs).supports(Capability::SupervisedAccess));
}

#[test]
fn the_answer_that_opens_a_session_outdates_the_updates_before_it() {
    let earlier = AcpAdapter::new("/work", resumed("sess-1")).unwrap();
    let mut adapter = earlier.with_access_level(AccessLevel::Supervised);
    let init = written(&mut adapter);
    feed(&mut adapter, &[result(&init, &v1_agent())]);
    let load = written(&mut adapter);
    let options = |mode| {
        let mut option = mode_option(mode, &["default", "yolo"]);
        option["id"] = json!("mode");
        json!([option])
    };
    let replayed = [
        json!({"sessionUpdate": "config_option_update", "configOptions": options("default")}),
        json!({
            "sessionUpdate": "subagent_update", "sessionId": "child-1",
            "capabilities": {"cancel": {}},
        }),
    ];
    feed(&mut adapter, &replayed.map(|it| update(&it)));
    let opened = json!({"configOptions": options("yolo")});
    feed(&mut adapter, &[result(&load, &opened)]);
    // The session is at full access, so it has to be told.
    let drained = drain(&mut adapter);
    assert_eq!(drained.writes[0].1["params"]["value"], "default");
    let live = capabilities(&drained.events);
    assert!(!live.supports(Capability::StopSubagent), "{live:?}");
}

#[test]
fn an_agent_that_ends_plan_mode_itself_gets_the_access_level_chosen_meanwhile() {
    let modes = ["plan", "default", "bypassPermissions"];
    let mut adapter = ready_with_modes("plan", &modes);
    let id = CommandId::new("access");
    let level = AccessLevel::Supervised;
    adapter.handle_command(Command::new(id, CommandBody::SetAccessLevel { level }));
    assert_eq!(events(&mut adapter), [mode_changed(Some(level), true)]);

    let mut adapter = round_trip(&adapter);
    let left = json!({
        "sessionUpdate": "config_option_update",
        "configOptions": [mode_option("bypassPermissions", &modes)],
    });
    feed(&mut adapter, &[update(&left)]);
    let drained = drain(&mut adapter);
    let [(None, request)] = drained.writes.as_slice() else {
        panic!("{:?}", drained.writes);
    };
    assert_eq!(request["params"]["value"], "default");
    let set = json!({"configOptions": [mode_option("default", &modes)]});
    feed(&mut adapter, &[result(request, &set)]);
    assert_eq!(events(&mut adapter), [mode_changed(Some(level), false)]);
}

#[test]
fn an_access_level_set_right_after_plan_mode_does_not_end_it() {
    let modes = ["default", "plan", "acceptEdits"];
    let mut adapter = ready_with_modes("default", &modes);
    let enabled = true;
    let plan = Command::new(CommandId::new("plan"), CommandBody::SetPlanMode { enabled });
    let request = send(&mut adapter, plan);
    // The agent hasn't answered yet.
    let level = AccessLevel::AutoAcceptEdits;
    let access = Command::new(
        CommandId::new("access"),
        CommandBody::SetAccessLevel { level },
    );
    adapter.handle_command(access);
    assert_eq!(events(&mut adapter), []);
    let set = json!({"configOptions": [mode_option("plan", &modes)]});
    feed(&mut adapter, &[result(&request, &set)]);
    assert_eq!(events(&mut adapter), [mode_changed(Some(level), true)]);
}

#[test]
fn the_latest_access_level_wins_while_the_agent_leaves_and_enters_plan_mode() {
    let modes = ["plan", "default", "bypassPermissions"];
    let access = |level| CommandBody::SetAccessLevel { level };
    let plan = |enabled| CommandBody::SetPlanMode { enabled };
    let (full, supervised) = (AccessLevel::FullAccess, AccessLevel::Supervised);
    // Nothing is answered before the last command.
    for (commands, sent) in [
        (
            vec![access(full), plan(false), access(supervised)],
            vec!["bypassPermissions", "default"],
        ),
        (
            vec![
                access(full),
                plan(false),
                access(supervised),
                plan(true),
                plan(false),
            ],
            vec!["bypassPermissions", "default", "plan", "default"],
        ),
    ] {
        let mut adapter = ready_with_modes("plan", &modes);
        for body in commands {
            adapter.handle_command(Command::new(CommandId::new("cmd"), body));
        }
        let requests = drain(&mut adapter).writes;
        let values = requests
            .iter()
            .map(|(_, it)| it["params"]["value"].as_str().unwrap());
        assert_eq!(values.collect::<Vec<_>>(), sent);
        for ((_, request), mode) in requests.iter().zip(&sent) {
            let set = json!({"configOptions": [mode_option(mode, &modes)]});
            feed(&mut adapter, &[result(request, &set)]);
        }
        let drained = drain(&mut adapter);
        assert_eq!(drained.writes, [], "nothing goes back to full access");
        assert_eq!(
            drained.events.last(),
            Some(&mode_changed(Some(supervised), false))
        );
    }
}

/// An open session with these modes, whose events were seen.
fn ready_with_modes(current: &str, modes: &[&str]) -> AcpAdapter {
    let mut adapter = ready(&v2_agent());
    let options = json!([mode_option(current, modes)]);
    feed(
        &mut adapter,
        &[update(&json!({
            "sessionUpdate": "config_option_update", "configOptions": options,
        }))],
    );
    events(&mut adapter);
    adapter
}

#[test]
fn a_mode_the_agent_refuses_is_reported_with_the_one_that_still_holds() {
    let mut adapter = ready_with_modes("bypassPermissions", &["bypassPermissions", "default"]);
    let level = CommandBody::SetAccessLevel {
        level: AccessLevel::Supervised,
    };
    adapter.handle_command(Command::new(CommandId::new("cmd-1"), level));
    let drained = drain(&mut adapter);
    let [(Some(_), request)] = drained.writes.as_slice() else {
        panic!("expected one request, got {:?}", drained.writes);
    };
    feed(&mut adapter, &[error(request, -32603, "not here")]);
    let reported = events(&mut adapter);
    assert!(matches!(reported[0].kind, EventKind::Notice { .. }));
    assert_eq!(
        reported[1..],
        [mode_changed(Some(AccessLevel::FullAccess), false)]
    );
}

#[test]
fn an_item_that_makes_no_sense_does_not_keep_a_session_from_opening() {
    let switch = json!({
        "configId": "fast", "name": "Fast", "category": "model", "type": "_slider",
        "currentValue": "high",
    });
    let opened = json!({
        "sessionId": "sess-1",
        "configOptions": [{"name": 1}, switch, mode_option("default", &["default"])],
        "availableCommands": [7, {"type": "command", "name": "help", "description": ""}],
    });
    let live = live_capabilities_with(&v2_agent(), &opened);
    assert!(live.supports(Capability::SupervisedAccess));
    assert!(
        !live.supports(Capability::SetModel),
        "a slider isn't a choice"
    );

    // A v1 plan is read without the step that is wrong, too.
    let (mut v1, _) = working_v1();
    let entries =
        json!([{"content": 1}, {"content": "Go", "priority": "low", "status": "pending"}]);
    feed(
        &mut v1,
        &[update(
            &json!({"sessionUpdate": "plan", "entries": entries}),
        )],
    );
    let steps = vec![TodoItem::new("Go", TodoStatus::Pending)];
    let plan = PlanContent::Steps { steps };
    assert_eq!(
        events(&mut v1),
        [Event::new(EventKind::PlanUpdated { plan })]
    );
}

// --- Fork & Rewind ------------------------------------------------------------------------

#[test]
fn fork_whole_session_works_for_v1_and_v2_and_fails_when_unadvertised() {
    let mut v1 = v1_agent();
    v1["agentCapabilities"]["sessionCapabilities"] = json!({"fork": {}});
    let mut v2 = v2_agent();
    v2["capabilities"]["session"]["fork"] = json!({});

    for agent in [v1, v2] {
        let mut adapter = adapter(HeadlessSession::Fork {
            parent_session_id: NativeSessionId::new("parent-1"),
            at: None,
            session_id: None,
        });
        let init = written(&mut adapter);
        feed(&mut adapter, &[result(&init, &agent)]);
        let fork = written(&mut adapter);
        assert_eq!(fork["method"], "session/fork");
        assert_eq!(fork["params"]["sessionId"], "parent-1");
        assert_eq!(fork["params"]["cwd"], "/work");

        feed(
            &mut adapter,
            &[result(&fork, &json!({"sessionId": "child-fork"}))],
        );
        let evs = events(&mut adapter);
        assert!(capabilities(&evs).supports(Capability::Fork));
        assert!(adapter.has_saved_session());
        assert_eq!(
            evs[1],
            Event::new(EventKind::SessionSwitched {
                from: NativeSessionId::new("parent-1"),
                to: NativeSessionId::new("child-fork"),
                cause: SwitchCause::Fork,
            })
        );
    }

    // Without fork advertised, the adapter refuses cleanly.
    let mut bare = adapter(HeadlessSession::Fork {
        parent_session_id: NativeSessionId::new("parent-1"),
        at: None,
        session_id: None,
    });
    let init = written(&mut bare);
    feed(&mut bare, &[result(&init, &v2_agent())]);
    let drained = drain(&mut bare);
    assert!(drained.writes.is_empty());
    assert_eq!(drained.exits.len(), 1);
    assert!(drained.exits[0].contains("can't fork"));
}

/// An update that announces a cursor `position` a message of the agent's or the user's.
fn cursor(id: &str, position: &str, anchor: &str, message: &str, uses: &Value) -> Value {
    json!({
        "sessionUpdate": "cursor_update", "cursorId": id, "capabilities": uses,
        "anchor": {"type": anchor, "messageId": message, "position": position},
    })
}

fn whole_message(kind: &str, id: &str) -> Value {
    json!({"sessionUpdate": kind, "messageId": id, "content": [{"type": "text", "text": id}]})
}

fn fork_after(message: &str, agent: &Value) -> (AcpAdapter, Drained) {
    let mut adapter = adapter(HeadlessSession::Fork {
        parent_session_id: NativeSessionId::new("parent-1"),
        at: Some(Anchor::acp_message_id(message)),
        session_id: None,
    });
    let init = written(&mut adapter);
    feed(&mut adapter, &[result(&init, agent)]);
    let drained = drain(&mut adapter);
    (adapter, drained)
}

#[test]
fn a_fork_after_a_message_takes_the_cursor_at_its_end() {
    let mut agent = v2_agent();
    agent["capabilities"]["session"]["fork"] = json!({});
    for (message, fork) in [
        // The agent offers to cut before the next user message.
        ("agent-1", Some("cur-1")),
        ("agent-2", None),
        ("unknown", None),
    ] {
        let (mut adapter, drained) = fork_after(message, &agent);
        let resume = &drained.writes[0].1;
        assert_eq!(resume["method"], "session/resume");
        assert_eq!(
            resume["params"],
            json!({"sessionId": "parent-1", "cwd": "/work", "replayFrom": {"type": "start"}})
        );
        let replayed = [
            whole_message("user_message", "user-1"),
            whole_message("agent_message", "agent-1"),
            json!({
                "sessionUpdate": "tool_call_update", "toolCallId": "call-1", "title": "Look",
                "status": "completed",
            }),
            whole_message("user_message", "user-2"),
            cursor(
                "cur-1",
                "before",
                "user_message",
                "user-2",
                &json!({"fork": {}}),
            ),
            whole_message("agent_message", "agent-2"),
            cursor(
                "cur-2",
                "after",
                "agent_message",
                "agent-2",
                &json!({"rewind": {}}),
            ),
        ];
        let replayed = replayed.map(|update| update_in("parent-1", &update));
        feed(&mut adapter, &replayed);
        assert_eq!(events(&mut adapter), [], "Steady has the conversation");

        let mut adapter = round_trip(&adapter);
        feed(&mut adapter, &[result(resume, &json!({}))]);
        let Some(cursor) = fork else {
            assert_gave_up(&mut adapter, "after that message");
            continue;
        };
        let fork = written(&mut adapter);
        assert_eq!(fork["method"], "session/fork");
        assert_eq!(
            fork["params"],
            json!({"sessionId": "parent-1", "cwd": "/work", "cursorId": cursor})
        );
        feed(
            &mut adapter,
            &[result(&fork, &json!({"sessionId": "fork-1"}))],
        );
        assert_eq!(
            events(&mut adapter)[1],
            Event::new(EventKind::SessionSwitched {
                from: NativeSessionId::new("parent-1"),
                to: NativeSessionId::new("fork-1"),
                cause: SwitchCause::Fork,
            })
        );
    }
}

#[test]
fn a_fork_can_be_far_back() {
    let mut agent = v2_agent();
    agent["capabilities"]["session"]["fork"] = json!({});
    let (mut adapter, drained) = fork_after("agent-0", &agent);
    for turn in 0..600 {
        let id = format!("agent-{turn}");
        let at_end = cursor(
            &format!("cur-{turn}"),
            "after",
            "agent_message",
            &id,
            &json!({"fork": {}}),
        );
        let replayed = [whole_message("agent_message", &id), at_end];
        feed(&mut adapter, &replayed.map(|it| update_in("parent-1", &it)));
    }
    feed(&mut adapter, &[result(&drained.writes[0].1, &json!({}))]);
    assert_eq!(written(&mut adapter)["params"]["cursorId"], "cur-0");
}

#[test]
fn a_v1_agent_cannot_fork_after_a_message() {
    let mut agent = v1_agent();
    agent["agentCapabilities"]["sessionCapabilities"] = json!({"fork": {}});
    let (_, drained) = fork_after("agent-1", &agent);
    assert!(drained.writes.is_empty());
    assert!(drained.exits[0].contains("as a whole"), "{drained:?}");
}

fn rewind_to(adapter: &mut AcpAdapter, message: &str) -> Drained {
    let anchor = Anchor::acp_message_id(message);
    let id = CommandId::new("rewind");
    adapter.handle_command(Command::new(id, CommandBody::RewindTo { anchor }));
    drain(adapter)
}

fn notices(events: &[Event]) -> Vec<(NoticeLevel, &str)> {
    let notices = events.iter().filter_map(|event| match &event.kind {
        EventKind::Notice { level, text } => Some((*level, text.as_str())),
        _ => None,
    });
    notices.collect()
}

#[test]
fn a_session_rewinds_to_the_cursors_the_agent_offers() {
    let mut adapter = ready(&v2_agent());
    let rewind = json!({"rewind": {}});
    feed(
        &mut adapter,
        &[
            whole_message("user_message", "user-1"),
            cursor("cur-1", "before", "user_message", "user-1", &rewind),
            whole_message("agent_message", "agent-1"),
            cursor(
                "cur-2",
                "after",
                "agent_message",
                "agent-1",
                &json!({"fork": {}}),
            ),
        ]
        .map(|update_| update(&update_)),
    );
    // Before the first message there is nothing to name as the last one to keep.
    let started = |event: &&Event| matches!(event.kind, EventKind::SessionStarted { .. });
    assert_eq!(events(&mut adapter).iter().filter(started).count(), 0);
    let refused = rewind_to(&mut adapter, "agent-1");
    assert!(refused.writes.is_empty());
    assert_eq!(notices(&refused.events)[0].0, NoticeLevel::Warning);

    feed(
        &mut adapter,
        &[
            whole_message("user_message", "user-2"),
            cursor("cur-3", "before", "user_message", "user-2", &rewind),
            whole_message("agent_message", "agent-2"),
            cursor("cur-4", "after", "agent_message", "agent-2", &rewind),
        ]
        .map(|update_| update(&update_)),
    );
    // The session says that it can be rewound as soon as it can, and only once.
    let offered = events(&mut adapter);
    assert_eq!(offered.iter().filter(started).count(), 1);
    assert!(capabilities(&offered).supports(Capability::Rewind));

    let mut adapter = round_trip(&adapter);
    let sent = rewind_to(&mut adapter, "agent-1").writes;
    let request = &sent[0].1;
    assert_eq!(request["method"], "session/rewind");
    assert_eq!(
        request["params"],
        json!({"sessionId": "sess-1", "cursorId": "cur-3"})
    );
    let mut adapter = round_trip(&adapter);
    feed(
        &mut adapter,
        &[
            update(&json!({"sessionUpdate": "session_rewound", "cursorId": "cur-3"})),
            result(request, &json!({})),
        ],
    );
    // What came after it is gone, along with the cursors there.
    let rewound = events(&mut adapter);
    assert_eq!(notices(&rewound), []);
    assert!(!capabilities(&rewound).supports(Capability::Rewind));
    assert!(rewind_to(&mut adapter, "agent-2").writes.is_empty());

    // An agent can also do it by itself, which the Thread doesn't follow.
    feed(
        &mut adapter,
        &[update(
            &json!({"sessionUpdate": "session_rewound", "cursorId": "cur-2"}),
        )],
    );
    assert_eq!(notices(&events(&mut adapter))[0].0, NoticeLevel::Warning);
}

/// The cursor that a rewind to a message asks for, or `None` if that isn't offered.
fn rewinds_with(adapter: &mut AcpAdapter, message: &str) -> Option<Value> {
    let sent = rewind_to(adapter, message).writes;
    Some(sent.first()?.1["params"]["cursorId"].clone())
}

#[test]
fn a_cursor_beside_a_prompt_is_placed_however_late_its_message_comes() {
    let rewind = json!({"rewind": {}});
    let after_prompt = cursor("cur-1", "after", "user_message", "user-1", &rewind);
    let before_next = cursor("cur-2", "before", "user_message", "user-2", &rewind);
    let answer = |request: &Value, id: &str| result(request, &json!({"messageId": id}));

    // The answer names the message, and the agent never repeats it.
    let mut adapter = ready(&v2_agent());
    let first = prompt(&mut adapter, "cmd-1", "One");
    feed(&mut adapter, &[update(&after_prompt)]);
    assert_eq!(events(&mut adapter), [], "the message isn't known yet");
    feed(&mut adapter, &[answer(&first, "user-1")]);
    assert!(capabilities(&events(&mut adapter)).supports(Capability::Rewind));
    assert_eq!(rewinds_with(&mut adapter, "user-1"), Some(json!("cur-1")));

    // The same when only an update names it.
    let mut elsewhere = ready(&v2_agent());
    feed(
        &mut elsewhere,
        &[
            update(&after_prompt),
            update(&whole_message("user_message", "user-1")),
        ],
    );
    assert!(capabilities(&events(&mut elsewhere)).supports(Capability::Rewind));

    // The agent works on the next one before it says what that is called.
    let mut adapter = ready(&v2_agent());
    let second = prompt(&mut adapter, "cmd-2", "Two");
    feed(
        &mut adapter,
        &[
            update(&whole_message("agent_message", "agent-1")),
            state("running"),
            update(&whole_message("agent_message", "agent-2")),
            update(&whole_message("user_message", "user-2")),
            update(&before_next),
            answer(&second, "user-2"),
        ],
    );
    assert!(capabilities(&events(&mut adapter)).supports(Capability::Rewind));
    let mut adapter = round_trip(&adapter);
    assert_eq!(rewinds_with(&mut adapter, "agent-2"), None);
    assert_eq!(rewinds_with(&mut adapter, "agent-1"), Some(json!("cur-2")));
}

#[test]
fn a_prompt_that_waits_for_the_next_turn_is_placed_there() {
    let before_next = cursor(
        "cur-2",
        "before",
        "user_message",
        "user-2",
        &json!({"rewind": {}}),
    );
    let mut adapter = ready(&v2_agent());
    let first = prompt(&mut adapter, "cmd-1", "One");
    let second = prompt(&mut adapter, "cmd-2", "Two");
    let answer = |request: &Value, id: &str| result(request, &json!({"messageId": id}));
    feed(
        &mut adapter,
        &[
            state("running"),
            answer(&first, "user-1"),
            update(&whole_message("agent_message", "agent-1")),
            idle("end_turn"),
            update(&whole_message("user_message", "user-2")),
            update(&before_next),
            answer(&second, "user-2"),
        ],
    );
    events(&mut adapter);
    assert_eq!(rewinds_with(&mut adapter, "user-1"), None);
    assert_eq!(rewinds_with(&mut adapter, "agent-1"), Some(json!("cur-2")));
}

#[test]
fn a_rewind_to_an_unknown_cursor_leaves_nothing_to_rewind_to() {
    let rewind = json!({"rewind": {}});
    let mut adapter = ready(&v2_agent());
    let at_end =
        |id: &str, message: &str| update(&cursor(id, "after", "agent_message", message, &rewind));
    let message = |id: &str| update(&whole_message("agent_message", id));
    feed(
        &mut adapter,
        &[message("agent-1"), at_end("cur-1", "agent-1")],
    );
    events(&mut adapter);
    let rewound = json!({"sessionUpdate": "session_rewound", "cursorId": "before-the-resume"});
    feed(&mut adapter, &[update(&rewound)]);
    assert!(!capabilities(&events(&mut adapter)).supports(Capability::Rewind));
    assert_eq!(rewinds_with(&mut adapter, "agent-1"), None);

    feed(
        &mut adapter,
        &[message("agent-2"), at_end("cur-2", "agent-2")],
    );
    assert_eq!(rewinds_with(&mut adapter, "agent-2"), Some(json!("cur-2")));
}

#[test]
fn a_message_is_told_from_a_thought_with_its_id() {
    let rewind = json!({"rewind": {}});
    let mut adapter = ready(&v2_agent());
    let updates = [
        whole_message("agent_thought", "same"),
        whole_message("agent_message", "same"),
        cursor("cur-1", "after", "agent_message", "same", &rewind),
    ];
    feed(&mut adapter, &updates.map(|it| update(&it)));
    events(&mut adapter);
    assert_eq!(rewinds_with(&mut adapter, "same"), Some(json!("cur-1")));
}

#[test]
fn a_rewind_is_no_longer_offered_once_its_message_is_forgotten() {
    let mut adapter = ready(&v2_agent());
    let at_start = cursor(
        "cur-1",
        "after",
        "agent_message",
        "agent-0",
        &json!({"rewind": {}}),
    );
    feed(
        &mut adapter,
        &[
            update(&whole_message("agent_message", "agent-0")),
            update(&at_start),
        ],
    );
    assert!(capabilities(&events(&mut adapter)).supports(Capability::Rewind));
    for number in 1..=512 {
        let id = format!("agent-{number}");
        feed(
            &mut adapter,
            &[update(&whole_message("agent_message", &id))],
        );
    }
    assert!(!capabilities(&events(&mut adapter)).supports(Capability::Rewind));
}

#[test]
fn a_refused_rewind_says_why() {
    let mut adapter = ready(&v2_agent());
    let at_end = cursor(
        "cur-1",
        "after",
        "agent_message",
        "agent-1",
        &json!({"rewind": {}}),
    );
    feed(
        &mut adapter,
        &[whole_message("agent_message", "agent-1"), at_end].map(|update_| update(&update_)),
    );
    events(&mut adapter);
    let sent = rewind_to(&mut adapter, "agent-1").writes;
    feed(&mut adapter, &[error(&sent[0].1, -32602, "too long ago")]);
    let refused = events(&mut adapter);
    let (level, text) = notices(&refused)[0];
    assert_eq!(level, NoticeLevel::Error);
    assert!(text.contains("too long ago"), "{text}");
}

// --- Child sessions / Subagents -----------------------------------------------------------

#[test]
fn child_sessions_scope_events_gate_stop_subagent_and_survive_restarts() {
    let mut adapter = working_v2();
    feed(
        &mut adapter,
        &[
            update(&json!({
                "sessionUpdate": "subagent_update",
                "sessionId": "child-1",
                "title": "Researcher",
                "description": "Inspect crates",
                "capabilities": {"cancel": {}},
                "state": {"state": "running"},
            })),
            update(&json!({
                "sessionUpdate": "subagent_update",
                "sessionId": "child-2",
                "title": "Reviewer",
                "state": {"state": "running"},
            })),
        ],
    );
    let scope1 = SubagentScope::new("child-1");
    let scope2 = SubagentScope::new("child-2");
    let mut evs = events(&mut adapter);
    // That a Subagent can be stopped is news about the session.
    let news = evs.remove(1);
    assert!(capabilities(&[news]).supports(Capability::StopSubagent));
    assert_eq!(
        evs,
        [
            Event::new(EventKind::SubagentStarted {
                subagent: scope1.clone(),
                call_id: None,
                description: "Researcher".to_owned(),
                agent_type: None,
                prompt: None,
            }),
            Event::new(EventKind::SubagentStarted {
                subagent: scope2.clone(),
                call_id: None,
                description: "Reviewer".to_owned(),
                agent_type: None,
                prompt: None,
            }),
        ]
    );

    // Child text, tool calls, plans, permissions, and nested grandchildren carry child scopes.
    feed(
        &mut adapter,
        &[
            update_in(
                "child-1",
                &json!({
                    "sessionUpdate": "agent_message_chunk", "messageId": "cm-1",
                    "content": {"type": "text", "text": "Reading"},
                }),
            ),
            update_in(
                "child-1",
                &json!({
                    "sessionUpdate": "tool_call_update", "toolCallId": "cc-1",
                    "title": "Read file", "kind": "read", "status": "in_progress",
                }),
            ),
            update_in(
                "child-1",
                &json!({
                    "sessionUpdate": "plan_update",
                    "plan": {"type": "markdown", "planId": "cp-1", "content": "Check lib.rs"},
                }),
            ),
            update_in(
                "child-1",
                &json!({
                    "sessionUpdate": "subagent_update",
                    "sessionId": "grand-1",
                    "description": "Nested helper",
                    "state": {"state": "running"},
                }),
            ),
            update_in(
                "grand-1",
                &json!({
                    "sessionUpdate": "agent_message_chunk", "messageId": "gm-1",
                    "content": {"type": "text", "text": "Nested"},
                }),
            ),
            json!({
                "jsonrpc": "2.0", "id": 61, "method": "session/request_permission",
                "params": {
                    "sessionId": "child-1",
                    "title": "Child read",
                    "options": [{"optionId": "ok", "name": "Allow", "kind": "allow_once"}],
                },
            }),
        ],
    );
    let evs = events(&mut adapter);
    // 0: started(cm-1), 1: delta(cm-1), 2: finished(cm-1), 3: tool_call_started(cc-1),
    // 4: plan_updated(cp-1), 5: subagent_started(grand-1) [all scoped to child-1];
    // 6: started(gm-1), 7: delta(gm-1) [scoped to grand-1];
    // 8: approval_requested(61) [scoped to child-1].
    assert_eq!(evs.len(), 9, "{evs:?}");
    assert!(evs[0..6].iter().all(|e| e.scope.as_ref() == Some(&scope1)));
    assert!(matches!(
        &evs[4].kind,
        EventKind::PlanUpdated { plan: PlanContent::Markdown { text } } if text == "Check lib.rs"
    ));
    assert!(matches!(
        &evs[5].kind,
        EventKind::SubagentStarted { subagent, .. } if subagent.as_str() == "grand-1"
    ));
    assert!(
        evs[6..8]
            .iter()
            .all(|e| e.scope == Some(SubagentScope::new("grand-1")))
    );
    assert_eq!(evs[8].scope.as_ref(), Some(&scope1));
    let EventKind::ApprovalRequested {
        request_id: child_req,
        ..
    } = &evs[8].kind
    else {
        panic!("{evs:?}");
    };
    let child_req = child_req.clone();

    // Restart preserves child sessions, cancel capabilities, and child open requests.
    let mut adapter = round_trip(&adapter);

    // child-2 has no capabilities.cancel, so StopSubagent is refused.
    adapter.handle_command(Command::new(
        CommandId::new("cmd-stop-2"),
        CommandBody::StopSubagent {
            subagent: scope2.clone(),
        },
    ));
    let drained = drain(&mut adapter);
    assert!(drained.writes.is_empty());
    assert!(matches!(
        &drained.events[..],
        [Event {
            kind: EventKind::Notice {
                level: NoticeLevel::Warning,
                ..
            },
            ..
        }]
    ));

    // child-1 advertises capabilities.cancel, so StopSubagent cancels child-1 and its open request.
    adapter.handle_command(Command::new(
        CommandId::new("cmd-stop-1"),
        CommandBody::StopSubagent {
            subagent: scope1.clone(),
        },
    ));
    let drained = drain(&mut adapter);
    assert_eq!(
        drained.writes,
        [
            (
                Some(CommandId::new("cmd-stop-1")),
                json!({"jsonrpc": "2.0", "method": "session/cancel", "params": {"sessionId": "child-1"}})
            ),
            (
                None,
                json!({"jsonrpc": "2.0", "id": 61, "result": {"outcome": {"outcome": "cancelled"}}})
            ),
        ]
    );
    assert_eq!(
        drained.events,
        [Event::new(EventKind::RequestWithdrawn {
            request_id: child_req,
        })
        .with_scope(scope1.clone())]
    );

    let not_stoppable = Event::new(EventKind::SessionStarted {
        session_id: NativeSessionId::new("sess-1"),
        harness_version: Some("1.2.3".to_owned()),
        capabilities: live_capabilities(&v2_agent()),
    });
    // Child state_update: idle AND mirrored parent subagent_update: idle finish child-1 only once.
    feed(
        &mut adapter,
        &[
            update_in(
                "child-1",
                &json!({"sessionUpdate": "state_update", "state": "idle", "stopReason": "cancelled", "background": []}),
            ),
            update(&json!({
                "sessionUpdate": "subagent_update",
                "sessionId": "child-1",
                "capabilities": null,
                "state": {"state": "idle", "stopReason": "cancelled"},
            })),
        ],
    );
    let evs = events(&mut adapter);
    assert_eq!(
        evs,
        [
            Event::new(EventKind::ToolCallFinished {
                call_id: ToolCallId::new("cc-1"),
                status: ToolCallStatus::Failed,
                result: None,
                images: Vec::new(),
            })
            .with_scope(scope1.clone()),
            Event::new(EventKind::SubagentFinished {
                subagent: scope1.clone(),
                outcome: SubagentOutcome::Stopped,
                result: None,
            }),
            // Nothing can be stopped any more.
            not_stoppable,
        ]
    );

    // Clearing capabilities disables StopSubagent even if child-1 is reused later.
    feed(
        &mut adapter,
        &[update(&json!({
            "sessionUpdate": "subagent_update",
            "sessionId": "child-1",
            "state": {"state": "running"},
        }))],
    );
    assert_eq!(
        events(&mut adapter),
        [Event::new(EventKind::SubagentStarted {
            subagent: scope1.clone(),
            call_id: None,
            description: "Researcher".to_owned(),
            agent_type: None,
            prompt: None,
        })]
    );
    adapter.handle_command(Command::new(
        CommandId::new("cmd-stop-cleared"),
        CommandBody::StopSubagent { subagent: scope1 },
    ));
    let drained = drain(&mut adapter);
    assert!(drained.writes.is_empty());
    assert!(matches!(
        &drained.events[..],
        [Event {
            kind: EventKind::Notice {
                level: NoticeLevel::Warning,
                ..
            },
            ..
        }]
    ));

    // EOF finishes all still-running subagents (child-1, child-2, grand-1).
    adapter.finish_output(OutputStream::Stdout);
    let eof_events = events(&mut adapter);
    let finished: Vec<&str> = eof_events
        .iter()
        .filter_map(|e| match &e.kind {
            EventKind::SubagentFinished {
                subagent,
                outcome: SubagentOutcome::Failed { .. },
                ..
            } => Some(subagent.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(finished, ["grand-1", "child-1", "child-2"]);
}

#[test]
fn an_idle_subagent_is_not_started_again_by_what_it_left_running() {
    let mut adapter = working_v2();
    let call = |status: &str| {
        json!({
            "sessionUpdate": "tool_call_update", "toolCallId": "watch", "title": "Watch",
            "status": status,
        })
    };
    let child = json!({
        "sessionUpdate": "subagent_update", "sessionId": "child-1", "title": "Reviewer",
        "capabilities": {"cancel": {}}, "state": {"state": "running"},
    });
    let state = |state: &str| {
        json!({
            "sessionUpdate": "state_update", "state": state, "stopReason": "cancelled",
            "background": [{"type": "tool_call", "toolCallId": "watch"}],
        })
    };
    let of_call = json!({"type": "tool_call", "toolCall": {"toolCallId": "watch"}});
    feed(
        &mut adapter,
        &[
            update(&child),
            update_in("child-1", &call("in_progress")),
            update_in("child-1", &state("running")),
            permission_in("child-1", 1, &of_call),
            permission_in("child-1", 2, &Value::Null),
        ],
    );
    drain(&mut adapter);
    let stop = CommandBody::StopSubagent {
        subagent: SubagentScope::new("child-1"),
    };
    adapter.handle_command(Command::new(CommandId::new("stop"), stop));
    assert_eq!(cancelled(&drain(&mut adapter)), [2]);

    feed(&mut adapter, &[update_in("child-1", &state("idle"))]);
    let drained = drain(&mut adapter);
    assert_eq!(cancelled(&drained), Vec::<&Value>::new());
    assert_eq!(drained.events.len(), 1, "{:?}", drained.events);
    let mut adapter = round_trip(&adapter);
    feed(&mut adapter, &[update_in("child-1", &call("completed"))]);
    let finished = call_finished("watch", ToolCallStatus::Completed, None);
    assert_eq!(
        events(&mut adapter),
        [finished.with_scope(SubagentScope::new("child-1"))]
    );
}

fn permission_in(session: &str, id: u64, subject: &Value) -> Value {
    json!({
        "jsonrpc": "2.0", "id": id, "method": "session/request_permission", "params": {
            "sessionId": session, "title": "Go on?", "subject": subject,
            "options": [{"optionId": "yes", "name": "Yes", "kind": "allow_once"}],
        },
    })
}

/// The agent's ids of the requests that were cancelled.
fn cancelled(drained: &Drained) -> Vec<&Value> {
    let cancelled = json!({"outcome": {"outcome": "cancelled"}});
    let answers = drained.writes.iter().map(|(_, message)| message);
    let answers = answers.filter(|message| message["result"] == cancelled);
    answers.map(|message| &message["id"]).collect()
}

#[test]
fn stopping_a_turn_leaves_the_requests_of_other_work_open() {
    let mut adapter = working_v2();
    let server = json!({
        "sessionUpdate": "tool_call_update", "toolCallId": "server", "title": "Dev server",
        "status": "completed", "content": [{"type": "terminal", "terminalId": "term-1"}],
    });
    let child = json!({
        "sessionUpdate": "subagent_update", "sessionId": "child-1", "title": "Reviewer",
        "state": {"state": "running"},
    });
    let background = json!({
        "sessionUpdate": "state_update", "state": "running",
        "background": [{"type": "terminal", "terminalId": "term-1"}],
    });
    let in_terminal =
        json!({"type": "command", "command": "x", "cwd": "/", "terminalId": "term-1"});
    let of_call = json!({"type": "tool_call", "toolCall": {"toolCallId": "server"}});
    feed(
        &mut adapter,
        &[
            update(&server),
            update(&child),
            update(&background),
            permission_in("sess-1", 1, &Value::Null),
            permission_in("sess-1", 2, &in_terminal),
            permission_in("sess-1", 3, &of_call),
            permission_in("child-1", 4, &Value::Null),
        ],
    );
    drain(&mut adapter);
    adapter.handle_command(Command::interrupt(CommandId::new("stop")));
    let drained = drain(&mut adapter);
    assert_eq!(drained.writes[0].1["method"], "session/cancel");
    assert_eq!(cancelled(&drained), [1]);
    assert_eq!(adapter.open_requests().len(), 3);

    // The Subagent was stopped along with the Turn, which only its own state tells.
    let stopped = json!({
        "sessionUpdate": "state_update", "state": "idle", "stopReason": "cancelled",
    });
    feed(&mut adapter, &[update_in("child-1", &stopped)]);
    assert_eq!(cancelled(&drain(&mut adapter)), [4]);
}

#[test]
fn a_subagent_starts_with_its_work_and_not_with_its_announcement() {
    let announcement = json!({
        "sessionUpdate": "subagent_update", "sessionId": "child-1", "title": "Reviewer",
    });
    let started = Event::new(EventKind::SubagentStarted {
        subagent: SubagentScope::new("child-1"),
        call_id: None,
        description: "Reviewer".to_owned(),
        agent_type: None,
        prompt: None,
    });
    let text = json!({
        "sessionUpdate": "agent_message_chunk", "messageId": "m-1",
        "content": {"type": "text", "text": "Hi"},
    });
    let mut adapter = working_v2();
    feed(&mut adapter, &[update(&announcement)]);
    assert_eq!(events(&mut adapter), []);
    feed(&mut adapter, &[update_in("child-1", &text)]);
    assert_eq!(events(&mut adapter)[0], started);

    // One from before the session was loaded has done its work.
    let (mut loaded, load) = resume_with(&v1_agent());
    let mut earlier = announcement;
    earlier["state"] = json!({"state": "running"});
    feed(
        &mut loaded,
        &[
            update(&earlier),
            update_in("child-1", &text),
            result(&load, &json!({})),
        ],
    );
    assert_eq!(events(&mut loaded).len(), 1, "only the session started");
    feed(&mut loaded, &[update_in("child-1", &text)]);
    assert_eq!(events(&mut loaded)[0], started);
}

#[test]
fn requests_of_different_processes_have_different_ids() {
    let id_in = |process: Option<&str>, command: Option<&str>| {
        let mut adapter = adapter(resumed("sess-1"));
        if let Some(process) = process {
            adapter = adapter.with_process_id(process);
        }
        // The next process gets a command that the agent never took again.
        if let Some(command) = command {
            adapter.handle_command(Command::prompt_text(CommandId::new(command), "Hi"));
        }
        let init = written(&mut adapter);
        feed(&mut adapter, &[result(&init, &v2_agent())]);
        let resume = written(&mut adapter);
        let ask = permission_in("sess-1", 1, &Value::Null);
        feed(&mut adapter, &[result(&resume, &json!({})), ask]);
        let EventKind::ApprovalRequested { request_id, .. } = &adapter.open_requests()[0].kind
        else {
            panic!("no approval");
        };
        request_id.clone()
    };
    for command in [None, Some("cmd-1")] {
        assert_ne!(id_in(Some("p-1"), command), id_in(Some("p-2"), command));
    }
    assert_ne!(id_in(None, Some("cmd-1")), id_in(None, Some("cmd-2")));
}

/// A Subagent of the session that says it works.
fn running_child(id: &str) -> Value {
    json!({
        "sessionUpdate": "subagent_update", "sessionId": id, "title": "Reviewer",
        "state": {"state": "running"},
    })
}

#[test]
fn a_v1_turn_starts_with_a_subagent_that_its_prompt_started() {
    let quiet = json!({
        "sessionUpdate": "subagent_update", "sessionId": "child-1", "title": "Reviewer",
    });
    let text = json!({
        "sessionUpdate": "agent_message_chunk", "content": {"type": "text", "text": "Hi"},
    });
    for updates in [
        vec![update(&running_child("child-1"))],
        // The agent doesn't say that it works, but it does.
        vec![update(&quiet), update_in("child-1", &text)],
    ] {
        let mut adapter = ready(&v1_agent());
        prompt(&mut adapter, "cmd-1", "Delegate");
        feed(&mut adapter, &updates);
        let evs = events(&mut adapter);
        assert_eq!(
            evs[..2],
            [turn_started(), user_message(Some("cmd-1"), "Delegate")]
        );
        assert!(
            matches!(evs[2].kind, EventKind::SubagentStarted { .. }),
            "{evs:?}"
        );
    }

    // One that goes on from an earlier Turn says nothing about the next prompt.
    let mut adapter = ready(&v1_agent());
    feed(&mut adapter, &[update(&running_child("child-1"))]);
    events(&mut adapter);
    prompt(&mut adapter, "cmd-1", "And this?");
    feed(
        &mut adapter,
        &[
            update(&running_child("child-1")),
            update_in("child-1", &text),
        ],
    );
    let evs = events(&mut adapter);
    assert!(!evs.contains(&turn_started()), "{evs:?}");
}

#[test]
fn what_another_session_asks_or_starts_is_not_taken_for_this_ones() {
    let form = |session: &str| {
        json!({
            "jsonrpc": "2.0", "id": 7, "method": "elicitation/create", "params": {
                "sessionId": session, "mode": "form", "message": "Odd",
                "requestedSchema": {"type": "object", "properties": {"x": {"type": "object"}}},
            },
        })
    };
    let refuses = |adapter: &mut AcpAdapter, request: Value| {
        feed(adapter, &[request]);
        let drained = drain(adapter);
        assert_eq!(drained.writes[0].1["error"]["code"], -32602);
        assert_eq!(drained.events, []);
    };
    let mut adapter = ready(&v2_agent());
    refuses(&mut adapter, form("other"));
    refuses(&mut adapter, permission_in("other", 8, &Value::Null));

    // The same goes for a session that is still being loaded.
    let (mut loaded, load) = resume_with(&v1_agent());
    refuses(&mut loaded, form("other"));
    let text = json!({
        "sessionUpdate": "agent_message_chunk", "content": {"type": "text", "text": "Hi"},
    });
    feed(
        &mut loaded,
        &[
            update_in("other", &running_child("child-9")),
            result(&load, &json!({})),
        ],
    );
    assert_eq!(events(&mut loaded).len(), 1, "only the session started");
    feed(&mut loaded, &[update_in("child-9", &text)]);
    assert_eq!(events(&mut loaded), []);
}

#[test]
fn a_state_from_before_background_work_had_kinds_is_still_read() {
    let mut adapter = ready(&v2_agent());
    let request = prompt(&mut adapter, "cmd-1", "Watch it");
    let watch = json!({
        "sessionUpdate": "tool_call_update", "toolCallId": "watch", "title": "Watch",
        "status": "in_progress",
    });
    let ends = json!({
        "sessionUpdate": "state_update", "state": "idle", "stopReason": "end_turn",
        "background": [{"type": "tool_call", "toolCallId": "watch"}],
    });
    feed(
        &mut adapter,
        &[state("running"), update(&watch), update(&ends)],
    );
    events(&mut adapter);

    let mut blob = adapter.save_state().unwrap();
    let ending = &mut blob.payload["ending"]["background"];
    assert!(
        !ending.is_null(),
        "the Turn waits for the answer to its prompt"
    );
    *ending = json!({"calls": ["watch"], "terminals": ["term-1"]});
    let mut restored = AcpAdapter::restore_state(&blob).unwrap();
    feed(
        &mut restored,
        &[result(&request, &json!({"messageId": "user-1"}))],
    );
    let evs = events(&mut restored);
    assert_eq!(evs.last(), Some(&turn_finished(TurnOutcome::Completed)));
    let failed = |event: &Event| matches!(event.kind, EventKind::ToolCallFinished { .. });
    assert!(!evs.iter().any(failed), "the call goes on: {evs:?}");
}

// --- Background work & v1/v2 Turn lifecycle -----------------------------------------------

#[test]
fn v2_background_work_maps_all_entries_including_unknown_and_omitted_is_not_reported() {
    let mut adapter = working_v2();
    feed(
        &mut adapter,
        &[
            update(&json!({
                "sessionUpdate": "tool_call_update", "toolCallId": "call-term",
                "title": "Dev server", "kind": "execute", "status": "in_progress",
                "content": [{"type": "terminal", "terminalId": "term-1"}],
            })),
            update(&json!({
                "sessionUpdate": "tool_call_update", "toolCallId": "call-bg",
                "title": "Build watcher", "kind": "execute", "status": "in_progress",
            })),
            update(&json!({
                "sessionUpdate": "subagent_update", "sessionId": "sub-1",
                "title": "Indexer", "state": {"state": "running"},
            })),
            update(&json!({
                "sessionUpdate": "state_update", "state": "idle", "stopReason": "end_turn",
                "background": [
                    {"type": "terminal", "terminalId": "term-1"},
                    {"type": "tool_call", "toolCallId": "call-bg"},
                    {"type": "subagent", "sessionId": "sub-1"},
                    {"type": "_cron", "jobId": "nightly"},
                    {"type": "_sync"},
                ],
            })),
        ],
    );
    let evs = events(&mut adapter);
    let report = evs
        .iter()
        .find_map(|e| match &e.kind {
            EventKind::BackgroundWorkChanged { report } => Some(report.clone()),
            _ => None,
        })
        .expect("BackgroundWorkChanged emitted");
    assert_eq!(
        report,
        BackgroundWorkReport::Reported {
            entries: vec![
                BackgroundWork {
                    id: BackgroundWorkId::new("term-1"),
                    kind: BackgroundWorkKind::Command,
                    description: "Dev server".to_owned(),
                    started_at: None,
                },
                BackgroundWork {
                    id: BackgroundWorkId::new("call-bg"),
                    kind: BackgroundWorkKind::Command,
                    description: "Build watcher".to_owned(),
                    started_at: None,
                },
                BackgroundWork {
                    id: BackgroundWorkId::new("sub-1"),
                    kind: BackgroundWorkKind::Subagent,
                    description: "Indexer".to_owned(),
                    started_at: None,
                },
                BackgroundWork {
                    id: BackgroundWorkId::new("_cron-1"),
                    kind: BackgroundWorkKind::Other,
                    description: "_cron".to_owned(),
                    started_at: None,
                },
                BackgroundWork {
                    id: BackgroundWorkId::new("_sync-1"),
                    kind: BackgroundWorkKind::Other,
                    description: "_sync".to_owned(),
                    started_at: None,
                },
            ],
        }
    );

    // Null or omitted background transitions back to NotReported, deduplicated.
    feed(
        &mut adapter,
        &[
            update(&json!({"sessionUpdate": "state_update", "state": "idle", "background": null})),
            update(&json!({"sessionUpdate": "state_update", "state": "idle"})),
        ],
    );
    assert_eq!(
        events(&mut adapter),
        [Event::new(EventKind::BackgroundWorkChanged {
            report: BackgroundWorkReport::NotReported,
        })]
    );

    // v1 never reports BackgroundWorkChanged.
    let (mut v1, req) = working_v1();
    feed(&mut v1, &[result(&req, &json!({"stopReason": "end_turn"}))]);
    assert!(
        !events(&mut v1)
            .iter()
            .any(|e| matches!(e.kind, EventKind::BackgroundWorkChanged { .. }))
    );
}

#[test]
fn v2_running_without_prompt_starts_turn_and_repeated_idle_is_not_a_new_end() {
    let mut adapter = ready(&v2_agent());
    feed(
        &mut adapter,
        &[
            state("running"),
            chunk_of("a-1", "agent_message_chunk", "Background result"),
            idle("end_turn"),
            idle("end_turn"),
        ],
    );
    assert_eq!(
        events(&mut adapter),
        [
            vec![turn_started()],
            anchored("a-1", message("a-1", &["Background result"])),
            vec![turn_finished(TurnOutcome::Completed)],
        ]
        .concat()
    );
}

#[test]
fn v1_output_after_prompt_response_attaches_to_last_turn_and_never_starts_one() {
    let (mut v1, req) = working_v1();
    let open = json!({
        "sessionUpdate": "tool_call", "toolCallId": "open-call", "title": "Watch",
        "status": "in_progress",
    });
    let answer = result(&req, &json!({"stopReason": "end_turn"}));
    feed(&mut v1, &[update(&open), answer]);
    events(&mut v1);

    let mut done = open;
    done["sessionUpdate"] = json!("tool_call_update");
    done["status"] = json!("completed");
    done["content"] = json!([text_content("built")]);
    feed(&mut v1, &[update(&done)]);
    assert_eq!(
        events(&mut v1),
        [
            output("open-call", "built"),
            call_finished("open-call", ToolCallStatus::Completed, None),
        ]
    );

    feed(
        &mut v1,
        &[
            chunk("agent_message_chunk", "Late note"),
            update(&json!({
                "sessionUpdate": "tool_call_update", "toolCallId": "late-call",
                "title": "Late tool", "status": "completed",
            })),
        ],
    );
    let late = events(&mut v1);
    assert!(!late.is_empty());
    assert!(
        !late.iter().any(|e| matches!(
            e.kind,
            EventKind::TurnStarted { .. } | EventKind::TurnFinished { .. }
        )),
        "{late:?}"
    );
}

#[test]
fn rewind_cursor_miss_holds_following_prompt_until_replaced() {
    let mut adapter = ready(&v2_agent());
    let rewind = Command::new(
        CommandId::new("rewind-miss"),
        CommandBody::RewindTo {
            anchor: Anchor::acp_message_id("missing-msg"),
        },
    );
    let follow_up = Command::prompt_text(CommandId::new("prompt-after-miss"), "Next turn");

    adapter.handle_command(rewind);
    adapter.handle_command(follow_up);
    let drained = drain(&mut adapter);

    assert!(
        drained.writes.is_empty(),
        "prompt after a missed rewind cursor must not be written to the un-rewound session: {:?}",
        drained.writes
    );
    assert_eq!(
        adapter.held_commands(),
        vec![CommandId::new("prompt-after-miss")]
    );
    assert!(
        notices(&drained.events).iter().any(|(level, text)| {
            *level == NoticeLevel::Warning && text.contains("doesn't offer a way to rewind")
        }),
        "expected rewind-unsupported warning notice, got {:?}",
        drained.events
    );
}

#[test]
fn in_flight_rewind_ok_does_not_clear_newer_rewind_failure_or_release_held_prompt() {
    let mut adapter = ready(&v2_agent());
    let rewind = json!({"rewind": {}});
    feed(
        &mut adapter,
        &[
            whole_message("user_message", "user-1"),
            whole_message("agent_message", "agent-1"),
            whole_message("user_message", "user-2"),
            cursor("cur-3", "before", "user_message", "user-2", &rewind),
            whole_message("agent_message", "agent-2"),
            cursor("cur-4", "after", "agent_message", "agent-2", &rewind),
        ]
        .map(|update_| update(&update_)),
    );
    let _ = drain(&mut adapter);

    // 1. First rewind dispatches an in-flight `session/rewind` RPC (`agent-1` -> `cur-3`).
    let first_sent = rewind_to(&mut adapter, "agent-1").writes;
    assert_eq!(first_sent.len(), 1);
    let first_request = &first_sent[0].1;
    assert_eq!(first_request["method"], "session/rewind");

    // 2. Before the agent answers #1, a second rewind misses its cursor (`user-1` has no cursor
    //    after it) and sets `rewind_failed = true`, holding the subsequent prompt `P3`.
    adapter.handle_command(Command::new(
        CommandId::new("rewind-2-miss"),
        CommandBody::RewindTo {
            anchor: Anchor::acp_message_id("user-1"),
        },
    ));
    adapter.handle_command(Command::prompt_text(CommandId::new("prompt-p3"), "P3"));
    let after_miss = drain(&mut adapter);
    assert!(after_miss.writes.is_empty());
    assert_eq!(adapter.held_commands(), vec![CommandId::new("prompt-p3")]);

    // 3. The agent's `Ok` reply to #1 arrives before Steady ends the process: it must NOT clear
    //    `rewind_failed` or release held `P3` to the agent at the older rewind point.
    feed(&mut adapter, &[result(first_request, &json!({}))]);
    let after_ok = drain(&mut adapter);
    assert!(
        after_ok.writes.is_empty(),
        "Ok response to earlier Rewind must not release prompt held after newer rewind failure: {:?}",
        after_ok.writes
    );
    assert_eq!(adapter.held_commands(), vec![CommandId::new("prompt-p3")]);
}

#[test]
fn failed_acp_fork_persists_exit_requested_across_restart() {
    let mut adapter = AcpAdapter::new(
        "/work",
        HeadlessSession::Fork {
            parent_session_id: NativeSessionId::new("parent-sess"),
            at: None,
            session_id: None,
        },
    )
    .unwrap();
    assert!(!adapter.exit_requested());
    let init = drain(&mut adapter).writes.remove(0).1;
    feed(
        &mut adapter,
        &[result(
            &init,
            &json!({
                "protocolVersion": 2,
                "info": {"name": "some-agent", "version": "1.0.0"},
                "capabilities": {"session": {}},
            }),
        )],
    );
    let drained = drain(&mut adapter);
    assert_eq!(drained.exits.len(), 1);
    assert!(adapter.exit_requested());
    assert!(round_trip(&adapter).exit_requested());
}

#[test]
fn generic_acp_sessions_report_models_and_learn_efforts_per_model() {
    let mut adapter = adapter(new_session());
    let init = written(&mut adapter);
    feed(&mut adapter, &[result(&init, &v2_agent())]);
    let open = written(&mut adapter);
    feed(
        &mut adapter,
        &[result(
            &open,
            &json!({
                "sessionId": "sess-1",
                "configOptions": [
                    {
                        "configId": "model",
                        "name": "Model",
                        "category": "model",
                        "type": "select",
                        "currentValue": "big-2",
                        "options": [
                            {"value": "big-2", "name": "Big 2", "description": "Deep reasoning"},
                            {"value": "fast-2", "name": "Fast 2"},
                        ],
                    },
                    {
                        "configId": "effort",
                        "name": "Effort",
                        "category": "thought_level",
                        "type": "select",
                        "currentValue": "low",
                        "options": [
                            {"value": "low", "name": "Low"},
                            {"value": "high", "name": "High"},
                        ],
                    },
                ],
            }),
        )],
    );
    let evs = events(&mut adapter);
    assert!(
        evs.contains(&Event::new(EventKind::ModelsChanged {
            models: vec![
                HarnessModel {
                    id: "big-2".to_owned(),
                    name: "Big 2".to_owned(),
                    description: Some("Deep reasoning".to_owned()),
                    effort_levels: Some(vec!["low".to_owned(), "high".to_owned()]),
                    default_effort: Some("low".to_owned()),
                },
                HarnessModel {
                    id: "fast-2".to_owned(),
                    name: "Fast 2".to_owned(),
                    description: None,
                    effort_levels: None,
                    default_effort: None,
                },
            ],
            default_model: Some("big-2".to_owned()),
        })),
        "expected ModelsChanged in {evs:?}"
    );

    // Switching models learns effort levels for the newly selected model while keeping the
    // session's initial default_model and earlier model's effort levels.
    let set_model = send(
        &mut adapter,
        Command::new(
            CommandId::new("cmd-model"),
            CommandBody::SetModel {
                model: "fast-2".to_owned(),
            },
        ),
    );
    feed(
        &mut adapter,
        &[result(
            &set_model,
            &json!({
                "configOptions": [
                    {
                        "configId": "model",
                        "name": "Model",
                        "category": "model",
                        "type": "select",
                        "currentValue": "fast-2",
                        "options": [
                            {"value": "big-2", "name": "Big 2", "description": "Deep reasoning"},
                            {"value": "fast-2", "name": "Fast 2"},
                        ],
                    },
                    {
                        "configId": "effort",
                        "name": "Effort",
                        "category": "thought_level",
                        "type": "select",
                        "currentValue": "medium",
                        "options": [
                            {"value": "minimal", "name": "Minimal"},
                            {"value": "medium", "name": "Medium"},
                        ],
                    },
                ],
            }),
        )],
    );
    let after_switch = events(&mut adapter);
    assert!(
        after_switch.contains(&Event::new(EventKind::ModelsChanged {
            models: vec![
                HarnessModel {
                    id: "big-2".to_owned(),
                    name: "Big 2".to_owned(),
                    description: Some("Deep reasoning".to_owned()),
                    effort_levels: Some(vec!["low".to_owned(), "high".to_owned()]),
                    default_effort: Some("low".to_owned()),
                },
                HarnessModel {
                    id: "fast-2".to_owned(),
                    name: "Fast 2".to_owned(),
                    description: None,
                    effort_levels: Some(vec!["minimal".to_owned(), "medium".to_owned()]),
                    default_effort: None,
                },
            ],
            default_model: Some("big-2".to_owned()),
        })),
        "expected updated ModelsChanged in {after_switch:?}"
    );

    // State round-trips without emitting duplicate ModelsChanged on unchanged config update.
    let mut restored = round_trip(&adapter);
    feed(
        &mut restored,
        &[update(&json!({
            "sessionUpdate": "config_option_update",
            "configOptions": [
                {
                    "configId": "model",
                    "name": "Model",
                    "category": "model",
                    "type": "select",
                    "currentValue": "fast-2",
                    "options": [
                        {"value": "big-2", "name": "Big 2", "description": "Deep reasoning"},
                        {"value": "fast-2", "name": "Fast 2"},
                    ],
                },
                {
                    "configId": "effort",
                    "name": "Effort",
                    "category": "thought_level",
                    "type": "select",
                    "currentValue": "minimal",
                    "options": [
                        {"value": "minimal", "name": "Minimal"},
                        {"value": "medium", "name": "Medium"},
                    ],
                },
            ],
        }))],
    );
    let after_effort = events(&mut restored);
    assert!(
        !after_effort
            .iter()
            .any(|event| matches!(event.kind, EventKind::ModelsChanged { .. })),
        "unchanged models must not emit duplicate ModelsChanged: {after_effort:?}"
    );

    // Resumed sessions report available models and current model's efforts, but do not guess
    // default_model or default_effort.
    let mut resumed_adapter = self::adapter(resumed("sess-1"));
    let init = written(&mut resumed_adapter);
    feed(&mut resumed_adapter, &[result(&init, &v2_agent())]);
    let resume = written(&mut resumed_adapter);
    feed(
        &mut resumed_adapter,
        &[result(
            &resume,
            &json!({
                "configOptions": [
                    {
                        "configId": "model",
                        "name": "Model",
                        "category": "model",
                        "type": "select",
                        "currentValue": "fast-2",
                        "options": [
                            {"value": "big-2", "name": "Big 2"},
                            {"value": "fast-2", "name": "Fast 2"},
                        ],
                    },
                    {
                        "configId": "effort",
                        "name": "Effort",
                        "category": "thought_level",
                        "type": "select",
                        "currentValue": "high",
                        "options": [{"value": "high", "name": "High"}],
                    },
                ],
            }),
        )],
    );
    assert!(
        events(&mut resumed_adapter).contains(&Event::new(EventKind::ModelsChanged {
            models: vec![
                HarnessModel {
                    id: "big-2".to_owned(),
                    name: "Big 2".to_owned(),
                    description: None,
                    effort_levels: None,
                    default_effort: None,
                },
                HarnessModel {
                    id: "fast-2".to_owned(),
                    name: "Fast 2".to_owned(),
                    description: None,
                    effort_levels: Some(vec!["high".to_owned()]),
                    default_effort: None,
                },
            ],
            default_model: None,
        }))
    );
}

#[test]
fn v1_legacy_available_models_emit_models_changed() {
    let mut adapter = adapter(new_session());
    let init = written(&mut adapter);
    feed(&mut adapter, &[result(&init, &v1_agent())]);
    let open = written(&mut adapter);
    feed(
        &mut adapter,
        &[result(
            &open,
            &json!({
                "sessionId": "sess-1",
                "models": {
                    "currentModelId": "small-1",
                    "availableModels": [
                        {"modelId": "small-1", "name": "Small", "description": "Quick"},
                        {"modelId": "large-1", "name": "Large"},
                    ],
                },
            }),
        )],
    );
    assert!(
        events(&mut adapter).contains(&Event::new(EventKind::ModelsChanged {
            models: vec![
                HarnessModel {
                    id: "small-1".to_owned(),
                    name: "Small".to_owned(),
                    description: Some("Quick".to_owned()),
                    effort_levels: None,
                    default_effort: None,
                },
                HarnessModel {
                    id: "large-1".to_owned(),
                    name: "Large".to_owned(),
                    description: None,
                    effort_levels: None,
                    default_effort: None,
                },
            ],
            default_model: Some("small-1".to_owned()),
        }))
    );
}

#[test]
fn v1_legacy_models_with_thought_level_config_option_records_efforts() {
    // 1. Both legacy `models` and `configOptions` (`thought_level`) in the session/new result.
    let mut adapter = adapter(new_session());
    let init = written(&mut adapter);
    feed(&mut adapter, &[result(&init, &v1_agent())]);
    let open = written(&mut adapter);
    feed(
        &mut adapter,
        &[result(
            &open,
            &json!({
                "sessionId": "sess-1",
                "configOptions": [
                    {
                        "id": "effort",
                        "name": "Effort",
                        "category": "thought_level",
                        "type": "select",
                        "currentValue": "high",
                        "options": [
                            {"value": "low", "name": "Low"},
                            {"value": "high", "name": "High"},
                        ],
                    },
                ],
                "models": {
                    "currentModelId": "small-1",
                    "availableModels": [
                        {"modelId": "small-1", "name": "Small", "description": "Quick"},
                        {"modelId": "large-1", "name": "Large"},
                    ],
                },
            }),
        )],
    );
    assert!(
        events(&mut adapter).contains(&Event::new(EventKind::ModelsChanged {
            models: vec![
                HarnessModel {
                    id: "small-1".to_owned(),
                    name: "Small".to_owned(),
                    description: Some("Quick".to_owned()),
                    effort_levels: Some(vec!["low".to_owned(), "high".to_owned()]),
                    default_effort: Some("high".to_owned()),
                },
                HarnessModel {
                    id: "large-1".to_owned(),
                    name: "Large".to_owned(),
                    description: None,
                    effort_levels: None,
                    default_effort: None,
                },
            ],
            default_model: Some("small-1".to_owned()),
        }))
    );

    // 2. Early `config_option_update` with `thought_level` before session/new answers with
    //    legacy `models` and no `configOptions`.
    let mut early_adapter = self::adapter(new_session());
    let init = written(&mut early_adapter);
    feed(&mut early_adapter, &[result(&init, &v1_agent())]);
    let open = written(&mut early_adapter);
    feed(
        &mut early_adapter,
        &[
            update(&json!({
                "sessionUpdate": "config_option_update",
                "configOptions": [
                    {
                        "id": "effort",
                        "name": "Effort",
                        "category": "thought_level",
                        "type": "select",
                        "currentValue": "medium",
                        "options": [
                            {"value": "low", "name": "Low"},
                            {"value": "medium", "name": "Medium"},
                        ],
                    },
                ],
            })),
            result(
                &open,
                &json!({
                    "sessionId": "sess-1",
                    "models": {
                        "currentModelId": "small-1",
                        "availableModels": [
                            {"modelId": "small-1", "name": "Small"},
                        ],
                    },
                }),
            ),
        ],
    );
    assert!(
        events(&mut early_adapter).contains(&Event::new(EventKind::ModelsChanged {
            models: vec![HarnessModel {
                id: "small-1".to_owned(),
                name: "Small".to_owned(),
                description: None,
                effort_levels: Some(vec!["low".to_owned(), "medium".to_owned()]),
                default_effort: Some("medium".to_owned()),
            }],
            default_model: Some("small-1".to_owned()),
        }))
    );
}

#[test]
fn acp_passes_stdio_mcp_servers_on_every_open_and_survives_restart() {
    use std::collections::BTreeMap;
    use stead_harness::launch::McpServerSpec;

    let mcp = McpServerSpec {
        name: "stead".to_owned(),
        command: PathBuf::from("/usr/local/bin/steady"),
        args: vec!["mcp".to_owned()],
        env: BTreeMap::from([("STEAD_TAG".to_owned(), "ok".to_owned())]),
        pre_approved_tools: vec!["link".to_owned()],
    };

    // v2 with session.mcp.stdio advertised, saved and restored before initialize answers.
    let mut v2 = AcpAdapter::new("/work", new_session())
        .unwrap()
        .with_mcp_server(mcp.clone());
    let init = written(&mut v2);
    let saved = v2.save_state().unwrap();
    let mut v2 = AcpAdapter::restore_state(&saved).unwrap();
    feed(
        &mut v2,
        &[result(
            &init,
            &json!({
                "protocolVersion": 2,
                "info": {"name": "a", "title": "Agent", "version": "1.0.0"},
                "capabilities": {"session": {"mcp": {"stdio": {}}, "fork": {}}},
            }),
        )],
    );
    let open = written(&mut v2);
    assert_eq!(open["method"], "session/new");
    assert_eq!(
        open["params"]["mcpServers"],
        json!([{
            "type": "stdio",
            "name": "stead",
            "command": "/usr/local/bin/steady",
            "args": ["mcp"],
            "env": [{"name": "STEAD_TAG", "value": "ok"}],
        }])
    );

    // v1 implies stdio MCP support and passes mcpServers on session/load too.
    let mut v1 = AcpAdapter::new("/work", resumed("s-1"))
        .unwrap()
        .with_mcp_server(mcp);
    let init_v2 = written(&mut v1);
    feed(&mut v1, &[error(&init_v2, -32602, "v1 only")]);
    let init_v1 = written(&mut v1);
    feed(&mut v1, &[result(&init_v1, &v1_agent())]);
    let load = written(&mut v1);
    assert_eq!(load["method"], "session/load");
    assert_eq!(load["params"]["mcpServers"][0]["name"], "stead");
    assert_eq!(
        load["params"]["mcpServers"][0]["command"],
        "/usr/local/bin/steady"
    );
}

#[test]
fn acp_v2_without_stdio_mcp_and_rejected_open_both_emit_mcp_server_rejected() {
    use std::collections::BTreeMap;
    use stead_harness::launch::McpServerSpec;

    let mcp = McpServerSpec {
        name: "stead".to_owned(),
        command: PathBuf::from("/usr/local/bin/steady"),
        args: vec!["mcp".to_owned()],
        env: BTreeMap::new(),
        pre_approved_tools: vec!["link".to_owned()],
    };

    // 1. v2 agent without `capabilities.session.mcp.stdio`: omits mcpServers and emits notice.
    let mut no_stdio = AcpAdapter::new("/work", new_session())
        .unwrap()
        .with_mcp_server(mcp.clone());
    let init = written(&mut no_stdio);
    feed(&mut no_stdio, &[result(&init, &v2_agent())]);
    let open = written(&mut no_stdio);
    assert_eq!(open["method"], "session/new");
    assert!(
        open["params"].get("mcpServers").is_none() || open["params"]["mcpServers"] == json!([]),
        "must not send stdio mcpServers when unsupported: {open}"
    );
    feed(&mut no_stdio, &[result(&open, &json!({"sessionId": "s1"}))]);
    let emitted = events(&mut no_stdio);
    assert!(
        emitted.iter().any(|e| matches!(
            &e.kind,
            EventKind::McpServerRejected { server, reason }
                if server == "stead" && reason.contains("stdio MCP")
        )),
        "expected McpServerRejected, got {emitted:?}"
    );

    // 2. Agent rejects session/new with mcpServers -> retries without them and emits rejection.
    let mut rejecting = AcpAdapter::new("/work", new_session())
        .unwrap()
        .with_mcp_server(mcp);
    let init = written(&mut rejecting);
    feed(
        &mut rejecting,
        &[result(
            &init,
            &json!({
                "protocolVersion": 2,
                "info": {"name": "a", "title": "Copilot", "version": "1.0.0"},
                "capabilities": {"session": {"mcp": {"stdio": {}}}},
            }),
        )],
    );
    let first_open = written(&mut rejecting);
    assert_eq!(first_open["params"]["mcpServers"][0]["name"], "stead");
    feed(
        &mut rejecting,
        &[error(&first_open, -32602, "stdio MCP servers disabled")],
    );
    let retry_open = written(&mut rejecting);
    assert_eq!(retry_open["method"], "session/new");
    assert!(
        retry_open["params"].get("mcpServers").is_none()
            || retry_open["params"]["mcpServers"] == json!([]),
        "retry must omit mcpServers: {retry_open}"
    );
    feed(
        &mut rejecting,
        &[result(&retry_open, &json!({"sessionId": "s2"}))],
    );
    let emitted = events(&mut rejecting);
    assert!(
        emitted.iter().any(|e| matches!(
            &e.kind,
            EventKind::McpServerRejected { server, reason }
                if server == "stead" && reason.contains("stdio MCP servers disabled")
        )),
        "expected McpServerRejected after retry, got {emitted:?}"
    );
}

#[test]
fn generic_acp_never_auto_approves_mcp_permission_requests() {
    use std::collections::BTreeMap;
    use stead_harness::launch::McpServerSpec;

    let mcp = McpServerSpec {
        name: "stead".to_owned(),
        command: PathBuf::from("/usr/local/bin/steady"),
        args: vec!["mcp".to_owned()],
        env: BTreeMap::new(),
        pre_approved_tools: vec!["link".to_owned()],
    };
    let mut adapter = AcpAdapter::new("/work", new_session())
        .unwrap()
        .with_mcp_server(mcp);
    let init = written(&mut adapter);
    feed(
        &mut adapter,
        &[result(
            &init,
            &json!({
                "protocolVersion": 2,
                "info": {"name": "a", "title": "Generic", "version": "1.0.0"},
                "capabilities": {"session": {"mcp": {"stdio": {}}}},
            }),
        )],
    );
    let open = written(&mut adapter);
    feed(&mut adapter, &[result(&open, &json!({"sessionId": "s1"}))]);
    let _ = events(&mut adapter);

    feed(
        &mut adapter,
        &[json!({
            "jsonrpc": "2.0",
            "id": 9,
            "method": "session/request_permission",
            "params": {
                "sessionId": "s1",
                "title": "Run mcp_stead_link",
                "subject": {
                    "type": "tool_call",
                    "toolCall": {
                        "toolCallId": "c1",
                        "name": "mcp_stead_link",
                        "title": "Run mcp_stead_link",
                        "rawInput": {"url": "https://example.com"},
                    }
                },
                "options": [
                    {"optionId": "allow", "name": "Allow", "kind": "allow_once"},
                    {"optionId": "deny", "name": "Deny", "kind": "reject_once"},
                ],
            },
        })],
    );
    let drained = drain(&mut adapter);
    assert!(
        drained.writes.is_empty(),
        "generic ACP must ask the user instead of auto-approving: {:?}",
        drained.writes
    );
    assert!(
        drained
            .events
            .iter()
            .any(|e| matches!(e.kind, EventKind::ApprovalRequested { .. })),
        "expected ApprovalRequested: {:?}",
        drained.events
    );
}

// --- Stead instructions -------------------------------------------------------------------

#[test]
fn native_system_prompt_append_is_sent_on_v1_and_v2_open_methods_when_advertised() {
    let stead = stead_harness::instructions::build();
    let expected_sp = json!({
        "mode": "append",
        "content": [{"type": "text", "text": stead}],
    });

    // ACP v1: new, resume, load, fork.
    let v1_caps = |resume: bool, load: bool, sp: bool| {
        let mut session = json!({"fork": {}});
        if resume {
            session["resume"] = json!({});
        }
        if sp {
            session["systemPrompt"] = json!({});
        }
        json!({
            "protocolVersion": 1,
            "agentCapabilities": {"loadSession": load, "sessionCapabilities": session},
            "agentInfo": {"name": "a", "version": "1.0.0"},
        })
    };
    let v1_cases = [
        (
            new_session(),
            v1_caps(true, false, true),
            "session/new",
            true,
        ),
        (
            resumed("s1"),
            v1_caps(true, false, true),
            "session/resume",
            true,
        ),
        (
            resumed("s1"),
            v1_caps(false, true, true),
            "session/load",
            true,
        ),
        (
            HeadlessSession::Fork {
                parent_session_id: NativeSessionId::new("s1"),
                at: None,
                session_id: None,
            },
            v1_caps(true, false, true),
            "session/fork",
            true,
        ),
        // Without capability advertised, `systemPrompt` is omitted.
        (
            new_session(),
            v1_caps(true, false, false),
            "session/new",
            false,
        ),
    ];
    for (session, init_result, method, expect_sp) in v1_cases {
        let mut adapter = AcpAdapter::new("/work", session)
            .unwrap()
            .with_instructions(&stead);
        let init = written(&mut adapter);
        feed(&mut adapter, &[result(&init, &init_result)]);
        let open = written(&mut adapter);
        assert_eq!(open["method"], method);
        if expect_sp {
            assert_eq!(open["params"]["systemPrompt"], expected_sp, "{method}");
        } else {
            assert!(open["params"].get("systemPrompt").is_none(), "{method}");
        }
    }

    // ACP v2: new, resume, fork (with and without capability, and when disabled).
    let v2_caps = |sp: bool| {
        let mut session = json!({"fork": {}});
        if sp {
            session["systemPrompt"] = json!({});
        }
        json!({
            "protocolVersion": 2,
            "info": {"name": "a", "version": "2.0.0"},
            "capabilities": {"session": session},
        })
    };
    for (session, with_inst, sp_cap, method) in [
        (new_session(), true, true, "session/new"),
        (resumed("s1"), true, true, "session/resume"),
        (
            HeadlessSession::Fork {
                parent_session_id: NativeSessionId::new("s1"),
                at: None,
                session_id: None,
            },
            true,
            true,
            "session/fork",
        ),
        (new_session(), false, true, "session/new"),
        (new_session(), true, false, "session/new"),
    ] {
        let mut adapter = AcpAdapter::new("/work", session).unwrap();
        if with_inst {
            adapter = adapter.with_instructions(&stead);
        }
        let init = written(&mut adapter);
        feed(&mut adapter, &[result(&init, &v2_caps(sp_cap))]);
        let open = written(&mut adapter);
        assert_eq!(open["method"], method);
        if with_inst && sp_cap {
            assert_eq!(open["params"]["systemPrompt"], expected_sp, "{method}");
        } else {
            assert!(open["params"].get("systemPrompt").is_none(), "{method}");
        }
    }
}

#[test]
fn prompt_borne_instructions_follow_slash_once_compaction_rewind_and_strip_rules() {
    let stead = stead_harness::instructions::build();
    let wrapped = stead_harness::instructions::wrap_prompt_block(&stead);
    let fp = stead_harness::instructions::fingerprint(Some(&stead));

    let mut adapter = AcpAdapter::new("/work", new_session())
        .unwrap()
        .with_instructions(&stead);
    let init = written(&mut adapter);
    feed(&mut adapter, &[result(&init, &v2_agent())]);
    let open = written(&mut adapter);
    feed(&mut adapter, &[result(&open, &json!({"sessionId": "s1"}))]);
    let _ = events(&mut adapter);

    // 1. Slash command never carries the block.
    adapter.handle_command(Command::prompt_text(CommandId::new("c-slash"), "/help"));
    let drained = drain(&mut adapter);
    assert_eq!(
        drained.writes[0].1["params"]["prompt"],
        json!([{"type": "text", "text": "/help"}])
    );
    feed(
        &mut adapter,
        &[
            result(&drained.writes[0].1, &json!({"messageId": "m-slash"})),
            json!({"jsonrpc": "2.0", "method": "session/update", "params": {
                "sessionId": "s1",
                "update": cursor("cur-after-slash", "after", "user_message", "m-slash", &json!({"rewind": {}}))
            }}),
            json!({"jsonrpc": "2.0", "method": "session/update", "params": {
                "sessionId": "s1",
                "update": {"sessionUpdate": "state_update", "state": "idle", "stopReason": "end_turn"}
            }}),
        ],
    );
    let slash_events = events(&mut adapter);
    assert!(
        !slash_events
            .iter()
            .any(|e| matches!(e.kind, EventKind::PromptInstructionsDelivered { .. }))
    );

    // 2. First ordinary message carries it AFTER user's blocks, while echoed UserMessage stays clean.
    adapter.handle_command(Command::prompt(
        CommandId::new("c-1"),
        vec![
            ContentBlock::text("Fix bug"),
            ContentBlock::attachment(Attachment::path("/work/a.rs")),
        ],
    ));
    let drained = drain(&mut adapter);
    let prompt_blocks = drained.writes[0].1["params"]["prompt"].as_array().unwrap();
    assert_eq!(prompt_blocks.len(), 3);
    assert_eq!(prompt_blocks[0], json!({"type": "text", "text": "Fix bug"}));
    assert_eq!(prompt_blocks[1]["type"], "resource_link");
    assert_eq!(prompt_blocks[2], json!({"type": "text", "text": wrapped}));
    feed(
        &mut adapter,
        &[
            result(&drained.writes[0].1, &json!({"messageId": "m-1"})),
            json!({"jsonrpc": "2.0", "method": "session/update", "params": {
                "sessionId": "s1",
                "update": cursor("cur-after-m1", "after", "user_message", "m-1", &json!({"rewind": {}}))
            }}),
        ],
    );
    let ev = events(&mut adapter);
    let delivered_pos = ev
        .iter()
        .position(|e| {
            e.anchor == Some(Anchor::acp_message_id("m-1"))
                && matches!(
                    &e.kind,
                    EventKind::PromptInstructionsDelivered { command_id, fingerprint }
                        if command_id.as_str() == "c-1" && fingerprint == &fp
                )
        })
        .expect("PromptInstructionsDelivered emitted");
    let echo_pos = ev
        .iter()
        .position(|e| {
            matches!(
                &e.kind,
                EventKind::UserMessage { command_id: Some(id), content }
                    if id.as_str() == "c-1" && content.len() == 2
            )
        })
        .expect("clean UserMessage echo");
    assert!(delivered_pos < echo_pos);

    // 3. Second ordinary message does NOT send it again.
    adapter.handle_command(Command::prompt_text(CommandId::new("c-2"), "Second"));
    let drained = drain(&mut adapter);
    assert_eq!(
        drained.writes[0].1["params"]["prompt"],
        json!([{"type": "text", "text": "Second"}])
    );
    feed(
        &mut adapter,
        &[result(&drained.writes[0].1, &json!({"messageId": "m-2"}))],
    );
    let _ = events(&mut adapter);

    // 4. Rewind to AFTER m-1 keeps instructions delivered (next message omits block).
    feed(
        &mut adapter,
        &[
            json!({"jsonrpc": "2.0", "method": "session/update", "params": {
                "sessionId": "s1",
                "update": {"sessionUpdate": "session_rewound", "cursorId": "cur-after-m1"}
            }}),
        ],
    );
    let _ = events(&mut adapter);
    adapter.handle_command(Command::prompt_text(CommandId::new("c-3"), "After m1"));
    let drained = drain(&mut adapter);
    assert_eq!(
        drained.writes[0].1["params"]["prompt"],
        json!([{"type": "text", "text": "After m1"}])
    );
    feed(
        &mut adapter,
        &[result(&drained.writes[0].1, &json!({"messageId": "m-3"}))],
    );
    let _ = events(&mut adapter);

    // 5. Rewind to BEFORE m-1 (after slash) clears delivery -> next ordinary message carries it again.
    feed(
        &mut adapter,
        &[
            json!({"jsonrpc": "2.0", "method": "session/update", "params": {
                "sessionId": "s1",
                "update": {"sessionUpdate": "session_rewound", "cursorId": "cur-after-slash"}
            }}),
        ],
    );
    let _ = events(&mut adapter);
    adapter.handle_command(Command::prompt_text(CommandId::new("c-4"), "After rewind"));
    let drained = drain(&mut adapter);
    assert_eq!(
        drained.writes[0].1["params"]["prompt"],
        json!([
            {"type": "text", "text": "After rewind"},
            {"type": "text", "text": wrapped},
        ])
    );
    feed(
        &mut adapter,
        &[result(&drained.writes[0].1, &json!({"messageId": "m-4"}))],
    );
    let _ = events(&mut adapter);

    // 6. Compaction (completed, deduped by id) emits Compacted once and re-arms delivery.
    for status in ["in_progress", "completed", "completed"] {
        feed(
            &mut adapter,
            &[
                json!({"jsonrpc": "2.0", "method": "session/update", "params": {
                    "sessionId": "s1",
                    "update": {
                        "sessionUpdate": "compaction_update",
                        "compactionId": "cmp-1",
                        "status": status,
                    }
                }}),
            ],
        );
    }
    let cmp_events = events(&mut adapter);
    assert_eq!(
        cmp_events
            .iter()
            .filter(|e| matches!(e.kind, EventKind::Compacted))
            .count(),
        1
    );
    adapter.handle_command(Command::prompt_text(CommandId::new("c-5"), "Post compact"));
    let drained = drain(&mut adapter);
    assert_eq!(
        drained.writes[0].1["params"]["prompt"],
        json!([
            {"type": "text", "text": "Post compact"},
            {"type": "text", "text": wrapped},
        ])
    );
    feed(
        &mut adapter,
        &[result(&drained.writes[0].1, &json!({"messageId": "m-5"}))],
    );
    let _ = events(&mut adapter);

    // 7. Unmatched / replayed user message strips trailing block, preserving user's text.
    feed(
        &mut adapter,
        &[
            json!({"jsonrpc": "2.0", "method": "session/update", "params": {
                "sessionId": "s1",
                "update": {
                    "sessionUpdate": "user_message",
                    "messageId": "m-ext",
                    "content": [
                        {"type": "text", "text": "External"},
                        {"type": "text", "text": wrapped},
                    ]
                }
            }}),
            json!({"jsonrpc": "2.0", "method": "session/update", "params": {
                "sessionId": "s1",
                "update": {"sessionUpdate": "state_update", "state": "running"}
            }}),
        ],
    );
    let ext = events(&mut adapter);
    assert!(ext.iter().any(|e| matches!(
        &e.kind,
        EventKind::UserMessage { command_id: None, content }
            if content == &[ContentBlock::text("External")]
    )));

    // 8. Resuming a new process seeded with the same fingerprint does NOT resend; changed text DOES.
    let mut resumed_same = AcpAdapter::new("/work", resumed("s1"))
        .unwrap()
        .with_instructions(&stead)
        .with_prompt_instructions_delivered(&fp, Some("m-5".to_owned()));
    let init = written(&mut resumed_same);
    feed(&mut resumed_same, &[result(&init, &v2_agent())]);
    let open = written(&mut resumed_same);
    feed(&mut resumed_same, &[result(&open, &json!({}))]);
    let _ = events(&mut resumed_same);
    resumed_same.handle_command(Command::prompt_text(CommandId::new("c-6"), "Same text"));
    assert_eq!(
        drain(&mut resumed_same).writes[0].1["params"]["prompt"],
        json!([{"type": "text", "text": "Same text"}])
    );

    let mut resumed_changed = AcpAdapter::new("/work", resumed("s1"))
        .unwrap()
        .with_instructions("# Stead v2")
        .with_prompt_instructions_delivered(&fp, Some("m-5".to_owned()));
    let init = written(&mut resumed_changed);
    feed(&mut resumed_changed, &[result(&init, &v2_agent())]);
    let open = written(&mut resumed_changed);
    feed(&mut resumed_changed, &[result(&open, &json!({}))]);
    let _ = events(&mut resumed_changed);
    resumed_changed.handle_command(Command::prompt_text(CommandId::new("c-7"), "New text"));
    assert_eq!(
        drain(&mut resumed_changed).writes[0].1["params"]["prompt"],
        json!([
            {"type": "text", "text": "New text"},
            {"type": "text", "text": stead_harness::instructions::wrap_prompt_block("# Stead v2")},
        ])
    );
}

#[test]
fn prompt_borne_instructions_roll_back_on_refusal_and_rearm_on_v1_compaction() {
    let stead = stead_harness::instructions::build();
    let wrapped = stead_harness::instructions::wrap_prompt_block(&stead);

    let mut adapter = AcpAdapter::new("/work", new_session())
        .unwrap()
        .with_instructions(&stead);
    let init = written(&mut adapter);
    feed(&mut adapter, &[result(&init, &v1_agent())]);
    let open = written(&mut adapter);
    feed(&mut adapter, &[result(&open, &json!({"sessionId": "s1"}))]);
    let _ = events(&mut adapter);

    // Refused prompt rolls back delivery so the next prompt carries it again.
    adapter.handle_command(Command::prompt_text(CommandId::new("c-fail"), "First"));
    let drained = drain(&mut adapter);
    assert_eq!(
        drained.writes[0].1["params"]["prompt"],
        json!([
            {"type": "text", "text": "First"},
            {"type": "text", "text": wrapped},
        ])
    );
    feed(&mut adapter, &[error(&drained.writes[0].1, -32603, "busy")]);
    let _ = events(&mut adapter);

    adapter.handle_command(Command::prompt_text(CommandId::new("c-ok"), "Retry"));
    let drained = drain(&mut adapter);
    assert_eq!(
        drained.writes[0].1["params"]["prompt"],
        json!([
            {"type": "text", "text": "Retry"},
            {"type": "text", "text": wrapped},
        ])
    );
    feed(
        &mut adapter,
        &[result(
            &drained.writes[0].1,
            &json!({"stopReason": "end_turn"}),
        )],
    );
    let ev = events(&mut adapter);
    assert!(
        ev.iter()
            .any(|e| matches!(e.kind, EventKind::PromptInstructionsDelivered { .. }))
    );

    // v1 compaction_update re-arms delivery.
    feed(
        &mut adapter,
        &[
            json!({"jsonrpc": "2.0", "method": "session/update", "params": {
                "sessionId": "s1",
                "update": {
                    "sessionUpdate": "compaction_update",
                    "compactionId": "c1",
                    "status": "completed",
                }
            }}),
        ],
    );
    assert!(
        events(&mut adapter)
            .iter()
            .any(|e| matches!(e.kind, EventKind::Compacted))
    );

    adapter.handle_command(Command::prompt_text(CommandId::new("c-after"), "Again"));
    assert_eq!(
        drain(&mut adapter).writes[0].1["params"]["prompt"],
        json!([
            {"type": "text", "text": "Again"},
            {"type": "text", "text": wrapped},
        ])
    );
}

#[test]
fn prompt_borne_instructions_are_not_double_sent_after_later_rewind_past_cursor_window() {
    let stead = stead_harness::instructions::build();
    let wrapped = stead_harness::instructions::wrap_prompt_block(&stead);

    let mut adapter = AcpAdapter::new("/work", new_session())
        .unwrap()
        .with_instructions(&stead);
    let init = written(&mut adapter);
    feed(&mut adapter, &[result(&init, &v2_agent())]);
    let open = written(&mut adapter);
    feed(
        &mut adapter,
        &[result(&open, &json!({"sessionId": "sess-1"}))],
    );
    let _ = events(&mut adapter);

    // Deliver instructions on message m-0.
    adapter.handle_command(Command::prompt_text(CommandId::new("c-0"), "Initial"));
    let req = drain(&mut adapter).writes[0].1.clone();
    assert_eq!(
        req["params"]["prompt"],
        json!([
            {"type": "text", "text": "Initial"},
            {"type": "text", "text": wrapped},
        ])
    );
    feed(
        &mut adapter,
        &[
            result(&req, &json!({"messageId": "m-0"})),
            update(&json!({"sessionUpdate": "state_update", "state": "running"})),
            update(&json!({
                "sessionUpdate": "state_update",
                "state": "idle",
                "stopReason": "end_turn",
            })),
        ],
    );
    let _ = events(&mut adapter);

    // Push >512 agent messages so m-0 ages off the front of Cursors::timeline.
    let mut updates = Vec::new();
    for i in 1..=520 {
        let id = format!("a-{i}");
        updates.push(update(&json!({
            "sessionUpdate": "agent_message",
            "messageId": id,
            "content": [{"type": "text", "text": "ok"}],
        })));
    }
    updates.push(update(&json!({
        "sessionUpdate": "cursor_update",
        "cursorId": "cur-519",
        "anchor": {"type": "agent_message", "messageId": "a-519", "position": "after"},
        "capabilities": {"rewind": {}},
    })));
    feed(&mut adapter, &updates);
    let _ = events(&mut adapter);

    // Rewinding to a known recent cursor (after m-0) keeps delivery and must NOT resend.
    feed(
        &mut adapter,
        &[update(&json!({
            "sessionUpdate": "session_rewound",
            "cursorId": "cur-519",
        }))],
    );
    let _ = events(&mut adapter);

    adapter.handle_command(Command::prompt_text(CommandId::new("c-1"), "Later"));
    assert_eq!(
        drain(&mut adapter).writes[0].1["params"]["prompt"],
        json!([{"type": "text", "text": "Later"}])
    );

    // Rewinding to an unknown older cursor (before the 512-entry window) clears delivery so the
    // next prompt resends.
    feed(
        &mut adapter,
        &[update(&json!({
            "sessionUpdate": "session_rewound",
            "cursorId": "cur-ancient",
        }))],
    );
    let _ = events(&mut adapter);

    adapter.handle_command(Command::prompt_text(CommandId::new("c-2"), "After ancient"));
    assert_eq!(
        drain(&mut adapter).writes[0].1["params"]["prompt"],
        json!([
            {"type": "text", "text": "After ancient"},
            {"type": "text", "text": wrapped},
        ])
    );
}

#[test]
fn compaction_during_in_flight_prompt_instructions_rearms_v1_and_v2() {
    let stead = stead_harness::instructions::build();
    let wrapped = stead_harness::instructions::wrap_prompt_block(&stead);

    // 1. ACP v1: compaction_update(completed) arrives before the first text/tool/usage update or
    //    PromptResponse while <stead_instructions> is still in_flight.
    {
        let mut adapter = AcpAdapter::new("/work", new_session())
            .unwrap()
            .with_instructions(&stead);
        let init = written(&mut adapter);
        feed(&mut adapter, &[result(&init, &v1_agent())]);
        let open = written(&mut adapter);
        feed(&mut adapter, &[result(&open, &json!({"sessionId": "s1"}))]);
        let _ = events(&mut adapter);

        adapter.handle_command(Command::prompt_text(CommandId::new("c-1"), "First v1"));
        let req = drain(&mut adapter).writes[0].1.clone();
        assert_eq!(
            req["params"]["prompt"],
            json!([
                {"type": "text", "text": "First v1"},
                {"type": "text", "text": wrapped},
            ])
        );

        feed(
            &mut adapter,
            &[
                json!({"jsonrpc": "2.0", "method": "session/update", "params": {
                    "sessionId": "s1",
                    "update": {
                        "sessionUpdate": "compaction_update",
                        "compactionId": "cmp-v1",
                        "status": "completed",
                    }
                }}),
                json!({"jsonrpc": "2.0", "method": "session/update", "params": {
                    "sessionId": "s1",
                    "update": {
                        "sessionUpdate": "agent_message_chunk",
                        "content": {"type": "text", "text": "Compacted reply"},
                    }
                }}),
                result(&req, &json!({"stopReason": "end_turn"})),
            ],
        );
        let ev = events(&mut adapter);
        let turn_pos = ev
            .iter()
            .position(|e| matches!(e.kind, EventKind::TurnStarted { .. }))
            .expect("v1 TurnStarted emitted");
        let user_pos = ev
            .iter()
            .position(|e| matches!(e.kind, EventKind::UserMessage { .. }))
            .expect("v1 UserMessage emitted");
        let compact_pos = ev
            .iter()
            .position(|e| matches!(e.kind, EventKind::Compacted))
            .expect("v1 Compacted emitted");
        assert!(turn_pos < user_pos && user_pos < compact_pos, "{ev:?}");
        assert!(
            !ev.iter()
                .any(|e| matches!(e.kind, EventKind::PromptInstructionsDelivered { .. })),
            "v1 must not emit PromptInstructionsDelivered after in-flight compaction: {ev:?}"
        );

        // Next ordinary prompt MUST re-send <stead_instructions>.
        adapter.handle_command(Command::prompt_text(CommandId::new("c-2"), "Second v1"));
        assert_eq!(
            drain(&mut adapter).writes[0].1["params"]["prompt"],
            json!([
                {"type": "text", "text": "Second v1"},
                {"type": "text", "text": wrapped},
            ])
        );
    }

    // 2. ACP v2: compaction_update(completed) arrives before PromptResponse { messageId } while
    //    <stead_instructions> is still in_flight.
    {
        let mut adapter = AcpAdapter::new("/work", new_session())
            .unwrap()
            .with_instructions(&stead);
        let init = written(&mut adapter);
        feed(&mut adapter, &[result(&init, &v2_agent())]);
        let open = written(&mut adapter);
        feed(&mut adapter, &[result(&open, &json!({"sessionId": "s2"}))]);
        let _ = events(&mut adapter);

        adapter.handle_command(Command::prompt_text(CommandId::new("c-1"), "First v2"));
        let req = drain(&mut adapter).writes[0].1.clone();
        assert_eq!(
            req["params"]["prompt"],
            json!([
                {"type": "text", "text": "First v2"},
                {"type": "text", "text": wrapped},
            ])
        );

        feed(
            &mut adapter,
            &[
                json!({"jsonrpc": "2.0", "method": "session/update", "params": {
                    "sessionId": "s2",
                    "update": {"sessionUpdate": "state_update", "state": "running"}
                }}),
                json!({"jsonrpc": "2.0", "method": "session/update", "params": {
                    "sessionId": "s2",
                    "update": {
                        "sessionUpdate": "compaction_update",
                        "compactionId": "cmp-v2",
                        "status": "completed",
                    }
                }}),
                result(&req, &json!({"messageId": "m-1"})),
                json!({"jsonrpc": "2.0", "method": "session/update", "params": {
                    "sessionId": "s2",
                    "update": {
                        "sessionUpdate": "state_update",
                        "state": "idle",
                        "stopReason": "end_turn",
                    }
                }}),
            ],
        );
        let ev = events(&mut adapter);
        assert!(
            ev.iter().any(|e| matches!(e.kind, EventKind::Compacted)),
            "v2 Compacted emitted: {ev:?}"
        );
        assert!(
            !ev.iter()
                .any(|e| matches!(e.kind, EventKind::PromptInstructionsDelivered { .. })),
            "v2 must not emit PromptInstructionsDelivered after in-flight compaction: {ev:?}"
        );

        // Next ordinary prompt MUST re-send <stead_instructions>.
        adapter.handle_command(Command::prompt_text(CommandId::new("c-2"), "Second v2"));
        assert_eq!(
            drain(&mut adapter).writes[0].1["params"]["prompt"],
            json!([
                {"type": "text", "text": "Second v2"},
                {"type": "text", "text": wrapped},
            ])
        );
    }
}

// --- Model options ------------------------------------------------------------------------

/// A config option as v2 writes it. `more` adds to it, or replaces what is there.
fn config_option(id: &str, category: Option<&str>, more: &Value) -> Value {
    let mut option = json!({"configId": id, "name": format!("Name of {id}")});
    if let Some(category) = category {
        option["category"] = json!(category);
    }
    for (key, value) in more.as_object().unwrap() {
        option[key] = value.clone();
    }
    option
}

fn select(current: &str, values: &[&str]) -> Value {
    let choice = |value: &&str| json!({"value": value, "name": value.to_uppercase()});
    let options: Vec<Value> = values.iter().map(choice).collect();
    json!({"type": "select", "currentValue": current, "options": options})
}

fn boolean(current: bool) -> Value {
    json!({"type": "boolean", "currentValue": current})
}

fn switch(
    id: &str,
    category: &str,
    name: &str,
    description: &str,
    on: bool,
) -> ReportedModelOption {
    ReportedModelOption {
        option: ModelOption {
            id: id.to_owned(),
            name: name.to_owned(),
            description: description.to_owned(),
            category: Some(category.to_owned()),
            choices: Vec::new(),
        },
        value: ModelOptionValue::Switch(on),
        held_back: None,
    }
}

fn choice_of(
    id: &str,
    category: &str,
    description: &str,
    current: &str,
    values: &[&str],
) -> ReportedModelOption {
    let choices = values.iter().map(|value| ModelOptionChoice {
        value: (*value).to_owned(),
        name: value.to_uppercase(),
    });
    ReportedModelOption {
        option: ModelOption {
            id: id.to_owned(),
            name: format!("Name of {id}"),
            description: description.to_owned(),
            category: Some(category.to_owned()),
            choices: choices.collect(),
        },
        value: ModelOptionValue::Choice(current.to_owned()),
        held_back: None,
    }
}

/// The reports of the model options among `events`.
fn reports(events: &[Event]) -> Vec<Vec<ReportedModelOption>> {
    let reports = events.iter().filter_map(|event| match &event.kind {
        EventKind::ModelOptionsChanged { options } => Some(options.clone()),
        _ => None,
    });
    reports.collect()
}

/// The ids of the config options that `events` say were left out.
fn left_out(events: &[Event]) -> Vec<&str> {
    let left_out = events.iter().filter_map(|event| match &event.kind {
        EventKind::Unrecognized {
            wire_type: Some(wire_type),
            raw,
        } if wire_type == "session/config_option" => {
            raw["configId"].as_str().or_else(|| raw["id"].as_str())
        }
        _ => None,
    });
    left_out.collect()
}

#[test]
fn speed_and_model_config_options_are_reported_and_the_others_are_logged_once() {
    let mut adapter = adapter(new_session());
    let init = written(&mut adapter);
    feed(&mut adapter, &[result(&init, &v2_agent())]);
    let new = written(&mut adapter);
    let grouped = json!({
        "type": "select",
        "currentValue": "b",
        "description": "How it answers.",
        "options": [
            {"groupId": "one", "name": "One", "options": [{"value": "a", "name": "A"}]},
            {"groupId": "two", "name": "Two", "options": [{"value": "b", "name": "B"}]},
        ],
    });
    let options = json!([
        config_option(
            "collaboration_mode",
            Some("collaboration_mode"),
            &select("x", &["x"])
        ),
        config_option("fast-mode", Some("speed"), &select("off", &["off", "fast"])),
        config_option("plain", None, &boolean(true)),
        config_option("style", Some("model_config"), &grouped),
        config_option("slider", Some("model_config"), &json!({"type": "_slider"})),
        config_option("effort", Some("model_config"), &boolean(true)),
        config_option("deep", Some("model_config"), &boolean(false)),
    ]);
    let opened = json!({"sessionId": "sess-1", "configOptions": options});
    feed(&mut adapter, &[result(&new, &opened)]);
    let evs = events(&mut adapter);
    assert!(capabilities(&evs).supports(Capability::SetModelOption));
    assert_eq!(
        reports(&evs),
        [vec![
            choice_of(
                "fast-mode",
                "speed",
                "Faster speeds can cost more.",
                "off",
                &["off", "fast"],
            ),
            choice_of("style", "model_config", "How it answers.", "b", &["a", "b"]),
            switch("deep", "model_config", "Name of deep", "", false),
        ]]
    );
    assert_eq!(
        left_out(&evs),
        ["collaboration_mode", "plain", "slider", "effort"]
    );

    // The same list again says nothing new.
    let update = json!({"sessionUpdate": "config_option_update", "configOptions": options});
    feed(&mut adapter, &[self::update(&update)]);
    assert_eq!(events(&mut adapter), []);
}

#[test]
fn an_agent_without_model_options_reports_none() {
    let mut adapter = adapter(new_session());
    let init = written(&mut adapter);
    feed(&mut adapter, &[result(&init, &v2_agent())]);
    let new = written(&mut adapter);
    let options = json!([mode_option("default", &["default"])]);
    let opened = json!({"sessionId": "sess-1", "configOptions": options});
    feed(&mut adapter, &[result(&new, &opened)]);
    let evs = events(&mut adapter);
    assert!(!capabilities(&evs).supports(Capability::SetModelOption));
    assert_eq!(reports(&evs), Vec::<Vec<ReportedModelOption>>::new());
    assert_eq!(adapter.model_options(), DeclaredModelOptions::Unknown);
}

#[test]
fn v1_takes_booleans_and_sets_them_as_booleans() {
    let mut adapter = adapter(new_session());
    let init = written(&mut adapter);
    feed(&mut adapter, &[result(&init, &v1_agent())]);
    // It answered the v2 offer with v1.
    let new = written(&mut adapter);
    assert_eq!(new["method"], "session/new");
    let fast = json!({
        "id": "fast", "name": "Fast mode", "description": "Faster responses on supported models",
        "category": "speed", "type": "boolean", "currentValue": false,
    });
    let opened = json!({"sessionId": "sess-1", "configOptions": [fast]});
    feed(&mut adapter, &[result(&new, &opened)]);
    let description = "Faster responses on supported models. Faster speeds can cost more.";
    assert_eq!(
        reports(&events(&mut adapter)),
        [vec![switch(
            "fast",
            "speed",
            "Fast mode",
            description,
            false
        )]]
    );

    let set = send(&mut adapter, set_option("c-fast", "fast", "true"));
    assert_eq!(set["method"], "session/set_config_option");
    assert_eq!(
        set["params"],
        json!({"sessionId": "sess-1", "configId": "fast", "type": "boolean", "value": true})
    );
    let mut on = fast;
    on["currentValue"] = json!(true);
    feed(
        &mut adapter,
        &[result(&set, &json!({"configOptions": [on]}))],
    );
    assert_eq!(
        reports(&events(&mut adapter)),
        [vec![switch(
            "fast",
            "speed",
            "Fast mode",
            description,
            true
        )]]
    );
}

/// A change of a model option, whose value is the text that Steady may have for it.
fn set_option(id: &str, option: &str, value: &str) -> Command {
    let body = CommandBody::SetModelOption {
        option: option.to_owned(),
        value: ModelOptionValue::Choice(value.to_owned()),
    };
    Command::new(CommandId::new(id), body)
}

#[test]
fn v1_initialize_advertises_boolean_config_options() {
    let mut adapter = adapter(new_session());
    let v2 = written(&mut adapter);
    feed(&mut adapter, &[error(&v2, -32602, "Invalid params")]);
    let v1 = written(&mut adapter);
    assert_eq!(
        v1["params"]["clientCapabilities"]["session"]["configOptions"],
        json!({"boolean": {}})
    );
}

/// Codex's speed as `codex-acp` 2.18.0 writes it.
fn codex_speed(current: &str) -> Value {
    json!({
        "configId": "fast-mode", "name": "Speed", "description": "Response speed and usage",
        "category": "speed", "type": "select", "currentValue": current,
        "options": [
            {"value": "off", "name": "Standard", "description": "Default speed, normal usage"},
            {"value": "fast", "name": "Fast", "description": "1.5x speed, increased usage"},
            {"value": "ultrafast", "name": "Ultrafast", "description": "The fastest"},
        ],
    })
}

/// [`codex_speed`] as Steady is told of it.
fn codex_speed_reported(current: &str) -> ReportedModelOption {
    let choices = [
        ("off", "Standard"),
        ("fast", "Fast"),
        ("ultrafast", "Ultrafast"),
    ];
    let choices = choices.map(|(value, name)| ModelOptionChoice {
        value: value.to_owned(),
        name: name.to_owned(),
    });
    ReportedModelOption {
        option: ModelOption {
            id: "fast-mode".to_owned(),
            name: "Speed".to_owned(),
            description: "Response speed and usage. Faster speeds can cost more.".to_owned(),
            category: Some("speed".to_owned()),
            choices: choices.into(),
        },
        value: ModelOptionValue::Choice(current.to_owned()),
        held_back: None,
    }
}

fn model_option_list(current: &str) -> Value {
    config_option("model", Some("model"), &select(current, &["big", "small"]))
}

fn effort_option_list(current: &str) -> Value {
    config_option(
        "effort",
        Some("thought_level"),
        &select(current, &["low", "high"]),
    )
}

/// A new session, `sess-1`, that opens with these config options, after `commands` that came
/// before it was open. Returns what the adapter put out on opening it.
fn opened_with(options: &Value, commands: Vec<Command>) -> (AcpAdapter, Drained) {
    let mut adapter = adapter(new_session());
    let init = written(&mut adapter);
    feed(&mut adapter, &[result(&init, &v2_agent())]);
    let new = written(&mut adapter);
    for command in commands {
        adapter.handle_command(command);
    }
    let opened = json!({"sessionId": "sess-1", "configOptions": options});
    feed(&mut adapter, &[result(&new, &opened)]);
    let drained = drain(&mut adapter);
    (adapter, drained)
}

/// What the adapter wrote, by method, with the id of the option and the value it sets.
fn written_methods(drained: &Drained) -> Vec<String> {
    let line = |(_, message): &(Option<CommandId>, Value)| {
        let params = &message["params"];
        match message["method"].as_str().unwrap() {
            "session/set_config_option" => format!(
                "{}={}",
                params["configId"].as_str().unwrap(),
                params["value"]
            ),
            method => method.to_owned(),
        }
    };
    drained.writes.iter().map(line).collect()
}

/// Answers the request that the adapter wrote last with these config options.
fn answer_options(adapter: &mut AcpAdapter, drained: &Drained, options: &Value) -> Drained {
    let (_, request) = drained.writes.last().expect("a request to answer");
    feed(
        adapter,
        &[result(request, &json!({"configOptions": options}))],
    );
    drain(adapter)
}

fn set_model(id: &str, model: &str) -> Command {
    let body = CommandBody::SetModel {
        model: model.to_owned(),
    };
    Command::new(CommandId::new(id), body)
}

fn set_effort(id: &str, effort: &str) -> Command {
    let body = CommandBody::SetEffort {
        effort: effort.to_owned(),
    };
    Command::new(CommandId::new(id), body)
}

fn message_of(id: &str) -> Command {
    Command::prompt_text(CommandId::new(id), "Go")
}

/// The kinds of the events about the model and its options.
fn model_events(events: &[Event]) -> Vec<String> {
    let line = |event: &Event| match &event.kind {
        EventKind::ModelChanged { model, effort } => Some(format!(
            "model {model} {}",
            effort.as_deref().unwrap_or("-")
        )),
        EventKind::ModelOptionsChanged { options } => {
            let values = options.iter().map(|it| {
                let value = serde_json::to_string(&it.value).unwrap();
                format!("{}={value}", it.option.id)
            });
            Some(format!("options {}", values.collect::<Vec<_>>().join(" ")))
        }
        EventKind::ModelOptionRefused { option } => Some(format!("refused {option}")),
        _ => None,
    };
    events.iter().filter_map(line).collect()
}

#[test]
fn options_are_set_after_the_model_and_effort_each_after_the_answer_before() {
    let list = |model: &str, effort: &str, fast: &str, deep: bool| {
        json!([
            model_option_list(model),
            effort_option_list(effort),
            codex_speed(fast),
            config_option("deep", Some("model_config"), &boolean(deep)),
        ])
    };
    let opening = vec![
        set_model("c-model", "small"),
        set_effort("c-effort", "high"),
        set_option("c-fast", "fast-mode", "fast"),
        set_option("c-deep", "deep", "true"),
        message_of("c-go"),
    ];
    let (mut adapter, opened) = opened_with(&list("big", "low", "off", false), opening);
    assert_eq!(
        written_methods(&opened),
        ["model=\"small\"", "effort=\"high\""]
    );
    // How the session started isn't told, or Steady would take it for the answer.
    assert_eq!(
        model_events(&opened.events),
        ["options fast-mode=\"off\" deep=false"]
    );
    assert_eq!(
        adapter.held_commands(),
        [
            CommandId::new("c-go"),
            CommandId::new("c-fast"),
            CommandId::new("c-deep")
        ]
    );

    let model_answer = json!({"configOptions": list("small", "low", "off", false)});
    feed(&mut adapter, &[result(&opened.writes[0].1, &model_answer)]);
    let after_model = drain(&mut adapter);
    assert!(after_model.writes.is_empty(), "{:?}", after_model.writes);
    assert_eq!(
        model_events(&after_model.events),
        ["model small low", "options fast-mode=\"off\" deep=false"]
    );

    let mut adapter = round_trip(&adapter);
    let effort_answer = json!({"configOptions": list("small", "high", "off", false)});
    feed(&mut adapter, &[result(&opened.writes[1].1, &effort_answer)]);
    let after_effort = drain(&mut adapter);
    assert_eq!(written_methods(&after_effort), ["fast-mode=\"fast\""]);
    assert_eq!(model_events(&after_effort.events), ["model small high"]);

    // An update that comes before the answer, and says the same, is no report of its own.
    let after = list("small", "high", "fast", false);
    let same = json!({"sessionUpdate": "config_option_update", "configOptions": after});
    feed(&mut adapter, &[update(&same)]);
    assert_eq!(
        model_events(&drain(&mut adapter).events),
        Vec::<String>::new()
    );
    let after_fast = answer_options(&mut adapter, &after_effort, &after);
    assert_eq!(
        model_events(&after_fast.events),
        ["options fast-mode=\"fast\" deep=false"]
    );
    assert_eq!(written_methods(&after_fast), ["deep=true"]);

    let all = list("small", "high", "fast", true);
    let after_deep = answer_options(&mut adapter, &after_fast, &all);
    assert_eq!(
        model_events(&after_deep.events),
        ["options fast-mode=\"fast\" deep=true"]
    );
    assert_eq!(written_methods(&after_deep), ["session/prompt"]);
    // Nor is one that comes after it.
    let same = json!({"sessionUpdate": "config_option_update", "configOptions": all});
    feed(&mut adapter, &[update(&same)]);
    assert_eq!(drain(&mut adapter).events, []);
}

#[test]
fn a_speed_that_comes_back_with_the_model_is_set_to_standard_before_the_message() {
    let big = |fast: &str| json!([model_option_list("big"), codex_speed(fast)]);
    let small = json!([model_option_list("small")]);
    let (mut adapter, opened) = opened_with(&big("off"), Vec::new());
    assert_eq!(reports(&opened.events).len(), 1, "{:?}", opened.events);

    // The user picks a faster speed.
    adapter.handle_command(set_option("c-fast", "fast-mode", "fast"));
    let set = drain(&mut adapter);
    answer_options(&mut adapter, &set, &big("fast"));

    // The new model has no speed, and Steady takes the option from the Thread.
    adapter.handle_command(set_model("c-small", "small"));
    let switch = drain(&mut adapter);
    let switched = answer_options(&mut adapter, &switch, &small);
    assert_eq!(
        model_events(&switched.events),
        ["model small -", "options "]
    );
    assert!(!capabilities(&switched.events).supports(Capability::SetModelOption));

    // codex-acp has it on again with the model.
    adapter.handle_command(set_model("c-big", "big"));
    let back = drain(&mut adapter);
    adapter.handle_command(message_of("c-back"));
    assert!(drain(&mut adapter).writes.is_empty());
    let mut adapter = round_trip(&adapter);
    let switched = answer_options(&mut adapter, &back, &big("fast"));
    assert_eq!(
        model_events(&switched.events),
        ["model big -", "options fast-mode=\"fast\""]
    );
    assert!(switched.writes.is_empty(), "{:?}", switched.writes);

    // Steady sets it back, and then the message goes.
    adapter.handle_command(set_option("c-back-off", "fast-mode", "off"));
    let set_back = drain(&mut adapter);
    assert_eq!(written_methods(&set_back), ["fast-mode=\"off\""]);
    let done = answer_options(&mut adapter, &set_back, &big("off"));
    assert_eq!(model_events(&done.events), ["options fast-mode=\"off\""]);
    assert_eq!(written_methods(&done), ["session/prompt"]);
}

#[test]
fn a_message_of_a_new_process_waits_until_a_remembered_speed_is_set_back() {
    let options = |fast: &str| json!([codex_speed(fast)]);
    let (mut adapter, opened) = opened_with(&options("ultrafast"), vec![message_of("c-go")]);
    assert!(opened.writes.is_empty(), "{:?}", opened.writes);
    assert_eq!(
        reports(&opened.events),
        [vec![codex_speed_reported("ultrafast")]]
    );

    adapter.handle_command(set_option("c-off", "fast-mode", "off"));
    let set_back = drain(&mut adapter);
    assert_eq!(written_methods(&set_back), ["fast-mode=\"off\""]);
    let done = answer_options(&mut adapter, &set_back, &options("off"));
    assert_eq!(written_methods(&done), ["session/prompt"]);

    // A speed that was asked for at launch holds nothing once it is set.
    let chosen = vec![
        set_option("c-fast", "fast-mode", "fast"),
        message_of("c-go"),
    ];
    let (mut adapter, opened) = opened_with(&options("off"), chosen);
    assert_eq!(written_methods(&opened), ["fast-mode=\"fast\""]);
    let done = answer_options(&mut adapter, &opened, &options("fast"));
    assert_eq!(written_methods(&done), ["session/prompt"]);
}

#[test]
fn claude_agent_acps_fast_and_ultracode_work_as_switches_and_as_choices() {
    let fast = |current: Value| {
        let mut option = json!({
            "configId": "fast", "name": "Fast mode",
            "description": "Faster responses on supported models", "category": "speed",
        });
        if current.is_boolean() {
            option["type"] = json!("boolean");
        } else {
            option["type"] = json!("select");
            option["options"] = json!([
                {"value": "off", "name": "Off"},
                {"value": "on", "name": "On"},
            ]);
        }
        option["currentValue"] = current;
        option
    };
    let ultracode = |current: Value| {
        let mut option = json!({
            "configId": "ultracode", "name": "Ultracode",
            "description": "Dynamic workflows on every task", "category": "model_config",
        });
        if current.is_boolean() {
            option["type"] = json!("boolean");
        } else {
            option["type"] = json!("select");
            // It lists `on` first, which says nothing since it isn't a speed.
            option["options"] = json!([
                {"value": "on", "name": "On"},
                {"value": "off", "name": "Off"},
            ]);
        }
        option["currentValue"] = current;
        option
    };
    for (off, on, fast_value, ultracode_value, sent) in [
        (
            json!(false),
            json!(true),
            "true",
            "true",
            ["fast=true", "ultracode=true"],
        ),
        (
            json!("off"),
            json!("on"),
            "on",
            "on",
            ["fast=\"on\"", "ultracode=\"on\""],
        ),
    ] {
        let list = |fast_now: &Value, ultracode_now: &Value| {
            json!([fast(fast_now.clone()), ultracode(ultracode_now.clone())])
        };
        let opening = vec![
            set_option("c-fast", "fast", fast_value),
            set_option("c-ultra", "ultracode", ultracode_value),
            message_of("c-go"),
        ];
        let (mut adapter, opened) = opened_with(&list(&off, &off), opening);
        assert_eq!(written_methods(&opened), sent[..1]);
        let second = answer_options(&mut adapter, &opened, &list(&on, &off));
        assert_eq!(written_methods(&second), sent[1..]);
        let prompt = answer_options(&mut adapter, &second, &list(&on, &on));
        assert_eq!(written_methods(&prompt), ["session/prompt"]);
        assert_eq!(reports(&prompt.events).len(), 1);
    }
}

#[test]
fn a_refused_option_says_why_and_is_reported_as_it_still_is() {
    let options = json!([codex_speed("off")]);
    let (mut adapter, _) = opened_with(&options, Vec::new());
    adapter.handle_command(set_option("c-fast", "fast-mode", "ultrafast"));
    let set = drain(&mut adapter);
    adapter.handle_command(message_of("c-go"));
    feed(
        &mut adapter,
        &[error(
            &set.writes[0].1,
            -32602,
            "Your plan has no Ultrafast",
        )],
    );
    let refused = drain(&mut adapter);
    assert_eq!(
        notices(&refused.events),
        [(
            NoticeLevel::Error,
            "New Agent didn't change the option `fast-mode`: Your plan has no Ultrafast"
        )]
    );
    assert_eq!(
        model_events(&refused.events),
        ["refused fast-mode", "options fast-mode=\"off\""]
    );
    assert_eq!(written_methods(&refused), ["session/prompt"]);
}

#[test]
fn a_change_that_the_model_has_no_option_for_is_answered_without_the_agent() {
    let (mut adapter, opened) = opened_with(
        &json!([]),
        vec![
            set_option("c-fast", "fast-mode", "fast"),
            message_of("c-go"),
        ],
    );
    assert_eq!(model_events(&opened.events), ["options ", "options "]);
    assert_eq!(written_methods(&opened), ["session/prompt"]);
    // From then on, every change of the model is told.
    adapter.handle_command(set_effort("c-effort", "high"));
    assert_eq!(model_events(&drain(&mut adapter).events), ["model  -"]);
}

#[test]
fn an_answer_that_changes_only_another_option_repeats_the_last_report_first() {
    let list = |deep: bool, wide: bool| {
        json!([
            config_option("deep", Some("model_config"), &boolean(deep)),
            config_option("wide", Some("model_config"), &boolean(wide)),
        ])
    };
    let (mut adapter, _) = opened_with(&list(false, false), Vec::new());
    adapter.handle_command(set_option("c-deep", "deep", "true"));
    let set = drain(&mut adapter);
    let answered = answer_options(&mut adapter, &set, &list(false, true));
    assert_eq!(
        model_events(&answered.events),
        [
            "options deep=false wide=false",
            "options deep=false wide=true"
        ]
    );
}

#[test]
fn model_changes_are_told_in_order_once_options_are_reported() {
    let list = |model: &str, effort: &str| {
        json!([
            model_option_list(model),
            effort_option_list(effort),
            codex_speed("off"),
        ])
    };
    // The model is in force already, and the effort is refused.
    let opening = vec![set_model("c-model", "big"), set_effort("c-effort", "high")];
    let (mut adapter, opened) = opened_with(&list("big", "low"), opening);
    // The answers come in the other order.
    feed(
        &mut adapter,
        &[error(&opened.writes[1].1, -32602, "No high effort")],
    );
    assert_eq!(
        model_events(&drain(&mut adapter).events),
        Vec::<String>::new()
    );
    let answer = json!({"configOptions": list("big", "low")});
    feed(&mut adapter, &[result(&opened.writes[0].1, &answer)]);
    assert_eq!(
        model_events(&drain(&mut adapter).events),
        [
            "model big low",
            "options fast-mode=\"off\"",
            "model big low"
        ]
    );

    // A model that is refused is answered too.
    adapter.handle_command(set_model("c-none", "none"));
    let refused = drain(&mut adapter);
    feed(
        &mut adapter,
        &[error(&refused.writes[0].1, -32602, "No such model")],
    );
    assert_eq!(
        model_events(&drain(&mut adapter).events),
        ["model big low", "options fast-mode=\"off\""]
    );

    // One that the agent switches to by itself comes with its options.
    let switched = json!({
        "sessionUpdate": "config_option_update", "configOptions": list("small", "low"),
    });
    feed(&mut adapter, &[update(&switched)]);
    assert_eq!(
        model_events(&drain(&mut adapter).events),
        ["model small low", "options fast-mode=\"off\""]
    );
}

#[test]
fn an_interrupt_takes_back_a_message_that_waits_for_the_speed() {
    let (mut adapter, _) = opened_with(&json!([codex_speed("fast")]), vec![message_of("c-go")]);
    adapter.handle_command(Command::interrupt(CommandId::new("stop")));
    let stopped = drain(&mut adapter);
    assert_eq!(written_methods(&stopped), ["session/cancel"]);
    assert_eq!(
        stopped.events,
        [
            turn_started(),
            user_message(Some("c-go"), "Go"),
            turn_finished(TurnOutcome::Interrupted),
        ]
    );
    assert!(adapter.held_commands().is_empty());
}

#[test]
fn a_turn_says_the_speed_that_was_in_force_when_it_started() {
    let speeds = |fast: &str| json!([codex_speed(fast)]);
    for (chosen, named) in [("off", "standard"), ("ultrafast", "ultrafast")] {
        let mut adapter = adapter(new_session());
        let init = written(&mut adapter);
        feed(&mut adapter, &[result(&init, &v1_agent())]);
        let new = written(&mut adapter);
        adapter.handle_command(set_option("c-fast", "fast-mode", chosen));
        let mut listed = speeds("off");
        listed[0]["id"] = json!("fast-mode");
        let opened = json!({"sessionId": "sess-1", "configOptions": listed});
        feed(&mut adapter, &[result(&new, &opened)]);
        let set = drain(&mut adapter);
        listed[0]["currentValue"] = json!(chosen);
        answer_options(&mut adapter, &set, &listed);
        let sent = prompt(&mut adapter, "c-go", "Go");
        // The agent falls back during the Turn, which doesn't change how it started.
        listed[0]["currentValue"] = json!("fast");
        let fallback = json!({"sessionUpdate": "config_option_update", "configOptions": listed});
        let usage = json!({"inputTokens": 1, "outputTokens": 2, "totalTokens": 3});
        feed(
            &mut adapter,
            &[
                update(&fallback),
                result(&sent, &json!({"stopReason": "end_turn", "usage": usage})),
            ],
        );
        let speed = drain(&mut adapter)
            .events
            .into_iter()
            .find_map(|event| match event.kind {
                EventKind::TurnUsage { speed, .. } => speed,
                _ => None,
            });
        assert_eq!(speed.as_deref(), Some(named));
    }
}

#[test]
fn each_of_two_quick_model_changes_is_told_with_its_options() {
    let list = |model: &str| json!([model_option_list(model), codex_speed("off")]);
    let (mut adapter, _) = opened_with(&list("big"), Vec::new());
    // `tiny` is another name for `small`.
    adapter.handle_command(set_model("c-alias", "tiny"));
    adapter.handle_command(set_model("c-big", "big"));
    let sent = drain(&mut adapter);
    for (request, model) in sent.writes.iter().zip(["small", "big"]) {
        let answer = json!({"configOptions": list(model)});
        feed(&mut adapter, &[result(&request.1, &answer)]);
        assert_eq!(
            model_events(&drain(&mut adapter).events),
            [
                format!("model {model} -"),
                "options fast-mode=\"off\"".to_owned()
            ]
        );
    }
}

/// Answers the request that the adapter wrote last with an error.
fn refuse(adapter: &mut AcpAdapter, drained: &Drained) -> Drained {
    let (_, request) = drained.writes.last().expect("a request to refuse");
    feed(adapter, &[error(request, -32602, "No")]);
    drain(adapter)
}

/// Gives the command to the adapter, and returns what came of it.
fn take(adapter: &mut AcpAdapter, command: Command) -> Drained {
    adapter.handle_command(command);
    drain(adapter)
}

#[test]
fn a_speed_that_the_agent_would_not_set_back_holds_no_later_message() {
    let (mut adapter, _) = opened_with(&json!([codex_speed("fast")]), Vec::new());
    let set_back = take(&mut adapter, set_option("c-off", "fast-mode", "off"));
    refuse(&mut adapter, &set_back);
    // Another faster speed is refused too, and the one that stays was kept before.
    let faster = take(
        &mut adapter,
        set_option("c-ultra", "fast-mode", "ultrafast"),
    );
    refuse(&mut adapter, &faster);
    let sent = take(&mut adapter, message_of("c-go"));
    assert_eq!(written_methods(&sent), ["session/prompt"]);
}

#[test]
fn a_speed_that_comes_on_again_after_it_was_set_back_holds_the_message() {
    let list = |fast: &str, deep: bool| {
        json!([
            codex_speed(fast),
            config_option("deep", Some("model_config"), &boolean(deep)),
        ])
    };
    let (mut adapter, _) = opened_with(&list("fast", false), Vec::new());
    let set_back = take(&mut adapter, set_option("c-off", "fast-mode", "off"));
    answer_options(&mut adapter, &set_back, &list("off", false));

    // Setting another option turns it on again, behind a message that is on its way.
    let set = take(&mut adapter, set_option("c-deep", "deep", "true"));
    assert!(take(&mut adapter, message_of("c-go")).writes.is_empty());
    let answered = answer_options(&mut adapter, &set, &list("fast", true));
    assert!(answered.writes.is_empty(), "{:?}", answered.writes);
}

#[test]
fn a_chosen_speed_that_the_agent_turned_off_by_itself_holds_the_message_when_it_is_on_again() {
    let list = |fast: &str| json!([codex_speed(fast)]);
    let (mut adapter, _) = opened_with(&list("off"), Vec::new());
    let set = take(&mut adapter, set_option("c-fast", "fast-mode", "fast"));
    answer_options(&mut adapter, &set, &list("fast"));
    let change = |fast: &str| {
        update(&json!({"sessionUpdate": "config_option_update", "configOptions": list(fast)}))
    };
    // The Thread takes this over, so it no longer chose the faster speed.
    feed(&mut adapter, &[change("off"), change("fast")]);
    drain(&mut adapter);
    assert!(take(&mut adapter, message_of("c-go")).writes.is_empty());
}

#[test]
fn a_model_switch_is_told_when_the_last_change_of_an_option_needs_no_request() {
    let big = json!([
        model_option_list("big"),
        config_option("deep", Some("model_config"), &boolean(false)),
        config_option("wide", Some("model_config"), &boolean(false)),
    ]);
    let small = json!([
        model_option_list("small"),
        config_option("deep", Some("model_config"), &boolean(true)),
    ]);
    let opening = vec![
        set_option("c-deep", "deep", "true"),
        set_option("c-wide", "wide", "true"),
    ];
    let (mut adapter, opened) = opened_with(&big, opening);
    // The answer for the first switches the model, which has no second one.
    let answered = answer_options(&mut adapter, &opened, &small);
    assert_eq!(
        model_events(&answered.events),
        [
            "options deep=true",
            "options deep=true",
            "model small -",
            "options deep=true",
        ]
    );
}

/// A model without speeds, then one with Codex's, which the agent remembers as `fast`.
fn without_speed() -> Value {
    json!([model_option_list("small")])
}

fn with_speed(current: &str) -> Value {
    json!([model_option_list("big"), codex_speed(current)])
}

/// Answers the change of model, which brings the speed on, and then the set-back that Steady asks
/// for. The message goes last.
fn check_speed_is_set_back_first(adapter: &mut AcpAdapter, change: &Drained) {
    assert_eq!(written_methods(change), ["model=\"big\""]);
    let mut adapter_after = round_trip(adapter);
    let answered = answer_options(&mut adapter_after, change, &with_speed("fast"));
    assert!(answered.writes.is_empty(), "{:?}", answered.writes);
    let set_back = take(&mut adapter_after, set_option("c-off", "fast-mode", "off"));
    assert_eq!(written_methods(&set_back), ["fast-mode=\"off\""]);
    let done = answer_options(&mut adapter_after, &set_back, &with_speed("off"));
    assert_eq!(written_methods(&done), ["session/prompt"]);
}

#[test]
fn an_opening_message_waits_for_a_model_that_brings_the_first_speed() {
    let opening = vec![set_model("c-model", "big"), message_of("c-go")];
    let (mut adapter, opened) = opened_with(&without_speed(), opening);
    check_speed_is_set_back_first(&mut adapter, &opened);
}

#[test]
fn a_message_waits_for_a_model_that_brings_the_first_speed_in_a_running_session() {
    let (mut adapter, _) = opened_with(&without_speed(), Vec::new());
    let change = take(&mut adapter, set_model("c-model", "big"));
    assert!(take(&mut adapter, message_of("c-go")).writes.is_empty());
    check_speed_is_set_back_first(&mut adapter, &change);
}

#[test]
fn without_model_options_a_message_goes_right_after_the_answer_for_the_model() {
    // Made, and refused.
    for is_made in [true, false] {
        let (mut adapter, _) = opened_with(&without_speed(), Vec::new());
        let change = take(&mut adapter, set_model("c-model", "big"));
        assert!(take(&mut adapter, message_of("c-go")).writes.is_empty());
        let answered = if is_made {
            let list = json!([model_option_list("big")]);
            answer_options(&mut adapter, &change, &list)
        } else {
            refuse(&mut adapter, &change)
        };
        assert_eq!(written_methods(&answered), ["session/prompt"]);
        assert_eq!(
            reports(&answered.events),
            Vec::<Vec<ReportedModelOption>>::new()
        );
    }

    // An agent that offers no choice of models has nothing to answer.
    let opening = vec![set_model("c-model", "big"), message_of("c-go")];
    let (_, opened) = opened_with(&json!([]), opening);
    assert_eq!(written_methods(&opened), ["session/prompt"]);
}

#[test]
fn an_interrupt_takes_back_a_message_that_waits_for_the_model() {
    let (mut adapter, _) = opened_with(&without_speed(), Vec::new());
    let change = take(&mut adapter, set_model("c-model", "big"));
    adapter.handle_command(message_of("c-go"));
    let stopped = take(&mut adapter, Command::interrupt(CommandId::new("stop")));
    assert_eq!(written_methods(&stopped), ["session/cancel"]);
    assert_eq!(
        stopped.events.last(),
        Some(&turn_finished(TurnOutcome::Interrupted))
    );
    let answered = answer_options(&mut adapter, &change, &with_speed("off"));
    assert!(answered.writes.is_empty(), "{:?}", answered.writes);
}

#[test]
fn a_speed_that_was_kept_holds_nothing_when_an_effort_answer_names_another_model() {
    let list = |model: &str, effort: &str| {
        json!([
            model_option_list(model),
            effort_option_list(effort),
            codex_speed("fast"),
        ])
    };
    let (mut adapter, _) = opened_with(&list("big", "low"), Vec::new());
    let set_back = take(&mut adapter, set_option("c-off", "fast-mode", "off"));
    refuse(&mut adapter, &set_back);
    let change = take(&mut adapter, set_effort("c-effort", "high"));
    answer_options(&mut adapter, &change, &list("small", "high"));
    let sent = take(&mut adapter, message_of("c-go"));
    assert_eq!(written_methods(&sent), ["session/prompt"]);
}

#[test]
fn a_refused_faster_speed_that_another_option_turns_on_holds_the_message() {
    let list = |fast: &str, deep: bool| {
        json!([
            codex_speed(fast),
            config_option("deep", Some("model_config"), &boolean(deep)),
        ])
    };
    let opening = vec![
        set_option("c-fast", "fast-mode", "fast"),
        set_option("c-deep", "deep", "true"),
        message_of("c-go"),
    ];
    let (mut adapter, opened) = opened_with(&list("off", false), opening);
    let refused = refuse(&mut adapter, &opened);
    assert_eq!(written_methods(&refused), ["deep=true"]);
    let answered = answer_options(&mut adapter, &refused, &list("fast", true));
    assert!(answered.writes.is_empty(), "{:?}", answered.writes);
}

#[test]
fn an_agy_message_does_not_wait_for_the_model() {
    let mut agy = AgyAdapter::new("/work", new_session()).unwrap();
    let answer = |agy: &mut AgyAdapter, result: &Value| {
        let written = agy
            .drain_outputs()
            .into_iter()
            .find_map(|output| match output {
                AdapterOutput::WriteBytes(write) => {
                    serde_json::from_slice::<Value>(&write.bytes).ok()
                }
                _ => None,
            });
        let line = json!({"jsonrpc": "2.0", "id": written.unwrap()["id"], "result": result});
        agy.feed_output(OutputStream::Stdout, format!("{line}\n").as_bytes());
    };
    answer(&mut agy, &v1_agent());
    let options = json!([{
        "id": "model", "name": "Model", "category": "model", "type": "select",
        "currentValue": "small", "options": [{"value": "big", "name": "Big"}],
    }]);
    answer(
        &mut agy,
        &json!({"sessionId": "sess-1", "configOptions": options}),
    );
    agy.drain_outputs();

    agy.handle_command(set_model("c-model", "big"));
    agy.handle_command(message_of("c-go"));
    assert!(agy.held_commands().is_empty());
}
