//! Persisted metadata for hidden-ref git checkpoints (ADR 0008).
//!
//! `checkpoints` rows intentionally carry no foreign key on `threads(id)` so rows for a deleted
//! Thread outlive the `threads::delete` transaction until post-commit cleanup (or startup recovery
//! after a crash) deletes the hidden git refs—and keep outliving the deleted Thread for as long as
//! any live Fork's copied `turn_diff` items still reference them.

use std::collections::BTreeSet;

use rusqlite::{Connection, OptionalExtension, Row, params};
use stead_protocol::thread_log::{CheckpointRef, ThreadId, TurnId};

use super::WriteTx;
use super::thread_log::{from_sql, to_sql};

/// A Turn's checkpoint metadata stored in `checkpoints`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StoredCheckpoint {
    /// The Thread that originally captured this checkpoint.
    pub thread_id: ThreadId,
    /// The Turn this checkpoint belongs to.
    pub turn_id: TurnId,
    /// Canonical path of the git repository holding the hidden refs.
    pub repo: String,
    /// Hidden ref for Turn start (`refs/stead/checkpoints/<thread-id>/<turn-id>/start`).
    pub start_ref: CheckpointRef,
    /// Commit OID for Turn start.
    pub start_commit: String,
    /// Hidden ref for Turn end (`refs/stead/checkpoints/<thread-id>/<turn-id>/end`), once finished.
    pub end_ref: Option<CheckpointRef>,
    /// Commit OID for Turn end, once finished.
    pub end_commit: Option<String>,
    /// `HEAD` commit OID at Turn start, or `None` on unborn `HEAD`.
    pub start_head: Option<String>,
    /// Number of `HEAD` reflog entries at Turn start.
    pub start_reflog_count: u64,
    /// `HEAD` commit OID at Turn end, if known.
    pub end_head: Option<String>,
    /// Whether the Turn ran `git pull`.
    pub pulled: bool,
    /// Whether the Turn ran `git merge` or created a merge commit.
    pub merged: bool,
    /// Whether the hidden git refs for this row's committed commits have been written to git.
    pub refs_synced: bool,
}

/// Parameters for recording a Turn's `start` checkpoint.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NewTurnStart {
    /// The Thread that owns this Turn.
    pub thread_id: ThreadId,
    /// The Turn id.
    pub turn_id: TurnId,
    /// Canonical path of the git repository holding the hidden refs.
    pub repo: String,
    /// Hidden ref for Turn start.
    pub start_ref: CheckpointRef,
    /// Commit OID for Turn start.
    pub start_commit: String,
    /// `HEAD` commit OID at Turn start.
    pub start_head: Option<String>,
    /// Number of `HEAD` reflog entries at Turn start.
    pub start_reflog_count: u64,
}

/// Parameters for completing a Turn's `end` checkpoint.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TurnEndUpdate {
    /// Hidden ref for Turn end.
    pub end_ref: CheckpointRef,
    /// Commit OID for Turn end.
    pub end_commit: String,
    /// `HEAD` commit OID at Turn end.
    pub end_head: Option<String>,
    /// Whether the Turn ran `git pull`.
    pub pulled: bool,
    /// Whether the Turn ran `git merge` or created a merge commit.
    pub merged: bool,
}

/// Pre-prompt workspace snapshot waiting to be promoted once `TurnStarted` assigns a Turn id.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PendingStart {
    /// Canonical path of the git repository holding the commit object.
    pub repo: String,
    /// Commit OID of the workspace snapshot.
    pub commit_oid: String,
    /// `HEAD` commit OID at capture time.
    pub head_oid: Option<String>,
    /// Number of `HEAD` reflog entries at capture time.
    pub reflog_count: u64,
}

macro_rules! select {
    ($rest:literal) => {
        concat!(
            "SELECT thread_id, turn_id, repo, start_ref, start_commit, end_ref, end_commit,
                    start_head, start_reflog_count, end_head, pulled, merged, refs_synced
             FROM checkpoints ",
            $rest
        )
    };
}

/// Stores or replaces the pending pre-prompt start snapshot for `thread_id`.
pub fn set_pending_start(
    tx: &mut WriteTx<'_>,
    thread_id: &ThreadId,
    pending: &PendingStart,
) -> rusqlite::Result<()> {
    tx.prepare_cached(
        "INSERT OR REPLACE INTO pending_checkpoints
         (thread_id, repo, commit_oid, head_oid, reflog_count)
         VALUES (?1, ?2, ?3, ?4, ?5)",
    )?
    .execute(params![
        thread_id.as_str(),
        pending.repo,
        pending.commit_oid,
        pending.head_oid,
        to_sql(pending.reflog_count),
    ])?;
    Ok(())
}

/// Reads the pending pre-prompt start snapshot for `thread_id`, if any.
pub fn pending_start(
    connection: &Connection,
    thread_id: &ThreadId,
) -> rusqlite::Result<Option<PendingStart>> {
    connection
        .prepare_cached(
            "SELECT repo, commit_oid, head_oid, reflog_count
             FROM pending_checkpoints WHERE thread_id = ?1",
        )?
        .query_row([thread_id.as_str()], |row| {
            Ok(PendingStart {
                repo: row.get(0)?,
                commit_oid: row.get(1)?,
                head_oid: row.get(2)?,
                reflog_count: from_sql(row.get(3)?),
            })
        })
        .optional()
}

/// Deletes the pending pre-prompt start snapshot for `thread_id`, if any.
pub fn delete_pending(tx: &mut WriteTx<'_>, thread_id: &ThreadId) -> rusqlite::Result<()> {
    tx.prepare_cached("DELETE FROM pending_checkpoints WHERE thread_id = ?1")?
        .execute([thread_id.as_str()])?;
    Ok(())
}

/// Takes and deletes the pending pre-prompt start snapshot for `thread_id`, if any.
pub fn take_pending_start(
    tx: &mut WriteTx<'_>,
    thread_id: &ThreadId,
) -> rusqlite::Result<Option<PendingStart>> {
    let existing = pending_start(tx, thread_id)?;
    if existing.is_some() {
        delete_pending(tx, thread_id)?;
    }
    Ok(existing)
}

/// Records a Turn's `start` checkpoint metadata.
pub fn record_start(tx: &mut WriteTx<'_>, start: &NewTurnStart) -> rusqlite::Result<()> {
    tx.prepare_cached(
        "INSERT OR REPLACE INTO checkpoints
         (thread_id, turn_id, repo, start_ref, start_commit, end_ref, end_commit,
          start_head, start_reflog_count, end_head, pulled, merged, refs_synced)
         VALUES (?1, ?2, ?3, ?4, ?5, NULL, NULL, ?6, ?7, NULL, 0, 0, 0)",
    )?
    .execute(params![
        start.thread_id.as_str(),
        start.turn_id.as_str(),
        start.repo,
        start.start_ref.as_str(),
        start.start_commit,
        start.start_head,
        to_sql(start.start_reflog_count),
    ])?;
    Ok(())
}

/// Completes a Turn's checkpoint row with its `end` ref, commit OID, and pull/merge flags.
/// Returns `true` if the Turn's row existed and was updated.
pub fn record_end(
    tx: &mut WriteTx<'_>,
    thread_id: &ThreadId,
    turn_id: &TurnId,
    end: &TurnEndUpdate,
) -> rusqlite::Result<bool> {
    let updated = tx
        .prepare_cached(
            "UPDATE checkpoints
             SET end_ref = ?3, end_commit = ?4, end_head = ?5, pulled = ?6, merged = ?7,
                 refs_synced = 0
             WHERE thread_id = ?1 AND turn_id = ?2",
        )?
        .execute(params![
            thread_id.as_str(),
            turn_id.as_str(),
            end.end_ref.as_str(),
            end.end_commit,
            end.end_head,
            end.pulled,
            end.merged,
        ])?;
    Ok(updated > 0)
}

/// Marks a Turn's checkpoint refs as synced to git.
pub fn mark_refs_synced(
    tx: &mut WriteTx<'_>,
    thread_id: &ThreadId,
    turn_id: &TurnId,
) -> rusqlite::Result<()> {
    tx.prepare_cached(
        "UPDATE checkpoints SET refs_synced = 1 WHERE thread_id = ?1 AND turn_id = ?2",
    )?
    .execute([thread_id.as_str(), turn_id.as_str()])?;
    Ok(())
}

/// Every checkpoint row whose hidden git refs have not yet been confirmed written to git.
pub fn unsynced(connection: &Connection) -> rusqlite::Result<Vec<StoredCheckpoint>> {
    connection
        .prepare_cached(select!("WHERE refs_synced = 0"))?
        .query_map([], decode)?
        .collect()
}

/// Looks up one Turn's checkpoint metadata by `(thread_id, turn_id)`.
pub fn get(
    connection: &Connection,
    thread_id: &ThreadId,
    turn_id: &TurnId,
) -> rusqlite::Result<Option<StoredCheckpoint>> {
    connection
        .prepare_cached(select!("WHERE thread_id = ?1 AND turn_id = ?2"))?
        .query_row([thread_id.as_str(), turn_id.as_str()], decode)
        .optional()
}

/// Looks up a checkpoint row by its `start_ref` and `end_ref` (which also works for copied
/// `turn_diff` items inside a Fork whose own `thread_id` differs from the creator's).
pub fn by_refs(
    connection: &Connection,
    start_ref: &CheckpointRef,
    end_ref: &CheckpointRef,
) -> rusqlite::Result<Option<StoredCheckpoint>> {
    connection
        .prepare_cached(select!("WHERE start_ref = ?1 AND end_ref = ?2"))?
        .query_row([start_ref.as_str(), end_ref.as_str()], decode)
        .optional()
}

/// Looks up a checkpoint row by its `start_ref`.
pub fn by_start_ref(
    connection: &Connection,
    start_ref: &CheckpointRef,
) -> rusqlite::Result<Option<StoredCheckpoint>> {
    connection
        .prepare_cached(select!("WHERE start_ref = ?1"))?
        .query_row([start_ref.as_str()], decode)
        .optional()
}

/// Every checkpoint row captured by `thread_id`.
pub fn of_thread(
    connection: &Connection,
    thread_id: &ThreadId,
) -> rusqlite::Result<Vec<StoredCheckpoint>> {
    connection
        .prepare_cached(select!("WHERE thread_id = ?1"))?
        .query_map([thread_id.as_str()], decode)?
        .collect()
}

/// Deletes one checkpoint row after its hidden git refs have been removed.
pub fn delete_row(
    tx: &mut WriteTx<'_>,
    thread_id: &ThreadId,
    turn_id: &TurnId,
) -> rusqlite::Result<()> {
    tx.prepare_cached("DELETE FROM checkpoints WHERE thread_id = ?1 AND turn_id = ?2")?
        .execute([thread_id.as_str(), turn_id.as_str()])?;
    Ok(())
}

/// Deleted Threads that still have rows in `checkpoints` or `pending_checkpoints` awaiting git
/// ref cleanup (or retention while a live Fork still references them).
pub fn deleted_threads(connection: &Connection) -> rusqlite::Result<BTreeSet<ThreadId>> {
    connection
        .prepare_cached(
            "SELECT DISTINCT thread_id FROM (
                 SELECT thread_id FROM checkpoints
                 UNION
                 SELECT thread_id FROM pending_checkpoints
             )
             WHERE thread_id NOT IN (SELECT id FROM threads)",
        )?
        .query_map([], |row| Ok(ThreadId::new(row.get::<_, String>(0)?)))?
        .collect()
}

/// Every distinct repository path recorded in `checkpoints` or `pending_checkpoints`.
pub fn repos(connection: &Connection) -> rusqlite::Result<BTreeSet<String>> {
    connection
        .prepare_cached(
            "SELECT DISTINCT repo FROM checkpoints
             UNION
             SELECT DISTINCT repo FROM pending_checkpoints",
        )?
        .query_map([], |row| row.get::<_, String>(0))?
        .collect()
}

/// Every checkpoint ref referenced by a `turn_diff` item in any live Thread's log (optionally
/// excluding `exclude_thread`, the Thread currently being cleaned up).
pub fn live_referenced_refs(
    connection: &Connection,
    exclude_thread: Option<&ThreadId>,
) -> rusqlite::Result<BTreeSet<String>> {
    let mut stmt = connection.prepare_cached(
        "SELECT tl.entry ->> '$.body.item.start_ref', tl.entry ->> '$.body.item.end_ref'
         FROM thread_log AS tl
         JOIN threads AS t ON t.id = tl.thread_id
         WHERE tl.entry ->> '$.body.type' = 'create'
           AND tl.entry ->> '$.body.item.type' = 'turn_diff'
           AND (?1 IS NULL OR tl.thread_id <> ?1)",
    )?;
    let rows = stmt.query_map([exclude_thread.map(ThreadId::as_str)], |row| {
        Ok((
            row.get::<_, Option<String>>(0)?,
            row.get::<_, Option<String>>(1)?,
        ))
    })?;
    let mut refs = BTreeSet::new();
    for pair in rows {
        let (start_ref, end_ref) = pair?;
        if let Some(r) = start_ref {
            refs.insert(r);
        }
        if let Some(r) = end_ref {
            refs.insert(r);
        }
    }
    Ok(refs)
}

/// Updates stored repository paths when a Project moves from `from` to `to`.
pub(super) fn move_repo(tx: &mut WriteTx<'_>, from: &str, to: &str) -> rusqlite::Result<()> {
    tx.prepare_cached("UPDATE checkpoints SET repo = ?2 WHERE repo = ?1")?
        .execute([from, to])?;
    tx.prepare_cached("UPDATE pending_checkpoints SET repo = ?2 WHERE repo = ?1")?
        .execute([from, to])?;
    Ok(())
}

fn decode(row: &Row<'_>) -> rusqlite::Result<StoredCheckpoint> {
    Ok(StoredCheckpoint {
        thread_id: ThreadId::new(row.get::<_, String>(0)?),
        turn_id: TurnId::new(row.get::<_, String>(1)?),
        repo: row.get(2)?,
        start_ref: CheckpointRef::new(row.get::<_, String>(3)?),
        start_commit: row.get(4)?,
        end_ref: row.get::<_, Option<String>>(5)?.map(CheckpointRef::new),
        end_commit: row.get(6)?,
        start_head: row.get(7)?,
        start_reflog_count: from_sql(row.get(8)?),
        end_head: row.get(9)?,
        pulled: row.get(10)?,
        merged: row.get(11)?,
        refs_synced: row.get(12)?,
    })
}
