//! Which Turn takes a message, read off the Thread log entries that follow it.
//!
//! A message doesn't name its Turn: sent while the agent works, it may steer the running
//! Turn or wait for a later one. The Harness echoes it once a Turn takes it, and that echo
//! anchors its item in an entry that names the Turn. A message Steady gave up on gets a
//! Turn with nothing in it instead.
//!
//! That empty Turn doesn't say which messages were given up on. If the Harness dies holding
//! an earlier one while this one still waits to reach it, the empty Turn is taken for this
//! message's too.

use std::collections::BTreeSet;

use stead_protocol::thread_log::{Entry, EntryBody, ItemId, ItemKind, Patch, TurnId, TurnOutcome};

/// Watches for the end of the Turn that takes one message.
#[derive(Debug)]
pub(super) struct TurnWatch {
    message: ItemId,
    /// Whether the message's own entry has gone by. Nothing before it says anything.
    sent: bool,
    /// Whether the Harness has echoed the message.
    echoed: bool,
    /// The message's Turn, once known.
    turn: Option<TurnId>,
    /// The Turns that started after the message and have nothing in them yet.
    empty: BTreeSet<TurnId>,
}

impl TurnWatch {
    pub fn new(message: ItemId) -> Self {
        Self {
            message,
            sent: false,
            echoed: false,
            turn: None,
            empty: BTreeSet::new(),
        }
    }

    /// Takes the next entry, and returns how the message's Turn ended if this ends it.
    pub fn observe(&mut self, entry: &Entry) -> Option<(TurnId, TurnOutcome)> {
        if !self.sent {
            self.sent =
                matches!(&entry.body, EntryBody::Create { item } if item.id == self.message);
            return None;
        }
        let turn_id = entry.turn_id.as_ref();
        match &entry.body {
            EntryBody::Create { item } if item.kind == ItemKind::TurnStarted => {
                let turn_id = turn_id?.clone();
                if self.echoed && self.turn.is_none() {
                    self.turn = Some(turn_id.clone());
                }
                self.empty.insert(turn_id);
                return None;
            }
            EntryBody::Create { item } => {
                if let ItemKind::TurnFinished { outcome } = item.kind {
                    let turn_id = turn_id?;
                    let is_ours = match &self.turn {
                        Some(turn) => turn == turn_id,
                        // A Turn Steady gave up on never completed.
                        None => outcome != TurnOutcome::Completed && self.empty.contains(turn_id),
                    };
                    return is_ours.then(|| (turn_id.clone(), outcome));
                }
            }
            EntryBody::Patch {
                item_id,
                patch: Patch::SetAnchor { .. },
            } if *item_id == self.message => {
                self.echoed = true;
                self.turn = turn_id.cloned();
            }
            EntryBody::Patch { .. } => {}
        }
        if let Some(turn_id) = turn_id {
            self.empty.remove(turn_id);
        }
        None
    }
}
