//! Durable usage-limit resume schedules and retry state (`usage_limit_resumes`).

use rusqlite::{Connection, OptionalExtension, Row, params};
use stead_protocol::Timestamp;
use stead_protocol::thread::UsageLimitResume;
use stead_protocol::thread_log::ThreadId;

use super::{WriteTx, get_timestamp};

const STATUS_SCHEDULED: &str = "scheduled";
const STATUS_REFUSED: &str = "refused";

/// A scheduled usage-limit resume timer read from SQLite.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ScheduledTimer {
    /// The Thread to resume.
    pub thread_id: ThreadId,
    /// When Steady will next try to resume it.
    pub resume_at: Timestamp,
    /// How many fixed-interval retries have been scheduled (0 for initial / fresh reset time,
    /// 1..=3 for the fixed 2, 5, and 15 minute retries).
    pub retry: u32,
}

/// The persisted usage-limit resume state of `thread_id`, if any.
pub fn get(
    connection: &Connection,
    thread_id: &ThreadId,
) -> rusqlite::Result<Option<UsageLimitResume>> {
    connection
        .prepare_cached(
            "SELECT status, resume_at, retry FROM usage_limit_resumes WHERE thread_id = ?1",
        )?
        .query_row([thread_id.as_str()], decode_resume)
        .optional()
}

/// Schedules (or reschedules) a durable resume timer for `thread_id`.
pub fn set_scheduled(
    tx: &mut WriteTx<'_>,
    thread_id: &ThreadId,
    resume_at: Timestamp,
    retry: u32,
) -> rusqlite::Result<()> {
    tx.prepare_cached(
        "INSERT INTO usage_limit_resumes (thread_id, status, resume_at, retry)
         VALUES (?1, ?2, ?3, ?4)
         ON CONFLICT (thread_id) DO UPDATE SET
             status = excluded.status,
             resume_at = excluded.resume_at,
             retry = excluded.retry",
    )?
    .execute(params![
        thread_id.as_str(),
        STATUS_SCHEDULED,
        resume_at.unix_millis(),
        retry,
    ])?;
    tx.usage_limits_changed();
    Ok(())
}

/// Marks `thread_id`'s scheduled resume as refused after running out of retries.
pub fn set_refused(tx: &mut WriteTx<'_>, thread_id: &ThreadId) -> rusqlite::Result<()> {
    tx.prepare_cached(
        "INSERT INTO usage_limit_resumes (thread_id, status, resume_at, retry)
         VALUES (?1, ?2, NULL, 0)
         ON CONFLICT (thread_id) DO UPDATE SET
             status = excluded.status,
             resume_at = NULL,
             retry = 0",
    )?
    .execute(params![thread_id.as_str(), STATUS_REFUSED])?;
    tx.usage_limits_changed();
    Ok(())
}

/// Removes any scheduled or refused resume state for `thread_id`. Returns whether a row existed.
pub fn clear(tx: &mut WriteTx<'_>, thread_id: &ThreadId) -> rusqlite::Result<bool> {
    let deleted = tx
        .prepare_cached("DELETE FROM usage_limit_resumes WHERE thread_id = ?1")?
        .execute([thread_id.as_str()])?;
    if deleted > 0 {
        tx.usage_limits_changed();
    }
    Ok(deleted > 0)
}

/// The earliest scheduled timer across all Threads, if any.
pub fn next_scheduled(connection: &Connection) -> rusqlite::Result<Option<ScheduledTimer>> {
    connection
        .prepare_cached(
            "SELECT thread_id, resume_at, retry
             FROM usage_limit_resumes
             WHERE status = ?1 AND resume_at IS NOT NULL
             ORDER BY resume_at ASC, thread_id ASC
             LIMIT 1",
        )?
        .query_row([STATUS_SCHEDULED], decode_timer)
        .optional()
}

/// Every scheduled timer across all Threads, earliest first.
pub fn all_scheduled(connection: &Connection) -> rusqlite::Result<Vec<ScheduledTimer>> {
    connection
        .prepare_cached(
            "SELECT thread_id, resume_at, retry
             FROM usage_limit_resumes
             WHERE status = ?1 AND resume_at IS NOT NULL
             ORDER BY resume_at ASC, thread_id ASC",
        )?
        .query_map([STATUS_SCHEDULED], decode_timer)?
        .collect()
}

/// Every scheduled timer whose `resume_at <= now`, earliest first.
pub fn due(connection: &Connection, now: Timestamp) -> rusqlite::Result<Vec<ScheduledTimer>> {
    connection
        .prepare_cached(
            "SELECT thread_id, resume_at, retry
             FROM usage_limit_resumes
             WHERE status = ?1 AND resume_at IS NOT NULL AND resume_at <= ?2
             ORDER BY resume_at ASC, thread_id ASC",
        )?
        .query_map(params![STATUS_SCHEDULED, now.unix_millis()], decode_timer)?
        .collect()
}

fn decode_resume(row: &Row<'_>) -> rusqlite::Result<UsageLimitResume> {
    let status: String = row.get(0)?;
    match status.as_str() {
        STATUS_SCHEDULED => Ok(UsageLimitResume::Scheduled {
            resume_at: get_timestamp(row, 1)?,
            retry: row.get(2)?,
        }),
        STATUS_REFUSED => Ok(UsageLimitResume::Refused),
        other => Err(rusqlite::Error::FromSqlConversionFailure(
            0,
            rusqlite::types::Type::Text,
            format!("unknown usage_limit_resumes status: {other}").into(),
        )),
    }
}

fn decode_timer(row: &Row<'_>) -> rusqlite::Result<ScheduledTimer> {
    Ok(ScheduledTimer {
        thread_id: ThreadId::new(row.get::<_, String>(0)?),
        resume_at: get_timestamp(row, 1)?,
        retry: row.get(2)?,
    })
}
