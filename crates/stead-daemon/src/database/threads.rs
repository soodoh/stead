//! The Threads' table: each Thread's metadata. Its log is in
//! [`thread_log`](super::thread_log).

use rusqlite::{Connection, OptionalExtension, Row, params};
use stead_protocol::thread::{Thread, ThreadState};
use stead_protocol::thread_log::ThreadId;

use super::thread_log::{from_sql, to_sql};
use super::{WriteTx, json};

/// Adds a Thread with an empty log. It fails when there is already one with its id.
pub fn create(tx: &mut WriteTx<'_>, thread: &Thread) -> rusqlite::Result<()> {
    tx.prepare_cached(
        "INSERT INTO threads (id, cwd, title, state, profile) VALUES (?1, ?2, ?3, ?4, ?5)",
    )?
    .execute(params![
        thread.id.as_str(),
        thread.cwd,
        thread.title,
        json::encode(&thread.state)?,
        thread.profile,
    ])?;
    Ok(())
}

/// Every Thread, in the order they were created in.
pub fn all(connection: &Connection) -> rusqlite::Result<Vec<Thread>> {
    connection
        .prepare_cached("SELECT id, cwd, title, state, profile FROM threads ORDER BY position")?
        .query_map([], decode)?
        .collect()
}

/// What a Thread is doing, or `None` when there is no such Thread.
pub fn state(
    connection: &Connection,
    thread_id: &ThreadId,
) -> rusqlite::Result<Option<ThreadState>> {
    connection
        .prepare_cached("SELECT state FROM threads WHERE id = ?1")?
        .query_row([thread_id.as_str()], |row| json::get(row, 0))
        .optional()
}

/// The directory a Thread's Harness runs in. It fails when there is no such Thread.
pub fn cwd(connection: &Connection, thread_id: &ThreadId) -> rusqlite::Result<String> {
    connection
        .prepare_cached("SELECT cwd FROM threads WHERE id = ?1")?
        .query_row([thread_id.as_str()], |row| row.get(0))
}

/// Records what a Thread is doing now.
pub fn set_state(
    tx: &mut WriteTx<'_>,
    thread_id: &ThreadId,
    state: ThreadState,
) -> rusqlite::Result<()> {
    tx.prepare_cached("UPDATE threads SET state = ?2 WHERE id = ?1")?
        .execute(params![thread_id.as_str(), json::encode(&state)?])?;
    Ok(())
}

/// Moves a Thread's read watermark on to `seq`. One that is there or further stays.
pub fn mark_read(tx: &mut WriteTx<'_>, thread_id: &ThreadId, seq: u64) -> rusqlite::Result<()> {
    tx.prepare_cached("UPDATE threads SET read_seq = max(read_seq, ?2) WHERE id = ?1")?
        .execute(params![thread_id.as_str(), to_sql(seq)])?;
    Ok(())
}

/// A Thread's read watermark: the seq of the last entry of its log that the user has read, or 0.
/// It is `None` when there is no such Thread.
pub fn read_watermark(
    connection: &Connection,
    thread_id: &ThreadId,
) -> rusqlite::Result<Option<u64>> {
    connection
        .prepare_cached("SELECT read_seq FROM threads WHERE id = ?1")?
        .query_row([thread_id.as_str()], |row| row.get(0).map(from_sql))
        .optional()
}

fn decode(row: &Row<'_>) -> rusqlite::Result<Thread> {
    Ok(Thread {
        id: ThreadId::new(row.get::<_, String>(0)?),
        cwd: row.get(1)?,
        title: row.get(2)?,
        state: json::get(row, 3)?,
        profile: row.get(4)?,
    })
}
