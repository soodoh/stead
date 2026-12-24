//! The native pi adapter (ADR 0005): `pi --mode rpc`, with the Stead pi extension loaded.
//!
//! pi has no approvals and no plan mode, so it always runs at full access. [`PiReader`] reads
//! pi's sessions.
//!
//! # The Stead pi extension
//!
//! It is `pi-extension/stead.ts` in this crate, and every launch loads it. It reports pi's
//! version, the session pi is in and the id of each message's session entry, none of which pi's
//! own wire has, and it carries out a Rewind. pi refuses to start when it can't load it.
//!
//! # Anchors
//!
//! A `pi_entry_id` anchor names an entry of the Harness session. pi adds a message to the session
//! only once it is complete, so user messages, and the ends of streamed text and reasoning, wait
//! for the extension to name their entry, which it does right after. A tool call has the entry of
//! the message that made it.
//!
//! The end of a Turn has the last entry that was added in it, so that a Thread's last anchor
//! covers the results and empty answers no other event is anchored at. A call's output and result
//! have no anchor: pi adds the results to the session only once every call of the message is done,
//! which is too long to hold them back.
//!
//! # Turns
//!
//! A Turn goes on until pi settles, over retries, compactions and queued messages. A message sent
//! into a Turn that is interrupted before pi takes it starts the next one.

mod dialog;
mod launch;
mod reader;
mod tools;
mod wire;

use std::collections::{BTreeMap, VecDeque};
use std::time::Duration;

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::adapter::{Adapter, AdapterOutput, ClockTick, OutputStream, StateBlob, StateError};
use crate::blocks::BlockKind;
use crate::capabilities::{Capabilities, Capability, HarnessVersion, TestedVersionRange};
use crate::command::{Attachment, Command, CommandBody, CommandId, ContentBlock};
use crate::event::{
    Anchor, Cost, Event, EventKind, NativeSessionId, NoticeLevel, SwitchCause, ToolCallId,
    ToolCallStatus, TurnOutcome,
};
use crate::jsonl::{self, LineBuffer};
use crate::launch::{
    HeadlessLaunchRequest, HeadlessSession, LaunchError, LaunchSpec, OneShotLaunchRequest,
    OutputError, ProbeLaunchRequest,
};
use crate::request::{QuestionAnswer, RequestId};
use crate::version_notice::SessionVersionNotice;

pub use reader::{PiEntries, PiReader};

use wire::{Dialog, StopReason, WireEvent};

/// Drives one pi process.
///
/// Create a new adapter for every process, including one that resumes a session. It opens with a
/// `get_state` request, ready to be written.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PiAdapter {
    /// The session the process was launched for.
    launched: HeadlessSession,
    /// The session pi is in, once it has said so.
    session_id: Option<NativeSessionId>,
    session_started: bool,
    harness_version: Option<String>,
    version_notice: SessionVersionNotice,
    lines: LineBuffer,
    /// How many requests the adapter made of its own accord, which numbers the next one.
    requests_sent: u64,
    /// Requests pi hasn't answered, except prompts, by the id they were sent with.
    requests: BTreeMap<String, Request>,
    /// The anchor that each unanswered [`PiAdapter::request_entries`] asked after.
    #[serde(default)]
    entry_requests: BTreeMap<String, Option<Anchor>>,
    /// Messages pi hasn't added to the session, in the order they were sent.
    prompts: Vec<Prompt>,
    steering: Queue,
    follow_up: Queue,
    /// The prompts that the next user messages come from, or `None` for each that comes from
    /// somewhere else.
    next_messages: VecDeque<Option<CommandId>>,
    /// What pi can't do anything else beside.
    exclusive: Option<Exclusive>,
    /// Commands that wait for their turn.
    deferred: VecDeque<Command>,
    /// The running Turn, as how its last assistant message ended.
    turn: Option<LastStop>,
    /// What was used since the last Turn ended. pi can compact the context for a prompt before it
    /// starts on it.
    usage: UsageTotal,
    /// Whether the running Turn is being interrupted.
    interrupting: bool,
    /// Whether the next Turn is to be interrupted as soon as pi has started it.
    interrupt_due: bool,
    message: Option<StreamingMessage>,
    held: Option<HeldMessage>,
    /// The entry of the last assistant message.
    calls_anchor: Option<Anchor>,
    /// The last entry added in the running Turn.
    #[serde(default)]
    last_entry: Option<Anchor>,
    open_calls: BTreeMap<String, OpenCall>,
    dialogs: Vec<OpenDialog>,
    outputs: VecDeque<AdapterOutput>,
}

/// A request the adapter sent.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Request {
    Abort,
    ClearQueues,
    Compact,
    FreshSession,
    Rename,
    Rewind,
    State,
}

impl Request {
    /// What pi couldn't do when it refuses.
    fn failure(self) -> &'static str {
        match self {
            Self::Abort => "interrupt the Turn",
            Self::ClearQueues => "return the messages it hasn't taken",
            Self::Compact => "compact the context",
            Self::FreshSession => "start a new session",
            Self::Rename => "rename the session",
            Self::Rewind => "rewind the session",
            Self::State => "report its state",
        }
    }
}

/// Something pi has to finish before it is sent anything else. pi works on everything it is sent
/// at once, and would refuse a prompt meanwhile or add it to the session it is leaving.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Exclusive {
    ClearQueues,
    Compact,
    FreshSession,
    Rewind {
        /// Why it failed, which pi says before it answers.
        error: Option<String>,
    },
    /// A Rewind right after the start, which turns a fork of the whole session into one at an
    /// entry.
    CutFork {
        error: Option<String>,
    },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct Prompt {
    command_id: CommandId,
    content: Vec<ContentBlock>,
    steer: bool,
    /// Whether pi has said what it does with it.
    answered: bool,
}

/// The adapter's copy of one of pi's message queues.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(transparent)]
struct Queue(Vec<QueuedMessage>);

#[derive(Debug, Clone, Serialize, Deserialize)]
struct QueuedMessage {
    text: String,
    /// The prompt it comes from, once pi has said so.
    command_id: Option<CommandId>,
}

impl Queue {
    /// Brings the copy up to date and returns the messages that left the queue. pi either adds one
    /// at the end, takes out the first with a certain text, or clears the queue.
    fn update(&mut self, texts: Vec<String>) -> Vec<QueuedMessage> {
        if texts.len() >= self.0.len() {
            let added = texts.into_iter().skip(self.0.len());
            self.0.extend(added.map(|text| QueuedMessage {
                text,
                command_id: None,
            }));
            return Vec::new();
        }
        // From the end, so that the first of several with the same text is the one that left.
        let mut texts = texts.into_iter().rev().peekable();
        let mut left = Vec::new();
        for message in std::mem::take(&mut self.0).into_iter().rev() {
            if texts.next_if_eq(&message.text).is_some() {
                self.0.push(message);
            } else {
                left.push(message);
            }
        }
        self.0.reverse();
        left.reverse();
        left
    }

    /// Finds the message that a prompt with this text was queued as, among those no prompt has
    /// claimed. pi answers prompts in the order it queued them, but it can queue several before it
    /// answers the first, and an extension's messages are never answered.
    ///
    /// `later` are the texts of the prompts for this queue that were sent after it and have no
    /// answer yet.
    fn find(&mut self, text: &str, later: &[String]) -> Option<&mut QueuedMessage> {
        let unclaimed = |message: &QueuedMessage| message.command_id.is_none();
        let is_queued = |text: &str| {
            let mut messages = self.0.iter();
            messages.any(|message| unclaimed(message) && message.text == text)
        };
        if is_queued(text) {
            let mut messages = self.0.iter_mut();
            return messages.find(|message| unclaimed(message) && message.text == text);
        }
        // pi expanded a skill or template in it. So it did for each later one that isn't there
        // under its own text, and those come after it.
        let expanded_later = later.iter().filter(|text| !is_queued(text)).count();
        let mut candidates: Vec<&mut QueuedMessage> = self
            .0
            .iter_mut()
            .filter(|message| unclaimed(message) && !later.contains(&message.text))
            .collect();
        let at = candidates.len().saturating_sub(expanded_later + 1);
        (at < candidates.len()).then(|| candidates.swap_remove(at))
    }

    fn has_prompts(&self) -> bool {
        self.0.iter().any(|message| message.command_id.is_some())
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum LastStop {
    /// The Turn has no assistant message yet.
    #[default]
    NoAnswer,
    Normal,
    Aborted,
    Error(String),
}

/// What the models of a Turn used.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct UsageTotal {
    /// The model of the last assistant message.
    model: Option<String>,
    input_tokens: u64,
    cache_read_tokens: u64,
    cache_write_tokens: u64,
    output_tokens: u64,
    cost_nanos: u64,
}

impl UsageTotal {
    fn add(&mut self, usage: Option<Value>) {
        let Some(usage) = usage.and_then(|usage| wire::Usage::deserialize(usage).ok()) else {
            return;
        };
        self.input_tokens += usage.input;
        self.cache_read_tokens += usage.cache_read;
        self.cache_write_tokens += usage.cache_write;
        self.output_tokens += usage.output;
        self.cost_nanos += Cost::from_amount(usage.cost.total, "USD").map_or(0, |cost| cost.nanos);
    }

    /// The event that reports it, if a model answered.
    fn event(self) -> Option<EventKind> {
        let tokens = [
            self.input_tokens,
            self.cache_read_tokens,
            self.cache_write_tokens,
            self.output_tokens,
        ];
        if tokens.iter().all(|&tokens| tokens == 0) {
            return None;
        }
        Some(EventKind::TurnUsage {
            input_tokens: self.input_tokens,
            cache_read_tokens: self.cache_read_tokens,
            cache_write_tokens: self.cache_write_tokens,
            output_tokens: self.output_tokens,
            model: self.model?,
            // pi says 0 for a model it has no prices for.
            cost: (self.cost_nanos > 0).then(|| Cost {
                nanos: self.cost_nanos,
                currency: "USD".to_owned(),
            }),
        })
    }
}

/// An assistant message being streamed.
#[derive(Debug, Clone, Serialize, Deserialize)]
struct StreamingMessage {
    timestamp: i64,
    /// The blocks whose `*_started` event went out, by their index in the message.
    blocks: BTreeMap<usize, BlockKind>,
}

/// pi's messages have no id of their own, so a block is named by when its message started and
/// its place in it.
fn block_id(timestamp: i64, index: usize) -> String {
    format!("{timestamp}:{index}")
}

/// A complete message whose entry the extension hasn't named yet.
#[derive(Debug, Clone, Serialize, Deserialize)]
struct HeldMessage {
    role: String,
    timestamp: i64,
    /// The events that get the entry as their anchor.
    events: Vec<EventKind>,
}

/// A tool call without a result yet.
#[derive(Debug, Clone, Serialize, Deserialize)]
struct OpenCall {
    tool_name: String,
    /// Its output as pi last reported it.
    output: String,
}

/// A dialog that waits for its answer.
#[derive(Debug, Clone, Serialize, Deserialize)]
struct OpenDialog {
    id: String,
    dialog: Dialog,
    /// When pi stops waiting. A dialog with a timeout gets it with the first tick after it opened.
    expires_at: Option<ClockTick>,
}

impl PiAdapter {
    /// Creates the adapter for one pi process, which is launched for `session`.
    pub fn new(session: HeadlessSession) -> Self {
        let cuts_fork = matches!(session, HeadlessSession::Fork { at: Some(_), .. });
        let mut adapter = Self {
            launched: session,
            session_id: None,
            session_started: false,
            harness_version: None,
            version_notice: SessionVersionNotice::default(),
            lines: LineBuffer::default(),
            requests_sent: 0,
            requests: BTreeMap::new(),
            entry_requests: BTreeMap::new(),
            prompts: Vec::new(),
            steering: Queue::default(),
            follow_up: Queue::default(),
            next_messages: VecDeque::new(),
            exclusive: cuts_fork.then_some(Exclusive::CutFork { error: None }),
            deferred: VecDeque::new(),
            turn: None,
            usage: UsageTotal::default(),
            interrupting: false,
            interrupt_due: false,
            message: None,
            held: None,
            calls_anchor: None,
            last_entry: None,
            open_calls: BTreeMap::new(),
            dialogs: Vec::new(),
            outputs: VecDeque::new(),
        };
        adapter.request_own(Request::State, |id| json!({"id": id, "type": "get_state"}));
        adapter
    }

    /// Asks pi for the entries of its session after the one that `after` names, or for all of
    /// them. The answer comes out as [`AdapterOutput::Entries`], which
    /// [`PiReader::read_running`] reads. The holder writes each `command_id` once.
    pub fn request_entries(&mut self, command_id: CommandId, after: Option<&Anchor>) {
        let mut record = json!({"id": command_id, "type": "get_entries"});
        if let Some(anchor) = after {
            record["since"] = Value::String(anchor.value.clone());
        }
        self.entry_requests
            .insert(command_id.to_string(), after.cloned());
        self.write(command_id, &record);
    }

    fn emit(&mut self, anchor: Option<Anchor>, kind: EventKind) {
        self.outputs.push_back(AdapterOutput::event(Event {
            scope: None,
            anchor,
            kind,
        }));
    }

    fn emit_unrecognized(&mut self, wire_type: Option<String>, raw: Value) {
        self.emit(None, EventKind::Unrecognized { wire_type, raw });
    }

    fn notice(&mut self, level: NoticeLevel, text: impl Into<String>) {
        let text = text.into();
        self.emit(None, EventKind::Notice { level, text });
    }

    /// Writes a record for a command.
    fn write(&mut self, command_id: CommandId, record: &Value) {
        self.outputs.push_back(AdapterOutput::write_for_command(
            command_id,
            jsonl::line(record),
        ));
    }

    /// Writes a record of the adapter's own.
    fn write_own(&mut self, record: &Value) {
        self.outputs
            .push_back(AdapterOutput::write_protocol(jsonl::line(record)));
    }

    /// Sends a request for a command, under the command's id.
    fn request(&mut self, command_id: CommandId, request: Request, record: &Value) {
        self.requests.insert(command_id.to_string(), request);
        self.write(command_id, record);
    }

    /// Sends a request of the adapter's own.
    fn request_own(&mut self, request: Request, record: impl FnOnce(&str) -> Value) {
        self.requests_sent += 1;
        let id = format!("stead-{}", self.requests_sent);
        self.write_own(&record(&id));
        self.requests.insert(id, request);
    }

    fn handle_line(&mut self, line: &[u8]) {
        let line = line.trim_ascii();
        if line.is_empty() {
            return;
        }
        let Some(raw) = jsonl::parse(line) else {
            let text = String::from_utf8_lossy(line).into_owned();
            return self.emit_unrecognized(None, Value::String(text));
        };
        let Ok(event) = WireEvent::deserialize(&raw) else {
            return self.emit_unrecognized(wire::wire_type(&raw), raw);
        };
        match event {
            WireEvent::Response(response) => self.handle_response(response, raw),
            WireEvent::AgentStart => self.ensure_turn(),
            WireEvent::AgentSettled { aborted } => self.finish_turn(aborted),
            WireEvent::MessageStart { message } => {
                self.release_held(None);
                if let wire::Message::Assistant(message) = message {
                    self.ensure_turn();
                    self.close_message();
                    self.message = Some(StreamingMessage {
                        timestamp: message.timestamp,
                        blocks: BTreeMap::new(),
                    });
                }
            }
            WireEvent::MessageUpdate {
                assistant_message_event,
            } => match assistant_message_event {
                wire::MessageUpdate::TextDelta {
                    content_index,
                    delta,
                } => self.append_to_block(content_index, BlockKind::Text, delta),
                wire::MessageUpdate::ThinkingDelta {
                    content_index,
                    delta,
                } => self.append_to_block(content_index, BlockKind::Thinking, delta),
                _ => {}
            },
            WireEvent::MessageEnd { message } => {
                self.release_held(None);
                self.finish_message(message);
            }
            WireEvent::ToolExecutionStart {
                tool_call_id,
                tool_name,
                args,
            } => {
                self.release_held(None);
                self.start_call(tool_call_id, tool_name, args);
            }
            WireEvent::ToolExecutionUpdate {
                tool_call_id,
                partial_result,
            } => {
                self.stream_output(&tool_call_id, &tools::output_text(&partial_result));
            }
            WireEvent::ToolExecutionEnd {
                tool_call_id,
                result,
                is_error,
            } => self.finish_call(&tool_call_id, result, is_error),
            WireEvent::QueueUpdate {
                steering,
                follow_up,
            } => self.update_queues(steering, follow_up),
            WireEvent::SessionInfoChanged { name } => {
                if let Some(title) = name {
                    self.emit(None, EventKind::TitleChanged { title });
                }
            }
            WireEvent::CompactionEnd {
                reason,
                result,
                error_message,
            } => {
                // One that was asked for belongs to no Turn, and is answered with the same error.
                if reason != "manual" {
                    let usage = result.and_then(|mut result| Some(result.get_mut("usage")?.take()));
                    self.usage.add(usage);
                    if let Some(error) = error_message {
                        self.notice(NoticeLevel::Warning, error);
                    }
                }
            }
            WireEvent::ExtensionError {
                extension_path,
                error,
            } => self.handle_extension_error(&extension_path, error),
            WireEvent::ExtensionUiRequest { id } => self.handle_ui_request(id, raw),
            // The entry of a message that ends one of these was named before.
            WireEvent::AgentEnd | WireEvent::TurnEnd => self.release_held(None),
            WireEvent::TurnStart
            | WireEvent::AutoRetryEnd
            | WireEvent::AutoRetryStart
            | WireEvent::BashExecutionUpdate
            | WireEvent::CompactionStart
            | WireEvent::EntryAppended
            | WireEvent::SummarizationRetryAttemptStart
            | WireEvent::SummarizationRetryFinished
            | WireEvent::SummarizationRetryScheduled
            | WireEvent::ThinkingLevelChanged => {}
        }
    }

    fn handle_response(&mut self, response: wire::Response, raw: Value) {
        let id = response.id.unwrap_or_default();
        let result = if response.success {
            Ok(response.data)
        } else {
            Err(response.error.unwrap_or_else(|| "no reason".to_owned()))
        };
        if let Some(at) = self
            .prompts
            .iter()
            .position(|prompt| prompt.command_id.as_str() == id)
        {
            self.prompts[at].answered = true;
            self.handle_prompt_response(at, result);
            self.interrupt_due &= self.is_turn_due();
            self.reclaim_queued();
        } else if let Some(request) = self.requests.remove(&id) {
            self.handle_request_response(request, result);
        } else if let Some(after) = self.entry_requests.remove(&id) {
            self.put_out_entries(CommandId::new(id), after, result);
        } else {
            return self.emit_unrecognized(wire::wire_type(&raw), raw);
        }
        self.send_deferred();
    }

    /// Puts out pi's answer to [`request_entries`](Self::request_entries). One it refused says
    /// nothing in the Thread, because the session file answers then.
    fn put_out_entries(
        &mut self,
        command_id: CommandId,
        after: Option<Anchor>,
        result: Result<Value, String>,
    ) {
        let mut data = result.unwrap_or_default();
        let entries = match data.get_mut("entries").map(Value::take) {
            Some(Value::Array(entries)) => Some(entries),
            _ => None,
        };
        self.outputs.push_back(AdapterOutput::Entries(PiEntries {
            command_id,
            session_id: self.session_id.clone(),
            after,
            entries,
            leaf_id: data["leafId"].as_str().map(str::to_owned),
        }));
    }

    /// Handles what pi did with the prompt at this index: it started on it, queued it, had an
    /// extension handle it, or refused it.
    fn handle_prompt_response(&mut self, at: usize, result: Result<Value, String>) {
        let disposition = result
            .as_ref()
            .ok()
            .and_then(|data| data["disposition"].as_str());
        match disposition {
            Some("started") => {
                let command_id = self.prompts[at].command_id.clone();
                self.next_messages.push_back(Some(command_id));
                if std::mem::take(&mut self.interrupt_due) {
                    self.interrupting = true;
                    self.request_own(Request::Abort, |id| json!({"id": id, "type": "abort"}));
                }
                return;
            }
            Some("queued") => {
                let prompt = &self.prompts[at];
                let later: Vec<String> = self.prompts[at + 1..]
                    .iter()
                    .filter(|later| later.steer == prompt.steer && !later.answered)
                    .map(|later| wire::prompt_text(&later.content))
                    .collect();
                let queue = if prompt.steer {
                    &mut self.steering
                } else {
                    &mut self.follow_up
                };
                let text = wire::prompt_text(&prompt.content);
                if let Some(message) = queue.find(&text, &later) {
                    message.command_id = Some(prompt.command_id.clone());
                    return;
                }
            }
            Some("handled") => {}
            _ => {
                if let Ok(data) = &result {
                    let wire_type = Some("response/prompt".to_owned());
                    self.emit_unrecognized(wire_type, data.clone());
                }
            }
        }
        // It never gets to the model, so it gets a Turn of its own.
        let prompt = self.prompts.remove(at);
        self.release_held(None);
        let in_turn = self.turn.is_some();
        self.ensure_turn();
        self.emit(
            None,
            EventKind::UserMessage {
                command_id: Some(prompt.command_id),
                content: prompt.content,
            },
        );
        match result {
            Ok(_) if in_turn => {}
            Ok(_) => self.end_turn(TurnOutcome::Completed),
            Err(error) if in_turn => {
                self.notice(NoticeLevel::Error, format!("pi refused a message: {error}"));
            }
            Err(error) => self.end_turn(TurnOutcome::Failed { error }),
        }
    }

    fn handle_request_response(&mut self, request: Request, result: Result<Value, String>) {
        let mut error = result.as_ref().err().cloned();
        match request {
            Request::Abort | Request::Rename => {}
            Request::State => {
                match result.map(wire::State::deserialize) {
                    Ok(Ok(state)) => self.start_session(state),
                    Ok(Err(parse_error)) => error = Some(parse_error.to_string()),
                    Err(_) => {}
                }
                if let HeadlessSession::Fork { at: Some(at), .. } = &self.launched {
                    let entry = at.value.clone();
                    match error.take() {
                        Some(error) => self.fail_fork(&error),
                        None => self.request_own(Request::Rewind, |id| wire::rewind(id, &entry)),
                    }
                }
            }
            Request::Compact => self.exclusive = None,
            Request::FreshSession => {
                self.exclusive = None;
                if result.is_ok_and(|data| data["cancelled"] == true) {
                    error = Some("an extension cancelled it".to_owned());
                }
            }
            Request::ClearQueues => {
                self.exclusive = None;
                let count = |queue: &str| match &result {
                    Ok(data) => data[queue].as_array().map_or(0, Vec::len),
                    Err(_) => 0,
                };
                self.resend_last(count("steering") + count("followUp"));
            }
            Request::Rewind => match self.exclusive.take() {
                Some(Exclusive::Rewind { error: failed }) => error = error.or(failed),
                Some(Exclusive::CutFork { error: failed }) => {
                    if let Some(error) = error.take().or(failed) {
                        self.fail_fork(&error);
                    }
                }
                _ => {}
            },
        }
        if let Some(error) = error {
            let text = format!("pi couldn't {}: {error}", request.failure());
            self.notice(NoticeLevel::Error, text);
        }
    }

    /// Gives up on a fork that couldn't be cut. The session holds more than the new Thread does, so
    /// no command may get to it.
    fn fail_fork(&mut self, error: &str) {
        self.exclusive = Some(Exclusive::CutFork { error: None });
        let reason = format!("pi couldn't fork the session at an item: {error}");
        self.notice(NoticeLevel::Error, reason.clone());
        self.outputs
            .push_back(AdapterOutput::request_exit(reason, false));
    }

    fn start_session(&mut self, state: wire::State) {
        if std::mem::replace(&mut self.session_started, true) {
            return;
        }
        let session_id = NativeSessionId::new(state.session_id);
        self.session_id = Some(session_id.clone());
        let mut capabilities = self.static_capabilities();
        if state.session_file.is_none() {
            capabilities.remove(Capability::Resume);
            capabilities.remove(Capability::Fork);
        }
        if let Some(model) = state.model {
            if model.reasoning == Some(false) {
                capabilities.remove(Capability::Reasoning);
            }
            if model
                .input
                .is_some_and(|input| !input.iter().any(|kind| kind == "image"))
            {
                capabilities.remove(Capability::NativeAttachments);
            }
        }
        let started = EventKind::SessionStarted {
            session_id: session_id.clone(),
            harness_version: self.harness_version.clone(),
            capabilities,
        };
        self.emit(None, started);
        let tested = self.tested_versions();
        let version = self.harness_version.as_deref();
        if let Some(notice) = self.version_notice.check("pi", &tested, version) {
            self.outputs.push_back(AdapterOutput::event(notice));
        }
        if let HeadlessSession::Fork {
            parent_session_id, ..
        } = &self.launched
        {
            let switched = EventKind::SessionSwitched {
                from: parent_session_id.clone(),
                to: session_id,
                cause: SwitchCause::Fork,
            };
            self.emit(None, switched);
        }
    }

    fn handle_report(&mut self, report: wire::Report) {
        match report {
            wire::Report::Session { id, version } => {
                self.harness_version = Some(version);
                let to = NativeSessionId::new(id);
                let from = self.session_id.replace(to.clone());
                let Some(from) = from.filter(|from| *from != to) else {
                    return;
                };
                let cause = if self.exclusive == Some(Exclusive::FreshSession) {
                    SwitchCause::FreshSession
                } else {
                    SwitchCause::Harness
                };
                self.calls_anchor = None;
                self.emit(None, EventKind::SessionSwitched { from, to, cause });
            }
            wire::Report::Entry {
                id,
                role,
                timestamp,
            } => {
                let anchor = Anchor::pi_entry_id(id);
                self.last_entry = Some(anchor.clone());
                if role == "assistant" {
                    self.calls_anchor = Some(anchor.clone());
                }
                if self
                    .held
                    .as_ref()
                    .is_some_and(|held| held.role == role && held.timestamp == timestamp)
                {
                    self.release_held(Some(&anchor));
                }
            }
        }
    }

    fn handle_extension_error(&mut self, extension_path: &str, message: String) {
        if wire::is_rewind_error(extension_path)
            && let Some(Exclusive::Rewind { error } | Exclusive::CutFork { error }) =
                &mut self.exclusive
        {
            *error = Some(message);
            return;
        }
        let text = format!("A pi extension failed ({extension_path}): {message}");
        self.notice(NoticeLevel::Warning, text);
    }

    fn handle_ui_request(&mut self, id: String, raw: Value) {
        if let Ok(dialog) = Dialog::deserialize(&raw) {
            return self.open_dialog(id, dialog);
        }
        match wire::UiRequest::deserialize(&raw) {
            Ok(wire::UiRequest::Notify {
                message,
                notify_type,
            }) => {
                let level = match notify_type {
                    Some(wire::NotifyType::Error) => NoticeLevel::Error,
                    Some(wire::NotifyType::Warning) => NoticeLevel::Warning,
                    Some(wire::NotifyType::Info) | None => NoticeLevel::Info,
                };
                self.notice(level, message);
            }
            Ok(wire::UiRequest::SetStatus {
                status_key,
                status_text: Some(text),
            }) if status_key == wire::REPORT_KEY => match serde_json::from_str(&text) {
                Ok(report) => self.handle_report(report),
                Err(_) => self.emit_unrecognized(Some("stead_report".to_owned()), raw),
            },
            Ok(
                wire::UiRequest::SetStatus { .. }
                | wire::UiRequest::SetTitle
                | wire::UiRequest::SetWidget
                | wire::UiRequest::SetEditorText,
            ) => {}
            Err(_) => self.emit_unrecognized(wire::wire_type(&raw), raw),
        }
    }

    fn open_dialog(&mut self, id: String, dialog: Dialog) {
        // An aborted tool may go on to its next question, and pi can't stop before it is answered.
        if self.interrupting || self.interrupt_due {
            return self.write_own(&wire::cancel_dialog(&id));
        }
        self.emit(None, dialog.question(&id));
        self.dialogs.push(OpenDialog {
            id,
            dialog,
            expires_at: None,
        });
    }

    fn answer_dialog(
        &mut self,
        command_id: CommandId,
        request_id: &RequestId,
        answers: Option<&[QuestionAnswer]>,
    ) {
        let is_asked = |open: &OpenDialog| open.id == request_id.as_str();
        let Some(at) = self.dialogs.iter().position(is_asked) else {
            let text = "pi no longer waits for an answer to that question.";
            return self.notice(NoticeLevel::Info, text);
        };
        let open = &self.dialogs[at];
        let answer = match answers {
            Some(answers) => self
                .check_answers(request_id, answers)
                .map(|()| open.dialog.answer(&open.id, answers)),
            None => Ok(Some(wire::cancel_dialog(&open.id))),
        };
        let problem = match answer {
            Ok(Some(answer)) => {
                self.dialogs.remove(at);
                return self.write(command_id, &answer);
            }
            Ok(None) => "it doesn't fit the dialog".to_owned(),
            Err(error) => error.to_string(),
        };
        let text = format!("pi didn't get that answer and still waits: {problem}.");
        self.notice(NoticeLevel::Warning, text);
    }

    fn withdraw(&mut self, id: &str) {
        let request_id = RequestId::new(id);
        self.emit(None, EventKind::RequestWithdrawn { request_id });
    }

    /// Starts a Turn unless one is running.
    fn ensure_turn(&mut self) {
        if self.turn.is_none() {
            self.turn = Some(LastStop::NoAnswer);
            self.emit(None, EventKind::TurnStarted);
        }
    }

    /// Finishes the Turn once pi has settled.
    fn finish_turn(&mut self, aborted: bool) {
        self.release_held(None);
        self.ensure_turn();
        self.close_message();
        // pi settled before it got to these.
        for command_id in std::mem::take(&mut self.next_messages)
            .into_iter()
            .flatten()
        {
            let Some(prompt) = self.take_prompt(&command_id) else {
                continue;
            };
            let message = EventKind::UserMessage {
                command_id: Some(command_id),
                content: prompt.content,
            };
            self.emit(None, message);
        }
        let outcome = match self.turn.clone() {
            _ if aborted => TurnOutcome::Interrupted,
            Some(LastStop::Aborted) => TurnOutcome::Interrupted,
            Some(LastStop::Error(error)) => TurnOutcome::Failed { error },
            Some(LastStop::Normal) => TurnOutcome::Completed,
            Some(LastStop::NoAnswer) | None => TurnOutcome::Failed {
                error: "pi stopped before the model answered".to_owned(),
            },
        };
        self.end_turn(outcome);
        self.reclaim_queued();
        self.send_deferred();
    }

    /// Takes back the messages that pi left in its queues when it stopped. It would only take them
    /// with the next prompt.
    fn reclaim_queued(&mut self) {
        let is_starting =
            !self.next_messages.is_empty() || self.prompts.iter().any(|prompt| !prompt.answered);
        if self.turn.is_some() || is_starting || self.exclusive.is_some() {
            return;
        }
        if self.steering.has_prompts() || self.follow_up.has_prompts() {
            self.exclusive = Some(Exclusive::ClearQueues);
            self.request_own(
                Request::ClearQueues,
                |id| json!({"id": id, "type": "clear_queue"}),
            );
        }
    }

    fn end_turn(&mut self, outcome: TurnOutcome) {
        let anchor = self.last_entry.take();
        self.fail_open_calls(anchor.as_ref());
        self.interrupting = false;
        if self.turn.take().is_none() {
            return;
        }
        if let Some(usage) = std::mem::take(&mut self.usage).event() {
            self.emit(anchor.clone(), usage);
        }
        self.emit(anchor, EventKind::TurnFinished { outcome });
    }

    fn update_queues(&mut self, steering: Vec<String>, follow_up: Vec<String>) {
        let mut left = self.steering.update(steering);
        left.extend(self.follow_up.update(follow_up));
        // pi says that a message left a queue right before it adds it to the session, or right
        // before it answers `clear_queue`.
        self.next_messages
            .extend(left.into_iter().map(|message| message.command_id));
    }

    /// Sends the last `count` messages that left a queue again, because pi gave them back.
    fn resend_last(&mut self, count: usize) {
        let at = self.next_messages.len().saturating_sub(count);
        for command_id in self.next_messages.split_off(at).into_iter().flatten() {
            let prompt = self
                .prompts
                .iter_mut()
                .find(|prompt| prompt.command_id == command_id);
            if let Some(prompt) = prompt {
                prompt.answered = false;
                let record = wire::prompt(command_id.as_str(), &prompt.content, prompt.steer);
                // The command's own write is done, and a holder writes each only once.
                self.write_own(&record);
            }
        }
    }

    fn take_prompt(&mut self, command_id: &CommandId) -> Option<Prompt> {
        let at = self
            .prompts
            .iter()
            .position(|prompt| prompt.command_id == *command_id)?;
        Some(self.prompts.remove(at))
    }

    fn append_to_block(&mut self, index: usize, kind: BlockKind, delta: String) {
        if delta.is_empty() {
            return;
        }
        let Some(message) = &mut self.message else {
            return;
        };
        let id = block_id(message.timestamp, index);
        if message.blocks.insert(index, kind).is_none() {
            self.emit(None, kind.started(&id));
        }
        self.emit(None, kind.delta(&id, delta));
    }

    fn finish_message(&mut self, message: wire::Message) {
        match message {
            wire::Message::User(message) => {
                let command_id = self.next_messages.pop_front().flatten();
                if let Some(command_id) = &command_id {
                    self.take_prompt(command_id);
                }
                self.hold("user", message.timestamp, |events| {
                    events.push(EventKind::UserMessage {
                        command_id,
                        content: wire::user_content(message.content),
                    });
                });
            }
            wire::Message::Assistant(message) => self.finish_assistant_message(message),
            wire::Message::ToolResult { usage } => self.usage.add(usage),
            wire::Message::BashExecution
            | wire::Message::BranchSummary
            | wire::Message::CompactionSummary
            | wire::Message::Custom
            | wire::Message::System => {}
        }
    }

    fn finish_assistant_message(&mut self, message: wire::AssistantMessage) {
        self.ensure_turn();
        self.usage.add(message.usage);
        self.usage.model = Some(format!("{}/{}", message.provider, message.model));
        self.turn = Some(match message.stop_reason {
            Some(StopReason::Aborted) => LastStop::Aborted,
            Some(StopReason::Error) => LastStop::Error(
                message
                    .error_message
                    .unwrap_or_else(|| "the model failed".to_owned()),
            ),
            Some(StopReason::Other) | None => LastStop::Normal,
        });
        self.calls_anchor = None;
        let mut blocks = self
            .message
            .take()
            .map(|message| message.blocks)
            .unwrap_or_default();
        // A block that wasn't streamed is reported whole.
        for (index, block) in message.content.iter().enumerate() {
            let (kind, text) = match block["type"].as_str() {
                Some("text") => (BlockKind::Text, &block["text"]),
                Some("thinking") => (BlockKind::Thinking, &block["thinking"]),
                Some("toolCall") => continue,
                _ => {
                    let kind = block["type"].as_str().unwrap_or_default();
                    let wire_type = Some(format!("message_end/assistant/{kind}"));
                    self.emit_unrecognized(wire_type, block.clone());
                    continue;
                }
            };
            let text = text.as_str().unwrap_or_default();
            if !text.is_empty() && !blocks.contains_key(&index) {
                let id = block_id(message.timestamp, index);
                self.emit(None, kind.started(&id));
                self.emit(None, kind.delta(&id, text.to_owned()));
                blocks.insert(index, kind);
            }
        }
        self.hold("assistant", message.timestamp, |events| {
            for (index, kind) in blocks {
                events.push(kind.finished(&block_id(message.timestamp, index)));
            }
        });
    }

    /// Finishes the blocks of a message that pi never ended.
    fn close_message(&mut self) {
        let Some(message) = self.message.take() else {
            return;
        };
        for (index, kind) in message.blocks {
            self.emit(None, kind.finished(&block_id(message.timestamp, index)));
        }
    }

    /// Holds a message's events until the extension names its entry.
    fn hold(&mut self, role: &str, timestamp: i64, fill: impl FnOnce(&mut Vec<EventKind>)) {
        let mut events = Vec::new();
        fill(&mut events);
        self.held = Some(HeldMessage {
            role: role.to_owned(),
            timestamp,
            events,
        });
    }

    /// Lets the held events go, without an anchor if the extension didn't name one in time.
    fn release_held(&mut self, anchor: Option<&Anchor>) {
        for event in self.held.take().into_iter().flat_map(|held| held.events) {
            self.emit(anchor.cloned(), event);
        }
    }

    fn start_call(&mut self, call_id: String, tool_name: String, input: Value) {
        self.ensure_turn();
        let started = tools::started(&call_id, tool_name.clone(), input);
        let call = OpenCall {
            tool_name,
            output: String::new(),
        };
        self.open_calls.insert(call_id, call);
        self.emit(self.calls_anchor.clone(), started);
    }

    /// Reports what a tool's output so far adds, and returns whether it goes on from before.
    fn stream_output(&mut self, call_id: &str, output: &str) -> bool {
        let Some(call) = self.open_calls.get_mut(call_id) else {
            return false;
        };
        let Some(delta) = tools::added(&call.tool_name, &call.output, output) else {
            return false;
        };
        let delta = delta.to_owned();
        output.clone_into(&mut call.output);
        self.emit_output(call_id, delta);
        true
    }

    fn emit_output(&mut self, call_id: &str, delta: String) {
        if !delta.is_empty() {
            let call_id = ToolCallId::new(call_id);
            self.emit(None, EventKind::ToolOutputDelta { call_id, delta });
        }
    }

    fn finish_call(&mut self, call_id: &str, result: Value, is_error: bool) {
        let output = tools::output_text(&result);
        if !self.stream_output(call_id, &output) && self.open_calls.contains_key(call_id) {
            // What was streamed was only about its progress.
            self.emit_output(call_id, format!("\n{output}"));
        }
        self.open_calls.remove(call_id);
        let status = if is_error {
            ToolCallStatus::Failed
        } else {
            ToolCallStatus::Completed
        };
        let finished = EventKind::ToolCallFinished {
            call_id: ToolCallId::new(call_id),
            status,
            result: Some(result),
        };
        self.emit(None, finished);
    }

    /// Fails the calls that will never get a result.
    fn fail_open_calls(&mut self, anchor: Option<&Anchor>) {
        for call_id in std::mem::take(&mut self.open_calls).into_keys() {
            let failed = EventKind::ToolCallFinished {
                call_id: ToolCallId::new(call_id),
                status: ToolCallStatus::Failed,
                result: None,
            };
            self.emit(anchor.cloned(), failed);
        }
    }

    /// Whether pi can be sent a command now rather than once it is done with something else.
    fn is_ready_for(&self, body: &CommandBody) -> bool {
        let needs_idle = matches!(
            body,
            CommandBody::Compact { .. } | CommandBody::FreshSession | CommandBody::RewindTo { .. }
        );
        // pi would end the Turn for the first two, and refuse the third.
        let is_idle = self.turn.is_none() && self.prompts.is_empty();
        self.exclusive.is_none() && (is_idle || !needs_idle)
    }

    fn send_deferred(&mut self) {
        while let Some(command) = self.deferred.front()
            && self.is_ready_for(&command.body)
        {
            let Some(command) = self.deferred.pop_front() else {
                break;
            };
            self.send(command);
        }
    }

    fn send(&mut self, Command { id, body }: Command) {
        match body {
            CommandBody::Prompt { content } => self.send_prompt(id, content, false),
            CommandBody::Steer { content } => self.send_prompt(id, content, true),
            CommandBody::Compact { instructions } => {
                let mut record = json!({"id": id, "type": "compact"});
                if let Some(instructions) = instructions {
                    record["customInstructions"] = Value::String(instructions);
                }
                self.exclusive = Some(Exclusive::Compact);
                self.request(id, Request::Compact, &record);
            }
            CommandBody::FreshSession => {
                let record = json!({"id": id, "type": "new_session"});
                self.exclusive = Some(Exclusive::FreshSession);
                self.request(id, Request::FreshSession, &record);
            }
            CommandBody::Rename { title } => {
                let record = json!({"id": id, "type": "set_session_name", "name": title});
                self.request(id, Request::Rename, &record);
            }
            CommandBody::RewindTo { anchor } => {
                let record = wire::rewind(id.as_str(), &anchor.value);
                self.exclusive = Some(Exclusive::Rewind { error: None });
                self.request(id, Request::Rewind, &record);
            }
            // `handle_command` defers nothing else.
            _ => {}
        }
    }

    fn send_prompt(&mut self, id: CommandId, content: Vec<ContentBlock>, steer: bool) {
        let is_refused = |block: &ContentBlock| {
            matches!(
                block,
                ContentBlock::Attachment {
                    attachment: Attachment::Native { block, .. }
                } if !wire::is_image(block)
            )
        };
        if content.iter().any(is_refused) {
            let text = "pi takes only images, so it didn't get the other attachments.";
            self.notice(NoticeLevel::Warning, text);
        }
        let record = wire::prompt(id.as_str(), &content, steer);
        self.prompts.push(Prompt {
            command_id: id.clone(),
            content,
            steer,
            answered: false,
        });
        self.write(id, &record);
    }

    /// Whether a prompt that pi hasn't started on may still start a Turn.
    fn is_turn_due(&self) -> bool {
        let starts_turn = |command: &Command| {
            matches!(
                command.body,
                CommandBody::Prompt { .. } | CommandBody::Steer { .. }
            )
        };
        self.turn.is_none()
            && (self.prompts.iter().any(|prompt| !prompt.answered)
                || self.deferred.iter().any(starts_turn))
    }

    /// Aborts whatever pi is doing. A Turn that is still to come is aborted again once pi has
    /// started it, because pi forgets an abort that comes before.
    fn interrupt(&mut self, id: CommandId) {
        self.interrupting = self.turn.is_some() || !self.next_messages.is_empty();
        self.interrupt_due = self.is_turn_due();
        // pi can't stop while a tool waits for an answer, so they are closed with it.
        let mut bytes = Vec::new();
        for open in std::mem::take(&mut self.dialogs) {
            bytes.extend(jsonl::line(&wire::cancel_dialog(&open.id)));
            self.withdraw(&open.id);
        }
        bytes.extend(jsonl::line(&json!({"id": id, "type": "abort"})));
        self.requests.insert(id.to_string(), Request::Abort);
        self.outputs
            .push_back(AdapterOutput::write_for_command(id, bytes));
    }
}

impl Adapter for PiAdapter {
    const ID: &'static str = "pi";
    const STATE_VERSION: u32 = 1;

    fn static_capabilities(&self) -> Capabilities {
        Capabilities::from_iter([
            Capability::Streaming,
            Capability::Reasoning,
            Capability::Interrupt,
            Capability::Resume,
            Capability::PathAttachments,
            Capability::NativeAttachments,
            Capability::Steer,
            Capability::Questions,
            Capability::FullAccess,
            Capability::Compact,
            Capability::Rename,
            Capability::FreshSession,
            Capability::Rewind,
            Capability::Fork,
        ])
    }

    fn tested_versions(&self) -> TestedVersionRange {
        const TESTED: HarnessVersion = HarnessVersion::new(1, 10, 0);
        TestedVersionRange::Range {
            min: TESTED,
            max: Some(TESTED),
        }
    }

    /// Launches `pi --mode rpc`.
    ///
    /// The request must be for the session this adapter was created for, and name Steady's state
    /// directory. A profile home directory becomes `PI_CODING_AGENT_DIR`.
    fn headless_launch_spec(
        &self,
        request: &HeadlessLaunchRequest,
    ) -> Result<LaunchSpec, LaunchError> {
        request.check_access_level(&self.static_capabilities())?;
        launch::headless(&self.launched, request)
    }

    fn one_shot_launch_spec(
        &self,
        request: &OneShotLaunchRequest,
    ) -> Result<LaunchSpec, LaunchError> {
        launch::one_shot(request)
    }

    fn parse_one_shot(&self, stdout: &[u8]) -> Result<String, OutputError> {
        launch::parse_one_shot(stdout)
    }

    fn probe_launch_spec(&self, request: &ProbeLaunchRequest) -> Result<LaunchSpec, LaunchError> {
        launch::probe(request)
    }

    fn open_requests(&self) -> Vec<Event> {
        self.dialogs
            .iter()
            .map(|open| Event::new(open.dialog.question(&open.id)))
            .collect()
    }

    /// Feeds stdout, the wire. pi's stderr holds only diagnostics and is ignored.
    fn feed_output(&mut self, stream: OutputStream, bytes: &[u8]) {
        if stream == OutputStream::Stdout {
            for line in self.lines.push(bytes) {
                self.handle_line(&line);
            }
        }
    }

    fn handle_command(&mut self, command: Command) {
        match command.body {
            CommandBody::Interrupt => self.interrupt(command.id),
            CommandBody::AnswerQuestion {
                request_id,
                answers,
            } => self.answer_dialog(command.id, &request_id, Some(&answers)),
            CommandBody::DismissQuestion { request_id } => {
                self.answer_dialog(command.id, &request_id, None);
            }
            // It is for the running Turn, so it can't wait behind what waits for its end.
            CommandBody::Steer { .. } if self.turn.is_some() && self.exclusive.is_none() => {
                self.send(command);
            }
            CommandBody::Prompt { .. }
            | CommandBody::Steer { .. }
            | CommandBody::Compact { .. }
            | CommandBody::Rename { .. }
            | CommandBody::FreshSession
            | CommandBody::RewindTo { .. } => {
                self.deferred.push_back(command);
                self.send_deferred();
            }
            CommandBody::AnswerApproval { .. }
            | CommandBody::SetAccessLevel { .. }
            | CommandBody::SetPlanMode { .. }
            | CommandBody::SetModel { .. }
            | CommandBody::SetEffort { .. }
            | CommandBody::StopSubagent { .. }
            | CommandBody::BackgroundSubagent { .. }
            | CommandBody::SteerSubagent { .. } => {
                self.notice(NoticeLevel::Warning, "Stead can't do that with pi.");
            }
        }
    }

    /// Withdraws the dialogs that pi has stopped waiting for.
    fn tick(&mut self, now: ClockTick) {
        for open in &mut self.dialogs {
            if let Some(timeout) = open.dialog.timeout()
                && open.expires_at.is_none()
            {
                let timeout = Duration::from_millis(timeout);
                open.expires_at = now.checked_add(timeout);
            }
        }
        let has_expired =
            |open: &mut OpenDialog| open.expires_at.is_some_and(|expires_at| expires_at <= now);
        let expired: Vec<OpenDialog> = self.dialogs.extract_if(.., has_expired).collect();
        for open in expired {
            self.withdraw(&open.id);
        }
    }

    fn next_tick(&self) -> Option<ClockTick> {
        // One whose timeout isn't counting yet needs the time at once.
        const AT_ONCE: ClockTick = ClockTick::from_unix_millis(0);
        self.dialogs
            .iter()
            .filter(|open| open.dialog.timeout().is_some())
            .map(|open| open.expires_at.unwrap_or(AT_ONCE))
            .min()
    }

    /// Settles everything still open once stdout ends: the process is gone, so nothing else
    /// will.
    fn finish_output(&mut self, stream: OutputStream) {
        if stream != OutputStream::Stdout {
            return;
        }
        let unfinished = self.lines.take();
        self.handle_line(&unfinished);
        self.release_held(None);
        self.close_message();
        for open in std::mem::take(&mut self.dialogs) {
            self.withdraw(&open.id);
        }
        self.end_turn(TurnOutcome::Failed {
            error: "pi's output ended before the Turn finished".to_owned(),
        });
    }

    fn poll_output(&mut self) -> Option<AdapterOutput> {
        self.outputs.pop_front()
    }

    fn save_state(&self) -> Result<StateBlob, StateError> {
        StateBlob::encode(Self::ID, Self::STATE_VERSION, self)
    }

    fn restore_state(blob: &StateBlob) -> Result<Self, StateError> {
        blob.decode(Self::ID, Self::STATE_VERSION)
    }
}
