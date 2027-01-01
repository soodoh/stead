//! [`fold`]: Thread log entries in, the items a View shows out.

use super::{Entry, EntryBody, Item, ItemId, ItemKind, Patch};
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use std::collections::HashMap;

/// The items folded from a Thread log, in the order they were created.
///
/// On the wire, items are a JSON array, which is how a snapshot carries them. Decoding a
/// snapshot keeps the last of any items that share an id, at the first one's position, as
/// creating them one at a time would.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Items {
    items: Vec<Item>,
    positions: HashMap<ItemId, usize>,
}

impl Items {
    /// No items.
    pub fn new() -> Self {
        Self::default()
    }

    /// The item with this id.
    pub fn get(&self, id: &ItemId) -> Option<&Item> {
        self.positions.get(id).map(|&at| &self.items[at])
    }

    /// The items in the order they were created.
    pub fn as_slice(&self) -> &[Item] {
        &self.items
    }

    /// How many items there are.
    pub fn len(&self) -> usize {
        self.items.len()
    }

    /// Whether there are no items.
    pub fn is_empty(&self) -> bool {
        self.items.is_empty()
    }

    fn insert(&mut self, item: Item) {
        match self.positions.get(&item.id) {
            Some(&at) => self.items[at] = item,
            None => {
                self.positions.insert(item.id.clone(), self.items.len());
                self.items.push(item);
            }
        }
    }
}

impl FromIterator<Item> for Items {
    fn from_iter<I: IntoIterator<Item = Item>>(items: I) -> Self {
        let mut folded = Self::new();
        for item in items {
            folded.insert(item);
        }
        folded
    }
}

impl IntoIterator for Items {
    type Item = Item;
    type IntoIter = std::vec::IntoIter<Item>;

    /// The items in the order they were created.
    fn into_iter(self) -> Self::IntoIter {
        self.items.into_iter()
    }
}

impl Serialize for Items {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        self.items.serialize(serializer)
    }
}

impl<'de> Deserialize<'de> for Items {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        Vec::<Item>::deserialize(deserializer).map(Items::from_iter)
    }
}

/// The id of the item that folding `entry` adds or changes, so that a View can redraw only
/// that one. A patch that [`fold`] ignores still names its item.
pub fn changed_item(entry: &Entry) -> ItemId {
    match &entry.body {
        EntryBody::Create { item } => item.id.clone(),
        EntryBody::Patch {
            item_id,
            patch: Patch::Unknown { .. },
        } => placeholder_id(item_id, entry.seq),
        EntryBody::Patch { item_id, .. } => item_id.clone(),
    }
}

/// The id of the item an unknown patch of `item_id` at `seq` becomes.
fn placeholder_id(item_id: &ItemId, seq: u64) -> ItemId {
    ItemId(format!("{item_id}#{seq}"))
}

/// Applies one entry to the items and returns the result.
///
/// - Creating an item adds it after every existing item, or replaces the item with the same
///   id in place. The item takes the entry's Turn id.
/// - [`Patch::SetTurn`] replaces the item's Turn id with the patch's, whatever the item's kind.
/// - A patch whose item isn't in `items` is ignored, so a client that holds only a
///   [tail window](crate::stream#tail-windows) of a Thread log can fold every entry. That
///   goes for an unknown patch too, which adds no item then.
/// - A patch that doesn't apply to its item's kind, such as appended text on a tool call,
///   is ignored.
/// - An unknown patch adds an [`ItemKind::Unknown`] item with the patch's type and JSON, in
///   its item's scope, Harness session and origin and the entry's Turn. Its id is the item's
///   id, `#`, and the entry's seq.
///
/// Folding entries one at a time from no items gives the same items as folding the rest of
/// the entries onto a snapshot of the items folded so far.
pub fn fold(mut items: Items, entry: &Entry) -> Items {
    match &entry.body {
        EntryBody::Create { item } => items.insert(Item {
            turn_id: entry.turn_id.clone(),
            ..item.clone()
        }),
        EntryBody::Patch { item_id, patch } => {
            if let Some(&at) = items.positions.get(item_id)
                && let Some(placeholder) = apply(&mut items.items[at], patch, entry)
            {
                items.insert(placeholder);
            }
        }
    }
    items
}

/// Applies `patch` to `item`, returning the placeholder item an unknown patch becomes.
fn apply(item: &mut Item, patch: &Patch, entry: &Entry) -> Option<Item> {
    match (patch, &mut item.kind) {
        (
            Patch::AppendText { text },
            ItemKind::AssistantMessage { text: so_far } | ItemKind::Reasoning { text: so_far },
        ) => so_far.push_str(text),
        (Patch::AppendOutput { output }, ItemKind::ToolCall { output: so_far, .. }) => {
            so_far.push_str(output);
        }
        (
            Patch::AddAttachments { attachments },
            ItemKind::ToolCall {
                attachments: so_far,
                ..
            },
        ) => so_far.extend_from_slice(attachments),
        (
            Patch::SetStatus { status },
            ItemKind::ToolCall {
                status: current, ..
            }
            | ItemKind::SubagentStarted {
                status: current, ..
            },
        ) => {
            *current = *status;
        }
        (Patch::SetPlan { text }, ItemKind::Plan { text: current }) => current.clone_from(text),
        (Patch::SetTodos { todos }, ItemKind::TodoList { todos: current }) => {
            current.clone_from(todos);
        }
        (
            Patch::SetContextUsage {
                used_tokens,
                window_tokens,
            },
            ItemKind::ContextUsage {
                used_tokens: used,
                window_tokens: window,
            },
        ) => {
            *used = *used_tokens;
            *window = *window_tokens;
        }
        (Patch::SetAnchor { anchor }, _) => item.anchor = Some(anchor.clone()),
        (Patch::SetTurn { turn_id }, _) => item.turn_id = Some(turn_id.clone()),
        (Patch::Withdraw, ItemKind::UserMessage { withdrawn, .. }) => *withdrawn = true,
        (Patch::Resolve { resolution }, _) => item.resolution = Some(resolution.clone()),
        (Patch::MarkRewound { rewind_id }, _) => item.rewound_by = Some(rewind_id.clone()),
        (Patch::Unknown { name, raw }, _) => {
            return Some(Item {
                id: placeholder_id(&item.id, entry.seq),
                turn_id: entry.turn_id.clone(),
                scope: item.scope.clone(),
                session_index: item.session_index,
                anchor: None,
                origin: item.origin,
                rewound_by: None,
                resolution: None,
                kind: ItemKind::Unknown {
                    name: name.clone(),
                    raw: raw.clone(),
                },
            });
        }
        (
            Patch::AppendText { .. }
            | Patch::AppendOutput { .. }
            | Patch::AddAttachments { .. }
            | Patch::SetStatus { .. }
            | Patch::SetPlan { .. }
            | Patch::SetTodos { .. }
            | Patch::SetContextUsage { .. }
            | Patch::Withdraw,
            _,
        ) => {}
    }
    None
}
