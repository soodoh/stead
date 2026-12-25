//! The Threads' table: each Thread's metadata. Its log is in
//! [`thread_log`](super::thread_log).

use rusqlite::{Connection, OptionalExtension, Row, params};
use stead_protocol::thread::{Thread, ThreadState};
use stead_protocol::thread_log::ThreadId;

use super::harness_sessions::SessionStart;
use super::thread_log::{from_sql, to_sql};
use super::{WriteTx, json};

/// Selects the columns that [`decode`] reads.
macro_rules! select {
    ($rest:literal) => {
        concat!(
            "SELECT id, cwd, title, state, profile, model, effort, access_level, plan_mode, parent
             FROM threads ",
            $rest
        )
    };
}

/// Adds a Thread with an empty log. It fails when there is already one with its id.
pub fn create(tx: &mut WriteTx<'_>, thread: &Thread) -> rusqlite::Result<()> {
    tx.prepare_cached(
        "INSERT INTO threads
         (id, cwd, title, state, profile, model, effort, access_level, plan_mode, parent)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)",
    )?
    .execute(params![
        thread.id.as_str(),
        thread.cwd,
        thread.title,
        json::encode(&thread.state)?,
        thread.profile,
        thread.model,
        thread.effort,
        json::encode(&thread.access_level)?,
        thread.plan_mode,
        json::encode_optional(thread.parent.as_deref())?,
    ])?;
    Ok(())
}

/// Every Thread, in the order they were created in.
pub fn all(connection: &Connection) -> rusqlite::Result<Vec<Thread>> {
    connection
        .prepare_cached(select!("ORDER BY position"))?
        .query_map([], decode)?
        .collect()
}

/// The Thread with this id, if there is one.
pub fn get(connection: &Connection, thread_id: &ThreadId) -> rusqlite::Result<Option<Thread>> {
    connection
        .prepare_cached(select!("WHERE id = ?1"))?
        .query_row([thread_id.as_str()], decode)
        .optional()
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

/// Records what a Thread runs on: its profile, model, effort, access level and plan mode.
pub fn set_options(tx: &mut WriteTx<'_>, thread: &Thread) -> rusqlite::Result<()> {
    tx.prepare_cached(
        "UPDATE threads
         SET profile = ?2, model = ?3, effort = ?4, access_level = ?5, plan_mode = ?6
         WHERE id = ?1",
    )?
    .execute(params![
        thread.id.as_str(),
        thread.profile,
        thread.model,
        thread.effort,
        json::encode(&thread.access_level)?,
        thread.plan_mode,
    ])?;
    Ok(())
}

/// Moves every Thread under the profile `from` to `to`, its new slug.
pub fn rename_profile(tx: &mut WriteTx<'_>, from: &str, to: &str) -> rusqlite::Result<()> {
    tx.prepare_cached("UPDATE threads SET profile = ?2 WHERE profile = ?1")?
        .execute([from, to])?;
    Ok(())
}

/// How a Thread's next Harness session starts, if it gets one once the process of its current
/// one has ended.
pub fn next_session(
    connection: &Connection,
    thread_id: &ThreadId,
) -> rusqlite::Result<Option<SessionStart>> {
    connection
        .prepare_cached("SELECT next_session FROM threads WHERE id = ?1")?
        .query_row([thread_id.as_str()], |row| json::get_optional(row, 0))
}

/// Records how a Thread's next Harness session starts, or that it goes on with its current one.
pub fn set_next_session(
    tx: &mut WriteTx<'_>,
    thread_id: &ThreadId,
    start: Option<SessionStart>,
) -> rusqlite::Result<()> {
    tx.prepare_cached("UPDATE threads SET next_session = ?2 WHERE id = ?1")?
        .execute(params![
            thread_id.as_str(),
            json::encode_optional(start.as_ref())?
        ])?;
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
        model: row.get(5)?,
        effort: row.get(6)?,
        access_level: json::get(row, 7)?,
        plan_mode: row.get(8)?,
        parent: json::get_optional(row, 9)?,
    })
}
