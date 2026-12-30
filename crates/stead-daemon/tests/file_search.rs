//! Seam 4 tests for `file_search` on real temp git repositories and Worktrees, driven through
//! `stead-client` against a real Steady.

mod common;

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use common::{Home, outcome};
use stead_daemon::serve::Options;
use stead_daemon::session::SteadyRequests;
use stead_protocol::project::ProjectId;
use stead_protocol::request::{ErrorCode, Outcome, RequestBody, ResponseBody};

struct TempRepos {
    root: PathBuf,
}

impl TempRepos {
    fn new() -> Self {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let root = std::env::temp_dir().join(format!(
            "sfs-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();
        let root = fs::canonicalize(&root).unwrap();
        Self { root }
    }

    fn init(&self, name: &str) -> PathBuf {
        let dir = self.root.join(name);
        fs::create_dir_all(&dir).unwrap();
        run_git(&dir, &["init"]);
        run_git(&dir, &["config", "user.email", "test@stead.example"]);
        run_git(&dir, &["config", "user.name", "Stead Test"]);
        fs::write(dir.join(".gitignore"), "ignored.log\ntarget/\n!keep.log\n").unwrap();
        fs::create_dir_all(dir.join("src/nested")).unwrap();
        fs::create_dir_all(dir.join("target")).unwrap();
        fs::write(dir.join("README.md"), "# demo\n").unwrap();
        fs::write(dir.join("src/main.rs"), "fn main() {}\n").unwrap();
        fs::write(dir.join("src/deleted_later.rs"), "fn gone() {}\n").unwrap();
        fs::write(dir.join("src/nested/.gitignore"), "*.tmp\n").unwrap();
        fs::write(dir.join("src/nested/FileSearchBox.tsx"), "").unwrap();
        run_git(&dir, &["add", "."]);
        run_git(&dir, &["commit", "-m", "init"]);
        fs::canonicalize(dir).unwrap()
    }

    fn add_worktree(&self, repo: &Path, name: &str, branch: &str) -> PathBuf {
        let dir = self.root.join(name);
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

fn options(home: &Home) -> Options {
    Options {
        requests: Arc::new(SteadyRequests),
        ..home.options()
    }
}

fn add_project(client: &stead_client::Client, path: &Path) -> ProjectId {
    let req = client.request(RequestBody::ProjectAdd {
        path: path.to_str().unwrap().to_owned(),
        title: None,
    });
    match outcome(client, req) {
        Outcome::Result(ResponseBody::ProjectAdded { project }) => project.id,
        other => panic!("expected ProjectAdded, got {other:?}"),
    }
}

#[test]
fn file_search_honours_gitignore_worktrees_and_fuzzy_ranking() {
    let home = Home::new();
    let _steady = home.start(options(&home));
    let (client, _) = home.connect();
    let repos = TempRepos::new();
    let repo = repos.init("alpha");
    let other_repo = repos.init("beta");

    // Untracked files: some ignored by root .gitignore, nested .gitignore, or .git/info/exclude.
    fs::write(repo.join("ignored.log"), "secret").unwrap();
    fs::write(repo.join("target/artifact"), "bin").unwrap();
    fs::write(repo.join("src/nested/skip.tmp"), "tmp").unwrap();
    fs::write(repo.join("src/nested/untracked_keep.rs"), "fn ok() {}").unwrap();
    fs::write(repo.join(".git/info/exclude"), "local_exclude.txt\n").unwrap();
    fs::write(repo.join("local_exclude.txt"), "excluded").unwrap();
    // Deleted tracked file should not appear.
    fs::remove_file(repo.join("src/deleted_later.rs")).unwrap();
    // Negated file in root .gitignore should appear.
    fs::write(repo.join("keep.log"), "kept").unwrap();

    let project_id = add_project(&client, &repo);

    // Empty query returns sorted relative paths excluding ignored/deleted/.git entries.
    let all_req = client.request(RequestBody::FileSearch {
        project_id: Some(project_id.clone()),
        cwd: None,
        query: String::new(),
        limit: None,
    });
    let (all_paths, truncated) = match outcome(&client, all_req) {
        Outcome::Result(ResponseBody::FileSearchResults { matches, truncated }) => (
            matches.into_iter().map(|m| m.path).collect::<Vec<_>>(),
            truncated,
        ),
        other => panic!("expected FileSearchResults, got {other:?}"),
    };
    assert!(!truncated);
    assert_eq!(
        all_paths,
        vec![
            ".gitignore",
            "README.md",
            "keep.log",
            "src/main.rs",
            "src/nested/.gitignore",
            "src/nested/FileSearchBox.tsx",
            "src/nested/untracked_keep.rs",
        ]
    );

    // Fuzzy camelCase match finds FileSearchBox.tsx.
    let fuzzy_req = client.request(RequestBody::FileSearch {
        project_id: Some(project_id.clone()),
        cwd: None,
        query: "fsb".to_owned(),
        limit: Some(1),
    });
    match outcome(&client, fuzzy_req) {
        Outcome::Result(ResponseBody::FileSearchResults { matches, truncated }) => {
            assert!(!truncated);
            assert_eq!(matches.len(), 1);
            assert_eq!(matches[0].path, "src/nested/FileSearchBox.tsx");
        }
        other => panic!("expected FileSearchResults, got {other:?}"),
    }

    // Truncated flag is set when limit trims matches, and limit 0 reports truncated only when at
    // least one file actually matches.
    let capped_req = client.request(RequestBody::FileSearch {
        project_id: Some(project_id.clone()),
        cwd: None,
        query: String::new(),
        limit: Some(2),
    });
    match outcome(&client, capped_req) {
        Outcome::Result(ResponseBody::FileSearchResults { matches, truncated }) => {
            assert!(truncated);
            assert_eq!(matches.len(), 2);
        }
        other => panic!("expected FileSearchResults, got {other:?}"),
    }
    let zero_no_match = client.request(RequestBody::FileSearch {
        project_id: Some(project_id.clone()),
        cwd: None,
        query: "zzz_nonexistent".to_owned(),
        limit: Some(0),
    });
    match outcome(&client, zero_no_match) {
        Outcome::Result(ResponseBody::FileSearchResults { matches, truncated }) => {
            assert!(matches.is_empty());
            assert!(!truncated);
        }
        other => panic!("expected FileSearchResults, got {other:?}"),
    }
    let zero_with_match = client.request(RequestBody::FileSearch {
        project_id: Some(project_id.clone()),
        cwd: None,
        query: "main".to_owned(),
        limit: Some(0),
    });
    match outcome(&client, zero_with_match) {
        Outcome::Result(ResponseBody::FileSearchResults { matches, truncated }) => {
            assert!(matches.is_empty());
            assert!(truncated);
        }
        other => panic!("expected FileSearchResults, got {other:?}"),
    }
    let zero_empty_query = client.request(RequestBody::FileSearch {
        project_id: Some(project_id.clone()),
        cwd: None,
        query: String::new(),
        limit: Some(0),
    });
    match outcome(&client, zero_empty_query) {
        Outcome::Result(ResponseBody::FileSearchResults { matches, truncated }) => {
            assert!(matches.is_empty());
            assert!(truncated);
        }
        other => panic!("expected FileSearchResults, got {other:?}"),
    }

    // Searching a Worktree with `project_id` + `cwd` sees Worktree-only files and ignores its
    // ignored files.
    let wt = repos.add_worktree(&repo, "alpha-wt", "feat/search");
    fs::write(wt.join("worktree_only.rs"), "fn wt() {}\n").unwrap();
    fs::write(wt.join("ignored.log"), "wt ignored").unwrap();
    let wt_req = client.request(RequestBody::FileSearch {
        project_id: Some(project_id.clone()),
        cwd: Some(wt.to_str().unwrap().to_owned()),
        query: "wonly".to_owned(),
        limit: None,
    });
    match outcome(&client, wt_req) {
        Outcome::Result(ResponseBody::FileSearchResults { matches, .. }) => {
            assert_eq!(matches.len(), 1);
            assert_eq!(matches[0].path, "worktree_only.rs");
        }
        other => panic!("expected FileSearchResults, got {other:?}"),
    }
    let wt_ignored_req = client.request(RequestBody::FileSearch {
        project_id: Some(project_id.clone()),
        cwd: Some(wt.to_str().unwrap().to_owned()),
        query: "ignored.log".to_owned(),
        limit: None,
    });
    match outcome(&client, wt_ignored_req) {
        Outcome::Result(ResponseBody::FileSearchResults { matches, .. }) => {
            assert!(matches.is_empty());
        }
        other => panic!("expected FileSearchResults, got {other:?}"),
    }

    // Standalone `cwd` works too without `project_id`.
    let cwd_req = client.request(RequestBody::FileSearch {
        project_id: None,
        cwd: Some(other_repo.to_str().unwrap().to_owned()),
        query: "main".to_owned(),
        limit: None,
    });
    match outcome(&client, cwd_req) {
        Outcome::Result(ResponseBody::FileSearchResults { matches, .. }) => {
            assert_eq!(matches[0].path, "src/main.rs");
        }
        other => panic!("expected FileSearchResults, got {other:?}"),
    }

    // Mismatched `project_id` and `cwd` is rejected with InvalidWorkspace.
    let mismatch_req = client.request(RequestBody::FileSearch {
        project_id: Some(project_id),
        cwd: Some(other_repo.to_str().unwrap().to_owned()),
        query: "main".to_owned(),
        limit: None,
    });
    match outcome(&client, mismatch_req) {
        Outcome::Error(err) => assert_eq!(err.code, ErrorCode::InvalidWorkspace),
        other => panic!("expected InvalidWorkspace, got {other:?}"),
    }

    // Non-git directory and missing target return typed errors.
    let non_git = repos.root.join("plain");
    fs::create_dir_all(&non_git).unwrap();
    let non_git_req = client.request(RequestBody::FileSearch {
        project_id: None,
        cwd: Some(non_git.to_str().unwrap().to_owned()),
        query: "a".to_owned(),
        limit: None,
    });
    match outcome(&client, non_git_req) {
        Outcome::Error(err) => assert_eq!(err.code, ErrorCode::NotAGitRepository),
        other => panic!("expected NotAGitRepository, got {other:?}"),
    }

    let missing_req = client.request(RequestBody::FileSearch {
        project_id: None,
        cwd: None,
        query: "a".to_owned(),
        limit: None,
    });
    match outcome(&client, missing_req) {
        Outcome::Error(err) => assert_eq!(err.code, ErrorCode::InvalidCwd),
        other => panic!("expected InvalidCwd, got {other:?}"),
    }
}
