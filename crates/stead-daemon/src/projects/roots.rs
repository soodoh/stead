//! Project root discovery: scanning configured `[[projects.roots]]` directory trees for git
//! repositories while applying depth bounds, `.git` directory checks, dot-directory skipping,
//! nested-repository skipping, and relative path / glob excludes.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::ffi::OsString;
use std::fs;
use std::os::unix::fs::MetadataExt;
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;

use globset::{GlobBuilder, GlobSet, GlobSetBuilder};
use notify::{RecursiveMode, Watcher};
use stead_protocol::project::{Project, ProjectId};
use stead_protocol::request::RequestError;

use super::{Clones, git, link_threads};
use crate::connections::Clock;
use crate::database::{Database, projects as db_projects};
use crate::profile::{ProfileSource, Variables, expand_home};
use crate::settings::sections::{ProjectRoot, ProjectRoots};
use crate::settings::watch::SettingsReloader;
use crate::settings::{self, RootExclusion};
use crate::threads::fresh_id;

/// Maximum directory depth scanned under a Project root.
pub const MAX_DEPTH: u8 = 3;

/// How many follow-up retries an incomplete `.git` directory gets (for example, while `git init`
/// is still writing `HEAD`) before it is ignored until another filesystem event arrives.
const MAX_UNREADY_RETRIES: u8 = 15;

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

/// Returns a [`RootExclusion`] for every `[[projects.roots]]` entry in `text` that covers
/// `project_path` within its `depth` and does not already list that exact relative path in
/// `exclude`.
pub(crate) fn exclusions_for_text(
    text: &str,
    project_path: &str,
    variables: &Variables,
) -> Result<Vec<RootExclusion>, RequestError> {
    let settings = settings::registry().load(text, &BTreeSet::new())?;
    let roots = &settings.get::<ProjectRoots>().roots;
    Ok(exclusions_for_roots(roots, project_path, variables))
}

/// Returns a [`RootExclusion`] for every configured root covering `project_path` within its
/// `depth` that does not already list that exact relative path in `exclude`.
pub(crate) fn exclusions_for_roots(
    roots: &[ProjectRoot],
    project_path: &str,
    variables: &Variables,
) -> Vec<RootExclusion> {
    let mut exclusions = Vec::new();
    for (index, root) in roots.iter().enumerate() {
        let Some(rel) = relative_path_under_root(root, project_path, variables) else {
            continue;
        };
        if !root.exclude.iter().any(|entry| entry == &rel) {
            exclusions.push(RootExclusion::new(index, rel));
        }
    }
    exclusions
}

/// Pre-resolved Project roots and compiled exclude matchers, so checking many candidate paths
/// against the same root snapshot resolves each root and compiles each `GlobSet` once.
struct CompiledRoots {
    roots: Vec<CompiledRoot>,
}

struct CompiledRoot {
    root_dir: PathBuf,
    max_depth: usize,
    excludes: ExcludeMatcher,
}

impl CompiledRoots {
    fn new(roots: &[ProjectRoot], variables: &Variables) -> Self {
        let roots = roots
            .iter()
            .filter_map(|root| {
                let root_dir = resolve_configured_root(&root.path, variables)?;
                Some(CompiledRoot {
                    root_dir,
                    max_depth: usize::from(root.depth.clamp(1, MAX_DEPTH)),
                    excludes: ExcludeMatcher::new(&root.exclude),
                })
            })
            .collect();
        Self { roots }
    }

    fn includes(&self, project_path: &str) -> bool {
        self.roots.iter().any(|root| {
            let Some(rel) = relative_path_under_dir(&root.root_dir, root.max_depth, project_path)
            else {
                return false;
            };
            !root.excludes.is_excluded(&rel)
        })
    }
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
    let root_dir = resolve_configured_root(&root.path, variables)?;
    let max_depth = usize::from(root.depth.clamp(1, MAX_DEPTH));
    relative_path_under_dir(&root_dir, max_depth, project_path)
}

fn resolve_configured_root(raw_path: &str, variables: &Variables) -> Option<PathBuf> {
    let expanded = expand_home(raw_path, variables);
    if !expanded.is_absolute() {
        return None;
    }
    Some(resolve_root_path(&expanded))
}

fn relative_path_under_dir(
    root_dir: &Path,
    max_depth: usize,
    project_path: &str,
) -> Option<String> {
    let rel = Path::new(project_path).strip_prefix(root_dir).ok()?;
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

/// Canonicalizes `path` even when its leaf or trailing components no longer exist on disk (for
/// example, a deleted root under `/tmp` on macOS or a dangling symlink to an unmounted volume).
/// Walks up to the deepest existing ancestor, follows dangling symlinks up to a bounded hop limit,
/// canonicalizes the existing prefix, and re-appends the remaining suffix.
fn resolve_root_path(path: &Path) -> PathBuf {
    const MAX_SYMLINK_HOPS: usize = 16;

    let mut current = normalize_lexical(path);
    for _ in 0..MAX_SYMLINK_HOPS {
        if let Ok(canonical) = fs::canonicalize(&current) {
            return canonical;
        }
        let mut cursor = current.as_path();
        let mut suffix: Vec<OsString> = Vec::new();
        loop {
            if let Ok(canonical) = fs::canonicalize(cursor) {
                let mut resolved = canonical;
                for part in suffix.into_iter().rev() {
                    resolved.push(part);
                }
                return normalize_lexical(&resolved);
            }
            if let Ok(target) = fs::read_link(cursor) {
                let mut next = if target.is_absolute() {
                    target
                } else {
                    cursor.parent().unwrap_or(Path::new("/")).join(target)
                };
                for part in suffix.into_iter().rev() {
                    next.push(part);
                }
                current = normalize_lexical(&next);
                break;
            }
            let Some(name) = cursor.file_name() else {
                return current;
            };
            suffix.push(name.to_os_string());
            let Some(parent) = cursor.parent() else {
                return current;
            };
            cursor = parent;
        }
    }
    current
}

fn normalize_lexical(path: &Path) -> PathBuf {
    let mut normalized = PathBuf::new();
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                normalized.pop();
            }
            other => normalized.push(other.as_os_str()),
        }
    }
    normalized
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

/// Identifies a specific directory inode on disk so replacing a directory at the same path
/// within the debounce window is detected and re-watched.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct DirIdentity {
    dev: u64,
    ino: u64,
}

fn dir_identity(path: &Path) -> Option<DirIdentity> {
    let meta = fs::metadata(path).ok()?;
    meta.is_dir().then_some(DirIdentity {
        dev: meta.dev(),
        ino: meta.ino(),
    })
}

fn is_stale_path(path: &Path, stale_paths: &BTreeSet<PathBuf>) -> bool {
    stale_paths
        .iter()
        .any(|stale| path == stale || path.starts_with(stale))
}

/// Live Project-root scanning, watch-set synchronization, and database registration owned by
/// [`super::Monitor`].
pub(crate) struct WatchState<W> {
    watcher: W,
    active_watches: BTreeMap<PathBuf, DirIdentity>,
    unready: HashMap<PathBuf, u8>,
    database: Arc<Database>,
    clock: Clock,
    profiles: ProfileSource,
    settings_reloader: SettingsReloader,
    clones: Arc<Clones>,
}

impl<W: Watcher> WatchState<W> {
    pub(crate) fn new(
        watcher: W,
        database: Arc<Database>,
        clock: Clock,
        profiles: ProfileSource,
        settings_reloader: SettingsReloader,
        clones: Arc<Clones>,
    ) -> Self {
        Self {
            watcher,
            active_watches: BTreeMap::new(),
            unready: HashMap::new(),
            database,
            clock,
            profiles,
            settings_reloader,
            clones,
        }
    }

    pub(crate) fn has_unready(&self) -> bool {
        !self.unready.is_empty()
    }

    /// Whether any configured root directory now exists on disk without a matching active watch
    /// (for example, a removable drive mounted after startup or a replaced root directory).
    pub(crate) fn has_unwatched_existing_root(&self) -> bool {
        let settings = self.profiles.settings.current();
        let roots = &settings.get::<ProjectRoots>().roots;
        existing_root_dirs(roots, &self.profiles.variables)
            .into_iter()
            .any(|dir| {
                dir_identity(&dir).is_some_and(|id| self.active_watches.get(&dir) != Some(&id))
            })
    }

    /// Scans all configured roots, synchronizes `notify` watches, and registers newly discovered
    /// repositories in the database. When `rebuild_watches` is true (after an overflow or watch
    /// error), all tracked watches are re-applied; any path in `stale_paths` (removed or renamed
    /// since the last sync) is also re-watched if still present.
    pub(crate) fn sync(
        &mut self,
        rebuild_watches: bool,
        stale_paths: &BTreeSet<PathBuf>,
    ) -> rusqlite::Result<()> {
        let settings = self.profiles.settings.current();
        let roots = &settings.get::<ProjectRoots>().roots;

        let mut scan = scan_roots(roots, &self.profiles.variables);
        let mut changed = self.sync_watches(&scan.watch_dirs, rebuild_watches, stale_paths);
        // Re-scan after any committed watch update (bounded by `MAX_DEPTH`) so directories
        // created before their watch was installed — or during a macOS FSEvents stream restart —
        // are not missed.
        let empty = BTreeSet::new();
        for _ in 0..MAX_DEPTH {
            if !changed {
                break;
            }
            scan = scan_roots(roots, &self.profiles.variables);
            changed = self.sync_watches(&scan.watch_dirs, false, &empty);
        }
        self.register_candidates(&scan.repos, true, Some(roots))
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
        self.register_candidates(&candidates, false, None)?;
        self.unready.retain(|_, remaining| *remaining > 0);
        Ok(())
    }

    fn sync_watches(
        &mut self,
        desired: &BTreeSet<PathBuf>,
        rebuild: bool,
        stale_paths: &BTreeSet<PathBuf>,
    ) -> bool {
        let desired_ids: BTreeMap<PathBuf, DirIdentity> = desired
            .iter()
            .filter_map(|path| Some((path.clone(), dir_identity(path)?)))
            .collect();

        let to_remove: Vec<PathBuf> = self
            .active_watches
            .iter()
            .filter(|(path, active_id)| {
                rebuild
                    || desired_ids.get(*path) != Some(*active_id)
                    || is_stale_path(path, stale_paths)
            })
            .map(|(path, _)| path.clone())
            .collect();

        let to_add: Vec<(PathBuf, DirIdentity)> = desired_ids
            .iter()
            .filter(|(path, desired_id)| {
                rebuild
                    || self.active_watches.get(*path) != Some(*desired_id)
                    || is_stale_path(path, stale_paths)
            })
            .map(|(path, id)| (path.clone(), *id))
            .collect();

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
            for (path, id) in to_add {
                match batch.add(&path, RecursiveMode::NonRecursive) {
                    Ok(()) => added.push((path, id)),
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

        let changed = !removed.is_empty() || !added.is_empty();
        for path in removed {
            self.active_watches.remove(&path);
        }
        for (path, id) in added {
            self.active_watches.insert(path, id);
        }
        changed
    }

    fn register_candidates(
        &mut self,
        candidates: &[PathBuf],
        record_unready: bool,
        scanned_roots: Option<&[ProjectRoot]>,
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
        let mut mark_unready = |dir: &PathBuf, unready: &mut HashMap<PathBuf, u8>| {
            if record_unready {
                seen_unready.insert(dir.clone());
                unready.entry(dir.clone()).or_insert(MAX_UNREADY_RETRIES);
            }
        };

        for dir in candidates {
            if self.clones.is_target(dir) {
                continue;
            }
            if dir.to_str().is_some_and(|path| known.contains(path)) {
                self.unready.remove(dir);
                continue;
            }
            match git::resolve_repo(dir) {
                Ok(repo_path) if Path::new(&repo_path) == dir => {
                    self.unready.remove(dir);
                    if known.contains(&repo_path) {
                        continue;
                    }
                    let remote_url = git::remote_url(Path::new(&repo_path));
                    known.insert(repo_path.clone());
                    to_add.push((repo_path, remote_url));
                }
                Ok(ancestor) => {
                    // `dir/.git` is not a valid git repository yet (e.g. mid-`git init`) and git
                    // walked up to an enclosing ancestor repository instead. Retry until ready.
                    tracing::debug!(
                        path = %dir.display(),
                        resolved = %ancestor,
                        "candidate under Project root resolved to an ancestor repository"
                    );
                    mark_unready(dir, &mut self.unready);
                }
                Err(error) => {
                    tracing::debug!(
                        path = %dir.display(),
                        %error,
                        "candidate under Project root is not a ready git repository"
                    );
                    mark_unready(dir, &mut self.unready);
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
        let clones = Arc::clone(&self.clones);
        let scanned_roots = scanned_roots.map(ToOwned::to_owned);
        let added = self.database.write(move |tx| {
            let current = live_settings.current();
            let current_roots = &current.get::<ProjectRoots>().roots;
            // Re-check live settings inside the write lock so a concurrent `project_remove` or
            // `project_delete` that excluded a path cannot race with an in-flight scan. Compile
            // matchers once per batch only when settings changed (or on unready retries).
            let compiled = match &scanned_roots {
                Some(scanned) if scanned == current_roots => None,
                _ => Some(CompiledRoots::new(current_roots, &variables)),
            };
            let mut added = 0usize;
            for (repo_path, remote_url) in to_add {
                if clones.is_target(Path::new(&repo_path)) {
                    continue;
                }
                if db_projects::by_path(tx, &repo_path)?.is_some() {
                    continue;
                }
                if let Some(compiled) = &compiled
                    && !compiled.includes(&repo_path)
                {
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
