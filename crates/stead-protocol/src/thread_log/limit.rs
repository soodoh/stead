//! How large an item and an entry may be, so that each fits in one frame.
//!
//! A frame holds at most [`MAX_FRAME_LEN`] bytes, and Steady can't leave an item or an entry
//! out: the client would have a gap it can't see. So content that is too long is cut short,
//! and ends with [`CUT_MARKER`]. That happens in two places:
//!
//! - When Steady writes what a Harness did, it keeps each item to [`MAX_ITEM_LEN`]:
//!   [`cut_item`] for what an item starts with, and [`TextBudget`] for what streams into it.
//!   Every client then folds the same item.
//! - When Steady sends an item or entry that is in the log without having been kept to that
//!   limit, the [server session](crate::server) cuts what it sends. The log keeps the whole
//!   of it.
//!
//! Lengths are of the JSON, because escaping can make a text up to six times as long.

use std::borrow::Cow;
use std::io;

use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::{Entry, EntryBody, Item, ItemKind, Patch};
use crate::codec::MAX_FRAME_LEN;

/// The most bytes an item takes as JSON when it is written to a Thread log. The 4 KiB below
/// [`MAX_FRAME_LEN`] leave room for the frame around the item, and for what later patches add
/// to it: its Turn, its anchor, a Rewind and the last [`CUT_MARKER`].
pub const MAX_ITEM_LEN: usize = MAX_FRAME_LEN - 4 * 1024;

/// The most bytes an item or entry takes as JSON when it is sent. The 1 KiB below
/// [`MAX_FRAME_LEN`] is more than the frame takes up besides.
pub(crate) const MAX_SENT_LEN: usize = MAX_FRAME_LEN - 1024;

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
        Self::after(0)
    }
}

impl TextBudget {
    /// The budget of an item that already takes `item_len` bytes as JSON.
    pub fn after(item_len: usize) -> Self {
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
            (prefix(text, left).to_owned() + CUT_MARKER).into()
        })
    }
}

/// Cuts the longest texts of `item` short if it takes more than `max` bytes as JSON, and
/// returns it with the bytes it takes then. If that can't make it fit, a placeholder that
/// names its kind takes its content's place.
pub fn cut_item(item: Item, max: usize) -> (Item, usize) {
    let len = json_len(&item);
    if len <= max {
        return (item, len);
    }
    let item = cut_strings(&item, max).unwrap_or_else(|| placeholder(item));
    let len = json_len(&item);
    (item, len)
}

/// Does for `entry` what [`cut_item`] does for an item. It keeps the entry's seq, so the log
/// has no gap.
pub(crate) fn cut_entry(entry: Entry, max: usize) -> Entry {
    if json_len(&entry) <= max {
        return entry;
    }
    cut_strings(&entry, max).unwrap_or_else(|| Entry {
        body: match entry.body {
            EntryBody::Create { item } => EntryBody::Create {
                item: placeholder(item),
            },
            EntryBody::Patch { item_id, patch } => EntryBody::Patch {
                item_id,
                patch: Patch::Unknown {
                    name: type_name(&patch),
                    raw: left_out(),
                },
            },
        },
        ..entry
    })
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

/// `whole` with its longest strings, wherever they are in it, cut to one length, the greatest
/// at which it takes at most `max` bytes as JSON. `None` if that is below [`MIN_CUT_LEN`],
/// because what makes it long isn't a few long strings.
fn cut_strings<T: Serialize + DeserializeOwned>(whole: &T, max: usize) -> Option<T> {
    let mut json = to_value(whole);
    let mut lens = Vec::new();
    for_each_string(&mut json, &mut |text| lens.push(escaped_len(text)));
    let besides_strings = json_len(&json) - lens.iter().sum::<usize>();
    let longest = longest_that_fits(lens, max.checked_sub(besides_strings)?);
    if longest < MIN_CUT_LEN {
        return None;
    }
    for_each_string(&mut json, &mut |text| {
        if escaped_len(text) > longest {
            *text = prefix(text, longest - escaped_len(CUT_MARKER)).to_owned() + CUT_MARKER;
        }
    });
    serde_json::from_value(json).ok()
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

/// The longest start of `text` that takes at most `max` bytes in a JSON string.
fn prefix(text: &str, max: usize) -> &str {
    let mut len = 0;
    let past_max = text.bytes().position(|byte| {
        len += escaped_byte_len(byte);
        len > max
    });
    past_max.map_or(text, |at| &text[..text.floor_char_boundary(at)])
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

/// How many bytes `value` takes as JSON.
fn json_len(value: &impl Serialize) -> usize {
    struct Counter(usize);
    impl io::Write for Counter {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            self.0 += bytes.len();
            Ok(bytes.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }
    let mut counter = Counter(0);
    serde_json::to_writer(&mut counter, value).expect("the Thread log always encodes");
    counter.0
}

fn to_value(value: &impl Serialize) -> Value {
    serde_json::to_value(value).expect("the Thread log always encodes")
}
