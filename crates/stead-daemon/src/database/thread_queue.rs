//! The queue of each Thread: the messages that Steady holds until a Turn ends. Clients follow it
//! as a [`ThreadQueue`] record in the Environment index, which every change here has to
//! [publish].

use rusqlite::{Connection, OptionalExtension, params};
use stead_protocol::Timestamp;
use stead_protocol::environment_index::{IndexRecord, MAX_RECORD_LEN};
use stead_protocol::thread::{QueuedMessage, THREAD_QUEUE_RECORD_KIND, ThreadQueue};
use stead_protocol::thread_log::{ItemId, ThreadId};

use super::{WriteTx, environment_index, json};

/// A Thread's queue. It is empty when there is no such Thread.
pub fn get(connection: &Connection, thread_id: &ThreadId) -> rusqlite::Result<ThreadQueue> {
    let messages = connection
        .prepare_cached(
            "SELECT item_id, text, attachments FROM thread_queue WHERE thread_id = ?1 ORDER BY position",
        )?
        .query_map([thread_id.as_str()], |row| {
            Ok(QueuedMessage {
                id: ItemId::new(row.get::<_, String>(0)?),
                text: row.get(1)?,
                attachments: json::get(row, 2)?,
            })
        })?
        .collect::<rusqlite::Result<_>>()?;
    let held = connection
        .prepare_cached("SELECT queue_held FROM threads WHERE id = ?1")?
        .query_row([thread_id.as_str()], |row| row.get(0))
        .optional()?;
    Ok(ThreadQueue {
        messages,
        held: held.unwrap_or_default(),
    })
}

/// Whether Steady holds a message for a Thread.
pub fn has_messages(connection: &Connection, thread_id: &ThreadId) -> rusqlite::Result<bool> {
    connection
        .prepare_cached("SELECT EXISTS (SELECT 1 FROM thread_queue WHERE thread_id = ?1)")?
        .query_row([thread_id.as_str()], |row| row.get(0))
}

/// Whether clients can be told of `queue`, which has to fit in one record.
pub fn fits(thread_id: &ThreadId, queue: &ThreadQueue) -> rusqlite::Result<bool> {
    Ok(json::encode(&record(thread_id, queue)?)?.len() <= MAX_RECORD_LEN)
}

/// Makes `queue` the Thread's queue. It fails when there is no such Thread.
pub fn set(
    tx: &mut WriteTx<'_>,
    thread_id: &ThreadId,
    queue: &ThreadQueue,
) -> rusqlite::Result<()> {
    tx.prepare_cached("DELETE FROM thread_queue WHERE thread_id = ?1")?
        .execute([thread_id.as_str()])?;
    let mut insert = tx.prepare_cached(
        "INSERT INTO thread_queue (thread_id, position, item_id, text, attachments)
         VALUES (?1, ?2, ?3, ?4, ?5)",
    )?;
    for (position, message) in (0_i64..).zip(&queue.messages) {
        insert.execute(params![
            thread_id.as_str(),
            position,
            message.id.as_str(),
            message.text,
            json::encode(&message.attachments)?,
        ])?;
    }
    drop(insert);
    tx.prepare_cached("UPDATE threads SET queue_held = ?2 WHERE id = ?1")?
        .execute(params![thread_id.as_str(), queue.held])?;
    if queue.held || queue.messages.is_empty() {
        tx.recheck_archive();
    }
    Ok(())
}

/// Tells clients what a Thread's queue is now.
pub fn publish(
    tx: &mut WriteTx<'_>,
    thread_id: &ThreadId,
    queue: &ThreadQueue,
    now: Timestamp,
) -> rusqlite::Result<()> {
    if queue.messages.is_empty() {
        return environment_index::delete(tx, THREAD_QUEUE_RECORD_KIND, thread_id.as_str(), now);
    }
    if environment_index::upsert(tx, &record(thread_id, queue)?, now)?.is_err() {
        tracing::error!(%thread_id, "a Thread's queue is too large for the Environment index");
    }
    Ok(())
}

fn record(thread_id: &ThreadId, queue: &ThreadQueue) -> rusqlite::Result<IndexRecord> {
    let value = serde_json::to_value(queue)
        .map_err(|error| rusqlite::Error::ToSqlConversionFailure(Box::new(error)))?;
    Ok(IndexRecord {
        kind: THREAD_QUEUE_RECORD_KIND.to_owned(),
        key: thread_id.as_str().to_owned(),
        value,
    })
}
