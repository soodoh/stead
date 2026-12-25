//! The requests on Threads. [`check`] refuses what is wrong with a request in itself. The
//! rest runs inside the transaction that records the response, and refuses before it changes
//! anything. What a Thread runs on is in `options`.

use std::path::Path;

use rusqlite::Connection;
use stead_harness::{Command, CommandId};
use stead_protocol::request::{
    ErrorCode, MAX_MESSAGE_LEN, MAX_TITLE_LEN, Outcome, RequestBody, RequestError, ResponseBody,
};
use stead_protocol::thread::{Thread, ThreadOptions, ThreadState};
use stead_protocol::thread_log::{EntryBody, Item, ItemId, ItemKind, Origin, ThreadId};
use stead_protocol::{Timestamp, Ulid};

use crate::database::harness_sessions::SessionStart;
use crate::database::thread_log::{self, NewEntry};
use crate::database::{WriteTx, harness_sessions, outbox, projects as db_projects, threads};
use crate::mapper::MappingState;
use crate::profile::Profiles;
use crate::{handoff, random};

mod options;

pub use options::{rename_profile, set as set_options};

/// Why `body` is wrong in itself, if it is. This looks at the filesystem, which can be slow,
/// so it runs outside the transaction. `project_path` is the registered Project repository path
/// resolved from a `thread_create`'s `cwd`, if any.
pub fn check(
    body: &RequestBody,
    profiles: &Profiles,
    project_path: Option<&str>,
) -> Option<RequestError> {
    match body {
        RequestBody::ThreadCreate {
            cwd,
            title,
            options,
        } => {
            let path = Path::new(cwd);
            if !path.is_absolute() || !path.is_dir() {
                return Some(RequestError {
                    code: ErrorCode::InvalidCwd,
                    message: "the cwd isn't an absolute path to a directory".to_owned(),
                });
            }
            let title = title.as_deref();
            title
                .and_then(|it| check_text(it, MAX_TITLE_LEN, "title", ErrorCode::InvalidTitle))
                .or_else(|| {
                    let options = options.clone().unwrap_or_default();
                    options::check_for_new_thread(options, project_path, profiles).err()
                })
        }
        RequestBody::ThreadSetOptions { options, .. } => options::check(options, profiles).err(),
        RequestBody::ThreadSend { text, .. } => {
            check_text(text, MAX_MESSAGE_LEN, "message", ErrorCode::InvalidMessage)
        }
        _ => None,
    }
}

/// Why `text` can't be the `what` of something, if it can't.
pub(crate) fn check_text(
    text: &str,
    max_len: usize,
    what: &str,
    code: ErrorCode,
) -> Option<RequestError> {
    (text.trim().is_empty() || text.len() > max_len).then(|| RequestError {
        code,
        message: format!("a {what} can't be blank or longer than {max_len} bytes"),
    })
}

/// Answers a `thread_create` that passed [`check`]. `resolved_repo` is the canonical repository
/// path resolved from `cwd` outside the transaction, if `cwd` lies inside a git repository.
pub fn create(
    tx: &mut WriteTx<'_>,
    cwd: String,
    title: Option<String>,
    options: ThreadOptions,
    resolved_repo: Option<&str>,
    profiles: &Profiles,
    now: Timestamp,
) -> rusqlite::Result<Outcome> {
    let project = match resolved_repo {
        Some(repo_path) => db_projects::by_path(tx, repo_path)?,
        None => None,
    };
    let project_path = project.as_ref().map(|project| project.path.as_str());
    let options = match options::for_new_thread(options, project_path, profiles) {
        Ok(options) => options,
        Err(refusal) => return Ok(Outcome::Error(refusal)),
    };
    let thread = Thread {
        id: ThreadId::new(fresh_id(now)?.to_string()),
        project_id: project.map(|project| project.id),
        cwd,
        title,
        state: ThreadState::Idle,
        profile: options.profile,
        model: options.model,
        effort: options.effort,
        access_level: options.access_level,
        plan_mode: options.plan_mode,
        parent: None,
    };
    threads::create(tx, &thread)?;
    harness_sessions::create_first(tx, &thread.id)?;
    Ok(Outcome::Result(ResponseBody::ThreadCreated {
        thread: Box::new(thread),
    }))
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
    let kind = ItemKind::UserMessage {
        text: text.clone(),
        attachments: Vec::new(),
    };
    let session_index = next_message_session(tx, thread_id)?;
    let item_id = add_item(tx, thread_id, session_index, kind, now)?;
    let prompt = Command::prompt_text(fresh_command_id(now)?, text.as_str());
    outbox::push(tx, thread_id, &prompt)?;
    harness_sessions::update_mapping(tx, thread_id, |mapping| {
        mapping.user_message_accepted(prompt.id, item_id.clone());
    })?;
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

/// Answers `thread_fresh_session`: it marks in the Thread log that a Fresh session starts there,
/// and has the Thread's next message go to a new Harness session.
pub fn start_fresh_session(
    tx: &mut WriteTx<'_>,
    thread_id: &ThreadId,
    now: Timestamp,
) -> rusqlite::Result<Outcome> {
    match threads::state(tx, thread_id)? {
        None => return Ok(unknown_thread()),
        Some(ThreadState::Working) => {
            return Ok(refuse(
                ErrorCode::ThreadWorking,
                "the Thread is working; interrupt it or wait for it first",
            ));
        }
        Some(_) => {}
    }
    leave_session(tx, thread_id, SessionStart::Fresh, now)?;
    let session_index = next_message_session(tx, thread_id)?;
    add_item(tx, thread_id, session_index, ItemKind::FreshSession, now)?;
    Ok(Outcome::Result(ResponseBody::ThreadFreshSessionStarted))
}

/// Has a Thread go on in another Harness session, which starts with `start`: at once, or, while a
/// process runs the current one, once that has ended. Its runner sees to that.
fn leave_session(
    tx: &mut WriteTx<'_>,
    thread_id: &ThreadId,
    start: SessionStart,
    now: Timestamp,
) -> rusqlite::Result<()> {
    threads::set_next_session(tx, thread_id, Some(start))?;
    if harness_sessions::current(tx, thread_id)?.process.is_some() {
        tx.wake_harness(thread_id);
        return Ok(());
    }
    handoff::start_next_session(tx, thread_id, now)
}

/// The index of the Harness session that a message sent now goes to.
fn next_message_session(tx: &WriteTx<'_>, thread_id: &ThreadId) -> rusqlite::Result<u32> {
    let current = harness_sessions::current(tx, thread_id)?.index;
    let is_leaving = threads::next_session(tx, thread_id)?.is_some();
    Ok(current + u32::from(is_leaving))
}

/// Adds an item of Steady's own to the Thread log, outside any Turn.
fn add_item(
    tx: &mut WriteTx<'_>,
    thread_id: &ThreadId,
    session_index: u32,
    kind: ItemKind,
    now: Timestamp,
) -> rusqlite::Result<ItemId> {
    let id = ItemId::new(fresh_id(now)?.to_string());
    let item = Item {
        id: id.clone(),
        turn_id: None,
        scope: None,
        session_index,
        anchor: None,
        origin: Origin::Live,
        rewound_by: None,
        resolution: None,
        kind,
    };
    let entry = NewEntry {
        timestamp: now,
        turn_id: None,
        body: EntryBody::Create { item },
    };
    thread_log::append(tx, thread_id, entry)?;
    Ok(id)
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

pub(crate) fn refuse(code: ErrorCode, message: &str) -> Outcome {
    Outcome::Error(RequestError {
        code,
        message: message.to_owned(),
    })
}

/// A fresh id. Without one the transaction can't go on, so a failure rolls it back as one
/// of the database would.
pub(crate) fn fresh_id(now: Timestamp) -> rusqlite::Result<Ulid> {
    random::ulid(now).map_err(|error| rusqlite::Error::ToSqlConversionFailure(Box::new(error)))
}

fn fresh_command_id(now: Timestamp) -> rusqlite::Result<CommandId> {
    Ok(CommandId::new(fresh_id(now)?.to_string()))
}
