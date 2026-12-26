//! Messages to a Thread's agent: which way each one goes, and taking one back.

use rusqlite::Connection;
use stead_harness::{Capability, Command, CommandBody, CommandId, ContentBlock};
use stead_protocol::Timestamp;
use stead_protocol::request::{ErrorCode, FollowUp, Outcome, ResponseBody, WithdrawalOutcome};
use stead_protocol::thread_log::{EntryBody, ItemId, ItemKind, Origin, Patch, ThreadId};

use super::{
    add_item_as, fresh_command_id, fresh_id, index, next_message_session, queue, refuse,
    unknown_thread,
};
use crate::database::thread_log::{self, NewEntry};
use crate::database::{WriteTx, harness_sessions, outbox, threads};
use crate::harnesses::replacement::{self, Replacement};
use crate::mapper::{MappingState, Unread};
use crate::profile::Profiles;
use crate::settings::sections;

/// Which way a message goes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Route {
    /// To the Harness, to start a Turn.
    Prompt,
    /// To the Harness, into the running Turn.
    Steer,
    /// Into the Thread's queue.
    Queue,
}

/// How the Harness gets a message.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Delivery {
    /// To start a Turn.
    Prompt,
    /// Into the running Turn.
    Steer,
}

/// A message, with the id that its item gets.
pub(super) struct Message {
    pub id: ItemId,
    pub text: String,
}

/// Which way a message goes that is to steer or queue, as `follow_up` says. `mapping` is the
/// mapper's state for the Thread.
///
/// A Harness whose process is to be replaced isn't steered. If the agent didn't read the message in
/// time, the old process would start another Turn for it, with what the user has just changed.
pub(super) fn route(
    connection: &Connection,
    thread_id: &ThreadId,
    mapping: &MappingState,
    follow_up: FollowUp,
    profiles: &Profiles,
) -> rusqlite::Result<Route> {
    let route = if mapping.is_working() {
        let can_steer = follow_up == FollowUp::Steer
            && harness_sessions::current(connection, thread_id)?.supports(Capability::Steer)
            && replacement::agenda(connection, thread_id, profiles)?.replacement
                == Replacement::NotNeeded;
        if can_steer {
            Route::Steer
        } else {
            Route::Queue
        }
    } else if follow_up == FollowUp::Queue && mapping.has_blocking_question() {
        // Something in the background asks between two Turns.
        Route::Queue
    } else {
        Route::Prompt
    };
    Ok(route)
}

/// Answers a `thread_send` that passed [`check`](super::check). One that isn't queued is written
/// to the Thread log, for clients to see before the Harness has it, together with the command that
/// gives it to the Harness. When none runs for the Thread, the command starts one.
pub fn send(
    tx: &mut WriteTx<'_>,
    thread_id: &ThreadId,
    text: String,
    follow_up: Option<FollowUp>,
    profiles: &Profiles,
    now: Timestamp,
) -> rusqlite::Result<Outcome> {
    if threads::state(tx, thread_id)?.is_none() {
        return Ok(unknown_thread());
    }
    let mapping = harness_sessions::mapping(tx, thread_id)?;
    let follow_up = follow_up.unwrap_or(match profiles.threads().follow_up {
        sections::FollowUp::Steer => FollowUp::Steer,
        sections::FollowUp::Queue => FollowUp::Queue,
    });
    let delivery = match route(tx, thread_id, &mapping, follow_up, profiles)? {
        Route::Queue => return queue::add(tx, thread_id, text, profiles, now),
        _ if mapping.has_blocking_question() => return Ok(question_pending()),
        Route::Prompt => Delivery::Prompt,
        Route::Steer => Delivery::Steer,
    };
    let id = ItemId::new(fresh_id(now)?.to_string());
    deliver(tx, thread_id, Message { id, text }, delivery, profiles, now)
}

/// Answers a `thread_interrupt_and_send` that passed [`check`](super::check).
///
/// A steer that the agent hasn't read stays ahead of the message. The adapters see to that: pi's
/// gets it back before it interrupts and sends it again, and Claude keeps it for the next Turn.
pub fn interrupt_and_send(
    tx: &mut WriteTx<'_>,
    thread_id: &ThreadId,
    text: String,
    profiles: &Profiles,
    now: Timestamp,
) -> rusqlite::Result<Outcome> {
    if threads::state(tx, thread_id)?.is_none() {
        return Ok(unknown_thread());
    }
    let mapping = harness_sessions::mapping(tx, thread_id)?;
    if mapping.is_working() {
        interrupt_turn(tx, thread_id, now)?;
    } else if mapping.has_blocking_question() {
        return Ok(question_pending());
    }
    let id = ItemId::new(fresh_id(now)?.to_string());
    let message = Message { id, text };
    deliver(tx, thread_id, message, Delivery::Prompt, profiles, now)
}

/// Queues the command that interrupts the Turn that runs or is due.
pub(super) fn interrupt_turn(
    tx: &mut WriteTx<'_>,
    thread_id: &ThreadId,
    now: Timestamp,
) -> rusqlite::Result<()> {
    outbox::push(tx, thread_id, &Command::interrupt(fresh_command_id(now)?))?;
    harness_sessions::update_mapping(tx, thread_id, MappingState::user_interrupted)
}

/// Sends a message that the user wants sent now.
pub(super) fn deliver(
    tx: &mut WriteTx<'_>,
    thread_id: &ThreadId,
    message: Message,
    delivery: Delivery,
    profiles: &Profiles,
    now: Timestamp,
) -> rusqlite::Result<Outcome> {
    let item_id = message.id.clone();
    write_and_send(tx, thread_id, message, delivery, now)?;
    queue::release(tx, thread_id, now)?;
    threads::touch_activity(tx, thread_id, now)?;
    index::publish(tx, thread_id, profiles, now)?;
    Ok(Outcome::Result(ResponseBody::ThreadSent {
        item_id,
        queued: false,
    }))
}

/// Writes a message to the Thread log, and queues the command that gives it to the Harness.
pub(super) fn write_and_send(
    tx: &mut WriteTx<'_>,
    thread_id: &ThreadId,
    Message { id, text }: Message,
    delivery: Delivery,
    now: Timestamp,
) -> rusqlite::Result<()> {
    let content = vec![ContentBlock::text(text.as_str())];
    let (body, session_index) = match delivery {
        Delivery::Prompt => (
            CommandBody::Prompt { content },
            next_message_session(tx, thread_id)?,
        ),
        // The running Turn belongs to the current session, even if the next message won't.
        Delivery::Steer => (
            CommandBody::Steer { content },
            harness_sessions::current(tx, thread_id)?.index,
        ),
    };
    let kind = ItemKind::UserMessage {
        text,
        attachments: Vec::new(),
        withdrawn: false,
    };
    add_item_as(tx, thread_id, id.clone(), session_index, kind, now)?;
    let command = Command::new(fresh_command_id(now)?, body);
    outbox::push(tx, thread_id, &command)?;
    let mut mapping = harness_sessions::mapping(tx, thread_id)?;
    mapping.user_message_accepted(command.id, id);
    harness_sessions::set_mapping(tx, thread_id, &mapping)?;
    threads::set_state(tx, thread_id, mapping.thread_state())?;
    threads::set_resets_at(tx, thread_id, None)
}

/// How far a withdrawal has got.
pub enum Withdrawal {
    /// This is the answer to the request.
    Settled(Outcome),
    /// The Harness has been asked, and hasn't said yet whether it was in time.
    Asked,
}

/// Takes back a message that the agent hasn't read, for a `thread_message_withdraw`. While the
/// Harness hasn't answered, asking again changes nothing, so the caller asks until it is settled.
pub fn withdraw(
    tx: &mut WriteTx<'_>,
    thread_id: &ThreadId,
    item_id: &ItemId,
    profiles: &Profiles,
    now: Timestamp,
) -> rusqlite::Result<Withdrawal> {
    let settled = |outcome| {
        let withdrawn = ResponseBody::ThreadMessageWithdrawn { outcome };
        Ok(Withdrawal::Settled(Outcome::Result(withdrawn)))
    };
    if threads::state(tx, thread_id)?.is_none() {
        return Ok(Withdrawal::Settled(unknown_thread()));
    }
    let mut mapping = harness_sessions::mapping(tx, thread_id)?;
    let command_id = match mapping.unread(item_id) {
        Some(Unread::Sent(command_id)) => command_id.clone(),
        Some(Unread::Withdrawing) => return Ok(Withdrawal::Asked),
        Some(Unread::Unknown) => return Ok(Withdrawal::Settled(unsupported())),
        Some(Unread::TooLate) => return settled(WithdrawalOutcome::AlreadyRead),
        None => {
            let item = thread_log::item(tx, thread_id, item_id)?;
            let item = item.filter(|item| item.origin == Origin::Live && item.scope.is_none());
            return match item.map(|item| item.kind) {
                Some(ItemKind::UserMessage {
                    withdrawn: true, ..
                }) => settled(WithdrawalOutcome::Withdrawn),
                Some(ItemKind::UserMessage { .. }) => settled(WithdrawalOutcome::AlreadyRead),
                _ => Ok(Withdrawal::Settled(refuse(
                    ErrorCode::UnknownMessage,
                    "there is no such message on this Thread",
                ))),
            };
        }
    };
    if outbox::take_back(tx, &command_id)? {
        // The Harness never heard of it.
        mapping.message_withdrawn(&command_id);
        let entry = NewEntry {
            timestamp: now,
            turn_id: mapping.current_turn_id().cloned(),
            body: EntryBody::Patch {
                item_id: item_id.clone(),
                patch: Patch::Withdraw,
            },
        };
        thread_log::append(tx, thread_id, entry)?;
        harness_sessions::set_mapping(tx, thread_id, &mapping)?;
        threads::set_state(tx, thread_id, mapping.thread_state())?;
        threads::touch_activity(tx, thread_id, now)?;
        queue::advance(tx, thread_id, &mapping, profiles, now)?;
        index::publish(tx, thread_id, profiles, now)?;
        return settled(WithdrawalOutcome::Withdrawn);
    }
    if !harness_sessions::current(tx, thread_id)?.supports(Capability::WithdrawSteer) {
        return Ok(Withdrawal::Settled(unsupported()));
    }
    mapping.withdraw(command_id.clone());
    harness_sessions::set_mapping(tx, thread_id, &mapping)?;
    let withdraw = CommandBody::WithdrawSteer { steer: command_id };
    outbox::push(
        tx,
        thread_id,
        &Command::new(CommandId::new(fresh_id(now)?.to_string()), withdraw),
    )?;
    threads::touch_activity(tx, thread_id, now)?;
    index::publish(tx, thread_id, profiles, now)?;
    Ok(Withdrawal::Asked)
}

fn unsupported() -> Outcome {
    refuse(
        ErrorCode::UnsupportedCapability,
        "the running Harness does not support taking a message back",
    )
}

pub(super) fn question_pending() -> Outcome {
    refuse(
        ErrorCode::QuestionPending,
        "the agent waits for the answer to a question; answer or dismiss it first",
    )
}
