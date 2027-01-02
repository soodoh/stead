//! Project root discovery: scanning configured `[[projects.roots]]` directory trees for git
//! repositories while applying depth bounds, `.git` directory checks, dot-directory skipping,
//! nested-repository skipping, and relative path / glob excludes.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};
use std::ffi::OsString;
use std::fs;
use std::os::unix::fs::MetadataExt;
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;

use globset::{GlobBuilder, GlobSet, GlobSetBuilder};
use notify::{ErrorKind, PathOp, Watcher};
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
use crate::upgrade::Upgrader;

/// Maximum directory depth scanned under a Project root.
pub const MAX_DEPTH: u8 = 3;

/// Priority depth assigned to configured Project root directories (watched before subdirectories).
const ROOT_DEPTH: u8 = 0;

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

/// Scan result paired with each watch directory's shallowest depth across configured roots.
#[derive(Default)]
struct ScanWithDepths {
    scan: ScanResult,
    watch_depths: BTreeMap<PathBuf, u8>,
}

impl ScanWithDepths {
    /// Records `path` as a watch directory keeping its shallowest depth across overlapping roots
    /// so a configured root (`ROOT_DEPTH`) is never demoted by an enclosing root.
    fn record_watch_dir(&mut self, path: PathBuf, depth: u8) {
        self.scan.watch_dirs.insert(path.clone());
        self.watch_depths
            .entry(path)
            .and_modify(|existing| *existing = (*existing).min(depth))
            .or_insert(depth);
    }

    fn merge(&mut self, other: Self) {
        let mut seen: HashSet<PathBuf> = self.scan.repos.iter().cloned().collect();
        for repo in other.scan.repos {
            if seen.insert(repo.clone()) {
                self.scan.repos.push(repo);
            }
        }
        self.scan.watch_dirs.extend(other.scan.watch_dirs);
        for (path, depth) in other.watch_depths {
            self.watch_depths
                .entry(path)
                .and_modify(|existing| *existing = (*existing).min(depth))
                .or_insert(depth);
        }
    }
}

/// Scans a single Project root directory down to `depth` (clamped to `1..=MAX_DEPTH`), skipping
/// dot-directories, symlinks, `.git` files (linked worktrees and submodules), excluded paths and
/// globs, and the insides of already-found repositories.
pub fn scan_root(root: &Path, depth: u8, exclude: &[String]) -> ScanResult {
    scan_root_with_depths(root, depth, exclude).scan
}

fn scan_root_with_depths(root: &Path, depth: u8, exclude: &[String]) -> ScanWithDepths {
    let mut result = ScanWithDepths::default();
    let Ok(canonical_root) = fs::canonicalize(root) else {
        return result;
    };
    if !canonical_root.is_dir() {
        return result;
    }
    let max_depth = depth.clamp(1, MAX_DEPTH);
    let excludes = ExcludeMatcher::new(exclude);
    result.record_watch_dir(canonical_root.clone(), ROOT_DEPTH);
    walk_dir(&canonical_root, "", 1, max_depth, &excludes, &mut result);
    result
}

/// Scans all configured `[[projects.roots]]` entries, expanding `~` via `variables` and merging
/// discovered repositories (deduplicated in discovery order) and watch directories.
pub fn scan_roots(roots: &[ProjectRoot], variables: &Variables) -> ScanResult {
    scan_roots_with_depths(roots, variables).scan
}

fn scan_roots_with_depths(roots: &[ProjectRoot], variables: &Variables) -> ScanWithDepths {
    let mut merged = ScanWithDepths::default();
    for root in roots {
        let expanded = expand_home(&root.path, variables);
        if !expanded.is_absolute() {
            continue;
        }
        merged.merge(scan_root_with_depths(&expanded, root.depth, &root.exclude));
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

enum PendingComponent {
    Prefix(OsString),
    RootDir,
    ParentDir,
    Normal(OsString),
}

fn push_components_front(queue: &mut VecDeque<PendingComponent>, path: &Path) {
    let mut components: Vec<PendingComponent> = path
        .components()
        .filter_map(|component| match component {
            Component::Prefix(prefix) => {
                Some(PendingComponent::Prefix(prefix.as_os_str().to_os_string()))
            }
            Component::RootDir => Some(PendingComponent::RootDir),
            Component::CurDir => None,
            Component::ParentDir => Some(PendingComponent::ParentDir),
            Component::Normal(name) => Some(PendingComponent::Normal(name.to_os_string())),
        })
        .collect();
    while let Some(component) = components.pop() {
        queue.push_front(component);
    }
}

/// Canonicalizes `path` even when its leaf or trailing components no longer exist on disk (for
/// example, a deleted root under `/tmp` on macOS or a dangling symlink to an unmounted volume).
/// Fast-paths existing paths with [`fs::canonicalize`] so they always match [`scan_root`]; for
/// missing or dangling paths, resolves components left-to-right in POSIX order, expanding symlinks
/// before applying `..` up to a bounded hop limit and appending nonexistent tails lexically.
fn resolve_root_path(path: &Path) -> PathBuf {
    const MAX_SYMLINK_HOPS: usize = 16;

    if let Ok(canonical) = fs::canonicalize(path) {
        return canonical;
    }

    let mut pending = VecDeque::new();
    push_components_front(&mut pending, path);

    let mut resolved = PathBuf::new();
    let mut missing_depth = 0usize;
    let mut hops = 0usize;

    while let Some(component) = pending.pop_front() {
        match component {
            PendingComponent::Prefix(prefix) => {
                resolved = PathBuf::from(prefix);
                missing_depth = 0;
            }
            PendingComponent::RootDir => {
                if let Some(Component::Prefix(prefix)) = resolved.components().next() {
                    resolved = PathBuf::from(prefix.as_os_str());
                    resolved.push(Component::RootDir.as_os_str());
                } else {
                    resolved = PathBuf::from(Component::RootDir.as_os_str());
                }
                missing_depth = 0;
            }
            PendingComponent::ParentDir => {
                resolved.pop();
                missing_depth = missing_depth.saturating_sub(1);
            }
            PendingComponent::Normal(name) => {
                if missing_depth > 0 {
                    resolved.push(name);
                    missing_depth += 1;
                    continue;
                }
                let candidate = resolved.join(&name);
                match fs::symlink_metadata(&candidate) {
                    Ok(meta) if meta.file_type().is_symlink() => {
                        if hops < MAX_SYMLINK_HOPS
                            && let Ok(target) = fs::read_link(&candidate)
                        {
                            hops += 1;
                            push_components_front(&mut pending, &target);
                        } else {
                            resolved = candidate;
                            missing_depth = 1;
                        }
                    }
                    Ok(_) => {
                        resolved = fs::canonicalize(&candidate).unwrap_or(candidate);
                    }
                    Err(_) => {
                        resolved = candidate;
                        missing_depth = 1;
                    }
                }
            }
        }
    }

    resolved
}

/// What a directory's `.git` is. Only a directory with a `.git` directory counts as a git
/// repository, both under a Project root and in `directory_suggest`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum DotGit {
    /// A repository's own `.git` directory.
    Directory,
    /// A linked worktree's or submodule's `.git` file, or anything else that isn't a directory.
    Other,
    /// There is none.
    Absent,
}

pub(crate) fn dot_git(directory: &Path) -> DotGit {
    match fs::symlink_metadata(directory.join(".git")) {
        Ok(meta) if meta.is_dir() => DotGit::Directory,
        Ok(_) => DotGit::Other,
        Err(_) => DotGit::Absent,
    }
}

fn walk_dir(
    dir: &Path,
    rel_prefix: &str,
    level: u8,
    max_depth: u8,
    excludes: &ExcludeMatcher,
    result: &mut ScanWithDepths,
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
        match dot_git(&entry_path) {
            DotGit::Directory => {
                // Found a repository; never descend into it or watch inside it.
                result.scan.repos.push(entry_path);
            }
            DotGit::Other => {
                // `.git` file (linked worktree or submodule) or non-directory: skip and never descend.
            }
            DotGit::Absent => {
                // Plain directory within `1..=max_depth`: watch it so `git init` here is detected.
                result.record_watch_dir(entry_path.clone(), level);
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
    dir_signature(path).map(|sig| sig.identity)
}

/// Directory identity and Unix ownership/permission metadata used to suppress repeated retries
/// for a watch path that failed with a non-limit error until the directory is replaced,
/// `chmod`'d, or `chown`'d.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct DirSignature {
    identity: DirIdentity,
    mode: u32,
    uid: u32,
    gid: u32,
}

fn dir_signature(path: &Path) -> Option<DirSignature> {
    let meta = fs::metadata(path).ok()?;
    meta.is_dir().then_some(DirSignature {
        identity: DirIdentity {
            dev: meta.dev(),
            ino: meta.ino(),
        },
        mode: meta.mode(),
        uid: meta.uid(),
        gid: meta.gid(),
    })
}

fn is_stale_path(path: &Path, stale_paths: &BTreeSet<PathBuf>) -> bool {
    stale_paths
        .iter()
        .any(|stale| path == stale || path.starts_with(stale))
}

/// State retained after `apply_watch_updates` hits `ErrorKind::MaxFilesWatch`.
struct WatchLimitSaturation {
    /// Canonical existing configured root paths left unwatched so `has_unwatched_existing_root()`
    /// does not loop 1s rescans.
    unwatched_roots: BTreeSet<PathBuf>,
    /// Unwatched desired paths (paired with the `DirIdentity` seen when saturation was recorded)
    /// deferred by `ErrorKind::MaxFilesWatch`; non-limit failures are tracked separately in
    /// `WatchState::failed_watches`.
    attempted_unwatched: BTreeMap<PathBuf, DirIdentity>,
}

/// Live Project-root scanning, watch-set synchronization, and database registration owned by
/// [`super::Monitor`].
pub(crate) struct WatchState<W> {
    watcher: W,
    active_watches: BTreeMap<PathBuf, DirIdentity>,
    /// Populated when `apply_watch_updates` hits `ErrorKind::MaxFilesWatch`; cleared on
    /// `SettingsChanged`, `RescanRequired`, a newly appearing configured root, or a watch sync
    /// that finishes without hitting the limit.
    watch_limit_saturation: Option<WatchLimitSaturation>,
    /// Desired watch paths that failed with a non-`MaxFilesWatch` error paired with the directory
    /// signature seen at failure time; cleared on `SettingsChanged`, `RescanRequired`, when the
    /// path disappears or is excluded, or when a watch succeeds.
    failed_watches: BTreeMap<PathBuf, DirSignature>,
    unready: HashMap<PathBuf, u8>,
    database: Arc<Database>,
    clock: Clock,
    profiles: ProfileSource,
    settings_reloader: SettingsReloader,
    clones: Arc<Clones>,
    upgrader: Arc<Upgrader>,
}

impl<W: Watcher> WatchState<W> {
    pub(crate) fn new(
        watcher: W,
        database: Arc<Database>,
        clock: Clock,
        profiles: ProfileSource,
        settings_reloader: SettingsReloader,
        clones: Arc<Clones>,
        upgrader: Arc<Upgrader>,
    ) -> Self {
        Self {
            watcher,
            active_watches: BTreeMap::new(),
            watch_limit_saturation: None,
            failed_watches: BTreeMap::new(),
            unready: HashMap::new(),
            database,
            clock,
            profiles,
            settings_reloader,
            clones,
            upgrader,
        }
    }

    pub(crate) fn has_unready(&self) -> bool {
        !self.unready.is_empty()
    }

    pub(crate) fn clear_watch_limit_saturation(&mut self) {
        self.watch_limit_saturation = None;
    }

    pub(crate) fn clear_failed_watches(&mut self) {
        self.failed_watches.clear();
    }

    fn is_unchanged_failed(&self, path: &Path, id: DirIdentity) -> bool {
        self.failed_watches.get(path).is_some_and(|recorded| {
            recorded.identity == id && dir_signature(path).as_ref() == Some(recorded)
        })
    }

    /// Whether any configured root directory now exists on disk without a matching active watch
    /// (for example, a removable drive mounted after startup or a replaced root directory).
    /// Roots already known to be unwatched due to watch-limit saturation or a non-limit watch
    /// failure (with unchanged identity, mode, uid, and gid) are ignored until settings change,
    /// a rescan is requested, the directory changes, or watches are removed.
    pub(crate) fn has_unwatched_existing_root(&self) -> bool {
        let settings = self.profiles.settings.current();
        let roots = &settings.get::<ProjectRoots>().roots;
        existing_root_dirs(roots, &self.profiles.variables)
            .into_iter()
            .any(|dir| {
                if self
                    .watch_limit_saturation
                    .as_ref()
                    .is_some_and(|sat| sat.unwatched_roots.contains(&dir))
                {
                    return false;
                }
                let Some(sig) = dir_signature(&dir) else {
                    return false;
                };
                if self.failed_watches.get(&dir) == Some(&sig) {
                    return false;
                }
                self.active_watches.get(&dir) != Some(&sig.identity)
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

        let mut found = scan_roots_with_depths(roots, &self.profiles.variables);
        let mut desired_ids = collect_desired_ids(&found.scan.watch_dirs);
        let mut changed = self.sync_watches(&found, &desired_ids, rebuild_watches, stale_paths);
        // Re-scan after any committed watch update (bounded by `MAX_DEPTH`) so directories
        // created before their watch was installed — or during a macOS FSEvents stream restart —
        // are not missed.
        let empty = BTreeSet::new();
        for _ in 0..MAX_DEPTH {
            if !changed {
                break;
            }
            found = scan_roots_with_depths(roots, &self.profiles.variables);
            desired_ids = collect_desired_ids(&found.scan.watch_dirs);
            // Still collect repos created during the committed pass above, without issuing a
            // second doomed `update_paths` call or duplicate WARN while saturated unless an
            // untried shallower directory appeared.
            if self.watch_limit_saturation.is_some()
                && !self.has_untried_shallower_watch(&desired_ids, &found.watch_depths)
            {
                break;
            }
            changed = self.sync_watches(&found, &desired_ids, false, &empty);
        }
        self.register_candidates(&found.scan.repos, true, Some(roots))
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

    fn has_untried_shallower_watch(
        &self,
        desired_ids: &BTreeMap<PathBuf, DirIdentity>,
        watch_depths: &BTreeMap<PathBuf, u8>,
    ) -> bool {
        let attempted = self
            .watch_limit_saturation
            .as_ref()
            .map(|sat| &sat.attempted_unwatched);
        let shallowest_untried = desired_ids
            .iter()
            .filter(|(path, id)| self.active_watches.get(*path) != Some(*id))
            .filter(|(path, id)| attempted.is_none_or(|map| map.get(*path) != Some(*id)))
            .filter(|(path, id)| !self.is_unchanged_failed(path, **id))
            .filter_map(|(path, _)| watch_depths.get(path).copied())
            .min();
        shallowest_untried.is_some_and(|needed| {
            self.active_watches
                .keys()
                .filter_map(|path| watch_depths.get(path).copied())
                .any(|active_depth| active_depth > needed)
        })
    }

    fn record_saturation(
        &mut self,
        desired_ids: &BTreeMap<PathBuf, DirIdentity>,
        watch_depths: &BTreeMap<PathBuf, u8>,
        excluded_paths: &HashSet<PathBuf>,
    ) {
        let attempted_unwatched: BTreeMap<PathBuf, DirIdentity> = desired_ids
            .iter()
            .filter(|(path, id)| {
                self.active_watches.get(*path) != Some(*id) && !excluded_paths.contains(*path)
            })
            .map(|(path, id)| (path.clone(), *id))
            .collect();
        let unwatched_roots = attempted_unwatched
            .keys()
            .filter(|path| watch_depths.get(*path) == Some(&ROOT_DEPTH))
            .cloned()
            .collect();
        self.watch_limit_saturation = Some(WatchLimitSaturation {
            unwatched_roots,
            attempted_unwatched,
        });
    }

    fn sync_watches(
        &mut self,
        found: &ScanWithDepths,
        desired_ids: &BTreeMap<PathBuf, DirIdentity>,
        mut rebuild: bool,
        stale_paths: &BTreeSet<PathBuf>,
    ) -> bool {
        let mut changed = false;
        let retry_failed = rebuild;
        if retry_failed {
            self.failed_watches.clear();
        }

        loop {
            if !retry_failed {
                self.failed_watches.retain(|path, recorded| {
                    desired_ids.get(path) == Some(&recorded.identity)
                        && !is_stale_path(path, stale_paths)
                        && dir_signature(path).as_ref() == Some(recorded)
                });
            }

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

            let mut skipped_failed = HashSet::new();
            let mut to_add: Vec<(PathBuf, DirIdentity)> = desired_ids
                .iter()
                .filter(|(path, desired_id)| {
                    let stale = is_stale_path(path, stale_paths);
                    let needs_watch =
                        rebuild || self.active_watches.get(*path) != Some(*desired_id) || stale;
                    if !needs_watch {
                        return false;
                    }
                    if !retry_failed && !stale && self.failed_watches.contains_key(*path) {
                        skipped_failed.insert((*path).clone());
                        return false;
                    }
                    true
                })
                .map(|(path, id)| (path.clone(), *id))
                .collect();
            // Watch configured roots (`ROOT_DEPTH`) before subdirectories, and shallower
            // directories before deeper ones, so a wide root cannot starve another root under
            // tight watch budgets.
            to_add.sort_by(|(a, _), (b, _)| {
                let depth_a = found.watch_depths.get(a).copied().unwrap_or(u8::MAX);
                let depth_b = found.watch_depths.get(b).copied().unwrap_or(u8::MAX);
                depth_a.cmp(&depth_b).then_with(|| a.cmp(b))
            });

            if self.watch_limit_saturation.is_some() && !rebuild && to_remove.is_empty() {
                if self.has_untried_shallower_watch(desired_ids, &found.watch_depths) {
                    rebuild = true;
                    continue;
                }
                return changed;
            }
            if to_remove.is_empty() && to_add.is_empty() {
                if rebuild {
                    self.watch_limit_saturation = None;
                }
                return changed;
            }

            let pre_add_sigs: HashMap<PathBuf, DirSignature> = to_add
                .iter()
                .filter_map(|(path, id)| {
                    let sig = dir_signature(path)?;
                    (sig.identity == *id).then_some((path.clone(), sig))
                })
                .collect();
            let update = apply_watch_updates(&mut self.watcher, &to_remove, &to_add);
            changed |= !update.removed.is_empty() || !update.added.is_empty();
            for path in update.removed {
                self.active_watches.remove(&path);
            }
            for (path, id) in update.added {
                self.failed_watches.remove(&path);
                self.active_watches.insert(path, id);
            }
            for path in &update.failed_adds {
                if let Some(sig) = pre_add_sigs.get(path)
                    && dir_signature(path).as_ref() == Some(sig)
                {
                    self.failed_watches.insert(path.clone(), *sig);
                }
            }

            if !update.hit_watch_limit {
                self.watch_limit_saturation = None;
                return changed;
            }

            // If an untried shallower desired path failed to fit while deeper paths still hold
            // watch slots (including after a full non-saturated sync), rebuild once in priority
            // order so roots and shallower directories are not starved by deeper ones.
            if !rebuild
                && !update.origin_unknown
                && self.has_untried_shallower_watch(desired_ids, &found.watch_depths)
            {
                rebuild = true;
                continue;
            }

            let mut failed_or_skipped = skipped_failed;
            failed_or_skipped.extend(update.failed_adds);
            self.record_saturation(desired_ids, &found.watch_depths, &failed_or_skipped);
            return changed;
        }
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
            match git::resolve_repo_with_upgrader(dir, Some(&self.upgrader)) {
                Ok(repo_path) if Path::new(&repo_path) == dir => {
                    self.unready.remove(dir);
                    if known.contains(&repo_path) {
                        continue;
                    }
                    let remote_url =
                        git::remote_url_with_upgrader(Path::new(&repo_path), Some(&self.upgrader));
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
            let upgrader = Some(&*self.upgrader);
            link_threads(&self.database, &self.profiles, (self.clock)(), upgrader)?;
            self.profiles.settings.catch_up(&self.profiles.files);
            self.settings_reloader.reload();
        }
        Ok(())
    }
}

fn record_applied_ops(
    range: std::ops::Range<usize>,
    to_remove: &[PathBuf],
    to_add: &[(PathBuf, DirIdentity)],
    removed: &mut Vec<PathBuf>,
    added: &mut Vec<(PathBuf, DirIdentity)>,
) {
    for idx in range {
        if let Some(path) = to_remove.get(idx) {
            removed.push(path.clone());
        } else if let Some((path, id)) = to_add.get(idx - to_remove.len()) {
            added.push((path.clone(), *id));
        }
    }
}

fn collect_desired_ids(watch_dirs: &BTreeSet<PathBuf>) -> BTreeMap<PathBuf, DirIdentity> {
    watch_dirs
        .iter()
        .filter_map(|path| Some((path.clone(), dir_identity(path)?)))
        .collect()
}

#[derive(Debug, Default, PartialEq, Eq)]
struct WatchUpdateResult {
    removed: Vec<PathBuf>,
    added: Vec<(PathBuf, DirIdentity)>,
    failed_adds: Vec<PathBuf>,
    hit_watch_limit: bool,
    origin_unknown: bool,
}

/// Applies `to_remove` (unwatches) followed by `to_add` (non-recursive watches) through
/// [`Watcher::update_paths`]. Because `notify` 9 stops a batch at the first error, this retries
/// `error.remaining` so a failure on one path (for example `WatchNotFound` for a deleted
/// directory) does not skip the rest of the batch.
fn apply_watch_updates<W: Watcher>(
    watcher: &mut W,
    to_remove: &[PathBuf],
    to_add: &[(PathBuf, DirIdentity)],
) -> WatchUpdateResult {
    let mut pending: Vec<PathOp> = to_remove
        .iter()
        .map(PathOp::unwatch)
        .chain(
            to_add
                .iter()
                .map(|(path, _)| PathOp::watch_non_recursive(path)),
        )
        .collect();
    let mut cursor = 0usize;
    let mut removed = Vec::new();
    let mut added = Vec::new();
    let mut failed_adds = Vec::new();
    let mut hit_watch_limit = false;
    let mut origin_unknown = false;

    while !pending.is_empty() {
        let submitted = pending.len();
        match watcher.update_paths(pending) {
            Ok(()) => {
                record_applied_ops(
                    cursor..cursor + submitted,
                    to_remove,
                    to_add,
                    &mut removed,
                    &mut added,
                );
                break;
            }
            Err(error) => {
                let Some(origin) = error.origin else {
                    tracing::warn!(error = %error.source, "cannot apply Project root watch updates");
                    if error.remaining.is_empty() {
                        // e.g. FSEvents failed to restart after processing the batch: treat this
                        // call's unwatches as removed and clear added watches so the next sync
                        // retries them.
                        removed.extend(to_remove.iter().skip(cursor).cloned());
                    }
                    added.clear();
                    hit_watch_limit = matches!(error.source.kind, ErrorKind::MaxFilesWatch);
                    origin_unknown = true;
                    break;
                };
                let Some(offset) = submitted.checked_sub(error.remaining.len().saturating_add(1))
                else {
                    tracing::warn!(
                        error = %error.source,
                        "Project root watch batch returned inconsistent remaining operations"
                    );
                    added.clear();
                    break;
                };
                record_applied_ops(
                    cursor..cursor + offset,
                    to_remove,
                    to_add,
                    &mut removed,
                    &mut added,
                );
                let failed_idx = cursor + offset;
                if let Some(path) = to_remove.get(failed_idx) {
                    tracing::debug!(
                        path = %origin.as_path().display(),
                        error = %error.source,
                        "cannot remove watch under Project root"
                    );
                    removed.push(path.clone());
                } else {
                    tracing::warn!(
                        path = %origin.as_path().display(),
                        error = %error.source,
                        "cannot watch directory under Project root"
                    );
                    if matches!(error.source.kind, ErrorKind::MaxFilesWatch) {
                        hit_watch_limit = true;
                        break;
                    }
                    if let Some((path, _)) = to_add.get(failed_idx - to_remove.len()) {
                        failed_adds.push(path.clone());
                    }
                }
                cursor = failed_idx + 1;
                pending = error.remaining;
            }
        }
    }

    WatchUpdateResult {
        removed,
        added,
        failed_adds,
        hit_watch_limit,
        origin_unknown,
    }
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::symlink;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use super::*;

    struct Scratch(PathBuf);

    impl Scratch {
        fn new() -> Self {
            static NEXT: AtomicUsize = AtomicUsize::new(0);
            let dir = std::env::temp_dir().join(format!(
                "sr-unit-{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            ));
            let _ = fs::remove_dir_all(&dir);
            fs::create_dir_all(&dir).unwrap();
            Self(fs::canonicalize(&dir).unwrap())
        }

        fn path(&self, rel: &str) -> PathBuf {
            self.0.join(rel)
        }

        fn mkdir(&self, rel: &str) -> PathBuf {
            let dir = self.path(rel);
            fs::create_dir_all(&dir).unwrap();
            fs::canonicalize(&dir).unwrap()
        }
    }

    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn resolve_root_path_expands_symlinks_before_parent_dir_for_existing_and_missing_paths() {
        let scratch = Scratch::new();
        let real_sub = scratch.mkdir("real/a/sub");
        let real_code = scratch.mkdir("real/a/code");
        let user = scratch.mkdir("home/user");
        let sub_link = user.join("sub-link");
        symlink(&real_sub, &sub_link).unwrap();

        let configured = sub_link.join("../code");

        // Case 1: existing `<symlink>/..` root matches `fs::canonicalize` and `CompiledRoots`.
        assert_eq!(resolve_root_path(&configured), real_code);
        let root = ProjectRoot {
            path: configured.to_str().unwrap().to_owned(),
            depth: 1,
            exclude: Vec::new(),
        };
        let variables: Variables = Arc::new(|_| None);
        let compiled = CompiledRoots::new(&[root], &variables);
        let repo_path = real_code.join("app");
        assert!(compiled.includes(repo_path.to_str().unwrap()));

        // Case 2: deleted leaf after `<symlink>/..` resolves to the same canonical root.
        fs::remove_dir(&real_code).unwrap();
        assert_eq!(resolve_root_path(&configured), real_code);

        // Even when the symlink target itself is also gone, `<dangling-symlink>/..` expands first.
        fs::remove_dir(&real_sub).unwrap();
        assert_eq!(resolve_root_path(&configured), real_code);
    }

    #[test]
    fn resolve_root_path_handles_dangling_relative_parent_and_target_dotdot_symlinks() {
        let scratch = Scratch::new();

        // Case 3: dangling relative `../code` symlink reached through a symlinked parent.
        let volume_links = scratch.mkdir("Volumes/Work/links");
        let volume_code = scratch.mkdir("Volumes/Work/code");
        let home_user = scratch.mkdir("home/user");
        let links_alias = home_user.join("links");
        symlink(&volume_links, &links_alias).unwrap();
        symlink("../code", volume_links.join("code-link")).unwrap();
        let configured_rel = links_alias.join("code-link");
        assert_eq!(resolve_root_path(&configured_rel), volume_code);

        fs::remove_dir(&volume_code).unwrap();
        assert_eq!(resolve_root_path(&configured_rel), volume_code);

        // Case 4: dangling symlink whose target itself contains `<symlink>/..`.
        let real_sub = scratch.mkdir("real/a/sub");
        let real_code = scratch.mkdir("real/a/code");
        let sub_link = home_user.join("sub-link");
        symlink(&real_sub, &sub_link).unwrap();
        let code_link = home_user.join("code-link");
        symlink(sub_link.join("../code"), &code_link).unwrap();
        assert_eq!(resolve_root_path(&code_link), real_code);

        fs::remove_dir(&real_code).unwrap();
        assert_eq!(resolve_root_path(&code_link), real_code);
    }

    #[test]
    fn resolve_root_path_terminates_on_symlink_cycles() {
        let scratch = Scratch::new();
        let a = scratch.path("a");
        let b = scratch.path("b");
        symlink(&b, &a).unwrap();
        symlink(&a, &b).unwrap();

        let resolved = resolve_root_path(&a.join("code"));
        assert!(resolved.ends_with("code"), "{}", resolved.display());
    }

    struct ScriptedWatcher {
        batches: Vec<Vec<(bool, PathBuf)>>,
        errors: VecDeque<notify::UpdatePathsError>,
    }

    impl ScriptedWatcher {
        fn new(errors: impl IntoIterator<Item = notify::UpdatePathsError>) -> Self {
            Self {
                batches: Vec::new(),
                errors: errors.into_iter().collect(),
            }
        }
    }

    impl Watcher for ScriptedWatcher {
        fn new<F: notify::EventHandler>(_: F, _: notify::Config) -> notify::Result<Self> {
            unreachable!()
        }

        fn watch(&mut self, _: &Path, _: notify::RecursiveMode) -> notify::Result<()> {
            unreachable!()
        }

        fn unwatch(&mut self, _: &Path) -> notify::Result<()> {
            unreachable!()
        }

        fn update_paths(
            &mut self,
            ops: Vec<PathOp>,
        ) -> std::result::Result<(), notify::UpdatePathsError> {
            self.batches.push(
                ops.iter()
                    .map(|op| {
                        (
                            matches!(op, PathOp::Watch(_, _)),
                            op.as_path().to_path_buf(),
                        )
                    })
                    .collect(),
            );
            match self.errors.pop_front() {
                Some(err) => Err(err),
                None => Ok(()),
            }
        }

        fn kind() -> notify::WatcherKind {
            notify::WatcherKind::NullWatcher
        }
    }

    fn id(ino: u64) -> DirIdentity {
        DirIdentity { dev: 1, ino }
    }

    #[test]
    fn apply_watch_updates_batches_happy_path_in_one_call() {
        let mut watcher = ScriptedWatcher::new([]);
        let to_remove = vec![PathBuf::from("/r1")];
        let to_add = vec![(PathBuf::from("/a1"), id(1)), (PathBuf::from("/a2"), id(2))];

        let update = apply_watch_updates(&mut watcher, &to_remove, &to_add);

        assert_eq!(update.removed, to_remove);
        assert_eq!(update.added, to_add);
        assert!(!update.hit_watch_limit);
        assert_eq!(
            watcher.batches,
            vec![vec![
                (false, PathBuf::from("/r1")),
                (true, PathBuf::from("/a1")),
                (true, PathBuf::from("/a2")),
            ]]
        );
    }

    #[test]
    fn apply_watch_updates_retries_remaining_after_unwatch_and_watch_errors() {
        let gone = PathBuf::from("/gone");
        let ok_rm = PathBuf::from("/ok-rm");
        let shared = PathBuf::from("/shared");
        let vanished = PathBuf::from("/vanished");
        let ok_add = PathBuf::from("/ok-add");

        let err1 = notify::UpdatePathsError::new(
            notify::Error::watch_not_found(),
            Some(PathOp::unwatch(&gone)),
            vec![
                PathOp::unwatch(&ok_rm),
                PathOp::unwatch(&shared),
                PathOp::watch_non_recursive(&shared),
                PathOp::watch_non_recursive(&vanished),
                PathOp::watch_non_recursive(&ok_add),
            ],
        );
        let err2 = notify::UpdatePathsError::new(
            notify::Error::path_not_found(),
            Some(PathOp::watch_non_recursive(&vanished)),
            vec![PathOp::watch_non_recursive(&ok_add)],
        );
        let mut watcher = ScriptedWatcher::new([err1, err2]);
        let to_remove = vec![gone.clone(), ok_rm.clone(), shared.clone()];
        let to_add = vec![
            (shared.clone(), id(10)),
            (vanished.clone(), id(20)),
            (ok_add.clone(), id(30)),
        ];

        let update = apply_watch_updates(&mut watcher, &to_remove, &to_add);

        assert_eq!(update.removed, vec![gone, ok_rm, shared.clone()]);
        assert_eq!(update.added, vec![(shared, id(10)), (ok_add, id(30))]);
        assert_eq!(update.failed_adds, vec![vanished]);
        assert!(!update.hit_watch_limit);
        assert_eq!(watcher.batches.len(), 3);
    }

    #[test]
    fn apply_watch_updates_stops_on_max_files_watch_keeping_prior_ops() {
        let r1 = PathBuf::from("/r1");
        let a1 = PathBuf::from("/a1");
        let a2 = PathBuf::from("/a2");
        let a3 = PathBuf::from("/a3");

        let err = notify::UpdatePathsError::new(
            notify::Error::new(ErrorKind::MaxFilesWatch),
            Some(PathOp::watch_non_recursive(&a2)),
            vec![PathOp::watch_non_recursive(&a3)],
        );
        let mut watcher = ScriptedWatcher::new([err]);

        let update = apply_watch_updates(
            &mut watcher,
            std::slice::from_ref(&r1),
            &[(a1.clone(), id(1)), (a2, id(2)), (a3, id(3))],
        );

        assert_eq!(update.removed, vec![r1]);
        assert_eq!(update.added, vec![(a1, id(1))]);
        assert!(update.failed_adds.is_empty());
        assert!(update.hit_watch_limit);
        assert_eq!(watcher.batches.len(), 1);
    }

    #[test]
    fn apply_watch_updates_clears_added_on_unknown_origin_and_respects_remaining() {
        let r1 = PathBuf::from("/r1");
        let r2 = PathBuf::from("/r2");
        let a1 = PathBuf::from("/a1");
        let a2 = PathBuf::from("/a2");

        // Earlier retry succeeded for `r1` and `a1`; second call fails with `origin: None` and
        // empty `remaining` (e.g. FSEvents restart failure): `r2` is removed and `added` is cleared.
        let mut watcher = ScriptedWatcher::new([
            notify::UpdatePathsError::new(
                notify::Error::watch_not_found(),
                Some(PathOp::unwatch(&r1)),
                vec![
                    PathOp::unwatch(&r2),
                    PathOp::watch_non_recursive(&a1),
                    PathOp::watch_non_recursive(&a2),
                ],
            ),
            notify::UpdatePathsError::new(
                notify::Error::new(ErrorKind::WatchStartFailed),
                None,
                Vec::new(),
            ),
        ]);
        let update = apply_watch_updates(
            &mut watcher,
            &[r1.clone(), r2.clone()],
            &[(a1.clone(), id(1)), (a2.clone(), id(2))],
        );
        assert_eq!(update.removed, vec![r1.clone(), r2.clone()]);
        assert!(update.added.is_empty());
        assert!(!update.hit_watch_limit);

        // `a1` succeeded in call 1 before `a2` failed; call 2 fails with `origin: None` and
        // empty `remaining`, so `a1` is cleared too.
        let mut watcher = ScriptedWatcher::new([
            notify::UpdatePathsError::new(
                notify::Error::path_not_found(),
                Some(PathOp::watch_non_recursive(&a2)),
                vec![PathOp::watch_non_recursive(PathBuf::from("/a3"))],
            ),
            notify::UpdatePathsError::new(
                notify::Error::new(ErrorKind::WatchStartFailed),
                None,
                Vec::new(),
            ),
        ]);
        let update = apply_watch_updates(
            &mut watcher,
            &[],
            &[
                (a1.clone(), id(1)),
                (a2.clone(), id(2)),
                (PathBuf::from("/a3"), id(3)),
            ],
        );
        assert!(update.removed.is_empty());
        assert!(update.added.is_empty());
        assert!(!update.hit_watch_limit);

        // Channel closed before applying (`origin: None`, non-empty `remaining`): nothing marked
        // removed or added.
        let mut watcher = ScriptedWatcher::new([notify::UpdatePathsError::new(
            notify::Error::generic("channel closed"),
            None,
            vec![
                PathOp::unwatch(&r1),
                PathOp::unwatch(&r2),
                PathOp::watch_non_recursive(&a1),
                PathOp::watch_non_recursive(&a2),
            ],
        )]);
        let update = apply_watch_updates(&mut watcher, &[r1, r2], &[(a1, id(1)), (a2, id(2))]);
        assert!(update.removed.is_empty());
        assert!(update.added.is_empty());
        assert!(!update.hit_watch_limit);

        // `origin: None` carrying `MaxFilesWatch` still reports saturation.
        let mut watcher = ScriptedWatcher::new([notify::UpdatePathsError::new(
            notify::Error::new(ErrorKind::MaxFilesWatch),
            None,
            Vec::new(),
        )]);
        let update = apply_watch_updates(&mut watcher, &[], &[(PathBuf::from("/a1"), id(1))]);
        assert!(update.removed.is_empty());
        assert!(update.added.is_empty());
        assert!(update.hit_watch_limit);
    }

    fn scratch_upgrader(dir: &Path) -> Arc<Upgrader> {
        let lock = crate::lock::InstanceLock::acquire(&dir.join("lock")).unwrap();
        Arc::new(Upgrader::new(lock))
    }

    #[test]
    fn replaced_root_hitting_unknown_origin_watch_limit_suppresses_unwatched_check() {
        let scratch = Scratch::new();
        let root = scratch.mkdir("root");
        let temp_home = scratch.mkdir("home");
        let settings_files = Arc::new(crate::settings::files::SettingsFiles::new(
            temp_home.join("steady.toml"),
            temp_home.join("secrets.toml"),
            crate::settings::registry(),
        ));
        fs::write(
            temp_home.join("steady.toml"),
            format!("[[projects.roots]]\npath = {:?}\ndepth = 1\n", root),
        )
        .unwrap();
        let settings_watcher =
            crate::settings::watch::Watcher::start(Arc::clone(&settings_files), |_| ()).unwrap();
        let profiles = ProfileSource {
            settings: settings_watcher.settings().clone(),
            files: Arc::clone(&settings_files),
            variables: Arc::new(|_| None),
        };
        let database = Arc::new(
            Database::open(
                &temp_home.join("db.sqlite"),
                &temp_home.join("progress"),
                crate::database::MIGRATIONS,
                stead_protocol::Timestamp::from_unix_millis(1_700_000_000_000).unwrap(),
                |_| (),
            )
            .unwrap(),
        );
        let clock: Clock =
            Arc::new(|| stead_protocol::Timestamp::from_unix_millis(1_700_000_000_000).unwrap());
        let watcher = ScriptedWatcher::new([notify::UpdatePathsError::new(
            notify::Error::new(ErrorKind::MaxFilesWatch),
            None,
            vec![PathOp::unwatch(&root), PathOp::watch_non_recursive(&root)],
        )]);
        let mut state = WatchState::new(
            watcher,
            database,
            clock,
            profiles,
            settings_watcher.reloader(),
            Arc::default(),
            scratch_upgrader(&temp_home),
        );
        // Seed `active_watches` with a stale `DirIdentity` for `root` so the real directory on
        // disk looks replaced while `origin: None` with non-empty `remaining` leaves the old
        // identity in `active_watches`.
        let stale_id = DirIdentity { dev: 0, ino: 0 };
        state.active_watches.insert(root.clone(), stale_id);
        let mut found = ScanWithDepths::default();
        found.record_watch_dir(root, ROOT_DEPTH);
        let desired_ids = collect_desired_ids(&found.scan.watch_dirs);
        state.sync_watches(&found, &desired_ids, false, &BTreeSet::new());

        assert!(state.watch_limit_saturation.is_some());
        assert!(
            !state.has_unwatched_existing_root(),
            "replaced root with mismatched identity must be suppressed after MaxFilesWatch"
        );
    }

    #[test]
    fn saturated_shallow_path_failing_non_limit_error_is_not_retried_on_every_sync() {
        let scratch = Scratch::new();
        let root = scratch.mkdir("aaa");
        let s00 = scratch.mkdir("aaa/s00");
        let s00_x = scratch.mkdir("aaa/s00/x");
        let s01 = scratch.mkdir("aaa/s01");
        let s01_y = scratch.mkdir("aaa/s01/y");
        let temp_home = scratch.mkdir("home");
        let settings_files = Arc::new(crate::settings::files::SettingsFiles::new(
            temp_home.join("steady.toml"),
            temp_home.join("secrets.toml"),
            crate::settings::registry(),
        ));
        fs::write(
            temp_home.join("steady.toml"),
            format!("[[projects.roots]]\npath = {:?}\ndepth = 2\n", root),
        )
        .unwrap();
        let settings_watcher =
            crate::settings::watch::Watcher::start(Arc::clone(&settings_files), |_| ()).unwrap();
        let profiles = ProfileSource {
            settings: settings_watcher.settings().clone(),
            files: Arc::clone(&settings_files),
            variables: Arc::new(|_| None),
        };
        let database = Arc::new(
            Database::open(
                &temp_home.join("db.sqlite"),
                &temp_home.join("progress"),
                crate::database::MIGRATIONS,
                stead_protocol::Timestamp::from_unix_millis(1_700_000_000_000).unwrap(),
                |_| (),
            )
            .unwrap(),
        );
        let clock: Clock =
            Arc::new(|| stead_protocol::Timestamp::from_unix_millis(1_700_000_000_000).unwrap());

        // Startup installs `aaa`, `s00`, `s01`, `s00/x`, and hits MaxFilesWatch on `s01/y`.
        let err_startup = notify::UpdatePathsError::new(
            notify::Error::new(ErrorKind::MaxFilesWatch),
            Some(PathOp::watch_non_recursive(&s01_y)),
            Vec::new(),
        );
        let watcher = ScriptedWatcher::new([err_startup]);
        let mut state = WatchState::new(
            watcher,
            database,
            clock,
            profiles,
            settings_watcher.reloader(),
            Arc::default(),
            scratch_upgrader(&temp_home),
        );
        state.sync(false, &BTreeSet::new()).unwrap();
        assert_eq!(state.watcher.batches.len(), 1);
        assert!(state.active_watches.contains_key(&s00_x));

        // Now create a depth-1 dir `aaa/denied` that fails with a non-limit error (e.g.
        // permission denied) while `s01/y` still hits MaxFilesWatch.
        let denied = scratch.mkdir("aaa/denied");
        state
            .watcher
            .errors
            .push_back(notify::UpdatePathsError::new(
                notify::Error::generic("permission denied"),
                Some(PathOp::watch_non_recursive(&denied)),
                vec![
                    PathOp::watch_non_recursive(&s00),
                    PathOp::watch_non_recursive(&s01),
                    PathOp::watch_non_recursive(&s00_x),
                    PathOp::watch_non_recursive(&s01_y),
                ],
            ));
        state
            .watcher
            .errors
            .push_back(notify::UpdatePathsError::new(
                notify::Error::new(ErrorKind::MaxFilesWatch),
                Some(PathOp::watch_non_recursive(&s01_y)),
                Vec::new(),
            ));
        state.sync(false, &BTreeSet::new()).unwrap();
        assert!(
            !state.active_watches.contains_key(&denied),
            "denied dir must remain unwatched"
        );
        let batches_after_attempt = state.watcher.batches.len();
        assert!(
            batches_after_attempt > 1,
            "new shallow dir must trigger a retry while saturated"
        );

        // Subsequent sync with no changes must NOT rebuild or retry `aaa/denied` again.
        state.sync(false, &BTreeSet::new()).unwrap();
        assert_eq!(
            state.watcher.batches.len(),
            batches_after_attempt,
            "already-tried shallow path failing a non-limit error must not loop rebuilds"
        );
    }

    #[test]
    fn rescan_after_saturated_commit_rebuilds_for_newly_created_shallow_dir() {
        let scratch = Scratch::new();
        let root = scratch.mkdir("aaa");
        let s00 = scratch.mkdir("aaa/s00");
        let s00_x = scratch.mkdir("aaa/s00/x");
        let s01 = scratch.mkdir("aaa/s01");
        let s01_y = scratch.mkdir("aaa/s01/y");
        let new_shallow = root.join("new");
        let temp_home = scratch.mkdir("home");
        let settings_files = Arc::new(crate::settings::files::SettingsFiles::new(
            temp_home.join("steady.toml"),
            temp_home.join("secrets.toml"),
            crate::settings::registry(),
        ));
        fs::write(
            temp_home.join("steady.toml"),
            format!("[[projects.roots]]\npath = {:?}\ndepth = 2\n", root),
        )
        .unwrap();
        let settings_watcher =
            crate::settings::watch::Watcher::start(Arc::clone(&settings_files), |_| ()).unwrap();
        let profiles = ProfileSource {
            settings: settings_watcher.settings().clone(),
            files: Arc::clone(&settings_files),
            variables: Arc::new(|_| None),
        };
        let database = Arc::new(
            Database::open(
                &temp_home.join("db.sqlite"),
                &temp_home.join("progress"),
                crate::database::MIGRATIONS,
                stead_protocol::Timestamp::from_unix_millis(1_700_000_000_000).unwrap(),
                |_| (),
            )
            .unwrap(),
        );
        let clock: Clock =
            Arc::new(|| stead_protocol::Timestamp::from_unix_millis(1_700_000_000_000).unwrap());

        struct RaceWatcher {
            create_on_first_call: Option<PathBuf>,
            limit: usize,
            active: BTreeSet<PathBuf>,
            calls: usize,
        }

        impl Watcher for RaceWatcher {
            fn new<F: notify::EventHandler>(_: F, _: notify::Config) -> notify::Result<Self> {
                unreachable!()
            }
            fn watch(&mut self, _: &Path, _: notify::RecursiveMode) -> notify::Result<()> {
                unreachable!()
            }
            fn unwatch(&mut self, _: &Path) -> notify::Result<()> {
                unreachable!()
            }
            fn update_paths(
                &mut self,
                ops: Vec<PathOp>,
            ) -> std::result::Result<(), notify::UpdatePathsError> {
                self.calls += 1;
                if let Some(dir) = self.create_on_first_call.take() {
                    fs::create_dir_all(&dir).unwrap();
                }
                let mut iter = ops.into_iter();
                while let Some(op) = iter.next() {
                    match &op {
                        PathOp::Unwatch(path) => {
                            self.active.remove(path);
                        }
                        PathOp::Watch(path, _) => {
                            if !self.active.contains(path) && self.active.len() >= self.limit {
                                let remaining = iter.collect();
                                return Err(notify::UpdatePathsError::new(
                                    notify::Error::new(ErrorKind::MaxFilesWatch),
                                    Some(op),
                                    remaining,
                                ));
                            }
                            self.active.insert(path.clone());
                        }
                        _ => unreachable!(),
                    }
                }
                Ok(())
            }
            fn kind() -> notify::WatcherKind {
                notify::WatcherKind::NullWatcher
            }
        }

        let watcher = RaceWatcher {
            create_on_first_call: Some(new_shallow.clone()),
            limit: 4,
            active: BTreeSet::new(),
            calls: 0,
        };
        let mut state = WatchState::new(
            watcher,
            database,
            clock,
            profiles,
            settings_watcher.reloader(),
            Arc::default(),
            scratch_upgrader(&temp_home),
        );
        state.sync(false, &BTreeSet::new()).unwrap();

        let new_shallow = fs::canonicalize(&new_shallow).unwrap();
        assert_eq!(
            state.watcher.active,
            BTreeSet::from([root, new_shallow, s00, s01]),
            "re-scan after saturated commit must displace depth-2 s00/x with new depth-1 dir"
        );
        assert!(!state.watcher.active.contains(&s00_x));
        assert!(!state.watcher.active.contains(&s01_y));
        assert_eq!(state.watcher.calls, 2);
    }

    fn test_watch_state<W: Watcher>(
        scratch: &Scratch,
        settings_toml: &str,
        watcher: W,
    ) -> (WatchState<W>, crate::settings::watch::Watcher) {
        let temp_home = scratch.mkdir("home");
        let settings_files = Arc::new(crate::settings::files::SettingsFiles::new(
            temp_home.join("steady.toml"),
            temp_home.join("secrets.toml"),
            crate::settings::registry(),
        ));
        fs::write(temp_home.join("steady.toml"), settings_toml).unwrap();
        let settings_watcher =
            crate::settings::watch::Watcher::start(Arc::clone(&settings_files), |_| ()).unwrap();
        let profiles = ProfileSource {
            settings: settings_watcher.settings().clone(),
            files: Arc::clone(&settings_files),
            variables: Arc::new(|_| None),
        };
        let database = Arc::new(
            Database::open(
                &temp_home.join("db.sqlite"),
                &temp_home.join("progress"),
                crate::database::MIGRATIONS,
                stead_protocol::Timestamp::from_unix_millis(1_700_000_000_000).unwrap(),
                |_| (),
            )
            .unwrap(),
        );
        let clock: Clock =
            Arc::new(|| stead_protocol::Timestamp::from_unix_millis(1_700_000_000_000).unwrap());
        let state = WatchState::new(
            watcher,
            database,
            clock,
            profiles,
            settings_watcher.reloader(),
            Arc::default(),
            scratch_upgrader(&temp_home),
        );
        (state, settings_watcher)
    }

    #[test]
    fn failed_root_skips_followup_scan_and_prunes_when_removed() {
        let scratch = Scratch::new();
        let ok_root = scratch.mkdir("ok");
        let denied_root = scratch.mkdir("denied");
        let settings_toml = format!(
            "[[projects.roots]]\npath = {:?}\ndepth = 1\n\n[[projects.roots]]\npath = {:?}\ndepth = 1\n",
            ok_root, denied_root
        );
        let (mut state, _settings_watcher) = test_watch_state(
            &scratch,
            &settings_toml,
            ScriptedWatcher::new([notify::UpdatePathsError::new(
                notify::Error::io(std::io::Error::from(std::io::ErrorKind::PermissionDenied)),
                Some(PathOp::watch_non_recursive(&denied_root)),
                vec![PathOp::watch_non_recursive(&ok_root)],
            )]),
        );

        // `ok_root` succeeds while `denied_root` fails in the same batch; the follow-up MAX_DEPTH
        // rescan triggered by `ok_root` must not retry `denied_root`.
        state.sync(false, &BTreeSet::new()).unwrap();
        assert!(state.active_watches.contains_key(&ok_root));
        assert!(!state.active_watches.contains_key(&denied_root));
        assert!(state.failed_watches.contains_key(&denied_root));
        assert_eq!(state.watcher.batches.len(), 2);
        assert!(!state.has_unwatched_existing_root());

        // An unrelated non-rebuild sync must not retry `denied_root`.
        state.sync(false, &BTreeSet::new()).unwrap();
        assert_eq!(state.watcher.batches.len(), 2);

        // Explicit rebuild (as on RescanRequired) retries `denied_root` and clears it on success.
        state.sync(true, &BTreeSet::new()).unwrap();
        assert_eq!(state.watcher.batches.len(), 3);
        assert!(state.active_watches.contains_key(&denied_root));
        assert!(state.failed_watches.is_empty());

        // When a failed root disappears from disk, the next sync prunes it from `failed_watches`.
        state.active_watches.remove(&denied_root);
        state
            .watcher
            .errors
            .push_back(notify::UpdatePathsError::new(
                notify::Error::io(std::io::Error::from(std::io::ErrorKind::PermissionDenied)),
                Some(PathOp::watch_non_recursive(&denied_root)),
                Vec::new(),
            ));
        state.sync(false, &BTreeSet::new()).unwrap();
        assert!(state.failed_watches.contains_key(&denied_root));
        fs::remove_dir(&denied_root).unwrap();
        state.sync(false, &BTreeSet::new()).unwrap();
        assert!(!state.failed_watches.contains_key(&denied_root));
    }

    #[test]
    fn non_limit_failed_shallow_dir_does_not_trigger_priority_rebuild_on_watch_limit() {
        use std::os::unix::fs::PermissionsExt;

        let scratch = Scratch::new();
        let root = scratch.mkdir("aaa");
        let denied = scratch.mkdir("aaa/denied");
        fs::set_permissions(&denied, fs::Permissions::from_mode(0o700)).unwrap();
        let s00 = scratch.mkdir("aaa/s00");
        let s00_x = scratch.mkdir("aaa/s00/x");
        let s01 = scratch.mkdir("aaa/s01");
        let s01_y = scratch.mkdir("aaa/s01/y");
        let settings_toml = format!("[[projects.roots]]\npath = {:?}\ndepth = 2\n", root);
        let (mut state, _settings_watcher) = test_watch_state(
            &scratch,
            &settings_toml,
            ScriptedWatcher::new([
                notify::UpdatePathsError::new(
                    notify::Error::io(std::io::Error::from(std::io::ErrorKind::PermissionDenied)),
                    Some(PathOp::watch_non_recursive(&denied)),
                    vec![
                        PathOp::watch_non_recursive(&s00),
                        PathOp::watch_non_recursive(&s01),
                        PathOp::watch_non_recursive(&s00_x),
                        PathOp::watch_non_recursive(&s01_y),
                    ],
                ),
                notify::UpdatePathsError::new(
                    notify::Error::new(ErrorKind::MaxFilesWatch),
                    Some(PathOp::watch_non_recursive(&s01_y)),
                    Vec::new(),
                ),
            ]),
        );

        // `denied` fails with a non-limit error and then `s01/y` hits MaxFilesWatch in the same
        // batch while `s00/x` (depth 2) is active: `denied` must not trigger a priority rebuild,
        // and must stay out of `attempted_unwatched` so a later `chmod` can retry it.
        state.sync(false, &BTreeSet::new()).unwrap();
        assert_eq!(state.watcher.batches.len(), 2);
        assert!(state.failed_watches.contains_key(&denied));
        assert!(state.active_watches.contains_key(&s00_x));
        let sat = state.watch_limit_saturation.as_ref().unwrap();
        assert!(!sat.attempted_unwatched.contains_key(&denied));

        // Changing permissions on `denied` while saturated allows priority retry on the next sync.
        fs::set_permissions(&denied, fs::Permissions::from_mode(0o755)).unwrap();
        state.sync(false, &BTreeSet::new()).unwrap();
        assert!(state.active_watches.contains_key(&denied));
        assert!(!state.failed_watches.contains_key(&denied));
    }

    #[test]
    fn chmod_racing_with_failed_watch_update_is_not_cached_as_failed() {
        use std::os::unix::fs::PermissionsExt;

        struct ChmodOnFailWatcher {
            target: Option<PathBuf>,
        }

        impl Watcher for ChmodOnFailWatcher {
            fn new<F: notify::EventHandler>(_: F, _: notify::Config) -> notify::Result<Self> {
                unreachable!()
            }
            fn watch(&mut self, _: &Path, _: notify::RecursiveMode) -> notify::Result<()> {
                unreachable!()
            }
            fn unwatch(&mut self, _: &Path) -> notify::Result<()> {
                unreachable!()
            }
            fn update_paths(
                &mut self,
                ops: Vec<PathOp>,
            ) -> std::result::Result<(), notify::UpdatePathsError> {
                if let Some(target) = self.target.take() {
                    fs::set_permissions(&target, fs::Permissions::from_mode(0o755)).unwrap();
                    return Err(notify::UpdatePathsError::new(
                        notify::Error::io(std::io::Error::from(
                            std::io::ErrorKind::PermissionDenied,
                        )),
                        ops.into_iter().next(),
                        Vec::new(),
                    ));
                }
                Ok(())
            }
            fn kind() -> notify::WatcherKind {
                notify::WatcherKind::NullWatcher
            }
        }

        let scratch = Scratch::new();
        let root = scratch.mkdir("locked");
        fs::set_permissions(&root, fs::Permissions::from_mode(0o700)).unwrap();
        let settings_toml = format!("[[projects.roots]]\npath = {:?}\ndepth = 1\n", root);
        let (mut state, _settings_watcher) = test_watch_state(
            &scratch,
            &settings_toml,
            ChmodOnFailWatcher {
                target: Some(root.clone()),
            },
        );

        state.sync(false, &BTreeSet::new()).unwrap();
        assert!(!state.active_watches.contains_key(&root));
        assert!(!state.failed_watches.contains_key(&root));
        assert!(state.has_unwatched_existing_root());

        state.sync(false, &BTreeSet::new()).unwrap();
        assert!(state.active_watches.contains_key(&root));
        assert!(state.failed_watches.is_empty());
    }

    #[test]
    fn chmod_during_rebuild_hitting_watch_limit_does_not_trap_root_in_saturation() {
        use std::os::unix::fs::PermissionsExt;

        struct ChmodAndLimitWatcher {
            chmod_target: Option<PathBuf>,
            limit_path: PathBuf,
            fail_first_root: Option<PathBuf>,
        }

        impl Watcher for ChmodAndLimitWatcher {
            fn new<F: notify::EventHandler>(_: F, _: notify::Config) -> notify::Result<Self> {
                unreachable!()
            }
            fn watch(&mut self, _: &Path, _: notify::RecursiveMode) -> notify::Result<()> {
                unreachable!()
            }
            fn unwatch(&mut self, _: &Path) -> notify::Result<()> {
                unreachable!()
            }
            fn update_paths(
                &mut self,
                ops: Vec<PathOp>,
            ) -> std::result::Result<(), notify::UpdatePathsError> {
                let mut iter = ops.into_iter();
                while let Some(op) = iter.next() {
                    if let PathOp::Watch(path, _) = &op {
                        if self.fail_first_root.as_ref() == Some(path) {
                            self.fail_first_root = None;
                            if let Some(target) = self.chmod_target.take() {
                                fs::set_permissions(&target, fs::Permissions::from_mode(0o755))
                                    .unwrap();
                            }
                            return Err(notify::UpdatePathsError::new(
                                notify::Error::io(std::io::Error::from(
                                    std::io::ErrorKind::PermissionDenied,
                                )),
                                Some(op),
                                iter.collect(),
                            ));
                        }
                        if *path == self.limit_path {
                            if let Some(target) = self.chmod_target.take() {
                                fs::set_permissions(&target, fs::Permissions::from_mode(0o755))
                                    .unwrap();
                            }
                            return Err(notify::UpdatePathsError::new(
                                notify::Error::new(ErrorKind::MaxFilesWatch),
                                Some(op),
                                iter.collect(),
                            ));
                        }
                    }
                }
                Ok(())
            }
            fn kind() -> notify::WatcherKind {
                notify::WatcherKind::NullWatcher
            }
        }

        // Case (a): internal priority rebuild (`rebuild = true, retry_failed = false`) skips
        // `root_b` while `root_b` is `chmod 0755`'d before `root_a/s00/y` hits `MaxFilesWatch`.
        let scratch = Scratch::new();
        let root_a = scratch.mkdir("aaa");
        let s00 = scratch.mkdir("aaa/s00");
        let s00_x = scratch.mkdir("aaa/s00/x");
        let s00_y = scratch.mkdir("aaa/s00/y");
        let root_b = scratch.mkdir("bbb");
        fs::set_permissions(&root_b, fs::Permissions::from_mode(0o700)).unwrap();
        let settings_toml = format!(
            "[[projects.roots]]\npath = {:?}\ndepth = 2\n\n[[projects.roots]]\npath = {:?}\ndepth = 1\n",
            root_a, root_b
        );
        let (mut state, _settings_watcher) = test_watch_state(
            &scratch,
            &settings_toml,
            ChmodAndLimitWatcher {
                chmod_target: Some(root_b.clone()),
                limit_path: s00_y.clone(),
                fail_first_root: None,
            },
        );
        let root_b_sig = dir_signature(&root_b).unwrap();
        state
            .active_watches
            .insert(root_a.clone(), dir_identity(&root_a).unwrap());
        state
            .active_watches
            .insert(s00.clone(), dir_identity(&s00).unwrap());
        state
            .active_watches
            .insert(s00_x.clone(), dir_identity(&s00_x).unwrap());
        state.failed_watches.insert(root_b.clone(), root_b_sig);
        let _new_shallow = scratch.mkdir("aaa/new");
        let found = scan_roots_with_depths(
            &state
                .profiles
                .settings
                .current()
                .get::<ProjectRoots>()
                .roots,
            &state.profiles.variables,
        );
        let desired_ids = collect_desired_ids(&found.scan.watch_dirs);
        state.watch_limit_saturation = Some(WatchLimitSaturation {
            unwatched_roots: BTreeSet::new(),
            attempted_unwatched: BTreeMap::from([(s00_y.clone(), dir_identity(&s00_y).unwrap())]),
        });
        state.sync_watches(&found, &desired_ids, false, &BTreeSet::new());
        let sat = state.watch_limit_saturation.as_ref().unwrap();
        assert!(!sat.unwatched_roots.contains(&root_b));
        assert!(!sat.attempted_unwatched.contains_key(&root_b));
        assert!(state.has_unwatched_existing_root());
        assert!(state.has_untried_shallower_watch(&desired_ids, &found.watch_depths));

        // Case (b): external rebuild (`retry_failed = true`) fails `PermissionDenied` on `root_b`,
        // `chmod 0755 root_b` occurs before `s00_y` hits `MaxFilesWatch`.
        fs::set_permissions(&root_b, fs::Permissions::from_mode(0o700)).unwrap();
        state.watcher.chmod_target = Some(root_b.clone());
        state.watcher.fail_first_root = Some(root_b.clone());
        state.sync_watches(&found, &desired_ids, true, &BTreeSet::new());
        assert!(!state.failed_watches.contains_key(&root_b));
        let sat = state.watch_limit_saturation.as_ref().unwrap();
        assert!(!sat.unwatched_roots.contains(&root_b));
        assert!(!sat.attempted_unwatched.contains_key(&root_b));
        assert!(state.has_unwatched_existing_root());
        assert!(state.has_untried_shallower_watch(&desired_ids, &found.watch_depths));
    }

    #[test]
    fn changed_failed_root_is_pruned_before_non_add_retry_and_survives_revert() {
        use std::os::unix::fs::PermissionsExt;

        let scratch = Scratch::new();
        let locked = scratch.mkdir("locked");
        fs::set_permissions(&locked, fs::Permissions::from_mode(0o700)).unwrap();
        let settings_toml = format!("[[projects.roots]]\npath = {:?}\ndepth = 1\n", locked);
        let (mut state, _settings_watcher) = test_watch_state(
            &scratch,
            &settings_toml,
            ScriptedWatcher::new([
                notify::UpdatePathsError::new(
                    notify::Error::io(std::io::Error::from(std::io::ErrorKind::PermissionDenied)),
                    Some(PathOp::watch_non_recursive(&locked)),
                    Vec::new(),
                ),
                notify::UpdatePathsError::new(
                    notify::Error::new(ErrorKind::WatchStartFailed),
                    None,
                    Vec::new(),
                ),
            ]),
        );

        // Initial non-limit failure caches `0o700`.
        state.sync(false, &BTreeSet::new()).unwrap();
        assert!(state.failed_watches.contains_key(&locked));

        // Retry after `chmod 0o755` hits `origin: None`: stale `0o700` entry must be pruned so
        // reverting to `0o700` does not permanently suppress `locked`.
        fs::set_permissions(&locked, fs::Permissions::from_mode(0o755)).unwrap();
        state.sync(false, &BTreeSet::new()).unwrap();
        assert!(!state.failed_watches.contains_key(&locked));
        fs::set_permissions(&locked, fs::Permissions::from_mode(0o700)).unwrap();
        assert!(state.has_unwatched_existing_root());

        // Re-cache `0o700`, then retry after `chmod 0o755` hitting `MaxFilesWatch`: stale `0o700`
        // entry must be pruned so reverting to `0o700` and clearing saturation retries `locked`.
        state
            .watcher
            .errors
            .push_back(notify::UpdatePathsError::new(
                notify::Error::io(std::io::Error::from(std::io::ErrorKind::PermissionDenied)),
                Some(PathOp::watch_non_recursive(&locked)),
                Vec::new(),
            ));
        state
            .watcher
            .errors
            .push_back(notify::UpdatePathsError::new(
                notify::Error::new(ErrorKind::MaxFilesWatch),
                Some(PathOp::watch_non_recursive(&locked)),
                Vec::new(),
            ));
        state.sync(false, &BTreeSet::new()).unwrap();
        assert!(state.failed_watches.contains_key(&locked));
        fs::set_permissions(&locked, fs::Permissions::from_mode(0o755)).unwrap();
        state.sync(false, &BTreeSet::new()).unwrap();
        assert!(!state.failed_watches.contains_key(&locked));
        assert!(
            state
                .watch_limit_saturation
                .as_ref()
                .unwrap()
                .unwatched_roots
                .contains(&locked)
        );
        fs::set_permissions(&locked, fs::Permissions::from_mode(0o700)).unwrap();
        state.clear_watch_limit_saturation();
        assert!(state.has_unwatched_existing_root());

        // Re-cache `0o700`, then retry due to `stale_paths` hitting `origin: None`: stale entry
        // must be pruned before `apply_watch_updates`.
        state
            .watcher
            .errors
            .push_back(notify::UpdatePathsError::new(
                notify::Error::io(std::io::Error::from(std::io::ErrorKind::PermissionDenied)),
                Some(PathOp::watch_non_recursive(&locked)),
                Vec::new(),
            ));
        state
            .watcher
            .errors
            .push_back(notify::UpdatePathsError::new(
                notify::Error::new(ErrorKind::WatchStartFailed),
                None,
                Vec::new(),
            ));
        state.sync(false, &BTreeSet::new()).unwrap();
        assert!(state.failed_watches.contains_key(&locked));
        state
            .sync(false, &BTreeSet::from([locked.clone()]))
            .unwrap();
        assert!(!state.failed_watches.contains_key(&locked));
    }

    #[test]
    fn vanished_root_failing_path_not_found_is_not_cached_in_failed_watches() {
        struct RemoveOnWatchWatcher {
            remove_target: Option<PathBuf>,
            always_path_not_found: bool,
        }

        impl Watcher for RemoveOnWatchWatcher {
            fn new<F: notify::EventHandler>(_: F, _: notify::Config) -> notify::Result<Self> {
                unreachable!()
            }
            fn watch(&mut self, _: &Path, _: notify::RecursiveMode) -> notify::Result<()> {
                unreachable!()
            }
            fn unwatch(&mut self, _: &Path) -> notify::Result<()> {
                unreachable!()
            }
            fn update_paths(
                &mut self,
                ops: Vec<PathOp>,
            ) -> std::result::Result<(), notify::UpdatePathsError> {
                if let Some(target) = self.remove_target.take() {
                    fs::remove_dir(&target).unwrap();
                    return Err(notify::UpdatePathsError::new(
                        notify::Error::path_not_found(),
                        ops.into_iter().next(),
                        Vec::new(),
                    ));
                }
                if self.always_path_not_found {
                    return Err(notify::UpdatePathsError::new(
                        notify::Error::path_not_found(),
                        ops.into_iter().next(),
                        Vec::new(),
                    ));
                }
                Ok(())
            }
            fn kind() -> notify::WatcherKind {
                notify::WatcherKind::NullWatcher
            }
        }

        let scratch = Scratch::new();
        let root = scratch.mkdir("ephemeral");
        let settings_toml = format!("[[projects.roots]]\npath = {:?}\ndepth = 1\n", root);
        let (mut state, _settings_watcher) = test_watch_state(
            &scratch,
            &settings_toml,
            RemoveOnWatchWatcher {
                remove_target: Some(root.clone()),
                always_path_not_found: false,
            },
        );

        // Directory disappears during `update_paths` and returns `PathNotFound`: must not cache
        // the vanished directory's `pre_add_sigs` entry.
        state.sync(false, &BTreeSet::new()).unwrap();
        assert!(!state.active_watches.contains_key(&root));
        assert!(!state.failed_watches.contains_key(&root));

        // Recreating the directory and syncing watches it cleanly.
        fs::create_dir(&root).unwrap();
        assert!(state.has_unwatched_existing_root());
        state.sync(false, &BTreeSet::new()).unwrap();
        assert!(state.active_watches.contains_key(&root));

        // By contrast, an unchanged existing directory returning `PathNotFound` (e.g. FSEvents
        // `path_to_cfstring_ref`) is still cached and suppressed.
        state.active_watches.remove(&root);
        state.watcher.always_path_not_found = true;
        state.sync(false, &BTreeSet::new()).unwrap();
        assert!(state.failed_watches.contains_key(&root));
        assert!(!state.has_unwatched_existing_root());
    }

    #[test]
    fn apply_watch_updates_handles_inconsistent_remaining_without_panicking() {
        let r1 = PathBuf::from("/r1");
        let a1 = PathBuf::from("/a1");
        let mut watcher = ScriptedWatcher::new([notify::UpdatePathsError::new(
            notify::Error::generic("bad error"),
            Some(PathOp::unwatch(&r1)),
            vec![PathOp::unwatch(&r1), PathOp::watch_non_recursive(&a1)],
        )]);

        let update = apply_watch_updates(&mut watcher, std::slice::from_ref(&r1), &[(a1, id(1))]);

        assert!(update.removed.is_empty());
        assert!(update.added.is_empty());
        assert!(!update.hit_watch_limit);
        assert_eq!(watcher.batches.len(), 1);
    }
}
