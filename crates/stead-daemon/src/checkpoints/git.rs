//! Git operations for hidden-ref checkpoints, safe working-tree restore with `pre-rewind`
//! rollback, pull/merge detection, and unified diffs.
//!
//! Every staging and checkout operation uses a private temporary `GIT_INDEX_FILE` so the user's
//! real `.git/index` is never read, locked, or modified, and `.gitignore`d files (such as
//! `.env.local`) are never captured or removed.

use std::collections::BTreeSet;
use std::fmt;
use std::fs::{self, DirBuilder};
use std::io::Write;
use std::os::unix::fs::DirBuilderExt;
use std::path::{Component, Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::time::{Duration, Instant};

use stead_protocol::request::MAX_DIFF_LEN;
use stead_protocol::thread_log::{CheckpointRef, ThreadId, TurnId};

use crate::projects::git::{
    ResolveError, git_command, output_guarded as run_git_output, resolve_repo_with_upgrader,
    run_cancellable,
};
use crate::random;
use crate::upgrade::Upgrader;

/// Hidden ref namespace for Stead's checkpoints (ADR 0008).
pub const CHECKPOINT_REF_PREFIX: &str = "refs/stead/checkpoints/";

/// Maximum JSON-escaped length of a diff patch so the response always fits inside
/// [`MAX_FRAME_LEN`](stead_protocol::codec::MAX_FRAME_LEN) (16 MiB).
const MAX_DIFF_JSON_LEN: usize = 12 * 1024 * 1024;

/// Maximum length of a git command failure message returned or logged.
const MAX_GIT_ERROR_LEN: usize = 512;

/// Maximum wall-clock duration allowed for a `git diff` request.
const DIFF_TIMEOUT: Duration = Duration::from_secs(60);

/// Maximum number of new reflog entries inspected when checking a Turn for `pull`/`merge`.
const MAX_REFLOG_INSPECT: u64 = 256;

/// Resolved git working tree and repository paths for a directory.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WorkTree {
    /// Canonical top-level directory of this git working tree (main checkout or linked worktree).
    pub top_level: PathBuf,
    /// Canonical path of the main repository (matching `projects::git::resolve_repo`). Hidden
    /// checkpoint refs live in this repository's common git dir and survive Worktree removal.
    pub repo: String,
}

/// One workspace snapshot committed into git object storage (optionally pinned to a hidden ref).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CapturedSnapshot {
    /// Canonical path of the repository holding the objects and refs.
    pub repo: String,
    /// Commit OID of the captured snapshot.
    pub commit_oid: String,
    /// `HEAD` commit OID at capture time, or `None` when `HEAD` is unborn.
    pub head_oid: Option<String>,
    /// Number of `HEAD` reflog entries at capture time.
    pub reflog_count: u64,
}

/// Whether a Turn pulled or merged external commits into the working tree.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct TurnGitActivity {
    /// The Turn ran `git pull`.
    pub pulled: bool,
    /// The Turn ran `git merge` or created a merge commit.
    pub merged: bool,
}

/// One hidden-ref update or deletion to apply in a repository.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RefOp {
    /// Point `ref_name` to `oid`.
    Update {
        /// Full ref name under `refs/stead/checkpoints/`.
        ref_name: String,
        /// Commit OID to point the ref at.
        oid: String,
    },
    /// Delete `ref_name` if it exists.
    Delete {
        /// Full ref name under `refs/stead/checkpoints/`.
        ref_name: String,
    },
}

/// A unified diff patch, possibly truncated to fit Steady's frame limit.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DiffPatch {
    /// Unified diff text (`git diff` format).
    pub patch: String,
    /// Whether `patch` was truncated.
    pub truncated: bool,
}

/// Why restoring a checkpoint ref onto a working tree failed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RestoreError {
    /// The target checkpoint ref does not exist in git.
    MissingCheckpoint(String),
    /// Restore failed before modifying any working-tree files (for example, capturing
    /// `pre-rewind` failed).
    PreFlight(String),
    /// Restore failed while modifying files; every file and folder was restored cleanly from
    /// `pre-rewind`.
    RolledBack {
        /// Why the restore failed.
        cause: String,
        /// The `pre-rewind` safety ref used to roll back.
        pre_rewind_ref: CheckpointRef,
    },
    /// Restore failed while modifying files AND restoring from `pre-rewind` also failed.
    RollbackFailed {
        /// Why the restore failed.
        cause: String,
        /// Why rolling back from `pre-rewind` failed.
        rollback_error: String,
        /// The `pre-rewind` safety ref kept in git for manual recovery.
        pre_rewind_ref: CheckpointRef,
    },
}

impl fmt::Display for RestoreError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::MissingCheckpoint(reason) => write!(f, "checkpoint not found: {reason}"),
            Self::PreFlight(reason) => write!(f, "cannot prepare file rewind: {reason}"),
            Self::RolledBack {
                cause,
                pre_rewind_ref,
            } => write!(
                f,
                "file rewind failed ({cause}); restored the workspace from `{}`",
                pre_rewind_ref.as_str()
            ),
            Self::RollbackFailed {
                cause,
                rollback_error,
                pre_rewind_ref,
            } => write!(
                f,
                "file rewind failed ({cause}) and rollback from `{}` also failed ({rollback_error})",
                pre_rewind_ref.as_str()
            ),
        }
    }
}

impl std::error::Error for RestoreError {}

/// The hidden ref for a Turn's `start` checkpoint.
pub fn start_ref(thread_id: &ThreadId, turn_id: &TurnId) -> CheckpointRef {
    CheckpointRef::new(format!(
        "{CHECKPOINT_REF_PREFIX}{thread_id}/{turn_id}/start"
    ))
}

/// The hidden ref for a Turn's `end` checkpoint.
pub fn end_ref(thread_id: &ThreadId, turn_id: &TurnId) -> CheckpointRef {
    CheckpointRef::new(format!("{CHECKPOINT_REF_PREFIX}{thread_id}/{turn_id}/end"))
}

/// The hidden `pre-rewind` safety ref for a Thread.
pub fn pre_rewind_ref(thread_id: &ThreadId) -> CheckpointRef {
    CheckpointRef::new(format!("{CHECKPOINT_REF_PREFIX}{thread_id}/pre-rewind"))
}

/// Temporary hidden ref pinning a pre-prompt start snapshot before `TurnStarted` assigns a Turn id.
pub fn pending_start_ref(thread_id: &ThreadId) -> CheckpointRef {
    CheckpointRef::new(format!("{CHECKPOINT_REF_PREFIX}{thread_id}/pending-start"))
}

/// Temporary hidden ref pinning a Turn-end snapshot before `TurnFinished` commits.
pub fn pending_end_ref(thread_id: &ThreadId) -> CheckpointRef {
    CheckpointRef::new(format!("{CHECKPOINT_REF_PREFIX}{thread_id}/pending-end"))
}

/// Hidden ref prefix covering every checkpoint ref owned by `thread_id`.
pub fn thread_ref_prefix(thread_id: &ThreadId) -> String {
    format!("{CHECKPOINT_REF_PREFIX}{thread_id}/")
}

/// Resolves `dir` to its git working tree root and main repository path, returning `Ok(None)`
/// when `dir` does not exist or is outside a git working tree (including bare repos and `.git`).
pub fn resolve_work_tree(
    dir: &Path,
    upgrader: Option<&Upgrader>,
) -> Result<Option<WorkTree>, String> {
    if !dir.is_dir() {
        return Ok(None);
    }
    let mut command = git_command(None);
    command.env("LC_ALL", "C").arg("-C").arg(dir).args([
        "rev-parse",
        "--show-toplevel",
        "--is-inside-work-tree",
        "--is-bare-repository",
    ]);
    let output = output_guarded(&mut command, upgrader)?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        if stderr.contains("not a git repository") || stderr.contains("must be run in a work tree")
        {
            return Ok(None);
        }
        return Err(git_error("git rev-parse", &output));
    }
    let stdout = String::from_utf8_lossy(&output.stdout);
    let mut lines = stdout.lines();
    let (Some(top), Some(inside), Some(bare)) = (lines.next(), lines.next(), lines.next()) else {
        return Ok(None);
    };
    if bare == "true" || inside != "true" || top.trim().is_empty() {
        return Ok(None);
    }
    let top_level = fs::canonicalize(top)
        .map_err(|error| format!("cannot canonicalize working tree `{top}`: {error}"))?;
    let repo = match resolve_repo_with_upgrader(&top_level, upgrader) {
        Ok(repo) => repo,
        Err(ResolveError::NotAGitRepository) => return Ok(None),
        Err(error) => return Err(error.to_string()),
    };
    Ok(Some(WorkTree { top_level, repo }))
}

/// Stages `dir`'s working tree into a private scratch index (`GIT_INDEX_FILE`), writes a tree,
/// commits it without touching `.git/index` or any user branch, and optionally updates `pin_ref`.
///
/// Returns `Ok(None)` when `dir` is outside a git working tree.
pub fn capture_snapshot(
    dir: &Path,
    pin_ref: Option<&str>,
    message: &str,
    upgrader: Option<&Upgrader>,
) -> Result<Option<CapturedSnapshot>, String> {
    let Some(wt) = resolve_work_tree(dir, upgrader)? else {
        return Ok(None);
    };
    let head_oid = rev_parse_commit(&wt.top_level, "HEAD", upgrader)?;
    let reflog_count = head_reflog_count(&wt.top_level, upgrader);
    let scratch = ScratchIndex::new()?;
    let tree_oid = stage_work_tree(&wt.top_level, &scratch, head_oid.as_deref(), upgrader)?;

    let mut commit_cmd = git_command(None);
    commit_cmd
        .env("LC_ALL", "C")
        .env("GIT_AUTHOR_NAME", "Stead")
        .env("GIT_AUTHOR_EMAIL", "stead@localhost")
        .env("GIT_COMMITTER_NAME", "Stead")
        .env("GIT_COMMITTER_EMAIL", "stead@localhost")
        .arg("-C")
        .arg(&wt.top_level)
        .args(["commit-tree", &tree_oid, "-m", message]);
    let output = output_guarded(&mut commit_cmd, upgrader)?;
    if !output.status.success() {
        return Err(git_error("git commit-tree", &output));
    }
    let commit_oid = String::from_utf8_lossy(&output.stdout).trim().to_owned();
    if commit_oid.is_empty() {
        return Err("`git commit-tree` returned an empty commit id".to_owned());
    }
    if let Some(ref_name) = pin_ref {
        apply_ref_ops(
            &wt.top_level,
            &[RefOp::Update {
                ref_name: ref_name.to_owned(),
                oid: commit_oid.clone(),
            }],
            upgrader,
        )?;
    }
    Ok(Some(CapturedSnapshot {
        repo: wt.repo,
        commit_oid,
        head_oid,
        reflog_count,
    }))
}

/// Applies hidden-ref updates and deletions in `repo` atomically in a single
/// `git update-ref --stdin -z --no-deref` transaction.
pub fn apply_ref_ops(
    repo: &Path,
    ops: &[RefOp],
    upgrader: Option<&Upgrader>,
) -> Result<(), String> {
    if ops.is_empty() {
        return Ok(());
    }
    let mut payload = Vec::new();
    for op in ops {
        match op {
            RefOp::Update { ref_name, oid } => {
                if ref_name.contains('\0') || oid.contains('\0') {
                    return Err("checkpoint ref name or OID contains NUL byte".to_owned());
                }
                payload.extend_from_slice(b"update ");
                payload.extend_from_slice(ref_name.as_bytes());
                payload.push(0);
                payload.extend_from_slice(oid.as_bytes());
                payload.push(0);
                payload.push(0);
            }
            RefOp::Delete { ref_name } => {
                if ref_name.contains('\0') {
                    return Err("checkpoint ref name contains NUL byte".to_owned());
                }
                payload.extend_from_slice(b"delete ");
                payload.extend_from_slice(ref_name.as_bytes());
                payload.push(0);
                payload.push(0);
            }
        }
    }

    let mut command = git_command(None);
    command.env("LC_ALL", "C").arg("-C").arg(repo).args([
        "update-ref",
        "--stdin",
        "-z",
        "--no-deref",
    ]);
    output_guarded_with_stdin(&mut command, "git update-ref", &payload, upgrader)
}

/// Lists every ref in `repo` under `prefix` (for example `refs/stead/checkpoints/<thread-id>/`).
pub fn list_refs(
    repo: &Path,
    prefix: &str,
    upgrader: Option<&Upgrader>,
) -> Result<Vec<String>, String> {
    if !repo.is_dir() {
        return Ok(Vec::new());
    }
    let mut command = git_command(None);
    command.env("LC_ALL", "C").arg("-C").arg(repo).args([
        "for-each-ref",
        "--format=%(refname)",
        prefix,
    ]);
    let output = output_guarded(&mut command, upgrader)?;
    if !output.status.success() {
        return Err(git_error("git for-each-ref", &output));
    }
    Ok(String::from_utf8_lossy(&output.stdout)
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .map(str::to_owned)
        .collect())
}

/// Resolves `ref_name` in `repo` to its commit OID, or `Ok(None)` when the ref does not exist.
pub fn ref_commit(
    repo: &Path,
    ref_name: &str,
    upgrader: Option<&Upgrader>,
) -> Result<Option<String>, String> {
    if !repo.is_dir() {
        return Ok(None);
    }
    rev_parse_commit(repo, ref_name, upgrader)
}

/// Inspects `HEAD` reflog entries (and falls back to first-parent merge commits when the reflog
/// is unavailable or truncated) between Turn start and Turn end to detect whether the Turn pulled
/// or merged external commits.
pub fn detect_turn_activity(
    work_tree: &Path,
    start_head: Option<&str>,
    start_reflog_count: u64,
    end_head: Option<&str>,
    end_reflog_count: u64,
    upgrader: Option<&Upgrader>,
) -> TurnGitActivity {
    let mut activity = TurnGitActivity::default();
    let mut reflog_authoritative = false;
    if end_reflog_count > start_reflog_count {
        let diff = end_reflog_count - start_reflog_count;
        let delta = diff.min(MAX_REFLOG_INSPECT);
        let mut command = git_command(None);
        command.env("LC_ALL", "C").arg("-C").arg(work_tree).args([
            "log",
            "-g",
            "--format=%gs",
            "-n",
            &delta.to_string(),
            "HEAD",
        ]);
        if let Ok(output) = output_guarded(&mut command, upgrader)
            && output.status.success()
        {
            for line in String::from_utf8_lossy(&output.stdout).lines() {
                let entry = classify_reflog_subject(line);
                activity.pulled |= entry.pulled;
                activity.merged |= entry.merged;
            }
            if diff <= MAX_REFLOG_INSPECT {
                reflog_authoritative = true;
            }
        }
    }
    // Commit-graph fallback only when reflog was unavailable/truncated: require `start` to be an
    // ancestor of `end` and inspect `--first-parent --merges` so checkouts and fast-forward pulls
    // of remote branches containing historical PR merge commits aren't mislabelled.
    if !reflog_authoritative
        && !activity.merged
        && let Some(end) = end_head
        && start_head != Some(end)
    {
        let lineage_ok = match start_head {
            Some(start) => is_ancestor(work_tree, start, end, upgrader),
            None => true,
        };
        if lineage_ok {
            let range = match start_head {
                Some(start) => format!("{start}..{end}"),
                None => end.to_owned(),
            };
            let mut command = git_command(None);
            command.env("LC_ALL", "C").arg("-C").arg(work_tree).args([
                "rev-list",
                "--first-parent",
                "--merges",
                "--count",
                &range,
            ]);
            if let Ok(output) = output_guarded(&mut command, upgrader)
                && output.status.success()
            {
                let count: u64 = String::from_utf8_lossy(&output.stdout)
                    .trim()
                    .parse()
                    .unwrap_or(0);
                if count > 0 {
                    activity.merged = true;
                }
            }
        }
    }
    activity
}

fn is_ancestor(
    work_tree: &Path,
    ancestor: &str,
    descendant: &str,
    upgrader: Option<&Upgrader>,
) -> bool {
    let mut command = git_command(None);
    command.env("LC_ALL", "C").arg("-C").arg(work_tree).args([
        "merge-base",
        "--is-ancestor",
        ancestor,
        descendant,
    ]);
    output_guarded(&mut command, upgrader)
        .map(|output| output.status.success())
        .unwrap_or(false)
}

/// Classifies one `HEAD` reflog subject line (`%gs`) for `pull` / `merge` activity.
pub(crate) fn classify_reflog_subject(subject: &str) -> TurnGitActivity {
    let trimmed = subject.trim();
    if trimmed.starts_with("pull:") || trimmed.starts_with("pull ") {
        let merged = trimmed.contains(": Merge made ") || trimmed.contains(": Merge ");
        TurnGitActivity {
            pulled: true,
            merged,
        }
    } else if trimmed.starts_with("merge:")
        || trimmed.starts_with("merge ")
        || trimmed.starts_with("commit (merge):")
    {
        TurnGitActivity {
            pulled: false,
            merged: true,
        }
    } else {
        TurnGitActivity::default()
    }
}

/// Handle returned by a successful [`restore_checkpoint`], holding the `pre-rewind` safety ref
/// and the exact forward restore plan so a subsequent commit refusal rolls back ONLY the paths
/// modified by this restore without deleting unrelated files created concurrently.
#[derive(Debug)]
pub struct AppliedRestore {
    work_tree: PathBuf,
    pre_ref: CheckpointRef,
    pre_tree: String,
    plan: RestorePlan,
    removed_deletes: Vec<PathBuf>,
}

impl AppliedRestore {
    /// The `pre-rewind` safety ref written before modifying working-tree files.
    pub fn pre_rewind_ref(&self) -> &CheckpointRef {
        &self.pre_ref
    }

    /// Reverts only the paths touched by this restore back to `pre-rewind`, preserving any
    /// unrelated files created concurrently.
    pub fn rollback(&self, upgrader: Option<&Upgrader>) -> Result<(), String> {
        rollback_from_plan(
            &self.work_tree,
            &self.pre_tree,
            &self.plan,
            &self.removed_deletes,
            !self.plan.checkout.is_empty(),
            upgrader,
        )
    }
}

/// Captures a `pre-rewind` safety ref, restores `work_tree` to the tree of `target_ref` without
/// touching `.git/index` or ignored files, and restores every modified file and folder from
/// `pre-rewind` on any failure.
pub fn restore_checkpoint(
    work_tree: &Path,
    thread_id: &ThreadId,
    target_ref: &str,
    upgrader: Option<&Upgrader>,
) -> Result<AppliedRestore, RestoreError> {
    restore_with_hooks(
        work_tree,
        thread_id,
        target_ref,
        upgrader,
        |_| Ok(()),
        |_| Ok(()),
    )
}

/// Like [`restore_checkpoint`], invoking `after_modify` right after working-tree files have been
/// updated so Seam 4 tests can inject a mid-rewind failure and verify `pre-rewind` rollback.
#[cfg(feature = "test-support")]
pub fn restore_checkpoint_with_hook<F>(
    work_tree: &Path,
    thread_id: &ThreadId,
    target_ref: &str,
    upgrader: Option<&Upgrader>,
    after_modify: F,
) -> Result<AppliedRestore, RestoreError>
where
    F: FnOnce(&Path) -> Result<(), String>,
{
    restore_with_hooks(
        work_tree,
        thread_id,
        target_ref,
        upgrader,
        |_| Ok(()),
        after_modify,
    )
}

/// Like [`restore_checkpoint`], invoking `before_modify` right after capturing `pre-rewind` and
/// planning the restore (before touching disk) and `after_modify` right after working-tree files
/// have been updated, so Seam 4 tests can inject pre-delete collisions and mid-rewind failures.
#[cfg(feature = "test-support")]
pub fn restore_checkpoint_with_hooks<B, A>(
    work_tree: &Path,
    thread_id: &ThreadId,
    target_ref: &str,
    upgrader: Option<&Upgrader>,
    before_modify: B,
    after_modify: A,
) -> Result<AppliedRestore, RestoreError>
where
    B: FnOnce(&Path) -> Result<(), String>,
    A: FnOnce(&Path) -> Result<(), String>,
{
    restore_with_hooks(
        work_tree,
        thread_id,
        target_ref,
        upgrader,
        before_modify,
        after_modify,
    )
}

fn restore_with_hooks<B, A>(
    work_tree: &Path,
    thread_id: &ThreadId,
    target_ref: &str,
    upgrader: Option<&Upgrader>,
    before_modify: B,
    after_modify: A,
) -> Result<AppliedRestore, RestoreError>
where
    B: FnOnce(&Path) -> Result<(), String>,
    A: FnOnce(&Path) -> Result<(), String>,
{
    let Some(wt) = resolve_work_tree(work_tree, upgrader).map_err(RestoreError::PreFlight)? else {
        return Err(RestoreError::PreFlight(
            "the Thread's directory is not inside a git working tree".to_owned(),
        ));
    };
    let Some(target_tree) =
        rev_parse_tree(&wt.top_level, target_ref, upgrader).map_err(RestoreError::PreFlight)?
    else {
        return Err(RestoreError::MissingCheckpoint(format!(
            "ref `{target_ref}` does not exist"
        )));
    };

    let pre_ref = pre_rewind_ref(thread_id);
    let pre_snap = capture_snapshot(
        &wt.top_level,
        Some(pre_ref.as_str()),
        "stead pre-rewind checkpoint",
        upgrader,
    )
    .map_err(RestoreError::PreFlight)?
    .ok_or_else(|| {
        RestoreError::PreFlight(
            "could not capture pre-rewind snapshot: not a git working tree".to_owned(),
        )
    })?;
    let pre_tree = rev_parse_tree(&wt.top_level, &pre_snap.commit_oid, upgrader)
        .map_err(RestoreError::PreFlight)?
        .ok_or_else(|| {
            RestoreError::PreFlight("could not resolve pre-rewind tree object".to_owned())
        })?;

    let plan = diff_trees_for_restore(&wt.top_level, &pre_tree, &target_tree, upgrader)
        .map_err(RestoreError::PreFlight)?;

    let mut removed_deletes = Vec::new();
    let mut checked_out = false;
    let apply_result = (|| -> Result<(), String> {
        before_modify(&wt.top_level)?;
        remove_paths(&wt.top_level, &plan.delete, &mut removed_deletes)?;
        if !plan.checkout.is_empty() {
            ensure_checkout_paths_safe(&wt.top_level, &plan.checkout, &plan.added)?;
            checked_out = true;
            checkout_tree_paths(&wt.top_level, &target_tree, &plan.checkout, upgrader)?;
        }
        after_modify(&wt.top_level)?;
        Ok(())
    })();

    match apply_result {
        Ok(()) => Ok(AppliedRestore {
            work_tree: wt.top_level,
            pre_ref,
            pre_tree,
            plan,
            removed_deletes,
        }),
        Err(cause) => {
            match rollback_from_plan(
                &wt.top_level,
                &pre_tree,
                &plan,
                &removed_deletes,
                checked_out,
                upgrader,
            ) {
                Ok(()) => Err(RestoreError::RolledBack {
                    cause,
                    pre_rewind_ref: pre_ref,
                }),
                Err(rollback_error) => Err(RestoreError::RollbackFailed {
                    cause,
                    rollback_error,
                    pre_rewind_ref: pre_ref,
                }),
            }
        }
    }
}

/// Computes a unified diff between two refs or commit OIDs (`from_ref` -> `to_ref`) in `repo`.
pub fn diff_refs(
    repo: &Path,
    from_ref: &str,
    to_ref: &str,
    ignore_whitespace: bool,
    upgrader: Option<&Upgrader>,
    is_stopping: &dyn Fn() -> bool,
) -> Result<DiffPatch, String> {
    let from_oid = rev_parse_commit(repo, from_ref, upgrader)?
        .ok_or_else(|| format!("ref `{from_ref}` does not exist"))?;
    let to_oid = rev_parse_commit(repo, to_ref, upgrader)?
        .ok_or_else(|| format!("ref `{to_ref}` does not exist"))?;
    let mut command = diff_command(repo, ignore_whitespace);
    command.args([from_oid.as_str(), to_oid.as_str(), "--"]);
    let bytes = run_diff(command, upgrader, is_stopping)?;
    Ok(truncate_patch(bytes))
}

/// Computes a unified diff of all uncommitted changes in `work_tree` (staged, unstaged, and
/// untracked non-ignored files compared against `HEAD`, or the empty tree on unborn `HEAD`)
/// without touching `.git/index`.
pub fn diff_uncommitted(
    work_tree: &Path,
    ignore_whitespace: bool,
    upgrader: Option<&Upgrader>,
    is_stopping: &dyn Fn() -> bool,
) -> Result<DiffPatch, String> {
    let Some(wt) = resolve_work_tree(work_tree, upgrader)? else {
        return Err("the Thread's directory is not inside a git working tree".to_owned());
    };
    let head_oid = rev_parse_commit(&wt.top_level, "HEAD", upgrader)?;
    let scratch = ScratchIndex::new()?;
    let base_tree = match head_oid.as_deref() {
        Some(head) => {
            stage_into_scratch(&wt.top_level, &scratch, Some(head), upgrader)?;
            head.to_owned()
        }
        None => {
            let empty = empty_tree_oid(&wt.top_level, upgrader)?;
            stage_into_scratch(&wt.top_level, &scratch, None, upgrader)?;
            empty
        }
    };
    let mut command = diff_command(&wt.top_level, ignore_whitespace);
    command
        .env("GIT_INDEX_FILE", scratch.path())
        .args(["--cached", &base_tree, "--"]);
    let bytes = run_diff(command, upgrader, is_stopping)?;
    Ok(truncate_patch(bytes))
}

/// Computes a unified diff of the current branch (including uncommitted non-ignored changes)
/// against `base_override`, or an auto-detected base ref when `None`, from their merge-base.
///
/// Returns `(resolved_base_ref, patch)`.
pub fn diff_branch(
    work_tree: &Path,
    base_override: Option<&str>,
    ignore_whitespace: bool,
    upgrader: Option<&Upgrader>,
    is_stopping: &dyn Fn() -> bool,
) -> Result<(String, DiffPatch), String> {
    let Some(wt) = resolve_work_tree(work_tree, upgrader)? else {
        return Err("the Thread's directory is not inside a git working tree".to_owned());
    };
    let (base_ref, base_oid) = match base_override.map(str::trim).filter(|b| !b.is_empty()) {
        Some(explicit) => {
            let Some(oid) = rev_parse_commit(&wt.top_level, explicit, upgrader)? else {
                return Err(format!("base ref `{explicit}` does not exist"));
            };
            (explicit.to_owned(), oid)
        }
        None => detect_base_ref(&wt.top_level, upgrader)?,
    };
    let head_oid = rev_parse_commit(&wt.top_level, "HEAD", upgrader)?;
    let compare_base = match head_oid.as_deref() {
        Some(head) => {
            merge_base(&wt.top_level, &base_oid, head, upgrader).unwrap_or_else(|| base_oid.clone())
        }
        None => base_oid,
    };
    let scratch = ScratchIndex::new()?;
    stage_into_scratch(&wt.top_level, &scratch, head_oid.as_deref(), upgrader)?;
    let mut command = diff_command(&wt.top_level, ignore_whitespace);
    command
        .env("GIT_INDEX_FILE", scratch.path())
        .args(["--cached", &compare_base, "--"]);
    let bytes = run_diff(command, upgrader, is_stopping)?;
    Ok((base_ref, truncate_patch(bytes)))
}

/// Plan of filesystem changes to transition from `pre_tree` to `target_tree`.
#[derive(Debug)]
struct RestorePlan {
    /// Non-ignored paths present in `pre_tree` that are absent in `target_tree`.
    delete: Vec<PathBuf>,
    /// Paths present in `target_tree` that are absent in `pre_tree`.
    added: Vec<PathBuf>,
    /// All paths in `target_tree` that must be checked out (`added` + modified/typechanged).
    checkout: Vec<PathBuf>,
    /// All paths in `pre_tree` that must be checked out on rollback (`delete` + modified/typechanged).
    restore_from_pre: Vec<PathBuf>,
}

/// Diffs two tree OIDs using `git diff-tree -r -z --no-renames --raw`, skipping submodule gitlinks.
fn diff_trees_for_restore(
    work_tree: &Path,
    pre_tree: &str,
    target_tree: &str,
    upgrader: Option<&Upgrader>,
) -> Result<RestorePlan, String> {
    let mut command = git_command(None);
    command.env("LC_ALL", "C").arg("-C").arg(work_tree).args([
        "diff-tree",
        "-r",
        "-z",
        "--no-renames",
        "--raw",
        pre_tree,
        target_tree,
    ]);
    let output = output_guarded(&mut command, upgrader)?;
    if !output.status.success() {
        return Err(git_error("git diff-tree", &output));
    }
    parse_diff_tree_raw(&output.stdout)
}

fn parse_diff_tree_raw(bytes: &[u8]) -> Result<RestorePlan, String> {
    let mut delete = Vec::new();
    let mut added = Vec::new();
    let mut checkout = Vec::new();
    let mut restore_from_pre = Vec::new();

    let mut fields = bytes.split(|&b| b == 0);
    while let Some(meta) = fields.next() {
        if meta.is_empty() {
            continue;
        }
        let Some(raw_path) = fields.next() else {
            return Err("unexpected truncated `git diff-tree` record".to_owned());
        };
        let meta_str = std::str::from_utf8(meta)
            .map_err(|_| "non-UTF-8 metadata from `git diff-tree`".to_owned())?;
        let meta_str = meta_str.strip_prefix(':').unwrap_or(meta_str);
        let mut parts = meta_str.split_whitespace();
        let (Some(old_mode), Some(new_mode), Some(_old_oid), Some(_new_oid), Some(status)) = (
            parts.next(),
            parts.next(),
            parts.next(),
            parts.next(),
            parts.next(),
        ) else {
            return Err(format!("malformed `git diff-tree` metadata `{meta_str}`"));
        };
        // Never touch submodule gitlinks during working-tree file restore.
        if old_mode == "160000" || new_mode == "160000" {
            continue;
        }
        let path_str = std::str::from_utf8(raw_path)
            .map_err(|_| "non-UTF-8 path in git checkpoint tree".to_owned())?;
        let rel = validate_rel_path(path_str)?;
        match status.as_bytes().first().copied() {
            Some(b'D') => {
                delete.push(rel.clone());
                restore_from_pre.push(rel);
            }
            Some(b'A') => {
                added.push(rel.clone());
                checkout.push(rel);
            }
            Some(b'M' | b'T') => {
                checkout.push(rel.clone());
                restore_from_pre.push(rel);
            }
            _ => {}
        }
    }
    Ok(RestorePlan {
        delete,
        added,
        checkout,
        restore_from_pre,
    })
}

fn validate_rel_path(raw: &str) -> Result<PathBuf, String> {
    let path = Path::new(raw);
    if raw.is_empty() || path.is_absolute() {
        return Err(format!("unsafe checkpoint path `{raw}`"));
    }
    for comp in path.components() {
        match comp {
            Component::Normal(part) if part != ".git" => {}
            _ => return Err(format!("unsafe checkpoint path `{raw}`")),
        }
    }
    Ok(path.to_path_buf())
}

fn remove_paths(
    work_tree: &Path,
    paths: &[PathBuf],
    removed: &mut Vec<PathBuf>,
) -> Result<(), String> {
    // Validate every path before unlinking anything so an unexpected directory does not leave
    // earlier deletions on disk or get handed back to rollback checkout.
    for rel in paths {
        let full = work_tree.join(rel);
        match fs::symlink_metadata(&full) {
            Ok(meta) if meta.file_type().is_dir() => {
                return Err(format!(
                    "expected file at `{}`, found directory",
                    rel.display()
                ));
            }
            Ok(_) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => {
                return Err(format!("cannot inspect `{}`: {error}", rel.display()));
            }
        }
    }
    for rel in paths {
        let full = work_tree.join(rel);
        match fs::symlink_metadata(&full) {
            Ok(meta) if meta.file_type().is_dir() => {
                return Err(format!(
                    "expected file at `{}`, found directory",
                    rel.display()
                ));
            }
            Ok(_) => {
                fs::remove_file(&full)
                    .map_err(|error| format!("cannot remove `{}`: {error}", rel.display()))?;
                removed.push(rel.clone());
                prune_empty_parents(work_tree, full.parent());
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => {
                return Err(format!("cannot inspect `{}`: {error}", rel.display()));
            }
        }
    }
    Ok(())
}

fn prune_empty_parents(work_tree: &Path, mut dir: Option<&Path>) {
    while let Some(current) = dir {
        if current == work_tree || !current.starts_with(work_tree) {
            break;
        }
        if fs::remove_dir(current).is_err() {
            break;
        }
        dir = current.parent();
    }
}

fn checkout_tree_paths(
    work_tree: &Path,
    tree_oid: &str,
    paths: &[PathBuf],
    upgrader: Option<&Upgrader>,
) -> Result<(), String> {
    let scratch = ScratchIndex::new()?;
    let mut read_tree = git_command(None);
    read_tree
        .env("LC_ALL", "C")
        .env("GIT_INDEX_FILE", scratch.path())
        .arg("-C")
        .arg(work_tree)
        .args(["read-tree", tree_oid]);
    let output = output_guarded(&mut read_tree, upgrader)?;
    if !output.status.success() {
        return Err(git_error("git read-tree", &output));
    }

    let mut payload = Vec::new();
    for rel in paths {
        let text = rel
            .to_str()
            .ok_or_else(|| format!("non-UTF-8 path `{}`", rel.display()))?;
        payload.extend_from_slice(text.as_bytes());
        payload.push(0);
    }

    let mut checkout = git_command(None);
    checkout
        .env("LC_ALL", "C")
        .env("GIT_INDEX_FILE", scratch.path())
        .arg("-C")
        .arg(work_tree)
        .args(["checkout-index", "--force", "--stdin", "-z"]);
    output_guarded_with_stdin(&mut checkout, "git checkout-index", &payload, upgrader)
}

fn remove_paths_best_effort(work_tree: &Path, paths: &[PathBuf]) -> Result<(), String> {
    let mut first_error = None;
    for rel in paths {
        let full = work_tree.join(rel);
        match fs::symlink_metadata(&full) {
            Ok(meta) if meta.file_type().is_dir() => {
                // During partial-restore rollback, a path in `plan.added` may still be the
                // pre-rewind directory if forward restore failed before replacing it.
            }
            Ok(_) => {
                if let Err(error) = fs::remove_file(&full) {
                    if first_error.is_none() {
                        first_error = Some(format!(
                            "cannot remove `{}` during rollback: {error}",
                            rel.display()
                        ));
                    }
                } else {
                    prune_empty_parents(work_tree, full.parent());
                }
            }
            Err(error)
                if matches!(
                    error.kind(),
                    std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory
                ) => {}
            Err(error) => {
                if first_error.is_none() {
                    first_error = Some(format!(
                        "cannot inspect `{}` during rollback: {error}",
                        rel.display()
                    ));
                }
            }
        }
    }
    match first_error {
        Some(error) => Err(error),
        None => Ok(()),
    }
}

/// Ensures `git checkout-index --force` will not overwrite or recursively delete ignored (or
/// concurrently created) files on `dir <-> file` swaps or `plan.added` paths that have no backup
/// in `pre-rewind` (ADR 0008). Validates every path before removing any empty directories.
fn ensure_checkout_paths_safe(
    work_tree: &Path,
    paths: &[PathBuf],
    added: &[PathBuf],
) -> Result<(), String> {
    let added_set: BTreeSet<&Path> = added.iter().map(PathBuf::as_path).collect();
    let mut empty_dirs_to_remove = Vec::new();

    for rel in paths {
        for anc in rel.ancestors().skip(1) {
            if anc.as_os_str().is_empty() {
                break;
            }
            let full_anc = work_tree.join(anc);
            match fs::symlink_metadata(&full_anc) {
                Ok(meta) if !meta.file_type().is_dir() => {
                    return Err(format!(
                        "cannot restore `{}`: `{}` exists as a non-directory (such as an ignored file)",
                        rel.display(),
                        anc.display(),
                    ));
                }
                Ok(_) => {}
                Err(error)
                    if matches!(
                        error.kind(),
                        std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory
                    ) => {}
                Err(error) => {
                    return Err(format!("cannot inspect `{}`: {error}", anc.display()));
                }
            }
        }

        let full = work_tree.join(rel);
        match fs::symlink_metadata(&full) {
            Ok(meta) if meta.file_type().is_dir() => {
                if dir_contains_non_dir(&full).map_err(|error| {
                    format!("cannot inspect directory `{}`: {error}", rel.display())
                })? {
                    return Err(format!(
                        "cannot replace directory `{}` with a file because it still contains files (such as ignored files)",
                        rel.display(),
                    ));
                }
                empty_dirs_to_remove.push((rel, full));
            }
            Ok(_) if added_set.contains(rel.as_path()) => {
                return Err(format!(
                    "cannot restore `{}`: an ignored or untracked file already exists there",
                    rel.display(),
                ));
            }
            Ok(_) => {}
            Err(error)
                if matches!(
                    error.kind(),
                    std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory
                ) => {}
            Err(error) => {
                return Err(format!("cannot inspect `{}`: {error}", rel.display()));
            }
        }
    }

    for (rel, full) in empty_dirs_to_remove {
        fs::remove_dir_all(&full).map_err(|error| {
            format!("cannot remove empty directory `{}`: {error}", rel.display())
        })?;
    }
    Ok(())
}

fn dir_contains_non_dir(dir: &Path) -> std::io::Result<bool> {
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let file_type = entry.file_type()?;
        if !file_type.is_dir() || dir_contains_non_dir(&entry.path())? {
            return Ok(true);
        }
    }
    Ok(false)
}

fn rollback_from_plan(
    work_tree: &Path,
    pre_tree: &str,
    plan: &RestorePlan,
    removed_deletes: &[PathBuf],
    checked_out: bool,
    upgrader: Option<&Upgrader>,
) -> Result<(), String> {
    if !checked_out {
        // Pre-checkout refusal (or delete-only restore): `checkout_tree_paths` never ran, so
        // `plan.added` may hold pre-existing ignored files and `M`/`T` paths were untouched;
        // only restore the `plan.delete` paths that `remove_paths` actually removed.
        if !removed_deletes.is_empty() {
            ensure_checkout_paths_safe(work_tree, removed_deletes, &[])?;
            checkout_tree_paths(work_tree, pre_tree, removed_deletes, upgrader)?;
        }
        return Ok(());
    }
    let remove_err = remove_paths_best_effort(work_tree, &plan.added).err();
    let restore_res = if plan.restore_from_pre.is_empty() {
        Ok(())
    } else {
        ensure_checkout_paths_safe(work_tree, &plan.restore_from_pre, &[]).and_then(|()| {
            checkout_tree_paths(work_tree, pre_tree, &plan.restore_from_pre, upgrader)
        })
    };
    restore_res.and(match remove_err {
        Some(error) => Err(error),
        None => Ok(()),
    })
}

/// Private temporary directory holding a single scratch index file, removed on drop.
struct ScratchIndex {
    dir: PathBuf,
    index: PathBuf,
}

impl ScratchIndex {
    fn new() -> Result<Self, String> {
        let id = random::uuid().map_err(|error| format!("cannot generate scratch id: {error}"))?;
        let dir = std::env::temp_dir().join(format!("stead-checkpoint-{id}"));
        let mut builder = DirBuilder::new();
        builder.recursive(true).mode(0o700);
        builder
            .create(&dir)
            .map_err(|error| format!("cannot create scratch index dir: {error}"))?;
        let index = dir.join("index");
        Ok(Self { dir, index })
    }

    fn path(&self) -> &Path {
        &self.index
    }
}

impl Drop for ScratchIndex {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.dir);
    }
}

fn stage_into_scratch(
    work_tree: &Path,
    scratch: &ScratchIndex,
    head_oid: Option<&str>,
    upgrader: Option<&Upgrader>,
) -> Result<(), String> {
    let mut read_tree = git_command(None);
    read_tree
        .env("LC_ALL", "C")
        .env("GIT_INDEX_FILE", scratch.path())
        .arg("-C")
        .arg(work_tree);
    match head_oid {
        Some(head) => read_tree.args(["read-tree", head]),
        None => read_tree.args(["read-tree", "--empty"]),
    };
    let output = output_guarded(&mut read_tree, upgrader)?;
    if !output.status.success() {
        return Err(git_error("git read-tree", &output));
    }

    let mut add = git_command(None);
    add.env("LC_ALL", "C")
        .env("GIT_INDEX_FILE", scratch.path())
        .arg("-C")
        .arg(work_tree)
        .args(["add", "-A"]);
    let output = output_guarded(&mut add, upgrader)?;
    if !output.status.success() {
        return Err(git_error("git add", &output));
    }
    Ok(())
}

fn stage_work_tree(
    work_tree: &Path,
    scratch: &ScratchIndex,
    head_oid: Option<&str>,
    upgrader: Option<&Upgrader>,
) -> Result<String, String> {
    stage_into_scratch(work_tree, scratch, head_oid, upgrader)?;
    let mut write_tree = git_command(None);
    write_tree
        .env("LC_ALL", "C")
        .env("GIT_INDEX_FILE", scratch.path())
        .arg("-C")
        .arg(work_tree)
        .arg("write-tree");
    let output = output_guarded(&mut write_tree, upgrader)?;
    if !output.status.success() {
        return Err(git_error("git write-tree", &output));
    }
    let tree = String::from_utf8_lossy(&output.stdout).trim().to_owned();
    if tree.is_empty() {
        return Err("`git write-tree` returned an empty tree id".to_owned());
    }
    Ok(tree)
}

fn empty_tree_oid(work_tree: &Path, upgrader: Option<&Upgrader>) -> Result<String, String> {
    let mut command = git_command(None);
    command.env("LC_ALL", "C").arg("-C").arg(work_tree).args([
        "hash-object",
        "-t",
        "tree",
        "/dev/null",
    ]);
    let output = output_guarded(&mut command, upgrader)?;
    if !output.status.success() {
        return Err(git_error("git hash-object", &output));
    }
    Ok(String::from_utf8_lossy(&output.stdout).trim().to_owned())
}

fn rev_parse_commit(
    dir: &Path,
    rev: &str,
    upgrader: Option<&Upgrader>,
) -> Result<Option<String>, String> {
    let spec = format!("{rev}^{{commit}}");
    rev_parse_object(dir, &spec, upgrader)
}

fn rev_parse_tree(
    dir: &Path,
    rev: &str,
    upgrader: Option<&Upgrader>,
) -> Result<Option<String>, String> {
    let spec = format!("{rev}^{{tree}}");
    rev_parse_object(dir, &spec, upgrader)
}

fn rev_parse_object(
    dir: &Path,
    spec: &str,
    upgrader: Option<&Upgrader>,
) -> Result<Option<String>, String> {
    let mut command = git_command(None);
    command.env("LC_ALL", "C").arg("-C").arg(dir).args([
        "rev-parse",
        "--verify",
        "--quiet",
        "--end-of-options",
        spec,
    ]);
    let output = output_guarded(&mut command, upgrader)?;
    if !output.status.success() {
        return Ok(None);
    }
    let oid = String::from_utf8_lossy(&output.stdout).trim().to_owned();
    Ok((!oid.is_empty()).then_some(oid))
}

fn head_reflog_count(work_tree: &Path, upgrader: Option<&Upgrader>) -> u64 {
    let mut command = git_command(None);
    command
        .env("LC_ALL", "C")
        .arg("-C")
        .arg(work_tree)
        .args(["rev-list", "-g", "--count", "HEAD"]);
    output_guarded(&mut command, upgrader)
        .ok()
        .filter(|output| output.status.success())
        .and_then(|output| {
            String::from_utf8_lossy(&output.stdout)
                .trim()
                .parse::<u64>()
                .ok()
        })
        .unwrap_or(0)
}

fn detect_base_ref(
    work_tree: &Path,
    upgrader: Option<&Upgrader>,
) -> Result<(String, String), String> {
    // 1. Remote default branch (`refs/remotes/origin/HEAD`).
    let mut sym = git_command(None);
    sym.env("LC_ALL", "C").arg("-C").arg(work_tree).args([
        "symbolic-ref",
        "--quiet",
        "refs/remotes/origin/HEAD",
    ]);
    if let Ok(output) = output_guarded(&mut sym, upgrader)
        && output.status.success()
    {
        let raw = String::from_utf8_lossy(&output.stdout).trim().to_owned();
        let short = raw.strip_prefix("refs/remotes/").unwrap_or(&raw);
        if !short.is_empty()
            && let Some(oid) = rev_parse_commit(work_tree, short, upgrader)?
        {
            return Ok((short.to_owned(), oid));
        }
    }

    // 2. Common remote and local default branches (checked before `@{upstream}` so a pushed
    //    feature branch tracking `origin/<feat>` diffs against `origin/main` rather than itself).
    for candidate in ["origin/main", "origin/master", "main", "master"] {
        if let Some(oid) = rev_parse_commit(work_tree, candidate, upgrader)? {
            return Ok((candidate.to_owned(), oid));
        }
    }

    // 3. Fallback: tracked upstream branch (`@{upstream}`) for repos using another default name.
    let mut upstream = git_command(None);
    upstream.env("LC_ALL", "C").arg("-C").arg(work_tree).args([
        "rev-parse",
        "--abbrev-ref",
        "--symbolic-full-name",
        "@{upstream}",
    ]);
    if let Ok(output) = output_guarded(&mut upstream, upgrader)
        && output.status.success()
    {
        let raw = String::from_utf8_lossy(&output.stdout).trim().to_owned();
        let short = raw.strip_prefix("refs/remotes/").unwrap_or(&raw);
        if !short.is_empty()
            && let Some(oid) = rev_parse_commit(work_tree, short, upgrader)?
        {
            return Ok((short.to_owned(), oid));
        }
    }

    Err(
        "could not determine a base ref for this branch; pass `base` explicitly to `thread_diff`"
            .to_owned(),
    )
}

fn merge_base(
    work_tree: &Path,
    base: &str,
    head: &str,
    upgrader: Option<&Upgrader>,
) -> Option<String> {
    let mut command = git_command(None);
    command
        .env("LC_ALL", "C")
        .arg("-C")
        .arg(work_tree)
        .args(["merge-base", base, head]);
    let output = output_guarded(&mut command, upgrader).ok()?;
    if !output.status.success() {
        return None;
    }
    let oid = String::from_utf8_lossy(&output.stdout).trim().to_owned();
    (!oid.is_empty()).then_some(oid)
}

fn diff_command(dir: &Path, ignore_whitespace: bool) -> Command {
    let mut command = git_command(None);
    command
        .env("LC_ALL", "C")
        .args([
            "-c",
            "diff.noprefix=false",
            "-c",
            "diff.mnemonicPrefix=false",
            "-c",
            "color.diff=never",
            "-C",
        ])
        .arg(dir)
        .args(["diff", "--no-ext-diff", "--no-textconv"]);
    if ignore_whitespace {
        command.arg("--ignore-all-space");
    }
    command
}

fn run_diff(
    command: Command,
    upgrader: Option<&Upgrader>,
    is_stopping: &dyn Fn() -> bool,
) -> Result<Vec<u8>, String> {
    let deadline = Some(Instant::now() + DIFF_TIMEOUT);
    run_cancellable(command, "git diff", deadline, true, upgrader, is_stopping)
}

/// Truncates a raw diff patch so it stays within both [`MAX_DIFF_LEN`] and [`MAX_DIFF_JSON_LEN`].
pub(crate) fn truncate_patch(bytes: Vec<u8>) -> DiffPatch {
    let mut text = String::from_utf8_lossy(&bytes).into_owned();
    let mut truncated = false;
    if text.len() > MAX_DIFF_LEN {
        let cut = text.floor_char_boundary(MAX_DIFF_LEN);
        text.truncate(cut);
        truncated = true;
    }
    // Also guard against JSON-escaped expansion exceeding the 16 MiB wire frame cap.
    let mut escaped_len = 0usize;
    let mut json_cut = None;
    for (idx, ch) in text.char_indices() {
        escaped_len += json_escaped_char_len(ch);
        if escaped_len > MAX_DIFF_JSON_LEN {
            json_cut = Some(idx);
            break;
        }
    }
    if let Some(cut) = json_cut {
        text.truncate(cut);
        truncated = true;
    }
    if truncated && let Some(last_nl) = text.rfind('\n') {
        text.truncate(last_nl + 1);
    }
    DiffPatch {
        patch: text,
        truncated,
    }
}

fn json_escaped_char_len(ch: char) -> usize {
    match ch {
        '"' | '\\' | '\x08' | '\x0c' | '\n' | '\r' | '\t' => 2,
        c if (c as u32) < 0x20 => 6,
        c => c.len_utf8(),
    }
}

fn output_guarded(command: &mut Command, upgrader: Option<&Upgrader>) -> Result<Output, String> {
    run_git_output(command, upgrader).map_err(|error| format!("cannot run `git`: {error}"))
}

fn output_guarded_with_stdin(
    command: &mut Command,
    label: &str,
    payload: &[u8],
    upgrader: Option<&Upgrader>,
) -> Result<(), String> {
    command
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = {
        let _guard = upgrader.map(Upgrader::hold_off);
        command
            .spawn()
            .map_err(|error| format!("cannot run `{label}`: {error}"))?
    };
    let mut stdin = child.stdin.take().expect("stdin is piped");
    let output = std::thread::scope(|scope| {
        let writer = scope.spawn(move || stdin.write_all(payload));
        let output = child.wait_with_output();
        let _ = writer.join();
        output
    })
    .map_err(|error| format!("`{label}` failed: {error}"))?;
    if !output.status.success() {
        return Err(git_error(label, &output));
    }
    Ok(())
}

fn git_error(label: &str, output: &Output) -> String {
    let stderr = String::from_utf8_lossy(&output.stderr);
    let trimmed = stderr.trim();
    if trimmed.is_empty() {
        format!("`{label}` failed with {}", output.status)
    } else {
        let mut message = trimmed.replace('\n', "; ");
        if message.len() > MAX_GIT_ERROR_LEN {
            message.truncate(message.floor_char_boundary(MAX_GIT_ERROR_LEN));
            message.push('…');
        }
        format!("`{label}` failed: {message}")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classifies_reflog_subjects_for_pull_and_merge() {
        assert_eq!(
            classify_reflog_subject("commit: fix bug"),
            TurnGitActivity {
                pulled: false,
                merged: false,
            }
        );
        assert_eq!(
            classify_reflog_subject("pull --ff-only: Fast-forward"),
            TurnGitActivity {
                pulled: true,
                merged: false,
            }
        );
        assert_eq!(
            classify_reflog_subject("pull -q --rebase (finish): returning to refs/heads/main"),
            TurnGitActivity {
                pulled: true,
                merged: false,
            }
        );
        assert_eq!(
            classify_reflog_subject("pull --no-rebase: Merge made by the 'ort' strategy."),
            TurnGitActivity {
                pulled: true,
                merged: true,
            }
        );
        assert_eq!(
            classify_reflog_subject("merge feat: Fast-forward"),
            TurnGitActivity {
                pulled: false,
                merged: true,
            }
        );
        assert_eq!(
            classify_reflog_subject("merge main: Merge made by the 'ort' strategy."),
            TurnGitActivity {
                pulled: false,
                merged: true,
            }
        );
        assert_eq!(
            classify_reflog_subject("commit (merge): Merge branch 'main'"),
            TurnGitActivity {
                pulled: false,
                merged: true,
            }
        );
    }

    #[test]
    fn truncates_oversized_patch_on_line_boundary() {
        let mut big = String::with_capacity(MAX_DIFF_LEN + 64);
        while big.len() <= MAX_DIFF_LEN + 32 {
            big.push_str("+0123456789abcdef\n");
        }
        let patch = truncate_patch(big.into_bytes());
        assert!(patch.truncated);
        assert!(patch.patch.len() <= MAX_DIFF_LEN);
        assert!(patch.patch.ends_with('\n'));
    }
}
