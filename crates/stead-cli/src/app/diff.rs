//! Reusable diff View state: range tabs, unified patch parsing, `diff.collapse` matching, file
//! navigation, folding, and scrolling.
//!
//! [`DiffView`] knows nothing about `ViewState`, the right panel, or a Thread, so both the
//! conversation's diff panel (or narrow sheet) and #132's Pull requests Code tab can embed it.

use std::collections::BTreeMap;
use std::path::Path;

use globset::{GlobBuilder, GlobSet, GlobSetBuilder};
use stead_client::RequestId;
use stead_protocol::request::{
    DiffRange, DiffTurnLabel, DiffTurnLabelKind, Outcome, RequestBody, ResponseBody,
};
use stead_protocol::terminal::MAX_INPUT_FILE_LEN;
use stead_protocol::thread_log::{ItemKind, TurnId};

use super::launch::Launch;
use super::terminal_popup::PopupPlace;
use super::{App, Effect, Focus};
use crate::config::Diff as DiffConfig;
use crate::keymap::{Action, Context};
use crate::render;
use crate::render::diff::DiffHit;

/// File name suffix for the patch handed to `$PAGER` as its `{file}` input file.
const PAGER_FILE: &str = "diff.patch";

/// Tracks the latest `ThreadDiff` request by [`RequestId`] so older responses are ignored even
/// when a newer request has an identical [`RequestBody`].
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(super) enum DiffRequestState {
    #[default]
    None,
    /// Emitted as `Effect::Request`, waiting for `App::requested` to assign its [`RequestId`].
    Queued(RequestBody),
    /// Sent to Steady under this [`RequestId`].
    InFlight(RequestId),
}

/// The four diff ranges offered by the Thread diff panel.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum DiffTab {
    /// Changes of a single Turn.
    Turn,
    /// Changes of the whole Thread.
    Thread,
    /// Uncommitted changes in the Thread's working tree.
    Uncommitted,
    /// Current branch (including uncommitted changes) against its base ref.
    Branch,
}

impl DiffTab {
    /// All four ranges, in tab order.
    pub const ALL: [Self; 4] = [Self::Turn, Self::Thread, Self::Uncommitted, Self::Branch];

    /// Full label for roomy headers.
    pub const fn label(self) -> &'static str {
        match self {
            Self::Turn => "Turn",
            Self::Thread => "Thread",
            Self::Uncommitted => "Uncommitted",
            Self::Branch => "Branch",
        }
    }

    /// Compact label for narrow headers.
    pub const fn short_label(self) -> &'static str {
        match self {
            Self::Turn => "Turn",
            Self::Thread => "Thread",
            Self::Uncommitted => "Uncomm.",
            Self::Branch => "Branch",
        }
    }

    /// Position in [`Self::ALL`].
    pub const fn index(self) -> usize {
        match self {
            Self::Turn => 0,
            Self::Thread => 1,
            Self::Uncommitted => 2,
            Self::Branch => 3,
        }
    }

    /// Tab at `index` in [`Self::ALL`].
    pub const fn from_index(index: usize) -> Option<Self> {
        match index {
            0 => Some(Self::Turn),
            1 => Some(Self::Thread),
            2 => Some(Self::Uncommitted),
            3 => Some(Self::Branch),
            _ => None,
        }
    }

    /// Moves by `by` tabs, wrapping around both ends.
    pub const fn step(self, by: isize) -> Self {
        let len = Self::ALL.len() as isize;
        let next = (self.index() as isize + by).rem_euclid(len) as usize;
        Self::ALL[next]
    }
}

/// One tab shown in a [`DiffView`]'s header strip.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DiffTabLabel {
    /// Full label.
    pub label: String,
    /// Compact label for narrow areas.
    pub short: String,
}

impl DiffTabLabel {
    /// Creates a tab label with distinct full and short forms.
    pub fn new(label: impl Into<String>, short: impl Into<String>) -> Self {
        Self {
            label: label.into(),
            short: short.into(),
        }
    }
}

/// How a file changed in a patch.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FileStatus {
    /// Newly added file.
    Added,
    /// Modified existing file.
    Modified,
    /// Deleted file.
    Deleted,
    /// Renamed file.
    Renamed,
    /// Copied file.
    Copied,
}

impl FileStatus {
    /// Single-letter status badge.
    pub const fn badge(self) -> &'static str {
        match self {
            Self::Added => "A",
            Self::Modified => "M",
            Self::Deleted => "D",
            Self::Renamed => "R",
            Self::Copied => "C",
        }
    }
}

/// A single file section parsed from a unified diff patch.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DiffFile {
    /// Current path (or old path when deleted).
    pub path: String,
    /// Previous path when renamed or copied.
    pub old_path: Option<String>,
    /// Change kind.
    pub status: FileStatus,
    /// Whether the file is binary.
    pub is_binary: bool,
    /// Number of added lines across all hunks.
    pub additions: usize,
    /// Number of deleted lines across all hunks.
    pub deletions: usize,
    /// Non-hunk metadata lines worth showing (mode changes, renames, binary notes).
    pub header_lines: Vec<String>,
    /// Hunks in order.
    pub hunks: Vec<DiffHunk>,
}

impl DiffFile {
    fn new(path: String, old_path: Option<String>, status: FileStatus) -> Self {
        Self {
            path,
            old_path,
            status,
            is_binary: false,
            additions: 0,
            deletions: 0,
            header_lines: Vec::new(),
            hunks: Vec::new(),
        }
    }

    /// Path label shown to the user, including the source path for renames and copies.
    pub fn display_path(&self) -> String {
        match &self.old_path {
            Some(old) if old != &self.path => format!("{old} → {}", self.path),
            _ => self.path.clone(),
        }
    }
}

/// A hunk (`@@ ... @@`) inside a [`DiffFile`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DiffHunk {
    /// The `@@ ... @@` header line.
    pub header: String,
    /// Lines inside the hunk.
    pub lines: Vec<DiffLine>,
}

/// Kind of a line inside a [`DiffHunk`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DiffLineKind {
    /// Unchanged context line.
    Context,
    /// Added line.
    Added,
    /// Deleted line.
    Removed,
    /// `\ No newline at end of file` marker.
    NoNewline,
}

/// One line inside a [`DiffHunk`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DiffLine {
    /// Line kind.
    pub kind: DiffLineKind,
    /// 1-based line number in the old file, when present.
    pub old_lineno: Option<usize>,
    /// 1-based line number in the new file, when present.
    pub new_lineno: Option<usize>,
    /// Line content without the leading diff sign or trailing line ending.
    pub text: String,
}

/// What the reusable diff widget is currently showing.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DiffBody {
    /// Nothing has been requested yet.
    Idle,
    /// Waiting for a diff response.
    Loading,
    /// Loaded cleanly, with no changed files.
    Empty,
    /// Failed to load the diff.
    Error(String),
    /// Loaded with one or more files.
    Loaded,
}

/// State for the reusable diff View widget.
#[derive(Clone, Debug)]
pub struct DiffView {
    /// Heading shown in the top line.
    pub title: String,
    /// Range or commit tabs shown in the header. May be empty for single-patch callers.
    pub tabs: Vec<DiffTabLabel>,
    /// Index of the active tab in [`Self::tabs`].
    pub active_tab: usize,
    /// Current loading/error/content state.
    pub body: DiffBody,
    /// Parsed files of the current patch.
    pub files: Vec<DiffFile>,
    /// Selected index into [`Self::files`].
    pub selected_file: usize,
    /// Vertical scroll offset inside the hunks viewport, in rendered rows.
    pub scroll: usize,
    /// Per-file collapse state, keyed by [`DiffFile::path`].
    pub collapsed: BTreeMap<String, bool>,
    /// Raw unified diff text held on the client (passed to `$PAGER` as `{file}`).
    pub raw_patch: String,
    /// Whether Steady truncated [`Self::raw_patch`].
    pub truncated: bool,
    /// Resolved base ref for a branch comparison.
    pub base_ref: Option<String>,
    /// Turns in the current range that pulled or merged external commits.
    pub labeled_turns: Vec<DiffTurnLabel>,
    /// Message displayed when [`Self::body`] is [`DiffBody::Empty`].
    pub empty_message: String,
}

impl DiffView {
    /// Creates a new empty diff View with the given heading and optional tabs.
    pub fn new(title: impl Into<String>, tabs: Vec<DiffTabLabel>) -> Self {
        Self {
            title: title.into(),
            tabs,
            active_tab: 0,
            body: DiffBody::Idle,
            files: Vec::new(),
            selected_file: 0,
            scroll: 0,
            collapsed: BTreeMap::new(),
            raw_patch: String::new(),
            truncated: false,
            base_ref: None,
            labeled_turns: Vec::new(),
            empty_message: "No changes.".to_owned(),
        }
    }

    /// Creates a diff View configured with the four Thread diff range tabs.
    pub fn thread_panel() -> Self {
        let tabs = DiffTab::ALL
            .into_iter()
            .map(|tab| DiffTabLabel::new(tab.label(), tab.short_label()))
            .collect();
        Self::new("Diff", tabs)
    }

    /// Marks the View as waiting for a new diff response and clears stale content.
    pub fn set_loading(&mut self) {
        self.clear_patch();
        self.body = DiffBody::Loading;
    }

    /// Shows an empty state with `message`.
    pub fn set_empty(&mut self, message: impl Into<String>) {
        self.clear_patch();
        self.empty_message = message.into();
        self.body = DiffBody::Empty;
    }

    /// Shows an error state with `message`.
    pub fn set_error(&mut self, message: impl Into<String>) {
        self.clear_patch();
        self.body = DiffBody::Error(message.into());
    }

    /// Loads a unified diff patch and seeds per-file collapse states from `collapse_patterns`.
    pub fn set_patch(
        &mut self,
        patch: String,
        truncated: bool,
        base_ref: Option<String>,
        labeled_turns: Vec<DiffTurnLabel>,
        collapse_patterns: &[String],
    ) {
        self.files = parse_patch(&patch);
        self.reapply_collapse(collapse_patterns);
        self.raw_patch = patch;
        self.truncated = truncated;
        self.base_ref = base_ref;
        self.labeled_turns = labeled_turns;
        self.selected_file = 0;
        self.scroll = 0;
        self.empty_message = "No changes.".to_owned();
        self.body = if self.files.is_empty() {
            DiffBody::Empty
        } else {
            DiffBody::Loaded
        };
    }

    /// Re-evaluates default collapsed states when `diff.collapse` changes in `config.toml`.
    pub fn reapply_collapse(&mut self, collapse_patterns: &[String]) {
        let matcher = CollapseMatcher::new(collapse_patterns);
        self.collapsed = self
            .files
            .iter()
            .map(|file| (file.path.clone(), matcher.matches(file)))
            .collect();
    }

    /// Whether `file`'s hunks are currently collapsed.
    pub fn is_collapsed(&self, file: &DiffFile) -> bool {
        self.collapsed.get(&file.path).copied().unwrap_or(false)
    }

    /// Toggles collapse on the currently selected file. Returns whether anything changed.
    pub fn toggle_fold(&mut self) -> bool {
        self.toggle_fold_file(self.selected_file)
    }

    /// Toggles collapse on the file at `index`. Returns whether anything changed.
    pub fn toggle_fold_file(&mut self, index: usize) -> bool {
        let Some(file) = self.files.get(index) else {
            return false;
        };
        let entry = self.collapsed.entry(file.path.clone()).or_insert(false);
        *entry = !*entry;
        true
    }

    /// Selects the next file in the file list. Returns whether selection changed.
    pub fn select_next_file(&mut self) -> bool {
        let last = self.files.len().saturating_sub(1);
        self.select_file((self.selected_file + 1).min(last))
    }

    /// Selects the previous file in the file list. Returns whether selection changed.
    pub fn select_prev_file(&mut self) -> bool {
        self.select_file(self.selected_file.saturating_sub(1))
    }

    /// Selects the first file in the file list. Returns whether selection changed.
    pub fn select_first_file(&mut self) -> bool {
        self.select_file(0)
    }

    /// Selects the last file in the file list. Returns whether selection changed.
    pub fn select_last_file(&mut self) -> bool {
        self.select_file(self.files.len().saturating_sub(1))
    }

    /// Selects `index` if it is in range. Returns whether selection changed.
    pub fn select_file(&mut self, index: usize) -> bool {
        if index >= self.files.len() || index == self.selected_file {
            return false;
        }
        self.selected_file = index;
        true
    }

    /// Moves [`Self::scroll`] by `delta`, clamped to `0..=max_scroll`.
    pub fn scroll_by(&mut self, delta: isize, max_scroll: usize) {
        self.scroll = self
            .scroll
            .min(max_scroll)
            .saturating_add_signed(delta)
            .min(max_scroll);
    }

    /// Returns the client-held patch when non-empty.
    pub fn patch(&self) -> Option<&str> {
        (!self.raw_patch.is_empty()).then_some(self.raw_patch.as_str())
    }

    /// Short wording for a [`DiffTurnLabelKind`].
    pub const fn turn_label_kind(kind: DiffTurnLabelKind) -> &'static str {
        match kind {
            DiffTurnLabelKind::Pulled => "pulled",
            DiffTurnLabelKind::Merged => "merged",
            DiffTurnLabelKind::PulledAndMerged => "pulled & merged",
        }
    }

    fn clear_patch(&mut self) {
        self.files.clear();
        self.selected_file = 0;
        self.scroll = 0;
        self.collapsed.clear();
        self.raw_patch.clear();
        self.truncated = false;
        self.base_ref = None;
        self.labeled_turns.clear();
    }
}

/// Compiled matcher for `config.toml`'s `diff.collapse` glob patterns.
///
/// Patterns without `/` match the file's basename (so `*.lock` collapses `Cargo.lock` and
/// `packages/web/bun.lock`). Patterns with `/` match the full relative path. Invalid patterns are
/// skipped so a typo never panics rendering.
struct CollapseMatcher {
    basename: GlobSet,
    full_path: GlobSet,
}

impl CollapseMatcher {
    fn new(patterns: &[String]) -> Self {
        let mut basename = GlobSetBuilder::new();
        let mut full_path = GlobSetBuilder::new();
        for pattern in patterns {
            let trimmed = pattern.trim();
            if trimmed.is_empty() {
                continue;
            }
            let normalized = trimmed.strip_prefix("./").unwrap_or(trimmed);
            if normalized.contains('/') {
                if let Ok(glob) = GlobBuilder::new(normalized).literal_separator(true).build() {
                    full_path.add(glob);
                }
            } else if let Ok(glob) = GlobBuilder::new(normalized).build() {
                basename.add(glob);
            }
        }
        Self {
            basename: basename.build().unwrap_or_else(|_| GlobSet::empty()),
            full_path: full_path.build().unwrap_or_else(|_| GlobSet::empty()),
        }
    }

    fn matches(&self, file: &DiffFile) -> bool {
        let matches_path = |raw: &str| {
            let normalized = raw.strip_prefix("./").unwrap_or(raw);
            if self.full_path.is_match(normalized) {
                return true;
            }
            Path::new(normalized)
                .file_name()
                .is_some_and(|name| self.basename.is_match(name))
        };
        matches_path(&file.path) || file.old_path.as_deref().is_some_and(matches_path)
    }
}

/// Parses a unified `git diff` patch (or a headerless `---`/`+++`/`@@` unified diff) into files.
pub fn parse_patch(patch: &str) -> Vec<DiffFile> {
    let mut files: Vec<DiffFile> = Vec::new();
    let mut current: Option<DiffFile> = None;
    let mut current_hunk: Option<DiffHunk> = None;
    let mut old_line: usize = 0;
    let mut new_line: usize = 0;
    let mut old_remaining: usize = 0;
    let mut new_remaining: usize = 0;
    let mut has_diff_git = false;

    let flush_hunk = |file: &mut DiffFile, hunk: &mut Option<DiffHunk>| {
        if let Some(hunk) = hunk.take() {
            file.hunks.push(hunk);
        }
    };
    let flush_file =
        |files: &mut Vec<DiffFile>, current: &mut Option<DiffFile>, hunk: &mut Option<DiffHunk>| {
            if let Some(mut file) = current.take() {
                flush_hunk(&mut file, hunk);
                if file.path.is_empty() {
                    file.path = file.old_path.clone().unwrap_or_default();
                }
                if !file.path.is_empty() {
                    files.push(file);
                }
            }
        };

    for line in patch.lines() {
        if let Some(rest) = line.strip_prefix("diff --git ") {
            flush_file(&mut files, &mut current, &mut current_hunk);
            let (old_path, new_path) = parse_git_diff_paths(rest);
            has_diff_git = true;
            current = Some(DiffFile::new(
                new_path.clone(),
                (old_path != new_path).then_some(old_path),
                FileStatus::Modified,
            ));
            old_remaining = 0;
            new_remaining = 0;
            continue;
        }

        if let Some(header) = line.strip_prefix("@@ ") {
            let file = current
                .get_or_insert_with(|| DiffFile::new(String::new(), None, FileStatus::Modified));
            flush_hunk(file, &mut current_hunk);
            let (o, o_count, n, n_count) = parse_hunk_header(header);
            old_line = o;
            old_remaining = o_count;
            new_line = n;
            new_remaining = n_count;
            current_hunk = Some(DiffHunk {
                header: line.to_owned(),
                lines: Vec::new(),
            });
            continue;
        }

        // Start a headerless file before entering the hunk body once any previous hunk's counts
        // are exhausted.
        let at_hunk_end = current_hunk.is_none() || (old_remaining == 0 && new_remaining == 0);
        if !has_diff_git
            && at_hunk_end
            && let Some(raw_path) = line.strip_prefix("--- ")
        {
            flush_file(&mut files, &mut current, &mut current_hunk);
            let old = parse_header_path(raw_path);
            let status = if old.is_none() {
                FileStatus::Added
            } else {
                FileStatus::Modified
            };
            current = Some(DiffFile::new(old.clone().unwrap_or_default(), old, status));
            old_remaining = 0;
            new_remaining = 0;
            continue;
        }

        if let Some(hunk) = current_hunk.as_mut()
            && let Some(file) = current.as_mut()
        {
            if let Some(text) = line.strip_prefix('+') {
                file.additions += 1;
                hunk.lines.push(DiffLine {
                    kind: DiffLineKind::Added,
                    old_lineno: None,
                    new_lineno: Some(new_line),
                    text: text.to_owned(),
                });
                new_line = new_line.saturating_add(1);
                new_remaining = new_remaining.saturating_sub(1);
                continue;
            }
            if let Some(text) = line.strip_prefix('-') {
                file.deletions += 1;
                hunk.lines.push(DiffLine {
                    kind: DiffLineKind::Removed,
                    old_lineno: Some(old_line),
                    new_lineno: None,
                    text: text.to_owned(),
                });
                old_line = old_line.saturating_add(1);
                old_remaining = old_remaining.saturating_sub(1);
                continue;
            }
            if let Some(text) = line.strip_prefix(' ') {
                hunk.lines.push(DiffLine {
                    kind: DiffLineKind::Context,
                    old_lineno: Some(old_line),
                    new_lineno: Some(new_line),
                    text: text.to_owned(),
                });
                old_line = old_line.saturating_add(1);
                new_line = new_line.saturating_add(1);
                old_remaining = old_remaining.saturating_sub(1);
                new_remaining = new_remaining.saturating_sub(1);
                continue;
            }
            if line.starts_with('\\') {
                hunk.lines.push(DiffLine {
                    kind: DiffLineKind::NoNewline,
                    old_lineno: None,
                    new_lineno: None,
                    text: line.to_owned(),
                });
                continue;
            }
            if line.is_empty() && old_remaining == 0 && new_remaining == 0 {
                continue;
            }
            // Fallback for stripped blank context or unexpected line inside a hunk.
            hunk.lines.push(DiffLine {
                kind: DiffLineKind::Context,
                old_lineno: Some(old_line),
                new_lineno: Some(new_line),
                text: line.to_owned(),
            });
            old_line = old_line.saturating_add(1);
            new_line = new_line.saturating_add(1);
            old_remaining = old_remaining.saturating_sub(1);
            new_remaining = new_remaining.saturating_sub(1);
            continue;
        }

        let Some(file) = current.as_mut() else {
            continue;
        };

        if let Some(raw_path) = line.strip_prefix("--- ") {
            if let Some(old) = parse_header_path(raw_path) {
                if file.status == FileStatus::Renamed || file.status == FileStatus::Copied {
                    file.old_path = Some(old);
                } else if file.path.is_empty() {
                    file.path = old;
                } else if old != file.path {
                    file.old_path = Some(old);
                }
            } else {
                file.status = FileStatus::Added;
                file.old_path = None;
            }
        } else if let Some(raw_path) = line.strip_prefix("+++ ") {
            match parse_header_path(raw_path) {
                Some(new) => {
                    if let Some(old) = file.old_path.as_deref()
                        && old == new
                    {
                        file.old_path = None;
                    }
                    file.path = new;
                }
                None => {
                    file.status = FileStatus::Deleted;
                    if let Some(old) = file.old_path.take() {
                        file.path = old;
                    }
                }
            }
        } else if line.starts_with("new file mode ") {
            file.status = FileStatus::Added;
            file.header_lines.push(line.to_owned());
        } else if line.starts_with("deleted file mode ") {
            file.status = FileStatus::Deleted;
            file.header_lines.push(line.to_owned());
        } else if let Some(from) = line.strip_prefix("rename from ") {
            file.status = FileStatus::Renamed;
            file.old_path = Some(unquote_git_path(from));
            file.header_lines.push(line.to_owned());
        } else if let Some(to) = line.strip_prefix("rename to ") {
            file.status = FileStatus::Renamed;
            file.path = unquote_git_path(to);
            file.header_lines.push(line.to_owned());
        } else if let Some(from) = line.strip_prefix("copy from ") {
            file.status = FileStatus::Copied;
            file.old_path = Some(unquote_git_path(from));
            file.header_lines.push(line.to_owned());
        } else if let Some(to) = line.strip_prefix("copy to ") {
            file.status = FileStatus::Copied;
            file.path = unquote_git_path(to);
            file.header_lines.push(line.to_owned());
        } else if line.starts_with("Binary files ") || line == "GIT binary patch" {
            file.is_binary = true;
            file.header_lines.push(line.to_owned());
        } else if line.starts_with("old mode ")
            || line.starts_with("new mode ")
            || line.starts_with("similarity index ")
        {
            file.header_lines.push(line.to_owned());
        }
    }

    flush_file(&mut files, &mut current, &mut current_hunk);
    files
}

/// Extracts `(old_path, new_path)` from the remainder of a `diff --git ` line.
fn parse_git_diff_paths(rest: &str) -> (String, String) {
    let strip_prefix =
        |s: String, prefix: &str| s.strip_prefix(prefix).map_or(s.clone(), str::to_owned);
    if rest.starts_with('"') {
        let (first, tail) = take_quoted_token(rest);
        let (second, _) = take_quoted_token(tail.trim_start());
        return (strip_prefix(first, "a/"), strip_prefix(second, "b/"));
    }
    // Check symmetric `a/<p> b/<p>` first so paths containing `" b/"` split accurately.
    if let Some(after_a) = rest.strip_prefix("a/")
        && let Some(mid) = after_a.len().checked_sub(3)
        && mid.is_multiple_of(2)
    {
        let half = mid / 2;
        if after_a.is_char_boundary(half)
            && after_a.is_char_boundary(half + 3)
            && &after_a[half..half + 3] == " b/"
            && after_a[..half] == after_a[half + 3..]
        {
            let path = after_a[..half].to_owned();
            return (path.clone(), path);
        }
    }
    if let Some((a, b)) = rest.split_once(" b/") {
        let a = strip_prefix(a.to_owned(), "a/");
        return (a, b.to_owned());
    }
    (rest.to_owned(), rest.to_owned())
}

/// Extracts a path from a `--- ` or `+++ ` header line, returning `None` for `/dev/null`.
fn parse_header_path(raw: &str) -> Option<String> {
    let raw = raw.split('\t').next().unwrap_or(raw).trim_end();
    if raw == "/dev/null" {
        return None;
    }
    let path = unquote_git_path(raw);
    let path = path
        .strip_prefix("a/")
        .or_else(|| path.strip_prefix("b/"))
        .map_or(path.clone(), str::to_owned);
    Some(path)
}

/// Unquotes a git C-quoted path if surrounded by double quotes.
fn unquote_git_path(raw: &str) -> String {
    if raw.starts_with('"') {
        take_quoted_token(raw).0
    } else {
        raw.to_owned()
    }
}

/// Decodes one git C-quoted token at the start of `input` and returns `(decoded, remainder)`.
fn take_quoted_token(input: &str) -> (String, &str) {
    let Some(rest) = input.strip_prefix('"') else {
        return match input.split_once(' ') {
            Some((word, tail)) => (word.to_owned(), tail),
            None => (input.to_owned(), ""),
        };
    };
    let mut bytes = Vec::new();
    let mut chars = rest.char_indices();
    while let Some((idx, ch)) = chars.next() {
        match ch {
            '"' => {
                let decoded = String::from_utf8_lossy(&bytes).into_owned();
                return (decoded, &rest[idx + 1..]);
            }
            '\\' => match chars.next() {
                Some((_, 'n')) => bytes.push(b'\n'),
                Some((_, 'r')) => bytes.push(b'\r'),
                Some((_, 't')) => bytes.push(b'\t'),
                Some((_, '\\')) => bytes.push(b'\\'),
                Some((_, '"')) => bytes.push(b'"'),
                Some((_, d @ '0'..='7')) => {
                    let mut val = u32::from(d as u8 - b'0');
                    for _ in 0..2 {
                        let peek = chars.clone().next();
                        if let Some((_, next @ '0'..='7')) = peek {
                            chars.next();
                            val = val * 8 + u32::from(next as u8 - b'0');
                        } else {
                            break;
                        }
                    }
                    if let Ok(byte) = u8::try_from(val) {
                        bytes.push(byte);
                    }
                }
                Some((_, other)) => {
                    let mut buf = [0u8; 4];
                    bytes.extend_from_slice(other.encode_utf8(&mut buf).as_bytes());
                }
                None => break,
            },
            other => {
                let mut buf = [0u8; 4];
                bytes.extend_from_slice(other.encode_utf8(&mut buf).as_bytes());
            }
        }
    }
    (String::from_utf8_lossy(&bytes).into_owned(), "")
}

/// Extracts `(old_start, old_count, new_start, new_count)` from the text after `"@@ "`.
fn parse_hunk_header(after_at: &str) -> (usize, usize, usize, usize) {
    let parse_range = |part: Option<&str>| -> (usize, usize) {
        let Some(spec) = part.and_then(|s| s.get(1..)) else {
            return (1, 1);
        };
        let (start, count) = spec.split_once(',').unwrap_or((spec, "1"));
        (start.parse().unwrap_or(1), count.parse().unwrap_or(1))
    };
    let mut parts = after_at.split_whitespace();
    let (old, old_count) = parse_range(parts.next().filter(|s| s.starts_with('-')));
    let (new, new_count) = parse_range(parts.next().filter(|s| s.starts_with('+')));
    (old, old_count, new, new_count)
}

/// Key hints for the Thread diff panel, resolved from `Context::Diff`.
pub(crate) fn panel_hints(view: &super::ViewState<'_>) -> Vec<(String, &'static str)> {
    let keymap = &view.loaded.keymap;
    let key = |action| keymap.key_for(Context::Diff, action);
    [
        (Action::SelectNext, "file"),
        (Action::Fold, "fold"),
        (Action::NextPageTab, "range"),
        (Action::OpenDiffInPager, "pager"),
    ]
    .into_iter()
    .filter_map(|(action, label)| Some((key(action)?, label)))
    .collect()
}

/// Close hint for the Thread diff panel header, resolved from `Context::Diff`.
pub(crate) fn panel_close_hint(view: &super::ViewState<'_>) -> Option<String> {
    let key = view.loaded.keymap.key_for(Context::Diff, Action::Close)?;
    Some(format!("{key} closes"))
}

impl App {
    /// Opens the diff panel on `DiffTab::Turn` for `turn_id` (or the latest Turn if `None`).
    pub(super) fn open_diff_turn(&mut self, turn_id: Option<TurnId>) -> Option<Effect> {
        self.panel = true;
        self.set_focus(Focus::Panel);
        self.diff_turn_id = turn_id;
        self.request_diff_tab(DiffTab::Turn)
    }

    /// Opens the diff panel from the header toggle on the latest Turn when one exists, otherwise
    /// on uncommitted changes. When the Thread log has not loaded yet, waits for it before
    /// selecting `Turn` vs `Uncommitted`.
    pub(super) fn open_diff_panel(&mut self) -> Option<Effect> {
        self.panel = true;
        self.set_focus(Focus::Panel);
        if self.diff_turn_id.is_none() && self.thread.as_ref().is_some_and(|t| !t.loaded) {
            self.wait_for_diff_thread_log(DiffTab::Turn);
            return None;
        }
        let tab = self.default_diff_tab();
        self.request_diff_tab(tab)
    }

    /// Called after switching to a Thread while the diff panel may be open, preserving the active
    /// tab and deferring `DiffTab::Turn` until `ThreadLogSnapshot` arrives.
    pub(super) fn diff_thread_switched(&mut self, active_tab: DiffTab) -> Option<Effect> {
        self.diff = DiffView::thread_panel();
        self.diff_turn_id = None;
        self.diff_request = DiffRequestState::None;
        self.diff_awaiting_log = false;
        if !self.panel {
            return None;
        }
        self.diff.active_tab = active_tab.index();
        if active_tab == DiffTab::Turn {
            self.wait_for_diff_thread_log(DiffTab::Turn);
            return None;
        }
        self.request_diff_tab(active_tab)
    }

    /// Issues the deferred diff request once `ThreadLogSnapshot` has populated `thread.items`.
    pub(super) fn diff_thread_loaded(&mut self) -> Option<Effect> {
        if !std::mem::take(&mut self.diff_awaiting_log) || !self.panel || self.thread.is_none() {
            return None;
        }
        let tab = self.default_diff_tab();
        self.request_diff_tab(tab)
    }

    fn wait_for_diff_thread_log(&mut self, tab: DiffTab) {
        self.diff.active_tab = tab.index();
        self.diff_request = DiffRequestState::None;
        self.diff_awaiting_log = true;
        self.diff.set_loading();
        self.changed = true;
    }

    pub(super) fn default_diff_tab(&self) -> DiffTab {
        if self.diff_turn_id.is_some() || self.latest_turn_id().is_some() {
            DiffTab::Turn
        } else {
            DiffTab::Uncommitted
        }
    }

    pub(super) fn close_diff_panel(&mut self) {
        self.panel = false;
        self.diff_request = DiffRequestState::None;
        self.diff_awaiting_log = false;
        self.diff_turn_id = None;
        self.set_focus(self.region_of_tab());
    }

    pub(super) fn step_diff_tab(&mut self, by: isize) -> Option<Effect> {
        let current = DiffTab::from_index(self.diff.active_tab).unwrap_or(DiffTab::Uncommitted);
        self.request_diff_tab(current.step(by))
    }

    pub(super) fn request_diff_tab(&mut self, tab: DiffTab) -> Option<Effect> {
        self.diff_awaiting_log = false;
        self.diff.active_tab = tab.index();
        let Some(thread_id) = self.thread.as_ref().map(|t| t.id.clone()) else {
            self.diff_request = DiffRequestState::None;
            self.diff.set_empty("Open a Thread to view its diff.");
            return None;
        };
        let range = match tab {
            DiffTab::Turn => {
                let Some(turn_id) = self.diff_turn_id.clone().or_else(|| self.latest_turn_id())
                else {
                    self.diff_request = DiffRequestState::None;
                    self.diff.set_empty("No Turn yet in this Thread.");
                    return None;
                };
                self.diff_turn_id = Some(turn_id.clone());
                DiffRange::Turn { turn_id }
            }
            DiffTab::Thread => DiffRange::Thread,
            DiffTab::Uncommitted => DiffRange::Uncommitted,
            DiffTab::Branch => DiffRange::Branch { base: None },
        };
        let request = RequestBody::ThreadDiff {
            thread_id,
            range,
            ignore_whitespace: self.loaded.config.diff.ignore_whitespace,
        };
        self.diff_request = DiffRequestState::Queued(request.clone());
        self.diff.set_loading();
        self.changed = true;
        Some(Effect::Request(request))
    }

    pub(super) fn diff_requested(&mut self, id: RequestId, body: &RequestBody) {
        if matches!(&self.diff_request, DiffRequestState::Queued(queued) if queued == body) {
            self.diff_request = DiffRequestState::InFlight(id);
        }
    }

    pub(super) fn diff_answered(&mut self, request_id: RequestId, outcome: Outcome) {
        if !matches!(self.diff_request, DiffRequestState::InFlight(id) if id == request_id) {
            return;
        }
        self.diff_request = DiffRequestState::None;
        match outcome {
            Outcome::Result(ResponseBody::ThreadDiff {
                patch,
                truncated,
                base_ref,
                labeled_turns,
            }) => {
                let collapse = self.loaded.config.diff.collapse.clone();
                self.diff
                    .set_patch(patch, truncated, base_ref, labeled_turns, &collapse);
                self.changed = true;
            }
            Outcome::Error(error) => {
                self.diff.set_error(error.message);
                self.changed = true;
            }
            _ => {}
        }
    }

    pub(super) fn diff_config_changed(&mut self, previous: &DiffConfig) -> Option<Effect> {
        let collapse_changed = previous.collapse != self.loaded.config.diff.collapse;
        let layout_changed = previous.layout != self.loaded.config.diff.layout;
        let whitespace_changed =
            previous.ignore_whitespace != self.loaded.config.diff.ignore_whitespace;
        if collapse_changed {
            let patterns = self.loaded.config.diff.collapse.clone();
            self.diff.reapply_collapse(&patterns);
        }
        if collapse_changed || layout_changed {
            self.clamp_diff_scroll();
        }
        if whitespace_changed && self.panel && self.thread.is_some() && !self.diff_awaiting_log {
            let tab = DiffTab::from_index(self.diff.active_tab).unwrap_or(DiffTab::Uncommitted);
            return self.request_diff_tab(tab);
        }
        None
    }

    pub(super) fn move_in_diff(&mut self, action: Action) {
        match action {
            Action::SelectNext => {
                if self.diff.select_next_file() {
                    self.jump_diff_to_selected();
                }
            }
            Action::SelectPrevious => {
                if self.diff.select_prev_file() {
                    self.jump_diff_to_selected();
                }
            }
            Action::SelectFirst => {
                self.diff.select_first_file();
                self.diff.scroll = 0;
                self.changed = true;
            }
            Action::SelectLast => {
                self.diff.select_last_file();
                self.diff.scroll = self.diff_max_scroll();
                self.changed = true;
            }
            _ => {}
        }
    }

    pub(super) fn toggle_diff_fold(&mut self) {
        if self.diff.toggle_fold() {
            self.clamp_diff_scroll();
            self.changed = true;
        }
    }

    pub(super) fn scroll_diff(&mut self, delta: isize) {
        let max = self.diff_max_scroll();
        self.diff.scroll_by(delta, max);
        self.changed = true;
    }

    pub(super) fn scroll_diff_page(&mut self, up: bool) {
        let height = render::diff_hunks_height(&self.view(), self.size);
        let step = isize::try_from(height.saturating_sub(1).max(1)).unwrap_or(isize::MAX);
        self.scroll_diff(if up { -step } else { step });
    }

    pub(super) fn click_diff(&mut self, hit: DiffHit) -> Option<Effect> {
        self.set_focus(Focus::Panel);
        match hit {
            DiffHit::Tab(idx) => {
                if let Some(tab) = DiffTab::from_index(idx) {
                    return self.request_diff_tab(tab);
                }
            }
            DiffHit::File(idx) => {
                self.diff.select_file(idx);
                self.jump_diff_to_selected();
            }
            DiffHit::ToggleFile(idx) => {
                if self.diff.toggle_fold_file(idx) {
                    self.diff.select_file(idx);
                    self.clamp_diff_scroll();
                    self.changed = true;
                }
            }
            DiffHit::Hunks => {}
        }
        None
    }

    /// Opens `patch` in `$PAGER`. Inside a Thread it launches a one-shot Tab that closes on exit;
    /// outside a Thread (such as #132's Pull requests Code tab) it opens an ephemeral popup
    /// Terminal that closes on exit.
    pub fn open_diff_in_pager(&mut self, patch: &str) -> Vec<Effect> {
        if patch.is_empty() {
            self.inform("There is no patch to open".to_owned());
            return Vec::new();
        }
        if patch.len() > MAX_INPUT_FILE_LEN {
            self.fail("The patch is too large for $PAGER".to_owned());
            return Vec::new();
        }
        if self.full_screen.is_some() {
            return Vec::new();
        }
        if self.terminal_popup.is_some() {
            self.say_a_popup_is_open();
            return Vec::new();
        }
        let launch = Launch::pager([]).with_input_file(PAGER_FILE, patch.as_bytes().to_vec());
        if self.thread.is_some() {
            self.open_one_shot_tab(launch)
        } else {
            self.open_terminal_popup(launch, PopupPlace::Here)
        }
    }

    pub(super) fn open_current_diff_in_pager(&mut self) -> Vec<Effect> {
        if !self.panel {
            return Vec::new();
        }
        let Some(patch) = self.diff.patch().map(str::to_owned) else {
            self.inform("There is no patch to open".to_owned());
            return Vec::new();
        };
        self.open_diff_in_pager(&patch)
    }

    fn jump_diff_to_selected(&mut self) {
        let view = self.view();
        if let Some(area) = render::diff_panel_area(&view, self.size) {
            let start = render::diff::file_start_line(
                &self.diff,
                self.loaded.config.diff.layout,
                area.width,
                self.diff.selected_file,
            );
            let max = self.diff_max_scroll();
            self.diff.scroll = start.min(max);
        }
        self.changed = true;
    }

    fn clamp_diff_scroll(&mut self) {
        let max = self.diff_max_scroll();
        self.diff.scroll = self.diff.scroll.min(max);
    }

    fn diff_max_scroll(&self) -> usize {
        render::diff_max_scroll(&self.view(), self.size)
    }

    fn latest_turn_id(&self) -> Option<TurnId> {
        let items = self.thread.as_ref()?.items.as_slice();
        items
            .iter()
            .rev()
            .find(|item| {
                item.scope.is_none()
                    && item.rewound_by.is_none()
                    && matches!(item.kind, ItemKind::TurnDiff { .. })
            })
            .and_then(|item| item.turn_id.clone())
            .or_else(|| {
                items
                    .iter()
                    .rev()
                    .find(|item| {
                        item.scope.is_none() && matches!(item.kind, ItemKind::TurnDiff { .. })
                    })
                    .and_then(|item| item.turn_id.clone())
            })
            .or_else(|| {
                items
                    .iter()
                    .rev()
                    .find(|item| item.scope.is_none() && item.turn_id.is_some())
                    .and_then(|item| item.turn_id.clone())
            })
    }
}

#[cfg(test)]
mod tests {
    use super::{DiffBody, DiffLineKind, DiffTab, DiffView, FileStatus, parse_patch};

    #[test]
    fn parses_modified_added_deleted_renamed_binary_and_quoted_files() {
        let patch = "\
diff --git a/src/lib.rs b/src/lib.rs
index 1111111..2222222 100644
--- a/src/lib.rs
+++ b/src/lib.rs
@@ -1,3 +1,4 @@ fn main()
 fn main() {
-    old();
+    new();
+    more();
 }
\\ No newline at end of file
diff --git a/src/new.rs b/src/new.rs
new file mode 100644
--- /dev/null
+++ b/src/new.rs
@@ -0,0 +1 @@
+pub fn hi() {}
diff --git a/src/old.rs b/src/old.rs
deleted file mode 100644
--- a/src/old.rs
+++ /dev/null
@@ -1 +0,0 @@
-bye();
diff --git a/a.txt b/b.txt
similarity index 90%
rename from a.txt
rename to b.txt
diff --git a/icon.png b/icon.png
Binary files a/icon.png and b/icon.png differ
diff --git \"a/dir/with \\\"quote\\\".txt\" \"b/dir/with \\\"quote\\\".txt\"
--- \"a/dir/with \\\"quote\\\".txt\"
+++ \"b/dir/with \\\"quote\\\".txt\"
@@ -1 +1 @@
-a
+b
";
        let files = parse_patch(patch);
        assert_eq!(files.len(), 6);

        assert_eq!(files[0].path, "src/lib.rs");
        assert_eq!(files[0].status, FileStatus::Modified);
        assert_eq!((files[0].additions, files[0].deletions), (2, 1));
        assert_eq!(files[0].hunks[0].lines.len(), 6);
        assert_eq!(files[0].hunks[0].lines[0].old_lineno, Some(1));
        assert_eq!(files[0].hunks[0].lines[0].new_lineno, Some(1));
        assert_eq!(files[0].hunks[0].lines[1].kind, DiffLineKind::Removed);
        assert_eq!(files[0].hunks[0].lines[1].old_lineno, Some(2));
        assert_eq!(files[0].hunks[0].lines[1].new_lineno, None);
        assert_eq!(files[0].hunks[0].lines[2].kind, DiffLineKind::Added);
        assert_eq!(files[0].hunks[0].lines[2].new_lineno, Some(2));
        assert_eq!(files[0].hunks[0].lines[5].kind, DiffLineKind::NoNewline);

        assert_eq!(files[1].path, "src/new.rs");
        assert_eq!(files[1].status, FileStatus::Added);
        assert_eq!((files[1].additions, files[1].deletions), (1, 0));

        assert_eq!(files[2].path, "src/old.rs");
        assert_eq!(files[2].status, FileStatus::Deleted);
        assert_eq!((files[2].additions, files[2].deletions), (0, 1));

        assert_eq!(files[3].status, FileStatus::Renamed);
        assert_eq!(files[3].old_path.as_deref(), Some("a.txt"));
        assert_eq!(files[3].path, "b.txt");
        assert_eq!(files[3].display_path(), "a.txt → b.txt");

        assert!(files[4].is_binary);
        assert_eq!(files[4].path, "icon.png");

        assert_eq!(files[5].path, "dir/with \"quote\".txt");
    }

    #[test]
    fn parses_headerless_unified_diff_and_paths_with_b_slash_segment() {
        let headerless = "\
--- a/one.txt
+++ b/one.txt
@@ -1 +1 @@
-x
+y
--- a/two.txt
+++ b/two.txt
@@ -1 +1 @@
-a
+b
";
        let files = parse_patch(headerless);
        assert_eq!(files.len(), 2);
        assert_eq!(files[0].path, "one.txt");
        assert_eq!(files[1].path, "two.txt");

        let tricky = "\
diff --git a/foo b/bar.rs b/foo b/bar.rs
--- a/foo b/bar.rs
+++ b/foo b/bar.rs
@@ -1 +1 @@
-1
+2
";
        let files = parse_patch(tricky);
        assert_eq!(files.len(), 1);
        assert_eq!(files[0].path, "foo b/bar.rs");
        assert_eq!(files[0].old_path, None);

        let dash_in_hunk = "\
--- a/doc.md
+++ b/doc.md
@@ -1,2 +1,2 @@
--- old rule
+*** new rule
 context
";
        let files = parse_patch(dash_in_hunk);
        assert_eq!(files.len(), 1);
        assert_eq!(files[0].path, "doc.md");
        assert_eq!(files[0].hunks[0].lines[0].kind, DiffLineKind::Removed);
        assert_eq!(files[0].hunks[0].lines[0].text, "-- old rule");

        let blank_context_and_overflow = "\
--- a/f.txt
+++ b/f.txt
@@ -1,3 +1,3 @@
 a

-b
+c
--- a/g.txt
+++ b/g.txt
@@ -18446744073709551615,2 +18446744073709551615,2 @@
 x
-y
+z
";
        let files = parse_patch(blank_context_and_overflow);
        assert_eq!(files.len(), 2);
        assert_eq!(files[0].path, "f.txt");
        assert_eq!(files[0].hunks[0].lines.len(), 4);
        assert_eq!(files[0].hunks[0].lines[1].kind, DiffLineKind::Context);
        assert_eq!(files[0].hunks[0].lines[1].text, "");
        assert_eq!(files[0].hunks[0].lines[2].old_lineno, Some(3));
        assert_eq!(files[0].hunks[0].lines[3].new_lineno, Some(3));
        assert_eq!(files[1].path, "g.txt");
        assert_eq!(files[1].hunks[0].lines[1].old_lineno, Some(usize::MAX));
        assert_eq!(files[1].hunks[0].lines[2].new_lineno, Some(usize::MAX));
    }

    #[test]
    fn collapse_globs_match_basename_and_relative_path_and_skip_invalid_globs() {
        let patch = "\
diff --git a/Cargo.lock b/Cargo.lock
--- a/Cargo.lock
+++ b/Cargo.lock
@@ -1 +1 @@
-a
+b
diff --git a/packages/app/bun.lock b/packages/app/bun.lock
--- a/packages/app/bun.lock
+++ b/packages/app/bun.lock
@@ -1 +1 @@
-a
+b
diff --git a/dist/bundle.js b/dist/bundle.js
--- a/dist/bundle.js
+++ b/dist/bundle.js
@@ -1 +1 @@
-a
+b
diff --git a/src/bundle.js b/src/bundle.js
--- a/src/bundle.js
+++ b/src/bundle.js
@@ -1 +1 @@
-a
+b
";
        let mut view = DiffView::thread_panel();
        view.set_patch(
            patch.to_owned(),
            false,
            None,
            Vec::new(),
            &[
                "*.lock".to_owned(),
                "dist/*.js".to_owned(),
                "[invalid".to_owned(),
            ],
        );
        assert_eq!(view.body, DiffBody::Loaded);
        assert!(view.is_collapsed(&view.files[0]));
        assert!(view.is_collapsed(&view.files[1]));
        assert!(view.is_collapsed(&view.files[2]));
        assert!(!view.is_collapsed(&view.files[3]));

        assert!(view.toggle_fold());
        assert!(!view.is_collapsed(&view.files[0]));
        assert!(view.select_next_file());
        assert_eq!(view.selected_file, 1);
        assert!(view.select_last_file());
        assert_eq!(view.selected_file, 3);
        assert!(!view.select_next_file());
        assert!(view.select_first_file());
        assert_eq!(view.selected_file, 0);

        view.reapply_collapse(&["src/*.js".to_owned()]);
        assert!(!view.is_collapsed(&view.files[0]));
        assert!(view.is_collapsed(&view.files[3]));
    }

    #[test]
    fn diff_tab_steps_and_wraps() {
        assert_eq!(DiffTab::Turn.step(1), DiffTab::Thread);
        assert_eq!(DiffTab::Branch.step(1), DiffTab::Turn);
        assert_eq!(DiffTab::Turn.step(-1), DiffTab::Branch);
    }

    #[test]
    fn open_diff_in_pager_uses_popup_outside_a_thread() {
        use ratatui::layout::Size;
        use stead_protocol::request::RequestBody;
        use stead_protocol::terminal::TerminalOnExit;

        use super::{App, Effect};
        use crate::config::{ClientState, View};

        let mut app = App::new("/work/stead".to_owned(), ClientState::default());
        app.size = Size::new(120, 40);
        app.view = Some(View::NeedsYou);
        assert!(app.thread.is_none());

        let effects = app.open_diff_in_pager("diff --git a/a b/a\n-old\n+new\n");
        let open = effects
            .into_iter()
            .find_map(|effect| match effect {
                Effect::Request(RequestBody::TerminalOpen(open)) => Some(open),
                _ => None,
            })
            .expect("should open an ephemeral popup terminal");
        assert!(open.ephemeral);
        assert!(open.thread_id.is_none());
        assert_eq!(open.on_exit, TerminalOnExit::Close);
        let cmd = open.command.as_deref().unwrap();
        assert!(
            cmd.contains("${PAGER:-less -R}") && cmd.contains("{file}"),
            "{cmd}"
        );
        assert_eq!(
            open.input_file.as_ref().unwrap().bytes,
            b"diff --git a/a b/a\n-old\n+new\n"
        );

        // Second call while a popup is already open does not spawn a second terminal.
        let second = app.open_diff_in_pager("diff --git a/b b/b\n-x\n+y\n");
        assert!(
            !second
                .iter()
                .any(|e| matches!(e, Effect::Request(RequestBody::TerminalOpen(_))))
        );

        // Guard also holds inside an open Thread when covered by a popup or full-screen Terminal.
        app.thread = Some(crate::app::open_thread::OpenThread::new(
            stead_protocol::thread_log::ThreadId::new("t1"),
        ));
        let in_thread_popup = app.open_diff_in_pager("diff --git a/c b/c\n-1\n+2\n");
        assert!(
            !in_thread_popup
                .iter()
                .any(|e| matches!(e, Effect::Request(RequestBody::TerminalOpen(_))))
        );
        app.terminal_popup = None;
        let _ = app.open_full_screen_terminal(
            stead_protocol::terminal::TerminalId::new("fs"),
            "Sign in".to_owned(),
        );
        let in_thread_fs = app.open_diff_in_pager("diff --git a/d b/d\n-3\n+4\n");
        assert!(
            !in_thread_fs
                .iter()
                .any(|e| matches!(e, Effect::Request(RequestBody::TerminalOpen(_))))
        );
    }

    #[test]
    fn stale_response_with_identical_request_body_is_ignored_by_request_id() {
        use stead_client::RequestId;
        use stead_protocol::request::{Outcome, ResponseBody};
        use stead_protocol::thread_log::ThreadId;

        use super::{App, Effect};
        use crate::app::open_thread::OpenThread;
        use crate::config::ClientState;

        let mut app = App::new("/work/stead".to_owned(), ClientState::default());
        app.thread = Some(OpenThread::new(ThreadId::new("t1")));
        app.panel = true;

        let send = |app: &mut App, tab: DiffTab, raw_id: u64| -> RequestId {
            let Some(Effect::Request(body)) = app.request_diff_tab(tab) else {
                panic!("expected ThreadDiff request");
            };
            let id = RequestId(raw_id);
            app.requested(id, body);
            id
        };

        let id1 = send(&mut app, DiffTab::Uncommitted, 1);
        let _id2 = send(&mut app, DiffTab::Branch, 2);
        let id3 = send(&mut app, DiffTab::Uncommitted, 3);

        // Response for #1 has the same RequestBody as #3, but must be dropped.
        app.diff_answered(
            id1,
            Outcome::Result(ResponseBody::ThreadDiff {
                patch: "diff --git a/stale.rs b/stale.rs\n--- a/stale.rs\n+++ b/stale.rs\n@@ -1 +1 @@\n-old\n+stale\n".to_owned(),
                truncated: false,
                base_ref: None,
                labeled_turns: Vec::new(),
            }),
        );
        assert_eq!(app.diff.body, DiffBody::Loading);

        app.diff_answered(
            id3,
            Outcome::Result(ResponseBody::ThreadDiff {
                patch: "diff --git a/fresh.rs b/fresh.rs\n--- a/fresh.rs\n+++ b/fresh.rs\n@@ -1 +1 @@\n-old\n+fresh\n".to_owned(),
                truncated: false,
                base_ref: None,
                labeled_turns: Vec::new(),
            }),
        );
        assert_eq!(app.diff.body, DiffBody::Loaded);
        assert_eq!(app.diff.files[0].path, "fresh.rs");
    }

    #[test]
    fn page_scroll_uses_viewport_height_line_scroll_and_gg_g_work_on_single_file() {
        use ratatui::layout::Size;
        use stead_protocol::request::{DiffTurnLabel, DiffTurnLabelKind};
        use stead_protocol::thread_log::TurnId;

        use super::App;
        use crate::app::Focus;
        use crate::config::ClientState;
        use crate::keymap::Action;

        let mut patch = String::new();
        for f in 1..=3 {
            patch.push_str(&format!(
                "diff --git a/f{f}.rs b/f{f}.rs\n--- a/f{f}.rs\n+++ b/f{f}.rs\n@@ -1,6 +1,6 @@\n"
            ));
            for i in 1..=6 {
                patch.push_str(&format!(" line_{f}_{i}\n"));
            }
        }
        let mut app = App::new("/work/stead".to_owned(), ClientState::default());
        app.size = Size::new(60, 20);
        app.panel = true;
        app.focus = Focus::Panel;
        app.diff.set_patch(
            patch,
            false,
            Some("origin/main".to_owned()),
            vec![DiffTurnLabel {
                turn_id: TurnId::new("t1"),
                kind: DiffTurnLabelKind::Pulled,
            }],
            &[],
        );
        app.diff.truncated = true;

        let view = app.view();
        let hunks_h = crate::render::diff_hunks_height(&view, app.size);
        assert!(hunks_h < 10, "expected short viewport, got {hunks_h}");

        // PageDown steps by viewport height - 1 so no row is skipped.
        app.scroll_diff_page(false);
        assert_eq!(app.diff.scroll, hunks_h.saturating_sub(1).max(1));

        // J/K keys route through plain_key to single-line hunk scrolling.
        let before = app.diff.scroll;
        let press = |c: char| {
            crate::app::AppInput::Tty(ratatui::crossterm::event::Event::Key(
                ratatui::crossterm::event::KeyEvent::new(
                    ratatui::crossterm::event::KeyCode::Char(c),
                    ratatui::crossterm::event::KeyModifiers::SHIFT,
                ),
            ))
        };
        let _ = app.handle(press('J'));
        assert_eq!(app.diff.scroll, before + 1);
        let _ = app.handle(press('K'));
        assert_eq!(app.diff.scroll, before);

        // Single-file diff: g g scrolls to 0 and G scrolls to max_scroll.
        let mut single = String::from(
            "diff --git a/one.rs b/one.rs\n--- a/one.rs\n+++ b/one.rs\n@@ -1,30 +1,30 @@\n",
        );
        for i in 1..=30 {
            single.push_str(&format!(" line_{i}\n"));
        }
        app.diff.set_patch(single, false, None, Vec::new(), &[]);
        let max = app.diff_max_scroll();
        assert!(max > 0);
        app.move_in_diff(Action::SelectLast);
        assert_eq!(app.diff.scroll, max);
        app.move_in_diff(Action::SelectFirst);
        assert_eq!(app.diff.scroll, 0);
    }

    #[test]
    fn open_diff_turn_none_clears_previous_turn_id() {
        use stead_protocol::Timestamp;
        use stead_protocol::thread_log::{
            CheckpointRef, Entry, EntryBody, Item, ItemId, ItemKind, Origin, ThreadId, TurnId,
        };

        use super::App;
        use crate::app::open_thread::OpenThread;
        use crate::config::ClientState;

        let mut app = App::new("/work/stead".to_owned(), ClientState::default());
        let mut thread = OpenThread::new(ThreadId::new("t1"));
        let ts: Timestamp = "2026-12-24T12:00:00.000Z".parse().unwrap();
        let make = |seq: u64, turn: &str, id: &str| Entry {
            seq,
            timestamp: ts,
            turn_id: Some(TurnId::new(turn)),
            body: EntryBody::Create {
                item: Item {
                    id: ItemId::new(id),
                    turn_id: None,
                    scope: None,
                    session_index: 0,
                    anchor: None,
                    origin: Origin::Live,
                    rewound_by: None,
                    resolution: None,
                    kind: ItemKind::TurnDiff {
                        start_ref: CheckpointRef::new("s"),
                        end_ref: CheckpointRef::new("e"),
                    },
                },
            },
        };
        thread.fold(&make(1, "turn_1", "i1"), None, false);
        thread.fold(&make(2, "turn_2", "i2"), None, false);
        thread.loaded = true;
        app.thread = Some(thread);

        let _ = app.open_diff_turn(Some(TurnId::new("turn_1")));
        assert_eq!(app.diff_turn_id, Some(TurnId::new("turn_1")));

        let _ = app.open_diff_turn(None);
        assert_eq!(app.diff_turn_id, Some(TurnId::new("turn_2")));
    }
}
