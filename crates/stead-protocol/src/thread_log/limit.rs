//! How large an item and an entry may be, so that each fits in one frame.
//!
//! A frame holds at most [`MAX_FRAME_LEN`] bytes, and Steady can't leave an item or an entry
//! out: the client would have a gap it can't see. So content that is too long is cut short,
//! and ends with [`CUT_MARKER`]. That happens in two places:
//!
//! - When Steady writes what a Harness did, it keeps each item to [`MAX_ITEM_LEN`]:
//!   [`cut_new_item`] for what an item starts with, and [`TextBudget`] for what streams into it.
//!   Every client then folds the same item. The images that a tool returned aren't counted, so a
//!   call near the limit that gets many of them goes over it, and is cut when it is sent.
//! - When Steady sends an item or entry that is in the log without having been kept to that
//!   limit, the [server session](crate::server) cuts what it sends. The log keeps the whole
//!   of it.
//!
//! Lengths are of the JSON, because escaping can make a text up to six times as long.

use std::borrow::Cow;

use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::{Entry, EntryBody, Item, ItemKind, Patch, Todo, TodoStatus};
use crate::codec::{MAX_FRAME_LEN, json_len};

/// The most bytes an item takes as JSON when it is written to a Thread log. The 4 KiB below
/// [`MAX_FRAME_LEN`] leave room for the frame around the item, and for what later patches add
/// to it: its Turn, its anchor, a Rewind, a few images that a tool returned and the last
/// [`CUT_MARKER`]. With more images than that, the item is cut when it is sent.
pub const MAX_ITEM_LEN: usize = MAX_FRAME_LEN - 4 * 1024;

/// The most bytes an item or entry takes as JSON when it is sent. The 1 KiB below
/// [`MAX_FRAME_LEN`] is more than the frame takes up besides.
pub(crate) const MAX_SENT_LEN: usize = MAX_FRAME_LEN - 1024;

/// The most bytes a new item that waits for an answer takes. An answer's text can take six times
/// [`MAX_MESSAGE_LEN`](crate::request::MAX_MESSAGE_LEN), all of it escaped, and still has to fit
/// beside it once [`Patch::Resolve`] records it.
const MAX_UNANSWERED_LEN: usize = MAX_ITEM_LEN / 5;

/// What ends a text that was cut short, so that a View shows it.
pub const CUT_MARKER: &str = "\n[Steady cut this short: it was too long to send]";

/// The shortest that [`cut_strings`] cuts a string to, as JSON. Ids and names are shorter, so
/// it never cuts one.
const MIN_CUT_LEN: usize = 1024;

/// How much more text may stream into an item before it reaches [`MAX_ITEM_LEN`]. It
/// serializes, for a writer that keeps it between entries.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct TextBudget {
    /// The bytes left, or `None` once the text was cut short.
    left: Option<usize>,
}

impl Default for TextBudget {
    /// The budget of an item that takes up nothing yet.
    fn default() -> Self {
        Self::for_item_len(0)
    }
}

impl TextBudget {
    /// The budget of an item that already takes `item_len` bytes as JSON.
    pub fn for_item_len(item_len: usize) -> Self {
        Self {
            left: Some(MAX_ITEM_LEN.saturating_sub(item_len)),
        }
    }

    /// What to append to the item for `text`: all of it while it fits, then as much as fits
    /// and the [`CUT_MARKER`], then nothing any more.
    pub fn take<'a>(&mut self, text: &'a str) -> Option<Cow<'a, str>> {
        let left = self.left?;
        let len = escaped_len(text);
        self.left = left.checked_sub(len);
        Some(if self.left.is_some() {
            text.into()
        } else {
            (prefix(text, left).0.to_owned() + CUT_MARKER).into()
        })
    }
}

/// Keeps a new item to [`MAX_ITEM_LEN`], and returns it with the budget for the text that
/// streams into it.
///
/// An item over the limit is cut to half of it, so that a tool call whose input is too long
/// still has room for its output. A request for approval and a question are kept shorter, so that
/// there is room for the answer.
pub fn cut_new_item(item: Item) -> (Item, TextBudget) {
    let len = json_len(&item);
    let (limit, cut_to) = match item.kind {
        ItemKind::ApprovalRequest { .. } | ItemKind::Question { .. } => {
            (MAX_UNANSWERED_LEN, MAX_UNANSWERED_LEN)
        }
        _ => (MAX_ITEM_LEN, MAX_ITEM_LEN / 2),
    };
    let (item, len) = if len > limit {
        cut_long_item(item, len, cut_to)
    } else {
        (item, len)
    };
    (item, TextBudget::for_item_len(len))
}

/// Cuts the longest texts of `item` short if it takes more than `max` bytes as JSON, and
/// returns it with the bytes it takes then. If that can't make it fit, the marker takes the
/// place of a tool's input, or else a placeholder that names the item's kind takes the place
/// of all its content.
pub fn cut_item(item: Item, max: usize) -> (Item, usize) {
    let len = json_len(&item);
    if len > max {
        cut_long_item(item, len, max)
    } else {
        (item, len)
    }
}

/// Does what [`cut_item`] does for an item that takes `len` bytes, which is more than `max`.
fn cut_long_item(mut item: Item, len: usize, max: usize) -> (Item, usize) {
    if let Some(cut) = cut_strings(&item, len, max) {
        return cut;
    }
    if let ItemKind::ToolCall { input, .. } | ItemKind::ApprovalRequest { input, .. } =
        &mut item.kind
        && *input != left_out()
    {
        *input = left_out();
        return cut_item(item, max);
    }
    let item = placeholder(item);
    let len = json_len(&item);
    (item, len)
}

/// Keeps a patch within [`MAX_ITEM_LEN`] bytes as JSON before writing it to a Thread log, so
/// live subscribers and snapshots fold the same item.
///
/// Long strings are cut short with [`CUT_MARKER`]. A [`Patch::SetTodos`] with too many short
/// entries to cut by string alone drops trailing entries and ends with a note.
pub fn cut_patch(patch: Patch) -> Patch {
    let len = json_len(&patch);
    if len <= MAX_ITEM_LEN {
        return patch;
    }
    if let Some((cut, _)) = cut_strings(&patch, len, MAX_ITEM_LEN) {
        return cut;
    }
    match patch {
        Patch::SetTodos { mut todos } => {
            let marker = Todo {
                text: CUT_MARKER.trim_start().to_owned(),
                status: TodoStatus::Pending,
            };
            while !todos.is_empty() {
                let half = todos.len() / 2;
                todos.truncate(half);
                let mut candidate = todos.clone();
                candidate.push(marker.clone());
                let patch = Patch::SetTodos { todos: candidate };
                if json_len(&patch) <= MAX_ITEM_LEN {
                    return patch;
                }
            }
            Patch::SetTodos {
                todos: vec![marker],
            }
        }
        other => Patch::Unknown {
            name: type_name(&other),
            raw: left_out(),
        },
    }
}

/// Cuts `entry` short if it takes more than [`MAX_SENT_LEN`] bytes as JSON. It keeps its seq,
/// so the log has no gap.
///
/// A new item is cut as [`cut_item`] does. A patch that can't be cut to fit becomes an unknown
/// one that names its type, so the item stays as it was and a placeholder joins the items.
pub(crate) fn cut_entry(entry: Entry) -> Entry {
    let len = json_len(&entry);
    if len <= MAX_SENT_LEN {
        return entry;
    }
    if let Some((entry, _)) = cut_strings(&entry, len, MAX_SENT_LEN) {
        return entry;
    }
    let body = match entry.body {
        EntryBody::Create { item } => {
            let item_len = json_len(&item);
            let besides_item = len - item_len;
            let (item, _) = cut_long_item(item, item_len, MAX_SENT_LEN - besides_item);
            EntryBody::Create { item }
        }
        EntryBody::Patch { item_id, patch } => EntryBody::Patch {
            item_id,
            patch: Patch::Unknown {
                name: type_name(&patch),
                raw: left_out(),
            },
        },
    };
    Entry { body, ..entry }
}

/// `item` with nothing left of its content but the name of its kind.
fn placeholder(item: Item) -> Item {
    Item {
        resolution: None,
        kind: ItemKind::Unknown {
            name: type_name(&item.kind),
            raw: left_out(),
        },
        ..item
    }
}

/// What a placeholder has instead of the JSON that was too long.
fn left_out() -> Value {
    Value::from(CUT_MARKER.trim_start())
}

/// The `type` that `tagged` has as JSON.
fn type_name(tagged: &impl Serialize) -> String {
    to_value(tagged)["type"]
        .as_str()
        .unwrap_or_default()
        .to_owned()
}

/// `whole`, which takes `len` bytes as JSON, with its longest strings, wherever they are in it,
/// cut to one length, the greatest at which it takes at most `max` bytes. It comes with the
/// bytes it takes then. `None` if that length is below [`MIN_CUT_LEN`], because what makes it
/// long isn't a few long strings.
///
/// The strings can be many megabytes, so it goes through them as few times as it can.
fn cut_strings<T: Serialize + DeserializeOwned>(
    whole: &T,
    len: usize,
    max: usize,
) -> Option<(T, usize)> {
    let mut json = to_value(whole);
    let mut lens = Vec::new();
    for_each_string(&mut json, &mut |text| lens.push(escaped_len(text)));
    let besides_strings = len - lens.iter().sum::<usize>();
    let longest = longest_that_fits(lens.clone(), max.checked_sub(besides_strings)?);
    if longest < MIN_CUT_LEN {
        return None;
    }
    let mut cut_len = len;
    let mut lens = lens.into_iter();
    for_each_string(&mut json, &mut |text| {
        let len = lens.next().expect("the strings are the same as before");
        if len > longest {
            let marker_len = escaped_len(CUT_MARKER);
            let (kept, kept_len) = prefix(text, longest - marker_len);
            *text = kept.to_owned() + CUT_MARKER;
            cut_len = cut_len - len + kept_len + marker_len;
        }
    });
    Some((serde_json::from_value(json).ok()?, cut_len))
}

/// The greatest length that strings of these lengths can be cut to so that together they take
/// at most `budget`.
fn longest_that_fits(mut lens: Vec<usize>, budget: usize) -> usize {
    lens.sort_unstable();
    let mut left = budget;
    for (at, len) in lens.iter().enumerate() {
        let share = left / (lens.len() - at);
        if *len > share {
            return share;
        }
        left -= len;
    }
    usize::MAX
}

/// Calls `visit` with every string in `json` that isn't an object's key.
fn for_each_string(json: &mut Value, visit: &mut impl FnMut(&mut String)) {
    match json {
        Value::String(text) => visit(text),
        Value::Array(values) => values.iter_mut().for_each(|v| for_each_string(v, visit)),
        Value::Object(fields) => fields.values_mut().for_each(|v| for_each_string(v, visit)),
        Value::Null | Value::Bool(_) | Value::Number(_) => {}
    }
}

/// The longest start of `text` that takes at most `max` bytes in a JSON string, and the bytes
/// it takes.
fn prefix(text: &str, max: usize) -> (&str, usize) {
    let mut len = 0;
    for (at, byte) in text.bytes().enumerate() {
        let byte_len = escaped_byte_len(byte);
        if len + byte_len > max {
            let end = text.floor_char_boundary(at);
            // JSON takes each byte of a character that isn't ASCII as it is.
            return (&text[..end], len - (at - end));
        }
        len += byte_len;
    }
    (text, len)
}

/// How many bytes `text` takes in a JSON string, without the quotes around it.
fn escaped_len(text: &str) -> usize {
    text.bytes().map(escaped_byte_len).sum()
}

fn escaped_byte_len(byte: u8) -> usize {
    match byte {
        b'"' | b'\\' | b'\n' | b'\r' | b'\t' | 0x08 | 0x0c => 2,
        0..=0x1f => 6,
        _ => 1,
    }
}

fn to_value(value: &impl Serialize) -> Value {
    serde_json::to_value(value).expect("the Thread log always encodes")
}
