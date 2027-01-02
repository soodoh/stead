//! The Harness event mapper: M1 and M2 [`Event`]s in, Thread log entries and non-log state
//! updates out.
//!
//! It is pure apart from logging what it doesn't recognize. Everything it remembers between
//! events is in [`MappingState`], which serializes, so the ingest transaction can commit it
//! with the entries it produced, the adapter's state and the spool cursor. The entries have
//! no seq or timestamp: the ingest transaction assigns both.
//!
//! Requests change the state too, such as one that sends a message or answers a question. A copy
//! held across transactions would overwrite what they saved.
//!
//! [`process_ended`] settles what the Harness leaves open when its process ends, including
//! cancelling open requests and clearing live Background work.

mod options;

use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};
use serde_json::Value;
use stead_harness::launch::UsageWindow;
use stead_harness::request::{
    ApprovalOption, ApprovalOptionKind, Question, QuestionDefault, RequestId,
};
use stead_harness::{
    Anchor, Attachment, BackgroundWork as HarnessBackgroundWork,
    BackgroundWorkKind as HarnessBackgroundWorkKind,
    BackgroundWorkReport as HarnessBackgroundWorkReport, Capabilities, Capability, Command,
    CommandBody, CommandId, ContentBlock, Cost, Event, EventKind, HarnessCommand as LiveCommand,
    HarnessCommandKind as LiveCommandKind, HarnessModel, MessageId, NativeSessionId, NoticeLevel,
    PlanContent, ReasoningId, SessionEvent, SubagentOutcome, SubagentScope, SwitchCause,
    TodoItem as HarnessTodoItem, TodoStatus as HarnessTodoStatus, ToolCallId, ToolCallStatus,
    ToolKind, TurnCause as HarnessTurnCause, TurnOutcome, WithdrawalOutcome, strip_image_data,
};
use stead_protocol::thread::{
    self as wire_thread, AccessLevel, BackgroundWork, BackgroundWorkId, BackgroundWorkKind,
    BackgroundWorkReport, HarnessCommand, HarnessCommandKind, ThreadState,
};
use stead_protocol::thread_log::limit::{TextBudget, cut_new_item, cut_patch};
use stead_protocol::thread_log::{
    self as log, ApprovalAnswer, ApprovalDecision, ApprovalOptionId, ChoiceId, EntryBody,
    HarnessAnchor, HarnessRequestId, HarnessSubagentId, InterruptReason, Item, ItemId, ItemKind,
    ItemStatus, MessageSender, Origin, Patch, PromptDefault, PromptId, QuestionAnswer,
    QuestionChoice, QuestionPrompt, Resolution, SubagentId, Todo, TodoStatus, ToolAttachment,
    TurnCause, TurnId,
};
use stead_protocol::{Timestamp, Ulid};

use self::options::ModelChangeKind;
pub use self::options::{AskedOption, ModelOptionsUpdate, OptionsState};
use crate::attachments::ToolImages;
use crate::harnesses::adapter::wire_access_level;
use crate::notifications::StillRunning;
use crate::notifications::turns::GRACE;
use crate::threads::stead_messages::OPENING;
use crate::usage_limits::after;

/// A change of the model or effort that Steady asked the Harness for.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum AskedModel {
    Model(String),
    Effort(String),
}

/// What the mapper remembers about one Thread between events.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct MappingState {
    /// The index of the Thread's current Harness session, which every new item is stamped
    /// with.
    session_index: u32,
    /// The running Turn.
    turn_id: Option<TurnId>,
    /// Whether an echo of the message that started the running Turn is still to give it that Turn.
    /// Any other message that is echoed into it is a steer.
    #[serde(skip_serializing_if = "is_false")]
    awaits_opening: bool,
    /// Why the running Turn started, if one is running.
    #[serde(skip_serializing_if = "Option::is_none")]
    turn_cause: Option<TurnCause>,
    /// The Subagent id given to each of the Harness's scope ids.
    scopes: BTreeMap<SubagentScope, SubagentId>,
    /// Known Subagents by Harness scope, for status, result fallback, and re-start tracking.
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    subagents: BTreeMap<SubagentScope, TrackedSubagent>,
    /// The assistant messages still streaming.
    messages: BTreeMap<MessageId, OpenText>,
    /// The reasoning blocks still streaming.
    reasoning: BTreeMap<ReasoningId, OpenText>,
    /// The `user_message` items Steady wrote whose echo hasn't arrived, by the command that
    /// sends each.
    accepted: BTreeMap<CommandId, ItemId>,
    /// The items of the notes from Stead that go along with an `accepted` message of the user's,
    /// by the same command.
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    attached_notes: BTreeMap<CommandId, ItemId>,
    /// Whether a live native `FreshSession` command (`on_background_work = keep`) is pending on
    /// the running process until `SessionSwitched` arrives.
    #[serde(skip_serializing_if = "is_false")]
    pending_fresh_session: bool,
    /// The last message that Stead sent of its own accord. It is only sent when no other message
    /// waits, so if it still does, the next Turn is for it.
    #[serde(skip_serializing_if = "Option::is_none")]
    from_stead: Option<ItemId>,
    /// Whether the running Turn is for a message from Stead.
    #[serde(skip_serializing_if = "is_false")]
    is_stead_turn: bool,
    /// Whether the most recently finished Turn was for a message from Stead, until a non-Stead
    /// Turn starts or an owner user message is echoed.
    #[serde(skip_serializing_if = "is_false")]
    last_turn_was_stead: bool,
    /// The `accepted` messages that Steady asked the Harness to give back.
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    withdrawals: BTreeMap<CommandId, WithdrawalState>,
    /// The unscoped `user_message` items that were echoed into the running Turn by a Harness that
    /// doesn't say when the agent reads one. They count as read when the Turn ends.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    unconfirmed: Vec<ItemId>,
    /// Whether the Harness doesn't say when the agent reads a steer.
    #[serde(skip_serializing_if = "is_false")]
    hides_reads: bool,
    /// The unscoped `user_message` items the Harness has echoed whose Turn hasn't started.
    echoed: Vec<ItemId>,
    /// Whether a message has been accepted, or echoed between Turns, since the last Turn
    /// started, so a Turn is due.
    turn_due: bool,
    /// Whether the user has asked to interrupt a Turn that is running or due.
    interrupt_requested: bool,
    /// Whether the user has stopped the Thread, so that its process is to end with everything in
    /// it.
    #[serde(skip_serializing_if = "is_false")]
    stopping: bool,
    /// The tool calls still running.
    tool_calls: BTreeMap<ToolCallId, OpenToolCall>,
    /// Approvals and questions still waiting for an answer, keyed by Harness request id.
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    open_requests: BTreeMap<RequestId, OpenRequest>,
    /// The items of the current Turn that are rewritten in place.
    #[serde(skip_serializing_if = "LiveItems::is_empty")]
    live: LiveItems,
    /// Whether the Thread is waiting for a usage-limit reset.
    #[serde(skip_serializing_if = "is_false")]
    usage_limited: bool,
    /// Whether the currently running non-probe Turn itself hit a usage limit.
    #[serde(default, skip_serializing_if = "is_false")]
    turn_usage_limited: bool,
    /// In-flight tentative probe from a durable `Resume at reset` timer or retry.
    #[serde(skip_serializing_if = "Option::is_none")]
    scheduled_resume: Option<ScheduledResumeProbe>,
    /// The scheduled resume's message and the command that sent it, when the message got its Turn
    /// before the Harness echoed it.
    #[serde(skip_serializing_if = "Option::is_none")]
    unechoed_resume: Option<(CommandId, ItemId)>,
    /// A scheduled resume promoted before its Turn started, still waiting in `accepted` until the
    /// Harness echoes it or the Turn opened for it ends.
    #[serde(skip_serializing_if = "Option::is_none")]
    promoted_before_turn: Option<CommandId>,
    /// Whether the last Turn ended as `Interrupted`.
    #[serde(skip_serializing_if = "is_false")]
    last_turn_interrupted: bool,
    /// What is known about the running process's Background work.
    #[serde(skip_serializing_if = "is_not_reported")]
    background_work: BackgroundWorkReport,
    /// The entries of `background_work` that the user stopped, and that the Harness still lists.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    stopped_work: Vec<BackgroundWorkId>,
    /// When the last of the reported Background work ended, until a Turn starts.
    #[serde(skip_serializing_if = "Option::is_none")]
    work_ended_at: Option<Timestamp>,
    /// A plan-mode change Steady queued for this process that `mode_changed` hasn't confirmed yet.
    #[serde(skip_serializing_if = "Option::is_none")]
    pending_plan_mode: Option<bool>,
    /// An access-level change Steady queued for this process that `mode_changed` hasn't confirmed yet.
    #[serde(skip_serializing_if = "Option::is_none")]
    pending_access_level: Option<AccessLevel>,
    /// The changes of the model and effort that Steady queued for this process and `model_changed`
    /// hasn't answered yet, in order.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    asked_models: Vec<AskedModel>,
    /// The access level and plan mode this process last reported.
    #[serde(skip_serializing_if = "Option::is_none")]
    reported_mode: Option<(Option<AccessLevel>, bool)>,
    /// The model and effort this process last reported.
    #[serde(skip_serializing_if = "Option::is_none")]
    reported_model: Option<(String, Option<String>)>,
    /// What is known of this process's model options.
    #[serde(skip_serializing_if = "is_default_options")]
    options: OptionsState,
    /// How many events the adapter didn't recognize.
    unrecognized: u64,
}

/// How far the withdrawal of a message has got.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum WithdrawalState {
    /// The Harness hasn't said yet what came of it.
    Asked,
    /// The same, for a message that goes back into the Thread's queue.
    AskedToRequeue,
    /// The agent has read the message, whose echo is still to come.
    TooLate,
}

/// A message that the agent hasn't read, as far as the Thread log says.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Unread<'a> {
    /// This command sends it, or has.
    Sent(&'a CommandId),
    /// The Harness has been asked to give it back.
    Withdrawing,
    /// The same, after which it goes back into the Thread's queue. This command sends it.
    Requeuing(&'a CommandId),
    /// It was too late to give it back, because the agent has read it by now.
    TooLate,
    /// The Harness has taken it, and doesn't say whether the agent has read it.
    Unknown,
}

fn is_false(value: &bool) -> bool {
    !*value
}

fn is_true(value: &bool) -> bool {
    *value
}

fn default_true() -> bool {
    true
}

fn is_default_options(options: &OptionsState) -> bool {
    *options == OptionsState::default()
}

fn is_not_reported(report: &BackgroundWorkReport) -> bool {
    *report == BackgroundWorkReport::NotReported
}

fn is_background_agent(entry: &BackgroundWork) -> bool {
    !matches!(
        entry.kind,
        BackgroundWorkKind::Command | BackgroundWorkKind::Monitor
    )
}

/// `json` without the data of the images that some adapters leave in what they report.
fn without_image_data(json: &Value) -> Value {
    let mut json = json.clone();
    strip_image_data(&mut json);
    json
}

/// An unrecognized message as Steady's log may have it, without the data of any image.
fn loggable(raw: &Value) -> Value {
    match raw {
        // A line that isn't JSON. It can be part of one that was, and nothing in it has to tell that
        // it is inside an image.
        Value::String(line) => format!("a line of {} bytes that isn't JSON", line.len()).into(),
        raw => without_image_data(raw),
    }
}

fn default_tool_kind() -> log::ToolKind {
    log::ToolKind::Other
}

/// The items that Steady keeps one of per Turn, and rewrites as they change. Each scope has its
/// own, since a Subagent plans apart from the agent that started it.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
struct LiveItems {
    #[serde(skip_serializing_if = "LivePerScope::is_empty")]
    plans: LivePerScope,
    #[serde(skip_serializing_if = "LivePerScope::is_empty")]
    todos: LivePerScope,
    #[serde(skip_serializing_if = "LivePerScope::is_empty")]
    context_usage: LivePerScope,
}

impl LiveItems {
    fn is_empty(&self) -> bool {
        *self == Self::default()
    }

    fn clear_root(&mut self) {
        self.plans.root = None;
        self.todos.root = None;
        self.context_usage.root = None;
    }
}

/// One live item id per scope (root Thread or nested Subagent), JSON-safe because the root
/// slot is stored separately from the string-keyed map.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
struct LivePerScope {
    #[serde(skip_serializing_if = "Option::is_none")]
    root: Option<ItemId>,
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    scoped: BTreeMap<SubagentScope, ItemId>,
}

impl LivePerScope {
    fn is_empty(&self) -> bool {
        self.root.is_none() && self.scoped.is_empty()
    }

    fn get(&self, scope: Option<&SubagentScope>) -> Option<&ItemId> {
        match scope {
            None => self.root.as_ref(),
            Some(scope) => self.scoped.get(scope),
        }
    }

    fn set(&mut self, scope: Option<&SubagentScope>, item_id: ItemId) {
        match scope {
            None => self.root = Some(item_id),
            Some(scope) => {
                self.scoped.insert(scope.clone(), item_id);
            }
        }
    }
}

/// A Subagent tracked across its start, scoped events, finish, and possible re-start.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct TrackedSubagent {
    item_id: ItemId,
    #[serde(default)]
    description: String,
    #[serde(default)]
    harness_ids: Vec<HarnessSubagentId>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    prompt: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    parent: Option<SubagentId>,
    /// The Turn its item was created in, which it keeps when the item is created again.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    turn_id: Option<TurnId>,
    /// The Harness session its item was created in, and the anchor, which it keeps too.
    #[serde(default)]
    session_index: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    anchor: Option<HarnessAnchor>,
    status: ItemStatus,
    #[serde(default)]
    has_assistant_message: bool,
}

impl TrackedSubagent {
    fn is_running(&self) -> bool {
        self.status == ItemStatus::InProgress
    }
}

/// An open approval request or question in the mapper's state.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct OpenRequest {
    item_id: ItemId,
    kind: OpenRequestKind,
    blocking: bool,
}

/// Whether an open request is an approval or a question.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OpenRequestKind {
    /// An approval request.
    Approval,
    /// A question.
    Question,
}

/// An assistant message or reasoning block that hasn't finished.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct OpenText {
    item_id: ItemId,
    /// Whether the item was created with an anchor. A Harness may only know a streamed
    /// block's anchor once the block finishes.
    anchored: bool,
    /// How much more text fits in the item. Without one, as an older Steady left it, the item
    /// counts as empty.
    #[serde(default)]
    budget: TextBudget,
}

/// A tool call that hasn't finished.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct OpenToolCall {
    item_id: ItemId,
    /// The tool's name, remembered so an `approval_requested` citing `call_id` carries it.
    #[serde(default)]
    tool_name: String,
    /// The tool's kind, remembered alongside `tool_name`.
    #[serde(default = "default_tool_kind")]
    tool_kind: log::ToolKind,
    /// Whether any output has streamed in.
    has_output: bool,
    /// How much more output fits in the item, as in [`OpenText::budget`].
    #[serde(default)]
    budget: TextBudget,
}

impl OpenText {
    /// The change to the item that appends `text`, unless it has been cut short already.
    fn append(&mut self, text: &str) -> Option<EntryBody> {
        let text = self.budget.take(text)?.into_owned();
        Some(EntryBody::Patch {
            item_id: self.item_id.clone(),
            patch: Patch::AppendText { text },
        })
    }
}

impl OpenToolCall {
    /// The change to the item that appends `output`, unless it has been cut short already.
    fn append(&mut self, output: &str) -> Option<EntryBody> {
        self.has_output |= !output.is_empty();
        let output = self.budget.take(output)?.into_owned();
        Some(EntryBody::Patch {
            item_id: self.item_id.clone(),
            patch: Patch::AppendOutput { output },
        })
    }
}

/// A tentative resume Turn triggered by a durable `Resume at reset` timer or retry.
///
/// Entries are buffered here while tentative so refused retries add nothing visible to the Thread
/// log. Real model work (or normal completion) commits the buffer and emits
/// [`ScheduledResumeEvent::Resumed`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct ScheduledResumeProbe {
    command_id: CommandId,
    item_id: ItemId,
    #[serde(default)]
    buffered: Vec<MappedEntry>,
    #[serde(default)]
    in_turn: bool,
    #[serde(default)]
    echoed: bool,
    #[serde(default)]
    refused: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    refusal: Option<UsageLimitUpdate>,
    #[serde(default)]
    cancelled: bool,
    #[serde(default, skip_serializing_if = "is_false")]
    needs_interrupt: bool,
}

/// How an in-flight scheduled usage-limit resume probe settled.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ScheduledResumeEvent {
    /// The resume succeeded (real model work began or the Turn completed without hitting a limit).
    Resumed,
    /// The Harness refused the probe with another usage limit; nothing was written to the log.
    UsageLimited {
        /// The Harness's name for the limit, if reported.
        #[serde(skip_serializing_if = "Option::is_none")]
        limit: Option<String>,
        /// The new reset time reported by the Harness, if any.
        #[serde(skip_serializing_if = "Option::is_none")]
        resets_at: Option<Timestamp>,
    },
    /// The probe failed with a non-usage-limit error (buffered entries and failure were flushed).
    Failed,
}

/// Per-Turn token and cost usage reported by the Harness (stored in `turn_usage`, never the log).
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct TurnUsageUpdate {
    /// The Turn this usage belongs to, if a Turn is open.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub turn_id: Option<TurnId>,
    /// Non-cached input tokens.
    pub input_tokens: u64,
    /// Input tokens read from the prompt cache.
    pub cache_read_tokens: u64,
    /// Input tokens written to the prompt cache.
    pub cache_write_tokens: u64,
    /// Output tokens (including reasoning).
    pub output_tokens: u64,
    /// The Harness's name for the model, or empty when unknown.
    pub model: String,
    /// What the Turn cost, when reported.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cost: Option<Cost>,
    /// The speed the Turn ran at, when known.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub speed: Option<String>,
}

/// A Thread log entry that has no seq or timestamp yet.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MappedEntry {
    /// The Turn the entry belongs to, if any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub turn_id: Option<TurnId>,
    /// What the entry does.
    pub body: EntryBody,
}

/// What a Harness session reported about itself when it started, to record on the session.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct SessionUpdate {
    /// The Harness's own id for the session.
    pub native_session_id: NativeSessionId,
    /// The Harness's version, if it reported one.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub harness_version: Option<String>,
    /// What the live session supports.
    pub capabilities: Capabilities,
}

/// What the Harness changed about the access level and plan mode, for the Thread to take over. It
/// leaves out what Steady has asked the Harness to change and the Harness hasn't done yet.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ModeUpdate {
    /// The access level, or `None` if the Harness's mode matches none of the four.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub access_level: Option<AccessLevel>,
    /// Whether plan mode is on.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub plan_mode: Option<bool>,
}

/// What the Harness changed about the model and effort of its own accord, for the Thread to take
/// over.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ModelUpdate {
    /// The Harness's name for the new model, if that changed.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    /// The Harness's name for the new effort level, if that changed. It is `Some(None)` for a
    /// model that has none.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub effort: Option<Option<String>>,
}

/// A usage limit hit reported by the Harness.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UsageLimitUpdate {
    /// The Harness's name for the limit, if any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limit: Option<String>,
    /// When the limit resets, if reported.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resets_at: Option<Timestamp>,
    /// Whether this limit belongs to the Thread itself (rather than a scheduled-resume probe or
    /// a scoped Subagent), so `ingest` updates `threads.resets_at`.
    #[serde(default = "default_true", skip_serializing_if = "is_true")]
    pub updates_thread: bool,
}

/// A newly opened approval request or question to persist in `open_requests`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum OpenedRequest {
    /// An approval request.
    Approval {
        /// The Harness's stable id for the request.
        request_id: RequestId,
        /// The Thread log item created for the request.
        item_id: ItemId,
        /// The Harness-side options for validation when answering.
        options: Vec<ApprovalOption>,
    },
    /// A question.
    Question {
        /// The Harness's stable id for the question.
        request_id: RequestId,
        /// The Thread log item created for the question.
        item_id: ItemId,
        /// Whether this question makes the Thread `waiting_on_user`.
        blocking: bool,
        /// The Harness-side questions for validation when answering.
        questions: Vec<Question>,
    },
}

/// How an event or process end changed the Thread's open requests.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum RequestChange {
    /// A new approval or question opened.
    Opened {
        /// The opened request.
        request: OpenedRequest,
    },
    /// The Harness withdrew an open request.
    Withdrawn {
        /// The request id.
        request_id: RequestId,
    },
    /// The process ended while the request was still open, cancelling it.
    Cancelled {
        /// The request id.
        request_id: RequestId,
    },
}

/// A message that the Harness refused for now, which goes out again.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Resent {
    /// The command that sent it so far.
    pub refused: CommandId,
    /// The command that sends it from now on. A holder writes each only once.
    pub command: Command,
    /// The message's item, if it has one.
    #[serde(skip)]
    pub item_id: Option<ItemId>,
}

/// A live model list update reported by a generic ACP session.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ModelsUpdate {
    /// Every model the session offers, in the Harness's order.
    pub models: Vec<HarnessModel>,
    /// The agent's default model id, when known.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub default_model: Option<String>,
}

/// Non-log Thread and session state updates produced while mapping an event.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct StateUpdates {
    /// A new title reported by the Harness (applied unless the user set the title).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    /// The latest Suggested reply reported by the Harness (kept on the session, never the log).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub suggested_reply: Option<String>,
    /// A live mode change reported by the Harness.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mode: Option<ModeUpdate>,
    /// A live model/effort change reported by the Harness.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub model: Option<ModelUpdate>,
    /// Live commands/skills advertised by the Harness.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub commands: Option<Vec<HarnessCommand>>,
    /// Live models list reported by a generic ACP session.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub models: Option<ModelsUpdate>,
    /// The model options that the Harness says it offers, and what that answers.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub model_options: Option<ModelOptionsUpdate>,
    /// Live Background work report, or cleared list on process end.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub background_work: Option<BackgroundWorkReport>,
    /// Usage limit hit, moving the Thread to `waiting_for_reset`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub usage_limit: Option<UsageLimitUpdate>,
    /// Rate-limit windows reported by the Harness for quota aggregation.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rate_limits: Option<Vec<UsageWindow>>,
    /// Per-Turn token and cost usage to persist to `turn_usage`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub turn_usage: Option<TurnUsageUpdate>,
    /// Outcome of an in-flight scheduled usage-limit resume probe.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub scheduled_resume: Option<ScheduledResumeEvent>,
    /// Whether a cancelled scheduled-resume probe whose `Interrupt` was deferred (because a
    /// visible Turn was running at cancel time) just opened its Turn and needs `Command::Interrupt`.
    #[serde(skip_serializing_if = "is_false")]
    pub interrupt_cancelled_probe: bool,
    /// The messages that the Harness gave back unread, by the command that sent each.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub withdrawn: Vec<CommandId>,
    /// The messages that the Harness refused for now, to be sent again.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub resent: Vec<Resent>,
    /// The items of the withdrawn messages that go back to wait where they came from.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub requeued: Vec<ItemId>,
    /// The items of messages from Stead that went out and that the agent never read, but whose
    /// withdrawal the Thread log doesn't have. They wait again.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub unread_from_stead: Vec<ItemId>,
    /// The items of messages from Stead that the agent has got, so none can wait again.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub read_from_stead: Vec<ItemId>,
    /// Whether it became known what came of taking a message back.
    #[serde(skip_serializing_if = "is_false")]
    pub withdrawal_settled: bool,
    /// Changes to open approval/question records.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub requests: Vec<RequestChange>,
    /// Whether this event counts as activity from the owner (never true for Harness-started
    /// Turns).
    #[serde(skip_serializing_if = "is_false")]
    pub owner_activity: bool,
    /// Reason the Harness rejected Stead's injected MCP server, if reported by this event.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mcp_rejected: Option<String>,
}

impl MappedEntry {
    /// How the Turn ended whose end this records, if it does.
    pub fn turn_outcome(&self) -> Option<log::TurnOutcome> {
        match &self.body {
            EntryBody::Create {
                item:
                    Item {
                        kind: ItemKind::TurnFinished { outcome },
                        ..
                    },
            } => Some(*outcome),
            _ => None,
        }
    }
}

impl StateUpdates {
    /// Whether no non-log update was produced.
    pub fn is_empty(&self) -> bool {
        self.title.is_none()
            && self.suggested_reply.is_none()
            && self.mode.is_none()
            && self.model.is_none()
            && self.commands.is_none()
            && self.models.is_none()
            && self.model_options.is_none()
            && self.background_work.is_none()
            && self.usage_limit.is_none()
            && self.rate_limits.is_none()
            && self.turn_usage.is_none()
            && self.scheduled_resume.is_none()
            && !self.interrupt_cancelled_probe
            && self.withdrawn.is_empty()
            && self.resent.is_empty()
            && self.requeued.is_empty()
            && self.unread_from_stead.is_empty()
            && self.read_from_stead.is_empty()
            && !self.withdrawal_settled
            && self.requests.is_empty()
            && !self.owner_activity
            && self.mcp_rejected.is_none()
    }
}

/// What one event, or the end of the process, maps to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Mapped {
    /// The mapping state after it.
    pub state: MappingState,
    /// The entries to append to the Thread log, in order.
    pub entries: Vec<MappedEntry>,
    /// The change to the current Harness session's metadata, if any.
    pub session: Option<SessionUpdate>,
    /// Non-log Thread and session state updates, if any.
    pub updates: StateUpdates,
}

/// A Thread log entry from external catch-up or Migration, with the timestamp the Harness recorded
/// or the one that the caller gave for an event without.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExternalEntry {
    /// When the Harness recorded the event, or the time that the caller gave for one without.
    pub timestamp: Timestamp,
    /// The Turn the entry belongs to, if any.
    pub turn_id: Option<TurnId>,
    /// What the entry does.
    pub body: EntryBody,
}

/// What a batch of stored [`SessionEvent`]s maps to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExternalMapped {
    /// The mapping state after the batch.
    pub state: MappingState,
    /// The entries to append to the Thread log, in order. Empty when the events produced no
    /// log items.
    pub entries: Vec<ExternalEntry>,
    /// The anchor of the last unscoped event in the batch, if any.
    pub last_anchor: Option<Anchor>,
}

impl MappingState {
    /// The state of a Thread whose current Harness session has this index and has sent
    /// nothing yet.
    pub fn new(session_index: u32) -> Self {
        Self {
            session_index,
            ..Self::default()
        }
    }

    /// The index of the Harness session it is for.
    pub fn session_index(&self) -> u32 {
        self.session_index
    }

    /// The running Turn's id, if a Turn is running.
    pub fn current_turn_id(&self) -> Option<&TurnId> {
        self.turn_id.as_ref()
    }

    /// The running Turn's id as visible in the Thread log (`None` while an uncommitted
    /// scheduled-resume probe owns the Turn).
    pub fn visible_turn_id(&self) -> Option<&TurnId> {
        if self.is_in_scheduled_resume_turn() {
            None
        } else {
            self.turn_id.as_ref()
        }
    }

    /// The `user_message` items whose echo hasn't arrived.
    pub fn accepted_items(&self) -> impl Iterator<Item = &ItemId> {
        self.accepted.values()
    }

    /// Every un-echoed `user_message` item (both accepted messages and notes from Stead riding
    /// along with them), so session transitions move them together.
    pub fn waiting_items(&self) -> impl Iterator<Item = &ItemId> {
        self.accepted.values().chain(self.attached_notes.values())
    }

    /// The Harness scope id assigned to each Steady `SubagentId`, for seeding session-reader
    /// cursors when resuming a Harness session.
    pub fn subagent_scopes(&self) -> impl Iterator<Item = (&SubagentId, &SubagentScope)> {
        self.scopes.iter().map(|(scope, id)| (id, scope))
    }

    /// Whether a Subagent with this scope has started in this session.
    pub fn has_subagent(&self, scope: &SubagentScope) -> bool {
        self.subagents.contains_key(scope)
    }

    /// Known `(child, parent)` Harness scope pairs for nested Subagents in this session.
    pub fn subagent_parents(&self) -> impl Iterator<Item = (&SubagentScope, &SubagentScope)> {
        self.subagents.iter().filter_map(|(child, tracked)| {
            let parent_id = tracked.parent.as_ref()?;
            let parent_scope = self
                .scopes
                .iter()
                .find_map(|(scope, id)| (id == parent_id).then_some(scope))?;
            Some((child, parent_scope))
        })
    }

    /// The state for the Thread's next Harness session, once the process of this one has ended.
    /// The messages that still wait go to that session.
    pub fn into_next_session(self) -> Self {
        Self {
            session_index: self.session_index + 1,
            accepted: self.accepted,
            attached_notes: self.attached_notes,
            from_stead: self.from_stead,
            turn_due: self.turn_due,
            interrupt_requested: self.interrupt_requested,
            usage_limited: self.usage_limited,
            scheduled_resume: self.scheduled_resume,
            promoted_before_turn: self.promoted_before_turn,
            ..Self::default()
        }
    }

    /// Whether nothing is left to come of what the Harness was given: no Turn runs, and every
    /// message without one is still `waiting` to be given to it.
    pub fn is_between_turns(&self, waiting: &[Command]) -> bool {
        let is_waiting = |id: &CommandId| waiting.iter().any(|command| command.id == *id);
        let probe_in_flight = self
            .scheduled_resume
            .as_ref()
            .is_some_and(|probe| probe.in_turn || probe.echoed || !is_waiting(&probe.command_id));
        self.turn_id.is_none()
            && self.echoed.is_empty()
            && !probe_in_flight
            && self.accepted.keys().all(is_waiting)
    }

    /// How many of the Harness's messages the adapter didn't recognize.
    pub fn unrecognized_count(&self) -> u64 {
        self.unrecognized
    }

    /// Records that Steady accepted a message, wrote its `user_message` item and will send
    /// it with this command, so that the Harness's echo anchors that item and gives it its
    /// Turn. Until then the message waits, over as many processes as it is kept for.
    pub fn user_message_accepted(&mut self, command_id: CommandId, item_id: ItemId) {
        self.turn_due = true;
        self.usage_limited = false;
        self.last_turn_interrupted = false;
        self.accepted.insert(command_id, item_id);
    }

    /// Records that Steady accepted a message with a note from Stead attached, wrote both
    /// `user_message` items and will send them together under `command_id`.
    pub fn user_message_accepted_with_note(
        &mut self,
        command_id: CommandId,
        item_id: ItemId,
        note_item_id: ItemId,
    ) {
        self.attach_note(command_id.clone(), note_item_id);
        self.user_message_accepted(command_id, item_id);
    }

    /// Records that a note from Stead goes along with the message that `command_id` sends.
    pub fn attach_note(&mut self, command_id: CommandId, note_item_id: ItemId) {
        self.attached_notes.insert(command_id, note_item_id);
    }

    /// Whether a note from Stead goes along with the message that `command_id` sends.
    pub fn has_attached_note(&self, command_id: &CommandId) -> bool {
        self.attached_notes.contains_key(command_id)
    }

    /// The item of the message that `command_id` sends, until the Harness echoes it.
    pub fn accepted_item(&self, command_id: &CommandId) -> Option<&ItemId> {
        self.accepted.get(command_id)
    }

    /// Removes and returns any note from Stead attached to `command_id`.
    pub fn take_attached_note(&mut self, command_id: &CommandId) -> Option<ItemId> {
        self.attached_notes.remove(command_id)
    }

    /// Marks the Thread as interrupted (used when losing background Subagents counts as an
    /// interrupted Turn without an active Turn open).
    pub fn mark_interrupted(&mut self) {
        self.last_turn_interrupted = true;
    }

    /// Records that a live native `FreshSession` command is pending on the running process.
    pub fn begin_fresh_session(&mut self) {
        self.pending_fresh_session = true;
    }

    /// Clears a pending live native `FreshSession` flag (for example when replaced by a
    /// process-ending Fresh session).
    pub fn clear_pending_fresh_session(&mut self) {
        self.pending_fresh_session = false;
    }

    /// Whether a live native `FreshSession` command is still waiting for `SessionSwitched`.
    pub fn has_pending_fresh_session(&self) -> bool {
        self.pending_fresh_session
    }

    /// Does what [`user_message_accepted`](Self::user_message_accepted) does for a message from
    /// Stead, which goes out only when no other waits.
    pub fn stead_message_accepted(&mut self, command_id: CommandId, item_id: ItemId) {
        self.from_stead = Some(item_id.clone());
        self.user_message_accepted(command_id, item_id);
    }

    /// Has a message from Stead that no process got wait again once it is withdrawn, or the end of the
    /// process is mapped, rather than be over. The user can't send it again.
    pub fn keep_stead_message(&mut self) {
        let mut accepted = self.accepted.iter();
        let from_stead = accepted.find(|(_, item_id)| self.from_stead.as_ref() == Some(*item_id));
        if let Some(command_id) = from_stead.map(|(command_id, _)| command_id.clone()) {
            self.withdraw_to_queue(command_id);
        }
    }

    /// Whether a message from Stead has no Turn yet.
    fn is_stead_message_waiting(&self) -> bool {
        let mut waiting = self.accepted.values().chain(&self.echoed);
        waiting.any(|item_id| self.from_stead.as_ref() == Some(item_id))
    }

    /// What is known about the message with this item, unless the agent has read it or it is over.
    pub fn unread(&self, item_id: &ItemId) -> Option<Unread<'_>> {
        let mut accepted = self.accepted.iter();
        if let Some((command_id, _)) = accepted.find(|(_, id)| *id == item_id) {
            return Some(match self.withdrawals.get(command_id) {
                None => Unread::Sent(command_id),
                Some(WithdrawalState::Asked) => Unread::Withdrawing,
                Some(WithdrawalState::AskedToRequeue) => Unread::Requeuing(command_id),
                Some(WithdrawalState::TooLate) => Unread::TooLate,
            });
        }
        let is_unconfirmed = self.unconfirmed.contains(item_id);
        is_unconfirmed.then_some(Unread::Unknown)
    }

    /// Records that Steady asks the Harness to give a message back.
    pub fn withdraw(&mut self, command_id: CommandId) {
        self.withdrawals.insert(command_id, WithdrawalState::Asked);
    }

    /// Does what [`withdraw`](Self::withdraw) does for a message that goes back into the Thread's
    /// queue.
    pub fn withdraw_to_queue(&mut self, command_id: CommandId) {
        let state = WithdrawalState::AskedToRequeue;
        self.withdrawals.insert(command_id, state);
    }

    /// The messages that Steady asked the Harness to give back, and that it hasn't answered about.
    pub fn withdrawing(&self) -> impl Iterator<Item = &CommandId> {
        let withdrawals = self.withdrawals.iter();
        withdrawals.filter_map(|(id, state)| (*state != WithdrawalState::TooLate).then_some(id))
    }

    /// Records that a message was taken back before the agent read it, and returns its item. It
    /// gets no Turn any more, and an interrupt that was meant for it is over too.
    pub fn message_withdrawn(&mut self, command_id: &CommandId) -> Option<ItemId> {
        let item_id = self.accepted.remove(command_id)?;
        self.withdrawals.remove(command_id);
        self.turn_due &= self.is_message_waiting();
        self.interrupt_requested &= self.turn_id.is_some() || self.is_turn_due();
        Some(item_id)
    }

    /// Records that the user stopped the Thread, so that its process is to end. What it does counts
    /// as interrupted by the user.
    pub fn stop(&mut self) {
        self.stopping = true;
    }

    /// Whether the process is to end because the user stopped the Thread.
    pub fn is_stopping(&self) -> bool {
        self.stopping
    }

    /// Records that the user asked to interrupt the Turn, so that the Harness reporting it
    /// interrupted gives the reason `user`. With no Turn running or due, there is nothing to
    /// interrupt and nothing is recorded.
    pub fn user_interrupted(&mut self) {
        self.interrupt_requested |= self.turn_id.is_some() || self.is_turn_due();
    }

    /// Whether losing the process now cuts off a Turn that the agent is to go on with by itself: not
    /// one that waits on the user, that they interrupted or that ran into a usage limit.
    pub fn can_go_on(&self) -> bool {
        !self.has_blocking_request() && !self.interrupt_requested && !self.usage_limited
    }

    /// The messages that end with the process, though the agent may not have read them: the next process
    /// gets only the commands in `kept`. The ones that the user wants back aren't among them.
    pub fn given_up<'a>(
        &'a self,
        kept: &'a BTreeSet<CommandId>,
    ) -> impl Iterator<Item = &'a ItemId> {
        let dropped = self.accepted.iter().filter(|(id, _)| !kept.contains(*id));
        dropped.filter_map(|(id, item_id)| {
            let is_wanted_back = self.withdrawing().any(|withdrawing| withdrawing == id);
            (!is_wanted_back).then_some(item_id)
        })
    }

    /// Records that a Fresh session was requested, clearing any sticky `interrupted` or
    /// `waiting_for_reset` state.
    pub fn clear_sticky_state(&mut self) {
        self.usage_limited = false;
        self.turn_usage_limited = false;
        self.last_turn_interrupted = false;
    }

    /// Clears `usage_limited` (for example on a profile switch out of `waiting_for_reset`).
    pub fn clear_usage_limit(&mut self) {
        self.usage_limited = false;
        self.turn_usage_limited = false;
    }

    /// Arms a silent tentative probe for a durable `Resume at reset` timer (or retry).
    pub fn begin_scheduled_resume(
        &mut self,
        command_id: CommandId,
        item_id: ItemId,
        user_entry: MappedEntry,
    ) {
        self.usage_limited = true;
        // It only fires when no other message waits.
        self.from_stead = Some(item_id.clone());
        self.scheduled_resume = Some(ScheduledResumeProbe {
            command_id,
            item_id,
            buffered: vec![user_entry],
            in_turn: false,
            echoed: false,
            refused: false,
            refusal: None,
            cancelled: false,
            needs_interrupt: false,
        });
    }

    /// Whether the Thread is eligible for usage-limit recovery (`waiting_for_reset` with no
    /// blocking request and no visible Turn running).
    pub fn is_waiting_for_reset(&self) -> bool {
        self.usage_limited && !self.has_blocking_request() && !self.is_working_visible()
    }

    /// Whether a tentative scheduled-resume probe is currently armed or in flight.
    pub fn has_scheduled_resume(&self) -> bool {
        self.scheduled_resume.is_some()
    }

    /// Whether an uncancelled tentative scheduled-resume probe is currently armed or in flight.
    pub fn has_uncancelled_scheduled_resume(&self) -> bool {
        self.scheduled_resume
            .as_ref()
            .is_some_and(|probe| !probe.cancelled)
    }

    /// Whether the currently running Turn belongs to an uncommitted scheduled-resume probe.
    pub fn is_in_scheduled_resume_turn(&self) -> bool {
        self.scheduled_resume
            .as_ref()
            .is_some_and(|probe| probe.in_turn)
    }

    /// Whether the Thread is free to fire a due scheduled-resume probe (no probe already armed,
    /// no Turn or unread message in flight, and no blocking approval or question open).
    pub fn can_fire_scheduled_resume(&self) -> bool {
        !self.has_scheduled_resume() && !self.is_working() && !self.has_blocking_request()
    }

    /// The outbox command id of the currently armed scheduled-resume probe, if any.
    pub fn scheduled_resume_command(&self) -> Option<&CommandId> {
        self.scheduled_resume
            .as_ref()
            .map(|probe| &probe.command_id)
    }

    /// Whether an armed scheduled-resume probe has already been refused or cancelled.
    pub fn is_scheduled_resume_suppressed(&self) -> bool {
        self.scheduled_resume
            .as_ref()
            .is_some_and(|probe| probe.refused || probe.cancelled)
    }

    /// Whether an armed scheduled-resume probe has already been cancelled by the user.
    pub fn is_scheduled_resume_cancelled(&self) -> bool {
        self.scheduled_resume
            .as_ref()
            .is_some_and(|probe| probe.cancelled)
    }

    /// Discards an armed scheduled-resume probe whose command was taken back before reaching the
    /// Harness (or that was already refused), returning its item id so any notes from Stead
    /// attached to it can be put back to wait.
    pub fn discard_scheduled_resume(&mut self) -> Option<ItemId> {
        self.scheduled_resume.take().map(|probe| probe.item_id)
    }

    /// Marks an in-flight scheduled-resume probe as cancelled by the user so its completion
    /// neither retries nor emits `resumed_at_reset`.
    pub fn cancel_scheduled_resume(&mut self) {
        if let Some(probe) = &mut self.scheduled_resume {
            probe.cancelled = true;
            probe.buffered.clear();
        }
    }

    /// Marks an in-flight scheduled-resume probe as cancelled while another visible Turn is
    /// running, deferring `Command::Interrupt` until the cancelled probe actually opens a Turn.
    pub fn cancel_scheduled_resume_deferred(&mut self) {
        if let Some(probe) = &mut self.scheduled_resume {
            probe.cancelled = true;
            probe.needs_interrupt = true;
            probe.buffered.clear();
        }
    }

    /// Promotes an active non-refused scheduled-resume probe into an ordinary non-retried
    /// `Resume now` Turn. An un-echoed message gets the running Turn at once (including its
    /// `SetTurn` in the returned entries and leaving `accepted` empty), or waits in `accepted`
    /// until its Turn when none runs. Returns the buffered entries plus any `SetTurn` it added.
    pub fn promote_scheduled_resume(&mut self) -> Vec<MappedEntry> {
        let Some(mut probe) = self.scheduled_resume.take() else {
            return Vec::new();
        };
        self.usage_limited = false;
        self.last_turn_interrupted = false;
        self.from_stead = Some(probe.item_id.clone());
        if !probe.echoed {
            if probe.in_turn && self.turn_id.is_some() {
                if let Some(entry) =
                    self.take_turn_for_unechoed_resume(probe.command_id, probe.item_id)
                {
                    probe.buffered.push(entry);
                }
            } else {
                self.turn_due = true;
                self.promoted_before_turn = Some(probe.command_id.clone());
                self.accepted.insert(probe.command_id, probe.item_id);
            }
        } else if self.turn_id.is_none() {
            self.turn_due = true;
            self.echoed.push(probe.item_id);
        }
        probe.buffered
    }

    /// Records a command that Steady has for the process, if it is one that changes the access
    /// level, plan mode, model, effort or a model option. Until the Harness has carried it out, what
    /// it reports about that may be how it was before.
    pub fn expect_change(&mut self, command: &CommandBody) {
        match command {
            CommandBody::SetAccessLevel { level } => {
                self.pending_access_level = Some(wire_access_level(*level));
            }
            CommandBody::SetPlanMode { enabled } => self.pending_plan_mode = Some(*enabled),
            CommandBody::SetModel { model } => {
                self.asked_models.push(AskedModel::Model(model.clone()));
                self.options.model_asked();
            }
            CommandBody::SetEffort { effort } => {
                self.asked_models.push(AskedModel::Effort(effort.clone()));
            }
            CommandBody::SetModelOption { option, value } => self.options.ask(AskedOption {
                option: option.clone(),
                value: value.clone(),
                instead_of: None,
            }),
            _ => {}
        }
    }

    /// Whether the Harness hasn't answered a change of model yet.
    fn awaits_model(&self) -> bool {
        let mut asked = self.asked_models.iter();
        asked.any(|asked| matches!(asked, AskedModel::Model(_)))
    }

    /// Whether the Harness hasn't answered a change of effort yet.
    fn awaits_effort(&self) -> bool {
        let mut asked = self.asked_models.iter();
        asked.any(|asked| matches!(asked, AskedModel::Effort(_)))
    }

    /// The Harness's name for the model that the process runs, as it last said.
    pub fn reported_model(&self) -> Option<&str> {
        self.reported_model
            .as_ref()
            .map(|(model, _)| model.as_str())
    }

    /// What is known of the process's model options.
    pub fn options(&self) -> &OptionsState {
        &self.options
    }

    /// Gives access to what is known of the process's model options, to change it.
    pub fn options_mut(&mut self) -> &mut OptionsState {
        &mut self.options
    }

    /// Records a Stead-initiated blocking question (such as pi project trust) as open.
    pub fn open_stead_question(&mut self, request_id: RequestId, item_id: ItemId) {
        self.open_requests.insert(
            request_id,
            OpenRequest {
                item_id,
                kind: OpenRequestKind::Question,
                blocking: true,
            },
        );
    }

    /// Records that an open approval or question was resolved by Steady, returning its Thread log
    /// item id if it was open.
    pub fn resolve_request(&mut self, request_id: &RequestId) -> Option<ItemId> {
        self.open_requests.remove(request_id).map(|req| req.item_id)
    }

    /// Whether an approval request or a blocking question is still waiting on the user.
    pub fn has_blocking_request(&self) -> bool {
        self.open_requests.values().any(|req| req.blocking)
    }

    /// Whether a question that the agent waits for is still open.
    pub fn has_blocking_question(&self) -> bool {
        let mut open = self.open_requests.values();
        open.any(|request| request.blocking && request.kind == OpenRequestKind::Question)
    }

    /// Whether any request (blocking or non-blocking) is still open.
    pub fn has_open_requests(&self) -> bool {
        !self.open_requests.is_empty()
    }

    /// Looks up the Harness scope for a Steady-assigned `SubagentId`.
    pub fn subagent_scope(&self, subagent_id: &SubagentId) -> Option<&SubagentScope> {
        self.scopes
            .iter()
            .find_map(|(scope, id)| (id == subagent_id).then_some(scope))
    }

    /// Whether the Subagent with this Harness scope is currently running.
    pub fn is_subagent_running(&self, scope: &SubagentScope) -> bool {
        self.subagents
            .get(scope)
            .is_some_and(TrackedSubagent::is_running)
    }

    /// What is currently known about this Thread's Background work.
    pub fn background_work(&self) -> &BackgroundWorkReport {
        &self.background_work
    }

    /// The Background work explicitly reported by the running Harness. Empty when Background work
    /// is [`BackgroundWorkReport::NotReported`].
    pub fn reported_background_work(&self) -> &[BackgroundWork] {
        self.background_entries()
    }

    /// Whether the running Harness explicitly reports non-empty Background work. Returns `false`
    /// when Background work is [`BackgroundWorkReport::NotReported`].
    pub fn has_reported_background_work(&self) -> bool {
        !self.background_entries().is_empty()
    }

    /// Records that the user asked to stop an entry of the Background work.
    pub fn background_work_stopped(&mut self, id: BackgroundWorkId) {
        self.stopped_work.push(id);
    }

    /// Whether the user asked to stop this entry of the Background work.
    pub fn is_work_stopped(&self, id: &BackgroundWorkId) -> bool {
        self.stopped_work.contains(id)
    }

    /// Whether the agent is to go on by itself if the process is lost with its Background work:
    /// because of an agent among it, or `any` of it, unless the user stopped that.
    pub fn loss_resumes(&self, any: bool) -> bool {
        let mut entries = self.background_entries().iter();
        entries.any(|entry| (any || is_background_agent(entry)) && !self.is_work_stopped(&entry.id))
    }

    /// Records that the last of the reported Background work ended.
    pub fn background_work_ended(&mut self, now: Timestamp) {
        self.work_ended_at = Some(now);
    }

    /// Until when the Harness may still start a Turn for Background work that has ended, unless
    /// it has started one since. Its process mustn't be replaced for something that can wait
    /// before that, or the agent never hears what came of the work.
    pub fn work_settles_at(&self) -> Option<Timestamp> {
        self.work_ended_at.map(|ended_at| after(ended_at, GRACE))
    }

    /// Whether what waits for the reported Background work to finish still has to wait at `now`.
    pub fn awaits_background_work(&self, now: Timestamp) -> bool {
        self.has_reported_background_work() || self.work_settles_at().is_some_and(|at| at > now)
    }

    /// Whether the Harness is known to have Background work. A Subagent that outlived the Turn
    /// that started it is some, also on a Harness that doesn't report it as such.
    pub fn has_background_work(&self) -> bool {
        !self.background_entries().is_empty() || self.has_earlier_turn_subagent()
    }

    /// Whether agents work in the background: Subagents, or anything else that isn't just a command
    /// or a monitor. A Subagent that outlived the Turn that started it is among them, also on a
    /// Harness that doesn't report it as such.
    pub fn has_background_agents(&self) -> bool {
        self.background_entries().iter().any(is_background_agent)
            || self.has_earlier_turn_subagent()
    }

    /// Whether a running Subagent has outlived the Turn that started it (either no visible Turn
    /// runs, or another visible Turn does).
    fn has_earlier_turn_subagent(&self) -> bool {
        let turn_id = self.visible_turn_id();
        let is_from_earlier = |subagent: &TrackedSubagent| {
            subagent.is_running() && (turn_id.is_none() || subagent.turn_id.as_ref() != turn_id)
        };
        self.subagents.values().any(is_from_earlier)
    }

    /// The commands and monitors that run in the background, as far as the Harness says.
    pub fn still_running(&self) -> StillRunning {
        let count = |kind| {
            let entries = self.background_entries().iter();
            entries.filter(|entry| entry.kind == kind).count()
        };
        StillRunning {
            commands: count(BackgroundWorkKind::Command),
            monitors: count(BackgroundWorkKind::Monitor),
        }
    }

    fn background_entries(&self) -> &[BackgroundWork] {
        match &self.background_work {
            BackgroundWorkReport::Reported { entries } => entries,
            BackgroundWorkReport::NotReported => &[],
        }
    }

    /// Whether a Turn is running.
    pub fn is_in_turn(&self) -> bool {
        self.turn_id.is_some()
    }

    /// Whether the currently running Turn was started by a user/owner message.
    pub fn is_owner_turn(&self) -> bool {
        // A scheduled resume's Turn is Stead's, also before the Harness has reported its start.
        !self.probe_owns_current_turn()
            && !self.is_stead_turn
            && matches!(self.turn_cause, None | Some(TurnCause::Message))
    }

    /// Whether an unscoped Turn-level event belongs to the tentative scheduled-resume probe rather
    /// than a visible non-probe Turn (such as `BackgroundWork`).
    fn probe_owns_current_turn(&self) -> bool {
        self.scheduled_resume
            .as_ref()
            .is_some_and(|probe| probe.in_turn || self.turn_id.is_none())
    }

    /// Whether the Harness has reached a usage limit since the last Turn started. While that Turn
    /// still runs, the Thread isn't `waiting_for_reset` yet.
    pub fn is_usage_limited(&self) -> bool {
        self.usage_limited
    }

    /// Whether a Turn is running, or an unscoped message has no Turn yet.
    pub fn is_working(&self) -> bool {
        self.turn_id.is_some() || self.is_message_waiting()
    }

    /// Whether a visible (non-probe) Turn is running, or an unscoped message has no Turn yet.
    pub fn is_working_visible(&self) -> bool {
        self.visible_turn_id().is_some() || self.is_message_waiting()
    }

    /// The M2 [`ThreadState`] implied by this mapping state.
    pub fn thread_state(&self) -> ThreadState {
        if self.has_blocking_request() {
            ThreadState::WaitingOnUser
        } else if self.is_working_visible() {
            ThreadState::Working
        } else if self.usage_limited {
            ThreadState::WaitingForReset
        } else if self.last_turn_interrupted {
            ThreadState::Interrupted
        } else {
            ThreadState::Idle
        }
    }

    /// Gives an unechoed scheduled resume the running Turn and remembers it so a later echo only
    /// anchors it. Returns the `SetTurn` entry for the caller to append or buffer.
    fn take_turn_for_unechoed_resume(
        &mut self,
        command_id: CommandId,
        item_id: ItemId,
    ) -> Option<MappedEntry> {
        self.awaits_opening = false;
        self.unechoed_resume = Some((command_id, item_id.clone()));
        let turn_id = self.turn_id.clone()?;
        Some(MappedEntry {
            turn_id: Some(turn_id.clone()),
            body: EntryBody::Patch {
                item_id,
                patch: Patch::SetTurn { turn_id },
            },
        })
    }

    /// Whether a message still has a Turn to come.
    fn is_turn_due(&self) -> bool {
        self.turn_due || self.is_message_waiting()
    }

    /// Whether an unscoped message has no Turn yet, which the Thread log shows too.
    fn is_message_waiting(&self) -> bool {
        !self.accepted.is_empty() || !self.echoed.is_empty()
    }
}

/// Maps one Harness event, other than a tool's result that had images. `new_id` supplies the Turn,
/// item and Subagent ids Steady assigns.
pub fn map_event(state: MappingState, event: &Event, new_id: impl FnMut() -> Ulid) -> Mapped {
    map_event_with_images(state, event, &[], new_id)
}

/// Maps one Harness event. `images` is what became of the images it had, if it is a tool's result:
/// [`store_tool_images`](crate::attachments::AttachmentFiles::store_tool_images) took them out.
pub fn map_event_with_images(
    state: MappingState,
    event: &Event,
    images: &[ToolAttachment],
    new_id: impl FnMut() -> Ulid,
) -> Mapped {
    let mut mapper = Mapper {
        state,
        event,
        images,
        origin: Origin::Live,
        new_id,
        entries: Vec::new(),
        session: None,
        updates: StateUpdates::default(),
    };
    mapper.map();
    Mapped {
        state: mapper.state,
        entries: mapper.entries,
        session: mapper.session,
        updates: mapper.updates,
    }
}

/// A notice of Steady's own about the running process, in the running Turn if there is one.
pub fn notice(
    state: &MappingState,
    level: log::NoticeLevel,
    text: String,
    id: Ulid,
) -> MappedEntry {
    let item = Item {
        id: ItemId::new(id.to_string()),
        turn_id: None,
        scope: None,
        session_index: state.session_index,
        anchor: None,
        origin: Origin::Live,
        rewound_by: None,
        resolution: None,
        kind: ItemKind::Notice { level, text },
    };
    let (item, _) = cut_new_item(item);
    MappedEntry {
        turn_id: state.visible_turn_id().cloned(),
        body: EntryBody::Create { item },
    }
}

/// Maps a batch of Harness events read from storage during external catch-up.
///
/// The Thread must be between Turns. Every created item gets [`Origin::External`], preceded by
/// one [`ItemKind::ExternalCatchUp`] divider item (with [`Origin::Live`]) if the batch produces
/// any log entries. Pending accepted messages and interrupt state on `state` are left untouched,
/// any `TurnFinished` arriving while no Turn is open is dropped, a `UserMessage` or assistant
/// activity without `TurnStarted` opens a Turn, `SessionSwitched` is ignored, and any Turn or
/// item left open at the end of the batch is settled so the Thread never stays working. `images`
/// is what became of the images that the events had.
pub fn map_external_events(
    state: MappingState,
    events: &[SessionEvent],
    images: &ToolImages,
    fallback_time: Timestamp,
    mut new_id: impl FnMut() -> Ulid,
) -> ExternalMapped {
    let marker_id = ItemId::new(new_id().to_string());
    let session_index = state.session_index;
    let mut mapped = map_stored_events(
        state,
        events,
        images,
        Origin::External,
        fallback_time,
        new_id,
    );
    if !mapped.entries.is_empty() {
        let marker = Item {
            id: marker_id,
            turn_id: None,
            scope: None,
            session_index,
            anchor: None,
            origin: Origin::Live,
            rewound_by: None,
            resolution: None,
            kind: ItemKind::ExternalCatchUp,
        };
        mapped.entries.insert(
            0,
            ExternalEntry {
                timestamp: fallback_time,
                turn_id: None,
                body: EntryBody::Create { item: marker },
            },
        );
    }
    mapped
}

/// Maps a batch of Harness events that Migration read from storage. It is like
/// [`map_external_events`], but every created item gets [`Origin::Migrated`], and there is no
/// divider before them. A Subagent that starts between Turns opens none.
pub fn map_migrated_events(
    state: MappingState,
    events: &[SessionEvent],
    images: &ToolImages,
    fallback_time: Timestamp,
    new_id: impl FnMut() -> Ulid,
) -> ExternalMapped {
    map_stored_events(
        state,
        events,
        images,
        Origin::Migrated,
        fallback_time,
        new_id,
    )
}

fn map_stored_events(
    mut state: MappingState,
    events: &[SessionEvent],
    images: &ToolImages,
    origin: Origin,
    fallback_time: Timestamp,
    mut new_id: impl FnMut() -> Ulid,
) -> ExternalMapped {
    // The Subagents that run belong to the Thread's own process, and end with it at the latest.
    let (running, ended) = std::mem::take(&mut state.subagents)
        .into_iter()
        .partition(|(_, subagent)| subagent.is_running());
    let mut ext_state = MappingState {
        session_index: state.session_index,
        scopes: std::mem::take(&mut state.scopes),
        subagents: ended,
        unrecognized: state.unrecognized,
        ..MappingState::default()
    };
    let mut entries = Vec::new();
    let mut last_anchor = None;

    for (at, session_event) in events.iter().enumerate() {
        let event = &session_event.event;
        if event.scope.is_none()
            && let Some(anchor) = &event.anchor
        {
            last_anchor = Some(anchor.clone());
        }
        let timestamp = session_event
            .timestamp
            .and_then(|ts| Timestamp::from_unix_millis(ts.unix_millis()))
            .unwrap_or(fallback_time);
        let mut mapper = Mapper {
            state: ext_state,
            event,
            images: images.of(at),
            origin,
            new_id: &mut new_id,
            entries: Vec::new(),
            session: None,
            updates: StateUpdates::default(),
        };
        mapper.map_external();
        ext_state = mapper.state;
        entries.extend(mapper.entries.into_iter().map(|entry| ExternalEntry {
            timestamp,
            turn_id: entry.turn_id,
            body: entry.body,
        }));
    }

    if ext_state.turn_id.is_some()
        || !ext_state.messages.is_empty()
        || !ext_state.reasoning.is_empty()
        || !ext_state.tool_calls.is_empty()
        || !ext_state.open_requests.is_empty()
        || ext_state
            .subagents
            .values()
            .any(TrackedSubagent::is_running)
    {
        let dummy = Event::new(EventKind::TurnStarted {
            cause: HarnessTurnCause::Message,
        });
        let mut mapper = Mapper {
            state: ext_state,
            event: &dummy,
            images: &[],
            origin,
            new_id: &mut new_id,
            entries: Vec::new(),
            session: None,
            updates: StateUpdates::default(),
        };
        mapper.close_open_items();
        if mapper.state.turn_id.is_some() {
            mapper.finish_turn(log::TurnOutcome::Failed);
        }
        ext_state = mapper.state;
        entries.extend(mapper.entries.into_iter().map(|entry| ExternalEntry {
            timestamp: fallback_time,
            turn_id: entry.turn_id,
            body: entry.body,
        }));
    }

    state.scopes = ext_state.scopes;
    state.subagents = ext_state.subagents;
    state.subagents.extend::<BTreeMap<_, _>>(running);
    state.unrecognized = ext_state.unrecognized;
    ExternalMapped {
        state,
        entries,
        last_anchor,
    }
}

/// Maps the end of the Harness's process, after everything it reported. It finishes what is
/// still open, cancels any still-open approvals and questions, clears live Background work, and
/// finishes a running Turn with `outcome`.
///
/// `kept` are the commands the next process will be sent. An accepted message that isn't one
/// of them, or one echoed since the last Turn, gets no Turn from the Harness any more. So all
/// of these get one here, which names each of them and ends at once with the same outcome. A
/// message that is kept gets no entry, and one that the Harness was asked to give back counts as
/// withdrawn. `problem` says why there was no process at all, and the Thread log tells the user.
pub fn process_ended(
    state: MappingState,
    outcome: log::TurnOutcome,
    kept: &BTreeSet<CommandId>,
    problem: Option<&str>,
    new_id: impl FnMut() -> Ulid,
) -> Mapped {
    let mut mapper = Mapper {
        state,
        // The Turn boundaries it writes are the Thread's own, with no scope or anchor.
        event: &Event::new(EventKind::TurnStarted {
            cause: HarnessTurnCause::Message,
        }),
        images: &[],
        origin: Origin::Live,
        new_id,
        entries: Vec::new(),
        session: None,
        updates: StateUpdates::default(),
    };
    mapper.end_process(outcome, kept, problem);
    Mapped {
        state: mapper.state,
        entries: mapper.entries,
        session: None,
        updates: mapper.updates,
    }
}

/// The mapping of one event while it is being built.
struct Mapper<'a, F> {
    state: MappingState,
    event: &'a Event,
    /// The images that the event had.
    images: &'a [ToolAttachment],
    origin: Origin,
    new_id: F,
    entries: Vec<MappedEntry>,
    session: Option<SessionUpdate>,
    updates: StateUpdates,
}

impl<F: FnMut() -> Ulid> Mapper<'_, F> {
    fn map(&mut self) {
        match &self.event.kind {
            EventKind::SessionStarted {
                session_id,
                harness_version,
                capabilities,
            } => {
                self.state.hides_reads = !capabilities.supports(Capability::ReportsSteerRead);
                self.session = Some(SessionUpdate {
                    native_session_id: session_id.clone(),
                    harness_version: harness_version.clone(),
                    capabilities: capabilities.clone(),
                });
            }
            EventKind::TurnStarted { cause } => self.start_turn(log_turn_cause(cause)),
            EventKind::TurnFinished { outcome } => {
                if self.finish_scheduled_resume_turn(outcome) {
                    return;
                }
                let mut outcome = self.outcome(outcome);
                if self.state.turn_usage_limited {
                    outcome = log::TurnOutcome::Failed;
                }
                self.settle_promoted_resume();
                // A request this Turn didn't use may still stop the one that is due.
                if matches!(outcome, log::TurnOutcome::Interrupted { .. })
                    || !self.state.is_turn_due()
                {
                    self.state.interrupt_requested = false;
                }
                if self.state.is_owner_turn() {
                    self.updates.owner_activity = true;
                }
                self.finish_turn(outcome);
            }
            EventKind::UserMessage {
                command_id,
                content,
            } => self.user_message(command_id.as_ref(), content),
            EventKind::AssistantMessageStarted { message_id } => {
                if !self.commit_probe_on_work() {
                    return;
                }
                if let Some(scope) = &self.event.scope
                    && let Some(tracked) = self.state.subagents.get_mut(scope)
                {
                    tracked.has_assistant_message = true;
                }
                let open = self.open_text(ItemKind::AssistantMessage {
                    text: String::new(),
                });
                self.state.messages.insert(message_id.clone(), open);
            }
            EventKind::AssistantTextDelta { message_id, delta } => {
                if self.suppresses_current_event() {
                    return;
                }
                let open = self.state.messages.get_mut(message_id);
                let patch = open.and_then(|open| open.append(delta));
                self.push_if_any(patch);
            }
            EventKind::AssistantMessageFinished { message_id } => {
                if self.suppresses_current_event() {
                    self.state.messages.remove(message_id);
                    return;
                }
                let open = self.state.messages.remove(message_id);
                self.finish_text(open);
            }
            EventKind::ReasoningStarted { reasoning_id } => {
                if !self.commit_probe_on_work() {
                    return;
                }
                let open = self.open_text(ItemKind::Reasoning {
                    text: String::new(),
                });
                self.state.reasoning.insert(reasoning_id.clone(), open);
            }
            EventKind::ReasoningDelta {
                reasoning_id,
                delta,
            } => {
                if self.suppresses_current_event() {
                    return;
                }
                let open = self.state.reasoning.get_mut(reasoning_id);
                let patch = open.and_then(|open| open.append(delta));
                self.push_if_any(patch);
            }
            EventKind::ReasoningFinished { reasoning_id } => {
                if self.suppresses_current_event() {
                    self.state.reasoning.remove(reasoning_id);
                    return;
                }
                let open = self.state.reasoning.remove(reasoning_id);
                self.finish_text(open);
            }
            EventKind::ToolCallStarted {
                call_id,
                tool_name,
                tool_kind,
                input,
                title,
            } => {
                if !self.commit_probe_on_work() {
                    return;
                }
                let kind = log_tool_kind(*tool_kind);
                let (item_id, budget) = self.create_open(ItemKind::ToolCall {
                    call_id: log::ToolCallId::new(call_id.as_str()),
                    tool_name: tool_name.clone(),
                    tool_kind: kind,
                    input: input.clone(),
                    title: title.clone(),
                    output: String::new(),
                    attachments: Vec::new(),
                    status: ItemStatus::InProgress,
                });
                let open = OpenToolCall {
                    item_id,
                    tool_name: tool_name.clone(),
                    tool_kind: kind,
                    has_output: false,
                    budget,
                };
                self.state.tool_calls.insert(call_id.clone(), open);
            }
            EventKind::ToolOutputDelta { call_id, delta } => {
                let open = self.state.tool_calls.get_mut(call_id);
                let patch = open.and_then(|open| open.append(delta));
                self.push_if_any(patch);
            }
            EventKind::ToolCallFinished {
                call_id,
                status,
                result,
                ..
            } => {
                if let Some(mut open) = self.state.tool_calls.remove(call_id) {
                    if !self.images.is_empty() {
                        let attachments = self.images.to_vec();
                        let item_id = open.item_id.clone();
                        self.patch(item_id, Patch::AddAttachments { attachments });
                    }
                    // The log keeps a call's result as its output, which streaming has
                    // already filled. Images without a text are no output.
                    let is_told = open.has_output || !self.images.is_empty();
                    if !is_told
                        && let Some(result) = result
                        && !result.is_null()
                    {
                        let patch = match result {
                            Value::String(text) => open.append(text),
                            other => open.append(&without_image_data(other).to_string()),
                        };
                        self.push_if_any(patch);
                    } else if let Some(result) = result
                        && *status != ToolCallStatus::Completed
                    {
                        // It may say why the call failed, which the streamed output may not.
                        tracing::debug!(
                            result = %without_image_data(result),
                            "left a failed tool call's result out of the log"
                        );
                    }
                    let status = match status {
                        ToolCallStatus::Completed => ItemStatus::Completed,
                        _ => ItemStatus::Failed,
                    };
                    self.set_status(open.item_id, status);
                }
            }
            EventKind::ApprovalRequested {
                request_id,
                call_id,
                title,
                reason,
                input,
                options,
            } => {
                if !self.commit_probe_on_work() {
                    return;
                }
                if self.state.open_requests.contains_key(request_id) {
                    return;
                }
                let (tool_name, tool_kind) = call_id
                    .as_ref()
                    .and_then(|id| self.state.tool_calls.get(id))
                    .map(|open| (open.tool_name.clone(), open.tool_kind))
                    .unwrap_or_else(|| (String::new(), log::ToolKind::Other));
                let log_options: Vec<log::ApprovalOption> =
                    options.iter().map(log_approval_option).collect();
                let can_always_allow = log_options
                    .iter()
                    .any(|option| option.kind == log::ApprovalOptionKind::AllowAlways);
                let item_id = self.create(ItemKind::ApprovalRequest {
                    request_id: HarnessRequestId::new(request_id.as_str()),
                    call_id: call_id.as_ref().map(|id| log::ToolCallId::new(id.as_str())),
                    tool_name,
                    tool_kind,
                    input: input.clone(),
                    title: title.clone(),
                    can_always_allow,
                    reason: reason.clone(),
                    options: log_options,
                });
                self.state.open_requests.insert(
                    request_id.clone(),
                    OpenRequest {
                        item_id: item_id.clone(),
                        kind: OpenRequestKind::Approval,
                        blocking: true,
                    },
                );
                self.updates.requests.push(RequestChange::Opened {
                    request: OpenedRequest::Approval {
                        request_id: request_id.clone(),
                        item_id,
                        options: options.clone(),
                    },
                });
            }
            EventKind::QuestionAsked {
                request_id,
                call_id: _,
                questions,
                blocking,
            } => {
                if !self.commit_probe_on_work() {
                    return;
                }
                if self.state.open_requests.contains_key(request_id) {
                    return;
                }
                let prompts = questions.iter().map(log_question_prompt).collect();
                let item_id = self.create(ItemKind::Question {
                    request_id: HarnessRequestId::new(request_id.as_str()),
                    prompts,
                    blocking: *blocking,
                });
                self.state.open_requests.insert(
                    request_id.clone(),
                    OpenRequest {
                        item_id: item_id.clone(),
                        kind: OpenRequestKind::Question,
                        blocking: *blocking,
                    },
                );
                self.updates.requests.push(RequestChange::Opened {
                    request: OpenedRequest::Question {
                        request_id: request_id.clone(),
                        item_id,
                        blocking: *blocking,
                        questions: questions.clone(),
                    },
                });
            }
            EventKind::RequestWithdrawn { request_id } => {
                if let Some(open) = self.state.open_requests.remove(request_id) {
                    self.resolve_cancelled(open);
                    self.updates.requests.push(RequestChange::Withdrawn {
                        request_id: request_id.clone(),
                    });
                }
            }
            EventKind::SubagentStarted {
                subagent,
                call_id,
                description,
                agent_type: _,
                prompt,
            } => {
                if !self.commit_probe_on_work() {
                    return;
                }
                self.start_subagent(subagent, call_id.as_ref(), description, prompt.as_deref());
            }
            EventKind::SubagentFinished {
                subagent,
                outcome,
                result,
            } => self.finish_subagent(subagent, outcome, result.as_deref()),
            EventKind::PlanUpdated { plan } => {
                if !self.commit_probe_on_work() {
                    return;
                }
                let text = plan_markdown(plan);
                let scope = self.event.scope.as_ref();
                if let Some(item_id) = self.state.live.plans.get(scope).cloned() {
                    self.patch(item_id, cut_patch(Patch::SetPlan { text }));
                } else {
                    let item_id = self.create(ItemKind::Plan { text });
                    self.state.live.plans.set(scope, item_id);
                }
            }
            EventKind::TodoUpdated { items } => {
                if !self.commit_probe_on_work() {
                    return;
                }
                let todos: Vec<Todo> = items.iter().map(log_todo).collect();
                let scope = self.event.scope.as_ref();
                if let Some(item_id) = self.state.live.todos.get(scope).cloned() {
                    self.patch(item_id, cut_patch(Patch::SetTodos { todos }));
                } else {
                    let item_id = self.create(ItemKind::TodoList { todos });
                    self.state.live.todos.set(scope, item_id);
                }
            }
            EventKind::ContextUsage {
                used_tokens,
                window_tokens,
            } => {
                if self.suppresses_current_event() {
                    return;
                }
                let scope = self.event.scope.as_ref();
                if let Some(item_id) = self.state.live.context_usage.get(scope).cloned() {
                    self.patch(
                        item_id,
                        Patch::SetContextUsage {
                            used_tokens: *used_tokens,
                            window_tokens: *window_tokens,
                        },
                    );
                } else {
                    let item_id = self.create(ItemKind::ContextUsage {
                        used_tokens: *used_tokens,
                        window_tokens: *window_tokens,
                    });
                    self.state.live.context_usage.set(scope, item_id);
                }
            }
            EventKind::UsageLimit { limit, resets_at } => {
                let belongs_to_probe =
                    self.event.scope.is_none() && self.state.probe_owns_current_turn();
                let updates_thread = self.event.scope.is_none() && !belongs_to_probe;
                let update = UsageLimitUpdate {
                    limit: limit.clone(),
                    resets_at: resets_at
                        .and_then(|ts| Timestamp::from_unix_millis(ts.unix_millis())),
                    updates_thread,
                };
                if belongs_to_probe {
                    if !self.state.is_scheduled_resume_cancelled() {
                        self.state.usage_limited = true;
                    }
                    if let Some(probe) = &mut self.state.scheduled_resume {
                        probe.refused = true;
                        probe.refusal = Some(update.clone());
                        probe.buffered.clear();
                    }
                } else if updates_thread {
                    self.state.usage_limited = true;
                    self.state.turn_usage_limited = self.state.turn_id.is_some();
                }
                self.updates.usage_limit = Some(update);
            }
            EventKind::RateLimits { windows } => {
                if self.event.scope.is_none() && !windows.is_empty() {
                    self.updates.rate_limits = Some(windows.clone());
                }
            }
            EventKind::TitleChanged { title } => {
                if self.event.scope.is_none()
                    && !self.state.is_stead_turn
                    && !self.state.last_turn_was_stead
                    && !self.state.is_stead_message_waiting()
                    && !title.trim().is_empty()
                {
                    self.updates.title = Some(title.clone());
                }
            }
            EventKind::SuggestedReply { text } => {
                if self.event.scope.is_none()
                    && !self.state.is_working()
                    && !self.state.has_scheduled_resume()
                    && !text.trim().is_empty()
                {
                    self.updates.suggested_reply = Some(text.clone());
                }
            }
            EventKind::ModeChanged {
                access_level,
                plan_mode,
            } => {
                if self.event.scope.is_some() {
                    return;
                }
                self.change_mode(access_level.map(wire_access_level), *plan_mode);
            }
            EventKind::ModelChanged { model, effort } => {
                if let Some(scope) = &self.event.scope {
                    self.set_subagent_model(scope, model);
                    return;
                }
                self.change_model(model, effort.as_ref());
            }
            EventKind::CommandsChanged { commands } => {
                if self.event.scope.is_none() {
                    self.updates.commands = Some(commands.iter().map(wire_command).collect());
                }
            }
            EventKind::ModelsChanged {
                models,
                default_model,
            } => {
                if self.event.scope.is_none() {
                    self.updates.models = Some(ModelsUpdate {
                        models: models.clone(),
                        default_model: default_model.clone(),
                    });
                }
            }
            EventKind::ModelOptionsChanged { options } => {
                // Until the Harness has answered a change of model, nobody knows which model they are
                // of. The report after the answer is the new one's.
                if self.event.scope.is_none() {
                    let is_current = !self.state.awaits_model();
                    let update = self.state.options.take_report(options, is_current);
                    self.updates.model_options = update;
                }
            }
            EventKind::ModelOptionRefused { option } => {
                if self.event.scope.is_none() {
                    self.state.options.change_refused(option);
                }
            }
            EventKind::BackgroundWorkChanged { report } => {
                if self.event.scope.is_none() {
                    let report = wire_background_work_report(report);
                    self.state.background_work = report.clone();
                    let mut stopped = std::mem::take(&mut self.state.stopped_work);
                    let entries = self.state.background_entries();
                    stopped.retain(|id| entries.iter().any(|entry| entry.id == *id));
                    self.state.stopped_work = stopped;
                    self.updates.background_work = Some(report);
                }
            }
            EventKind::Notice { level, text } => {
                if self.suppresses_current_event() {
                    return;
                }
                self.create(ItemKind::Notice {
                    level: log_notice_level(*level),
                    text: text.clone(),
                });
            }
            EventKind::McpServerRejected { reason, .. } => {
                if self.event.scope.is_none() && !self.suppresses_current_event() {
                    self.updates.mcp_rejected = Some(reason.clone());
                }
            }
            EventKind::Compacted | EventKind::PromptInstructionsDelivered { .. } => {}
            // The session a Fork starts in is the one the Thread has already.
            EventKind::SessionSwitched {
                cause: SwitchCause::Fork,
                ..
            } => {}
            EventKind::SessionSwitched { cause, .. } => {
                if *cause == SwitchCause::FreshSession {
                    self.state.pending_fresh_session = false;
                }
                self.state.session_index += 1;
                self.state.live = LiveItems::default();
            }
            EventKind::Unrecognized { wire_type, raw } => {
                self.state.unrecognized += 1;
                tracing::warn!(?wire_type, "unrecognized Harness message");
                tracing::debug!(raw = %loggable(raw), "the unrecognized Harness message");
            }
            EventKind::SteerWithdrawalFinished { steer, outcome } => {
                self.updates.withdrawal_settled = true;
                match outcome {
                    WithdrawalOutcome::Withdrawn => {
                        if self
                            .state
                            .scheduled_resume
                            .as_ref()
                            .is_some_and(|probe| probe.command_id == *steer)
                        {
                            let probe = self.state.scheduled_resume.take().expect("checked above");
                            self.settle_suppressed_probe(probe);
                            return;
                        }
                        self.end_withdrawn(steer);
                    }
                    WithdrawalOutcome::AlreadyRead => {
                        if self.state.accepted.contains_key(steer) {
                            let state = WithdrawalState::TooLate;
                            self.state.withdrawals.insert(steer.clone(), state);
                        }
                    }
                }
            }
            EventKind::MessageRefused { command } => self.send_again(command),
            EventKind::TurnUsage {
                input_tokens,
                cache_read_tokens,
                cache_write_tokens,
                output_tokens,
                model,
                cost,
                speed,
            } => {
                if self.event.scope.is_none() && !self.suppresses_current_event() {
                    self.updates.turn_usage = Some(TurnUsageUpdate {
                        turn_id: self.state.turn_id.clone(),
                        input_tokens: *input_tokens,
                        cache_read_tokens: *cache_read_tokens,
                        cache_write_tokens: *cache_write_tokens,
                        output_tokens: *output_tokens,
                        model: model.clone(),
                        cost: cost.clone(),
                        speed: speed.clone(),
                    });
                }
            }
            kind => {
                tracing::warn!("a Harness event with no mapping");
                tracing::debug!(?kind, "the Harness event with no mapping");
            }
        }
    }

    fn map_external(&mut self) {
        match &self.event.kind {
            // Never change session metadata or follow a session switch from external storage.
            EventKind::SessionStarted { .. }
            | EventKind::SessionSwitched { .. }
            | EventKind::ModeChanged { .. }
            | EventKind::ModelChanged { .. }
            | EventKind::ModelOptionsChanged { .. }
            | EventKind::CommandsChanged { .. }
            | EventKind::ModelsChanged { .. }
            | EventKind::BackgroundWorkChanged { .. }
            | EventKind::TitleChanged { .. }
            | EventKind::SuggestedReply { .. }
            | EventKind::UsageLimit { .. }
            | EventKind::RateLimits { .. }
            | EventKind::TurnUsage { .. }
            | EventKind::McpServerRejected { .. }
            | EventKind::Compacted
            | EventKind::PromptInstructionsDelivered { .. } => {}
            EventKind::TurnStarted { cause } => {
                if self.state.turn_id.is_some() {
                    self.close_open_items();
                    self.finish_synthetic_turn(log::TurnOutcome::Failed);
                }
                self.start_turn(log_turn_cause(cause));
            }
            EventKind::TurnFinished { outcome } => {
                if self.state.turn_id.is_none() {
                    return;
                }
                self.close_open_items();
                let outcome = match outcome {
                    TurnOutcome::Completed => log::TurnOutcome::Completed,
                    _ => log::TurnOutcome::Failed,
                };
                self.finish_turn(outcome);
            }
            EventKind::UserMessage { content, .. } => {
                if self.event.scope.is_none() && self.state.turn_id.is_none() {
                    self.start_turn(TurnCause::Message);
                }
                self.user_message(None, content);
            }
            EventKind::AssistantMessageStarted { .. }
            | EventKind::ReasoningStarted { .. }
            | EventKind::ToolCallStarted { .. }
            | EventKind::SubagentStarted { .. }
            | EventKind::PlanUpdated { .. }
            | EventKind::TodoUpdated { .. } => {
                let starts_no_turn = self.origin == Origin::Migrated
                    && matches!(self.event.kind, EventKind::SubagentStarted { .. });
                if self.event.scope.is_none() && self.state.turn_id.is_none() && !starts_no_turn {
                    self.start_turn(TurnCause::Message);
                }
                self.map();
            }
            _ => self.map(),
        }
    }

    /// Works out what a `mode_changed` changes about the Thread.
    ///
    /// The first report of a process is how it started, before it did what Steady had asked for.
    /// A later one that confirms one of two changes that Steady asked for says nothing yet about
    /// the other. Any other report is what the Harness settled on, whatever it was asked for: it
    /// can refuse a change, and then says again what holds.
    fn change_mode(&mut self, access_level: Option<AccessLevel>, plan_mode: bool) {
        let before = self.state.reported_mode.replace((access_level, plan_mode));
        let pending_level = self.state.pending_access_level;
        let pending_plan = self.state.pending_plan_mode;
        let confirms_level = pending_level.is_some() && access_level == pending_level;
        let confirms_plan = pending_plan == Some(plan_mode);
        let may_be_early = before.is_none() || confirms_level || confirms_plan;
        let awaits_level = may_be_early && pending_level.is_some() && !confirms_level;
        let awaits_plan = may_be_early && pending_plan.is_some() && !confirms_plan;
        if !awaits_level {
            self.state.pending_access_level = None;
        }
        if !awaits_plan {
            self.state.pending_plan_mode = None;
        }
        let update = ModeUpdate {
            access_level: access_level.filter(|_| !awaits_level),
            plan_mode: (!awaits_plan).then_some(plan_mode),
        };
        if update.access_level.is_some() || update.plan_mode.is_some() {
            self.updates.mode = Some(update);
        }
    }

    /// Works out what a `model_changed` changes about the Thread.
    ///
    /// A Harness reports the full name of the model it runs, and the Thread may name it by an
    /// alias, or leave it to the Harness. So the first report of a process only says what that
    /// came to. While a change that Steady asked for has no answer, what the Harness says of it may
    /// be how it was before. Any other change is the Harness's own.
    fn change_model(&mut self, model: &str, effort: Option<&String>) {
        let was_model_asked = self.state.awaits_model();
        let was_effort_asked = self.state.awaits_effort();
        let reported = (model.to_owned(), effort.cloned());
        let before = self.state.reported_model.replace(reported);
        // While a change of model has no answer, even the first name can be that of the next one.
        let is_other = match &before {
            Some((old, _)) => old != model,
            None => was_model_asked,
        };
        self.answer_model(model, effort, before.is_none(), is_other);
        let Some((old_model, old_effort)) = before else {
            return;
        };
        let new_model = (!was_model_asked && old_model != model).then(|| model.to_owned());
        let new_effort =
            (!was_effort_asked && old_effort.as_ref() != effort).then(|| effort.cloned());
        if new_model.is_some() || new_effort.is_some() {
            self.updates.model = Some(ModelUpdate {
                model: new_model,
                effort: new_effort,
            });
        }
    }

    /// Takes out the changes that a `model_changed` answers, the `is_first` of its process or not.
    /// `is_other` says whether it can name another model than the one before.
    fn answer_model(
        &mut self,
        model: &str,
        effort: Option<&String>,
        is_first: bool,
        is_other: bool,
    ) {
        let MappingState {
            asked_models: asked,
            options,
            ..
        } = &mut self.state;
        if options.has_report() {
            // Such a Harness answers each change once and in order. The name can't tell which one
            // it is: a refused model leaves the last one, and an alias has another name.
            let is_model = |asked: &AskedModel| matches!(asked, AskedModel::Model(_));
            let kind = if asked.is_empty() {
                ModelChangeKind::Unsolicited
            } else if is_model(&asked.remove(0)) {
                ModelChangeKind::SetModel
            } else {
                ModelChangeKind::SetEffort {
                    awaits_model: asked.iter().any(is_model),
                }
            };
            options.model_named(is_other, kind);
        } else if is_first {
            // It can be how the process started, unless it says what was asked for last.
            let (mut is_model, mut is_effort) = (false, false);
            for asked in asked.iter() {
                match asked {
                    AskedModel::Model(asked) => is_model = asked == model,
                    AskedModel::Effort(asked) => is_effort = Some(asked) == effort,
                }
            }
            asked.retain(|asked| match asked {
                AskedModel::Model(_) => !is_model,
                AskedModel::Effort(_) => !is_effort,
            });
        } else {
            // No other is sure to answer each change.
            asked.clear();
        }
    }

    fn start_subagent(
        &mut self,
        subagent: &SubagentScope,
        call_id: Option<&ToolCallId>,
        description: &str,
        prompt: Option<&str>,
    ) {
        let prompt = prompt.filter(|text| !text.trim().is_empty());
        let subagent_id = self.subagent(subagent);
        let mut harness_ids = vec![HarnessSubagentId::new(subagent.as_str())];
        if let Some(call_id) = call_id
            && call_id.as_str() != subagent.as_str()
        {
            harness_ids.push(HarnessSubagentId::new(call_id.as_str()));
        }
        // One that was given more work goes on in the item it has, whose ULID says when it first
        // started.
        if let Some(tracked) = self.state.subagents.get_mut(subagent) {
            tracked.status = ItemStatus::InProgress;
            tracked.has_assistant_message = false;
            let mut is_changed = false;
            for id in harness_ids {
                if !tracked.harness_ids.contains(&id) {
                    tracked.harness_ids.push(id);
                    is_changed = true;
                }
            }
            if !description.is_empty() && tracked.description != description {
                description.clone_into(&mut tracked.description);
                is_changed = true;
            }
            if let Some(prompt) = prompt
                && tracked.prompt.as_deref() != Some(prompt)
            {
                tracked.prompt = Some(prompt.to_owned());
                is_changed = true;
            }
            if is_changed {
                self.replace_subagent_item(subagent);
            } else {
                let item_id = tracked.item_id.clone();
                self.set_status(item_id, ItemStatus::InProgress);
            }
            return;
        }
        let parent = self.event.scope.as_ref().map(|scope| self.subagent(scope));
        let item_id = self.create(ItemKind::SubagentStarted {
            subagent_id,
            description: description.to_owned(),
            harness_ids: harness_ids.clone(),
            model: None,
            prompt: prompt.map(str::to_owned),
            status: ItemStatus::InProgress,
        });
        self.state.subagents.insert(
            subagent.clone(),
            TrackedSubagent {
                item_id,
                description: description.to_owned(),
                harness_ids,
                model: None,
                prompt: prompt.map(str::to_owned),
                parent,
                turn_id: self.state.visible_turn_id().cloned(),
                session_index: self.state.session_index,
                anchor: self.event.anchor.as_ref().map(harness_anchor),
                status: ItemStatus::InProgress,
                has_assistant_message: false,
            },
        );
    }

    fn set_subagent_model(&mut self, subagent: &SubagentScope, model: &str) {
        let Some(tracked) = self.state.subagents.get_mut(subagent) else {
            return;
        };
        if tracked.model.as_deref() != Some(model) {
            tracked.model = Some(model.to_owned());
            self.replace_subagent_item(subagent);
        }
    }

    /// Creates a Subagent's item again, with the same id and in the same Turn, to change what no
    /// patch can.
    fn replace_subagent_item(&mut self, subagent: &SubagentScope) {
        let subagent_id = self.subagent(subagent);
        let tracked = &self.state.subagents[subagent];
        let item = Item {
            id: tracked.item_id.clone(),
            turn_id: None,
            scope: tracked.parent.clone(),
            session_index: tracked.session_index,
            anchor: tracked.anchor.clone(),
            origin: self.origin,
            rewound_by: None,
            resolution: None,
            kind: ItemKind::SubagentStarted {
                subagent_id,
                description: tracked.description.clone(),
                harness_ids: tracked.harness_ids.clone(),
                model: tracked.model.clone(),
                prompt: tracked.prompt.clone(),
                status: tracked.status,
            },
        };
        self.entries.push(MappedEntry {
            turn_id: tracked.turn_id.clone(),
            body: EntryBody::Create {
                item: cut_new_item(item).0,
            },
        });
    }

    fn finish_subagent(
        &mut self,
        subagent: &SubagentScope,
        outcome: &SubagentOutcome,
        result: Option<&str>,
    ) {
        let Some(tracked) = self.state.subagents.get_mut(subagent) else {
            return;
        };
        let status = match outcome {
            SubagentOutcome::Completed => ItemStatus::Completed,
            SubagentOutcome::Stopped => ItemStatus::Stopped,
            _ if self.state.stopping => ItemStatus::Stopped,
            _ => ItemStatus::Failed,
        };
        tracked.status = status;
        let item_id = tracked.item_id.clone();
        let needs_result_message =
            !tracked.has_assistant_message && result.is_some_and(|text| !text.trim().is_empty());
        if needs_result_message {
            tracked.has_assistant_message = true;
        }
        if needs_result_message && let Some(text) = result {
            let scope = Some(self.subagent(subagent));
            let msg_id = ItemId::new(self.id());
            let item = Item {
                id: msg_id.clone(),
                turn_id: None,
                scope,
                session_index: self.state.session_index,
                anchor: None,
                origin: self.origin,
                rewound_by: None,
                resolution: None,
                kind: ItemKind::AssistantMessage {
                    text: text.to_owned(),
                },
            };
            let (item, _) = cut_new_item(item);
            self.push_direct(EntryBody::Create { item });
            self.push_direct(EntryBody::Patch {
                item_id: msg_id,
                patch: Patch::SetStatus {
                    status: ItemStatus::Completed,
                },
            });
        }
        self.push_direct(EntryBody::Patch {
            item_id,
            patch: Patch::SetStatus { status },
        });
    }

    fn close_open_items(&mut self) {
        let messages = std::mem::take(&mut self.state.messages).into_values();
        let reasoning = std::mem::take(&mut self.state.reasoning).into_values();
        for open in messages.chain(reasoning) {
            self.push_direct(EntryBody::Patch {
                item_id: open.item_id,
                patch: Patch::SetStatus {
                    status: ItemStatus::Completed,
                },
            });
        }
        for open in std::mem::take(&mut self.state.tool_calls).into_values() {
            self.push_direct(EntryBody::Patch {
                item_id: open.item_id,
                patch: Patch::SetStatus {
                    status: ItemStatus::Failed,
                },
            });
        }
        let status = if self.state.stopping {
            ItemStatus::Stopped
        } else {
            ItemStatus::Failed
        };
        let running_subagents: Vec<ItemId> = self
            .state
            .subagents
            .values_mut()
            .filter_map(|tracked| {
                if tracked.is_running() {
                    tracked.status = status;
                    Some(tracked.item_id.clone())
                } else {
                    None
                }
            })
            .collect();
        for item_id in running_subagents {
            self.push_direct(EntryBody::Patch {
                item_id,
                patch: Patch::SetStatus { status },
            });
        }
        for (request_id, open) in std::mem::take(&mut self.state.open_requests) {
            self.resolve_cancelled(open);
            self.updates
                .requests
                .push(RequestChange::Cancelled { request_id });
        }
    }

    fn resolve_cancelled(&mut self, open: OpenRequest) {
        let answer = match open.kind {
            OpenRequestKind::Approval => serde_json::to_value(ApprovalAnswer {
                decision: ApprovalDecision::Cancelled,
                option_id: None,
                message: None,
            })
            .expect("ApprovalAnswer serializes"),
            OpenRequestKind::Question => {
                serde_json::to_value(QuestionAnswer::Cancelled).expect("QuestionAnswer serializes")
            }
        };
        let resolution = Resolution {
            answer,
            device_id: None,
            thread_id: None,
        };
        self.push_direct(EntryBody::Patch {
            item_id: open.item_id,
            patch: Patch::Resolve { resolution },
        });
    }

    fn start_turn(&mut self, cause: TurnCause) {
        self.state.turn_usage_limited = false;
        self.state.work_ended_at = None;
        if !matches!(cause, TurnCause::BackgroundWork { .. })
            && let Some(probe) = &mut self.state.scheduled_resume
        {
            probe.in_turn = true;
            let probe_echoed = probe.echoed;
            let probe_item = probe.item_id.clone();
            let probe_suppressed = probe.refused || probe.cancelled;
            let needs_interrupt = probe.cancelled && std::mem::take(&mut probe.needs_interrupt);
            self.state.turn_due = false;
            self.state.last_turn_interrupted = false;
            self.state.live.clear_root();
            self.state.is_stead_turn = true;
            self.state.turn_cause = Some(cause.clone());
            self.state.turn_id = Some(TurnId::new(self.id()));
            self.state.awaits_opening =
                cause.is_message() && !probe_echoed && self.state.echoed.is_empty();
            if !probe_suppressed {
                self.create(ItemKind::TurnStarted { cause });
                if probe_echoed {
                    self.set_turn(probe_item);
                }
                for item_id in std::mem::take(&mut self.state.echoed) {
                    self.set_turn(item_id);
                }
            } else if needs_interrupt {
                self.updates.interrupt_cancelled_probe = true;
            }
            return;
        }
        self.state.turn_due = false;
        self.state.usage_limited = false;
        self.state.last_turn_interrupted = false;
        self.state.live = LiveItems::default();
        self.state.is_stead_turn = cause.is_message() && self.state.is_stead_message_waiting();
        if cause.is_message() && !self.state.is_stead_turn {
            self.state.last_turn_was_stead = false;
            self.updates.owner_activity = true;
        }
        self.state.turn_cause = Some(cause.clone());
        self.state.turn_id = Some(TurnId::new(self.id()));
        self.state.awaits_opening = cause.is_message() && self.state.echoed.is_empty();
        self.create(ItemKind::TurnStarted { cause });
        for item_id in std::mem::take(&mut self.state.echoed) {
            self.set_turn(item_id);
        }
    }

    /// Whether the current event belongs to the main Thread and should be dropped because its
    /// scheduled-resume probe was already refused or cancelled. Scoped Subagent events and
    /// non-probe (`BackgroundWork`) Turns are never suppressed by the main probe.
    fn suppresses_current_event(&self) -> bool {
        self.event.scope.is_none()
            && self.state.probe_owns_current_turn()
            && self.state.is_scheduled_resume_suppressed()
    }

    /// Commits a tentative scheduled-resume probe once real unscoped model work starts. Returns
    /// `false` when the probe was already refused or cancelled so the caller drops the work
    /// silently. Scoped background Subagent events and non-probe (`BackgroundWork`) Turns never
    /// commit or get dropped by the main probe.
    fn commit_probe_on_work(&mut self) -> bool {
        if self.event.scope.is_some() {
            return true;
        }
        let Some(probe) = &self.state.scheduled_resume else {
            return true;
        };
        if !probe.in_turn {
            return true;
        }
        if probe.refused || probe.cancelled {
            return false;
        }
        let probe = self.state.scheduled_resume.take().expect("checked above");
        self.commit_probe(probe);
        self.updates.scheduled_resume = Some(ScheduledResumeEvent::Resumed);
        true
    }

    /// Writes what a scheduled resume held back, once a Turn has taken its message, has worked on
    /// it or is about to end. A message that the Harness hasn't echoed gets the Turn here, and an
    /// echo that still comes only anchors it.
    fn commit_probe(&mut self, probe: ScheduledResumeProbe) {
        self.updates.read_from_stead.push(probe.item_id.clone());
        self.entries.extend(probe.buffered);
        if !probe.echoed
            && let Some(entry) = self
                .state
                .take_turn_for_unechoed_resume(probe.command_id, probe.item_id)
        {
            self.entries.push(entry);
        }
        self.state.usage_limited = false;
    }

    /// Clears only the ephemeral root Turn state left behind by an uncommitted scheduled-resume
    /// probe, leaving any running background Subagent items, tool calls, messages, and open
    /// requests intact.
    fn clear_probe_turn_state(&mut self) {
        self.state.unconfirmed.clear();
        self.state.live.clear_root();
        self.state.turn_id = None;
        self.state.turn_cause = None;
        self.state.last_turn_was_stead = self.state.is_stead_turn;
        self.state.is_stead_turn = false;
        self.state.turn_usage_limited = false;
        self.state.interrupt_requested = false;
    }

    /// Discards a cancelled (or withdrawn) probe silently, withdrawing its outbox command and
    /// clearing its Turn state if it owned the open Turn.
    fn discard_cancelled_probe(&mut self, probe: ScheduledResumeProbe) {
        self.updates.withdrawn.push(probe.command_id);
        self.updates.unread_from_stead.push(probe.item_id);
        if probe.in_turn {
            self.clear_probe_turn_state();
        }
    }

    /// Settles a suppressed (refused or cancelled) probe that has ended or been withdrawn.
    fn settle_suppressed_probe(&mut self, probe: ScheduledResumeProbe) {
        if probe.refused && !probe.cancelled {
            self.settle_refused_probe(probe);
        } else {
            self.discard_cancelled_probe(probe);
        }
    }

    /// Settles a refused scheduled-resume probe silently, keeping the Thread in
    /// `waiting_for_reset` and surfacing the refusal to `ingest`.
    fn settle_refused_probe(&mut self, probe: ScheduledResumeProbe) {
        self.updates.withdrawn.push(probe.command_id);
        self.updates.unread_from_stead.push(probe.item_id);
        if probe.in_turn {
            self.clear_probe_turn_state();
        }
        self.state.usage_limited = true;
        let refusal = probe.refusal.unwrap_or(UsageLimitUpdate {
            limit: None,
            resets_at: None,
            updates_thread: false,
        });
        self.updates.scheduled_resume = Some(ScheduledResumeEvent::UsageLimited {
            limit: refusal.limit,
            resets_at: refusal.resets_at,
        });
    }

    /// Settles `TurnFinished` when a tentative scheduled-resume probe owns the Turn (or no
    /// non-probe Turn is open). Returns `true` if handled.
    fn finish_scheduled_resume_turn(&mut self, outcome: &TurnOutcome) -> bool {
        if !self.state.probe_owns_current_turn() {
            return false;
        }
        if self.state.is_scheduled_resume_suppressed() {
            let probe = self.state.scheduled_resume.take().expect("checked above");
            self.settle_suppressed_probe(probe);
            return true;
        }
        // The Harness reported only the end of the Turn, and the message needs one all the same.
        if self.state.turn_id.is_none() {
            self.start_turn(TurnCause::Message);
        }
        let probe = self.state.scheduled_resume.take().expect("checked above");
        self.state.live.clear_root();
        let log_outcome = self.outcome(outcome);
        self.commit_probe(probe);
        if matches!(log_outcome, log::TurnOutcome::Interrupted { .. }) || !self.state.is_turn_due()
        {
            self.state.interrupt_requested = false;
        }
        self.finish_turn(log_outcome);
        self.updates.scheduled_resume = Some(match log_outcome {
            log::TurnOutcome::Completed => ScheduledResumeEvent::Resumed,
            _ => ScheduledResumeEvent::Failed,
        });
        true
    }

    /// Gives a scheduled resume promoted before its Turn started the Turn that opened for it, if
    /// that Turn ended without echoing the message.
    fn settle_promoted_resume(&mut self) {
        if self.state.is_stead_turn
            && self.state.awaits_opening
            && let Some(cmd_id) = self.state.promoted_before_turn.take()
            && let Some(item_id) = self.state.accepted.remove(&cmd_id)
        {
            self.updates.withdrawal_settled |= self.state.withdrawals.remove(&cmd_id).is_some();
            if let Some(entry) = self.state.take_turn_for_unechoed_resume(cmd_id, item_id) {
                self.entries.push(entry);
            }
            self.state.turn_due = !self.state.accepted.is_empty();
        }
    }

    fn finish_turn(&mut self, outcome: log::TurnOutcome) {
        for item_id in std::mem::take(&mut self.state.unconfirmed) {
            self.set_turn(item_id);
        }
        self.create(ItemKind::TurnFinished { outcome });
        self.state.turn_id = None;
        self.state.turn_cause = None;
        self.state.last_turn_was_stead = self.state.is_stead_turn;
        self.state.is_stead_turn = false;
        self.state.turn_usage_limited = false;
        self.state.live = LiveItems::default();
        self.state.last_turn_interrupted = matches!(outcome, log::TurnOutcome::Interrupted { .. });
        if self.state.has_uncancelled_scheduled_resume() {
            // A non-probe Turn (e.g. `BackgroundWork`) finished while an uncancelled probe is
            // still armed in `outbox`; keep the Thread `waiting_for_reset` until the probe runs.
            self.state.usage_limited = true;
        }
    }

    /// Closes an unclosed Turn with no scope or anchor so an incoming event's anchor isn't
    /// stamped onto the previous Turn's synthetic end.
    fn finish_synthetic_turn(&mut self, outcome: log::TurnOutcome) {
        let item = Item {
            id: ItemId::new(self.id()),
            turn_id: None,
            scope: None,
            session_index: self.state.session_index,
            anchor: None,
            origin: self.origin,
            rewound_by: None,
            resolution: None,
            kind: ItemKind::TurnFinished { outcome },
        };
        let (item, _) = cut_new_item(item);
        self.push(EntryBody::Create { item });
        self.state.turn_id = None;
        self.state.turn_cause = None;
        self.state.last_turn_was_stead = self.state.is_stead_turn;
        self.state.is_stead_turn = false;
        self.state.turn_usage_limited = false;
        self.state.live = LiveItems::default();
        self.state.last_turn_interrupted = matches!(outcome, log::TurnOutcome::Interrupted { .. });
    }

    fn end_process(
        &mut self,
        outcome: log::TurnOutcome,
        kept: &BTreeSet<CommandId>,
        problem: Option<&str>,
    ) {
        // Hold any preserved probe aside while settling the dead process so its open items,
        // non-probe Turns, and notices never buffer into or collide with the replacement probe.
        let preserved_probe = if let Some(probe) = self.state.scheduled_resume.take() {
            if !probe.cancelled
                && !probe.refused
                && !probe.echoed
                && !probe.in_turn
                && kept.contains(&probe.command_id)
            {
                Some(probe)
            } else if probe.cancelled || probe.refused {
                self.settle_suppressed_probe(probe);
                None
            } else {
                // Non-usage-limit launch or process failure during a scheduled resume: flush
                // buffered entries and fail as usual with no retry. Put back any passive Stead
                // notes that rode along so the next message still delivers them.
                self.updates.withdrawn.push(probe.command_id);
                self.updates.unread_from_stead.push(probe.item_id.clone());
                self.entries.extend(probe.buffered);
                self.state.usage_limited = false;
                if !probe.in_turn {
                    self.state.echoed.push(probe.item_id);
                } else if !probe.echoed {
                    self.set_turn(probe.item_id);
                }
                self.updates.scheduled_resume = Some(ScheduledResumeEvent::Failed);
                None
            }
        } else {
            None
        };
        self.close_open_items();
        let settle_promoted = self.state.turn_id.is_some()
            && self
                .state
                .promoted_before_turn
                .as_ref()
                .is_some_and(|sent| {
                    !kept.contains(sent) && !self.state.withdrawing().any(|id| id == sent)
                });
        if settle_promoted {
            self.settle_promoted_resume();
        }
        if self.state.turn_id.is_some()
            && let Some((_, item_id)) = &self.state.unechoed_resume
        {
            self.updates.unread_from_stead.push(item_id.clone());
        }
        if self.state.turn_id.is_some() {
            self.finish_turn(outcome);
        }
        let withdrawing: Vec<CommandId> = self.state.withdrawing().cloned().collect();
        for command_id in &withdrawing {
            self.end_withdrawn(command_id);
        }
        self.updates.withdrawal_settled |=
            !self.state.withdrawals.is_empty() || !withdrawing.is_empty();
        self.state.withdrawals.clear();
        let (waiting, dropped): (BTreeMap<_, _>, BTreeMap<_, _>) =
            std::mem::take(&mut self.state.accepted)
                .into_iter()
                .partition(|(id, _)| kept.contains(id));
        self.state.accepted = waiting;
        let (waiting_notes, mut dropped_notes): (BTreeMap<_, _>, BTreeMap<_, _>) =
            std::mem::take(&mut self.state.attached_notes)
                .into_iter()
                .partition(|(id, _)| kept.contains(id));
        self.state.attached_notes = waiting_notes;
        // The dropped messages get their Turn as if the Harness had echoed them. Any attached
        // note joins that Turn in the log and is also put back to wait for the next
        // message so the replacement agent still learns of the lost work.
        for (cmd_id, item_id) in dropped {
            if let Some(note_id) = dropped_notes.remove(&cmd_id) {
                self.updates.requeued.push(note_id.clone());
                self.state.echoed.push(note_id);
            }
            self.state.echoed.push(item_id);
        }
        let has_failed = !self.state.echoed.is_empty();
        if has_failed {
            self.start_turn(TurnCause::Message);
        }
        if let Some(problem) = problem {
            self.create(ItemKind::Notice {
                level: log::NoticeLevel::Error,
                text: problem.to_owned(),
            });
        }
        if has_failed {
            self.finish_turn(outcome);
        }
        if let Some(probe) = preserved_probe {
            self.state.usage_limited = true;
            self.state.scheduled_resume = Some(probe);
        }
        self.state.turn_usage_limited = false;
        self.state.turn_due = !self.state.accepted.is_empty();
        self.state.interrupt_requested &= self.state.turn_due;
        self.state.stopping = false;
        self.state.pending_fresh_session = false;
        self.state.unechoed_resume = None;
        self.state
            .promoted_before_turn
            .take_if(|sent| !kept.contains(sent));
        self.state.work_ended_at = None;
        self.state.stopped_work.clear();
        self.state.pending_plan_mode = None;
        self.state.pending_access_level = None;
        self.state.asked_models.clear();
        self.state.options = OptionsState::default();
        self.state.reported_mode = None;
        self.state.reported_model = None;
        self.state.live = LiveItems::default();
        if matches!(
            self.state.background_work,
            BackgroundWorkReport::Reported { ref entries } if !entries.is_empty()
        ) {
            let cleared = BackgroundWorkReport::Reported {
                entries: Vec::new(),
            };
            self.state.background_work = cleared.clone();
            self.updates.background_work = Some(cleared);
        }
    }

    /// The Thread log's form of how a Turn ended.
    fn outcome(&self, outcome: &TurnOutcome) -> log::TurnOutcome {
        match outcome {
            TurnOutcome::Completed => log::TurnOutcome::Completed,
            _ if self.state.stopping => log::TurnOutcome::Interrupted {
                reason: InterruptReason::User,
            },
            TurnOutcome::Interrupted if self.state.interrupt_requested => {
                log::TurnOutcome::Interrupted {
                    reason: InterruptReason::User,
                }
            }
            // The log has no reason for an interruption nobody asked for, so it is an error.
            outcome => {
                tracing::warn!(?outcome, "the Turn failed");
                log::TurnOutcome::Failed
            }
        }
    }

    /// Has a message that the Harness refused for now go out again. It goes on waiting for its Turn,
    /// in the item it has.
    fn send_again(&mut self, command: &Command) {
        if self.state.withdrawals.contains_key(&command.id) {
            // The user doesn't want it sent any more, and the Harness has nothing of it.
            self.updates.withdrawal_settled = true;
            return self.end_withdrawn(&command.id);
        }
        if self.state.stopping {
            // The next process would start a Turn for it. What comes after a Stop waits for that
            // process, so this one came before.
            self.state.keep_stead_message();
            return self.end_withdrawn(&command.id);
        }
        if let Some(suppressed) = self
            .state
            .scheduled_resume
            .as_ref()
            .filter(|probe| probe.command_id == command.id)
            .map(|probe| probe.cancelled || probe.refused)
        {
            if suppressed {
                let probe = self.state.scheduled_resume.take().expect("checked above");
                self.settle_suppressed_probe(probe);
                return;
            }
            let again = Command::new(CommandId::new(self.id()), command.body.clone());
            if let Some(probe) = &mut self.state.scheduled_resume {
                probe.command_id = again.id.clone();
            }
            self.updates.resent.push(Resent {
                refused: command.id.clone(),
                command: again,
                item_id: None,
            });
            return;
        }
        let Some(item_id) = self.state.accepted.remove(&command.id) else {
            tracing::warn!(command_id = %command.id, "a Harness refused an unknown message");
            return;
        };
        let again = Command::new(CommandId::new(self.id()), command.body.clone());
        if self.state.promoted_before_turn.as_ref() == Some(&command.id) {
            self.state.promoted_before_turn = Some(again.id.clone());
        }
        self.state
            .accepted
            .insert(again.id.clone(), item_id.clone());
        if let Some(note_id) = self.state.attached_notes.remove(&command.id) {
            self.state.attached_notes.insert(again.id.clone(), note_id);
        }
        self.updates.resent.push(Resent {
            refused: command.id.clone(),
            command: again,
            item_id: Some(item_id),
        });
    }

    /// Records that a message was taken back unread, if it was still waiting.
    fn end_withdrawn(&mut self, command_id: &CommandId) {
        let state = self.state.withdrawals.get(command_id).copied();
        if let Some(item_id) = self.state.message_withdrawn(command_id) {
            self.state
                .promoted_before_turn
                .take_if(|sent| sent == command_id);
            if state == Some(WithdrawalState::AskedToRequeue) {
                self.updates.requeued.push(item_id.clone());
            }
            self.patch(item_id, Patch::Withdraw);
            if let Some(note_id) = self.state.attached_notes.remove(command_id) {
                self.updates.requeued.push(note_id.clone());
                self.patch(note_id, Patch::Withdraw);
            }
            self.updates.withdrawn.push(command_id.clone());
        }
    }

    /// Anchors the item Steady wrote for this message, or writes one if it wrote none. The
    /// message's Turn is the running one, or else the next.
    fn user_message(&mut self, command_id: Option<&CommandId>, content: &[ContentBlock]) {
        let unechoed = &mut self.state.unechoed_resume;
        if let Some((_, item_id)) = unechoed.take_if(|(sent, _)| Some(&*sent) == command_id) {
            // Its Turn may be over, so the anchor must not go to a later one or be held back with
            // a later probe's entries.
            if let Some(anchor) = &self.event.anchor {
                let anchor = harness_anchor(anchor);
                let patch = Patch::SetAnchor { anchor };
                self.entries.push(MappedEntry {
                    turn_id: None,
                    body: EntryBody::Patch { item_id, patch },
                });
            }
            return;
        }
        if let Some(command_id) = command_id
            && let Some(probe) = &mut self.state.scheduled_resume
            && probe.command_id == *command_id
        {
            probe.echoed = true;
            if self.state.turn_id.is_none() {
                // Pre-`TurnStarted` echo (e.g. ACP v2 `PromptAnswer::Accepted`): keep
                // `probe.in_turn == false` and never touch `self.state.echoed` or `turn_due`,
                // so the silent probe stays invisible and does not hijack a `BackgroundWork` Turn.
                if probe.refused || probe.cancelled {
                    return;
                }
                if let Some(anchor) = &self.event.anchor {
                    let anchor = harness_anchor(anchor);
                    probe.buffered.push(MappedEntry {
                        turn_id: None,
                        body: EntryBody::Patch {
                            item_id: probe.item_id.clone(),
                            patch: Patch::SetAnchor { anchor },
                        },
                    });
                }
                return;
            }
            if !probe.in_turn {
                // `cmd_probe` was echoed into an already-running visible non-probe
                // (`BackgroundWork`) Turn.
                let probe = self.state.scheduled_resume.take().expect("checked above");
                if probe.refused || probe.cancelled {
                    self.settle_suppressed_probe(probe);
                    return;
                }
                // The `BackgroundWork` Turn is already visible in the Thread log and cannot be
                // retroactively hidden, so absorbing the echoed probe prompt commits it into that
                // Turn. If the Turn subsequently hits a usage limit, it fails visibly into
                // `waiting_for_reset`.
                let item_id = probe.item_id.clone();
                self.commit_probe(probe);
                self.updates.scheduled_resume = Some(ScheduledResumeEvent::Resumed);
                self.anchor(item_id.clone());
                let is_opening = std::mem::take(&mut self.state.awaits_opening);
                if self.state.hides_reads && !is_opening {
                    self.state.unconfirmed.push(item_id);
                } else {
                    self.set_turn(item_id);
                }
                return;
            }
            if probe.refused || probe.cancelled {
                return;
            }
            let item_id = probe.item_id.clone();
            self.anchor(item_id.clone());
            let is_opening = std::mem::take(&mut self.state.awaits_opening);
            if self.state.hides_reads && !is_opening {
                self.state.unconfirmed.push(item_id);
            } else {
                self.set_turn(item_id);
            }
            return;
        }
        if let Some(command_id) = command_id
            && self.state.accepted.contains_key(command_id)
            && self
                .state
                .scheduled_resume
                .as_ref()
                .is_some_and(|probe| probe.cancelled)
        {
            // The Harness moved on to a newer user/resume_now command after a cancelled probe
            // (for example when Interrupt dropped the probe without emitting TurnFinished).
            let probe = self.state.scheduled_resume.take().expect("checked above");
            self.updates.withdrawn.push(probe.command_id);
            self.updates.unread_from_stead.push(probe.item_id);
            if probe.in_turn && self.state.turn_id.is_some() {
                // `start_turn` already opened the new Turn's `turn_id` while swallowing
                // `TurnStarted`; keep that live `turn_id` and emit the missing `TurnStarted`
                // entry with `anchor: None` so the user message's anchor stays only on the
                // `UserMessage` item.
                let cause = self.state.turn_cause.clone().unwrap_or(TurnCause::Message);
                self.state.is_stead_turn =
                    self.state.from_stead.as_ref() == self.state.accepted.get(command_id);
                if cause.is_message() && !self.state.is_stead_turn {
                    self.state.last_turn_was_stead = false;
                    self.updates.owner_activity = true;
                }
                let item = Item {
                    id: ItemId::new(self.id()),
                    turn_id: None,
                    scope: None,
                    session_index: self.state.session_index,
                    anchor: None,
                    origin: self.origin,
                    rewound_by: None,
                    resolution: None,
                    kind: ItemKind::TurnStarted { cause },
                };
                let (item, _) = cut_new_item(item);
                self.push_direct(EntryBody::Create { item });
            } else if probe.in_turn {
                self.clear_probe_turn_state();
            }
        }
        if self.suppresses_current_event() {
            return;
        }
        if let Some(command_id) = command_id
            && let Some(item_id) = self.state.accepted.remove(command_id)
        {
            self.state
                .promoted_before_turn
                .take_if(|sent| sent == command_id);
            self.updates.withdrawal_settled |= self.state.withdrawals.remove(command_id).is_some();
            let attached_note = self.state.attached_notes.remove(command_id);
            if let Some(note_id) = &attached_note {
                self.updates.read_from_stead.push(note_id.clone());
            }
            let is_owner = self.state.from_stead.as_ref() != Some(&item_id);
            if is_owner {
                self.state.last_turn_was_stead = false;
            }
            self.updates.owner_activity |= is_owner;
            self.anchor(item_id.clone());
            if self.state.turn_id.is_none() {
                // Echoed between Turns, the message is about to get its own.
                self.state.turn_due = true;
                if let Some(note_id) = attached_note {
                    self.state.echoed.push(note_id);
                }
                self.state.echoed.push(item_id);
                return;
            }
            let is_opening = std::mem::take(&mut self.state.awaits_opening);
            if self.state.hides_reads && !is_opening {
                if let Some(note_id) = attached_note {
                    self.state.unconfirmed.push(note_id);
                }
                self.state.unconfirmed.push(item_id);
            } else {
                if let Some(note_id) = attached_note {
                    self.set_turn(note_id);
                }
                self.set_turn(item_id);
            }
            // The running Turn took it, so it is due none of its own.
            self.state.turn_due = !self.state.accepted.is_empty();
            return;
        }
        let mut texts = Vec::new();
        let mut attachments = Vec::new();
        for block in content {
            match block {
                ContentBlock::Text { text } => texts.push(text.as_str()),
                ContentBlock::Attachment {
                    attachment: Attachment::Path { path, .. },
                } => attachments.push(log::Attachment::Path {
                    path: path.to_string_lossy().into_owned(),
                }),
                // Inline content would have to be stored before the log could refer to it.
                _ => tracing::warn!("left a block out of an echoed user message"),
            }
        }
        let text = texts.join("\n");
        // Steady can lose track of a message of Stead's that the Harness session has, such as in a
        // crash, and must not take it for the user's when it reads the session.
        let is_from_stead = self.event.scope.is_none() && text.starts_with(OPENING);
        let item_id = self.create(ItemKind::UserMessage {
            text,
            attachments,
            withdrawn: false,
            sender: is_from_stead.then(|| MessageSender::Stead {
                reasons: Vec::new(),
            }),
        });
        // A Subagent's message doesn't start the Thread's Turn.
        if self.event.scope.is_none() {
            if !is_from_stead {
                self.state.last_turn_was_stead = false;
            }
            // A message between Turns is the user's even while a scheduled resume is armed.
            let is_owner = self.state.turn_id.is_none() || self.state.is_owner_turn();
            if is_owner && !is_from_stead {
                self.updates.owner_activity = true;
            }
            if self.state.turn_id.is_none() {
                self.state.echoed.push(item_id);
            }
        }
    }

    fn id(&mut self) -> String {
        (self.new_id)().to_string()
    }

    /// Adds a new item of this kind, in the event's scope and with its anchor.
    fn create(&mut self, kind: ItemKind) -> ItemId {
        self.create_open(kind).0
    }

    /// Does what [`create`](Self::create) does, for an item that text will stream into, and
    /// returns how much of it fits.
    fn create_open(&mut self, kind: ItemKind) -> (ItemId, TextBudget) {
        let scope = self.event.scope.as_ref().map(|scope| self.subagent(scope));
        let item_id = ItemId::new(self.id());
        let item = Item {
            id: item_id.clone(),
            turn_id: None,
            scope,
            session_index: self.state.session_index,
            anchor: self.event.anchor.as_ref().map(harness_anchor),
            origin: self.origin,
            rewound_by: None,
            resolution: None,
            kind,
        };
        let (item, budget) = cut_new_item(item);
        self.push(EntryBody::Create { item });
        (item_id, budget)
    }

    fn patch(&mut self, item_id: ItemId, patch: Patch) {
        self.push(EntryBody::Patch { item_id, patch });
    }

    /// Adds a new item whose text will stream in.
    fn open_text(&mut self, kind: ItemKind) -> OpenText {
        let (item_id, budget) = self.create_open(kind);
        OpenText {
            item_id,
            anchored: self.event.anchor.is_some(),
            budget,
        }
    }

    /// Completes an item whose text streamed in, if it is still open, and anchors it if it
    /// has no anchor yet.
    fn finish_text(&mut self, open: Option<OpenText>) {
        let Some(open) = open else { return };
        if !open.anchored {
            self.anchor(open.item_id.clone());
        }
        self.set_status(open.item_id, ItemStatus::Completed);
    }

    /// Copies the event's anchor, if it has one, onto an existing item.
    fn anchor(&mut self, item_id: ItemId) {
        if let Some(anchor) = &self.event.anchor {
            let anchor = harness_anchor(anchor);
            self.patch(item_id, Patch::SetAnchor { anchor });
        }
    }

    /// Records that the running Turn takes a message.
    fn set_turn(&mut self, item_id: ItemId) {
        if let Some(turn_id) = self.state.turn_id.clone() {
            self.patch(item_id, Patch::SetTurn { turn_id });
        }
    }

    fn set_status(&mut self, item_id: ItemId, status: ItemStatus) {
        self.patch(item_id, Patch::SetStatus { status });
    }

    /// Adds the entry for a change, if there is one.
    fn push_if_any(&mut self, body: Option<EntryBody>) {
        if let Some(body) = body {
            self.push(body);
        }
    }

    fn push(&mut self, body: EntryBody) {
        if self.event.scope.is_some() {
            self.push_direct(body);
            return;
        }
        let entry = MappedEntry {
            turn_id: self.state.turn_id.clone(),
            body,
        };
        if let Some(probe) = &mut self.state.scheduled_resume
            && probe.in_turn
        {
            if !probe.refused && !probe.cancelled {
                probe.buffered.push(entry);
            }
            return;
        }
        self.entries.push(entry);
    }

    /// Appends an entry directly to `self.entries` (never buffering or suppressing into the main
    /// Thread's tentative scheduled-resume probe), omitting an uncommitted probe's `turn_id`.
    fn push_direct(&mut self, body: EntryBody) {
        let turn_id = self.state.visible_turn_id().cloned();
        self.entries.push(MappedEntry { turn_id, body });
    }

    /// The Subagent id of a Harness scope, assigned when the scope is first seen.
    fn subagent(&mut self, scope: &SubagentScope) -> SubagentId {
        if let Some(id) = self.state.scopes.get(scope) {
            return id.clone();
        }
        let id = SubagentId::new(self.id());
        self.state.scopes.insert(scope.clone(), id.clone());
        id
    }
}

fn log_tool_kind(kind: ToolKind) -> log::ToolKind {
    match kind {
        ToolKind::Command => log::ToolKind::Command,
        ToolKind::Edit => log::ToolKind::Edit,
        ToolKind::Read => log::ToolKind::Read,
        ToolKind::Search => log::ToolKind::Search,
        ToolKind::Mcp => log::ToolKind::Mcp,
        ToolKind::Other => log::ToolKind::Other,
    }
}

fn log_notice_level(level: NoticeLevel) -> log::NoticeLevel {
    match level {
        NoticeLevel::Info => log::NoticeLevel::Info,
        NoticeLevel::Error => log::NoticeLevel::Error,
        _ => log::NoticeLevel::Warning,
    }
}

fn log_approval_option(option: &ApprovalOption) -> log::ApprovalOption {
    log::ApprovalOption {
        id: ApprovalOptionId::new(option.id.as_str()),
        kind: match option.kind {
            ApprovalOptionKind::AllowOnce => log::ApprovalOptionKind::AllowOnce,
            ApprovalOptionKind::AllowAlways => log::ApprovalOptionKind::AllowAlways,
            ApprovalOptionKind::DenyOnce => log::ApprovalOptionKind::DenyOnce,
            ApprovalOptionKind::DenyAlways => log::ApprovalOptionKind::DenyAlways,
            _ => log::ApprovalOptionKind::DenyOnce,
        },
        label: option.label.clone(),
    }
}

fn log_question_prompt(question: &Question) -> QuestionPrompt {
    QuestionPrompt {
        id: PromptId::new(question.id.as_str()),
        header: question.header.clone(),
        text: question.text.clone(),
        choices: question
            .options
            .iter()
            .map(|option| QuestionChoice {
                id: ChoiceId::new(option.id.as_str()),
                label: option.label.clone(),
                description: option.description.clone(),
                preview: option.preview.clone(),
            })
            .collect(),
        multi_select: question.multi_select,
        free_text: question.free_text,
        required: question.required,
        default: question.default.as_ref().map(|default| match default {
            QuestionDefault::Text { text } => PromptDefault::Text { text: text.clone() },
            QuestionDefault::Options { selected } => PromptDefault::Choices {
                choices: selected
                    .iter()
                    .map(|id| ChoiceId::new(id.as_str()))
                    .collect(),
            },
        }),
        min_choices: question.min_selected,
        max_choices: question.max_selected,
    }
}

fn log_todo(item: &HarnessTodoItem) -> Todo {
    Todo {
        text: item.text.clone(),
        status: match item.status {
            HarnessTodoStatus::Pending => TodoStatus::Pending,
            HarnessTodoStatus::InProgress => TodoStatus::InProgress,
            HarnessTodoStatus::Completed => TodoStatus::Completed,
            _ => TodoStatus::Pending,
        },
    }
}

fn plan_markdown(plan: &PlanContent) -> String {
    match plan {
        PlanContent::Markdown { text } => text.clone(),
        PlanContent::Steps { steps } => steps
            .iter()
            .map(|step| {
                let mark = match step.status {
                    HarnessTodoStatus::Completed => "x",
                    HarnessTodoStatus::InProgress => "-",
                    _ => " ",
                };
                format!("- [{mark}] {}", step.text)
            })
            .collect::<Vec<_>>()
            .join("\n"),
        _ => String::new(),
    }
}

fn log_turn_cause(cause: &HarnessTurnCause) -> TurnCause {
    match cause {
        HarnessTurnCause::Message => TurnCause::Message,
        HarnessTurnCause::BackgroundWork { finished } => TurnCause::BackgroundWork {
            finished: finished.iter().map(wire_background_work).collect(),
        },
        HarnessTurnCause::Harness => TurnCause::Harness,
        _ => TurnCause::Harness,
    }
}

fn wire_background_work(entry: &HarnessBackgroundWork) -> BackgroundWork {
    BackgroundWork {
        id: BackgroundWorkId::new(entry.id.as_str()),
        kind: match entry.kind {
            HarnessBackgroundWorkKind::Command => BackgroundWorkKind::Command,
            HarnessBackgroundWorkKind::Monitor => BackgroundWorkKind::Monitor,
            HarnessBackgroundWorkKind::Subagent => BackgroundWorkKind::Subagent,
            _ => BackgroundWorkKind::Other,
        },
        description: entry.description.clone(),
        started_at: entry
            .started_at
            .and_then(|ts| Timestamp::from_unix_millis(ts.unix_millis())),
    }
}

fn wire_background_work_report(report: &HarnessBackgroundWorkReport) -> BackgroundWorkReport {
    match report {
        HarnessBackgroundWorkReport::NotReported => BackgroundWorkReport::NotReported,
        HarnessBackgroundWorkReport::Reported { entries } => BackgroundWorkReport::Reported {
            entries: entries.iter().map(wire_background_work).collect(),
        },
    }
}

fn wire_command(command: &LiveCommand) -> HarnessCommand {
    wire_thread::HarnessCommand {
        name: command.name.clone(),
        kind: match command.kind {
            LiveCommandKind::Command => HarnessCommandKind::Command,
            LiveCommandKind::Skill => HarnessCommandKind::Skill,
            _ => HarnessCommandKind::Command,
        },
        description: command.description.clone(),
        argument_hint: command.argument_hint.clone(),
    }
}

fn harness_anchor(anchor: &Anchor) -> HarnessAnchor {
    HarnessAnchor::new(anchor.value.clone())
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn an_unrecognized_message_is_logged_without_its_images() {
        let message = json!({ "type": "new", "image": {
            "type": "image", "mimeType": "image/png", "data": "iVBORw0KGgo=",
        } });
        let logged = json!({ "type": "new", "image": {
            "type": "image", "mimeType": "image/png",
        } });
        assert_eq!(loggable(&message), logged);
    }

    /// As when a Harness is killed while it writes a tool's result. The data comes before the media
    /// type in both.
    #[test]
    fn a_line_cut_off_inside_an_image_is_logged_by_its_length() {
        let claude = r#"{"type":"user","message":{"role":"user","content":[{"tool_use_id":"toolu_1","type":"tool_result","content":[{"type":"image","source":{"type":"base64","data":"iVBORw0KGgo"#;
        let pi = r#"{"type":"tool_execution_end","toolCallId":"call_a","toolName":"shot","result":{"content":[{"type":"image","data":"iVBORw0KGgo"#;
        // The rest of a line that something else broke in two.
        let rest = r#"AAAANSUhEUgAAACAAAAAg","media_type":"image/png"}}]}]}}"#;
        for line in [claude, pi, rest] {
            let logged = format!("a line of {} bytes that isn't JSON", line.len());
            assert_eq!(loggable(&json!(line)), json!(logged));
        }
    }
}
