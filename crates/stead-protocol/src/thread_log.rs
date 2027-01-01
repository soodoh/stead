//! The Thread log schema: entries that create or patch items, and the [`fold`] that turns
//! entries into the items a View shows.
//!
//! A Thread's log is an append-only sequence of [`Entry`] values numbered by a per-Thread
//! seq with no gaps. Each entry either creates an [`Item`] or patches one. Steady's snapshot
//! builder and every client fold the same entries with [`fold`], so a snapshot and a live
//! View never disagree.
//!
//! An item kind or patch this build doesn't know still decodes: an unknown item kind becomes
//! [`ItemKind::Unknown`], and an unknown patch becomes [`Patch::Unknown`], which [`fold`]
//! turns into an [`ItemKind::Unknown`] item. Both keep the kind name and the raw JSON, so a
//! View can show a placeholder instead of failing. A known one that is too large to send
//! becomes the same placeholder when it can't be [cut short](limit).

mod fold;
pub mod limit;

pub use fold::{Items, changed_item, fold};

use crate::Timestamp;
use crate::string_id::string_id;
use crate::thread::BackgroundWork;
use serde::de::{self, DeserializeOwned};
use serde::{Deserialize, Deserializer, Serialize};
use serde_json::{Map, Value};

string_id!(
    /// An item id, unique within its Thread. Steady assigns a ULID; [`fold`] gives the item
    /// an unknown patch becomes the patched item's id, `#`, and the patch's seq.
    ItemId
);
string_id!(
    /// A Steady-assigned Thread id (a ULID).
    ThreadId
);
string_id!(
    /// A Steady-assigned Turn id (a ULID).
    TurnId
);
string_id!(
    /// A Steady-assigned Subagent id (a ULID).
    SubagentId
);
string_id!(
    /// The id of the Rewind that marked an item as rewound (a ULID).
    RewindId
);
string_id!(
    /// A paired Device's id.
    DeviceId
);
string_id!(
    /// The id the Harness gave a tool call, which ties its later updates together.
    ToolCallId
);
string_id!(
    /// A reference to content Steady stores, such as a pasted image.
    ContentRef
);
string_id!(
    /// The id the Harness gave an approval request or a question. It stays the same when the
    /// Harness asks again after a restart.
    HarnessRequestId
);
string_id!(
    /// The id of a [`QuestionPrompt`], unique within its question.
    PromptId
);
string_id!(
    /// The id of a [`QuestionChoice`], unique within its prompt. Labels can repeat, so this is
    /// what an answer names a choice by.
    ChoiceId
);
string_id!(
    /// The id of an [`ApprovalOption`], unique within its approval request.
    ApprovalOptionId
);
string_id!(
    /// One of the Harness's own ids for a Subagent, such as a Claude tool-use id or task id.
    HarnessSubagentId
);
string_id!(
    /// A Harness profile's slug, as in `[profiles.<slug>]`.
    ProfileSlug
);
string_id!(
    /// The hidden git ref of a checkpoint, under `refs/stead/checkpoints/`.
    CheckpointRef
);
string_id!(
    /// The Harness's own id for an item: a Claude uuid, a pi entry id or an agy step index.
    /// It is opaque to the protocol, and Steady uses it for catch-up and Fork translation.
    HarnessAnchor
);

/// One record in a Thread log.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
pub struct Entry {
    /// The entry's position in its Thread log. Seqs start at 1 and have no gaps.
    pub seq: u64,
    /// When Steady recorded the entry.
    pub timestamp: Timestamp,
    /// The Turn the entry belongs to, if any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub turn_id: Option<TurnId>,
    /// What the entry does.
    pub body: EntryBody,
}

/// What an [`Entry`] does: create an item or patch one.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[serde(tag = "type", rename_all = "snake_case")]
#[expect(
    clippy::large_enum_variant,
    reason = "most entries create an item, so boxing it would add an allocation to the common case"
)]
pub enum EntryBody {
    /// Adds an item after every existing one. An item with the same id is replaced in place.
    Create {
        /// The new item.
        item: Item,
    },
    /// Changes the state of an existing item.
    Patch {
        /// The item to change.
        item_id: ItemId,
        /// The change. An unknown patch type decodes as [`Patch::Unknown`].
        #[serde(deserialize_with = "decode_patch")]
        patch: Patch,
    },
}

/// One thing a View shows, such as a message, a tool call or a Turn boundary.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
pub struct Item {
    /// The item's id.
    pub id: ItemId,
    /// The Turn the item belongs to. [`fold`] sets it from the Turn id of the entry that
    /// created the item, or from a later [`Patch::SetTurn`], so it travels in snapshots; an
    /// item inside a create entry leaves it out. On a user message it is the Turn that takes
    /// the message: see [`ItemKind::UserMessage`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub turn_id: Option<TurnId>,
    /// The Subagent the item belongs to, or `None` for the Thread itself. The Subagent's
    /// [`ItemKind::SubagentStarted`] item has the scope of whatever started it, so scopes nest
    /// to any depth.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scope: Option<SubagentId>,
    /// The index of the Harness session the item belongs to, counting the Thread's Harness
    /// sessions from 0.
    pub session_index: u32,
    /// The Harness's own id for the item, once known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub anchor: Option<HarnessAnchor>,
    /// How the item reached the Thread log.
    pub origin: Origin,
    /// The Rewind that left this item behind, if one did. A rewound item stays in the log.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rewound_by: Option<RewindId>,
    /// How the item was answered, for items that wait on the user.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resolution: Option<Resolution>,
    /// The item's kind, tagged by a `type` field, and its kind-specific state. An unknown
    /// kind decodes as [`ItemKind::Unknown`].
    #[serde(flatten, deserialize_with = "decode_item_kind")]
    pub kind: ItemKind,
}

/// How an item reached the Thread log.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[serde(rename_all = "snake_case")]
pub enum Origin {
    /// Steady recorded it as it happened.
    Live,
    /// Steady caught it up after another program wrote to the Harness session.
    External,
    /// A Migration brought it in.
    Migrated,
}

/// The answer to an item that waited on the user: an approval request or a question.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
pub struct Resolution {
    /// The answer, shaped by the kind of item it answers: an [`ApprovalAnswer`] for an
    /// [`ItemKind::ApprovalRequest`] and a [`QuestionAnswer`] for an [`ItemKind::Question`].
    /// It stays JSON so that the answer to an unknown kind of item still decodes.
    pub answer: Value,
    /// The Device that answered, or `None` when the answer came over the Unix socket or SSH,
    /// which need no Device, when a Thread answered, or when nobody did.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub device_id: Option<DeviceId>,
    /// The Thread that answered, if one did instead of the user: a parent can answer the
    /// question of its Delegated thread. A Thread never answers an approval request.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thread_id: Option<ThreadId>,
}

/// The answer to an [`ItemKind::ApprovalRequest`].
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
pub struct ApprovalAnswer {
    /// What was decided.
    pub decision: ApprovalDecision,
    /// The [`ApprovalOption::id`] that was chosen, when the answer picked one of the request's
    /// options.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub option_id: Option<ApprovalOptionId>,
    /// What the user told the Harness along with the answer, such as why it was denied.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
}

/// One way to answer an [`ItemKind::ApprovalRequest`].
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
pub struct ApprovalOption {
    /// The id to answer with, unique within the request.
    pub id: ApprovalOptionId,
    /// What choosing it does.
    pub kind: ApprovalOptionKind,
    /// Short text to show for it.
    pub label: String,
}

/// What choosing an [`ApprovalOption`] does.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[serde(rename_all = "snake_case")]
pub enum ApprovalOptionKind {
    /// Allows this one action.
    AllowOnce,
    /// Allows this action and later ones like it, as far as the Harness defines that.
    AllowAlways,
    /// Denies this one action.
    DenyOnce,
    /// Denies this action and later ones like it, as far as the Harness defines that.
    DenyAlways,
}

/// Why a Turn started.
#[derive(Debug, Clone, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum TurnCause {
    /// Somebody sent a message.
    #[default]
    Message,
    /// Background work ended, or had something to report while it runs, such as a monitor.
    BackgroundWork {
        /// The entries known to have ended, with their descriptions. Empty when the work goes on
        /// or when the Harness doesn't say which entry it was.
        #[serde(default)]
        finished: Vec<BackgroundWork>,
    },
    /// The Harness started it for another reason, such as a wake-up it had scheduled.
    Harness,
}

impl TurnCause {
    /// Whether this cause is the default [`TurnCause::Message`], which is omitted on the wire.
    pub fn is_message(&self) -> bool {
        *self == Self::Message
    }
}

/// What became of an approval request.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[serde(rename_all = "snake_case")]
pub enum ApprovalDecision {
    /// The user allowed this one call.
    AllowOnce,
    /// The user allowed this call and the ones like it from now on.
    AllowAlways,
    /// The user refused.
    Deny,
    /// Nobody decided: the Harness withdrew the request, or its process was lost.
    Cancelled,
}

/// The answer to an [`ItemKind::Question`].
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum QuestionAnswer {
    /// The user answered, or the Thread that [`Resolution::thread_id`] names.
    Answered {
        /// One answer to each of the question's prompts.
        answers: Vec<PromptAnswer>,
    },
    /// The user dismissed the question, to reply with a message instead.
    Dismissed,
    /// Nobody answered: the Harness withdrew the question, or its process was lost.
    Cancelled,
}

/// The answer to one [`QuestionPrompt`]. One with no choices and no text skips the prompt.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
pub struct PromptAnswer {
    /// The prompt this answers.
    pub prompt_id: PromptId,
    /// The choices picked.
    pub choices: Vec<ChoiceId>,
    /// The answer typed instead of picking a choice, or beside the ones picked, where
    /// [`QuestionPrompt::free_text`] allows it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub other: Option<String>,
}

/// An item's kind, with the state that belongs to that kind.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ItemKind {
    /// A Turn began. The entry's Turn id names it.
    TurnStarted {
        /// Why the Turn started. Omitted on the wire when it is a message, so older entries
        /// with no cause still decode as [`TurnCause::Message`].
        #[serde(default, skip_serializing_if = "TurnCause::is_message")]
        #[cfg_attr(feature = "ts", ts(optional = nullable, as = "Option<TurnCause>"))]
        cause: TurnCause,
    },
    /// A Turn ended.
    TurnFinished {
        /// How it ended.
        outcome: TurnOutcome,
    },
    /// A message to the agent, from the user unless it has a `sender`.
    ///
    /// An [`Origin::Live`] message outside any Subagent gets its Turn once, from the entry that
    /// creates it or from exactly one [`Patch::SetTurn`], and keeps it. So its
    /// [`Item::turn_id`] says what has become of it:
    ///
    /// - None: the agent hasn't read it, and it waits for a Turn. A message kept for the Harness's
    ///   next process gets no entry until a process takes it or Steady gives up on it.
    /// - A Turn: the agent read it in that Turn, when the entry that names the Turn was recorded.
    ///   Where the Harness doesn't report that it read a steer, that is when the Turn ends. When
    ///   Steady gave up on the message, it is a Turn Steady wrote for that, whose
    ///   [`ItemKind::TurnFinished`] has the outcome.
    ///
    /// A message that was withdrawn before the agent read it gets a [`Patch::Withdraw`] instead,
    /// and never a Turn. One that Steady still holds has no item yet: it is in the Thread's
    /// [queue](crate::thread::ThreadQueue).
    ///
    /// The Thread is working exactly when a Turn is running or a message waits for one.
    UserMessage {
        /// The message text.
        text: String,
        /// Files sent with the message.
        attachments: Vec<Attachment>,
        /// Whether it was taken back before the agent read it, so the agent never will.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        #[cfg_attr(feature = "ts", ts(optional = nullable, as = "Option<bool>"))]
        withdrawn: bool,
        /// Who sent it, if not the user. Absent means the user, as in every older entry.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        sender: Option<MessageSender>,
    },
    /// A message from the agent, streamed by [`Patch::AppendText`].
    AssistantMessage {
        /// The text so far.
        text: String,
    },
    /// The agent's visible reasoning, streamed by [`Patch::AppendText`].
    Reasoning {
        /// The text so far.
        text: String,
    },
    /// A tool the agent called. Its output streams by [`Patch::AppendOutput`], the files it
    /// returned come by [`Patch::AddAttachments`], and its status changes by
    /// [`Patch::SetStatus`].
    ToolCall {
        /// The Harness's id for the call.
        call_id: ToolCallId,
        /// The tool's name, as the Harness reports it.
        tool_name: String,
        /// What sort of tool it is.
        tool_kind: ToolKind,
        /// The tool's input.
        input: Value,
        /// A short description of the call for display.
        title: String,
        /// The output so far.
        output: String,
        /// The files it returned, such as screenshots, in the Harness's order. Omitted on the wire
        /// when there are none, as in every older entry.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        #[cfg_attr(
            feature = "ts",
            ts(optional = nullable, as = "Option<Vec<ToolAttachment>>")
        )]
        attachments: Vec<ToolAttachment>,
        /// Where the call has got to.
        status: ItemStatus,
    },
    /// The Harness asks whether it may call a tool. It waits until [`Patch::Resolve`] records
    /// an [`ApprovalAnswer`].
    ApprovalRequest {
        /// The Harness's id for the request.
        request_id: HarnessRequestId,
        /// The tool call that waits on the answer, if the Harness names it.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        call_id: Option<ToolCallId>,
        /// The tool's name, as the Harness reports it.
        tool_name: String,
        /// What sort of tool it is.
        tool_kind: ToolKind,
        /// The input the tool would get.
        input: Value,
        /// A short description of the call for display.
        title: String,
        /// Whether the Harness takes [`ApprovalDecision::AllowAlways`] as an answer.
        can_always_allow: bool,
        /// Why the Harness asks, if it says so.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        reason: Option<String>,
        /// The possible answers the Harness offered, in the order to show them.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        #[cfg_attr(
            feature = "ts",
            ts(optional = nullable, as = "Option<Vec<ApprovalOption>>")
        )]
        options: Vec<ApprovalOption>,
    },
    /// The agent asks the user something. It waits until [`Patch::Resolve`] records a
    /// [`QuestionAnswer`].
    Question {
        /// The Harness's id for the question.
        request_id: HarnessRequestId,
        /// What it asks. A Harness can ask several things at once, which are answered
        /// together.
        prompts: Vec<QuestionPrompt>,
        /// Whether the agent waits for the answer before it goes on. Absent means it does.
        ///
        /// Only a blocking question makes the Thread `waiting_on_user` and makes Steady refuse a
        /// steer. No Harness Stead drives yet sends `false`: it is reserved for native Codex,
        /// which can ask while it keeps working.
        #[serde(default = "blocks_by_default")]
        blocking: bool,
    },
    /// The plan the agent proposes, which [`Patch::SetPlan`] rewrites.
    Plan {
        /// The latest plan, as Markdown.
        text: String,
    },
    /// The agent's list of what it has to do, which [`Patch::SetTodos`] rewrites.
    TodoList {
        /// The latest list, in the agent's order.
        todos: Vec<Todo>,
    },
    /// What a Turn changed in the working tree: the difference between its two checkpoints.
    TurnDiff {
        /// The checkpoint from the start of the Turn.
        start_ref: CheckpointRef,
        /// The checkpoint from the end of the Turn.
        end_ref: CheckpointRef,
    },
    /// How full the model's context window is, which [`Patch::SetContextUsage`] updates.
    ContextUsage {
        /// The tokens in the context window.
        used_tokens: u64,
        /// The most tokens it can hold, if known.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        window_tokens: Option<u64>,
    },
    /// A Subagent started. The item's own scope is the Subagent that started this one, or none
    /// if the Thread's agent did. [`Patch::SetStatus`] records how it ends.
    SubagentStarted {
        /// The Subagent, which the items it produces have as their scope.
        subagent_id: SubagentId,
        /// What it was started to do.
        description: String,
        /// The ids the Harness knows it by.
        harness_ids: Vec<HarnessSubagentId>,
        /// The Harness's name for the model it runs on, if the Harness says.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        model: Option<String>,
        /// The prompt the Subagent was started with, when the Harness reported one.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        prompt: Option<String>,
        /// Where its work has got to.
        status: ItemStatus,
    },
    /// A Handoff started a Harness session from a digest of the Thread log.
    Handoff {
        /// The [`Item::session_index`] of the Harness session that couldn't continue, or
        /// `None` when it is another Thread's: a Fork's belongs to the parent Thread, which
        /// [`ItemKind::ForkOrigin`] names.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        from_session_index: Option<u32>,
        /// The [`Item::session_index`] of the new Harness session.
        to_session_index: u32,
        /// Why the session couldn't continue natively.
        reason: HandoffReason,
        /// The estimated size of the digest, in tokens.
        digest_tokens: u64,
    },
    /// A Rewind took the Thread back to an earlier item. Each item it left behind gets a
    /// [`Patch::MarkRewound`] with the same Rewind id. This marker isn't one of them.
    Rewind {
        /// The Rewind's id.
        rewind_id: RewindId,
        /// The last item the Thread keeps. Where a
        /// [`ThreadRewindBefore`](crate::request::RequestBody::ThreadRewindBefore) keeps none,
        /// it is the message that was rewound to before.
        target_item_id: ItemId,
    },
    /// A Fresh session began. The agent knows nothing of the items before it.
    FreshSession,
    /// The Thread switched to another Harness profile.
    ProfileChanged {
        /// The profile it ran under before.
        from_profile: ProfileSlug,
        /// The profile it runs under now.
        to_profile: ProfileSlug,
        /// How its context came along.
        switch: ProfileSwitch,
    },
    /// Another program wrote to the Harness session, and Steady caught the Thread log up. The
    /// items it caught up have [`Origin::External`].
    ExternalCatchUp,
    /// Where a Fork came from. It is the first item of the forked Thread.
    ForkOrigin {
        /// The Thread it was forked from.
        parent_thread_id: ThreadId,
        /// The item in that Thread it was forked at.
        parent_item_id: ItemId,
    },
    /// A link to another Thread.
    ThreadLink {
        /// The other Thread.
        thread_id: ThreadId,
        /// What the other Thread is to this one.
        relation: ThreadRelation,
    },
    /// Something the user should know, such as a Harness version Stead wasn't tested with.
    Notice {
        /// How serious it is.
        level: NoticeLevel,
        /// What it says.
        text: String,
    },
    /// An item kind this build doesn't know, or an item [too large](limit) to send. Views show
    /// it as a placeholder.
    Unknown {
        /// The kind name it was sent with, or the type of the unknown patch it came from.
        name: String,
        /// The JSON this build couldn't decode: the item's `type` field and kind-specific
        /// fields, or the whole patch. The item's common fields stay on the [`Item`]. When it
        /// was too large to send, a text that says so.
        raw: Value,
    },
}

impl ItemKind {
    /// Every kind name this build decodes, including `unknown` itself. A name missing here
    /// decodes as unknown, which the golden tests catch.
    const NAMES: &[&str] = &[
        "turn_started",
        "turn_finished",
        "user_message",
        "assistant_message",
        "reasoning",
        "tool_call",
        "approval_request",
        "question",
        "plan",
        "todo_list",
        "turn_diff",
        "context_usage",
        "subagent_started",
        "handoff",
        "rewind",
        "fresh_session",
        "profile_changed",
        "external_catch_up",
        "fork_origin",
        "thread_link",
        "notice",
        "unknown",
    ];
}

/// How a Turn ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum TurnOutcome {
    /// The agent finished and is waiting for the user.
    Completed,
    /// The Turn stopped on an error.
    Failed,
    /// Something stopped the Turn before the agent finished.
    Interrupted {
        /// What stopped it.
        reason: InterruptReason,
    },
}

/// What interrupted a Turn.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[serde(rename_all = "snake_case")]
pub enum InterruptReason {
    /// The user stopped it.
    User,
    /// Steady restarted while the Turn ran.
    SteadyRestart,
    /// The holder process running the Harness was lost.
    HolderLost,
}

/// Who sent an [`ItemKind::UserMessage`] that the user didn't.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum MessageSender {
    /// Stead itself. Such a message is never something the user said or did.
    Stead {
        /// Why Stead sent it: one reason for each thing the message tells the agent, in the
        /// message's order. Empty when Steady only recognized the message in a Harness session.
        reasons: Vec<SteadReason>,
    },
}

/// One reason for a message from [Stead](MessageSender::Stead).
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
pub struct SteadReason {
    /// What happened.
    #[serde(rename = "type")]
    pub kind: SteadReasonKind,
    /// The other Threads it is about, if there are any.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    #[cfg_attr(feature = "ts", ts(optional = nullable, as = "Option<Vec<ThreadId>>"))]
    pub threads: Vec<ThreadId>,
}

/// What a [`SteadReason`] is about. A name this build doesn't know decodes as
/// [`SteadReasonKind::Unknown`], which keeps it.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[serde(rename_all = "snake_case")]
pub enum SteadReasonKind {
    /// A Turn was interrupted without the user asking for it, and the agent is to go on.
    InterruptedTurn,
    /// Background work was lost along with the Harness's process.
    LostBackgroundWork,
    /// The Thread resumed after pausing on a usage limit.
    UsageLimitReset,
    /// A reason that only a newer build knows, by its name.
    #[serde(untagged)]
    Unknown(String),
}

/// An Attachment that Steady stores, for a message, a Draft or a tool call. It says enough to show
/// the file without having it.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
pub struct StoredAttachment {
    /// Which file. It names the file in a request.
    pub content_ref: ContentRef,
    /// The file's name, without a directory.
    pub name: String,
    /// What the file holds, as Steady tells from its content, such as `image/png` or
    /// `application/pdf`. It is `application/octet-stream` when Steady can't tell.
    pub media_type: String,
    /// The file's size in bytes.
    pub size: u64,
    /// How large an image is, when Steady can tell.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dimensions: Option<ImageDimensions>,
}

/// How large an image is, in pixels as they are stored, before any rotation that its metadata asks
/// for.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
pub struct ImageDimensions {
    /// How wide it is.
    pub width: u32,
    /// How high it is.
    pub height: u32,
}

/// A file sent with a user message.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Attachment {
    /// A file on the Thread's Environment that a Harness session refers to, and Steady doesn't
    /// store.
    Path {
        /// The file's path on the Environment.
        path: String,
    },
    /// A file that Steady stores.
    Content(StoredAttachment),
}

impl Attachment {
    /// The file, if Steady stores it.
    pub fn stored(&self) -> Option<&StoredAttachment> {
        match self {
            Self::Content(stored) => Some(stored),
            Self::Path { .. } => None,
        }
    }
}

/// A file that a tool returned.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ToolAttachment {
    /// One that Steady stores.
    Content(StoredAttachment),
    /// One that Steady doesn't store, because it is larger than
    /// [`MAX_ATTACHMENT_LEN`](crate::request::MAX_ATTACHMENT_LEN) or couldn't be written.
    LeftOut {
        /// What the file held, as in [`StoredAttachment::media_type`].
        media_type: String,
        /// The file's size in bytes.
        size: u64,
    },
}

impl ToolAttachment {
    /// The file, if Steady stores it.
    pub fn stored(&self) -> Option<&StoredAttachment> {
        match self {
            Self::Content(stored) => Some(stored),
            Self::LeftOut { .. } => None,
        }
    }
}

/// What sort of tool a tool call used.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[serde(rename_all = "snake_case")]
pub enum ToolKind {
    /// Runs a command.
    Command,
    /// Changes files.
    Edit,
    /// Reads files.
    Read,
    /// Searches files or the web.
    Search,
    /// Calls an MCP server's tool.
    Mcp,
    /// Anything else.
    Other,
}

/// One thing an [`ItemKind::Question`] asks.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
pub struct QuestionPrompt {
    /// The id to answer with.
    pub id: PromptId,
    /// A few words that say what it is about, if the Harness gives any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub header: Option<String>,
    /// The question.
    pub text: String,
    /// The answers it offers, which may be none.
    pub choices: Vec<QuestionChoice>,
    /// Whether the user may pick more than one choice.
    pub multi_select: bool,
    /// Whether the user may type an answer of their own. Some Harnesses only take a choice.
    pub free_text: bool,
    /// Whether the prompt can't be skipped.
    pub required: bool,
    /// The answer to start from, if the Harness gives one. It is no answer until the user
    /// sends it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default: Option<PromptDefault>,
    /// The fewest choices an answer that picks any can have, if there is a limit.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub min_choices: Option<u32>,
    /// The most choices an answer can have, if there is a limit. Without
    /// [`multi_select`](Self::multi_select) it is 1 in any case.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_choices: Option<u32>,
}

/// The answer that a [`QuestionPrompt`] starts from.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum PromptDefault {
    /// Text to start from.
    Text {
        /// The text.
        text: String,
    },
    /// Choices that start out picked.
    Choices {
        /// The choices.
        choices: Vec<ChoiceId>,
    },
}

/// An answer a [`QuestionPrompt`] offers.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
pub struct QuestionChoice {
    /// The id to answer with.
    pub id: ChoiceId,
    /// The answer as the user reads it. Two choices of a prompt can have the same label.
    pub label: String,
    /// What picking it means, if the Harness says.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    /// What picking it would give, such as a mockup or some code, as Markdown.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub preview: Option<String>,
}

/// One thing on an agent's [`ItemKind::TodoList`].
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
pub struct Todo {
    /// What there is to do.
    pub text: String,
    /// Where it has got to.
    pub status: TodoStatus,
}

/// Where a [`Todo`] has got to.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[serde(rename_all = "snake_case")]
pub enum TodoStatus {
    /// Not started yet.
    Pending,
    /// Being worked on.
    InProgress,
    /// Done.
    Completed,
}

/// Why a Handoff was needed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[serde(rename_all = "snake_case")]
pub enum HandoffReason {
    /// The Thread switched to a Harness profile with another Continuation key.
    ProfileSwitch,
    /// The Harness couldn't fork at the chosen item.
    Fork,
    /// The Harness couldn't rewind to the chosen item.
    Rewind,
    /// The Harness session couldn't be resumed.
    Recovery,
}

/// How a Thread's context came along when it switched Harness profile.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[serde(rename_all = "snake_case")]
pub enum ProfileSwitch {
    /// The new profile continues the same Harness session.
    Native,
    /// The new profile starts a Harness session with a Handoff.
    Handoff,
}

/// What a linked Thread is to the Thread that links it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[serde(rename_all = "snake_case")]
pub enum ThreadRelation {
    /// A Delegated thread that this Thread started.
    Delegated,
}

/// How serious an [`ItemKind::Notice`] is.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[serde(rename_all = "snake_case")]
pub enum NoticeLevel {
    /// Worth knowing.
    Info,
    /// Something may not work as expected.
    Warning,
    /// Something went wrong.
    Error,
}

/// Where an item's work has got to.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[serde(rename_all = "snake_case")]
pub enum ItemStatus {
    /// Not started yet.
    Pending,
    /// Running.
    InProgress,
    /// Finished.
    Completed,
    /// Finished with an error.
    Failed,
    /// Stopped before it finished.
    Stopped,
}

/// A change to an existing item's state.
///
/// [`fold`] ignores a patch whose item isn't in the items, and a patch that doesn't apply
/// to the item's kind.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Patch {
    /// Appends streamed text to an assistant message or reasoning.
    AppendText {
        /// The text to append.
        text: String,
    },
    /// Appends live output to a tool call.
    AppendOutput {
        /// The output to append.
        output: String,
    },
    /// Adds files that a tool call returned, after those it has.
    AddAttachments {
        /// The files to add.
        attachments: Vec<ToolAttachment>,
    },
    /// Sets the status of a tool call or a Subagent.
    SetStatus {
        /// The new status.
        status: ItemStatus,
    },
    /// Replaces the text of a plan.
    SetPlan {
        /// The whole new plan, as Markdown.
        text: String,
    },
    /// Replaces the todos of a todo list.
    SetTodos {
        /// The whole new list.
        todos: Vec<Todo>,
    },
    /// Updates a context usage item.
    SetContextUsage {
        /// The tokens in the context window now.
        used_tokens: u64,
        /// The most tokens it can hold now, if known.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        window_tokens: Option<u64>,
    },
    /// Records the Harness's own id for the item. It says nothing else about the item: which
    /// Turn takes a message is for [`Patch::SetTurn`] to say.
    SetAnchor {
        /// The Harness's id.
        anchor: HarnessAnchor,
    },
    /// Records the Turn that takes the item, for a message that was sent before its Turn was
    /// known.
    ///
    /// Its entry belongs to that same Turn, and comes after the Turn's
    /// [`ItemKind::TurnStarted`] and before its [`ItemKind::TurnFinished`]. Only the entries
    /// Steady added to logs from before this patch existed come later. They are at the end of
    /// what the log was then, with the timestamp of the message.
    SetTurn {
        /// The Turn.
        turn_id: TurnId,
    },
    /// Records that a user message was taken back before the agent read it. It is the end of the
    /// message, which gets no Turn.
    Withdraw,
    /// Records the answer to an item that waited on the user.
    Resolve {
        /// The answer and who gave it.
        resolution: Resolution,
    },
    /// Marks the item as left behind by a Rewind.
    MarkRewound {
        /// The Rewind's id.
        rewind_id: RewindId,
    },
    /// A patch type this build doesn't know, or a patch [too large](limit) to send. [`fold`]
    /// shows it as an unknown item.
    Unknown {
        /// The patch type it was sent with.
        name: String,
        /// The patch's JSON as received. When it was too large to send, a text that says so.
        raw: Value,
    },
}

impl Patch {
    /// Every patch type this build decodes, including `unknown` itself. A name missing here
    /// decodes as unknown, which the golden tests catch.
    const NAMES: &[&str] = &[
        "append_text",
        "append_output",
        "add_attachments",
        "set_status",
        "set_plan",
        "set_todos",
        "set_context_usage",
        "set_anchor",
        "set_turn",
        "withdraw",
        "resolve",
        "mark_rewound",
        "unknown",
    ];
}

fn blocks_by_default() -> bool {
    true
}

/// Decodes an item's kind from the fields left over after the item's common fields, keeping
/// an unknown kind as [`ItemKind::Unknown`].
fn decode_item_kind<'de, D: Deserializer<'de>>(deserializer: D) -> Result<ItemKind, D::Error> {
    let raw = Value::Object(Map::deserialize(deserializer)?);
    decode_tagged(raw, ItemKind::NAMES, |name, raw| ItemKind::Unknown {
        name,
        raw,
    })
}

/// Decodes a patch, keeping an unknown patch type as [`Patch::Unknown`].
fn decode_patch<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Patch, D::Error> {
    let raw = Value::deserialize(deserializer)?;
    decode_tagged(raw, Patch::NAMES, |name, raw| Patch::Unknown { name, raw })
}

/// Decodes `raw` as `T` when its `type` tag is one of `names`, and otherwise keeps the tag
/// and the JSON with `unknown`.
fn decode_tagged<T: DeserializeOwned, E: de::Error>(
    raw: Value,
    names: &[&str],
    unknown: impl FnOnce(String, Value) -> T,
) -> Result<T, E> {
    let unknown_name = raw
        .get("type")
        .and_then(Value::as_str)
        .filter(|name| !names.contains(name))
        .map(str::to_owned);
    match unknown_name {
        Some(name) => Ok(unknown(name, raw)),
        None => T::deserialize(raw).map_err(de::Error::custom),
    }
}
