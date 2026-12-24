//! The requests on Threads. [`check`] refuses what is wrong with a request in itself. The
//! rest runs inside the transaction that records the response, and refuses before it changes
//! anything.

use std::path::Path;

use rusqlite::Connection;
use stead_harness::{Command, CommandId};
use stead_protocol::request::{
    ErrorCode, MAX_MESSAGE_LEN, MAX_TITLE_LEN, Outcome, RequestBody, RequestError, ResponseBody,
};
use stead_protocol::thread::{Thread, ThreadState};
use stead_protocol::thread_log::{EntryBody, Item, ItemId, ItemKind, Origin, ThreadId};
use stead_protocol::{Timestamp, Ulid};

use crate::database::thread_log::{self, NewEntry};
use crate::database::{WriteTx, harness_sessions, outbox, threads};
use crate::mapper::MappingState;
use crate::{profile, random};

/// The index of a Thread's first Harness session, which is its only one for now.
const ONLY_SESSION: u32 = 0;

/// Why `body` is wrong in itself, if it is. This looks at the filesystem, which can be slow,
/// so it runs outside the transaction.
pub fn check(body: &RequestBody) -> Option<RequestError> {
    match body {
        RequestBody::ThreadCreate { cwd, title } => {
            let path = Path::new(cwd);
            if !path.is_absolute() || !path.is_dir() {
                return Some(RequestError {
                    code: ErrorCode::InvalidCwd,
                    message: "the cwd isn't an absolute path to a directory".to_owned(),
                });
            }
            let title = title.as_deref()?;
            check_text(title, MAX_TITLE_LEN, "title", ErrorCode::InvalidTitle)
        }
        RequestBody::ThreadSend { text, .. } => {
            check_text(text, MAX_MESSAGE_LEN, "message", ErrorCode::InvalidMessage)
        }
        _ => None,
    }
}

fn check_text(text: &str, max_len: usize, what: &str, code: ErrorCode) -> Option<RequestError> {
    (text.trim().is_empty() || text.len() > max_len).then(|| RequestError {
        code,
        message: format!("a {what} can't be blank or longer than {max_len} bytes"),
    })
}

/// Answers a `thread_create` that passed [`check`].
pub fn create(
    tx: &mut WriteTx<'_>,
    cwd: String,
    title: Option<String>,
    now: Timestamp,
) -> rusqlite::Result<Outcome> {
    let thread = Thread {
        id: ThreadId::new(fresh_id(now)?.to_string()),
        cwd,
        title,
        state: ThreadState::Idle,
        profile: profile::IMPLICIT_CLAUDE.to_owned(),
    };
    threads::create(tx, &thread)?;
    harness_sessions::create(tx, &thread.id, ONLY_SESSION)?;
    Ok(Outcome::Result(ResponseBody::ThreadCreated { thread }))
}

/// Answers a `thread_send` that passed [`check`]: it writes the message to the Thread log, for
/// clients to see before the Harness has it, and queues the command that gives it to the
/// Harness. When none runs for the Thread, the command starts one.
pub fn send(
    tx: &mut WriteTx<'_>,
    thread_id: &ThreadId,
    text: String,
    now: Timestamp,
) -> rusqlite::Result<Outcome> {
    if threads::state(tx, thread_id)?.is_none() {
        return Ok(unknown_thread());
    }
    let item_id = ItemId::new(fresh_id(now)?.to_string());
    let prompt = Command::prompt_text(fresh_command_id(now)?, text.as_str());
    outbox::push(tx, thread_id, &prompt)?;
    harness_sessions::update_mapping(tx, thread_id, |mapping| {
        mapping.user_message_accepted(prompt.id, item_id.clone());
    })?;
    let item = Item {
        id: item_id.clone(),
        turn_id: None,
        scope: None,
        session_index: ONLY_SESSION,
        anchor: None,
        origin: Origin::Live,
        rewound_by: None,
        resolution: None,
        kind: ItemKind::UserMessage {
            text,
            attachments: Vec::new(),
        },
    };
    thread_log::append(
        tx,
        thread_id,
        NewEntry {
            timestamp: now,
            turn_id: None,
            body: EntryBody::Create { item },
        },
    )?;
    threads::set_state(tx, thread_id, ThreadState::Working)?;
    Ok(Outcome::Result(ResponseBody::ThreadSent { item_id }))
}

/// Answers `thread_interrupt`: it queues the command that interrupts the Harness. An idle
/// Thread is refused, because the command would interrupt its next Turn instead.
pub fn interrupt(
    tx: &mut WriteTx<'_>,
    thread_id: &ThreadId,
    now: Timestamp,
) -> rusqlite::Result<Outcome> {
    match threads::state(tx, thread_id)? {
        None => return Ok(unknown_thread()),
        Some(ThreadState::Working) => {}
        Some(_) => {
            return Ok(refuse(
                ErrorCode::ThreadNotWorking,
                "the Thread has no Turn to interrupt",
            ));
        }
    }
    let interrupt = Command::interrupt(fresh_command_id(now)?);
    outbox::push(tx, thread_id, &interrupt)?;
    harness_sessions::update_mapping(tx, thread_id, MappingState::user_interrupted)?;
    Ok(Outcome::Result(ResponseBody::ThreadInterruptRequested))
}

/// Answers `thread_mark_read`: it moves the Thread's read watermark up to `seq`, but not past
/// the end of its log.
pub fn mark_read(
    tx: &mut WriteTx<'_>,
    thread_id: &ThreadId,
    seq: u64,
) -> rusqlite::Result<Outcome> {
    let Some(last_seq) = thread_log::last_seq(tx, thread_id)? else {
        return Ok(unknown_thread());
    };
    threads::mark_read(tx, thread_id, seq.min(last_seq))?;
    Ok(Outcome::Result(ResponseBody::ThreadMarkedRead))
}

/// Answers `thread_list`.
pub fn list(connection: &Connection) -> rusqlite::Result<Outcome> {
    let threads = threads::all(connection)?;
    Ok(Outcome::Result(ResponseBody::ThreadList { threads }))
}

fn unknown_thread() -> Outcome {
    refuse(ErrorCode::UnknownThread, "there is no such Thread")
}

fn refuse(code: ErrorCode, message: &str) -> Outcome {
    Outcome::Error(RequestError {
        code,
        message: message.to_owned(),
    })
}

/// A fresh id. Without one the transaction can't go on, so a failure rolls it back as one
/// of the database would.
fn fresh_id(now: Timestamp) -> rusqlite::Result<Ulid> {
    random::ulid(now).map_err(|error| rusqlite::Error::ToSqlConversionFailure(Box::new(error)))
}

fn fresh_command_id(now: Timestamp) -> rusqlite::Result<CommandId> {
    Ok(CommandId::new(fresh_id(now)?.to_string()))
}
