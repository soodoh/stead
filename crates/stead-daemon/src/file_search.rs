//! Fuzzy file-path search over a Project or Worktree, honouring `.gitignore`.
//!
//! File enumeration delegates to `git ls-files -z --cached --others --exclude-standard` (minus
//! `--deleted` tracked paths), so `.gitignore` at every directory level, negation rules (`!`),
//! `.git/info/exclude`, global excludes, and Worktree layouts match git identically without
//! scanning `.git/`.
//!
//! Requests run off the session thread (via [`BegunRequests`](crate::session::BegunRequests))
//! and hold `upgrader.hold_off()` strictly around each git spawn.

use std::collections::HashSet;
use std::path::{Path, PathBuf};

use stead_protocol::project::ProjectId;
use stead_protocol::request::{
    DEFAULT_FILE_SEARCH_LIMIT, ErrorCode, FileSearchMatch, MAX_FILE_SEARCH_LIMIT, Outcome,
    RequestError, ResponseBody,
};

use crate::database::{Database, projects as db_projects};
use crate::projects::git::{self as project_git, ResolveError};
use crate::upgrade::Upgrader;

/// Maximum number of candidate paths read from `git ls-files` for one request.
const MAX_SCANNED_FILES: usize = 100_000;

/// Maximum query length (in Unicode scalar values) that uses the DP fuzzy scorer; longer queries
/// fall back to case-insensitive substring matching so work stays linear.
const MAX_FUZZY_QUERY_CHARS: usize = 256;

const SCORE_MATCH: i32 = 1;
const SCORE_CONSECUTIVE: i32 = 10;
const SCORE_BOUNDARY: i32 = 8;
const SCORE_BASENAME: i32 = 6;
const SCORE_EXACT_BASENAME: i32 = 30;
const SCORE_SUBSTRING_BASENAME: i32 = 15;
const PENALTY_GAP_START: i32 = -2;
const PENALTY_GAP_EXTEND: i32 = -1;
const NEG_INF: i32 = i32::MIN / 4;

/// Parameters for a [`RequestBody::FileSearch`](stead_protocol::request::RequestBody::FileSearch).
pub struct FileSearchParams {
    /// Optional Project id to search (or verify `cwd` against).
    pub project_id: Option<ProjectId>,
    /// Optional checkout or Worktree directory path to search.
    pub cwd: Option<String>,
    /// Fuzzy path query.
    pub query: String,
    /// Optional result cap (defaults to [`DEFAULT_FILE_SEARCH_LIMIT`], clamped to
    /// [`MAX_FILE_SEARCH_LIMIT`]).
    pub limit: Option<u32>,
}

/// Answers a `file_search` request.
pub fn answer(
    database: &Database,
    params: FileSearchParams,
    upgrader: Option<&Upgrader>,
) -> rusqlite::Result<Outcome> {
    let root = match resolve_root(
        database,
        params.project_id.as_ref(),
        params.cwd.as_deref(),
        upgrader,
    )? {
        Ok(root) => root,
        Err(error) => return Ok(Outcome::Error(error)),
    };
    let (files, scan_truncated) = match list_files(&root, upgrader) {
        Ok(result) => result,
        Err(error) => return Ok(Outcome::Error(error)),
    };
    let limit = params
        .limit
        .unwrap_or(DEFAULT_FILE_SEARCH_LIMIT)
        .min(MAX_FILE_SEARCH_LIMIT) as usize;
    let (matches, match_truncated) = match_files(&files, &params.query, limit);
    Ok(Outcome::Result(ResponseBody::FileSearchResults {
        matches,
        truncated: scan_truncated || match_truncated,
    }))
}

fn resolve_root(
    database: &Database,
    project_id: Option<&ProjectId>,
    cwd: Option<&str>,
    upgrader: Option<&Upgrader>,
) -> rusqlite::Result<Result<PathBuf, RequestError>> {
    match (project_id, cwd) {
        (None, None) => Ok(Err(RequestError {
            code: ErrorCode::InvalidCwd,
            message: "file_search requires either project_id or cwd".to_owned(),
            details: None,
        })),
        (Some(project_id), None) => {
            let Some(project) = database.read(|conn| db_projects::get(conn, project_id))? else {
                return Ok(Err(RequestError {
                    code: ErrorCode::UnknownProject,
                    message: format!("no Project with id `{project_id}`"),
                    details: None,
                }));
            };
            let path = PathBuf::from(&project.path);
            if !path.is_dir() {
                return Ok(Err(RequestError {
                    code: ErrorCode::InvalidProjectPath,
                    message: format!("Project directory `{}` does not exist", project.path),
                    details: None,
                }));
            }
            Ok(Ok(path))
        }
        (None, Some(cwd)) => {
            let path = PathBuf::from(cwd);
            if !path.is_absolute() || !path.is_dir() {
                return Ok(Err(RequestError {
                    code: ErrorCode::InvalidCwd,
                    message: format!("`{cwd}` is not an absolute path to a directory"),
                    details: None,
                }));
            }
            Ok(Ok(path))
        }
        (Some(project_id), Some(cwd)) => {
            let Some(project) = database.read(|conn| db_projects::get(conn, project_id))? else {
                return Ok(Err(RequestError {
                    code: ErrorCode::UnknownProject,
                    message: format!("no Project with id `{project_id}`"),
                    details: None,
                }));
            };
            let path = PathBuf::from(cwd);
            if !path.is_absolute() || !path.is_dir() {
                return Ok(Err(RequestError {
                    code: ErrorCode::InvalidCwd,
                    message: format!("`{cwd}` is not an absolute path to a directory"),
                    details: None,
                }));
            }
            match project_git::resolve_repo_with_upgrader(&path, upgrader) {
                Ok(repo) if repo == project.path => Ok(Ok(path)),
                Ok(_) => Ok(Err(RequestError {
                    code: ErrorCode::InvalidWorkspace,
                    message: format!("`{cwd}` does not belong to Project `{project_id}`"),
                    details: None,
                })),
                Err(ResolveError::NotAGitRepository) => Ok(Err(RequestError {
                    code: ErrorCode::NotAGitRepository,
                    message: ResolveError::NotAGitRepository.to_string(),
                    details: None,
                })),
                Err(error) => Ok(Err(RequestError {
                    code: ErrorCode::InvalidCwd,
                    message: error.to_string(),
                    details: None,
                })),
            }
        }
    }
}

/// Lists tracked and untracked non-ignored files under `root`, excluding deleted tracked files
/// and stopping at `MAX_SCANNED_FILES`.
pub fn list_files(
    root: &Path,
    upgrader: Option<&Upgrader>,
) -> Result<(Vec<String>, bool), RequestError> {
    let mut ls_cmd = project_git::git_command(None);
    ls_cmd
        .env("LC_ALL", "C")
        .args(["--no-optional-locks", "-C"])
        .arg(root)
        .args([
            "ls-files",
            "-z",
            "--cached",
            "--others",
            "--exclude-standard",
        ]);
    let output =
        project_git::output_guarded(&mut ls_cmd, upgrader).map_err(|error| RequestError {
            code: ErrorCode::InvalidCwd,
            message: format!("cannot run `git ls-files`: {error}"),
            details: None,
        })?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        if stderr.contains("not a git repository") || stderr.contains("must be run in a work tree")
        {
            return Err(RequestError {
                code: ErrorCode::NotAGitRepository,
                message: ResolveError::NotAGitRepository.to_string(),
                details: None,
            });
        }
        let reason = stderr.lines().next().unwrap_or("git ls-files failed");
        return Err(RequestError {
            code: ErrorCode::InvalidCwd,
            message: reason.to_owned(),
            details: None,
        });
    }

    let mut deleted_cmd = project_git::git_command(None);
    deleted_cmd
        .env("LC_ALL", "C")
        .args(["--no-optional-locks", "-C"])
        .arg(root)
        .args(["ls-files", "-z", "--deleted"]);
    let deleted_output =
        project_git::output_guarded(&mut deleted_cmd, upgrader).map_err(|error| RequestError {
            code: ErrorCode::InvalidCwd,
            message: format!("cannot run `git ls-files --deleted`: {error}"),
            details: None,
        })?;
    if !deleted_output.status.success() {
        let stderr = String::from_utf8_lossy(&deleted_output.stderr);
        let reason = stderr
            .lines()
            .next()
            .unwrap_or("git ls-files --deleted failed");
        return Err(RequestError {
            code: ErrorCode::InvalidCwd,
            message: reason.to_owned(),
            details: None,
        });
    }
    let deleted: HashSet<&[u8]> = deleted_output
        .stdout
        .split(|&byte| byte == 0)
        .filter(|field| !field.is_empty())
        .collect();

    let mut seen: HashSet<&[u8]> = HashSet::new();
    let mut files = Vec::new();
    let mut truncated = false;
    for field in output.stdout.split(|&byte| byte == 0) {
        if field.is_empty() || deleted.contains(field) || !seen.insert(field) {
            continue;
        }
        let Ok(path) = std::str::from_utf8(field) else {
            continue;
        };
        if files.len() >= MAX_SCANNED_FILES {
            truncated = true;
            break;
        }
        files.push(path.to_owned());
    }
    Ok((files, truncated))
}

/// Fuzzy-matches and ranks `files` against `query`, returning at most `limit` matches and whether
/// additional matches were truncated.
pub fn match_files(files: &[String], query: &str, limit: usize) -> (Vec<FileSearchMatch>, bool) {
    let trimmed = query.trim();
    if trimmed.is_empty() {
        if limit == 0 {
            return (Vec::new(), !files.is_empty());
        }
        let mut sorted: Vec<&str> = files.iter().map(String::as_str).collect();
        sorted.sort_unstable();
        let truncated = sorted.len() > limit;
        let matches = sorted
            .into_iter()
            .take(limit)
            .map(|path| FileSearchMatch {
                path: path.to_owned(),
                score: 0,
            })
            .collect();
        return (matches, truncated);
    }

    let query_lower: Vec<char> = trimmed.chars().flat_map(char::to_lowercase).collect();
    let needle: String = query_lower.iter().collect();
    if limit == 0 {
        let has_match = if query_lower.len() > MAX_FUZZY_QUERY_CHARS {
            files
                .iter()
                .any(|path| path.to_lowercase().contains(&needle))
        } else {
            files.iter().any(|path| {
                let lower_chars: Vec<char> = path.chars().flat_map(char::to_lowercase).collect();
                is_subsequence(&lower_chars, &query_lower)
            })
        };
        return (Vec::new(), has_match);
    }
    let mut scored: Vec<(&str, i32)> = if query_lower.len() > MAX_FUZZY_QUERY_CHARS {
        files
            .iter()
            .filter_map(|path| {
                let lower = path.to_lowercase();
                lower
                    .contains(&needle)
                    .then_some((path.as_str(), -(path.len() as i32)))
            })
            .collect()
    } else {
        files
            .iter()
            .filter_map(|path| {
                fuzzy_score(path, &query_lower, &needle).map(|score| (path.as_str(), score))
            })
            .collect()
    };

    scored.sort_unstable_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(b.0)));
    let truncated = scored.len() > limit;
    let matches = scored
        .into_iter()
        .take(limit)
        .map(|(path, score)| FileSearchMatch {
            path: path.to_owned(),
            score,
        })
        .collect();
    (matches, truncated)
}

/// Scores a candidate path against a lowercased query, returning `None` if the query is not a
/// subsequence of the path.
pub fn fuzzy_score(path: &str, query_lower: &[char], needle_lower: &str) -> Option<i32> {
    if query_lower.is_empty() {
        return Some(0);
    }
    let orig_chars: Vec<char> = path.chars().collect();
    let lower_chars: Vec<char> = orig_chars.iter().flat_map(|ch| ch.to_lowercase()).collect();
    // Map each lowercased char back to its original char index for boundary/camelCase detection
    // when lowercase expansion produces multiple chars (rare, e.g. `İ`).
    let mut orig_index: Vec<usize> = Vec::with_capacity(lower_chars.len());
    for (idx, ch) in orig_chars.iter().enumerate() {
        for _ in ch.to_lowercase() {
            orig_index.push(idx);
        }
    }
    if !is_subsequence(&lower_chars, query_lower) {
        return None;
    }

    let n = lower_chars.len();
    let m = query_lower.len();
    let basename_start = orig_chars
        .iter()
        .rposition(|&ch| ch == '/')
        .map_or(0, |pos| pos + 1);

    // `best_match[j]` is the best score ending with a match of `query[j]` at the current path
    // index; `best_skip[j]` is the best score where `query[j]` matched earlier and the current
    // path character is skipped.
    let mut best_match = vec![NEG_INF; m];
    let mut best_skip = vec![NEG_INF; m];
    let mut best_final = NEG_INF;

    for i in 0..n {
        let ch = lower_chars[i];
        let orig_pos = orig_index[i];
        let is_boundary = is_word_boundary(&orig_chars, orig_pos);
        let in_basename = orig_pos >= basename_start;
        let bonus = SCORE_MATCH
            + if is_boundary { SCORE_BOUNDARY } else { 0 }
            + if in_basename { SCORE_BASENAME } else { 0 };

        // Walk `j` backwards so transitions read row `i - 1`.
        for j in (0..m).rev() {
            let prev_m = best_match[j];
            let prev_s = best_skip[j];
            let new_skip = prev_m
                .saturating_add(PENALTY_GAP_START)
                .max(prev_s.saturating_add(PENALTY_GAP_EXTEND));

            let new_match = if ch == query_lower[j] {
                if j == 0 {
                    // No leading-gap penalty so basename matches beat incidental directory hits.
                    bonus
                } else {
                    let cont = best_match[j - 1]
                        .saturating_add(SCORE_CONSECUTIVE)
                        .saturating_add(bonus);
                    let jump = best_skip[j - 1].saturating_add(bonus);
                    cont.max(jump)
                }
            } else {
                NEG_INF
            };

            best_match[j] = new_match;
            best_skip[j] = new_skip;
        }
        best_final = best_final.max(best_match[m - 1]);
    }

    let mut score = best_final;
    if score <= NEG_INF / 2 {
        return None;
    }

    let basename_lower: String = orig_chars[basename_start..]
        .iter()
        .flat_map(|ch| ch.to_lowercase())
        .collect();
    if basename_lower == needle_lower {
        score = score.saturating_add(SCORE_EXACT_BASENAME);
    } else if basename_lower.contains(needle_lower) {
        score = score.saturating_add(SCORE_SUBSTRING_BASENAME);
    }
    let length_penalty = i32::try_from(n / 4).unwrap_or(i32::MAX);
    Some(score.saturating_sub(length_penalty))
}

fn is_subsequence(haystack: &[char], needle: &[char]) -> bool {
    let mut j = 0;
    for &ch in haystack {
        if ch == needle[j] {
            j += 1;
            if j == needle.len() {
                return true;
            }
        }
    }
    false
}

fn is_word_boundary(chars: &[char], idx: usize) -> bool {
    if idx == 0 {
        return true;
    }
    let prev = chars[idx - 1];
    let curr = chars[idx];
    matches!(prev, '/' | '_' | '-' | '.' | ' ') || (prev.is_lowercase() && curr.is_uppercase())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fuzzy_matcher_prefers_basename_exact_and_boundaries_over_scattered_matches() {
        let files = vec![
            "docs/foo/src/archive/notes.md".to_owned(),
            "crates/stead-daemon/src/file_search.rs".to_owned(),
            "crates/stead-daemon/src/database/search.rs".to_owned(),
            "search.rs".to_owned(),
        ];
        let (matches, truncated) = match_files(&files, "search.rs", 10);
        assert!(!truncated);
        assert_eq!(matches[0].path, "search.rs");
        assert!(matches[0].score > matches[1].score);
        assert_eq!(
            matches[1].path,
            "crates/stead-daemon/src/database/search.rs"
        );
        assert_eq!(matches[2].path, "crates/stead-daemon/src/file_search.rs");
        assert_eq!(matches.len(), 3);

        let (empty, empty_truncated) = match_files(&files, "   ", 2);
        assert!(empty_truncated);
        assert_eq!(
            empty.iter().map(|m| m.path.as_str()).collect::<Vec<_>>(),
            vec![
                "crates/stead-daemon/src/database/search.rs",
                "crates/stead-daemon/src/file_search.rs",
            ]
        );
        assert!(empty.iter().all(|m| m.score == 0));
    }

    #[test]
    fn fuzzy_matcher_supports_camel_case_boundaries_and_long_queries() {
        let files = vec![
            "src/my_component.ts".to_owned(),
            "src/FileSearchBox.tsx".to_owned(),
            "src/foo/bar/baz.rs".to_owned(),
        ];
        let (camel, _) = match_files(&files, "fsb", 10);
        assert_eq!(camel.len(), 1);
        assert_eq!(camel[0].path, "src/FileSearchBox.tsx");

        let long_query = "a".repeat(MAX_FUZZY_QUERY_CHARS + 5);
        let (none, _) = match_files(&files, &long_query, 10);
        assert!(none.is_empty());
    }
}
