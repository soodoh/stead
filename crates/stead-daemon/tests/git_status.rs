//! Seam 4 tests for `projects::git::{parse_status, status, fetch}` on real temp repositories
//! with local bare remotes, and (below) Seam 1 tests against a real in-process Steady.

#[path = "common/mod.rs"]
mod common;

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

use common::{Home, next_event, outcome, wait_for};
use stead_client::{Client, ClientEvent};
use stead_daemon::database::WriteTx;
use stead_daemon::git_status;
use stead_daemon::profile::Profiles;
use stead_daemon::projects::git::{self, RepoStatus, ResolveError};
use stead_daemon::serve::Options;
use stead_daemon::session::{Requests, SteadyRequests};
use stead_protocol::Timestamp;
use stead_protocol::git_status::{
    GIT_STATUS_RECORD_KIND, GitStatusRecord, PullRequestBadge, PullRequestState,
};
use stead_protocol::project::ProjectId;
use stead_protocol::request::{Outcome, Page, RequestBody, ResponseBody, ViewedObject};
use stead_protocol::server::Principal;
use stead_protocol::stream::SubscriptionId;
use stead_protocol::thread_log::ThreadId;

struct TempDir(PathBuf);

impl TempDir {
    fn new(label: &str) -> Self {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let dir = std::env::temp_dir().join(format!(
            "gs-{label}-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        Self(dir)
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn run_git(dir: &Path, args: &[&str]) -> String {
    let output = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args([
            "-c",
            "user.name=Test",
            "-c",
            "user.email=test@example.com",
            "-c",
            "commit.gpgsign=false",
        ])
        .args(args)
        .output()
        .expect("git runs");
    assert!(
        output.status.success(),
        "git {args:?} failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8_lossy(&output.stdout).trim().to_owned()
}

fn init_bare_and_clone(root: &Path) -> (PathBuf, PathBuf, PathBuf) {
    let bare = root.join("remote.git");
    let seed = root.join("seed");
    let work = root.join("work");
    fs::create_dir_all(&bare).unwrap();
    fs::create_dir_all(&seed).unwrap();
    run_git(&bare, &["init", "--bare", "--initial-branch=main"]);
    run_git(&seed, &["init", "--initial-branch=main"]);
    fs::write(seed.join("README.md"), "hello\n").unwrap();
    run_git(&seed, &["add", "README.md"]);
    run_git(&seed, &["commit", "-m", "init"]);
    run_git(&seed, &["remote", "add", "origin", bare.to_str().unwrap()]);
    run_git(&seed, &["push", "-u", "origin", "main"]);
    run_git(
        root,
        &["clone", bare.to_str().unwrap(), work.to_str().unwrap()],
    );
    (bare, seed, work)
}

#[test]
fn parse_status_handles_headers_renames_untracked_and_conflicts() {
    let raw = concat!(
        "# branch.oid 0123456789abcdef\0",
        "# branch.head feature/test\0",
        "# branch.upstream origin/feature/test\0",
        "# branch.ab +3 -2\0",
        "1 .M N... 100644 100644 100644 aaa bbb tracked.txt\0",
        "2 RM N... 100644 100644 100644 aaa bbb R100 new.txt\0",
        "? weird-orig-name.txt\0",
        "u UU N... 100644 100644 100644 100644 a b c conflict.txt\0",
        "? untracked.txt\0",
    );
    assert_eq!(
        git::parse_status(raw.as_bytes()),
        RepoStatus {
            branch: Some("feature/test".to_owned()),
            // The `? weird-orig-name.txt` field belongs to the `2 ` rename record and must not be
            // double-counted as an untracked file.
            dirty_count: 4,
            ahead: Some(3),
            behind: Some(2),
        }
    );

    let detached = "# branch.oid 0123456789abcdef\0# branch.head (detached)\0";
    assert_eq!(
        git::parse_status(detached.as_bytes()),
        RepoStatus {
            branch: None,
            dirty_count: 0,
            ahead: None,
            behind: None,
        }
    );
}

#[test]
fn git_status_reports_branch_dirty_ahead_behind_and_detached_head() {
    let tmp = TempDir::new("status");
    let (_bare, seed, work) = init_bare_and_clone(tmp.path());

    // Clean checkout in sync with origin/main.
    assert_eq!(
        git::status(&work, None).unwrap(),
        RepoStatus {
            branch: Some("main".to_owned()),
            dirty_count: 0,
            ahead: Some(0),
            behind: Some(0),
        }
    );

    // Dirty modified + untracked + staged rename counts as 3 dirty entries.
    fs::write(work.join("README.md"), "edited\n").unwrap();
    fs::write(work.join("untracked.txt"), "new\n").unwrap();
    fs::write(work.join("a.txt"), "a\n").unwrap();
    run_git(&work, &["add", "a.txt"]);
    run_git(&work, &["commit", "-m", "local 1"]);
    run_git(&work, &["mv", "a.txt", "b.txt"]);
    assert_eq!(
        git::status(&work, None).unwrap(),
        RepoStatus {
            branch: Some("main".to_owned()),
            dirty_count: 3,
            ahead: Some(1),
            behind: Some(0),
        }
    );

    // A second local commit makes ahead=2; pushing two commits from `seed` and fetching makes
    // behind=2.
    run_git(&work, &["commit", "-m", "local rename"]);
    fs::write(seed.join("remote1.txt"), "1\n").unwrap();
    run_git(&seed, &["add", "remote1.txt"]);
    run_git(&seed, &["commit", "-m", "remote 1"]);
    fs::write(seed.join("remote2.txt"), "2\n").unwrap();
    run_git(&seed, &["add", "remote2.txt"]);
    run_git(&seed, &["commit", "-m", "remote 2"]);
    run_git(&seed, &["push", "origin", "main"]);

    // Before fetch, behind is still 0.
    assert_eq!(git::status(&work, None).unwrap().behind, Some(0));

    git::fetch(&work, None, None, &|| false).unwrap();
    assert_eq!(
        git::status(&work, None).unwrap(),
        RepoStatus {
            branch: Some("main".to_owned()),
            dirty_count: 2,
            ahead: Some(2),
            behind: Some(2),
        }
    );

    // Detached HEAD reports branch: None and no upstream ahead/behind.
    run_git(&work, &["checkout", "--detach", "HEAD"]);
    assert_eq!(
        git::status(&work, None).unwrap(),
        RepoStatus {
            branch: None,
            dirty_count: 2,
            ahead: None,
            behind: None,
        }
    );

    // A branch with no upstream reports ahead/behind as None.
    run_git(&work, &["checkout", "-b", "local-only"]);
    assert_eq!(
        git::status(&work, None).unwrap(),
        RepoStatus {
            branch: Some("local-only".to_owned()),
            dirty_count: 2,
            ahead: None,
            behind: None,
        }
    );

    // A plain directory is rejected as NotAGitRepository.
    let plain = tmp.path().join("plain");
    fs::create_dir_all(&plain).unwrap();
    assert!(matches!(
        git::status(&plain, None),
        Err(ResolveError::NotAGitRepository)
    ));
}

#[test]
fn git_status_handles_unborn_branch_and_fetch_skips_repo_without_remote() {
    let tmp = TempDir::new("unborn");
    let repo = tmp.path().join("repo");
    fs::create_dir_all(&repo).unwrap();
    run_git(&repo, &["init", "--initial-branch=main"]);
    fs::write(repo.join("hello.txt"), "hi\n").unwrap();
    assert_eq!(
        git::status(&repo, None).unwrap(),
        RepoStatus {
            branch: Some("main".to_owned()),
            dirty_count: 1,
            ahead: None,
            behind: None,
        }
    );
    git::fetch(&repo, None, None, &|| false).unwrap();
}

#[test]
fn git_fetch_handles_non_origin_remote_without_tracking_branch() {
    let tmp = TempDir::new("upstream-only");
    let (bare, seed, work) = init_bare_and_clone(tmp.path());
    // Replace `origin` with `upstream` and remove tracking config so plain `git fetch` would fail.
    run_git(&work, &["remote", "rename", "origin", "upstream"]);
    run_git(&work, &["branch", "--unset-upstream", "main"]);
    let before = run_git(&work, &["rev-parse", "refs/remotes/upstream/main"]);

    fs::write(seed.join("upstream.txt"), "hi\n").unwrap();
    run_git(&seed, &["add", "upstream.txt"]);
    run_git(&seed, &["commit", "-m", "upstream commit"]);
    let expected = run_git(&seed, &["rev-parse", "HEAD"]);
    run_git(&seed, &["push", bare.to_str().unwrap(), "main"]);

    git::fetch(&work, None, None, &|| false).unwrap();
    let after = run_git(&work, &["rev-parse", "refs/remotes/upstream/main"]);
    assert_ne!(before, expected);
    assert_eq!(after, expected);
}

// ---------------------------------------------------------------------------
// Seam 1: real in-process Steady driven through `stead-client`
// ---------------------------------------------------------------------------

struct BadgeHook {
    pending: Mutex<Option<(String, Option<PullRequestBadge>)>>,
}

impl Requests for BadgeHook {
    fn check(
        &self,
        body: &RequestBody,
        profiles: &Profiles,
        project_path: Option<&str>,
    ) -> Option<stead_protocol::request::RequestError> {
        SteadyRequests.check(body, profiles, project_path)
    }

    fn apply(
        &self,
        tx: &mut WriteTx<'_>,
        principal: Principal,
        body: RequestBody,
        profiles: &Profiles,
        repo: Option<&str>,
        now: Timestamp,
    ) -> rusqlite::Result<Outcome> {
        if matches!(body, RequestBody::TestIncrement) {
            if let Some((key, badge)) = self.pending.lock().unwrap().take() {
                git_status::set_pull_request(tx, &key, badge, now)?;
            }
            return Ok(Outcome::Result(ResponseBody::TestIncremented { count: 1 }));
        }
        SteadyRequests.apply(tx, principal, body, profiles, repo, now)
    }

    fn answer(
        &self,
        connection: &rusqlite::Connection,
        principal: Principal,
        body: RequestBody,
    ) -> rusqlite::Result<Outcome> {
        SteadyRequests.answer(connection, principal, body)
    }
}

fn configure(home: &Home, text: &str) {
    let config = home.paths().config;
    fs::create_dir_all(&config).unwrap();
    let unfinished = config.join("steady.toml.tmp");
    fs::write(&unfinished, text).unwrap();
    fs::rename(unfinished, config.join("steady.toml")).unwrap();
}

fn request_ok(client: &Client, body: RequestBody) -> ResponseBody {
    let id = client.request(body);
    match outcome(client, id) {
        Outcome::Result(result) => result,
        Outcome::Error(error) => panic!("unexpected error: {error:?}"),
    }
}

fn add_project(client: &Client, path: &Path) -> ProjectId {
    match request_ok(
        client,
        RequestBody::ProjectAdd {
            path: path.to_str().unwrap().to_owned(),
            title: None,
        },
    ) {
        ResponseBody::ProjectAdded { project } => project.id,
        other => panic!("unexpected response: {other:?}"),
    }
}

fn create_thread(client: &Client, cwd: &Path) -> ThreadId {
    match request_ok(
        client,
        RequestBody::ThreadCreate {
            cwd: cwd.to_str().unwrap().to_owned(),
            title: None,
            options: None,
            workspace: None,
        },
    ) {
        ResponseBody::ThreadCreated { thread } => thread.id,
        other => panic!("unexpected response: {other:?}"),
    }
}

fn subscribe_index(client: &Client) -> SubscriptionId {
    let sub = client.subscribe_environment_index();
    loop {
        if let ClientEvent::EnvironmentIndexSnapshot { .. } = next_event(client) {
            return sub;
        }
    }
}

fn read_git_status(client: &Client, sub: SubscriptionId, key: &str) -> Option<GitStatusRecord> {
    let (_, records) = client.environment_index(sub)?;
    let value = records.get(GIT_STATUS_RECORD_KIND, key)?;
    Some(serde_json::from_value(value.clone()).expect("valid GitStatusRecord"))
}

fn wait_git_status(
    client: &Client,
    sub: SubscriptionId,
    key: &str,
    predicate: impl Fn(&GitStatusRecord) -> bool,
) -> GitStatusRecord {
    wait_for(&format!("git_status for {key}"), || {
        let record = read_git_status(client, sub, key)?;
        predicate(&record).then_some(record)
    })
}

fn push_commit(seed: &Path, name: &str) -> String {
    fs::write(seed.join(name), format!("{name}\n")).unwrap();
    run_git(seed, &["add", name]);
    run_git(seed, &["commit", "-m", name]);
    run_git(seed, &["push", "origin", "main"]);
    run_git(seed, &["rev-parse", "HEAD"])
}

fn ts(secs: i64) -> Timestamp {
    Timestamp::from_unix_millis(secs * 1_000).unwrap()
}

#[test]
fn project_and_thread_publish_git_status_preserve_pr_badge_and_clean_up() {
    let home = Home::new();
    let tmp = TempDir::new("seam1-status");
    let (_bare, _seed, work) = init_bare_and_clone(tmp.path());
    let worktree = tmp.path().join("wt");
    run_git(
        &work,
        &[
            "worktree",
            "add",
            "-b",
            "feature/wt",
            worktree.to_str().unwrap(),
        ],
    );
    fs::write(worktree.join("wt-dirty.txt"), "dirty\n").unwrap();

    let badge_hook = Arc::new(BadgeHook {
        pending: Mutex::new(None),
    });
    let _steady = home.start(Options {
        requests: Arc::clone(&badge_hook) as Arc<dyn Requests>,
        ..home.options()
    });
    let (client, _) = home.connect();
    let index = subscribe_index(&client);

    let project_id = add_project(&client, &work);
    let project_status = wait_git_status(&client, index, project_id.as_str(), |s| {
        s.branch.as_deref() == Some("main")
            && s.dirty_count == 0
            && s.ahead == Some(0)
            && s.behind == Some(0)
    });
    assert_eq!(project_status.pull_request, None);

    let thread_id = create_thread(&client, &worktree);
    wait_git_status(&client, index, thread_id.as_str(), |s| {
        s.branch.as_deref() == Some("feature/wt")
            && s.dirty_count == 1
            && s.ahead.is_none()
            && s.behind.is_none()
    });

    // Attach a PR badge via the forge hook, then dirty the repo and commit locally: the badge
    // must survive live git_status refreshes.
    let badge = PullRequestBadge {
        number: 57,
        state: PullRequestState::Open,
    };
    *badge_hook.pending.lock().unwrap() =
        Some((thread_id.as_str().to_owned(), Some(badge.clone())));
    request_ok(&client, RequestBody::TestIncrement);
    wait_git_status(&client, index, thread_id.as_str(), |s| {
        s.pull_request.as_ref() == Some(&badge)
    });

    fs::write(worktree.join("wt-dirty-2.txt"), "dirty2\n").unwrap();
    let refreshed = wait_git_status(&client, index, thread_id.as_str(), |s| s.dirty_count == 2);
    assert_eq!(refreshed.pull_request.as_ref(), Some(&badge));

    // Also confirm a second file and local commit on the Project repo update independently.
    fs::write(work.join("local.txt"), "local\n").unwrap();
    run_git(&work, &["add", "local.txt"]);
    run_git(&work, &["commit", "-m", "ahead"]);
    fs::write(work.join("README.md"), "modified\n").unwrap();
    wait_git_status(&client, index, project_id.as_str(), |s| {
        s.branch.as_deref() == Some("main")
            && s.dirty_count == 1
            && s.ahead == Some(1)
            && s.behind == Some(0)
    });

    // Deleting the Project removes both the Project's and its Thread's git_status records.
    request_ok(
        &client,
        RequestBody::ProjectDelete {
            project_id: project_id.clone(),
            confirm: true,
        },
    );
    wait_for("git_status records deleted", || {
        (read_git_status(&client, index, project_id.as_str()).is_none()
            && read_git_status(&client, index, thread_id.as_str()).is_none())
        .then_some(())
    });
}

#[test]
fn git_fetch_runs_only_while_viewed_and_stops_on_close_and_disconnect() {
    let home = Home::new();
    configure(&home, "[git]\nfetch_interval = \"1s\"\n");
    let tmp = TempDir::new("seam1-fetch");
    let (_bare, seed, work) = init_bare_and_clone(tmp.path());
    let fetch_head = work.join(".git/FETCH_HEAD");
    assert!(!fetch_head.exists());

    let steady = home.start(Options {
        requests: Arc::new(SteadyRequests),
        ..home.options()
    });
    let (client, _) = home.connect();
    let index = subscribe_index(&client);

    let project_id = add_project(&client, &work);
    let project_view = ViewedObject::Project {
        project_id: project_id.clone(),
    };
    wait_git_status(&client, index, project_id.as_str(), |s| {
        s.branch.as_deref() == Some("main") && s.behind == Some(0)
    });

    // 1. No View open: pushing to the bare remote must not trigger git fetch.
    let commit1 = push_commit(&seed, "c1.txt");
    thread::sleep(Duration::from_millis(1_800));
    assert_eq!(
        read_git_status(&client, index, project_id.as_str())
            .unwrap()
            .behind,
        Some(0)
    );
    assert!(
        !fetch_head.exists(),
        "git fetch must not run while unviewed"
    );

    // 2. Viewing an unrelated page still must not trigger git fetch.
    let noted = request_ok(
        &client,
        RequestBody::ViewActivity {
            object: ViewedObject::Page { page: Page::Usage },
            focused: true,
            last_input: ts(1_700_000_000),
        },
    );
    assert_eq!(noted, ResponseBody::ViewActivityNoted);
    thread::sleep(Duration::from_millis(1_300));
    assert!(!fetch_head.exists(), "viewing a Page must not fetch repos");

    // 3. Viewing the Project (even unfocused) triggers fetch immediately and periodically.
    request_ok(
        &client,
        RequestBody::ViewActivity {
            object: project_view.clone(),
            focused: false,
            last_input: ts(1_700_000_000),
        },
    );
    assert!(steady.view_activity().is_viewed(&project_view));
    assert!(!steady.view_activity().is_focused(&project_view));
    wait_git_status(&client, index, project_id.as_str(), |s| s.behind == Some(1));
    assert_eq!(run_git(&work, &["rev-parse", "origin/main"]), commit1);

    let commit2 = push_commit(&seed, "c2.txt");
    wait_git_status(&client, index, project_id.as_str(), |s| s.behind == Some(2));
    assert_eq!(run_git(&work, &["rev-parse", "origin/main"]), commit2);

    // 4. Closing the Project View stops fetching.
    assert_eq!(
        request_ok(
            &client,
            RequestBody::ViewClose {
                object: project_view.clone(),
            },
        ),
        ResponseBody::ViewClosed
    );
    assert!(!steady.view_activity().is_viewed(&project_view));
    let _commit3 = push_commit(&seed, "c3.txt");
    thread::sleep(Duration::from_millis(2_200));
    assert_eq!(
        read_git_status(&client, index, project_id.as_str())
            .unwrap()
            .behind,
        Some(2)
    );
    assert_eq!(run_git(&work, &["rev-parse", "origin/main"]), commit2);

    // 5. A second client viewing a Thread fetches the shared repo; dropping it stops fetching.
    let thread_id = create_thread(&client, &work);
    let thread_view = ViewedObject::Thread {
        thread_id: thread_id.clone(),
    };
    let (client_b, _) = home.connect();
    request_ok(
        &client_b,
        RequestBody::ViewActivity {
            object: thread_view.clone(),
            focused: true,
            last_input: ts(1_700_000_000),
        },
    );
    assert!(steady.view_activity().is_focused_and_active(
        &thread_view,
        ts(1_700_000_030),
        Duration::from_secs(120)
    ));
    wait_git_status(&client, index, thread_id.as_str(), |s| s.behind == Some(3));
    wait_git_status(&client, index, project_id.as_str(), |s| s.behind == Some(3));
    let commit3 = run_git(&work, &["rev-parse", "origin/main"]);

    drop(client_b);
    wait_for("disconnect clears Thread view", || {
        (!steady.view_activity().is_viewed(&thread_view)).then_some(())
    });
    let _commit4 = push_commit(&seed, "c4.txt");
    thread::sleep(Duration::from_millis(2_200));
    assert_eq!(
        read_git_status(&client, index, thread_id.as_str())
            .unwrap()
            .behind,
        Some(3)
    );
    assert_eq!(run_git(&work, &["rev-parse", "origin/main"]), commit3);
}

#[test]
fn hot_reloading_fetch_interval_wakes_periodic_fetch_without_restart() {
    let home = Home::new();
    let tmp = TempDir::new("seam1-reload");
    let (_bare, seed, work) = init_bare_and_clone(tmp.path());

    // Default git.fetch_interval is 60s.
    let _steady = home.start(Options {
        requests: Arc::new(SteadyRequests),
        ..home.options()
    });
    let (client, _) = home.connect();
    let index = subscribe_index(&client);
    let project_id = add_project(&client, &work);
    wait_git_status(&client, index, project_id.as_str(), |s| s.behind == Some(0));

    let _commit1 = push_commit(&seed, "c1.txt");
    request_ok(
        &client,
        RequestBody::ViewActivity {
            object: ViewedObject::Project {
                project_id: project_id.clone(),
            },
            focused: true,
            last_input: ts(1_700_000_000),
        },
    );
    wait_git_status(&client, index, project_id.as_str(), |s| s.behind == Some(1));

    let _commit2 = push_commit(&seed, "c2.txt");
    configure(&home, "[git]\nfetch_interval = \"1s\"\n");
    // Without hot-reload, this would wait 60s (far past PATIENCE = 25s).
    wait_git_status(&client, index, project_id.as_str(), |s| s.behind == Some(2));
}

#[test]
fn fetch_interval_overflowing_instant_does_not_loop() {
    let home = Home::new();
    configure(&home, "[git]\nfetch_interval = \"10000000000000000000s\"\n");
    let tmp = TempDir::new("seam1-overflow");
    let (_bare, seed, work) = init_bare_and_clone(tmp.path());

    let _steady = home.start(Options {
        requests: Arc::new(SteadyRequests),
        ..home.options()
    });
    let (client, _) = home.connect();
    let index = subscribe_index(&client);
    let project_id = add_project(&client, &work);
    wait_git_status(&client, index, project_id.as_str(), |s| s.behind == Some(0));

    let commit1 = push_commit(&seed, "c1.txt");
    request_ok(
        &client,
        RequestBody::ViewActivity {
            object: ViewedObject::Project {
                project_id: project_id.clone(),
            },
            focused: true,
            last_input: ts(1_700_000_000),
        },
    );
    wait_git_status(&client, index, project_id.as_str(), |s| s.behind == Some(1));
    assert_eq!(run_git(&work, &["rev-parse", "origin/main"]), commit1);

    let _commit2 = push_commit(&seed, "c2.txt");
    thread::sleep(Duration::from_millis(1_500));
    assert_eq!(
        read_git_status(&client, index, project_id.as_str())
            .unwrap()
            .behind,
        Some(1)
    );
    assert_eq!(run_git(&work, &["rev-parse", "origin/main"]), commit1);
}

#[test]
fn multi_remote_viewed_project_and_worktree_thread_fetch_both_remotes() {
    let home = Home::new();
    configure(&home, "[git]\nfetch_interval = \"1s\"\n");
    let tmp = TempDir::new("seam1-multi-remote");
    let (origin_bare, seed_origin, work) = init_bare_and_clone(tmp.path());
    let upstream_bare = tmp.path().join("upstream.git");
    let seed_upstream = tmp.path().join("seed-upstream");
    fs::create_dir_all(&upstream_bare).unwrap();
    run_git(&upstream_bare, &["init", "--bare", "--initial-branch=main"]);
    run_git(
        tmp.path(),
        &[
            "clone",
            origin_bare.to_str().unwrap(),
            seed_upstream.to_str().unwrap(),
        ],
    );
    run_git(
        &seed_upstream,
        &[
            "remote",
            "set-url",
            "origin",
            upstream_bare.to_str().unwrap(),
        ],
    );
    run_git(&seed_upstream, &["push", "origin", "main"]);

    // Project checkout tracks `upstream/main`; linked worktree Thread tracks `origin/feat`.
    run_git(
        &work,
        &["remote", "add", "upstream", upstream_bare.to_str().unwrap()],
    );
    run_git(&work, &["fetch", "upstream"]);
    run_git(
        &work,
        &["branch", "--set-upstream-to=upstream/main", "main"],
    );

    run_git(&seed_origin, &["checkout", "-b", "feat"]);
    run_git(&seed_origin, &["push", "-u", "origin", "feat"]);
    run_git(&work, &["fetch", "origin"]);
    let worktree = tmp.path().join("wt");
    run_git(
        &work,
        &[
            "worktree",
            "add",
            "--track",
            "-b",
            "feat",
            worktree.to_str().unwrap(),
            "origin/feat",
        ],
    );

    let _steady = home.start(Options {
        requests: Arc::new(SteadyRequests),
        ..home.options()
    });
    let (client, _) = home.connect();
    let index = subscribe_index(&client);
    let project_id = add_project(&client, &work);
    let thread_id = create_thread(&client, &worktree);
    wait_git_status(&client, index, project_id.as_str(), |s| {
        s.branch.as_deref() == Some("main") && s.behind == Some(0)
    });
    wait_git_status(&client, index, thread_id.as_str(), |s| {
        s.branch.as_deref() == Some("feat") && s.behind == Some(0)
    });

    // View both Project and worktree Thread, then push to both remotes.
    request_ok(
        &client,
        RequestBody::ViewActivity {
            object: ViewedObject::Project {
                project_id: project_id.clone(),
            },
            focused: true,
            last_input: ts(1_700_000_000),
        },
    );
    request_ok(
        &client,
        RequestBody::ViewActivity {
            object: ViewedObject::Thread {
                thread_id: thread_id.clone(),
            },
            focused: false,
            last_input: ts(1_700_000_000),
        },
    );

    push_commit(&seed_upstream, "up1.txt");
    fs::write(seed_origin.join("feat1.txt"), "f1\n").unwrap();
    run_git(&seed_origin, &["add", "feat1.txt"]);
    run_git(&seed_origin, &["commit", "-m", "feat1"]);
    run_git(&seed_origin, &["push", "origin", "feat"]);

    wait_git_status(&client, index, project_id.as_str(), |s| s.behind == Some(1));
    wait_git_status(&client, index, thread_id.as_str(), |s| s.behind == Some(1));
}

#[test]
fn viewing_non_git_thread_recovers_after_git_init() {
    let home = Home::new();
    configure(&home, "[git]\nfetch_interval = \"1s\"\n");
    let tmp = TempDir::new("seam1-non-git");
    let plain = tmp.path().join("plain");
    fs::create_dir_all(&plain).unwrap();

    let _steady = home.start(Options {
        requests: Arc::new(SteadyRequests),
        ..home.options()
    });
    let (client, _) = home.connect();
    let index = subscribe_index(&client);
    let thread_id = create_thread(&client, &plain);
    request_ok(
        &client,
        RequestBody::ViewActivity {
            object: ViewedObject::Thread {
                thread_id: thread_id.clone(),
            },
            focused: true,
            last_input: ts(1_700_000_000),
        },
    );
    thread::sleep(Duration::from_millis(1_200));
    assert!(read_git_status(&client, index, thread_id.as_str()).is_none());

    run_git(&plain, &["init", "--initial-branch=main"]);
    wait_git_status(&client, index, thread_id.as_str(), |s| {
        s.branch.as_deref() == Some("main") && s.dirty_count == 0
    });
}
