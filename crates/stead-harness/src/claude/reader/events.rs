//! Turns transcript records into the Harness events an adapter would emit.

use std::collections::{BTreeMap, BTreeSet};

use serde::Deserialize;
use serde_json::Value;

use crate::blocks::BlockKind;
use crate::claude::{tools, wire};
use crate::command::ContentBlock;
use crate::event::{
    Anchor, Event, EventKind, SubagentOutcome, SubagentScope, ToolCallId, ToolCallStatus,
    TurnCause, TurnOutcome,
};
use crate::reader::SessionEvent;
use crate::time::Timestamp;
use crate::tool_output::{output_text, take_images};

use super::notification::{self, Note, Notification, Stopped};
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

/// How the result of a call begins whose Subagent the user stopped.
const INTERRUPTED: &str = "[Request interrupted by user";

/// How the results begin of calls that were stopped: by the user, with the rest of the Turn, or
/// with the Subagent that made the call. The second one is also what a refused call gives.
const STOPPED: &[&str] = &[
    INTERRUPTED,
    "The user doesn't want to proceed with this tool use",
    "[Tool call not completed: your task was stopped",
];

/// What only the results of failed calls hold whose Subagent ran.
const RAN: &[&str] = &[
    INTERRUPTED,
    "this call was stopped while running",
    "[Tool call not completed: your task was stopped",
    "Agent terminated early",
    "[Tool call interrupted: the session ended",
];

/// A record of the conversation that is read, or one that shows a Subagent of it started or ended.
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
/// session's own. `agents` are all the Subagents of the session.
pub(super) fn map(
    sources: &[Source<'_>],
    start: usize,
    scope: Option<SubagentScope>,
    agents: &[Agent],
) -> Vec<SessionEvent> {
    let mut mapper = Mapper {
        scope,
        start,
        events: Vec::new(),
        turn: None,
        notified: false,
        reply: None,
        open_calls: Vec::new(),
        never_ran: never_ran(sources, agents),
        endings: endings(sources),
        agents: agents
            .iter()
            .filter(|agent| agent.is_told_of())
            .map(|agent| (agent.id.clone(), agent.scope()))
            .collect(),
        subagents: agents
            .iter()
            .map(|agent| (agent.scope(), Subagent::of(agent)))
            .collect(),
        calls: BTreeMap::new(),
        controls: BTreeMap::new(),
        run_tasks: BTreeMap::new(),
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

/// What is known of a Subagent.
#[derive(Default)]
struct Subagent {
    description: String,
    agent_type: Option<String>,
    /// The call that last set it to work in this conversation, if one did.
    call: Option<ToolCallId>,
    /// Whether this conversation told that it started.
    told: bool,
    running: bool,
    in_background: bool,
}

impl Subagent {
    fn of(agent: &Agent) -> Self {
        Self {
            description: agent.meta.description.clone().unwrap_or_default(),
            agent_type: agent.meta.agent_type.clone(),
            ..Self::default()
        }
    }
}

/// A call that acts on what runs in the background.
enum Control {
    /// `SendMessage`, with the message.
    Send(Option<String>),
    /// `TaskStop`.
    Stop,
}

struct Mapper {
    /// The scope of every event.
    scope: Option<SubagentScope>,
    start: usize,
    /// Each with the position of the record it is anchored to.
    events: Vec<(usize, SessionEvent)>,
    turn: Option<Turn>,
    /// Whether Claude was told that work in the background ended, and hasn't answered.
    notified: bool,
    reply: Option<Reply>,
    /// Tool calls without a result yet.
    open_calls: Vec<ToolCallId>,
    /// The failed calls for a Subagent that never started.
    never_ran: BTreeSet<ToolCallId>,
    /// The outcome and result told by each non-rewound notification that names a tool call.
    endings: BTreeMap<ToolCallId, Ending>,
    /// The scope of each Subagent, by its id.
    agents: BTreeMap<String, SubagentScope>,
    subagents: BTreeMap<SubagentScope, Subagent>,
    /// The Subagent that each call set to work, the first time or again.
    calls: BTreeMap<ToolCallId, SubagentScope>,
    /// The open calls that act on what runs in the background.
    controls: BTreeMap<ToolCallId, Control>,
    /// The Workflow run that each call started, and that each task is.
    runs: BTreeMap<ToolCallId, String>,
    run_tasks: BTreeMap<String, String>,
    /// The Subagents of each run that were reported.
    run_agents: BTreeMap<String, Vec<SubagentScope>>,
}

impl Mapper {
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
        self.start_subagent(at, subagent, call_id, None);
    }

    /// Reports that `call` set the Subagent to work, the first time or again.
    fn start_subagent(
        &mut self,
        at: &At,
        subagent: SubagentScope,
        call_id: Option<ToolCallId>,
        prompt: Option<String>,
    ) {
        if let Some(call) = &call_id {
            self.calls.insert(call.clone(), subagent.clone());
        }
        let known = self.subagents.entry(subagent.clone()).or_default();
        known.call.clone_from(&call_id);
        (known.told, known.running, known.in_background) = (true, true, false);
        let started = EventKind::SubagentStarted {
            subagent,
            call_id,
            description: known.description.clone(),
            agent_type: known.agent_type.clone(),
            prompt,
        };
        self.emit(at, started);
    }

    /// Notes that the Subagent works in the background. It reports later, with a notification.
    fn send_to_background(&mut self, subagent: &SubagentScope) {
        if let Some(known) = self.subagents.get_mut(subagent) {
            known.in_background = true;
        }
    }

    /// Starts a Turn unless one is running. Either way, Claude now answers what it was told.
    fn start_turn(&mut self, at: &At, prompt_id: Option<String>, cause: TurnCause) {
        self.notified = false;
        if self.turn.is_none() {
            self.turn = Some(Turn { prompt_id });
            self.emit(at, EventKind::TurnStarted { cause });
        }
    }

    /// Why a Turn starts that Claude begins with no message.
    fn own_cause(&self) -> TurnCause {
        if self.notified {
            // The transcript doesn't describe the work as an entry would.
            TurnCause::BackgroundWork {
                finished: Vec::new(),
            }
        } else {
            TurnCause::Harness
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
        self.notified = false;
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
            } else if transcript::is_own_prompt_or_summary(value) {
                self.notified = false;
            }
            return;
        }
        if transcript::is_notification(value) {
            self.settle(at);
            return self.notes(at, content);
        }
        // Whatever it looks like, what came over the SDK is what the user sent.
        let over_sdk = transcript::is_sent_over_sdk(value);
        let text = text_of(content);
        if !over_sdk && transcript::is_user_aside_or_empty(&text) {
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
        if transcript::has_other_origin(value) {
            self.notified = false;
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
        self.start_turn(at, prompt_id, TurnCause::Message);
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
        let prompt = &value["attachment"]["prompt"];
        if transcript::is_notification(value) {
            return self.notes(at, prompt);
        }
        if !transcript::is_queued_item(value) {
            if transcript::is_queued_harness_trigger(value) {
                self.notified = false;
            }
            return;
        }
        if self.has_turns() {
            self.settle(at);
            self.start_turn(at, None, TurnCause::Message);
        }
        self.user_message(at, wire::echoed_content(prompt.clone()));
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
            self.notified = false;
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
            self.start_turn(at, None, self.own_cause());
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
        let ends = self.open_calls.is_empty()
            && matches!(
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
        let scope = call_scope(&call_id);
        let starts_subagent = self.subagents.contains_key(&scope)
            || matches!(tool_name.as_str(), "Agent" | "Task") && !self.never_ran.contains(&call_id);
        if starts_subagent {
            let known = self.subagents.entry(scope.clone()).or_default();
            if let Some(description) = input_text("description") {
                known.description = description;
            }
            // Without a type in the call, its metadata has the one that Claude Code chose.
            known.agent_type = input_text("subagent_type").or(known.agent_type.take());
        }
        let control = match tool_name.as_str() {
            "SendMessage" => Some(Control::Send(input_text("message"))),
            "TaskStop" => Some(Control::Stop),
            _ => None,
        };
        if let Some(control) = control {
            self.controls.insert(call_id.clone(), control);
        }
        let prompt = input_text("prompt");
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
        if starts_subagent {
            self.start_subagent(at, scope, Some(call_id), prompt);
        }
    }

    fn tool_results(&mut self, at: &At, content: &Value, outcome: &Value) {
        self.reply = None;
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
                if let Some(task) = outcome["taskId"].as_str() {
                    self.run_tasks.insert(task.to_owned(), run.to_owned());
                }
                continue;
            }
            // A Subagent's own calls are stored without the outcome, so the text has to tell.
            if let Some(control) = self.controls.remove(&call_id) {
                if !is_error {
                    let parsed;
                    let answer = if outcome.is_object() {
                        outcome
                    } else {
                        parsed = serde_json::from_str(&output).ok();
                        parsed.as_ref().unwrap_or(outcome)
                    };
                    self.controlled(at, call_id, control, answer);
                }
                continue;
            }
            let scope = call_scope(&call_id);
            if let Some(agent) = outcome["agentId"].as_str() {
                let known = self.agents.entry(agent.to_owned());
                known.or_insert_with(|| scope.clone());
            }
            let in_background = matches!(
                outcome["status"].as_str(),
                Some("async_launched" | "remote_launched" | "teammate_spawned")
            );
            if in_background || output.starts_with("Async agent launched successfully") {
                self.send_to_background(&scope);
                continue;
            }
            let how = if !is_error {
                SubagentOutcome::Completed
            } else if STOPPED.iter().any(|start| output.starts_with(start)) {
                SubagentOutcome::Stopped
            } else {
                SubagentOutcome::Failed {
                    error: output.clone(),
                }
            };
            self.finish_subagent(at, scope, how, report(&output));
        }
    }

    /// Reports what a call did to the Subagents in the background, given its answer.
    fn controlled(&mut self, at: &At, call_id: ToolCallId, control: Control, answer: &Value) {
        match control {
            Control::Send(message) => {
                if let Some(agent) = answer["resumedAgentId"].as_str() {
                    self.resume(at, call_id, agent, message);
                }
            }
            Control::Stop => {
                // It only names a task that it stopped. A Workflow's gets no notification.
                let Some(task) = answer["task_id"].as_str() else {
                    return;
                };
                let run = self.run_tasks.get(task);
                let of_run = run.and_then(|run| self.run_agents.get(run));
                let mut ended = of_run.cloned().unwrap_or_default();
                ended.extend(self.agents.get(task).cloned());
                for subagent in ended {
                    self.finish_subagent(at, subagent, SubagentOutcome::Stopped, None);
                }
            }
        }
    }

    /// Reports that a `SendMessage` call set the Subagent `agent` to work again, which it does in
    /// the background.
    fn resume(&mut self, at: &At, call_id: ToolCallId, agent: &str, message: Option<String>) {
        // Nothing names the first call when the session's Subagents are gone, as in a Fork.
        let scope = self.agents.entry(agent.to_owned());
        let scope = scope.or_insert_with(|| call_scope(&call_id)).clone();
        // A result with `resumedAgentId` shows the earlier run had ended even when its
        // notification is stored later or missing.
        if let Some(known) = self.subagents.get(&scope).filter(|known| known.running) {
            let ended = known.call.as_ref().and_then(|call| self.endings.get(call));
            let (outcome, result) = match ended {
                Some(ended) => (ended.outcome(&known.description), ended.result.clone()),
                None => (SubagentOutcome::Completed, None),
            };
            self.finish_subagent(at, scope.clone(), outcome, result);
        }
        self.start_subagent(at, scope.clone(), Some(call_id), message);
        self.send_to_background(&scope);
    }

    fn finish_call(
        &mut self,
        at: &At,
        call_id: ToolCallId,
        status: ToolCallStatus,
        mut result: Option<Value>,
    ) {
        self.open_calls.retain(|open| *open != call_id);
        let delta = result.as_ref().map(output_text).unwrap_or_default();
        if !delta.is_empty() {
            let call_id = call_id.clone();
            self.emit(at, EventKind::ToolOutputDelta { call_id, delta });
        }
        let images = result.as_mut().map(take_images).unwrap_or_default();
        let finished = EventKind::ToolCallFinished {
            call_id,
            status,
            result,
            images,
        };
        self.emit(at, finished);
    }

    /// Reports the end of `subagent`, if it is running. Only one that completed has a `result`.
    fn finish_subagent(
        &mut self,
        at: &At,
        subagent: SubagentScope,
        outcome: SubagentOutcome,
        result: Option<String>,
    ) {
        let Some(known) = self.subagents.get_mut(&subagent) else {
            return;
        };
        if std::mem::take(&mut known.running) {
            let result = result.filter(|_| outcome == SubagentOutcome::Completed);
            let finished = EventKind::SubagentFinished {
                subagent,
                outcome,
                result,
            };
            self.emit(at, finished);
        }
    }

    /// What Claude Code told Claude about work in the background.
    fn notes(&mut self, at: &At, content: &Value) {
        self.notified = true;
        for note in notification::notes(content) {
            match note {
                Note::Ended(notification) => self.notification(at, &notification),
                Note::Stopped(stopped) => self.stopped(at, &stopped),
            }
        }
    }

    /// Ends the Subagents in the background that the user stopped at once.
    fn stopped(&mut self, at: &At, stopped: &Stopped<'_>) {
        // One that isn't named can have ended by itself, which its own notification still tells.
        let named = self
            .subagents
            .iter()
            .filter(|(_, subagent)| subagent.in_background && stopped.names(&subagent.description));
        let ended: Vec<SubagentScope> = named.map(|(scope, _)| scope.clone()).collect();
        for subagent in ended {
            self.finish_subagent(at, subagent, SubagentOutcome::Stopped, None);
        }
    }

    /// Claude's note that something in the background ended.
    fn notification(&mut self, at: &At, notification: &Notification<'_>) {
        let call = notification.call().map(ToolCallId::new);
        let run = call.as_ref().and_then(|call| self.runs.get(call));
        let mut ended = run
            .and_then(|run| self.run_agents.get(run).cloned())
            .unwrap_or_default();
        ended.extend(self.ended_by(at, call.as_ref(), notification.task()));
        for subagent in ended {
            let description = self
                .subagents
                .get(&subagent)
                .map_or("", |known| known.description.as_str());
            let summary = notification.summary();
            let outcome =
                notification_outcome(notification.status(), summary.as_deref(), description);
            self.finish_subagent(at, subagent, outcome, notification.result());
        }
    }

    /// The Subagent whose end a notification with this call and task id tells.
    fn ended_by(
        &mut self,
        at: &At,
        call: Option<&ToolCallId>,
        task: Option<&str>,
    ) -> Option<SubagentScope> {
        if let Some(scope) = call.and_then(|call| self.calls.get(call)) {
            // Claude can set a Subagent to work again before it is told that it had ended.
            let is_current = self.subagents.get(scope)?.call.as_ref() == call;
            return is_current.then(|| scope.clone());
        }
        let scope = self.agents.get(task?)?.clone();
        let known = self.subagents.get(&scope)?;
        // A message that waited for a Subagent sets it to work again once it has ended. Only the
        // second notification shows that, and it names no call.
        if call.is_none() && known.told && !known.running {
            let call = known.call.clone();
            self.start_subagent(at, scope.clone(), call, None);
        }
        Some(scope)
    }

    /// What became of something in the background, which Claude Code tells Claude with the next
    /// message or tool result when it sent no notification.
    fn background_status(&mut self, at: &At, status: &Value) {
        let id = status["taskId"].as_str();
        let Some(subagent) = id.and_then(|id| self.agents.get(id).cloned()) else {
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
        self.finish_subagent(at, subagent, outcome, None);
    }
}

/// What a notification tells about how a Subagent run ended.
struct Ending {
    status: Option<String>,
    summary: Option<String>,
    result: Option<String>,
}

impl Ending {
    fn of(notification: &Notification<'_>) -> Self {
        Self {
            status: notification.status().map(str::to_owned),
            summary: notification.summary(),
            result: notification.result(),
        }
    }

    fn outcome(&self, description: &str) -> SubagentOutcome {
        notification_outcome(self.status.as_deref(), self.summary.as_deref(), description)
    }
}

/// The content of a record that holds Claude Code's background notifications.
fn notification_content(value: &Value) -> Option<&Value> {
    match value["type"].as_str() {
        Some("user")
            if !transcript::holds_tool_result(value)
                && !transcript::is_added_by_claude(value)
                && transcript::is_notification(value) =>
        {
            Some(&value["message"]["content"])
        }
        Some("attachment")
            if transcript::holds_items(value)
                && value["attachment"]["type"] == "queued_command"
                && transcript::is_notification(value) =>
        {
            Some(&value["attachment"]["prompt"])
        }
        _ => None,
    }
}

/// The outcome and result told by each non-rewound notification that names a tool call.
/// A Subagent resumed before its earlier run's notification is stored takes that run's ending
/// from here.
fn endings(sources: &[Source<'_>]) -> BTreeMap<ToolCallId, Ending> {
    let mut endings = BTreeMap::new();
    for source in sources
        .iter()
        .filter(|source| !source.rewound && source.starts.is_none())
    {
        let Some(content) = notification_content(&source.record.value) else {
            continue;
        };
        for note in notification::notes(content) {
            let Note::Ended(note) = note else {
                continue;
            };
            if let Some(call) = note.call() {
                endings
                    .entry(ToolCallId::new(call))
                    .or_insert_with(|| Ending::of(&note));
            }
        }
    }
    endings
}

fn notification_outcome(
    status: Option<&str>,
    summary: Option<&str>,
    description: &str,
) -> SubagentOutcome {
    match status {
        Some("completed") => SubagentOutcome::Completed,
        Some("failed") => {
            let summary = summary.unwrap_or_default();
            let start = format!("Agent \"{description}\" failed: ");
            let error = summary.strip_prefix(&start).unwrap_or(summary);
            let error = if error.is_empty() { "failed" } else { error };
            SubagentOutcome::Failed {
                error: error.to_owned(),
            }
        }
        _ => SubagentOutcome::Stopped,
    }
}

/// The failed calls that never started a Subagent, as when the user refused the call or its input
/// was wrong. Every one that ran has metadata, except in a Fork, which has none of its
/// Subagents' files. There, how the call failed has to tell.
fn never_ran(sources: &[Source<'_>], agents: &[Agent]) -> BTreeSet<ToolCallId> {
    let started: BTreeSet<&str> = agents
        .iter()
        .filter_map(|agent| agent.meta.tool_use_id.as_deref())
        .collect();
    let mut never_ran = BTreeSet::new();
    for source in sources.iter().filter(|source| !source.rewound) {
        let value = &source.record.value;
        let blocks = value["message"]["content"].as_array();
        for block in blocks.into_iter().flatten() {
            let Some(call) = block["tool_use_id"].as_str() else {
                continue;
            };
            if block["is_error"] != true || started.contains(call) {
                continue;
            }
            let output = output_text(&block["content"]);
            if !RAN.iter().any(|sign| output.contains(sign)) {
                never_ran.insert(ToolCallId::new(call));
            }
        }
    }
    never_ran
}

/// What a Subagent reported, given the output of its call. Claude Code puts a frame around the
/// report, and indents each line of it.
fn report(output: &str) -> Option<String> {
    // The notes before the frame are indented too, so one that quotes it isn't taken for it.
    let framed = format!("\n{output}");
    let framed = framed
        .split_once("\n[Subagent hand-back] ")
        .and_then(|(_, frame)| frame.split_once(" The report follows:\n"));
    let report = match framed {
        Some((_, rest)) => {
            let lines = rest.lines().map_while(|line| line.strip_prefix("  "));
            lines.collect::<Vec<_>>().join("\n")
        }
        None => output.to_owned(),
    };
    Some(report).filter(|report| !report.is_empty())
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
