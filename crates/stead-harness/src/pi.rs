//! The native pi adapter (ADR 0005): `pi --mode rpc`, with the Stead pi extension loaded.
//!
//! pi has no approvals and no plan mode, so it always runs at full access. Project-level pi
//! configuration trust is passed at launch via `--approve` or `--no-approve` when
//! [`HeadlessLaunchRequest::project_trust`] is set. [`PiReader`] reads pi's sessions.
//!
//! # The Stead pi extension
//!
//! It is `pi-extension/stead.ts` in this crate, and every launch loads it. It reports pi's
//! version, the session pi is in and the id of each message's session entry, none of which pi's
//! own wire has, and it carries out a Rewind. pi refuses to start when it can't load it.
//!
//! It also handles Anthropic fast mode at launch (`--stead-fast`), reporting model support and
//! each reply's real speed from Anthropic's `usage.speed`, doubling fast reply costs in
//! [`EventKind::TurnUsage`], and leaving pi's session file untouched.
//!
//! It also gives the agent `ask_user_question`, because pi has no tool to ask the user with. One
//! call asks all its questions in one `input` dialog, as JSON, so that it is one request here. In
//! RPC mode it takes the place of another extension's tool of that name. pi's own TUI doesn't get
//! it, so there an installed extension's tool works as usual.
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
//!
//! # Taking messages back
//!
//! pi gives the messages it hasn't taken back only all together, with `clear_queue`. To withdraw
//! one, the adapter has them all given back and sends the others again. An interrupt has them
//! given back too: pi would otherwise add the next one to the session and stop without answering
//! it. That goes for one queued behind a prompt that pi still prepares, such as by compacting the
//! context: pi carries the abort out only once the run starts, and takes the message before.
//!
//! Three things keep a message from being lost or read twice:
//!
//! - pi works on everything it is sent at once, so `clear_queue` overtakes a message that pi
//!   hasn't acknowledged. It waits until pi has acknowledged them all, but not for long: pi
//!   acknowledges an extension's command only once its handler returns, which can be after the
//!   Turn.
//! - What pi gives back is sent again, and anything newer sent, only after pi's answer.
//! - pi takes messages when a run starts and between two steps, all of them at once if it is set
//!   to, and announces them one by one before the model answers. A compaction, an extension or an
//!   image can hold that up. In between, `clear_queue` gives back messages that the agent reads all
//!   the same. A withdrawal waits until the model answers. Messages that pi gave back in between
//!   after all are sent again only then, without the ones that pi has announced.
//!
//! # Refused messages
//!
//! pi refuses a prompt while it compacts the context because somebody asked for that, such as an
//! extension, and while it summarizes a branch. The adapter holds messages back during such a
//! compaction, but one can cross with its start. Steady then gets it back, with
//! [`EventKind::MessageRefused`], and gives it to the adapter again. The wire shows nothing of a
//! branch summary, so after a refusal for one, messages wait a moment before pi is tried again.

mod dialog;
mod launch;
mod reader;
mod tools;
mod wire;

use std::collections::{BTreeMap, VecDeque};
use std::time::Duration;

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::adapter::{
    Adapter, AdapterOutput, ClockTick, LaunchSettings, OutputStream, StateBlob, StateError,
    WriteBytes,
};
use crate::blocks::BlockKind;
use crate::capabilities::{Capabilities, Capability, HarnessVersion, TestedVersionRange};
use crate::command::{Attachment, Command, CommandBody, CommandId, ContentBlock};
use crate::event::{
    Anchor, Cost, Event, EventKind, NativeSessionId, NoticeLevel, SwitchCause, ToolCallId,
    ToolCallStatus, TurnCause, TurnOutcome, WithdrawalOutcome,
};
use crate::jsonl::{self, LineBuffer};
use crate::launch::{
    HeadlessLaunchRequest, HeadlessSession, LaunchError, LaunchSpec, OneShotLaunchRequest,
    OutputError, ProbeKind, ProbeLaunchRequest, ProbeReport, SignInLaunchRequest,
};
use crate::model_option::{
    DeclaredModelOptions, ModelOption, ModelOptionValue, ReportedModelOption, SPEED_CATEGORY,
};
use crate::request::{QuestionAnswer, RequestId};
use crate::retry::Retry;
use crate::tool_output::take_images;
use crate::version_notice::SessionVersionNotice;

pub use reader::{PiEntries, PiReader};

use dialog::Ask;
use wire::{Speed, StopReason, WireEvent};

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
    /// Whether the Turn that pi runs, or is known to prepare, is being interrupted.
    interrupting: bool,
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
    // The fields below came later. A process can outlive the Steady that started it, so a state
    // saved without them still has to load.
    /// Withdrawals without an outcome.
    #[serde(default)]
    withdrawals: Vec<Withdrawal>,
    /// Messages pi gave back, which are to be sent again in this order.
    #[serde(default)]
    returned: Vec<Prompt>,
    /// Whether pi may have taken messages that it still counts as queued: from the start of a run,
    /// or the end of a step, until the model answers.
    #[serde(default)]
    is_taking: bool,
    /// Messages that an interrupt came after, but that pi has yet to say what it does with. A Turn
    /// that one of them starts is to be interrupted too.
    #[serde(default)]
    interrupted: Vec<CommandId>,
    /// An interrupt that waits until pi has acknowledged the messages it may have to give back, or
    /// takes too long to.
    #[serde(default)]
    due_abort: Option<Abort>,
    /// When to stop waiting for pi to acknowledge what it was sent. It is set by the first tick
    /// after something started to wait.
    #[serde(default)]
    answer_deadline: Option<ClockTick>,
    /// Whether pi has started a Turn of its own in the current session, so its session file exists
    /// to resume. A Turn made up for an untaken message leaves this `false`.
    #[serde(default)]
    session_saved: bool,
    /// Why pi refuses messages at the moment, if it does.
    #[serde(default)]
    refusal: Option<Refusal>,
    /// Whether [`AdapterOutput::RequestExit`] has already been emitted for this process.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    exit_requested: bool,
    /// Whether the current model supports fast mode, as the extension last reported.
    #[serde(default)]
    fast_available: bool,
    /// Whether the extension was launched with `--stead-fast`, as it last reported.
    #[serde(default)]
    fast_enabled: bool,
    /// Whether a `fast_mode` report arrived before `get_state` answered.
    #[serde(default)]
    fast_report_pending: bool,
    /// Whether this process has emitted its first `ModelOptionsChanged`.
    #[serde(default)]
    fast_options_emitted: bool,
    /// Why `fast` is held back at standard speed while a reply ran at standard speed.
    #[serde(default)]
    fast_held_back: Option<String>,
    /// The real speed Anthropic reported for the assistant message that is ending.
    #[serde(default)]
    pending_reply_speed: Option<Speed>,
    /// Whether the session's model takes images, once pi has said so.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    takes_images: bool,
    /// Name of Stead's injected MCP server, so problem notifications from pi's MCP extension
    /// surface as [`EventKind::McpServerRejected`].
    #[serde(default)]
    mcp_server_name: Option<String>,
    /// Whether `EventKind::McpServerRejected` has already been emitted for this process.
    #[serde(default)]
    mcp_rejected_reported: bool,
}

const FAST_NAME: &str = "Fast mode";
const FAST_DESCRIPTION: &str = "Faster replies that cost more per token. Turning it on during a \
                                Thread also pays again for the conversation so far. Compaction \
                                runs at standard speed.";
const FAST_HELD_BACK: &str = "the reply ran at standard speed";
const FAST_ERROR_NOTE: &str = "Fast mode was on. Turn it off to continue at standard speed.";
/// pi prices fast replies at the standard rate, which is half of Anthropic's fast-mode rate.
const FAST_COST_FACTOR: u64 = 2;

fn fast_option() -> ModelOption {
    ModelOption {
        id: wire::FAST_ID.to_owned(),
        name: FAST_NAME.to_owned(),
        description: FAST_DESCRIPTION.to_owned(),
        category: Some(SPEED_CATEGORY.to_owned()),
        choices: Vec::new(),
    }
}

/// Something pi does that makes it refuse messages.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Refusal {
    /// A compaction that somebody asked for, whose end pi announces.
    Compacting,
    /// Something that the wire doesn't show, so pi is tried again.
    Unseen {
        /// When. It is set by the first tick after pi refused.
        retry_at: Option<ClockTick>,
    },
}

/// How long to wait before a message that pi refused is sent again, if pi doesn't announce when it
/// takes messages again.
const REFUSAL_PATIENCE: Duration = Duration::from_secs(1);

/// How long an interrupt or a withdrawal waits for pi to acknowledge what it was sent. pi takes
/// milliseconds, unless an extension holds it up.
const ANSWER_PATIENCE: Duration = Duration::from_secs(1);

#[derive(Debug, Clone, Serialize, Deserialize)]
struct Abort {
    /// The interrupt it is for, or `None` when the adapter repeats one for a Turn that had yet to
    /// start.
    command_id: Option<CommandId>,
}

/// A command to take a message back.
#[derive(Debug, Clone, Serialize, Deserialize)]
struct Withdrawal {
    command_id: CommandId,
    /// The command that sent the message.
    steer: CommandId,
    /// Whether pi was asked to clear its queues for it.
    asked: bool,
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
    /// Whether pi hasn't for so long that nothing waits for it any more.
    #[serde(default)]
    is_overdue: bool,
    /// Whether it is an extension's message that pi gave back, so `command_id` is the adapter's
    /// own.
    #[serde(default)]
    from_extension: bool,
    /// The text it had in pi's queue, once pi gave it back.
    #[serde(default)]
    queued_as: String,
}

impl Prompt {
    /// Steady's command that sent it, if one did.
    fn sender(&self) -> Option<CommandId> {
        (!self.from_extension).then(|| self.command_id.clone())
    }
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

/// The aggregate speed reported across a Turn's replies.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum TurnSpeed {
    Standard,
    Fast,
    Mixed,
}

impl TurnSpeed {
    fn from_reply(speed: Speed) -> Self {
        match speed {
            Speed::Standard => Self::Standard,
            Speed::Fast => Self::Fast,
        }
    }

    fn combine(self, speed: Speed) -> Self {
        match (self, speed) {
            (Self::Standard, Speed::Standard) => Self::Standard,
            (Self::Fast, Speed::Fast) => Self::Fast,
            _ => Self::Mixed,
        }
    }

    fn as_str(self) -> &'static str {
        match self {
            Self::Standard => "standard",
            Self::Fast => "fast",
            Self::Mixed => "mixed",
        }
    }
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
    #[serde(default)]
    speed: Option<TurnSpeed>,
}

impl UsageTotal {
    fn add(&mut self, usage: Option<Value>, speed: Option<Speed>) -> bool {
        let Some(usage) = usage.and_then(|usage| wire::Usage::deserialize(usage).ok()) else {
            return false;
        };
        let cost_nanos = Cost::from_amount(usage.cost.total, "USD").map_or(0, |cost| cost.nanos);
        if usage.input == 0
            && usage.output == 0
            && usage.cache_read == 0
            && usage.cache_write == 0
            && cost_nanos == 0
        {
            return false;
        }
        if let Some(speed) = speed {
            self.speed = Some(match self.speed {
                None => TurnSpeed::from_reply(speed),
                Some(prev) => prev.combine(speed),
            });
        }
        self.input_tokens += usage.input;
        self.cache_read_tokens += usage.cache_read;
        self.cache_write_tokens += usage.cache_write;
        self.output_tokens += usage.output;
        let added_cost = if speed == Some(Speed::Fast) {
            cost_nanos.saturating_mul(FAST_COST_FACTOR)
        } else {
            cost_nanos
        };
        self.cost_nanos = self.cost_nanos.saturating_add(added_cost);
        true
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
            speed: self.speed.map(|speed| speed.as_str().to_owned()),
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
    // The name it had when it could only be a dialog, which saved states still have.
    #[serde(rename = "dialog")]
    ask: Ask,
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
            message: None,
            held: None,
            calls_anchor: None,
            last_entry: None,
            open_calls: BTreeMap::new(),
            dialogs: Vec::new(),
            outputs: VecDeque::new(),
            withdrawals: Vec::new(),
            returned: Vec::new(),
            is_taking: false,
            interrupted: Vec::new(),
            due_abort: None,
            answer_deadline: None,
            session_saved: false,
            refusal: None,
            exit_requested: false,
            fast_available: false,
            fast_enabled: false,
            fast_report_pending: false,
            fast_options_emitted: false,
            fast_held_back: None,
            pending_reply_speed: None,
            takes_images: false,
            mcp_server_name: None,
            mcp_rejected_reported: false,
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

    /// Records the name of Stead's injected MCP server so the adapter emits
    /// [`EventKind::McpServerRejected`] when the Stead pi extension or pi's MCP extension reports
    /// that it could not start or register the server.
    #[must_use]
    pub fn with_mcp_server(mut self, server_name: impl Into<String>) -> Self {
        self.mcp_server_name = Some(server_name.into());
        self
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
        let id = self.own_id();
        self.write_own(&record(&id));
        self.requests.insert(id, request);
    }

    fn own_id(&mut self) -> String {
        self.requests_sent += 1;
        format!("stead-{}", self.requests_sent)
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
            WireEvent::AgentStart => {
                self.is_taking = true;
                self.ensure_real_turn();
            }
            WireEvent::AgentSettled { aborted } => self.finish_turn(aborted),
            WireEvent::MessageStart { message } => {
                self.release_held(None);
                if let wire::Message::User(message) = &message {
                    self.recognize_returned(&wire::queued_text(&message.content));
                }
                if let wire::Message::Assistant(message) = message {
                    self.is_taking = false;
                    self.ensure_real_turn();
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
            WireEvent::CompactionStart { reason } => {
                if reason == wire::REQUESTED_COMPACTION {
                    self.refusal = Some(Refusal::Compacting);
                }
            }
            WireEvent::CompactionEnd {
                reason,
                result,
                error_message,
            } => {
                if reason == wire::REQUESTED_COMPACTION {
                    self.refusal = None;
                } else {
                    // One that was asked for belongs to no Turn, and is answered with the same
                    // error.
                    let usage = result.and_then(|mut result| Some(result.get_mut("usage")?.take()));
                    self.usage.add(usage, None);
                    if let Some(error) = error_message {
                        self.notice(NoticeLevel::Warning, error);
                    }
                }
            }
            WireEvent::AutoRetryStart {
                attempt,
                max_attempts,
                delay_ms,
                error_message,
            } => {
                let error = error_message.unwrap_or_else(|| "The model failed".to_owned());
                // The message can be the API's whole answer.
                let reason = if error.to_lowercase().contains("overloaded") {
                    "The model is overloaded"
                } else {
                    error.trim()
                };
                let retry = Retry {
                    delay_ms,
                    attempt,
                    most: max_attempts,
                };
                self.notice(NoticeLevel::Warning, retry.notice(reason));
            }
            WireEvent::ExtensionError {
                extension_path,
                event,
                error,
            } => self.handle_extension_error(&extension_path, event.as_deref(), error),
            WireEvent::ExtensionUiRequest { id } => self.handle_ui_request(id, raw),
            // The entry of a message that ends one of these was named before.
            WireEvent::TurnEnd => {
                self.release_held(None);
                self.is_taking = true;
            }
            WireEvent::AgentEnd => {
                self.release_held(None);
                self.is_taking = false;
            }
            WireEvent::TurnStart
            | WireEvent::AutoRetryEnd
            | WireEvent::BashExecutionUpdate
            | WireEvent::EntryAppended
            | WireEvent::SummarizationRetryAttemptStart
            | WireEvent::SummarizationRetryFinished
            | WireEvent::SummarizationRetryScheduled
            | WireEvent::ThinkingLevelChanged => {}
        }
        self.send_deferred();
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
            self.interrupted
                .retain(|interrupted| interrupted.as_str() != id);
            self.interrupting &= self.may_be_running();
            self.interrupt_starting();
            self.reclaim_queued();
        } else if let Some(request) = self.requests.remove(&id) {
            self.handle_request_response(request, result);
        } else if let Some(after) = self.entry_requests.remove(&id) {
            self.put_out_entries(CommandId::new(id), after, result);
        } else {
            self.emit_unrecognized(wire::wire_type(&raw), raw);
        }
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
                self.next_messages.push_back(Some(command_id.clone()));
                // The others can only be queued into the Turn that starts now.
                if std::mem::take(&mut self.interrupted).contains(&command_id) {
                    self.interrupting = true;
                    self.due_abort.get_or_insert(Abort { command_id: None });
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
        let is_for_now = |error: &String| self.refusal.is_some() || wire::refuses_for_now(error);
        let mut is_interrupted = false;
        if result.as_ref().is_err_and(is_for_now) {
            self.refusal
                .get_or_insert(Refusal::Unseen { retry_at: None });
            let id = &self.prompts[at].command_id;
            // One that is wanted back has to say that it was unread, also after an interrupt.
            is_interrupted = self.interrupted.contains(id) && !self.is_wanted_back(id);
            if !is_interrupted {
                return self.give_back(at);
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
                command_id: prompt.sender(),
                content: prompt.content,
            },
        );
        match result {
            Ok(_) if in_turn => {}
            Ok(_) => self.end_turn(TurnOutcome::Completed),
            Err(error) if in_turn => {
                self.notice(NoticeLevel::Error, format!("pi refused a message: {error}"));
            }
            Err(_) if is_interrupted => self.end_turn(TurnOutcome::Interrupted),
            Err(error) => self.end_turn(TurnOutcome::Failed { error }),
        }
    }

    /// Gives the prompt at this index, which pi has nothing of, back to Steady to send again.
    fn give_back(&mut self, at: usize) {
        let prompt = self.prompts.remove(at);
        if prompt.from_extension {
            return self.returned.push(prompt);
        }
        if self.is_wanted_back(&prompt.command_id) {
            return self.finish_withdrawal(prompt.command_id, WithdrawalOutcome::Withdrawn);
        }
        let content = prompt.content;
        let body = if prompt.steer {
            CommandBody::Steer { content }
        } else {
            CommandBody::Prompt { content }
        };
        let command = Command::new(prompt.command_id, body);
        self.emit(None, EventKind::MessageRefused { command });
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
                if let Ok(queues) = &result {
                    self.take_back(queues);
                }
                // Only the messages that were on their way back made it look busy.
                self.interrupting &= self.may_be_running();
            }
            Request::Rewind => match self.exclusive.take() {
                Some(Exclusive::Rewind { error: failed }) => {
                    error = error.or(failed);
                    if error.is_some() {
                        // Hold any deferred commands so Steady replaces the un-rewound process
                        // with a Handoff instead of delivering prompts to the un-rewound session.
                        self.exclusive = Some(Exclusive::Rewind { error: None });
                    }
                }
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
        self.exit_requested = true;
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
        self.takes_images = capabilities.supports(Capability::NativeAttachments);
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
        if std::mem::take(&mut self.fast_report_pending) {
            self.emit_fast_mode();
        }
    }

    fn emit_fast_mode(&mut self) {
        self.fast_options_emitted = true;
        let options = if self.fast_available {
            vec![ReportedModelOption {
                option: fast_option(),
                value: ModelOptionValue::Switch(self.fast_enabled && self.fast_held_back.is_none()),
                held_back: self
                    .fast_enabled
                    .then(|| self.fast_held_back.clone())
                    .flatten(),
            }]
        } else {
            Vec::new()
        };
        self.emit(None, EventKind::ModelOptionsChanged { options });
    }

    fn set_fast_held_back(&mut self, reason: Option<String>) {
        if self.fast_held_back != reason {
            self.fast_held_back = reason;
            if self.session_started && self.fast_available {
                self.emit_fast_mode();
            }
        }
    }

    fn handle_report(&mut self, report: wire::Report) {
        match report {
            wire::Report::Session { id, version } => {
                self.harness_version = Some(version);
                self.pending_reply_speed = None;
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
                self.session_saved = self.turn.is_some();
                self.emit(None, EventKind::SessionSwitched { from, to, cause });
            }
            wire::Report::FastMode { available, enabled } => {
                let changed =
                    available != self.fast_available || (available && enabled != self.fast_enabled);
                self.fast_available = available;
                self.fast_enabled = enabled;
                if !available || !enabled {
                    self.fast_held_back = None;
                }
                if self.session_started {
                    if !self.fast_options_emitted || changed {
                        self.emit_fast_mode();
                    }
                } else {
                    self.fast_report_pending = true;
                }
            }
            wire::Report::Speed { speed } => {
                self.pending_reply_speed = Some(speed);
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
            wire::Report::McpRejected { server, reason } => {
                if !self.mcp_rejected_reported {
                    self.mcp_rejected_reported = true;
                    self.emit(None, EventKind::McpServerRejected { server, reason });
                }
            }
        }
    }

    fn handle_extension_error(
        &mut self,
        extension_path: &str,
        event: Option<&str>,
        message: String,
    ) {
        if wire::is_rewind_error(extension_path)
            && let Some(Exclusive::Rewind { error } | Exclusive::CutFork { error }) =
                &mut self.exclusive
        {
            *error = Some(message);
            return;
        }
        if event == Some("register_mcp_server")
            && let Some(server) = self.mcp_server_name.clone()
            && (message.contains(&format!("\"{server}\""))
                || extension_path == "pi/stead.ts"
                || extension_path.ends_with("/pi/stead.ts"))
        {
            if !self.mcp_rejected_reported {
                self.mcp_rejected_reported = true;
                self.emit(
                    None,
                    EventKind::McpServerRejected {
                        server,
                        reason: message,
                    },
                );
            }
            return;
        }
        let text = format!("A pi extension failed ({extension_path}): {message}");
        self.notice(NoticeLevel::Warning, text);
    }

    /// Recognizes pi's built-in MCP extension problem notifications:
    /// - `"MCP failed to load: <error>"` when pi's MCP runtime fails to load, and
    /// - `"MCP servers need attention:\n  <server>: ...\nRun /mcp to fix."` when it reports a
    ///   connection/auth failure for Stead's injected MCP server. Non-fatal codemode demotion
    ///   lines are left as ordinary warnings.
    fn extract_mcp_problem(&self, message: &str) -> Option<McpProblem> {
        let server = self.mcp_server_name.as_deref()?;
        if let Some(detail) = message.strip_prefix("MCP failed to load:") {
            let detail = detail.trim();
            let reason = if detail.is_empty() {
                "pi MCP runtime failed to load".to_owned()
            } else {
                format!("pi MCP runtime failed to load: {detail}")
            };
            return Some(McpProblem {
                server: server.to_owned(),
                reason,
                only_ours: true,
            });
        }
        let rest = message.strip_prefix("MCP servers need attention:\n")?;
        let prefix = format!("  {server}: ");
        let mut matched_reason = None;
        let mut other_lines = false;
        for line in rest.lines() {
            let trimmed = line.trim();
            if trimmed.is_empty() || trimmed == "Run /mcp to fix." {
                continue;
            }
            if let Some(detail) = line.strip_prefix(&prefix) {
                if detail.contains("only reachable from codemode") {
                    other_lines = true;
                } else {
                    matched_reason = Some(format!(
                        "pi could not start MCP server \"{server}\": {}",
                        detail.trim()
                    ));
                }
            } else {
                other_lines = true;
            }
        }
        matched_reason.map(|reason| McpProblem {
            server: server.to_owned(),
            reason,
            only_ours: !other_lines,
        })
    }

    fn handle_ui_request(&mut self, id: String, raw: Value) {
        if let Some(ask) = Ask::read(&raw) {
            return self.open_dialog(id, ask);
        }
        match wire::UiRequest::deserialize(&raw) {
            Ok(wire::UiRequest::Notify {
                message,
                notify_type,
            }) => {
                if let Some(problem) = self.extract_mcp_problem(&message) {
                    if !self.mcp_rejected_reported {
                        self.mcp_rejected_reported = true;
                        self.emit(
                            None,
                            EventKind::McpServerRejected {
                                server: problem.server,
                                reason: problem.reason,
                            },
                        );
                    }
                    if problem.only_ours {
                        return;
                    }
                }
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

    fn open_dialog(&mut self, id: String, ask: Ask) {
        // An aborted tool may go on to its next question, and pi can't stop before it is answered.
        // pi doesn't say which prompt a dialog is for, so once a newer message waits for pi, the
        // user gets to see it.
        if self.interrupting || !self.interrupted.is_empty() && !self.awaits_newer_message() {
            return self.write_own(&wire::cancel_dialog(&id));
        }
        self.emit(None, ask.event(&id));
        self.dialogs.push(OpenDialog {
            id,
            ask,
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
                .map(|()| open.ask.answer(&open.id, answers)),
            None => Ok(Some(open.ask.dismiss(&open.id))),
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

    fn withdraw_dialog(&mut self, id: &str) {
        let request_id = RequestId::new(id);
        self.emit(None, EventKind::RequestWithdrawn { request_id });
    }

    /// Starts a Turn that pi itself began, so pi has something in its session file to resume.
    fn ensure_real_turn(&mut self) {
        self.session_saved = true;
        self.ensure_turn();
    }

    /// Starts a Turn unless one is running.
    fn ensure_turn(&mut self) {
        if self.turn.is_none() {
            self.turn = Some(LastStop::NoAnswer);
            self.emit(
                None,
                EventKind::TurnStarted {
                    cause: TurnCause::Message,
                },
            );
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
                command_id: prompt.sender(),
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
        // Not in `end_turn`, which also ends the Turn of a message that never got to the model. pi
        // can have started on another one by then.
        self.interrupting = false;
        self.interrupted.clear();
        self.is_taking = false;
        self.due_abort = None;
        self.reclaim_queued();
    }

    /// Takes back the messages that pi left in its queues when it stopped. It would only take them
    /// with the next prompt.
    fn reclaim_queued(&mut self) {
        let is_starting = !self.next_messages.is_empty() || !self.has_answered_all();
        if self.turn.is_some() || is_starting || self.exclusive.is_some() {
            return;
        }
        if self.steering.has_prompts() || self.follow_up.has_prompts() {
            self.exclusive = Some(Exclusive::ClearQueues);
            self.request_own(Request::ClearQueues, wire::clear_queue);
        }
    }

    fn end_turn(&mut self, outcome: TurnOutcome) {
        self.pending_reply_speed = None;
        let anchor = self.last_entry.take();
        self.fail_open_calls(anchor.as_ref());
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

    /// Keeps the messages in pi's answer to `clear_queue`, which are the last ones that left its
    /// queues.
    fn take_back(&mut self, queues: &Value) {
        let texts_in = |queue: &str| queues[queue].as_array().cloned().unwrap_or_default();
        let steering = texts_in("steering").into_iter().map(|text| (text, true));
        let follow_up = texts_in("followUp").into_iter().map(|text| (text, false));
        let texts: Vec<(Value, bool)> = steering.chain(follow_up).collect();
        let at = self.next_messages.len().saturating_sub(texts.len());
        for (command_id, (text, steer)) in self.next_messages.split_off(at).into_iter().zip(texts) {
            let text = text.as_str().unwrap_or_default();
            let prompt = match command_id {
                Some(command_id) => self.take_prompt(&command_id),
                None => Some(Prompt {
                    command_id: CommandId::new(self.own_id()),
                    content: vec![ContentBlock::text(text)],
                    steer,
                    answered: true,
                    is_overdue: false,
                    from_extension: true,
                    queued_as: String::new(),
                }),
            };
            self.returned.extend(prompt.map(|prompt| Prompt {
                queued_as: text.to_owned(),
                ..prompt
            }));
        }
    }

    /// Notes that pi starts a user message with this text. If none has left a queue, it can be one
    /// that pi had already taken when it gave it back.
    fn recognize_returned(&mut self, text: &str) {
        // pi adds what it did to the images in a message.
        let is_it = |prompt: &Prompt| {
            text.strip_prefix(&prompt.queued_as)
                .is_some_and(|rest| rest.is_empty() || rest.starts_with("\n\n"))
        };
        if self.next_messages.is_empty()
            && let Some(at) = self.returned.iter().position(is_it)
        {
            let prompt = self.returned.remove(at);
            self.next_messages
                .push_back(Some(prompt.command_id.clone()));
            self.prompts.push(prompt);
        }
    }

    /// Sends the messages that pi gave back again.
    fn resend_returned(&mut self) {
        // An extension's message alone starts no Turn. In pi too, it waits for the next prompt.
        let is_running = self.turn.is_some() || !self.prompts.is_empty();
        let starts_turn = self.returned.iter().any(|prompt| !prompt.from_extension);
        if !self.takes_messages() || !(is_running || starts_turn) {
            return;
        }
        for mut prompt in std::mem::take(&mut self.returned) {
            let id = prompt.command_id.as_str();
            // The command's own write is done, and a holder writes each only once.
            self.write_own(&wire::prompt(id, &prompt.content, prompt.steer));
            prompt.answered = false;
            prompt.is_overdue = false;
            self.prompts.push(prompt);
        }
    }

    /// Reports the withdrawals whose outcome is known without asking pi.
    fn settle_withdrawals(&mut self) {
        let steers = self.withdrawals.iter().map(|withdrawal| &withdrawal.steer);
        for steer in steers.cloned().collect::<Vec<_>>() {
            if self.take_unsent(&steer) {
                self.finish_withdrawal(steer, WithdrawalOutcome::Withdrawn);
            } else if !self.may_be_unread(&steer) {
                self.finish_withdrawal(steer, WithdrawalOutcome::AlreadyRead);
            }
        }
    }

    fn finish_withdrawal(&mut self, steer: CommandId, outcome: WithdrawalOutcome) {
        let before = self.withdrawals.len();
        self.withdrawals
            .retain(|withdrawal| withdrawal.steer != steer);
        // Two commands can be about the same message.
        if self.withdrawals.len() < before {
            self.emit(None, EventKind::SteerWithdrawalFinished { steer, outcome });
        }
    }

    /// Whether a withdrawal of this message has no outcome yet.
    fn is_wanted_back(&self, steer: &CommandId) -> bool {
        let mut withdrawals = self.withdrawals.iter();
        withdrawals.any(|withdrawal| withdrawal.steer == *steer)
    }

    /// Drops a message that pi doesn't have. Returns whether there was one.
    fn take_unsent(&mut self, steer: &CommandId) -> bool {
        let is_it = |prompt: &Prompt| prompt.command_id == *steer;
        if !self.is_taking
            && let Some(at) = self.returned.iter().position(is_it)
        {
            self.returned.remove(at);
            return true;
        }
        let is_it = |command: &Command| command.id == *steer && is_message(&command.body);
        if let Some(at) = self.deferred.iter().position(is_it) {
            self.deferred.remove(at);
            self.interrupted.retain(|interrupted| interrupted != steer);
            return true;
        }
        false
    }

    /// Whether nothing says yet that pi has taken a message for good.
    fn may_be_unread(&self, steer: &CommandId) -> bool {
        let is_it = |prompt: &Prompt| prompt.command_id == *steer;
        // The queues are also empty right before pi answers `clear_queue`.
        let is_clearing = self.exclusive == Some(Exclusive::ClearQueues);
        self.returned.iter().any(is_it)
            || self.prompts.iter().any(is_it)
                && (is_clearing || !self.next_messages.contains(&Some(steer.clone())))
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
                self.session_saved = true;
                let command_id = self.next_messages.pop_front().flatten();
                let prompt = command_id.and_then(|command_id| self.take_prompt(&command_id));
                let command_id = prompt.and_then(|prompt| prompt.sender());
                self.hold("user", message.timestamp, |events| {
                    events.push(EventKind::UserMessage {
                        command_id,
                        content: wire::user_content(message.content),
                    });
                });
            }
            wire::Message::Assistant(message) => self.finish_assistant_message(message),
            wire::Message::ToolResult { usage } => {
                self.usage.add(usage, None);
            }
            wire::Message::BashExecution
            | wire::Message::BranchSummary
            | wire::Message::CompactionSummary
            | wire::Message::Custom
            | wire::Message::System => {}
        }
    }

    fn finish_assistant_message(&mut self, message: wire::AssistantMessage) {
        self.ensure_real_turn();
        let speed = self.pending_reply_speed.take();
        let completed = !matches!(
            message.stop_reason,
            Some(StopReason::Aborted | StopReason::Error)
        );
        let recorded_usage = self.usage.add(message.usage, speed);
        self.usage.model = Some(format!("{}/{}", message.provider, message.model));
        if completed && recorded_usage && self.fast_enabled && self.fast_available {
            match speed {
                Some(Speed::Standard) => self.set_fast_held_back(Some(FAST_HELD_BACK.to_owned())),
                Some(Speed::Fast) => self.set_fast_held_back(None),
                None => {}
            }
        }
        self.turn = Some(match message.stop_reason {
            Some(StopReason::Aborted) => LastStop::Aborted,
            Some(StopReason::Error) => {
                let mut error = message
                    .error_message
                    .unwrap_or_else(|| "the model failed".to_owned());
                if self.fast_enabled && self.fast_available && message.provider == "anthropic" {
                    error.push('\n');
                    error.push_str(FAST_ERROR_NOTE);
                }
                LastStop::Error(error)
            }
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
        self.ensure_real_turn();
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

    fn finish_call(&mut self, call_id: &str, mut result: Value, is_error: bool) {
        let output = tools::output_text(&result);
        if !self.stream_output(call_id, &output) && self.open_calls.contains_key(call_id) {
            // What was streamed was only about its progress.
            self.emit_output(call_id, format!("\n{output}"));
        }
        self.open_calls.remove(call_id);
        // One that the user didn't answer or stop was ended by pi or another extension.
        let asked_by_it =
            |open: &mut OpenDialog| open.ask.call_id().is_some_and(|id| id.as_str() == call_id);
        let unanswered: Vec<OpenDialog> = self.dialogs.extract_if(.., asked_by_it).collect();
        for open in unanswered {
            self.withdraw_dialog(&open.id);
        }
        let status = if is_error {
            ToolCallStatus::Failed
        } else {
            ToolCallStatus::Completed
        };
        let images = take_images(&mut result);
        let finished = EventKind::ToolCallFinished {
            call_id: ToolCallId::new(call_id),
            status,
            result: Some(result),
            images,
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
                images: Vec::new(),
            };
            self.emit(anchor.cloned(), failed);
        }
    }

    /// Whether pi can be sent a message now. While it is interrupted, it would add one to the
    /// session unanswered. And none may overtake the messages that are to be sent again.
    fn takes_messages(&self) -> bool {
        let mut withdrawals = self.withdrawals.iter();
        self.exclusive.is_none()
            && self.refusal.is_none()
            && !self.interrupting
            && !self.awaits_interrupted_start()
            && withdrawals.all(|w| w.asked || self.is_overdue(&w.steer))
            && !(self.is_taking && !self.returned.is_empty())
    }

    /// Whether pi has said what it does with everything it was sent.
    fn has_answered_all(&self) -> bool {
        self.prompts.iter().all(|prompt| prompt.answered)
    }

    /// Whether a message is still to be acknowledged, other than one that is overdue.
    fn awaits_timely_answers(&self) -> bool {
        let mut prompts = self.prompts.iter();
        prompts.any(|prompt| !prompt.answered && !prompt.is_overdue)
    }

    /// The messages that pi can have queued without having said so.
    fn possibly_queued(&self) -> impl Iterator<Item = &Prompt> {
        // Without a run, pi prepares the first one. It says so only when it starts on it.
        let is_starting = self.turn.is_none() && self.next_messages.is_empty();
        let unanswered = self.prompts.iter().filter(|prompt| !prompt.answered);
        unanswered.skip(usize::from(is_starting))
    }

    /// Whether an interrupt has to wait for acknowledgements.
    fn holds_up_abort(&self) -> bool {
        self.possibly_queued().any(|prompt| !prompt.is_overdue)
    }

    /// Whether pi may be about to start a Turn that is to be interrupted. It would add a message
    /// that comes now to that Turn unanswered.
    fn awaits_interrupted_start(&self) -> bool {
        let mut prompts = self.prompts.iter();
        prompts.any(|p| !p.answered && !p.is_overdue && self.interrupted.contains(&p.command_id))
    }

    /// Whether pi has yet to answer a message that it was sent and the interrupt didn't come
    /// after.
    fn awaits_newer_message(&self) -> bool {
        let mut prompts = self.prompts.iter();
        prompts.any(|p| !p.answered && !self.interrupted.contains(&p.command_id))
    }

    /// Whether pi is running or may be preparing to.
    fn may_be_running(&self) -> bool {
        self.turn.is_some() || !self.next_messages.is_empty() || !self.has_answered_all()
    }

    fn is_overdue(&self, id: &CommandId) -> bool {
        let mut prompts = self.prompts.iter();
        prompts.any(|p| p.command_id == *id && !p.answered && p.is_overdue)
    }

    /// Whether something waits for pi to acknowledge messages.
    fn is_held_up(&self) -> bool {
        let mut withdrawals = self.withdrawals.iter();
        let mut deferred = self.deferred.iter();
        let has_unsent = !self.returned.is_empty() || deferred.any(|c| is_message(&c.body));
        self.due_abort.is_some() && self.holds_up_abort()
            || self.awaits_timely_answers() && withdrawals.any(|w| !w.asked)
            || self.awaits_interrupted_start() && has_unsent && !self.interrupting
    }

    /// Whether pi can be sent a command now rather than once it is done with something else.
    fn is_ready_for(&self, body: &CommandBody) -> bool {
        match body {
            CommandBody::Prompt { .. } | CommandBody::Steer { .. } => self.takes_messages(),
            // pi would end the Turn for the first two, and refuse the third.
            CommandBody::Compact { .. }
            | CommandBody::FreshSession
            | CommandBody::RewindTo { .. } => {
                self.exclusive.is_none() && self.turn.is_none() && self.prompts.is_empty()
            }
            _ => self.exclusive.is_none(),
        }
    }

    /// Sends everything that waited and no longer has to.
    fn send_deferred(&mut self) {
        if !self.holds_up_abort()
            && let Some(abort) = self.due_abort.take()
        {
            self.abort(abort, Vec::new());
        }
        self.settle_withdrawals();
        self.clear_for_withdrawals();
        self.resend_returned();
        // A steer is for the running Turn, so it can't wait behind what waits for its end.
        if self.turn.is_some() && self.takes_messages() {
            let is_steer = |command: &Command| matches!(command.body, CommandBody::Steer { .. });
            let deferred = std::mem::take(&mut self.deferred).into_iter();
            let (steers, others) = deferred.partition(is_steer);
            self.deferred = others;
            for steer in steers {
                self.send(steer);
            }
        }
        while let Some(command) = self.deferred.front()
            && self.is_ready_for(&command.body)
        {
            let Some(command) = self.deferred.pop_front() else {
                break;
            };
            self.send(command);
        }
        if !self.is_held_up() {
            self.answer_deadline = None;
        }
    }

    /// Has pi give back the messages it hasn't taken if one of them is to be withdrawn.
    fn clear_for_withdrawals(&mut self) {
        if self.exclusive.is_some() || self.is_taking || self.awaits_timely_answers() {
            return;
        }
        // It can't give back one that it hasn't acknowledged.
        let answered = self.prompts.iter().filter(|prompt| prompt.answered);
        let answered: Vec<&CommandId> = answered.map(|prompt| &prompt.command_id).collect();
        let mut id = None;
        // One answer is enough for them all.
        for withdrawal in &mut self.withdrawals {
            if !withdrawal.asked && answered.contains(&&withdrawal.steer) {
                withdrawal.asked = true;
                id.get_or_insert_with(|| withdrawal.command_id.clone());
            }
        }
        let Some(id) = id else {
            return;
        };
        self.exclusive = Some(Exclusive::ClearQueues);
        let record = wire::clear_queue(id.as_str());
        self.request(id, Request::ClearQueues, &record);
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
            is_overdue: false,
            from_extension: false,
            queued_as: String::new(),
        });
        self.write(id, &record);
        self.resend_returned();
    }

    /// Whether pi holds messages behind a prompt that it still prepares. It queues them only while
    /// it works on another.
    fn has_queued_before_start(&self) -> bool {
        self.turn.is_none() && self.has_queued() && !self.has_answered_all()
    }

    fn has_queued(&self) -> bool {
        !self.steering.0.is_empty() || !self.follow_up.0.is_empty()
    }

    /// Interrupts the Turn that pi prepares again, if pi has queued a message into it since.
    fn interrupt_starting(&mut self) {
        let mut prompts = self.prompts.iter();
        let is_due = prompts.any(|p| !p.answered && self.interrupted.contains(&p.command_id));
        if is_due && self.has_queued_before_start() {
            self.interrupting = true;
            if self.exclusive.is_none() {
                self.due_abort.get_or_insert(Abort { command_id: None });
            }
        }
    }

    /// Aborts whatever pi is doing, once pi has acknowledged the messages sent into the Turn or
    /// takes too long to. A Turn that is still to come is aborted again once pi has started it,
    /// because pi forgets an abort that comes before it prepares the prompt.
    fn interrupt(&mut self, id: CommandId) {
        self.interrupting =
            self.turn.is_some() || !self.next_messages.is_empty() || self.has_queued_before_start();
        self.interrupted.clear();
        if self.turn.is_none() {
            let unanswered = self.prompts.iter().filter(|prompt| !prompt.answered);
            let deferred = self.deferred.iter().filter(|c| is_message(&c.body));
            let ids = unanswered.map(|prompt| &prompt.command_id);
            self.interrupted = ids.chain(deferred.map(|c| &c.id)).cloned().collect();
        }
        // pi can't stop while a tool waits for an answer, so they are closed with it.
        let mut bytes = Vec::new();
        for open in std::mem::take(&mut self.dialogs) {
            bytes.extend(jsonl::line(&wire::cancel_dialog(&open.id)));
            self.withdraw_dialog(&open.id);
        }
        // The user who asks again doesn't want to wait.
        let is_repeated = self.due_abort.take().is_some();
        let abort = Abort {
            command_id: Some(id),
        };
        if self.holds_up_abort() && !is_repeated {
            self.due_abort = Some(abort);
            if !bytes.is_empty() {
                self.outputs.push_back(AdapterOutput::write_protocol(bytes));
            }
            return;
        }
        self.abort(abort, bytes);
    }

    /// Writes an `abort` behind these `bytes`, after having pi give back the messages it would
    /// add to the session unanswered.
    fn abort(&mut self, Abort { command_id }: Abort, mut bytes: Vec<u8>) {
        let has_queued =
            self.interrupting && self.has_queued() || self.possibly_queued().next().is_some();
        if has_queued && self.exclusive.is_none() {
            let clear_id = self.own_id();
            bytes.extend(jsonl::line(&wire::clear_queue(&clear_id)));
            self.requests.insert(clear_id, Request::ClearQueues);
            self.exclusive = Some(Exclusive::ClearQueues);
        }
        let id = match &command_id {
            Some(command_id) => command_id.to_string(),
            None => self.own_id(),
        };
        bytes.extend(jsonl::line(&json!({"id": id, "type": "abort"})));
        self.requests.insert(id, Request::Abort);
        self.outputs
            .push_back(AdapterOutput::WriteBytes(WriteBytes { command_id, bytes }));
    }
}

/// Whether the command sends a message to the agent.
fn is_message(body: &CommandBody) -> bool {
    matches!(body, CommandBody::Prompt { .. } | CommandBody::Steer { .. })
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
            Capability::WithdrawSteer,
            Capability::ReportsSteerRead,
            Capability::Questions,
            Capability::FullAccess,
            Capability::Compact,
            Capability::Rename,
            Capability::FreshSession,
            Capability::Rewind,
            Capability::Fork,
        ])
    }

    fn launch_settings(&self) -> LaunchSettings {
        LaunchSettings {
            model: true,
            effort: true,
            model_options: true,
        }
    }

    fn model_options(&self) -> DeclaredModelOptions {
        DeclaredModelOptions::Known(vec![fast_option()])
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
        request.check_settings(self.launch_settings())?;
        launch::headless(&self.launched, request)
    }

    fn sign_in_launch_spec(
        &self,
        request: &SignInLaunchRequest,
    ) -> Result<LaunchSpec, LaunchError> {
        launch::sign_in(request)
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

    fn probe_stdin(&self, probe: ProbeKind) -> Vec<u8> {
        launch::probe_stdin(probe)
    }

    fn parse_probe(&self, probe: ProbeKind, stdout: &[u8]) -> Result<ProbeReport, OutputError> {
        launch::parse_probe(probe, stdout)
    }

    /// Encodes the images that every provider takes, for a model that takes any. pi's `get_state`
    /// says whether the model does.
    fn native_attachment(&self, media_type: &str, contents: &[u8]) -> Option<Attachment> {
        self.takes_images
            .then(|| wire::native_image(media_type, contents))?
    }

    fn knows_native_attachments(&self) -> bool {
        let mut waiting = self.requests.values();
        !waiting.any(|request| matches!(request, Request::State))
    }

    fn open_requests(&self) -> Vec<Event> {
        self.dialogs
            .iter()
            .map(|open| Event::new(open.ask.event(&open.id)))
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
            CommandBody::WithdrawSteer { steer } => {
                self.withdrawals.push(Withdrawal {
                    command_id: command.id,
                    steer,
                    asked: false,
                });
                self.send_deferred();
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
            | CommandBody::SetModelOption { .. }
            | CommandBody::StopSubagent { .. }
            | CommandBody::BackgroundSubagent { .. }
            | CommandBody::StopBackgroundWork { .. }
            | CommandBody::SteerSubagent { .. } => {
                self.notice(NoticeLevel::Warning, "Stead can't do that with pi.");
            }
        }
    }

    /// The commands that wait for something else pi does, the interrupt that waits for pi to
    /// acknowledge messages, and the withdrawals that pi hasn't been asked about.
    fn held_commands(&self) -> Vec<CommandId> {
        let deferred = self.deferred.iter().map(|command| &command.id);
        let abort = self.due_abort.iter();
        let withdrawals = self.withdrawals.iter().filter(|w| !w.asked);
        deferred
            .chain(abort.filter_map(|abort| abort.command_id.as_ref()))
            .chain(withdrawals.map(|withdrawal| &withdrawal.command_id))
            .cloned()
            .collect()
    }

    fn has_saved_session(&self) -> bool {
        self.session_saved
    }

    fn exit_requested(&self) -> bool {
        self.exit_requested
    }

    /// Withdraws the dialogs that pi has stopped waiting for, stops waiting for messages that pi
    /// takes too long to acknowledge, and tries again whether pi still refuses them.
    fn tick(&mut self, now: ClockTick) {
        if self.is_held_up() {
            let deadline = self.answer_deadline;
            let deadline = deadline.or_else(|| now.checked_add(ANSWER_PATIENCE));
            self.answer_deadline = deadline;
            if deadline.is_some_and(|deadline| deadline <= now) {
                for prompt in &mut self.prompts {
                    prompt.is_overdue |= !prompt.answered;
                }
                self.send_deferred();
            }
        }
        if let Some(Refusal::Unseen { retry_at }) = &mut self.refusal {
            *retry_at = retry_at.or_else(|| now.checked_add(REFUSAL_PATIENCE));
            if retry_at.is_some_and(|retry_at| retry_at <= now) {
                self.refusal = None;
                self.send_deferred();
            }
        }
        for open in &mut self.dialogs {
            if let Some(timeout) = open.ask.timeout()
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
            self.withdraw_dialog(&open.id);
        }
    }

    fn next_tick(&self) -> Option<ClockTick> {
        // A timeout that isn't counting yet needs the time at once.
        const AT_ONCE: ClockTick = ClockTick::from_unix_millis(0);
        let answer = self
            .is_held_up()
            .then(|| self.answer_deadline.unwrap_or(AT_ONCE));
        let retry = match self.refusal {
            Some(Refusal::Unseen { retry_at }) => Some(retry_at.unwrap_or(AT_ONCE)),
            Some(Refusal::Compacting) | None => None,
        };
        self.dialogs
            .iter()
            .filter(|open| open.ask.timeout().is_some())
            .map(|open| open.expires_at.unwrap_or(AT_ONCE))
            .chain(answer)
            .chain(retry)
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
            self.withdraw_dialog(&open.id);
        }
        self.settle_withdrawals();
        // Nothing can read the rest any more.
        while let Some(withdrawal) = self.withdrawals.first() {
            let steer = withdrawal.steer.clone();
            self.finish_withdrawal(steer, WithdrawalOutcome::Withdrawn);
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

/// A problem line for Stead's injected MCP server parsed from pi's built-in MCP extension banner.
struct McpProblem {
    server: String,
    reason: String,
    only_ours: bool,
}
