//! The command outbox: what each Thread's Harness is still to be sent.
//!
//! A command goes through it in three steps, each a transaction:
//!
//! 1. [`push`] adds it with everything else its request changes, before the Harness hears of
//!    it, so a crash loses none.
//! 2. [`record_input`] adds the bytes the adapter turned it into, with the adapter's state after it.
//!    Only then are they sent to the holder. What the adapter writes of its own accord starts
//!    here.
//! 3. [`remove`] takes it out once the holder has recorded writing it. Until then it is sent
//!    again, under the same id, to every new connection to the holder, which writes each id
//!    once.
//!
//! An `interrupt` in the outbox is always one the user asked for, so the Turn it ends was
//! interrupted for the reason `user`.

use std::collections::BTreeSet;

use rusqlite::{Connection, params};
use stead_harness::{Command, CommandBody, CommandId};
use stead_protocol::thread_log::ThreadId;

use super::{WriteTx, json};

/// Input for a Harness process, which the holder writes to it once.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Input {
    /// The id the holder tells it from any other by.
    pub command_id: CommandId,
    /// What to write.
    pub bytes: Vec<u8>,
}

/// Which commands outlive the process they were meant for, for the next one to take.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Keep {
    /// Every one, and the process doesn't count as one they were meant for: it was sent none.
    Everything,
    /// Every one the holder has no record of writing: the process exited without it.
    Unwritten,
    /// Only those the holder was never sent. It may have written the others and been lost
    /// before Steady could tell, and a Harness must not get a command twice.
    Unsent,
    /// None.
    Nothing,
}

/// Adds a command for the Thread's Harness, after every other. It fails when there is no
/// such Thread, or already a command with its id.
pub fn push(tx: &mut WriteTx<'_>, thread_id: &ThreadId, command: &Command) -> rusqlite::Result<()> {
    tx.prepare_cached("INSERT INTO outbox (command_id, thread_id, body) VALUES (?1, ?2, ?3)")?
        .execute(params![
            command.id.as_str(),
            thread_id.as_str(),
            json::encode(&command.body)?,
        ])?;
    tx.changes.outboxes.insert(thread_id.clone());
    Ok(())
}

/// The Threads whose Harnesses are still to be sent something.
pub fn threads(connection: &Connection) -> rusqlite::Result<Vec<ThreadId>> {
    connection
        .prepare_cached("SELECT DISTINCT thread_id FROM outbox")?
        .query_map([], |row| Ok(ThreadId::new(row.get::<_, String>(0)?)))?
        .collect()
}

/// The commands the Thread's adapter hasn't been given, in the order they were accepted in.
pub fn accepted(connection: &Connection, thread_id: &ThreadId) -> rusqlite::Result<Vec<Command>> {
    connection
        .prepare_cached(
            "SELECT command_id, body FROM outbox
             WHERE thread_id = ?1 AND bytes IS NULL ORDER BY position",
        )?
        .query_map([thread_id.as_str()], |row| {
            let id = CommandId::new(row.get::<_, String>(0)?);
            Ok(Command::new(id, json::get(row, 1)?))
        })?
        .collect()
}

/// Records what the Thread's adapter wants written to its process: for the command with the
/// input's id, or of its own accord when there is none.
pub fn record_input(
    tx: &mut WriteTx<'_>,
    thread_id: &ThreadId,
    input: &Input,
) -> rusqlite::Result<()> {
    tx.prepare_cached(
        "INSERT INTO outbox (command_id, thread_id, bytes, send_order)
         VALUES (?1, ?2, ?3, (
             SELECT ifnull(max(send_order), 0) + 1 FROM outbox WHERE thread_id = ?2
         ))
         ON CONFLICT (command_id) DO UPDATE
         SET bytes = excluded.bytes, send_order = excluded.send_order",
    )?
    .execute(params![
        input.command_id.as_str(),
        thread_id.as_str(),
        input.bytes
    ])?;
    Ok(())
}

/// What the Thread's holder has no record of writing, in the order it was given in.
pub fn unwritten(connection: &Connection, thread_id: &ThreadId) -> rusqlite::Result<Vec<Input>> {
    connection
        .prepare_cached(
            "SELECT command_id, bytes FROM outbox
             WHERE thread_id = ?1 AND bytes IS NOT NULL ORDER BY send_order",
        )?
        .query_map([thread_id.as_str()], |row| {
            Ok(Input {
                command_id: CommandId::new(row.get::<_, String>(0)?),
                bytes: row.get(1)?,
            })
        })?
        .collect()
}

/// Takes out a command there is nothing left to do for.
pub fn remove(tx: &mut WriteTx<'_>, command_id: &CommandId) -> rusqlite::Result<()> {
    tx.prepare_cached("DELETE FROM outbox WHERE command_id = ?1")?
        .execute([command_id.as_str()])?;
    Ok(())
}

/// Settles the Thread's outbox once its process has ended: takes out everything but what
/// `keep` leaves for the next process, and returns the ids of that.
///
/// No command outlives two processes that count, so one that no process takes can't start them
/// forever.
/// Nor does an interrupt outlive the message it was meant for.
pub fn settle(
    tx: &mut WriteTx<'_>,
    thread_id: &ThreadId,
    keep: Keep,
) -> rusqlite::Result<BTreeSet<CommandId>> {
    let (goes, retried) = match keep {
        Keep::Everything => ("FALSE", "retried"),
        Keep::Unwritten => ("retried", "1"),
        Keep::Unsent => ("retried OR bytes IS NOT NULL", "1"),
        Keep::Nothing => ("TRUE", "1"),
    };
    tx.prepare_cached(&format!(
        "DELETE FROM outbox WHERE thread_id = ?1 AND (body IS NULL OR {goes})"
    ))?
    .execute([thread_id.as_str()])?;
    tx.prepare_cached(&format!(
        "UPDATE outbox SET bytes = NULL, send_order = NULL, retried = {retried}
         WHERE thread_id = ?1"
    ))?
    .execute([thread_id.as_str()])?;
    let mut kept = BTreeSet::new();
    for command in accepted(tx, thread_id)? {
        if kept.is_empty() && command.body == CommandBody::Interrupt {
            remove(tx, &command.id)?;
        } else {
            kept.insert(command.id);
        }
    }
    Ok(kept)
}
