//! Every Harness adapter has to run through the shared checks here. [`ADAPTERS`] runs them on
//! each adapter, and `src` is scanned for the adapters, so one that isn't listed there fails.

mod impl_scan;

use std::collections::BTreeSet;

use serde_json::{Value, json};
use stead_harness::acp::AcpAdapter;
use stead_harness::adapter::{Adapter, AdapterOutput, OutputStream, StateBlob};
use stead_harness::agy::AgyAdapter;
use stead_harness::capabilities::{AccessLevel, Capability};
use stead_harness::claude::ClaudeAdapter;
use stead_harness::event::{Event, EventKind, NativeSessionId};
use stead_harness::launch::{HeadlessLaunchRequest, LaunchError};
use stead_harness::pi::PiAdapter;

use crate::impl_scan::{implementors, name_of};

/// One entry per adapter, which runs [`check_adapter`] on it. Add a new adapter here.
///
/// The Harness output in the entries is trimmed from what `claude -p` 2.1.348 and
/// `pi --mode rpc` 1.10.0 write.
const ADAPTERS: &[fn() -> String] = &[acp, agy, claude, pi];

fn agy() -> String {
    let launch = HeadlessLaunchRequest::new_session("/work").with_binary("agy");
    let init = json!({
        "jsonrpc": "2.0", "id": 0, "result": {
            "protocolVersion": 1,
            "agentCapabilities": {
                "loadSession": true,
                "sessionCapabilities": {"resume": {}, "fork": {}},
                "_meta": {"antigravity": {"systemPrompt": {"append": true}}},
            },
            "agentInfo": {"name": "Antigravity ACP Server", "version": "1.6.4"},
        },
    });
    let opened = json!({"jsonrpc": "2.0", "id": 1, "result": {"sessionId": "sess-1"}});
    let approval = json!({
        "jsonrpc": "2.0", "id": 10, "method": "session/request_permission", "params": {
            "sessionId": "sess-1",
            "toolCall": {"toolCallId": "call-1", "title": "Run command", "kind": "execute", "status": "pending"},
            "options": [
                {"optionId": "allow", "name": "Allow once", "kind": "allow_once"},
                {"optionId": "deny", "name": "Reject", "kind": "reject_once"},
            ],
        },
    });
    let question = json!({
        "jsonrpc": "2.0", "id": 11, "method": "elicitation/create", "params": {
            "mode": "form",
            "sessionId": "sess-1",
            "message": "The agent has 1 question.",
            "requestedSchema": {
                "type": "object",
                "properties": {
                    "q1": {"type": "string", "title": "Color?", "oneOf": [{"const": "1", "title": "Red"}]},
                    "q1_other": {"type": "string", "title": "Other", "description": "Optional free-form answer to: Color?"},
                },
            },
        },
    });
    check_adapter(Entry {
        adapter: AgyAdapter::new("/work", launch.session.clone()).unwrap(),
        launch,
        opening: &[
            (Capability::Approvals, vec![init, opened, approval]),
            (Capability::Questions, vec![question]),
        ],
    })
}

fn acp() -> String {
    let launch = HeadlessLaunchRequest::new_session("/work").with_binary("some-agent");
    let init = json!({
        "jsonrpc": "2.0", "id": 0, "result": {
            "protocolVersion": 2,
            "info": {"name": "some-agent", "version": "1.0.0"},
            "capabilities": {"session": {}},
        },
    });
    let opened = json!({"jsonrpc": "2.0", "id": 1, "result": {"sessionId": "sess-1"}});
    let approval = json!({
        "jsonrpc": "2.0", "id": 10, "method": "session/request_permission", "params": {
            "sessionId": "sess-1",
            "title": "Run cargo test",
            "options": [
                {"optionId": "allow", "name": "Allow once", "kind": "allow_once"},
                {"optionId": "deny", "name": "Reject", "kind": "reject_once"},
            ],
        },
    });
    let question = json!({
        "jsonrpc": "2.0", "id": 11, "method": "elicitation/create", "params": {
            "mode": "form",
            "sessionId": "sess-1",
            "message": "Pick a color",
            "requestedSchema": {
                "type": "object",
                "properties": {
                    "color": {"type": "string", "title": "Color", "enum": ["red", "blue"]},
                },
                "required": ["color"],
            },
        },
    });
    check_adapter(Entry {
        adapter: AcpAdapter::new("/work", launch.session.clone()).unwrap(),
        launch,
        opening: &[
            (Capability::Approvals, vec![init, opened, approval]),
            (Capability::Questions, vec![question]),
        ],
    })
}

fn claude() -> String {
    let session_id = NativeSessionId::new("92f49b02-96ed-4b03-bedf-f4a0a01f89ec");
    // Claude asks for approvals and asks questions with the same control request.
    let can_use_tool = |request_id: &str, tool: &str, input: Value| {
        json!({"type": "control_request", "request_id": request_id, "request": {
            "subtype": "can_use_tool", "tool_name": tool, "input": input,
            "tool_use_id": format!("toolu_{request_id}"),
        }})
    };
    let approval = can_use_tool("r-1", "Bash", json!({"command": "touch made.txt"}));
    let question = can_use_tool(
        "r-2",
        "AskUserQuestion",
        json!({"questions": [{"question": "Which color?", "header": "Color", "multiSelect": false,
            "options": [{"label": "Red", "description": ""}]}]}),
    );
    check_adapter(Entry {
        adapter: ClaudeAdapter::new(session_id),
        launch: HeadlessLaunchRequest::new_session("/work"),
        opening: &[
            (Capability::Approvals, vec![approval]),
            (Capability::Questions, vec![question]),
        ],
    })
}

fn pi() -> String {
    let launch = HeadlessLaunchRequest::new_session("/work").with_state_dir("/state");
    let question = |id: &str| json!({"type": "extension_ui_request", "id": id, "method": "input", "title": "Name?"});
    check_adapter(Entry {
        adapter: PiAdapter::new(launch.session.clone()),
        launch,
        opening: &[(Capability::Questions, vec![question("d1"), question("d2")])],
    })
}

/// What the shared checks need of an adapter.
struct Entry<'a, A> {
    /// A new adapter.
    adapter: A,
    /// A launch that `adapter` accepts at every access level it has.
    launch: HeadlessLaunchRequest,
    /// For each of [`Capability::Approvals`] and [`Capability::Questions`] that the adapter
    /// declares, lines of Harness stdout that open a request of that kind.
    opening: &'a [(Capability, Vec<Value>)],
}

/// Runs the shared checks, and returns the adapter's name.
fn check_adapter<A: Adapter>(entry: Entry<'_, A>) -> String {
    let name = name_of::<A>();
    check_access_levels(&name, &entry.adapter, &entry.launch);
    check_launch_settings(&name, &entry.adapter, &entry.launch);
    check_open_requests(&name, entry.adapter, entry.opening);
    name
}

/// A Harness launched at a level its adapter doesn't have would do more than the caller
/// allowed, so the adapter has to refuse it.
fn check_access_levels<A: Adapter>(name: &str, adapter: &A, launch: &HeadlessLaunchRequest) {
    for level in AccessLevel::ALL {
        let request = launch.clone().with_access_level(level);
        // The arguments are enough for a message, and a spec's state files are whole programs.
        let spec = adapter.headless_launch_spec(&request).map(|spec| spec.args);
        if adapter.static_capabilities().supports(level.capability()) {
            assert!(spec.is_ok(), "{name} has {level:?} access: {spec:?}");
        } else {
            assert!(
                matches!(spec, Err(LaunchError::Unsupported(_))),
                "{name} lacks {level:?} access, so it must refuse the launch with \
                 HeadlessLaunchRequest::check_access_level: {spec:?}"
            );
        }
    }
}

/// A Harness launched without the model or effort it was asked for would use another, so the
/// adapter passes each on or refuses it.
fn check_launch_settings<A: Adapter>(name: &str, adapter: &A, launch: &HeadlessLaunchRequest) {
    let settings = adapter.launch_settings();
    let model = HeadlessLaunchRequest {
        model: Some("some-model".to_owned()),
        ..launch.clone()
    };
    let effort = HeadlessLaunchRequest {
        effort: Some("some-effort".to_owned()),
        ..launch.clone()
    };
    for (request, value, takes) in [
        (model, "some-model", settings.model),
        (effort, "some-effort", settings.effort),
    ] {
        match adapter.headless_launch_spec(&request).map(|spec| spec.args) {
            Ok(args) => assert!(
                takes && args.iter().any(|arg| arg == value),
                "{name} launches without {value}: {args:?}"
            ),
            Err(error) => assert!(
                !takes && matches!(error, LaunchError::Unsupported(_)),
                "{name} with {value}: {error}"
            ),
        }
    }
}

/// Steady asks the user again after a restart from what [`Adapter::open_requests`] says.
fn check_open_requests<A: Adapter>(
    name: &str,
    mut adapter: A,
    opening: &[(Capability, Vec<Value>)],
) {
    let declared: BTreeSet<Capability> = [Capability::Approvals, Capability::Questions]
        .into_iter()
        .filter(|&kind| adapter.static_capabilities().supports(kind))
        .collect();
    let supplied: BTreeSet<Capability> = opening.iter().map(|&(kind, _)| kind).collect();
    assert_eq!(
        supplied, declared,
        "{name}: its entry needs `opening` output for each kind of request it declares"
    );

    adapter.drain_outputs();
    let mut asked = Vec::new();
    for (kind, lines) in opening {
        for line in lines {
            adapter.feed_output(OutputStream::Stdout, format!("{line}\n").as_bytes());
        }
        let opened: Vec<(Capability, Event)> = adapter
            .drain_outputs()
            .into_iter()
            .filter_map(opened_request)
            .collect();
        assert!(
            opened.iter().any(|(opened, _)| opened == kind),
            "{name}: the output for {kind:?} opens no such request: {opened:?}"
        );
        asked.extend(opened.into_iter().map(|(_, event)| event));
    }

    assert_eq!(adapter.open_requests(), asked, "{name}: open_requests");
    let bytes = adapter.save_state().unwrap().to_bytes().unwrap();
    let restored = A::restore_state(&StateBlob::from_bytes(&bytes).unwrap()).unwrap();
    assert_eq!(
        restored.open_requests(),
        asked,
        "{name}: open_requests after a restart"
    );
}

/// The event that opens a request, with the kind of request it opens.
fn opened_request(output: AdapterOutput) -> Option<(Capability, Event)> {
    let AdapterOutput::Event { event } = output else {
        return None;
    };
    let kind = match event.kind {
        EventKind::ApprovalRequested { .. } => Capability::Approvals,
        EventKind::QuestionAsked { .. } => Capability::Questions,
        _ => return None,
    };
    Some((kind, event))
}

#[test]
fn every_adapter_runs_through_the_checks_of_every_adapter() {
    let listed: BTreeSet<String> = ADAPTERS.iter().map(|check| check()).collect();
    let [found] = implementors(["Adapter"], "tests/adapters.rs");
    for name in &found {
        assert!(
            listed.contains(name),
            "{name} implements Adapter: add it to ADAPTERS in tests/adapters.rs"
        );
    }
    // A scan that finds too little must not pass for one with nothing to complain about.
    assert_eq!(found, listed);
}
