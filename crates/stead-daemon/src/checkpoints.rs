//! Checkpoints in hidden git refs (ADR 0008), safe file-inclusive Rewind with `pre-rewind`
//! rollback, checkpoint-ref cleanup respecting live Forks, and unified diff requests.

pub mod git;

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use rusqlite::Connection;
use stead_protocol::request::{
    DiffRange, DiffTurnLabel, DiffTurnLabelKind, ErrorCode, Outcome, ResponseBody,
};
use stead_protocol::thread_log::{CheckpointRef, Item, ItemKind, ThreadId, TurnId};

use crate::database::checkpoints::{self as db_checkpoints, StoredCheckpoint};
use crate::database::{Database, thread_log as db_thread_log, threads as db_threads};
use crate::threads::refuse;
use crate::upgrade::Upgrader;

use git::{RefOp, WorkTree};

/// Serializes file-inclusive Rewind disk operations within one Steady process so two concurrent
/// file Rewinds cannot interleave working-tree mutations or `pre-rewind` rollbacks.
static FILE_REWIND_LOCK: Mutex<()> = Mutex::new(());

/// Acquires the process-wide file-Rewind lock, recovering cleanly from poison.
pub(crate) fn lock_file_rewind() -> std::sync::MutexGuard<'static, ()> {
    FILE_REWIND_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// Summary returned by [`cleanup_thread_refs`].
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct CleanupReport {
    /// Hidden checkpoint refs deleted from git.
    pub deleted_refs: BTreeSet<String>,
    /// Hidden checkpoint refs kept because a live Fork's copied `turn_diff` items still reference
    /// them.
    pub retained_refs: BTreeSet<String>,
}

/// Converts `(pulled, merged)` flags into a protocol [`DiffTurnLabelKind`], or `None` when
/// neither occurred.
pub fn label_kind(pulled: bool, merged: bool) -> Option<DiffTurnLabelKind> {
    match (pulled, merged) {
        (true, true) => Some(DiffTurnLabelKind::PulledAndMerged),
        (true, false) => Some(DiffTurnLabelKind::Pulled),
        (false, true) => Some(DiffTurnLabelKind::Merged),
        (false, false) => None,
    }
}

/// Deletes hidden checkpoint refs owned by `thread_id` (and any previously deleted ancestor
/// Threads whose refs are no longer referenced) except those still referenced by any live Fork's
/// copied `turn_diff` items.
///
/// Safe to call after `database::threads::delete` commits (for example on `project_delete` or
/// startup recovery) or directly from cleanup callers and Seam 4 tests.
pub fn cleanup_thread_refs(
    database: &Database,
    thread_id: &ThreadId,
    upgrader: Option<&Upgrader>,
) -> Result<CleanupReport, String> {
    let (live_refs, rows_by_owner_repo, all_repos) = database
        .read(|connection| {
            let live_refs = db_checkpoints::live_referenced_refs(connection, Some(thread_id))?;
            let mut owners = db_checkpoints::deleted_threads(connection)?;
            owners.insert(thread_id.clone());

            let mut grouped: BTreeMap<(ThreadId, String), Vec<StoredCheckpoint>> = BTreeMap::new();
            let mut all_repos: BTreeSet<String> = BTreeSet::new();
            for owner in &owners {
                for row in db_checkpoints::of_thread(connection, owner)? {
                    all_repos.insert(row.repo.clone());
                    grouped
                        .entry((owner.clone(), row.repo.clone()))
                        .or_default()
                        .push(row);
                }
            }
            // Also include repos referenced by live Threads' checkpoints so a deleted Fork that
            // only wrote a `pre-rewind` ref (and never owned any Turn checkpoints) still cleans it.
            let mut stmt = connection.prepare_cached("SELECT DISTINCT repo FROM checkpoints")?;
            for repo in stmt.query_map([], |row| row.get::<_, String>(0))? {
                all_repos.insert(repo?);
            }
            Ok((live_refs, grouped, all_repos))
        })
        .map_err(|error| format!("cannot read checkpoints for cleanup: {error}"))?;

    let mut report = CleanupReport::default();
    let mut rows_to_delete: Vec<(ThreadId, TurnId)> = Vec::new();
    let mut visited_prefixes: BTreeSet<(ThreadId, String)> = BTreeSet::new();

    for ((owner_id, repo), rows) in rows_by_owner_repo {
        visited_prefixes.insert((owner_id.clone(), repo.clone()));
        let repo_path = Path::new(&repo);
        let mut candidate_refs: BTreeSet<String> = BTreeSet::new();
        for row in &rows {
            candidate_refs.insert(row.start_ref.as_str().to_owned());
            if let Some(end) = &row.end_ref {
                candidate_refs.insert(end.as_str().to_owned());
            }
        }
        let repo_exists = repo_path.is_dir();
        if repo_exists {
            let prefix = git::thread_ref_prefix(&owner_id);
            match git::list_refs(repo_path, &prefix, upgrader) {
                Ok(existing) => candidate_refs.extend(existing),
                Err(error) => {
                    tracing::warn!(%owner_id, %repo, %error, "cannot list checkpoint refs for cleanup");
                    continue;
                }
            }
        }

        let mut delete_ops = Vec::new();
        let mut to_delete_names = Vec::new();
        for ref_name in candidate_refs {
            if live_refs.contains(&ref_name) {
                report.retained_refs.insert(ref_name);
            } else {
                to_delete_names.push(ref_name.clone());
                delete_ops.push(RefOp::Delete { ref_name });
            }
        }

        if repo_exists && !delete_ops.is_empty() {
            if let Err(error) = git::apply_ref_ops(repo_path, &delete_ops, upgrader) {
                tracing::warn!(%owner_id, %repo, %error, "cannot delete checkpoint refs");
                continue;
            }
            for name in to_delete_names {
                report.deleted_refs.insert(name);
            }
        }

        for row in rows {
            let start_kept = live_refs.contains(row.start_ref.as_str());
            let end_kept = row
                .end_ref
                .as_ref()
                .is_some_and(|end| live_refs.contains(end.as_str()));
            if !start_kept && !end_kept {
                rows_to_delete.push((row.thread_id, row.turn_id));
            }
        }
    }

    // Sweep any leftover `refs/stead/checkpoints/<thread_id>/*` (such as a Fork's `pre-rewind` or
    // `pending-start` ref) in known repositories where `thread_id` had no rows of its own.
    let prefix = git::thread_ref_prefix(thread_id);
    for repo in all_repos {
        if visited_prefixes.contains(&(thread_id.clone(), repo.clone())) {
            continue;
        }
        let repo_path = Path::new(&repo);
        if !repo_path.is_dir() {
            continue;
        }
        let Ok(existing) = git::list_refs(repo_path, &prefix, upgrader) else {
            continue;
        };
        let mut delete_ops = Vec::new();
        let mut names = Vec::new();
        for ref_name in existing {
            if live_refs.contains(&ref_name) {
                report.retained_refs.insert(ref_name);
            } else {
                names.push(ref_name.clone());
                delete_ops.push(RefOp::Delete { ref_name });
            }
        }
        if !delete_ops.is_empty() && git::apply_ref_ops(repo_path, &delete_ops, upgrader).is_ok() {
            report.deleted_refs.extend(names);
        }
    }

    if !rows_to_delete.is_empty() {
        database
            .write(move |tx| {
                for (owner_id, turn_id) in &rows_to_delete {
                    db_checkpoints::delete_row(tx, owner_id, turn_id)?;
                }
                Ok(())
            })
            .map_err(|error| format!("cannot remove cleaned checkpoint rows: {error}"))?;
    }

    Ok(report)
}

/// Ensures any checkpoint rows committed before a crash have their hidden git refs written.
pub fn sync_unsynced_refs(database: &Database, upgrader: Option<&Upgrader>) -> Result<(), String> {
    let unsynced = database
        .read(db_checkpoints::unsynced)
        .map_err(|error| format!("cannot read unsynced checkpoints: {error}"))?;
    if unsynced.is_empty() {
        return Ok(());
    }
    let mut synced = Vec::new();
    for row in unsynced {
        let repo_path = Path::new(&row.repo);
        if !repo_path.is_dir() {
            synced.push((row.thread_id, row.turn_id));
            continue;
        }
        let mut ops = vec![RefOp::Update {
            ref_name: row.start_ref.as_str().to_owned(),
            oid: row.start_commit.clone(),
        }];
        if let (Some(end_ref), Some(end_commit)) = (&row.end_ref, &row.end_commit) {
            ops.push(RefOp::Update {
                ref_name: end_ref.as_str().to_owned(),
                oid: end_commit.clone(),
            });
        }
        match git::apply_ref_ops(repo_path, &ops, upgrader) {
            Ok(()) => synced.push((row.thread_id, row.turn_id)),
            Err(error) => {
                tracing::warn!(
                    thread_id = %row.thread_id,
                    turn_id = %row.turn_id,
                    %error,
                    "cannot sync checkpoint refs during recovery"
                );
            }
        }
    }
    if !synced.is_empty() {
        database
            .write(move |tx| {
                for (thread_id, turn_id) in &synced {
                    db_checkpoints::mark_refs_synced(tx, thread_id, turn_id)?;
                }
                Ok(())
            })
            .map_err(|error| format!("cannot mark checkpoints synced: {error}"))?;
    }
    Ok(())
}

/// Resolves which checkpoint ref a file-inclusive Rewind to `items[target_pos]` should restore:
///
/// - Rewinding to a Turn's `user_message` restores that Turn's `start` checkpoint.
/// - Rewinding to any later item in a Turn restores that Turn's `end` checkpoint.
/// - Rewinding to a non-Turn item (such as `fork_origin`, `fresh_session`, or `notice`) restores
///   the most recent earlier kept Turn's `end` checkpoint, or the first later kept Turn's `start`
///   checkpoint when rewinding before Turn 1.
pub fn resolve_rewind_checkpoint(
    connection: &Connection,
    thread_id: &ThreadId,
    items: &[Item],
    target_pos: usize,
) -> rusqlite::Result<Option<CheckpointRef>> {
    let target = &items[target_pos];
    if let Some(turn_id) = &target.turn_id {
        return if matches!(target.kind, ItemKind::UserMessage { .. }) {
            turn_start_ref(connection, thread_id, items, turn_id)
        } else {
            turn_end_ref(connection, thread_id, items, turn_id)
        };
    }

    // Non-Turn item: prefer the most recent kept Turn before `target_pos` (`end` checkpoint).
    for item in items[..target_pos].iter().rev() {
        if item.rewound_by.is_some() || item.scope.is_some() {
            continue;
        }
        if let Some(turn_id) = &item.turn_id
            && let Some(end) = turn_end_ref(connection, thread_id, items, turn_id)?
        {
            return Ok(Some(end));
        }
    }

    // Before Turn 1: fall back to the first kept Turn after `target_pos` (`start` checkpoint).
    for item in &items[target_pos + 1..] {
        if item.rewound_by.is_some() || item.scope.is_some() {
            continue;
        }
        if let Some(turn_id) = &item.turn_id
            && let Some(start) = turn_start_ref(connection, thread_id, items, turn_id)?
        {
            return Ok(Some(start));
        }
    }
    Ok(None)
}

fn turn_start_ref(
    connection: &Connection,
    thread_id: &ThreadId,
    items: &[Item],
    turn_id: &TurnId,
) -> rusqlite::Result<Option<CheckpointRef>> {
    if let Some((start_ref, _)) = find_turn_diff_item(items, turn_id) {
        return Ok(Some(start_ref));
    }
    Ok(db_checkpoints::get(connection, thread_id, turn_id)?.map(|cp| cp.start_ref))
}

fn turn_end_ref(
    connection: &Connection,
    thread_id: &ThreadId,
    items: &[Item],
    turn_id: &TurnId,
) -> rusqlite::Result<Option<CheckpointRef>> {
    if let Some((_, end_ref)) = find_turn_diff_item(items, turn_id) {
        return Ok(Some(end_ref));
    }
    Ok(db_checkpoints::get(connection, thread_id, turn_id)?.and_then(|cp| cp.end_ref))
}

fn find_turn_diff_item(items: &[Item], turn_id: &TurnId) -> Option<(CheckpointRef, CheckpointRef)> {
    items.iter().rev().find_map(|item| {
        if item.scope.is_some() || item.turn_id.as_ref() != Some(turn_id) {
            return None;
        }
        match &item.kind {
            ItemKind::TurnDiff { start_ref, end_ref } => Some((start_ref.clone(), end_ref.clone())),
            _ => None,
        }
    })
}

/// Checks whether any other live (non-archived) Thread shares the same git working tree as
/// `thread_id`, returning `Err(conflicting_thread_id)` if one does, or `Ok(checked_safe_ids)`
/// listing every live Thread verified not to share the working tree (for TOCTOU re-checking inside
/// the commit transaction without spawning git).
pub fn check_exclusive_workspace(
    connection: &Connection,
    thread_id: &ThreadId,
    work_tree: &WorkTree,
    upgrader: Option<&Upgrader>,
) -> rusqlite::Result<Result<BTreeSet<ThreadId>, ThreadId>> {
    let own_worktree_id = db_threads::worktree_id(connection, thread_id)?;
    let others = db_threads::live_other_workspaces(connection, thread_id)?;
    let mut safe = BTreeSet::new();
    for (other_id, other_cwd, other_wt_id) in others {
        if own_worktree_id.is_some() && other_wt_id == own_worktree_id {
            return Ok(Err(other_id));
        }
        let other_path =
            std::fs::canonicalize(&other_cwd).unwrap_or_else(|_| PathBuf::from(&other_cwd));
        if other_path == work_tree.top_level {
            return Ok(Err(other_id));
        }
        if other_path.starts_with(&work_tree.top_level)
            && let Ok(Some(other_wt)) = git::resolve_work_tree(&other_path, upgrader)
            && other_wt.top_level == work_tree.top_level
        {
            return Ok(Err(other_id));
        }
        safe.insert(other_id);
    }
    Ok(Ok(safe))
}

/// Checks whether any other live (non-archived) Thread shares the same git working tree as
/// `thread_id`, returning the first conflicting Thread's id if one does.
pub fn find_sharing_live_thread(
    connection: &Connection,
    thread_id: &ThreadId,
    work_tree: &WorkTree,
    upgrader: Option<&Upgrader>,
) -> rusqlite::Result<Option<ThreadId>> {
    Ok(check_exclusive_workspace(connection, thread_id, work_tree, upgrader)?.err())
}

/// Fast, non-git re-check run inside the commit transaction of file Rewind to catch any live
/// Thread created or unarchived in the same workspace since [`check_exclusive_workspace`].
pub(crate) fn has_new_workspace_sharer(
    connection: &Connection,
    thread_id: &ThreadId,
    work_tree: &WorkTree,
    previously_safe: &BTreeSet<ThreadId>,
) -> rusqlite::Result<bool> {
    let own_worktree_id = db_threads::worktree_id(connection, thread_id)?;
    for (other_id, other_cwd, other_wt_id) in
        db_threads::live_other_workspaces(connection, thread_id)?
    {
        if own_worktree_id.is_some() && other_wt_id == own_worktree_id {
            return Ok(true);
        }
        if previously_safe.contains(&other_id) {
            continue;
        }
        let other_path =
            std::fs::canonicalize(&other_cwd).unwrap_or_else(|_| PathBuf::from(&other_cwd));
        if other_path == work_tree.top_level || other_path.starts_with(&work_tree.top_level) {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Answers a `thread_diff` request across all four ranges (`Turn`, `Thread`, `Uncommitted`,
/// `Branch`), labelling Turns that pulled or merged.
pub fn answer_diff(
    database: &Database,
    thread_id: &ThreadId,
    range: DiffRange,
    ignore_whitespace: bool,
    upgrader: Option<&Upgrader>,
    is_stopping: &dyn Fn() -> bool,
) -> rusqlite::Result<Outcome> {
    let Some((thread, items)) = database.read(|connection| {
        let Some(thread) = db_threads::get(connection, thread_id)? else {
            return Ok(None);
        };
        let Some((_, items)) = db_thread_log::snapshot(connection, thread_id)? else {
            return Ok(None);
        };
        Ok(Some((thread, items)))
    })?
    else {
        return Ok(refuse(ErrorCode::UnknownThread, "there is no such Thread"));
    };

    match range {
        DiffRange::Turn { turn_id } => answer_turn_diff(
            database,
            thread_id,
            &thread.cwd,
            items.as_slice(),
            &turn_id,
            ignore_whitespace,
            upgrader,
            is_stopping,
        ),
        DiffRange::Thread => answer_whole_thread_diff(
            database,
            &thread.cwd,
            items.as_slice(),
            ignore_whitespace,
            upgrader,
            is_stopping,
        ),
        DiffRange::Uncommitted => {
            let wt = match git::resolve_work_tree(Path::new(&thread.cwd), upgrader) {
                Ok(Some(wt)) => wt,
                Ok(None) => {
                    return Ok(refuse(
                        ErrorCode::NotAGitRepository,
                        "the Thread's directory isn't inside a git repository",
                    ));
                }
                Err(error) => return Ok(refuse(ErrorCode::DiffFailed, &error)),
            };
            match git::diff_uncommitted(&wt.top_level, ignore_whitespace, upgrader, is_stopping) {
                Ok(diff) => Ok(Outcome::Result(ResponseBody::ThreadDiff {
                    patch: diff.patch,
                    truncated: diff.truncated,
                    base_ref: None,
                    labeled_turns: Vec::new(),
                })),
                Err(error) => Ok(refuse(ErrorCode::DiffFailed, &error)),
            }
        }
        DiffRange::Branch { base } => {
            let wt = match git::resolve_work_tree(Path::new(&thread.cwd), upgrader) {
                Ok(Some(wt)) => wt,
                Ok(None) => {
                    return Ok(refuse(
                        ErrorCode::NotAGitRepository,
                        "the Thread's directory isn't inside a git repository",
                    ));
                }
                Err(error) => return Ok(refuse(ErrorCode::DiffFailed, &error)),
            };
            let labeled_turns = database
                .read(|connection| collect_kept_turn_labels(connection, items.as_slice()))?;
            match git::diff_branch(
                &wt.top_level,
                base.as_deref(),
                ignore_whitespace,
                upgrader,
                is_stopping,
            ) {
                Ok((base_ref, diff)) => Ok(Outcome::Result(ResponseBody::ThreadDiff {
                    patch: diff.patch,
                    truncated: diff.truncated,
                    base_ref: Some(base_ref),
                    labeled_turns,
                })),
                Err(error) => Ok(refuse(ErrorCode::DiffFailed, &error)),
            }
        }
        _ => Ok(refuse(
            ErrorCode::UnsupportedOption,
            "this Steady doesn't know that diff range",
        )),
    }
}

#[expect(
    clippy::too_many_arguments,
    reason = "all parameters come directly from the diff request handler context"
)]
fn answer_turn_diff(
    database: &Database,
    thread_id: &ThreadId,
    cwd: &str,
    items: &[Item],
    turn_id: &TurnId,
    ignore_whitespace: bool,
    upgrader: Option<&Upgrader>,
    is_stopping: &dyn Fn() -> bool,
) -> rusqlite::Result<Outcome> {
    let refs = match find_turn_diff_item(items, turn_id) {
        Some(refs) => Some(refs),
        None => database.read(|connection| {
            Ok(db_checkpoints::get(connection, thread_id, turn_id)?
                .and_then(|cp| cp.end_ref.map(|end| (cp.start_ref, end))))
        })?,
    };
    let Some((start_ref, end_ref)) = refs else {
        let turn_exists = items
            .iter()
            .any(|item| item.scope.is_none() && item.turn_id.as_ref() == Some(turn_id));
        if !turn_exists {
            return Ok(refuse(
                ErrorCode::UnknownTurn,
                "there is no such Turn in this Thread",
            ));
        }
        return Ok(refuse(
            ErrorCode::CheckpointUnavailable,
            "this Turn has no git checkpoints",
        ));
    };

    let stored = database.read(|connection| {
        match db_checkpoints::by_refs(connection, &start_ref, &end_ref)? {
            Some(row) => Ok(Some(row)),
            None => db_checkpoints::get(connection, thread_id, turn_id),
        }
    })?;
    let repo = match resolve_diff_repo(stored.as_ref(), cwd, upgrader) {
        Ok(repo) => repo,
        Err(refusal) => return Ok(refusal),
    };
    let repo_path = Path::new(&repo);
    if !refs_exist(repo_path, &[start_ref.as_str(), end_ref.as_str()], upgrader) {
        return Ok(refuse(
            ErrorCode::CheckpointUnavailable,
            "one or both checkpoint refs for this Turn are missing from git",
        ));
    }

    let labeled_turns = stored
        .and_then(|cp| label_kind(cp.pulled, cp.merged))
        .map(|kind| {
            vec![DiffTurnLabel {
                turn_id: turn_id.clone(),
                kind,
            }]
        })
        .unwrap_or_default();

    match git::diff_refs(
        repo_path,
        start_ref.as_str(),
        end_ref.as_str(),
        ignore_whitespace,
        upgrader,
        is_stopping,
    ) {
        Ok(diff) => Ok(Outcome::Result(ResponseBody::ThreadDiff {
            patch: diff.patch,
            truncated: diff.truncated,
            base_ref: None,
            labeled_turns,
        })),
        Err(error) => Ok(refuse(ErrorCode::DiffFailed, &error)),
    }
}

fn answer_whole_thread_diff(
    database: &Database,
    cwd: &str,
    items: &[Item],
    ignore_whitespace: bool,
    upgrader: Option<&Upgrader>,
    is_stopping: &dyn Fn() -> bool,
) -> rusqlite::Result<Outcome> {
    let kept_diffs = collect_kept_turn_diffs(items);
    if kept_diffs.is_empty() {
        return match git::resolve_work_tree(Path::new(cwd), upgrader) {
            Ok(Some(_)) => Ok(Outcome::Result(ResponseBody::ThreadDiff {
                patch: String::new(),
                truncated: false,
                base_ref: None,
                labeled_turns: Vec::new(),
            })),
            Ok(None) => Ok(refuse(
                ErrorCode::NotAGitRepository,
                "the Thread's directory isn't inside a git repository",
            )),
            Err(error) => Ok(refuse(ErrorCode::DiffFailed, &error)),
        };
    }

    let first_start = &kept_diffs[0].1;
    let last_end = &kept_diffs[kept_diffs.len() - 1].2;

    let (stored_first, labeled_turns) = database.read(|connection| {
        let first = db_checkpoints::by_start_ref(connection, first_start)?;
        let labels = collect_kept_turn_labels(connection, items)?;
        Ok((first, labels))
    })?;

    let repo = match resolve_diff_repo(stored_first.as_ref(), cwd, upgrader) {
        Ok(repo) => repo,
        Err(refusal) => return Ok(refusal),
    };
    let repo_path = Path::new(&repo);
    if !refs_exist(
        repo_path,
        &[first_start.as_str(), last_end.as_str()],
        upgrader,
    ) {
        return Ok(refuse(
            ErrorCode::CheckpointUnavailable,
            "checkpoint refs for this Thread are missing from git",
        ));
    }

    match git::diff_refs(
        repo_path,
        first_start.as_str(),
        last_end.as_str(),
        ignore_whitespace,
        upgrader,
        is_stopping,
    ) {
        Ok(diff) => Ok(Outcome::Result(ResponseBody::ThreadDiff {
            patch: diff.patch,
            truncated: diff.truncated,
            base_ref: None,
            labeled_turns,
        })),
        Err(error) => Ok(refuse(ErrorCode::DiffFailed, &error)),
    }
}

fn collect_kept_turn_diffs(items: &[Item]) -> Vec<(TurnId, CheckpointRef, CheckpointRef)> {
    items
        .iter()
        .filter_map(|item| {
            if item.rewound_by.is_some() || item.scope.is_some() {
                return None;
            }
            let turn_id = item.turn_id.as_ref()?;
            match &item.kind {
                ItemKind::TurnDiff { start_ref, end_ref } => {
                    Some((turn_id.clone(), start_ref.clone(), end_ref.clone()))
                }
                _ => None,
            }
        })
        .collect()
}

fn collect_kept_turn_labels(
    connection: &Connection,
    items: &[Item],
) -> rusqlite::Result<Vec<DiffTurnLabel>> {
    let mut labels = Vec::new();
    for (turn_id, start_ref, end_ref) in collect_kept_turn_diffs(items) {
        if let Some(cp) = db_checkpoints::by_refs(connection, &start_ref, &end_ref)?
            && let Some(kind) = label_kind(cp.pulled, cp.merged)
        {
            labels.push(DiffTurnLabel { turn_id, kind });
        }
    }
    Ok(labels)
}

fn resolve_diff_repo(
    stored: Option<&StoredCheckpoint>,
    cwd: &str,
    upgrader: Option<&Upgrader>,
) -> Result<String, Outcome> {
    if let Some(cp) = stored
        && Path::new(&cp.repo).is_dir()
    {
        return Ok(cp.repo.clone());
    }
    match git::resolve_work_tree(Path::new(cwd), upgrader) {
        Ok(Some(wt)) => Ok(wt.repo),
        Ok(None) => Err(refuse(
            ErrorCode::NotAGitRepository,
            "the Thread's repository is not available on disk",
        )),
        Err(error) => Err(refuse(ErrorCode::DiffFailed, &error)),
    }
}

fn refs_exist(repo: &Path, refs: &[&str], upgrader: Option<&Upgrader>) -> bool {
    refs.iter()
        .all(|name| matches!(git::ref_commit(repo, name, upgrader), Ok(Some(_))))
}
