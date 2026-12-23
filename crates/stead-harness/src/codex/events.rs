//! Turns a session's records into Harness events.
//!
//! The conversation is in `event_msg` records: a recent Codex writes each message once it is
//! complete, as an `item_completed`, and an older one as `user_message`, `agent_message` and
//! `agent_reasoning`. Tool calls and their results are the model's own, in `response_item`
//! records, which every Codex writes. The other records feed the model or Codex itself.

use std::collections::BTreeSet;

use serde_json::{Value, json};

use super::rollout::{Record, Rollout};
use super::tools;
use crate::claude::tools::output_text;
use crate::command::{Attachment, ContentBlock};
use crate::event::{
    Anchor, Event, EventKind, MessageId, PlanContent, ReasoningId, SubagentOutcome, SubagentScope,
    ToolCallId, ToolCallStatus, TurnOutcome,
};
use crate::reader::SessionEvent;

/// The events of one session's records, without its Subagents.
pub(super) fn map(records: &[Record]) -> Vec<SessionEvent> {
    let mut mapper = Mapper {
        failed: records.iter().filter_map(failed_call).collect(),
        events: Vec::new(),
        turns: Vec::new(),
        in_turn: false,
    };
    for record in records {
        mapper.record(record);
    }
    mapper.events
}

struct Mapper {
    /// The calls that a record says failed.
    failed: BTreeSet<String>,
    events: Vec<SessionEvent>,
    /// Where in `events` each Turn starts, for a rollback.
    turns: Vec<usize>,
    in_turn: bool,
}

impl Mapper {
    fn emit(&mut self, record: &Record, kind: EventKind) {
        let anchor = Anchor::codex_ordinal(record.ordinal.to_string());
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
        let text = |key: &str| event[key].as_str().unwrap_or_default().to_owned();
        match event["type"].as_str().unwrap_or_default() {
            "task_started" | "turn_started" => {
                self.turns.push(self.events.len());
                self.in_turn = true;
                self.emit(record, EventKind::TurnStarted);
            }
            "task_complete" | "turn_complete" => {
                let outcome = match event["error"]["message"].as_str() {
                    Some(error) => TurnOutcome::Failed {
                        error: error.to_owned(),
                    },
                    None => TurnOutcome::Completed,
                };
                self.finish_turn(record, outcome);
            }
            "turn_aborted" => self.finish_turn(record, TurnOutcome::Interrupted),
            "thread_rolled_back" => {
                let dropped = event["num_turns"].as_u64().unwrap_or_default();
                let dropped = usize::try_from(dropped).unwrap_or(usize::MAX);
                let kept = self.turns.len().saturating_sub(dropped);
                if let Some(&start) = self.turns.get(kept) {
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
                let id = format!("codex-{}", record.ordinal);
                self.assistant(record, &id, &text("message"));
            }
            "agent_reasoning" | "agent_reasoning_raw_content" => {
                let id = format!("codex-{}", record.ordinal);
                self.reasoning(record, &id, &text("text"));
            }
            "item_completed" => self.item(record, &event["item"]),
            _ => {}
        }
    }

    fn finish_turn(&mut self, record: &Record, outcome: TurnOutcome) {
        self.in_turn = false;
        self.emit(record, EventKind::TurnFinished { outcome });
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
            self.turns.push(self.events.len());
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
                .map_or_else(|| format!("codex-{}", record.ordinal), str::to_owned)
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
        let failed =
            self.failed.contains(call_id) || output.is_some_and(tools::exited_with_an_error);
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

/// A Subagent as its parent's events show it: that it started, its conversation in its scope
/// and, once its last Turn is over, how it ended.
pub(super) fn subagent(
    parent: &[Record],
    child: &Rollout,
    conversation: Vec<SessionEvent>,
) -> Vec<SessionEvent> {
    let id = &child.meta.id;
    let scope = SubagentScope::new(id);
    let anchor = |ordinal: u64| Anchor::codex_ordinal(format!("{id}/{ordinal}"));
    let (call_id, prompt) = spawn(parent, id);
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
        event: Event::new(started).with_anchor(anchor(child.meta.ordinal)),
    }];
    for mut event in conversation {
        // The Turns of a Subagent are not the Thread's.
        let own = event.event.scope.is_none();
        if own
            && matches!(
                event.event.kind,
                EventKind::TurnStarted | EventKind::TurnFinished { .. }
            )
        {
            continue;
        }
        if own {
            event.event.scope = Some(scope.clone());
        }
        // A Subagent's Subagent already has its own id in its anchors.
        if let Some(anchor) = &mut event.event.anchor
            && !anchor.value.contains('/')
        {
            anchor.value = format!("{id}/{}", anchor.value);
        }
        events.push(event);
    }
    if let Some((record, outcome, result)) = ending(&child.records) {
        let finished = EventKind::SubagentFinished {
            subagent: scope,
            outcome,
            result,
        };
        events.push(SessionEvent {
            timestamp: record.timestamp,
            event: Event::new(finished).with_anchor(anchor(record.ordinal)),
        });
    }
    events
}

/// The call that started the Subagent `child`, and what it asked, where the parent says.
fn spawn(parent: &[Record], child: &str) -> (Option<ToolCallId>, Option<String>) {
    let mut call_id = None;
    let mut prompt = None;
    for record in parent {
        let payload = &record.payload;
        let item = &payload["item"];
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
            _ => continue,
        };
        call_id = id.as_str().map(ToolCallId::new);
    }
    (call_id, prompt)
}

/// How a Subagent's last Turn ended and what it reported, or `None` while one is open.
fn ending(records: &[Record]) -> Option<(&Record, SubagentOutcome, Option<String>)> {
    let mut ending = None;
    for record in records.iter().filter(|record| record.kind == "event_msg") {
        let event = &record.payload;
        let result = event["last_agent_message"].as_str().map(str::to_owned);
        ending = match event["type"].as_str().unwrap_or_default() {
            "task_started" | "turn_started" => None,
            "task_complete" | "turn_complete" => {
                let outcome = match event["error"]["message"].as_str() {
                    Some(error) => SubagentOutcome::Failed {
                        error: error.to_owned(),
                    },
                    None => SubagentOutcome::Completed,
                };
                Some((record, outcome, result))
            }
            "turn_aborted" => Some((record, SubagentOutcome::Stopped, None)),
            _ => continue,
        };
    }
    ending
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
