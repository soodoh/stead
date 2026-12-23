//! Turns transcript records into the Harness events an adapter would emit.

use std::collections::{BTreeMap, BTreeSet};

use serde::Deserialize;
use serde_json::Value;

use crate::claude::{BlockKind, tools, wire};
use crate::command::ContentBlock;
use crate::event::{
    Anchor, Event, EventKind, SubagentOutcome, SubagentScope, ToolCallId, ToolCallStatus,
    TurnOutcome,
};
use crate::reader::SessionEvent;
use crate::time::Timestamp;

use super::store::Agent;
use super::transcript::{self, Record};

/// How Claude Code's own records that make Claude go on with a reply begin. The reply before one
/// didn't end the Turn.
const CONTINUATIONS: &[&str] = &[
    "Stop hook feedback",
    "Output token limit hit",
    "Your response was cut off",
    "Your response above was cut off mid-stream",
    "[Your previous response",
];

/// A record with where it comes from.
pub(super) struct Source<'a> {
    pub(super) record: Record,
    scope: Option<SubagentScope>,
    /// The Subagent whose transcript holds it, when it is not the session's own.
    agent: Option<&'a Agent>,
}

impl<'a> Source<'a> {
    /// A record of the session that was asked for, whose events carry `scope`.
    pub(super) fn main(record: Record, scope: Option<SubagentScope>) -> Self {
        Self {
            record,
            scope,
            agent: None,
        }
    }

    pub(super) fn subagent(record: Record, agent: &'a Agent) -> Self {
        Self {
            record,
            scope: Some(agent.scope()),
            agent: Some(agent),
        }
    }
}

/// Returns the events of the records from `start` on. Earlier records still say which calls,
/// Subagents and Turn are open. A Subagent's own session has no Turns, so `has_turns` is false
/// for it.
pub(super) fn map(sources: Vec<Source<'_>>, start: usize, has_turns: bool) -> Vec<SessionEvent> {
    let mut mapper = Mapper {
        has_turns,
        start,
        ..Mapper::default()
    };
    for (position, source) in sources.iter().enumerate() {
        mapper.map(At::new(position, &source.record), source);
    }
    // The last reply ends its Turn, unless Claude may still be writing it.
    if let Some(reply) = mapper.reply.take()
        && reply.complete
    {
        mapper.finish_turn(&reply.at, TurnOutcome::Completed);
    }
    // A Turn's end is only known later, and belongs with the record it is anchored to. The sort
    // is stable, so each record's events keep their order.
    mapper.events.sort_by_key(|(position, _)| *position);
    mapper.events.into_iter().map(|(_, event)| event).collect()
}

/// The record that events are anchored to.
#[derive(Clone)]
struct At {
    position: usize,
    uuid: String,
    timestamp: Option<Timestamp>,
}

impl At {
    fn new(position: usize, record: &Record) -> Self {
        Self {
            position,
            uuid: record.anchor().to_owned(),
            timestamp: record.timestamp,
        }
    }
}

/// A reply that asks for no tool, which ends the Turn once nothing more of it follows.
struct Reply {
    message_id: String,
    at: At,
    /// Whether more than its reasoning is there. Claude writes a message a block at a time.
    complete: bool,
}

struct Turn {
    prompt_id: Option<String>,
}

#[derive(Default)]
struct Mapper {
    has_turns: bool,
    start: usize,
    /// Each with the position of the record it is anchored to.
    events: Vec<(usize, SessionEvent)>,
    turn: Option<Turn>,
    reply: Option<Reply>,
    /// Tool calls without a result yet, with the scope that made each.
    open_calls: Vec<(Option<SubagentScope>, ToolCallId)>,
    /// Subagents that started and haven't finished.
    running: BTreeSet<SubagentScope>,
    /// The Workflow run that each call started.
    runs: BTreeMap<ToolCallId, String>,
    /// The Subagents of each run that were reported.
    run_agents: BTreeMap<String, Vec<SubagentScope>>,
}

impl Mapper {
    fn emit(&mut self, at: &At, scope: Option<&SubagentScope>, kind: EventKind) {
        if at.position < self.start {
            return;
        }
        let event = SessionEvent {
            timestamp: at.timestamp,
            event: Event {
                scope: scope.cloned(),
                anchor: Some(Anchor::claude_uuid(at.uuid.as_str())),
                kind,
            },
        };
        self.events.push((at.position, event));
    }

    fn map(&mut self, at: At, source: &Source<'_>) {
        let value = &source.record.value;
        // Old versions wrote Subagents' records into the session's transcript, with nothing to
        // tell their scopes by.
        if self.has_turns && source.agent.is_none() && value["isSidechain"] == true {
            return;
        }
        let scope = source.scope.as_ref();
        if let Some(agent) = source.agent {
            self.announce(&at, agent);
        }
        // Only the session that was asked for has Turns.
        let in_turns = self.has_turns && source.agent.is_none();
        match value["type"].as_str() {
            Some("user") => self.user(&at, scope, in_turns, value),
            Some("assistant") => self.assistant(&at, scope, in_turns, value),
            Some("attachment") if transcript::holds_items(value) => {
                self.queued(&at, scope, in_turns, value);
            }
            Some("system") if in_turns && transcript::holds_items(value) => {
                let content = value["content"].as_str().unwrap_or_default();
                if is_command_output(content) {
                    self.command_output(&at, content);
                } else {
                    self.prompt(&at, None, &Value::String(content.to_owned()));
                }
            }
            Some("attachment" | "system" | "progress") => {}
            wire_type => {
                let kind = EventKind::Unrecognized {
                    wire_type: wire_type.map(str::to_owned),
                    raw: value.clone(),
                };
                self.emit(&at, scope, kind);
            }
        }
    }

    /// Reports a Workflow's agent at its first record. Other Subagents are reported at the call
    /// that started them.
    fn announce(&mut self, at: &At, agent: &Agent) {
        let Some(run) = &agent.run else {
            return;
        };
        let subagent = agent.scope();
        let agents = self.run_agents.entry(run.clone()).or_default();
        if agents.contains(&subagent) {
            return;
        }
        agents.push(subagent.clone());
        self.running.insert(subagent.clone());
        let call_id = self
            .runs
            .iter()
            .find_map(|(call, of)| (of == run).then(|| call.clone()));
        let started = EventKind::SubagentStarted {
            subagent,
            call_id,
            description: agent.meta.description.clone().unwrap_or_default(),
            agent_type: agent.meta.agent_type.clone(),
            prompt: None,
        };
        self.emit(at, None, started);
    }

    fn start_turn(&mut self, at: &At, prompt_id: Option<String>) {
        if self.turn.is_none() {
            self.turn = Some(Turn { prompt_id });
            self.emit(at, None, EventKind::TurnStarted);
        }
    }

    fn finish_turn(&mut self, at: &At, outcome: TurnOutcome) {
        if self.turn.take().is_some() {
            self.emit(at, None, EventKind::TurnFinished { outcome });
        }
    }

    /// Ends the Turn of a finished reply, before something that follows it.
    fn settle(&mut self, at: &At) {
        if let Some(reply) = self.reply.take() {
            // A reply that held only reasoning so far wasn't reported as an end yet.
            let end = if reply.complete { &reply.at } else { at };
            self.finish_turn(end, TurnOutcome::Completed);
        }
    }

    /// Fails the session's own open calls, which get no result once its Turn is cut off.
    fn fail_open_calls(&mut self, at: &At) {
        let calls: Vec<ToolCallId> = self
            .open_calls
            .iter()
            .filter(|(scope, _)| scope.is_none())
            .map(|(_, call)| call.clone())
            .collect();
        for call in calls {
            self.finish_call(at, None, call.clone(), ToolCallStatus::Failed, None);
            self.finish_subagent(at, None, call_scope(&call), SubagentOutcome::Stopped, None);
        }
    }

    fn cut_off(&mut self, at: &At, outcome: TurnOutcome) {
        self.reply = None;
        if self.turn.is_some() {
            self.fail_open_calls(at);
            self.finish_turn(at, outcome);
        }
    }

    fn user(&mut self, at: &At, scope: Option<&SubagentScope>, in_turns: bool, value: &Value) {
        let content = &value["message"]["content"];
        if transcript::holds_tool_result(value) {
            return self.tool_results(at, scope, content, &value["toolUseResult"]);
        }
        let text = text_of(content);
        if transcript::is_added_by_claude(value) {
            if in_turns && CONTINUATIONS.iter().any(|start| text.starts_with(start)) {
                self.reply = None;
            }
            return;
        }
        let origin = value["origin"]["kind"].as_str();
        if origin == Some("task-notification") || text.starts_with("<task-notification>") {
            if in_turns {
                self.settle(at);
            }
            return self.notification(at, scope, &text);
        }
        // A Subagent's messages are its task, which `subagent_started` carries, and messages
        // from other agents are not the user's.
        if !in_turns || origin.is_some_and(|origin| origin != "human") {
            return;
        }
        if text.starts_with("[Request interrupted by user") {
            return self.cut_off(at, TurnOutcome::Interrupted);
        }
        if is_command_output(&text) {
            return self.command_output(at, &text);
        }
        let prompt_id = value["promptId"].as_str().map(str::to_owned);
        self.prompt(at, prompt_id, content);
    }

    /// What the user sent, which starts a Turn unless it is part of the running one.
    fn prompt(&mut self, at: &At, prompt_id: Option<String>, content: &Value) {
        self.settle(at);
        let same_prompt = self
            .turn
            .as_ref()
            .is_some_and(|turn| prompt_id.is_some() && turn.prompt_id == prompt_id);
        if !same_prompt {
            let error = "Claude's session has no end for this Turn".to_owned();
            self.cut_off(at, TurnOutcome::Failed { error });
        }
        self.start_turn(at, prompt_id);
        let content = match typed_command(&text_of(content)) {
            Some(typed) => vec![ContentBlock::text(typed)],
            None => wire::echoed_content(content.clone()),
        };
        self.user_message(at, content);
    }

    fn user_message(&mut self, at: &At, content: Vec<ContentBlock>) {
        let message = EventKind::UserMessage {
            command_id: None,
            content,
        };
        self.emit(at, None, message);
    }

    /// A message or notification that arrived while Claude was working.
    fn queued(&mut self, at: &At, scope: Option<&SubagentScope>, in_turns: bool, value: &Value) {
        let attachment = &value["attachment"];
        let prompt = &attachment["prompt"];
        if attachment["commandMode"] == "task-notification" {
            return self.notification(at, scope, &text_of(prompt));
        }
        if !in_turns || !transcript::is_queued_prompt(value) {
            return;
        }
        self.settle(at);
        self.start_turn(at, None);
        self.user_message(at, wire::echoed_content(prompt.clone()));
    }

    /// What a command that Claude Code runs itself printed, which ends its Turn.
    fn command_output(&mut self, at: &At, output: &str) {
        if self.turn.is_none() {
            return;
        }
        let text = [
            "local-command-stdout",
            "local-command-stderr",
            "bash-stdout",
            "bash-stderr",
        ]
        .iter()
        .filter_map(|tag| tagged(output, tag))
        .filter(|text| !text.is_empty())
        .collect::<Vec<_>>()
        .join("\n");
        if !text.is_empty() {
            self.block(at, None, at.uuid.clone(), BlockKind::Text, text);
        }
        self.reply = None;
        self.finish_turn(at, TurnOutcome::Completed);
    }

    fn assistant(&mut self, at: &At, scope: Option<&SubagentScope>, in_turns: bool, value: &Value) {
        if transcript::is_placeholder_reply(value) {
            return;
        }
        let message = &value["message"];
        let message_id = message["id"].as_str().unwrap_or_default();
        if in_turns {
            if self
                .reply
                .as_ref()
                .is_some_and(|reply| reply.message_id != message_id)
            {
                self.settle(at);
            }
            self.start_turn(at, None);
        }
        let blocks = message["content"].as_array().map_or(&[][..], Vec::as_slice);
        let mut answered = false;
        for (index, raw) in blocks.iter().enumerate() {
            let id = match index {
                0 => at.uuid.clone(),
                _ => format!("{}:{index}", at.uuid),
            };
            match wire::AssistantBlock::deserialize(raw) {
                Ok(wire::AssistantBlock::Text { text }) => {
                    answered = true;
                    self.block(at, scope, id, BlockKind::Text, text);
                }
                Ok(wire::AssistantBlock::Thinking { thinking }) => {
                    self.block(at, scope, id, BlockKind::Thinking, thinking);
                }
                Ok(wire::AssistantBlock::ToolUse { id, name, input }) => {
                    self.start_call(at, scope, ToolCallId::new(id), name, input);
                }
                Ok(wire::AssistantBlock::RedactedThinking) => {}
                Err(_) => self.unrecognized_block(at, scope, "assistant", raw),
            }
        }
        if !in_turns {
            return;
        }
        if value["isApiErrorMessage"] == true {
            let error = text_of(&message["content"]);
            return self.cut_off(at, TurnOutcome::Failed { error });
        }
        let ends = matches!(
            message["stop_reason"].as_str(),
            Some("end_turn" | "stop_sequence" | "max_tokens" | "refusal")
        );
        self.reply = ends.then(|| Reply {
            message_id: message_id.to_owned(),
            at: at.clone(),
            complete: answered,
        });
    }

    /// Reports a content block of a `message_type` message that the reader doesn't know.
    fn unrecognized_block(
        &mut self,
        at: &At,
        scope: Option<&SubagentScope>,
        message_type: &str,
        raw: &Value,
    ) {
        let block = wire::wire_type(raw).unwrap_or_default();
        let kind = EventKind::Unrecognized {
            wire_type: Some(format!("{message_type}/{block}")),
            raw: raw.clone(),
        };
        self.emit(at, scope, kind);
    }

    /// A whole block of text or reasoning.
    fn block(
        &mut self,
        at: &At,
        scope: Option<&SubagentScope>,
        id: String,
        kind: BlockKind,
        delta: String,
    ) {
        if delta.is_empty() {
            return;
        }
        self.emit(at, scope, kind.started(&id));
        self.emit(at, scope, kind.delta(&id, delta));
        self.emit(at, scope, kind.finished(&id));
    }

    fn start_call(
        &mut self,
        at: &At,
        scope: Option<&SubagentScope>,
        call_id: ToolCallId,
        tool_name: String,
        input: Value,
    ) {
        self.open_calls.push((scope.cloned(), call_id.clone()));
        let input_text = |name: &str| input[name].as_str().map(str::to_owned);
        let subagent =
            matches!(tool_name.as_str(), "Agent" | "Task").then(|| EventKind::SubagentStarted {
                subagent: call_scope(&call_id),
                call_id: Some(call_id.clone()),
                description: input_text("description").unwrap_or_default(),
                agent_type: input_text("subagent_type"),
                prompt: input_text("prompt"),
            });
        let started = EventKind::ToolCallStarted {
            tool_kind: tools::kind(&tool_name),
            title: tools::title(&tool_name, &input),
            call_id: call_id.clone(),
            tool_name,
            input,
        };
        self.emit(at, scope, started);
        if let Some(subagent) = subagent {
            self.running.insert(call_scope(&call_id));
            self.emit(at, scope, subagent);
        }
    }

    fn tool_results(
        &mut self,
        at: &At,
        scope: Option<&SubagentScope>,
        content: &Value,
        outcome: &Value,
    ) {
        let blocks = content.as_array().map_or(&[][..], Vec::as_slice);
        for raw in blocks {
            let (tool_use_id, content, is_error) = match wire::UserBlock::deserialize(raw) {
                Ok(wire::UserBlock::ToolResult {
                    tool_use_id,
                    content,
                    is_error,
                }) => (tool_use_id, content, is_error),
                Ok(wire::UserBlock::Document | wire::UserBlock::Image | wire::UserBlock::Text) => {
                    continue;
                }
                Err(_) => {
                    self.unrecognized_block(at, scope, "user", raw);
                    continue;
                }
            };
            let call_id = ToolCallId::new(tool_use_id);
            let status = if is_error {
                ToolCallStatus::Failed
            } else {
                ToolCallStatus::Completed
            };
            let output = content.as_ref().map(tools::output_text).unwrap_or_default();
            self.finish_call(at, scope, call_id.clone(), status, content);
            if let Some(run) = outcome["runId"].as_str() {
                self.runs.insert(call_id, run.to_owned());
                continue;
            }
            // A Subagent in the background reports later, with a notification.
            let in_background = matches!(
                outcome["status"].as_str(),
                Some("async_launched" | "remote_launched" | "teammate_spawned")
            );
            if !in_background {
                let how = match is_error {
                    true => SubagentOutcome::Failed {
                        error: output.clone(),
                    },
                    false => SubagentOutcome::Completed,
                };
                let result = Some(output).filter(|output| !output.is_empty());
                self.finish_subagent(at, scope, call_scope(&call_id), how, result);
            }
        }
    }

    fn finish_call(
        &mut self,
        at: &At,
        scope: Option<&SubagentScope>,
        call_id: ToolCallId,
        status: ToolCallStatus,
        result: Option<Value>,
    ) {
        self.open_calls.retain(|(_, open)| *open != call_id);
        let delta = result.as_ref().map(tools::output_text).unwrap_or_default();
        if !delta.is_empty() {
            let call_id = call_id.clone();
            self.emit(at, scope, EventKind::ToolOutputDelta { call_id, delta });
        }
        let finished = EventKind::ToolCallFinished {
            call_id,
            status,
            result,
        };
        self.emit(at, scope, finished);
    }

    /// Reports the end of `subagent`, if it is running.
    fn finish_subagent(
        &mut self,
        at: &At,
        scope: Option<&SubagentScope>,
        subagent: SubagentScope,
        outcome: SubagentOutcome,
        result: Option<String>,
    ) {
        if self.running.remove(&subagent) {
            let finished = EventKind::SubagentFinished {
                subagent,
                outcome,
                result,
            };
            self.emit(at, scope, finished);
        }
    }

    /// Claude's note that something in the background ended.
    fn notification(&mut self, at: &At, scope: Option<&SubagentScope>, text: &str) {
        let Some(call) = tagged(text, "tool-use-id").map(ToolCallId::new) else {
            return;
        };
        let outcome = match tagged(text, "status") {
            Some("completed") => SubagentOutcome::Completed,
            Some("failed") => SubagentOutcome::Failed {
                error: tagged(text, "summary").unwrap_or_default().to_owned(),
            },
            _ => SubagentOutcome::Stopped,
        };
        let result = tagged(text, "result")
            .filter(|result| !result.is_empty())
            .map(str::to_owned);
        let mut ended = vec![call_scope(&call)];
        if let Some(run) = self.runs.get(&call) {
            ended.extend(self.run_agents.get(run).into_iter().flatten().cloned());
        }
        for subagent in ended {
            self.finish_subagent(at, scope, subagent, outcome.clone(), result.clone());
        }
    }
}

/// Whether the text is what a command or a `!` line printed.
fn is_command_output(text: &str) -> bool {
    ["<local-command-std", "<bash-std"]
        .iter()
        .any(|tag| text.starts_with(tag))
}

/// The scope of the Subagent that a call starts.
fn call_scope(call: &ToolCallId) -> SubagentScope {
    SubagentScope::new(call.as_str())
}

/// The text of a message's content, which is a string or an array of blocks.
fn text_of(content: &Value) -> String {
    tools::output_text(content)
}

/// What is between `<tag>` and its last `</tag>`.
fn tagged<'a>(text: &'a str, tag: &str) -> Option<&'a str> {
    let (_, rest) = text.split_once(&format!("<{tag}>"))?;
    let (inner, _) = rest.rsplit_once(&format!("</{tag}>"))?;
    Some(inner.trim())
}

/// What the user typed for a slash command or a `!` line, which Claude records with tags.
fn typed_command(text: &str) -> Option<String> {
    if text.starts_with("<bash-input>") {
        return Some(format!("!{}", tagged(text, "bash-input")?));
    }
    if !text.starts_with("<command-name>") && !text.starts_with("<command-message>") {
        return None;
    }
    let name = tagged(text, "command-name")?;
    let arguments = tagged(text, "command-args").unwrap_or_default();
    Some(format!("{name} {arguments}").trim_end().to_owned())
}
