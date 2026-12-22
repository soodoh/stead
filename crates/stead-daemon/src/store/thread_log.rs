//! The Thread logs' tables: each Thread's entries, numbered from 1 with no gaps and never
//! pruned.

use rusqlite::types::Type;
use rusqlite::{Connection, OptionalExtension, params};
use stead_protocol::Timestamp;
use stead_protocol::thread_log::{Entry, EntryBody, Items, ThreadId, TurnId, fold};

use super::WriteTx;

/// An entry that has no seq yet.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NewEntry {
    /// When it was recorded.
    pub timestamp: Timestamp,
    /// The Turn it belongs to, if any.
    pub turn_id: Option<TurnId>,
    /// What it does.
    pub body: EntryBody,
}

/// Adds a Thread with an empty log. It fails when there is already one with this id.
pub fn create(tx: &mut WriteTx<'_>, thread_id: &ThreadId) -> rusqlite::Result<()> {
    tx.prepare_cached("INSERT INTO threads (id) VALUES (?1)")?
        .execute([thread_id.as_str()])?;
    Ok(())
}

/// Adds `entry` at the end of a Thread's log, and returns it with the seq it got. Once `tx`
/// commits, every subscriber to the log is sent it. It fails when there is no such Thread.
pub fn append(
    tx: &mut WriteTx<'_>,
    thread_id: &ThreadId,
    entry: NewEntry,
) -> rusqlite::Result<Entry> {
    let seq = last_seq(tx, thread_id)?.ok_or(rusqlite::Error::QueryReturnedNoRows)? + 1;
    let entry = Entry {
        seq,
        timestamp: entry.timestamp,
        turn_id: entry.turn_id,
        body: entry.body,
    };
    let json = serde_json::to_string(&entry)
        .map_err(|error| rusqlite::Error::ToSqlConversionFailure(Box::new(error)))?;
    tx.prepare_cached("INSERT INTO thread_log (thread_id, seq, entry) VALUES (?1, ?2, ?3)")?
        .execute(params![thread_id.as_str(), to_sql(seq), json])?;
    tx.changed_logs.insert(thread_id.clone());
    Ok(entry)
}

/// The seq of the last entry of a Thread's log, 0 when it's empty, or `None` when there is
/// no such Thread.
pub fn last_seq(connection: &Connection, thread_id: &ThreadId) -> rusqlite::Result<Option<u64>> {
    connection
        .prepare_cached(
            "SELECT (SELECT ifnull(max(seq), 0) FROM thread_log WHERE thread_id = threads.id)
             FROM threads WHERE id = ?1",
        )?
        .query_row([thread_id.as_str()], |row| row.get(0).map(from_sql))
        .optional()
}

/// Up to `limit` entries of a Thread's log after `seq`, in order.
pub fn entries_after(
    connection: &Connection,
    thread_id: &ThreadId,
    seq: u64,
    limit: usize,
) -> rusqlite::Result<Vec<Entry>> {
    let limit = i64::try_from(limit).unwrap_or(i64::MAX);
    connection
        .prepare_cached(
            "SELECT entry FROM thread_log WHERE thread_id = ?1 AND seq > ?2 ORDER BY seq LIMIT ?3",
        )?
        .query_map(
            params![thread_id.as_str(), to_sql(seq), limit],
            decode_entry,
        )?
        .collect()
}

/// A Thread's whole log folded into items, and the seq of the last entry in them, or `None`
/// when there is no such Thread.
pub fn snapshot(
    connection: &Connection,
    thread_id: &ThreadId,
) -> rusqlite::Result<Option<(u64, Items)>> {
    let Some(last_seq) = last_seq(connection, thread_id)? else {
        return Ok(None);
    };
    let mut items = Items::new();
    let mut statement = connection
        .prepare_cached("SELECT entry FROM thread_log WHERE thread_id = ?1 ORDER BY seq")?;
    for entry in statement.query_map([thread_id.as_str()], decode_entry)? {
        items = fold(items, &entry?);
    }
    Ok(Some((last_seq, items)))
}

fn decode_entry(row: &rusqlite::Row<'_>) -> rusqlite::Result<Entry> {
    serde_json::from_str(row.get_ref(0)?.as_str()?)
        .map_err(|error| rusqlite::Error::FromSqlConversionFailure(0, Type::Text, Box::new(error)))
}

/// SQLite's integers are signed. No log reaches a seq past them.
fn to_sql(seq: u64) -> i64 {
    i64::try_from(seq).unwrap_or(i64::MAX)
}

fn from_sql(seq: i64) -> u64 {
    u64::try_from(seq).unwrap_or(0)
}
