//! What Steady has git do for Worktrees. Each error is a message for the user.

use std::ffi::OsStr;
use std::fs;
use std::path::{Path, PathBuf};
use std::thread;
use std::time::{Duration, Instant};

use crate::projects::git::{git_command, run_cancellable};

/// How long fetching a base ref may take.
const FETCH_TIMEOUT: Duration = Duration::from_secs(120);
/// How long making or removing a Worktree may take, with every file to check out and any hook that
/// the user has for that.
const CHECKOUT_TIMEOUT: Duration = Duration::from_secs(10 * 60);
/// How long anything else may take.
const QUERY_TIMEOUT: Duration = Duration::from_secs(30);
/// How often to try a fetch that another one got in the way of.
const FETCH_ATTEMPTS: u32 = 5;

/// What a repository's own checkout is on.
const HEAD: &str = "HEAD";
/// Where a clone records which branch is the default one of `origin`.
const ORIGIN_HEAD: &str = "refs/remotes/origin/HEAD";

/// Whether a linked git worktree is at `path`. Git links it to its repository with a file, which
/// goes early when it removes a worktree, so what is left after that isn't one any more.
pub fn is_worktree(path: &Path) -> bool {
    path.join(".git").is_file()
}

/// Runs git for one repository. The caller holds off an upgrade meanwhile.
pub struct Git<'a> {
    /// The repository.
    pub repo: &'a Path,
    /// The user's home, where git finds its settings.
    pub home: Option<&'a OsStr>,
    /// Whether Steady is stopping, which cuts git short.
    pub is_stopping: &'a dyn Fn() -> bool,
}

/// What a Worktree is on.
#[derive(Debug, PartialEq, Eq)]
pub enum Head {
    /// This branch.
    Branch(String),
    /// This commit, without a branch, as in the middle of a rebase.
    Commit(String),
}

/// Where a new Worktree starts.
#[derive(Debug, PartialEq, Eq)]
pub struct Start {
    /// The commit.
    pub commit: String,
    /// Why it may be out of date, if fetching the base ref failed.
    pub stale: Option<String>,
}

impl Git<'_> {
    fn run(&self, dir: &Path, args: &[&str], timeout: Duration) -> Result<String, String> {
        let mut command = git_command(self.home);
        command.arg("-C").arg(dir).args(args);
        let label = format!("git {}", args[0]);
        let deadline = Some(Instant::now() + timeout);
        let stdout = run_cancellable(command, &label, deadline, true, None, self.is_stopping)?;
        Ok(String::from_utf8_lossy(&stdout).trim_end().to_owned())
    }

    fn query(&self, args: &[&str]) -> Option<String> {
        self.run(self.repo, args, QUERY_TIMEOUT).ok()
    }

    /// The commit that `rev` names, if there is one.
    fn commit(&self, rev: &str) -> Option<String> {
        let rev = format!("{rev}^{{commit}}");
        self.query(&["rev-parse", "--verify", "--quiet", "--end-of-options", &rev])
    }

    fn has_ref(&self, name: &str) -> bool {
        self.query(&["show-ref", "--verify", "--quiet", name])
            .is_some()
    }

    /// Whether there is a local branch with this name.
    pub fn has_branch(&self, branch: &str) -> bool {
        self.has_ref(&format!("refs/heads/{branch}"))
    }

    /// Whether anyone else can know of the branch, because it was pushed.
    pub fn is_pushed(&self, branch: &str) -> bool {
        self.has_ref(&format!("refs/remotes/origin/{branch}"))
            || self
                .query(&["config", "--get", &format!("branch.{branch}.merge")])
                .is_some()
    }

    fn has_origin(&self) -> bool {
        self.query(&["remote", "get-url", "origin"]).is_some()
    }

    /// Finds where a new Worktree from `base` starts. `fetch` has it start from what `origin` has
    /// of the base now, and where git can't fetch that, from what `origin` was last known to have.
    pub fn start(&self, base: Option<&str>, fetch: bool) -> Result<Start, String> {
        let has_origin = self.has_origin();
        let base = match base {
            // What `origin` calls its `HEAD` is one of its branches.
            Some(base) if has_origin && self.is_origin_head(base) => {
                self.origin_head(fetch).unwrap_or_else(|| base.to_owned())
            }
            Some(base) => base.to_owned(),
            None => self.default_base(has_origin, fetch),
        };
        let name = [
            "refs/remotes/origin/",
            "remotes/origin/",
            "origin/",
            "refs/heads/",
            "heads/",
        ]
        .into_iter()
        .find_map(|prefix| base.strip_prefix(prefix))
        .unwrap_or(&base);
        let known = format!("refs/remotes/origin/{name}");
        if fetch && has_origin && self.is_branch(&base, name) {
            let fetched = self.fetch(name);
            return match (self.commit(&known), fetched) {
                (Some(commit), fetched) => Ok(Start {
                    commit,
                    stale: fetched.err().map(|reason| {
                        format!(
                            "Stead couldn't fetch `{name}` from origin, so this Worktree starts \
                             from the last known `origin/{name}`: {reason}"
                        )
                    }),
                }),
                (None, fetched) => Err(format!(
                    "there is no `origin/{name}` to start from{}",
                    fetched.map_or_else(|reason| format!(": {reason}"), |()| String::new())
                )),
            };
        }
        let commit = self
            .commit(&base)
            .or_else(|| (name != HEAD).then(|| self.commit(&known)).flatten());
        let commit = commit.ok_or_else(|| format!("there is no commit at `{base}` to start from"));
        commit.map(|commit| Start {
            commit,
            stale: None,
        })
    }

    /// Whether `base` is a branch, which `origin` can have a newer version of, rather than a tag or
    /// a commit. One that nobody has heard of yet can be a new branch there. `HEAD` is the commit
    /// that the repository's own checkout is on, whatever `origin` calls by that name.
    fn is_branch(&self, base: &str, name: &str) -> bool {
        if name == HEAD {
            return false;
        }
        let is_known =
            self.has_branch(name) || self.has_ref(&format!("refs/remotes/origin/{name}"));
        let can_be = || {
            let name = format!("refs/heads/{name}");
            self.query(&["check-ref-format", &name]).is_some()
        };
        is_known || (self.commit(base).is_none() && can_be())
    }

    /// The default branch of `origin`, or else what the repository's own checkout is on.
    fn default_base(&self, has_origin: bool, fetch: bool) -> String {
        has_origin
            .then(|| self.origin_head(fetch))
            .flatten()
            .or_else(|| self.query(&["symbolic-ref", "--quiet", HEAD]))
            .unwrap_or_else(|| HEAD.to_owned())
    }

    /// Whether git takes `base` for the default branch of `origin`.
    fn is_origin_head(&self, base: &str) -> bool {
        match base {
            "origin/HEAD" | "remotes/origin/HEAD" | ORIGIN_HEAD => true,
            "origin" => !self.has_branch(base) && !self.has_ref("refs/tags/origin"),
            _ => false,
        }
    }

    /// The default branch of `origin`, as this clone has it on record, or else as `origin` says if
    /// it may be asked.
    fn origin_head(&self, may_ask: bool) -> Option<String> {
        self.query(&["symbolic-ref", "--quiet", ORIGIN_HEAD])
            .or_else(|| may_ask.then(|| self.remote_head()).flatten())
    }

    /// Asks `origin` what its default branch is, which not every clone has recorded.
    fn remote_head(&self) -> Option<String> {
        let args = ["ls-remote", "--symref", "origin", "HEAD"];
        let answer = self.run(self.repo, &args, QUERY_TIMEOUT).ok()?;
        let head = answer.lines().find_map(|line| line.strip_prefix("ref: "))?;
        head.split_whitespace().next().map(str::to_owned)
    }

    fn fetch(&self, branch: &str) -> Result<(), String> {
        let refspec = format!("+refs/heads/{branch}:refs/remotes/origin/{branch}");
        let deadline = Instant::now() + FETCH_TIMEOUT;
        let mut attempt = 1;
        loop {
            let mut command = git_command(self.home);
            command
                .env("LC_ALL", "C")
                .env("GIT_HTTP_LOW_SPEED_LIMIT", "1")
                .env("GIT_HTTP_LOW_SPEED_TIME", "30")
                .args(["-c", "protocol.ext.allow=never", "-C"])
                .arg(self.repo)
                .args([
                    "fetch",
                    "--no-write-fetch-head",
                    "--no-recurse-submodules",
                    "origin",
                ])
                .arg(&refspec);
            let fetched = run_cancellable(
                command,
                "git fetch",
                Some(deadline),
                false,
                None,
                self.is_stopping,
            );
            match fetched {
                // Another fetch, such as the one for git status, moves the same ref.
                Err(reason) if attempt < FETCH_ATTEMPTS && reason.contains("cannot lock ref") => {
                    thread::sleep(Duration::from_millis(100));
                    attempt += 1;
                }
                fetched => return fetched.map(drop),
            }
        }
    }

    /// Makes a Worktree at `path` on the new `branch`, which starts at `commit`.
    pub fn add_new(&self, path: &Path, branch: &str, commit: &str) -> Result<(), String> {
        let path = utf8(path)?;
        let args = ["worktree", "add", "-b", branch, "--", path, commit];
        self.run(self.repo, &args, CHECKOUT_TIMEOUT).map(drop)
    }

    /// Makes the missing Worktree at `path` again, on `head`. What an earlier try left there goes.
    pub fn add_again(&self, path: &Path, head: &Head) -> Result<(), String> {
        // Git still has the missing one on record, and would refuse to make another. Pruning would
        // forget every other missing Worktree too, and which branch it was on.
        self.clear(path)?;
        let path = utf8(path)?;
        let args = match head {
            Head::Branch(branch) => vec!["worktree", "add", "--", path, branch],
            Head::Commit(commit) => vec!["worktree", "add", "--detach", "--", path, commit],
        };
        self.run(self.repo, &args, CHECKOUT_TIMEOUT).map(drop)
    }

    /// Clears `path` of a Worktree that nobody works in, however much of it is there, and has git
    /// forget it.
    pub fn clear(&self, path: &Path) -> Result<(), String> {
        let removed = self.remove(path);
        if (self.is_stopping)() {
            return removed;
        }
        if path.symlink_metadata().is_ok() {
            // Git was stopped while it made or removed it, and the rest is no worktree to it.
            fs::remove_dir_all(path)
                .map_err(|error| format!("cannot remove `{}`: {error}", path.display()))?;
            let _ = self.remove(path);
        }
        Ok(())
    }

    fn remove(&self, path: &Path) -> Result<(), String> {
        // Twice, because git keeps one locked that it was stopped from making.
        let args = ["worktree", "remove", "-f", "-f", "--", utf8(path)?];
        self.run(self.repo, &args, CHECKOUT_TIMEOUT).map(drop)
    }

    /// Removes a Worktree that nobody has used, with its branch.
    pub fn discard(&self, path: &Path, branch: &str) -> Result<(), String> {
        self.clear(path)?;
        if self.has_branch(branch) {
            self.run(self.repo, &["branch", "-D", "--", branch], QUERY_TIMEOUT)?;
        }
        Ok(())
    }

    /// What the Worktree at `path` is on, which git remembers even when the directory is missing.
    pub fn head_at(&self, path: &Path) -> Option<Head> {
        let list = self.query(&["worktree", "list", "--porcelain"])?;
        let path = path.to_str()?;
        let entry = list.split("\n\n").find(|entry| {
            let first = entry.lines().next();
            first.and_then(|line| line.strip_prefix("worktree ")) == Some(path)
        })?;
        let field = |name: &str| entry.lines().find_map(|line| line.strip_prefix(name));
        if let Some(branch) = field("branch refs/heads/") {
            return Some(Head::Branch(branch.to_owned()));
        }
        // Git writes zeros at first for one that it is making.
        let commit = field("HEAD ").filter(|commit| commit.bytes().any(|byte| byte != b'0'));
        commit.map(|commit| Head::Commit(commit.to_owned()))
    }

    /// Renames a branch, in the Worktree that is on it too.
    pub fn rename_branch(&self, from: &str, to: &str) -> Result<(), String> {
        let args = ["branch", "-m", "--", from, to];
        self.run(self.repo, &args, QUERY_TIMEOUT).map(drop)
    }

    /// The top of the linked git worktree that `dir` is in. There is none for a directory in the
    /// repository's own checkout.
    pub fn linked_root(&self, dir: &Path) -> Option<PathBuf> {
        let args = [
            "rev-parse",
            "--show-toplevel",
            "--git-dir",
            "--git-common-dir",
        ];
        let answer = self.run(dir, &args, QUERY_TIMEOUT).ok()?;
        let mut lines = answer.lines();
        let (top, git_dir, common_dir) = (lines.next()?, lines.next()?, lines.next()?);
        let canonical = |path: &str| dir.join(path).canonicalize().ok();
        if canonical(git_dir)? == canonical(common_dir)? {
            return None;
        }
        canonical(top)
    }
}

fn utf8(path: &Path) -> Result<&str, String> {
    path.to_str()
        .ok_or_else(|| format!("the path `{}` isn't UTF-8", path.display()))
}
