//! What Migration keeps about the Harness sessions it brought in, and which of the machine's
//! sessions are in a Thread already. A session itself is in
//! [`harness_sessions`](super::harness_sessions), like any other.

use std::collections::HashMap;

use rusqlite::{Connection, OptionalExtension, params};
use stead_harness::{Anchor, NativeSessionId};
use stead_protocol::thread_log::ThreadId;

use super::{WriteTx, json, outbox, thread_queue, threads};
use crate::mapper::MappingState;
use crate::profile::{ContinuationKey, IMPLICIT_CLAUDE};

/// What identifies a Harness session, wherever it is found: the Harness's id and the Harness's own
/// id for the session.
pub type SessionKey = (String, NativeSessionId);

/// Where a Harness session is in Steady.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Attached {
    /// The Thread.
    pub thread_id: ThreadId,
    /// The session's place among that Thread's.
    pub session_index: u32,
    /// The Harness and home it was last launched with or found in, if that was kept.
    pub continuation_key: Option<ContinuationKey>,
}

/// Every Harness session that is in a Thread, the ones that Steady started too.
pub fn attached(connection: &Connection) -> rusqlite::Result<HashMap<SessionKey, Attached>> {
    connection
        .prepare_cached(
            "SELECT native_id, thread_id, session_index, continuation_key
             FROM harness_sessions WHERE native_id IS NOT NULL",
        )?
        .query_map([], |row| {
            let native_id = NativeSessionId::new(row.get::<_, String>(0)?);
            let continuation_key: Option<ContinuationKey> = json::get_optional(row, 3)?;
            // The only sessions from before the keys were kept are Claude's.
            let harness = match &continuation_key {
                Some(key) => key.harness.clone(),
                None => IMPLICIT_CLAUDE.to_owned(),
            };
            let attached = Attached {
                thread_id: ThreadId::new(row.get::<_, String>(1)?),
                session_index: row.get(2)?,
                continuation_key,
            };
            Ok(((harness, native_id), attached))
        })?
        .collect()
}

/// Whether a session is in a Thread, or is one of the Subagents in a Thread.
pub fn is_known(connection: &Connection, key: &SessionKey) -> rusqlite::Result<bool> {
    connection
        .prepare_cached(
            "SELECT EXISTS (
                 SELECT 1 FROM harness_sessions
                 WHERE native_id = ?2 AND ifnull(continuation_key ->> '$.harness', ?3) = ?1
             ) OR EXISTS (
                 SELECT 1 FROM migrated_subagents WHERE harness = ?1 AND native_id = ?2
             )",
        )?
        .query_row(params![key.0, key.1.as_str(), IMPLICIT_CLAUDE], |row| {
            row.get(0)
        })
}

/// Marks a Thread as one that Migration made, in a worktree that T3 Code made for it or not.
pub fn mark_migrated(
    tx: &mut WriteTx<'_>,
    thread_id: &ThreadId,
    has_t3_worktree: bool,
) -> rusqlite::Result<()> {
    tx.prepare_cached("UPDATE threads SET is_migrated = 1, has_t3_worktree = ?2 WHERE id = ?1")?
        .execute(params![thread_id.as_str(), has_t3_worktree])?;
    Ok(())
}

/// Whether a Thread works in a worktree that T3 Code made for it.
pub fn has_t3_worktree(connection: &Connection, thread_id: &ThreadId) -> rusqlite::Result<bool> {
    let has = connection
        .prepare_cached("SELECT has_t3_worktree FROM threads WHERE id = ?1")?
        .query_row([thread_id.as_str()], |row| row.get(0))
        .optional()?;
    Ok(has.unwrap_or(false))
}

/// Whether Migration may still add to a Thread: it made the Thread, and Steady hasn't run a Turn
/// there, nor is about to. A Thread that has left the session it was brought in with, or been taken
/// back in it, goes on from there in Steady.
pub fn can_grow(connection: &Connection, thread_id: &ThreadId) -> rusqlite::Result<bool> {
    let is_untouched: Option<bool> = connection
        .prepare_cached(
            "SELECT is_migrated AND next_session IS NULL AND NOT EXISTS (
                 SELECT 1 FROM harness_sessions
                 WHERE thread_id = threads.id
                     AND (holder_id IS NOT NULL OR native_id IS NULL
                         OR pending_rewind IS NOT NULL)
             ) AND NOT EXISTS (
                 SELECT 1 FROM thread_log
                 WHERE thread_id = threads.id
                     AND entry ->> '$.body.item.type'
                         IN ('turn_started', 'rewind', 'fresh_session', 'handoff')
                     AND entry ->> '$.body.item.origin' = 'live'
             )
             FROM threads WHERE id = ?1",
        )?
        .query_row([thread_id.as_str()], |row| row.get(0))
        .optional()?;
    Ok(is_untouched == Some(true)
        && outbox::accepted(connection, thread_id)?.is_empty()
        && !thread_queue::has_messages(connection, thread_id)?)
}

/// A Subagent that was read from a Harness session of its own.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Subagent {
    /// The Thread it is in.
    pub thread_id: ThreadId,
    /// The Thread's Harness session it belongs to.
    pub session_index: u32,
    /// The last of its records that is in the Thread log.
    pub last_anchor: Option<Anchor>,
    /// The mapper's state, if only T3 Code knew it as a Subagent.
    pub mapping: Option<MappingState>,
}

/// Every Subagent that was read from a session of its own.
pub fn subagents(connection: &Connection) -> rusqlite::Result<HashMap<SessionKey, Subagent>> {
    connection
        .prepare_cached(
            "SELECT harness, native_id, thread_id, session_index, last_anchor, mapping_state
             FROM migrated_subagents",
        )?
        .query_map([], |row| {
            let key = (row.get(0)?, NativeSessionId::new(row.get::<_, String>(1)?));
            let subagent = Subagent {
                thread_id: ThreadId::new(row.get::<_, String>(2)?),
                session_index: row.get(3)?,
                last_anchor: json::get_optional(row, 4)?,
                mapping: json::get_optional(row, 5)?,
            };
            Ok((key, subagent))
        })?
        .collect()
}

/// Records how far a Subagent has been read.
pub fn set_subagent(
    tx: &mut WriteTx<'_>,
    key: &SessionKey,
    subagent: &Subagent,
) -> rusqlite::Result<()> {
    tx.prepare_cached(
        "INSERT INTO migrated_subagents
         (harness, native_id, thread_id, session_index, last_anchor, mapping_state)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6)
         ON CONFLICT DO UPDATE SET
             last_anchor = excluded.last_anchor, mapping_state = excluded.mapping_state",
    )?
    .execute(params![
        key.0,
        key.1.as_str(),
        subagent.thread_id.as_str(),
        subagent.session_index,
        json::encode_optional(subagent.last_anchor.as_ref())?,
        json::encode_optional(subagent.mapping.as_ref())?,
    ])?;
    Ok(())
}

/// Gives a Thread without a title a stand-in for one, which a better one replaces.
pub fn set_fallback_title(
    tx: &mut WriteTx<'_>,
    thread_id: &ThreadId,
    title: &str,
) -> rusqlite::Result<()> {
    tx.prepare_cached(
        "UPDATE threads SET title = ?2, title_source = ?3 WHERE id = ?1 AND title IS NULL",
    )?
    .execute(params![
        thread_id.as_str(),
        title,
        threads::TitleSource::Fallback.as_str()
    ])?;
    Ok(())
}
