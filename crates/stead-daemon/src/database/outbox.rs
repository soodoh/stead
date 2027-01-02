//! The command outbox: what each Thread's Harness is still to be sent.
//!
//! A command goes through it in three steps, each a transaction:
//!
//! 1. [`push`] adds it with everything else its request changes, before the Harness hears of
//!    it, so a crash loses none.
//! 2. [`record_input`] adds the bytes the adapter turned it into, with the adapter's state after it.
//!    Only then are they sent to the holder. What the adapter writes of its own accord starts
//!    here. An adapter that [was given](give) a command can also hold it for later, and one that
//!    has nothing to write for it ends it here.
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

use super::{WriteTx, json, threads, worktrees};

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
    /// Every one, and the process doesn't count as one they were meant for: it was sent none, or it
    /// was stopped and they came after that.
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
    tx.wake_harness(thread_id);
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
             WHERE thread_id = ?1 AND bytes IS NULL AND NOT given ORDER BY position",
        )?
        .query_map([thread_id.as_str()], |row| {
            let id = CommandId::new(row.get::<_, String>(0)?);
            Ok(Command::new(id, json::get(row, 1)?))
        })?
        .collect()
}

/// Every command accepted for the Thread whose bytes have not yet been produced for the holder,
/// including commands the adapter is currently holding for later.
pub fn unsent(connection: &Connection, thread_id: &ThreadId) -> rusqlite::Result<Vec<Command>> {
    connection
        .prepare_cached(
            "SELECT command_id, body FROM outbox
             WHERE thread_id = ?1 AND bytes IS NULL AND body IS NOT NULL ORDER BY position",
        )?
        .query_map([thread_id.as_str()], |row| {
            let id = CommandId::new(row.get::<_, String>(0)?);
            Ok(Command::new(id, json::get(row, 1)?))
        })?
        .collect()
}

/// Whether the Thread's messages want a process: there are some, the Thread isn't archived,
/// its Worktree doesn't hold them back until it is set up, and it isn't waiting on a pi
/// project-trust decision.
pub fn wants_process(connection: &Connection, thread_id: &ThreadId) -> rusqlite::Result<bool> {
    Ok(!accepted(connection, thread_id)?.is_empty()
        && !threads::is_archived(connection, thread_id)?
        && !worktrees::holds_back(connection, thread_id)?
        && threads::waiting_project_trust(connection, thread_id)?.is_none())
}

/// Replaces what a command that the Thread's adapter hasn't been given does.
pub fn set_body(tx: &mut WriteTx<'_>, command: &Command) -> rusqlite::Result<()> {
    tx.prepare_cached("UPDATE outbox SET body = ?2 WHERE command_id = ?1 AND NOT given")?
        .execute([command.id.as_str(), &json::encode(&command.body)?])?;
    Ok(())
}

/// Records that the Thread's adapter was given these commands.
pub fn give(tx: &mut WriteTx<'_>, command_ids: &[CommandId]) -> rusqlite::Result<()> {
    let mut give = tx.prepare_cached("UPDATE outbox SET given = 1 WHERE command_id = ?1")?;
    for command_id in command_ids {
        give.execute([command_id.as_str()])?;
    }
    Ok(())
}

/// Takes out the commands that the Thread's adapter was given and neither turned into bytes nor
/// is among the ones it `held`: it has nothing to write for them.
pub fn drop_ignored(
    tx: &mut WriteTx<'_>,
    thread_id: &ThreadId,
    held: &[CommandId],
) -> rusqlite::Result<()> {
    let given: Vec<String> = tx
        .prepare_cached(
            "SELECT command_id FROM outbox WHERE thread_id = ?1 AND given AND bytes IS NULL",
        )?
        .query_map([thread_id.as_str()], |row| row.get(0))?
        .collect::<rusqlite::Result<_>>()?;
    for command_id in given.into_iter().map(CommandId::new) {
        if !held.contains(&command_id) {
            remove(tx, &command_id)?;
        }
    }
    Ok(())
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

/// Whether [`take_back`] can still remove `command_id` without mutating the outbox.
pub fn can_take_back(connection: &Connection, command_id: &CommandId) -> rusqlite::Result<bool> {
    connection
        .prepare_cached(
            "SELECT EXISTS (SELECT 1 FROM outbox
             WHERE command_id = ?1 AND bytes IS NULL AND NOT given)",
        )?
        .query_row([command_id.as_str()], |row| row.get(0))
}

/// Takes out a command that the Thread's adapter hasn't been given. Returns whether there was one.
pub fn take_back(tx: &mut WriteTx<'_>, command_id: &CommandId) -> rusqlite::Result<bool> {
    let removed = tx
        .prepare_cached("DELETE FROM outbox WHERE command_id = ?1 AND bytes IS NULL AND NOT given")?
        .execute([command_id.as_str()])?;
    Ok(removed > 0)
}

/// Whether the Thread's adapter was given this command and has written nothing for it, so it
/// [holds](drop_ignored) it.
pub fn is_held(connection: &Connection, command_id: &CommandId) -> rusqlite::Result<bool> {
    connection
        .prepare_cached(
            "SELECT EXISTS (SELECT 1 FROM outbox
             WHERE command_id = ?1 AND given AND bytes IS NULL)",
        )?
        .query_row([command_id.as_str()], |row| row.get(0))
}

/// Whether every one of these commands is still in the outbox, so that nobody took it back.
pub fn has_all(connection: &Connection, command_ids: &[CommandId]) -> rusqlite::Result<bool> {
    let mut find =
        connection.prepare_cached("SELECT EXISTS (SELECT 1 FROM outbox WHERE command_id = ?1)")?;
    for command_id in command_ids {
        if !find.query_row([command_id.as_str()], |row| row.get(0))? {
            return Ok(false);
        }
    }
    Ok(true)
}

/// Takes out everything that the Thread's Harness is still to be sent.
pub fn clear(tx: &mut WriteTx<'_>, thread_id: &ThreadId) -> rusqlite::Result<()> {
    tx.prepare_cached("DELETE FROM outbox WHERE thread_id = ?1")?
        .execute([thread_id.as_str()])?;
    Ok(())
}

/// Whether the Thread's outbox contains any pending `rewind_to` command (whether unsent, held by
/// the adapter, or serialized and awaiting holder write confirmation).
pub fn has_rewind(connection: &Connection, thread_id: &ThreadId) -> rusqlite::Result<bool> {
    connection
        .prepare_cached(
            "SELECT EXISTS (SELECT 1 FROM outbox
             WHERE thread_id = ?1 AND body ->> '$.type' = 'rewind_to')",
        )?
        .query_row([thread_id.as_str()], |row| row.get(0))
}

/// Takes out any queued `rewind_to` commands for a Thread once they are superseded by another
/// Rewind or external catch-up, carried as a persisted Claude `pending_rewind`, or left behind by
/// a session transition.
pub fn remove_rewinds(tx: &mut WriteTx<'_>, thread_id: &ThreadId) -> rusqlite::Result<()> {
    tx.prepare_cached(
        "DELETE FROM outbox WHERE thread_id = ?1 AND body ->> '$.type' = 'rewind_to'",
    )?
    .execute([thread_id.as_str()])?;
    Ok(())
}

/// Settles the Thread's outbox once its process has ended: takes out everything but what
/// `keep` leaves for the next process, and returns the ids of that.
///
/// No command outlives two processes that count, so one that no process takes can't start them
/// forever.
/// Nor does an interrupt outlive the message it was meant for, or a change to how the Harness
/// runs its process: the next one is launched with what the Thread runs on. What was for a
/// request, a Subagent, Background work or a message the process had goes too, since those ended
/// with it.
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
        "UPDATE outbox SET bytes = NULL, send_order = NULL, given = 0, retried = {retried}
         WHERE thread_id = ?1"
    ))?
    .execute([thread_id.as_str()])?;
    let mut kept = BTreeSet::new();
    for command in accepted(tx, thread_id)? {
        let is_over = match command.body {
            CommandBody::Interrupt => kept.is_empty(),
            CommandBody::WithdrawSteer { .. }
            | CommandBody::SetAccessLevel { .. }
            | CommandBody::SetPlanMode { .. }
            | CommandBody::SetModel { .. }
            | CommandBody::SetEffort { .. }
            | CommandBody::SetModelOption { .. }
            | CommandBody::Rename { .. }
            | CommandBody::AnswerApproval { .. }
            | CommandBody::AnswerQuestion { .. }
            | CommandBody::DismissQuestion { .. }
            | CommandBody::StopSubagent { .. }
            | CommandBody::BackgroundSubagent { .. }
            | CommandBody::SteerSubagent { .. }
            | CommandBody::StopBackgroundWork { .. }
            | CommandBody::FreshSession => true,
            _ => false,
        };
        if is_over {
            remove(tx, &command.id)?;
        } else {
            kept.insert(command.id);
        }
    }
    Ok(kept)
}
