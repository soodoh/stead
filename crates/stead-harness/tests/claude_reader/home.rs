//! A made-up Claude home, with records shaped like the ones Claude Code 2.1.348 writes.

use std::fs::{self, File, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use serde_json::{Value, json};
use stead_harness::claude::ClaudeReader;
use stead_harness::event::{Anchor, EventKind, NativeSessionId};
use stead_harness::reader::{SessionEvent, SessionReader};
use tempfile::TempDir;

pub const SESSION: &str = "11111111-1111-4111-8111-111111111111";

pub struct Home {
    dir: TempDir,
}

impl Home {
    pub fn new() -> Self {
        Self {
            dir: tempfile::tempdir().unwrap(),
        }
    }

    pub fn path(&self) -> &Path {
        self.dir.path()
    }

    pub fn reader(&self) -> ClaudeReader {
        ClaudeReader::new(self.path())
    }

    pub fn project(&self) -> PathBuf {
        self.path().join("projects/-work")
    }

    pub fn transcript(&self, session: &str) -> PathBuf {
        self.project().join(format!("{session}.jsonl"))
    }

    /// Writes `records` as `session`'s transcript, last changed an hour ago.
    pub fn session(&self, session: &str, records: &[Value]) {
        write_records(&self.transcript(session), records);
    }

    /// Writes a Subagent's transcript and its metadata, or none for `null`. `run` is its
    /// Workflow run, if any.
    pub fn subagent(&self, run: Option<&str>, agent: &str, meta: &Value, records: &[Value]) {
        let mut dir = self.project().join(SESSION).join("subagents");
        if let Some(run) = run {
            dir = dir.join("workflows").join(run);
        }
        write_records(&dir.join(format!("agent-{agent}.jsonl")), records);
        if meta.is_null() {
            return;
        }
        let meta_path = dir.join(format!("agent-{agent}.meta.json"));
        fs::write(&meta_path, meta.to_string()).unwrap();
        age(&meta_path);
    }

    pub fn append(&self, path: &Path, text: &str) {
        let mut file = OpenOptions::new().append(true).open(path).unwrap();
        file.write_all(text.as_bytes()).unwrap();
    }

    pub fn read(&self, after: Option<&str>) -> Vec<SessionEvent> {
        self.read_of(SESSION, after)
    }

    pub fn read_of(&self, session: &str, after: Option<&str>) -> Vec<SessionEvent> {
        let after = after.map(Anchor::claude_uuid);
        self.reader()
            .read(&NativeSessionId::new(session), after.as_ref())
            .unwrap()
    }
}

/// The session id that Migration lists the Subagent `agent` under.
pub fn agent_session(agent: &str) -> String {
    format!("{SESSION}/agent-{agent}")
}

/// The directory of every recorded version, each with its pinned home and events.
pub fn recorded() -> Vec<PathBuf> {
    let fixtures = Path::new(env!("CARGO_MANIFEST_DIR")).join("fixtures/claude-sessions");
    let versions: Vec<PathBuf> = fs::read_dir(fixtures)
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .collect();
    assert!(!versions.is_empty(), "no recorded Claude session");
    versions
}

/// Gives `record` the parent that Claude Code gives each record: the one it follows, or none.
pub fn after(parent: Option<&str>, mut record: Value) -> Value {
    record["parentUuid"] = json!(parent);
    record
}

pub fn write_records(path: &Path, records: &[Value]) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    let lines: String = records.iter().map(|record| format!("{record}\n")).collect();
    fs::write(path, lines).unwrap();
    age(path);
}

/// Makes the file look untouched for an hour, so that it doesn't count as being written.
pub fn age(path: &Path) {
    let file = File::options().write(true).open(path).unwrap();
    file.set_modified(SystemTime::now() - Duration::from_secs(3600))
        .unwrap();
}

/// The instant `second` seconds into the made-up conversation.
pub fn at(second: u32) -> String {
    format!("2026-12-01T10:{:02}:{:02}.000Z", second / 60, second % 60)
}

/// Its Unix time in milliseconds.
pub fn millis(second: u32) -> i64 {
    // 2026-12-01T10:00:00Z, from GNU `date -d 2026-12-01T10:00:00Z +%s`.
    1_796_119_200_000 + i64::from(second) * 1000
}

fn record(kind: &str, uuid: &str, second: u32) -> Value {
    json!({
        "type": kind,
        "uuid": uuid,
        "timestamp": at(second),
        "sessionId": SESSION,
        "cwd": "/work",
        "isSidechain": false,
        "version": "2.1.348",
    })
}

/// Gives `record` the version of Claude Code that wrote it.
pub fn written_by(version: &str, mut record: Value) -> Value {
    record["version"] = json!(version);
    record
}

/// Marks `record` as a prompt that came over the SDK.
pub fn over_sdk(mut record: Value) -> Value {
    record["promptSource"] = json!("sdk");
    record
}

pub fn prompt(uuid: &str, second: u32, text: &str) -> Value {
    let mut record = record("user", uuid, second);
    record["message"] = json!({"role": "user", "content": text});
    record
}

pub fn assistant(uuid: &str, second: u32, message: &str, stop: &str, block: Value) -> Value {
    let mut record = record("assistant", uuid, second);
    record["message"] = json!({
        "id": message,
        "role": "assistant",
        "model": "claude-haiku-5-5",
        "content": [block],
        "stop_reason": stop,
    });
    record
}

pub fn text(uuid: &str, second: u32, message: &str, text: &str) -> Value {
    let block = json!({"type": "text", "text": text});
    assistant(uuid, second, message, "end_turn", block)
}

pub fn tool_use(uuid: &str, second: u32, call: &str, name: &str, input: Value) -> Value {
    let block = json!({"type": "tool_use", "id": call, "name": name, "input": input});
    assistant(uuid, second, &format!("msg_{call}"), "tool_use", block)
}

pub fn tool_result(uuid: &str, second: u32, call: &str, output: &str) -> Value {
    let mut record = record("user", uuid, second);
    record["message"] = json!({
        "role": "user",
        "content": [{"type": "tool_result", "tool_use_id": call, "content": output}],
    });
    record
}

/// The output of a command Claude Code ran itself, such as `/context`.
pub fn command_output(uuid: &str, second: u32, output: &str) -> Value {
    let mut record = record("system", uuid, second);
    record["subtype"] = json!("local_command");
    record["content"] = json!(format!(
        "<local-command-stdout>{output}</local-command-stdout>"
    ));
    record
}

/// A message sent while Claude was working, which was sent with the uuid `sent`.
pub fn queued(uuid: &str, sent: &str, second: u32, text: &str) -> Value {
    let mut record = record("attachment", uuid, second);
    record["attachment"] = json!({
        "type": "queued_command",
        "commandMode": "prompt",
        "source_uuid": sent,
        "prompt": text,
    });
    record
}

/// What Claude Code tells Claude itself.
pub fn meta(uuid: &str, second: u32, text: &str) -> Value {
    let mut record = prompt(uuid, second, text);
    record["isMeta"] = json!(true);
    record
}

/// The result of a call that started the Subagent `agent`, which it names.
pub fn agent_result(uuid: &str, second: u32, call: &str, agent: &str) -> Value {
    let mut record = tool_result(uuid, second, call, "Done");
    record["toolUseResult"] = json!({"status": "completed", "agentId": agent});
    record
}

/// The result of a call that started the Subagent `agent` in the background.
pub fn launched(uuid: &str, second: u32, call: &str, agent: &str) -> Value {
    let mut record = tool_result(uuid, second, call, "Launched");
    record["toolUseResult"] =
        json!({"status": "async_launched", "isAsync": true, "agentId": agent});
    record
}

/// The result of a call that failed with `output`. Claude Code stores what it has of the error
/// beside it.
pub fn failed_result(uuid: &str, second: u32, call: &str, output: &str) -> Value {
    let mut record = tool_result(uuid, second, call, output);
    record["message"]["content"][0]["is_error"] = json!(true);
    record["toolUseResult"] = json!(format!("Error: {output}"));
    record
}

/// What Claude Code gives as the result of a call that was refused.
pub const REJECTED: &str = "The user doesn't want to proceed with this tool use. The tool use was rejected (eg. if it was a file edit, the new_string was NOT written to the file). STOP what you are doing and wait for the user to tell you how to proceed.";

/// The result of a call that was running when the user interrupted the Turn.
pub fn interrupted_result(uuid: &str, second: u32, call: &str) -> Value {
    let output = format!(
        "{REJECTED} Correction to the text above: this call was stopped while running, not refused before it ran."
    );
    let mut record = failed_result(uuid, second, call, &output);
    record["toolUseResult"] = json!("User rejected tool use");
    record
}

/// Marks `record` as one that holds only notifications.
pub fn notifying(mut record: Value) -> Value {
    record["origin"] = json!({"kind": "task-notification"});
    record["promptSource"] = json!("system");
    record
}

/// Notifications that came while Claude was working.
pub fn queued_notification(uuid: &str, second: u32, text: &str) -> Value {
    let mut record = queued(uuid, "", second, text);
    record["attachment"]["commandMode"] = json!("task-notification");
    record["attachment"]["origin"] = json!({"kind": "task-notification"});
    record
}

/// The summary that a compacted conversation goes on from.
pub fn summary(uuid: &str, second: u32, text: &str) -> Value {
    let mut record = prompt(uuid, second, text);
    record["isCompactSummary"] = json!(true);
    record
}

/// Marks `record` as one of a Subagent's.
pub fn subagent_record(agent: &str, mut record: Value) -> Value {
    record["isSidechain"] = json!(true);
    record["agentId"] = json!(agent);
    record
}

/// A short name of each event, with its scope and anchor, such as `tool_call_started toolu_1 @u2`.
pub fn outline(events: &[SessionEvent]) -> Vec<String> {
    events
        .iter()
        .filter_map(|SessionEvent { event, .. }| {
            let detail = match &event.kind {
                EventKind::TurnStarted { .. } => "turn_started".to_owned(),
                EventKind::TurnFinished { outcome } => {
                    let outcome = serde_json::to_value(outcome).unwrap();
                    format!("turn_finished {}", outcome["type"].as_str().unwrap())
                }
                EventKind::UserMessage { content, .. } => {
                    let content = serde_json::to_value(content).unwrap();
                    format!("user {}", content[0]["text"].as_str().unwrap_or("?"))
                }
                EventKind::AssistantTextDelta { delta, .. } => format!("text {delta}"),
                EventKind::ReasoningDelta { delta, .. } => format!("reasoning {delta}"),
                EventKind::AssistantMessageStarted { .. }
                | EventKind::AssistantMessageFinished { .. }
                | EventKind::ReasoningStarted { .. }
                | EventKind::ReasoningFinished { .. } => return None,
                EventKind::ToolCallStarted { call_id, .. } => format!("call {call_id}"),
                EventKind::ToolOutputDelta { delta, .. } => format!("output {delta}"),
                EventKind::ToolCallFinished {
                    call_id, status, ..
                } => format!("done {call_id} {status:?}"),
                EventKind::SubagentStarted { subagent, .. } => format!("spawned {subagent}"),
                EventKind::SubagentFinished {
                    subagent, outcome, ..
                } => {
                    let outcome = serde_json::to_value(outcome).unwrap();
                    format!("ended {subagent} {}", outcome["type"].as_str().unwrap())
                }
                other => format!("{other:?}"),
            };
            let scope = event
                .scope
                .as_ref()
                .map(|scope| format!("[{scope}] "))
                .unwrap_or_default();
            let anchor = event.anchor.as_ref().map_or("-", |anchor| &anchor.value);
            Some(format!("{scope}{detail} @{anchor}"))
        })
        .collect()
}
