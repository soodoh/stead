//! Seam 4 git-backed tests on real temp repositories and Seam 1 end-to-end tests against a real
//! Steady for hidden-ref checkpoints, file-inclusive Rewind with `pre-rewind` safety rollback,
//! shared-workspace refusal, Fork ref retention, and all four unified diff views.

mod common;

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;

use common::claude::{FakeClaude, Follower, outcomes, says, shape};
use common::{Home, outcome, wait_for};
use serde_json::json;
use stead_client::Client;
use stead_daemon::checkpoints::git::{
    RefOp, RestoreError, TurnGitActivity, apply_ref_ops, capture_snapshot, detect_turn_activity,
    diff_branch, diff_refs, diff_uncommitted, end_ref, list_refs, pending_end_ref,
    pending_start_ref, pre_rewind_ref, ref_commit, resolve_work_tree, restore_checkpoint,
    restore_checkpoint_with_hook, restore_checkpoint_with_hooks, start_ref,
};
use stead_daemon::checkpoints::{cleanup_thread_refs, sync_unsynced_refs};
use stead_daemon::database::checkpoints::{
    self as db_checkpoints, NewTurnStart, PendingStart, TurnEndUpdate,
};
use stead_daemon::database::holders::{
    self as db_holders, Holder, HolderKind, HolderOwner, HolderState,
};
use stead_daemon::database::threads as db_threads;
use stead_daemon::serve::Options;
use stead_daemon::session::SteadyRequests;
use stead_fake_harness::{Action, ApprovalSpec, Scenario, TurnSpec};
use stead_holder::paths::{HolderId, HolderPaths};
use stead_protocol::Timestamp;
use stead_protocol::request::{
    DiffRange, DiffTurnLabel, DiffTurnLabelKind, ErrorCode, FollowUp, Outcome, RequestBody,
    ResponseBody, RewindMode,
};
use stead_protocol::thread::{Thread, WorkspaceStrategy};
use stead_protocol::thread_log::{
    ApprovalOptionId, CheckpointRef, HarnessRequestId, Item, ItemKind, ThreadId, TurnId,
    TurnOutcome,
};

/// Scratch directory holding real temp git repos, cleaned up on drop.
struct TempGit {
    dir: PathBuf,
}

impl TempGit {
    fn new() -> Self {
        let dir = std::env::temp_dir().join(format!(
            "stead-checkpoints-test-{}",
            stead_daemon::random::uuid().unwrap()
        ));
        fs::create_dir_all(&dir).unwrap();
        Self { dir }
    }

    fn path(&self, name: &str) -> PathBuf {
        self.dir.join(name)
    }

    fn init_repo(&self, name: &str) -> PathBuf {
        let repo = self.path(name);
        fs::create_dir_all(&repo).unwrap();
        git(&repo, &["init", "-b", "main"]);
        git(&repo, &["config", "user.email", "test@stead.example"]);
        git(&repo, &["config", "user.name", "Stead Test"]);
        fs::write(repo.join(".gitignore"), ".env.local\nignored_dir/\n").unwrap();
        fs::write(repo.join("tracked.txt"), "line 1\nline 2\n").unwrap();
        git(&repo, &["add", ".gitignore", "tracked.txt"]);
        git(&repo, &["commit", "-m", "initial commit"]);
        fs::canonicalize(&repo).unwrap()
    }
}

impl Drop for TempGit {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.dir);
    }
}

fn git(dir: &Path, args: &[&str]) -> String {
    let output = Command::new("git")
        .args(["-c", "commit.gpgsign=false"])
        .arg("-C")
        .arg(dir)
        .args(args)
        .env("GIT_TERMINAL_PROMPT", "0")
        .output()
        .expect("git runs");
    assert!(
        output.status.success(),
        "git {args:?} failed in {}:\nstdout: {}\nstderr: {}",
        dir.display(),
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr),
    );
    String::from_utf8_lossy(&output.stdout)
        .trim_end()
        .to_owned()
}

fn options(home: &Home) -> Options {
    Options {
        requests: Arc::new(SteadyRequests),
        ..home.options()
    }
}

fn result(client: &Client, body: RequestBody) -> ResponseBody {
    let request = client.request(body);
    match outcome(client, request) {
        Outcome::Result(res) => res,
        Outcome::Error(err) => panic!("request failed: {err:?}"),
    }
}

fn refusal(client: &Client, body: RequestBody) -> (ErrorCode, String) {
    let request = client.request(body);
    match outcome(client, request) {
        Outcome::Error(err) => (err.code, err.message),
        Outcome::Result(res) => panic!("expected refusal, got {res:?}"),
    }
}

fn create_thread_in(client: &Client, dir: &Path, workspace: Option<WorkspaceStrategy>) -> Thread {
    let ResponseBody::ThreadCreated { thread } = result(
        client,
        RequestBody::ThreadCreate {
            cwd: dir.to_string_lossy().into_owned(),
            title: None,
            options: None,
            workspace: workspace.map(Box::new),
        },
    ) else {
        panic!("expected ThreadCreated");
    };
    *thread
}

/// Builds a Turn that pauses on an approval request so the test can deterministically modify files
/// or run git commands mid-Turn before approving and letting the Turn finish.
fn paused_turn(request_id: &str, reply: &str) -> TurnSpec {
    TurnSpec::new()
        .with_action(Action::Approval(ApprovalSpec {
            request_id: Some(request_id.to_owned()),
            tool_use_id: format!("toolu_{request_id}"),
            tool_name: "Bash".to_owned(),
            title: Some("Edit workspace".to_owned()),
            decision_reason: None,
            input: json!({ "command": "edit" }),
            permission_suggestions: Vec::new(),
            suppress_always_allow_rule: false,
            auto_mode_unchecked: false,
            options: Vec::new(),
            timeout_ms: Some(15_000),
        }))
        .with_action(Action::text([reply]))
}

/// Sends a message, waits until the Turn's approval request opens, runs `mid_turn`, approves the
/// request, and waits until `expected_turns` Turns have completed.
fn run_turn_with_edits(
    follower: &Follower,
    prompt: &str,
    request_id: &str,
    expected_turns: usize,
    mid_turn: impl FnOnce(),
) -> Vec<Item> {
    follower.send(prompt);
    let option_id = follower.wait_until("approval request", |items| {
        items.iter().any(|item| {
            item.resolution.is_none()
                && matches!(
                    &item.kind,
                    ItemKind::ApprovalRequest {
                        request_id: rid,
                        ..
                    } if rid.as_str() == request_id
                )
        })
    });
    let allow_option = option_id
        .iter()
        .find_map(|item| match &item.kind {
            ItemKind::ApprovalRequest {
                request_id: rid,
                options,
                ..
            } if rid.as_str() == request_id => options.first().map(|opt| opt.id.clone()),
            _ => None,
        })
        .unwrap_or_else(|| ApprovalOptionId::new("allow"));

    mid_turn();

    assert_eq!(
        result(
            &follower.client,
            RequestBody::ApprovalAnswer {
                thread_id: follower.thread_id.clone(),
                request_id: HarnessRequestId::new(request_id),
                option_id: allow_option,
                message: None,
            },
        ),
        ResponseBody::ApprovalAnswered
    );
    follower.wait_for_turns(expected_turns)
}

fn turn_diffs(items: &[Item]) -> Vec<(TurnId, CheckpointRef, CheckpointRef)> {
    items
        .iter()
        .filter_map(|item| {
            if item.scope.is_some() {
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

fn find_user(items: &[Item], text: &str) -> Item {
    items
        .iter()
        .find(|item| matches!(&item.kind, ItemKind::UserMessage { text: t, .. } if t == text))
        .unwrap_or_else(|| panic!("missing user message {text:?} in {:#?}", shape(items)))
        .clone()
}

fn find_assistant(items: &[Item], text: &str) -> Item {
    items
        .iter()
        .find(|item| matches!(&item.kind, ItemKind::AssistantMessage { text: t } if t == text))
        .unwrap_or_else(|| panic!("missing assistant message {text:?} in {:#?}", shape(items)))
        .clone()
}

// ---------------------------------------------------------------------------
// Seam 4: git-backed checkpoint, restore, rollback, and diff tests on temp repos
// ---------------------------------------------------------------------------

#[test]
fn scratch_index_isolation_captures_workspace_without_touching_user_index_or_ignored_files() {
    let tmp = TempGit::new();
    let repo = tmp.init_repo("iso");
    let outside = tmp.path("not-a-repo");
    fs::create_dir_all(&outside).unwrap();

    // Outside a git repo: skips cleanly.
    assert_eq!(resolve_work_tree(&outside, None).unwrap(), None);
    assert_eq!(
        capture_snapshot(&outside, None, "outside", None).unwrap(),
        None
    );

    // Stage one change in the user's real index, then make a DIFFERENT working-tree edit on top,
    // plus an untracked non-ignored file and an ignored `.env.local`.
    fs::write(repo.join("tracked.txt"), "staged version\n").unwrap();
    git(&repo, &["add", "tracked.txt"]);
    fs::write(repo.join("tracked.txt"), "working version\n").unwrap();
    fs::write(repo.join("untracked.txt"), "brand new\n").unwrap();
    fs::write(repo.join(".env.local"), "SECRET=keep-me\n").unwrap();

    let index_before = git(&repo, &["diff", "--cached"]);
    let status_before = git(&repo, &["status", "--porcelain"]);

    let thread_id = ThreadId::new("01KCP00000THREAD0000000001");
    let turn_id = TurnId::new("01KCP00000TURN000000000001");
    let sref = start_ref(&thread_id, &turn_id);

    let snap = capture_snapshot(&repo, Some(sref.as_str()), "turn start", None)
        .unwrap()
        .expect("captured inside git repo");
    assert_eq!(snap.repo, repo.to_string_lossy());
    assert_eq!(
        ref_commit(&repo, sref.as_str(), None).unwrap().as_deref(),
        Some(snap.commit_oid.as_str())
    );

    // User's real git index and working tree status are completely untouched.
    assert_eq!(git(&repo, &["diff", "--cached"]), index_before);
    assert_eq!(git(&repo, &["status", "--porcelain"]), status_before);

    // Checkpoint tree contains working version and untracked file, NOT `.env.local`.
    assert_eq!(
        git(&repo, &["show", &format!("{}:tracked.txt", sref.as_str())]),
        "working version"
    );
    assert_eq!(
        git(
            &repo,
            &["show", &format!("{}:untracked.txt", sref.as_str())]
        ),
        "brand new"
    );
    let files = git(&repo, &["ls-tree", "-r", "--name-only", sref.as_str()]);
    assert!(
        !files.contains(".env.local"),
        "ignored file leaked: {files}"
    );

    // Hidden ref does not appear in `git branch` or user's branches.
    assert_eq!(git(&repo, &["branch", "--list"]), "* main");
}

#[test]
fn captures_checkpoint_on_unborn_head_repository() {
    let tmp = TempGit::new();
    let repo = tmp.path("unborn");
    fs::create_dir_all(&repo).unwrap();
    git(&repo, &["init", "-b", "main"]);
    fs::write(repo.join("hello.txt"), "hello unborn\n").unwrap();

    let thread_id = ThreadId::new("01KCP00000THREAD0000000002");
    let turn_id = TurnId::new("01KCP00000TURN000000000002");
    let sref = start_ref(&thread_id, &turn_id);

    let snap = capture_snapshot(&repo, Some(sref.as_str()), "unborn start", None)
        .unwrap()
        .expect("captured on unborn HEAD");
    assert_eq!(snap.head_oid, None);
    assert_eq!(
        git(&repo, &["show", &format!("{}:hello.txt", sref.as_str())]),
        "hello unborn"
    );
}

#[test]
fn file_restore_writes_pre_rewind_ref_preserves_ignored_and_rolls_back_on_injected_failure() {
    let tmp = TempGit::new();
    let repo = tmp.init_repo("restore");
    let thread_id = ThreadId::new("01KCP00000THREAD0000000003");
    let turn_id = TurnId::new("01KCP00000TURN000000000003");
    let sref = start_ref(&thread_id, &turn_id);

    // State at Turn start: executable script, file in `kept_dir`, file-vs-dir path `morph`, and
    // ignored `.env.local`.
    fs::create_dir_all(repo.join("kept_dir")).unwrap();
    fs::write(repo.join("kept_dir/old.txt"), "old content\n").unwrap();
    fs::write(repo.join("run.sh"), "#!/bin/sh\necho v1\n").unwrap();
    fs::set_permissions(repo.join("run.sh"), fs::Permissions::from_mode(0o755)).unwrap();
    fs::write(repo.join("morph"), "i was a file\n").unwrap();
    fs::write(repo.join(".env.local"), "API_KEY=do-not-touch\n").unwrap();
    capture_snapshot(&repo, Some(sref.as_str()), "start", None).unwrap();

    // Agent modifies `tracked.txt`, deletes `kept_dir/old.txt`, drops exec bit on `run.sh`,
    // replaces file `morph` with directory `morph/nested.txt`, creates `added_dir/new.txt` beside
    // nested ignored `added_dir/.env.local`, and creates `empty_after_rewind/temp.txt`.
    fs::write(repo.join("tracked.txt"), "agent modified\n").unwrap();
    fs::remove_file(repo.join("kept_dir/old.txt")).unwrap();
    fs::write(repo.join("run.sh"), "#!/bin/sh\necho v2\n").unwrap();
    fs::set_permissions(repo.join("run.sh"), fs::Permissions::from_mode(0o644)).unwrap();
    fs::remove_file(repo.join("morph")).unwrap();
    fs::create_dir_all(repo.join("morph")).unwrap();
    fs::write(repo.join("morph/nested.txt"), "now a dir\n").unwrap();
    fs::create_dir_all(repo.join("added_dir")).unwrap();
    fs::write(repo.join("added_dir/new.txt"), "agent added\n").unwrap();
    fs::write(repo.join("added_dir/.env.local"), "NESTED_SECRET=1\n").unwrap();
    fs::create_dir_all(repo.join("empty_after_rewind")).unwrap();
    fs::write(repo.join("empty_after_rewind/temp.txt"), "temp\n").unwrap();

    // 1. Injected failure AFTER files have been modified on disk -> rolls back cleanly from
    //    `pre-rewind`, restoring every file, directory, and permission to the exact pre-rewind
    //    state.
    let err = restore_checkpoint_with_hook(&repo, &thread_id, sref.as_str(), None, |wt| {
        assert_eq!(
            fs::read_to_string(wt.join("tracked.txt")).unwrap(),
            "line 1\nline 2\n"
        );
        assert!(wt.join("kept_dir/old.txt").exists());
        assert_eq!(
            fs::read_to_string(wt.join("morph")).unwrap(),
            "i was a file\n"
        );
        assert!(!wt.join("added_dir/new.txt").exists());
        Err("injected disk error".to_owned())
    })
    .unwrap_err();
    match err {
        RestoreError::RolledBack {
            cause,
            pre_rewind_ref: got_ref,
        } => {
            assert!(cause.contains("injected disk error"), "{cause}");
            assert_eq!(got_ref, pre_rewind_ref(&thread_id));
        }
        other => panic!("expected RolledBack, got {other:?}"),
    }
    assert_eq!(
        fs::read_to_string(repo.join("tracked.txt")).unwrap(),
        "agent modified\n"
    );
    assert!(!repo.join("kept_dir/old.txt").exists());
    assert_eq!(
        fs::read_to_string(repo.join("morph/nested.txt")).unwrap(),
        "now a dir\n"
    );
    assert_eq!(
        fs::read_to_string(repo.join("added_dir/new.txt")).unwrap(),
        "agent added\n"
    );
    assert_eq!(
        fs::read_to_string(repo.join("empty_after_rewind/temp.txt")).unwrap(),
        "temp\n"
    );
    assert_eq!(
        fs::read_to_string(repo.join(".env.local")).unwrap(),
        "API_KEY=do-not-touch\n"
    );
    assert_eq!(
        fs::read_to_string(repo.join("added_dir/.env.local")).unwrap(),
        "NESTED_SECRET=1\n"
    );
    assert!(
        ref_commit(&repo, pre_rewind_ref(&thread_id).as_str(), None)
            .unwrap()
            .is_some()
    );

    // 2. Real restore succeeds: restores `tracked.txt`, `kept_dir/old.txt`, `morph` (as file),
    //    `run.sh` (with executable mode), deletes agent-added files and empty dirs, and preserves
    //    both root and nested `.env.local`.
    let applied = restore_checkpoint(&repo, &thread_id, sref.as_str(), None).unwrap();
    assert_eq!(*applied.pre_rewind_ref(), pre_rewind_ref(&thread_id));
    assert_eq!(
        fs::read_to_string(repo.join("tracked.txt")).unwrap(),
        "line 1\nline 2\n"
    );
    assert_eq!(
        fs::read_to_string(repo.join("kept_dir/old.txt")).unwrap(),
        "old content\n"
    );
    assert_eq!(
        fs::read_to_string(repo.join("morph")).unwrap(),
        "i was a file\n"
    );
    assert_ne!(
        fs::metadata(repo.join("run.sh"))
            .unwrap()
            .permissions()
            .mode()
            & 0o111,
        0,
        "executable mode should be restored"
    );
    assert!(!repo.join("added_dir/new.txt").exists());
    assert!(!repo.join("empty_after_rewind").exists());
    assert_eq!(
        fs::read_to_string(repo.join(".env.local")).unwrap(),
        "API_KEY=do-not-touch\n"
    );
    assert_eq!(
        fs::read_to_string(repo.join("added_dir/.env.local")).unwrap(),
        "NESTED_SECRET=1\n"
    );
}

#[test]
fn detects_pull_and_merge_activity_and_computes_all_four_git_diffs() {
    let tmp = TempGit::new();
    let remote = tmp.init_repo("remote");
    let work = tmp.path("work");
    git(
        &tmp.dir,
        &["clone", remote.to_str().unwrap(), work.to_str().unwrap()],
    );
    git(&work, &["config", "user.email", "test@stead.example"]);
    git(&work, &["config", "user.name", "Stead Test"]);

    let thread_id = ThreadId::new("01KCP00000THREAD0000000004");
    let turn0 = TurnId::new("01KCP00000TURN000000000009");
    let turn1 = TurnId::new("01KCP00000TURN000000000010");
    let turn2 = TurnId::new("01KCP00000TURN000000000011");

    // Turn 0 on `main`: remote gets a commit and work fast-forward pulls it (`pulled && !merged`).
    fs::write(remote.join("ff_remote.txt"), "fast-forward line\n").unwrap();
    git(&remote, &["add", "ff_remote.txt"]);
    git(&remote, &["commit", "-m", "remote fast-forward"]);
    let s0 = capture_snapshot(
        &work,
        Some(start_ref(&thread_id, &turn0).as_str()),
        "t0 start",
        None,
    )
    .unwrap()
    .unwrap();
    git(&work, &["pull", "--ff-only", "origin", "main"]);
    let e0 = capture_snapshot(
        &work,
        Some(end_ref(&thread_id, &turn0).as_str()),
        "t0 end",
        None,
    )
    .unwrap()
    .unwrap();
    let act0 = detect_turn_activity(
        &work,
        s0.head_oid.as_deref(),
        s0.reflog_count,
        e0.head_oid.as_deref(),
        e0.reflog_count,
        None,
    );
    assert_eq!(
        act0,
        TurnGitActivity {
            pulled: true,
            merged: false,
        },
        "expected fast-forward pull only: {act0:?}"
    );

    // Work on a feature branch so branch-against-base compares against `origin/main`.
    git(&work, &["checkout", "-b", "feat"]);

    // Turn 1: agent edits `tracked.txt` and commits on `feat` (normal commit: not pull/merge).
    let s1 = capture_snapshot(
        &work,
        Some(start_ref(&thread_id, &turn1).as_str()),
        "t1 start",
        None,
    )
    .unwrap()
    .unwrap();
    fs::write(work.join("tracked.txt"), "line 1\nline 2 edited\n").unwrap();
    git(&work, &["add", "tracked.txt"]);
    git(&work, &["commit", "-m", "agent edit"]);
    let e1 = capture_snapshot(
        &work,
        Some(end_ref(&thread_id, &turn1).as_str()),
        "t1 end",
        None,
    )
    .unwrap()
    .unwrap();
    let act1 = detect_turn_activity(
        &work,
        s1.head_oid.as_deref(),
        s1.reflog_count,
        e1.head_oid.as_deref(),
        e1.reflog_count,
        None,
    );
    assert_eq!(
        act1,
        TurnGitActivity {
            pulled: false,
            merged: false,
        }
    );

    // Turn 2: remote gets a commit and agent pulls/merges `origin/main` into `feat`.
    fs::write(remote.join("from_remote.txt"), "remote line\n").unwrap();
    git(&remote, &["add", "from_remote.txt"]);
    git(&remote, &["commit", "-m", "remote commit"]);
    let s2 = capture_snapshot(
        &work,
        Some(start_ref(&thread_id, &turn2).as_str()),
        "t2 start",
        None,
    )
    .unwrap()
    .unwrap();
    git(
        &work,
        &["pull", "--no-rebase", "--no-edit", "origin", "main"],
    );
    let e2 = capture_snapshot(
        &work,
        Some(end_ref(&thread_id, &turn2).as_str()),
        "t2 end",
        None,
    )
    .unwrap()
    .unwrap();
    let act2 = detect_turn_activity(
        &work,
        s2.head_oid.as_deref(),
        s2.reflog_count,
        e2.head_oid.as_deref(),
        e2.reflog_count,
        None,
    );
    assert!(act2.pulled && act2.merged, "expected pull+merge: {act2:?}");

    // Add uncommitted changes (modified + untracked, plus ignored file).
    fs::write(work.join("uncommitted.txt"), "draft file\n").unwrap();
    fs::write(work.join(".env.local"), "IGNORED=1\n").unwrap();

    // 1. Single-Turn diff (Turn 1).
    let d_turn1 = diff_refs(
        &work,
        start_ref(&thread_id, &turn1).as_str(),
        end_ref(&thread_id, &turn1).as_str(),
        false,
        None,
        &|| false,
    )
    .unwrap();
    assert!(
        d_turn1.patch.contains("+line 2 edited"),
        "{}",
        d_turn1.patch
    );
    assert!(
        !d_turn1.patch.contains("from_remote.txt"),
        "{}",
        d_turn1.patch
    );

    // 2. Whole-Thread diff (Turn 1 start -> Turn 2 end).
    let d_thread = diff_refs(
        &work,
        start_ref(&thread_id, &turn1).as_str(),
        end_ref(&thread_id, &turn2).as_str(),
        false,
        None,
        &|| false,
    )
    .unwrap();
    assert!(
        d_thread.patch.contains("+line 2 edited"),
        "{}",
        d_thread.patch
    );
    assert!(
        d_thread.patch.contains("from_remote.txt"),
        "{}",
        d_thread.patch
    );

    // 3. Uncommitted diff (includes untracked non-ignored file, excludes `.env.local`).
    let d_uncommitted = diff_uncommitted(&work, false, None, &|| false).unwrap();
    assert!(
        d_uncommitted.patch.contains("uncommitted.txt"),
        "{}",
        d_uncommitted.patch
    );
    assert!(
        !d_uncommitted.patch.contains(".env.local"),
        "{}",
        d_uncommitted.patch
    );
    assert_eq!(git(&work, &["diff", "--cached"]), "");

    // 4. Branch-against-base diff (auto-detects `origin/main`, includes `tracked.txt` edit +
    //    uncommitted file, excludes `from_remote.txt` which is on `origin/main`).
    let (base_ref, d_branch) = diff_branch(&work, None, false, None, &|| false).unwrap();
    assert_eq!(base_ref, "origin/main");
    assert!(
        d_branch.patch.contains("+line 2 edited"),
        "{}",
        d_branch.patch
    );
    assert!(
        d_branch.patch.contains("uncommitted.txt"),
        "{}",
        d_branch.patch
    );
    assert!(
        !d_branch.patch.contains("from_remote.txt"),
        "{}",
        d_branch.patch
    );

    // Ref listing and deletion helpers.
    let refs = list_refs(&work, &format!("refs/stead/checkpoints/{thread_id}/"), None).unwrap();
    assert_eq!(refs.len(), 6, "{refs:?}");
    apply_ref_ops(
        &work,
        &[RefOp::Delete {
            ref_name: end_ref(&thread_id, &turn2).as_str().to_owned(),
        }],
        None,
    )
    .unwrap();
    assert_eq!(
        ref_commit(&work, end_ref(&thread_id, &turn2).as_str(), None).unwrap(),
        None
    );
}

// ---------------------------------------------------------------------------
// Seam 1: end-to-end Steady tests through `stead-client` on real temp repos
// ---------------------------------------------------------------------------

#[test]
fn turn_boundaries_capture_checkpoints_emit_turn_diff_and_skip_outside_git_repos() {
    let tmp = TempGit::new();
    let repo = tmp.init_repo("e2e-turn");
    let non_git = tmp.path("plain-dir");
    fs::create_dir_all(&non_git).unwrap();

    // User has a staged edit in `.git/index` and an ignored `.env.local`.
    fs::write(repo.join("tracked.txt"), "user staged\n").unwrap();
    git(&repo, &["add", "tracked.txt"]);
    fs::write(repo.join("tracked.txt"), "pre-turn working\n").unwrap();
    fs::write(repo.join(".env.local"), "SECRET=keep\n").unwrap();
    let staged_before = git(&repo, &["diff", "--cached"]);

    let home = Home::new();
    let scenario = Scenario::claude().with_turn(paused_turn("req-1", "Done editing"));
    FakeClaude::install(&home, &scenario);
    let _steady = home.start(options(&home));

    // Thread inside git repo.
    let (client, _) = home.connect();
    let thread = create_thread_in(&client, &repo, None);
    let follower = Follower::follow(client, thread.id.clone());

    let items = run_turn_with_edits(&follower, "Modify files", "req-1", 1, || {
        fs::write(repo.join("tracked.txt"), "post-turn working\n").unwrap();
        fs::write(repo.join("new_file.txt"), "created in turn\n").unwrap();
    });
    assert_eq!(outcomes(&items), [TurnOutcome::Completed]);

    // Emitted `turn_diff` references `refs/stead/checkpoints/<thread-id>/<turn-id>/{start,end}`.
    let diffs = turn_diffs(&items);
    assert_eq!(
        diffs.len(),
        1,
        "expected one turn_diff in {:#?}",
        shape(&items)
    );
    let (turn_id, sref, eref) = &diffs[0];
    assert_eq!(*sref, start_ref(&thread.id, turn_id));
    assert_eq!(*eref, end_ref(&thread.id, turn_id));

    // Both hidden refs exist in git with exact pre-turn and post-turn snapshots.
    assert_eq!(
        git(&repo, &["show", &format!("{}:tracked.txt", sref.as_str())]),
        "pre-turn working"
    );
    assert_eq!(
        git(&repo, &["show", &format!("{}:tracked.txt", eref.as_str())]),
        "post-turn working"
    );
    assert_eq!(
        git(&repo, &["show", &format!("{}:new_file.txt", eref.as_str())]),
        "created in turn"
    );
    // User's real index was not touched and `.env.local` was not captured.
    assert_eq!(git(&repo, &["diff", "--cached"]), staged_before);
    let tree_files = git(&repo, &["ls-tree", "-r", "--name-only", eref.as_str()]);
    assert!(!tree_files.contains(".env.local"), "{tree_files}");

    // Thread outside any git repo: skips checkpoints and emits no `turn_diff`.
    let claude2 = FakeClaude::install(&home, &Scenario::claude().with_turn(says("No git here")));
    let _ = claude2;
    let (client2, _) = home.connect();
    let plain_thread = create_thread_in(&client2, &non_git, None);
    let plain_follower = Follower::follow(client2, plain_thread.id.clone());
    plain_follower.send("Hello outside git");
    let plain_items = plain_follower.wait_for_turns(1);
    assert_eq!(outcomes(&plain_items), [TurnOutcome::Completed]);
    assert!(
        turn_diffs(&plain_items).is_empty(),
        "no turn_diff outside git repo: {:#?}",
        shape(&plain_items)
    );
    let (code, _) = refusal(
        &plain_follower.client,
        RequestBody::ThreadDiff {
            thread_id: plain_thread.id.clone(),
            range: DiffRange::Uncommitted,
            ignore_whitespace: false,
        },
    );
    assert_eq!(code, ErrorCode::NotAGitRepository);
    let plain_user = find_user(&plain_items, "Hello outside git");
    let (code, _) = refusal(
        &plain_follower.client,
        RequestBody::ThreadRewind {
            thread_id: plain_thread.id,
            target_item_id: plain_user.id,
            mode: RewindMode::FilesToo,
        },
    );
    assert_eq!(code, ErrorCode::NotAGitRepository);
}

#[test]
fn file_rewind_restores_start_for_user_message_and_end_for_later_items() {
    let tmp = TempGit::new();
    let repo = tmp.init_repo("rewind-files");
    fs::write(repo.join("file.txt"), "v0\n").unwrap();
    fs::write(repo.join(".env.local"), "KEEP=secret\n").unwrap();
    git(&repo, &["add", "file.txt"]);
    git(&repo, &["commit", "-m", "add file.txt"]);

    let home = Home::new();
    let scenario = Scenario::claude()
        .with_turn(paused_turn("req-1", "Turn 1 done"))
        .with_turn(paused_turn("req-2", "Turn 2 done"));
    FakeClaude::install(&home, &scenario);
    let _steady = home.start(options(&home));

    let (client, _) = home.connect();
    let thread = create_thread_in(&client, &repo, None);
    let follower = Follower::follow(client, thread.id.clone());

    // Turn 1: v0 -> v1, adds `t1.txt`.
    run_turn_with_edits(&follower, "Do turn 1", "req-1", 1, || {
        fs::write(repo.join("file.txt"), "v1\n").unwrap();
        fs::write(repo.join("t1.txt"), "from turn 1\n").unwrap();
    });

    // User makes a manual edit between Turn 1 and Turn 2 (`v1-manual`) so Turn 1 `end` != Turn 2 `start`.
    fs::write(repo.join("file.txt"), "v1-manual\n").unwrap();

    // Turn 2: v1-manual -> v2, adds `t2.txt`.
    let items = run_turn_with_edits(&follower, "Do turn 2", "req-2", 2, || {
        fs::write(repo.join("file.txt"), "v2\n").unwrap();
        fs::write(repo.join("t2.txt"), "from turn 2\n").unwrap();
    });
    assert_eq!(turn_diffs(&items).len(), 2);

    let t1_user = find_user(&items, "Do turn 1");
    let t1_asst = find_assistant(&items, "Turn 1 done");
    let t2_user = find_user(&items, "Do turn 2");

    // 1. Rewind ("files too") to Turn 2's UserMessage -> restores Turn 2's `start` checkpoint (`v1-manual`).
    let ResponseBody::ThreadRewound { .. } = result(
        &follower.client,
        RequestBody::ThreadRewind {
            thread_id: thread.id.clone(),
            target_item_id: t2_user.id.clone(),
            mode: RewindMode::FilesToo,
        },
    ) else {
        panic!("expected ThreadRewound");
    };
    assert_eq!(
        fs::read_to_string(repo.join("file.txt")).unwrap(),
        "v1-manual\n"
    );
    assert!(repo.join("t1.txt").exists());
    assert!(!repo.join("t2.txt").exists());
    assert_eq!(
        fs::read_to_string(repo.join(".env.local")).unwrap(),
        "KEEP=secret\n"
    );
    assert!(
        ref_commit(&repo, pre_rewind_ref(&thread.id).as_str(), None)
            .unwrap()
            .is_some(),
        "pre-rewind safety ref must be written"
    );

    // 2. Rewind ("files too") to Turn 1's AssistantMessage (later item in Turn 1) -> restores Turn 1's `end` (`v1`).
    let ResponseBody::ThreadRewound { .. } = result(
        &follower.client,
        RequestBody::ThreadRewind {
            thread_id: thread.id.clone(),
            target_item_id: t1_asst.id.clone(),
            mode: RewindMode::FilesToo,
        },
    ) else {
        panic!("expected ThreadRewound");
    };
    assert_eq!(fs::read_to_string(repo.join("file.txt")).unwrap(), "v1\n");
    assert!(repo.join("t1.txt").exists());
    assert_eq!(
        fs::read_to_string(repo.join(".env.local")).unwrap(),
        "KEEP=secret\n"
    );

    // Turn 1's work is still kept after rewinding to Turn 1's AssistantMessage, so whole-Thread
    // diff still reflects Turn 1 (`v0 -> v1`, `t1.txt`), NOT an empty diff.
    let ResponseBody::ThreadDiff { patch, .. } = result(
        &follower.client,
        RequestBody::ThreadDiff {
            thread_id: thread.id.clone(),
            range: DiffRange::Thread,
            ignore_whitespace: false,
        },
    ) else {
        panic!("expected ThreadDiff after rewind to AssistantMessage");
    };
    assert!(
        patch.contains("+v1"),
        "kept Turn 1 missing from Thread diff: {patch}"
    );
    assert!(
        patch.contains("t1.txt"),
        "kept Turn 1 file missing: {patch}"
    );

    // 3. Rewind ("files too") to Turn 1's UserMessage -> restores Turn 1's `start` (`v0`) and removes `t1.txt`.
    let ResponseBody::ThreadRewound { rewind_id } = result(
        &follower.client,
        RequestBody::ThreadRewind {
            thread_id: thread.id.clone(),
            target_item_id: t1_user.id,
            mode: RewindMode::FilesToo,
        },
    ) else {
        panic!("expected ThreadRewound");
    };
    assert_eq!(fs::read_to_string(repo.join("file.txt")).unwrap(), "v0\n");
    assert!(!repo.join("t1.txt").exists());
    assert_eq!(
        fs::read_to_string(repo.join(".env.local")).unwrap(),
        "KEEP=secret\n"
    );

    // Rewinding to a non-Turn item (the Rewind marker right after rewinding to Turn 1's
    // UserMessage) must restore Turn 1's `start` (`v0`), NOT Turn 1's `end` (`v1`).
    let after_u1 = follower.wait_until("rewind marker", |items| {
        items.iter().any(|item| {
            matches!(&item.kind, ItemKind::Rewind { rewind_id: rid, .. } if *rid == rewind_id)
        })
    });
    let marker = after_u1
        .iter()
        .find(|item| {
            matches!(&item.kind, ItemKind::Rewind { rewind_id: rid, .. } if *rid == rewind_id)
        })
        .unwrap()
        .clone();
    fs::write(repo.join("file.txt"), "dirty after rewind\n").unwrap();
    let ResponseBody::ThreadRewound { .. } = result(
        &follower.client,
        RequestBody::ThreadRewind {
            thread_id: thread.id,
            target_item_id: marker.id,
            mode: RewindMode::FilesToo,
        },
    ) else {
        panic!("expected ThreadRewound to Rewind marker");
    };
    assert_eq!(
        fs::read_to_string(repo.join("file.txt")).unwrap(),
        "v0\n",
        "rewinding to a non-Turn item after a UserMessage rewind must restore start, not end"
    );
    assert!(!repo.join("t1.txt").exists());
}

#[test]
fn file_rewind_refuses_shared_workspace_and_allows_separate_worktrees_or_archived_sharer() {
    let tmp = TempGit::new();
    let repo = tmp.init_repo("shared-ws");
    fs::create_dir_all(repo.join("sub")).unwrap();
    fs::write(repo.join("sub/file.txt"), "v0\n").unwrap();
    git(&repo, &["add", "sub/file.txt"]);
    git(&repo, &["commit", "-m", "add sub/file.txt"]);

    let home = Home::new();
    FakeClaude::install(
        &home,
        &Scenario::claude().with_turn(paused_turn("req-1", "Edited")),
    );
    let steady = home.start(options(&home));

    let (client, _) = home.connect();
    let ResponseBody::ProjectAdded { .. } = result(
        &client,
        RequestBody::ProjectAdd {
            path: repo.to_string_lossy().into_owned(),
            title: Some("Shared".to_owned()),
        },
    ) else {
        panic!("expected ProjectAdded");
    };

    let thread_a = create_thread_in(&client, &repo, Some(WorkspaceStrategy::Checkout));
    let follower_a = Follower::follow(home.connect().0, thread_a.id.clone());
    let items_a = run_turn_with_edits(&follower_a, "Edit sub/file.txt", "req-1", 1, || {
        fs::write(repo.join("sub/file.txt"), "v1\n").unwrap();
    });
    let user_a = find_user(&items_a, "Edit sub/file.txt");

    // Another live Thread in a subdirectory of the SAME checkout shares the workspace -> refused!
    let thread_b = create_thread_in(
        &client,
        &repo.join("sub"),
        Some(WorkspaceStrategy::Checkout),
    );
    let (code, msg) = refusal(
        &client,
        RequestBody::ThreadRewind {
            thread_id: thread_a.id.clone(),
            target_item_id: user_a.id.clone(),
            mode: RewindMode::FilesToo,
        },
    );
    assert_eq!(code, ErrorCode::WorkspaceShared, "{msg}");
    assert_eq!(
        fs::read_to_string(repo.join("sub/file.txt")).unwrap(),
        "v1\n",
        "files must stay untouched when shared-workspace refusal triggers"
    );

    // Even if Thread B's subdirectory is deleted from disk while Thread B is live, the shared
    // workspace check still refuses instead of letting `resolve_work_tree` miss it.
    let saved_sub = fs::read_to_string(repo.join("sub/file.txt")).unwrap();
    fs::remove_dir_all(repo.join("sub")).unwrap();
    let (code, msg) = refusal(
        &client,
        RequestBody::ThreadRewind {
            thread_id: thread_a.id.clone(),
            target_item_id: user_a.id.clone(),
            mode: RewindMode::FilesToo,
        },
    );
    assert_eq!(code, ErrorCode::WorkspaceShared, "{msg}");
    fs::create_dir_all(repo.join("sub")).unwrap();
    fs::write(repo.join("sub/file.txt"), saved_sub).unwrap();

    // Another live Thread in a SEPARATE Worktree does NOT share Thread A's checkout.
    let _thread_c = create_thread_in(
        &client,
        &repo,
        Some(WorkspaceStrategy::NewWorktree {
            base: Some("main".to_owned()),
            branch: Some("separate".to_owned()),
        }),
    );

    // Archive Thread B so Thread A is the only live Thread in the main checkout.
    let thread_b_id = thread_b.id.clone();
    steady
        .database()
        .write(move |tx| {
            db_threads::set_archived_at(
                tx,
                &thread_b_id,
                Some(Timestamp::from_unix_millis(1_700_000_000_000).unwrap()),
            )
        })
        .unwrap();

    // Now file Rewind on Thread A succeeds (even while Thread C is live in its own Worktree!).
    let ResponseBody::ThreadRewound { .. } = result(
        &client,
        RequestBody::ThreadRewind {
            thread_id: thread_a.id,
            target_item_id: user_a.id,
            mode: RewindMode::FilesToo,
        },
    ) else {
        panic!("expected ThreadRewound after sharer was archived");
    };
    assert_eq!(
        fs::read_to_string(repo.join("sub/file.txt")).unwrap(),
        "v0\n"
    );
}

#[test]
fn thread_diff_serves_all_four_views_and_labels_pulled_and_merged_turns() {
    let tmp = TempGit::new();
    let remote = tmp.init_repo("diff-remote");
    let work = tmp.path("diff-work");
    git(
        &tmp.dir,
        &["clone", remote.to_str().unwrap(), work.to_str().unwrap()],
    );
    git(&work, &["config", "user.email", "test@stead.example"]);
    git(&work, &["config", "user.name", "Stead Test"]);
    git(&work, &["checkout", "-b", "feat"]);

    let home = Home::new();
    let scenario = Scenario::claude()
        .with_turn(paused_turn("req-1", "Edited tracked"))
        .with_turn(paused_turn("req-2", "Pulled remote"))
        .with_turn(paused_turn("req-3", "Merged side"));
    FakeClaude::install(&home, &scenario);
    let _steady = home.start(options(&home));

    let (client, _) = home.connect();
    let thread = create_thread_in(&client, &work, None);
    let follower = Follower::follow(client, thread.id.clone());

    // Turn 1: normal edit + commit (no pull/merge label).
    run_turn_with_edits(&follower, "Edit tracked", "req-1", 1, || {
        fs::write(work.join("tracked.txt"), "line 1\n  line 2\n").unwrap();
        git(&work, &["add", "tracked.txt"]);
        git(&work, &["commit", "-m", "indent edit"]);
    });

    // Turn 2: remote gets a commit and Turn 2 pulls+merges `origin/main`.
    fs::write(remote.join("from_remote.txt"), "remote content\n").unwrap();
    git(&remote, &["add", "from_remote.txt"]);
    git(&remote, &["commit", "-m", "remote change"]);
    run_turn_with_edits(&follower, "Pull main", "req-2", 2, || {
        git(
            &work,
            &["pull", "--no-rebase", "--no-edit", "origin", "main"],
        );
    });

    // Turn 3: create a side branch off main and merge it into feat (labelled `Merged`).
    let items = run_turn_with_edits(&follower, "Merge side", "req-3", 3, || {
        let feat_head = git(&work, &["rev-parse", "HEAD"]);
        git(&work, &["checkout", "-b", "side", "origin/main"]);
        fs::write(work.join("from_side.txt"), "side content\n").unwrap();
        git(&work, &["add", "from_side.txt"]);
        git(&work, &["commit", "-m", "side commit"]);
        git(&work, &["checkout", "feat"]);
        assert_eq!(git(&work, &["rev-parse", "HEAD"]), feat_head);
        git(&work, &["merge", "--no-edit", "side"]);
    });

    let diffs = turn_diffs(&items);
    assert_eq!(diffs.len(), 3);
    let turn1 = diffs[0].0.clone();
    let turn2 = diffs[1].0.clone();
    let turn3 = diffs[2].0.clone();

    // Uncommitted working tree file + ignored file.
    fs::write(work.join("draft.txt"), "uncommitted draft\n").unwrap();
    fs::write(work.join(".env.local"), "SHOULD_NOT_DIFF=1\n").unwrap();

    // 1a. Single-Turn diff (Turn 1) — not labelled.
    let ResponseBody::ThreadDiff {
        patch,
        truncated,
        base_ref,
        labeled_turns,
    } = result(
        &follower.client,
        RequestBody::ThreadDiff {
            thread_id: thread.id.clone(),
            range: DiffRange::Turn {
                turn_id: turn1.clone(),
            },
            ignore_whitespace: false,
        },
    )
    else {
        panic!("expected ThreadDiff");
    };
    assert!(!truncated);
    assert_eq!(base_ref, None);
    assert!(patch.contains("+  line 2"), "{patch}");
    assert!(labeled_turns.is_empty(), "{labeled_turns:?}");

    // 1b. Single-Turn diff with `ignore_whitespace: true` hides the whitespace-only change.
    let ResponseBody::ThreadDiff { patch, .. } = result(
        &follower.client,
        RequestBody::ThreadDiff {
            thread_id: thread.id.clone(),
            range: DiffRange::Turn {
                turn_id: turn1.clone(),
            },
            ignore_whitespace: true,
        },
    ) else {
        panic!("expected ThreadDiff");
    };
    assert!(
        patch.is_empty(),
        "whitespace-only change should vanish with ignore_whitespace: {patch}"
    );

    // 1c. Single-Turn diff (Turn 2) — labelled `PulledAndMerged`.
    let ResponseBody::ThreadDiff {
        patch,
        labeled_turns,
        ..
    } = result(
        &follower.client,
        RequestBody::ThreadDiff {
            thread_id: thread.id.clone(),
            range: DiffRange::Turn {
                turn_id: turn2.clone(),
            },
            ignore_whitespace: false,
        },
    )
    else {
        panic!("expected ThreadDiff");
    };
    assert!(patch.contains("from_remote.txt"), "{patch}");
    assert_eq!(
        labeled_turns,
        vec![DiffTurnLabel {
            turn_id: turn2.clone(),
            kind: DiffTurnLabelKind::PulledAndMerged,
        }]
    );

    // 1d. Single-Turn diff (Turn 3) — labelled `Merged`.
    let ResponseBody::ThreadDiff {
        patch,
        labeled_turns,
        ..
    } = result(
        &follower.client,
        RequestBody::ThreadDiff {
            thread_id: thread.id.clone(),
            range: DiffRange::Turn {
                turn_id: turn3.clone(),
            },
            ignore_whitespace: false,
        },
    )
    else {
        panic!("expected ThreadDiff");
    };
    assert!(patch.contains("from_side.txt"), "{patch}");
    assert_eq!(
        labeled_turns,
        vec![DiffTurnLabel {
            turn_id: turn3.clone(),
            kind: DiffTurnLabelKind::Merged,
        }]
    );

    // 2. Whole-Thread diff spans Turn 1 start to Turn 3 end and lists both labelled Turns.
    let ResponseBody::ThreadDiff {
        patch,
        labeled_turns,
        ..
    } = result(
        &follower.client,
        RequestBody::ThreadDiff {
            thread_id: thread.id.clone(),
            range: DiffRange::Thread,
            ignore_whitespace: false,
        },
    )
    else {
        panic!("expected ThreadDiff");
    };
    assert!(patch.contains("+  line 2"), "{patch}");
    assert!(patch.contains("from_remote.txt"), "{patch}");
    assert!(patch.contains("from_side.txt"), "{patch}");
    assert!(!patch.contains("draft.txt"), "{patch}");
    assert_eq!(
        labeled_turns,
        vec![
            DiffTurnLabel {
                turn_id: turn2.clone(),
                kind: DiffTurnLabelKind::PulledAndMerged,
            },
            DiffTurnLabel {
                turn_id: turn3.clone(),
                kind: DiffTurnLabelKind::Merged,
            },
        ]
    );

    // 3. Uncommitted diff includes untracked `draft.txt`, excludes `.env.local`, leaves index clean.
    let ResponseBody::ThreadDiff {
        patch,
        base_ref,
        labeled_turns,
        ..
    } = result(
        &follower.client,
        RequestBody::ThreadDiff {
            thread_id: thread.id.clone(),
            range: DiffRange::Uncommitted,
            ignore_whitespace: false,
        },
    )
    else {
        panic!("expected ThreadDiff");
    };
    assert_eq!(base_ref, None);
    assert!(labeled_turns.is_empty());
    assert!(patch.contains("draft.txt"), "{patch}");
    assert!(!patch.contains(".env.local"), "{patch}");
    assert_eq!(git(&work, &["diff", "--cached"]), "");

    // 4. Branch-against-base auto-detects `origin/main` and shows feat's work (excluding `from_remote.txt`).
    let ResponseBody::ThreadDiff {
        patch,
        base_ref,
        labeled_turns,
        ..
    } = result(
        &follower.client,
        RequestBody::ThreadDiff {
            thread_id: thread.id,
            range: DiffRange::Branch { base: None },
            ignore_whitespace: false,
        },
    )
    else {
        panic!("expected ThreadDiff");
    };
    assert_eq!(base_ref.as_deref(), Some("origin/main"));
    assert!(patch.contains("+  line 2"), "{patch}");
    assert!(patch.contains("from_side.txt"), "{patch}");
    assert!(patch.contains("draft.txt"), "{patch}");
    assert!(!patch.contains("from_remote.txt"), "{patch}");
    assert_eq!(
        labeled_turns,
        vec![
            DiffTurnLabel {
                turn_id: turn2,
                kind: DiffTurnLabelKind::PulledAndMerged,
            },
            DiffTurnLabel {
                turn_id: turn3,
                kind: DiffTurnLabelKind::Merged,
            },
        ]
    );
}

#[test]
fn fork_retains_referenced_checkpoint_refs_until_fork_is_deleted_and_project_delete_cleans_up() {
    let tmp = TempGit::new();
    let repo = tmp.init_repo("fork-retain");
    let home = Home::new();
    let scenario = Scenario::claude()
        .with_turn(paused_turn("req-1", "Turn 1 reply"))
        .with_turn(paused_turn("req-2", "Turn 2 reply"));
    FakeClaude::install(&home, &scenario);
    let steady = home.start(options(&home));

    let (client, _) = home.connect();
    let ResponseBody::ProjectAdded { project } = result(
        &client,
        RequestBody::ProjectAdd {
            path: repo.to_string_lossy().into_owned(),
            title: None,
        },
    ) else {
        panic!("expected ProjectAdded");
    };

    let parent = create_thread_in(&client, &repo, Some(WorkspaceStrategy::Checkout));
    let follower = Follower::follow(home.connect().0, parent.id.clone());

    run_turn_with_edits(&follower, "Turn 1", "req-1", 1, || {
        fs::write(repo.join("tracked.txt"), "turn 1 change\n").unwrap();
    });
    let parent_items = run_turn_with_edits(&follower, "Turn 2", "req-2", 2, || {
        fs::write(repo.join("tracked.txt"), "turn 2 change\n").unwrap();
    });

    let parent_diffs = turn_diffs(&parent_items);
    assert_eq!(parent_diffs.len(), 2);
    let (t1_id, t1_start, t1_end) = parent_diffs[0].clone();
    let (_t2_id, t2_start, t2_end) = parent_diffs[1].clone();

    // Fork at Turn 1's AssistantMessage (before Turn 2): Fork copies Turn 1's `turn_diff` only.
    let t1_asst = find_assistant(&parent_items, "Turn 1 reply");
    let fork = follower.fork(t1_asst.id, Some("Fork at T1"));
    let fork_follower = Follower::follow(home.connect().0, fork.id.clone());
    let fork_items = fork_follower.wait_until("fork copied turn_diff", |items| {
        !turn_diffs(items).is_empty()
    });
    assert_eq!(
        turn_diffs(&fork_items),
        vec![(t1_id.clone(), t1_start.clone(), t1_end.clone())]
    );

    // Delete parent Thread directly while live Fork B still references Turn 1's checkpoints.
    let parent_id = parent.id.clone();
    steady
        .database()
        .write(move |tx| {
            db_threads::delete(
                tx,
                &parent_id,
                Timestamp::from_unix_millis(1_700_000_000_000).unwrap(),
            )
        })
        .unwrap();

    // Wait for post-delete cleanup (or invoke helper directly) to settle.
    wait_for("unreferenced Turn 2 refs deleted", || {
        ref_commit(&repo, t2_start.as_str(), None)
            .unwrap()
            .is_none()
            .then_some(())
    });
    // Also verify calling the public cleanup helper directly reports retention accurately.
    let report = cleanup_thread_refs(steady.database(), &parent.id, None).unwrap();
    assert!(
        report.retained_refs.contains(t1_start.as_str()),
        "{report:?}"
    );
    assert!(report.retained_refs.contains(t1_end.as_str()), "{report:?}");
    assert_eq!(ref_commit(&repo, t2_start.as_str(), None).unwrap(), None);
    assert_eq!(ref_commit(&repo, t2_end.as_str(), None).unwrap(), None);
    assert!(
        ref_commit(&repo, t1_start.as_str(), None)
            .unwrap()
            .is_some()
    );
    assert!(ref_commit(&repo, t1_end.as_str(), None).unwrap().is_some());

    // Fork B can STILL query Turn 1's diff even after parent Thread A was deleted!
    let ResponseBody::ThreadDiff { patch, .. } = result(
        &client,
        RequestBody::ThreadDiff {
            thread_id: fork.id.clone(),
            range: DiffRange::Turn { turn_id: t1_id },
            ignore_whitespace: false,
        },
    ) else {
        panic!("expected ThreadDiff on Fork");
    };
    assert!(patch.contains("+turn 1 change"), "{patch}");

    // Now delete the Project (which permanently deletes live Fork B) -> post-commit cleanup
    // deletes the previously retained Turn 1 refs too, leaving zero checkpoint refs in git and
    // zero rows in `checkpoints`, while keeping the repository on disk intact!
    assert_eq!(
        result(
            &client,
            RequestBody::ProjectDelete {
                project_id: project.id,
                confirm: true,
            },
        ),
        ResponseBody::ProjectDeleted { deleted_threads: 1 }
    );
    wait_for(
        "all checkpoint refs and rows cleaned after Fork deleted",
        || {
            let refs_empty = list_refs(&repo, "refs/stead/checkpoints/", None)
                .unwrap()
                .is_empty();
            let rows_empty = steady
                .database()
                .read(|conn| db_checkpoints::of_thread(conn, &parent.id))
                .unwrap()
                .is_empty();
            (refs_empty && rows_empty).then_some(())
        },
    );
    assert!(repo.join(".git").is_dir());
}

#[test]
fn dir_file_collision_preserves_ignored_files_and_rolls_back_cleanly() {
    let tmp = TempGit::new();
    let repo = tmp.init_repo("dir-file-collision");
    let thread_id = ThreadId::new("01KCP00000THREAD0000000005");
    let turn_id = TurnId::new("01KCP00000TURN000000000020");
    let sref = start_ref(&thread_id, &turn_id);

    // At Turn start, `morph` is a regular file.
    fs::write(repo.join("morph"), "original file\n").unwrap();
    capture_snapshot(&repo, Some(sref.as_str()), "start", None).unwrap();

    // During Turn, agent modifies `tracked.txt` and replaces `morph` with a directory holding both
    // a tracked/untracked file AND an ignored `.env.local`.
    fs::write(repo.join("tracked.txt"), "agent edit\n").unwrap();
    fs::remove_file(repo.join("morph")).unwrap();
    fs::create_dir_all(repo.join("morph")).unwrap();
    fs::write(repo.join("morph/nested.txt"), "nested file\n").unwrap();
    fs::write(repo.join("morph/.env.local"), "SECRET_INSIDE_MORPH=1\n").unwrap();

    // Restoring `start` must refuse to wipe `morph/.env.local`, roll back `morph/nested.txt` and
    // `tracked.txt` from `pre-rewind`, and leave `morph/.env.local` completely untouched.
    let err = restore_checkpoint(&repo, &thread_id, sref.as_str(), None).unwrap_err();
    assert!(
        matches!(err, RestoreError::RolledBack { .. }),
        "expected RolledBack on dir/ignored collision, got {err:?}"
    );
    assert_eq!(
        fs::read_to_string(repo.join("tracked.txt")).unwrap(),
        "agent edit\n"
    );
    assert_eq!(
        fs::read_to_string(repo.join("morph/nested.txt")).unwrap(),
        "nested file\n"
    );
    assert_eq!(
        fs::read_to_string(repo.join("morph/.env.local")).unwrap(),
        "SECRET_INSIDE_MORPH=1\n"
    );
}

#[test]
fn branch_diff_and_pull_merge_detection_avoid_false_positives() {
    let tmp = TempGit::new();
    let remote = tmp.init_repo("fp-remote");
    let work = tmp.path("fp-work");
    git(
        &tmp.dir,
        &["clone", remote.to_str().unwrap(), work.to_str().unwrap()],
    );
    git(&work, &["config", "user.email", "test@stead.example"]);
    git(&work, &["config", "user.name", "Stead Test"]);

    // Create a historical PR merge commit on remote `main` so a fast-forward pull brings in a
    // merge commit without performing a local merge.
    git(&remote, &["checkout", "-b", "pr-branch"]);
    fs::write(remote.join("pr.txt"), "from pr\n").unwrap();
    git(&remote, &["add", "pr.txt"]);
    git(&remote, &["commit", "-m", "pr commit"]);
    git(&remote, &["checkout", "main"]);
    fs::write(remote.join("main-only.txt"), "main\n").unwrap();
    git(&remote, &["add", "main-only.txt"]);
    git(&remote, &["commit", "-m", "main commit"]);
    git(&remote, &["merge", "--no-ff", "--no-edit", "pr-branch"]);

    let s_ff = capture_snapshot(&work, None, "before ff", None)
        .unwrap()
        .unwrap();
    git(&work, &["pull", "--ff-only", "origin", "main"]);
    let e_ff = capture_snapshot(&work, None, "after ff", None)
        .unwrap()
        .unwrap();
    let act_ff = detect_turn_activity(
        &work,
        s_ff.head_oid.as_deref(),
        s_ff.reflog_count,
        e_ff.head_oid.as_deref(),
        e_ff.reflog_count,
        None,
    );
    assert_eq!(
        act_ff,
        TurnGitActivity {
            pulled: true,
            merged: false,
        },
        "fast-forward pull of a remote merge commit must be Pulled only: {act_ff:?}"
    );

    // Checking out a branch whose history contains a merge commit must NOT be labelled Merged.
    git(&work, &["checkout", "-b", "other"]);
    fs::write(work.join("other.txt"), "other\n").unwrap();
    git(&work, &["add", "other.txt"]);
    git(&work, &["commit", "-m", "other commit"]);
    git(&work, &["checkout", "main~1"]);
    let s_co = capture_snapshot(&work, None, "before co", None)
        .unwrap()
        .unwrap();
    git(&work, &["checkout", "other"]);
    let e_co = capture_snapshot(&work, None, "after co", None)
        .unwrap()
        .unwrap();
    let act_co = detect_turn_activity(
        &work,
        s_co.head_oid.as_deref(),
        s_co.reflog_count,
        e_co.head_oid.as_deref(),
        e_co.reflog_count,
        None,
    );
    assert_eq!(
        act_co,
        TurnGitActivity {
            pulled: false,
            merged: false,
        },
        "git checkout must not be labelled Merged: {act_co:?}"
    );

    // Pushing `other` to `origin/other` with no `refs/remotes/origin/HEAD` must still diff
    // against `origin/main`, NOT `origin/other` (which would return an empty diff).
    git(&work, &["symbolic-ref", "-d", "refs/remotes/origin/HEAD"]);
    git(&work, &["push", "-u", "origin", "other"]);
    let (base_ref, diff) = diff_branch(&work, None, false, None, &|| false).unwrap();
    assert_eq!(base_ref, "origin/main");
    assert!(
        diff.patch.contains("other.txt"),
        "pushed feature branch should diff against origin/main: {}",
        diff.patch
    );
}

#[test]
fn rewind_to_assistant_preserves_turn_diff_for_later_fork_and_cleanup_deletes_orphan_pending_ref() {
    let tmp = TempGit::new();
    let repo = tmp.init_repo("rewind-fork-pending");
    let home = Home::new();
    FakeClaude::install(
        &home,
        &Scenario::claude().with_turn(paused_turn("req-1", "Turn 1 reply")),
    );
    let steady = home.start(options(&home));

    let (client, _) = home.connect();
    let parent = create_thread_in(&client, &repo, None);
    let follower = Follower::follow(home.connect().0, parent.id.clone());
    let items = run_turn_with_edits(&follower, "Turn 1", "req-1", 1, || {
        fs::write(repo.join("tracked.txt"), "turn 1 edit\n").unwrap();
    });
    let (t1_id, t1_start, t1_end) = turn_diffs(&items).pop().unwrap();
    let t1_asst = find_assistant(&items, "Turn 1 reply");

    // Rewind to Turn 1's AssistantMessage (marks `TurnDiff` rewound in parent log), then Fork at
    // Turn 1's AssistantMessage -> Fork must STILL copy `TurnDiff` so Turn 1 refs stay live.
    assert!(matches!(
        result(
            &client,
            RequestBody::ThreadRewind {
                thread_id: parent.id.clone(),
                target_item_id: t1_asst.id.clone(),
                mode: RewindMode::FilesToo,
            },
        ),
        ResponseBody::ThreadRewound { .. }
    ));
    let fork = follower.fork(t1_asst.id, Some("Fork after rewind"));
    let fork_follower = Follower::follow(home.connect().0, fork.id.clone());
    let fork_items = fork_follower.wait_until("fork copied rewound turn_diff", |items| {
        !turn_diffs(items).is_empty()
    });
    assert_eq!(
        turn_diffs(&fork_items),
        vec![(t1_id, t1_start.clone(), t1_end.clone())]
    );

    // Deleting parent retains Turn 1 refs because live Fork still references them.
    let parent_id = parent.id.clone();
    steady
        .database()
        .write(move |tx| {
            db_threads::delete(
                tx,
                &parent_id,
                Timestamp::from_unix_millis(1_700_000_000_000).unwrap(),
            )
        })
        .unwrap();
    let report = cleanup_thread_refs(steady.database(), &parent.id, None).unwrap();
    assert!(
        report.retained_refs.contains(t1_start.as_str()),
        "{report:?}"
    );
    assert!(report.retained_refs.contains(t1_end.as_str()), "{report:?}");

    // Thread deleted before `TurnStarted` with only a `pending-start` ref + `pending_checkpoints`
    // row: post-delete cleanup removes both the hidden git ref and the `pending_checkpoints` row.
    let orphan_thread = create_thread_in(&client, &repo, None);
    let pin = pending_start_ref(&orphan_thread.id);
    let snap = capture_snapshot(&repo, Some(pin.as_str()), "pending start", None)
        .unwrap()
        .unwrap();
    let orphan_id = orphan_thread.id.clone();
    steady
        .database()
        .write(move |tx| {
            db_checkpoints::set_pending_start(
                tx,
                &orphan_id,
                &PendingStart {
                    repo: snap.repo,
                    commit_oid: snap.commit_oid,
                    head_oid: snap.head_oid,
                    reflog_count: snap.reflog_count,
                },
            )?;
            db_threads::delete(
                tx,
                &orphan_id,
                Timestamp::from_unix_millis(1_700_000_000_001).unwrap(),
            )?;
            Ok(())
        })
        .unwrap();
    wait_for("orphan pending-start ref and row deleted", || {
        let ref_gone = ref_commit(&repo, pin.as_str(), None).unwrap().is_none();
        let row_gone = steady
            .database()
            .read(|conn| db_checkpoints::pending_start(conn, &orphan_thread.id))
            .unwrap()
            .is_none();
        (ref_gone && row_gone).then_some(())
    });

    // Calling `cleanup_thread_refs` directly on a crashed/recovered deleted Thread with only a
    // `pending-start` ref reports it in `CleanupReport::deleted_refs` and removes the row.
    let recovered_id = ThreadId::new("01KCP00000ORPHAN0000000001");
    let recovered_pin = pending_start_ref(&recovered_id);
    let recovered_snap = capture_snapshot(&repo, Some(recovered_pin.as_str()), "recovered", None)
        .unwrap()
        .unwrap();
    let recovered_for_tx = recovered_id.clone();
    steady
        .database()
        .write(move |tx| {
            db_checkpoints::set_pending_start(
                tx,
                &recovered_for_tx,
                &PendingStart {
                    repo: recovered_snap.repo,
                    commit_oid: recovered_snap.commit_oid,
                    head_oid: recovered_snap.head_oid,
                    reflog_count: recovered_snap.reflog_count,
                },
            )
        })
        .unwrap();
    let orphan_report = cleanup_thread_refs(steady.database(), &recovered_id, None).unwrap();
    assert!(
        orphan_report.deleted_refs.contains(recovered_pin.as_str()),
        "orphan pending-start ref should be deleted: {orphan_report:?}"
    );
    assert_eq!(
        ref_commit(&repo, recovered_pin.as_str(), None).unwrap(),
        None
    );
    assert_eq!(
        steady
            .database()
            .read(|conn| db_checkpoints::pending_start(conn, &recovered_id))
            .unwrap(),
        None
    );
}

#[test]
fn unignored_then_ignored_file_is_never_clobbered_or_deleted_on_restore_or_rollback() {
    let tmp = TempGit::new();
    let repo = tmp.init_repo("ignored-plan-added");
    let thread_id = ThreadId::new("01KCP00000THREAD0000000006");
    let turn_id = TurnId::new("01KCP00000TURN000000000030");
    let sref = start_ref(&thread_id, &turn_id);

    // At Turn start, `secret.env` (tracked) and `draft.env` (untracked) are NOT ignored, and
    // `morph` is a regular file.
    fs::write(repo.join("secret.env"), "TEMPLATE=placeholder\n").unwrap();
    fs::write(repo.join("morph"), "file at start\n").unwrap();
    git(&repo, &["add", "secret.env", "morph"]);
    git(
        &repo,
        &["commit", "-m", "add template secret.env and morph"],
    );
    fs::write(repo.join("draft.env"), "DRAFT=v0\n").unwrap();
    capture_snapshot(&repo, Some(sref.as_str()), "start", None).unwrap();

    // Later, the user adds `secret.env` and `draft.env` to `.gitignore`, untracks `secret.env`
    // and commits the untrack, puts real secrets inside both, adds an agent file `agent_only.txt`,
    // and edits `tracked.txt`.
    fs::write(
        repo.join(".gitignore"),
        ".env.local\nignored_dir/\nsecret.env\ndraft.env\n",
    )
    .unwrap();
    git(&repo, &["rm", "--cached", "secret.env"]);
    git(&repo, &["add", ".gitignore"]);
    git(&repo, &["commit", "-m", "ignore secret.env and draft.env"]);
    fs::write(repo.join("secret.env"), "PROD_SECRET=must-survive\n").unwrap();
    fs::write(repo.join("draft.env"), "DRAFT_SECRET=must-survive\n").unwrap();
    fs::write(repo.join("agent_only.txt"), "added in turn\n").unwrap();
    fs::write(repo.join("tracked.txt"), "modified in turn\n").unwrap();

    // Case 1: direct restore to `start` puts `secret.env` and `draft.env` in `plan.added` because
    // `pre-rewind` excludes ignored files. Restore must refuse before overwriting either, roll
    // back `agent_only.txt` (`plan.delete`), and leave both ignored files untouched.
    let err = restore_checkpoint(&repo, &thread_id, sref.as_str(), None).unwrap_err();
    assert!(
        matches!(err, RestoreError::RolledBack { .. }),
        "expected RolledBack when ignored file sits at plan.added, got {err:?}"
    );
    assert_eq!(
        fs::read_to_string(repo.join("secret.env")).unwrap(),
        "PROD_SECRET=must-survive\n",
        "ignored file at plan.added must not be clobbered or deleted"
    );
    assert_eq!(
        fs::read_to_string(repo.join("draft.env")).unwrap(),
        "DRAFT_SECRET=must-survive\n",
        "untracked-then-ignored file at plan.added must not be clobbered or deleted"
    );
    assert_eq!(
        fs::read_to_string(repo.join("agent_only.txt")).unwrap(),
        "added in turn\n",
        "plan.delete must be restored after pre-checkout refusal"
    );
    assert_eq!(
        fs::read_to_string(repo.join("tracked.txt")).unwrap(),
        "modified in turn\n"
    );

    // Case 2: even when another path (`morph` dir containing `.env.local`) triggers a pre-checkout
    // refusal while `secret.env`/`draft.env` are also in `plan.added`, rollback must NOT delete
    // them.
    fs::remove_file(repo.join("morph")).unwrap();
    fs::create_dir_all(repo.join("morph")).unwrap();
    fs::write(repo.join("morph/nested.txt"), "nested\n").unwrap();
    fs::write(repo.join("morph/.env.local"), "KEEP_MORPH_SECRET=1\n").unwrap();
    let err2 = restore_checkpoint(&repo, &thread_id, sref.as_str(), None).unwrap_err();
    assert!(
        matches!(err2, RestoreError::RolledBack { .. }),
        "expected RolledBack, got {err2:?}"
    );
    assert_eq!(
        fs::read_to_string(repo.join("secret.env")).unwrap(),
        "PROD_SECRET=must-survive\n",
        "pre-checkout refusal on another path must never delete ignored file at plan.added"
    );
    assert_eq!(
        fs::read_to_string(repo.join("draft.env")).unwrap(),
        "DRAFT_SECRET=must-survive\n"
    );
    assert_eq!(
        fs::read_to_string(repo.join("morph/nested.txt")).unwrap(),
        "nested\n"
    );
    assert_eq!(
        fs::read_to_string(repo.join("morph/.env.local")).unwrap(),
        "KEEP_MORPH_SECRET=1\n"
    );
}

#[test]
fn applied_restore_rollback_preserves_unrelated_concurrent_files() {
    let tmp = TempGit::new();
    let repo = tmp.init_repo("concurrent-rollback");
    let thread_id = ThreadId::new("01KCP00000THREAD0000000007");
    let turn_id = TurnId::new("01KCP00000TURN000000000031");
    let sref = start_ref(&thread_id, &turn_id);

    fs::write(repo.join("only_at_start.txt"), "start only\n").unwrap();
    capture_snapshot(&repo, Some(sref.as_str()), "start", None).unwrap();

    fs::write(repo.join("tracked.txt"), "edited before rewind\n").unwrap();
    fs::remove_file(repo.join("only_at_start.txt")).unwrap();
    fs::write(repo.join("agent_added.txt"), "agent added\n").unwrap();

    let applied = restore_checkpoint(&repo, &thread_id, sref.as_str(), None).unwrap();
    assert_eq!(
        fs::read_to_string(repo.join("tracked.txt")).unwrap(),
        "line 1\nline 2\n"
    );
    assert!(repo.join("only_at_start.txt").exists());
    assert!(!repo.join("agent_added.txt").exists());

    // Simulate a concurrent Turn or new Thread writing an unrelated file before the DB commit
    // refuses the rewind and triggers `applied.rollback(None)`.
    fs::write(repo.join("concurrent.txt"), "created concurrently\n").unwrap();

    applied.rollback(None).unwrap();

    assert_eq!(
        fs::read_to_string(repo.join("tracked.txt")).unwrap(),
        "edited before rewind\n"
    );
    assert!(!repo.join("only_at_start.txt").exists());
    assert_eq!(
        fs::read_to_string(repo.join("agent_added.txt")).unwrap(),
        "agent added\n"
    );
    assert_eq!(
        fs::read_to_string(repo.join("concurrent.txt")).unwrap(),
        "created concurrently\n",
        "rollback must revert only paths touched by the restore and preserve concurrent files"
    );
}

#[test]
fn rollback_refuses_directory_collisions_and_remove_paths_preserves_unexpected_directories() {
    let tmp = TempGit::new();

    // 1a. `file -> dir` forward restore succeeds (`morph` file -> `morph/a.txt`), then a
    //     concurrent file lands inside `morph/` before `AppliedRestore::rollback`: rollback must
    //     refuse instead of letting `git checkout-index --force` wipe `morph/concurrent.txt`,
    //     keeping `pre-rewind` intact for recovery.
    let repo_concurrent = tmp.init_repo("rollback-dir-concurrent");
    let thread_id = ThreadId::new("01KCP00000THREAD0000000008");
    let turn_id = TurnId::new("01KCP00000TURN000000000032");
    let sref = start_ref(&thread_id, &turn_id);
    fs::create_dir_all(repo_concurrent.join("morph")).unwrap();
    fs::write(repo_concurrent.join("morph/a.txt"), "start dir file\n").unwrap();
    capture_snapshot(&repo_concurrent, Some(sref.as_str()), "start", None).unwrap();

    fs::remove_dir_all(repo_concurrent.join("morph")).unwrap();
    fs::write(repo_concurrent.join("morph"), "pre-rewind file\n").unwrap();
    fs::write(repo_concurrent.join("tracked.txt"), "edited in turn\n").unwrap();

    let applied = restore_checkpoint(&repo_concurrent, &thread_id, sref.as_str(), None).unwrap();
    assert_eq!(
        fs::read_to_string(repo_concurrent.join("morph/a.txt")).unwrap(),
        "start dir file\n"
    );
    fs::write(
        repo_concurrent.join("morph/concurrent.txt"),
        "concurrent write\n",
    )
    .unwrap();

    let err = applied.rollback(None).unwrap_err();
    assert!(
        err.contains("morph"),
        "expected rollback refusal mentioning morph, got: {err}"
    );
    assert_eq!(
        fs::read_to_string(repo_concurrent.join("morph/concurrent.txt")).unwrap(),
        "concurrent write\n",
        "rollback must never recursively delete a concurrent file in a restored directory"
    );
    assert!(
        ref_commit(&repo_concurrent, applied.pre_rewind_ref().as_str(), None)
            .unwrap()
            .is_some(),
        "pre-rewind safety ref must remain intact after refused rollback"
    );
    // Once the conflicting concurrent file is cleared, rollback completes cleanly from `pre-rewind`.
    fs::remove_file(repo_concurrent.join("morph/concurrent.txt")).unwrap();
    applied.rollback(None).unwrap();
    assert_eq!(
        fs::read_to_string(repo_concurrent.join("morph")).unwrap(),
        "pre-rewind file\n"
    );
    assert_eq!(
        fs::read_to_string(repo_concurrent.join("tracked.txt")).unwrap(),
        "edited in turn\n"
    );

    // 1b. Same `file -> dir` rollback guard when an ignored file (`.env.local`) lands inside
    //     `morph/` before `AppliedRestore::rollback`.
    let repo_ignored = tmp.init_repo("rollback-dir-ignored");
    fs::create_dir_all(repo_ignored.join("morph")).unwrap();
    fs::write(repo_ignored.join("morph/a.txt"), "start dir file\n").unwrap();
    capture_snapshot(&repo_ignored, Some(sref.as_str()), "start", None).unwrap();

    fs::remove_dir_all(repo_ignored.join("morph")).unwrap();
    fs::write(repo_ignored.join("morph"), "pre-rewind file\n").unwrap();

    let applied_ignored =
        restore_checkpoint(&repo_ignored, &thread_id, sref.as_str(), None).unwrap();
    fs::write(repo_ignored.join("morph/.env.local"), "SECRET=keep-me\n").unwrap();

    let err_ignored = applied_ignored.rollback(None).unwrap_err();
    assert!(
        err_ignored.contains("morph"),
        "expected rollback refusal mentioning morph, got: {err_ignored}"
    );
    assert_eq!(
        fs::read_to_string(repo_ignored.join("morph/.env.local")).unwrap(),
        "SECRET=keep-me\n",
        "rollback must never delete an ignored file inside a restored directory"
    );
    assert!(
        ref_commit(
            &repo_ignored,
            applied_ignored.pre_rewind_ref().as_str(),
            None
        )
        .unwrap()
        .is_some()
    );

    // 1c. Delete-only restore (`plan.checkout` empty, `!checked_out` rollback branch) also refuses
    //     to wipe a non-empty directory created at a deleted path before `AppliedRestore::rollback`.
    let repo_del_only = tmp.init_repo("rollback-delete-only");
    capture_snapshot(&repo_del_only, Some(sref.as_str()), "start", None).unwrap();
    fs::write(repo_del_only.join("agent_only.txt"), "agent file\n").unwrap();
    let applied_del = restore_checkpoint(&repo_del_only, &thread_id, sref.as_str(), None).unwrap();
    assert!(!repo_del_only.join("agent_only.txt").exists());
    fs::create_dir_all(repo_del_only.join("agent_only.txt")).unwrap();
    fs::write(
        repo_del_only.join("agent_only.txt/nested.txt"),
        "concurrent nested\n",
    )
    .unwrap();
    let err_del = applied_del.rollback(None).unwrap_err();
    assert!(
        err_del.contains("agent_only.txt"),
        "expected delete-only rollback refusal, got: {err_del}"
    );
    assert_eq!(
        fs::read_to_string(repo_del_only.join("agent_only.txt/nested.txt")).unwrap(),
        "concurrent nested\n"
    );

    // 2. `remove_paths` directory collision: between capturing `pre-rewind` and unlinking
    //    `plan.delete`, one path in `plan.delete` (`morph`) becomes a non-empty directory while
    //    another path (`other_del.txt`) is also in `plan.delete`. `remove_paths` must reject
    //    before unlinking anything, and rollback must never pass `morph` to `git checkout-index`.
    let repo_remove = tmp.init_repo("remove-paths-dir-collision");
    capture_snapshot(&repo_remove, Some(sref.as_str()), "start", None).unwrap();
    fs::write(repo_remove.join("other_del.txt"), "other pre-rewind\n").unwrap();
    fs::write(repo_remove.join("morph"), "morph pre-rewind\n").unwrap();
    fs::write(repo_remove.join("tracked.txt"), "edited before collision\n").unwrap();

    let err_remove = restore_checkpoint_with_hooks(
        &repo_remove,
        &thread_id,
        sref.as_str(),
        None,
        |wt| {
            fs::remove_file(wt.join("morph")).unwrap();
            fs::create_dir_all(wt.join("morph")).unwrap();
            fs::write(wt.join("morph/keep.txt"), "unexpected dir content\n").unwrap();
            Ok(())
        },
        |_| Ok(()),
    )
    .unwrap_err();
    match err_remove {
        RestoreError::RolledBack {
            cause,
            pre_rewind_ref: got_ref,
        } => {
            assert!(
                cause.contains("expected file at `morph`, found directory"),
                "unexpected cause: {cause}"
            );
            assert_eq!(got_ref, pre_rewind_ref(&thread_id));
        }
        other => panic!("expected RolledBack on remove_paths directory collision, got {other:?}"),
    }
    assert_eq!(
        fs::read_to_string(repo_remove.join("morph/keep.txt")).unwrap(),
        "unexpected dir content\n",
        "remove_paths directory refusal must never hand the directory to rollback checkout"
    );
    assert_eq!(
        fs::read_to_string(repo_remove.join("other_del.txt")).unwrap(),
        "other pre-rewind\n",
        "pre-validation must leave other plan.delete files untouched"
    );
    assert_eq!(
        fs::read_to_string(repo_remove.join("tracked.txt")).unwrap(),
        "edited before collision\n"
    );
}

#[test]
fn file_rewind_to_turn_started_restores_start_checkpoint_and_stays_consistent() {
    let tmp = TempGit::new();
    let repo = tmp.init_repo("rewind-turn-started");
    fs::write(repo.join("file.txt"), "v0\n").unwrap();
    git(&repo, &["add", "file.txt"]);
    git(&repo, &["commit", "-m", "add file.txt"]);

    let home = Home::new();
    FakeClaude::install(
        &home,
        &Scenario::claude().with_turn(paused_turn("req-1", "Turn 1 done")),
    );
    let _steady = home.start(options(&home));

    let (client, _) = home.connect();
    let thread = create_thread_in(&client, &repo, None);
    let follower = Follower::follow(client, thread.id.clone());

    let items = run_turn_with_edits(&follower, "Modify file", "req-1", 1, || {
        fs::write(repo.join("file.txt"), "v1\n").unwrap();
        fs::write(repo.join("added.txt"), "from turn 1\n").unwrap();
    });
    let turn_started = items
        .iter()
        .find(|item| item.scope.is_none() && matches!(item.kind, ItemKind::TurnStarted { .. }))
        .expect("TurnStarted item present")
        .clone();

    let ResponseBody::ThreadRewound { rewind_id } = result(
        &follower.client,
        RequestBody::ThreadRewind {
            thread_id: thread.id.clone(),
            target_item_id: turn_started.id,
            mode: RewindMode::FilesToo,
        },
    ) else {
        panic!("expected ThreadRewound for TurnStarted");
    };
    assert_eq!(
        fs::read_to_string(repo.join("file.txt")).unwrap(),
        "v0\n",
        "rewinding to TurnStarted must restore the Turn's start checkpoint"
    );
    assert!(!repo.join("added.txt").exists());

    // Whole-Thread diff is now empty (matching files on disk).
    let ResponseBody::ThreadDiff { patch, .. } = result(
        &follower.client,
        RequestBody::ThreadDiff {
            thread_id: thread.id.clone(),
            range: DiffRange::Thread,
            ignore_whitespace: false,
        },
    ) else {
        panic!("expected ThreadDiff");
    };
    assert!(patch.is_empty(), "expected empty Thread diff, got {patch}");

    // Subsequent rewind to the Rewind marker stays at `start` (`v0`).
    let after = follower.wait_until("rewind marker", |items| {
        items.iter().any(|item| {
            matches!(&item.kind, ItemKind::Rewind { rewind_id: rid, .. } if *rid == rewind_id)
        })
    });
    let marker = after
        .iter()
        .find(|item| {
            matches!(&item.kind, ItemKind::Rewind { rewind_id: rid, .. } if *rid == rewind_id)
        })
        .unwrap()
        .clone();
    fs::write(repo.join("file.txt"), "dirty\n").unwrap();
    assert!(matches!(
        result(
            &follower.client,
            RequestBody::ThreadRewind {
                thread_id: thread.id,
                target_item_id: marker.id,
                mode: RewindMode::FilesToo,
            },
        ),
        ResponseBody::ThreadRewound { .. }
    ));
    assert_eq!(fs::read_to_string(repo.join("file.txt")).unwrap(), "v0\n");
}

#[test]
fn cleanup_serializes_concurrent_calls_skips_active_holders_and_defers_unsynced_missing_repo() {
    let tmp = TempGit::new();
    let repo = tmp.init_repo("concurrent-cleanup");
    let home = Home::new();
    let steady = home.start(options(&home));

    // 1. Multiple deleted Threads in the same repo cleaned concurrently across threads: serialized
    //    without `.lock` contention, leaving zero refs and zero DB rows.
    let mut thread_ids = Vec::new();
    for idx in 0..6 {
        let tid = ThreadId::new(format!("01KCP00000CONC00000000000{idx}"));
        let turn_id = TurnId::new(format!("01KCP00000TURNC0000000000{idx}"));
        let sref = start_ref(&tid, &turn_id);
        let eref = end_ref(&tid, &turn_id);
        let s_snap = capture_snapshot(&repo, Some(sref.as_str()), "s", None)
            .unwrap()
            .unwrap();
        let e_snap = capture_snapshot(&repo, Some(eref.as_str()), "e", None)
            .unwrap()
            .unwrap();
        let tid_tx = tid.clone();
        steady
            .database()
            .write(move |tx| {
                db_checkpoints::record_start(
                    tx,
                    &NewTurnStart {
                        thread_id: tid_tx.clone(),
                        turn_id: turn_id.clone(),
                        repo: s_snap.repo,
                        start_ref: sref,
                        start_commit: s_snap.commit_oid,
                        start_head: s_snap.head_oid,
                        start_reflog_count: s_snap.reflog_count,
                    },
                )?;
                db_checkpoints::record_end(
                    tx,
                    &tid_tx,
                    &turn_id,
                    &TurnEndUpdate {
                        end_ref: eref,
                        end_commit: e_snap.commit_oid,
                        end_head: e_snap.head_oid,
                        pulled: false,
                        merged: false,
                    },
                )?;
                Ok(())
            })
            .unwrap();
        thread_ids.push(tid);
    }

    // Add a deleted Thread A that STILL has a row in `holders` (simulating a stopping runner):
    // concurrent cleanups for other Threads must NOT sweep A's refs or rows prematurely.
    let active_deleted_id = ThreadId::new("01KCP00000ACTIVEDEL0000001");
    let active_turn_id = TurnId::new("01KCP00000ACTIVETURN000001");
    let active_sref = start_ref(&active_deleted_id, &active_turn_id);
    let active_snap = capture_snapshot(&repo, Some(active_sref.as_str()), "active", None)
        .unwrap()
        .unwrap();
    let active_holder_id = HolderId::new("01KCP00000HOLDER0000000001").unwrap();
    {
        let active_id = active_deleted_id.clone();
        let holder_id = active_holder_id.clone();
        let sref = active_sref.clone();
        let turn_id = active_turn_id.clone();
        let fake_sock = tmp.path("fake.sock");
        let fake_spool = tmp.path("fake.spool");
        steady
            .database()
            .write(move |tx| {
                db_checkpoints::record_start(
                    tx,
                    &NewTurnStart {
                        thread_id: active_id.clone(),
                        turn_id,
                        repo: active_snap.repo,
                        start_ref: sref,
                        start_commit: active_snap.commit_oid,
                        start_head: active_snap.head_oid,
                        start_reflog_count: active_snap.reflog_count,
                    },
                )?;
                db_holders::insert(
                    tx,
                    &Holder {
                        id: holder_id,
                        kind: HolderKind::Pipe,
                        owner: HolderOwner::Thread(active_id),
                        paths: HolderPaths::new(fake_sock, fake_spool),
                        pid: None,
                        protocol_version: None,
                        state: HolderState::Running,
                        cursor: 0,
                    },
                )?;
                Ok(())
            })
            .unwrap();
    }

    // Add a deleted Thread whose `repo` points to a non-git directory (so `list_refs` fails):
    // `cleanup_thread_refs` must NOT delete its `pending_checkpoints` row after the failed sweep.
    let failing_dir = tmp.path("not-a-git-repo-dir");
    fs::create_dir_all(&failing_dir).unwrap();
    let failing_id = ThreadId::new("01KCP00000FAILING000000001");
    let failing_turn_id = TurnId::new("01KCP00000FAILTURN00000001");
    {
        let fid = failing_id.clone();
        let dir_str = failing_dir.to_string_lossy().into_owned();
        steady
            .database()
            .write(move |tx| {
                db_checkpoints::record_start(
                    tx,
                    &NewTurnStart {
                        thread_id: fid.clone(),
                        turn_id: failing_turn_id,
                        repo: dir_str.clone(),
                        start_ref: start_ref(&fid, &TurnId::new("01KCP00000FAILTURN00000001")),
                        start_commit: "0000000000000000000000000000000000000000".to_owned(),
                        start_head: None,
                        start_reflog_count: 0,
                    },
                )?;
                db_checkpoints::set_pending_start(
                    tx,
                    &fid,
                    &PendingStart {
                        repo: dir_str,
                        commit_oid: "0000000000000000000000000000000000000000".to_owned(),
                        head_oid: None,
                        reflog_count: 0,
                    },
                )?;
                Ok(())
            })
            .unwrap();
    }

    std::thread::scope(|scope| {
        for tid in &thread_ids {
            let db = steady.database();
            scope.spawn(move || {
                cleanup_thread_refs(db, tid, None).unwrap();
            });
        }
    });

    // All 6 idle deleted Threads' refs and rows are gone, while `active_deleted_id` (still in
    // `holders`) kept its ref and row, and `failing_id` kept its `pending_checkpoints` row.
    for tid in &thread_ids {
        assert!(
            steady
                .database()
                .read(|conn| db_checkpoints::of_thread(conn, tid))
                .unwrap()
                .is_empty()
        );
    }
    assert!(
        ref_commit(&repo, active_sref.as_str(), None)
            .unwrap()
            .is_some(),
        "deleted Thread still in holders must not be swept by another Thread's cleanup"
    );
    assert!(
        steady
            .database()
            .read(|conn| db_checkpoints::pending_start(conn, &failing_id))
            .unwrap()
            .is_some(),
        "failed sweep must not delete pending_checkpoints"
    );

    // Once `active_deleted_id`'s holder ends, its own cleanup deletes its ref and row.
    steady
        .database()
        .write(move |tx| db_holders::delete(tx, &active_holder_id))
        .unwrap();
    cleanup_thread_refs(steady.database(), &active_deleted_id, None).unwrap();
    assert_eq!(ref_commit(&repo, active_sref.as_str(), None).unwrap(), None);

    // 2. `sync_unsynced_refs` leaves `refs_synced = 0` for a live Thread whose repo directory is
    //    temporarily absent, then promotes the refs and removes stale pending refs once it returns.
    let (client, _) = home.connect();
    let temp_repo = tmp.init_repo("vanishing-repo");
    let live_thread = create_thread_in(&client, &temp_repo, None);
    let live_turn = TurnId::new("01KCP00000LIVETURN00000001");
    let live_sref = start_ref(&live_thread.id, &live_turn);
    let live_eref = end_ref(&live_thread.id, &live_turn);
    let p_start = pending_start_ref(&live_thread.id);
    let p_end = pending_end_ref(&live_thread.id);
    let s_snap = capture_snapshot(&temp_repo, Some(p_start.as_str()), "s", None)
        .unwrap()
        .unwrap();
    let e_snap = capture_snapshot(&temp_repo, Some(p_end.as_str()), "e", None)
        .unwrap()
        .unwrap();
    {
        let tid = live_thread.id.clone();
        let turn_id = live_turn.clone();
        let sref = live_sref.clone();
        let eref = live_eref.clone();
        steady
            .database()
            .write(move |tx| {
                db_checkpoints::record_start(
                    tx,
                    &NewTurnStart {
                        thread_id: tid.clone(),
                        turn_id: turn_id.clone(),
                        repo: s_snap.repo,
                        start_ref: sref,
                        start_commit: s_snap.commit_oid,
                        start_head: s_snap.head_oid,
                        start_reflog_count: s_snap.reflog_count,
                    },
                )?;
                db_checkpoints::record_end(
                    tx,
                    &tid,
                    &turn_id,
                    &TurnEndUpdate {
                        end_ref: eref,
                        end_commit: e_snap.commit_oid,
                        end_head: e_snap.head_oid,
                        pulled: false,
                        merged: false,
                    },
                )?;
                Ok(())
            })
            .unwrap();
    }

    let parked = tmp.path("vanishing-repo-parked");
    fs::rename(&temp_repo, &parked).unwrap();
    sync_unsynced_refs(steady.database(), None).unwrap();
    assert!(
        !steady
            .database()
            .read(|conn| db_checkpoints::get(conn, &live_thread.id, &live_turn))
            .unwrap()
            .unwrap()
            .refs_synced,
        "live Thread must stay unsynced while its repo is temporarily absent"
    );

    fs::rename(&parked, &temp_repo).unwrap();
    sync_unsynced_refs(steady.database(), None).unwrap();
    assert!(
        steady
            .database()
            .read(|conn| db_checkpoints::get(conn, &live_thread.id, &live_turn))
            .unwrap()
            .unwrap()
            .refs_synced
    );
    assert!(
        ref_commit(&temp_repo, live_sref.as_str(), None)
            .unwrap()
            .is_some()
    );
    assert!(
        ref_commit(&temp_repo, live_eref.as_str(), None)
            .unwrap()
            .is_some()
    );
    assert_eq!(
        ref_commit(&temp_repo, p_start.as_str(), None).unwrap(),
        None
    );
    assert_eq!(ref_commit(&temp_repo, p_end.as_str(), None).unwrap(), None);
}

/// Rewinds to before the message, restoring its files too.
fn rewind_before(follower: &Follower, message: &Item, mode: RewindMode) {
    let body = RequestBody::ThreadRewindBefore {
        thread_id: follower.thread_id.clone(),
        item_id: message.id.clone(),
        mode,
    };
    let ResponseBody::ThreadRewound { .. } = result(&follower.client, body) else {
        panic!("expected ThreadRewound");
    };
}

#[test]
fn file_rewind_before_a_message_restores_what_was_there_when_it_was_sent() {
    let tmp = TempGit::new();
    let repo = tmp.init_repo("rewind-before");
    let file = repo.join("tracked.txt");
    let read = || fs::read_to_string(&file).unwrap();

    let home = Home::new();
    let claude = FakeClaude::install(
        &home,
        &Scenario::claude()
            .with_turn(paused_turn("req-1", "Turn 1 done"))
            .with_turn(paused_turn("req-2", "Turn 2 done")),
    );
    let _steady = home.start(options(&home));
    let (client, _) = home.connect();
    let thread = create_thread_in(&client, &repo, None);
    let follower = Follower::follow(client, thread.id);

    run_turn_with_edits(&follower, "Do turn 1", "req-1", 1, || {
        fs::write(&file, "turn 1\n").unwrap();
    });
    // The owner edits by hand between the Turns.
    fs::write(&file, "by hand\n").unwrap();
    let items = run_turn_with_edits(&follower, "Do turn 2", "req-2", 2, || {
        fs::write(&file, "turn 2\n").unwrap();
    });

    rewind_before(
        &follower,
        &find_user(&items, "Do turn 2"),
        RewindMode::FilesToo,
    );
    assert_eq!(read(), "by hand\n");

    // What a Rewind of the conversation alone left in the files stays when the message that is
    // sent after it is rewound with them.
    claude.script(&Scenario::claude().with_turn(paused_turn("req-3", "Turn 3 done")));
    let items = run_turn_with_edits(&follower, "Do turn 3", "req-3", 3, || {
        fs::write(&file, "turn 3\n").unwrap();
    });
    rewind_before(
        &follower,
        &find_user(&items, "Do turn 3"),
        RewindMode::ConversationOnly,
    );
    assert_eq!(read(), "turn 3\n");
    claude.script(&Scenario::claude().with_turn(paused_turn("req-4", "Turn 4 done")));
    let items = run_turn_with_edits(&follower, "Do turn 4", "req-4", 4, || {
        fs::write(&file, "turn 4\n").unwrap();
    });
    rewind_before(
        &follower,
        &find_user(&items, "Do turn 4"),
        RewindMode::FilesToo,
    );
    assert_eq!(read(), "turn 3\n");

    // Before the first message there is nothing left but the files that it started with.
    rewind_before(
        &follower,
        &find_user(&items, "Do turn 1"),
        RewindMode::FilesToo,
    );
    assert_eq!(read(), "line 1\nline 2\n");
}

#[test]
fn file_rewind_before_a_steering_message_is_refused() {
    let tmp = TempGit::new();
    let repo = tmp.init_repo("rewind-before-steer");
    let file = repo.join("tracked.txt");

    let home = Home::new();
    let turn = paused_turn("req-1", "Turn 1 done").with_action(Action::ConsumeSteers);
    FakeClaude::install(&home, &Scenario::claude().with_turn(turn));
    let _steady = home.start(options(&home));
    let (client, _) = home.connect();
    let thread = create_thread_in(&client, &repo, None);
    let follower = Follower::follow(client, thread.id.clone());

    let items = run_turn_with_edits(&follower, "Do turn 1", "req-1", 1, || {
        fs::write(&file, "turn 1\n").unwrap();
        let body = RequestBody::ThreadSend {
            thread_id: follower.thread_id.clone(),
            text: "And this".to_owned(),
            follow_up: Some(FollowUp::Steer),
            attachments: Vec::new(),
        };
        result(&follower.client, body);
    });
    let steer = find_user(&items, "And this");
    assert_eq!(
        steer.turn_id,
        find_user(&items, "Do turn 1").turn_id,
        "the running Turn takes the steer: {:#?}",
        shape(&items)
    );

    let (code, message) = refusal(
        &follower.client,
        RequestBody::ThreadRewindBefore {
            thread_id: thread.id,
            item_id: steer.id.clone(),
            mode: RewindMode::FilesToo,
        },
    );
    assert_eq!(code, ErrorCode::CheckpointUnavailable, "{message}");
    assert_eq!(fs::read_to_string(&file).unwrap(), "turn 1\n");

    rewind_before(&follower, &steer, RewindMode::ConversationOnly);
}
