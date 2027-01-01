//! The Thread that is open: its log so far, and how far its conversation is scrolled.
//!
//! The Thread log says when each Turn starts and ends and which one takes each message, which is
//! sooner than the Thread's record does.

use std::collections::{BTreeMap, HashSet};
use std::path::PathBuf;
use std::time::Duration;

use stead_protocol::Timestamp;
use stead_protocol::stream::SubscriptionId;
use stead_protocol::thread_log::{
    Entry, EntryBody, Item, ItemId, ItemKind, Items, Origin, Patch, SubagentId, ThreadId, ToolKind,
    changed_item, fold,
};

use super::find::Find;
use super::pace::Pace;
use super::subagent_view::RELAY;
use crate::opener::LocalImage;
use crate::render::folding::{Folds, has_ended, is_done, running_turn};

/// How many items a Thread opens with, and how many one page back loads.
pub(crate) const TAIL: u32 = 200;

/// How long after a new head of the log has shown the Thread is marked as read up to the head of
/// that moment. So a log that streams is marked no more often.
const READ_AFTER: Duration = Duration::from_millis(500);

/// How long the output of a command stays once it has ended, so that it doesn't blink away.
const LINGER: Duration = Duration::from_millis(700);

/// What the open Thread was opened to jump to, until it arrives and the cursor lands on it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum Sought {
    /// An approval or question request from Needs you.
    Request(ItemId),
    /// A matching item from a Thread search hit.
    Item(ItemId),
}

impl Sought {
    pub(super) fn item(&self) -> &ItemId {
        match self {
            Self::Request(id) | Self::Item(id) => id,
        }
    }

    pub(super) fn missing_message(&self) -> &'static str {
        match self {
            Self::Request(_) => "The request isn't in the conversation",
            Self::Item(_) => "The item isn't in the conversation",
        }
    }
}

/// The Thread whose conversation shows.
#[derive(Debug)]
pub(super) struct OpenThread {
    pub(super) id: ThreadId,
    /// The subscription to its log, once there is one.
    pub(super) subscription: Option<SubscriptionId>,
    /// Token of the retired subscription awaiting its queued `SubscribeFailed`, if any.
    pub(super) retired_subscription: Option<u64>,
    /// Whether its log has arrived.
    pub(super) loaded: bool,
    pub(super) items: Items,
    /// Cached metadata for local markdown images in this Thread's loaded items.
    pub(super) local_images: BTreeMap<PathBuf, LocalImage>,
    /// Working directory against which relative local markdown image paths were resolved.
    pub(super) image_cwd: String,
    /// How much of the text that streams in shows.
    pub(super) pace: Pace,
    /// The items that aren't loaded, which are older than the ones held.
    pub(super) older: Older,
    /// How the Thread's conversation is read.
    pub(super) main: Reading,
    /// The Subagent Views that are open over it, each in the one before it. The last one shows.
    pub(super) subagents: Vec<SubagentReading>,
    /// The seq of the last entry of the log.
    pub(super) head: u64,
    /// The request or search hit that the Thread was opened for, until the cursor is on it.
    pub(super) sought: Option<Sought>,
    /// Whether the user went back past the first message that is loaded, for an older one.
    pub(super) recalling: bool,
    /// The messages sent from here that aren't in the log yet.
    sent: Vec<String>,
    /// The seq that the Thread was last marked as read up to.
    marked: u64,
    /// How long a newer head than that has been on the screen.
    seen: Duration,
}

/// How one View of a Thread log is read.
#[derive(Debug, Default)]
pub(super) struct Reading {
    /// How many lines the conversation is scrolled up from its end.
    pub(super) scroll: usize,
    /// What of the conversation the user has opened, and what it holds for them.
    pub(super) folds: Folds,
    /// What is being looked for in it, if something is.
    pub(super) find: Option<Find>,
}

/// An open Subagent View.
#[derive(Debug)]
pub(super) struct SubagentReading {
    /// The item that started the Subagent.
    pub(super) item: ItemId,
    /// The row that its block had, if the user was reading back in the View that it was opened
    /// from.
    pub(super) row: Option<isize>,
    pub(super) reading: Reading,
}

/// What is known of the items before the ones held.
#[derive(Debug, Default)]
pub(super) struct Older {
    /// Whether there may be any.
    pub(super) possible: bool,
    /// Whether a page of them is on its way.
    pub(super) loading: bool,
    /// Whether the user has just scrolled up, which asks for them once it shows the first item.
    pub(super) wanted: bool,
}

impl OpenThread {
    pub(super) fn new(id: ThreadId) -> Self {
        Self {
            id,
            subscription: None,
            retired_subscription: None,
            loaded: false,
            items: Items::new(),
            local_images: BTreeMap::new(),
            image_cwd: String::new(),
            pace: Pace::default(),
            older: Older::default(),
            main: Reading::default(),
            subagents: Vec::new(),
            head: 0,
            sought: None,
            recalling: false,
            sent: Vec::new(),
            marked: 0,
            seen: Duration::ZERO,
        }
    }

    /// Takes note of a message that was just sent from the Thread's composer.
    pub(super) fn note_sent(&mut self, text: &str) {
        self.sent.push(text.to_owned());
    }

    /// Forgets one that is in the log now, or that Steady refused.
    pub(super) fn forget_sent(&mut self, text: &str) {
        if let Some(at) = self.sent.iter().rposition(|sent| sent == text) {
            self.sent.remove(at);
        }
    }

    /// The messages that the user sent the Thread, as far as they are loaded, the oldest first.
    pub(super) fn sent_messages(&self) -> Vec<&str> {
        let items = self.items.as_slice().iter();
        let logged = items.filter_map(message_of_user);
        logged.chain(self.sent.iter().map(String::as_str)).collect()
    }

    /// Lets time pass, during which the head was on the screen or wasn't. Returns the seq to mark
    /// the Thread as read up to, once it has been there for long enough.
    pub(super) fn tick_read(&mut self, passed: Duration, shows_head: bool) -> Option<u64> {
        if !shows_head || !self.loaded || self.head <= self.marked {
            self.seen = Duration::ZERO;
            return None;
        }
        self.seen += passed;
        if self.seen < READ_AFTER {
            return None;
        }
        self.seen = Duration::ZERO;
        self.marked = self.head;
        Some(self.head)
    }

    /// How the View that shows is read.
    pub(super) fn reading(&self) -> &Reading {
        let subagent = self.subagents.last();
        subagent.map_or(&self.main, |it| &it.reading)
    }

    pub(super) fn reading_mut(&mut self) -> &mut Reading {
        let subagent = self.subagents.last_mut();
        subagent.map_or(&mut self.main, |it| &mut it.reading)
    }

    /// Takes a whole snapshot of the log's tail, which goes up to `head`.
    pub(super) fn replace(&mut self, items: Items, head: u64) {
        // A log that was restored may end earlier, and what follows there is unread.
        if head < self.marked {
            self.marked = 0;
        }
        self.head = head;
        // With fewer than were asked for, these are all there are.
        self.older.possible = items.len() >= TAIL as usize;
        self.older.loading = false;
        self.items = items;
        let logged: HashSet<_> = self
            .items
            .as_slice()
            .iter()
            .filter_map(message_of_user)
            .collect();
        self.sent.retain(|sent| !logged.contains(&**sent));
        self.pace.clear();
        self.local_images.clear();
        self.loaded = true;
        self.stop_seeking();
        // Any of the items may say something else now.
        for reading in self.readings() {
            reading.folds.lingering.clear();
            if let Some(find) = &mut reading.find {
                find.counted.get_mut().clear();
            }
        }
        // A Subagent that isn't held any more has nothing to show.
        let is_held = |it: &SubagentReading| self.items.get(&it.item).is_some();
        let held = self.subagents.iter().take_while(|it| is_held(it)).count();
        self.subagents.truncate(held);
    }

    /// How each View of the log is read.
    fn readings(&mut self) -> impl Iterator<Item = &mut Reading> {
        let subagents = self.subagents.iter_mut().map(|it| &mut it.reading);
        std::iter::once(&mut self.main).chain(subagents)
    }

    /// Whether what is held has items of a Subagent without the item that started it, which they
    /// show under, and older items may have it.
    pub(super) fn lacks_a_start(&self) -> bool {
        if !self.older.possible {
            return false;
        }
        let items = self.items.as_slice();
        let started: HashSet<&SubagentId> = items
            .iter()
            .filter_map(|item| match &item.kind {
                ItemKind::SubagentStarted { subagent_id, .. } => Some(subagent_id),
                _ => None,
            })
            .collect();
        let mut scopes = items.iter().filter_map(|item| item.scope.as_ref());
        scopes.any(|scope| !started.contains(scope))
    }

    /// Gives up loading further back for a match.
    pub(super) fn stop_seeking(&mut self) {
        if let Some(find) = &mut self.reading_mut().find {
            find.seeking = false;
        }
    }

    /// Puts a page of older items before the ones held.
    pub(super) fn put_before(&mut self, items: Items, has_older: bool) {
        self.older.possible = has_older;
        self.older.loading = false;
        let held = std::mem::take(&mut self.items);
        self.items = items.into_iter().chain(held).collect();
    }

    /// Takes an entry of the log that has just come, `now`. Until the time is known, nothing can
    /// wait for it to pass, so text shows at once. It is evened out only if it is to be `smooth`.
    pub(super) fn fold(&mut self, entry: &Entry, now: Option<Timestamp>, smooth: bool) {
        let changed = changed_item(entry);
        for reading in self.readings() {
            if let Some(find) = &mut reading.find {
                find.counted.get_mut().remove(&changed);
            }
        }
        let length = |items: &Items| {
            let text = items.get(&changed).and_then(streamed_text);
            text.map_or(0, str::len)
        };
        let before = length(&self.items);
        self.items = fold(std::mem::take(&mut self.items), entry);
        let after = length(&self.items);
        if let EntryBody::Create { item } = &entry.body
            && let Some(text) = message_of_user(item)
        {
            self.forget_sent(text);
        }
        match &entry.body {
            EntryBody::Create { item } if ends_text(item) => {
                // Whatever is said next, what was said before it is complete.
                let items = &self.items;
                let is_before = |id: &ItemId| {
                    let other = items.get(id);
                    *id != item.id && other.is_none_or(|it| it.scope == item.scope)
                };
                self.pace.finish(is_before);
            }
            EntryBody::Patch { patch, .. } => match patch {
                patch if is_text(patch) && now.is_some() => {
                    self.pace.arrive(&changed, before, after, smooth);
                }
                Patch::SetStatus { status } if has_ended(*status) => {
                    let items = &self.items;
                    let ended = items.get(&changed).and_then(started_subagent);
                    let is_over = |id: &ItemId| {
                        let scope = items.get(id).and_then(|it| it.scope.as_ref());
                        *id == changed || ended.is_some() && scope == ended
                    };
                    self.pace.finish(is_over);
                    self.saw_end(&changed, entry.timestamp, now);
                }
                _ => {}
            },
            EntryBody::Create { .. } => {}
        }
    }

    /// Takes note that the work of an item is over.
    fn saw_end(&mut self, id: &ItemId, at: Timestamp, now: Option<Timestamp>) {
        let Some(item) = self.items.get(id).filter(|item| is_done(item)) else {
            return;
        };
        let has_output = matches!(
            &item.kind,
            ItemKind::ToolCall { tool_kind: ToolKind::Command, output, .. }
                if !output.trim().is_empty()
        );
        let until = now.filter(|_| has_output);
        let until = until.and_then(|now| after(now, LINGER));
        for reading in self.readings() {
            reading.folds.ended.insert(id.clone(), at);
            let until = until.map(|until| (id.clone(), until));
            reading.folds.lingering.extend(until);
        }
    }

    /// Whether the output of a command may still show, in any View, though it has ended.
    pub(super) fn lingers(&self) -> bool {
        let subagents = self.subagents.iter().map(|it| &it.reading);
        let mut readings = std::iter::once(&self.main).chain(subagents);
        readings.any(|reading| !reading.folds.lingering.is_empty())
    }

    /// Lets the output go of the commands that ended long enough ago.
    pub(super) fn drop_lingering(&mut self, now: Timestamp) {
        for reading in self.readings() {
            reading.folds.lingering.retain(|_, until| *until > now);
        }
    }

    /// Whether a Turn is running, or is about to.
    pub(super) fn is_working(&self) -> bool {
        let items = self.items.as_slice();
        running_turn(items, self.older.possible).is_some() || is_message_waiting(items)
    }

    /// Whether a Subagent is running.
    pub(super) fn has_running_subagent(&self) -> bool {
        let mut items = self.items.as_slice().iter();
        items.any(|it| matches!(it.kind, ItemKind::SubagentStarted { .. }) && !is_done(it))
    }
}

fn after(time: Timestamp, passed: Duration) -> Option<Timestamp> {
    let passed = i64::try_from(passed.as_millis()).ok()?;
    Timestamp::from_unix_millis(time.unix_millis().checked_add(passed)?)
}

/// The message that the item is, if the user wrote it to the Thread itself and didn't take it
/// back.
fn message_of_user(item: &Item) -> Option<&str> {
    match &item.kind {
        ItemKind::UserMessage {
            text,
            withdrawn: false,
            sender: None,
            ..
        } if item.scope.is_none() && !text.starts_with(RELAY) => Some(text),
        _ => None,
    }
}

/// The text of an item that can stream in.
fn streamed_text(item: &Item) -> Option<&str> {
    match &item.kind {
        ItemKind::AssistantMessage { text }
        | ItemKind::Reasoning { text }
        | ItemKind::Plan { text } => Some(text),
        _ => None,
    }
}

/// Whether a change is to the text of an item that can stream in.
pub(super) fn is_text(patch: &Patch) -> bool {
    matches!(patch, Patch::AppendText { .. } | Patch::SetPlan { .. })
}

/// The Subagent that an item started, if it did start one.
fn started_subagent(item: &Item) -> Option<&SubagentId> {
    match &item.kind {
        ItemKind::SubagentStarted { subagent_id, .. } => Some(subagent_id),
        _ => None,
    }
}

/// Whether the text before an item is complete once the item is there.
fn ends_text(item: &Item) -> bool {
    !matches!(
        item.kind,
        ItemKind::ContextUsage { .. } | ItemKind::UserMessage { .. } | ItemKind::Notice { .. }
    )
}

/// Whether a message to the Thread itself has no Turn yet. Only a message Steady recorded as
/// it was sent waits for one, unless it was withdrawn.
fn is_message_waiting(items: &[Item]) -> bool {
    items.iter().any(|item| {
        let is_message = matches!(
            item.kind,
            ItemKind::UserMessage {
                withdrawn: false,
                ..
            }
        );
        is_message && item.turn_id.is_none() && item.scope.is_none() && item.origin == Origin::Live
    })
}
