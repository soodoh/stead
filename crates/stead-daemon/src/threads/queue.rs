//! A Thread's queue: the user's messages that wait until no Turn runs.
//!
//! [`advance`] is the one place that sends the next one by itself, or what waits
//! [from Stead](stead_messages) once none of the user's is left. Everything that can leave a
//! Thread with nothing to do calls it in the same transaction, so a Steady that stops anywhere
//! neither loses a message nor sends one twice.

use std::cmp::Reverse;

use stead_protocol::Timestamp;
use stead_protocol::request::{ErrorCode, FollowUp, Outcome, ResponseBody};
use stead_protocol::thread::{QueuedMessage, ThreadQueue};
use stead_protocol::thread_log::{
    Attachment, ContentRef, ItemId, ItemKind, MessageSender, StoredAttachment, ThreadId,
};

use super::messages::{self, Delivery, Message, Path};
use super::{fresh_id, index, lifecycle, refuse, stead_messages, unknown_thread};
use crate::attachments;
use crate::database::attachments::{self as db_attachments, UsedBy};
use crate::database::stead_messages as db_stead_messages;
use crate::database::{WriteTx, harness_sessions, thread_log, thread_queue, threads};
use crate::mapper::MappingState;
use crate::profile::Profiles;
use crate::usage_limits;

/// Whether adding one more queued message with `text` fits within the Thread's queue limit,
/// without mutating SQLite.
pub(super) fn fits_new(
    tx: &WriteTx<'_>,
    thread_id: &ThreadId,
    text: &str,
    files: &[StoredAttachment],
    now: Timestamp,
) -> rusqlite::Result<bool> {
    let mut queue = thread_queue::get(tx, thread_id)?;
    queue.messages.push(QueuedMessage {
        id: ItemId::new(fresh_id(now)?.to_string()),
        text: text.to_owned(),
        attachments: files.to_vec(),
    });
    queue.held = false;
    thread_queue::fits(thread_id, &queue)
}

/// Puts a message at the end of a Thread's queue. That sets a queue going again that was held.
pub(super) fn add(
    tx: &mut WriteTx<'_>,
    thread_id: &ThreadId,
    text: String,
    files: Vec<StoredAttachment>,
    profiles: &Profiles,
    now: Timestamp,
) -> rusqlite::Result<Outcome> {
    insert_queued(tx, thread_id, text, files, false, profiles, now)
}

/// Puts a message at the front of a Thread's queue and unholds the queue, so it runs next once an
/// unwinding cancelled probe finishes.
pub(super) fn add_front(
    tx: &mut WriteTx<'_>,
    thread_id: &ThreadId,
    text: String,
    files: Vec<StoredAttachment>,
    profiles: &Profiles,
    now: Timestamp,
) -> rusqlite::Result<Outcome> {
    insert_queued(tx, thread_id, text, files, true, profiles, now)
}

fn insert_queued(
    tx: &mut WriteTx<'_>,
    thread_id: &ThreadId,
    text: String,
    files: Vec<StoredAttachment>,
    at_front: bool,
    profiles: &Profiles,
    now: Timestamp,
) -> rusqlite::Result<Outcome> {
    let mut queue = thread_queue::get(tx, thread_id)?;
    let item_id = ItemId::new(fresh_id(now)?.to_string());
    let queued = QueuedMessage {
        id: item_id.clone(),
        text,
        attachments: files,
    };
    if at_front {
        queue.messages.insert(0, queued);
    } else {
        queue.messages.push(queued);
    }
    queue.held = false;
    if !thread_queue::fits(thread_id, &queue)? {
        return Ok(queue_full());
    }
    save(tx, thread_id, &queue, now)?;
    harness_sessions::set_suggested_reply(tx, thread_id, None)?;
    lifecycle::on_owner_message(tx, thread_id, now)?;
    index::publish(tx, thread_id, profiles, now)?;
    Ok(Outcome::Result(ResponseBody::ThreadSent {
        item_id,
        queued: true,
    }))
}

/// Answers a `thread_queue_edit` whose text passed [`check`](super::check).
pub fn edit(
    tx: &mut WriteTx<'_>,
    thread_id: &ThreadId,
    item_id: &ItemId,
    text: String,
    files: Option<&[ContentRef]>,
    now: Timestamp,
) -> rusqlite::Result<Outcome> {
    let (mut queue, at) = match find(tx, thread_id, item_id)? {
        Ok(found) => found,
        Err(refusal) => return Ok(refusal),
    };
    if let Some(files) = files {
        queue.messages[at].attachments = match attachments::find(tx, files)? {
            Ok(files) => files,
            Err(refusal) => return Ok(refusal),
        };
    }
    queue.messages[at].text = text;
    if !thread_queue::fits(thread_id, &queue)? {
        return Ok(queue_full());
    }
    save(tx, thread_id, &queue, now)?;
    Ok(Outcome::Result(ResponseBody::ThreadQueueEdited))
}

/// Answers `thread_queue_cancel`.
pub fn cancel(
    tx: &mut WriteTx<'_>,
    thread_id: &ThreadId,
    item_id: &ItemId,
    now: Timestamp,
) -> rusqlite::Result<Outcome> {
    let (mut queue, at) = match find(tx, thread_id, item_id)? {
        Ok(found) => found,
        Err(refusal) => return Ok(refusal),
    };
    queue.messages.remove(at);
    save(tx, thread_id, &queue, now)?;
    Ok(Outcome::Result(ResponseBody::ThreadQueueCancelled))
}

/// Answers `thread_queue_move`.
pub fn move_message(
    tx: &mut WriteTx<'_>,
    thread_id: &ThreadId,
    item_id: &ItemId,
    before: Option<&ItemId>,
    now: Timestamp,
) -> rusqlite::Result<Outcome> {
    let (mut queue, from) = match find(tx, thread_id, item_id)? {
        Ok(found) => found,
        Err(refusal) => return Ok(refusal),
    };
    if before == Some(item_id) {
        return Ok(Outcome::Result(ResponseBody::ThreadQueueMoved));
    }
    let message = queue.messages.remove(from);
    let to = match before {
        None => queue.messages.len(),
        Some(before) => match position(&queue, before) {
            Some(to) => to,
            None => return Ok(unknown_message()),
        },
    };
    queue.messages.insert(to, message);
    save(tx, thread_id, &queue, now)?;
    Ok(Outcome::Result(ResponseBody::ThreadQueueMoved))
}

/// Answers `thread_queue_send_now`: the message steers where the Harness can do that, and
/// otherwise interrupts the Turn first.
pub fn send_now(
    tx: &mut WriteTx<'_>,
    thread_id: &ThreadId,
    item_id: &ItemId,
    profiles: &Profiles,
    now: Timestamp,
) -> rusqlite::Result<Outcome> {
    let (mut queue, at) = match find(tx, thread_id, item_id)? {
        Ok(found) => found,
        Err(refusal) => return Ok(refusal),
    };
    let mapping = harness_sessions::mapping(tx, thread_id)?;
    let (intended_path, will_be_suppressed) =
        messages::resolve_path(tx, thread_id, &mapping, FollowUp::Steer, profiles)?;
    // An interrupt ends the question along with its Turn; otherwise refuse before mutating.
    if intended_path != Path::Queue && mapping.has_blocking_question() {
        return Ok(messages::question_pending());
    }
    usage_limits::cancel(tx, thread_id, true, now)?;
    if will_be_suppressed {
        if mapping.is_working_visible() {
            messages::interrupt_turn(tx, thread_id, now)?;
        }
        // The cancelled probe is unwinding on the Harness; move this message to the front and let
        // `queue::advance` dispatch it cleanly once settled.
        let chosen = queue.messages.remove(at);
        let id = chosen.id.clone();
        queue.messages.insert(0, chosen);
        queue.held = false;
        save(tx, thread_id, &queue, now)?;
        harness_sessions::set_suggested_reply(tx, thread_id, None)?;
        lifecycle::on_owner_message(tx, thread_id, now)?;
        index::publish(tx, thread_id, profiles, now)?;
        return Ok(Outcome::Result(ResponseBody::ThreadSent {
            item_id: id,
            queued: true,
        }));
    }
    let message = queue.messages.remove(at);
    save(tx, thread_id, &queue, now)?;
    let delivery = match intended_path {
        Path::Harness(delivery) => delivery,
        // The user asks for the interrupt here, so this doesn't fake a steer (ADR 0005).
        Path::Queue => {
            messages::interrupt_turn(tx, thread_id, now)?;
            Delivery::Prompt
        }
    };
    messages::deliver(tx, thread_id, from_queue(message), delivery, profiles, now)
}

/// Sends the first message in a Thread's queue, if nothing runs that it has to wait for. If there is
/// none, it sends everything that waits from Stead. `mapping` is the mapper's state as it is saved.
///
/// After a usage limit, the queue is held: every message would run into the limit, one Turn after
/// another.
pub fn advance(
    tx: &mut WriteTx<'_>,
    thread_id: &ThreadId,
    mapping: &MappingState,
    profiles: &Profiles,
    now: Timestamp,
) -> rusqlite::Result<()> {
    if mapping.is_working() || mapping.has_scheduled_resume() || mapping.has_blocking_request() {
        return Ok(());
    }
    if threads::is_archived(tx, thread_id)? {
        return Ok(());
    }
    let is_from_user = thread_queue::has_messages(tx, thread_id)?;
    if !is_from_user && !db_stead_messages::any_waiting(tx, thread_id)? {
        return Ok(());
    }
    if mapping.is_usage_limited() {
        return hold(tx, thread_id, now);
    }
    let mut queue = thread_queue::get(tx, thread_id)?;
    if queue.held {
        return Ok(());
    }
    let message = if is_from_user {
        let message = queue.messages.remove(0);
        save(tx, thread_id, &queue, now)?;
        from_queue(message)
    } else {
        stead_messages::take(tx, thread_id, now)?
    };
    messages::write_and_send(tx, thread_id, message, Delivery::Prompt, now)?;
    index::publish(tx, thread_id, profiles, now)
}

/// Keeps what is in a Thread's queue there until the user sends something, which releases or adds to
/// it. What waits from Stead is kept along with it. An empty queue is held too: the messages that a
/// Stop asks the Harness for come back later, and the user may have sent something by then.
pub fn hold(tx: &mut WriteTx<'_>, thread_id: &ThreadId, now: Timestamp) -> rusqlite::Result<()> {
    let mut queue = thread_queue::get(tx, thread_id)?;
    if queue.held {
        return Ok(());
    }
    queue.held = true;
    save(tx, thread_id, &queue, now)
}

/// Puts messages that the agent never read back into a Thread's queue, ahead of all others and in the
/// order they were sent. One from Stead goes back to where it waited. The log has an end for each of
/// these `items`, and they get new ones once they are sent.
///
/// A Stop takes messages back like this, and it [holds](hold) the queue first. So the queue stays held
/// unless the user has sent something since. One from Stead also comes back when no process could be
/// started for it, which holds the queue too, or when it is refused after a Stop.
pub fn put_back(
    tx: &mut WriteTx<'_>,
    thread_id: &ThreadId,
    items: &[ItemId],
    now: Timestamp,
) -> rusqlite::Result<()> {
    if items.is_empty() {
        return Ok(());
    }
    let archived = threads::is_archived(tx, thread_id)?;
    let mut queue = thread_queue::get(tx, thread_id)?;
    for item_id in last_sent_first(tx, thread_id, items)? {
        let item = thread_log::item(tx, thread_id, &item_id)?;
        match item.map(|item| item.kind) {
            Some(ItemKind::UserMessage {
                sender: Some(MessageSender::Stead { .. }),
                ..
            }) if archived => db_stead_messages::drop_item(tx, thread_id, &item_id)?,
            Some(ItemKind::UserMessage {
                sender: Some(MessageSender::Stead { .. }),
                ..
            }) => db_stead_messages::put_back(tx, thread_id, &item_id)?,
            Some(ItemKind::UserMessage {
                text, attachments, ..
            }) => {
                let stored = attachments.into_iter().filter_map(|it| match it {
                    Attachment::Content(stored) => Some(stored),
                    Attachment::Path { .. } => None,
                });
                let message = QueuedMessage {
                    id: ItemId::new(fresh_id(now)?.to_string()),
                    text,
                    attachments: stored.collect(),
                };
                queue.messages.insert(0, message);
            }
            _ => {}
        }
    }
    save(tx, thread_id, &queue, now)
}

/// These messages, the last one that was sent first. Their ids don't say so for ones that were sent
/// within the same millisecond.
pub(super) fn last_sent_first(
    tx: &WriteTx<'_>,
    thread_id: &ThreadId,
    items: &[ItemId],
) -> rusqlite::Result<Vec<ItemId>> {
    let mut sent = Vec::new();
    for item_id in items {
        let seq = thread_log::created_seq(tx, thread_id, item_id)?;
        sent.push((seq, item_id.clone()));
    }
    sent.sort_by_key(|(seq, _)| Reverse(*seq));
    Ok(sent.into_iter().map(|(_, item_id)| item_id).collect())
}

/// Sets a Thread's queue going again if it is held.
pub(crate) fn release(
    tx: &mut WriteTx<'_>,
    thread_id: &ThreadId,
    now: Timestamp,
) -> rusqlite::Result<()> {
    let mut queue = thread_queue::get(tx, thread_id)?;
    if !queue.held {
        return Ok(());
    }
    queue.held = false;
    save(tx, thread_id, &queue, now)
}

fn from_queue(message: QueuedMessage) -> Message {
    Message::from_user(message.id, message.text, message.attachments)
}

fn save(
    tx: &mut WriteTx<'_>,
    thread_id: &ThreadId,
    queue: &ThreadQueue,
    now: Timestamp,
) -> rusqlite::Result<()> {
    thread_queue::set(tx, thread_id, queue)?;
    let files = queue.messages.iter().flat_map(|it| &it.attachments);
    let files = files.map(|file| &file.content_ref);
    db_attachments::set_uses(tx, thread_id, UsedBy::Queue, files, now)?;
    thread_queue::publish(tx, thread_id, queue, now)
}

/// A Thread's queue, and where the message `item_id` is in it, or the refusal that says that it
/// isn't.
fn find(
    tx: &WriteTx<'_>,
    thread_id: &ThreadId,
    item_id: &ItemId,
) -> rusqlite::Result<Result<(ThreadQueue, usize), Outcome>> {
    if threads::state(tx, thread_id)?.is_none() {
        return Ok(Err(unknown_thread()));
    }
    let queue = thread_queue::get(tx, thread_id)?;
    Ok(match position(&queue, item_id) {
        Some(at) => Ok((queue, at)),
        None => Err(unknown_message()),
    })
}

fn position(queue: &ThreadQueue, item_id: &ItemId) -> Option<usize> {
    let mut messages = queue.messages.iter();
    messages.position(|message| message.id == *item_id)
}

fn unknown_message() -> Outcome {
    refuse(
        ErrorCode::UnknownQueuedMessage,
        "that message isn't in the Thread's queue; it may have been sent",
    )
}

pub(super) fn queue_full() -> Outcome {
    refuse(
        ErrorCode::QueueFull,
        "the Thread's queue has no room for a message of that length",
    )
}
