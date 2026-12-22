//! Which Turn takes a message, and how that Turn ends, read off the Thread log entries that
//! follow the message.

use stead_protocol::thread_log::{Entry, EntryBody, ItemId, ItemKind, Patch, TurnId, TurnOutcome};

/// Watches for the end of the Turn that takes one message.
#[derive(Debug)]
pub(super) struct TurnWatch {
    message: ItemId,
    /// The message's Turn, once the log names it.
    turn: Option<TurnId>,
}

impl TurnWatch {
    /// Watches for the Turn of a message whose own entry names none.
    pub fn new(message: ItemId) -> Self {
        Self {
            message,
            turn: None,
        }
    }

    /// Takes the next entry, and returns how the message's Turn ended if this ends it.
    pub fn observe(&mut self, entry: &Entry) -> Option<(TurnId, TurnOutcome)> {
        match &entry.body {
            EntryBody::Patch {
                item_id,
                patch: Patch::SetTurn { turn_id },
            } if *item_id == self.message => {
                self.turn = Some(turn_id.clone());
                None
            }
            EntryBody::Create { item } => {
                let ItemKind::TurnFinished { outcome } = item.kind else {
                    return None;
                };
                let turn_id = self.turn.clone()?;
                (entry.turn_id.as_ref() == Some(&turn_id)).then_some((turn_id, outcome))
            }
            EntryBody::Patch { .. } => None,
        }
    }
}
