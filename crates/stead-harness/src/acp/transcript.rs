//! Turns updates that patch messages and tool calls in place into Harness events, which only
//! ever add to them.

use std::collections::VecDeque;

use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::wire::{Background, Change, ToolCallKind, ToolCallPatch, ToolCallProgress, ToolContent};
use crate::blocks::BlockKind;
use crate::event::{Anchor, Event, EventKind, ToolCallId, ToolCallStatus, ToolKind};

/// How much output of a terminal is kept while no tool call has claimed the terminal.
const UNCLAIMED_OUTPUT: usize = 64 * 1024;

/// How many messages and finished tool calls are remembered, for updates that come after their
/// Turn. The state is saved again and again, so it can't keep them all.
const REMEMBERED: usize = 256;

/// How a streamed message's `messageId` turns into a Harness [`Anchor`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(super) enum AnchorMode {
    #[default]
    None,
    AcpMessageId,
    /// Antigravity encodes the session step index as `step-<N>`.
    AgyStepIndex,
}

impl AnchorMode {
    fn anchor(self, message_id: &str) -> Option<Anchor> {
        match self {
            Self::None => None,
            Self::AcpMessageId => Some(Anchor::acp_message_id(message_id)),
            Self::AgyStepIndex => {
                let digits = message_id.strip_prefix("step-")?;
                let step = digits.parse::<u64>().ok()?;
                Some(Anchor::agy_step_index(step.to_string()))
            }
        }
    }
}

/// What the agent has reported so far, as far as later updates can refer to it.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub(super) struct Transcript {
    /// The latest messages that have ids.
    messages: VecDeque<Message>,
    /// The part of a message that is being streamed. Only the last thing the agent reported
    /// can be one.
    open: Option<OpenText>,
    /// How many messages had no id, which numbers the next one.
    unnamed: u64,
    calls: Vec<Call>,
    /// The latest calls that are over, whose updates come too late.
    finished_calls: VecDeque<ToolCallId>,
    terminals: Vec<Terminal>,
}

/// An assistant message or visible reasoning.
#[derive(Debug, Clone, Serialize, Deserialize)]
struct Message {
    kind: BlockKind,
    id: String,
    /// How many items it takes up in the events. It gets another one when it goes on after
    /// something else, or changes in a way that isn't an addition.
    parts: u32,
    text: SeenText,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct OpenText {
    kind: BlockKind,
    /// The message's id, or `None` when the agent gave none.
    message_id: Option<String>,
    /// The id of the message's current part in the events.
    part_id: String,
    anchor: Option<Anchor>,
}

/// What to tell the user about a tool call.
pub(super) struct CallSummary {
    /// Raw ACP tool call name, if the agent reported one (without falling back to `kind`).
    pub(super) name: Option<String>,
    pub(super) kind: ToolKind,
    pub(super) title: String,
    pub(super) input: Value,
}

/// A tool call without a result yet.
#[derive(Debug, Clone, Serialize, Deserialize)]
struct Call {
    id: ToolCallId,
    name: Option<String>,
    title: Option<String>,
    kind: ToolCallKind,
    input: Option<Value>,
    /// Whether its `tool_call_started` event went out, which can't be amended. It waits until
    /// the call runs: before that the agent may still be writing the input.
    started: bool,
    output: SeenText,
    /// What it produced that isn't text.
    items: Vec<Value>,
    raw_output: Option<Value>,
}

impl Call {
    fn tool_name(&self) -> &str {
        self.name.as_ref().unwrap_or(&self.kind.name)
    }

    fn title(&self) -> &str {
        let title = self.title.as_deref().filter(|title| !title.is_empty());
        title.unwrap_or_else(|| self.tool_name())
    }
}

/// A terminal the agent runs, whose output belongs to a tool call.
#[derive(Debug, Clone, Serialize, Deserialize)]
struct Terminal {
    id: String,
    /// The call that shows it, once that is known.
    call_id: Option<ToolCallId>,
    /// What that call was called, if it is over. The terminal can go on without it.
    #[serde(default)]
    title: Option<String>,
    output: SeenText,
    /// The start of a character that the last chunk cut in half.
    partial: Vec<u8>,
    /// Output from before the call was known.
    unclaimed: String,
}

/// A text that is known without being kept: its length and FNV-1a hash.
#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
struct SeenText {
    len: usize,
    hash: u64,
}

impl Default for SeenText {
    fn default() -> Self {
        Self {
            len: 0,
            hash: 0xcbf2_9ce4_8422_2325,
        }
    }
}

impl SeenText {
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

impl Transcript {
    /// Fails the calls that will get no result any more: those that don't go on in the
    /// `background`.
    pub(super) fn abandon_calls(&mut self, background: &Background, events: &mut Vec<Event>) {
        while let Some(index) = self
            .calls
            .iter()
            .position(|call| !self.is_in_background(Some(&call.id), None, Some(background)))
        {
            self.finish_call(index, ToolCallStatus::Failed, events);
        }
    }

    /// Whether a terminal goes on in the `background`, or a call does, by itself or in a terminal
    /// it shows.
    pub(super) fn is_in_background(
        &self,
        call_id: Option<&ToolCallId>,
        terminal_id: Option<&str>,
        background: Option<&Background>,
    ) -> bool {
        let Some(background) = background else {
            return false;
        };
        let mut terminals = self.terminals.iter();
        terminal_id.is_some_and(|id| background.has_terminal(id))
            || call_id.is_some_and(|call_id| {
                background.has_call(call_id)
                    || terminals.any(|terminal| {
                        terminal.call_id.as_ref() == Some(call_id)
                            && background.has_terminal(&terminal.id)
                    })
            })
    }

    /// Reports a call that waits for something before it can run. It has to be known by then.
    pub(super) fn start_waiting(&mut self, call_id: &ToolCallId, events: &mut Vec<Event>) {
        if let Some(index) = self.calls.iter().position(|call| call.id == *call_id) {
            self.start_call(index, events);
        }
    }

    /// Describes a call that isn't over.
    pub(super) fn describe_call(&self, call_id: &ToolCallId) -> Option<CallSummary> {
        let call = self.calls.iter().find(|call| call.id == *call_id)?;
        Some(CallSummary {
            name: call.name.clone(),
            kind: call.kind.kind,
            title: call.title().to_owned(),
            input: call.input.clone().unwrap_or_default(),
        })
    }

    /// The title of the call that shows a terminal, even if that is over.
    pub(super) fn describe_terminal(&self, id: &str) -> Option<String> {
        let terminal = self.terminals.iter().find(|terminal| terminal.id == id)?;
        let running = terminal.call_id.as_ref();
        let running = running.and_then(|call_id| self.describe_call(call_id));
        running
            .map(|call| call.title)
            .or_else(|| terminal.title.clone())
    }

    /// Takes a change of a message's text. A message without an id goes on until something
    /// else comes. `anchor_mode` says whether and how its id names it in the Harness session.
    pub(super) fn text(
        &mut self,
        kind: BlockKind,
        message_id: Option<String>,
        change: Change<String>,
        anchor_mode: AnchorMode,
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
                remember(
                    &mut self.messages,
                    Message {
                        kind,
                        id: id.clone(),
                        parts: 0,
                        text: SeenText::default(),
                    },
                );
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
            let anchor = message_id.as_deref().and_then(|id| anchor_mode.anchor(id));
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
                output: SeenText::default(),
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
        if is_running {
            self.start_call(index, events);
        }
        self.push_output(index, delta, events);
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
        events.push(Event::new(EventKind::ToolCallStarted {
            call_id: call.id.clone(),
            tool_name: call.tool_name().to_owned(),
            tool_kind: call.kind.kind,
            input: call.input.clone().unwrap_or_default(),
            title: call.title().to_owned(),
        }));
    }

    /// Adds to the output of a call, which has to be running then.
    fn push_output(&mut self, index: usize, delta: String, events: &mut Vec<Event>) {
        if !delta.is_empty() {
            self.start_call(index, events);
            let call_id = self.calls[index].id.clone();
            events.push(Event::new(EventKind::ToolOutputDelta { call_id, delta }));
        }
    }

    /// The result is what the events haven't told yet: the content that isn't text, or else
    /// the raw output.
    fn finish_call(&mut self, index: usize, status: ToolCallStatus, events: &mut Vec<Event>) {
        self.start_call(index, events);
        let call = self.calls.remove(index);
        for terminal in &mut self.terminals {
            if terminal.call_id.as_ref() == Some(&call.id) {
                terminal.title = Some(call.title().to_owned());
            }
        }
        let result = if call.items.is_empty() {
            call.raw_output.filter(|output| !output.is_null())
        } else {
            Some(Value::Array(call.items))
        };
        events.push(Event::new(EventKind::ToolCallFinished {
            call_id: call.id.clone(),
            status,
            result,
            images: Vec::new(),
        }));
        remember(&mut self.finished_calls, call.id);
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
                    self.push_output(index, delta, events);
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
            self.push_output(index, unclaimed, events);
        }
    }

    fn terminal_mut(&mut self, id: &str) -> &mut Terminal {
        let known = self.terminals.iter().position(|terminal| terminal.id == id);
        let index = known.unwrap_or_else(|| {
            self.terminals.push(Terminal {
                id: id.to_owned(),
                call_id: None,
                title: None,
                output: SeenText::default(),
                partial: Vec::new(),
                unclaimed: String::new(),
            });
            self.terminals.len() - 1
        });
        &mut self.terminals[index]
    }
}

/// Adds something to the latest ones, in place of the oldest if there are too many.
fn remember<T>(latest: &mut VecDeque<T>, new: T) {
    if latest.len() == REMEMBERED {
        latest.pop_front();
    }
    latest.push_back(new);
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
