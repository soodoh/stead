//! Public M1 Harness event model, Subagent scopes, and harness-native anchors.
//!
//! Every adapter turns its Harness's wire protocol into one stream of [`Event`] values.
//! Each [`Event`] carries an optional harness-side Subagent [`scope`](Event::scope) and an
//! optional [`Anchor`] so Steady core can map events into the Thread log once and support
//! catch-up, Fork, and Rewind without coupling `stead-harness` to `stead-protocol`
//! (ADR 0014).

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::capabilities::Capabilities;
use crate::command::{CommandId, ContentBlock};
use crate::id::string_id;

string_id!(
    /// A Harness's own identifier for a Harness session.
    NativeSessionId
);

string_id!(
    /// A Harness's own identifier for a Subagent (such as Claude's parent tool-use id,
    /// agy's `parent_conversation_id`, or an ACP child session id).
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

    /// Creates a [`AnchorKind::AcpMessageId`] anchor.
    pub fn acp_message_id(value: impl Into<String>) -> Self {
        Self::new(AnchorKind::AcpMessageId, value)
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
    TurnStarted,
    /// A Turn finished.
    TurnFinished {
        /// How the Turn ended.
        outcome: TurnOutcome,
    },
    /// The Harness's echo of a sent user message (carrying its native anchor when known).
    UserMessage {
        /// The [`Command`](crate::command::Command) that sent the message, so that Steady can
        /// match the echo to it, or `None` when the message came from somewhere else.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        command_id: Option<CommandId>,
        /// Ordered text and attachment blocks echoed by the Harness.
        content: Vec<ContentBlock>,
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
        /// Optional structured or text result payload.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        result: Option<Value>,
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
