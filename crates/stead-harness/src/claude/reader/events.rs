//! Turns transcript records into the Harness events an adapter would emit.

use std::collections::{BTreeMap, BTreeSet};

use serde::Deserialize;
use serde_json::Value;

use crate::blocks::BlockKind;
use crate::claude::{tools, wire};
use crate::command::ContentBlock;
use crate::event::{
    Anchor, Event, EventKind, SubagentOutcome, SubagentScope, ToolCallId, ToolCallStatus,
    TurnOutcome,
};
use crate::reader::SessionEvent;
use crate::time::Timestamp;
use crate::tool_output::output_text;

use super::notification::{Format, Note, Notification, Stopped};
use super::store::Agent;
use super::transcript::{self, Record};

/// How Claude Code's own records that make Claude go on begin. The reply or the command's output
/// before one didn't end the Turn.
const CONTINUATIONS: &[&str] = &[
    "Stop hook feedback",
    "Output token limit hit",
    "Your response was cut off",
    "Your response above was cut off mid-stream",
    "Your response above was stopped by a safety classifier",
    "[Your previous response",
    // `/goal` prints that the goal is set, and then Claude works towards it.
    "A session-scoped Stop hook is now active",
];

/// How the lines begin that the user typed for something other than the conversation, and what they
/// printed: a `!` line, a `#` line for Claude's memory, and an `&` line for a remote session. The
/// adapter never sees any.
const ASIDES: &[&str] = &[
    "<bash-input>",
    "<bash-std",
    "<user-memory-input>",
    "<background-task-input>",
    "<background-task-output>",
];

/// The origin of a message that is a notification.
const NOTIFICATION: &str = "task-notification";

/// The origin of a message that is the user's.
const HUMAN: &str = "human";

/// What Claude Code writes when there is nothing to say, as after a `#` line.
const NO_CONTENT: &str = "(no content)";

/// A record of the conversation that is read, or the one that shows a Subagent of it started.
pub(super) struct Source<'a> {
    pub(super) record: Record,
    /// Whether a rewind took the record back.
    pub(super) rewound: bool,
    /// The Subagent whose first record this is, when no tool call started it.
    pub(super) starts: Option<&'a Agent>,
}

/// Returns the events of the records from `start` on. Earlier records still say which calls,
/// Subagents and Turn are open.
///
/// `scope` is the scope of a Subagent's conversation, which has no Turns, or `None` for the
/// session's own. `calls` are the tool calls that are known to have started a Subagent.
pub(super) fn map(
    sources: &[Source<'_>],
    start: usize,
    scope: Option<SubagentScope>,
    calls: &BTreeSet<&str>,
) -> Vec<SessionEvent> {
    let mut mapper = Mapper {
        scope,
        calls,
        start,
        events: Vec::new(),
        turn: None,
        reply: None,
        open_calls: Vec::new(),
        running: BTreeMap::new(),
        launched: BTreeMap::new(),
        runs: BTreeMap::new(),
        run_agents: BTreeMap::new(),
    };
    for (position, source) in sources.iter().enumerate() {
        if !source.rewound {
            mapper.map(At::new(position, &source.record), source);
        }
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

/// A reply that asks for no tool, or what a command printed, which ends the Turn once nothing
/// more of it follows.
struct Reply {
    /// Empty for a command's output, which is no message of Claude's.
    message_id: String,
    at: At,
    /// Whether more than its reasoning is there. Claude writes a message a block at a time.
    complete: bool,
}

struct Turn {
    prompt_id: Option<String>,
}

struct Mapper<'a> {
    /// The scope of every event.
    scope: Option<SubagentScope>,
    calls: &'a BTreeSet<&'a str>,
    start: usize,
    /// Each with the position of the record it is anchored to.
    events: Vec<(usize, SessionEvent)>,
    turn: Option<Turn>,
    reply: Option<Reply>,
    /// Tool calls without a result yet.
    open_calls: Vec<ToolCallId>,
    /// Subagents that started and haven't finished, with their descriptions.
    running: BTreeMap<SubagentScope, String>,
    /// The call that last started each Subagent in the background, by the Subagent's id.
    launched: BTreeMap<String, ToolCallId>,
    /// The Workflow run that each call started.
    runs: BTreeMap<ToolCallId, String>,
    /// The Subagents of each run that were reported.
    run_agents: BTreeMap<String, Vec<SubagentScope>>,
}

impl Mapper<'_> {
    /// Whether the conversation has Turns, which a Subagent's doesn't.
    fn has_turns(&self) -> bool {
        self.scope.is_none()
    }

    fn emit(&mut self, at: &At, kind: EventKind) {
        if at.position < self.start {
            return;
        }
        let event = SessionEvent {
            timestamp: at.timestamp,
            event: Event {
                scope: self.scope.clone(),
                anchor: Some(Anchor::claude_uuid(at.uuid.as_str())),
                kind,
            },
        };
        self.events.push((at.position, event));
    }

    fn map(&mut self, at: At, source: &Source<'_>) {
        if let Some(agent) = source.starts {
            return self.announce(&at, agent);
        }
        let value = &source.record.value;
        // Old versions wrote Subagents' records into the session's transcript, with nothing to
        // tell their scopes by.
        if self.has_turns() && value["isSidechain"] == true {
            return;
        }
        match value["type"].as_str() {
            Some("user") => self.user(&at, value),
            Some("assistant") => self.assistant(&at, value),
            Some("attachment") if transcript::holds_items(value) => {
                if value["attachment"]["type"] == "queued_command" {
                    self.queued(&at, value);
                } else {
                    self.background_status(&at, &value["attachment"]);
                }
            }
            Some("system") if self.has_turns() && transcript::holds_items(value) => {
                let content = value["content"].as_str().unwrap_or_default();
                if is_command_output(content) {
                    self.command_output(&at, content);
                } else {
                    self.prompt(&at, None, typed_content(&Value::from(content)));
                }
            }
            Some("attachment" | "system" | "progress") => {}
            wire_type => {
                let kind = EventKind::Unrecognized {
                    wire_type: wire_type.map(str::to_owned),
                    raw: value.clone(),
                };
                self.emit(&at, kind);
            }
        }
    }

    /// Reports a Subagent that no tool call started, such as a Workflow's agent, at its first
    /// record.
    fn announce(&mut self, at: &At, agent: &Agent) {
        let subagent = agent.scope();
        let mut call_id = None;
        if let Some(run) = &agent.run {
            self.run_agents
                .entry(run.clone())
                .or_default()
                .push(subagent.clone());
            call_id = self
                .runs
                .iter()
                .find_map(|(call, of)| (of == run).then(|| call.clone()));
        }
        let description = agent.meta.description.clone().unwrap_or_default();
        self.running.insert(subagent.clone(), description.clone());
        let started = EventKind::SubagentStarted {
            subagent,
            call_id,
            description,
            agent_type: agent.meta.agent_type.clone(),
            prompt: None,
        };
        self.emit(at, started);
    }

    fn start_turn(&mut self, at: &At, prompt_id: Option<String>) {
        if self.turn.is_none() {
            self.turn = Some(Turn { prompt_id });
            self.emit(at, EventKind::TurnStarted);
        }
    }

    fn finish_turn(&mut self, at: &At, outcome: TurnOutcome) {
        if self.turn.take().is_some() {
            self.emit(at, EventKind::TurnFinished { outcome });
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

    /// Fails the open calls, which get no result once their Turn is cut off.
    fn fail_open_calls(&mut self, at: &At) {
        for call in self.open_calls.clone() {
            self.finish_call(at, call.clone(), ToolCallStatus::Failed, None);
            self.finish_subagent(at, call_scope(&call), SubagentOutcome::Stopped, None);
        }
    }

    fn cut_off(&mut self, at: &At, outcome: TurnOutcome) {
        self.reply = None;
        if self.turn.is_some() {
            self.fail_open_calls(at);
            self.finish_turn(at, outcome);
        }
    }

    fn user(&mut self, at: &At, value: &Value) {
        let content = &value["message"]["content"];
        if transcript::holds_tool_result(value) {
            return self.tool_results(at, content, &value["toolUseResult"]);
        }
        if transcript::is_added_by_claude(value) {
            let text = text_of(content);
            if CONTINUATIONS.iter().any(|start| text.starts_with(start)) {
                self.reply = None;
            }
            return;
        }
        // Whatever it looks like, what came over the SDK is what the user sent.
        let over_sdk = transcript::is_sent_over_sdk(value);
        let origin = value["origin"]["kind"].as_str();
        let origin = origin.or(transcript::is_sent_by_user(value).then_some(HUMAN));
        let (notes, typed) = self.take_notes(value, origin, content);
        if !notes.is_empty() || origin == Some(NOTIFICATION) {
            self.settle(at);
            for note in &notes {
                self.note(at, note);
            }
        }
        let Some(content) = &typed else {
            return;
        };
        let text = text_of(content);
        if !over_sdk && (text == NO_CONTENT || ASIDES.iter().any(|start| text.starts_with(start))) {
            return;
        }
        let interrupted = !over_sdk && text.starts_with("[Request interrupted by user");
        if !self.has_turns() {
            // Whoever wrote it, what a Subagent is told is its task.
            if !interrupted {
                self.user_message(at, wire::echoed_content(content.clone()));
            }
            return;
        }
        // Messages from other agents are not the user's.
        if origin.is_some_and(|origin| origin != HUMAN) {
            return;
        }
        if interrupted {
            return self.cut_off(at, TurnOutcome::Interrupted);
        }
        let prompt_id = value["promptId"].as_str().map(str::to_owned);
        if over_sdk {
            return self.prompt(at, prompt_id, wire::echoed_content(content.clone()));
        }
        if is_command_output(&text) {
            return self.command_output(at, &text);
        }
        self.prompt(at, prompt_id, typed_content(content));
    }

    /// Splits the content of the message in `record` into Claude Code's notes in it and what the
    /// user typed, if anything. `origin` says who wrote the message, where that is known.
    fn take_notes<'v>(
        &self,
        record: &Value,
        origin: Option<&str>,
        content: &'v Value,
    ) -> (Vec<Note<'v>>, Option<Value>) {
        let format = Format::of(record);
        match origin {
            Some(NOTIFICATION) => (format.notes(content), None),
            // Versions that recorded no origin never sent one to a Subagent.
            None if self.has_turns() => format.take(content),
            _ => (Vec::new(), Some(content.clone())),
        }
    }

    /// What the user sent, which starts a Turn unless it is part of the running one.
    fn prompt(&mut self, at: &At, prompt_id: Option<String>, content: Vec<ContentBlock>) {
        self.settle(at);
        let same_prompt = self
            .turn
            .as_ref()
            .is_some_and(|turn| prompt_id.is_some() && turn.prompt_id == prompt_id);
        // Otherwise the Turn has no end because its process died.
        if !same_prompt {
            self.cut_off(at, TurnOutcome::Interrupted);
        }
        self.start_turn(at, prompt_id);
        self.user_message(at, content);
    }

    fn user_message(&mut self, at: &At, content: Vec<ContentBlock>) {
        let message = EventKind::UserMessage {
            command_id: None,
            content,
        };
        self.emit(at, message);
    }

    /// A message or notification that arrived while Claude was working.
    fn queued(&mut self, at: &At, value: &Value) {
        let attachment = &value["attachment"];
        // Versions that record the mode have one of its own for notifications.
        let origin = match attachment["commandMode"].as_str() {
            Some(NOTIFICATION) => Some(NOTIFICATION),
            mode => {
                let origin = attachment["origin"]["kind"].as_str();
                origin.or(mode.map(|_| HUMAN))
            }
        };
        let (notes, typed) = self.take_notes(value, origin, &attachment["prompt"]);
        for note in &notes {
            self.note(at, note);
        }
        let Some(prompt) = typed.filter(|_| transcript::is_queued_prompt(value)) else {
            return;
        };
        if self.has_turns() {
            self.settle(at);
            self.start_turn(at, None);
        }
        self.user_message(at, wire::echoed_content(prompt));
    }

    /// What a command that Claude Code runs itself printed, which ends its Turn unless Claude
    /// goes on with what the command asked for.
    fn command_output(&mut self, at: &At, output: &str) {
        if self.turn.is_none() {
            return;
        }
        let text = ["local-command-stdout", "local-command-stderr"]
            .iter()
            .filter_map(|tag| tagged(output, tag))
            .filter(|text| !text.is_empty())
            .collect::<Vec<_>>()
            .join("\n");
        if !text.is_empty() {
            self.block(at, at.uuid.clone(), BlockKind::Text, text);
        }
        self.reply = Some(Reply {
            message_id: String::new(),
            at: at.clone(),
            complete: true,
        });
    }

    fn assistant(&mut self, at: &At, value: &Value) {
        if transcript::is_placeholder_reply(value) {
            return;
        }
        let message = &value["message"];
        let message_id = message["id"].as_str().unwrap_or_default();
        if self.has_turns() {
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
                    self.block(at, id, BlockKind::Text, text);
                }
                Ok(wire::AssistantBlock::Thinking { thinking }) => {
                    self.block(at, id, BlockKind::Thinking, thinking);
                }
                Ok(wire::AssistantBlock::ToolUse { id, name, input }) => {
                    self.start_call(at, ToolCallId::new(id), name, input);
                }
                Ok(wire::AssistantBlock::RedactedThinking) => {}
                Err(_) => self.unrecognized_block(at, "assistant", raw),
            }
        }
        if !self.has_turns() {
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
    fn unrecognized_block(&mut self, at: &At, message_type: &str, raw: &Value) {
        let block = wire::wire_type(raw).unwrap_or_default();
        let kind = EventKind::Unrecognized {
            wire_type: Some(format!("{message_type}/{block}")),
            raw: raw.clone(),
        };
        self.emit(at, kind);
    }

    /// A whole block of text or reasoning.
    fn block(&mut self, at: &At, id: String, kind: BlockKind, delta: String) {
        if delta.is_empty() {
            return;
        }
        self.emit(at, kind.started(&id));
        self.emit(at, kind.delta(&id, delta));
        self.emit(at, kind.finished(&id));
    }

    fn start_call(&mut self, at: &At, call_id: ToolCallId, tool_name: String, input: Value) {
        self.open_calls.push(call_id.clone());
        let input_text = |name: &str| input[name].as_str().map(str::to_owned);
        let starts_subagent =
            matches!(tool_name.as_str(), "Agent" | "Task") || self.calls.contains(call_id.as_str());
        let description = input_text("description").unwrap_or_default();
        let subagent = starts_subagent.then(|| EventKind::SubagentStarted {
            subagent: call_scope(&call_id),
            call_id: Some(call_id.clone()),
            description: description.clone(),
            agent_type: input_text("subagent_type"),
            prompt: input_text("prompt"),
        });
        let plan = tools::plan(&tool_name, &input);
        let started = EventKind::ToolCallStarted {
            tool_kind: tools::kind(&tool_name),
            title: tools::title(&tool_name, &input),
            call_id: call_id.clone(),
            tool_name,
            input,
        };
        self.emit(at, started);
        if let Some(plan) = plan {
            self.emit(at, EventKind::PlanUpdated { plan });
        }
        if let Some(subagent) = subagent {
            self.running.insert(call_scope(&call_id), description);
            self.emit(at, subagent);
        }
    }

    fn tool_results(&mut self, at: &At, content: &Value, outcome: &Value) {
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
                    self.unrecognized_block(at, "user", raw);
                    continue;
                }
            };
            let call_id = ToolCallId::new(tool_use_id);
            let status = if is_error {
                ToolCallStatus::Failed
            } else {
                ToolCallStatus::Completed
            };
            let output = content.as_ref().map(output_text).unwrap_or_default();
            self.finish_call(at, call_id.clone(), status, content);
            if let Some(run) = outcome["runId"].as_str() {
                self.runs.insert(call_id, run.to_owned());
                continue;
            }
            // A Subagent in the background reports later, with a notification.
            let in_background = matches!(
                outcome["status"].as_str(),
                Some("async_launched" | "remote_launched" | "teammate_spawned")
            );
            if in_background {
                if let Some(agent) = outcome["agentId"].as_str() {
                    self.launched.insert(agent.to_owned(), call_id);
                }
            } else {
                let how = match is_error {
                    true => SubagentOutcome::Failed {
                        error: output.clone(),
                    },
                    false => SubagentOutcome::Completed,
                };
                let result = Some(output).filter(|output| !output.is_empty());
                self.finish_subagent(at, call_scope(&call_id), how, result);
            }
        }
    }

    fn finish_call(
        &mut self,
        at: &At,
        call_id: ToolCallId,
        status: ToolCallStatus,
        result: Option<Value>,
    ) {
        self.open_calls.retain(|open| *open != call_id);
        let delta = result.as_ref().map(output_text).unwrap_or_default();
        if !delta.is_empty() {
            let call_id = call_id.clone();
            self.emit(at, EventKind::ToolOutputDelta { call_id, delta });
        }
        let finished = EventKind::ToolCallFinished {
            call_id,
            status,
            result,
        };
        self.emit(at, finished);
    }

    /// Reports the end of `subagent`, if it is running.
    fn finish_subagent(
        &mut self,
        at: &At,
        subagent: SubagentScope,
        outcome: SubagentOutcome,
        result: Option<String>,
    ) {
        if self.running.remove(&subagent).is_some() {
            let finished = EventKind::SubagentFinished {
                subagent,
                outcome,
                result,
            };
            self.emit(at, finished);
        }
    }

    fn note(&mut self, at: &At, note: &Note<'_>) {
        match note {
            Note::Ended(notification) => self.notification(at, notification),
            Note::Stopped(stopped) => self.stopped(at, stopped),
        }
    }

    /// Ends the Subagents in the background that the user stopped at once.
    fn stopped(&mut self, at: &At, stopped: &Stopped<'_>) {
        // One that isn't named can have ended by itself, which its own notification still tells.
        let ended: Vec<SubagentScope> = self
            .launched
            .values()
            .map(call_scope)
            .filter(|subagent| {
                let description = self.running.get(subagent);
                description.is_some_and(|description| stopped.names(description))
            })
            .collect();
        for subagent in ended {
            self.finish_subagent(at, subagent, SubagentOutcome::Stopped, None);
        }
    }

    /// Claude's note that something in the background ended.
    fn notification(&mut self, at: &At, notification: &Notification<'_>) {
        let call = match notification.call() {
            Some(call) => Some(ToolCallId::new(call)),
            None => notification
                .task()
                .and_then(|task| self.launched.get(task).cloned()),
        };
        let Some(call) = call else {
            return;
        };
        let outcome = match notification.status() {
            Some("completed") => SubagentOutcome::Completed,
            Some("failed") => SubagentOutcome::Failed {
                error: notification.summary().unwrap_or_default(),
            },
            _ => SubagentOutcome::Stopped,
        };
        let result = notification.result();
        let mut ended = vec![call_scope(&call)];
        if let Some(run) = self.runs.get(&call) {
            ended.extend(self.run_agents.get(run).into_iter().flatten().cloned());
        }
        for subagent in ended {
            self.finish_subagent(at, subagent, outcome.clone(), result.clone());
        }
    }

    /// What became of something in the background, which Claude Code tells Claude with the next
    /// message or tool result when it sent no notification.
    fn background_status(&mut self, at: &At, status: &Value) {
        let id = status["agentId"].as_str().or(status["taskId"].as_str());
        let Some(call) = id.and_then(|id| self.launched.get(id).cloned()) else {
            return;
        };
        let error = status["error"].as_str().or(status["deltaSummary"].as_str());
        let outcome = match status["status"].as_str() {
            Some("completed") => SubagentOutcome::Completed,
            Some("failed") => SubagentOutcome::Failed {
                error: error.unwrap_or_default().to_owned(),
            },
            Some("killed") => SubagentOutcome::Stopped,
            _ => return,
        };
        self.finish_subagent(at, call_scope(&call), outcome, None);
    }
}

/// Whether the text is what a command that Claude Code runs itself printed.
fn is_command_output(text: &str) -> bool {
    text.starts_with("<local-command-std")
}

/// The scope of the Subagent that a call starts.
fn call_scope(call: &ToolCallId) -> SubagentScope {
    SubagentScope::new(call.as_str())
}

/// The text of a message's content, which is a string or an array of blocks.
fn text_of(content: &Value) -> String {
    output_text(content)
}

/// What is between `<tag>` and its last `</tag>`.
fn tagged<'a>(text: &'a str, tag: &str) -> Option<&'a str> {
    let (_, rest) = text.split_once(&format!("<{tag}>"))?;
    let (inner, _) = rest.rsplit_once(&format!("</{tag}>"))?;
    Some(inner.trim())
}

/// What the user typed, given the content of the record that Claude Code made of it.
fn typed_content(content: &Value) -> Vec<ContentBlock> {
    match typed_command(&text_of(content)) {
        Some(typed) => vec![ContentBlock::text(typed)],
        None => wire::echoed_content(content.clone()),
    }
}

/// What the user typed for a slash command, which Claude records with tags.
fn typed_command(text: &str) -> Option<String> {
    if !text.starts_with("<command-name>") && !text.starts_with("<command-message>") {
        return None;
    }
    let name = tagged(text, "command-name")?;
    let arguments = tagged(text, "command-args").unwrap_or_default();
    Some(format!("{name} {arguments}").trim_end().to_owned())
}
