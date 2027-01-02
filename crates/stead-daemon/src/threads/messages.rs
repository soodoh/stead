//! Messages to a Thread's agent: which way each one goes, and taking one back.

use rusqlite::Connection;
use stead_harness::{Capability, Command, CommandBody, CommandId};
use stead_protocol::Timestamp;
use stead_protocol::request::{ErrorCode, FollowUp, Outcome, ResponseBody, WithdrawalOutcome};
use stead_protocol::thread_log::{
    Attachment, ContentRef, EntryBody, ItemId, ItemKind, MessageSender, Origin, Patch,
    StoredAttachment, ThreadId,
};

use super::stead_messages::{AttachedNote, add_notes, forget_interrupted_turn};
use super::{
    add_item_as, fresh_command_id, fresh_id, index, lifecycle, next_message_session, queue, refuse,
    unknown_thread,
};
use crate::attachments;
use crate::database::thread_log::{self, NewEntry};
use crate::database::{WriteTx, harness_sessions, outbox, stead_messages, threads};
use crate::harnesses::replacement;
use crate::mapper::{MappingState, Unread};
use crate::profile::Profiles;
use crate::settings::sections;
use crate::usage_limits;

/// Which way a message goes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Path {
    /// To the Harness.
    Harness(Delivery),
    /// Into the Thread's queue.
    Queue,
}

/// How the Harness gets a message.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Delivery {
    /// To start a Turn.
    Prompt,
    /// Into the running Turn.
    Steer,
}

/// A message, with the id that its item gets.
pub(crate) struct Message {
    pub id: ItemId,
    pub text: String,
    /// The files sent with it.
    pub attachments: Vec<StoredAttachment>,
    /// Who sent it, or `None` for the user.
    pub sender: Option<MessageSender>,
}

impl Message {
    /// A message from the user.
    pub fn from_user(id: ItemId, text: String, attachments: Vec<StoredAttachment>) -> Self {
        Self {
            id,
            text,
            attachments,
            sender: None,
        }
    }
}

/// Which way a message goes based on the Thread's visible Turn and blocking-question state,
/// ignoring any tentative scheduled-resume probe.
///
/// A Harness whose process is to be replaced isn't steered. If the agent didn't read the message in
/// time, the old process would start another Turn for it, with what the user has just changed.
fn visible_path(
    connection: &Connection,
    thread_id: &ThreadId,
    mapping: &MappingState,
    follow_up: FollowUp,
    profiles: &Profiles,
    now: Timestamp,
) -> rusqlite::Result<Path> {
    let path = if mapping.is_working_visible() {
        let can_steer = follow_up == FollowUp::Steer
            && harness_sessions::current(connection, thread_id)?.supports(Capability::Steer)
            && replacement::agenda(connection, thread_id, profiles, now)?
                .replacement
                .allows_messages();
        if can_steer {
            Path::Harness(Delivery::Steer)
        } else {
            Path::Queue
        }
    } else if follow_up == FollowUp::Queue && mapping.has_blocking_question() {
        // Something in the background asks between two Turns.
        Path::Queue
    } else {
        Path::Harness(Delivery::Prompt)
    };
    Ok(path)
}

/// Whether cancelling a currently armed scheduled-resume probe will leave it suppressed while
/// unwinding on the Harness (rather than taking it back cleanly from the outbox).
pub(super) fn probe_will_be_suppressed(
    connection: &Connection,
    mapping: &MappingState,
) -> rusqlite::Result<bool> {
    let Some(cmd_id) = mapping.scheduled_resume_command() else {
        return Ok(false);
    };
    Ok(mapping.is_scheduled_resume_suppressed() || !outbox::can_take_back(connection, cmd_id)?)
}

/// Resolves `(intended_path, will_be_suppressed)` for delivering a message when a scheduled-resume
/// probe may be armed or unwinding.
///
/// `intended_path` is the path based on visible Turn and blocking-question state (ignoring any
/// tentative probe). When `will_be_suppressed` is `true`, delivery must queue behind the unwinding
/// probe even when `intended_path` is `Path::Harness(_)`.
pub(super) fn resolve_path(
    connection: &Connection,
    thread_id: &ThreadId,
    mapping: &MappingState,
    follow_up: FollowUp,
    profiles: &Profiles,
    now: Timestamp,
) -> rusqlite::Result<(Path, bool)> {
    let intended_path = visible_path(connection, thread_id, mapping, follow_up, profiles, now)?;
    let will_be_suppressed = probe_will_be_suppressed(connection, mapping)?;
    Ok((intended_path, will_be_suppressed))
}

/// Answers a `thread_send` that passed [`check`](super::check). One that isn't queued is written
/// to the Thread log, for clients to see before the Harness has it, together with the command that
/// gives it to the Harness. When none runs for the Thread, the command starts one.
pub fn send(
    tx: &mut WriteTx<'_>,
    thread_id: &ThreadId,
    text: String,
    files: &[ContentRef],
    follow_up: Option<FollowUp>,
    profiles: &Profiles,
    now: Timestamp,
) -> rusqlite::Result<Outcome> {
    if threads::state(tx, thread_id)?.is_none() {
        return Ok(unknown_thread());
    }
    let files = match attachments::find(tx, files)? {
        Ok(files) => files,
        Err(refusal) => return Ok(refusal),
    };
    let mapping = harness_sessions::mapping(tx, thread_id)?;
    let follow_up = follow_up.unwrap_or(match profiles.threads().follow_up {
        sections::FollowUp::Steer => FollowUp::Steer,
        sections::FollowUp::Queue => FollowUp::Queue,
    });
    let (intended_path, will_be_suppressed) =
        resolve_path(tx, thread_id, &mapping, follow_up, profiles, now)?;
    if intended_path != Path::Queue && mapping.has_blocking_question() {
        return Ok(question_pending());
    }
    let effective_path = if will_be_suppressed {
        Path::Queue
    } else {
        intended_path
    };
    match effective_path {
        Path::Queue => {
            if !queue::fits_new(tx, thread_id, &text, &files, now)? {
                return Ok(queue::queue_full());
            }
            usage_limits::cancel(tx, thread_id, true, now)?;
            queue::add(tx, thread_id, text, files, profiles, now)
        }
        Path::Harness(delivery) => {
            usage_limits::cancel(tx, thread_id, true, now)?;
            let id = ItemId::new(fresh_id(now)?.to_string());
            let message = Message::from_user(id, text, files);
            deliver(tx, thread_id, message, delivery, profiles, now)
        }
    }
}

/// Answers a `thread_interrupt_and_send` that passed [`check`](super::check).
///
/// A steer that the agent hasn't read stays ahead of the message. The adapters see to that: pi's
/// gets it back before it interrupts and sends it again, and Claude keeps it for the next Turn. agy
/// can't give one back, and doesn't say whether the agent has read it.
pub fn interrupt_and_send(
    tx: &mut WriteTx<'_>,
    thread_id: &ThreadId,
    text: String,
    files: &[ContentRef],
    profiles: &Profiles,
    now: Timestamp,
) -> rusqlite::Result<Outcome> {
    if threads::state(tx, thread_id)?.is_none() {
        return Ok(unknown_thread());
    }
    let files = match attachments::find(tx, files)? {
        Ok(files) => files,
        Err(refusal) => return Ok(refusal),
    };
    let mapping = harness_sessions::mapping(tx, thread_id)?;
    let will_be_suppressed = probe_will_be_suppressed(tx, &mapping)?;
    let working_ordinary = mapping.is_working_visible();
    if threads::waiting_project_trust(tx, thread_id)?.is_some()
        || (!working_ordinary && mapping.has_blocking_question())
    {
        return Ok(question_pending());
    }
    if will_be_suppressed && !queue::fits_new(tx, thread_id, &text, &files, now)? {
        return Ok(queue::queue_full());
    }
    usage_limits::cancel(tx, thread_id, true, now)?;
    if will_be_suppressed {
        if working_ordinary {
            interrupt_turn(tx, thread_id, now)?;
        }
        // The cancelled probe is unwinding on the Harness; place this message at the front of
        // the queue so `queue::advance` dispatches it immediately once the probe settles.
        return queue::add_front(tx, thread_id, text, files, profiles, now);
    }
    if working_ordinary {
        interrupt_turn(tx, thread_id, now)?;
    }
    let id = ItemId::new(fresh_id(now)?.to_string());
    let message = Message::from_user(id, text, files);
    deliver(tx, thread_id, message, Delivery::Prompt, profiles, now)
}

/// Queues the command that interrupts the Turn that runs or is due. The agent isn't to go on with an
/// earlier one after that either.
pub(super) fn interrupt_turn(
    tx: &mut WriteTx<'_>,
    thread_id: &ThreadId,
    now: Timestamp,
) -> rusqlite::Result<()> {
    forget_interrupted_turn(tx, thread_id)?;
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
    lifecycle::on_owner_message(tx, thread_id, now)?;
    index::publish(tx, thread_id, profiles, now)?;
    Ok(Outcome::Result(ResponseBody::ThreadSent {
        item_id,
        queued: false,
    }))
}

/// Writes a message to the Thread log, and queues the command that gives it to the Harness.
pub(crate) fn write_and_send(
    tx: &mut WriteTx<'_>,
    thread_id: &ThreadId,
    Message {
        id,
        mut text,
        attachments: files,
        mut sender,
    }: Message,
    delivery: Delivery,
    now: Timestamp,
) -> rusqlite::Result<()> {
    let is_from_stead = matches!(sender, Some(MessageSender::Stead { .. }));
    if let Some(MessageSender::Stead { reasons }) = &mut sender {
        add_notes(tx, thread_id, &id, &mut text, reasons)?;
    }
    let mut content = attachments::content(tx, &text, &files)?;
    let session_index = match delivery {
        Delivery::Prompt => next_message_session(tx, thread_id)?,
        // The running Turn belongs to the current session, even if the next message won't.
        Delivery::Steer => harness_sessions::current(tx, thread_id)?.index,
    };
    let attached_note = if is_from_stead || is_command(&text) {
        None
    } else {
        super::stead_messages::take_notes(tx, thread_id, now)?
    };
    if let Some(note) = &attached_note {
        add_note_item(tx, thread_id, note, session_index, now)?;
        content.insert(0, note.block());
    }
    let body = match delivery {
        Delivery::Prompt => CommandBody::Prompt { content },
        Delivery::Steer => CommandBody::Steer { content },
    };
    let kind = ItemKind::UserMessage {
        text,
        attachments: files.into_iter().map(Attachment::Content).collect(),
        withdrawn: false,
        sender,
    };
    add_item_as(tx, thread_id, id.clone(), session_index, kind, now)?;
    let command = Command::new(fresh_command_id(now)?, body);
    outbox::push(tx, thread_id, &command)?;
    let mut mapping = harness_sessions::mapping(tx, thread_id)?;
    if is_from_stead {
        mapping.stead_message_accepted(command.id, id);
    } else if let Some(note) = attached_note {
        mapping.user_message_accepted_with_note(command.id, id, note.item_id);
    } else {
        mapping.user_message_accepted(command.id, id);
    }
    harness_sessions::set_mapping(tx, thread_id, &mapping)?;
    harness_sessions::set_suggested_reply(tx, thread_id, None)?;
    threads::set_state(tx, thread_id, mapping.thread_state())?;
    threads::set_resets_at(tx, thread_id, None)
}

/// Whether a Harness may run this message as a command of its own, which a path isn't. Anything put
/// in front of it would keep the Harness from that.
fn is_command(text: &str) -> bool {
    text.strip_prefix('/').is_some_and(|rest| {
        let name = rest.split_whitespace().next().unwrap_or_default();
        rest.starts_with(name) && !name.is_empty() && !name.contains('/')
    })
}

/// Writes the notes from Stead that go along with a message to the Thread log.
fn add_note_item(
    tx: &mut WriteTx<'_>,
    thread_id: &ThreadId,
    note: &AttachedNote,
    session_index: u32,
    now: Timestamp,
) -> rusqlite::Result<()> {
    let kind = ItemKind::UserMessage {
        text: note.text.clone(),
        attachments: Vec::new(),
        withdrawn: false,
        sender: Some(MessageSender::Stead {
            reasons: note.reasons.clone(),
        }),
    };
    add_item_as(
        tx,
        thread_id,
        note.item_id.clone(),
        session_index,
        kind,
        now,
    )
}

/// Has the notes from Stead that wait go along with the user's first message that waits for a
/// process, if there is one. It was sent before there was anything to tell, so it is the next
/// message that the agent gets.
pub(crate) fn attach_notes(
    tx: &mut WriteTx<'_>,
    thread_id: &ThreadId,
    now: Timestamp,
) -> rusqlite::Result<()> {
    let mut mapping = harness_sessions::mapping(tx, thread_id)?;
    for mut command in outbox::accepted(tx, thread_id)? {
        let (CommandBody::Prompt { content } | CommandBody::Steer { content }) = &mut command.body
        else {
            continue;
        };
        let Some(item_id) = mapping.accepted_item(&command.id).cloned() else {
            continue;
        };
        let item = thread_log::item(tx, thread_id, &item_id)?;
        let Some(ItemKind::UserMessage {
            text, sender: None, ..
        }) = item.map(|item| item.kind)
        else {
            continue;
        };
        if is_command(&text) || mapping.has_attached_note(&command.id) {
            continue;
        }
        let Some(note) = super::stead_messages::take_notes(tx, thread_id, now)? else {
            return Ok(());
        };
        let session_index = next_message_session(tx, thread_id)?;
        add_note_item(tx, thread_id, &note, session_index, now)?;
        content.insert(0, note.block());
        outbox::set_body(tx, &command)?;
        mapping.attach_note(command.id, note.item_id);
        return harness_sessions::set_mapping(tx, thread_id, &mapping);
    }
    Ok(())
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
        Some(Unread::Requeuing(command_id)) => {
            // The request takes over from the Stop: the message isn't to go into the queue.
            let command_id = command_id.clone();
            mapping.withdraw(command_id);
            harness_sessions::set_mapping(tx, thread_id, &mapping)?;
            return Ok(Withdrawal::Asked);
        }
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
        end_unsent(tx, thread_id, &mut mapping, &command_id, item_id, now)?;
        harness_sessions::set_mapping(tx, thread_id, &mapping)?;
        if !mapping.is_working_visible()
            && outbox::accepted(tx, thread_id)?.is_empty()
            && threads::waiting_project_trust(tx, thread_id)?.is_some()
        {
            crate::project_trust::cancel_thread(tx, thread_id, now)?;
            mapping = harness_sessions::mapping(tx, thread_id)?;
        } else {
            threads::set_state(tx, thread_id, mapping.thread_state())?;
        }
        threads::touch_activity(tx, thread_id, now)?;
        queue::advance(tx, thread_id, &mapping, profiles, now)?;
        index::publish(tx, thread_id, profiles, now)?;
        return settled(WithdrawalOutcome::Withdrawn);
    }
    if !can_ask_back(tx, thread_id, &command_id)? {
        return Ok(Withdrawal::Settled(unsupported()));
    }
    mapping.withdraw(command_id.clone());
    harness_sessions::set_mapping(tx, thread_id, &mapping)?;
    let withdraw = CommandBody::WithdrawSteer { steer: command_id };
    outbox::push(
        tx,
        thread_id,
        &Command::new(fresh_command_id(now)?, withdraw),
    )?;
    threads::touch_activity(tx, thread_id, now)?;
    index::publish(tx, thread_id, profiles, now)?;
    Ok(Withdrawal::Asked)
}

/// Whether a message that the Thread's adapter was given can be asked back. An adapter gives back
/// what it holds, even where its Harness can't.
pub(crate) fn can_ask_back(
    tx: &WriteTx<'_>,
    thread_id: &ThreadId,
    command_id: &CommandId,
) -> rusqlite::Result<bool> {
    Ok(
        harness_sessions::current(tx, thread_id)?.supports(Capability::WithdrawSteer)
            || outbox::is_held(tx, command_id)?,
    )
}

/// Records the end of a message that the Harness never heard of. The caller saves `mapping`, and
/// sees to it that the message doesn't go out any more.
fn end_unsent(
    tx: &mut WriteTx<'_>,
    thread_id: &ThreadId,
    mapping: &mut MappingState,
    command_id: &CommandId,
    item_id: &ItemId,
    now: Timestamp,
) -> rusqlite::Result<()> {
    mapping.message_withdrawn(command_id);
    let turn_id = mapping.visible_turn_id().cloned();
    thread_log::append(
        tx,
        thread_id,
        NewEntry {
            timestamp: now,
            turn_id: turn_id.clone(),
            body: EntryBody::Patch {
                item_id: item_id.clone(),
                patch: Patch::Withdraw,
            },
        },
    )?;
    if let Some(note_id) = mapping.take_attached_note(command_id) {
        thread_log::append(
            tx,
            thread_id,
            NewEntry {
                timestamp: now,
                turn_id,
                body: EntryBody::Patch {
                    item_id: note_id.clone(),
                    patch: Patch::Withdraw,
                },
            },
        )?;
        stead_messages::put_back(tx, thread_id, &note_id)?;
    }
    Ok(())
}

/// Ends the messages that the Harness never got, before its process is ended for good. The end of
/// the process would otherwise give each a Turn, as if the agent had read it. One from Stead waits
/// again, since nobody can send it another time.
pub(super) fn end_never_sent(
    tx: &mut WriteTx<'_>,
    thread_id: &ThreadId,
    now: Timestamp,
) -> rusqlite::Result<()> {
    let mut mapping = harness_sessions::mapping(tx, thread_id)?;
    let unread: Vec<ItemId> = mapping.accepted_items().cloned().collect();
    for item_id in unread {
        let Some(Unread::Sent(command_id) | Unread::Requeuing(command_id)) =
            mapping.unread(&item_id)
        else {
            continue;
        };
        let command_id = command_id.clone();
        if outbox::take_back(tx, &command_id)? || outbox::is_held(tx, &command_id)? {
            end_unsent(tx, thread_id, &mut mapping, &command_id, &item_id, now)?;
            stead_messages::put_back(tx, thread_id, &item_id)?;
        }
    }
    harness_sessions::set_mapping(tx, thread_id, &mapping)
}

/// Has the messages that the agent hasn't read go back into the Thread's queue, as far as the
/// Harness gives them back. Otherwise it would start another Turn for them after an interrupt.
/// Returns the mapper's state as it is saved then.
pub(super) fn return_unread(
    tx: &mut WriteTx<'_>,
    thread_id: &ThreadId,
    now: Timestamp,
) -> rusqlite::Result<MappingState> {
    let mut mapping = harness_sessions::mapping(tx, thread_id)?;
    let unread: Vec<ItemId> = mapping.accepted_items().cloned().collect();
    // The Harness gives them back one by one, and each goes to the front of the queue.
    for item_id in queue::last_sent_first(tx, thread_id, &unread)? {
        let Some(Unread::Sent(command_id)) = mapping.unread(&item_id) else {
            continue;
        };
        let command_id = command_id.clone();
        if outbox::take_back(tx, &command_id)? {
            end_unsent(tx, thread_id, &mut mapping, &command_id, &item_id, now)?;
            queue::put_back(tx, thread_id, &[item_id], now)?;
        } else if can_ask_back(tx, thread_id, &command_id)? {
            mapping.withdraw_to_queue(command_id.clone());
            let withdraw = CommandBody::WithdrawSteer { steer: command_id };
            outbox::push(
                tx,
                thread_id,
                &Command::new(fresh_command_id(now)?, withdraw),
            )?;
        }
    }
    harness_sessions::set_mapping(tx, thread_id, &mapping)?;
    threads::set_state(tx, thread_id, mapping.thread_state())?;
    Ok(mapping)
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
