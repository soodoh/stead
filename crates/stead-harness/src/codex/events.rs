//! Turns a session's records into Harness events.
//!
//! The conversation is in `event_msg` records: a recent Codex writes each message once it is
//! complete, as an `item_completed`, and an older one as `user_message`, `agent_message` and
//! `agent_reasoning`. Tool calls and their results are the model's own, in `response_item`
//! records, which every Codex writes. The other records feed the model or Codex itself.
//!
//! Codex marks where a Turn starts and ends since 0.100. In an older rollout each of the user's
//! messages starts a Turn, as in Codex's own `thread_history.rs`, and ends the one before it. Such
//! a Turn counts as completed, because the rollout doesn't tell how it ended unless the user
//! interrupted it.
//!
//! A rollback counts the prompts that the user saw, as Codex's TUI does. Core and app-server
//! also count the message that a `/review` leaves for the model.

use std::collections::{BTreeMap, BTreeSet};
use std::ops::Range;

use serde_json::{Value, json};

use super::rollout::{Record, Rollout};
use super::tools;
use crate::command::{Attachment, ContentBlock};
use crate::event::{
    Anchor, Event, EventKind, MessageId, PlanContent, ReasoningId, SubagentOutcome, SubagentScope,
    ToolCallId, ToolCallStatus, TurnCause, TurnOutcome,
};
use crate::instructions;
use crate::reader::SessionEvent;
use crate::tool_output::output_text;

/// One session's records as events, without its Subagents.
pub(super) struct Mapped {
    pub(super) events: Vec<SessionEvent>,
    /// The indices in `records` that a rollback dropped.
    pub(super) rolled_back: Vec<Range<usize>>,
}

pub(super) fn map(records: &[Record]) -> Mapped {
    let mut mapper = Mapper {
        failed: records.iter().filter_map(failed_call).collect(),
        tools: BTreeMap::new(),
        events: Vec::new(),
        open: None,
        prompts: Vec::new(),
        rolled_back: Vec::new(),
    };
    for (index, record) in records.iter().enumerate() {
        mapper.record(index, record);
    }
    Mapped {
        events: mapper.events,
        rolled_back: mapper.rolled_back,
    }
}

struct Mapper {
    /// The calls that a record says failed.
    failed: BTreeSet<String>,
    /// The name of each call's tool.
    tools: BTreeMap<String, String>,
    events: Vec<SessionEvent>,
    open: Option<Turn>,
    /// The user's messages, by which Codex counts what a rollback drops.
    prompts: Vec<Prompt>,
    rolled_back: Vec<Range<usize>>,
}

/// The Turn that is open.
struct Turn {
    /// Where in `events` it starts, and the index of the record that starts it.
    start: usize,
    record: usize,
    /// Whether Codex recorded its start, rather than a message starting it.
    recorded: bool,
    prompted: bool,
    /// Whether it only ran commands of the user's so far. Codex records a Turn for those, but
    /// they are none, so `events` doesn't show it.
    only_shell: bool,
}

/// A message of the user's, and what a rollback to before it drops.
struct Prompt {
    start: usize,
    record: usize,
    /// Whether its Turn goes with it, which that of a message sent in the middle doesn't.
    opens_turn: bool,
}

impl Mapper {
    fn start_turn(&mut self, index: usize, record: &Record, recorded: bool) {
        // A Turn that Codex never ended, as when its process died, was interrupted.
        let outcome = match &self.open {
            Some(open) if !open.recorded => TurnOutcome::Completed,
            _ => TurnOutcome::Interrupted,
        };
        self.end_turn(record, outcome);
        self.open = Some(Turn {
            start: self.events.len(),
            record: index,
            recorded,
            prompted: false,
            only_shell: false,
        });
        self.push(
            record,
            EventKind::TurnStarted {
                cause: TurnCause::Message,
            },
        );
    }

    /// Ends the open Turn, if there is one. A fork made in the middle of a Turn can say that
    /// the Turn was aborted without showing it.
    fn end_turn(&mut self, record: &Record, outcome: TurnOutcome) {
        if self.open.take().is_some_and(|turn| !turn.only_shell) {
            self.push(record, EventKind::TurnFinished { outcome });
        }
    }

    /// Hides the open Turn if the user's shell command is all it holds.
    fn ran_shell_command(&mut self) {
        if let Some(turn) = &mut self.open
            && self.events.len() == turn.start + 1
        {
            self.events.truncate(turn.start);
            turn.only_shell = true;
        }
    }

    /// Starts the open Turn here if it only ran the user's shell commands before.
    fn show_turn(&mut self, index: usize, record: &Record) {
        if let Some(turn) = &mut self.open
            && turn.only_shell
        {
            turn.only_shell = false;
            turn.start = self.events.len();
            turn.record = index;
            self.push(
                record,
                EventKind::TurnStarted {
                    cause: TurnCause::Message,
                },
            );
        }
    }

    fn emit(&mut self, index: usize, record: &Record, kind: EventKind) {
        self.show_turn(index, record);
        self.push(record, kind);
    }

    fn push(&mut self, record: &Record, kind: EventKind) {
        let anchor = Anchor::codex_ordinal(record.place());
        self.events.push(SessionEvent {
            timestamp: record.timestamp,
            event: Event::new(kind).with_anchor(anchor),
        });
    }

    fn record(&mut self, index: usize, record: &Record) {
        let payload = &record.payload;
        match record.kind.as_str() {
            "event_msg" => self.event(index, record, payload),
            "response_item" => self.response(index, record, payload),
            // How Codex recorded a message between agents around 0.140.
            "inter_agent_communication" if record.of_subagent => {
                self.task(index, record, communicated_task(payload));
            }
            _ => {}
        }
    }

    fn event(&mut self, index: usize, record: &Record, event: &Value) {
        match turn_boundary(event) {
            Some(TurnBoundary::Start) => return self.start_turn(index, record, true),
            Some(TurnBoundary::End(outcome)) => return self.end_turn(record, outcome),
            None => {}
        }
        let text = |key: &str| event[key].as_str().unwrap_or_default().to_owned();
        match event["type"].as_str().unwrap_or_default() {
            "thread_rolled_back" => {
                let dropped = event["num_turns"].as_u64().unwrap_or_default();
                let dropped = usize::try_from(dropped).unwrap_or(usize::MAX);
                let kept = self.prompts.len().saturating_sub(dropped);
                // Codex counts the user's messages, not its Turns: a compaction or a shell
                // command after the last one goes with it.
                let first_dropped = self.prompts.drain(kept..).next();
                if let Some(prompt) = first_dropped {
                    self.rolled_back.push(prompt.record..index);
                    let dropped = self.events.split_off(prompt.start);
                    // The record that started the dropped Turn can also have ended the one
                    // before it. That Turn now ends with the rollback instead.
                    if let (Some(ended), Some(gone)) = (self.events.last_mut(), dropped.first())
                        && ended.event.anchor == gone.event.anchor
                    {
                        ended.event.anchor = Some(Anchor::codex_ordinal(record.place()));
                        ended.timestamp = record.timestamp;
                    }
                    self.open = None;
                    if !prompt.opens_turn {
                        let outcome = TurnOutcome::Interrupted;
                        self.push(record, EventKind::TurnFinished { outcome });
                    }
                }
            }
            "user_message" => {
                let urls = |key: &str| event[key].as_array().into_iter().flatten();
                let raw = text("message");
                let stripped = if record.of_subagent {
                    raw.as_str()
                } else {
                    instructions::strip_prompt_block_str(&raw)
                };
                let has_images = event["images"].as_array().is_some_and(|a| !a.is_empty())
                    || event["local_images"]
                        .as_array()
                        .is_some_and(|a| !a.is_empty());
                let mut content = Vec::new();
                if !stripped.is_empty() || !has_images {
                    content.push(ContentBlock::text(stripped));
                }
                content.extend(urls("images").map(|url| image(json!({"image_url": url}))));
                content.extend(
                    urls("local_images")
                        .filter_map(Value::as_str)
                        .map(|path| ContentBlock::attachment(Attachment::path(path))),
                );
                self.user_message(index, record, content);
            }
            "agent_message" => {
                let id = format!("codex-{}", record.place());
                self.assistant(index, record, &id, &text("message"));
            }
            "agent_reasoning" | "agent_reasoning_raw_content" => {
                let id = format!("codex-{}", record.place());
                self.reasoning(index, record, &id, &text("text"));
            }
            "item_completed" => self.item(index, record, &event["item"]),
            _ => {}
        }
    }

    fn item(&mut self, index: usize, record: &Record, item: &Value) {
        let id = item["id"].as_str().unwrap_or_default();
        let joined = |key: &str| {
            let parts = item[key].as_array().into_iter().flatten();
            let parts: Vec<&str> = parts.filter_map(Value::as_str).collect();
            parts.join("\n\n")
        };
        match item["type"].as_str().unwrap_or_default() {
            "UserMessage" => {
                let blocks = item["content"].as_array().into_iter().flatten();
                let mut content: Vec<ContentBlock> = blocks.filter_map(user_block).collect();
                if !record.of_subagent {
                    instructions::strip_prompt_block(&mut content);
                }
                self.user_message(index, record, content);
            }
            "AgentMessage" => {
                let blocks = item["content"].as_array().into_iter().flatten();
                let text: String = blocks.filter_map(|block| block["text"].as_str()).collect();
                self.assistant(index, record, id, &text);
            }
            "Reasoning" => {
                let mut text = joined("summary_text");
                if text.is_empty() {
                    text = joined("raw_content");
                }
                self.reasoning(index, record, id, &text);
            }
            // The model's own commands are its tool calls. One the user ran with `!` is only
            // here.
            "CommandExecution" if item["source"] == "user_shell" => {
                self.ran_shell_command();
                // The command doesn't show a Turn that holds nothing else.
                let turn = self.open.take();
                let input = json!({"command": item["command"]});
                self.call(index, record, Some(id), tools::USER_SHELL.to_owned(), input);
                let output = item["aggregated_output"].as_str().unwrap_or_default();
                self.result(index, record, id, Some(Value::String(output.to_owned())));
                self.open = turn;
            }
            "Plan" => {
                if let Some(text) = item["text"].as_str() {
                    let plan = PlanContent::Markdown {
                        text: text.to_owned(),
                    };
                    self.emit(index, record, EventKind::PlanUpdated { plan });
                }
            }
            _ => {}
        }
    }

    fn user_message(&mut self, index: usize, record: &Record, content: Vec<ContentBlock>) {
        if !self.open.as_ref().is_some_and(|turn| turn.recorded) {
            self.start_turn(index, record, false);
        }
        self.show_turn(index, record);
        if let Some(turn) = &mut self.open {
            let opens_turn = !std::mem::replace(&mut turn.prompted, true);
            let (start, record_index) = if opens_turn {
                (turn.start, turn.record)
            } else {
                (self.events.len(), index)
            };
            self.prompts.push(Prompt {
                start,
                record: record_index,
                opens_turn,
            });
        }
        let command_id = None;
        self.emit(
            index,
            record,
            EventKind::UserMessage {
                command_id,
                content,
            },
        );
    }

    /// The task that a Subagent was given, which counts as the user's message.
    fn task(&mut self, index: usize, record: &Record, task: Option<String>) {
        if let Some(task) = task {
            self.user_message(index, record, vec![ContentBlock::text(task)]);
        }
    }

    fn assistant(&mut self, index: usize, record: &Record, id: &str, text: &str) {
        let message_id = MessageId::new(id);
        self.emit(
            index,
            record,
            EventKind::AssistantMessageStarted {
                message_id: message_id.clone(),
            },
        );
        self.emit(
            index,
            record,
            EventKind::AssistantTextDelta {
                message_id: message_id.clone(),
                delta: text.to_owned(),
            },
        );
        self.emit(
            index,
            record,
            EventKind::AssistantMessageFinished { message_id },
        );
    }

    fn reasoning(&mut self, index: usize, record: &Record, id: &str, text: &str) {
        // Reasoning that the model kept to itself is only encrypted.
        if text.is_empty() {
            return;
        }
        let reasoning_id = ReasoningId::new(id);
        self.emit(
            index,
            record,
            EventKind::ReasoningStarted {
                reasoning_id: reasoning_id.clone(),
            },
        );
        self.emit(
            index,
            record,
            EventKind::ReasoningDelta {
                reasoning_id: reasoning_id.clone(),
                delta: text.to_owned(),
            },
        );
        self.emit(index, record, EventKind::ReasoningFinished { reasoning_id });
    }

    /// A record of what the model wrote or was told.
    fn response(&mut self, index: usize, record: &Record, item: &Value) {
        let call_id = item["call_id"].as_str();
        let own_id = || {
            item["id"]
                .as_str()
                .map_or_else(|| format!("codex-{}", record.place()), str::to_owned)
        };
        match item["type"].as_str().unwrap_or_default() {
            "agent_message" if record.of_subagent => {
                self.task(index, record, delivered_task(item));
            }
            "message" => {
                let text = item["content"][0]["text"].as_str().unwrap_or_default();
                if item["role"] == "user" && text.starts_with("<user_shell_command>") {
                    // Older rollouts tell of the user's own command only here.
                    self.ran_shell_command();
                } else if record.of_subagent
                    && item["role"] == "assistant"
                    && let Ok(communication) = serde_json::from_str(text)
                {
                    // How Codex recorded a message between agents up to 0.130.
                    self.task(index, record, communicated_task(&communication));
                }
            }
            "function_call" => {
                let arguments = item["arguments"].as_str().unwrap_or_default();
                let input = serde_json::from_str(arguments)
                    .unwrap_or_else(|_| Value::String(arguments.to_owned()));
                let name = tools::name(&item["name"], &item["namespace"]);
                self.call(index, record, call_id, name, input);
            }
            "custom_tool_call" => {
                let name = tools::name(&item["name"], &item["namespace"]);
                self.call(index, record, call_id, name, item["input"].clone());
            }
            "local_shell_call" => {
                let id = call_id.map_or_else(own_id, str::to_owned);
                self.call(
                    index,
                    record,
                    Some(&id),
                    "local_shell".to_owned(),
                    item["action"].clone(),
                );
            }
            "tool_search_call" => {
                let input = item["arguments"].clone();
                self.call(index, record, call_id, "tool_search".to_owned(), input);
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
                self.call(index, record, Some(&id), name.to_owned(), input);
                self.result(index, record, &id, None);
            }
            "function_call_output" | "custom_tool_call_output" => {
                if let Some(id) = call_id {
                    let output = output_text(&item["output"]);
                    self.result(index, record, id, Some(Value::String(output)));
                }
            }
            "tool_search_output" => {
                if let Some(id) = call_id {
                    self.result(index, record, id, Some(item["tools"].clone()));
                }
            }
            _ => {}
        }
    }

    fn call(
        &mut self,
        index: usize,
        record: &Record,
        call_id: Option<&str>,
        name: String,
        input: Value,
    ) {
        let Some(call_id) = call_id else {
            return;
        };
        self.tools.insert(call_id.to_owned(), name.clone());
        let kind = EventKind::ToolCallStarted {
            call_id: ToolCallId::new(call_id),
            tool_kind: tools::kind(&name),
            title: tools::title(&name, &input),
            tool_name: name,
            input,
        };
        self.emit(index, record, kind);
    }

    fn result(&mut self, index: usize, record: &Record, call_id: &str, result: Option<Value>) {
        let output = result.as_ref().and_then(Value::as_str);
        let name = self.tools.get(call_id).map_or("", String::as_str);
        let failed = self.failed.contains(call_id)
            || output.is_some_and(|output| tools::says_it_failed(name, output));
        let status = if failed {
            ToolCallStatus::Failed
        } else {
            ToolCallStatus::Completed
        };
        let call_id = ToolCallId::new(call_id);
        if let Some(delta) = output.filter(|output| !output.is_empty()) {
            let delta = delta.to_owned();
            let call_id = call_id.clone();
            self.emit(index, record, EventKind::ToolOutputDelta { call_id, delta });
        }
        self.emit(
            index,
            record,
            EventKind::ToolCallFinished {
                call_id,
                status,
                result,
                images: Vec::new(),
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

/// The task that an `agent_message` gives a Subagent, or `None` for its other mail, such as a
/// report. Some models encrypt the tasks they give, and those can't be read.
fn delivered_task(message: &Value) -> Option<String> {
    let blocks = message["content"].as_array()?;
    if blocks
        .iter()
        .any(|block| block["type"] == "encrypted_content")
    {
        return None;
    }
    let parts: Vec<&str> = blocks
        .iter()
        .filter_map(|block| block["text"].as_str())
        .collect();
    let text = parts.join("\n");
    let task = without_header(&text).filter(|task| !task.is_empty())?;
    (message["recipient"] != ROOT).then(|| task.to_owned())
}

/// What a message says after the lines that tell the model it is a new task.
fn without_header(message: &str) -> Option<&str> {
    let header = message.strip_prefix("Message Type: NEW_TASK\n")?;
    Some(header.split_once("\nPayload:\n")?.1)
}

/// The task that a message between agents gives a Subagent, as an older Codex records it.
fn communicated_task(message: &Value) -> Option<String> {
    let is_task = message["trigger_turn"] == true
        && message["encrypted_content"].is_null()
        && message["author"]
            .as_str()
            .is_some_and(|author| author.starts_with(ROOT))
        && message["recipient"]
            .as_str()
            .is_some_and(|recipient| recipient.starts_with("/root/"));
    let content = message["content"].as_str()?;
    let task = without_header(content).unwrap_or(content);
    (is_task && !task.is_empty()).then(|| task.to_owned())
}

/// The path of the agent that the user talks to, which nobody gives a task.
const ROOT: &str = "/root";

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
                    EventKind::TurnStarted { .. } | EventKind::TurnFinished { .. }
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
    /// The index of the first record that names the Subagent.
    pub(super) record: usize,
    call_id: Option<ToolCallId>,
    prompt: Option<String>,
}

/// What a single record says about Subagents that started.
struct SpawnRecord {
    children: Vec<String>,
    call_id: Option<String>,
    prompt: Option<String>,
}

fn spawn_record(record: &Record) -> Option<SpawnRecord> {
    let payload = &record.payload;
    let item = &payload["item"];
    match payload["type"].as_str()? {
        "item_completed" if item["tool"] == "spawn_agent" => {
            let children: Vec<String> = item["receiver_thread_ids"]
                .as_array()?
                .iter()
                .filter_map(|id| id.as_str().map(str::to_owned))
                .collect();
            (!children.is_empty()).then(|| SpawnRecord {
                children,
                call_id: item["id"].as_str().map(str::to_owned),
                prompt: item["prompt"].as_str().map(str::to_owned),
            })
        }
        "item_completed" if item["type"] == "SubAgentActivity" && item["kind"] == "started" => {
            Some(SpawnRecord {
                children: vec![item["agent_thread_id"].as_str()?.to_owned()],
                call_id: item["id"].as_str().map(str::to_owned),
                prompt: None,
            })
        }
        "sub_agent_activity" if payload["kind"] == "started" => Some(SpawnRecord {
            children: vec![payload["agent_thread_id"].as_str()?.to_owned()],
            call_id: payload["event_id"].as_str().map(str::to_owned),
            prompt: None,
        }),
        // Older rollouts only name the Subagent in what `spawn_agent` returns.
        "function_call_output" => Some(SpawnRecord {
            children: vec![spawned_agent(&payload["output"])?],
            call_id: payload["call_id"].as_str().map(str::to_owned),
            prompt: None,
        }),
        _ => None,
    }
}

/// Adds the ids of any Subagents that `record` says started into `into`.
pub(super) fn collect_spawned_ids(record: &Record, into: &mut BTreeSet<String>) {
    if let Some(found) = spawn_record(record) {
        into.extend(found.children);
    }
}

/// Finds the call that started the Subagent `child`, where the parent says. One that Codex
/// starts by itself, such as the reviewer of `/review`, is named nowhere.
pub(super) fn spawn(parent: &[Record], child: &str) -> Option<Spawn> {
    let mut spawn: Option<Spawn> = None;
    for (index, record) in parent.iter().enumerate() {
        let Some(rec) = spawn_record(record) else {
            continue;
        };
        if !rec.children.iter().any(|id| id == child) {
            continue;
        }
        let found = spawn.get_or_insert(Spawn {
            record: index,
            call_id: None,
            prompt: None,
        });
        found.call_id = rec.call_id.map(ToolCallId::new).or(found.call_id.take());
        found.prompt = rec.prompt.or(found.prompt.take());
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
