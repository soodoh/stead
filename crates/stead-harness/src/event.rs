//! Public Harness event model, Subagent scopes, and harness-native anchors.
//!
//! Every adapter turns its Harness's wire protocol into one stream of [`Event`] values.
//! Each [`Event`] carries an optional harness-side Subagent [`scope`](Event::scope) and an
//! optional [`Anchor`] so Steady core can map events into the Thread log once and support
//! catch-up, Fork, and Rewind without coupling `stead-harness` to `stead-protocol`
//! (ADR 0014).

use std::fmt;

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::capabilities::{AccessLevel, Capabilities};
use crate::command::{Command, CommandId, ContentBlock};
use crate::id::string_id;
use crate::launch::UsageWindow;
use crate::model_option::ReportedModelOption;
use crate::request::{ApprovalOption, Question, RequestId};
use crate::time::Timestamp;

string_id!(
    /// A Harness's own identifier for a Harness session.
    NativeSessionId
);

string_id!(
    /// A Harness's own identifier for a Subagent (such as Claude's parent tool-use id,
    /// the native session id of agy's Subagent, or an ACP child session id).
    SubagentScope
);

string_id!(
    /// A Harness's identifier for a streamed assistant message.
    MessageId
);

string_id!(
    /// A Harness's identifier for a streamed reasoning block.
    ReasoningId
);

string_id!(
    /// A Harness's identifier for a tool call, tying its start, output deltas, and
    /// completion together.
    ToolCallId
);

string_id!(
    /// A Harness's identifier for one entry of its Background work.
    BackgroundWorkId
);

/// Which Harness-native anchoring scheme an [`Anchor`] uses.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum AnchorKind {
    /// A Claude Code JSONL message UUID.
    ClaudeUuid,
    /// A pi session tree entry identifier.
    PiEntryId,
    /// An Antigravity (`agy`) Harness session step index.
    AgyStepIndex,
    /// An ACP v2 message identifier.
    AcpMessageId,
    /// A Copilot CLI session event's `id`.
    CopilotEventId,
    /// A Gemini CLI chat file message identifier.
    GeminiMessageId,
    /// An opencode message identifier, as in its database.
    OpencodeMessageId,
    /// The place of a record in a Codex rollout: its ordinal, or its line number where Codex
    /// numbers no records. A revert's records have its rollout's id before it, and a
    /// Subagent's records read in its parent have the Subagent's session id before that.
    CodexOrdinal,
}

/// A Harness-native pointer to an item in a Harness session, serialized as `{kind, value}`.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct Anchor {
    /// The Harness anchor scheme.
    pub kind: AnchorKind,
    /// The opaque anchor value within `kind`.
    pub value: String,
}

impl Anchor {
    /// Creates an anchor with the given kind and value.
    pub fn new(kind: AnchorKind, value: impl Into<String>) -> Self {
        Self {
            kind,
            value: value.into(),
        }
    }

    /// Creates a [`AnchorKind::ClaudeUuid`] anchor.
    pub fn claude_uuid(value: impl Into<String>) -> Self {
        Self::new(AnchorKind::ClaudeUuid, value)
    }

    /// Creates a [`AnchorKind::PiEntryId`] anchor.
    pub fn pi_entry_id(value: impl Into<String>) -> Self {
        Self::new(AnchorKind::PiEntryId, value)
    }

    /// Creates a [`AnchorKind::AgyStepIndex`] anchor.
    pub fn agy_step_index(value: impl Into<String>) -> Self {
        Self::new(AnchorKind::AgyStepIndex, value)
    }

    /// Creates a [`AnchorKind::CodexOrdinal`] anchor.
    pub fn codex_ordinal(value: impl Into<String>) -> Self {
        Self::new(AnchorKind::CodexOrdinal, value)
    }

    /// Creates a [`AnchorKind::AcpMessageId`] anchor.
    pub fn acp_message_id(value: impl Into<String>) -> Self {
        Self::new(AnchorKind::AcpMessageId, value)
    }

    /// Creates a [`AnchorKind::CopilotEventId`] anchor.
    pub fn copilot_event_id(value: impl Into<String>) -> Self {
        Self::new(AnchorKind::CopilotEventId, value)
    }

    /// Creates a [`AnchorKind::GeminiMessageId`] anchor.
    pub fn gemini_message_id(value: impl Into<String>) -> Self {
        Self::new(AnchorKind::GeminiMessageId, value)
    }

    /// Creates a [`AnchorKind::OpencodeMessageId`] anchor.
    pub fn opencode_message_id(value: impl Into<String>) -> Self {
        Self::new(AnchorKind::OpencodeMessageId, value)
    }
}

/// How a Turn ended.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
#[non_exhaustive]
pub enum TurnOutcome {
    /// The Harness finished the Turn normally and is waiting for the next prompt.
    Completed,
    /// The Turn ended with an error reported by the Harness.
    Failed {
        /// The Harness's error message.
        error: String,
    },
    /// The Turn was interrupted before completion.
    Interrupted,
}

/// Why a Turn started.
///
/// Only the Claude adapter and session reader tell the causes apart so far. The others say
/// [`Message`](Self::Message) for every Turn.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
#[non_exhaustive]
pub enum TurnCause {
    /// Somebody sent a message.
    #[default]
    Message,
    /// Background work ended, or had something to report while it runs, such as a monitor.
    BackgroundWork {
        /// The entries known to have ended. It is empty when the work goes on, or when the
        /// adapter doesn't know which entry it was.
        finished: Vec<BackgroundWork>,
    },
    /// The Harness started it for another reason, such as a wake-up it had scheduled.
    Harness,
}

impl TurnCause {
    fn is_message(&self) -> bool {
        *self == Self::Message
    }
}

/// One thing a Harness keeps running after the Turn that started it moved on or ended.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BackgroundWork {
    /// Identifies the entry, also to
    /// [stop it](crate::command::CommandBody::StopBackgroundWork).
    pub id: BackgroundWorkId,
    /// What sort of work it is.
    pub kind: BackgroundWorkKind,
    /// Short human-readable description.
    pub description: String,
    /// When it started, if the Harness says so.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub started_at: Option<Timestamp>,
}

/// What sort of [`BackgroundWork`] an entry is.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum BackgroundWorkKind {
    /// A shell command.
    Command,
    /// Something that watches for events and reports them to the agent.
    Monitor,
    /// A Subagent.
    Subagent,
    /// Any other work.
    Other,
}

/// What is known about a Harness's Background work.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum BackgroundWorkReport {
    /// The Harness doesn't say, so something may be running. This holds until an adapter reports
    /// something else.
    #[default]
    NotReported,
    /// The Harness says what is running.
    Reported {
        /// All of it. Empty means that nothing is running.
        entries: Vec<BackgroundWork>,
    },
}

/// Whether a steer was withdrawn in time.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WithdrawalOutcome {
    /// The agent never read it, and never will.
    Withdrawn,
    /// It was too late: the [`UserMessage`](EventKind::UserMessage) for it has come or will. The
    /// agent has read it, but for the exceptions named there.
    AlreadyRead,
}

/// Coarse category of a tool call for display and icons.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ToolKind {
    /// Executes a shell or subprocess command.
    Command,
    /// Creates, deletes, or edits files.
    Edit,
    /// Reads files or resources.
    Read,
    /// Searches files, code, or the web.
    Search,
    /// Calls a tool exposed by an MCP server.
    Mcp,
    /// Any other tool.
    Other,
}

/// Final completion status of a tool call.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum ToolCallStatus {
    /// The tool call succeeded.
    Completed,
    /// The tool call failed or returned an error.
    Failed,
}

/// An image that a tool returned. Its `Debug` output leaves the bytes out, so that they never get
/// into a log.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolImage {
    /// The image file's content. It is base64 when this is serialized.
    #[serde(with = "base64_data")]
    pub data: Vec<u8>,
}

impl fmt::Debug for ToolImage {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "ToolImage({} bytes)", self.data.len())
    }
}

/// How a Subagent ended.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
#[non_exhaustive]
pub enum SubagentOutcome {
    /// The Subagent finished its work.
    Completed,
    /// The Subagent ended with an error.
    Failed {
        /// The Harness's error message.
        error: String,
    },
    /// The Subagent was stopped before it finished.
    Stopped,
}

/// A plan the Harness proposes or follows.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
#[non_exhaustive]
pub enum PlanContent {
    /// A plan written as Markdown, such as Claude's in plan mode.
    Markdown {
        /// The whole plan.
        text: String,
    },
    /// A plan made of steps, such as an ACP agent's.
    Steps {
        /// Every step, in order.
        steps: Vec<TodoItem>,
    },
}

/// One entry of a todo list, or one step of a plan.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TodoItem {
    /// What there is to do.
    pub text: String,
    /// How far it is.
    pub status: TodoStatus,
}

impl TodoItem {
    /// Creates an entry with the given text and status.
    pub fn new(text: impl Into<String>, status: TodoStatus) -> Self {
        Self {
            text: text.into(),
            status,
        }
    }
}

/// How far a [`TodoItem`] is.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum TodoStatus {
    /// Not started.
    Pending,
    /// Being worked on.
    InProgress,
    /// Done.
    Completed,
}

/// Why a conversation moved to another Harness session.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum SwitchCause {
    /// A [`FreshSession`](crate::command::CommandBody::FreshSession) command.
    FreshSession,
    /// A native Fork: `from` is the parent Thread's session and `to` the new Thread's.
    Fork,
    /// The Harness moved by itself while Steady drives it, such as for a pi extension's command.
    Harness,
}

/// How serious a [`Notice`](EventKind::Notice) is.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum NoticeLevel {
    /// Something worth knowing.
    Info,
    /// Something may not work as expected.
    Warning,
    /// Something didn't work.
    Error,
}

/// A slash command or skill the Harness offers.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HarnessCommand {
    /// Its name, without the leading `/` or `$`.
    pub name: String,
    /// Whether it is a command or a skill.
    pub kind: HarnessCommandKind,
    /// What it does.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    /// What to type after the name, such as `[instructions]`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub argument_hint: Option<String>,
}

/// Whether a [`HarnessCommand`] is a command or a skill.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum HarnessCommandKind {
    /// A slash command.
    Command,
    /// A skill.
    Skill,
}

/// One model a Harness offers, with its effort levels when known.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HarnessModel {
    /// The Harness's own identifier for the model.
    pub id: String,
    /// Human-readable display name.
    pub name: String,
    /// Short description of the model, if the Harness reports one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    /// Effort levels this model accepts, in display order. `Some(vec![])` means the model takes
    /// no effort levels; `None` means the effort levels are unknown.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effort_levels: Option<Vec<String>>,
    /// The model's default effort level, if known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default_effort: Option<String>,
}

/// An amount of money, kept as an integer so that it adds up and compares exactly.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Cost {
    /// Billionths of one unit of `currency`.
    pub nanos: u64,
    /// The ISO 4217 currency code, such as `"USD"`.
    pub currency: String,
}

impl Cost {
    /// Creates a cost from the decimal `amount` a Harness reports, rounded to a billionth.
    ///
    /// Returns `None` if the amount is negative, not finite or too large.
    pub fn from_amount(amount: f64, currency: impl Into<String>) -> Option<Self> {
        let nanos = (amount * 1e9).round();
        // 2^64, the first value a u64 can't hold.
        if !(0.0..18_446_744_073_709_551_616.0).contains(&nanos) {
            return None;
        }
        #[expect(
            clippy::cast_possible_truncation,
            clippy::cast_sign_loss,
            reason = "the range check above"
        )]
        let nanos = nanos as u64;
        Some(Self {
            nanos,
            currency: currency.into(),
        })
    }
}

/// One normalized Harness event emitted by an adapter.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Event {
    /// Harness-side Subagent scope, or `None` for the top-level Harness session.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scope: Option<SubagentScope>,
    /// Harness-native anchor for this event, if known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub anchor: Option<Anchor>,
    /// Event-specific payload.
    #[serde(flatten)]
    pub kind: EventKind,
}

impl Event {
    /// Creates an event with no Subagent scope and no anchor.
    pub fn new(kind: EventKind) -> Self {
        Self {
            scope: None,
            anchor: None,
            kind,
        }
    }

    /// Attaches a Harness-side Subagent scope to this event.
    #[must_use]
    pub fn with_scope(mut self, scope: SubagentScope) -> Self {
        self.scope = Some(scope);
        self
    }

    /// Attaches a Harness-native anchor to this event.
    #[must_use]
    pub fn with_anchor(mut self, anchor: Anchor) -> Self {
        self.anchor = Some(anchor);
        self
    }
}

/// The payload of an [`Event`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
#[non_exhaustive]
pub enum EventKind {
    /// The Harness session initialized and reported its live capabilities.
    ///
    /// It comes again, for the same session, when an ACP agent changes what it offers.
    SessionStarted {
        /// The Harness's native session id.
        session_id: NativeSessionId,
        /// The Harness version reported during startup, if any.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        harness_version: Option<String>,
        /// Static capabilities narrowed to what this live session supports.
        capabilities: Capabilities,
    },
    /// A Turn started.
    TurnStarted {
        /// Why it started. A message is left out when this is serialized.
        #[serde(default, skip_serializing_if = "TurnCause::is_message")]
        cause: TurnCause,
    },
    /// A Turn finished.
    TurnFinished {
        /// How the Turn ended.
        outcome: TurnOutcome,
    },
    /// The Harness's echo of a sent user message (carrying its native anchor when known), once
    /// the agent has read it.
    ///
    /// It also comes for a message that is over without the agent: one that the Harness refused,
    /// that an extension handled, or that the Harness had taken when it stopped.
    UserMessage {
        /// The [`Command`] that sent the message, so that Steady can
        /// match the echo to it, or `None` when the message came from somewhere else.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        command_id: Option<CommandId>,
        /// Ordered text and attachment blocks, as the Harness echoes them or as Steady sent them.
        content: Vec<ContentBlock>,
    },
    /// A [`WithdrawSteer`](crate::command::CommandBody::WithdrawSteer) command has its outcome.
    /// A message that the Harness drops unread by itself is reported as withdrawn too.
    ///
    /// A message has one outcome that counts, the first. Any later withdrawal of it is too late.
    SteerWithdrawalFinished {
        /// The [`Command`] that sent the message.
        steer: CommandId,
        /// Whether it was withdrawn in time.
        outcome: WithdrawalOutcome,
    },
    /// The Harness refused a message for now, such as while it compacts the context, and has nothing
    /// of it. Steady keeps it and sends it again, as a new command. The adapter holds that one back
    /// until the Harness should take it.
    ///
    /// A message that the Harness refuses for good is over instead: see [`Self::UserMessage`].
    MessageRefused {
        /// The command that sent the message.
        command: Command,
    },
    /// An assistant message started streaming.
    AssistantMessageStarted {
        /// The Harness's message id.
        message_id: MessageId,
    },
    /// Incremental text appended to an in-progress assistant message.
    AssistantTextDelta {
        /// The Harness's message id.
        message_id: MessageId,
        /// The text chunk to append.
        delta: String,
    },
    /// An assistant message finished streaming.
    AssistantMessageFinished {
        /// The Harness's message id.
        message_id: MessageId,
    },
    /// A visible reasoning block started streaming.
    ReasoningStarted {
        /// The Harness's identifier for this reasoning block.
        reasoning_id: ReasoningId,
    },
    /// Incremental text appended to an in-progress reasoning block.
    ReasoningDelta {
        /// The Harness's identifier for this reasoning block.
        reasoning_id: ReasoningId,
        /// The reasoning text chunk to append.
        delta: String,
    },
    /// A visible reasoning block finished streaming.
    ReasoningFinished {
        /// The Harness's identifier for this reasoning block.
        reasoning_id: ReasoningId,
    },
    /// The Harness started a tool call.
    ToolCallStarted {
        /// The Harness's tool call id.
        call_id: ToolCallId,
        /// The tool's name as reported by the Harness.
        tool_name: String,
        /// Coarse tool category.
        tool_kind: ToolKind,
        /// Tool call input arguments as JSON.
        input: Value,
        /// Short human-readable description of the call.
        title: String,
    },
    /// Incremental output produced by a running tool call.
    ToolOutputDelta {
        /// The tool call producing output.
        call_id: ToolCallId,
        /// The output chunk to append.
        delta: String,
    },
    /// A tool call completed or failed.
    ToolCallFinished {
        /// The finished tool call id.
        call_id: ToolCallId,
        /// Completion status.
        status: ToolCallStatus,
        /// Optional structured or text result payload, without the data of the `images`.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        result: Option<Value>,
        /// The images in the result, in its order.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        images: Vec<ToolImage>,
    },
    /// The Harness waits for the user to allow or deny an action.
    ApprovalRequested {
        /// Identifies the request in its answer, also after a Steady restart.
        request_id: RequestId,
        /// The tool call that needs approval, if it is about one.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        call_id: Option<ToolCallId>,
        /// Short human-readable description of the action.
        title: String,
        /// Why the Harness asks, when it says so.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        reason: Option<String>,
        /// The action's input as JSON.
        input: Value,
        /// The possible answers, in the order to show them.
        options: Vec<ApprovalOption>,
    },
    /// The Harness asks the user one or more questions.
    QuestionAsked {
        /// Identifies the request in its answer, also after a Steady restart.
        request_id: RequestId,
        /// The tool call that asks, if a tool does.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        call_id: Option<ToolCallId>,
        /// The questions, which are answered together.
        questions: Vec<Question>,
        /// Whether the Harness waits for the answer before it goes on, which it does unless
        /// this says otherwise.
        ///
        /// Only a blocking question makes the Thread `waiting_on_user` and makes Steady refuse a
        /// steer. No adapter sends `false` yet: it is reserved for native Codex, which can ask
        /// while it keeps working.
        #[serde(default = "blocks_by_default")]
        blocking: bool,
    },
    /// The Harness no longer waits for an answer to an approval request or question.
    RequestWithdrawn {
        /// The request.
        request_id: RequestId,
    },
    /// The Harness proposed a plan or changed it.
    PlanUpdated {
        /// The whole plan, which replaces the previous one.
        plan: PlanContent,
    },
    /// The Harness's todo list changed.
    TodoUpdated {
        /// The whole list, which replaces the previous one.
        items: Vec<TodoItem>,
    },
    /// How full the model's context window is.
    ContextUsage {
        /// Tokens in the context now.
        used_tokens: u64,
        /// The size of the context window, if known.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        window_tokens: Option<u64>,
    },
    /// The Harness stopped working because the account reached a usage limit.
    ///
    /// Getting close to a limit is not this event.
    UsageLimit {
        /// The Harness's name for the limit, such as `five_hour`.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        limit: Option<String>,
        /// When the limit resets, if the Harness says so.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        resets_at: Option<Timestamp>,
    },
    /// The account's current rate-limit windows reported by the Harness (such as Claude's
    /// `rate_limit_event` or `get_usage` response).
    ///
    /// Stopping a Turn because a limit was reached is [`UsageLimit`](Self::UsageLimit) instead.
    RateLimits {
        /// The reported rate-limit windows.
        windows: Vec<UsageWindow>,
    },
    /// The Harness session's title changed.
    TitleChanged {
        /// The new title.
        title: String,
    },
    /// A next message the Harness suggests the user might send.
    ///
    /// It is never part of the Thread log, never counts as activity, and never changes the
    /// Thread's state.
    SuggestedReply {
        /// The suggested message text.
        text: String,
    },
    /// The Harness started a Subagent.
    ///
    /// The event's own [`scope`](Event::scope) is the one that started it.
    SubagentStarted {
        /// The scope that the Subagent's own events carry.
        subagent: SubagentScope,
        /// The tool call that started it, if a tool did.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        call_id: Option<ToolCallId>,
        /// Short human-readable description of its task.
        description: String,
        /// The kind of agent, such as `reviewer`.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        agent_type: Option<String>,
        /// What it was asked to do.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        prompt: Option<String>,
    },
    /// A Subagent ended.
    SubagentFinished {
        /// The scope that the Subagent's own events carry.
        subagent: SubagentScope,
        /// How it ended.
        outcome: SubagentOutcome,
        /// What it reported back.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        result: Option<String>,
    },
    /// The Harness's Background work changed.
    ///
    /// The work ends with the Harness's process at the latest, and no event says so then.
    BackgroundWorkChanged {
        /// What is known now, which replaces the previous report.
        report: BackgroundWorkReport,
    },
    /// The conversation moved to another Harness session.
    SessionSwitched {
        /// The session it left.
        from: NativeSessionId,
        /// The session it is in now.
        to: NativeSessionId,
        /// Why it moved.
        cause: SwitchCause,
    },
    /// The access level or plan mode changed. It carries both as they are now.
    ///
    /// It also comes, with nothing changed, when the Harness has refused to change either.
    ModeChanged {
        /// The access level, or `None` when the Harness's mode matches none of the four. In
        /// plan mode it is the level that applies once plan mode ends.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        access_level: Option<AccessLevel>,
        /// Whether plan mode is on.
        plan_mode: bool,
    },
    /// The model or its effort changed. It carries both as they are now.
    ///
    /// A Harness that reports [model options](Self::ModelOptionsChanged) also answers every
    /// [`SetModel`](crate::command::CommandBody::SetModel) and
    /// [`SetEffort`](crate::command::CommandBody::SetEffort) with exactly one of these, in the order
    /// of the commands, also when it refused the change or had that model or effort already. Nothing
    /// in it says what it answers, so Steady goes by the order, and takes any that comes while such a
    /// command has no answer for the answer to the first one. Until then, an adapter must send no
    /// other: not one that only says how the session started, and not one for a change that the
    /// Harness made by itself, which it holds back or puts in the answer.
    ModelChanged {
        /// The Harness's name for the model.
        model: String,
        /// The Harness's name for the effort level, if it has one.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        effort: Option<String>,
    },
    /// The options that the current model offers changed, or how they are set.
    ///
    /// It comes at the start of a session, and again after every
    /// [`SetModelOption`](crate::command::CommandBody::SetModelOption) that was carried out or
    /// refused. After a [`ModelChanged`](Self::ModelChanged) that answers a change of model, or an
    /// unsolicited `ModelChanged` (when no `SetModel` or `SetEffort` is unanswered) that names
    /// another model than the last `ModelChanged`, one comes right after it, before any other
    /// `ModelChanged` or `ModelOptionsChanged`, also if the model or the options are the same. A
    /// report before a pending `SetModel`'s `ModelChanged` can answer a change of an option, and
    /// can be about the last model or the next one already. Steady changes nothing about the
    /// Thread for it, and while a `SetModel` is unanswered an adapter must not send an unsolicited
    /// `ModelOptionsChanged` (hold it back until the new model's report), since Steady takes any
    /// report before that `ModelChanged` as answering a pending option change if there is one.
    /// Likewise, while a `SetModelOption` is unanswered, an adapter must not send an unsolicited
    /// `ModelOptionsChanged` that changes an option with an unanswered `SetModelOption` (its
    /// [`ReportedModelOption`] entry — value, `held_back`, metadata, or presence): hold it back so
    /// the option's answer carries the updated state, since Steady would otherwise take that report
    /// as answering the pending change and shift every later answer.
    ///
    /// Steady starts no Turn while one of these is due, since it could run at a speed that the Thread
    /// didn't choose. So all of them must come, or the Thread waits until its process ends:
    ///
    /// - the first one, before the first Turn, from a Harness whose adapter
    ///   [declares](crate::adapter::Adapter::model_options) a speed. From any Harness, it comes before
    ///   the answer to the first `SetModel` or `SetEffort`, unless the adapter learns only from such
    ///   an answer that there are options: then it comes right after that `ModelChanged`;
    /// - from a Harness that has made one, another right after each `ModelChanged` that answers a
    ///   change of model (also when that was refused), and right after an unsolicited `ModelChanged`
    ///   (no `SetModel` or `SetEffort` unanswered) that names another model than the last
    ///   `ModelChanged`, before any other `ModelChanged` or `ModelOptionsChanged`;
    /// - one for each change of an option. While no change of model is unanswered, a report that
    ///   answers one must not change only other options while leaving that option as it was (as
    ///   when a change was refused, was already in force, or was undone by a later command before
    ///   being reported): one that changes only others counts as the Harness's own.
    ///
    /// Nothing in a report says what it answers, so an adapter must not send any other that repeats
    /// the last one, such as after a change of effort, or a second one for the same change. Steady
    /// could take it for a refusal.
    ModelOptionsChanged {
        /// All of them, which replaces the previous list. Empty means that the model has none.
        options: Vec<ReportedModelOption>,
    },
    /// The Harness refused a [`SetModelOption`](crate::command::CommandBody::SetModelOption), so
    /// the Thread goes back to the value in force. One that the Harness only holds back is said
    /// with [`ReportedModelOption::held_back`] instead. It comes before the
    /// [`ModelOptionsChanged`](Self::ModelOptionsChanged) that answers the change, and a
    /// [`Notice`](Self::Notice) says why.
    ModelOptionRefused {
        /// The option's id.
        option: String,
    },
    /// The slash commands and skills the Harness offers changed.
    CommandsChanged {
        /// All of them, which replaces the previous list.
        commands: Vec<HarnessCommand>,
    },
    /// The models a Harness session offers changed, such as from an ACP session's config options.
    ModelsChanged {
        /// Every model the session offers, in the Harness's order.
        models: Vec<HarnessModel>,
        /// The profile's default model, when the session opened without a chosen model.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        default_model: Option<String>,
    },
    /// Something the user should know about how the Harness runs, such as an untested version.
    Notice {
        /// How serious it is.
        level: NoticeLevel,
        /// The text to show.
        text: String,
    },
    /// The Harness rejected an injected MCP server or could not start it (for example an ACP v2
    /// agent without stdio MCP support, or Claude reporting the server as failed or disabled).
    McpServerRejected {
        /// The MCP server name (for example `"stead"`).
        server: String,
        /// Why the server is unavailable.
        reason: String,
    },
    /// The Harness compacted the conversation context.
    ///
    /// For Claude this updates the session's recorded instructions fingerprint to the running
    /// process's text so later launches can drop `--system-prompt-snapshot off`. For ACP agents
    /// without native system-prompt support, the next ordinary prompt carries Stead's instructions
    /// again.
    Compacted,
    /// Prompt-borne Stead instructions were accepted by an ACP agent without native system-prompt
    /// support, on the user message sent by `command_id`.
    ///
    /// Emitted immediately before the corresponding [`UserMessage`](Self::UserMessage) echo so
    /// Steady can persist the delivered fingerprint, Thread log item id, and optional native
    /// anchor across restarts and Rewinds.
    PromptInstructionsDelivered {
        /// The [`Command`] that carried the instructions block.
        command_id: CommandId,
        /// Fingerprint of the instructions text that was delivered.
        fingerprint: String,
    },
    /// What a Turn used, reported once per Turn.
    ///
    /// Every number is for this Turn alone. An adapter whose Harness reports running totals has
    /// to subtract the previous ones.
    TurnUsage {
        /// Input tokens, without the ones read from or written to the cache.
        input_tokens: u64,
        /// Input tokens read from the prompt cache.
        cache_read_tokens: u64,
        /// Input tokens written to the prompt cache.
        cache_write_tokens: u64,
        /// Output tokens, with reasoning.
        output_tokens: u64,
        /// The Harness's name for the model that ran the Turn, or empty when it doesn't say.
        model: String,
        /// What the Turn cost, when the Harness reports it.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        cost: Option<Cost>,
        /// The Harness's name for the speed that the Turn ran at, when it is known, such as
        /// `standard` or `fast`.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        speed: Option<String>,
    },
    /// A wire message this adapter does not recognize; Steady logs and ignores it.
    Unrecognized {
        /// Wire message type or method name when one could be extracted.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        wire_type: Option<String>,
        /// The raw unrecognized wire payload.
        raw: Value,
    },
}

mod base64_data {
    use base64::prelude::{BASE64_STANDARD, Engine as _};
    use serde::de::{Deserialize, Deserializer, Error as _};
    use serde::ser::Serializer;

    pub(super) fn serialize<S: Serializer>(data: &[u8], serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&BASE64_STANDARD.encode(data))
    }

    pub(super) fn deserialize<'de, D: Deserializer<'de>>(
        deserializer: D,
    ) -> Result<Vec<u8>, D::Error> {
        let text = String::deserialize(deserializer)?;
        BASE64_STANDARD.decode(text).map_err(D::Error::custom)
    }
}

fn blocks_by_default() -> bool {
    true
}
