//! The messages from Stead that wait to go to each Thread's agent, with the ones that went out last.
//!
//! One that was sent stays until the next ones go out, since it can come back unread: a Stop takes it
//! back, or no process could be started for it. It then [waits again](put_back) under the id it had.

use rusqlite::{Connection, params};
use stead_protocol::thread_log::{ItemId, SteadReason, SteadReasonKind, ThreadId};

use super::{WriteTx, json};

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

/// Adds a message behind the others that wait. It fails when there is no such Thread.
pub fn add(
    tx: &mut WriteTx<'_>,
    thread_id: &ThreadId,
    message: &SteadMessage,
) -> rusqlite::Result<SteadMessageId> {
    tx.prepare_cached("INSERT INTO stead_messages (thread_id, reasons, text) VALUES (?1, ?2, ?3)")?
        .execute(params![
            thread_id.as_str(),
            json::encode(&message.reasons)?,
            message.text
        ])?;
    Ok(SteadMessageId(tx.last_insert_rowid()))
}

/// Whether a message waits for a Thread.
pub fn any_waiting(connection: &Connection, thread_id: &ThreadId) -> rusqlite::Result<bool> {
    connection
        .prepare_cached(
            "SELECT EXISTS (
                 SELECT 1 FROM stead_messages WHERE thread_id = ?1 AND item_id IS NULL
             )",
        )?
        .query_row([thread_id.as_str()], |row| row.get(0))
}

/// The messages that wait for a Thread, oldest first.
pub fn waiting(
    connection: &Connection,
    thread_id: &ThreadId,
) -> rusqlite::Result<Vec<SteadMessage>> {
    connection
        .prepare_cached(
            "SELECT reasons, text FROM stead_messages
             WHERE thread_id = ?1 AND item_id IS NULL ORDER BY id",
        )?
        .query_map([thread_id.as_str()], |row| {
            Ok(SteadMessage {
                reasons: json::get(row, 0)?,
                text: row.get(1)?,
            })
        })?
        .collect()
}

/// Records that everything that waited for a Thread goes out as the message `item_id`. What went out
/// before that is over by now.
pub fn sent(tx: &mut WriteTx<'_>, thread_id: &ThreadId, item_id: &ItemId) -> rusqlite::Result<()> {
    tx.prepare_cached("DELETE FROM stead_messages WHERE thread_id = ?1 AND item_id IS NOT NULL")?
        .execute([thread_id.as_str()])?;
    tx.prepare_cached("UPDATE stead_messages SET item_id = ?2 WHERE thread_id = ?1")?
        .execute([thread_id.as_str(), item_id.as_str()])?;
    Ok(())
}

/// Has the messages that went out as `item_id`, which the agent never read, wait again.
pub fn put_back(
    tx: &mut WriteTx<'_>,
    thread_id: &ThreadId,
    item_id: &ItemId,
) -> rusqlite::Result<()> {
    tx.prepare_cached(
        "UPDATE stead_messages SET item_id = NULL WHERE thread_id = ?1 AND item_id = ?2",
    )?
    .execute([thread_id.as_str(), item_id.as_str()])?;
    Ok(())
}

/// Drops the messages that went out as `item_id` (used when an archived Thread rejects a requeue).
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

/// Drops every message waiting to go out for a Thread (such as when archiving by hand).
pub fn clear_waiting(tx: &mut WriteTx<'_>, thread_id: &ThreadId) -> rusqlite::Result<()> {
    let dropped = tx
        .prepare_cached("DELETE FROM stead_messages WHERE thread_id = ?1 AND item_id IS NULL")?
        .execute([thread_id.as_str()])?;
    if dropped > 0 {
        tx.recheck_archive();
    }
    Ok(())
}
