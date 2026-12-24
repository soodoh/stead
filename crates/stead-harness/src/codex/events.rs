//! Turns a session's records into Harness events.
//!
//! The conversation is in `event_msg` records: a recent Codex writes each message once it is
//! complete, as an `item_completed`, and an older one as `user_message`, `agent_message` and
//! `agent_reasoning`. Tool calls and their results are the model's own, in `response_item`
//! records, which every Codex writes. The other records feed the model or Codex itself.

use std::collections::BTreeSet;
use std::ops::Range;

use serde_json::{Value, json};

use super::rollout::{Record, Rollout};
use super::tools;
use crate::command::{Attachment, ContentBlock};
use crate::event::{
    Anchor, Event, EventKind, MessageId, PlanContent, ReasoningId, SubagentOutcome, SubagentScope,
    ToolCallId, ToolCallStatus, TurnOutcome,
};
use crate::reader::SessionEvent;
use crate::tool_output::output_text;

/// One session's records as events, without its Subagents.
pub(super) struct Mapped {
    pub(super) events: Vec<SessionEvent>,
    /// The ordinals of the records that a rollback dropped.
    pub(super) rolled_back: Vec<Range<u64>>,
}

pub(super) fn map(records: &[Record]) -> Mapped {
    let mut mapper = Mapper {
        failed: records.iter().filter_map(failed_call).collect(),
        events: Vec::new(),
        turns: Vec::new(),
        rolled_back: Vec::new(),
        in_turn: false,
    };
    for record in records {
        mapper.record(record);
    }
    Mapped {
        events: mapper.events,
        rolled_back: mapper.rolled_back,
    }
}

struct Mapper {
    /// The calls that a record says failed.
    failed: BTreeSet<String>,
    events: Vec<SessionEvent>,
    /// Where in `events` each Turn starts, and the ordinal of the record that starts it.
    turns: Vec<(usize, u64)>,
    rolled_back: Vec<Range<u64>>,
    in_turn: bool,
}

impl Mapper {
    fn emit(&mut self, record: &Record, kind: EventKind) {
        let anchor = Anchor::codex_ordinal(record.place());
        self.events.push(SessionEvent {
            timestamp: record.timestamp,
            event: Event::new(kind).with_anchor(anchor),
        });
    }

    fn record(&mut self, record: &Record) {
        let payload = &record.payload;
        match record.kind.as_str() {
            "event_msg" => self.event(record, payload),
            "response_item" => self.response(record, payload),
            _ => {}
        }
    }

    fn event(&mut self, record: &Record, event: &Value) {
        match turn_boundary(event) {
            Some(TurnBoundary::Start) => {
                // Codex never ended the open Turn, as when its process died.
                if self.in_turn {
                    let outcome = TurnOutcome::Interrupted;
                    self.emit(record, EventKind::TurnFinished { outcome });
                }
                self.turns.push((self.events.len(), record.ordinal));
                self.in_turn = true;
                return self.emit(record, EventKind::TurnStarted);
            }
            Some(TurnBoundary::End(outcome)) => {
                // A fork made in the middle of a Turn can say that the Turn was aborted without
                // showing it.
                if std::mem::take(&mut self.in_turn) {
                    self.emit(record, EventKind::TurnFinished { outcome });
                }
                return;
            }
            None => {}
        }
        let text = |key: &str| event[key].as_str().unwrap_or_default().to_owned();
        match event["type"].as_str().unwrap_or_default() {
            "thread_rolled_back" => {
                let dropped = event["num_turns"].as_u64().unwrap_or_default();
                let dropped = usize::try_from(dropped).unwrap_or(usize::MAX);
                let kept = self.turns.len().saturating_sub(dropped);
                if let Some(&(start, ordinal)) = self.turns.get(kept) {
                    self.rolled_back.push(ordinal..record.ordinal);
                    self.events.truncate(start);
                    self.turns.truncate(kept);
                    self.in_turn = false;
                }
            }
            "user_message" => {
                let urls = |key: &str| event[key].as_array().into_iter().flatten();
                let mut content = vec![ContentBlock::text(text("message"))];
                content.extend(urls("images").map(|url| image(json!({"image_url": url}))));
                content.extend(
                    urls("local_images")
                        .filter_map(Value::as_str)
                        .map(|path| ContentBlock::attachment(Attachment::path(path))),
                );
                self.user_message(record, content);
            }
            "agent_message" => {
                let id = format!("codex-{}", record.place());
                self.assistant(record, &id, &text("message"));
            }
            "agent_reasoning" | "agent_reasoning_raw_content" => {
                let id = format!("codex-{}", record.place());
                self.reasoning(record, &id, &text("text"));
            }
            "item_completed" => self.item(record, &event["item"]),
            _ => {}
        }
    }

    fn item(&mut self, record: &Record, item: &Value) {
        let id = item["id"].as_str().unwrap_or_default();
        let joined = |key: &str| {
            let parts = item[key].as_array().into_iter().flatten();
            let parts: Vec<&str> = parts.filter_map(Value::as_str).collect();
            parts.join("\n\n")
        };
        match item["type"].as_str().unwrap_or_default() {
            "UserMessage" => {
                let blocks = item["content"].as_array().into_iter().flatten();
                let content = blocks.filter_map(user_block).collect();
                self.user_message(record, content);
            }
            "AgentMessage" => {
                let blocks = item["content"].as_array().into_iter().flatten();
                let text: String = blocks.filter_map(|block| block["text"].as_str()).collect();
                self.assistant(record, id, &text);
            }
            "Reasoning" => {
                let mut text = joined("summary_text");
                if text.is_empty() {
                    text = joined("raw_content");
                }
                self.reasoning(record, id, &text);
            }
            // The model's own commands are its tool calls. One the user ran with `!` is only
            // here.
            "CommandExecution" if item["source"] == "user_shell" => {
                let input = json!({"command": item["command"]});
                self.call(record, Some(id), "user_shell".to_owned(), input);
                let output = item["aggregated_output"].as_str().unwrap_or_default();
                self.result(record, id, Some(Value::String(output.to_owned())));
            }
            "Plan" => {
                if let Some(text) = item["text"].as_str() {
                    let plan = PlanContent::Markdown {
                        text: text.to_owned(),
                    };
                    self.emit(record, EventKind::PlanUpdated { plan });
                }
            }
            _ => {}
        }
    }

    fn user_message(&mut self, record: &Record, content: Vec<ContentBlock>) {
        // A rollout without Turn records still rolls back by the user's messages.
        if !self.in_turn {
            self.turns.push((self.events.len(), record.ordinal));
        }
        let command_id = None;
        self.emit(
            record,
            EventKind::UserMessage {
                command_id,
                content,
            },
        );
    }

    fn assistant(&mut self, record: &Record, id: &str, text: &str) {
        let message_id = MessageId::new(id);
        self.emit(
            record,
            EventKind::AssistantMessageStarted {
                message_id: message_id.clone(),
            },
        );
        self.emit(
            record,
            EventKind::AssistantTextDelta {
                message_id: message_id.clone(),
                delta: text.to_owned(),
            },
        );
        self.emit(record, EventKind::AssistantMessageFinished { message_id });
    }

    fn reasoning(&mut self, record: &Record, id: &str, text: &str) {
        // Reasoning that the model kept to itself is only encrypted.
        if text.is_empty() {
            return;
        }
        let reasoning_id = ReasoningId::new(id);
        self.emit(
            record,
            EventKind::ReasoningStarted {
                reasoning_id: reasoning_id.clone(),
            },
        );
        self.emit(
            record,
            EventKind::ReasoningDelta {
                reasoning_id: reasoning_id.clone(),
                delta: text.to_owned(),
            },
        );
        self.emit(record, EventKind::ReasoningFinished { reasoning_id });
    }

    /// A record of what the model wrote or was told.
    fn response(&mut self, record: &Record, item: &Value) {
        let call_id = item["call_id"].as_str();
        let own_id = || {
            item["id"]
                .as_str()
                .map_or_else(|| format!("codex-{}", record.place()), str::to_owned)
        };
        match item["type"].as_str().unwrap_or_default() {
            "function_call" => {
                let arguments = item["arguments"].as_str().unwrap_or_default();
                let input = serde_json::from_str(arguments)
                    .unwrap_or_else(|_| Value::String(arguments.to_owned()));
                let name = tools::name(&item["name"], &item["namespace"]);
                self.call(record, call_id, name, input);
            }
            "custom_tool_call" => {
                let name = tools::name(&item["name"], &item["namespace"]);
                self.call(record, call_id, name, item["input"].clone());
            }
            "local_shell_call" => {
                let id = call_id.map_or_else(own_id, str::to_owned);
                self.call(
                    record,
                    Some(&id),
                    "local_shell".to_owned(),
                    item["action"].clone(),
                );
            }
            "tool_search_call" => {
                let input = item["arguments"].clone();
                self.call(record, call_id, "tool_search".to_owned(), input);
            }
            // These run at the provider, which reports only that they ran.
            kind @ ("web_search_call" | "image_generation_call") => {
                let id = own_id();
                let (name, input) = if kind == "web_search_call" {
                    ("web_search", item["action"].clone())
                } else {
                    (
                        "image_generation",
                        json!({"prompt": item["revised_prompt"]}),
                    )
                };
                self.call(record, Some(&id), name.to_owned(), input);
                self.result(record, &id, None);
            }
            "function_call_output" | "custom_tool_call_output" => {
                if let Some(id) = call_id {
                    let output = output_text(&item["output"]);
                    self.result(record, id, Some(Value::String(output)));
                }
            }
            "tool_search_output" => {
                if let Some(id) = call_id {
                    self.result(record, id, Some(item["tools"].clone()));
                }
            }
            _ => {}
        }
    }

    fn call(&mut self, record: &Record, call_id: Option<&str>, name: String, input: Value) {
        let Some(call_id) = call_id else {
            return;
        };
        let kind = EventKind::ToolCallStarted {
            call_id: ToolCallId::new(call_id),
            tool_kind: tools::kind(&name),
            title: tools::title(&name, &input),
            tool_name: name,
            input,
        };
        self.emit(record, kind);
    }

    fn result(&mut self, record: &Record, call_id: &str, result: Option<Value>) {
        let output = result.as_ref().and_then(Value::as_str);
        let failed = self.failed.contains(call_id) || output.is_some_and(tools::says_it_failed);
        let status = if failed {
            ToolCallStatus::Failed
        } else {
            ToolCallStatus::Completed
        };
        let call_id = ToolCallId::new(call_id);
        if let Some(delta) = output.filter(|output| !output.is_empty()) {
            let delta = delta.to_owned();
            let call_id = call_id.clone();
            self.emit(record, EventKind::ToolOutputDelta { call_id, delta });
        }
        self.emit(
            record,
            EventKind::ToolCallFinished {
                call_id,
                status,
                result,
            },
        );
    }
}

fn image(block: Value) -> ContentBlock {
    ContentBlock::attachment(Attachment::native(block))
}

/// One block of a user message item.
fn user_block(block: &Value) -> Option<ContentBlock> {
    match block["type"].as_str()? {
        "text" => Some(ContentBlock::text(block["text"].as_str()?)),
        "local_image" => Some(ContentBlock::attachment(Attachment::path(
            block["path"].as_str()?,
        ))),
        "image" => Some(image(block.clone())),
        // Skills and mentions only point at what the text already names.
        _ => None,
    }
}

/// The id of the call that `record` says failed, if it says that about one.
fn failed_call(record: &Record) -> Option<String> {
    if record.kind != "event_msg" {
        return None;
    }
    let event = &record.payload;
    let (id, failed) = match event["type"].as_str()? {
        "item_completed" => {
            let item = &event["item"];
            let status = item["status"].as_str();
            (&item["id"], matches!(status, Some("failed" | "declined")))
        }
        "patch_apply_end" => (&event["call_id"], event["success"] == false),
        "mcp_tool_call_end" => {
            let result = &event["result"];
            let failed = !result["Err"].is_null() || result["Ok"]["isError"] == true;
            (&event["call_id"], failed)
        }
        _ => return None,
    };
    failed.then(|| id.as_str().map(str::to_owned))?
}

/// A Subagent's conversation: its events in its scope, without Turns, which a Subagent has
/// none of. Those of its own Subagents keep their scopes.
pub(super) fn scoped(events: Vec<SessionEvent>, scope: &SubagentScope) -> Vec<SessionEvent> {
    events
        .into_iter()
        .filter_map(|mut event| {
            if event.event.scope.is_none() {
                if matches!(
                    event.event.kind,
                    EventKind::TurnStarted | EventKind::TurnFinished { .. }
                ) {
                    return None;
                }
                event.event.scope = Some(scope.clone());
            }
            Some(event)
        })
        .collect()
}

/// A Subagent as its parent's events show it: that it started and, once its last Turn is over,
/// how it ended. `conversation` is between them, unless the Subagent is `listed` as a session of
/// its own, which holds it instead.
pub(super) fn subagent(
    spawn: Option<Spawn>,
    child: &Rollout,
    conversation: Vec<SessionEvent>,
    listed: bool,
) -> Vec<SessionEvent> {
    let id = &child.meta.id;
    let scope = SubagentScope::new(id);
    let anchor = |place: &str| Anchor::codex_ordinal(format!("{id}/{place}"));
    let (call_id, prompt) = spawn.map_or((None, None), |spawn| (spawn.call_id, spawn.prompt));
    let first_message = || {
        conversation
            .iter()
            .find_map(|event| match &event.event.kind {
                EventKind::UserMessage { content, .. } => match content.first()? {
                    ContentBlock::Text { text } => Some(text.clone()),
                    _ => None,
                },
                _ => None,
            })
    };
    let started = EventKind::SubagentStarted {
        subagent: scope.clone(),
        call_id,
        description: child
            .meta
            .agent_name
            .clone()
            .unwrap_or_else(|| "subagent".to_owned()),
        agent_type: child.meta.agent_role.clone(),
        prompt: prompt.or_else(first_message),
    };
    let mut events = vec![SessionEvent {
        timestamp: child.meta.created_at,
        event: Event::new(started).with_anchor(anchor(&child.meta.first_place)),
    }];
    if !listed {
        for mut event in scoped(conversation, &scope) {
            // A Subagent's Subagent already has its own id in its anchors.
            if let Some(anchor) = &mut event.event.anchor
                && !anchor.value.contains('/')
            {
                anchor.value = format!("{id}/{}", anchor.value);
            }
            events.push(event);
        }
    }
    if let Some((record, outcome, result)) = ending(&child.records) {
        let finished = EventKind::SubagentFinished {
            subagent: scope,
            outcome,
            result,
        };
        events.push(SessionEvent {
            timestamp: record.timestamp,
            event: Event::new(finished).with_anchor(anchor(&record.place())),
        });
    }
    events
}

/// The call that started a Subagent, as its parent's records tell it.
pub(super) struct Spawn {
    /// The ordinal of the first record that names the Subagent.
    pub(super) ordinal: u64,
    call_id: Option<ToolCallId>,
    prompt: Option<String>,
}

/// Finds the call that started the Subagent `child`, where the parent says.
pub(super) fn spawn(parent: &[Record], child: &str) -> Option<Spawn> {
    let mut spawn: Option<Spawn> = None;
    for record in parent {
        let payload = &record.payload;
        let item = &payload["item"];
        let mut prompt = None;
        let id = match payload["type"].as_str().unwrap_or_default() {
            "item_completed" if item["tool"] == "spawn_agent" => {
                let receivers = item["receiver_thread_ids"].as_array();
                if !receivers.is_some_and(|ids| ids.iter().any(|id| id == child)) {
                    continue;
                }
                prompt = item["prompt"].as_str().map(str::to_owned);
                &item["id"]
            }
            "item_completed"
                if item["type"] == "SubAgentActivity"
                    && item["kind"] == "started"
                    && item["agent_thread_id"] == child =>
            {
                &item["id"]
            }
            "sub_agent_activity"
                if payload["kind"] == "started" && payload["agent_thread_id"] == child =>
            {
                &payload["event_id"]
            }
            // Older rollouts only name the Subagent in what `spawn_agent` returns.
            "function_call_output" if spawned_agent(&payload["output"]) == Some(child.into()) => {
                &payload["call_id"]
            }
            _ => continue,
        };
        let found = spawn.get_or_insert(Spawn {
            ordinal: record.ordinal,
            call_id: None,
            prompt: None,
        });
        found.call_id = id.as_str().map(ToolCallId::new).or(found.call_id.take());
        found.prompt = prompt.or(found.prompt.take());
    }
    spawn
}

/// The id of the agent that a `spawn_agent` output says it started.
fn spawned_agent(output: &Value) -> Option<String> {
    let output: Value = serde_json::from_str(output.as_str()?).ok()?;
    output["agent_id"].as_str().map(str::to_owned)
}

/// How a Subagent's last Turn ended and what it reported, or `None` while one is open.
fn ending(records: &[Record]) -> Option<(&Record, SubagentOutcome, Option<String>)> {
    let mut ending = None;
    for record in records.iter().filter(|record| record.kind == "event_msg") {
        let event = &record.payload;
        ending = match turn_boundary(event) {
            Some(TurnBoundary::Start) => None,
            Some(TurnBoundary::End(outcome)) => {
                let outcome = match outcome {
                    TurnOutcome::Completed => SubagentOutcome::Completed,
                    TurnOutcome::Failed { error } => SubagentOutcome::Failed { error },
                    TurnOutcome::Interrupted => SubagentOutcome::Stopped,
                };
                let result = event["last_agent_message"].as_str().map(str::to_owned);
                Some((record, outcome, result))
            }
            None => continue,
        };
    }
    ending
}

/// Where a Turn starts or ends.
pub(super) enum TurnBoundary {
    Start,
    End(TurnOutcome),
}

pub(super) fn turn_boundary(event: &Value) -> Option<TurnBoundary> {
    Some(match event["type"].as_str()? {
        "task_started" | "turn_started" => TurnBoundary::Start,
        "task_complete" | "turn_complete" => {
            TurnBoundary::End(match event["error"]["message"].as_str() {
                Some(error) => TurnOutcome::Failed {
                    error: error.to_owned(),
                },
                None => TurnOutcome::Completed,
            })
        }
        "turn_aborted" => TurnBoundary::End(TurnOutcome::Interrupted),
        _ => return None,
    })
}

/// Puts a Subagent's events among its parent's by their times. Each keeps its own order.
pub(super) fn merge(parent: Vec<SessionEvent>, subagent: Vec<SessionEvent>) -> Vec<SessionEvent> {
    let mut merged = Vec::with_capacity(parent.len() + subagent.len());
    let mut subagent = subagent.into_iter().peekable();
    for event in parent {
        while let Some(next) = subagent.next_if(|next| next.timestamp < event.timestamp) {
            merged.push(next);
        }
        merged.push(event);
    }
    merged.extend(subagent);
    merged
}
