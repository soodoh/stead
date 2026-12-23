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
//! View can show a placeholder instead of failing.

mod fold;

pub use fold::{Items, changed_item, fold};

use crate::Timestamp;
use serde::de::{self, DeserializeOwned};
use serde::{Deserialize, Deserializer, Serialize};
use serde_json::{Map, Value};
use std::fmt;

macro_rules! string_id {
    ($(#[$doc:meta])* $name:ident) => {
        $(#[$doc])*
        #[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
        #[cfg_attr(feature = "ts", derive(ts_rs::TS))]
        #[serde(transparent)]
        pub struct $name(pub String);

        impl $name {
            /// Wraps an id received from or assigned by Steady.
            pub fn new(id: impl Into<String>) -> Self {
                Self(id.into())
            }

            /// The id as it appears on the wire.
            pub fn as_str(&self) -> &str {
                &self.0
            }
        }

        impl fmt::Display for $name {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str(&self.0)
            }
        }
    };
}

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
    /// The Subagent the item belongs to, or `None` for the Thread itself.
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
    /// Steady caught it up after a Takeover.
    DuringTakeover,
    /// Steady caught it up after another program wrote to the Harness session.
    External,
    /// A Migration brought it in.
    Migrated,
}

/// The answer to an item that waited on the user, such as an approval request or a question.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
pub struct Resolution {
    /// The answer, shaped by the kind of item it answers.
    pub answer: Value,
    /// The Device that answered, or `None` when the answer came over the Unix socket or SSH,
    /// which need no Device.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub device_id: Option<DeviceId>,
}

/// An item's kind, with the state that belongs to that kind.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ItemKind {
    /// A Turn began. The entry's Turn id names it.
    TurnStarted,
    /// A Turn ended.
    TurnFinished {
        /// How it ended.
        outcome: TurnOutcome,
    },
    /// A message the user sent.
    ///
    /// An [`Origin::Live`] message outside any Subagent gets its Turn once, from the entry that
    /// creates it or from exactly one [`Patch::SetTurn`], and keeps it. So its
    /// [`Item::turn_id`] says what has become of it:
    ///
    /// - None: it waits for a Turn. A message kept for the Harness's next process gets no entry
    ///   until a process takes it or Steady gives up on it.
    /// - A Turn: that Turn took it. When Steady gave up on the message, it is a Turn Steady
    ///   wrote for that, whose [`ItemKind::TurnFinished`] has the outcome.
    ///
    /// The Thread is working exactly when a Turn is running or such a message waits.
    UserMessage {
        /// The message text.
        text: String,
        /// Files sent with the message.
        attachments: Vec<Attachment>,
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
    /// A tool the agent called. Its output streams by [`Patch::AppendOutput`], and its
    /// status changes by [`Patch::SetStatus`].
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
        /// Where the call has got to.
        status: ItemStatus,
    },
    /// An item kind this build doesn't know. Views show it as a placeholder.
    Unknown {
        /// The kind name it was sent with, or the type of the unknown patch it came from.
        name: String,
        /// The JSON this build couldn't decode: the item's `type` field and kind-specific
        /// fields, or the whole patch. The item's common fields stay on the [`Item`].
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

/// A file sent with a user message.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Attachment {
    /// A file on the Thread's Environment.
    Path {
        /// The file's path on the Environment.
        path: String,
    },
    /// Content Steady stores.
    Content {
        /// Which content.
        content_ref: ContentRef,
    },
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
    /// Sets a tool call's status.
    SetStatus {
        /// The new status.
        status: ItemStatus,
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
    /// A patch type this build doesn't know. [`fold`] shows it as an unknown item.
    Unknown {
        /// The patch type it was sent with.
        name: String,
        /// The patch's JSON as received.
        raw: Value,
    },
}

impl Patch {
    /// Every patch type this build decodes, including `unknown` itself. A name missing here
    /// decodes as unknown, which the golden tests catch.
    const NAMES: &[&str] = &[
        "append_text",
        "append_output",
        "set_status",
        "set_anchor",
        "set_turn",
        "resolve",
        "mark_rewound",
        "unknown",
    ];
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
