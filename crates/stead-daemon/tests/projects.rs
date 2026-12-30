//! Projects: Seam 4 git-backed tests on real temp repositories and Seam 1 tests through
//! `stead-client` against a real Steady.

mod common;

use std::cell::Cell;
use std::fs;
use std::os::unix::fs::{PermissionsExt, symlink};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::thread;
use std::time::Duration;

use common::claude::{FakeClaude, Follower, says};
use common::process::Scratch;
use common::{Home, next_event, outcome, wait_for};
use serde_json::json;
use stead_client::{Client, ClientEvent};
use stead_daemon::database::holders::{self, Holder, HolderKind, HolderOwner, HolderState};
use stead_daemon::database::{Database, MIGRATIONS, projects as db_projects};
use stead_daemon::projects::git::{
    CloneSpec, ResolveError, clone as git_clone, normalize_remote_url, parse_clone_source,
    remote_url, resolve_repo,
};
use stead_daemon::serve::Options;
use stead_daemon::session::SteadyRequests;
use stead_fake_harness::{Action, Scenario};
use stead_holder::paths::{HolderId, HolderPaths};
use stead_protocol::environment_index::{IndexChange, IndexRecords};
use stead_protocol::project::{PROJECT_RECORD_KIND, Project, ProjectId};
use stead_protocol::request::{
    ErrorCode, MAX_TITLE_LEN, Outcome, RequestBody, RequestError, ResponseBody,
};
use stead_protocol::thread::{AccessLevel, Thread};
use stead_protocol::thread_log::ThreadId;
use stead_protocol::{Timestamp, UuidV7};

/// A scratch directory of real git repositories that cleans up on drop.
struct TempRepos {
    root: PathBuf,
}

impl TempRepos {
    fn new() -> Self {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let root = std::env::temp_dir().join(format!(
            "sp-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();
        let root = fs::canonicalize(&root).unwrap();
        Self { root }
    }

    fn path(&self, name: &str) -> PathBuf {
        self.root.join(name)
    }

    fn init(&self, name: &str) -> PathBuf {
        let dir = self.path(name);
        fs::create_dir_all(&dir).unwrap();
        run_git(&dir, &["init"]);
        run_git(&dir, &["config", "user.email", "test@stead.example"]);
        run_git(&dir, &["config", "user.name", "Stead Test"]);
        fs::write(dir.join("README.md"), "# test\n").unwrap();
        run_git(&dir, &["add", "README.md"]);
        run_git(&dir, &["commit", "-m", "init"]);
        fs::canonicalize(dir).unwrap()
    }

    fn add_worktree(&self, repo: &Path, name: &str, branch: &str) -> PathBuf {
        let dir = self.path(name);
        run_git(
            repo,
            &["worktree", "add", "-b", branch, dir.to_str().unwrap()],
        );
        fs::canonicalize(dir).unwrap()
    }
}

impl Drop for TempRepos {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

fn run_git(dir: &Path, args: &[&str]) {
    let output = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(args)
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .env_remove("GIT_COMMON_DIR")
        .env_remove("GIT_INDEX_FILE")
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "git {:?} failed in {}: {}",
        args,
        dir.display(),
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
fn resolve_repo_maps_repo_subdirs_worktrees_and_symlinks_to_main_repo() {
    let repos = TempRepos::new();
    let repo = repos.init("main-repo");
    let expected = repo.to_str().unwrap().to_owned();

    let sub = repo.join("crates/core");
    fs::create_dir_all(&sub).unwrap();
    let wt = repos.add_worktree(&repo, "linked-wt", "feat/worktree");
    let wt_sub = wt.join("nested/dir");
    fs::create_dir_all(&wt_sub).unwrap();
    let link = repos.path("repo-link");
    symlink(&repo, &link).unwrap();
    let wt_link = repos.path("wt-link");
    symlink(&wt, &wt_link).unwrap();

    for path in [&repo, &sub, &wt, &wt_sub, &link, &wt_link] {
        assert_eq!(resolve_repo(path).unwrap(), expected, "{}", path.display());
    }

    let plain = repos.path("not-a-repo");
    fs::create_dir_all(&plain).unwrap();
    assert!(matches!(
        resolve_repo(&plain),
        Err(ResolveError::NotAGitRepository)
    ));

    // The worktrees of a bare repository are all worktrees of the same Project.
    let bare = repos.path("bare.git");
    run_git(&repo, &["clone", "--bare", ".", bare.to_str().unwrap()]);
    let first = repos.add_worktree(&bare, "of-bare-1", "first");
    let second = repos.add_worktree(&bare, "of-bare-2", "second");
    for path in [&bare, &first, &second] {
        assert_eq!(resolve_repo(path).unwrap(), bare.to_str().unwrap());
    }

    // As are those of a submodule, which has its git directory in its parent's.
    let parent = repos.init("parent");
    let allow = "protocol.file.allow=always";
    let source = repo.to_str().unwrap();
    run_git(&parent, &["-c", allow, "submodule", "add", source, "sub"]);
    let submodule = parent.join("sub");
    let of_submodule = repos.add_worktree(&submodule, "of-submodule", "third");
    for path in [&submodule, &of_submodule] {
        assert_eq!(resolve_repo(path).unwrap(), submodule.to_str().unwrap());
    }

    assert!(matches!(
        resolve_repo(&repo.join(".git")),
        Err(ResolveError::NotAGitRepository)
    ));
}

#[test]
fn remote_url_prefers_upstream_then_origin_and_normalizes_all_formats() {
    for (raw, expected) in [
        (
            "https://github.com/soodoh/stead.git",
            "github.com/soodoh/stead",
        ),
        (
            "https://GitHub.com/Soodoh/Stead/",
            "github.com/soodoh/stead",
        ),
        (
            "https://user:secret@github.com:443/soodoh/stead.git",
            "github.com/soodoh/stead",
        ),
        (
            "http://github.com:80/soodoh/stead",
            "github.com/soodoh/stead",
        ),
        ("git@github.com:soodoh/stead.git", "github.com/soodoh/stead"),
        (
            "git@github.com:/soodoh/stead.git",
            "github.com/soodoh/stead",
        ),
        (
            "ssh://git@github.com:22/soodoh/stead.git",
            "github.com/soodoh/stead",
        ),
        (
            "git://github.com:9418/soodoh/stead.git",
            "github.com/soodoh/stead",
        ),
        (
            "git+ssh://git@github.com/soodoh/stead.git",
            "github.com/soodoh/stead",
        ),
        (
            "ssh://git@git.example.com:2222/team/sub/repo.git",
            "git.example.com:2222/team/sub/repo",
        ),
        (
            "https://git.example.com:8443/team/repo.git",
            "git.example.com:8443/team/repo",
        ),
        ("file:///tmp/origin.git", "file:///tmp/origin"),
        ("/tmp/origin.git", "file:///tmp/origin"),
        ("FILE:///tmp/origin.git", "file:///tmp/origin"),
        ("/srv/日本", "file:///srv/日本"),
    ] {
        assert_eq!(
            normalize_remote_url(raw).as_deref(),
            Some(expected),
            "{raw}"
        );
    }
    assert_eq!(normalize_remote_url(""), None);
    assert_eq!(normalize_remote_url("   "), None);

    let repos = TempRepos::new();
    let repo = repos.init("remotes");
    assert_eq!(remote_url(&repo), None);

    run_git(
        &repo,
        &["remote", "add", "origin", "git@github.com:fork/stead.git"],
    );
    assert_eq!(remote_url(&repo).as_deref(), Some("github.com/fork/stead"));

    run_git(
        &repo,
        &[
            "remote",
            "add",
            "upstream",
            "https://github.com/soodoh/stead.git",
        ],
    );
    assert_eq!(
        remote_url(&repo).as_deref(),
        Some("github.com/soodoh/stead")
    );
}

#[test]
fn clone_source_parses_urls_and_owner_repo_and_rejects_unsafe_inputs() {
    assert_eq!(
        parse_clone_source("soodoh/stead"),
        Some(CloneSpec {
            url: "https://github.com/soodoh/stead.git".to_owned(),
            repo_name: "stead".to_owned(),
        })
    );
    assert_eq!(
        parse_clone_source("soodoh/stead.git"),
        Some(CloneSpec {
            url: "https://github.com/soodoh/stead.git".to_owned(),
            repo_name: "stead".to_owned(),
        })
    );
    assert_eq!(
        parse_clone_source("https://github.com/soodoh/stead/"),
        Some(CloneSpec {
            url: "https://github.com/soodoh/stead/".to_owned(),
            repo_name: "stead".to_owned(),
        })
    );
    assert_eq!(
        parse_clone_source("git@github.com:soodoh/stead.git"),
        Some(CloneSpec {
            url: "git@github.com:soodoh/stead.git".to_owned(),
            repo_name: "stead".to_owned(),
        })
    );
    assert_eq!(
        parse_clone_source("file:///tmp/origin.git"),
        Some(CloneSpec {
            url: "file:///tmp/origin.git".to_owned(),
            repo_name: "origin".to_owned(),
        })
    );

    for bad in [
        "",
        "   ",
        "--upload-pack=evil",
        "-owner/repo",
        "owner/-repo",
        "owner/..",
        "owner/.",
        "only-one-part",
        "a/b/c",
        "/local/path",
        "owner/repo with space",
        "owner/日本",
        "https://github.com/",
        "ssh://-oProxyCommand=evil/repo",
        "ext::/bin/sh/repo",
        "fd::17/repo",
        "git@[::1]::/repo",
    ] {
        assert_eq!(parse_clone_source(bad), None, "{bad:?}");
    }

    let repos = TempRepos::new();
    let origin = repos.init("origin-repo");
    let dest = repos.path("cloned-repo");
    let url = format!("file://{}", origin.display());
    git_clone(&url, &dest, None, "request", "attempt", &|| false).unwrap();
    assert_eq!(
        resolve_repo(&dest).unwrap(),
        fs::canonicalize(&dest).unwrap().to_str().unwrap()
    );
}

fn options(home: &Home) -> Options {
    Options {
        requests: Arc::new(SteadyRequests),
        ..home.options()
    }
}

/// The database of a Steady that isn't running.
fn open_database(home: &Home) -> Database {
    let paths = home.paths();
    Database::open(
        &paths.database(),
        &paths.progress_note(),
        MIGRATIONS,
        Timestamp::from_unix_millis(1).unwrap(),
        |_| (),
    )
    .unwrap()
}

/// Deletes a Project with its Threads, as a Steady that crashes right after it commits that.
fn delete_project(home: &Home, project: &Project) {
    let id = project.id.clone();
    let now = Timestamp::from_unix_millis(1).unwrap();
    let deleted = open_database(home)
        .write(move |tx| db_projects::delete_with_threads(tx, &id, now))
        .unwrap();
    assert_eq!(deleted, Some(1));
}

/// The holders that the Steady on `home`, which isn't running, knows of for a Thread.
fn holders_of(home: &Home, thread_id: &ThreadId) -> Vec<Holder> {
    open_database(home)
        .read(|connection| holders::of_thread(connection, thread_id))
        .unwrap()
}

fn configure(home: &Home, text: &str) {
    let config = home.paths().config;
    fs::create_dir_all(&config).unwrap();
    let unfinished = config.join("steady.toml.tmp");
    fs::write(&unfinished, text).unwrap();
    fs::rename(unfinished, config.join("steady.toml")).unwrap();
}

#[track_caller]
fn result(client: &Client, body: RequestBody) -> ResponseBody {
    let request = client.request(body);
    match outcome(client, request) {
        Outcome::Result(result) => result,
        Outcome::Error(error) => panic!("the request failed: {error:?}"),
    }
}

#[track_caller]
fn error(client: &Client, body: RequestBody) -> RequestError {
    let request = client.request(body);
    match outcome(client, request) {
        Outcome::Error(error) => error,
        Outcome::Result(result) => panic!("expected an error, got: {result:?}"),
    }
}

fn subscribe_index(client: &Client) -> IndexRecords {
    client.subscribe_environment_index();
    loop {
        if let ClientEvent::EnvironmentIndexSnapshot { records, .. } = next_event(client) {
            return records;
        }
    }
}

fn next_project_change(client: &Client) -> IndexChange {
    loop {
        if let ClientEvent::EnvironmentIndexChange { change, .. } = next_event(client) {
            let is_project = match &change {
                IndexChange::Upsert { record } => record.kind == PROJECT_RECORD_KIND,
                IndexChange::Delete { kind, .. } => kind == PROJECT_RECORD_KIND,
            };
            if is_project {
                return change;
            }
        }
    }
}

#[track_caller]
fn add_project(client: &Client, path: &Path, title: Option<&str>) -> Project {
    match result(
        client,
        RequestBody::ProjectAdd {
            path: path.to_str().unwrap().to_owned(),
            title: title.map(str::to_owned),
        },
    ) {
        ResponseBody::ProjectAdded { project } => project,
        other => panic!("not ProjectAdded: {other:?}"),
    }
}

#[track_caller]
fn list_projects(client: &Client) -> Vec<Project> {
    match result(client, RequestBody::ProjectList) {
        ResponseBody::ProjectList { projects } => projects,
        other => panic!("not ProjectList: {other:?}"),
    }
}

fn resolve_project(client: &Client, cwd: &Path) -> Option<Project> {
    match result(
        client,
        RequestBody::ProjectResolve {
            cwd: cwd.to_str().unwrap().to_owned(),
        },
    ) {
        ResponseBody::ProjectResolved { project } => project,
        other => panic!("not ProjectResolved: {other:?}"),
    }
}

fn create_thread(client: &Client, cwd: &Path) -> Thread {
    match result(
        client,
        RequestBody::ThreadCreate {
            cwd: cwd.to_str().unwrap().to_owned(),
            title: None,
            options: None,
            workspace: None,
        },
    ) {
        ResponseBody::ThreadCreated { thread } => *thread,
        other => panic!("not ThreadCreated: {other:?}"),
    }
}

fn list_threads(client: &Client) -> Vec<Thread> {
    match result(client, RequestBody::ThreadList) {
        ResponseBody::ThreadList { threads } => threads,
        other => panic!("not ThreadList: {other:?}"),
    }
}

#[test]
fn project_add_persists_publishes_index_record_and_refuses_non_git_or_duplicate() {
    let repos = TempRepos::new();
    let plain = repos.path("not-a-repo");
    fs::create_dir_all(&plain).unwrap();
    let repo = repos.init("stead");
    run_git(
        &repo,
        &["remote", "add", "origin", "git@github.com:fork/stead.git"],
    );
    run_git(
        &repo,
        &[
            "remote",
            "add",
            "upstream",
            "https://github.com/soodoh/stead.git",
        ],
    );
    let wt = repos.add_worktree(&repo, "stead-wt", "feat/add-check");

    let home = Home::new();
    let steady = home.start(options(&home));
    let (client, _) = home.connect();
    let (viewer, _) = home.connect();
    assert_eq!(subscribe_index(&viewer), IndexRecords::new());

    // Non-git folder is refused with a hint to run `git init`.
    let non_git = error(
        &client,
        RequestBody::ProjectAdd {
            path: plain.to_str().unwrap().to_owned(),
            title: None,
        },
    );
    assert_eq!(non_git.code, ErrorCode::NotAGitRepository);
    assert!(
        non_git.message.contains("git init"),
        "expected git init hint, got: {}",
        non_git.message
    );

    // Invalid paths and titles are refused.
    for bad_path in ["", "relative/path", "/no/such/project/dir"] {
        assert_eq!(
            error(
                &client,
                RequestBody::ProjectAdd {
                    path: bad_path.to_owned(),
                    title: None,
                },
            )
            .code,
            ErrorCode::InvalidProjectPath,
            "{bad_path:?}"
        );
    }
    for bad_title in ["", "   ", &"x".repeat(MAX_TITLE_LEN + 1)] {
        assert_eq!(
            error(
                &client,
                RequestBody::ProjectAdd {
                    path: repo.to_str().unwrap().to_owned(),
                    title: Some(bad_title.to_owned()),
                },
            )
            .code,
            ErrorCode::InvalidTitle
        );
    }

    // Adding the repo succeeds and publishes a `project` index record.
    let project = add_project(&client, &repo, Some("Stead"));
    assert_eq!(project.path, repo.to_str().unwrap());
    assert_eq!(project.title.as_deref(), Some("Stead"));
    assert!(!project.found_by_root);
    assert!(!project.missing);
    assert_eq!(
        project.remote_url.as_deref(),
        Some("github.com/soodoh/stead")
    );
    assert_eq!(list_projects(&client), std::slice::from_ref(&project));

    let IndexChange::Upsert { record } = next_project_change(&viewer) else {
        panic!("expected project upsert");
    };
    assert_eq!(record.kind, PROJECT_RECORD_KIND);
    assert_eq!(record.key, project.id.as_str());
    assert_eq!(
        serde_json::from_value::<Project>(record.value).unwrap(),
        project
    );

    // Re-adding the same repo directly or via a linked Worktree is refused.
    for duplicate in [&repo, &wt] {
        assert_eq!(
            error(
                &client,
                RequestBody::ProjectAdd {
                    path: duplicate.to_str().unwrap().to_owned(),
                    title: None,
                },
            )
            .code,
            ErrorCode::ProjectExists
        );
    }

    // Adding a Project links pre-existing unlinked Threads in that repo and its Worktrees.
    let pre_existing_repo = repos.init("pre-existing");
    let pre_existing_wt = repos.add_worktree(&pre_existing_repo, "pre-existing-wt", "feat/pre");
    let pre_thread_main = create_thread(&client, &pre_existing_repo);
    let pre_thread_wt = create_thread(&client, &pre_existing_wt);
    assert_eq!(pre_thread_main.project_id, None);
    assert_eq!(pre_thread_wt.project_id, None);
    let pre_project = add_project(&client, &pre_existing_repo, None);
    let _ = next_project_change(&viewer);
    let threads = list_threads(&client);
    for id in [&pre_thread_main.id, &pre_thread_wt.id] {
        let linked = threads.iter().find(|thread| &thread.id == id).unwrap();
        assert_eq!(linked.project_id.as_ref(), Some(&pre_project.id));
    }
    assert_eq!(
        error(
            &client,
            RequestBody::ProjectRemove {
                project_id: pre_project.id.clone(),
                force: false,
            },
        )
        .code,
        ErrorCode::ProjectHasThreads
    );

    // Persists across a Steady restart and appears in fresh Environment index snapshots.
    drop(viewer);
    drop(client);
    drop(steady);

    let _steady = home.start(options(&home));
    let (client, _) = home.connect();
    assert_eq!(list_projects(&client), [project.clone(), pre_project]);
    let snapshot = subscribe_index(&client);
    let record = snapshot
        .get(PROJECT_RECORD_KIND, project.id.as_str())
        .unwrap();
    assert_eq!(
        serde_json::from_value::<Project>(record.clone()).unwrap(),
        project
    );
}

#[test]
fn project_clone_supports_url_and_owner_repo_into_clone_dir() {
    let repos = TempRepos::new();
    let origin = repos.init("alpha");
    let github_root = repos.path("github");
    let gh_repo = github_root.join("soodoh/beta.git");
    fs::create_dir_all(gh_repo.parent().unwrap()).unwrap();
    run_git(
        &origin,
        &[
            "clone",
            "--bare",
            origin.to_str().unwrap(),
            gh_repo.to_str().unwrap(),
        ],
    );

    let home = Home::new();
    let user_home = home.paths().config.parent().unwrap().join("user");
    fs::create_dir_all(&user_home).unwrap();
    fs::write(
        user_home.join(".gitconfig"),
        format!(
            "[url \"file://{}/\"]\n\tinsteadOf = https://github.com/\n",
            github_root.display()
        ),
    )
    .unwrap();
    let _steady = home.start(options(&home));
    let (client, _) = home.connect();
    let (viewer, _) = home.connect();
    subscribe_index(&viewer);

    // Refused when `project.clone_dir` isn't configured and no destination is passed.
    assert_eq!(
        error(
            &client,
            RequestBody::ProjectClone {
                source: format!("file://{}", origin.display()),
                destination: None,
                title: None,
            },
        )
        .code,
        ErrorCode::CloneFailed
    );

    // Unsafe/invalid sources are refused.
    assert_eq!(
        error(
            &client,
            RequestBody::ProjectClone {
                source: "--upload-pack=evil".to_owned(),
                destination: None,
                title: None,
            },
        )
        .code,
        ErrorCode::InvalidCloneSource
    );

    // Configure `project.clone_dir` via settings_replace so `~` expands under test HOME.
    let ResponseBody::SettingsText { revision, .. } = result(&client, RequestBody::SettingsText)
    else {
        panic!("expected settings_text");
    };
    result(
        &client,
        RequestBody::SettingsReplace {
            base: revision,
            text: "[project]\nclone_dir = \"~/clones\"\n".to_owned(),
        },
    );

    // Clone by URL into `project.clone_dir`, and verify dedupe on repeat.
    let dedupe_id: UuidV7 = "017f22e2-79b0-7cc3-98c4-dc0c0c07398f".parse().unwrap();
    let clone_url = format!("file://{}", origin.display());
    let req = client.request_with_client_request_id(
        RequestBody::ProjectClone {
            source: clone_url.clone(),
            destination: None,
            title: Some("Alpha".to_owned()),
        },
        Some(dedupe_id),
    );
    let Outcome::Result(ResponseBody::ProjectCloned { project: alpha }) = outcome(&client, req)
    else {
        panic!("expected ProjectCloned");
    };
    let expected_alpha = fs::canonicalize(user_home.join("clones/alpha")).unwrap();
    assert_eq!(alpha.path, expected_alpha.to_str().unwrap());
    assert_eq!(alpha.title.as_deref(), Some("Alpha"));
    assert_eq!(
        alpha.remote_url.as_deref(),
        Some(format!("file://{}", origin.display()).as_str())
    );
    assert!(matches!(
        next_project_change(&viewer),
        IndexChange::Upsert { record } if record.key == alpha.id.as_str()
    ));

    // Repeating with the same `client_request_id` returns the stored result without re-cloning.
    let repeat = client.request_with_client_request_id(
        RequestBody::ProjectClone {
            source: clone_url,
            destination: None,
            title: Some("Alpha".to_owned()),
        },
        Some(dedupe_id),
    );
    assert_eq!(
        outcome(&client, repeat),
        Outcome::Result(ResponseBody::ProjectCloned {
            project: alpha.clone(),
        })
    );

    // Clone by `owner/repo` shorthand into `project.clone_dir`.
    let ResponseBody::ProjectCloned { project: beta } = result(
        &client,
        RequestBody::ProjectClone {
            source: "soodoh/beta".to_owned(),
            destination: None,
            title: None,
        },
    ) else {
        panic!("expected ProjectCloned");
    };
    let expected_beta = fs::canonicalize(user_home.join("clones/beta")).unwrap();
    assert_eq!(beta.path, expected_beta.to_str().unwrap());
    assert_eq!(beta.remote_url.as_deref(), Some("github.com/soodoh/beta"));

    // Cloning into an already-occupied destination is refused.
    assert_eq!(
        error(
            &client,
            RequestBody::ProjectClone {
                source: "soodoh/beta".to_owned(),
                destination: None,
                title: None,
            },
        )
        .code,
        ErrorCode::ProjectExists
    );

    // Explicit `destination` overrides `project.clone_dir`, and concurrent retries with the same
    // `client_request_id` across two connections both receive the original `ProjectCloned`
    // without racing or poisoning dedupe.
    let custom_dest = repos.path("custom-clone");
    let concurrent_id: UuidV7 = "017f22e2-79b0-7cc3-98c4-dc0c0c07398e".parse().unwrap();
    let clone_body = RequestBody::ProjectClone {
        source: format!("file://{}", origin.display()),
        destination: Some(custom_dest.to_str().unwrap().to_owned()),
        title: None,
    };
    let (client_a, _) = home.connect();
    let (client_b, _) = home.connect();
    let req_a = client_a.request_with_client_request_id(clone_body.clone(), Some(concurrent_id));
    let req_b = client_b.request_with_client_request_id(clone_body, Some(concurrent_id));
    let outcome_a = outcome(&client_a, req_a);
    let outcome_b = outcome(&client_b, req_b);
    assert_eq!(outcome_a, outcome_b);
    let Outcome::Result(ResponseBody::ProjectCloned { project: custom }) = outcome_a else {
        panic!("expected ProjectCloned, got {outcome_a:?}");
    };
    assert_eq!(
        custom.path,
        fs::canonicalize(&custom_dest).unwrap().to_str().unwrap()
    );
}

/// Has git in `user_home` reach any SSH remote on this machine instead, once `gate` exists.
/// Returns the path where the stand-in appends its invocations and stderr.
fn gate_ssh_clones(user_home: &Path, gate: &Path) -> PathBuf {
    fs::create_dir_all(user_home).unwrap();
    let ssh = user_home.join("ssh");
    let log = user_home.join("ssh.log");
    fs::write(
        &ssh,
        format!(
            "#!/bin/sh\n\
             log='{log}'\n\
             gate='{gate}'\n\
             state=shut\n\
             if [ -e \"$gate\" ]; then state=open; fi\n\
             printf 'ssh start pid=%s gate=%s args=%s\\n' \"$$\" \"$state\" \"$*\" >>\"$log\"\n\
             while [ ! -e \"$gate\" ]; do sleep 0.01; done\n\
             printf 'ssh gate-open pid=%s\\n' \"$$\" >>\"$log\"\n\
             shift\n\
             err=\"$log.$$.err\"\n\
             eval \"$@\" 2>\"$err\"\n\
             status=$?\n\
             cat \"$err\" >&2\n\
             if [ -s \"$err\" ]; then\n\
                 cat \"$err\" >>\"$log\"\n\
                 printf '\\n' >>\"$log\"\n\
             fi\n\
             rm -f \"$err\"\n\
             printf 'ssh exit pid=%s status=%s\\n' \"$$\" \"$status\" >>\"$log\"\n\
             exit \"$status\"\n",
            log = log.display(),
            gate = gate.display(),
        ),
    )
    .unwrap();
    fs::set_permissions(&ssh, fs::Permissions::from_mode(0o755)).unwrap();
    fs::write(
        user_home.join(".gitconfig"),
        format!(
            "[core]\n\tsshCommand = {}\n[ssh]\n\tvariant = simple\n",
            ssh.display()
        ),
    )
    .unwrap();
    log
}

fn read_diagnostic_file(path: &Path) -> String {
    match fs::read(path) {
        Ok(bytes) => String::from_utf8_lossy(&bytes).into_owned(),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => "<absent>".to_owned(),
        Err(error) => format!("<unreadable: {error}>"),
    }
}

struct CloneDiagnostics<'a> {
    wait: &'a Cell<Option<&'static str>>,
    gate: &'a Path,
    ssh_log: &'a Path,
}

impl Drop for CloneDiagnostics<'_> {
    fn drop(&mut self) {
        if !thread::panicking() {
            return;
        }
        let gate_state = match self.gate.try_exists() {
            Ok(true) => "open".to_owned(),
            Ok(false) => "shut".to_owned(),
            Err(error) => format!("unknown ({error})"),
        };
        if let Some(wait) = self.wait.get() {
            eprintln!("clone diagnostic: wait={wait}");
        }
        eprintln!(
            "clone diagnostic: gate {} is {gate_state}",
            self.gate.display()
        );
        eprintln!(
            "clone diagnostic: ssh log {}:\n{}",
            self.ssh_log.display(),
            read_diagnostic_file(self.ssh_log)
        );
        if let Some(dir) = self.ssh_log.parent()
            && let Some(prefix) = self.ssh_log.file_name().and_then(|name| name.to_str())
            && let Ok(entries) = fs::read_dir(dir)
        {
            let mut err_logs: Vec<PathBuf> = entries
                .flatten()
                .map(|entry| entry.path())
                .filter(|path| {
                    path.file_name()
                        .and_then(|name| name.to_str())
                        .is_some_and(|name| {
                            name.starts_with(&format!("{prefix}.")) && name.ends_with(".err")
                        })
                })
                .collect();
            err_logs.sort();
            for path in err_logs {
                eprintln!(
                    "clone diagnostic: in-flight ssh stderr {}:\n{}",
                    path.display(),
                    read_diagnostic_file(&path)
                );
            }
        }
    }
}

#[test]
fn a_slow_project_clone_leaves_its_connection_and_other_requests_running() {
    let repos = TempRepos::new();
    let origin = repos.init("slow");
    let gate = repos.path("gate");

    let home = Home::new();
    let ssh_log = gate_ssh_clones(&home.paths().config.parent().unwrap().join("user"), &gate);
    let _steady = home.start(options(&home));
    let wait = Cell::new(Some("connect client"));
    let _diagnostics = CloneDiagnostics {
        wait: &wait,
        gate: &gate,
        ssh_log: &ssh_log,
    };
    let (client, _) = home.connect();
    wait.set(None);
    let body = RequestBody::ProjectClone {
        source: format!("elsewhere:{}", origin.display()),
        destination: Some(repos.path("cloned").to_str().unwrap().to_owned()),
        title: None,
    };
    let id: UuidV7 = "017f22e2-79b0-7cc3-98c4-dc0c0c07398d".parse().unwrap();
    // What a Steady that crashed during the same request left.
    let left_over = repos.path(&format!(".cloned.{id}-01KCRT0000ATTEMPT000000001"));
    fs::create_dir_all(left_over.join(".git")).unwrap();
    let cloning = client.request_with_client_request_id(body.clone(), Some(id));

    // The connection that asked for it still answers, and so do others.
    wait.set(Some("initial list_projects(client) while gate shut"));
    let initial = list_projects(&client);
    wait.set(None);
    assert_eq!(initial, []);
    wait.set(Some("connect other"));
    let (other, _) = home.connect();
    wait.set(Some("add_project(other, origin) while gate shut"));
    let added = add_project(&other, &origin, None);
    wait.set(Some(
        "list_projects(client) after add_project while gate shut",
    ));
    let after_add = list_projects(&client);
    wait.set(None);
    assert_eq!(after_add, std::slice::from_ref(&added));

    // A repeat after a lost connection waits for the same clone.
    let repeated = other.request_with_client_request_id(body, Some(id));
    fs::write(&gate, "").unwrap();
    wait.set(Some("outcome(client, cloning) after gate opened"));
    let cloned = outcome(&client, cloning);
    wait.set(None);
    let Outcome::Result(ResponseBody::ProjectCloned { project }) = &cloned else {
        panic!("expected ProjectCloned, got {cloned:?}");
    };
    assert_eq!(project.path, repos.path("cloned").to_str().unwrap());
    wait.set(Some("outcome(other, repeated) after gate opened"));
    let repeated_outcome = outcome(&other, repeated);
    wait.set(None);
    assert_eq!(repeated_outcome, cloned);
    wait.set(Some("final list_projects(client) after clone"));
    let final_projects = list_projects(&client);
    wait.set(None);
    assert_eq!(final_projects, [added, project.clone()]);
    let mut names: Vec<_> = fs::read_dir(&repos.root)
        .unwrap()
        .map(|entry| entry.unwrap().file_name())
        .collect();
    names.sort();
    assert_eq!(names, ["cloned", "gate", "slow"]);
}

#[test]
fn a_steady_that_stops_ends_its_clones_and_the_next_one_clones_again() {
    let repos = TempRepos::new();
    let origin = repos.init("slow");
    let gate = repos.path("gate");
    let home = Home::new();
    gate_ssh_clones(&home.paths().config.parent().unwrap().join("user"), &gate);
    let steady = home.start(options(&home));
    let (client, _) = home.connect();
    let cloning = client.request(RequestBody::ProjectClone {
        source: format!("elsewhere:{}", origin.display()),
        destination: Some(repos.path("cloned").to_str().unwrap().to_owned()),
        title: None,
    });
    let unfinished = || {
        let mut entries = fs::read_dir(&repos.root).unwrap();
        entries.any(|entry| {
            let name = entry.unwrap().file_name();
            name.to_string_lossy().starts_with(".cloned.")
        })
    };
    wait_for("the clone to start", || unfinished().then_some(()));

    // The gate stays shut, so the clone would never end by itself.
    let stopping = thread::spawn(move || drop(steady));
    wait_for("Steady to stop", || stopping.is_finished().then_some(()));
    assert!(!unfinished());

    // The client sends the request again, because it never got an answer.
    let _steady = home.start(options(&home));
    fs::write(&gate, "").unwrap();
    let cloned = outcome(&client, cloning);
    assert!(
        matches!(cloned, Outcome::Result(ResponseBody::ProjectCloned { .. })),
        "{cloned:?}"
    );
}

#[test]
fn a_project_move_that_the_database_fails_leaves_the_overrides_where_they_were() {
    let repos = TempRepos::new();
    let old = repos.init("old");
    let new = repos.init("new");
    let home = Home::new();
    let settings = format!("[projects.\"{}\".archive]\nafter_days = 3\n", old.display());
    configure(&home, &settings);
    let steady = home.start(options(&home));
    let (client, _) = home.connect();
    let project = add_project(&client, &old, None);
    drop((client, steady));
    open_database(&home)
        .write(|tx| {
            tx.execute_batch(
                "CREATE TRIGGER broken BEFORE UPDATE OF path ON projects
                 BEGIN SELECT RAISE(ABORT, 'broken'); END;",
            )
        })
        .unwrap();

    let steady = home.start(options(&home));
    let (client, _) = home.connect();
    client.request(RequestBody::ProjectMove {
        project_id: project.id,
        path: new.to_str().unwrap().to_owned(),
    });
    // A failure of the database drops the connection.
    while !matches!(next_event(&client), ClientEvent::Disconnected) {}
    drop((client, steady));
    let text = fs::read_to_string(home.paths().config.join("steady.toml")).unwrap();
    assert_eq!(text, settings);
}

#[test]
fn project_rename_and_move_update_database_index_and_settings_overrides() {
    let repos = TempRepos::new();
    let repo_a = repos.init("repo-a");
    let repo_b = repos.init("repo-b");
    let repo_c = repos.init("repo-c");
    let plain = repos.path("plain");
    fs::create_dir_all(&plain).unwrap();

    let home = Home::new();
    FakeClaude::install(&home, &Scenario::claude());
    configure(
        &home,
        &format!(
            "# Project overrides\n\
             [projects.\"{}\".threads]\n\
             default_access = \"supervised\"\n",
            repo_a.display()
        ),
    );
    let _steady = home.start(options(&home));
    let (client, _) = home.connect();
    let (viewer, _) = home.connect();
    subscribe_index(&viewer);

    let project = add_project(&client, &repo_a, None);
    let _ = next_project_change(&viewer);

    // Per-Project override applies to Threads created in the Project.
    let thread_a = create_thread(&client, &repo_a);
    assert_eq!(thread_a.project_id.as_ref(), Some(&project.id));
    assert_eq!(thread_a.access_level, AccessLevel::Supervised);

    // Rename sets and clears title and updates the Environment index.
    let ResponseBody::ProjectRenamed { project: renamed } = result(
        &client,
        RequestBody::ProjectRename {
            project_id: project.id.clone(),
            title: Some("Renamed".to_owned()),
        },
    ) else {
        panic!("expected ProjectRenamed");
    };
    assert_eq!(renamed.title.as_deref(), Some("Renamed"));
    let IndexChange::Upsert { record } = next_project_change(&viewer) else {
        panic!("expected project upsert");
    };
    assert_eq!(record.value["title"], json!("Renamed"));

    let ResponseBody::ProjectRenamed { project: cleared } = result(
        &client,
        RequestBody::ProjectRename {
            project_id: project.id.clone(),
            title: None,
        },
    ) else {
        panic!("expected ProjectRenamed");
    };
    assert_eq!(cleared.title, None);
    let _ = next_project_change(&viewer);

    // Moving to a non-git folder is refused with a `git init` hint.
    let non_git = error(
        &client,
        RequestBody::ProjectMove {
            project_id: project.id.clone(),
            path: plain.to_str().unwrap().to_owned(),
        },
    );
    assert_eq!(non_git.code, ErrorCode::NotAGitRepository);
    assert!(non_git.message.contains("git init"));

    // Add `repo_c` and verify moving onto another Project's path is refused.
    let _other = add_project(&client, &repo_c, None);
    let _ = next_project_change(&viewer);
    assert_eq!(
        error(
            &client,
            RequestBody::ProjectMove {
                project_id: project.id.clone(),
                path: repo_c.to_str().unwrap().to_owned(),
            },
        )
        .code,
        ErrorCode::ProjectExists
    );

    // A Thread made where the Project is about to move to is linked to it then.
    let early = create_thread(&client, &repo_b);
    assert_eq!(early.project_id, None);

    // Move `repo_a` -> `repo_b`: updates DB, publishes index, rewrites `steady.toml` via CAS,
    // and immediately applies the moved override to new Threads.
    let ResponseBody::ProjectMoved { project: moved } = result(
        &client,
        RequestBody::ProjectMove {
            project_id: project.id.clone(),
            path: repo_b.to_str().unwrap().to_owned(),
        },
    ) else {
        panic!("expected ProjectMoved");
    };
    assert_eq!(moved.id, project.id);
    assert_eq!(moved.path, repo_b.to_str().unwrap());
    assert!(!moved.missing);

    let IndexChange::Upsert { record } = next_project_change(&viewer) else {
        panic!("expected project upsert after move");
    };
    assert_eq!(record.value["path"], json!(repo_b.to_str().unwrap()));

    let ResponseBody::SettingsText { text, .. } = result(&client, RequestBody::SettingsText) else {
        panic!("expected settings text");
    };
    assert!(text.contains("# Project overrides"), "{text}");
    assert!(
        text.contains(&format!("[projects.\"{}\".threads]", repo_b.display())),
        "{text}"
    );
    assert!(!text.contains(repo_a.to_str().unwrap()), "{text}");

    let thread_b = create_thread(&client, &repo_b);
    assert_eq!(thread_b.project_id.as_ref(), Some(&project.id));
    assert_eq!(thread_b.access_level, AccessLevel::Supervised);
    // The Threads from before belong to the same Project.
    for thread in list_threads(&client) {
        assert_eq!(thread.project_id.as_ref(), Some(&project.id));
    }

    // Moving onto a destination that already has overrides in `steady.toml` is refused without
    // modifying the Project or `steady.toml`.
    let repo_d = repos.init("repo-d");
    let ResponseBody::SettingsText { revision, text } = result(&client, RequestBody::SettingsText)
    else {
        panic!("expected settings text");
    };
    let with_collision = format!(
        "{text}\n[projects.\"{}\".archive]\nafter_days = 99\n",
        repo_d.display()
    );
    result(
        &client,
        RequestBody::SettingsReplace {
            base: revision,
            text: with_collision.clone(),
        },
    );
    assert_eq!(
        error(
            &client,
            RequestBody::ProjectMove {
                project_id: project.id.clone(),
                path: repo_d.to_str().unwrap().to_owned(),
            },
        )
        .code,
        ErrorCode::InvalidSettingsEdit
    );
    assert_eq!(
        list_projects(&client)
            .into_iter()
            .find(|item| item.id == project.id)
            .unwrap()
            .path,
        repo_b.to_str().unwrap()
    );
    let ResponseBody::SettingsText { text: after, .. } = result(&client, RequestBody::SettingsText)
    else {
        panic!("expected settings text");
    };
    assert_eq!(after, with_collision);

    // Unknown Project ids are refused across rename, move, remove, and delete.
    let ghost = ProjectId::new("01HF7YAT00NOSUCHPROJ000001");
    for body in [
        RequestBody::ProjectRename {
            project_id: ghost.clone(),
            title: Some("Ghost".to_owned()),
        },
        RequestBody::ProjectMove {
            project_id: ghost.clone(),
            path: repo_d.to_str().unwrap().to_owned(),
        },
        RequestBody::ProjectRemove {
            project_id: ghost.clone(),
            force: true,
        },
        RequestBody::ProjectDelete {
            project_id: ghost,
            confirm: true,
        },
    ] {
        assert_eq!(error(&client, body).code, ErrorCode::UnknownProject);
    }
}

#[test]
fn worktree_cwd_resolution_links_threads_and_applies_project_overrides() {
    let repos = TempRepos::new();
    let repo = repos.init("worktree-proj");
    let sub = repo.join("crates/app");
    fs::create_dir_all(&sub).unwrap();
    let wt = repos.add_worktree(&repo, "wt-1", "feat/wt");
    let wt_sub = wt.join("nested");
    fs::create_dir_all(&wt_sub).unwrap();
    let other_repo = repos.init("unregistered");
    let plain = repos.path("plain");
    fs::create_dir_all(&plain).unwrap();

    let home = Home::new();
    FakeClaude::install(&home, &Scenario::claude());
    configure(
        &home,
        &format!(
            "[profiles.work]\n\
             harness = \"claude\"\n\
             \n\
             [projects.\"{}\".threads]\n\
             default_model = {{ profile = \"work\", model = \"opus\" }}\n\
             default_access = \"auto_accept_edits\"\n",
            repo.display()
        ),
    );
    let _steady = home.start(options(&home));
    let (client, _) = home.connect();

    let project = add_project(&client, &repo, None);

    for cwd in [&repo, &sub, &wt, &wt_sub] {
        assert_eq!(
            resolve_project(&client, cwd),
            Some(project.clone()),
            "{}",
            cwd.display()
        );
    }
    assert_eq!(resolve_project(&client, &other_repo), None);
    assert_eq!(resolve_project(&client, &plain), None);
    assert_eq!(
        error(
            &client,
            RequestBody::ProjectResolve {
                cwd: "relative".to_owned(),
            },
        )
        .code,
        ErrorCode::InvalidCwd
    );

    // Creating a Thread inside a linked Worktree links it to the Project and uses its overrides.
    let wt_thread = create_thread(&client, &wt_sub);
    assert_eq!(wt_thread.project_id.as_ref(), Some(&project.id));
    assert_eq!(wt_thread.profile, "work");
    assert_eq!(wt_thread.model.as_deref(), Some("opus"));
    assert_eq!(wt_thread.access_level, AccessLevel::AutoAcceptEdits);

    // Creating a Thread outside any Project leaves `project_id` unset and uses Environment defaults.
    let plain_thread = create_thread(&client, &plain);
    assert_eq!(plain_thread.project_id, None);
    assert_eq!(plain_thread.profile, "claude");
    assert_eq!(plain_thread.access_level, AccessLevel::FullAccess);
}

#[test]
fn project_remove_refuses_while_threads_exist_unless_forced_and_never_touches_disk() {
    let repos = TempRepos::new();
    let repo_with_threads = repos.init("has-threads");
    let empty_repo = repos.init("empty-proj");

    let home = Home::new();
    let _steady = home.start(options(&home));
    let (client, _) = home.connect();
    let (viewer, _) = home.connect();
    subscribe_index(&viewer);

    let with_threads = add_project(&client, &repo_with_threads, None);
    let empty = add_project(&client, &empty_repo, None);
    let _ = next_project_change(&viewer);
    let _ = next_project_change(&viewer);

    // Empty Project removes cleanly without `force`.
    assert_eq!(
        result(
            &client,
            RequestBody::ProjectRemove {
                project_id: empty.id.clone(),
                force: false,
            },
        ),
        ResponseBody::ProjectRemoved
    );
    assert_eq!(
        next_project_change(&viewer),
        IndexChange::Delete {
            kind: PROJECT_RECORD_KIND.to_owned(),
            key: empty.id.as_str().to_owned(),
        }
    );
    assert!(empty_repo.join("README.md").exists());

    // Project with a Thread refuses remove without `force`.
    let thread = create_thread(&client, &repo_with_threads);
    assert_eq!(thread.project_id.as_ref(), Some(&with_threads.id));
    assert_eq!(
        error(
            &client,
            RequestBody::ProjectRemove {
                project_id: with_threads.id.clone(),
                force: false,
            },
        )
        .code,
        ErrorCode::ProjectHasThreads
    );
    assert_eq!(list_projects(&client), std::slice::from_ref(&with_threads));

    // Forced remove removes the Project, keeps the Thread unlinked, and leaves repo on disk.
    assert_eq!(
        result(
            &client,
            RequestBody::ProjectRemove {
                project_id: with_threads.id.clone(),
                force: true,
            },
        ),
        ResponseBody::ProjectRemoved
    );
    assert_eq!(
        next_project_change(&viewer),
        IndexChange::Delete {
            kind: PROJECT_RECORD_KIND.to_owned(),
            key: with_threads.id.as_str().to_owned(),
        }
    );
    assert_eq!(list_projects(&client), []);
    let threads = list_threads(&client);
    assert_eq!(threads.len(), 1);
    assert_eq!(threads[0].id, thread.id);
    assert_eq!(threads[0].project_id, None);
    assert!(repo_with_threads.join("README.md").exists());
}

#[test]
fn project_delete_requires_confirmation_permanently_deletes_threads_and_keeps_repo_on_disk() {
    let repos = TempRepos::new();
    let repo = repos.init("doomed");
    let other_dir = repos.path("outside");
    fs::create_dir_all(&other_dir).unwrap();

    let home = Home::new();
    let scenario =
        Scenario::claude().with_turn(says("Working").with_action(Action::wait_for_interrupt()));
    FakeClaude::install(&home, &scenario);
    let _steady = home.start(options(&home));
    let (client, _) = home.connect();
    let (viewer, _) = home.connect();
    subscribe_index(&viewer);

    let project = add_project(&client, &repo, Some("Doomed"));
    let _ = next_project_change(&viewer);

    // One idle Thread and one running Thread with a live holder in this Project, plus one outside.
    let idle = create_thread(&client, &repo);
    let running_thread = create_thread(&client, &repo);
    let running = Follower::follow(home.connect().0, running_thread.id.clone());
    running.send("Start");
    running.wait_for_text("Working");
    assert_eq!(home.holder_sockets().len(), 1);

    let outsider = create_thread(&client, &other_dir);
    assert_eq!(outsider.project_id, None);

    // Refused without explicit `confirm: true`.
    assert_eq!(
        error(
            &client,
            RequestBody::ProjectDelete {
                project_id: project.id.clone(),
                confirm: false,
            },
        )
        .code,
        ErrorCode::ConfirmationRequired
    );
    assert_eq!(list_projects(&client), std::slice::from_ref(&project));
    assert_eq!(list_threads(&client).len(), 3);

    // Confirmed delete removes Project, permanently deletes its Threads and stops its holder,
    // while leaving unrelated Threads and the repository on disk intact.
    assert_eq!(
        result(
            &client,
            RequestBody::ProjectDelete {
                project_id: project.id.clone(),
                confirm: true,
            },
        ),
        ResponseBody::ProjectDeleted { deleted_threads: 2 }
    );
    assert_eq!(
        next_project_change(&viewer),
        IndexChange::Delete {
            kind: PROJECT_RECORD_KIND.to_owned(),
            key: project.id.as_str().to_owned(),
        }
    );
    assert_eq!(list_projects(&client), []);
    assert_eq!(list_threads(&client), [outsider]);

    // Deleted Threads are gone from requests and Thread log subscriptions.
    for deleted_id in [&idle.id, &running_thread.id] {
        assert_eq!(
            error(
                &client,
                RequestBody::ThreadSend {
                    thread_id: deleted_id.clone(),
                    text: "Still there?".to_owned(),
                    follow_up: None,
                    attachments: Vec::new(),
                },
            )
            .code,
            ErrorCode::UnknownThread
        );
        let (reader, _) = home.connect();
        reader.subscribe_thread_log(deleted_id.clone(), None);
        let refused = loop {
            if let ClientEvent::SubscribeFailed { error, .. } = next_event(&reader) {
                break error;
            }
        };
        assert_eq!(refused.code, ErrorCode::UnknownThread);
    }

    // The deleted Thread's holder stops cleanly.
    wait_for("deleted Thread's holder to stop", || {
        home.holder_sockets().is_empty().then_some(())
    });

    // The repository on disk is untouched.
    assert!(repo.join("README.md").exists());
    assert!(repo.join(".git").is_dir());
}

#[test]
fn a_harness_that_outlives_the_delete_of_its_thread_is_stopped_by_the_next_steady() {
    let repos = TempRepos::new();
    let repo = repos.init("doomed");
    let home = Home::new();
    let scenario =
        Scenario::claude().with_turn(says("Working").with_action(Action::wait_for_interrupt()));
    FakeClaude::install(&home, &scenario);
    let steady = home.start(options(&home));
    let (client, _) = home.connect();
    let project = add_project(&client, &repo, None);
    let running = Follower::follow(home.connect().0, create_thread(&client, &repo).id);
    running.send("Start");
    running.wait_for_text("Working");
    drop((running, client, steady));
    assert_eq!(home.holder_sockets().len(), 1);

    // A Steady that crashes right after it commits the delete.
    delete_project(&home, &project);
    let _steady = home.start(options(&home));
    wait_for("the deleted Thread's holder to stop", || {
        home.holder_sockets().is_empty().then_some(())
    });
}

#[test]
fn a_deleted_threads_holder_that_was_killed_leaves_nothing_behind() {
    let repos = TempRepos::new();
    let repo = repos.init("doomed");
    let home = Home::new();
    let scenario =
        Scenario::claude().with_turn(says("Working").with_action(Action::wait_for_interrupt()));
    FakeClaude::install(&home, &scenario);
    let steady = home.start(options(&home));
    let (client, _) = home.connect();
    let project = add_project(&client, &repo, None);
    let thread = create_thread(&client, &repo);
    let running = Follower::follow(home.connect().0, thread.id.clone());
    running.send("Start");
    running.wait_for_text("Working");
    drop((running, client, steady));
    delete_project(&home, &project);
    let holder = holders_of(&home, &thread.id).pop().unwrap();
    let pid = holder.pid.unwrap().to_string();
    let killed = Command::new("kill").args(["-KILL", &pid]).status().unwrap();
    assert!(killed.success());
    wait_for("the holder to go", || {
        UnixStream::connect(&holder.paths.socket).err()
    });
    assert_eq!(home.holder_sockets().len(), 1);

    let steady = home.start(options(&home));
    wait_for("the stale files to go", || {
        (home.holder_sockets().is_empty() && home.spools().is_empty()).then_some(())
    });
    drop(steady);
    assert_eq!(holders_of(&home, &thread.id), []);
}

#[test]
fn a_deleted_threads_holder_that_was_still_starting_is_waited_for() {
    let home = Home::new();
    let deleted = ThreadId::new("01HF7YAT00DELETED000000001");
    let id = HolderId::new("starting").unwrap();
    let paths = home.paths();
    paths.prepare().unwrap();
    let holder = Holder {
        id: id.clone(),
        kind: HolderKind::Pipe,
        owner: HolderOwner::Thread(deleted.clone()),
        paths: HolderPaths::from_dirs(&paths.runtime, &paths.state, &id),
        pid: None,
        protocol_version: None,
        state: HolderState::Spawning,
        cursor: 0,
    };
    let socket = holder.paths.socket.clone();
    fs::create_dir_all(socket.parent().unwrap()).unwrap();
    open_database(&home)
        .write(move |tx| holders::insert(tx, &holder))
        .unwrap();

    let steady = home.start(options(&home));
    thread::sleep(Duration::from_millis(100));
    let listener = UnixListener::bind(&socket).unwrap();
    listener.set_nonblocking(true).unwrap();
    wait_for("Steady to reach the holder", || listener.accept().ok());
    // It didn't answer, so it may still run, and stays known.
    drop(steady);
    assert_eq!(holders_of(&home, &deleted).len(), 1);
}

#[test]
fn vanished_repo_marks_project_missing_keeping_threads_and_restores_when_returned() {
    let repos = TempRepos::new();
    let repo = repos.init("removable-drive");
    let parked = repos.path("parked-drive");

    let home = Home::new();
    let steady = home.start(options(&home));
    let (client, _) = home.connect();
    let (viewer, _) = home.connect();
    subscribe_index(&viewer);

    let project = add_project(&client, &repo, Some("Drive"));
    let _ = next_project_change(&viewer);
    let thread = create_thread(&client, &repo);
    assert_eq!(thread.project_id.as_ref(), Some(&project.id));

    // Directory vanishes: monitor marks the Project missing and publishes an index update,
    // while keeping its Threads intact.
    fs::rename(&repo, &parked).unwrap();
    let IndexChange::Upsert { record } = next_project_change(&viewer) else {
        panic!("expected missing upsert");
    };
    let missing = serde_json::from_value::<Project>(record.value).unwrap();
    assert_eq!(missing.id, project.id);
    assert!(missing.missing);
    assert_eq!(list_projects(&client), std::slice::from_ref(&missing));
    assert_eq!(list_threads(&client), std::slice::from_ref(&thread));

    // Restart while still missing: stays missing and keeps Threads.
    drop(viewer);
    drop(client);
    drop(steady);
    let _steady = home.start(options(&home));
    let (client, _) = home.connect();
    let (viewer, _) = home.connect();
    let snapshot = subscribe_index(&viewer);
    assert_eq!(
        snapshot
            .get(PROJECT_RECORD_KIND, project.id.as_str())
            .unwrap()["missing"],
        json!(true)
    );
    assert_eq!(list_projects(&client), [missing]);
    assert_eq!(list_threads(&client), std::slice::from_ref(&thread));

    // Directory returns: monitor restores the Project to present and publishes an index update.
    fs::rename(&parked, &repo).unwrap();
    let IndexChange::Upsert { record } = next_project_change(&viewer) else {
        panic!("expected restored upsert");
    };
    let restored = serde_json::from_value::<Project>(record.value).unwrap();
    assert_eq!(restored.id, project.id);
    assert!(!restored.missing);
    assert_eq!(list_projects(&client), std::slice::from_ref(&restored));
    assert_eq!(resolve_project(&client, &repo), Some(restored));
    assert_eq!(list_threads(&client), std::slice::from_ref(&thread));

    // A missing Project moved to its new directory on disk is restored to present while keeping
    // its Threads linked.
    let relocated = repos.path("relocated-drive");
    fs::rename(&repo, &relocated).unwrap();
    let IndexChange::Upsert { record } = next_project_change(&viewer) else {
        panic!("expected missing upsert");
    };
    assert_eq!(record.value["missing"], json!(true));
    let ResponseBody::ProjectMoved { project: moved } = result(
        &client,
        RequestBody::ProjectMove {
            project_id: project.id.clone(),
            path: relocated.to_str().unwrap().to_owned(),
        },
    ) else {
        panic!("expected ProjectMoved");
    };
    assert_eq!(moved.path, relocated.to_str().unwrap());
    assert!(!moved.missing);
    assert_eq!(list_threads(&client), [thread]);
}

#[test]
fn a_remote_changed_while_steady_was_stopped_shows_after_it_starts() {
    let repos = TempRepos::new();
    let repo = repos.init("forked");
    run_git(
        &repo,
        &["remote", "add", "origin", "git@github.com:fork/stead.git"],
    );
    let home = Home::new();
    let steady = home.start(options(&home));
    let (client, _) = home.connect();
    let project = add_project(&client, &repo, None);
    assert_eq!(project.remote_url.as_deref(), Some("github.com/fork/stead"));
    drop(client);
    drop(steady);

    let upstream = "https://github.com/soodoh/stead";
    run_git(&repo, &["remote", "add", "upstream", upstream]);
    let _steady = home.start(options(&home));
    let (client, _) = home.connect();
    wait_for("the Project's new remote URL", || {
        let projects = list_projects(&client);
        (projects[0].remote_url.as_deref() == Some("github.com/soodoh/stead")).then_some(())
    });
}

#[test]
fn settings_reload_clears_unmatched_project_warning_when_project_is_added() {
    let repos = TempRepos::new();
    let repo = repos.init("warn-check");
    let mut steady = Scratch::new();
    let config = steady.home().join("config");
    fs::create_dir_all(&config).unwrap();
    fs::write(
        config.join("steady.toml"),
        format!(
            "[projects.\"{}\".archive]\nafter_days = 14\n",
            repo.display()
        ),
    )
    .unwrap();
    steady.serve();

    let expected_warning = format!("no Project has its repository at `{}`", repo.display());
    let has_warning = |lines: &[serde_json::Value]| {
        lines
            .iter()
            .filter(|line| line["level"] == "WARN" && line["fields"]["warning"] == expected_warning)
            .count()
    };
    let initial_warnings = has_warning(&steady.log_lines());
    assert_eq!(initial_warnings, 1);

    let client = steady.connect();
    let before_loads = steady
        .log_lines()
        .iter()
        .filter(|line| line["fields"]["message"] == "settings loaded")
        .count();
    let _project = add_project(&client, &repo, None);

    // Watcher reloads `steady.toml` with the newly added Project and logs no new unmatched warning.
    wait_for("settings reload after project_add", || {
        let loads = steady
            .log_lines()
            .iter()
            .filter(|line| line["fields"]["message"] == "settings loaded")
            .count();
        (loads > before_loads).then_some(())
    });
    assert_eq!(has_warning(&steady.log_lines()), initial_warnings);
}

#[test]
fn database_migration_from_before_projects_preserves_threads_and_found_by_root_publishes() {
    let repos = TempRepos::new();
    let repo = repos.init("root-found");

    let home = Home::new();
    let paths = home.paths();
    paths.prepare().unwrap();
    {
        let db = Database::open(
            &paths.database(),
            &paths.progress_note(),
            // Migration 8 adds `projects`.
            &MIGRATIONS[..7],
            Timestamp::from_unix_millis(0).unwrap(),
            |_| (),
        )
        .unwrap();
        db.write(|tx| {
            tx.execute_batch(
                "INSERT INTO threads (id, cwd, state, profile)
                 VALUES ('01HF7YAT00OLDTHREAD0000001', '/', '\"idle\"', 'claude');",
            )
        })
        .unwrap();
    }

    // Open with latest migrations and seed a root-found Project directly to verify persistence
    // and startup index publication for #192.
    let root_project = Project {
        id: ProjectId::new("01HF7YAT00ROOTPROJ00000001"),
        path: repo.to_str().unwrap().to_owned(),
        title: None,
        found_by_root: true,
        missing: false,
        remote_url: None,
    };
    {
        let db = Database::open(
            &paths.database(),
            &paths.progress_note(),
            MIGRATIONS,
            Timestamp::from_unix_millis(1).unwrap(),
            |_| (),
        )
        .unwrap();
        assert!(
            paths.data.join("steady.db.bak-7").exists(),
            "Steady should migrate from version 7 and run migration 8"
        );
        let project = root_project.clone();
        db.write(move |tx| {
            db_projects::create(tx, &project, Timestamp::from_unix_millis(1).unwrap())
        })
        .unwrap();
    }

    let _steady = home.start(options(&home));
    let (client, _) = home.connect();
    let threads = list_threads(&client);
    assert_eq!(threads.len(), 1);
    assert_eq!(threads[0].id.as_str(), "01HF7YAT00OLDTHREAD0000001");
    assert_eq!(threads[0].project_id, None);

    assert_eq!(list_projects(&client), std::slice::from_ref(&root_project));
    let snapshot = subscribe_index(&client);
    let record = snapshot
        .get(PROJECT_RECORD_KIND, root_project.id.as_str())
        .unwrap();
    assert_eq!(
        serde_json::from_value::<Project>(record.clone()).unwrap(),
        root_project
    );
}
