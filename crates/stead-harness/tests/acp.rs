//! Public-seam tests for the generic ACP adapter: launch requests, commands and JSON-RPC bytes
//! go in; launch specs, Harness events and stdin bytes come out.
//!
//! The messages follow the examples in the ACP v1 and v2 documentation.

use std::path::PathBuf;

use serde_json::{Value, json};
use stead_harness::acp::AcpAdapter;
use stead_harness::adapter::{Adapter, AdapterOutput, OutputStream};
use stead_harness::capabilities::{AccessLevel, Capabilities, Capability, VersionCheck};
use stead_harness::command::{Attachment, Command, CommandBody, CommandId, ContentBlock};
use stead_harness::event::{
    Anchor, Cost, Event, EventKind, MessageId, NativeSessionId, NoticeLevel, ReasoningId,
    ToolCallId, ToolCallStatus, ToolKind, TurnCause, TurnOutcome,
};
use stead_harness::launch::{HeadlessLaunchRequest, HeadlessSession, LaunchError};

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
fn a_launch_with_less_than_full_access_is_refused() {
    let request = HeadlessLaunchRequest::new_session("/work")
        .with_binary("some-agent")
        .with_access_level(AccessLevel::Supervised);
    assert!(matches!(
        adapter(new_session()).headless_launch_spec(&request),
        Err(LaunchError::Unsupported(_))
    ));
}

#[test]
fn a_session_acp_cannot_open_is_refused_before_anything_is_launched() {
    // The agent chooses the id of a new session.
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
    let fork = HeadlessSession::Fork {
        parent_session_id: NativeSessionId::new("sess-1"),
        at: None,
        session_id: None,
    };
    assert!(matches!(
        AcpAdapter::new("/work", fork),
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
    assert_eq!(initialize["params"]["capabilities"], json!({}));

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

/// The capabilities of a new session with an agent that answers `initialize` with `agent`.
fn live_capabilities(agent: &Value) -> Capabilities {
    let mut adapter = adapter(new_session());
    let initialize = written(&mut adapter);
    feed(&mut adapter, &[result(&initialize, agent)]);
    let new = written(&mut adapter);
    feed(
        &mut adapter,
        &[result(&new, &json!({"sessionId": "sess-1"}))],
    );
    let live = capabilities(&events(&mut adapter));
    assert!(live.is_subset_of(&adapter.static_capabilities()));
    live
}

#[test]
fn live_capabilities_are_what_the_agent_advertises() {
    let bare = Capabilities::from_iter([
        Capability::Streaming,
        Capability::Reasoning,
        Capability::Interrupt,
        Capability::PathAttachments,
        Capability::FullAccess,
    ]);
    assert_eq!(live_capabilities(&json!({"protocolVersion": 1})), bare);

    let mut loads = bare.clone();
    loads.insert(Capability::Resume);
    assert_eq!(live_capabilities(&v1_agent()), loads);
    assert_eq!(live_capabilities(&v2_agent()), loads);

    let mut full = loads;
    full.insert(Capability::NativeAttachments);
    let mut agent = v1_agent();
    agent["agentCapabilities"]["promptCapabilities"] = json!({"image": true});
    assert_eq!(live_capabilities(&agent), full);
    let mut agent = v2_agent();
    agent["capabilities"]["session"]["prompt"] = json!({"audio": {}});
    assert_eq!(live_capabilities(&agent), full);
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
fn a_v1_prompt_refused_during_another_ones_turn_does_not_end_it() {
    let mut adapter = ready(&v1_agent());
    let first = prompt(&mut adapter, "cmd-1", "hello");
    feed(&mut adapter, &[chunk("agent_message_chunk", "Hi")]);
    events(&mut adapter);
    let second = prompt(&mut adapter, "cmd-2", "more");
    feed(
        &mut adapter,
        &[
            error(&second, -32603, "busy"),
            chunk("agent_message_chunk", " there"),
            result(&first, &json!({"stopReason": "end_turn"})),
        ],
    );
    let message_id = MessageId::new("message-1");
    assert_eq!(
        events(&mut adapter),
        [
            user_message(Some("cmd-2"), "more"),
            Event::new(EventKind::Notice {
                level: NoticeLevel::Error,
                text: "busy".to_owned(),
            }),
            Event::new(EventKind::AssistantTextDelta {
                message_id: message_id.clone(),
                delta: " there".to_owned(),
            }),
            Event::new(EventKind::AssistantMessageFinished { message_id }),
            turn_finished(TurnOutcome::Completed),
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
            turn_finished(TurnOutcome::Completed),
            output("call-1", "ok"),
        ]
    );
    // The terminal is gone, and nobody said how the call went.
    feed(&mut adapter, &[idle_with(json!([]))]);
    assert_eq!(
        events(&mut adapter),
        [call_finished(
            "call-1",
            ToolCallStatus::Failed,
            Some(json!([terminal]))
        )]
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
