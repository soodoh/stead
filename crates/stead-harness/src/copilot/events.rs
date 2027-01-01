//! Turning a session's records into Harness events.

use std::collections::{HashMap, HashSet};

use serde_json::{Value, json};

use super::history::Record;
use super::tools;
use crate::command::{Attachment, ContentBlock};
use crate::event::{
    Anchor, Event, EventKind, MessageId, ReasoningId, SubagentOutcome, SubagentScope, ToolCallId,
    ToolCallStatus, ToolKind, TurnCause, TurnOutcome,
};
use crate::instructions;
use crate::reader::SessionEvent;

/// The events of the records, each with the index of the record it came from.
///
/// Copilot's `assistant.turn_start` and `turn_end` frame one call of the model. A Turn goes
/// from a message until the agent stops to wait for the user: it answers without asking for a
/// tool or autopilot accepts that its task is done, and it doesn't go on by itself, and neither
/// autopilot nor a stop hook sends it back to work. It can also be cut short. A command the user
/// runs neither starts nor ends one.
pub(super) fn map(records: &[Record]) -> Vec<(usize, SessionEvent)> {
    let mut mapper = Mapper {
        user_calls: records
            .iter()
            .filter(|record| record.kind == "tool.user_requested")
            .filter_map(|record| record.text("toolCallId").map(str::to_owned))
            .collect(),
        ..Mapper::default()
    };
    for (index, record) in records.iter().enumerate() {
        mapper.index = index;
        mapper.record(record, &records[index + 1..]);
    }
    mapper.events
}

#[derive(Default)]
struct Mapper {
    events: Vec<(usize, SessionEvent)>,
    /// The record being mapped.
    index: usize,
    turn_open: bool,
    /// Whether the current call of the model is the Turn's last: it asked for no tool, or
    /// completed the task.
    answered: bool,
    /// The id of the message that the agent's last reply answers.
    originating_message: Option<String>,
    /// What stop hooks told the agent to go on with, until Copilot passes it on.
    stop_reasons: Vec<String>,
    /// The scope each tool call was made in.
    calls: HashMap<String, Option<SubagentScope>>,
    /// What each tool call that takes a prompt was given.
    prompts: HashMap<String, String>,
    /// The Subagent each tool call started.
    subagents: HashMap<String, SubagentScope>,
    /// The last reply of each Subagent to what it was last asked.
    last_replies: HashMap<SubagentScope, String>,
    /// Each Subagent that has started or finished, in the order the log first tells of it.
    tracked: Vec<Tracked>,
    /// The tool calls of the commands the user ran, in the whole session.
    user_calls: HashSet<String>,
}

/// Where a Subagent is in its work.
struct Tracked {
    subagent: SubagentScope,
    /// The scope that started it.
    starter: Option<SubagentScope>,
    state: State,
}

#[derive(Clone, Copy, PartialEq)]
enum State {
    /// It has started and never finished.
    Running,
    /// It has finished, and done nothing since. It may be sent more work.
    Finished,
    /// Work since it finished that no reply has ended.
    Working,
    /// Work since it finished that ends, so far, with a reply that asks for no tool.
    Replied,
}

impl Mapper {
    fn record(&mut self, record: &Record, later: &[Record]) {
        let scope = self.scope(record);
        if let Some(scope) = &scope {
            // A new task, which the reply to the one before says nothing about.
            if record.kind == "user.message" && is_from_agent(record) {
                self.last_replies.remove(scope);
            }
            self.follow_finished(record, scope);
        }
        match record.kind.as_str() {
            "user.message" => self.user_message(record, scope),
            "assistant.message" => self.assistant_message(record, scope),
            "assistant.turn_end" => {
                if let Some(subagent) = &scope {
                    self.more_work_ended(record, subagent, later);
                } else if self.answered {
                    if self.is_sent_back(later) {
                        // The next call of the model may fail before it says anything.
                        self.answered = false;
                    } else {
                        self.finish_turn(record, TurnOutcome::Completed);
                    }
                }
            }
            // The hook of a stop that ended the Turn blocked it in vain.
            "hook.end" if scope.is_none() && self.turn_open => {
                self.stop_reasons
                    .extend(stop_reason(record).map(str::to_owned));
            }
            "tool.execution_start" | "tool.user_requested" => self.tool_started(record, scope),
            // Autopilot ends the Turn with a tool call rather than a reply.
            "session.task_complete" if scope.is_none() && ends_task(&record.data) => {
                self.answered = true;
            }
            "tool.execution_complete" => self.tool_finished(record, scope),
            "subagent.started" => self.subagent_started(record),
            // One with nothing new to report repeats the last: as its server ends, Copilot
            // cancels the Subagents that had already finished.
            "subagent.completed" if !self.has_nothing_new(record) => {
                let outcome = if record.data["cancelled"] == true {
                    SubagentOutcome::Stopped
                } else {
                    SubagentOutcome::Completed
                };
                self.finish_from_record(record, outcome);
            }
            "subagent.failed" => {
                let error = record.text("error").unwrap_or_default().to_owned();
                self.finish_from_record(record, SubagentOutcome::Failed { error });
            }
            "abort" if scope.is_none() => self.finish_turn(record, TurnOutcome::Interrupted),
            "session.error" if scope.is_none() && !self.carries_on(later) => {
                let error = record.text("message").unwrap_or_default().to_owned();
                self.finish_turn(record, TurnOutcome::Failed { error });
            }
            "session.shutdown" => self.process_ended(record),
            "session.resume"
                if record.data["sessionWasActive"] != true
                    && record.data["continuePendingWork"] != true =>
            {
                self.process_ended(record);
            }
            "session.model_change" if scope.is_none() => {
                if let Some(model) = record.text("newModel") {
                    let kind = EventKind::ModelChanged {
                        model: model.to_owned(),
                        effort: record.text("reasoningEffort").map(str::to_owned),
                    };
                    self.emit(record, None, kind);
                }
            }
            // Everything else describes the Harness's own state rather than the conversation.
            _ => {}
        }
    }

    /// The Subagent a record belongs to. Older sessions name it by the tool call that
    /// started it.
    fn scope(&self, record: &Record) -> Option<SubagentScope> {
        if let Some(agent) = &record.agent_id {
            return Some(SubagentScope::new(agent.clone()));
        }
        let call = record.text("parentToolCallId")?;
        let known = self.subagents.get(call).cloned();
        Some(known.unwrap_or_else(|| SubagentScope::new(call)))
    }

    fn emit(&mut self, record: &Record, scope: Option<SubagentScope>, kind: EventKind) {
        let mut event = Event::new(kind).with_anchor(Anchor::copilot_event_id(record.id.clone()));
        event.scope = scope;
        let timestamp = record.timestamp();
        self.events
            .push((self.index, SessionEvent { timestamp, event }));
    }

    fn start_turn(&mut self, record: &Record) {
        if !self.turn_open {
            self.turn_open = true;
            self.emit(
                record,
                None,
                EventKind::TurnStarted {
                    cause: TurnCause::Message,
                },
            );
        }
        self.answered = false;
    }

    fn finish_turn(&mut self, record: &Record, outcome: TurnOutcome) {
        if self.turn_open {
            self.turn_open = false;
            self.answered = false;
            self.stop_reasons.clear();
            self.emit(record, None, EventKind::TurnFinished { outcome });
        }
    }

    /// A process that ended or took the session over left no Subagent and no Turn running.
    fn process_ended(&mut self, record: &Record) {
        let unfinished: Vec<_> = self
            .tracked
            .iter()
            .filter(|tracked| tracked.state != State::Finished)
            .map(|tracked| (tracked.subagent.clone(), tracked.starter.clone()))
            .collect();
        for (subagent, starter) in unfinished {
            self.finish_subagent(record, subagent, starter, SubagentOutcome::Stopped);
        }
        self.finish_turn(record, TurnOutcome::Interrupted);
    }

    fn user_message(&mut self, record: &Record, scope: Option<SubagentScope>) {
        if scope.is_none() {
            // What Copilot puts in the user's place is not shown as their message.
            if !is_from_user(record) {
                return;
            }
            let said = |reason: &String| passes_on(record, reason);
            if let Some(index) = self.stop_reasons.iter().position(said) {
                self.stop_reasons.remove(index);
                return;
            }
            // A message that found the agent idle ends a Turn that never said it ended.
            if record.data["delivery"] == "idle" {
                self.finish_turn(record, TurnOutcome::Interrupted);
            }
            self.start_turn(record);
        } else if !is_from_user(record) && !is_from_agent(record) {
            return;
        }
        let mut content = Vec::new();
        if let Some(text) = record.text("content") {
            let text = if scope.is_none() {
                instructions::strip_prompt_block_str(text)
            } else {
                text
            };
            if !text.is_empty() {
                content.push(ContentBlock::text(text));
            }
        }
        let attachments = record.data["attachments"].as_array();
        content.extend(attachments.into_iter().flatten().map(attachment));
        let kind = EventKind::UserMessage {
            command_id: None,
            content,
        };
        self.emit(record, scope, kind);
    }

    fn assistant_message(&mut self, record: &Record, scope: Option<SubagentScope>) {
        let id = record.text("messageId").unwrap_or(&record.id);
        if scope.is_none() {
            self.start_turn(record);
            self.answered = asks_for_no_tool(record);
            self.originating_message = record.text("originatingMessageId").map(str::to_owned);
        }
        if let Some(delta) = record.text("reasoningText") {
            let reasoning_id = ReasoningId::new(id);
            let kinds = [
                EventKind::ReasoningStarted {
                    reasoning_id: reasoning_id.clone(),
                },
                EventKind::ReasoningDelta {
                    reasoning_id: reasoning_id.clone(),
                    delta: delta.to_owned(),
                },
                EventKind::ReasoningFinished { reasoning_id },
            ];
            for kind in kinds {
                self.emit(record, scope.clone(), kind);
            }
        }
        // A message that only asks for tools often holds nothing but newlines.
        if let Some(delta) = record
            .text("content")
            .filter(|text| !text.trim().is_empty())
        {
            if let Some(scope) = &scope {
                self.last_replies.insert(scope.clone(), delta.to_owned());
            }
            let message_id = MessageId::new(id);
            let kinds = [
                EventKind::AssistantMessageStarted {
                    message_id: message_id.clone(),
                },
                EventKind::AssistantTextDelta {
                    message_id: message_id.clone(),
                    delta: delta.to_owned(),
                },
                EventKind::AssistantMessageFinished { message_id },
            ];
            for kind in kinds {
                self.emit(record, scope.clone(), kind);
            }
        }
    }

    /// Whether the agent, having stopped, goes on before anything else happens: by itself, as
    /// after a reply that the output limit cut off, or because autopilot, as its task isn't
    /// finished, or a stop hook told it to. Copilot ignores a stop hook that has blocked too
    /// often, so what it said has to follow.
    fn is_sent_back(&self, later: &[Record]) -> bool {
        let mut reasons: Vec<&str> = self.stop_reasons.iter().map(String::as_str).collect();
        for record in self.top_level(later) {
            match record.kind.as_str() {
                "hook.end" => reasons.extend(stop_reason(record)),
                "user.message" if record.data["isAutopilotContinuation"] == true => return true,
                "user.message" if reasons.iter().any(|reason| passes_on(record, reason)) => {
                    return true;
                }
                // One that steers the agent can come before what the hook said, and only the
                // reply tells it from one that waited for the agent to stop.
                "user.message"
                    if is_from_user(record)
                        && (reasons.is_empty() || record.data["delivery"] == "idle") =>
                {
                    return false;
                }
                "assistant.message" => {
                    let originating_message = record.text("originatingMessageId");
                    return !reasons.is_empty()
                        && originating_message.is_some()
                        && originating_message == self.originating_message.as_deref();
                }
                // Copilot counts the calls of the model that answer one message from 0, and
                // starts again when it wakes the agent for background work.
                "assistant.turn_start" if record.text("turnId").is_some_and(|id| id != "0") => {
                    return true;
                }
                "tool.execution_start" | "abort" | "session.shutdown" | "session.resume" => {
                    return false;
                }
                _ => {}
            }
        }
        false
    }

    /// Whether the agent goes on after an error, as it does after a rate limit that Copilot gets
    /// around by changing model, before anything else starts or ends its process.
    fn carries_on(&self, later: &[Record]) -> bool {
        self.top_level(later)
            .find_map(|record| match record.kind.as_str() {
                "assistant.message" | "tool.execution_start" => Some(true),
                "abort" | "session.shutdown" | "session.resume" => Some(false),
                // One that steers joins the call that recovers. One that waited for the agent
                // to stop came after the error ended its work.
                "user.message"
                    if is_from_user(record)
                        && matches!(record.text("delivery"), Some("idle" | "queued")) =>
                {
                    Some(false)
                }
                _ => None,
            })
            .unwrap_or(false)
    }

    /// The records that belong to no Subagent and to no command the user ran.
    fn top_level<'a>(&self, records: &'a [Record]) -> impl Iterator<Item = &'a Record> {
        records.iter().filter(|record| {
            record.agent_id.is_none()
                && record.text("parentToolCallId").is_none()
                && !self.is_user_call(record)
        })
    }

    /// Whether a `tool.*` record is about a command the user ran.
    fn is_user_call(&self, record: &Record) -> bool {
        record
            .text("toolCallId")
            .is_some_and(|call| self.user_calls.contains(call))
    }

    fn tool_started(&mut self, record: &Record, scope: Option<SubagentScope>) {
        let Some(call) = record.text("toolCallId") else {
            return;
        };
        if scope.is_none() && !self.is_user_call(record) {
            self.start_turn(record);
        }
        // A command the user ran may be followed by its `execution_start` too.
        if self.calls.insert(call.to_owned(), scope.clone()).is_some() {
            return;
        }
        let name = record.text("toolName").unwrap_or_default();
        let input = record.data["arguments"].clone();
        if let Some(prompt) = input["prompt"].as_str() {
            self.prompts.insert(call.to_owned(), prompt.to_owned());
        }
        // An MCP tool can use the same field names for anything, so only its name is a title.
        let (tool_kind, title) = if record.text("mcpToolName").is_some() {
            (ToolKind::Mcp, name.to_owned())
        } else {
            (tools::kind(name), tools::title(name, &input))
        };
        let kind = EventKind::ToolCallStarted {
            call_id: ToolCallId::new(call),
            tool_name: name.to_owned(),
            tool_kind,
            input,
            title,
        };
        self.emit(record, scope, kind);
    }

    fn tool_finished(&mut self, record: &Record, scope: Option<SubagentScope>) {
        let Some(call) = record.text("toolCallId") else {
            return;
        };
        let call_id = ToolCallId::new(call);
        let (status, output) = if record.data["success"] == true {
            let output = &record.data["result"]["content"];
            (ToolCallStatus::Completed, output)
        } else {
            let output = &record.data["error"]["message"];
            (ToolCallStatus::Failed, output)
        };
        let output = output.as_str().filter(|text| !text.is_empty());
        if let Some(delta) = output {
            let kind = EventKind::ToolOutputDelta {
                call_id: call_id.clone(),
                delta: delta.to_owned(),
            };
            self.emit(record, scope.clone(), kind);
        }
        let kind = EventKind::ToolCallFinished {
            call_id,
            status,
            result: output.map(|text| json!(text)),
            images: Vec::new(),
        };
        self.emit(record, scope, kind);
    }

    /// The Subagent that a `subagent.*` record is about.
    fn subagent(record: &Record) -> Option<SubagentScope> {
        record
            .agent_id
            .as_deref()
            .or_else(|| record.text("toolCallId"))
            .map(SubagentScope::new)
    }

    /// The scope that started the Subagent of a `subagent.*` record.
    fn starter(&self, record: &Record) -> Option<SubagentScope> {
        let call = record.text("toolCallId")?;
        match self.calls.get(call) {
            Some(scope) => scope.clone(),
            None => record.text("parentId").map(SubagentScope::new),
        }
    }

    fn subagent_started(&mut self, record: &Record) {
        let Some(subagent) = Self::subagent(record) else {
            return;
        };
        let call = record.text("toolCallId");
        if let Some(call) = call {
            self.subagents.insert(call.to_owned(), subagent.clone());
        }
        let starter = self.starter(record);
        self.track(subagent.clone(), starter.clone(), State::Running);
        let kind = EventKind::SubagentStarted {
            subagent,
            call_id: call.map(ToolCallId::new),
            description: record
                .text("agentDescription")
                .or_else(|| record.text("agentDisplayName"))
                .unwrap_or_default()
                .to_owned(),
            agent_type: record
                .text("agentType")
                .or_else(|| record.text("agentName"))
                .map(str::to_owned),
            prompt: call.and_then(|call| self.prompts.get(call).cloned()),
        };
        self.emit(record, starter, kind);
    }

    /// Finishes the Subagent of a `subagent.*` record.
    fn finish_from_record(&mut self, record: &Record, outcome: SubagentOutcome) {
        let Some(subagent) = Self::subagent(record) else {
            return;
        };
        let starter = self.starter(record);
        self.finish_subagent(record, subagent, starter, outcome);
    }

    fn finish_subagent(
        &mut self,
        record: &Record,
        subagent: SubagentScope,
        starter: Option<SubagentScope>,
        outcome: SubagentOutcome,
    ) {
        self.track(subagent.clone(), starter.clone(), State::Finished);
        let kind = EventKind::SubagentFinished {
            result: self.last_replies.get(&subagent).cloned(),
            subagent,
            outcome,
        };
        self.emit(record, starter, kind);
    }

    /// Where in `tracked` a Subagent is.
    fn position(&self, subagent: &SubagentScope) -> Option<usize> {
        self.tracked
            .iter()
            .position(|tracked| tracked.subagent == *subagent)
    }

    /// Notes where a Subagent now is, keeping its place in the order.
    fn track(&mut self, subagent: SubagentScope, starter: Option<SubagentScope>, state: State) {
        let position = self.position(&subagent);
        let tracked = Tracked {
            subagent,
            starter,
            state,
        };
        match position {
            Some(position) => self.tracked[position] = tracked,
            None => self.tracked.push(tracked),
        }
    }

    /// Whether the Subagent of a `subagent.*` record has done nothing since it last finished.
    fn has_nothing_new(&self, record: &Record) -> bool {
        Self::subagent(record)
            .and_then(|subagent| self.position(&subagent))
            .is_some_and(|position| self.tracked[position].state == State::Finished)
    }

    /// Notes what a Subagent does after it has finished.
    fn follow_finished(&mut self, record: &Record, subagent: &SubagentScope) {
        let Some(position) = self.position(subagent) else {
            return;
        };
        let tracked = &mut self.tracked[position];
        if tracked.state == State::Running {
            return;
        }
        tracked.state = match record.kind.as_str() {
            "assistant.message" if asks_for_no_tool(record) => State::Replied,
            // A call's completion alone can be of work from before.
            "user.message" | "assistant.message" | "tool.execution_start" => State::Working,
            // Another call of the model, so the reply before it wasn't the last word.
            "assistant.turn_start" if tracked.state == State::Replied => State::Working,
            _ => return,
        };
    }

    /// Copilot logs no `subagent.completed` for the further work that a finished Subagent is
    /// sent, so that work finishes with a reply the Subagent doesn't go on from.
    fn more_work_ended(&mut self, record: &Record, subagent: &SubagentScope, later: &[Record]) {
        let Some(position) = self.position(subagent) else {
            return;
        };
        let tracked = &self.tracked[position];
        if tracked.state == State::Replied && !self.subagent_is_sent_back(subagent, later) {
            let starter = tracked.starter.clone();
            self.finish_subagent(
                record,
                subagent.clone(),
                starter,
                SubagentOutcome::Completed,
            );
        }
    }

    /// Whether a Subagent that stopped goes on by itself, after a reply that the output limit
    /// cut off, or because a `subagentStop` hook told it to.
    fn subagent_is_sent_back(&self, subagent: &SubagentScope, later: &[Record]) -> bool {
        later
            .iter()
            .filter(|record| self.scope(record).as_ref() == Some(subagent))
            .find_map(|record| match record.kind.as_str() {
                // The next call of the model counts on, where new work counts from 0 again.
                "assistant.turn_start" => Some(record.text("turnId").is_some_and(|id| id != "0")),
                // What a hook said is from the system, and a task is from an agent.
                "user.message" => Some(record.text("source") == Some("system")),
                _ => None,
            })
            .unwrap_or(false)
    }
}

/// Whether an `assistant.message` asks for no tool, so that nothing but being sent back to
/// work makes another call of the model follow it.
fn asks_for_no_tool(record: &Record) -> bool {
    record.data["toolRequests"]
        .as_array()
        .is_none_or(Vec::is_empty)
}

/// What a stop hook that blocked the agent's stop told it to go on with.
fn stop_reason(record: &Record) -> Option<&str> {
    let output = &record.data["output"];
    if record.data["hookType"] != "agentStop" || output["decision"] != "block" {
        return None;
    }
    output["reason"]
        .as_str()
        .filter(|reason| !reason.is_empty())
}

/// Whether a `user.message` is Copilot passing on what a stop hook said. Nothing but its text
/// tells it from one the user queued.
fn passes_on(record: &Record, reason: &str) -> bool {
    record.data["content"] == reason && record.data["delivery"] != "idle"
}

/// Whether a `session.task_complete` ends the work, rather than rejecting the completion so
/// that the agent carries on. Older events have no `outcome`.
fn ends_task(data: &Value) -> bool {
    match data["outcome"].as_str() {
        Some(outcome) => matches!(outcome, "completed" | "blocked"),
        None => data["success"] != false,
    }
}

/// Whether a `user.message` is the user's own, by the rule Copilot's timeline
/// shows messages by. The rest are prompts it puts in their place, such as a skill's text or
/// one agent's message to another.
fn is_from_user(record: &Record) -> bool {
    if record.data["isAutopilotContinuation"] == true {
        return false;
    }
    match record.text("source") {
        None | Some("user" | "pr_auto" | "pr_auto_initial" | "pr_changed") => true,
        Some(source) => ["command-", "schedule-", "autopilot-"]
            .iter()
            .any(|prefix| source.starts_with(prefix)),
    }
}

/// Whether a `user.message` comes from another agent, as the task of a Subagent does.
fn is_from_agent(record: &Record) -> bool {
    record
        .text("source")
        .is_some_and(|source| source.starts_with("agent-"))
}

/// A file or other thing the user attached.
fn attachment(value: &Value) -> ContentBlock {
    let path = match value["type"].as_str() {
        Some("file" | "directory") => value["path"].as_str(),
        _ => None,
    };
    ContentBlock::attachment(match path {
        Some(path) => Attachment::path(path),
        None => match value["mimeType"].as_str() {
            Some(media_type) => Attachment::native_with_media_type(media_type, value.clone()),
            None => Attachment::native(value.clone()),
        },
    })
}
