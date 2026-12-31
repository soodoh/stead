//! Needs you: everything waiting on the user. Each item is a row of the database and, under the
//! same id, a [`RECORD_KIND`] record of the Environment index, from which every client shows it.
//! A resolved item is deleted from both.
//!
//! [`create`], [`update`], [`put`] and [`resolve`] work on any kind of item. Each runs in the
//! transaction that changes what the item is about, so the two never disagree. A feature with a
//! new kind names it with [`Kind::new`], puts what only that kind has in [`Content::details`],
//! and resolves the item once the user no longer has to act.
//!
//! The user is [notified](crate::notifications) of each new item, until it is resolved.
//!
//! A record has `kind`, `title`, `created_at` and `state`, a `summary` when there is one, the
//! [`Owner`]'s `thread_id` or `run_id` when it has one, and the details beside them.
//!
//! Steady's own kinds are a Thread's approval requests and questions, which
//! [`open_requests`](crate::database::open_requests) creates and resolves, an error in
//! `steady.toml`, and Workflows that [`workflows`](crate::workflows) can't load.

use std::borrow::Cow;

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use stead_protocol::Timestamp;
use stead_protocol::environment_index::IndexRecord;
use stead_protocol::request::MAX_TITLE_LEN;
use stead_protocol::thread::RunId;
use stead_protocol::thread_log::ThreadId;

use crate::database::environment_index::{self, RecordTooLarge};
use crate::database::{WriteTx, needs_you as table};
use crate::notifications::NotificationFact;

/// The [kind](IndexRecord::kind) of the Environment index records of Needs you items.
pub const RECORD_KIND: &str = "needs_you";

/// The longest summary of an item, in bytes. A longer one is cut short, as is a title longer
/// than [`MAX_TITLE_LEN`].
const MAX_SUMMARY_LEN: usize = 4096;

/// What sort of thing an item is.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Kind(Cow<'static, str>);

impl Kind {
    /// A Thread's approval request.
    pub const APPROVAL: Self = Self::new("approval");
    /// A Thread's question.
    pub const QUESTION: Self = Self::new("question");
    /// `steady.toml` is refused.
    pub const SETTINGS_ERROR: Self = Self::new("settings_error");
    /// The Workflows in the workflows folder are refused.
    pub const WORKFLOW_LOAD_ERROR: Self = Self::new("workflow_load_error");

    /// The kind that records call `name`.
    pub const fn new(name: &'static str) -> Self {
        Self(Cow::Borrowed(name))
    }

    /// The name that records call it.
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl From<String> for Kind {
    fn from(name: String) -> Self {
        Self(Cow::Owned(name))
    }
}

/// How far an item has got. A resolved one is deleted, so it has no state.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct State(Cow<'static, str>);

impl State {
    /// It waits on the user. Every item starts here.
    pub const OPEN: Self = Self::new("open");

    /// The state that records call `name`.
    pub const fn new(name: &'static str) -> Self {
        Self(Cow::Borrowed(name))
    }

    /// The name that records call it.
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl From<String> for State {
    fn from(name: String) -> Self {
        Self(Cow::Owned(name))
    }
}

/// The object that an item belongs to.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", content = "id", rename_all = "snake_case")]
pub enum Owner {
    /// None in particular: it is about the Environment as a whole.
    Environment,
    /// A Thread, whose deletion takes the item with it.
    Thread(ThreadId),
    /// A Run of a Workflow.
    Run(RunId),
}

/// What an item says, which [`update`] can change.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Content {
    /// One line that names it.
    pub title: String,
    /// More about it.
    pub summary: Option<String>,
    /// The fields of its record that only its kind has. One with the name of a field that every
    /// record can have is left out.
    pub details: Map<String, Value>,
}

/// An item to [`create`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NewItem {
    /// Its id, unique among the items of every kind.
    pub id: String,
    /// What sort of thing it is.
    pub kind: Kind,
    /// What it belongs to.
    pub owner: Owner,
    /// What it says.
    pub content: Content,
}

/// An item that waits on the user.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Item {
    /// Its id, which is also its record's key.
    pub id: String,
    /// What sort of thing it is.
    pub kind: Kind,
    /// What it belongs to.
    pub owner: Owner,
    /// What it says.
    pub content: Content,
    /// When it was created.
    pub created_at: Timestamp,
    /// How far it has got.
    pub state: State,
}

/// Adds an [open](State::OPEN) item, in place of any with its id.
///
/// An item whose record is too large to send is refused, and changes nothing. It isn't a
/// failure of the database, so `tx` can still commit.
pub fn create(
    tx: &mut WriteTx<'_>,
    item: NewItem,
    now: Timestamp,
) -> rusqlite::Result<Result<(), RecordTooLarge>> {
    let item = Item {
        id: item.id,
        kind: item.kind,
        owner: item.owner,
        content: item.content,
        created_at: now,
        state: State::OPEN,
    };
    let is_new = table::get(tx, &item.id)?.is_none();
    let id = item.id.clone();
    let written = write(tx, item, now)?;
    if written.is_ok()
        && is_new
        && let Some(item) = table::get(tx, &id)?
    {
        tx.notify(NotificationFact::NeedsYouCreated {
            item: Box::new(item),
        });
    }
    Ok(written)
}

/// Changes what the item with this id says, and how far it has got. Returns `false` when there
/// is no such item. It refuses as [`create`] does.
pub fn update(
    tx: &mut WriteTx<'_>,
    id: &str,
    content: Content,
    state: State,
    now: Timestamp,
) -> rusqlite::Result<Result<bool, RecordTooLarge>> {
    let Some(item) = table::get(tx, id)? else {
        return Ok(Ok(false));
    };
    let item = Item {
        content,
        state,
        ..item
    };
    Ok(write(tx, item, now)?.map(|()| true))
}

/// Has the item with the id of `item` say what `item` does, or [creates](create) it when there is
/// none. The user is notified only of a new one. It refuses as [`create`] does.
pub fn put(
    tx: &mut WriteTx<'_>,
    item: NewItem,
    now: Timestamp,
) -> rusqlite::Result<Result<(), RecordTooLarge>> {
    match update(tx, &item.id, item.content.clone(), State::OPEN, now)? {
        Ok(false) => create(tx, item, now),
        updated => Ok(updated.map(|_| ())),
    }
}

/// Removes the item with this id, which no longer waits on the user. Returns whether there was
/// one.
pub fn resolve(tx: &mut WriteTx<'_>, id: &str, now: Timestamp) -> rusqlite::Result<bool> {
    environment_index::delete(tx, RECORD_KIND, id, now)?;
    let was_there = table::delete(tx, id)?;
    if was_there {
        tx.notify(NotificationFact::NeedsYouResolved { id: id.to_owned() });
    }
    Ok(was_there)
}

/// Removes every item that belongs to `owner`.
pub fn resolve_all_of(tx: &mut WriteTx<'_>, owner: &Owner, now: Timestamp) -> rusqlite::Result<()> {
    for id in table::ids_of(tx, owner)? {
        resolve(tx, &id, now)?;
    }
    Ok(())
}

/// Puts `item` in the index and the table, or in neither.
fn write(
    tx: &mut WriteTx<'_>,
    mut item: Item,
    now: Timestamp,
) -> rusqlite::Result<Result<(), RecordTooLarge>> {
    let content = &mut item.content;
    let words = content.title.split_whitespace().collect::<Vec<_>>();
    content.title = cut(words.join(" "), MAX_TITLE_LEN);
    content.summary = content
        .summary
        .take()
        .map(|summary| cut(summary, MAX_SUMMARY_LEN));
    for field in [
        "kind",
        "title",
        "summary",
        "thread_id",
        "run_id",
        "created_at",
        "state",
    ] {
        content.details.remove(field);
    }
    if environment_index::upsert(tx, &record(&item), now)?.is_err() {
        return Ok(Err(RecordTooLarge));
    }
    table::put(tx, &item)?;
    Ok(Ok(()))
}

fn record(item: &Item) -> IndexRecord {
    let mut value = item.content.details.clone();
    value.insert("kind".to_owned(), item.kind.as_str().into());
    value.insert("title".to_owned(), item.content.title.clone().into());
    if let Some(summary) = &item.content.summary {
        value.insert("summary".to_owned(), summary.clone().into());
    }
    match &item.owner {
        Owner::Environment => {}
        Owner::Thread(id) => {
            value.insert("thread_id".to_owned(), id.as_str().into());
        }
        Owner::Run(id) => {
            value.insert("run_id".to_owned(), id.as_str().into());
        }
    }
    let created_at = serde_json::to_value(item.created_at).expect("a time serializes");
    value.insert("created_at".to_owned(), created_at);
    value.insert("state".to_owned(), item.state.as_str().into());
    IndexRecord {
        kind: RECORD_KIND.to_owned(),
        key: item.id.clone(),
        value: Value::Object(value),
    }
}

/// `text`, or as much of it as fits in `max_len` bytes with an ellipsis to show the cut.
fn cut(mut text: String, max_len: usize) -> String {
    const ELLIPSIS: char = '…';
    if text.len() > max_len {
        text.truncate(text.floor_char_boundary(max_len - ELLIPSIS.len_utf8()));
        text.push(ELLIPSIS);
    }
    text
}
