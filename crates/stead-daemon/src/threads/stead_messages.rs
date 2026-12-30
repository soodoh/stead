//! Messages from Stead: what Steady tells a Thread's agent of its own accord, such as that it goes on
//! after an interruption. They never count as something the user did.
//!
//! They wait in a queue of their own, which no client sees. [`queue::advance`](super::queue::advance)
//! sends everything in it as one message, once no Turn runs and none of the user's messages waits.
//! From then on it is a message like any other: it is in the Thread log, and [`withdraw`] is too late
//! for it, also while its Harness refuses it.

use stead_protocol::Timestamp;
use stead_protocol::thread_log::{ItemId, MessageSender, SteadReasonKind, ThreadId};

use super::messages::Message;
use super::{fresh_id, queue as user_queue};
use crate::database::stead_messages as db_stead_messages;
use crate::database::{WriteTx, harness_sessions};
use crate::profile::Profiles;

pub use crate::database::stead_messages::{SteadMessage, SteadMessageId, withdraw};

/// How every message from Stead starts, so that the agent doesn't take it for the user's.
pub const OPENING: &str = "[Stead] This is an automatic message, not from the user.";

/// Queues a message from Stead for a Thread, in the transaction that records what it is about. So it
/// is queued exactly once. If nothing holds it up, it goes out at once.
///
/// The message's text is what comes after the [`OPENING`]. The caller must have saved any mapper state that it
/// changed. It fails when there is no such Thread.
pub fn queue(
    tx: &mut WriteTx<'_>,
    thread_id: &ThreadId,
    message: SteadMessage,
    profiles: &Profiles,
    now: Timestamp,
) -> rusqlite::Result<SteadMessageId> {
    let id = db_stead_messages::add(tx, thread_id, &message)?;
    let mapping = harness_sessions::mapping(tx, thread_id)?;
    user_queue::advance(tx, thread_id, &mapping, profiles, now)?;
    Ok(id)
}

/// Has a Thread's agent not go on with an interrupted Turn after all, because the user stopped or
/// interrupted it, or started a Fresh session.
pub(super) fn forget_interrupted_turn(
    tx: &mut WriteTx<'_>,
    thread_id: &ThreadId,
) -> rusqlite::Result<()> {
    db_stead_messages::forget(tx, thread_id, &SteadReasonKind::InterruptedTurn)
}

/// Takes everything that waits for a Thread out of the queue, as one message to send.
pub(super) fn take(
    tx: &mut WriteTx<'_>,
    thread_id: &ThreadId,
    now: Timestamp,
) -> rusqlite::Result<Message> {
    let mut text = OPENING.to_owned();
    let mut reasons = Vec::new();
    for message in db_stead_messages::waiting(tx, thread_id)? {
        text.push_str("\n\n");
        text.push_str(&message.text);
        reasons.extend(message.reasons);
    }
    let id = ItemId::new(fresh_id(now)?.to_string());
    db_stead_messages::sent(tx, thread_id, &id)?;
    Ok(Message {
        id,
        text,
        attachments: Vec::new(),
        sender: Some(MessageSender::Stead { reasons }),
    })
}
