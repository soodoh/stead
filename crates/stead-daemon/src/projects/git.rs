//! Git operations for Projects: resolving any directory inside a repository or one of its
//! worktrees to the main repository path, extracting and normalising remote URLs, parsing clone
//! sources, and cloning repositories. `run_cancellable` and
//! `output_cancellable` also run other programs.

use std::collections::HashMap;
use std::ffi::OsStr;
use std::fmt;
use std::fs;
use std::io::{self, Read, Write};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use crate::upgrade::Upgrader;

/// Ambient git variables that could redirect `git -C <dir>` away from `<dir>`.
const STRIPPED_GIT_ENV: &[&str] = &[
    "GIT_DIR",
    "GIT_WORK_TREE",
    "GIT_COMMON_DIR",
    "GIT_INDEX_FILE",
    "GIT_OBJECT_DIRECTORY",
    "GIT_ALTERNATE_OBJECT_DIRECTORIES",
    "GIT_PREFIX",
    "GIT_SUPER_PREFIX",
];

/// Maximum length of a git command failure message returned or logged.
const MAX_GIT_ERROR_LEN: usize = 512;

/// How often a cancellable git command checks whether it is done or to be cut short.
const POLL_INTERVAL: Duration = Duration::from_millis(20);

/// Maximum wall-clock duration allowed for a background `git fetch`.
const FETCH_TIMEOUT: Duration = Duration::from_secs(120);

/// Why a directory could not be resolved to a git repository.
#[derive(Debug)]
pub enum ResolveError {
    /// The directory is not inside a git repository, or is inside its `.git` directory.
    NotAGitRepository,
    /// Running `git` or canonicalising the path failed.
    Io(io::Error),
    /// The resolved repository path is not valid UTF-8.
    NonUtf8Path(PathBuf),
}

impl fmt::Display for ResolveError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NotAGitRepository => {
                f.write_str("the directory isn't a git repository; run `git init` there first")
            }
            Self::Io(error) => write!(f, "cannot inspect the git repository: {error}"),
            Self::NonUtf8Path(path) => {
                write!(f, "repository path `{}` isn't UTF-8", path.display())
            }
        }
    }
}

impl std::error::Error for ResolveError {}

/// Status of a git working tree as reported by `git status --porcelain=v2 --branch -z`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RepoStatus {
    /// Current branch name, or `None` when `HEAD` is detached.
    pub branch: Option<String>,
    /// Number of dirty working tree entries (staged, unstaged, conflicted, or untracked).
    pub dirty_count: u64,
    /// Commits on `HEAD` ahead of its upstream tracking branch, or `None` without an upstream.
    pub ahead: Option<u64>,
    /// Commits on the upstream tracking branch ahead of `HEAD`, or `None` without an upstream.
    pub behind: Option<u64>,
}

/// Inspects `dir`'s working tree status with `--no-optional-locks` so polling never contends on
/// `.git/index.lock`. When `upgrader` is provided, holds `upgrader.hold_off()` strictly around
/// `Command::spawn()` so in-place upgrades cannot leak descriptors into `git`.
pub fn status(dir: &Path, upgrader: Option<&Upgrader>) -> Result<RepoStatus, ResolveError> {
    let mut command = git_command(None);
    command
        .env("LC_ALL", "C")
        .args(["--no-optional-locks", "-C"])
        .arg(dir)
        .args([
            "status",
            "--porcelain=v2",
            "--branch",
            "-z",
            "--untracked-files=normal",
        ]);
    let output = output_guarded(&mut command, upgrader).map_err(ResolveError::Io)?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        if stderr.contains("not a git repository") || stderr.contains("must be run in a work tree")
        {
            return Err(ResolveError::NotAGitRepository);
        }
        let reason = stderr.lines().next().unwrap_or_default().to_owned();
        return Err(ResolveError::Io(io::Error::other(reason)));
    }
    Ok(parse_status(&output.stdout))
}

/// Parses raw output of `git status --porcelain=v2 --branch -z`.
pub fn parse_status(bytes: &[u8]) -> RepoStatus {
    let mut status = RepoStatus::default();
    let mut fields = bytes
        .split(|&byte| byte == 0)
        .filter(|field| !field.is_empty());
    while let Some(field) = fields.next() {
        if let Some(header) = field.strip_prefix(b"# ") {
            if let Some(head) = header.strip_prefix(b"branch.head ") {
                if head != b"(detached)" {
                    status.branch = Some(String::from_utf8_lossy(head).into_owned());
                }
            } else if let Some(ab) = header.strip_prefix(b"branch.ab ") {
                let ab = String::from_utf8_lossy(ab);
                let mut parts = ab.split_whitespace();
                if let (Some(ahead), Some(behind)) = (parts.next(), parts.next()) {
                    status.ahead = ahead.strip_prefix('+').and_then(|n| n.parse().ok());
                    status.behind = behind.strip_prefix('-').and_then(|n| n.parse().ok());
                }
            }
        } else if let Some(&tag) = field.first()
            && field.get(1) == Some(&b' ')
        {
            match tag {
                b'1' | b'u' | b'?' => status.dirty_count += 1,
                b'2' => {
                    status.dirty_count += 1;
                    // Renamed/copied records carry the original path as the next NUL field.
                    let _ = fields.next();
                }
                _ => {}
            }
        }
    }
    status
}

/// Runs `git fetch` in `dir`, using `home` as `HOME` when given so git reads that user's
/// configuration without prompting. Skips repositories with no configured remote. When the
/// current branch tracks an upstream remote, fetches that upstream; otherwise fetches `origin`,
/// `upstream`, or the first configured remote. Cuts the fetch short once `is_stopping` returns
/// `true` or `FETCH_TIMEOUT` elapses.
pub fn fetch(
    dir: &Path,
    home: Option<&OsStr>,
    upgrader: Option<&Upgrader>,
    is_stopping: &dyn Fn() -> bool,
) -> Result<(), String> {
    fetch_targets(&[dir], home, upgrader, is_stopping)
}

/// Fetches every distinct remote needed by the given working directories of a single repository
/// sequentially so concurrent fetches never contend on repository locks. Holds `upgrader.hold_off()`
/// strictly around each `Command::spawn()` call, skips repositories with no configured remotes,
/// and continues to remaining remotes if one fails.
pub fn fetch_targets(
    dirs: &[impl AsRef<Path>],
    home: Option<&OsStr>,
    upgrader: Option<&Upgrader>,
    is_stopping: &dyn Fn() -> bool,
) -> Result<(), String> {
    let Some(first_dir) = dirs.first().map(AsRef::as_ref) else {
        return Ok(());
    };
    let deadline = Instant::now() + FETCH_TIMEOUT;
    let remotes = select_fetch_remotes(first_dir, dirs, home, deadline, upgrader, is_stopping)?;
    if remotes.is_empty() {
        return Ok(());
    }
    let mut first_error = None;
    for remote in remotes {
        if is_stopping() {
            return Err("Steady is stopping".to_owned());
        }
        if Instant::now() >= deadline {
            return Err("`git fetch` timed out".to_owned());
        }
        let mut command = git_command(home);
        command
            .env("GIT_HTTP_LOW_SPEED_LIMIT", "1")
            .env("GIT_HTTP_LOW_SPEED_TIME", "30")
            .args(["-c", "protocol.ext.allow=never", "-C"])
            .arg(first_dir)
            .args(["fetch", "--"])
            .arg(&remote);
        if let Err(error) = run_cancellable(
            command,
            "git fetch",
            Some(deadline),
            false,
            upgrader,
            is_stopping,
        ) {
            if is_stopping() {
                return Err(error);
            }
            if first_error.is_none() {
                first_error = Some(error);
            }
        }
    }
    first_error.map_or(Ok(()), Err)
}

/// Resolves the deduplicated list of remote names to fetch for `dirs` (all belonging to the same
/// repository). Returns an empty list when no remotes are configured.
fn select_fetch_remotes(
    first_dir: &Path,
    dirs: &[impl AsRef<Path>],
    home: Option<&OsStr>,
    deadline: Instant,
    upgrader: Option<&Upgrader>,
    is_stopping: &dyn Fn() -> bool,
) -> Result<Vec<String>, String> {
    let mut list_cmd = git_command(home);
    list_cmd.arg("-C").arg(first_dir).arg("remote");
    let stdout = run_cancellable(
        list_cmd,
        "git remote",
        Some(deadline),
        true,
        upgrader,
        is_stopping,
    )?;
    let configured: Vec<String> = String::from_utf8_lossy(&stdout)
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .map(str::to_owned)
        .collect();
    if configured.is_empty() {
        return Ok(Vec::new());
    }
    let fallback = configured
        .iter()
        .find(|name| name.as_str() == "origin")
        .or_else(|| configured.iter().find(|name| name.as_str() == "upstream"))
        .or_else(|| configured.first())
        .cloned();
    let mut selected = Vec::new();
    for dir in dirs {
        let dir = dir.as_ref();
        if is_stopping() {
            return Err("Steady is stopping".to_owned());
        }
        if Instant::now() >= deadline {
            return Err("`git fetch` timed out".to_owned());
        }
        let remote =
            branch_remote(dir, home, deadline, upgrader, is_stopping).or_else(|| fallback.clone());
        if let Some(remote) = remote
            && remote != "."
            && !selected.contains(&remote)
        {
            selected.push(remote);
        }
    }
    Ok(selected)
}

/// Reads `branch.<current>.remote` for `dir`, returning `None` when `HEAD` is detached or no
/// tracking remote is configured.
fn branch_remote(
    dir: &Path,
    home: Option<&OsStr>,
    deadline: Instant,
    upgrader: Option<&Upgrader>,
    is_stopping: &dyn Fn() -> bool,
) -> Option<String> {
    let mut head_cmd = git_command(home);
    head_cmd
        .arg("-C")
        .arg(dir)
        .args(["symbolic-ref", "--quiet", "--short", "HEAD"]);
    let head = run_cancellable(
        head_cmd,
        "git symbolic-ref",
        Some(deadline),
        true,
        upgrader,
        is_stopping,
    )
    .ok()?;
    let branch = String::from_utf8_lossy(&head).trim().to_owned();
    if branch.is_empty() {
        return None;
    }
    let mut remote_cmd = git_command(home);
    remote_cmd
        .arg("-C")
        .arg(dir)
        .args(["config", "--get", &format!("branch.{branch}.remote")]);
    let remote = run_cancellable(
        remote_cmd,
        "git config",
        Some(deadline),
        true,
        upgrader,
        is_stopping,
    )
    .ok()?;
    let remote = String::from_utf8_lossy(&remote).trim().to_owned();
    (!remote.is_empty()).then_some(remote)
}

/// A validated clone source and the directory name it defaults to under `project.clone_dir`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CloneSpec {
    /// The URL passed to `git clone`.
    pub url: String,
    /// The repository's directory name (without `.git`), guaranteed to be a safe single path
    /// component.
    pub repo_name: String,
}

/// Resolves any directory inside a git repository or one of its worktrees to the canonical path
/// of the repository's main working tree, via `git rev-parse --git-common-dir`. A bare
/// repository has no main working tree, so it and its worktrees resolve to its own directory.
pub fn resolve_repo(dir: &Path) -> Result<String, ResolveError> {
    resolve_repo_with_upgrader(dir, None)
}

/// Like [`resolve_repo`], holding `upgrader.hold_off()` strictly around each `Command::spawn()`
/// call so in-place upgrades cannot leak descriptors into `git`.
pub fn resolve_repo_with_upgrader(
    dir: &Path,
    upgrader: Option<&Upgrader>,
) -> Result<String, ResolveError> {
    let mut command = git_command(None);
    command
        // The message below is git's, which it translates.
        .env("LC_ALL", "C")
        .arg("-C")
        .arg(dir)
        .args([
            "rev-parse",
            "--git-dir",
            "--git-common-dir",
            "--is-bare-repository",
            "--is-inside-work-tree",
        ]);
    let output = output_guarded(&mut command, upgrader).map_err(ResolveError::Io)?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        if stderr.contains("not a git repository") {
            return Err(ResolveError::NotAGitRepository);
        }
        // Such as a repository of another user, which `git init` wouldn't help with.
        let reason = stderr.lines().next().unwrap_or_default().to_owned();
        return Err(ResolveError::Io(io::Error::other(reason)));
    }
    let stdout = String::from_utf8_lossy(&output.stdout);
    let mut lines = stdout.lines();
    let (Some(git_dir), Some(common_dir), Some(is_bare), Some(is_inside_work_tree)) =
        (lines.next(), lines.next(), lines.next(), lines.next())
    else {
        return Err(ResolveError::NotAGitRepository);
    };
    let is_bare = is_bare == "true";
    if !is_bare && is_inside_work_tree != "true" {
        return Err(ResolveError::NotAGitRepository);
    }
    // Both are relative to `dir`, unless they are absolute.
    let canonical = |path: &str| fs::canonicalize(dir.join(path)).map_err(ResolveError::Io);
    let git_dir = canonical(git_dir)?;
    let common_dir = canonical(common_dir)?;

    let repo = if common_dir.file_name() == Some(OsStr::new(".git")) {
        common_dir
            .parent()
            .ok_or(ResolveError::NotAGitRepository)?
            .to_path_buf()
    } else if let Some(top) = top_level(&common_dir, upgrader)? {
        // A submodule's git directory says where its main working tree is.
        top
    } else if is_bare || git_dir != common_dir {
        common_dir
    } else {
        // `git init --separate-git-dir`.
        top_level(dir, upgrader)?.ok_or(ResolveError::NotAGitRepository)?
    };
    repo.into_os_string()
        .into_string()
        .map_err(|raw| ResolveError::NonUtf8Path(PathBuf::from(raw)))
}

/// The top of the working tree that `dir` is in or, for a git directory, that it names.
fn top_level(dir: &Path, upgrader: Option<&Upgrader>) -> Result<Option<PathBuf>, ResolveError> {
    let mut command = git_command(None);
    command
        .arg("-C")
        .arg(dir)
        .args(["rev-parse", "--show-toplevel"]);
    let output = output_guarded(&mut command, upgrader).map_err(ResolveError::Io)?;
    let top = String::from_utf8_lossy(&output.stdout);
    let top = top.trim();
    if !output.status.success() || top.is_empty() {
        return Ok(None);
    }
    fs::canonicalize(top).map(Some).map_err(ResolveError::Io)
}

/// Reads the repository's normalised remote URL, preferring `upstream` and falling back to
/// `origin`. Returns `None` when neither remote is configured.
pub fn remote_url(repo: &Path) -> Option<String> {
    remote_url_with_upgrader(repo, None)
}

/// Like [`remote_url`], holding `upgrader.hold_off()` strictly around each `Command::spawn()`
/// call so in-place upgrades cannot leak descriptors into `git`.
pub fn remote_url_with_upgrader(repo: &Path, upgrader: Option<&Upgrader>) -> Option<String> {
    for remote in ["upstream", "origin"] {
        if let Some(raw) = read_remote_config(repo, remote, upgrader)
            && let Some(normalised) = normalize_remote_url(&raw)
        {
            return Some(normalised);
        }
    }
    None
}

/// The repositories, as [normalised URLs](normalize_remote_url), that a pull request for a branch
/// can involve.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct BranchRemotes {
    /// Where the pull request is: `upstream`, `origin` or, without those, the one that the branch
    /// tracks.
    pub base: Option<String>,
    /// Where the branch can have been pushed to: the remotes that git is told to push or pull it
    /// at, and `origin`.
    pub heads: Vec<String>,
}

/// Reads the remotes of `branch` from the git config of `dir`.
pub fn branch_remotes(
    dir: &Path,
    branch: &str,
    upgrader: Option<&Upgrader>,
) -> io::Result<BranchRemotes> {
    let mut command = git_command(None);
    command.arg("-C").arg(dir).args([
        "config",
        "-z",
        "--get-regexp",
        r"^(remote\..*\.url|remote\.pushdefault|branch\..*\.(push)?remote)$",
    ]);
    let output = output_guarded(&mut command, upgrader)?;
    // Git ends with 1 when nothing matches.
    if !output.status.success() && output.status.code() != Some(1) {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(io::Error::other(redact_credentials(stderr.trim())));
    }
    let stdout = String::from_utf8_lossy(&output.stdout);
    // A later value replaces an earlier one, as `git config --get` has it.
    let config: HashMap<&str, &str> = stdout
        .split('\0')
        .filter_map(|entry| entry.split_once('\n'))
        .collect();
    // A branch can name a URL instead of a remote, as `gh pr checkout` has it do for a fork.
    let url = |remote: &str| {
        let named = config.get(&*format!("remote.{remote}.url"));
        normalize_remote_url(named.copied().unwrap_or(remote))
    };
    let tracked = config.get(&*format!("branch.{branch}.remote")).copied();
    let pushed_to = [
        config.get(&*format!("branch.{branch}.pushremote")).copied(),
        config.get("remote.pushdefault").copied(),
        tracked,
        Some("origin"),
    ];
    let mut heads = Vec::new();
    for head in pushed_to.into_iter().flatten().filter_map(url) {
        if !heads.contains(&head) {
            heads.push(head);
        }
    }
    let base = url("upstream")
        .or_else(|| url("origin"))
        .or_else(|| tracked.and_then(url));
    Ok(BranchRemotes { base, heads })
}

/// Reads `remote.<name>.url` directly from git config so machine-local `url.*.insteadOf` rules
/// don't skew cross-Environment remote matching.
fn read_remote_config(repo: &Path, remote: &str, upgrader: Option<&Upgrader>) -> Option<String> {
    let key = format!("remote.{remote}.url");
    let mut command = git_command(None);
    command.arg("-C").arg(repo).args(["config", "--get", &key]);
    let output = output_guarded(&mut command, upgrader).ok()?;
    if !output.status.success() {
        return None;
    }
    let url = String::from_utf8_lossy(&output.stdout).trim().to_owned();
    (!url.is_empty()).then_some(url)
}

/// Normalises a git remote URL into a canonical form for grouping Projects across Environments.
///
/// Network remotes (`https://`, `http://`, `ssh://`, `git://`, `git+ssh://`, `git+https://`,
/// and SCP-style `git@host:path`) become `<host>[:<non-default-port>]/<path>` in lowercase,
/// without credentials, trailing slashes, or `.git`. Local `file://` URLs and filesystem paths
/// become `file://<path>` preserving filesystem case.
pub fn normalize_remote_url(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }

    if trimmed.starts_with('/') {
        return normalize_file_url(trimmed);
    }

    if let Some((scheme, rest)) = split_scheme(trimmed) {
        let scheme = scheme.to_ascii_lowercase();
        if scheme == "file" {
            return normalize_file_url(rest);
        }
        let rest = strip_query_and_fragment(rest);
        let (authority, path) = rest.split_once('/')?;
        let host_port = strip_userinfo(authority);
        let (host, port) = split_host_port(host_port)?;
        let host = host.to_ascii_lowercase();
        if host.is_empty() {
            return None;
        }
        let port = port.filter(|port| Some(*port) != default_port(&scheme));
        let path = normalize_network_path(path)?;
        return Some(match port {
            Some(port) => format!("{host}:{port}/{path}"),
            None => format!("{host}/{path}"),
        });
    }

    // SCP-style `[user@]host:path` (or `[user@][ipv6]:path`).
    if !trimmed.starts_with(['.', '~']) {
        let (host_part, path) = split_scp(trimmed)?;
        let host = strip_userinfo(host_part).to_ascii_lowercase();
        if host.is_empty() || host.contains('/') {
            return None;
        }
        let path = normalize_network_path(path)?;
        return Some(format!("{host}/{path}"));
    }

    None
}

/// Parses a `project_clone` source: either a GitHub `owner/repo` shorthand or a git remote URL
/// (`https://`, `http://`, `ssh://`, `git://`, `git+ssh://`, `git+https://`, `file://`, or
/// SCP-style `[user@]host:path`). Rejects unsafe inputs such as leading `-` options or
/// traversal names.
pub fn parse_clone_source(raw: &str) -> Option<CloneSpec> {
    if raw.is_empty()
        || raw.starts_with('-')
        || raw.chars().any(|ch| ch.is_whitespace() || ch.is_control())
    {
        return None;
    }

    if let Some((scheme, rest)) = split_scheme(raw) {
        let scheme = scheme.to_ascii_lowercase();
        let supported = matches!(
            scheme.as_str(),
            "https" | "http" | "ssh" | "git" | "git+ssh" | "git+https" | "git+http" | "file"
        );
        if !supported {
            return None;
        }
        let path = if scheme == "file" {
            strip_query_and_fragment(rest)
        } else {
            let (authority, path) = strip_query_and_fragment(rest).split_once('/')?;
            let host = strip_userinfo(authority);
            if host.is_empty() || host.starts_with('-') {
                return None;
            }
            path
        };
        let repo_name = extract_repo_name(path)?;
        return Some(CloneSpec {
            url: raw.to_owned(),
            repo_name,
        });
    }

    if raw.starts_with(['/', '.', '~']) {
        return None;
    }

    // SCP-style `[user@]host:path`.
    if let Some((host_part, path)) = split_scp(raw) {
        let host = strip_userinfo(host_part);
        if host.is_empty() || host.contains('/') || host.starts_with('-') {
            return None;
        }
        let repo_name = extract_repo_name(path)?;
        return Some(CloneSpec {
            url: raw.to_owned(),
            repo_name,
        });
    }

    // GitHub `owner/repo` shorthand.
    let (owner, repo) = raw.split_once('/')?;
    if repo.contains('/') {
        return None;
    }
    if !is_safe_shorthand_segment(owner) {
        return None;
    }
    let repo_name = strip_git_suffix(repo);
    if !is_safe_shorthand_segment(repo_name) {
        return None;
    }
    Some(CloneSpec {
        url: format!("https://github.com/{owner}/{repo_name}.git"),
        repo_name: repo_name.to_owned(),
    })
}

/// Clones `url` into `destination`, using `home` as `HOME` when given so git reads that user's
/// configuration without prompting on any terminal.
///
/// The clone goes to a hidden directory beside `destination` first, named after `attempt_of` and
/// `attempt`, so that `destination` only ever holds a whole clone. What earlier attempts of the
/// same `attempt_of` left when Steady crashed is removed. The clone is cut short once
/// `is_stopping`.
pub fn clone(
    url: &str,
    destination: &Path,
    home: Option<&OsStr>,
    attempt_of: &str,
    attempt: &str,
    is_stopping: &dyn Fn() -> bool,
) -> Result<(), String> {
    let (Some(parent), Some(name)) = (destination.parent(), destination.file_name()) else {
        return Err("the destination isn't the path of a directory".to_owned());
    };
    let prefix = format!(".{}.{attempt_of}-", name.to_string_lossy());
    for entry in fs::read_dir(parent).into_iter().flatten().flatten() {
        if entry.file_name().to_string_lossy().starts_with(&prefix) {
            let _ = fs::remove_dir_all(entry.path());
        }
    }
    let unfinished = parent.join(format!("{prefix}{attempt}"));
    let cloned = run_clone(url, &unfinished, home, is_stopping)
        .map_err(|reason| {
            reason.replace(
                &*unfinished.to_string_lossy(),
                &destination.to_string_lossy(),
            )
        })
        .and_then(|()| {
            // It fails when something has been put there meanwhile.
            fs::rename(&unfinished, destination).map_err(|error| {
                format!(
                    "cannot move the clone to `{}`: {error}",
                    destination.display()
                )
            })
        });
    if cloned.is_err() {
        // Git removes what it made itself, unless it was killed.
        let _ = fs::remove_dir_all(&unfinished);
    }
    cloned
}

fn run_clone(
    url: &str,
    destination: &Path,
    home: Option<&OsStr>,
    is_stopping: &dyn Fn() -> bool,
) -> Result<(), String> {
    let mut command = git_command(home);
    command
        // Gives up on an HTTP server that sends nothing for 5 minutes.
        .env("GIT_HTTP_LOW_SPEED_LIMIT", "1")
        .env("GIT_HTTP_LOW_SPEED_TIME", "300")
        .args(["-c", "protocol.ext.allow=never", "clone", "--"])
        .arg(url)
        .arg(destination);
    run_cancellable(command, "git clone", None, false, None, is_stopping).map(drop)
}

fn spawn_guarded(command: &mut Command, upgrader: Option<&Upgrader>) -> io::Result<Child> {
    let _guard = upgrader.map(Upgrader::hold_off);
    command.spawn()
}

pub(crate) fn output_guarded(
    command: &mut Command,
    upgrader: Option<&Upgrader>,
) -> io::Result<Output> {
    command.stdout(Stdio::piped()).stderr(Stdio::piped());
    let child = spawn_guarded(command, upgrader)?;
    child.wait_with_output()
}

/// Runs `command` as [`output_cancellable`] does, and returns its stdout if `capture_stdout`. A
/// command that fails is an error, with what it wrote to stderr.
pub(crate) fn run_cancellable(
    command: Command,
    label: &str,
    deadline: Option<Instant>,
    capture_stdout: bool,
    upgrader: Option<&Upgrader>,
    is_stopping: &dyn Fn() -> bool,
) -> Result<Vec<u8>, String> {
    let output = output_cancellable(
        command,
        label,
        deadline,
        capture_stdout,
        upgrader,
        is_stopping,
    )?;
    if output.status.success() {
        return Ok(output.stdout);
    }
    let stderr = String::from_utf8_lossy(&output.stderr);
    let reason = redact_credentials(stderr.trim());
    if reason.is_empty() {
        return Err(format!("`{label}` failed with {}", output.status));
    }
    let mut message = reason.replace('\n', "; ");
    if message.len() > MAX_GIT_ERROR_LEN {
        message.truncate(message.floor_char_boundary(MAX_GIT_ERROR_LEN));
        message.push('…');
    }
    Err(format!("`{label}` failed: {message}"))
}

/// Why [`output_cancellable_with_stdin`] did not finish running the command.
#[derive(Debug)]
pub(crate) enum CancellableError {
    /// Steady is shutting down.
    Stopping,
    /// `deadline` elapsed before the command completed.
    TimedOut,
    /// Spawning or waiting on the command failed.
    Io(io::Error),
}

/// Options controlling how [`output_cancellable_with_stdin`] runs and captures a child process.
pub(crate) struct ProcessOptions<'a> {
    /// Optional bytes written to the child's stdin before closing it.
    pub stdin: Option<Vec<u8>>,
    /// Wall-clock deadline after which the child's process group is killed.
    pub deadline: Option<Instant>,
    /// Whether to collect stdout bytes (otherwise stdout is routed to `/dev/null`).
    pub capture_stdout: bool,
    /// Whether to collect stderr bytes (otherwise stderr is drained to a sink).
    pub capture_stderr: bool,
    /// Optional byte cap for captured stdout; excess bytes are drained to a sink.
    pub max_stdout_bytes: Option<usize>,
    /// Upgrader held off while spawning the child.
    pub upgrader: Option<&'a Upgrader>,
}

/// Runs `command` in a process group of its own, optionally writing `options.stdin` to its stdin
/// before closing it. Kills the whole process group if `options.deadline` elapses or `is_stopping`
/// becomes `true`. Holds `options.upgrader` off while spawning.
///
/// When `options.capture_stderr` is `false`, stderr is still drained to a sink so the child cannot
/// block on a full pipe, while ensuring stderr bytes (which can contain secrets) are neither
/// stored nor returned. When `options.max_stdout_bytes` is set, stdout capture is capped at that
/// many bytes and any excess is drained to a sink.
pub(crate) fn output_cancellable_with_stdin(
    mut command: Command,
    options: ProcessOptions<'_>,
    is_stopping: &dyn Fn() -> bool,
) -> Result<Output, CancellableError> {
    let ProcessOptions {
        stdin: stdin_bytes,
        deadline,
        capture_stdout,
        capture_stderr,
        max_stdout_bytes,
        upgrader,
    } = options;
    if stdin_bytes.is_some() {
        command.stdin(Stdio::piped());
    }
    command
        .stdout(if capture_stdout {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .stderr(Stdio::piped());
    // SAFETY: the closure runs in the forked child before exec and calls only `setsid`, which is
    // async-signal-safe.
    unsafe {
        // The process group is for `kill_group`. Without a terminal, ssh fails where it would ask.
        command.pre_exec(|| match libc::setsid() {
            -1 => Err(io::Error::last_os_error()),
            _ => Ok(()),
        });
    }
    if is_stopping() {
        return Err(CancellableError::Stopping);
    }
    let mut child = spawn_guarded(&mut command, upgrader).map_err(CancellableError::Io)?;
    let group = libc::pid_t::try_from(child.id()).expect("a process id fits");
    if let Some(bytes) = stdin_bytes
        && let Some(mut stdin) = child.stdin.take()
    {
        thread::spawn(move || {
            let _ = stdin.write_all(&bytes);
        });
    }
    let stdout_reader = child.stdout.take().map(|mut pipe| {
        thread::spawn(move || {
            let mut stdout = Vec::new();
            match max_stdout_bytes {
                Some(cap) => {
                    let _ = (&mut pipe).take(cap as u64).read_to_end(&mut stdout);
                    let _ = io::copy(&mut pipe, &mut io::sink());
                }
                None => {
                    let _ = pipe.read_to_end(&mut stdout);
                }
            }
            stdout
        })
    });
    let mut pipe = child.stderr.take().expect("it is piped");
    let reading = thread::spawn(move || {
        let mut stderr = Vec::new();
        if capture_stderr {
            let _ = pipe.read_to_end(&mut stderr);
        } else {
            let _ = io::copy(&mut pipe, &mut io::sink());
        }
        stderr
    });
    let status = loop {
        if let Some(status) = child.try_wait().map_err(CancellableError::Io)? {
            break status;
        }
        if is_stopping() {
            kill_group(&child);
            let _ = child.wait();
            return Err(CancellableError::Stopping);
        }
        if deadline.is_some_and(|deadline| Instant::now() >= deadline) {
            kill_group(&child);
            let _ = child.wait();
            return Err(CancellableError::TimedOut);
        }
        thread::sleep(POLL_INTERVAL);
    };
    // Something that the command left running may keep its pipes open.
    while !reading.is_finished()
        || stdout_reader
            .as_ref()
            .is_some_and(|reader| !reader.is_finished())
    {
        if is_stopping() {
            kill_group_id(group);
            return Err(CancellableError::Stopping);
        }
        if deadline.is_some_and(|deadline| Instant::now() >= deadline) {
            kill_group_id(group);
            return Err(CancellableError::TimedOut);
        }
        thread::sleep(Duration::from_millis(1));
    }
    let stdout = stdout_reader
        .and_then(|handle| handle.join().ok())
        .unwrap_or_default();
    let stderr = reading.join().unwrap_or_default();
    Ok(Output {
        status,
        stdout,
        stderr,
    })
}

/// Runs `command` in a process group of its own, which is killed once `deadline` has passed or
/// `is_stopping`, and returns how it ended and what it wrote, with its stdout only if
/// `capture_stdout`. `upgrader` is held off while the process starts. An error message names it as
/// `label`.
pub(crate) fn output_cancellable(
    command: Command,
    label: &str,
    deadline: Option<Instant>,
    capture_stdout: bool,
    upgrader: Option<&Upgrader>,
    is_stopping: &dyn Fn() -> bool,
) -> Result<Output, String> {
    output_cancellable_with_stdin(
        command,
        ProcessOptions {
            stdin: None,
            deadline,
            capture_stdout,
            capture_stderr: true,
            max_stdout_bytes: None,
            upgrader,
        },
        is_stopping,
    )
    .map_err(|error| match error {
        CancellableError::Stopping => "Steady is stopping".to_owned(),
        CancellableError::TimedOut => format!("`{label}` timed out"),
        CancellableError::Io(err) => format!("cannot run `{label}`: {err}"),
    })
}

/// Kills `leader`, which leads its process group and hasn't been waited for, with all its group,
/// such as the `ssh` that git runs.
fn kill_group(leader: &Child) {
    let group = libc::pid_t::try_from(leader.id()).expect("a process id fits");
    kill_group_id(group);
}

fn kill_group_id(group: libc::pid_t) {
    // SAFETY: `kill` takes no pointers; callers only signal a process group whose leader was
    // spawned in its own session (`setsid`) and whose group still holds an open pipe or hasn't
    // been waited for.
    unsafe {
        libc::kill(-group, libc::SIGKILL);
    }
}

/// A `git` that never asks for anything, with `home` as `HOME` when given.
pub(crate) fn git_command(home: Option<&OsStr>) -> Command {
    let mut command = Command::new("git");
    command.stdin(Stdio::null()).env("GIT_TERMINAL_PROMPT", "0");
    for var in STRIPPED_GIT_ENV {
        command.env_remove(var);
    }
    if let Some(home) = home {
        command.env("HOME", home);
    }
    command
}

fn normalize_file_url(rest: &str) -> Option<String> {
    let path = rest.strip_prefix("localhost").unwrap_or(rest);
    if !path.starts_with('/') {
        return None;
    }
    let trimmed = path.trim_end_matches('/');
    let trimmed = strip_git_suffix(trimmed).trim_end_matches('/');
    if trimmed.is_empty() {
        return None;
    }
    Some(format!("file://{trimmed}"))
}

fn normalize_network_path(path: &str) -> Option<String> {
    let trimmed = path.trim_matches('/');
    let trimmed = strip_git_suffix(trimmed).trim_end_matches('/');
    if trimmed.is_empty() {
        return None;
    }
    Some(trimmed.to_ascii_lowercase())
}

fn strip_git_suffix(text: &str) -> &str {
    let split = text
        .len()
        .checked_sub(".git".len())
        .and_then(|at| text.split_at_checked(at));
    match split {
        Some((name, suffix)) if suffix.eq_ignore_ascii_case(".git") => name,
        _ => text,
    }
}

fn strip_query_and_fragment(text: &str) -> &str {
    text.split(['?', '#']).next().unwrap_or(text)
}

fn strip_userinfo(authority: &str) -> &str {
    authority
        .rsplit_once('@')
        .map_or(authority, |(_, host)| host)
}

fn split_scheme(text: &str) -> Option<(&str, &str)> {
    let (scheme, rest) = text.split_once("://")?;
    let valid = !scheme.is_empty()
        && scheme
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'+' | b'-' | b'.'));
    valid.then_some((scheme, rest))
}

fn split_host_port(host_port: &str) -> Option<(&str, Option<&str>)> {
    if host_port.is_empty() {
        return None;
    }
    if host_port.starts_with('[') {
        let end = host_port.find(']')?;
        let host = &host_port[..=end];
        let after = &host_port[end + 1..];
        if after.is_empty() {
            return Some((host, None));
        }
        let port = after.strip_prefix(':')?;
        if port.is_empty() || !port.bytes().all(|byte| byte.is_ascii_digit()) {
            return None;
        }
        return Some((host, Some(port)));
    }
    match host_port.rsplit_once(':') {
        Some((host, port))
            if !host.is_empty()
                && !port.is_empty()
                && port.bytes().all(|byte| byte.is_ascii_digit()) =>
        {
            Some((host, Some(port)))
        }
        Some(_) => None,
        None => Some((host_port, None)),
    }
}

fn split_scp(text: &str) -> Option<(&str, &str)> {
    if let Some(after_at) = text.find("@[") {
        let bracket_end = text[after_at + 1..].find(']')? + after_at + 1;
        let path = text[bracket_end + 1..].strip_prefix(':')?;
        if path.is_empty() || path.starts_with(':') {
            return None;
        }
        return Some((&text[..=bracket_end], path));
    }
    if text.starts_with('[') {
        let bracket_end = text.find(']')?;
        let path = text[bracket_end + 1..].strip_prefix(':')?;
        if path.is_empty() || path.starts_with(':') {
            return None;
        }
        return Some((&text[..=bracket_end], path));
    }
    let (host, path) = text.split_once(':')?;
    // Reject git remote-helper `<helper>::<address>` syntax (e.g. `ext::...`, `fd::...`).
    if host.is_empty() || path.is_empty() || path.starts_with(':') {
        return None;
    }
    Some((host, path))
}

fn default_port(scheme: &str) -> Option<&'static str> {
    match scheme {
        "https" | "git+https" => Some("443"),
        "http" | "git+http" => Some("80"),
        "ssh" | "git+ssh" => Some("22"),
        "git" => Some("9418"),
        _ => None,
    }
}

fn extract_repo_name(path: &str) -> Option<String> {
    let trimmed = path.trim_end_matches('/');
    let segment = trimmed.rsplit('/').next()?;
    let name = strip_git_suffix(segment);
    is_safe_repo_name(name).then(|| name.to_owned())
}

fn is_safe_repo_name(name: &str) -> bool {
    !name.is_empty()
        && name != "."
        && name != ".."
        && !name.starts_with('-')
        && !name
            .chars()
            .any(|ch| ch == '/' || ch == '\\' || ch == '\0' || ch.is_control())
}

fn is_safe_shorthand_segment(segment: &str) -> bool {
    !segment.is_empty()
        && segment != "."
        && segment != ".."
        && !segment.starts_with('-')
        && segment
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b'-'))
}

/// Replaces `://userinfo@` in `text` so credentials embedded in a clone URL never leak in error
/// messages.
fn redact_credentials(text: &str) -> String {
    let mut result = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(scheme_end) = rest.find("://") {
        let after_scheme = scheme_end + 3;
        result.push_str(&rest[..after_scheme]);
        rest = &rest[after_scheme..];
        let token_end = rest
            .find(|ch: char| ch.is_whitespace() || matches!(ch, '\'' | '"'))
            .unwrap_or(rest.len());
        let authority_end = rest[..token_end].find('/').unwrap_or(token_end);
        if let Some(at) = rest[..authority_end].rfind('@') {
            result.push_str("***@");
            rest = &rest[at + 1..];
        }
    }
    result.push_str(rest);
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_command_whose_child_keeps_the_pipes_open_still_ends_at_its_deadline() {
        let mut command = Command::new("sh");
        command.args(["-c", "sleep 5 & echo done"]);
        let started = Instant::now();
        let deadline = started + Duration::from_millis(200);
        let ran = run_cancellable(command, "sh", Some(deadline), true, None, &|| false);
        assert_eq!(ran, Err("`sh` timed out".to_owned()));
        assert!(started.elapsed() < Duration::from_secs(4));
    }
}
