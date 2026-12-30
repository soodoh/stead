//! Turns a conversation's records into Harness events.

use std::collections::{BTreeMap, BTreeSet, VecDeque};

use serde::Deserialize;
use serde_json::{Value, json};

use super::tools;
use super::transcript::{Record, RecordKind, ToolCall};
use crate::command::ContentBlock;
use crate::event::{
    Anchor, Event, EventKind, MessageId, NativeSessionId, NoticeLevel, ReasoningId,
    SubagentOutcome, SubagentScope, ToolCallId, ToolCallStatus, TurnCause, TurnOutcome,
};
use crate::reader::SessionEvent;
use crate::time::Timestamp;

/// Notice text emitted for a `Checkpoint` (conversation compaction) record.
pub(super) const COMPACTED_NOTICE: &str = "Antigravity compacted the conversation.";

/// Per-read notes returned by [`Mapper::into_adapter_notes`] for [`super::AgyAdapter`].
#[derive(Default)]
pub(super) struct AdapterNotes {
    pub suppressed_idle: BTreeSet<NativeSessionId>,
    pub handled_prompt_stops: BTreeSet<Anchor>,
    /// Count of succeeded `send_message` calls per recipient in records at or before `after`.
    pub prior_sent_messages: BTreeMap<NativeSessionId, usize>,
    /// Count of incoming conversation `SYSTEM_MESSAGE` records per sender in records at or before
    /// `after` (for Subagent conversations).
    pub prior_received_messages: BTreeMap<NativeSessionId, usize>,
    /// Sender conversation of each new (`is_new`) incoming conversation `SYSTEM_MESSAGE` step
    /// (for Subagent conversations), keyed by step anchor.
    pub incoming_message_senders: BTreeMap<Anchor, NativeSessionId>,
}

/// Maps the records of one conversation, in order.
///
/// Every record goes through one mapper, also those before the anchor of a read, because the
/// earlier ones say which calls and which Turn are open.
pub(super) struct Mapper<'a> {
    session: &'a NativeSessionId,
    /// The scope of every event, when the conversation is a Subagent's. A Subagent has no Turns
    /// of its own.
    scope: Option<SubagentScope>,
    turn_active: bool,
    /// The calls without a result yet, in the order their results come.
    open_calls: VecDeque<OpenCall>,
    /// Whether the user canceled a tool call of the current planner response.
    canceled: bool,
    /// Every Subagent this conversation started.
    subagents: BTreeSet<SubagentScope>,
    /// The ones that work on something they haven't reported on.
    running: BTreeSet<SubagentScope>,
    /// Subagents whose latest completion was a direct message from the Subagent, so a trailing
    /// idle report for that same run is ignored.
    completed_by_message: BTreeSet<SubagentScope>,
    /// Subagents whose next new (`is_new`) `sender=system` idle report after `completed_by_message`
    /// is allowed through because another conversation woke or resumed them without an intervening
    /// `send_message` in this transcript.
    allow_idle_for: BTreeSet<SubagentScope>,
    /// Subagents whose new (`is_new`) `sender=system` idle report was suppressed by
    /// `completed_by_message` during this read.
    suppressed_idle: BTreeSet<NativeSessionId>,
    /// Step anchors of new (`is_new`) stop notices whose preceding `UserInput` already closed the
    /// interrupted Turn (`stop_handled_by_prompt == true`).
    handled_prompt_stops: BTreeSet<Anchor>,
    /// Count of succeeded `send_message` calls per recipient in records at or before `after`.
    prior_sent_messages: BTreeMap<NativeSessionId, usize>,
    /// Count of incoming conversation `SYSTEM_MESSAGE` records per sender in records at or before
    /// `after` (for Subagent conversations).
    prior_received_messages: BTreeMap<NativeSessionId, usize>,
    /// Sender conversation of each new (`is_new`) incoming conversation `SYSTEM_MESSAGE` step
    /// (for Subagent conversations), keyed by step anchor.
    incoming_message_senders: BTreeMap<Anchor, NativeSessionId>,
    /// Whether the preceding `UserInput` already ended the previous Turn using trailing stop
    /// notice(s) in the current run of `SystemMessage` records.
    stop_handled_by_prompt: bool,
    usage: Usage,
    /// The anchor and time of the current record's events.
    anchor: Option<Anchor>,
    timestamp: Option<Timestamp>,
    events: Vec<SessionEvent>,
}

struct OpenCall {
    /// The step that holds its result.
    step: u64,
    call: ToolCall,
}

/// What the current Turn used so far.
#[derive(Default)]
struct Usage {
    model: Option<String>,
    input_tokens: u64,
    cache_read_tokens: u64,
    output_tokens: u64,
}

impl<'a> Mapper<'a> {
    pub fn new(session: &'a NativeSessionId, scope: Option<SubagentScope>) -> Self {
        Self {
            session,
            scope,
            turn_active: false,
            open_calls: VecDeque::new(),
            canceled: false,
            subagents: BTreeSet::new(),
            running: BTreeSet::new(),
            completed_by_message: BTreeSet::new(),
            allow_idle_for: BTreeSet::new(),
            suppressed_idle: BTreeSet::new(),
            handled_prompt_stops: BTreeSet::new(),
            prior_sent_messages: BTreeMap::new(),
            prior_received_messages: BTreeMap::new(),
            incoming_message_senders: BTreeMap::new(),
            stop_handled_by_prompt: false,
            usage: Usage::default(),
            anchor: None,
            timestamp: None,
            events: Vec::new(),
        }
    }

    pub fn with_allow_idle_for(mut self, allow_idle_for: &BTreeSet<NativeSessionId>) -> Self {
        self.allow_idle_for = allow_idle_for
            .iter()
            .map(|id| SubagentScope::new(id.as_str()))
            .collect();
        self
    }

    pub fn into_adapter_notes(self) -> AdapterNotes {
        AdapterNotes {
            suppressed_idle: self.suppressed_idle,
            handled_prompt_stops: self.handled_prompt_stops,
            prior_sent_messages: self.prior_sent_messages,
            prior_received_messages: self.prior_received_messages,
            incoming_message_senders: self.incoming_message_senders,
        }
    }

    /// Returns the events of the next record, which `later` follow. `is_new` is true for records
    /// strictly after the read anchor.
    pub fn map(&mut self, record: Record, later: &[Record], is_new: bool) -> Vec<SessionEvent> {
        self.anchor = Some(anchor(record.step_index));
        self.timestamp = happened_at(&record);
        if record.kind != RecordKind::SystemMessage {
            self.stop_handled_by_prompt = false;
        }
        self.fail_calls_without_result(&record);
        match record.kind {
            RecordKind::UserInput => {
                if is_first_after_stop(later) {
                    self.stop_subagents(|_| true);
                    self.finish_turn(TurnOutcome::Interrupted);
                    self.stop_handled_by_prompt = true;
                }
                self.user_message(user_request(&record.content));
            }
            RecordKind::PlannerResponse => self.planner_response(&record),
            RecordKind::Generic => self.tool_result(record, is_new),
            RecordKind::SystemMessage => self.system_message(&record, is_new),
            RecordKind::Checkpoint => {
                self.add_usage(&record);
                self.notice(NoticeLevel::Info, COMPACTED_NOTICE);
            }
            RecordKind::ErrorMessage => self.notice(NoticeLevel::Error, &record.content),
            RecordKind::Unknown => self.unrecognized(record),
        }
        std::mem::take(&mut self.events)
    }

    fn user_message(&mut self, text: &str) {
        self.ensure_turn();
        let message = EventKind::UserMessage {
            command_id: None,
            content: vec![ContentBlock::text(text)],
        };
        self.emit(message);
    }

    fn planner_response(&mut self, record: &Record) {
        self.ensure_turn();
        self.add_usage(record);
        if !record.thinking.is_empty() {
            let reasoning_id = ReasoningId::new(self.item_id(record.step_index));
            let started = EventKind::ReasoningStarted {
                reasoning_id: reasoning_id.clone(),
            };
            self.emit(started);
            let delta = EventKind::ReasoningDelta {
                reasoning_id: reasoning_id.clone(),
                delta: record.thinking.clone(),
            };
            self.emit(delta);
            self.emit(EventKind::ReasoningFinished { reasoning_id });
        }
        if !record.content.is_empty() {
            let message_id = MessageId::new(self.item_id(record.step_index));
            let started = EventKind::AssistantMessageStarted {
                message_id: message_id.clone(),
            };
            self.emit(started);
            let delta = EventKind::AssistantTextDelta {
                message_id: message_id.clone(),
                delta: record.content.clone(),
            };
            self.emit(delta);
            self.emit(EventKind::AssistantMessageFinished { message_id });
        }
        for (step, call) in (record.step_index + 1..).zip(&record.tool_calls) {
            let started = EventKind::ToolCallStarted {
                call_id: ToolCallId::new(self.item_id(step)),
                tool_name: call.name.clone(),
                tool_kind: tools::kind(&call.name),
                input: call.args.clone(),
                title: tools::title(&call.name, &call.args),
            };
            self.emit(started);
            let call = call.clone();
            self.open_calls.push_back(OpenCall { step, call });
        }

        if record.status == "CANCELED" {
            self.fail_open_calls();
            self.finish_turn(TurnOutcome::Interrupted);
        } else if record.tool_calls.is_empty()
            && !record.content.is_empty()
            && self.running.is_empty()
        {
            // While a Subagent runs, agy waits for its report and then goes on by itself.
            self.finish_turn(TurnOutcome::Completed);
        }
    }

    /// The result of the call whose position fits, because the transcript has no call ids.
    fn tool_result(&mut self, record: Record, is_new: bool) {
        let Some(OpenCall { call, .. }) = self
            .open_calls
            .pop_front_if(|call| call.step == record.step_index)
        else {
            // The planner response that made the call is missing.
            return self.unrecognized(record);
        };
        let (_, text) = tool_output(&record.content);
        let call_id = ToolCallId::new(self.item_id(record.step_index));
        if !text.is_empty() {
            let output = EventKind::ToolOutputDelta {
                call_id: call_id.clone(),
                delta: text.to_owned(),
            };
            self.emit(output);
        }
        // A command that moved to the background is RUNNING, but its call is over.
        let succeeded = matches!(record.status.as_str(), "DONE" | "RUNNING")
            && record.exit_code.unwrap_or_default() == 0;
        let status = if succeeded {
            ToolCallStatus::Completed
        } else {
            ToolCallStatus::Failed
        };
        let result = if record.media.is_empty() {
            Value::from(text)
        } else {
            json!({ "content": text, "media": record.media })
        };
        let finished = EventKind::ToolCallFinished {
            call_id: call_id.clone(),
            status,
            result: Some(result),
        };
        self.emit(finished);

        if succeeded {
            match call.name.as_str() {
                "invoke_subagent" => self.start_subagent(call_id, &call.args, text),
                "manage_subagents" => self.manage_subagents(&call.args),
                "send_message" => {
                    if !is_new && let Some(recipient) = call.args["Recipient"].as_str() {
                        *self
                            .prior_sent_messages
                            .entry(NativeSessionId::new(recipient))
                            .or_default() += 1;
                    }
                    self.resume_subagent(&call.args);
                }
                _ => {}
            }
        }
        self.canceled |= record.status == "CANCELED";
        self.finish_canceled_turn();
    }

    /// Fails the open calls whose results `record` shows to be missing: it is a later step, or
    /// it takes a result's place.
    fn fail_calls_without_result(&mut self, record: &Record) {
        if matches!(record.kind, RecordKind::Generic | RecordKind::Unknown) {
            while let Some(open) = self
                .open_calls
                .pop_front_if(|call| call.step < record.step_index)
            {
                self.fail_call(&open);
            }
        } else {
            self.fail_open_calls();
        }
        self.finish_canceled_turn();
    }

    fn fail_open_calls(&mut self) {
        while let Some(open) = self.open_calls.pop_front() {
            self.fail_call(&open);
        }
    }

    fn fail_call(&mut self, open: &OpenCall) {
        let finished = EventKind::ToolCallFinished {
            call_id: ToolCallId::new(self.item_id(open.step)),
            status: ToolCallStatus::Failed,
            result: None,
        };
        self.emit(finished);
    }

    /// Ends the Turn once every call beside a canceled one has its result.
    fn finish_canceled_turn(&mut self) {
        if self.canceled && self.open_calls.is_empty() {
            self.canceled = false;
            self.finish_turn(TurnOutcome::Interrupted);
        }
    }

    fn start_subagent(&mut self, call_id: ToolCallId, args: &Value, text: &str) {
        if let Some(started) = parse_started_subagent(Some(call_id), args, text) {
            if let EventKind::SubagentStarted { ref subagent, .. } = started {
                self.subagents.insert(subagent.clone());
                self.running.insert(subagent.clone());
                self.completed_by_message.remove(subagent);
            }
            self.emit(started);
        }
    }

    fn manage_subagents(&mut self, args: &Value) {
        match args["Action"].as_str() {
            Some("kill_all") => self.stop_subagents(|_| true),
            Some("kill") => {
                let killed = args["ConversationIds"].as_array();
                let killed: Vec<&str> = killed
                    .into_iter()
                    .flatten()
                    .flat_map(Value::as_str)
                    .collect();
                self.stop_subagents(|subagent| killed.contains(&subagent.as_str()));
            }
            _ => {}
        }
    }

    /// A Subagent works again after a message from the conversation that started it.
    fn resume_subagent(&mut self, args: &Value) {
        let recipient = args["Recipient"].as_str().map(SubagentScope::new);
        if let Some(recipient) = recipient.filter(|it| self.subagents.contains(it)) {
            self.completed_by_message.remove(&recipient);
            self.running.insert(recipient);
        }
    }

    fn stop_subagents(&mut self, is_stopped: impl Fn(&SubagentScope) -> bool) {
        for subagent in self
            .running
            .extract_if(.., |it| is_stopped(it))
            .collect::<Vec<_>>()
        {
            let finished = EventKind::SubagentFinished {
                subagent,
                outcome: SubagentOutcome::Stopped,
                result: None,
            };
            self.emit(finished);
        }
        self.completed_by_message.retain(|it| !is_stopped(it));
    }

    /// A message from another conversation, a background task or agy itself.
    fn system_message(&mut self, record: &Record, is_new: bool) {
        let Some((sender, text)) = message(&record.content) else {
            return self.notice(NoticeLevel::Info, &record.content);
        };
        let subagent = SubagentScope::new(sender);
        if self.subagents.contains(&subagent) {
            self.completed_by_message.insert(subagent.clone());
            self.complete_subagent(subagent, text);
        } else if let Some((subagent, response)) = idle_report(sender, text)
            .map(|(id, response)| (SubagentScope::new(id), response))
            .filter(|(subagent, _)| self.subagents.contains(subagent))
        {
            if !self.completed_by_message.remove(&subagent)
                || (is_new && self.allow_idle_for.contains(&subagent))
            {
                self.complete_subagent(subagent, response);
            } else if is_new {
                self.suppressed_idle
                    .insert(NativeSessionId::new(subagent.as_str()));
            }
        } else if self.scope.is_some() && is_conversation(sender) {
            // The conversation that started this one, giving it its task.
            let sender_id = NativeSessionId::new(sender);
            if is_new {
                if let Some(anchor) = self.anchor.clone() {
                    self.incoming_message_senders.insert(anchor, sender_id);
                }
            } else {
                *self.prior_received_messages.entry(sender_id).or_default() += 1;
            }
            self.user_message(text);
        } else {
            let is_stop = stops_everything(sender, text);
            if is_stop {
                self.stop_subagents(|_| true);
            }
            self.notice(NoticeLevel::Info, text);
            if is_stop {
                if self.stop_handled_by_prompt {
                    if is_new && let Some(anchor) = self.anchor.clone() {
                        self.handled_prompt_stops.insert(anchor);
                    }
                } else {
                    self.finish_turn(TurnOutcome::Interrupted);
                }
            }
        }
    }

    fn complete_subagent(&mut self, subagent: SubagentScope, result: &str) {
        self.ensure_turn();
        self.running.remove(&subagent);
        let finished = EventKind::SubagentFinished {
            subagent,
            outcome: SubagentOutcome::Completed,
            result: Some(result.to_owned()),
        };
        self.emit(finished);
    }

    fn notice(&mut self, level: NoticeLevel, text: &str) {
        let text = text.to_owned();
        self.emit(EventKind::Notice { level, text });
    }

    fn unrecognized(&mut self, mut record: Record) {
        let raw = record.raw.take();
        let wire_type = raw["type"].as_str().map(str::to_owned);
        self.emit(EventKind::Unrecognized { wire_type, raw });
    }

    fn add_usage(&mut self, record: &Record) {
        let usage = &mut self.usage;
        if record.model.is_some() {
            usage.model.clone_from(&record.model);
        }
        usage.input_tokens += record.input_tokens;
        usage.cache_read_tokens += record.cache_read_tokens;
        usage.output_tokens += record.output_tokens;
    }

    fn ensure_turn(&mut self) {
        if self.scope.is_none() && !self.turn_active {
            self.turn_active = true;
            self.emit(EventKind::TurnStarted {
                cause: TurnCause::Message,
            });
        }
    }

    fn finish_turn(&mut self, outcome: TurnOutcome) {
        let usage = std::mem::take(&mut self.usage);
        if !std::mem::take(&mut self.turn_active) {
            return;
        }
        if let Some(model) = usage.model {
            let turn_usage = EventKind::TurnUsage {
                input_tokens: usage.input_tokens,
                cache_read_tokens: usage.cache_read_tokens,
                cache_write_tokens: 0,
                output_tokens: usage.output_tokens,
                model,
                cost: None,
                speed: None,
            };
            self.emit(turn_usage);
        }
        self.emit(EventKind::TurnFinished { outcome });
    }

    fn emit(&mut self, kind: EventKind) {
        let event = Event {
            scope: self.scope.clone(),
            anchor: self.anchor.clone(),
            kind,
        };
        let timestamp = self.timestamp;
        self.events.push(SessionEvent { timestamp, event });
    }

    /// An id for what a step holds, unique among all conversations.
    fn item_id(&self, step: u64) -> String {
        format!("{}/{step}", self.session)
    }
}

pub(super) fn anchor(step: u64) -> Anchor {
    Anchor::agy_step_index(step.to_string())
}

pub(super) fn created_at(record: &Record) -> Option<Timestamp> {
    Timestamp::from_rfc3339(record.created_at.as_deref()?)
}

/// When a record's events happened, which for a tool result is when the tool was done.
fn happened_at(record: &Record) -> Option<Timestamp> {
    let completed_at = match record.kind {
        RecordKind::Generic => tool_output(&record.content).0,
        _ => None,
    };
    completed_at.or_else(|| created_at(record))
}

/// What the user wrote, without the metadata agy adds for the model.
fn user_request(content: &str) -> &str {
    let request = content
        .strip_prefix("<USER_REQUEST>")
        .and_then(|rest| rest.rsplit_once("</USER_REQUEST>"));
    request.map_or(content, |(request, _)| request).trim()
}

/// Splits the lines that say when a tool ran from its output, and returns when it was done.
fn tool_output(content: &str) -> (Option<Timestamp>, &str) {
    let mut completed_at = None;
    let mut rest = content;
    if let Some((_, after)) = line_after(rest, "Created At: ") {
        rest = after;
        if let Some((time, after)) = line_after(rest, "Completed At: ") {
            completed_at = Timestamp::from_rfc3339(time);
            rest = after;
        }
    }
    (completed_at, rest)
}

/// What follows `label` on the first line of `text`, and the lines after it.
fn line_after<'t>(text: &'t str, label: &str) -> Option<(&'t str, &'t str)> {
    let text = text.strip_prefix(label)?;
    Some(text.split_once('\n').unwrap_or((text, "")))
}

/// Whether another conversation gave this one its first task, which makes it a Subagent.
pub(super) fn starts_as_subagent(records: &[Record]) -> bool {
    let first = records
        .first()
        .filter(|record| record.kind == RecordKind::SystemMessage)
        .and_then(|record| message(&record.content));
    first.is_some_and(|(sender, _)| is_conversation(sender))
}

/// Whether a prompt with the records `later` after it is followed immediately by agy's notice
/// that everything it did was stopped. When a Subagent's report was waiting at the stop, agy
/// writes the notice before the prompt instead, which `system_message` handles directly.
fn is_first_after_stop(later: &[Record]) -> bool {
    later
        .iter()
        .take_while(|record| record.kind == RecordKind::SystemMessage)
        .filter_map(|record| message(&record.content))
        .any(|(sender, text)| stops_everything(sender, text))
}

/// Whether a `system` message's text is agy's notice that it was started again, or that the user
/// stopped everything (excluding Subagent idle reports whose response happens to mention that
/// phrase).
pub(super) fn is_stop_notice_text(text: &str) -> bool {
    idle_report("system", text).is_none() && text.contains("All your subagents")
}

/// Whether a message is agy's notice that it was started again, or that the user stopped
/// everything.
fn stops_everything(sender: &str, text: &str) -> bool {
    sender == "system" && is_stop_notice_text(text)
}

/// Whether a message's sender is a conversation rather than agy or a background task.
fn is_conversation(sender: &str) -> bool {
    sender != "system" && !sender.contains("/task-")
}

/// Parses an `invoke_subagent` tool result and its arguments into a `SubagentStarted` event.
pub(super) fn parse_started_subagent(
    call_id: Option<ToolCallId>,
    args: &Value,
    text: &str,
) -> Option<EventKind> {
    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct Created {
        conversation_id: String,
    }
    #[derive(Deserialize)]
    #[serde(rename_all = "PascalCase")]
    struct Arguments {
        role: Option<String>,
        type_name: Option<String>,
        prompt: Option<String>,
    }
    // The new conversation is described as JSON between two sentences.
    let created = text.find('{').and_then(|start| {
        let mut values = serde_json::Deserializer::from_str(&text[start..]).into_iter();
        values.next()?.ok()
    })?;
    let Created { conversation_id } = created;
    let args = Arguments::deserialize(args).ok()?;
    let subagent = SubagentScope::new(conversation_id);
    Some(EventKind::SubagentStarted {
        subagent,
        call_id,
        description: args
            .role
            .or_else(|| args.type_name.clone())
            .unwrap_or_else(|| "Subagent".to_owned()),
        agent_type: args.type_name,
        prompt: args.prompt,
    })
}

/// The Subagent id and response of agy's plain-text idle report, when `sender` is `system`.
///
/// Format seen in agy 1.5.31 and 1.6.4:
/// `Subagent <id> has gone idle. This was the subagent's most recent response: <text>`
fn idle_report<'a>(sender: &str, text: &'a str) -> Option<(&'a str, &'a str)> {
    if sender != "system" {
        return None;
    }
    let rest = text.strip_prefix("Subagent ")?;
    let (id, rest) =
        rest.split_once(" has gone idle. This was the subagent's most recent response:")?;
    if id.is_empty() || id.contains(char::is_whitespace) {
        return None;
    }
    let response = if rest.is_empty() {
        ""
    } else {
        rest.strip_prefix(' ')?
    };
    Some((id, response))
}

/// The sender and text of a `[Message]`, without what agy puts around it for the model.
fn message(content: &str) -> Option<(&str, &str)> {
    let (_, message) = content.split_once("[Message] ")?;
    let (header, text) = message.split_once(" content=")?;
    let sender = header
        .split(' ')
        .find_map(|field| field.strip_prefix("sender="))?;
    let text = text.trim_end();
    let text = text.strip_suffix("</SYSTEM_MESSAGE>").unwrap_or(text);
    Some((sender, text.trim_end()))
}
