//! Hourly Worktree cleanup sweep, hidden PR head ref pruning (`refs/stead/pulls/<n>`), on-demand
//! `worktree_prune`, and optional Worktree removal after Thread deletion.
//!
//! Safety rules enforced by every automatic sweep and `worktree_prune`:
//!
//! - Never touches git worktrees that Steady didn't create (no row in the `worktrees` table).
//! - Never removes a Worktree while git or setup is working on it (`Making`, `BringingBack`,
//!   `SetupDue`, `SettingUp`).
//! - Never removes a Worktree while any Thread using it has Background work (`NotReported` counts
//!   as none), is working/waiting on the user, or has a Terminal running a foreground program.
//! - Never removes a Worktree with uncommitted changes or commits present on neither its upstream
//!   nor its owned pull request.
//! - Removes a Worktree when its Threads own at least one PR matching it and every owned PR has
//!   merged or closed (context PRs don't count), or once all of its Threads have been archived for
//!   `worktree.cleanup_after_days` (default 7) and the branch is fully pushed.
//! - Deletes the local branch only when merged, and never deletes a remote branch.
//! - Deletes hidden `refs/stead/pulls/<n>` refs once their PR has been closed for 7 days.

use std::collections::BTreeSet;
use std::io;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, PoisonError};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use rusqlite::Connection;
use stead_protocol::Timestamp;
use stead_protocol::git_status::PullRequestState;
use stead_protocol::request::{KeptWorktree, PrunedPullRef, PrunedWorktree, WorktreeKeepReason};
use stead_protocol::thread::{BackgroundWorkReport, ThreadState};
use stead_protocol::thread_log::ThreadId;

use super::Worktrees;
use super::git::{self, WorktreeHead};
use crate::connections::Clock;
use crate::database::links::{self, StoredLink};
use crate::database::worktrees::{self as db_worktrees, Stage, StoredWorktree};
use crate::database::{
    harness_sessions, projects as db_projects, terminals as db_terminals, threads as db_threads,
};
use crate::forge::{Forge, LinkKind, PullRequest, Reference, Repository};
use crate::projects::git as project_git;
use crate::settings::Settings;
use crate::settings::sections;

/// Milliseconds in one day (`86_400_000`).
const MILLIS_PER_DAY: i64 = 24 * 60 * 60 * 1000;

/// How often the automatic cleanup sweep runs (1 hour).
pub const DEFAULT_SWEEP_INTERVAL: Duration = Duration::from_secs(60 * 60);

/// Maximum wait before re-reading Steady's clock while waiting for the next hourly sweep.
pub const DEFAULT_CLEANUP_TICK: Duration = Duration::from_secs(60);

/// How many days a PR must be closed before its hidden `refs/stead/pulls/<n>` ref is deleted.
const PR_REF_RETENTION_DAYS: i64 = 7;

/// What one cleanup sweep or `worktree_prune` run removed (or would remove in a dry run) and kept.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PruneReport {
    /// Steady-created Worktrees removed (or eligible for removal in a dry run).
    pub removed: Vec<PrunedWorktree>,
    /// Steady-created Worktrees kept, with the exact reason each was kept.
    pub kept: Vec<KeptWorktree>,
    /// Hidden `refs/stead/pulls/<n>` refs deleted (or eligible for deletion in a dry run).
    pub pruned_pull_refs: Vec<PrunedPullRef>,
}

/// Whether the sweep is the automatic hourly sweep or an explicit `worktree_prune` request.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SweepMode {
    /// Automatic hourly sweep: respects `worktree.cleanup` per repository.
    Scheduled,
    /// On-demand `worktree_prune`: inspects every Steady-created Worktree and repository.
    Manual,
}

/// Runs Worktree cleanup sweeps and hidden PR head ref pruning against [`Worktrees`] and a
/// [`Forge`].
pub struct Cleaner {
    worktrees: Arc<Worktrees>,
    forge: Arc<dyn Forge>,
    /// Shared with the forge client/monitor so shutdown cancels in-flight forge requests.
    forge_stopping: Arc<AtomicBool>,
    /// Set when the cleanup monitor is dropping, so an hourly sweep exits promptly on shutdown.
    monitor_stopping: Arc<AtomicBool>,
}

impl Cleaner {
    /// Creates a cleaner backed by `worktrees`, `forge`, and the shared `forge_stopping` flag.
    pub fn new(
        worktrees: Arc<Worktrees>,
        forge: Arc<dyn Forge>,
        forge_stopping: Arc<AtomicBool>,
    ) -> Self {
        Self {
            worktrees,
            forge,
            forge_stopping,
            monitor_stopping: Arc::new(AtomicBool::new(false)),
        }
    }

    /// Cancels in-flight forge requests during Steady shutdown so `Sessions::drop` and the cleanup
    /// monitor do not wait on network timeouts.
    pub fn stop(&self) {
        self.forge_stopping.store(true, Ordering::SeqCst);
    }

    fn sweep_scheduled_at(&self, now: Timestamp) -> rusqlite::Result<PruneReport> {
        self.run_sweep(SweepMode::Scheduled, false, now)
    }

    /// Runs an on-demand `worktree_prune` sweep (or dry run when `dry_run` is `true`).
    pub fn prune(&self, dry_run: bool) -> rusqlite::Result<PruneReport> {
        let now = (self.worktrees.context.clock)();
        self.run_sweep(SweepMode::Manual, dry_run, now)
    }

    fn is_stopping(&self, mode: SweepMode) -> bool {
        self.worktrees.requests().is_stopping()
            || self.forge_stopping.load(Ordering::SeqCst)
            || (mode == SweepMode::Scheduled && self.monitor_stopping.load(Ordering::SeqCst))
    }

    fn run_sweep(
        &self,
        mode: SweepMode,
        dry_run: bool,
        now: Timestamp,
    ) -> rusqlite::Result<PruneReport> {
        let settings = self.worktrees.context.profiles.settings.current();
        let mut report = PruneReport::default();

        // Hold `cleanup_lock` only during local Worktree inspection/removal, never across forge
        // HTTP requests in `prune_pull_refs_in`.
        let all_worktrees = {
            let _cleanup_guard = self
                .worktrees
                .cleanup_lock
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            let all_worktrees = self.worktrees.context.database.read(db_worktrees::all)?;
            for worktree in &all_worktrees {
                if self.is_stopping(mode) {
                    return Ok(report);
                }
                match self.handle_worktree(worktree, now, &settings, mode, dry_run)? {
                    WorktreeOutcome::Skip => {}
                    WorktreeOutcome::Keep(kept) => report.kept.push(kept),
                    WorktreeOutcome::Remove(pruned) => report.removed.push(pruned),
                }
            }
            all_worktrees
        };

        // Run PR head ref pruning after Worktrees so any Worktree safety check that needs
        // `refs/stead/pulls/<n>` sees it before it is pruned.
        let repos = self.collect_repos(&all_worktrees)?;
        for repo in repos {
            if self.is_stopping(mode) {
                return Ok(report);
            }
            if mode == SweepMode::Scheduled
                && !settings.for_project::<sections::Worktree>(&repo).cleanup
            {
                continue;
            }
            self.prune_pull_refs_in(&repo, now, mode, dry_run, &mut report)?;
        }

        Ok(report)
    }

    fn handle_worktree(
        &self,
        worktree: &StoredWorktree,
        now: Timestamp,
        settings: &Settings,
        mode: SweepMode,
        dry_run: bool,
    ) -> rusqlite::Result<WorktreeOutcome> {
        if worktree.stage == Stage::Removing {
            return Ok(WorktreeOutcome::Skip);
        }
        if mode == SweepMode::Scheduled
            && !settings
                .for_project::<sections::Worktree>(&worktree.repo)
                .cleanup
        {
            return Ok(WorktreeOutcome::Skip);
        }

        // Global lock order: `cleanup_lock` (held by caller) -> `upgrader.hold_off` ->
        // `bringing_back`. Real runs hold `bringing_back` and set `cleaning_worktree` across
        // inspection and removal so `bring_back` cannot take its lock-free fast path while this
        // Worktree is being removed; dry runs never mutate and only hold off upgrades.
        let _holding_off = self.worktrees.context.upgrader.hold_off();
        let _bringing_back = (!dry_run).then(|| {
            self.worktrees
                .bringing_back
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
        });
        let _cleaning = (!dry_run).then(|| self.worktrees.mark_cleaning(worktree.id));

        let Some(latest) = self
            .worktrees
            .context
            .database
            .read(|connection| db_worktrees::get(connection, worktree.id))?
        else {
            return Ok(WorktreeOutcome::Skip);
        };

        let evaluation = self.evaluate_guarded(&latest, now, settings)?;
        let Evaluation::Eligible {
            head,
            should_delete_branch,
            pr_eligible,
            archived_eligible,
            cleanup_after_days,
            inspected_threads,
            matching_closed_refs,
        } = evaluation
        else {
            return Ok(match evaluation {
                Evaluation::Skip => WorktreeOutcome::Skip,
                Evaluation::Keep(kept) => WorktreeOutcome::Keep(kept),
                Evaluation::Eligible { .. } => unreachable!(),
            });
        };

        if dry_run {
            return Ok(WorktreeOutcome::Remove(PrunedWorktree {
                repo: latest.repo,
                path: latest.path,
                branch: head.branch,
                branch_deleted: should_delete_branch,
            }));
        }

        // Re-verify stage and Thread/Terminal/Background-work safety atomically inside SQLite
        // before running `git.clear`, and persist the Worktree's actual branch / detached commit
        // plus stale-process markers in the same transaction so a stop or crash mid-removal leaves
        // `bring_back` with accurate metadata.
        let id = latest.id;
        let (recorded_branch, detached_at) = match (&head.branch, &head.commit) {
            (Some(branch), _) => (branch.clone(), None),
            (None, Some(commit)) => (latest.branch.clone(), Some(commit.clone())),
            (None, None) => (latest.branch.clone(), None),
        };
        let is_named = latest.is_named || recorded_branch != latest.branch;
        let head_branch_for_pre = head.branch.clone();
        let inspected_for_pre = inspected_threads.clone();
        let matching_for_pre = matching_closed_refs.clone();
        let pre_clear = self.worktrees.context.database.write(move |tx| {
            let Some(current) = db_worktrees::get(tx, id)? else {
                return Ok(PreClear::Abort(WorktreeOutcome::Skip));
            };
            if current.stage == Stage::Removing {
                return Ok(PreClear::Abort(WorktreeOutcome::Skip));
            }
            if !matches!(current.stage, Stage::Ready | Stage::SetupFailed) {
                return Ok(PreClear::Abort(WorktreeOutcome::Keep(kept(
                    &current,
                    head_branch_for_pre,
                    WorktreeKeepReason::SetupInProgress,
                    "Worktree is being created, recreated, or running its setup command",
                ))));
            }
            let fresh = load_threads_snapshot(tx, id, &current.path)?;
            if fresh.has_background_work {
                return Ok(PreClear::Abort(WorktreeOutcome::Keep(kept(
                    &current,
                    head_branch_for_pre,
                    WorktreeKeepReason::BackgroundWork,
                    "a Thread using the Worktree has Background work",
                ))));
            }
            if let Some(detail) = fresh.busy_detail {
                return Ok(PreClear::Abort(WorktreeOutcome::Keep(kept(
                    &current,
                    head_branch_for_pre,
                    WorktreeKeepReason::ThreadBusy,
                    detail,
                ))));
            }
            if fresh.thread_ids.is_empty() {
                return Ok(PreClear::Abort(WorktreeOutcome::Keep(kept(
                    &current,
                    head_branch_for_pre,
                    WorktreeKeepReason::NoThreads,
                    "Worktree has no Threads",
                ))));
            }
            let no_new_threads = fresh
                .thread_ids
                .iter()
                .all(|thread_id| inspected_for_pre.contains(thread_id));
            let still_archived =
                archived_eligible && is_archived_due(&fresh, now, cleanup_after_days);
            let has_open_or_unknown_pr = fresh
                .owned_pr_links
                .iter()
                .any(|link| link.pull_request().is_none_or(PullRequest::is_open));
            let still_pr_closed = pr_eligible
                && !has_open_or_unknown_pr
                && fresh
                    .owned_pr_links
                    .iter()
                    .any(|link| matching_for_pre.contains(&link.reference));
            if !no_new_threads || (!still_archived && !still_pr_closed) {
                let (reason, detail) = if !no_new_threads {
                    (
                        WorktreeKeepReason::ActiveThreads,
                        "a new Thread joined the Worktree during cleanup".to_owned(),
                    )
                } else if has_open_or_unknown_pr {
                    (
                        WorktreeKeepReason::OpenPullRequest,
                        "an owned pull request is still open or its state is unknown".to_owned(),
                    )
                } else if !fresh.all_archived {
                    (
                        WorktreeKeepReason::ActiveThreads,
                        "Worktree still has active Threads".to_owned(),
                    )
                } else {
                    (
                        WorktreeKeepReason::ArchivedRecently,
                        format!(
                            "Threads have been archived for fewer than {cleanup_after_days} days"
                        ),
                    )
                };
                return Ok(PreClear::Abort(WorktreeOutcome::Keep(kept(
                    &current,
                    head_branch_for_pre,
                    reason,
                    detail,
                ))));
            }
            for thread_id in &fresh.thread_ids {
                harness_sessions::mark_process_stale(tx, thread_id)?;
            }
            db_worktrees::set_branch(tx, id, &recorded_branch, is_named)?;
            db_worktrees::set_detached_at(tx, id, detached_at.as_deref())?;
            Ok(PreClear::Proceed)
        })?;
        if let PreClear::Abort(outcome) = pre_clear {
            return Ok(outcome);
        }

        let path = Path::new(&latest.path);
        let cleared = self.worktrees.with_git(&latest.repo, |git| git.clear(path));
        if let Err(reason) = cleared {
            if self.is_stopping(mode) {
                return Ok(WorktreeOutcome::Skip);
            }
            tracing::warn!(
                path = latest.path,
                reason,
                "cannot remove Worktree during cleanup"
            );
            return Ok(WorktreeOutcome::Keep(kept(
                &latest,
                head.branch,
                WorktreeKeepReason::RemovalFailed,
                reason,
            )));
        }

        // Reconcile SQLite before deleting any merged local branch. If a Thread concurrently
        // became busy, unarchived, joined, or gained an open/unknown PR while `git.clear` ran,
        // keep the row (already updated above) and branch so `bring_back` can recreate it.
        let profiles = self.worktrees.context.profiles.current();
        let path_for_post = latest.path.clone();
        let row_deleted = self.worktrees.context.database.write(move |tx| {
            let remaining = db_worktrees::threads_in(tx, id)?;
            for thread_id in &remaining {
                harness_sessions::mark_process_stale(tx, thread_id)?;
            }
            if remaining.is_empty() {
                db_worktrees::delete(tx, id)?;
                return Ok(true);
            }
            if should_delete_branch
                && db_worktrees::get(tx, id)?
                    .is_some_and(|wt| matches!(wt.stage, Stage::Ready | Stage::SetupFailed))
            {
                let fresh = load_threads_snapshot(tx, id, &path_for_post)?;
                let no_new_threads = fresh
                    .thread_ids
                    .iter()
                    .all(|thread_id| inspected_threads.contains(thread_id));
                let still_archived =
                    archived_eligible && is_archived_due(&fresh, now, cleanup_after_days);
                let still_pr_closed = pr_eligible
                    && fresh
                        .owned_pr_links
                        .iter()
                        .all(|link| link.pull_request().is_some_and(|pr| !pr.is_open()))
                    && fresh
                        .owned_pr_links
                        .iter()
                        .any(|link| matching_closed_refs.contains(&link.reference));
                if no_new_threads
                    && !fresh.has_background_work
                    && fresh.busy_detail.is_none()
                    && (still_archived || still_pr_closed)
                {
                    db_worktrees::clear_threads(tx, id)?;
                    db_worktrees::delete(tx, id)?;
                    // Recompute and publish each detached Thread's state so a `SetupFailed`
                    // Worktree does not leave its Threads permanently stuck in `setup_failed`.
                    for thread_id in &remaining {
                        let state = harness_sessions::mapping(tx, thread_id)?.thread_state();
                        db_threads::set_state(tx, thread_id, state)?;
                        crate::threads::index::publish(tx, thread_id, &profiles, now)?;
                    }
                    return Ok(true);
                }
            }
            Ok(false)
        })?;

        let branch_deleted = if should_delete_branch
            && row_deleted
            && let Some(branch) = head.branch.as_deref()
        {
            delete_branch_best_effort(&self.worktrees, &latest.repo, branch, "Worktree cleanup")
        } else {
            false
        };

        tracing::info!(
            repo = latest.repo,
            path = latest.path,
            branch = head.branch.as_deref().unwrap_or("(detached)"),
            branch_deleted,
            "removed Worktree during cleanup"
        );

        Ok(WorktreeOutcome::Remove(PrunedWorktree {
            repo: latest.repo,
            path: latest.path,
            branch: head.branch,
            branch_deleted,
        }))
    }

    /// Evaluates one Worktree's safety and cleanup eligibility. Caller holds `upgrader.hold_off()`.
    fn evaluate_guarded(
        &self,
        worktree: &StoredWorktree,
        now: Timestamp,
        settings: &Settings,
    ) -> rusqlite::Result<Evaluation> {
        if worktree.stage == Stage::Removing {
            return Ok(Evaluation::Skip);
        }
        if !matches!(worktree.stage, Stage::Ready | Stage::SetupFailed) {
            return Ok(Evaluation::Keep(kept(
                worktree,
                Some(worktree.branch.clone()),
                WorktreeKeepReason::SetupInProgress,
                "Worktree is being created, recreated, or running its setup command",
            )));
        }

        let path = Path::new(&worktree.path);
        let repo_path = Path::new(&worktree.repo);
        let on_disk = git::is_worktree(path);

        if !repo_path.is_dir() {
            if !on_disk && path.symlink_metadata().is_err() {
                return Ok(Evaluation::Skip);
            }
            return Ok(Evaluation::Keep(kept(
                worktree,
                Some(worktree.branch.clone()),
                WorktreeKeepReason::InspectionFailed,
                format!("repository `{}` does not exist", worktree.repo),
            )));
        }

        if !on_disk && path.symlink_metadata().is_ok() {
            return Ok(Evaluation::Keep(kept(
                worktree,
                Some(worktree.branch.clone()),
                WorktreeKeepReason::InspectionFailed,
                format!(
                    "`{}` exists on disk but is not a git worktree",
                    worktree.path
                ),
            )));
        }

        let head = match self
            .worktrees
            .with_git(&worktree.repo, |git| git.worktree_head(path))
        {
            Ok(Some(head)) => head,
            Ok(None) => {
                // Already removed on disk and git has no worktree record for it (for example,
                // removed by a previous sweep while keeping an unmerged branch for `bring_back`).
                return Ok(Evaluation::Skip);
            }
            Err(reason) => {
                return Ok(Evaluation::Keep(kept(
                    worktree,
                    Some(worktree.branch.clone()),
                    WorktreeKeepReason::InspectionFailed,
                    reason,
                )));
            }
        };

        let snapshot =
            self.worktrees.context.database.read(|connection| {
                load_threads_snapshot(connection, worktree.id, &worktree.path)
            })?;

        // Check Background work before everything else so `worktree_prune` always reports
        // `background_work` when any Thread using the Worktree has Background work.
        if snapshot.has_background_work {
            return Ok(Evaluation::Keep(kept(
                worktree,
                head.branch,
                WorktreeKeepReason::BackgroundWork,
                "a Thread using the Worktree has Background work",
            )));
        }

        if let Some(detail) = snapshot.busy_detail {
            return Ok(Evaluation::Keep(kept(
                worktree,
                head.branch,
                WorktreeKeepReason::ThreadBusy,
                detail,
            )));
        }

        let worktree_repo = project_git::remote_url(repo_path)
            .as_deref()
            .and_then(Repository::from_remote);
        let pr_eval = self.worktrees.with_git(&worktree.repo, |git| {
            evaluate_owned_prs(&snapshot.owned_pr_links, worktree_repo.as_ref(), &head, git)
        });

        // Git safety checks: uncommitted changes and unpushed commits.
        let safety_kept = self.worktrees.with_git(&worktree.repo, |git| {
            if on_disk {
                match git.has_uncommitted_changes(path) {
                    Ok(true) => {
                        return Some(kept(
                            worktree,
                            head.branch.clone(),
                            WorktreeKeepReason::UncommittedChanges,
                            "Worktree has uncommitted changes",
                        ));
                    }
                    Err(reason) => {
                        return Some(kept(
                            worktree,
                            head.branch.clone(),
                            WorktreeKeepReason::InspectionFailed,
                            reason,
                        ));
                    }
                    Ok(false) => {}
                }
            }
            if let Some(head_commit) = head.commit.as_deref() {
                match git.has_unpushed_commits(head_commit, &pr_eval.pr_revs) {
                    Ok(true) => {
                        return Some(kept(
                            worktree,
                            head.branch.clone(),
                            WorktreeKeepReason::UnpushedCommits,
                            "Worktree has commits present on neither its upstream nor its pull request",
                        ));
                    }
                    Err(reason) => {
                        return Some(kept(
                            worktree,
                            head.branch.clone(),
                            WorktreeKeepReason::InspectionFailed,
                            reason,
                        ));
                    }
                    Ok(false) => {}
                }
            }
            None
        });
        if let Some(kept_entry) = safety_kept {
            return Ok(Evaluation::Keep(kept_entry));
        }

        // Eligibility checks: never count zero Threads as "all Threads archived".
        if snapshot.thread_ids.is_empty() {
            return Ok(Evaluation::Keep(kept(
                worktree,
                head.branch,
                WorktreeKeepReason::NoThreads,
                "Worktree has no Threads",
            )));
        }

        let pr_eligible = !pr_eval.has_open_or_unknown && pr_eval.has_matching_closed;

        let cleanup_after_days = settings
            .for_project::<sections::Worktree>(&worktree.repo)
            .cleanup_after_days;
        let archived_eligible = is_archived_due(&snapshot, now, cleanup_after_days);

        if !pr_eligible && !archived_eligible {
            let (reason, detail) = if pr_eval.has_open_or_unknown {
                (
                    WorktreeKeepReason::OpenPullRequest,
                    "an owned pull request is still open or its state is unknown".to_owned(),
                )
            } else if !snapshot.all_archived {
                (
                    WorktreeKeepReason::ActiveThreads,
                    "Worktree still has active Threads".to_owned(),
                )
            } else {
                (
                    WorktreeKeepReason::ArchivedRecently,
                    format!("Threads have been archived for fewer than {cleanup_after_days} days"),
                )
            };
            return Ok(Evaluation::Keep(kept(
                worktree,
                head.branch,
                reason,
                detail,
            )));
        }

        let should_delete_branch = match (&head.branch, &head.commit) {
            (Some(branch), Some(head_commit)) => {
                (!pr_eval.has_open_or_unknown && pr_eval.has_matching_merged)
                    || self.worktrees.with_git(&worktree.repo, |git| {
                        git.is_branch_merged(head_commit, branch)
                    })
            }
            _ => false,
        };

        Ok(Evaluation::Eligible {
            head,
            should_delete_branch,
            pr_eligible,
            archived_eligible,
            cleanup_after_days,
            inspected_threads: snapshot.thread_ids.into_iter().collect(),
            matching_closed_refs: pr_eval.matching_closed_refs,
        })
    }

    fn collect_repos(&self, worktrees: &[StoredWorktree]) -> rusqlite::Result<BTreeSet<String>> {
        let projects = self.worktrees.context.database.read(db_projects::all)?;
        let mut repos = BTreeSet::new();
        for project in projects {
            if !project.missing {
                repos.insert(project.path);
            }
        }
        for worktree in worktrees {
            repos.insert(worktree.repo.clone());
        }
        Ok(repos)
    }

    fn prune_pull_refs_in(
        &self,
        repo: &str,
        now: Timestamp,
        mode: SweepMode,
        dry_run: bool,
        report: &mut PruneReport,
    ) -> rusqlite::Result<()> {
        let repo_path = Path::new(repo);
        if !repo_path.is_dir() {
            return Ok(());
        }
        let pull_refs = {
            let _holding_off = self.worktrees.context.upgrader.hold_off();
            self.worktrees.with_git(repo, |git| git.list_pull_refs())
        };
        let pull_refs = match pull_refs {
            Ok(refs) if !refs.is_empty() => refs,
            Ok(_) => return Ok(()),
            Err(reason) => {
                tracing::debug!(repo, reason, "cannot list hidden PR head refs");
                return Ok(());
            }
        };

        let remote_url = project_git::remote_url_with_upgrader(
            repo_path,
            Some(&self.worktrees.context.upgrader),
        );
        let Some(repository) = remote_url.as_deref().and_then(Repository::from_remote) else {
            return Ok(());
        };

        for (ref_name, number) in pull_refs {
            if self.is_stopping(mode) {
                return Ok(());
            }
            let Some(closed_at) = self.pull_request_closed_at(&repository, number, mode)? else {
                continue;
            };
            if self.is_stopping(mode) {
                return Ok(());
            }
            let due = closed_at
                .unix_millis()
                .saturating_add(PR_REF_RETENTION_DAYS * MILLIS_PER_DAY);
            if now.unix_millis() < due {
                continue;
            }
            if dry_run {
                report.pruned_pull_refs.push(PrunedPullRef {
                    repo: repo.to_owned(),
                    ref_name,
                    number,
                });
                continue;
            }
            // Acquire `cleanup_lock` -> `upgrader.hold_off` strictly around the local ref delete
            // so slow forge calls never block Worktree cleanup and ref deletion cannot race with
            // another sweep's `has_unpushed_commits` check.
            let deleted = {
                let _cleanup_guard = self
                    .worktrees
                    .cleanup_lock
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner);
                let _holding_off = self.worktrees.context.upgrader.hold_off();
                self.worktrees.with_git(repo, |git| {
                    if !git.has_ref(&ref_name) {
                        return Ok(false);
                    }
                    git.delete_ref(&ref_name).map(|()| true)
                })
            };
            match deleted {
                Ok(true) => {
                    tracing::info!(repo, ref_name, number, "deleted stale hidden PR head ref");
                    report.pruned_pull_refs.push(PrunedPullRef {
                        repo: repo.to_owned(),
                        ref_name,
                        number,
                    });
                }
                Ok(false) => {}
                Err(reason) => {
                    tracing::warn!(repo, ref_name, reason, "cannot delete hidden PR head ref");
                }
            }
        }
        Ok(())
    }

    /// When pull request `number` in `repository` closed (if it is currently closed or merged).
    /// Merged PRs recorded in `thread_links` can never reopen and skip the forge call; otherwise
    /// asks the forge (using REST-only summary with ETag caching) and falls back to `thread_links`
    /// only when the forge cannot be reached (never when shutting down).
    fn pull_request_closed_at(
        &self,
        repository: &Repository,
        number: u64,
        mode: SweepMode,
    ) -> rusqlite::Result<Option<Timestamp>> {
        let stored = self
            .worktrees
            .context
            .database
            .read(|connection| links::stored_pull_request(connection, repository, number))?;
        if let Some(pr) = &stored
            && pr.state == PullRequestState::Merged
            && pr.closed_at.is_some()
        {
            return Ok(pr.closed_at);
        }
        if self.is_stopping(mode) {
            return Ok(None);
        }
        match self.forge.pull_request_summary(repository, number) {
            Ok(pr) => Ok((!pr.is_open()).then_some(pr.closed_at).flatten()),
            Err(error) => {
                if self.is_stopping(mode) {
                    return Ok(None);
                }
                tracing::debug!(
                    %repository,
                    number,
                    %error,
                    "cannot ask forge about PR for hidden ref pruning"
                );
                Ok(stored
                    .filter(|pr| !pr.is_open())
                    .and_then(|pr| pr.closed_at))
            }
        }
    }
}

/// Removes a Worktree marked [`Stage::Removing`] after its last Thread was deleted with
/// `remove_worktree: true`. Deletes the local branch only when merged, and never deletes a remote
/// branch.
pub fn remove_marked(worktrees: &Worktrees, worktree_id: i64) -> rusqlite::Result<()> {
    let _cleanup_guard = worktrees
        .cleanup_lock
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    let _holding_off = worktrees.context.upgrader.hold_off();
    let _bringing_back = worktrees
        .bringing_back
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    let _cleaning = worktrees.mark_cleaning(worktree_id);

    let Some(worktree) = worktrees
        .context
        .database
        .read(|connection| db_worktrees::get(connection, worktree_id))?
    else {
        return Ok(());
    };
    if worktree.stage != Stage::Removing {
        return Ok(());
    }
    if !worktrees
        .context
        .database
        .read(|connection| db_worktrees::threads_in(connection, worktree_id))?
        .is_empty()
    {
        return Ok(());
    }

    let path = Path::new(&worktree.path);
    let repo_exists = Path::new(&worktree.repo).is_dir();
    let branch_to_delete = if repo_exists {
        worktrees.with_git(&worktree.repo, |git| {
            let candidate = match git.worktree_head(path) {
                Ok(Some(WorktreeHead {
                    branch: Some(branch),
                    commit: Some(commit),
                })) => Some((branch, commit)),
                // Detached or unborn HEAD: never delete `worktree.branch`.
                Ok(Some(_)) => None,
                Ok(None) if worktree.detached_at.is_none() => git
                    .commit(&format!("refs/heads/{}", worktree.branch))
                    .map(|commit| (worktree.branch.clone(), commit)),
                Ok(None) | Err(_) => None,
            };
            candidate.and_then(|(branch, commit)| {
                git.is_branch_merged(&commit, &branch).then_some(branch)
            })
        })
    } else {
        None
    };

    if worktrees.requests().is_stopping() {
        return Ok(());
    }

    if repo_exists {
        if let Err(reason) = worktrees.with_git(&worktree.repo, |git| git.clear(path)) {
            if worktrees.requests().is_stopping() {
                return Ok(());
            }
            tracing::warn!(
                path = worktree.path,
                reason,
                "cannot remove deleted Thread's Worktree"
            );
            return Ok(());
        }
    } else if git::is_worktree(path)
        && let Err(error) = std::fs::remove_dir_all(path)
    {
        tracing::warn!(
            path = worktree.path,
            %error,
            "cannot remove deleted Thread's Worktree directory"
        );
        return Ok(());
    }

    let deleted_row = worktrees.context.database.write(move |tx| {
        if !db_worktrees::threads_in(tx, worktree_id)?.is_empty() {
            return Ok(false);
        }
        db_worktrees::delete(tx, worktree_id)?;
        Ok(true)
    })?;

    if deleted_row
        && repo_exists
        && let Some(branch) = branch_to_delete.as_deref()
    {
        delete_branch_best_effort(worktrees, &worktree.repo, branch, "Thread deletion");
    }
    Ok(())
}

fn delete_branch_best_effort(
    worktrees: &Worktrees,
    repo: &str,
    branch: &str,
    context: &str,
) -> bool {
    match worktrees.with_git(repo, |git| git.delete_branch(branch)) {
        Ok(()) => true,
        Err(reason) => {
            tracing::warn!(
                repo,
                branch,
                reason,
                "cannot delete merged local branch after {context}"
            );
            false
        }
    }
}

/// Background thread that runs the hourly Worktree cleanup sweep and PR head ref pruning.
pub struct Monitor {
    wake: Sender<()>,
    is_stopping: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl Monitor {
    /// Starts the hourly cleanup monitor.
    pub fn start(cleaner: Arc<Cleaner>, clock: Clock, tick: Duration) -> io::Result<Self> {
        let (wake, inbox) = mpsc::channel();
        let is_stopping = Arc::clone(&cleaner.monitor_stopping);
        let state = MonitorState {
            cleaner,
            clock,
            tick,
            is_stopping: Arc::clone(&is_stopping),
        };
        let thread = thread::Builder::new()
            .name("steady-worktree-cleanup".to_owned())
            .spawn(move || state.run(&inbox))?;
        Ok(Self {
            wake,
            is_stopping,
            thread: Some(thread),
        })
    }
}

impl Drop for Monitor {
    fn drop(&mut self) {
        self.is_stopping.store(true, Ordering::SeqCst);
        let _ = self.wake.send(());
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

struct MonitorState {
    cleaner: Arc<Cleaner>,
    clock: Clock,
    tick: Duration,
    is_stopping: Arc<AtomicBool>,
}

impl MonitorState {
    fn run(&self, inbox: &Receiver<()>) {
        let mut last_sweep = (self.clock)();
        let mut next_sweep = after(last_sweep, DEFAULT_SWEEP_INTERVAL);
        loop {
            if self.is_stopping.load(Ordering::SeqCst) {
                return;
            }
            let now = (self.clock)();
            if now < last_sweep {
                // Clock stepped backwards; reschedule one full interval ahead.
                last_sweep = now;
                next_sweep = after(now, DEFAULT_SWEEP_INTERVAL);
            } else if now >= next_sweep {
                if let Err(error) = self.cleaner.sweep_scheduled_at(now) {
                    tracing::error!(%error, "Worktree cleanup sweep failed");
                }
                if self.is_stopping.load(Ordering::SeqCst) {
                    return;
                }
                last_sweep = now;
                next_sweep = after(now, DEFAULT_SWEEP_INTERVAL);
            }

            let remaining = next_sweep
                .unix_millis()
                .saturating_sub((self.clock)().unix_millis());
            if remaining <= 0 {
                continue;
            }
            let timeout = Duration::from_millis(remaining as u64).min(self.tick);
            match inbox.recv_timeout(timeout) {
                Ok(()) => while inbox.try_recv().is_ok() {},
                Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => return,
            }
        }
    }
}

fn after(at: Timestamp, interval: Duration) -> Timestamp {
    let millis = i64::try_from(interval.as_millis()).expect("sweep interval fits in i64");
    Timestamp::from_unix_millis(at.unix_millis().saturating_add(millis)).unwrap_or(at)
}

enum PreClear {
    Proceed,
    Abort(WorktreeOutcome),
}

enum WorktreeOutcome {
    Skip,
    Keep(KeptWorktree),
    Remove(PrunedWorktree),
}

enum Evaluation {
    Skip,
    Keep(KeptWorktree),
    Eligible {
        head: WorktreeHead,
        should_delete_branch: bool,
        pr_eligible: bool,
        archived_eligible: bool,
        cleanup_after_days: u32,
        inspected_threads: BTreeSet<ThreadId>,
        matching_closed_refs: BTreeSet<Reference>,
    },
}

fn is_archived_due(snapshot: &ThreadsSnapshot, now: Timestamp, cleanup_after_days: u32) -> bool {
    snapshot.all_archived
        && snapshot.latest_archived_at.is_some_and(|at| {
            let due = at
                .unix_millis()
                .saturating_add(i64::from(cleanup_after_days).saturating_mul(MILLIS_PER_DAY));
            now.unix_millis() >= due
        })
}

fn kept(
    worktree: &StoredWorktree,
    branch: Option<String>,
    reason: WorktreeKeepReason,
    detail: impl Into<String>,
) -> KeptWorktree {
    KeptWorktree {
        repo: worktree.repo.clone(),
        path: worktree.path.clone(),
        branch,
        reason,
        detail: detail.into(),
    }
}

struct ThreadsSnapshot {
    thread_ids: Vec<ThreadId>,
    has_background_work: bool,
    busy_detail: Option<String>,
    all_archived: bool,
    latest_archived_at: Option<Timestamp>,
    owned_pr_links: Vec<StoredLink>,
}

fn load_threads_snapshot(
    connection: &Connection,
    worktree_id: i64,
    worktree_path: &str,
) -> rusqlite::Result<ThreadsSnapshot> {
    let thread_ids: Vec<ThreadId> = db_worktrees::threads_in(connection, worktree_id)?;
    let mut snapshot = ThreadsSnapshot {
        all_archived: !thread_ids.is_empty(),
        thread_ids: Vec::with_capacity(thread_ids.len()),
        has_background_work: false,
        busy_detail: None,
        latest_archived_at: None,
        owned_pr_links: Vec::new(),
    };
    for thread_id in thread_ids {
        let Some(meta) = db_threads::metadata(connection, &thread_id)? else {
            continue;
        };
        let session = harness_sessions::current_optional(connection, &thread_id)?;
        let mapping = harness_sessions::mapping(connection, &thread_id)?;
        let has_bg = mapping.has_background_work()
            || matches!(
                session.as_ref().map(|s| &s.background_work),
                Some(BackgroundWorkReport::Reported { entries }) if !entries.is_empty()
            );
        if has_bg {
            snapshot.has_background_work = true;
        }
        if snapshot.busy_detail.is_none() {
            if matches!(meta.thread.state, ThreadState::Working) || mapping.is_working() {
                snapshot.busy_detail =
                    Some("a Thread using the Worktree has a Turn running".to_owned());
            } else if matches!(meta.thread.state, ThreadState::WaitingOnUser)
                || mapping.has_open_requests()
            {
                snapshot.busy_detail =
                    Some("a Thread using the Worktree is waiting on the user".to_owned());
            } else if db_terminals::thread_has_running_program(connection, &thread_id)? {
                snapshot.busy_detail =
                    Some("a Thread using the Worktree has a Terminal running a program".to_owned());
            }
        }
        match meta.archived_at {
            Some(at) => {
                snapshot.latest_archived_at = Some(
                    snapshot
                        .latest_archived_at
                        .map_or(at, |current| current.max(at)),
                );
            }
            None => snapshot.all_archived = false,
        }
        for link in links::of_thread(connection, &thread_id)? {
            if link.reference.kind == LinkKind::PullRequest && link.owned_since.is_some() {
                snapshot.owned_pr_links.push(link);
            }
        }
        snapshot.thread_ids.push(thread_id);
    }
    if snapshot.busy_detail.is_none()
        && db_terminals::path_has_running_program(connection, Path::new(worktree_path))?
    {
        snapshot.busy_detail = Some("a Terminal in the Worktree is running a program".to_owned());
    }
    Ok(snapshot)
}

struct OwnedPrEval {
    /// Whether any owned PR is open, not yet fetched (`None`), or `Item::Missing`.
    has_open_or_unknown: bool,
    /// Whether at least one owned PR matching this Worktree's current branch/head is closed/merged.
    has_matching_closed: bool,
    /// Whether at least one owned PR matching this Worktree's current branch/head proves HEAD was
    /// merged.
    has_matching_merged: bool,
    /// References of owned closed/merged PRs that matched and covered this Worktree's HEAD.
    matching_closed_refs: BTreeSet<Reference>,
    /// Commit SHAs and hidden PR refs representing commits present on this Worktree's owned PRs.
    pr_revs: Vec<String>,
}

fn evaluate_owned_prs(
    owned_pr_links: &[StoredLink],
    worktree_repo: Option<&Repository>,
    head: &WorktreeHead,
    git: &git::Git<'_>,
) -> OwnedPrEval {
    let mut eval = OwnedPrEval {
        has_open_or_unknown: false,
        has_matching_closed: false,
        has_matching_merged: false,
        matching_closed_refs: BTreeSet::new(),
        pr_revs: Vec::new(),
    };
    for link in owned_pr_links {
        let same_repo = worktree_repo.is_none_or(|repo| &link.reference.repository == repo);
        let Some(pr) = link.pull_request() else {
            // `None` (not yet polled) or `Item::Missing` (403/404/410) never proves a PR closed.
            eval.has_open_or_unknown = true;
            if same_repo
                && (link.is_linked
                    || link.is_on_branch
                    || is_fork_pr_branch(head.branch.as_deref(), link.reference.number))
            {
                push_pr_refs(&mut eval.pr_revs, link.reference.number, None);
            }
            continue;
        };
        let matches_worktree = same_repo && owned_pr_matches_worktree(link, pr, head);
        if matches_worktree {
            push_pr_refs(
                &mut eval.pr_revs,
                link.reference.number,
                pr.head_sha.as_deref(),
            );
        }
        if pr.is_open() {
            eval.has_open_or_unknown = true;
            continue;
        }
        if !matches_worktree {
            continue;
        }
        let Some(proved_by_head_sha) = pr_head_coverage(link, pr, head, git) else {
            continue;
        };
        eval.has_matching_closed = true;
        eval.matching_closed_refs.insert(link.reference.clone());
        if pr.state == PullRequestState::Merged && proved_by_head_sha {
            eval.has_matching_merged = true;
        }
    }
    eval
}

fn is_fork_pr_branch(current_branch: Option<&str>, number: u64) -> bool {
    current_branch.is_some_and(|branch| branch == format!("pr/{number}"))
}

fn owned_pr_matches_worktree(link: &StoredLink, pr: &PullRequest, head: &WorktreeHead) -> bool {
    match head.branch.as_deref() {
        Some(branch) => {
            pr.head_branch.as_deref() == Some(branch)
                || is_fork_pr_branch(Some(branch), link.reference.number)
                || (pr.head_branch.is_none() && link.is_on_branch)
                || (link.is_linked
                    && head.commit.is_some()
                    && pr.head_sha.as_deref() == head.commit.as_deref())
        }
        None => head.commit.is_some() && pr.head_sha.as_deref() == head.commit.as_deref(),
    }
}

/// Checks whether `head`'s tip commit is included in the closed/merged PR (so the user did not add
/// new commits or amend/rebase onto diverged commits after the PR closed). Returns `Some(true)`
/// when `pr.head_sha` itself proves coverage (allowing squash/rebase merges to delete the local
/// branch), `Some(false)` when covered only via fallback ref or legacy link without `head_sha`,
/// and `None` when not covered.
fn pr_head_coverage(
    link: &StoredLink,
    pr: &PullRequest,
    head: &WorktreeHead,
    git: &git::Git<'_>,
) -> Option<bool> {
    if let Some(pr_sha) = pr.head_sha.as_deref() {
        let hc = head.commit.as_deref()?;
        return (hc == pr_sha || git.is_ancestor(hc, pr_sha)).then_some(true);
    }
    if let Some(pull_ref_sha) = git.commit(&format!(
        "{}{}",
        git::PULL_REF_PREFIX,
        link.reference.number
    )) {
        let hc = head.commit.as_deref()?;
        return (hc == pull_ref_sha || git.is_ancestor(hc, &pull_ref_sha)).then_some(false);
    }
    head.branch.is_some().then_some(false)
}

fn push_pr_refs(out: &mut Vec<String>, number: u64, head_sha: Option<&str>) {
    if let Some(sha) = head_sha {
        out.push(sha.to_owned());
    }
    out.push(format!("{}{number}", git::PULL_REF_PREFIX));
    out.push(format!("refs/pull/{number}/head"));
}
