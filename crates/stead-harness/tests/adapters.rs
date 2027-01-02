//! Every Harness adapter has to run through the shared checks here. [`ADAPTERS`] runs them on
//! each adapter, and `src` is scanned for the adapters, so one that isn't listed there fails.
//!
//! `state_blobs/<adapter id>/` holds [frozen states](Frozen), which earlier builds saved and this
//! one has to restore. Never edit or regenerate one for a change to pass. A new one is named
//! `v<state version>.json`, or `v<state version>-<what it is>.json`, and holds what
//! [`Adapter::save_state`] returns in the middle of a session. Together, an adapter's states
//! have requests open, work running and commands waiting.

mod impl_scan;

use std::collections::BTreeSet;
use std::fs;
use std::path::Path;

use serde_json::{Value, json};
use stead_harness::acp::AcpAdapter;
use stead_harness::adapter::{Adapter, AdapterOutput, OutputStream, StateBlob};
use stead_harness::agy::AgyAdapter;
use stead_harness::capabilities::{AccessLevel, Capability};
use stead_harness::claude::ClaudeAdapter;
use stead_harness::command::CommandId;
use stead_harness::event::{Event, EventKind, NativeSessionId};
use stead_harness::fake::FakeAdapter;
use stead_harness::launch::{HeadlessLaunchRequest, LaunchError};
use stead_harness::model_option::ModelOptionValue;
use stead_harness::pi::PiAdapter;

use crate::impl_scan::{implementors, name_of};

/// One entry per adapter, which runs [`check_adapter`] on it. Add a new adapter here.
///
/// The Harness output in the entries is trimmed from what `claude -p` 2.1.348 and
/// `pi --mode rpc` 1.10.0 write.
const ADAPTERS: &[fn() -> String] = &[acp, agy, claude, fake, pi];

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
        frozen: &[
            Frozen {
                file: "v1.json",
                open_requests: &["process-1-1", "process-1-2"],
                held_commands: &[],
            },
            Frozen {
                file: "v1-opening.json",
                open_requests: &[],
                held_commands: &["c-wait"],
            },
            Frozen {
                file: "v1-interrupted.json",
                open_requests: &[],
                held_commands: &[],
            },
            Frozen {
                file: "v1-nested-stop.json",
                open_requests: &[],
                held_commands: &[],
            },
            Frozen {
                file: "v1-cut-off-nested.json",
                open_requests: &[],
                held_commands: &[],
            },
            Frozen {
                file: "v1-stopped-while-idle.json",
                open_requests: &[],
                held_commands: &[],
            },
            Frozen {
                file: "v1-deferred-clear.json",
                open_requests: &[],
                held_commands: &[],
            },
        ],
        launch_option: None,
        migrate: |_| {},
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
        frozen: &[
            Frozen {
                file: "v1.json",
                open_requests: &["process-1-1", "process-1-2", "process-1-3"],
                held_commands: &[],
            },
            Frozen {
                file: "v1-opening.json",
                open_requests: &[],
                held_commands: &["c-wait", "c-wait-model"],
            },
            Frozen {
                file: "v1-models.json",
                open_requests: &[],
                held_commands: &[],
            },
        ],
        launch_option: None,
        migrate: |_| {},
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
        frozen: &[
            Frozen {
                file: "v1.json",
                open_requests: &["r-approval", "r-question"],
                held_commands: &["c-held-prompt", "c-held-model"],
            },
            Frozen {
                file: "v1-ultracode.json",
                open_requests: &[],
                held_commands: &["c-deferred-opt", "c-deferred-prompt"],
            },
            Frozen {
                file: "v1-fast.json",
                open_requests: &[],
                held_commands: &["c-deferred-fast", "c-deferred-prompt"],
            },
        ],
        launch_option: None,
        migrate: |_| {},
    })
}

fn fake() -> String {
    let session_id = NativeSessionId::new("92f49b02-96ed-4b03-bedf-f4a0a01f89ec");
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
    let mut names = ["fake", "fake-launch", "fake-unknown"].map(|harness| {
        check_adapter(Entry {
            adapter: FakeAdapter::new(harness, session_id.clone()).unwrap(),
            launch: HeadlessLaunchRequest::new_session("/work"),
            opening: &[
                (Capability::Approvals, vec![approval.clone()]),
                (Capability::Questions, vec![question.clone()]),
            ],
            frozen: &[
                Frozen {
                    file: "v1.json",
                    open_requests: &["r-approval"],
                    held_commands: &["c-option", "c-prompt"],
                },
                Frozen {
                    file: "v1-offered.json",
                    open_requests: &[],
                    held_commands: &[],
                },
            ],
            launch_option: None,
            migrate: |_| {},
        })
    });
    std::mem::take(&mut names[0])
}

fn pi() -> String {
    let launch = HeadlessLaunchRequest::new_session("/work").with_state_dir("/state");
    let question = |id: &str| json!({"type": "extension_ui_request", "id": id, "method": "input", "title": "Name?"});
    check_adapter(Entry {
        adapter: PiAdapter::new(launch.session.clone()),
        launch,
        opening: &[(Capability::Questions, vec![question("d1"), question("d2")])],
        frozen: &[
            Frozen {
                file: "v1.json",
                open_requests: &["d-tool", "d-select", "d-confirm", "d-input", "d-editor"],
                held_commands: &["c-held-steer", "c-compact", "c-rename"],
            },
            Frozen {
                file: "v1-interrupting.json",
                open_requests: &[],
                held_commands: &["c-queued", "c-stop", "c-withdraw"],
            },
            Frozen {
                file: "v1-rewinding.json",
                open_requests: &[],
                held_commands: &["c-after"],
            },
            Frozen {
                file: "v1-failed-fork.json",
                open_requests: &[],
                held_commands: &["c-after"],
            },
            Frozen {
                file: "v1-fast.json",
                open_requests: &[],
                held_commands: &[],
            },
        ],
        launch_option: Some(("fast", ModelOptionValue::Switch(true), "--stead-fast")),
        migrate: |_| {},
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
    /// Every file in the adapter's directory of `state_blobs`.
    frozen: &'a [Frozen],
    /// A model option, its value, and the launch argument it produces when the adapter takes model
    /// options at launch.
    launch_option: Option<(&'static str, ModelOptionValue, &'static str)>,
    /// Rewrites the payload of a frozen state into what this build saves for it, where a
    /// backward-compatible change saves something in another form. It gets every state, so it
    /// leaves one that has the new form as it is.
    migrate: fn(&mut Value),
}

/// A committed state of an adapter, and what it has to hold once restored.
struct Frozen {
    file: &'static str,
    /// The ids of its open requests, oldest first.
    open_requests: &'static [&'static str],
    held_commands: &'static [&'static str],
}

/// Runs the shared checks, and returns the adapter's name.
fn check_adapter<A: Adapter>(entry: Entry<'_, A>) -> String {
    let name = name_of::<A>();
    check_access_levels(&name, &entry.adapter, &entry.launch);
    check_launch_settings(&name, &entry.adapter, &entry.launch, entry.launch_option);
    check_frozen_states::<A>(&name, entry.frozen, entry.migrate);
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

/// A Harness launched without the model, effort or model option it was asked for would use another,
/// so the adapter passes each on or refuses it.
fn check_launch_settings<A: Adapter>(
    name: &str,
    adapter: &A,
    launch: &HeadlessLaunchRequest,
    launch_option: Option<(&'static str, ModelOptionValue, &'static str)>,
) {
    let settings = adapter.launch_settings();
    let model = HeadlessLaunchRequest {
        model: Some("some-model".to_owned()),
        ..launch.clone()
    };
    let effort = HeadlessLaunchRequest {
        effort: Some("some-effort".to_owned()),
        ..launch.clone()
    };
    let (option_id, value, expected_arg) = launch_option.unwrap_or((
        "some-option",
        ModelOptionValue::Choice("some-value".to_owned()),
        "some-option=\"some-value\"",
    ));
    let option = HeadlessLaunchRequest {
        model_options: [(option_id.to_owned(), value)].into(),
        ..launch.clone()
    };
    for (request, value, takes) in [
        (model, "some-model", settings.model),
        (effort, "some-effort", settings.effort),
        (option, expected_arg, settings.model_options),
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

/// A Harness process can outlive the Steady that started it, so what an earlier build saved has
/// to restore without losing anything.
fn check_frozen_states<A: Adapter>(name: &str, frozen: &[Frozen], migrate: fn(&mut Value)) {
    let dir = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/state_blobs")
        .join(A::ID);
    let listed: BTreeSet<String> = frozen.iter().map(|state| state.file.to_owned()).collect();
    let committed: BTreeSet<String> = fs::read_dir(&dir)
        .unwrap_or_else(|err| panic!("{name} needs a frozen state in {}: {err}", dir.display()))
        .map(|file| file.unwrap().file_name().into_string().unwrap())
        .collect();
    assert_eq!(
        committed,
        listed,
        "{name}: the files in {} and the `frozen` of its entry differ",
        dir.display()
    );

    let mut versions = BTreeSet::new();
    for state in frozen {
        let file = format!("{}/{}", A::ID, state.file);
        let bytes = fs::read(dir.join(state.file)).unwrap();
        let blob = StateBlob::from_bytes(&bytes).unwrap_or_else(|err| panic!("{file}: {err}"));
        let version = format!("v{}", blob.state_version);
        assert!(
            state
                .file
                .strip_prefix(&version)
                .is_some_and(|rest| rest.starts_with(['.', '-'])),
            "{file} holds state version {}",
            blob.state_version
        );
        versions.insert(blob.state_version);

        let restored = A::restore_state(&blob).unwrap_or_else(|err| {
            panic!(
                "{name} can't restore {file}: {err}. See `Adapter::STATE_VERSION`. Delete the \
                 file only if this build is meant to drop states of that version"
            )
        });
        let open: Vec<String> = restored
            .open_requests()
            .into_iter()
            .map(|event| match event.kind {
                EventKind::ApprovalRequested { request_id, .. }
                | EventKind::QuestionAsked { request_id, .. } => request_id.to_string(),
                other => panic!("{file}: an open request is {other:?}"),
            })
            .collect();
        assert_eq!(open, state.open_requests, "{file}: open_requests");
        let held = restored.held_commands();
        let held: Vec<&str> = held.iter().map(CommandId::as_str).collect();
        assert_eq!(held, state.held_commands, "{file}: held_commands");

        // What restores as a default, such as a renamed field with `#[serde(default)]`, is lost
        // when the state is saved again.
        let mut expected = blob.payload.clone();
        migrate(&mut expected);
        let saved = restored.save_state().unwrap().payload;
        if let Some(path) = first_loss(&expected, &saved, "") {
            panic!(
                "{name} restores {file} without keeping {path}: read the old form, and if it is \
                 now saved another way, say so in the entry's `migrate`"
            );
        }
    }
    assert!(
        versions.contains(&A::STATE_VERSION),
        "{name}: add a frozen state of version {} to {}",
        A::STATE_VERSION,
        dir.display()
    );
}

/// The JSON pointer of the first value in `frozen` that `saved` lacks or has changed. A field
/// that only `saved` has is one that was added since.
fn first_loss(frozen: &Value, saved: &Value, at: &str) -> Option<String> {
    match (frozen, saved) {
        (Value::Object(frozen), Value::Object(saved)) => frozen.iter().find_map(|(key, value)| {
            let at = format!("{at}/{key}");
            match saved.get(key) {
                Some(saved) => first_loss(value, saved, &at),
                None => Some(at),
            }
        }),
        (Value::Array(frozen), Value::Array(saved)) if frozen.len() == saved.len() => {
            let mut pairs = frozen.iter().zip(saved).enumerate();
            pairs.find_map(|(index, (frozen, saved))| {
                first_loss(frozen, saved, &format!("{at}/{index}"))
            })
        }
        _ => (frozen != saved).then(|| at.to_owned()),
    }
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
