//! The local-Environment welcome wizard: shown on first `stead` launch on a Device (when
//! `client-state.json` has `welcome_done: false`) and whenever `stead welcome` runs.
//!
//! Three steps, each skippable and re-runnable:
//! 1. Harnesses (`harness_list` and `profile_sign_in` in the full-screen Terminal View);
//! 2. Migration (`migration_run` dry-run and real run, one Harness at a time for live progress);
//! 3. Projects (`[[projects.roots]]` via `settings_edit` with live preview, directory picker via
//!    `project_add`, and clone via `project_clone`).

use std::collections::VecDeque;
use std::path::Path;

use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use serde_json::{Value as Json, json};
use stead_client::RequestId;
use stead_protocol::Timestamp;
use stead_protocol::harness::{HarnessBinary, HarnessInfo, HarnessProfileInfo};
use stead_protocol::migration::{MigrationSource, T3OverlayReport};
use stead_protocol::request::{ErrorCode, Outcome, RequestBody, ResponseBody};
use stead_protocol::settings::{SettingsEdit, SettingsScope};
use stead_protocol::terminal::TerminalId;

use super::index::TerminalState;
use super::settings::later;
use super::{App, ConnectionState, Effect, Exit, Memory};
use crate::cli::MIGRATION_HARNESSES;
use crate::keymap::{Action, Context, Resolution};
use crate::tui::expand_home;

/// How long after `prefix x` closes a sign-in Terminal the wizard waits for its index record to
/// end before re-reading `harness_list` anyway.
const SIGN_IN_SETTLE_MS: i64 = 2_000;

/// How long to wait after the last Root path edit before scanning the filesystem for preview.
const ROOT_PREVIEW_DEBOUNCE_MS: i64 = 200;

/// Maximum directory depth allowed for a Project root.
const MAX_ROOT_DEPTH: u8 = 3;

/// One subdirectory entry returned by [`Effect::ListDirectories`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DirEntry {
    /// Entry file name.
    pub name: String,
    /// Full absolute path to the directory.
    pub path: String,
    /// Whether this directory directly contains a `.git` directory or file.
    pub is_git_repo: bool,
}

/// Which step of the welcome wizard is currently shown.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum WelcomeStep {
    /// Step 1: discover installed Harnesses and optionally sign in.
    #[default]
    Harnesses,
    /// Step 2: dry-run and optionally migrate local Harness sessions.
    Migration,
    /// Step 3: add Project roots, add existing git repos, or clone repos.
    Projects,
}

impl WelcomeStep {
    pub(crate) const ALL: [Self; 3] = [Self::Harnesses, Self::Migration, Self::Projects];

    pub(crate) fn number(self) -> usize {
        self as usize + 1
    }

    pub(crate) fn title(self) -> &'static str {
        match self {
            Self::Harnesses => "Harnesses",
            Self::Migration => "Migration",
            Self::Projects => "Projects",
        }
    }
}

/// Status of one Harness row during Step 2 (Migration).
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum MigrationPhase {
    Pending,
    Scanning,
    Ready,
    Migrating,
    Done,
    Failed { message: String, from_dry_run: bool },
}

/// State of one Harness in Step 2 (Migration).
#[derive(Clone, Debug)]
pub(crate) struct HarnessMigration {
    pub(crate) id: &'static str,
    pub(crate) label: &'static str,
    pub(crate) selected: bool,
    pub(crate) phase: MigrationPhase,
    pub(crate) dry_run: Option<Vec<MigrationSource>>,
    pub(crate) result: Option<Vec<MigrationSource>>,
}

impl HarnessMigration {
    pub(crate) fn display_sources(&self) -> Option<&[MigrationSource]> {
        match self.phase {
            MigrationPhase::Done
            | MigrationPhase::Failed {
                from_dry_run: false,
                ..
            } => self.result.as_deref(),
            MigrationPhase::Failed {
                from_dry_run: true, ..
            }
            | MigrationPhase::Pending
            | MigrationPhase::Scanning
            | MigrationPhase::Ready
            | MigrationPhase::Migrating => self.dry_run.as_deref(),
        }
    }

    pub(crate) fn totals(&self) -> SourceTotals {
        SourceTotals::of(self.display_sources().unwrap_or(&[]))
    }

    pub(crate) fn has_anything(&self) -> bool {
        let Some(sources) = self.dry_run.as_deref() else {
            return false;
        };
        sources.iter().any(|source| {
            source.failed.is_none()
                && (source.sessions > 0
                    || source.new_threads > 0
                    || source.new_projects > 0
                    || source.records_appended > 0
                    || !source.flagged.is_empty()
                    || !source.missing_content.is_empty())
        })
    }
}

fn source_failures(sources: &[MigrationSource]) -> Option<String> {
    let mut any_failed = false;
    let mut errors = Vec::new();
    for source in sources {
        if let Some(reason) = &source.failed {
            any_failed = true;
            let trimmed = reason.trim();
            if !trimmed.is_empty() && !errors.contains(&trimmed) {
                errors.push(trimmed);
            }
        }
    }
    if !errors.is_empty() {
        Some(errors.join("; "))
    } else if any_failed {
        Some("failed".to_owned())
    } else {
        None
    }
}

fn phase_from_dry_run(dry_run: Option<&[MigrationSource]>) -> MigrationPhase {
    match dry_run {
        Some(sources) => match source_failures(sources) {
            Some(message) => MigrationPhase::Failed {
                message,
                from_dry_run: true,
            },
            None => MigrationPhase::Ready,
        },
        None => MigrationPhase::Pending,
    }
}

/// Summed counts across one or more [`MigrationSource`] reports.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct SourceTotals {
    pub(crate) sessions: u64,
    pub(crate) new_threads: u64,
    pub(crate) new_projects: u64,
    pub(crate) records_appended: u64,
    pub(crate) duplicates_collapsed: u64,
    pub(crate) being_written: u64,
    pub(crate) empty: u64,
    pub(crate) flagged: usize,
    pub(crate) skipped: usize,
    pub(crate) missing_content: usize,
}

impl SourceTotals {
    fn of(sources: &[MigrationSource]) -> Self {
        let mut totals = Self::default();
        for source in sources {
            if source.failed.is_some() {
                continue;
            }
            totals.sessions += source.sessions;
            totals.new_threads += source.new_threads;
            totals.new_projects += source.new_projects;
            totals.records_appended += source.records_appended;
            totals.duplicates_collapsed += source.duplicates_collapsed;
            totals.being_written += source.being_written;
            totals.empty += source.empty;
            totals.flagged += source.flagged.len();
            totals.skipped += source.skipped.len();
            totals.missing_content += source.missing_content.len();
        }
        totals
    }

    pub(crate) fn is_empty(self) -> bool {
        self.sessions == 0
            && self.new_threads == 0
            && self.new_projects == 0
            && self.records_appended == 0
            && self.duplicates_collapsed == 0
            && self.being_written == 0
            && self.empty == 0
            && self.flagged == 0
            && self.skipped == 0
            && self.missing_content == 0
    }

    pub(crate) fn has_extra(self) -> bool {
        self.being_written > 0
            || self.empty > 0
            || self.skipped > 0
            || self.missing_content > 0
            || self.flagged > 0
    }

    pub(crate) fn add(&mut self, other: Self) {
        self.sessions += other.sessions;
        self.new_threads += other.new_threads;
        self.new_projects += other.new_projects;
        self.records_appended += other.records_appended;
        self.duplicates_collapsed += other.duplicates_collapsed;
        self.being_written += other.being_written;
        self.empty += other.empty;
        self.flagged += other.flagged;
        self.skipped += other.skipped;
        self.missing_content += other.missing_content;
    }
}

/// Overall queue state for Step 2 (Migration).
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum MigrationMode {
    Idle,
    DryRunning {
        queue: VecDeque<usize>,
        active: Option<usize>,
        done: usize,
        total: usize,
    },
    Running {
        queue: VecDeque<usize>,
        active: Option<usize>,
        done: usize,
        total: usize,
        failed: usize,
    },
    Finished {
        failed: usize,
    },
}

/// Active sub-section in Step 3 (Projects).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum ProjectSection {
    #[default]
    RootPath,
    RootDepth,
    BrowseRepos,
    CloneSource,
}

impl ProjectSection {
    const ALL: [Self; 4] = [
        Self::RootPath,
        Self::RootDepth,
        Self::BrowseRepos,
        Self::CloneSource,
    ];

    fn next(self) -> Self {
        let index = (self as usize + 1) % Self::ALL.len();
        Self::ALL[index]
    }
}

/// Live preview state for the Project root path and depth in Step 3.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum RootPreview {
    Empty,
    Scanning,
    Found(Vec<String>),
    Error(String),
}

/// State of the full-screen welcome wizard.
#[derive(Debug)]
pub(crate) struct Welcome {
    pub(crate) step: WelcomeStep,
    pub(crate) message: Option<(bool, String)>,
    next_fs_id: u64,

    // Step 1: Harnesses.
    pub(crate) harnesses_started: bool,
    pub(crate) harnesses_loading: bool,
    pub(crate) harnesses_error: Option<String>,
    pub(crate) harnesses: Vec<HarnessInfo>,
    pub(crate) harness_selected: usize,
    pub(crate) profile_choice: usize,
    sign_in_request: Option<RequestId>,
    signing_in: Option<TerminalId>,
    awaiting_terminal_end: Option<TerminalId>,
    harnesses_due: Option<Timestamp>,

    // Step 2: Migration.
    pub(crate) migration_started: bool,
    pub(crate) migration_selected: usize,
    pub(crate) t3_overlay_enabled: bool,
    pub(crate) t3_overlay: Option<T3OverlayReport>,
    pub(crate) migration_mode: MigrationMode,
    pub(crate) migrations: Vec<HarnessMigration>,
    migration_request: Option<(RequestId, usize, bool)>,

    // Step 3: Projects.
    pub(crate) projects_started: bool,
    pub(crate) project_section: ProjectSection,
    pub(crate) editing_input: bool,
    pub(crate) root_path: String,
    pub(crate) root_depth: u8,
    pub(crate) root_preview: RootPreview,
    default_root_scan_id: Option<u64>,
    root_scan_id: Option<u64>,
    root_preview_due: Option<Timestamp>,
    saving_root: Option<(Option<RequestId>, String, u8)>,
    pub(crate) saved_roots: Vec<(String, u8)>,
    pub(crate) browse_path: String,
    pub(crate) browse_entries: Vec<DirEntry>,
    pub(crate) browse_selected: usize,
    pub(crate) browse_loading: bool,
    pub(crate) browse_error: Option<String>,
    browse_scan_id: Option<u64>,
    pub(crate) clone_source: String,
    pub(crate) cloning: bool,
    adding_project: Option<RequestId>,
    cloning_project: Option<RequestId>,
    pub(crate) added_projects: Vec<String>,
    requested_settings_text: bool,
}

impl Default for Welcome {
    fn default() -> Self {
        let migrations = MIGRATION_HARNESSES
            .into_iter()
            .map(|id| HarnessMigration {
                id,
                label: harness_label(id),
                selected: false,
                phase: MigrationPhase::Pending,
                dry_run: None,
                result: None,
            })
            .collect();
        Self {
            step: WelcomeStep::Harnesses,
            message: None,
            next_fs_id: 1,
            harnesses_started: false,
            harnesses_loading: false,
            harnesses_error: None,
            harnesses: Vec::new(),
            harness_selected: 0,
            profile_choice: 0,
            sign_in_request: None,
            signing_in: None,
            awaiting_terminal_end: None,
            harnesses_due: None,
            migration_started: false,
            migration_selected: 0,
            t3_overlay_enabled: true,
            t3_overlay: None,
            migration_mode: MigrationMode::Idle,
            migrations,
            migration_request: None,
            projects_started: false,
            project_section: ProjectSection::RootPath,
            editing_input: false,
            root_path: String::new(),
            root_depth: 1,
            root_preview: RootPreview::Empty,
            default_root_scan_id: None,
            root_scan_id: None,
            root_preview_due: None,
            saving_root: None,
            saved_roots: Vec::new(),
            browse_path: String::new(),
            browse_entries: Vec::new(),
            browse_selected: 0,
            browse_loading: false,
            browse_error: None,
            browse_scan_id: None,
            clone_source: String::new(),
            cloning: false,
            adding_project: None,
            cloning_project: None,
            added_projects: Vec::new(),
            requested_settings_text: false,
        }
    }
}

impl Welcome {
    fn alloc_fs_id(&mut self) -> u64 {
        let id = self.next_fs_id;
        self.next_fs_id += 1;
        id
    }

    pub(crate) fn sorted_harnesses(&self) -> Vec<&HarnessInfo> {
        let found = self
            .harnesses
            .iter()
            .filter(|h| matches!(h.binary, HarnessBinary::Found { .. }));
        let missing = self
            .harnesses
            .iter()
            .filter(|h| matches!(h.binary, HarnessBinary::Missing { .. }));
        found.chain(missing).collect()
    }

    pub(crate) fn selected_harness(&self) -> Option<&HarnessInfo> {
        let sorted = self.sorted_harnesses();
        sorted.get(self.harness_selected).copied()
    }

    pub(crate) fn selected_profile<'a>(
        &self,
        harness: &'a HarnessInfo,
    ) -> Option<&'a HarnessProfileInfo> {
        if harness.profiles.is_empty() {
            return None;
        }
        Some(&harness.profiles[self.profile_choice % harness.profiles.len()])
    }

    pub(crate) fn can_sign_in_selected(&self) -> bool {
        self.selected_harness().is_some_and(|harness| {
            harness.signs_in
                && self
                    .selected_profile(harness)
                    .is_some_and(|profile| matches!(profile.binary, HarnessBinary::Found { .. }))
        })
    }

    pub(crate) fn migration_totals(&self) -> SourceTotals {
        let mut total = SourceTotals::default();
        let results_only = matches!(
            self.migration_mode,
            MigrationMode::Running { .. } | MigrationMode::Finished { .. }
        );
        for item in &self.migrations {
            let sources = if results_only {
                item.result.as_deref()
            } else {
                item.display_sources()
            };
            total.add(SourceTotals::of(sources.unwrap_or(&[])));
        }
        total
    }

    fn set_info(&mut self, text: impl Into<String>) {
        self.message = Some((false, text.into()));
    }

    fn set_error(&mut self, text: impl Into<String>) {
        self.message = Some((true, text.into()));
    }

    fn sync_roots_from_json(&mut self, roots: &[Json]) {
        self.saved_roots = roots
            .iter()
            .filter_map(|entry| {
                let path = entry.get("path")?.as_str()?.to_owned();
                let depth = entry
                    .get("depth")
                    .and_then(Json::as_u64)
                    .and_then(|d| u8::try_from(d).ok())
                    .unwrap_or(1)
                    .clamp(1, MAX_ROOT_DEPTH);
                Some((path, depth))
            })
            .collect();
    }

    fn clear_input_error(&mut self) {
        if self.message.as_ref().is_some_and(|(is_err, _)| *is_err) {
            self.message = None;
        }
    }
}

fn harness_label(id: &str) -> &'static str {
    match id {
        "claude" => "Claude Code",
        "pi" => "pi",
        "agy" => "agy",
        "codex" => "Codex",
        "gemini" => "Gemini CLI",
        "opencode" => "opencode",
        "copilot" => "Copilot",
        _ => "Harness",
    }
}

fn parent_dir(path: &str) -> String {
    let trimmed = path.trim_end_matches('/');
    if trimmed.is_empty() {
        return "/".to_owned();
    }
    match trimmed.rsplit_once('/') {
        Some(("", _)) => "/".to_owned(),
        Some((parent, _)) => parent.to_owned(),
        None => "/".to_owned(),
    }
}

fn update_roots_array(existing: &[Json], path: &str, depth: u8) -> Json {
    let mut updated = existing.to_vec();
    let mut replaced = false;
    for entry in &mut updated {
        if entry.get("path").and_then(Json::as_str) == Some(path)
            && let Some(obj) = entry.as_object_mut()
        {
            obj.insert("depth".to_owned(), json!(depth));
            replaced = true;
        }
    }
    if !replaced {
        updated.push(json!({ "path": path, "depth": depth }));
    }
    Json::Array(updated)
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

/// Extracts the destination directory name for a valid `owner/repo` shorthand or git remote URL,
/// mirroring `stead-daemon`'s `git::parse_clone_source`.
fn clone_repo_name(raw: &str) -> Option<String> {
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

impl App {
    /// Opens the welcome wizard on startup when `open` is `true`.
    pub fn with_welcome(mut self, open: bool) -> Self {
        if open {
            self.welcome = Some(Welcome::default());
        }
        self
    }

    /// Opens the welcome wizard explicitly (used by `stead welcome`).
    pub fn open_welcome(&mut self) {
        self.welcome = Some(Welcome::default());
        self.changed = true;
    }

    /// Whether the welcome wizard is currently open.
    pub fn is_welcome_open(&self) -> bool {
        self.welcome.is_some()
    }

    /// Records the result of [`Effect::ScanProjectRoot`].
    pub fn project_root_scanned(
        &mut self,
        request_id: u64,
        path: String,
        depth: u8,
        result: Result<Vec<String>, String>,
    ) {
        let Some(welcome) = &mut self.welcome else {
            return;
        };
        if welcome.default_root_scan_id == Some(request_id) {
            welcome.default_root_scan_id = None;
            if welcome.root_path.is_empty()
                && let Ok(repos) = result
            {
                welcome.root_path = "~/Projects".to_owned();
                welcome.root_depth = depth;
                welcome.root_preview = RootPreview::Found(repos);
                self.changed = true;
            }
            return;
        }
        if welcome.root_scan_id == Some(request_id) {
            welcome.root_scan_id = None;
            if welcome.root_path.trim() == path && welcome.root_depth == depth {
                welcome.root_preview = match result {
                    Ok(repos) => RootPreview::Found(repos),
                    Err(err) => RootPreview::Error(err),
                };
                self.changed = true;
            }
        }
    }

    /// Records the result of [`Effect::ListDirectories`].
    pub fn directories_listed(
        &mut self,
        request_id: u64,
        path: String,
        result: Result<Vec<DirEntry>, String>,
    ) {
        let Some(welcome) = &mut self.welcome else {
            return;
        };
        if welcome.browse_scan_id != Some(request_id) {
            return;
        }
        welcome.browse_scan_id = None;
        welcome.browse_loading = false;
        match result {
            Ok(entries) => {
                welcome.browse_path = path;
                welcome.browse_entries = entries;
                welcome.browse_selected = 0;
                welcome.browse_error = None;
            }
            Err(err) => {
                welcome.browse_entries.clear();
                welcome.browse_selected = 0;
                welcome.browse_error = Some(err);
            }
        }
        self.changed = true;
    }

    /// Runs per-input synchronization for the welcome wizard while it is open.
    pub(super) fn sync_welcome(&mut self) -> Vec<Effect> {
        let Some(welcome) = &self.welcome else {
            return Vec::new();
        };
        if self.connection != ConnectionState::Connected {
            return Vec::new();
        }
        let step = welcome.step;
        match step {
            WelcomeStep::Harnesses => self.sync_welcome_harnesses(),
            WelcomeStep::Migration => self.sync_welcome_migration(),
            WelcomeStep::Projects => self.sync_welcome_projects(),
        }
    }

    fn sync_welcome_harnesses(&mut self) -> Vec<Effect> {
        let due_by_time = self
            .welcome
            .as_ref()
            .and_then(|w| w.harnesses_due)
            .is_some_and(|due| self.now.is_some_and(|now| now >= due));
        let Some(welcome) = &mut self.welcome else {
            return Vec::new();
        };
        let need_fetch = !welcome.harnesses_loading
            && welcome.signing_in.is_none()
            && welcome.awaiting_terminal_end.is_none()
            && (!welcome.harnesses_started || due_by_time);
        if !need_fetch {
            return Vec::new();
        }
        welcome.harnesses_started = true;
        welcome.harnesses_loading = true;
        welcome.harnesses_due = None;
        welcome.harnesses_error = None;
        self.settings.mark_harnesses_requested();
        self.changed = true;
        vec![Effect::Request(RequestBody::HarnessList)]
    }

    fn sync_welcome_migration(&mut self) -> Vec<Effect> {
        let should_start = self.welcome.as_mut().is_some_and(|w| {
            if !w.migration_started {
                w.migration_started = true;
                true
            } else {
                false
            }
        });
        if should_start {
            return self.start_migration_dry_run();
        }
        self.pump_migration_queue().into_iter().collect()
    }

    fn sync_welcome_projects(&mut self) -> Vec<Effect> {
        let Some(welcome) = &mut self.welcome else {
            return Vec::new();
        };
        let mut effects = Vec::new();
        if !welcome.projects_started {
            welcome.projects_started = true;
            if let Some(home) = &self.home {
                let id = welcome.alloc_fs_id();
                welcome.default_root_scan_id = Some(id);
                effects.push(Effect::ScanProjectRoot {
                    request_id: id,
                    path: format!("{home}/Projects"),
                    depth: 1,
                });
            }
            let start_dir = self.home.clone().unwrap_or_else(|| self.cwd.clone());
            let id = welcome.alloc_fs_id();
            welcome.browse_scan_id = Some(id);
            welcome.browse_loading = true;
            welcome.browse_path = start_dir.clone();
            effects.push(Effect::ListDirectories {
                request_id: id,
                path: start_dir,
            });
        }
        let need_text = self
            .welcome
            .as_ref()
            .is_some_and(|w| !w.requested_settings_text)
            && self.settings.steadys_revision().is_none()
            && !self.settings.is_steadys_text_in_flight();
        if need_text {
            if let Some(welcome) = &mut self.welcome {
                welcome.requested_settings_text = true;
            }
            self.settings.mark_steadys_text_requested();
            effects.push(Effect::Request(RequestBody::SettingsText));
        } else if let Some(roots) = self.settings.steadys_roots()
            && let Some(welcome) = &mut self.welcome
        {
            welcome.sync_roots_from_json(&roots);
        }
        let preview_due = self.welcome.as_ref().is_some_and(|w| {
            w.root_preview_due
                .is_some_and(|due| self.now.is_some_and(|now| now >= due))
                || (w.root_preview == RootPreview::Scanning
                    && w.root_scan_id.is_none()
                    && w.root_preview_due.is_none())
        });
        if preview_due && let Some(effect) = self.trigger_root_preview() {
            effects.push(effect);
        }
        effects
    }

    fn start_migration_dry_run(&mut self) -> Vec<Effect> {
        let Some(welcome) = &mut self.welcome else {
            return Vec::new();
        };
        if welcome.migration_request.is_some() {
            return Vec::new();
        }
        let total = welcome.migrations.len();
        let queue: VecDeque<usize> = (0..total).collect();
        for item in &mut welcome.migrations {
            item.phase = MigrationPhase::Pending;
            item.dry_run = None;
            item.result = None;
        }
        welcome.t3_overlay = None;
        welcome.message = None;
        welcome.migration_mode = MigrationMode::DryRunning {
            queue,
            active: None,
            done: 0,
            total,
        };
        self.changed = true;
        self.pump_migration_queue().into_iter().collect()
    }

    fn start_migration_run(&mut self) -> Vec<Effect> {
        let Some(welcome) = &mut self.welcome else {
            return Vec::new();
        };
        if welcome.migration_request.is_some() {
            return Vec::new();
        }
        let queue: VecDeque<usize> = welcome
            .migrations
            .iter()
            .enumerate()
            .filter_map(|(idx, item)| item.selected.then_some(idx))
            .collect();
        if queue.is_empty() {
            welcome.set_error("Select at least one Harness to migrate");
            return Vec::new();
        }
        let total = queue.len();
        for (idx, item) in welcome.migrations.iter_mut().enumerate() {
            item.result = None;
            item.phase = if queue.contains(&idx) {
                MigrationPhase::Pending
            } else {
                phase_from_dry_run(item.dry_run.as_deref())
            };
        }
        welcome.message = None;
        welcome.migration_mode = MigrationMode::Running {
            queue,
            active: None,
            done: 0,
            total,
            failed: 0,
        };
        self.changed = true;
        self.pump_migration_queue().into_iter().collect()
    }

    fn pump_migration_queue(&mut self) -> Option<Effect> {
        let welcome = self.welcome.as_mut()?;
        if welcome.migration_request.is_some() {
            return None;
        }
        let (next, dry_run) = match &mut welcome.migration_mode {
            MigrationMode::DryRunning {
                queue,
                active,
                done,
                total,
            } => {
                if active.is_some() {
                    return None;
                }
                let Some(next) = queue.pop_front() else {
                    *done = *total;
                    welcome.migration_mode = MigrationMode::Idle;
                    return None;
                };
                *active = Some(next);
                (next, true)
            }
            MigrationMode::Running {
                queue,
                active,
                done,
                total,
                failed,
            } => {
                if active.is_some() {
                    return None;
                }
                let Some(next) = queue.pop_front() else {
                    *done = *total;
                    let failed_count = *failed;
                    let total_count = *total;
                    welcome.migration_mode = MigrationMode::Finished {
                        failed: failed_count,
                    };
                    if failed_count == 0 {
                        welcome.set_info("Migration complete");
                    } else if failed_count == 1
                        && welcome.message.as_ref().is_some_and(|(is_err, _)| *is_err)
                    {
                        // Preserve the failing Harness's specific error banner.
                    } else {
                        welcome.set_error(format!(
                            "Migration finished with {failed_count}/{total_count} failed"
                        ));
                    }
                    return None;
                };
                *active = Some(next);
                (next, false)
            }
            MigrationMode::Idle | MigrationMode::Finished { .. } => return None,
        };
        let item = &mut welcome.migrations[next];
        item.phase = if dry_run {
            MigrationPhase::Scanning
        } else {
            MigrationPhase::Migrating
        };
        let harness = item.id.to_owned();
        let t3_overlay = welcome.t3_overlay_enabled;
        self.changed = true;
        Some(Effect::Request(RequestBody::MigrationRun {
            harnesses: vec![harness],
            t3_overlay,
            dry_run,
        }))
    }

    pub(super) fn welcome_requested(&mut self, id: RequestId, body: &RequestBody) {
        let Some(welcome) = &mut self.welcome else {
            return;
        };
        match body {
            RequestBody::ProfileSignIn { .. } => welcome.sign_in_request = Some(id),
            RequestBody::MigrationRun { dry_run, .. } => {
                let active = match &welcome.migration_mode {
                    MigrationMode::DryRunning { active, .. }
                    | MigrationMode::Running { active, .. } => *active,
                    _ => None,
                };
                if let Some(index) = active {
                    welcome.migration_request = Some((id, index, *dry_run));
                }
            }
            RequestBody::ProjectAdd { .. } => welcome.adding_project = Some(id),
            RequestBody::ProjectClone { .. } => welcome.cloning_project = Some(id),
            RequestBody::SettingsEdit { .. } => {
                if let Some((slot, ..)) = &mut welcome.saving_root
                    && slot.is_none()
                {
                    *slot = Some(id);
                }
            }
            _ => {}
        }
    }

    /// Handles responses exclusively owned by the welcome wizard, returning `Some(effects)` when
    /// consumed.
    pub(super) fn welcome_intercept_answer(
        &mut self,
        request_id: RequestId,
        body: &RequestBody,
        outcome: &Outcome,
    ) -> Option<Vec<Effect>> {
        let (is_sign_in, mig_match, save_match, is_add, is_clone) = {
            let welcome = self.welcome.as_ref()?;
            let is_sign_in = welcome.sign_in_request == Some(request_id)
                && matches!(body, RequestBody::ProfileSignIn { .. });
            let mig_match = welcome
                .migration_request
                .filter(|(mig_id, _, _)| *mig_id == request_id)
                .map(|(_, index, dry_run)| (index, dry_run));
            let save_match = welcome
                .saving_root
                .as_ref()
                .and_then(|(slot, path, depth)| {
                    (*slot == Some(request_id)).then(|| (path.clone(), *depth))
                });
            let is_add = welcome.adding_project == Some(request_id);
            let is_clone = welcome.cloning_project == Some(request_id);
            (is_sign_in, mig_match, save_match, is_add, is_clone)
        };
        if is_sign_in && let RequestBody::ProfileSignIn { profile } = body {
            if let Some(welcome) = &mut self.welcome {
                welcome.sign_in_request = None;
            }
            return Some(match outcome {
                Outcome::Result(ResponseBody::ProfileSignInStarted { terminal_id }) => {
                    if let Some(welcome) = &mut self.welcome {
                        welcome.signing_in = Some(terminal_id.clone());
                        welcome.message = None;
                    }
                    let title = format!("Sign in: {profile}");
                    self.open_full_screen_terminal(terminal_id.clone(), title)
                }
                Outcome::Error(error) => {
                    if let Some(welcome) = &mut self.welcome {
                        welcome.set_error(error.message.clone());
                    }
                    self.changed = true;
                    Vec::new()
                }
                Outcome::Result(_) => Vec::new(),
            });
        }
        if let Some((index, dry_run)) = mig_match {
            if let Some(welcome) = &mut self.welcome {
                welcome.migration_request = None;
            }
            return Some(self.welcome_migration_answered(index, dry_run, outcome));
        }
        if let Some((path, depth)) = save_match {
            if let Some(welcome) = &mut self.welcome {
                welcome.saving_root = None;
            }
            return Some(match outcome {
                Outcome::Result(ResponseBody::SettingsWritten { revision }) => {
                    self.settings.note_written_revision(revision.clone());
                    if let Some(welcome) = &mut self.welcome {
                        let existing = welcome
                            .saved_roots
                            .iter_mut()
                            .find(|(existing_path, _)| existing_path == &path);
                        if let Some((_, existing_depth)) = existing {
                            *existing_depth = depth;
                        } else {
                            welcome.saved_roots.push((path.clone(), depth));
                        }
                        welcome.set_info(format!("Saved Project root {path} (depth {depth})"));
                        welcome.requested_settings_text = true;
                    }
                    self.changed = true;
                    self.settings.mark_steadys_text_requested();
                    vec![Effect::Request(RequestBody::SettingsText)]
                }
                Outcome::Error(error) if error.code == ErrorCode::SettingsConflict => {
                    if let Some(welcome) = &mut self.welcome {
                        welcome
                            .set_error("steady.toml changed — reloaded; press Enter to save again");
                        welcome.requested_settings_text = true;
                    }
                    self.changed = true;
                    self.settings.mark_steadys_text_requested();
                    vec![Effect::Request(RequestBody::SettingsText)]
                }
                Outcome::Error(error) => {
                    if let Some(welcome) = &mut self.welcome {
                        welcome.set_error(error.message.clone());
                    }
                    self.changed = true;
                    Vec::new()
                }
                Outcome::Result(_) => Vec::new(),
            });
        }
        if is_add {
            let welcome = self.welcome.as_mut()?;
            welcome.adding_project = None;
            return Some(match outcome {
                Outcome::Result(ResponseBody::ProjectAdded { project }) => {
                    let label = project.title.as_deref().unwrap_or(&project.path).to_owned();
                    welcome.added_projects.push(project.path.clone());
                    welcome.set_info(format!("Added Project {label}"));
                    self.changed = true;
                    Vec::new()
                }
                Outcome::Error(error) => {
                    welcome.set_error(error.message.clone());
                    self.changed = true;
                    Vec::new()
                }
                Outcome::Result(_) => Vec::new(),
            });
        }
        if is_clone {
            let welcome = self.welcome.as_mut()?;
            welcome.cloning_project = None;
            welcome.cloning = false;
            return Some(match outcome {
                Outcome::Result(ResponseBody::ProjectCloned { project }) => {
                    let label = project.title.as_deref().unwrap_or(&project.path).to_owned();
                    welcome.added_projects.push(project.path.clone());
                    welcome.clone_source.clear();
                    welcome.editing_input = false;
                    welcome.set_info(format!("Cloned Project {label}"));
                    self.changed = true;
                    Vec::new()
                }
                Outcome::Error(error) => {
                    welcome.set_error(error.message.clone());
                    self.changed = true;
                    Vec::new()
                }
                Outcome::Result(_) => Vec::new(),
            });
        }
        None
    }

    fn welcome_migration_answered(
        &mut self,
        index: usize,
        dry_run: bool,
        outcome: &Outcome,
    ) -> Vec<Effect> {
        let mut stopped = false;
        {
            let Some(welcome) = &mut self.welcome else {
                return Vec::new();
            };
            match outcome {
                Outcome::Result(ResponseBody::MigrationRan { report, .. }) => {
                    // Keep Used over NotFound across per-Harness calls.
                    let replace_overlay = matches!(
                        (&welcome.t3_overlay, &report.overlay),
                        (None, _)
                            | (Some(T3OverlayReport::NotFound), _)
                            | (
                                Some(T3OverlayReport::Skipped { .. }),
                                T3OverlayReport::Used { .. }
                            )
                    );
                    if replace_overlay {
                        welcome.t3_overlay = Some(report.overlay.clone());
                    }
                    let failure = source_failures(&report.sources);
                    let label = {
                        let item = &mut welcome.migrations[index];
                        if dry_run {
                            item.dry_run = Some(report.sources.clone());
                            item.selected = item.has_anything();
                            item.phase = match failure.clone() {
                                Some(message) => MigrationPhase::Failed {
                                    message,
                                    from_dry_run: true,
                                },
                                None => MigrationPhase::Ready,
                            };
                        } else {
                            item.result = Some(report.sources.clone());
                            item.phase = match failure.clone() {
                                Some(message) => MigrationPhase::Failed {
                                    message,
                                    from_dry_run: false,
                                },
                                None => MigrationPhase::Done,
                            };
                        }
                        item.label
                    };
                    if let Some(err) = failure
                        && !dry_run
                    {
                        if let MigrationMode::Running { failed, .. } = &mut welcome.migration_mode {
                            *failed += 1;
                        }
                        welcome.set_error(format!("{label}: {err}"));
                    }
                }
                Outcome::Error(error) => {
                    let label = {
                        let item = &mut welcome.migrations[index];
                        item.phase = MigrationPhase::Failed {
                            message: error.message.clone(),
                            from_dry_run: dry_run,
                        };
                        item.label
                    };
                    if error.code == ErrorCode::MigrationStopped {
                        // Stop draining the queue so the user can retry once Steady is back.
                        welcome.migration_mode = MigrationMode::Idle;
                        welcome.set_error(format!(
                            "Steady is stopping — Migration paused ({})",
                            error.message
                        ));
                        stopped = true;
                    } else {
                        if let MigrationMode::Running { failed, .. } = &mut welcome.migration_mode {
                            *failed += 1;
                        }
                        welcome.set_error(format!("{label}: {}", error.message));
                    }
                }
                Outcome::Result(_) => {}
            }
            if !stopped {
                match &mut welcome.migration_mode {
                    MigrationMode::DryRunning { active, done, .. }
                    | MigrationMode::Running { active, done, .. } => {
                        *active = None;
                        *done += 1;
                    }
                    MigrationMode::Idle | MigrationMode::Finished { .. } => {}
                }
            }
        }
        self.changed = true;
        if stopped {
            return Vec::new();
        }
        self.pump_migration_queue().into_iter().collect()
    }

    /// Updates welcome state after `settings_answered` processes shared requests (`HarnessList`,
    /// `SettingsText`).
    pub(super) fn welcome_shared_answered(&mut self, body: &RequestBody, outcome: &Outcome) {
        let Some(welcome) = &mut self.welcome else {
            return;
        };
        match (body, outcome) {
            (
                RequestBody::HarnessList,
                Outcome::Result(ResponseBody::HarnessList { harnesses }),
            ) => {
                welcome.harnesses_loading = false;
                welcome.harnesses_error = None;
                welcome.harnesses = harnesses.clone();
                let count = welcome.harnesses.len();
                if count == 0 {
                    welcome.harness_selected = 0;
                } else {
                    welcome.harness_selected = welcome.harness_selected.min(count - 1);
                }
                welcome.profile_choice = 0;
                self.changed = true;
            }
            (RequestBody::HarnessList, Outcome::Error(error)) => {
                welcome.harnesses_loading = false;
                welcome.harnesses_error = Some(error.message.clone());
                self.changed = true;
            }
            (RequestBody::SettingsText, Outcome::Result(ResponseBody::SettingsText { .. })) => {
                welcome.requested_settings_text = false;
                if let Some(roots) = self.settings.steadys_roots() {
                    welcome.sync_roots_from_json(&roots);
                    self.changed = true;
                }
            }
            (RequestBody::SettingsText, Outcome::Error(error)) => {
                // Keep `requested_settings_text = true` so `sync_welcome_projects` does not retry
                // in a tight loop; explicit refresh (`r`), reconnect, or save clears/retries it.
                welcome.set_error(format!("Could not read steady.toml: {}", error.message));
                self.changed = true;
            }
            _ => {}
        }
    }

    /// Re-reads `harness_list` when the wizard's sign-in Terminal closes. After `prefix x`, waits
    /// until the Terminal's index record ends or disappears (or a short fallback timer elapses).
    pub(super) fn welcome_full_screen_closed(&mut self, terminal: &TerminalId) {
        let is_ours = self
            .welcome
            .as_mut()
            .is_some_and(|w| w.signing_in.take_if(|it| it == terminal).is_some());
        if !is_ours {
            return;
        }
        let still_running = self
            .index
            .terminal(terminal)
            .is_some_and(|record| !matches!(record.state, TerminalState::Ended(_)));
        let now = self.now;
        let Some(welcome) = &mut self.welcome else {
            return;
        };
        if still_running {
            welcome.awaiting_terminal_end = Some(terminal.clone());
            welcome.harnesses_due = later(now, SIGN_IN_SETTLE_MS);
        } else {
            welcome.awaiting_terminal_end = None;
            welcome.harnesses_due = now;
            if now.is_none() {
                welcome.harnesses_started = false;
            }
        }
        self.changed = true;
    }

    /// Checks whether a sign-in Terminal that closed via `prefix x` has now ended in the index.
    pub(super) fn welcome_index_changed(&mut self) -> Vec<Effect> {
        let ended = self
            .welcome
            .as_ref()
            .and_then(|w| w.awaiting_terminal_end.as_ref())
            .is_some_and(|id| {
                self.index
                    .terminal(id)
                    .is_none_or(|record| matches!(record.state, TerminalState::Ended(_)))
            });
        if ended {
            if let Some(welcome) = &mut self.welcome {
                welcome.awaiting_terminal_end = None;
                welcome.harnesses_due = self.now;
                if self.now.is_none() {
                    welcome.harnesses_started = false;
                }
            }
            return self.sync_welcome_harnesses();
        }
        Vec::new()
    }

    /// Allows Step 3 to fetch `SettingsText` again after reconnecting to Steady.
    pub(super) fn welcome_connected(&mut self) {
        if let Some(welcome) = &mut self.welcome {
            welcome.requested_settings_text = false;
        }
    }

    /// Expires the post-`prefix x` fallback timer if the index record never updated.
    pub(super) fn welcome_tick(&mut self) {
        let Some(now) = self.now else {
            return;
        };
        let expired = self.welcome.as_ref().is_some_and(|w| {
            w.awaiting_terminal_end.is_some() && w.harnesses_due.is_some_and(|due| now >= due)
        });
        if expired && let Some(welcome) = &mut self.welcome {
            welcome.awaiting_terminal_end = None;
        }
    }

    /// Handles a paste event while the welcome wizard is visible.
    pub(super) fn welcome_paste(&mut self, text: &str) -> Vec<Effect> {
        let cleaned = text.replace(['\r', '\n'], "");
        let rescan = {
            let Some(welcome) = &mut self.welcome else {
                return Vec::new();
            };
            if welcome.step != WelcomeStep::Projects || !welcome.editing_input {
                return Vec::new();
            }
            match welcome.project_section {
                ProjectSection::RootPath => {
                    welcome.root_path.push_str(&cleaned);
                    welcome.clear_input_error();
                    true
                }
                ProjectSection::CloneSource => {
                    welcome.clone_source.push_str(&cleaned);
                    welcome.clear_input_error();
                    false
                }
                _ => false,
            }
        };
        if rescan {
            self.schedule_root_preview().into_iter().collect()
        } else {
            Vec::new()
        }
    }

    /// Handles a key event while the welcome wizard is visible (and not covered by a full-screen
    /// Terminal or popup).
    pub(super) fn welcome_key(&mut self, key: KeyEvent) -> Vec<Effect> {
        let was_after_prefix = self.pending.after_prefix();
        // Keep global quit (`prefix d`), help (`F1` / `prefix ?`), and start-Steady working.
        if was_after_prefix
            || matches!(key.code, KeyCode::F(1))
            || (key.code == KeyCode::Char('c') && key.modifiers == KeyModifiers::CONTROL)
        {
            if key.code == KeyCode::Char('c') && key.modifiers == KeyModifiers::CONTROL {
                return vec![Effect::Exit(Exit::Quit)];
            }
            match self
                .loaded
                .keymap
                .resolve(&mut self.pending, Context::Global, key)
            {
                Resolution::Action(Action::Quit) => return vec![Effect::Exit(Exit::Quit)],
                Resolution::Action(Action::StartSteady) => return self.start_steady(),
                Resolution::Action(Action::Help) => {
                    self.toggle_help();
                    return Vec::new();
                }
                Resolution::Pending => return Vec::new(),
                _ if was_after_prefix => return Vec::new(),
                _ => {}
            }
        } else if let Resolution::Pending =
            self.loaded
                .keymap
                .resolve(&mut self.pending, Context::Global, key)
        {
            // Wait for prefix sequence (e.g. `C-Space d`).
            let is_prefix = self.pending.after_prefix();
            if is_prefix {
                return Vec::new();
            }
            self.pending.take();
        }

        let Some(welcome) = &self.welcome else {
            return Vec::new();
        };
        if welcome.step == WelcomeStep::Projects && welcome.editing_input {
            return self.welcome_text_key(key);
        }

        // Direct step jumps so any step can be revisited or re-run.
        if matches!(key.modifiers, KeyModifiers::NONE) {
            match key.code {
                KeyCode::Char('1') => return self.go_welcome_step(WelcomeStep::Harnesses),
                KeyCode::Char('2') => return self.go_welcome_step(WelcomeStep::Migration),
                KeyCode::Char('3') => return self.go_welcome_step(WelcomeStep::Projects),
                _ => {}
            }
        }

        match welcome.step {
            WelcomeStep::Harnesses => self.welcome_harnesses_key(key),
            WelcomeStep::Migration => self.welcome_migration_key(key),
            WelcomeStep::Projects => self.welcome_projects_key(key),
        }
    }

    fn go_welcome_step(&mut self, step: WelcomeStep) -> Vec<Effect> {
        if let Some(welcome) = &mut self.welcome {
            welcome.step = step;
            welcome.editing_input = false;
            welcome.root_preview_due = None;
            welcome.message = None;
            self.changed = true;
        }
        self.sync_welcome()
    }

    fn finish_welcome(&mut self) -> Vec<Effect> {
        self.welcome = None;
        self.notice = None;
        self.changed = true;
        let mut effects = vec![self.remember(Memory::WelcomeDone)];
        if self.project.is_none() && self.environment_id.is_some() {
            if self.index.is_live() {
                effects.extend(self.start());
            } else {
                effects.push(Effect::Request(RequestBody::ThreadList));
            }
        }
        effects
    }

    fn welcome_harnesses_key(&mut self, key: KeyEvent) -> Vec<Effect> {
        if key
            .modifiers
            .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT)
        {
            return Vec::new();
        }
        match key.code {
            KeyCode::Char('j') | KeyCode::Down => {
                if let Some(welcome) = &mut self.welcome {
                    let len = welcome.sorted_harnesses().len();
                    if len > 0 {
                        welcome.harness_selected = (welcome.harness_selected + 1).min(len - 1);
                        welcome.profile_choice = 0;
                    }
                }
            }
            KeyCode::Char('k') | KeyCode::Up => {
                if let Some(welcome) = &mut self.welcome {
                    welcome.harness_selected = welcome.harness_selected.saturating_sub(1);
                    welcome.profile_choice = 0;
                }
            }
            KeyCode::Char('p') => {
                if let Some(welcome) = &mut self.welcome
                    && let Some(harness) = welcome.selected_harness()
                    && harness.profiles.len() > 1
                {
                    welcome.profile_choice = (welcome.profile_choice + 1) % harness.profiles.len();
                }
            }
            KeyCode::Char('i') | KeyCode::Enter => {
                return self.welcome_start_sign_in();
            }
            KeyCode::Char('r') => {
                if let Some(welcome) = &mut self.welcome {
                    welcome.harnesses_started = false;
                    welcome.harnesses_due = None;
                    welcome.message = None;
                }
                return self.sync_welcome_harnesses();
            }
            KeyCode::Char('n') | KeyCode::Char('s') => {
                return self.go_welcome_step(WelcomeStep::Migration);
            }
            _ => {}
        }
        Vec::new()
    }

    fn welcome_start_sign_in(&mut self) -> Vec<Effect> {
        let Some(welcome) = &mut self.welcome else {
            return Vec::new();
        };
        if welcome.sign_in_request.is_some() || welcome.signing_in.is_some() {
            return Vec::new();
        }
        let Some(harness) = welcome.selected_harness() else {
            return Vec::new();
        };
        if !harness.signs_in {
            welcome.set_error(format!("Sign-in is not available for {}", harness.name));
            return Vec::new();
        }
        let Some(profile) = welcome.selected_profile(harness) else {
            welcome.set_error(format!("{} has no profile to sign in to", harness.name));
            return Vec::new();
        };
        if !matches!(profile.binary, HarnessBinary::Found { .. }) {
            welcome.set_error(format!("{} is not installed", harness.name));
            return Vec::new();
        }
        let slug = profile.slug.clone();
        welcome.message = None;
        vec![Effect::Request(RequestBody::ProfileSignIn {
            profile: slug,
        })]
    }

    fn welcome_migration_key(&mut self, key: KeyEvent) -> Vec<Effect> {
        if key
            .modifiers
            .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT)
        {
            return Vec::new();
        }
        match key.code {
            KeyCode::Char('j') | KeyCode::Down => {
                if let Some(welcome) = &mut self.welcome {
                    let len = welcome.migrations.len();
                    if len > 0 {
                        welcome.migration_selected = (welcome.migration_selected + 1).min(len - 1);
                    }
                }
            }
            KeyCode::Char('k') | KeyCode::Up => {
                if let Some(welcome) = &mut self.welcome {
                    welcome.migration_selected = welcome.migration_selected.saturating_sub(1);
                }
            }
            KeyCode::Char(' ') => {
                if let Some(welcome) = &mut self.welcome
                    && let Some(item) = welcome.migrations.get_mut(welcome.migration_selected)
                    && !matches!(item.phase, MigrationPhase::Migrating)
                {
                    item.selected = !item.selected;
                }
            }
            KeyCode::Char('a') => {
                if let Some(welcome) = &mut self.welcome
                    && !matches!(welcome.migration_mode, MigrationMode::Running { .. })
                {
                    let all_selected = welcome.migrations.iter().all(|item| item.selected);
                    for item in &mut welcome.migrations {
                        item.selected = !all_selected;
                    }
                }
            }
            KeyCode::Char('t') => {
                if let Some(welcome) = &mut self.welcome
                    && welcome.migration_request.is_none()
                {
                    welcome.t3_overlay_enabled = !welcome.t3_overlay_enabled;
                    welcome.set_info(if welcome.t3_overlay_enabled {
                        "T3 store overlay enabled — press r to re-run dry run"
                    } else {
                        "T3 store overlay disabled — press r to re-run dry run"
                    });
                }
            }
            KeyCode::Char('r') => {
                return self.start_migration_dry_run();
            }
            KeyCode::Char('m') => {
                return self.start_migration_run();
            }
            KeyCode::Enter => {
                let finished = self
                    .welcome
                    .as_ref()
                    .is_some_and(|w| matches!(w.migration_mode, MigrationMode::Finished { .. }));
                if finished {
                    return self.go_welcome_step(WelcomeStep::Projects);
                }
                return self.start_migration_run();
            }
            KeyCode::Char('n') | KeyCode::Char('s') => {
                return self.go_welcome_step(WelcomeStep::Projects);
            }
            KeyCode::Char('b') => {
                return self.go_welcome_step(WelcomeStep::Harnesses);
            }
            _ => {}
        }
        Vec::new()
    }

    fn welcome_projects_key(&mut self, key: KeyEvent) -> Vec<Effect> {
        if key
            .modifiers
            .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT)
        {
            return Vec::new();
        }
        match key.code {
            KeyCode::Tab => {
                if let Some(welcome) = &mut self.welcome {
                    welcome.project_section = welcome.project_section.next();
                    welcome.editing_input = false;
                }
            }
            KeyCode::Char('f') | KeyCode::Char('s') => {
                return self.finish_welcome();
            }
            KeyCode::Char('b') => {
                return self.go_welcome_step(WelcomeStep::Migration);
            }
            KeyCode::Char('r') => {
                return self.refresh_welcome_projects();
            }
            _ => {
                let section = self
                    .welcome
                    .as_ref()
                    .map(|w| w.project_section)
                    .unwrap_or_default();
                match section {
                    ProjectSection::RootPath => {
                        if key.code == KeyCode::Enter {
                            return self.save_welcome_root();
                        } else if matches!(key.code, KeyCode::Char('e') | KeyCode::Char('i')) {
                            if let Some(welcome) = &mut self.welcome {
                                welcome.editing_input = true;
                            }
                        } else if matches!(key.code, KeyCode::Char('j') | KeyCode::Down)
                            && let Some(welcome) = &mut self.welcome
                        {
                            welcome.project_section = ProjectSection::RootDepth;
                        }
                    }
                    ProjectSection::RootDepth => match key.code {
                        KeyCode::Left | KeyCode::Char('h') => {
                            if let Some(welcome) = &mut self.welcome {
                                welcome.root_depth = welcome.root_depth.saturating_sub(1).max(1);
                            }
                            return self.trigger_root_preview().into_iter().collect();
                        }
                        KeyCode::Right | KeyCode::Char('l') => {
                            if let Some(welcome) = &mut self.welcome {
                                welcome.root_depth = (welcome.root_depth + 1).min(MAX_ROOT_DEPTH);
                            }
                            return self.trigger_root_preview().into_iter().collect();
                        }
                        KeyCode::Enter => return self.save_welcome_root(),
                        KeyCode::Up | KeyCode::Char('k') => {
                            if let Some(welcome) = &mut self.welcome {
                                welcome.project_section = ProjectSection::RootPath;
                            }
                        }
                        KeyCode::Down | KeyCode::Char('j') => {
                            if let Some(welcome) = &mut self.welcome {
                                welcome.project_section = ProjectSection::BrowseRepos;
                            }
                        }
                        _ => {}
                    },
                    ProjectSection::BrowseRepos => return self.welcome_browse_key(key),
                    ProjectSection::CloneSource => {
                        if key.code == KeyCode::Enter {
                            if self
                                .welcome
                                .as_ref()
                                .is_some_and(|w| !w.clone_source.trim().is_empty())
                            {
                                return self.clone_welcome_project();
                            }
                            if let Some(welcome) = &mut self.welcome {
                                welcome.editing_input = true;
                            }
                        } else if matches!(key.code, KeyCode::Char('e') | KeyCode::Char('i')) {
                            if let Some(welcome) = &mut self.welcome {
                                welcome.editing_input = true;
                            }
                        } else if matches!(key.code, KeyCode::Up | KeyCode::Char('k'))
                            && let Some(welcome) = &mut self.welcome
                        {
                            welcome.project_section = ProjectSection::BrowseRepos;
                        }
                    }
                }
            }
        }
        Vec::new()
    }

    fn welcome_browse_key(&mut self, key: KeyEvent) -> Vec<Effect> {
        if key
            .modifiers
            .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT)
        {
            return Vec::new();
        }
        enum Action {
            None,
            List(String),
            Add(String),
        }
        let action = {
            let Some(welcome) = &mut self.welcome else {
                return Vec::new();
            };
            // Entry 0 is always `..` (parent directory).
            let total = welcome.browse_entries.len() + 1;
            match key.code {
                KeyCode::Char('j') | KeyCode::Down => {
                    welcome.browse_selected = (welcome.browse_selected + 1).min(total - 1);
                    Action::None
                }
                KeyCode::Char('k') | KeyCode::Up => {
                    if welcome.browse_selected == 0 {
                        welcome.project_section = ProjectSection::RootDepth;
                    } else {
                        welcome.browse_selected -= 1;
                    }
                    Action::None
                }
                KeyCode::Backspace | KeyCode::Char('h') | KeyCode::Left => {
                    Action::List(parent_dir(&welcome.browse_path))
                }
                KeyCode::Enter => {
                    if welcome.browse_selected == 0 {
                        Action::List(parent_dir(&welcome.browse_path))
                    } else if let Some(entry) =
                        welcome.browse_entries.get(welcome.browse_selected - 1)
                    {
                        if entry.is_git_repo {
                            Action::Add(entry.path.clone())
                        } else {
                            Action::List(entry.path.clone())
                        }
                    } else {
                        Action::None
                    }
                }
                KeyCode::Char('a') => {
                    if welcome.browse_selected > 0
                        && let Some(entry) = welcome.browse_entries.get(welcome.browse_selected - 1)
                        && entry.is_git_repo
                    {
                        Action::Add(entry.path.clone())
                    } else {
                        Action::None
                    }
                }
                _ => Action::None,
            }
        };
        match action {
            Action::None => Vec::new(),
            Action::List(path) => self.list_welcome_dir(path).into_iter().collect(),
            Action::Add(path) => {
                if self
                    .welcome
                    .as_ref()
                    .is_some_and(|w| w.adding_project.is_some())
                {
                    Vec::new()
                } else {
                    vec![Effect::Request(RequestBody::ProjectAdd {
                        path,
                        title: None,
                    })]
                }
            }
        }
    }

    fn welcome_text_key(&mut self, key: KeyEvent) -> Vec<Effect> {
        enum Action {
            None,
            Rescan,
            SaveRoot,
            Clone,
        }
        let action = {
            let Some(welcome) = &mut self.welcome else {
                return Vec::new();
            };
            match key.code {
                KeyCode::Esc => {
                    welcome.editing_input = false;
                    Action::None
                }
                KeyCode::Enter => {
                    welcome.editing_input = false;
                    match welcome.project_section {
                        ProjectSection::RootPath => Action::SaveRoot,
                        ProjectSection::CloneSource => Action::Clone,
                        _ => Action::None,
                    }
                }
                KeyCode::Backspace => match welcome.project_section {
                    ProjectSection::RootPath => {
                        welcome.root_path.pop();
                        welcome.clear_input_error();
                        Action::Rescan
                    }
                    ProjectSection::CloneSource => {
                        welcome.clone_source.pop();
                        welcome.clear_input_error();
                        Action::None
                    }
                    _ => Action::None,
                },
                KeyCode::Char(ch)
                    if matches!(key.modifiers, KeyModifiers::NONE | KeyModifiers::SHIFT) =>
                {
                    match welcome.project_section {
                        ProjectSection::RootPath => {
                            welcome.root_path.push(ch);
                            welcome.clear_input_error();
                            Action::Rescan
                        }
                        ProjectSection::CloneSource => {
                            welcome.clone_source.push(ch);
                            welcome.clear_input_error();
                            Action::None
                        }
                        _ => Action::None,
                    }
                }
                _ => Action::None,
            }
        };
        match action {
            Action::None => Vec::new(),
            Action::Rescan => self.schedule_root_preview().into_iter().collect(),
            Action::SaveRoot => self.save_welcome_root(),
            Action::Clone => self.clone_welcome_project(),
        }
    }

    fn validate_root_path(&self, path: &str) -> Result<(), String> {
        let expanded = expand_home(path, self.home.as_deref());
        if !expanded.is_absolute() {
            return Err(format!(
                "`{path}` must be an absolute path or start with `~/`"
            ));
        }
        if expanded.parent().is_none() {
            return Err("cannot use filesystem root `/` — choose a subdirectory".to_owned());
        }
        Ok(())
    }

    fn schedule_root_preview(&mut self) -> Option<Effect> {
        let path = self.welcome.as_ref()?.root_path.trim().to_owned();
        let validation = (!path.is_empty()).then(|| self.validate_root_path(&path));
        let now = self.now;
        let welcome = self.welcome.as_mut()?;
        welcome.default_root_scan_id = None;
        welcome.root_scan_id = None;
        if path.is_empty() {
            welcome.root_preview_due = None;
            welcome.root_preview = RootPreview::Empty;
            return None;
        }
        if let Some(Err(err)) = validation {
            welcome.root_preview_due = None;
            welcome.root_preview = RootPreview::Error(err);
            return None;
        }
        if let Some(now) = now {
            welcome.root_preview_due = later(Some(now), ROOT_PREVIEW_DEBOUNCE_MS);
            welcome.root_preview = RootPreview::Scanning;
            self.changed = true;
            return None;
        }
        self.trigger_root_preview()
    }

    fn trigger_root_preview(&mut self) -> Option<Effect> {
        let path = self.welcome.as_ref()?.root_path.trim().to_owned();
        let validation = (!path.is_empty()).then(|| self.validate_root_path(&path));
        let welcome = self.welcome.as_mut()?;
        welcome.default_root_scan_id = None;
        welcome.root_preview_due = None;
        if path.is_empty() {
            welcome.root_scan_id = None;
            welcome.root_preview = RootPreview::Empty;
            return None;
        }
        if let Some(Err(err)) = validation {
            welcome.root_scan_id = None;
            welcome.root_preview = RootPreview::Error(err);
            return None;
        }
        let depth = welcome.root_depth.clamp(1, MAX_ROOT_DEPTH);
        let id = welcome.alloc_fs_id();
        welcome.root_scan_id = Some(id);
        welcome.root_preview = RootPreview::Scanning;
        Some(Effect::ScanProjectRoot {
            request_id: id,
            path,
            depth,
        })
    }

    fn list_welcome_dir(&mut self, path: String) -> Option<Effect> {
        let welcome = self.welcome.as_mut()?;
        let id = welcome.alloc_fs_id();
        welcome.browse_scan_id = Some(id);
        welcome.browse_loading = true;
        welcome.browse_error = None;
        Some(Effect::ListDirectories {
            request_id: id,
            path,
        })
    }

    fn refresh_welcome_projects(&mut self) -> Vec<Effect> {
        let mut effects = Vec::new();
        if let Some(effect) = self.trigger_root_preview() {
            effects.push(effect);
        }
        let browse_path = self
            .welcome
            .as_ref()
            .map(|w| w.browse_path.clone())
            .filter(|p| !p.is_empty());
        if let Some(path) = browse_path
            && let Some(effect) = self.list_welcome_dir(path)
        {
            effects.push(effect);
        }
        if !self.settings.is_steadys_text_in_flight() {
            if let Some(welcome) = &mut self.welcome {
                welcome.requested_settings_text = true;
            }
            self.settings.mark_steadys_text_requested();
            effects.push(Effect::Request(RequestBody::SettingsText));
        }
        effects
    }

    fn save_welcome_root(&mut self) -> Vec<Effect> {
        let path = match self.welcome.as_ref() {
            Some(welcome) => welcome.root_path.trim().to_owned(),
            None => return Vec::new(),
        };
        if path.is_empty() {
            if let Some(welcome) = &mut self.welcome {
                welcome.set_error("Enter a directory path for the Project root");
            }
            return Vec::new();
        }
        if let Err(err) = self.validate_root_path(&path) {
            if let Some(welcome) = &mut self.welcome {
                welcome.set_error(err);
            }
            return Vec::new();
        }
        let Some(base) = self.settings.steadys_revision() else {
            if let Some(welcome) = &mut self.welcome {
                welcome.set_error("Still reading steady.toml — try again in a moment");
            }
            if !self.settings.is_steadys_text_in_flight() {
                if let Some(welcome) = &mut self.welcome {
                    welcome.requested_settings_text = true;
                }
                self.settings.mark_steadys_text_requested();
                return vec![Effect::Request(RequestBody::SettingsText)];
            }
            return Vec::new();
        };
        let existing = self.settings.steadys_roots().unwrap_or_default();
        let Some(welcome) = &mut self.welcome else {
            return Vec::new();
        };
        if welcome.saving_root.is_some() {
            return Vec::new();
        }
        let depth = welcome.root_depth.clamp(1, MAX_ROOT_DEPTH);
        let updated = update_roots_array(&existing, &path, depth);
        // Placeholder id replaced inside `welcome_requested` right after `client.request`.
        welcome.saving_root = Some((None, path, depth));
        welcome.message = None;
        vec![Effect::Request(RequestBody::SettingsEdit {
            base,
            edits: vec![SettingsEdit::Set {
                scope: SettingsScope::Environment,
                key: vec!["projects".to_owned(), "roots".to_owned()],
                value: updated,
            }],
        })]
    }

    fn default_clone_base(&self, welcome: &Welcome) -> Option<std::path::PathBuf> {
        let usable = |p: &Path| p.is_absolute() && p.parent().is_some();
        let root = welcome.root_path.trim();
        if !root.is_empty() {
            let expanded = expand_home(root, self.home.as_deref());
            if usable(&expanded) {
                return Some(expanded);
            }
        }
        let browse = welcome.browse_path.trim();
        if !browse.is_empty() && usable(Path::new(browse)) {
            return Some(Path::new(browse).to_path_buf());
        }
        if let Some(home) = self.home.as_deref()
            && usable(Path::new(home))
        {
            return Some(Path::new(home).to_path_buf());
        }
        usable(Path::new(&self.cwd)).then(|| Path::new(&self.cwd).to_path_buf())
    }

    fn clone_welcome_project(&mut self) -> Vec<Effect> {
        let has_clone_dir = self.settings.steadys_clone_dir().is_some();
        let waiting_for_settings = !has_clone_dir
            && self.settings.steadys_revision().is_none()
            && self.settings.is_steadys_text_in_flight();
        let (source, destination) = {
            let Some(welcome) = &self.welcome else {
                return Vec::new();
            };
            if welcome.cloning {
                return Vec::new();
            }
            let source = welcome.clone_source.trim().to_owned();
            if source.is_empty() {
                if let Some(welcome) = &mut self.welcome {
                    welcome.set_error("Enter a git URL or owner/repo");
                }
                return Vec::new();
            }
            if waiting_for_settings {
                if let Some(welcome) = &mut self.welcome {
                    welcome.set_error("Still reading steady.toml — try again in a moment");
                }
                return Vec::new();
            }
            let destination = if has_clone_dir {
                None
            } else {
                clone_repo_name(&source)
                    .zip(self.default_clone_base(welcome))
                    .map(|(repo, base)| base.join(repo).to_string_lossy().into_owned())
            };
            (source, destination)
        };
        let Some(welcome) = &mut self.welcome else {
            return Vec::new();
        };
        welcome.cloning = true;
        match &destination {
            Some(dest) => welcome.set_info(format!("Cloning {source} to {dest}…")),
            None => welcome.set_info(format!("Cloning {source}…")),
        }
        vec![Effect::Request(RequestBody::ProjectClone {
            source,
            destination,
            title: None,
        })]
    }
}

#[cfg(test)]
mod tests {
    use stead_protocol::migration::MigrationSource;

    use super::{clone_repo_name, source_failures};

    fn source_with_failed(failed: Option<&str>) -> MigrationSource {
        MigrationSource {
            harness: "claude".to_owned(),
            home: "/home/owner/.claude".to_owned(),
            profile: "claude".to_owned(),
            sessions: 0,
            new_threads: 0,
            new_projects: 0,
            records_appended: 0,
            duplicates_collapsed: 0,
            being_written: 0,
            empty: 0,
            flagged: Vec::new(),
            skipped: Vec::new(),
            missing_content: Vec::new(),
            failed: failed.map(str::to_owned),
        }
    }

    #[test]
    fn clone_repo_name_handles_case_ipv6_and_remote_helpers() {
        assert_eq!(
            clone_repo_name("soodoh/stead.GIT").as_deref(),
            Some("stead")
        );
        assert_eq!(
            clone_repo_name("https://github.com/soodoh/stead.GIT").as_deref(),
            Some("stead")
        );
        assert_eq!(
            clone_repo_name("git@[::1]:stead.git").as_deref(),
            Some("stead")
        );
        assert_eq!(
            clone_repo_name("[::1]:org/repo.GIT").as_deref(),
            Some("repo")
        );
        assert_eq!(
            clone_repo_name("user/name@github.com:soodoh/stead.git").as_deref(),
            Some("stead")
        );
        assert_eq!(clone_repo_name("owner/repo:foo"), None);
        assert_eq!(clone_repo_name("ext::/tmp/repo"), None);
    }

    #[test]
    fn source_failures_collects_and_deduplicates_reasons() {
        assert_eq!(source_failures(&[]), None);
        assert_eq!(source_failures(&[source_with_failed(None)]), None);
        assert_eq!(
            source_failures(&[source_with_failed(Some(" permission denied "))]).as_deref(),
            Some("permission denied")
        );
        assert_eq!(
            source_failures(&[
                source_with_failed(Some("permission denied")),
                source_with_failed(None),
                source_with_failed(Some("permission denied")),
                source_with_failed(Some("profile failed")),
            ])
            .as_deref(),
            Some("permission denied; profile failed")
        );
        assert_eq!(
            source_failures(&[source_with_failed(Some("   "))]).as_deref(),
            Some("failed")
        );
    }
}
