//! The requests on Threads. Each runs inside the transaction that records its response, and
//! refuses before it changes anything.

use std::path::Path;

use rusqlite::Connection;
use stead_harness::{Command, CommandId};
use stead_protocol::request::{
    ErrorCode, MAX_MESSAGE_LEN, MAX_TITLE_LEN, Outcome, RequestError, ResponseBody,
};
use stead_protocol::thread::{Thread, ThreadState};
use stead_protocol::thread_log::{EntryBody, Item, ItemId, ItemKind, Origin, ThreadId};
use stead_protocol::{Timestamp, Ulid};

use crate::database::outbox::{self, QueuedCommand};
use crate::database::thread_log::{self, NewEntry};
use crate::database::{WriteTx, threads};
use crate::{profile, random};

/// The index of a Thread's Harness session, which is its only one for now.
const ONLY_SESSION: u32 = 0;

/// Answers `thread_create`.
pub fn create(
    tx: &mut WriteTx<'_>,
    cwd: String,
    title: Option<String>,
    now: Timestamp,
) -> rusqlite::Result<Outcome> {
    let path = Path::new(&cwd);
    if !path.is_absolute() || !path.is_dir() {
        return Ok(refuse(
            ErrorCode::InvalidCwd,
            format!("{cwd} isn't an absolute path to a directory"),
        ));
    }
    if let Some(title) = &title
        && (title.trim().is_empty() || title.len() > MAX_TITLE_LEN)
    {
        return Ok(refuse(
            ErrorCode::InvalidTitle,
            format!("a title can't be blank or longer than {MAX_TITLE_LEN} bytes"),
        ));
    }
    let thread = Thread {
        id: ThreadId::new(fresh_id(now)?.to_string()),
        cwd,
        title,
        state: ThreadState::Idle,
        profile: profile::IMPLICIT_CLAUDE.to_owned(),
    };
    threads::create(tx, &thread)?;
    Ok(Outcome::Result(ResponseBody::ThreadCreated { thread }))
}

/// Answers `thread_send`: it writes the message to the Thread log, for clients to see before
/// the Harness has it, and queues the command that gives it to the Harness.
pub fn send(
    tx: &mut WriteTx<'_>,
    thread_id: &ThreadId,
    text: String,
    now: Timestamp,
) -> rusqlite::Result<Outcome> {
    if text.trim().is_empty() || text.len() > MAX_MESSAGE_LEN {
        return Ok(refuse(
            ErrorCode::InvalidMessage,
            format!("a message can't be blank or longer than {MAX_MESSAGE_LEN} bytes"),
        ));
    }
    if threads::state(tx, thread_id)?.is_none() {
        return Ok(unknown_thread());
    }
    let item_id = ItemId::new(fresh_id(now)?.to_string());
    let prompt = Command::prompt_text(fresh_command_id(now)?, text.as_str());
    outbox::push(
        tx,
        thread_id,
        &QueuedCommand {
            command: prompt,
            item_id: Some(item_id.clone()),
        },
    )?;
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
                "the Thread has no Turn to interrupt".to_owned(),
            ));
        }
    }
    outbox::push(
        tx,
        thread_id,
        &QueuedCommand {
            command: Command::interrupt(fresh_command_id(now)?),
            item_id: None,
        },
    )?;
    Ok(Outcome::Result(ResponseBody::ThreadInterruptRequested))
}

/// Answers `thread_list`.
pub fn list(connection: &Connection) -> rusqlite::Result<Outcome> {
    let threads = threads::all(connection)?;
    Ok(Outcome::Result(ResponseBody::ThreadList { threads }))
}

fn unknown_thread() -> Outcome {
    refuse(
        ErrorCode::UnknownThread,
        "there is no such Thread".to_owned(),
    )
}

fn refuse(code: ErrorCode, message: String) -> Outcome {
    Outcome::Error(RequestError { code, message })
}

/// A fresh id. Without one the transaction can't go on, so a failure rolls it back as one
/// of the database would.
fn fresh_id(now: Timestamp) -> rusqlite::Result<Ulid> {
    random::ulid(now).map_err(|error| rusqlite::Error::ToSqlConversionFailure(Box::new(error)))
}

fn fresh_command_id(now: Timestamp) -> rusqlite::Result<CommandId> {
    Ok(CommandId::new(fresh_id(now)?.to_string()))
}
