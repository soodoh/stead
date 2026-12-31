//! Messages from Stead: what Steady tells a Thread's agent of its own accord, such as that it goes on
//! after an interruption. They never count as something the user did.
//!
//! They wait in a queue of their own, which no client sees. [`queue::advance`](super::queue::advance)
//! sends everything in it as one message, once no Turn runs and none of the user's messages waits.
//! A [note](queue_note) isn't worth a Turn of its own, so it waits for the next message and goes along
//! with that, whoever sends it.
//!
//! From then on it is a message like any other: it is in the Thread log, and [`withdraw`] is too late
//! for it, also while its Harness refuses it.

use stead_harness::ContentBlock;
use stead_protocol::Timestamp;
use stead_protocol::thread_log::{ItemId, MessageSender, SteadReason, SteadReasonKind, ThreadId};

use super::messages::Message;
use super::{fresh_id, queue as user_queue};
use crate::database::stead_messages as db_stead_messages;
use crate::database::{WriteTx, harness_sessions};
use crate::profile::Profiles;

pub use crate::database::stead_messages::{SteadMessage, SteadMessageId, withdraw};

/// How every message from Stead starts, so that the agent doesn't take it for the user's.
pub const OPENING: &str = "[Stead] This is an automatic message, not from the user.";

/// Separator placed between an attached note from Stead and the user's message on the wire, so
/// the note never reads as the user's own words.
pub const USER_MESSAGE_FOLLOWS: &str = "[Stead] The user's message follows:";

/// Notes from Stead taken out of the queue to ride along with the next message without starting
/// a Turn of their own.
pub(super) struct AttachedNote {
    pub item_id: ItemId,
    pub text: String,
    pub reasons: Vec<SteadReason>,
}

impl AttachedNote {
    /// What the agent gets of it, in front of the user's message.
    pub fn block(&self) -> ContentBlock {
        ContentBlock::text(format!("{}\n\n{USER_MESSAGE_FOLLOWS}\n\n", self.text))
    }
}

/// Whether `block` is what [`AttachedNote::block`] makes.
pub(crate) fn is_note(block: &ContentBlock) -> bool {
    matches!(block, ContentBlock::Text { text }
        if text.starts_with(OPENING) && text.trim_end().ends_with(USER_MESSAGE_FOLLOWS))
}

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

/// Queues a note from Stead that rides along with the next message, whoever sends it,
/// without starting a Turn of its own.
///
/// The note's text is what comes after the [`OPENING`]. It fails when there is no such Thread.
pub fn queue_note(
    tx: &mut WriteTx<'_>,
    thread_id: &ThreadId,
    message: SteadMessage,
) -> rusqlite::Result<SteadMessageId> {
    db_stead_messages::add_note(tx, thread_id, &message)
}

/// Has a Thread's agent not go on with an interrupted Turn after all, because the user stopped or
/// interrupted it, or started a Fresh session.
pub(super) fn forget_interrupted_turn(
    tx: &mut WriteTx<'_>,
    thread_id: &ThreadId,
) -> rusqlite::Result<()> {
    db_stead_messages::forget(tx, thread_id, &SteadReasonKind::InterruptedTurn)
}

/// Drops waiting lost-Background-work notes for a Thread (such as when starting a Fresh session).
pub(super) fn forget_lost_background_work(
    tx: &mut WriteTx<'_>,
    thread_id: &ThreadId,
) -> rusqlite::Result<()> {
    db_stead_messages::forget(tx, thread_id, &SteadReasonKind::LostBackgroundWork)
}

/// Takes everything that waits for a Thread out of the queue, as one message to send.
pub(super) fn take(
    tx: &mut WriteTx<'_>,
    thread_id: &ThreadId,
    now: Timestamp,
) -> rusqlite::Result<Message> {
    let mut text = OPENING.to_owned();
    let mut reasons = Vec::new();
    let waiting = db_stead_messages::waiting(tx, thread_id)?;
    append(waiting, &mut text, &mut reasons);
    let id = ItemId::new(fresh_id(now)?.to_string());
    db_stead_messages::sent(tx, thread_id, &id)?;
    Ok(Message {
        id,
        text,
        attachments: Vec::new(),
        sender: Some(MessageSender::Stead { reasons }),
    })
}

/// Adds what waits to the text of a message from Stead, and to its reasons.
fn append(waiting: Vec<SteadMessage>, text: &mut String, reasons: &mut Vec<SteadReason>) {
    for message in waiting {
        text.push_str("\n\n");
        text.push_str(&message.text);
        reasons.extend(message.reasons);
    }
}

/// Has the notes that wait for a Thread go out with the message from Stead `item_id`, at the end of
/// its text.
pub(crate) fn add_notes(
    tx: &mut WriteTx<'_>,
    thread_id: &ThreadId,
    item_id: &ItemId,
    text: &mut String,
    reasons: &mut Vec<SteadReason>,
) -> rusqlite::Result<()> {
    append(
        db_stead_messages::waiting_notes(tx, thread_id)?,
        text,
        reasons,
    );
    db_stead_messages::sent_notes(tx, thread_id, item_id)
}

/// Takes all waiting notes (`starts_turn = 0`) for a Thread so they ride along with the
/// next non-Stead message without starting a Turn of their own.
pub(super) fn take_notes(
    tx: &mut WriteTx<'_>,
    thread_id: &ThreadId,
    now: Timestamp,
) -> rusqlite::Result<Option<AttachedNote>> {
    let mut text = OPENING.to_owned();
    let mut reasons = Vec::new();
    let item_id = ItemId::new(fresh_id(now)?.to_string());
    add_notes(tx, thread_id, &item_id, &mut text, &mut reasons)?;
    if reasons.is_empty() {
        return Ok(None);
    }
    Ok(Some(AttachedNote {
        item_id,
        text,
        reasons,
    }))
}
