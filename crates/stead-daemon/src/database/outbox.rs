//! The command outbox: what Steady has accepted for each Thread's Harness. A command is
//! committed here, with everything else its request changes, before anything is written to
//! the Harness, so a crash loses none.
//!
//! An `interrupt` in the outbox is always one the user asked for, so the Turn it ends was
//! interrupted for the reason `user`.

use rusqlite::{Connection, params};
use stead_harness::{Command, CommandId};
use stead_protocol::thread_log::{ItemId, ThreadId};

use super::{WriteTx, json};

/// A command in the outbox.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct QueuedCommand {
    /// The command. Its id is the one the holder writes it once by, and the one the
    /// Harness's echo of a message is matched by.
    pub command: Command,
    /// For a message, the `user_message` item it became.
    pub item_id: Option<ItemId>,
}

/// Adds a command for the Thread's Harness, after every other. It fails when there is no
/// such Thread, or already a command with its id.
pub fn push(
    tx: &mut WriteTx<'_>,
    thread_id: &ThreadId,
    queued: &QueuedCommand,
) -> rusqlite::Result<()> {
    tx.prepare_cached(
        "INSERT INTO outbox (command_id, thread_id, body, item_id) VALUES (?1, ?2, ?3, ?4)",
    )?
    .execute(params![
        queued.command.id.as_str(),
        thread_id.as_str(),
        json::encode(&queued.command.body)?,
        queued.item_id.as_ref().map(ItemId::as_str),
    ])?;
    Ok(())
}

/// The commands for a Thread's Harness, in the order they were accepted in.
pub fn commands(
    connection: &Connection,
    thread_id: &ThreadId,
) -> rusqlite::Result<Vec<QueuedCommand>> {
    connection
        .prepare_cached(
            "SELECT command_id, body, item_id FROM outbox WHERE thread_id = ?1 ORDER BY position",
        )?
        .query_map([thread_id.as_str()], |row| {
            let id = CommandId::new(row.get::<_, String>(0)?);
            Ok(QueuedCommand {
                command: Command::new(id, json::get(row, 1)?),
                item_id: row.get::<_, Option<String>>(2)?.map(ItemId::new),
            })
        })?
        .collect()
}
