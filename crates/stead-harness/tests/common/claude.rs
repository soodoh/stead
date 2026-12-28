//! What the Claude adapter suites share: wire lines, trimmed from what `claude -p` 2.1.348
//! writes, and ways to feed an adapter and read what it puts out.
#![allow(dead_code)]

use serde_json::{Value, json};
use stead_harness::adapter::{Adapter, AdapterOutput, OutputStream, StateBlob};
use stead_harness::claude::ClaudeAdapter;
use stead_harness::command::CommandId;
use stead_harness::event::{BackgroundWorkReport, Event, EventKind, NativeSessionId};

pub const SESSION: &str = "92f49b02-96ed-4b03-bedf-f4a0a01f89ec";

pub fn adapter() -> ClaudeAdapter {
    ClaudeAdapter::new(NativeSessionId::new(SESSION))
}

/// Feeds each value to `adapter` as one stdout line.
pub fn feed(adapter: &mut ClaudeAdapter, lines: &[Value]) {
    for line in lines {
        adapter.feed_output(OutputStream::Stdout, format!("{line}\n").as_bytes());
    }
}

/// Drains the events, failing on any other output.
pub fn events(adapter: &mut ClaudeAdapter) -> Vec<Event> {
    let outputs = adapter.drain_outputs().into_iter();
    outputs
        .map(|output| match output {
            AdapterOutput::Event { event } => event,
            other => panic!("expected only events, got {other:?}"),
        })
        .collect()
}

/// Drains the single stdin write the adapter queued, as its command id and JSON line.
pub fn written(adapter: &mut ClaudeAdapter) -> (Option<CommandId>, Value) {
    let outputs = adapter.drain_outputs();
    let [AdapterOutput::WriteBytes(write)] = outputs.as_slice() else {
        panic!("expected one write, got {outputs:?}");
    };
    let line = write.bytes.strip_suffix(b"\n").expect("a complete line");
    assert!(!line.contains(&b'\n'), "one message per line");
    (
        write.command_id.clone(),
        serde_json::from_slice(line).unwrap(),
    )
}

pub fn initialize_response(request_id: &Value) -> Value {
    json!({"type": "control_response", "response": {
        "subtype": "success",
        "request_id": request_id,
        "response": {
            "commands": [],
            "models": [
                {"value": "default", "supportsAdaptiveThinking": true, "supportsEffort": true,
                    "supportsAutoMode": true},
                {"value": "small", "supportsAdaptiveThinking": false},
            ],
            "claude_code_version": "2.1.348",
            "current_permission_mode": "bypassPermissions",
        },
    }})
}

pub fn settings_response(request_id: &Value, applied: Value) -> Value {
    json!({"type": "control_response", "response": {
        "subtype": "success",
        "request_id": request_id,
        "response": {"effective": {}, "sources": [], "applied": applied},
    }})
}

/// Drains what a new adapter writes, as JSON lines: `initialize`, the settings Stead always
/// sets, the question what the session has cost so far, and the initial `get_settings`.
pub fn startup(adapter: &mut ClaudeAdapter) -> [Value; 4] {
    let outputs = adapter.drain_outputs().into_iter();
    let lines: Vec<Value> = outputs
        .map(|output| match output {
            AdapterOutput::WriteBytes(write) => {
                assert_eq!(write.command_id, None);
                serde_json::from_slice(&write.bytes).unwrap()
            }
            other => panic!("expected only writes, got {other:?}"),
        })
        .collect();
    lines.try_into().expect("four writes")
}

/// An adapter that finished its handshake and initial settings read, with nothing left to drain.
pub fn ready() -> ClaudeAdapter {
    let mut adapter = adapter();
    let [initialize, _, _, settings] = startup(&mut adapter);
    let applied = json!({
        "model": "claude-haiku-5-5",
        "effort": "high",
        "ultracode": false,
        "ultracodeRequested": false,
        "ultracodeAvailable": false,
    });
    feed(
        &mut adapter,
        &[
            initialize_response(&initialize["request_id"]),
            settings_response(&settings["request_id"], applied),
        ],
    );
    adapter.drain_outputs();
    adapter
}

pub fn init() -> Value {
    json!({"type": "system", "subtype": "init", "session_id": SESSION, "cwd": "/work",
        "claude_code_version": "2.1.348", "uuid": "00000000-0000-4000-8000-000000000001"})
}

pub fn replay(uuid: &str, content: Value) -> Value {
    json!({"type": "user", "message": {"role": "user", "content": content}, "uuid": uuid,
        "session_id": SESSION, "parent_tool_use_id": null, "isReplay": true})
}

pub fn assistant(message_id: &str, uuid: &str, block: Value) -> Value {
    json!({"type": "assistant", "message": {"id": message_id, "role": "assistant",
        "content": [block]}, "parent_tool_use_id": null, "session_id": SESSION, "uuid": uuid})
}

pub fn tool_result(uuid: &str, call_id: &str, content: Value, is_error: bool) -> Value {
    json!({"type": "user", "message": {"role": "user", "content": [
        {"type": "tool_result", "tool_use_id": call_id, "content": content, "is_error": is_error},
    ]}, "parent_tool_use_id": null, "session_id": SESSION, "uuid": uuid})
}

pub fn success() -> Value {
    json!({"type": "result", "subtype": "success", "is_error": false, "result": "done",
        "terminal_reason": "completed", "total_cost_usd": 0.0035318, "session_id": SESSION})
}

/// The report that nothing runs in the background, as every new process starts.
pub fn no_background_work() -> Event {
    let entries = Vec::new();
    Event::new(EventKind::BackgroundWorkChanged {
        report: BackgroundWorkReport::Reported { entries },
    })
}

pub fn unrecognized(wire_type: &str, raw: Value) -> Event {
    Event::new(EventKind::Unrecognized {
        wire_type: Some(wire_type.to_owned()),
        raw,
    })
}

/// Round-trips the adapter through the bytes Steady stores.
pub fn restart(adapter: &ClaudeAdapter) -> ClaudeAdapter {
    let bytes = adapter.save_state().unwrap().to_bytes().unwrap();
    ClaudeAdapter::restore_state(&StateBlob::from_bytes(&bytes).unwrap()).unwrap()
}
