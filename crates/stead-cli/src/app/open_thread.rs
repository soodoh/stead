//! The Thread that is open: its log so far, and how far its conversation is scrolled.
//!
//! The Thread log says when each Turn starts and ends and which one takes each message, which is
//! sooner than the Thread's record does.

use stead_protocol::stream::SubscriptionId;
use stead_protocol::thread_log::{
    Entry, EntryBody, Item, ItemKind, ItemStatus, Items, Origin, Patch, ThreadId, fold,
};

use crate::render::folding::Folds;

/// The Thread whose conversation shows.
#[derive(Debug)]
pub(super) struct OpenThread {
    pub(super) id: ThreadId,
    /// The subscription to its log, once there is one.
    pub(super) subscription: Option<SubscriptionId>,
    /// Whether its log has arrived.
    pub(super) loaded: bool,
    pub(super) items: Items,
    /// How many lines the conversation is scrolled up from its end.
    pub(super) scroll: usize,
    /// What of the conversation the user has opened, and what it holds for them.
    pub(super) folds: Folds,
}

impl OpenThread {
    pub(super) fn new(id: ThreadId) -> Self {
        Self {
            id,
            subscription: None,
            loaded: false,
            items: Items::new(),
            scroll: 0,
            folds: Folds::default(),
        }
    }

    pub(super) fn fold(&mut self, entry: &Entry) {
        if let EntryBody::Patch {
            item_id,
            patch:
                Patch::SetStatus {
                    status: ItemStatus::Completed | ItemStatus::Failed,
                },
        } = &entry.body
            && let Some(item) = self.items.get(item_id)
            && matches!(item.kind, ItemKind::SubagentStarted { .. })
        {
            let ended = &mut self.folds.ended;
            ended.insert(item_id.clone(), entry.timestamp);
        }
        self.items = fold(std::mem::take(&mut self.items), entry);
    }

    /// Whether a Turn is running, or is about to.
    pub(super) fn is_working(&self) -> bool {
        let items = self.items.as_slice();
        is_turn_running(items) || is_message_waiting(items)
    }
}

fn is_turn_running(items: &[Item]) -> bool {
    let is_end = |item: &Item| matches!(item.kind, ItemKind::TurnFinished { .. });
    // A Subagent's items say nothing about the Thread's Turn.
    let last_boundary = items
        .iter()
        .rev()
        .find(|item| item.scope.is_none() && (item.kind == ItemKind::TurnStarted || is_end(item)));
    last_boundary.is_some_and(|item| item.kind == ItemKind::TurnStarted)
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
