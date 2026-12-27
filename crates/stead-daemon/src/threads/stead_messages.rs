//! Messages from Stead: what Steady tells a Thread's agent of its own accord, such as that it goes on
//! after an interruption. They never count as something the user did.
//!
//! They wait in a queue of their own, which no client sees. [`queue::advance`](super::queue::advance)
//! sends everything in it as one message, once no Turn runs and none of the user's messages waits.

use stead_protocol::Timestamp;
use stead_protocol::thread_log::{ItemId, MessageSender, SteadReason, ThreadId};

use super::messages::Message;
use super::{fresh_id, queue as user_queue};
use crate::database::stead_messages::{self, SteadMessage, SteadMessageId};
use crate::database::{WriteTx, harness_sessions};
use crate::profile::Profiles;

/// How every message from Stead starts, so that the agent doesn't take it for the user's.
pub const OPENING: &str = "[Stead] This is an automatic message, not from the user.";

/// Queues a message from Stead for a Thread, in the transaction that records what it is about. So it
/// is queued exactly once. If nothing holds it up, it goes out at once.
///
/// `text` is what comes after the [`OPENING`]. The caller must have saved any mapper state that it
/// changed. It fails when there is no such Thread.
pub fn queue(
    tx: &mut WriteTx<'_>,
    thread_id: &ThreadId,
    reasons: Vec<SteadReason>,
    text: String,
    profiles: &Profiles,
    now: Timestamp,
) -> rusqlite::Result<SteadMessageId> {
    let id = stead_messages::add(tx, thread_id, &SteadMessage { reasons, text })?;
    let mapping = harness_sessions::mapping(tx, thread_id)?;
    user_queue::advance(tx, thread_id, &mapping, profiles, now)?;
    Ok(id)
}

/// Takes back a message from Stead that hasn't been sent, and returns whether that was in time.
pub fn withdraw(tx: &mut WriteTx<'_>, id: SteadMessageId) -> rusqlite::Result<bool> {
    stead_messages::withdraw(tx, id)
}

/// Takes everything that waits for a Thread out of the queue, as one message to send.
pub(super) fn take(
    tx: &mut WriteTx<'_>,
    thread_id: &ThreadId,
    now: Timestamp,
) -> rusqlite::Result<Message> {
    let mut text = OPENING.to_owned();
    let mut reasons = Vec::new();
    for message in stead_messages::waiting(tx, thread_id)? {
        text.push_str("\n\n");
        text.push_str(&message.text);
        reasons.extend(message.reasons);
    }
    let id = ItemId::new(fresh_id(now)?.to_string());
    stead_messages::sent(tx, thread_id, &id)?;
    Ok(Message {
        id,
        text,
        sender: Some(MessageSender::Stead { reasons }),
    })
}
