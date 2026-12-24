//! The layout document: how a Thread arranges its Terminals in Tabs and Panes, one part of a
//! Project's Open items.
//!
//! Steady stores one [`ThreadLayout`] per Thread and shares it with every Device. Steady and
//! the clients all check it with [`ThreadLayout::validate`] and edit it with a [`LayoutOp`],
//! so a client can show its own edit at once and Steady then stores the same document. When
//! another edit got there first, the client re-applies its operation to the newer document
//! with [`LayoutOp::reapply`].
//!
//! What differs per Device isn't in the document: the active Tab, focus and zoom.
//!
//! Fields this build doesn't know are kept in each part's `extra`, so a build that passes a
//! document on, or edits it, doesn't drop what a newer one added. Anything a build couldn't
//! safely ignore needs a new `version`, and a document of another version doesn't decode.
//!
//! A new kind of Tab doesn't need one. A build that doesn't know a Tab's `kind` keeps the whole
//! Tab as a [`TabKind::Unknown`], which every operation leaves as it is and only
//! [`LayoutOp::MoveTab`] moves. Only a whole Tab can be unknown: a terminal Tab holds nothing
//! but Terminals, so a Tab that mixes Terminals with anything else will be a new kind. A
//! client's edit may move a Tab that isn't a terminal Tab, but not add, remove or change one,
//! which Steady checks with [`ThreadLayout::check_client_edit`].

mod client_edit;
mod op;
mod validate;

pub use client_edit::ClientEditRefusal;
pub use op::{LayoutOp, LayoutRefusal, MoveDirection, Reapplied, TabPosition};
pub use validate::LayoutViolation;

pub use crate::terminal::TerminalId;

use std::fmt;

use serde::de::{self, Deserializer};
use serde::{Deserialize, Serialize, Serializer};
use serde_json::{Map, Value};

use crate::string_id::string_id;

string_id!(
    /// A Tab's id, unique within its Thread's layout. Whoever adds the Tab picks it.
    #[cfg_attr(feature = "json-schema", derive(schemars::JsonSchema))]
    TabId
);

/// How many splits may be nested in a Tab. JSON parsers cap nesting (`serde_json` at 128
/// levels), so a deeper document could be stored but never read back, once a frame wraps it.
pub const MAX_SPLIT_DEPTH: usize = 32;

/// How a Thread arranges its Terminals in Tabs and Panes: the layout document, version 1.
///
/// The conversation Tab is always the first Tab, and isn't in `tabs`. An object may carry
/// fields that aren't declared here; whoever edits the document keeps them.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[cfg_attr(feature = "json-schema", derive(schemars::JsonSchema))]
#[cfg_attr(feature = "json-schema", schemars(!try_from))]
#[serde(try_from = "Value")]
pub struct ThreadLayout {
    /// The document's version.
    pub version: LayoutVersion,
    /// Which stored document this is. Steady assigns it, and raises it with every change it
    /// stores; an operation leaves it alone. It stays below 2^53, so that it is exact as a
    /// TypeScript `number`.
    pub revision: u64,
    /// The conversation Tab's terminal Pane, or `null` until a Terminal is first opened there.
    pub conversation_pane: Option<ConversationPane>,
    /// The other Tabs, from left to right.
    pub tabs: Vec<Tab>,
    /// The fields this build doesn't know.
    #[serde(flatten)]
    #[cfg_attr(feature = "ts", ts(skip))]
    #[cfg_attr(feature = "json-schema", schemars(skip))]
    pub extra: Map<String, Value>,
}

impl ThreadLayout {
    /// The layout of a Thread that has no Terminal, at revision 0.
    pub fn new() -> Self {
        Self {
            version: LayoutVersion,
            revision: 0,
            conversation_pane: None,
            tabs: Vec::new(),
            extra: Map::new(),
        }
    }

    /// Every Terminal in the layout: the conversation Pane's, then each terminal Tab's from
    /// left to right. It doesn't look inside a Tab of an unknown kind.
    pub fn terminals(&self) -> Vec<&TerminalId> {
        let mut terminals: Vec<_> = self
            .conversation_pane
            .iter()
            .map(|pane| &pane.terminal)
            .collect();
        for root in self.tabs.iter().filter_map(Tab::root) {
            terminals.extend(root.panes().into_iter().map(|pane| &pane.pane));
        }
        terminals
    }
}

impl Default for ThreadLayout {
    fn default() -> Self {
        Self::new()
    }
}

/// Why JSON isn't a layout document this build can use.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum LayoutDecodeError {
    /// The document has another version, so this build can't tell what it means.
    UnsupportedVersion(u64),
    /// The document doesn't have the shape of its version. The text says where.
    Malformed(String),
}

impl fmt::Display for LayoutDecodeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::UnsupportedVersion(version) => write!(
                f,
                "layout version {version} isn't supported, only version {}",
                LayoutVersion::NUMBER
            ),
            Self::Malformed(reason) => write!(f, "malformed layout: {reason}"),
        }
    }
}

impl std::error::Error for LayoutDecodeError {}

impl TryFrom<Value> for ThreadLayout {
    type Error = LayoutDecodeError;

    /// Decodes a document. It looks at the version before anything else, because another
    /// version may have any shape.
    fn try_from(document: Value) -> Result<Self, Self::Error> {
        #[derive(Deserialize)]
        struct Version1 {
            version: LayoutVersion,
            revision: u64,
            conversation_pane: Option<ConversationPane>,
            tabs: Vec<Tab>,
            #[serde(flatten)]
            extra: Map<String, Value>,
        }

        if let Some(version) = document.get("version").and_then(Value::as_u64)
            && version != LayoutVersion::NUMBER
        {
            return Err(LayoutDecodeError::UnsupportedVersion(version));
        }
        let Version1 {
            version,
            revision,
            conversation_pane,
            tabs,
            extra,
        } = Version1::deserialize(document)
            .map_err(|err| LayoutDecodeError::Malformed(err.to_string()))?;
        Ok(Self {
            version,
            revision,
            conversation_pane,
            tabs,
            extra,
        })
    }
}

/// The version of the layout document this build reads and writes: the number 1.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS), ts(type = "1"))]
#[cfg_attr(feature = "json-schema", derive(schemars::JsonSchema))]
#[cfg_attr(feature = "json-schema", schemars(transform = Self::schema))]
pub struct LayoutVersion;

impl LayoutVersion {
    /// The version as a number.
    pub const NUMBER: u64 = 1;

    #[cfg(feature = "json-schema")]
    fn schema(schema: &mut schemars::Schema) {
        schema.remove("type");
        schema.insert("const".to_owned(), Self::NUMBER.into());
    }
}

impl Serialize for LayoutVersion {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_u64(Self::NUMBER)
    }
}

impl<'de> Deserialize<'de> for LayoutVersion {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        match u64::deserialize(deserializer)? {
            Self::NUMBER => Ok(Self),
            version => Err(de::Error::custom(LayoutDecodeError::UnsupportedVersion(
                version,
            ))),
        }
    }
}

/// The conversation Tab's terminal Pane. It holds one Terminal and never splits.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[cfg_attr(feature = "json-schema", derive(schemars::JsonSchema))]
pub struct ConversationPane {
    /// The Terminal it shows.
    pub terminal: TerminalId,
    /// Whether it shows, on every Device. Hiding it keeps its Terminal running.
    pub visible: bool,
    /// The fields this build doesn't know.
    #[serde(flatten)]
    #[cfg_attr(feature = "ts", ts(skip))]
    #[cfg_attr(feature = "json-schema", schemars(skip))]
    pub extra: Map<String, Value>,
}

/// A Tab other than the conversation Tab.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[cfg_attr(feature = "json-schema", derive(schemars::JsonSchema))]
pub struct Tab {
    /// The Tab's id.
    pub id: TabId,
    /// What sort of Tab it is, tagged by a `kind` field, and what it shows.
    #[serde(flatten)]
    pub kind: TabKind,
}

impl Tab {
    /// What a terminal Tab holds, or `None` for a Tab of any other kind.
    fn root(&self) -> Option<&LayoutNode> {
        match &self.kind {
            TabKind::Terminal { root, .. } => Some(root),
            TabKind::Unknown { .. } => None,
        }
    }

    fn root_mut(&mut self) -> Option<&mut LayoutNode> {
        match &mut self.kind {
            TabKind::Terminal { root, .. } => Some(root),
            TabKind::Unknown { .. } => None,
        }
    }
}

/// What a [`Tab`] shows.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[cfg_attr(feature = "json-schema", derive(schemars::JsonSchema))]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum TabKind {
    /// One or more Panes. Each shows a Terminal and nothing else: a Tab that mixes Terminals
    /// with anything else will be a new kind.
    Terminal {
        /// The name the user gave the Tab, or `null` to title it by its program.
        name: Option<String>,
        /// Its Pane, or the split that holds its Panes.
        root: LayoutNode,
        /// The Tab's fields this build doesn't know.
        #[serde(flatten)]
        #[cfg_attr(feature = "ts", ts(skip))]
        #[cfg_attr(feature = "json-schema", schemars(skip))]
        extra: Map<String, Value>,
    },
    /// A kind this build doesn't know. Its Tab encodes back to the JSON it came from, and
    /// clients show it as a placeholder.
    // The TypeScript type is spelled out because ts-rs gives an untagged variant with named fields
    // the enum's tag. TypeScript has no type for "any string but `terminal`", so comparing `kind`
    // doesn't narrow a `Tab` there; a client needs a type guard.
    #[serde(untagged)]
    #[cfg_attr(
        feature = "ts",
        ts(type = "{ kind: string, [key: string]: JsonValue, }")
    )]
    Unknown {
        /// The kind name, which is none of the other kinds'.
        #[cfg_attr(feature = "json-schema", schemars(extend("not" = { "const": "terminal" })))]
        kind: String,
        /// The Tab's other fields, except its id.
        #[serde(flatten)]
        #[cfg_attr(feature = "json-schema", schemars(skip))]
        extra: Map<String, Value>,
    },
}

// Not derived, because serde would take a malformed terminal Tab for an unknown kind, or else
// couldn't say what is wrong with it.
impl<'de> Deserialize<'de> for TabKind {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        #[derive(Deserialize)]
        struct Terminal {
            name: Option<String>,
            root: LayoutNode,
            #[serde(flatten)]
            extra: Map<String, Value>,
        }

        let mut fields = Map::deserialize(deserializer)?;
        let kind = fields
            // `remove` would move the last key into the gap.
            .shift_remove("kind")
            .ok_or_else(|| de::Error::missing_field("kind"))?;
        let kind = String::deserialize(kind).map_err(de::Error::custom)?;
        if kind != "terminal" {
            return Ok(Self::Unknown {
                kind,
                extra: fields,
            });
        }
        let Terminal { name, root, extra } =
            Terminal::deserialize(Value::Object(fields)).map_err(de::Error::custom)?;
        Ok(Self::Terminal { name, root, extra })
    }
}

/// A place in a terminal Tab: a Pane, told by its `pane` field, or a split, told by its
/// `split` field.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[cfg_attr(feature = "json-schema", derive(schemars::JsonSchema))]
#[serde(untagged)]
pub enum LayoutNode {
    /// A Pane.
    Pane(PaneNode),
    /// A split, which divides its area between its children.
    Split(SplitNode),
}

impl LayoutNode {
    /// The Panes in this node, in order: from left to right in a `beside` split, and from top
    /// to bottom in a `below` split.
    pub fn panes(&self) -> Vec<&PaneNode> {
        match self {
            Self::Pane(pane) => vec![pane],
            Self::Split(split) => split
                .children
                .iter()
                .flat_map(|child| child.node.panes())
                .collect(),
        }
    }
}

// Not derived, because serde's untagged enums take a node with both fields as a Pane, and
// can't say what is wrong with a node.
impl<'de> Deserialize<'de> for LayoutNode {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let fields = Map::deserialize(deserializer)?;
        match (fields.contains_key("pane"), fields.contains_key("split")) {
            (true, false) => PaneNode::deserialize(Value::Object(fields)).map(Self::Pane),
            (false, true) => SplitNode::deserialize(Value::Object(fields)).map(Self::Split),
            _ => {
                return Err(de::Error::custom(
                    "a layout node needs either a `pane` or a `split`",
                ));
            }
        }
        .map_err(de::Error::custom)
    }
}

/// A Pane, showing one Terminal.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[cfg_attr(feature = "json-schema", derive(schemars::JsonSchema))]
#[cfg_attr(feature = "json-schema", schemars(extend("not" = { "required": ["split"] })))]
pub struct PaneNode {
    /// The Terminal it shows.
    pub pane: TerminalId,
    /// The fields this build doesn't know.
    #[serde(flatten)]
    #[cfg_attr(feature = "ts", ts(skip))]
    #[cfg_attr(feature = "json-schema", schemars(skip))]
    pub extra: Map<String, Value>,
}

/// A split: two or more children sharing its area.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[cfg_attr(feature = "json-schema", derive(schemars::JsonSchema))]
#[cfg_attr(feature = "json-schema", schemars(extend("not" = { "required": ["pane"] })))]
pub struct SplitNode {
    /// Where each child goes from the one before it.
    pub split: SplitDirection,
    /// The children, in order. There are at least two.
    #[cfg_attr(feature = "json-schema", schemars(length(min = 2)))]
    pub children: Vec<SplitChild>,
    /// The fields this build doesn't know.
    #[serde(flatten)]
    #[cfg_attr(feature = "ts", ts(skip))]
    #[cfg_attr(feature = "json-schema", schemars(skip))]
    pub extra: Map<String, Value>,
}

/// Where a new or later part of a split goes.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[cfg_attr(feature = "json-schema", derive(schemars::JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum SplitDirection {
    /// To the right.
    Beside,
    /// Underneath.
    Below,
}

/// One part of a split.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[cfg_attr(feature = "json-schema", derive(schemars::JsonSchema))]
pub struct SplitChild {
    /// Its share of the split's area, relative to the other children's weights. It is above
    /// zero.
    pub weight: Weight,
    /// What it holds.
    pub node: LayoutNode,
    /// The fields this build doesn't know.
    #[serde(flatten)]
    #[cfg_attr(feature = "ts", ts(skip))]
    #[cfg_attr(feature = "json-schema", schemars(skip))]
    pub extra: Map<String, Value>,
}

/// A [`SplitChild`]'s weight: a finite number. [`ThreadLayout::validate`] checks that it is
/// above zero.
#[derive(Clone, Copy, Debug, PartialEq, PartialOrd, Serialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[cfg_attr(feature = "json-schema", derive(schemars::JsonSchema))]
#[cfg_attr(feature = "json-schema", schemars(extend("exclusiveMinimum" = 0)))]
#[serde(transparent)]
pub struct Weight(f64);

// A weight is never NaN, so it always equals itself.
impl Eq for Weight {}

impl Weight {
    /// The weight of each part of a new split.
    pub const ONE: Self = Self(1.0);

    /// The weight `value`, or `None` when it isn't finite, which JSON can't carry.
    pub fn new(value: f64) -> Option<Self> {
        value.is_finite().then_some(Self(value))
    }

    /// The weight as a number.
    pub fn get(self) -> f64 {
        self.0
    }

    fn is_positive(self) -> bool {
        self.0 > 0.0
    }
}

impl<'de> Deserialize<'de> for Weight {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let value = f64::deserialize(deserializer)?;
        Self::new(value).ok_or_else(|| de::Error::custom("a weight must be finite"))
    }
}
