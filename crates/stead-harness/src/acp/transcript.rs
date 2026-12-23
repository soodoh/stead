//! Turns updates that patch messages and tool calls in place into Harness events, which only
//! ever add to them.

use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::wire::{Change, TextKind, ToolCallKind, ToolCallPatch, ToolCallProgress, ToolContent};
use crate::event::{Anchor, Event, EventKind, MessageId, ReasoningId, ToolCallId, ToolCallStatus};

/// How much output of a terminal is kept while no tool call has claimed the terminal.
const UNCLAIMED_OUTPUT: usize = 64 * 1024;

/// What the agent has reported so far, as far as later updates can refer to it.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub(super) struct Transcript {
    messages: Vec<Message>,
    /// The part of a message that is being streamed. Only the last thing the agent reported
    /// can be one.
    open: Option<OpenText>,
    /// How many messages had no id, which numbers the next one.
    unnamed: u64,
    calls: Vec<Call>,
    /// Calls that are over, whose updates come too late.
    finished_calls: Vec<String>,
    terminals: Vec<Terminal>,
}

/// An assistant message or visible reasoning.
#[derive(Debug, Clone, Serialize, Deserialize)]
struct Message {
    kind: TextKind,
    id: String,
    /// How many items it takes up in the events. It gets another one when it goes on after
    /// something else, or changes in a way that isn't an addition.
    parts: u32,
    text: Seen,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct OpenText {
    kind: TextKind,
    /// The message's id, or `None` when the agent gave none.
    message_id: Option<String>,
    /// The id of the message's current part in the events.
    part_id: String,
    anchor: Option<Anchor>,
}

/// A tool call without a result yet.
#[derive(Debug, Clone, Serialize, Deserialize)]
struct Call {
    id: String,
    name: Option<String>,
    title: Option<String>,
    kind: ToolCallKind,
    input: Option<Value>,
    /// Whether its `tool_call_started` event went out, which can't be amended. It waits until
    /// the agent has said what the call is.
    started: bool,
    output: Seen,
    /// What it produced that isn't text.
    items: Vec<Value>,
    raw_output: Option<Value>,
}

/// A terminal the agent runs, whose output belongs to a tool call.
#[derive(Debug, Clone, Serialize, Deserialize)]
struct Terminal {
    id: String,
    /// The call that shows it, once that is known.
    call_id: Option<String>,
    output: Seen,
    /// The start of a character that the last chunk cut in half.
    partial: Vec<u8>,
    /// Output from before the call was known.
    unclaimed: String,
}

/// A text that is known without being kept: its length and FNV-1a hash.
#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
struct Seen {
    len: usize,
    hash: u64,
}

impl Default for Seen {
    fn default() -> Self {
        Self {
            len: 0,
            hash: 0xcbf2_9ce4_8422_2325,
        }
    }
}

impl Seen {
    fn push(&mut self, text: &str) {
        self.len += text.len();
        for byte in text.bytes() {
            self.hash = (self.hash ^ u64::from(byte)).wrapping_mul(0x0100_0000_01b3);
        }
    }

    /// Replaces the text, and returns what that adds to it. `None` means that it isn't an
    /// addition.
    fn replace<'a>(&mut self, text: &'a str) -> Option<&'a str> {
        let before = *self;
        *self = Self::default();
        self.push(text);
        let (start, added) = text.split_at_checked(before.len)?;
        let mut seen = Self::default();
        seen.push(start);
        (seen.hash == before.hash).then_some(added)
    }

    /// Applies a change, and returns what to append to the events for it. A text that didn't
    /// just grow is appended whole, on a line of its own.
    fn apply(&mut self, change: Change<String>) -> String {
        match change {
            Change::Append(text) => {
                self.push(&text);
                text
            }
            Change::Replace(text) => match self.replace(&text) {
                Some(added) => added.to_owned(),
                None if text.is_empty() => text,
                None => format!("\n{text}"),
            },
        }
    }
}

impl TextKind {
    fn started(self, id: &str) -> EventKind {
        match self {
            Self::Message => EventKind::AssistantMessageStarted {
                message_id: MessageId::new(id),
            },
            Self::Reasoning => EventKind::ReasoningStarted {
                reasoning_id: ReasoningId::new(id),
            },
        }
    }

    fn delta(self, id: &str, delta: String) -> EventKind {
        match self {
            Self::Message => EventKind::AssistantTextDelta {
                message_id: MessageId::new(id),
                delta,
            },
            Self::Reasoning => EventKind::ReasoningDelta {
                reasoning_id: ReasoningId::new(id),
                delta,
            },
        }
    }

    fn finished(self, id: &str) -> EventKind {
        match self {
            Self::Message => EventKind::AssistantMessageFinished {
                message_id: MessageId::new(id),
            },
            Self::Reasoning => EventKind::ReasoningFinished {
                reasoning_id: ReasoningId::new(id),
            },
        }
    }
}

impl Transcript {
    /// Forgets what the last Turn is done with.
    pub(super) fn start_turn(&mut self, events: &mut Vec<Event>) {
        self.close_text(events);
        self.messages.clear();
        self.finished_calls.clear();
    }

    /// Finishes what is still open once the agent has stopped working, except for the calls
    /// that go on in the `background`.
    pub(super) fn end_turn(&mut self, background: &[String], events: &mut Vec<Event>) {
        self.close_text(events);
        while let Some(index) = self
            .calls
            .iter()
            .position(|call| !background.contains(&call.id))
        {
            self.finish_call(index, ToolCallStatus::Failed, events);
        }
    }

    /// Takes a change of a message's text. A message without an id goes on until something
    /// else comes. `is_anchor` says whether its id names it in the Harness session.
    pub(super) fn text(
        &mut self,
        kind: TextKind,
        message_id: Option<String>,
        change: Change<String>,
        is_anchor: bool,
        events: &mut Vec<Event>,
    ) {
        let is_open = self
            .open
            .as_ref()
            .is_some_and(|open| open.kind == kind && open.message_id == message_id);
        let (text, part_id) = if let Some(id) = &message_id {
            let known = self
                .messages
                .iter()
                .position(|message| message.kind == kind && message.id == *id);
            let index = known.unwrap_or_else(|| {
                self.messages.push(Message {
                    kind,
                    id: id.clone(),
                    parts: 0,
                    text: Seen::default(),
                });
                self.messages.len() - 1
            });
            let message = &mut self.messages[index];
            let (text, goes_on) = match change {
                Change::Append(text) => {
                    message.text.push(&text);
                    (text, true)
                }
                Change::Replace(text) => match message.text.replace(&text) {
                    Some(added) => (added.to_owned(), true),
                    None => (text, false),
                },
            };
            if text.is_empty() {
                return;
            }
            let part_id = (!is_open || !goes_on).then(|| {
                message.parts += 1;
                match message.parts {
                    1 => id.clone(),
                    part => format!("{id}#{part}"),
                }
            });
            (text, part_id)
        } else {
            let (Change::Append(text) | Change::Replace(text)) = change;
            if text.is_empty() {
                return;
            }
            let part_id = (!is_open).then(|| {
                self.unnamed += 1;
                format!("message-{}", self.unnamed)
            });
            (text, part_id)
        };
        if let Some(part_id) = part_id {
            self.close_text(events);
            let anchor = message_id
                .as_ref()
                .filter(|_| is_anchor)
                .map(Anchor::acp_message_id);
            events.push(Event {
                scope: None,
                anchor: anchor.clone(),
                kind: kind.started(&part_id),
            });
            self.open = Some(OpenText {
                kind,
                message_id,
                part_id,
                anchor,
            });
        }
        if let Some(open) = &self.open {
            events.push(Event {
                scope: None,
                anchor: open.anchor.clone(),
                kind: kind.delta(&open.part_id, text),
            });
        }
    }

    /// Finishes the message being streamed, if any.
    pub(super) fn close_text(&mut self, events: &mut Vec<Event>) {
        if let Some(open) = self.open.take() {
            events.push(Event {
                scope: None,
                anchor: open.anchor,
                kind: open.kind.finished(&open.part_id),
            });
        }
    }

    pub(super) fn tool_call(&mut self, patch: ToolCallPatch, events: &mut Vec<Event>) {
        if self.finished_calls.contains(&patch.id) {
            return;
        }
        let known = self.calls.iter().position(|call| call.id == patch.id);
        let index = known.unwrap_or_else(|| {
            self.calls.push(Call {
                id: patch.id,
                name: None,
                title: None,
                kind: ToolCallKind::default(),
                input: None,
                started: false,
                output: Seen::default(),
                items: Vec::new(),
                raw_output: None,
            });
            self.calls.len() - 1
        });
        let call = &mut self.calls[index];
        call.name = patch.name.or(call.name.take());
        call.title = patch.title.or(call.title.take());
        call.kind = patch.kind.unwrap_or_else(|| call.kind.clone());
        call.input = patch.input.or(call.input.take());
        call.raw_output = patch.output.or(call.raw_output.take());
        let mut terminals = Vec::new();
        let delta = patch.content.map(|content| {
            let (items, is_whole) = match content {
                Change::Append(items) => (items, false),
                Change::Replace(items) => {
                    call.items.clear();
                    (items, true)
                }
            };
            let mut text = String::new();
            for item in items {
                match item {
                    ToolContent::Text(part) => text.push_str(&part),
                    ToolContent::Terminal { id, raw } => {
                        terminals.push(id);
                        call.items.push(raw);
                    }
                    ToolContent::Other(raw) => call.items.push(raw),
                }
            }
            call.output.apply(if is_whole {
                Change::Replace(text)
            } else {
                Change::Append(text)
            })
        });
        let delta = delta.unwrap_or_default();
        let is_running = patch
            .status
            .is_some_and(|status| status != ToolCallProgress::Pending);
        // An agent that streams the input starts with an empty one.
        let has_input = match &call.input {
            None | Some(Value::Null) => false,
            Some(Value::Object(fields)) => !fields.is_empty(),
            Some(_) => true,
        };
        if is_running || has_input || !delta.is_empty() || !call.items.is_empty() {
            self.start_call(index, events);
        }
        self.output(index, delta, events);
        for terminal in terminals {
            self.claim_terminal(&terminal, index, events);
        }
        match patch.status {
            Some(ToolCallProgress::Completed) => {
                self.finish_call(index, ToolCallStatus::Completed, events);
            }
            Some(ToolCallProgress::Failed) => {
                self.finish_call(index, ToolCallStatus::Failed, events);
            }
            Some(ToolCallProgress::Pending | ToolCallProgress::Running) | None => {}
        }
    }

    fn start_call(&mut self, index: usize, events: &mut Vec<Event>) {
        if self.calls[index].started {
            return;
        }
        self.close_text(events);
        let call = &mut self.calls[index];
        call.started = true;
        let tool_name = call.name.as_ref().unwrap_or(&call.kind.name);
        let title = call.title.as_ref().filter(|title| !title.is_empty());
        events.push(Event::new(EventKind::ToolCallStarted {
            call_id: ToolCallId::new(&call.id),
            tool_name: tool_name.clone(),
            tool_kind: call.kind.kind,
            input: call.input.clone().unwrap_or_default(),
            title: title.unwrap_or(tool_name).clone(),
        }));
    }

    fn output(&mut self, index: usize, delta: String, events: &mut Vec<Event>) {
        if !delta.is_empty() {
            let call_id = ToolCallId::new(&self.calls[index].id);
            events.push(Event::new(EventKind::ToolOutputDelta { call_id, delta }));
        }
    }

    /// The result is what the events haven't told yet: the content that isn't text, or else
    /// the raw output.
    fn finish_call(&mut self, index: usize, status: ToolCallStatus, events: &mut Vec<Event>) {
        self.start_call(index, events);
        let call = self.calls.remove(index);
        let result = if call.items.is_empty() {
            call.raw_output.filter(|output| !output.is_null())
        } else {
            Some(Value::Array(call.items))
        };
        events.push(Event::new(EventKind::ToolCallFinished {
            call_id: ToolCallId::new(&call.id),
            status,
            result,
        }));
        self.finished_calls.push(call.id);
    }

    /// Takes a terminal's output, which can come before the call that shows it, and go on
    /// after that is over.
    pub(super) fn terminal(&mut self, id: &str, output: Change<Vec<u8>>, events: &mut Vec<Event>) {
        let terminal = self.terminal_mut(id);
        let output = match output {
            Change::Append(bytes) => Change::Append(terminal.decode(&bytes)),
            Change::Replace(bytes) => {
                terminal.partial.clear();
                Change::Replace(terminal.decode(&bytes))
            }
        };
        let delta = terminal.output.apply(output);
        match terminal.call_id.clone() {
            Some(call_id) => {
                if let Some(index) = self.calls.iter().position(|call| call.id == call_id) {
                    self.output(index, delta, events);
                }
            }
            None => terminal.keep(&delta),
        }
    }

    /// Shows a terminal's output as that of a call, unless another shows it already.
    fn claim_terminal(&mut self, id: &str, index: usize, events: &mut Vec<Event>) {
        let call_id = self.calls[index].id.clone();
        let terminal = self.terminal_mut(id);
        if terminal.call_id.is_none() {
            terminal.call_id = Some(call_id);
            let unclaimed = std::mem::take(&mut terminal.unclaimed);
            self.output(index, unclaimed, events);
        }
    }

    fn terminal_mut(&mut self, id: &str) -> &mut Terminal {
        let known = self.terminals.iter().position(|terminal| terminal.id == id);
        let index = known.unwrap_or_else(|| {
            self.terminals.push(Terminal {
                id: id.to_owned(),
                call_id: None,
                output: Seen::default(),
                partial: Vec::new(),
                unclaimed: String::new(),
            });
            self.terminals.len() - 1
        });
        &mut self.terminals[index]
    }
}

impl Terminal {
    /// Decodes the next bytes as text, and keeps a character they cut in half for later.
    fn decode(&mut self, bytes: &[u8]) -> String {
        self.partial.extend_from_slice(bytes);
        let bytes = std::mem::take(&mut self.partial);
        let mut rest = bytes.as_slice();
        let mut text = String::new();
        while let Err(err) = std::str::from_utf8(rest) {
            let (valid, invalid) = rest.split_at(err.valid_up_to());
            text.push_str(&String::from_utf8_lossy(valid));
            let Some(len) = err.error_len() else {
                self.partial = invalid.to_vec();
                return text;
            };
            text.push(char::REPLACEMENT_CHARACTER);
            rest = &invalid[len..];
        }
        text.push_str(&String::from_utf8_lossy(rest));
        text
    }

    /// Keeps the end of the output for the call that will claim it.
    fn keep(&mut self, output: &str) {
        self.unclaimed.push_str(output);
        let excess = self.unclaimed.len().saturating_sub(UNCLAIMED_OUTPUT);
        let cut = self.unclaimed.ceil_char_boundary(excess);
        self.unclaimed.drain(..cut);
    }
}
