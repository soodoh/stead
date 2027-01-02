//! `directory_suggest`: the git repositories that zoxide knows on this Environment and that
//! aren't Projects yet.
//!
//! Suggestions are best effort: with no `zoxide` on PATH, or one that fails, there are none.
//!
//! Requests run off the session thread (via [`BegunRequests`](crate::session::BegunRequests)).

use std::collections::HashSet;
use std::fs;
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use stead_protocol::request::{
    DEFAULT_DIRECTORY_SUGGEST_LIMIT, MAX_DIRECTORY_SUGGEST_LIMIT, Outcome, ResponseBody,
};

use crate::database::{Database, projects as db_projects};
use crate::profile::{Variables, find_on_path};
use crate::projects::git::run_cancellable;
use crate::projects::roots::{DotGit, dot_git};
use crate::upgrade::Upgrader;

/// How long `zoxide` has to list its directories.
const ZOXIDE_TIMEOUT: Duration = Duration::from_secs(10);

/// Answers a `directory_suggest` request with the repositories that `zoxide`, found in
/// `variables`, lists. Cuts `zoxide` short once `is_stopping`.
pub fn answer(
    database: &Database,
    variables: &Variables,
    query: Option<&str>,
    limit: Option<u32>,
    upgrader: &Upgrader,
    is_stopping: &dyn Fn() -> bool,
) -> rusqlite::Result<Outcome> {
    let listed = list(variables, upgrader, is_stopping);
    let projects = database.read(db_projects::paths)?;
    let limit = limit
        .unwrap_or(DEFAULT_DIRECTORY_SUGGEST_LIMIT)
        .min(MAX_DIRECTORY_SUGGEST_LIMIT) as usize;
    let mut seen = HashSet::new();
    let directories = ranked(&listed, query.unwrap_or_default())
        .into_iter()
        .filter_map(repository)
        .filter(|path| !projects.contains(path) && seen.insert(path.clone()))
        .take(limit)
        .collect();
    Ok(Outcome::Result(ResponseBody::DirectorySuggestions {
        directories,
    }))
}

/// What `zoxide query -l` prints: a directory on each line, the most used first.
fn list(variables: &Variables, upgrader: &Upgrader, is_stopping: &dyn Fn() -> bool) -> String {
    let Some(zoxide) = variables("PATH").and_then(|path| find_on_path("zoxide", &path)) else {
        return String::new();
    };
    let mut command = Command::new(zoxide);
    command.args(["query", "-l"]).stdin(Stdio::null());
    if let Some(home) = variables("HOME") {
        command.env("HOME", home);
    }
    let printed = run_cancellable(
        command,
        "zoxide query -l",
        Some(Instant::now() + ZOXIDE_TIMEOUT),
        true,
        Some(upgrader),
        is_stopping,
    );
    match printed {
        Ok(printed) => String::from_utf8_lossy(&printed).into_owned(),
        Err(error) => {
            tracing::warn!(%error, "zoxide listed no directories");
            String::new()
        }
    }
}

/// The lines of `listed` that match `query`, best first and otherwise in the order they had.
fn ranked<'a>(listed: &'a str, query: &str) -> Vec<&'a str> {
    let query = query.trim().to_lowercase();
    let mut matches: Vec<_> = listed
        .lines()
        .filter_map(|line| Some((rank(line, &query)?, line)))
        .collect();
    matches.sort_by_key(|(rank, _)| *rank);
    matches.into_iter().map(|(_, line)| line).collect()
}

/// How well `path` answers the lowercase `query`, where less is better: its name has the query in
/// one piece, or else the path has, or else its name has the query's letters in order.
fn rank(path: &str, query: &str) -> Option<u8> {
    let path = path.to_lowercase();
    let name = Path::new(&path)
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or_default();
    if name.contains(query) {
        return Some(0);
    }
    if path.contains(query) {
        return Some(1);
    }
    let mut letters = name.chars();
    query
        .chars()
        .all(|wanted| letters.any(|letter| letter == wanted))
        .then_some(2)
}

/// The canonical path of `directory` if it is a git repository.
fn repository(directory: &str) -> Option<String> {
    let path = Path::new(directory);
    if !path.is_absolute() {
        return None;
    }
    // Projects are stored by their canonical paths, and zoxide may know one by a symlink.
    let path = fs::canonicalize(path).ok()?;
    if dot_git(&path) != DotGit::Directory {
        return None;
    }
    path.into_os_string().into_string().ok()
}
