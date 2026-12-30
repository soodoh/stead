//! The Threads' table: each Thread's metadata. Its log is in
//! [`thread_log`](super::thread_log).

use std::path::Path;

use rusqlite::{Connection, OptionalExtension, Row, params};
use stead_protocol::Timestamp;
use stead_protocol::git_status::GIT_STATUS_RECORD_KIND;
use stead_protocol::project::ProjectId;
use stead_protocol::thread::{
    THREAD_QUEUE_RECORD_KIND, THREAD_RECORD_KIND, Thread, ThreadParent, ThreadState,
    UsageLimitResume,
};
use stead_protocol::thread_log::ThreadId;

use super::harness_sessions::SessionStart;
use super::thread_log::{from_sql, to_sql};
use super::{
    WriteTx, environment_index, get_timestamp, json, links, open_items, terminals,
    usage_limit_resumes, worktrees,
};
use crate::needs_you::{self, Owner};
use crate::threads::index::created_at_from_id;
use crate::threads::lifecycle::DeletedThread;

/// A Thread together with the Steady-side metadata carried in its Environment index record or
/// consulted by Thread lifecycle checks.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ThreadMetadata {
    /// The Thread itself.
    pub thread: Thread,
    /// When the owner last acted in it, as [`touch_activity`] recorded.
    pub owner_activity_at: Option<Timestamp>,
    /// When a usage limit resets, while the Thread is `waiting_for_reset`.
    pub resets_at: Option<Timestamp>,
    /// Scheduled resume or refusal state, while the Thread is `waiting_for_reset`.
    pub usage_limit_resume: Option<UsageLimitResume>,
    /// Whether the Thread is pinned.
    pub pinned: bool,
    /// When the Thread was archived, or `None` while active.
    pub archived_at: Option<Timestamp>,
    /// Unsent composer text synced across Devices, if any.
    pub draft: Option<String>,
    /// The Thread log seq up to which the user has read.
    pub read_seq: u64,
    /// When a Pin, owner message, or unarchive last cancelled a PR-close auto-archive.
    pub pr_close_cancelled_at: Option<Timestamp>,
    /// Whether #84's end-of-step archive hook asked to archive this Thread once blockers clear.
    pub pending_step_archive: bool,
}

/// Selects the columns that [`decode`] reads.
macro_rules! select {
    ($rest:literal) => {
        concat!(
            "SELECT id, project_id, cwd, title, state, profile, model, effort, access_level,
                 plan_mode, parent, model_options
             FROM threads ",
            $rest
        )
    };
}

/// Adds a Thread with an empty log. It fails when there is already one with its id. A title it
/// has already is one that the user chose. When the Thread belongs to a Project, it is also
/// opened in that Project's Open items. One whose directory is in a Worktree is among its Threads.
pub fn create(tx: &mut WriteTx<'_>, thread: &Thread, now: Timestamp) -> rusqlite::Result<()> {
    let worktree = worktrees::containing(tx, Path::new(&thread.cwd))?;
    tx.prepare_cached(
        "INSERT INTO threads
         (id, project_id, cwd, title, state, profile, model, effort, access_level, plan_mode,
          parent, title_user_set, worktree_id, model_options)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14)",
    )?
    .execute(params![
        thread.id.as_str(),
        thread.project_id.as_ref().map(ProjectId::as_str),
        thread.cwd,
        thread.title,
        json::encode(&thread.state)?,
        thread.profile,
        thread.model,
        thread.effort,
        json::encode(&thread.access_level)?,
        thread.plan_mode,
        json::encode_optional(thread.parent.as_deref())?,
        thread.title.is_some(),
        worktree.map(|worktree| worktree.id),
        json::encode(&thread.model_options)?,
    ])?;
    if let Some(project_id) = &thread.project_id
        && let Err(error) = open_items::open_thread(tx, project_id, &thread.id, now)?
    {
        tracing::error!(
            thread_id = %thread.id,
            %project_id,
            %error,
            "cannot add new Thread to Open items"
        );
    }
    if thread.title.is_some() {
        worktrees::thread_titled(tx, &thread.id)?;
    }
    tx.git_targets_changed();
    tx.recheck_archive();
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

/// The Thread together with its Steady-side metadata, if there is one.
pub fn metadata(
    connection: &Connection,
    thread_id: &ThreadId,
) -> rusqlite::Result<Option<ThreadMetadata>> {
    let usage_limit_resume = usage_limit_resumes::get(connection, thread_id)?;
    connection
        .prepare_cached(
            "SELECT id, project_id, cwd, title, state, profile, model, effort, access_level,
                 plan_mode, parent, model_options, owner_activity_at, resets_at,
                 pinned, archived_at, draft, read_seq, pr_close_cancelled_at, pending_step_archive
             FROM threads WHERE id = ?1",
        )?
        .query_row([thread_id.as_str()], |row| {
            Ok(ThreadMetadata {
                thread: decode(row)?,
                owner_activity_at: get_optional_timestamp(row, 12)?,
                resets_at: get_optional_timestamp(row, 13)?,
                usage_limit_resume: usage_limit_resume.clone(),
                pinned: row.get(14)?,
                archived_at: get_optional_timestamp(row, 15)?,
                draft: row.get(16)?,
                read_seq: row.get(17).map(from_sql)?,
                pr_close_cancelled_at: get_optional_timestamp(row, 18)?,
                pending_step_archive: row.get(19)?,
            })
        })
        .optional()
}

/// The ids of every active, unpinned Thread, oldest first.
pub fn active_ids(connection: &Connection) -> rusqlite::Result<Vec<ThreadId>> {
    connection
        .prepare_cached(
            "SELECT id FROM threads WHERE archived_at IS NULL AND pinned = 0 ORDER BY position",
        )?
        .query_map([], |row| Ok(ThreadId::new(row.get::<_, String>(0)?)))?
        .collect()
}

/// The ids of every Thread, oldest first.
pub fn all_ids(connection: &Connection) -> rusqlite::Result<Vec<ThreadId>> {
    connection
        .prepare_cached("SELECT id FROM threads ORDER BY position")?
        .query_map([], |row| Ok(ThreadId::new(row.get::<_, String>(0)?)))?
        .collect()
}

/// The ids of every Thread under `profile`, oldest first.
pub fn ids_by_profile(connection: &Connection, profile: &str) -> rusqlite::Result<Vec<ThreadId>> {
    connection
        .prepare_cached("SELECT id FROM threads WHERE profile = ?1 ORDER BY position")?
        .query_map([profile], |row| Ok(ThreadId::new(row.get::<_, String>(0)?)))?
        .collect()
}

/// Sets a Thread's title from a Harness `title_changed` event, unless the user already set it.
/// Returns whether the title changed.
pub fn set_title_from_harness(
    tx: &mut WriteTx<'_>,
    thread_id: &ThreadId,
    title: &str,
) -> rusqlite::Result<bool> {
    let updated = tx
        .prepare_cached(
            "UPDATE threads SET title = ?2
             WHERE id = ?1 AND title_user_set = 0 AND (title IS NULL OR title <> ?2)",
        )?
        .execute([thread_id.as_str(), title])?;
    if updated > 0 {
        worktrees::thread_titled(tx, thread_id)?;
    }
    Ok(updated > 0)
}

/// Sets or clears a Thread's title on behalf of the user, marking `title_user_set = 1` so Harness
/// `title_changed` events leave it alone. Triggers Worktree branch naming when a title is set.
pub fn set_title_by_user(
    tx: &mut WriteTx<'_>,
    thread_id: &ThreadId,
    title: Option<&str>,
) -> rusqlite::Result<bool> {
    let updated = tx
        .prepare_cached("UPDATE threads SET title = ?2, title_user_set = 1 WHERE id = ?1")?
        .execute(params![thread_id.as_str(), title])?;
    if updated > 0 && title.is_some() {
        worktrees::thread_titled(tx, thread_id)?;
    }
    Ok(updated > 0)
}

/// Sets whether a Thread is pinned.
pub fn set_pinned(
    tx: &mut WriteTx<'_>,
    thread_id: &ThreadId,
    pinned: bool,
) -> rusqlite::Result<()> {
    tx.prepare_cached("UPDATE threads SET pinned = ?2 WHERE id = ?1")?
        .execute(params![thread_id.as_str(), pinned])?;
    if !pinned {
        tx.recheck_archive();
    }
    Ok(())
}

/// Stores or clears a Thread's unsent composer Draft text.
pub fn set_draft(
    tx: &mut WriteTx<'_>,
    thread_id: &ThreadId,
    draft: Option<&str>,
) -> rusqlite::Result<()> {
    tx.prepare_cached("UPDATE threads SET draft = ?2 WHERE id = ?1")?
        .execute(params![thread_id.as_str(), draft])?;
    Ok(())
}

/// Records or clears the durable flag for #84's end-of-step archive hook.
pub fn set_pending_step_archive(
    tx: &mut WriteTx<'_>,
    thread_id: &ThreadId,
    pending: bool,
) -> rusqlite::Result<()> {
    tx.prepare_cached("UPDATE threads SET pending_step_archive = ?2 WHERE id = ?1")?
        .execute(params![thread_id.as_str(), pending])?;
    if pending {
        tx.recheck_archive();
    }
    Ok(())
}

/// Records or clears when a usage limit resets for a Thread.
pub fn set_resets_at(
    tx: &mut WriteTx<'_>,
    thread_id: &ThreadId,
    resets_at: Option<Timestamp>,
) -> rusqlite::Result<()> {
    tx.prepare_cached("UPDATE threads SET resets_at = ?2 WHERE id = ?1")?
        .execute(params![
            thread_id.as_str(),
            resets_at.map(Timestamp::unix_millis)
        ])?;
    Ok(())
}

/// Records that the owner acted in a Thread, or that a Turn that they started ended. A Turn that
/// the Harness starts by itself never counts.
pub fn touch_activity(
    tx: &mut WriteTx<'_>,
    thread_id: &ThreadId,
    now: Timestamp,
) -> rusqlite::Result<()> {
    tx.prepare_cached(
        "UPDATE threads SET owner_activity_at = max(ifnull(owner_activity_at, ?2), ?2)
         WHERE id = ?1",
    )?
    .execute(params![thread_id.as_str(), now.unix_millis()])?;
    Ok(())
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

/// Records what a Thread is doing now. While its Worktree's setup has failed, that is
/// [`SetupFailed`](ThreadState::SetupFailed), unless something else waits on the user.
pub fn set_state(
    tx: &mut WriteTx<'_>,
    thread_id: &ThreadId,
    state: ThreadState,
) -> rusqlite::Result<()> {
    let has_failed =
        |worktree: worktrees::StoredWorktree| worktree.stage == worktrees::Stage::SetupFailed;
    let state = if state != ThreadState::WaitingOnUser
        && worktrees::of_thread(tx, thread_id)?.is_some_and(has_failed)
    {
        ThreadState::SetupFailed
    } else {
        state
    };
    tx.prepare_cached("UPDATE threads SET state = ?2 WHERE id = ?1")?
        .execute(params![thread_id.as_str(), json::encode(&state)?])?;
    if !matches!(state, ThreadState::Working | ThreadState::WaitingOnUser) {
        tx.recheck_archive();
    }
    Ok(())
}

/// Records what a Thread runs on: its profile, model, effort, model options, access level and
/// plan mode.
pub fn set_options(tx: &mut WriteTx<'_>, thread: &Thread) -> rusqlite::Result<()> {
    tx.prepare_cached(
        "UPDATE threads
         SET profile = ?2, model = ?3, effort = ?4, access_level = ?5, plan_mode = ?6,
             model_options = ?7
         WHERE id = ?1",
    )?
    .execute(params![
        thread.id.as_str(),
        thread.profile,
        thread.model,
        thread.effort,
        json::encode(&thread.access_level)?,
        thread.plan_mode,
        json::encode(&thread.model_options)?,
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

/// Archives a Thread, or makes it active again. Either way, it no longer waits to be archived for
/// its [pull requests](pull_request_closed) or an end-of-step hook.
pub fn set_archived_at(
    tx: &mut WriteTx<'_>,
    thread_id: &ThreadId,
    archived_at: Option<Timestamp>,
) -> rusqlite::Result<()> {
    tx.prepare_cached(
        "UPDATE threads
         SET archived_at = ?2, pull_requests_closed_at = NULL, pending_step_archive = 0
         WHERE id = ?1",
    )?
    .execute(params![
        thread_id.as_str(),
        archived_at.map(Timestamp::unix_millis)
    ])?;
    tx.recheck_archive();
    Ok(())
}

/// Whether a Thread is archived.
pub fn is_archived(connection: &Connection, thread_id: &ThreadId) -> rusqlite::Result<bool> {
    connection
        .prepare_cached("SELECT archived_at IS NOT NULL FROM threads WHERE id = ?1")?
        .query_row([thread_id.as_str()], |row| row.get(0))
}

/// How often in a row Steady has had a Thread's agent go on after an interruption, with no Turn
/// completed since.
pub fn recoveries(connection: &Connection, thread_id: &ThreadId) -> rusqlite::Result<u32> {
    connection
        .prepare_cached("SELECT recoveries FROM threads WHERE id = ?1")?
        .query_row([thread_id.as_str()], |row| row.get(0))
}

/// Records what [`recoveries`] returns from now on.
pub fn set_recoveries(
    tx: &mut WriteTx<'_>,
    thread_id: &ThreadId,
    recoveries: u32,
) -> rusqlite::Result<()> {
    tx.prepare_cached("UPDATE threads SET recoveries = ?2 WHERE id = ?1")?
        .execute(params![thread_id.as_str(), recoveries])?;
    Ok(())
}

/// Records that a pull request which a Thread owns merged or closed at `closed_at`, where
/// `archive.on_pr_close` is on. The Thread is to be archived for it once it owns no open one, which
/// [`links::pull_requests_closed_at`] says. This survives a restart, so that the archive can wait.
/// An archived or pinned Thread, or one whose owner already cancelled up to `closed_at`, has
/// nothing to wait for.
pub fn pull_request_closed(
    tx: &mut WriteTx<'_>,
    thread_id: &ThreadId,
    closed_at: Timestamp,
) -> rusqlite::Result<()> {
    let updated = tx
        .prepare_cached(
            "UPDATE threads SET pull_requests_closed_at = max(ifnull(pull_requests_closed_at, ?2), ?2)
             WHERE id = ?1
               AND archived_at IS NULL
               AND pinned = 0
               AND (pr_close_cancelled_at IS NULL OR ?2 > pr_close_cancelled_at)",
        )?
        .execute(params![thread_id.as_str(), closed_at.unix_millis()])?;
    if updated > 0 {
        tx.recheck_archive();
    }
    Ok(())
}

/// Has a Thread not be archived for the pull requests that have closed so far.
pub fn forget_closed_pull_requests(
    tx: &mut WriteTx<'_>,
    thread_id: &ThreadId,
) -> rusqlite::Result<()> {
    tx.prepare_cached("UPDATE threads SET pull_requests_closed_at = NULL WHERE id = ?1")?
        .execute([thread_id.as_str()])?;
    Ok(())
}

/// Cancels any pending PR-close or end-of-step auto-archive and records `now` so a close from
/// before this point discovered later by the forge monitor cannot archive the Thread either.
pub fn cancel_pending_auto_archive(
    tx: &mut WriteTx<'_>,
    thread_id: &ThreadId,
    now: Timestamp,
) -> rusqlite::Result<()> {
    tx.prepare_cached(
        "UPDATE threads
         SET pull_requests_closed_at = NULL,
             pr_close_cancelled_at = max(ifnull(pr_close_cancelled_at, ?2), ?2),
             pending_step_archive = 0
         WHERE id = ?1",
    )?
    .execute(params![thread_id.as_str(), now.unix_millis()])?;
    Ok(())
}

/// When a pull request that a Thread owns last merged or closed, as [`pull_request_closed`] has it.
pub(super) fn last_pull_request_closed_at(
    connection: &Connection,
    thread_id: &ThreadId,
) -> rusqlite::Result<Option<Timestamp>> {
    connection
        .prepare_cached("SELECT pull_requests_closed_at FROM threads WHERE id = ?1")?
        .query_row([thread_id.as_str()], |row| get_optional_timestamp(row, 0))
        .optional()
        .map(Option::flatten)
}

/// Records the branch that a Thread is on. While it stays there, the time that Steady first saw it
/// there stays too. For the branch that its Worktree was made with, that is when the Thread was
/// created.
pub fn set_branch(
    tx: &mut WriteTx<'_>,
    thread_id: &ThreadId,
    branch: &str,
    now: Timestamp,
) -> rusqlite::Result<()> {
    let before: Option<Option<String>> = tx
        .prepare_cached("SELECT branch FROM threads WHERE id = ?1")?
        .query_row([thread_id.as_str()], |row| row.get(0))
        .optional()?;
    let since = match before {
        Some(Some(before)) if before == branch => return Ok(()),
        Some(None)
            if worktrees::of_thread(tx, thread_id)?
                .is_some_and(|worktree| worktree.branch == branch) =>
        {
            created_at_from_id(thread_id.as_str()).unwrap_or(now)
        }
        _ => now,
    };
    tx.prepare_cached("UPDATE threads SET branch = ?2, branch_since = ?3 WHERE id = ?1")?
        .execute(params![thread_id.as_str(), branch, since.unix_millis()])?;
    Ok(())
}

/// Since when a Thread has been on the branch that it is on, as [`set_branch`] has it.
pub fn branch_since(
    connection: &Connection,
    thread_id: &ThreadId,
) -> rusqlite::Result<Option<Timestamp>> {
    connection
        .prepare_cached("SELECT branch_since FROM threads WHERE id = ?1")?
        .query_row([thread_id.as_str()], |row| get_optional_timestamp(row, 0))
        .optional()
        .map(Option::flatten)
}

/// How many Threads currently belong to `project_id`.
pub fn count_by_project(connection: &Connection, project_id: &ProjectId) -> rusqlite::Result<u64> {
    connection
        .prepare_cached("SELECT count(*) FROM threads WHERE project_id = ?1")?
        .query_row([project_id.as_str()], |row| row.get(0).map(from_sql))
}

/// The ids of every Thread belonging to `project_id`.
pub fn ids_by_project(
    connection: &Connection,
    project_id: &ProjectId,
) -> rusqlite::Result<Vec<ThreadId>> {
    connection
        .prepare_cached("SELECT id FROM threads WHERE project_id = ?1 ORDER BY position")?
        .query_map([project_id.as_str()], |row| {
            Ok(ThreadId::new(row.get::<_, String>(0)?))
        })?
        .collect()
}

/// The ids and working directories of every Thread not yet linked to a Project.
pub fn unlinked(connection: &Connection) -> rusqlite::Result<Vec<(ThreadId, String)>> {
    connection
        .prepare_cached("SELECT id, cwd FROM threads WHERE project_id IS NULL ORDER BY position")?
        .query_map([], |row| {
            Ok((ThreadId::new(row.get::<_, String>(0)?), row.get(1)?))
        })?
        .collect()
}

/// Links a Thread that is in no Project to the one whose repository is at `path`, if there is one,
/// and adds it to that Project's Open items. Returns whether the Thread was linked.
pub fn link_to_project_at(
    tx: &mut WriteTx<'_>,
    thread_id: &ThreadId,
    path: &str,
    now: Timestamp,
) -> rusqlite::Result<bool> {
    let project_id: Option<String> = tx
        .prepare_cached("SELECT id FROM projects WHERE path = ?1")?
        .query_row([path], |row| row.get(0))
        .optional()?;
    let Some(project_id) = project_id.map(ProjectId::new) else {
        return Ok(false);
    };
    let updated = tx
        .prepare_cached("UPDATE threads SET project_id = ?2 WHERE id = ?1 AND project_id IS NULL")?
        .execute([thread_id.as_str(), project_id.as_str()])?;
    if updated > 0 {
        tx.recheck_archive();
        if let Err(error) = open_items::open_thread(tx, &project_id, thread_id, now)? {
            tracing::error!(
                %thread_id,
                %project_id,
                %error,
                "cannot add linked Thread to Open items"
            );
        }
    }
    Ok(updated > 0)
}

/// Unlinks every Thread from `project_id` while keeping the Threads themselves intact, returning
/// the ids of the Threads whose `project_id` was cleared.
pub fn unlink_project(
    tx: &mut WriteTx<'_>,
    project_id: &ProjectId,
) -> rusqlite::Result<Vec<ThreadId>> {
    let affected = ids_by_project(tx, project_id)?;
    if !affected.is_empty() {
        tx.prepare_cached("UPDATE threads SET project_id = NULL WHERE project_id = ?1")?
            .execute([project_id.as_str()])?;
        tx.recheck_archive();
    }
    Ok(affected)
}

/// Every Delegated thread that a Thread launched, and those that these launched in turn, at any
/// depth.
pub fn delegated_below(
    connection: &Connection,
    thread_id: &ThreadId,
) -> rusqlite::Result<Vec<ThreadId>> {
    let mut below = Vec::new();
    let mut next = Some(thread_id.clone());
    let mut children =
        connection.prepare_cached("SELECT id FROM threads WHERE parent = ?1 ORDER BY position")?;
    let mut visited = 0;
    while let Some(thread_id) = next {
        let parent = json::encode(&ThreadParent::Delegated { thread_id })?;
        for id in children.query_map([parent], |row| row.get::<_, String>(0))? {
            below.push(ThreadId::new(id?));
        }
        next = below.get(visited).cloned();
        visited += 1;
    }
    Ok(below)
}

/// How many Delegated thread hops `thread_id` is below a non-delegated Thread.
///
/// A Thread started by the user (including a Fork) or a Workflow has depth `0`. A direct
/// Delegated child of such a Thread has depth `1`, and so on.
pub fn delegation_depth(connection: &Connection, thread_id: &ThreadId) -> rusqlite::Result<u32> {
    let mut depth = 0u32;
    let mut current = thread_id.clone();
    let mut visited = std::collections::HashSet::new();
    let mut stmt = connection.prepare_cached("SELECT parent FROM threads WHERE id = ?1")?;
    while visited.insert(current.clone()) {
        let parent: Option<Option<ThreadParent>> = stmt
            .query_row([current.as_str()], |row| json::get_optional(row, 0))
            .optional()?;
        match parent.flatten() {
            Some(ThreadParent::Delegated {
                thread_id: parent_id,
            }) => {
                depth = depth.saturating_add(1);
                current = parent_id;
            }
            _ => break,
        }
    }
    Ok(depth)
}

/// Every live (non-archived) Thread other than `exclude`, with its `cwd` and optional Worktree id.
pub fn live_other_workspaces(
    connection: &Connection,
    exclude: &ThreadId,
) -> rusqlite::Result<Vec<(ThreadId, String, Option<i64>)>> {
    connection
        .prepare_cached(
            "SELECT id, cwd, worktree_id FROM threads
             WHERE id <> ?1 AND archived_at IS NULL
             ORDER BY position",
        )?
        .query_map([exclude.as_str()], |row| {
            Ok((
                ThreadId::new(row.get::<_, String>(0)?),
                row.get(1)?,
                row.get(2)?,
            ))
        })?
        .collect()
}

/// The `worktree_id` of `thread_id`, if it belongs to a Steady Worktree.
pub fn worktree_id(connection: &Connection, thread_id: &ThreadId) -> rusqlite::Result<Option<i64>> {
    connection
        .prepare_cached("SELECT worktree_id FROM threads WHERE id = ?1")?
        .query_row([thread_id.as_str()], |row| row.get(0))
        .optional()
        .map(Option::flatten)
}

/// Permanently deletes a Thread together with its log, queue, open requests, Needs you items,
/// outbox, Harness sessions, links and any `thread` record in the Environment index. Its holders
/// stay in the registry until the Harness supervisor, which this tells, has ended them. Returns
/// whether a Thread was deleted.
pub fn delete(
    tx: &mut WriteTx<'_>,
    thread_id: &ThreadId,
    now: Timestamp,
) -> rusqlite::Result<bool> {
    delete_with_options(tx, thread_id, false, now)
}

/// Like [`delete`], passing `remove_worktree` through to the post-commit cleanup hook event.
pub fn delete_with_options(
    tx: &mut WriteTx<'_>,
    thread_id: &ThreadId,
    remove_worktree: bool,
    now: Timestamp,
) -> rusqlite::Result<bool> {
    let worktree_id = worktree_id(tx, thread_id)?;
    let affected_project = open_items::remove_thread_rows(tx, thread_id)?;
    terminals::delete_by_thread(tx, thread_id, now)?;
    terminals::delete_ephemeral_by_thread(tx, thread_id, now)?;
    links::delete_by_thread(tx, thread_id, now)?;
    if let Some(project_id) = affected_project {
        open_items::publish(tx, &project_id, now)?;
    }
    usage_limit_resumes::clear(tx, thread_id)?;
    for table in [
        "open_requests",
        "outbox",
        "thread_queue",
        "stead_messages",
        "harness_sessions",
        "thread_log",
    ] {
        tx.prepare_cached(&format!("DELETE FROM {table} WHERE thread_id = ?1"))?
            .execute([thread_id.as_str()])?;
    }
    let deleted = tx
        .prepare_cached("DELETE FROM threads WHERE id = ?1")?
        .execute([thread_id.as_str()])?;
    if deleted > 0 {
        if remove_worktree
            && let Some(wt_id) = worktree_id
            && worktrees::threads_in(tx, wt_id)?.is_empty()
            && worktrees::get(tx, wt_id)?.is_some_and(|wt| {
                !matches!(
                    wt.stage,
                    worktrees::Stage::Making | worktrees::Stage::BringingBack
                )
            })
        {
            worktrees::mark_removing(tx, wt_id)?;
        }
        environment_index::delete(tx, THREAD_RECORD_KIND, thread_id.as_str(), now)?;
        environment_index::delete(tx, GIT_STATUS_RECORD_KIND, thread_id.as_str(), now)?;
        environment_index::delete(tx, THREAD_QUEUE_RECORD_KIND, thread_id.as_str(), now)?;
        needs_you::resolve_all_of(tx, &Owner::Thread(thread_id.clone()), now)?;
        tx.git_targets_changed();
        tx.recheck_archive();
        tx.thread_deleted(thread_id);
        tx.thread_deleted_event(DeletedThread {
            thread_id: thread_id.clone(),
            worktree_id,
            remove_worktree,
        });
        // A request that waits to take one of its messages back looks again.
        tx.withdrawal_settled();
    }
    Ok(deleted > 0)
}

pub(super) fn get_optional_timestamp(
    row: &Row<'_>,
    column: usize,
) -> rusqlite::Result<Option<Timestamp>> {
    if row.get_ref(column)?.data_type() == rusqlite::types::Type::Null {
        return Ok(None);
    }
    get_timestamp(row, column).map(Some)
}

fn decode(row: &Row<'_>) -> rusqlite::Result<Thread> {
    Ok(Thread {
        id: ThreadId::new(row.get::<_, String>(0)?),
        project_id: row.get::<_, Option<String>>(1)?.map(ProjectId::new),
        cwd: row.get(2)?,
        title: row.get(3)?,
        state: json::get(row, 4)?,
        profile: row.get(5)?,
        model: row.get(6)?,
        effort: row.get(7)?,
        access_level: json::get(row, 8)?,
        plan_mode: row.get(9)?,
        parent: json::get_optional(row, 10)?,
        model_options: json::get(row, 11)?,
    })
}
