//! The Thread that is open: its log so far, and how far its conversation is scrolled.
//!
//! The Thread log says when each Turn starts and ends and which one takes each message, which is
//! sooner than the Thread's record does.

use stead_protocol::stream::SubscriptionId;
use stead_protocol::thread_log::{
    Entry, EntryBody, Item, ItemKind, Items, Origin, Patch, ThreadId, fold,
};

use crate::render::folding::{Folds, is_done};

/// How many items a Thread opens with, and how many one page back loads.
pub(crate) const TAIL: u32 = 200;

/// The Thread whose conversation shows.
#[derive(Debug)]
pub(super) struct OpenThread {
    pub(super) id: ThreadId,
    /// The subscription to its log, once there is one.
    pub(super) subscription: Option<SubscriptionId>,
    /// Whether its log has arrived.
    pub(super) loaded: bool,
    pub(super) items: Items,
    /// The items that aren't loaded, which are older than the ones held.
    pub(super) older: Older,
    /// How the Thread's conversation is read.
    pub(super) main: Reading,
}

/// How one View of a Thread log is read.
#[derive(Debug, Default)]
pub(super) struct Reading {
    /// How many lines the conversation is scrolled up from its end.
    pub(super) scroll: usize,
    /// What of the conversation the user has opened, and what it holds for them.
    pub(super) folds: Folds,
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
            loaded: false,
            items: Items::new(),
            older: Older::default(),
            main: Reading::default(),
        }
    }

    /// How the View that shows is read.
    pub(super) fn reading(&self) -> &Reading {
        &self.main
    }

    pub(super) fn reading_mut(&mut self) -> &mut Reading {
        &mut self.main
    }

    /// Takes a whole snapshot of the log's tail.
    pub(super) fn replace(&mut self, items: Items) {
        // With fewer than were asked for, these are all there are.
        self.older.possible = items.len() >= TAIL as usize;
        self.older.loading = false;
        self.items = items;
        self.loaded = true;
    }

    /// Puts a page of older items before the ones held.
    pub(super) fn put_before(&mut self, items: Items, has_older: bool) {
        self.older.possible = has_older;
        self.older.loading = false;
        let held = std::mem::take(&mut self.items);
        self.items = items.into_iter().chain(held).collect();
    }

    pub(super) fn fold(&mut self, entry: &Entry) {
        self.items = fold(std::mem::take(&mut self.items), entry);
        if let EntryBody::Patch {
            item_id,
            patch: Patch::SetStatus { .. },
        } = &entry.body
            && let Some(item) = self.items.get(item_id)
            && matches!(item.kind, ItemKind::SubagentStarted { .. })
            && is_done(item)
        {
            let ended = &mut self.main.folds.ended;
            ended.insert(item_id.clone(), entry.timestamp);
        }
    }

    /// Whether a Turn is running, or is about to.
    pub(super) fn is_working(&self) -> bool {
        let items = self.items.as_slice();
        is_turn_running(items, self.older.possible) || is_message_waiting(items)
    }
}

/// Whether a Turn of the Thread is running. `is_cut` says that items before these may be missing.
fn is_turn_running(items: &[Item], is_cut: bool) -> bool {
    let is_end = |item: &Item| matches!(item.kind, ItemKind::TurnFinished { .. });
    // A Subagent's items say nothing about the Thread's Turn.
    let last_boundary = items
        .iter()
        .rev()
        .find(|item| item.scope.is_none() && (item.kind == ItemKind::TurnStarted || is_end(item)));
    match last_boundary {
        Some(item) => item.kind == ItemKind::TurnStarted,
        // It began before what is held, and nothing here has ended it.
        None => {
            let mut own = items.iter().filter(|item| item.scope.is_none());
            is_cut && own.any(|item| item.turn_id.is_some())
        }
    }
}

/// Whether a message to the Thread itself has no Turn yet. Only a message Steady recorded as
/// it was sent waits for one.
fn is_message_waiting(items: &[Item]) -> bool {
    items.iter().any(|item| {
        matches!(item.kind, ItemKind::UserMessage { .. })
            && item.turn_id.is_none()
            && item.scope.is_none()
            && item.origin == Origin::Live
    })
}
