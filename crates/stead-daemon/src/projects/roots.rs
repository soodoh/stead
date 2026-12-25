//! Project root discovery: scanning configured `[[projects.roots]]` directory trees for git
//! repositories while applying depth bounds, `.git` directory checks, dot-directory skipping,
//! nested-repository skipping, and relative path / glob excludes.

use std::collections::{BTreeSet, HashMap, HashSet};
use std::fs;
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;

use globset::{GlobBuilder, GlobSet, GlobSetBuilder};
use notify::{RecursiveMode, Watcher};
use stead_protocol::project::{Project, ProjectId};
use stead_protocol::request::RequestError;

use super::{git, link_threads};
use crate::connections::Clock;
use crate::database::{Database, projects as db_projects};
use crate::profile::{ProfileSource, Variables, expand_home};
use crate::settings;
use crate::settings::sections::{ProjectRoot, ProjectRoots};
use crate::settings::watch::SettingsReloader;
use crate::threads::fresh_id;

/// Maximum directory depth scanned under a Project root.
pub const MAX_DEPTH: u8 = 3;

/// How many follow-up retries an incomplete `.git` directory gets (for example, while `git init`
/// is still writing `HEAD`) before it is ignored until another filesystem event arrives.
const MAX_UNREADY_RETRIES: u8 = 5;

/// What scanning one or more Project roots found on disk.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ScanResult {
    /// Canonical paths of discovered git repository directories (each holding a `.git` directory).
    pub repos: Vec<PathBuf>,
    /// Canonical directories to watch non-recursively so newly created, initialised, or vanished
    /// repositories down to `depth` are detected without watching inside repositories.
    pub watch_dirs: BTreeSet<PathBuf>,
}

/// Scans a single Project root directory down to `depth` (clamped to `1..=MAX_DEPTH`), skipping
/// dot-directories, symlinks, `.git` files (linked worktrees and submodules), excluded paths and
/// globs, and the insides of already-found repositories.
pub fn scan_root(root: &Path, depth: u8, exclude: &[String]) -> ScanResult {
    let mut result = ScanResult::default();
    let Ok(canonical_root) = fs::canonicalize(root) else {
        return result;
    };
    if !canonical_root.is_dir() {
        return result;
    }
    let max_depth = depth.clamp(1, MAX_DEPTH);
    let excludes = ExcludeMatcher::new(exclude);
    result.watch_dirs.insert(canonical_root.clone());
    walk_dir(&canonical_root, "", 1, max_depth, &excludes, &mut result);
    result
}

/// Scans all configured `[[projects.roots]]` entries, expanding `~` via `variables` and merging
/// discovered repositories (deduplicated in discovery order) and watch directories.
pub fn scan_roots(roots: &[ProjectRoot], variables: &Variables) -> ScanResult {
    let mut merged = ScanResult::default();
    let mut seen = HashSet::new();
    for root in roots {
        let expanded = expand_home(&root.path, variables);
        if !expanded.is_absolute() {
            continue;
        }
        let found = scan_root(&expanded, root.depth, &root.exclude);
        for repo in found.repos {
            if seen.insert(repo.clone()) {
                merged.repos.push(repo);
            }
        }
        merged.watch_dirs.extend(found.watch_dirs);
    }
    merged
}

/// Returns `(root_index, relative_path)` pairs for every `[[projects.roots]]` entry in `text`
/// that covers `project_path` within its `depth` and does not already list that exact relative
/// path in `exclude`.
pub(crate) fn exclusions_for_text(
    text: &str,
    project_path: &str,
    variables: &Variables,
) -> Result<Vec<(usize, String)>, RequestError> {
    let settings = settings::registry().load(text, &BTreeSet::new())?;
    let roots = &settings.get::<ProjectRoots>().roots;
    Ok(exclusions_for_roots(roots, project_path, variables))
}

/// Returns `(root_index, relative_path)` pairs for every configured root covering `project_path`
/// within its `depth` that does not already list that exact relative path in `exclude`.
pub(crate) fn exclusions_for_roots(
    roots: &[ProjectRoot],
    project_path: &str,
    variables: &Variables,
) -> Vec<(usize, String)> {
    let mut exclusions = Vec::new();
    for (index, root) in roots.iter().enumerate() {
        let Some(rel) = relative_path_under_root(root, project_path, variables) else {
            continue;
        };
        if !root.exclude.iter().any(|entry| entry == &rel) {
            exclusions.push((index, rel));
        }
    }
    exclusions
}

/// Whether at least one configured root covers `project_path` within its `depth` without
/// excluding it.
pub(crate) fn is_included_by_roots(
    roots: &[ProjectRoot],
    project_path: &str,
    variables: &Variables,
) -> bool {
    roots.iter().any(|root| {
        let Some(rel) = relative_path_under_root(root, project_path, variables) else {
            return false;
        };
        !ExcludeMatcher::new(&root.exclude).is_excluded(&rel)
    })
}

/// Resolves the canonical existing root directories for `roots` that should be watched.
pub(crate) fn existing_root_dirs(roots: &[ProjectRoot], variables: &Variables) -> Vec<PathBuf> {
    roots
        .iter()
        .filter_map(|root| {
            let expanded = expand_home(&root.path, variables);
            if !expanded.is_absolute() {
                return None;
            }
            let canonical = fs::canonicalize(&expanded).ok()?;
            canonical.is_dir().then_some(canonical)
        })
        .collect()
}

/// Computes `project_path` relative to `root` (joined with `/`) when `project_path` lies within
/// `1..=root.depth` non-dot segments below `root`.
fn relative_path_under_root(
    root: &ProjectRoot,
    project_path: &str,
    variables: &Variables,
) -> Option<String> {
    let expanded = expand_home(&root.path, variables);
    if !expanded.is_absolute() {
        return None;
    }
    let root_dir = fs::canonicalize(&expanded).unwrap_or(expanded);
    let rel = Path::new(project_path).strip_prefix(&root_dir).ok()?;
    let max_depth = usize::from(root.depth.clamp(1, MAX_DEPTH));
    let mut segments = Vec::new();
    for component in rel.components() {
        let Component::Normal(segment) = component else {
            return None;
        };
        let segment = segment.to_str()?;
        if segment.starts_with('.') {
            return None;
        }
        segments.push(segment);
    }
    if segments.is_empty() || segments.len() > max_depth {
        return None;
    }
    Some(segments.join("/"))
}

fn walk_dir(
    dir: &Path,
    rel_prefix: &str,
    level: u8,
    max_depth: u8,
    excludes: &ExcludeMatcher,
    result: &mut ScanResult,
) {
    let read_dir = match fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(error) => {
            tracing::debug!(path = %dir.display(), %error, "cannot read directory under Project root");
            return;
        }
    };
    let mut entries: Vec<_> = read_dir.filter_map(Result::ok).collect();
    entries.sort_by_key(|entry| entry.file_name());

    for entry in entries {
        let name = entry.file_name();
        if name.as_encoded_bytes().starts_with(b".") {
            continue;
        }
        let Ok(file_type) = entry.file_type() else {
            continue;
        };
        if !file_type.is_dir() {
            continue;
        }
        let name_str = name.to_string_lossy();
        let rel_path = if rel_prefix.is_empty() {
            name_str.into_owned()
        } else {
            format!("{rel_prefix}/{name_str}")
        };
        if excludes.is_excluded(&rel_path) {
            continue;
        }
        let entry_path = entry.path();
        match fs::symlink_metadata(entry_path.join(".git")) {
            Ok(meta) if meta.is_dir() => {
                // Found a repository; never descend into it or watch inside it.
                result.repos.push(entry_path);
            }
            Ok(_) => {
                // `.git` file (linked worktree or submodule) or non-directory: skip and never descend.
            }
            Err(_) => {
                // Plain directory within `1..=max_depth`: watch it so `git init` here is detected.
                result.watch_dirs.insert(entry_path.clone());
                if level < max_depth {
                    walk_dir(
                        &entry_path,
                        &rel_path,
                        level + 1,
                        max_depth,
                        excludes,
                        result,
                    );
                }
            }
        }
    }
}

/// Matches relative paths under a Project root against literal paths and glob patterns.
struct ExcludeMatcher {
    literals: HashSet<String>,
    globs: GlobSet,
}

impl ExcludeMatcher {
    fn new(patterns: &[String]) -> Self {
        let mut literals = HashSet::new();
        let mut builder = GlobSetBuilder::new();
        for raw in patterns {
            let Some(pattern) = normalize_pattern(raw) else {
                continue;
            };
            literals.insert(pattern.to_owned());
            match GlobBuilder::new(pattern).literal_separator(true).build() {
                Ok(glob) => {
                    builder.add(glob);
                }
                Err(error) => {
                    tracing::warn!(pattern = raw, %error, "ignoring invalid glob in `projects.roots.exclude`");
                }
            }
        }
        let globs = builder.build().unwrap_or_else(|error| {
            tracing::warn!(%error, "cannot compile `projects.roots.exclude` globs");
            GlobSet::empty()
        });
        Self { literals, globs }
    }

    fn is_excluded(&self, rel_path: &str) -> bool {
        if self.matches_single(rel_path) {
            return true;
        }
        let mut prefix = rel_path;
        while let Some((parent, _)) = prefix.rsplit_once('/') {
            if self.matches_single(parent) {
                return true;
            }
            prefix = parent;
        }
        false
    }

    fn matches_single(&self, candidate: &str) -> bool {
        self.literals.contains(candidate) || self.globs.is_match(candidate)
    }
}

fn normalize_pattern(raw: &str) -> Option<&str> {
    let mut pattern = raw;
    while let Some(rest) = pattern.strip_prefix("./") {
        pattern = rest;
    }
    pattern = pattern.trim_end_matches('/');
    (!pattern.is_empty()).then_some(pattern)
}

/// Live Project-root scanning, watch-set synchronization, and database registration owned by
/// [`super::Monitor`].
pub(crate) struct WatchState<W> {
    watcher: W,
    active_watches: BTreeSet<PathBuf>,
    unready: HashMap<PathBuf, u8>,
    database: Arc<Database>,
    clock: Clock,
    profiles: ProfileSource,
    settings_reloader: SettingsReloader,
}

impl<W: Watcher> WatchState<W> {
    pub(crate) fn new(
        watcher: W,
        database: Arc<Database>,
        clock: Clock,
        profiles: ProfileSource,
        settings_reloader: SettingsReloader,
    ) -> Self {
        Self {
            watcher,
            active_watches: BTreeSet::new(),
            unready: HashMap::new(),
            database,
            clock,
            profiles,
            settings_reloader,
        }
    }

    pub(crate) fn has_unready(&self) -> bool {
        !self.unready.is_empty()
    }

    /// Whether any configured root directory now exists on disk without an active watch (for
    /// example, a removable drive that was mounted after startup).
    pub(crate) fn has_unwatched_existing_root(&self) -> bool {
        let settings = self.profiles.settings.current();
        let roots = &settings.get::<ProjectRoots>().roots;
        existing_root_dirs(roots, &self.profiles.variables)
            .into_iter()
            .any(|dir| !self.active_watches.contains(&dir))
    }

    /// Scans all configured roots, synchronizes `notify` watches, and registers newly discovered
    /// repositories in the database. When `rebuild_watches` is true (after an overflow or watch
    /// error), all tracked watches are re-applied.
    pub(crate) fn sync(&mut self, rebuild_watches: bool) -> rusqlite::Result<()> {
        let settings = self.profiles.settings.current();
        let roots = &settings.get::<ProjectRoots>().roots;

        let mut scan = scan_roots(roots, &self.profiles.variables);
        let added_watches = self.sync_watches(&scan.watch_dirs, rebuild_watches);
        // Close the TOCTOU window where a repo or subdirectory appeared inside a newly watched
        // directory right before its watch was installed.
        if added_watches {
            let follow_up = scan_roots(roots, &self.profiles.variables);
            self.sync_watches(&follow_up.watch_dirs, false);
            scan = follow_up;
        }
        self.register_candidates(&scan.repos, true)
    }

    /// Re-checks candidates whose `.git` directory was not yet a valid git repository on the
    /// previous scan (for example, mid-`git init`).
    pub(crate) fn retry_unready(&mut self) -> rusqlite::Result<()> {
        let mut candidates = Vec::new();
        self.unready.retain(|path, remaining| {
            if *remaining == 0 || !path.join(".git").is_dir() {
                return false;
            }
            *remaining -= 1;
            candidates.push(path.clone());
            true
        });
        if candidates.is_empty() {
            return Ok(());
        }
        self.register_candidates(&candidates, false)?;
        self.unready.retain(|_, remaining| *remaining > 0);
        Ok(())
    }

    fn sync_watches(&mut self, desired: &BTreeSet<PathBuf>, rebuild: bool) -> bool {
        let to_remove: Vec<PathBuf> = if rebuild {
            self.active_watches.iter().cloned().collect()
        } else {
            self.active_watches.difference(desired).cloned().collect()
        };
        if rebuild {
            self.active_watches.clear();
        }
        let to_add: Vec<PathBuf> = desired.difference(&self.active_watches).cloned().collect();
        if to_remove.is_empty() && to_add.is_empty() {
            return false;
        }

        let mut removed = Vec::new();
        let mut added = Vec::new();
        {
            let mut batch = self.watcher.paths_mut();
            for path in to_remove {
                if let Err(error) = batch.remove(&path) {
                    tracing::debug!(
                        path = %path.display(),
                        %error,
                        "cannot remove watch under Project root"
                    );
                }
                removed.push(path);
            }
            for path in to_add {
                match batch.add(&path, RecursiveMode::NonRecursive) {
                    Ok(()) => added.push(path),
                    Err(error) => {
                        tracing::warn!(
                            path = %path.display(),
                            %error,
                            "cannot watch directory under Project root"
                        );
                    }
                }
            }
            if let Err(error) = batch.commit() {
                tracing::warn!(%error, "cannot apply Project root watch updates");
                added.clear();
            }
        }

        for path in removed {
            self.active_watches.remove(&path);
        }
        let mut added_any = false;
        for path in added {
            if self.active_watches.insert(path) {
                added_any = true;
            }
        }
        added_any
    }

    fn register_candidates(
        &mut self,
        candidates: &[PathBuf],
        record_unready: bool,
    ) -> rusqlite::Result<()> {
        if candidates.is_empty() {
            if record_unready {
                self.unready.clear();
            }
            return Ok(());
        }
        let mut known = self.database.read(db_projects::paths)?;
        let mut to_add = Vec::new();
        let mut seen_unready = HashSet::new();

        for dir in candidates {
            if dir.to_str().is_some_and(|path| known.contains(path)) {
                self.unready.remove(dir);
                continue;
            }
            match git::resolve_repo(dir) {
                Ok(repo_path) => {
                    self.unready.remove(dir);
                    if known.contains(&repo_path) {
                        continue;
                    }
                    let remote_url = git::remote_url(Path::new(&repo_path));
                    known.insert(repo_path.clone());
                    to_add.push((repo_path, remote_url));
                }
                Err(error) => {
                    tracing::debug!(
                        path = %dir.display(),
                        %error,
                        "candidate under Project root is not a ready git repository"
                    );
                    if record_unready {
                        seen_unready.insert(dir.clone());
                        self.unready
                            .entry(dir.clone())
                            .or_insert(MAX_UNREADY_RETRIES);
                    }
                }
            }
        }

        if record_unready {
            self.unready.retain(|path, _| seen_unready.contains(path));
        }
        if to_add.is_empty() {
            return Ok(());
        }

        let now = (self.clock)();
        let live_settings = self.profiles.settings.clone();
        let variables = Arc::clone(&self.profiles.variables);
        let added = self.database.write(move |tx| {
            let current = live_settings.current();
            let current_roots = &current.get::<ProjectRoots>().roots;
            let mut added = 0usize;
            for (repo_path, remote_url) in to_add {
                if db_projects::by_path(tx, &repo_path)?.is_some() {
                    continue;
                }
                // Re-check live settings inside the write lock so a concurrent `project_remove`
                // or `project_delete` that excluded this path cannot race with an in-flight scan.
                if !is_included_by_roots(current_roots, &repo_path, &variables) {
                    continue;
                }
                let project = Project {
                    id: ProjectId::new(fresh_id(now)?.to_string()),
                    path: repo_path,
                    title: None,
                    found_by_root: true,
                    missing: false,
                    remote_url,
                };
                db_projects::create(tx, &project, now)?;
                added += 1;
            }
            Ok(added)
        })?;

        if added > 0 {
            link_threads(&self.database)?;
            self.profiles.settings.catch_up(&self.profiles.files);
            self.settings_reloader.reload();
        }
        Ok(())
    }
}
