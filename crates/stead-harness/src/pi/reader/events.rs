//! The entries of a pi session as Harness events.

use std::collections::{BTreeMap, BTreeSet};

use serde::Deserialize;
use serde_json::{Map, Value};

use super::super::wire::{AssistantMessage, Message, StopReason, user_content};
use super::super::{UsageTotal, block_id, tools};
use crate::blocks::BlockKind;
use crate::event::{Anchor, Event, EventKind, ToolCallId, ToolCallStatus, TurnCause, TurnOutcome};
use crate::reader::SessionEvent;
use crate::time::Timestamp;
use crate::tool_output::take_images;

/// The roles of the messages that have no Harness events. `hookMessage` is what version 2 of
/// the format called `custom`.
const SILENT_ROLES: &[&str] = &[
    "bashExecution",
    "branchSummary",
    "compactionSummary",
    "custom",
    "hookMessage",
    "system",
];

/// One entry of a session's tree.
pub(super) struct Entry {
    pub(super) id: String,
    pub(super) parent_id: Option<String>,
    pub(super) kind: String,
    pub(super) timestamp: Option<Timestamp>,
    pub(super) raw: Value,
}

impl Entry {
    /// Reads an entry. The session's header and a record without an id are none.
    pub(super) fn new(raw: Value) -> Option<Self> {
        let text = |field: &str| raw.get(field)?.as_str().map(str::to_owned);
        let kind = text("type").filter(|kind| kind != "session")?;
        Some(Self {
            id: text("id")?,
            parent_id: text("parentId"),
            timestamp: text("timestamp").and_then(|at| Timestamp::from_rfc3339(&at)),
            kind,
            raw,
        })
    }

    /// The role of a `message` entry.
    pub(super) fn role(&self) -> Option<&str> {
        (self.kind == "message").then(|| self.raw["message"]["role"].as_str())?
    }

    /// The name a `session_info` entry gives the session.
    pub(super) fn name(&self) -> Option<&str> {
        let name = (self.kind == "session_info").then(|| self.raw["name"].as_str())??;
        Some(name.trim()).filter(|name| !name.is_empty())
    }

    /// Whether the entry adds to the conversation. A name, a Rewind's marker or a model change
    /// doesn't.
    pub(super) fn adds_to_conversation(&self) -> bool {
        adds_to_conversation(&Mapper::default().map_entry(self))
    }

    pub(super) fn is_tool_result(&self) -> bool {
        self.role() == Some("toolResult")
    }

    /// Whether this is the marker the Stead pi extension leaves after what a Rewind kept.
    pub(super) fn is_rewind(&self) -> bool {
        self.kind == "custom"
            && self.raw["customType"] == "stead"
            && self.raw["data"]["rewoundTo"].is_string()
    }

    /// Whether the conversation left the branch it was on to get to this entry, which
    /// `previous` comes before in the file. A Rewind's marker says so even when it kept
    /// everything.
    fn leaves_branch(&self, previous: Option<&Entry>) -> bool {
        self.is_rewind()
            || previous.is_some_and(|previous| self.parent_id.as_ref() != Some(&previous.id))
    }

    /// Whether pi still has to answer after this entry, or `None` when it isn't a message of
    /// the conversation.
    pub(super) fn awaits_answer(&self) -> Option<bool> {
        match self.role()? {
            "user" | "toolResult" => Some(true),
            "assistant" => Some(self.raw["message"]["stopReason"] == "toolUse"),
            _ => None,
        }
    }
}

/// Whether the events of an entry add to the conversation, which those with an anchor do.
pub(super) fn adds_to_conversation(events: &[SessionEvent]) -> bool {
    events.iter().any(|event| event.event.anchor.is_some())
}

/// What comes after the first Rewind's marker in `new`, which is the end of a path, if the
/// Rewind was to the message right before `new`. It kept that message's results, so the Thread
/// has all that comes before the marker.
pub(super) fn since_rewind<'a>(entries: &[Entry], new: &'a [usize]) -> Option<&'a [usize]> {
    let marker = new.iter().position(|&place| entries[place].is_rewind())?;
    let (kept, since) = new.split_at(marker);
    let only_results = kept.iter().all(|&place| {
        let entry = &entries[place];
        entry.is_tool_result() || !entry.adds_to_conversation()
    });
    only_results.then_some(since)
}

/// The path to the last entry, which pi takes for the leaf when it opens the file.
pub(super) fn current_branch(entries: &[Entry]) -> Vec<usize> {
    entries
        .last()
        .map(|leaf| branch(entries, &leaf.id))
        .unwrap_or_default()
}

/// The places in `entries` of the path from the root to the entry `leaf`, which is the branch
/// the conversation is on. It is empty when there is no such entry.
pub(super) fn branch(entries: &[Entry], leaf: &str) -> Vec<usize> {
    let places: BTreeMap<&str, usize> = entries
        .iter()
        .enumerate()
        .map(|(place, entry)| (entry.id.as_str(), place))
        .collect();
    let mut path = Vec::new();
    let mut next = places.get(leaf).copied();
    while let Some(place) = next {
        path.push(place);
        let parent = entries[place].parent_id.as_deref();
        // pi only ever appends, so a parent comes before its child.
        next = parent
            .and_then(|parent| places.get(parent).copied())
            .filter(|&parent| parent < place);
    }
    path.reverse();
    path
}

/// Maps the entries of one branch, in order.
///
/// What an entry gives depends only on the entries up to it. So reading a session in parts, each
/// [`after`](Mapper::after) the last, gives the same events as reading it at once.
#[derive(Default)]
pub(super) struct Mapper {
    turn_open: bool,
    /// Whether the branch the open Turn was on has been left, so that the next prompt starts
    /// another.
    turn_left: bool,
    /// The calls without a result yet.
    open_calls: BTreeSet<String>,
    usage: UsageTotal,
    /// The anchor and time of the current entry's events.
    anchor: Option<Anchor>,
    timestamp: Option<Timestamp>,
    events: Vec<SessionEvent>,
}

impl Mapper {
    /// A mapper for entries that start in the middle of a Turn.
    pub(super) fn in_turn() -> Self {
        Self {
            turn_open: true,
            ..Self::default()
        }
    }

    /// The mapper that has mapped the entry `last` and what it follows on its own branch, which
    /// is where a Thread is whose last anchor that is.
    pub(super) fn after(entries: &[Entry], last: &str) -> Self {
        let mut mapper = Self::default();
        for place in branch(entries, last) {
            mapper.map(entries, place);
        }
        mapper
    }

    /// Returns the events of the next entry, which is at `place`.
    pub(super) fn map(&mut self, entries: &[Entry], place: usize) -> Vec<SessionEvent> {
        let entry = &entries[place];
        if entry.leaves_branch(place.checked_sub(1).map(|before| &entries[before])) {
            self.turn_left |= self.turn_open;
        }
        self.map_entry(entry)
    }

    fn map_entry(&mut self, entry: &Entry) -> Vec<SessionEvent> {
        self.anchor = Some(Anchor::pi_entry_id(&entry.id));
        self.timestamp = entry.timestamp;
        match entry.kind.as_str() {
            "message" => self.message(entry),
            "session_info" => {
                if let Some(title) = entry.name() {
                    let title = title.to_owned();
                    self.emit(EventKind::TitleChanged { title });
                }
            }
            "compaction" => {
                // One inside a Turn was pi's own, and is part of what the Turn used.
                if self.turn_open {
                    self.usage.add(entry.raw.get("usage").cloned(), None);
                }
            }
            // These hold nothing of the conversation.
            "branch_summary"
            | "context_edit"
            | "custom"
            | "custom_message"
            | "label"
            | "model_change"
            | "thinking_level_change"
            | "usage" => {}
            _ => self.unrecognized(entry.kind.clone(), entry.raw.clone()),
        }
        std::mem::take(&mut self.events)
    }

    fn message(&mut self, entry: &Entry) {
        if entry
            .role()
            .is_some_and(|role| SILENT_ROLES.contains(&role))
        {
            return;
        }
        let raw = &entry.raw["message"];
        let Ok(message) = Message::deserialize(raw) else {
            let role = entry.role().unwrap_or_default();
            let wire_type = format!("message/{role}");
            return self.unrecognized(wire_type, entry.raw.clone());
        };
        match message {
            Message::User(message) => {
                // pi died before these finished, or a Rewind or `/tree` left the Turn. Any
                // other message into an open Turn steers it.
                if self.turn_left || !self.open_calls.is_empty() {
                    // This entry is the prompt's, and a Rewind to that end must not keep it.
                    let anchor = self.anchor.take();
                    self.finish_turn(TurnOutcome::Interrupted);
                    self.anchor = anchor;
                }
                self.ensure_turn();
                let kind = EventKind::UserMessage {
                    command_id: None,
                    content: user_content(message.content),
                };
                self.emit_anchored(kind);
            }
            Message::Assistant(message) => self.assistant(message),
            Message::ToolResult { usage } => {
                self.usage.add(usage, None);
                self.tool_result(raw);
            }
            Message::BashExecution
            | Message::BranchSummary
            | Message::CompactionSummary
            | Message::Custom
            | Message::System => {}
        }
    }

    fn assistant(&mut self, message: AssistantMessage) {
        self.ensure_turn();
        self.usage.add(message.usage, None);
        self.usage.model = Some(format!("{}/{}", message.provider, message.model));

        // pi runs none of the calls of such an answer.
        let cut_short = matches!(
            message.stop_reason,
            Some(StopReason::Aborted | StopReason::Error)
        );
        let mut blocks = Vec::new();
        let mut calls = Vec::new();
        for (index, block) in message.content.iter().enumerate() {
            let (kind, text) = match block["type"].as_str() {
                Some("text") => (BlockKind::Text, &block["text"]),
                Some("thinking") => (BlockKind::Thinking, &block["thinking"]),
                Some("toolCall") => {
                    if !cut_short {
                        calls.push(block);
                    }
                    continue;
                }
                other => {
                    let wire_type = format!("message/assistant/{}", other.unwrap_or_default());
                    self.unrecognized(wire_type, block.clone());
                    continue;
                }
            };
            if let Some(text) = text.as_str().filter(|text| !text.is_empty()) {
                let id = block_id(message.timestamp, index);
                self.emit(kind.started(&id));
                self.emit(kind.delta(&id, text.to_owned()));
                blocks.push((kind, id));
            }
        }
        for (kind, id) in blocks {
            self.emit_anchored(kind.finished(&id));
        }
        for call in calls {
            let text = |field: &str| call[field].as_str().unwrap_or_default().to_owned();
            let (call_id, tool_name) = (text("id"), text("name"));
            let input = call["arguments"].clone();
            self.open_calls.insert(call_id.clone());
            self.emit_anchored(tools::started(&call_id, tool_name, input));
        }

        let outcome = match message.stop_reason {
            Some(StopReason::Aborted) => TurnOutcome::Interrupted,
            Some(StopReason::Error) => TurnOutcome::Failed {
                error: message
                    .error_message
                    .unwrap_or_else(|| "the model failed".to_owned()),
            },
            // pi goes on once the tools it called have answered.
            _ if !self.open_calls.is_empty() => return,
            _ => TurnOutcome::Completed,
        };
        self.finish_turn(outcome);
    }

    fn tool_result(&mut self, message: &Value) {
        let call_id = message["toolCallId"].as_str().unwrap_or_default();
        self.open_calls.remove(call_id);
        let call_id = ToolCallId::new(call_id);
        // What the adapter gets as the call's result.
        let result: Map<String, Value> = ["content", "details"]
            .into_iter()
            .filter_map(|field| Some((field.to_owned(), message.get(field)?.clone())))
            .collect();
        let mut result = Value::Object(result);
        let output = tools::output_text(&result);
        let images = take_images(&mut result);
        if !output.is_empty() {
            self.emit_anchored(EventKind::ToolOutputDelta {
                call_id: call_id.clone(),
                delta: output,
            });
        }
        let status = if message["isError"] == true {
            ToolCallStatus::Failed
        } else {
            ToolCallStatus::Completed
        };
        self.emit_anchored(EventKind::ToolCallFinished {
            call_id,
            status,
            result: Some(result),
            images,
        });
    }

    fn ensure_turn(&mut self) {
        if !self.turn_open {
            self.turn_open = true;
            self.emit(EventKind::TurnStarted {
                cause: TurnCause::Message,
            });
        }
    }

    /// Ends the Turn, and fails the calls that will never get a result.
    fn finish_turn(&mut self, outcome: TurnOutcome) {
        for call_id in std::mem::take(&mut self.open_calls) {
            self.emit_anchored(EventKind::ToolCallFinished {
                call_id: ToolCallId::new(call_id),
                status: ToolCallStatus::Failed,
                result: None,
                images: Vec::new(),
            });
        }
        self.turn_open = false;
        self.turn_left = false;
        if let Some(usage) = std::mem::take(&mut self.usage).event() {
            self.emit_anchored(usage);
        }
        self.emit_anchored(EventKind::TurnFinished { outcome });
    }

    fn unrecognized(&mut self, wire_type: String, raw: Value) {
        self.emit_anchored(EventKind::Unrecognized {
            wire_type: Some(wire_type),
            raw,
        });
    }

    fn emit(&mut self, kind: EventKind) {
        self.events.push(SessionEvent {
            timestamp: self.timestamp,
            event: Event::new(kind),
        });
    }

    /// Emits an event that is anchored at the current entry.
    fn emit_anchored(&mut self, kind: EventKind) {
        let mut event = Event::new(kind);
        event.anchor.clone_from(&self.anchor);
        self.events.push(SessionEvent {
            timestamp: self.timestamp,
            event,
        });
    }
}
