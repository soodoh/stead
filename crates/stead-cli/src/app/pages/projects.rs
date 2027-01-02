//! Pure ordering, fuzzy ranking, and clone-source parsing for the Project and New thread pickers.

use crate::app::index::trim_trailing_slash;
use crate::text::one_line;

/// One Project record as the Project picker orders and matches it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProjectEntry {
    /// The Project's id.
    pub id: String,
    /// What the Project is called (its title if set, else the directory's name).
    pub name: String,
    /// Whether the Project has at least one active (non-archived, non-hidden) Thread.
    pub active: bool,
    /// Whether the repository's directory is currently missing from disk.
    pub missing: bool,
}

/// What the All Projects pseudo-Project is called in the picker and shell.
pub const ALL_PROJECTS_NAME: &str = "All Projects";

/// One row of the Project picker and one stop of `A-H`/`A-L`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PickerRow {
    /// The pseudo-Project spanning every Project across connected Environments.
    AllProjects,
    /// A concrete Project.
    Project(ProjectEntry),
}

/// Orders All Projects and concrete Projects for the Project picker and `A-H`/`A-L`.
///
/// With a blank query, All Projects comes first, then active Projects, then inactive ones, each
/// part sorted alphabetically without regard to case (ties broken by id). With a non-empty query,
/// every matching row (including All Projects) is ranked by fuzzy match against its name
/// regardless of active status, with ties broken alphabetically without regard to case, placing
/// All Projects before a concrete Project of the same name (then by id).
pub fn picker_rows(projects: &[ProjectEntry], query: &str) -> Vec<PickerRow> {
    let query = one_line(query);
    let query = query.trim();
    if query.is_empty() {
        let mut rows = projects.to_vec();
        rows.sort_by_cached_key(|entry| {
            (
                !entry.active,
                one_line(&entry.name).to_lowercase(),
                entry.id.clone(),
            )
        });
        return std::iter::once(PickerRow::AllProjects)
            .chain(rows.into_iter().map(PickerRow::Project))
            .collect();
    }
    let query_lower: Vec<char> = query.to_lowercase().chars().collect();
    let all_name = ALL_PROJECTS_NAME.to_lowercase();
    let mut ranked: Vec<_> = fuzzy_rank(&query_lower, &all_name)
        .map(|score| {
            (
                score,
                all_name.clone(),
                None::<&str>,
                PickerRow::AllProjects,
            )
        })
        .into_iter()
        .chain(projects.iter().filter_map(|entry| {
            let name_lower = one_line(&entry.name).to_lowercase();
            let score = fuzzy_rank(&query_lower, &name_lower)?;
            Some((
                score,
                name_lower,
                Some(entry.id.as_str()),
                PickerRow::Project(entry.clone()),
            ))
        }))
        .collect();
    ranked.sort_by(|(sa, na, ia, _), (sb, nb, ib, _)| (sa, na, ia).cmp(&(sb, nb, ib)));
    ranked.into_iter().map(|(_, _, _, row)| row).collect()
}

/// Ranks a case-insensitive match of `query` against `name_lower`: lower is better.
///
/// Tiers: prefix (0), word-boundary substring (1), substring (2), ordered subsequence (3).
/// Picks the best occurrence across `name_lower` for both contiguous matches and subsequence
/// spread.
fn fuzzy_rank(query: &[char], name_lower: &str) -> Option<(u8, usize)> {
    let (&first_char, rest) = query.split_first()?;
    let name_chars: Vec<char> = name_lower.chars().collect();
    if let Some(best) = name_chars
        .windows(query.len())
        .enumerate()
        .filter(|(_, window)| *window == query)
        .map(|(pos, _)| {
            if pos == 0 {
                (0, 0)
            } else if matches!(name_chars[pos - 1], '-' | '_' | '.' | '/' | ' ') {
                (1, pos)
            } else {
                (2, pos)
            }
        })
        .min()
    {
        return Some(best);
    }

    let mut best_spread: Option<usize> = None;
    for (start, &ch) in name_chars.iter().enumerate() {
        if ch != first_char {
            continue;
        }
        let mut from = start + 1;
        let mut last = start;
        let mut matched = true;
        for &wanted in rest {
            let Some(offset) = name_chars[from..].iter().position(|&c| c == wanted) else {
                matched = false;
                break;
            };
            last = from + offset;
            from = last + 1;
        }
        if matched {
            let spread = last - start;
            best_spread = Some(best_spread.map_or(spread, |best| best.min(spread)));
        }
    }
    best_spread.map(|spread| (3, spread))
}

/// One row of the New thread picker, ordered by source: Projects, zoxide, clone.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum NewThreadRow {
    /// An existing Project registered on the Environment.
    Project(ProjectEntry),
    /// An absolute directory path not yet registered as a Project, typed or suggested by zoxide
    /// (added with `project_add`).
    Directory(String),
    /// A git remote URL or `owner/repo` shorthand (cloned with `project_clone`).
    Clone {
        /// The raw trimmed query sent as `project_clone.source`.
        source: String,
        /// The repository name derived from `source`, for display.
        repo_name: String,
    },
}

/// Orders rows for the New thread picker: matching Projects first (excluding All Projects), then
/// an add-folder row when `query` is an absolute path not already belonging to a Project, then the
/// `suggested` directories that `directory_suggest` answered `query` with, then a clone row when
/// `query` looks like a git URL or `owner/repo`.
pub fn new_thread_rows(
    projects: &[ProjectEntry],
    path_of: impl Fn(&str) -> Option<String>,
    suggested: &[String],
    query: &str,
) -> Vec<NewThreadRow> {
    // Keep the untrimmed-of-control-chars query so path/URL validation rejects raw control bytes
    // instead of letting `one_line` strip or substitute them.
    let raw = query.trim();
    let display_query = one_line(raw);
    let display_query = display_query.trim();
    let mut rows: Vec<NewThreadRow> = picker_rows(projects, display_query)
        .into_iter()
        .filter_map(|row| match row {
            PickerRow::AllProjects => None,
            PickerRow::Project(entry) => Some(NewThreadRow::Project(entry)),
        })
        .collect();
    let project_at = |path: &str| {
        projects.iter().find(|entry| {
            path_of(&entry.id).is_some_and(|existing| trim_trailing_slash(&existing) == path)
        })
    };
    if let Some(path) = normalize_directory_query(raw) {
        if let Some(entry) = project_at(path) {
            if !rows
                .iter()
                .any(|row| matches!(row, NewThreadRow::Project(p) if p.id == entry.id))
            {
                rows.push(NewThreadRow::Project(entry.clone()));
            }
        } else {
            rows.push(NewThreadRow::Directory(path.to_owned()));
        }
    }
    for path in suggested {
        let row = NewThreadRow::Directory(path.clone());
        // One may have become a Project since, or be the path that was typed.
        if project_at(path).is_none() && !rows.contains(&row) {
            rows.push(row);
        }
    }
    if let Some(repo_name) = clone_repo_name(raw) {
        rows.push(NewThreadRow::Clone {
            source: raw.to_owned(),
            repo_name,
        });
    }
    rows
}

fn normalize_directory_query(trimmed: &str) -> Option<&str> {
    if !trimmed.starts_with('/') || trimmed.chars().any(char::is_control) {
        return None;
    }
    let normalized = trim_trailing_slash(trimmed);
    (normalized != "/").then_some(normalized)
}

/// Extracts the destination directory name for a valid `owner/repo` shorthand or git remote URL,
/// mirroring `stead-daemon`'s `git::parse_clone_source`.
pub fn clone_repo_name(raw: &str) -> Option<String> {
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
        let no_query = rest.split(['?', '#']).next().unwrap_or(rest);
        let path = if scheme == "file" {
            no_query
        } else {
            let (authority, path) = no_query.split_once('/')?;
            let host = authority
                .rsplit_once('@')
                .map_or(authority, |(_, host)| host);
            if host.is_empty() || host.starts_with('-') {
                return None;
            }
            path
        };
        return extract_repo_name(path);
    }
    if raw.starts_with(['/', '.', '~']) {
        return None;
    }
    if let Some((host_part, path)) = split_scp(raw) {
        let host = host_part
            .rsplit_once('@')
            .map_or(host_part, |(_, host)| host);
        if host.is_empty() || host.contains('/') || host.starts_with('-') {
            return None;
        }
        return extract_repo_name(path);
    }
    let (owner, repo) = raw.split_once('/')?;
    if repo.contains('/') || !is_safe_shorthand_segment(owner) {
        return None;
    }
    let repo_name = strip_git_suffix(repo);
    is_safe_shorthand_segment(repo_name).then(|| repo_name.to_owned())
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

fn split_scheme(text: &str) -> Option<(&str, &str)> {
    let (scheme, rest) = text.split_once("://")?;
    let valid = !scheme.is_empty()
        && scheme
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'+' | b'-' | b'.'));
    valid.then_some((scheme, rest))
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
    if host.is_empty() || path.is_empty() || path.starts_with(':') {
        return None;
    }
    Some((host, path))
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

fn extract_repo_name(path: &str) -> Option<String> {
    let trimmed = path.trim_end_matches('/');
    let segment = trimmed.rsplit('/').next()?;
    let name = strip_git_suffix(segment);
    is_safe_repo_name(name).then(|| name.to_owned())
}
