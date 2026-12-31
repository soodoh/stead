//! The messages from Stead that wait to go to each Thread's agent, with the ones that went out last.
//!
//! One that was sent stays until the next ones go out, since it can come back unread: a Stop takes it
//! back, or no process could be started for it. It then [waits again](put_back) under the id it had.

use rusqlite::{Connection, params};
use stead_protocol::thread_log::{ItemId, SteadReason, SteadReasonKind, ThreadId};

use super::{WriteTx, json, threads};

/// Names a message from Stead, also after a restart. An id is never used again.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct SteadMessageId(pub i64);

/// A message from Stead.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SteadMessage {
    /// Why Stead sends it.
    pub reasons: Vec<SteadReason>,
    /// What it tells the agent.
    pub text: String,
}

/// Adds a Turn-starting message behind the others that wait. It fails when there is no such
/// Thread.
pub fn add(
    tx: &mut WriteTx<'_>,
    thread_id: &ThreadId,
    message: &SteadMessage,
) -> rusqlite::Result<SteadMessageId> {
    add_with_turn(tx, thread_id, message, true)
}

/// Adds a note that rides along with the next message without starting a Turn of its own.
/// It fails when there is no such Thread.
pub fn add_note(
    tx: &mut WriteTx<'_>,
    thread_id: &ThreadId,
    message: &SteadMessage,
) -> rusqlite::Result<SteadMessageId> {
    add_with_turn(tx, thread_id, message, false)
}

fn add_with_turn(
    tx: &mut WriteTx<'_>,
    thread_id: &ThreadId,
    message: &SteadMessage,
    starts_turn: bool,
) -> rusqlite::Result<SteadMessageId> {
    tx.prepare_cached(
        "INSERT INTO stead_messages (thread_id, reasons, text, starts_turn)
         VALUES (?1, ?2, ?3, ?4)",
    )?
    .execute(params![
        thread_id.as_str(),
        json::encode(&message.reasons)?,
        message.text,
        starts_turn,
    ])?;
    Ok(SteadMessageId(tx.last_insert_rowid()))
}

/// Whether a Turn-starting message waits for a Thread. Notes (`starts_turn = 0`) do not
/// count here, because they never start a Turn on their own.
pub fn any_waiting(connection: &Connection, thread_id: &ThreadId) -> rusqlite::Result<bool> {
    connection
        .prepare_cached(
            "SELECT EXISTS (
                 SELECT 1 FROM stead_messages
                 WHERE thread_id = ?1 AND item_id IS NULL AND starts_turn = 1
             )",
        )?
        .query_row([thread_id.as_str()], |row| row.get(0))
}

/// The messages that wait for a Thread, Turn-starting ones first and then notes, oldest
/// first within each group.
pub fn waiting(
    connection: &Connection,
    thread_id: &ThreadId,
) -> rusqlite::Result<Vec<SteadMessage>> {
    connection
        .prepare_cached(
            "SELECT reasons, text FROM stead_messages
             WHERE thread_id = ?1 AND item_id IS NULL
             ORDER BY starts_turn DESC, id ASC",
        )?
        .query_map([thread_id.as_str()], |row| {
            Ok(SteadMessage {
                reasons: json::get(row, 0)?,
                text: row.get(1)?,
            })
        })?
        .collect()
}

/// The notes waiting for a Thread (`starts_turn = 0`), oldest first.
pub fn waiting_notes(
    connection: &Connection,
    thread_id: &ThreadId,
) -> rusqlite::Result<Vec<SteadMessage>> {
    connection
        .prepare_cached(
            "SELECT reasons, text FROM stead_messages
             WHERE thread_id = ?1 AND item_id IS NULL AND starts_turn = 0
             ORDER BY id ASC",
        )?
        .query_map([thread_id.as_str()], |row| {
            Ok(SteadMessage {
                reasons: json::get(row, 0)?,
                text: row.get(1)?,
            })
        })?
        .collect()
}

/// Records that everything that waited for a Thread goes out as the message `item_id`. What went
/// out before that is over by now.
pub fn sent(tx: &mut WriteTx<'_>, thread_id: &ThreadId, item_id: &ItemId) -> rusqlite::Result<()> {
    tx.prepare_cached("DELETE FROM stead_messages WHERE thread_id = ?1 AND item_id IS NOT NULL")?
        .execute([thread_id.as_str()])?;
    tx.prepare_cached(
        "UPDATE stead_messages SET item_id = ?2 WHERE thread_id = ?1 AND item_id IS NULL",
    )?
    .execute([thread_id.as_str(), item_id.as_str()])?;
    Ok(())
}

/// Records that waiting notes (`starts_turn = 0`) went out attached as `item_id`, without
/// touching other in-flight sent notes.
pub fn sent_notes(
    tx: &mut WriteTx<'_>,
    thread_id: &ThreadId,
    item_id: &ItemId,
) -> rusqlite::Result<()> {
    tx.prepare_cached(
        "UPDATE stead_messages SET item_id = ?2
         WHERE thread_id = ?1 AND item_id IS NULL AND starts_turn = 0",
    )?
    .execute([thread_id.as_str(), item_id.as_str()])?;
    Ok(())
}

/// Has the messages that went out as `item_id`, which the agent never read, wait again. For an archived
/// Thread only the notes do, as for [`clear_waiting`].
pub fn put_back(
    tx: &mut WriteTx<'_>,
    thread_id: &ThreadId,
    item_id: &ItemId,
) -> rusqlite::Result<()> {
    if threads::is_archived(tx, thread_id)? {
        put_back_notes(tx, thread_id, item_id)?;
        return drop_item(tx, thread_id, item_id);
    }
    tx.prepare_cached(
        "UPDATE stead_messages SET item_id = NULL WHERE thread_id = ?1 AND item_id = ?2",
    )?
    .execute([thread_id.as_str(), item_id.as_str()])?;
    Ok(())
}

/// Has the notes among what went out as `item_id` wait again, because its process ended before the
/// agent is known to have read them. The rest of it isn't to be said twice.
pub fn put_back_notes(
    tx: &mut WriteTx<'_>,
    thread_id: &ThreadId,
    item_id: &ItemId,
) -> rusqlite::Result<()> {
    tx.prepare_cached(
        "UPDATE stead_messages SET item_id = NULL
         WHERE thread_id = ?1 AND item_id = ?2 AND starts_turn = 0",
    )?
    .execute([thread_id.as_str(), item_id.as_str()])?;
    Ok(())
}

/// Drops the messages that went out as `item_id`.
pub fn drop_item(
    tx: &mut WriteTx<'_>,
    thread_id: &ThreadId,
    item_id: &ItemId,
) -> rusqlite::Result<()> {
    tx.prepare_cached("DELETE FROM stead_messages WHERE thread_id = ?1 AND item_id = ?2")?
        .execute([thread_id.as_str(), item_id.as_str()])?;
    Ok(())
}

/// Drops the messages with a reason of this kind. One that was sent can't come back to wait any more.
pub fn forget(
    tx: &mut WriteTx<'_>,
    thread_id: &ThreadId,
    kind: &SteadReasonKind,
) -> rusqlite::Result<()> {
    let dropped = tx
        .prepare_cached(
            "DELETE FROM stead_messages WHERE thread_id = ?1 AND EXISTS (
                 SELECT 1 FROM json_each(reasons) WHERE value ->> '$.type' = json_extract(?2, '$')
             )",
        )?
        .execute([thread_id.as_str(), &json::encode(kind)?])?;
    if dropped > 0 {
        tx.recheck_archive();
    }
    Ok(())
}

/// Takes back a message that hasn't been sent, and returns whether that was in time.
pub fn withdraw(tx: &mut WriteTx<'_>, id: SteadMessageId) -> rusqlite::Result<bool> {
    let dropped = tx
        .prepare_cached("DELETE FROM stead_messages WHERE id = ?1 AND item_id IS NULL")?
        .execute([id.0])?;
    if dropped > 0 {
        tx.recheck_archive();
    }
    Ok(dropped > 0)
}

/// Drops the messages that wait to start a Turn of a Thread, which is archived. Its notes stay, for
/// the message that makes it active again.
pub fn clear_waiting(tx: &mut WriteTx<'_>, thread_id: &ThreadId) -> rusqlite::Result<()> {
    let dropped = tx
        .prepare_cached(
            "DELETE FROM stead_messages
             WHERE thread_id = ?1 AND item_id IS NULL AND starts_turn = 1",
        )?
        .execute([thread_id.as_str()])?;
    if dropped > 0 {
        tx.recheck_archive();
    }
    Ok(())
}
