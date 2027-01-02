//! The composer's `/`, `$`, and `@` popover and Suggested reply state.
//!
//! Commands list Stead's own (`/model`, `/clear`, `/fork`) ahead of the Harness's advertised
//! commands and skills (`commands_changed`), skipping TUI-only commands and letting Stead win name
//! clashes. `$` lists skills only. `@` queries `file_search` on the open Thread's Project or
//! directory.

use std::collections::{BTreeMap, BTreeSet};
use std::ops::Range;

use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use stead_client::RequestId;
use stead_protocol::project::ProjectId;
use stead_protocol::request::{FileSearchMatch, Outcome, RequestBody, ResponseBody};
use stead_protocol::thread::{HarnessCommand, HarnessCommandKind};
use stead_protocol::thread_log::ThreadId;

use super::{App, Effect, Memory};
use crate::composer::{Chip, ChipKind, KnownChips};
use crate::keymap::{ComposerMode, Context};

/// Capability name announced by a Harness that emits Suggested replies.
const SUGGESTED_REPLIES: &str = "suggested_replies";

/// Stead's own slash commands, always listed first and winning any name clash.
const STEAD_COMMANDS: [(&str, &str); 3] = [
    ("model", "Change the model for this Thread"),
    (
        "clear",
        "Start a Fresh session; earlier messages stay visible",
    ),
    ("fork", "Fork this Thread from the last completed reply"),
];

/// What kind of popover is showing.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum PopoverKind {
    /// `/` at the start of the composer: Stead's commands, then Harness commands and skills.
    Commands,
    /// `$`: skills only.
    Skills,
    /// `@`: fuzzy file search on the Thread's Project or directory.
    Files,
}

impl PopoverKind {
    pub(crate) fn title(self) -> &'static str {
        match self {
            Self::Commands => " Commands and skills ",
            Self::Skills => " Skills ",
            Self::Files => " Files ",
        }
    }
}

/// One row shown in the popover.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct PopoverItem {
    pub(crate) kind: ChipKind,
    /// Command/skill name (without sigil) or Project-relative file path.
    pub(crate) name: String,
    /// One-line description for commands and skills (empty for files).
    pub(crate) description: String,
    /// Right-aligned source label (empty for files).
    pub(crate) source: String,
    /// Character indices in `name` that matched the typed query.
    pub(crate) matches: Vec<usize>,
}

/// Snapshot of the popover to draw for the current frame.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct PopoverView {
    pub(crate) kind: PopoverKind,
    pub(crate) items: Vec<PopoverItem>,
    pub(crate) selected: usize,
    /// First visible row index for scrolling.
    pub(crate) scroll: usize,
    /// True while `@` is awaiting the first `file_search` response for the current query.
    pub(crate) loading: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum TrackedFileSearch {
    Queued(RequestBody),
    InFlight(RequestId),
}

#[derive(Clone, Debug, Default)]
struct FileSearchState {
    items: Vec<FileSearchMatch>,
    loading: bool,
    request: Option<TrackedFileSearch>,
    last_body: Option<RequestBody>,
}

impl FileSearchState {
    fn clear(&mut self) {
        *self = Self::default();
    }

    fn begin(&mut self, body: RequestBody) -> Option<Effect> {
        if self.last_body.as_ref() == Some(&body) {
            return None;
        }
        self.items.clear();
        self.loading = true;
        self.request = Some(TrackedFileSearch::Queued(body.clone()));
        self.last_body = Some(body.clone());
        Some(Effect::Request(body))
    }

    fn requested(&mut self, id: RequestId, body: &RequestBody) {
        if matches!(&self.request, Some(TrackedFileSearch::Queued(queued)) if queued == body) {
            self.request = Some(TrackedFileSearch::InFlight(id));
        }
    }

    fn take_if_in_flight(&mut self, request_id: RequestId) -> bool {
        if matches!(self.request, Some(TrackedFileSearch::InFlight(id)) if id == request_id) {
            self.request = None;
            self.loading = false;
            return true;
        }
        false
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct TokenKey {
    start: usize,
    trigger: char,
    query: String,
}

/// Transient state for the composer's popover and recognized chip names.
#[derive(Clone, Debug, Default)]
pub(crate) struct PopoverState {
    /// `(start_byte, trigger)` of the token whose popover `Esc` closed.
    dismissed_token: Option<(usize, char)>,
    /// Last active token seen, so moving to a new token resets selection and scroll.
    last_token: Option<TokenKey>,
    selected: usize,
    scroll: usize,
    files: FileSearchState,
    /// Project paths returned by `file_search` or accepted from `@`, keyed by Thread.
    known_files: BTreeMap<ThreadId, BTreeSet<String>>,
    /// Names currently recognized as chips in the open composer and sent messages.
    pub(crate) known: KnownChips,
    /// Snapshot of the popover prepared for the current frame.
    pub(crate) shown: Option<PopoverView>,
}

impl PopoverState {
    pub(crate) fn clear_open(&mut self) {
        self.dismissed_token = None;
        self.last_token = None;
        self.selected = 0;
        self.scroll = 0;
        self.files.clear();
        self.shown = None;
    }

    pub(crate) fn forget_thread(&mut self, thread_id: &ThreadId) {
        self.known_files.remove(thread_id);
    }
}

/// Active trigger token around the composer cursor.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Token {
    range: Range<usize>,
    kind: PopoverKind,
    trigger: char,
    query: String,
}

impl App {
    /// Whether the open Thread's composer currently owns keyboard input.
    fn composer_ready(&self) -> bool {
        self.focus_tracker.is_focused()
            && self.thread.is_some()
            && matches!(self.context(), Context::Composer(_))
    }

    /// Whether the composer can show a popover right now (INSERT/EMACS, focused, uncovered, and
    /// not locked by a choices-only or submitting docked question).
    fn popover_allowed(&self) -> bool {
        self.composer_ready()
            && self.shown_composer().mode() != ComposerMode::Normal
            && !self.is_question_composer_locked()
    }

    /// The active `/`, `$`, or `@` token at the composer cursor, if one applies.
    fn active_popover_token(&self) -> Option<Token> {
        if !self.popover_allowed() {
            return None;
        }
        let composer = self.shown_composer();
        let range = composer.token_at_cursor()?;
        let text = composer.text();
        let trigger = text[range.start..].chars().next()?;
        let in_subagent = self.view().open_subagent().is_some();
        let in_question = self.is_answering_question();
        if in_question && !self.question_allows_free_text() {
            return None;
        }
        let kind = match trigger {
            '/' if range.start == 0 && !in_subagent && !in_question => PopoverKind::Commands,
            '$' if !in_subagent && !in_question => PopoverKind::Skills,
            '@' => PopoverKind::Files,
            _ => return None,
        };
        let query = text[range.start + trigger.len_utf8()..composer.cursor()].to_owned();
        Some(Token {
            range,
            kind,
            trigger,
            query,
        })
    }

    /// The Suggested reply to display in the open Thread's empty composer, if live capabilities
    /// include `suggested_replies` and this exact text hasn't been dismissed on this Device.
    pub(super) fn active_suggestion(&self) -> Option<&str> {
        let thread = self.thread.as_ref()?;
        if !thread.subagents.is_empty() || self.is_editing_pending() || self.is_answering_question()
        {
            return None;
        }
        let thread_id = &thread.id;
        let record = self.index.thread(thread_id)?;
        if !record
            .capabilities
            .iter()
            .any(|cap| cap == SUGGESTED_REPLIES)
        {
            return None;
        }
        let text = record.suggested_reply.as_deref()?.trim();
        if text.is_empty() {
            return None;
        }
        if self
            .state
            .dismissed_suggestions
            .get(thread_id)
            .map(String::as_str)
            == Some(text)
        {
            return None;
        }
        Some(text)
    }

    /// Builds the popover view for rendering, or `None` when no popover should show.
    pub(super) fn popover_view(&self) -> Option<PopoverView> {
        let token = self.active_popover_token()?;
        if self.popover.dismissed_token == Some((token.range.start, token.trigger)) {
            return None;
        }
        let (items, loading) = match token.kind {
            PopoverKind::Commands => (self.command_items(&token.query, false), false),
            PopoverKind::Skills => (self.command_items(&token.query, true), false),
            PopoverKind::Files => {
                let items = self.file_items(&token.query);
                let loading = self.popover.files.loading && items.is_empty();
                (items, loading)
            }
        };
        if items.is_empty() && !loading {
            return None;
        }
        let selected = self.popover.selected.min(items.len().saturating_sub(1));
        let scroll = self.popover.scroll.min(selected);
        Some(PopoverView {
            kind: token.kind,
            items,
            selected,
            scroll,
            loading,
        })
    }

    fn command_items(&self, query: &str, skills_only: bool) -> Vec<PopoverItem> {
        let Some(thread) = self.thread.as_ref() else {
            return Vec::new();
        };
        let record = self.index.thread(&thread.id);
        let harness = record.map_or("", |r| r.harness());
        let mut seen = BTreeSet::new();
        let mut raw = Vec::new();

        for (name, description) in STEAD_COMMANDS {
            seen.insert(name.to_owned());
            if !skills_only {
                raw.push((
                    ChipKind::Command,
                    name.to_owned(),
                    description.to_owned(),
                    "Stead".to_owned(),
                ));
            }
        }

        if let Some(record) = record {
            for cmd in &record.commands {
                if skills_only && cmd.kind != HarnessCommandKind::Skill {
                    continue;
                }
                if is_tui_only(cmd) || !seen.insert(cmd.name.clone()) {
                    continue;
                }
                let kind = match cmd.kind {
                    HarnessCommandKind::Skill => ChipKind::Skill,
                    _ => ChipKind::Command,
                };
                let description = cmd
                    .description
                    .clone()
                    .filter(|d| !d.trim().is_empty())
                    .or_else(|| cmd.argument_hint.clone())
                    .unwrap_or_default();
                let source = source_label(harness, kind);
                raw.push((kind, cmd.name.clone(), description, source));
            }
        }

        let mut scored: Vec<_> = raw
            .into_iter()
            .filter_map(|(kind, name, description, source)| {
                let (score, matches) = fuzzy_match(query, &name)?;
                Some((
                    score,
                    PopoverItem {
                        kind,
                        name,
                        description,
                        source,
                        matches,
                    },
                ))
            })
            .collect();
        if !query.is_empty() {
            scored.sort_by_key(|(score, _)| std::cmp::Reverse(*score));
        }
        scored.into_iter().map(|(_, item)| item).collect()
    }

    fn file_items(&self, query: &str) -> Vec<PopoverItem> {
        self.popover
            .files
            .items
            .iter()
            .map(|entry| {
                let matches = fuzzy_match_with_limit(query, &entry.path, false)
                    .map(|(_, matches)| matches)
                    .unwrap_or_default();
                PopoverItem {
                    kind: ChipKind::File,
                    name: entry.path.clone(),
                    description: String::new(),
                    source: String::new(),
                    matches,
                }
            })
            .collect()
    }

    /// Recomputes `known` chips for the open Thread (or Subagent View), clears stale popover
    /// dismissal/selection when the cursor leaves its token, dispatches `file_search` when an
    /// `@` token is active, and snapshots the popover view for rendering.
    pub(super) fn sync_popover(&mut self) -> Option<Effect> {
        let prev_known = self.popover.known.clone();
        self.popover.known = self.compute_known_chips();
        if self.popover.known != prev_known && self.thread.is_some() {
            let known = self.popover.known.clone();
            self.composer_mut().recognize_chips(&known, true);
        }

        let effect = self.sync_popover_token();
        self.popover.shown = self.popover_view();
        effect
    }

    /// Refreshes `known` chips immediately (for example after opening a Thread so its saved Draft
    /// can recognize chips right away).
    pub(super) fn refresh_known_chips(&mut self) {
        self.popover.known = self.compute_known_chips();
    }

    fn sync_popover_token(&mut self) -> Option<Effect> {
        let Some(token) = self.active_popover_token() else {
            self.popover.dismissed_token = None;
            self.popover.last_token = None;
            self.popover.selected = 0;
            self.popover.scroll = 0;
            self.popover.files.clear();
            return None;
        };

        let token_id = (token.range.start, token.trigger);
        if self
            .popover
            .dismissed_token
            .is_some_and(|dismissed| dismissed != token_id)
        {
            self.popover.dismissed_token = None;
        }
        let key = TokenKey {
            start: token.range.start,
            trigger: token.trigger,
            query: token.query.clone(),
        };
        if self.popover.last_token.as_ref() != Some(&key) {
            self.popover.last_token = Some(key);
            self.popover.selected = 0;
            self.popover.scroll = 0;
        }
        if token.kind != PopoverKind::Files || self.popover.dismissed_token == Some(token_id) {
            if token.kind != PopoverKind::Files {
                self.popover.files.clear();
            }
            return None;
        }

        let thread_id = self.thread.as_ref()?.id.clone();
        let record = self.index.thread(&thread_id)?;
        let project_id = record.project_id.clone().map(ProjectId::new);
        let cwd = (!record.cwd.is_empty()).then(|| record.cwd.clone());
        if project_id.is_none() && cwd.is_none() {
            self.popover.files.clear();
            return None;
        }
        let body = RequestBody::FileSearch {
            project_id,
            cwd,
            query: token.query,
            limit: None,
        };
        self.popover.files.begin(body)
    }

    pub(super) fn compute_known_chips_for(
        &self,
        thread_id: &ThreadId,
        in_subagent: bool,
    ) -> KnownChips {
        let mut known = KnownChips::default();
        if let Some(files) = self.popover.known_files.get(thread_id) {
            known.files.clone_from(files);
        }
        if in_subagent {
            return known;
        }
        for (name, _) in STEAD_COMMANDS {
            known.commands.insert((*name).to_owned());
        }
        if let Some(record) = self.index.thread(thread_id) {
            for cmd in &record.commands {
                if is_tui_only(cmd) {
                    continue;
                }
                match cmd.kind {
                    HarnessCommandKind::Skill => {
                        if !STEAD_COMMANDS.iter().any(|(name, _)| *name == cmd.name) {
                            known.skills.insert(cmd.name.clone());
                        }
                    }
                    _ => {
                        if !known.commands.contains(&cmd.name) {
                            known.commands.insert(cmd.name.clone());
                        }
                    }
                }
            }
        }
        known
    }

    fn compute_known_chips(&self) -> KnownChips {
        let Some(thread) = self.thread.as_ref() else {
            return KnownChips::default();
        };
        self.compute_known_chips_for(
            &thread.id,
            !thread.subagents.is_empty() || self.is_answering_question(),
        )
    }

    /// Handles keys owned by the open popover or Suggested reply before keymap resolution.
    /// Returns `Some(effects)` when the key was consumed.
    pub(super) fn handle_popover_or_suggestion_key(
        &mut self,
        key: KeyEvent,
    ) -> Option<Vec<Effect>> {
        if !self.composer_ready() {
            return None;
        }

        // 1. An open popover takes navigation, accept, and Esc (Shift-Tab falls through).
        if let Some(token) = self.active_popover_token()
            && self.popover.dismissed_token != Some((token.range.start, token.trigger))
            && let Some(popover) = self.popover_view()
        {
            let count = popover.items.len();
            match (key.code, key.modifiers) {
                (KeyCode::Esc, KeyModifiers::NONE) => {
                    self.popover.dismissed_token = Some((token.range.start, token.trigger));
                    return Some(Vec::new());
                }
                (KeyCode::Down, KeyModifiers::NONE)
                | (KeyCode::Char('n'), KeyModifiers::CONTROL)
                    if count > 0 =>
                {
                    let next = (popover.selected + 1) % count;
                    self.set_popover_selection(next);
                    return Some(Vec::new());
                }
                (KeyCode::Up, KeyModifiers::NONE) | (KeyCode::Char('p'), KeyModifiers::CONTROL)
                    if count > 0 =>
                {
                    let next = (popover.selected + count - 1) % count;
                    self.set_popover_selection(next);
                    return Some(Vec::new());
                }
                (KeyCode::Tab | KeyCode::Enter, KeyModifiers::NONE) if count > 0 => {
                    let item = &popover.items[popover.selected];
                    self.accept_popover_item(token.range, item);
                    return Some(Vec::new());
                }
                _ => {}
            }
        }

        // 2. A Suggested reply in an empty composer accepts on Tab / Right and dismisses on Esc.
        if self.shown_composer().text().is_empty()
            && let Some(suggestion) = self.active_suggestion().map(str::to_owned)
        {
            match (key.code, key.modifiers) {
                (KeyCode::Tab | KeyCode::Right, KeyModifiers::NONE) => {
                    self.start_composer();
                    let known = self.popover.known.clone();
                    let composer = self.composer_mut();
                    composer.replace(&suggestion);
                    composer.recognize_chips(&known, false);
                    return Some(Vec::new());
                }
                (KeyCode::Esc, KeyModifiers::NONE) => {
                    let thread_id = self.thread.as_ref()?.id.clone();
                    return Some(vec![self.remember(Memory::SuggestionDismissed {
                        thread_id,
                        text: suggestion,
                    })]);
                }
                _ => {}
            }
        }

        None
    }

    fn set_popover_selection(&mut self, selected: usize) {
        self.popover.selected = selected;
        if selected < self.popover.scroll {
            self.popover.scroll = selected;
        } else {
            let max_rows = crate::render::popover::MAX_ROWS;
            if selected >= self.popover.scroll + max_rows {
                self.popover.scroll = selected + 1 - max_rows;
            }
        }
    }

    /// Accepts row `index` from the currently visible popover (for example when clicked).
    pub(super) fn accept_popover_index(&mut self, index: usize) {
        if !self.composer_ready() {
            return;
        }
        if let Some(token) = self.active_popover_token()
            && self.popover.dismissed_token != Some((token.range.start, token.trigger))
            && let Some(popover) = self.popover_view()
            && let Some(item) = popover.items.get(index)
        {
            self.accept_popover_item(token.range, item);
        }
    }

    fn accept_popover_item(&mut self, range: Range<usize>, item: &PopoverItem) {
        let raw = match item.kind {
            ChipKind::Command => format!("/{}", item.name),
            ChipKind::Skill => format!("${}", item.name),
            ChipKind::File => {
                if let Some(thread_id) = self.view().open_thread() {
                    self.popover
                        .known_files
                        .entry(thread_id.clone())
                        .or_default()
                        .insert(item.name.clone());
                }
                format!("@{}", item.name)
            }
            ChipKind::Image => return,
        };
        let at = range.start;
        self.composer_mut()
            .replace_range_with_chip(range, &Chip::new(item.kind, &raw));
        self.popover.clear_open();
        if item.kind == ChipKind::File {
            self.attach_mention(at, &item.name);
        }
    }

    /// Attaches the image of an `@` mention that was typed out, whose chip was made at `chip`.
    pub(super) fn attach_typed(&mut self, chip: Option<Range<usize>>) {
        let Some(chip) = chip else {
            return;
        };
        let text = self.shown_composer().text().get(chip.clone());
        if let Some(path) = text.and_then(|it| it.strip_prefix('@')) {
            let path = path.to_owned();
            self.attach_mention(chip.start, &path);
        }
    }

    /// Runs a Stead-owned slash command (`/model`, `/clear`, `/fork`) instead of sending it to
    /// the Harness. Returns `None` for any other message.
    pub(super) fn send_stead_command(&mut self, text: &str) -> Option<Vec<Effect>> {
        match text.trim() {
            "/model" => Some(self.open_thread_options(super::ThreadOptionField::Model)),
            "/fork" => Some(self.fork_last_reply(text)),
            "/clear" => {
                let thread_id = self.thread.as_ref()?.id.clone();
                Some(vec![Effect::Request(RequestBody::ThreadFreshSession {
                    thread_id,
                    on_background_work: None,
                })])
            }
            _ => None,
        }
    }

    /// Rewrites known `$name` skills outside code into the open Thread's Harness skill syntax.
    pub(super) fn rewrite_skills(&self, text: &str) -> String {
        let Some(thread) = self.thread.as_ref() else {
            return text.to_owned();
        };
        let harness = self
            .index
            .thread(&thread.id)
            .map_or("", |record| record.harness());
        crate::composer::rewrite_skills(text, harness, &self.popover.known.skills)
    }

    /// Records the request id assigned to an outgoing popover `FileSearch`.
    pub(super) fn popover_requested(&mut self, id: RequestId, body: &RequestBody) {
        self.popover.files.requested(id, body);
    }

    /// Whether `request_id` is the popover's latest in-flight `FileSearch` request.
    pub(super) fn popover_is_in_flight(&self, request_id: RequestId) -> bool {
        matches!(self.popover.files.request, Some(TrackedFileSearch::InFlight(id)) if id == request_id)
    }

    /// Applies a `FileSearch` response when it matches the popover's latest in-flight request.
    pub(super) fn popover_answered(&mut self, request_id: RequestId, outcome: Outcome) -> bool {
        if !self.popover.files.take_if_in_flight(request_id) {
            return false;
        }
        self.changed = true;
        match outcome {
            Outcome::Result(ResponseBody::FileSearchResults { matches, .. }) => {
                if let Some(thread_id) = self.view().open_thread() {
                    let known = self
                        .popover
                        .known_files
                        .entry(thread_id.clone())
                        .or_default();
                    for entry in &matches {
                        known.insert(entry.path.clone());
                    }
                }
                self.popover.files.items = matches;
            }
            Outcome::Error(_) | Outcome::Result(_) => {
                self.popover.files.items.clear();
            }
        }
        true
    }
}

/// Commands that only a Harness's own TUI can run and are therefore hidden from `/`.
fn is_tui_only(command: &HarnessCommand) -> bool {
    if command.kind != HarnessCommandKind::Command {
        return false;
    }
    matches!(
        command.name.as_str(),
        "add-dir"
            | "branch"
            | "cd"
            | "chrome"
            | "color"
            | "copy"
            | "desktop"
            | "diff"
            | "exit"
            | "export"
            | "help"
            | "hotkeys"
            | "ide"
            | "keybindings"
            | "keymap"
            | "login"
            | "logout"
            | "mobile"
            | "mouse"
            | "pets"
            | "quit"
            | "radio"
            | "raw"
            | "remote-control"
            | "resume"
            | "rewind"
            | "scoped-models"
            | "scroll-speed"
            | "settings"
            | "statusline"
            | "stickers"
            | "teleport"
            | "terminal-setup"
            | "theme"
            | "tui"
            | "vim"
            | "voice"
    )
}

fn source_label(harness: &str, kind: ChipKind) -> String {
    let short = match harness {
        "claude" => "Claude",
        "codex" => "Codex",
        "gemini" => "Gemini",
        "copilot" => "Copilot",
        "freehand" => "FreeHand",
        "" => "harness",
        other => other,
    };
    match kind {
        ChipKind::Skill if harness.is_empty() => "skill".to_owned(),
        ChipKind::Skill => format!("{short} skill"),
        _ => short.to_owned(),
    }
}

/// Case-insensitive fuzzy match returning `(score, matched_char_indices)` in `name`.
fn fuzzy_match(query: &str, name: &str) -> Option<(i32, Vec<usize>)> {
    fuzzy_match_with_limit(query, name, true)
}

/// Case-insensitive fuzzy match returning `(score, matched_char_indices)` in `name`.
/// When `enforce_spread` is false, any subsequence match is accepted (for highlighting paths
/// already matched by Steady's `file_search`).
fn fuzzy_match_with_limit(
    query: &str,
    name: &str,
    enforce_spread: bool,
) -> Option<(i32, Vec<usize>)> {
    if query.is_empty() {
        return Some((0, Vec::new()));
    }
    let query_lower: Vec<char> = query.chars().flat_map(char::to_lowercase).collect();
    let name_chars: Vec<char> = name.chars().collect();
    let mut lower_chars = Vec::with_capacity(name_chars.len());
    let mut orig_index = Vec::with_capacity(name_chars.len());
    for (idx, ch) in name_chars.iter().enumerate() {
        for lower in ch.to_lowercase() {
            lower_chars.push(lower);
            orig_index.push(idx);
        }
    }
    let qlen = query_lower.len();
    let base = lower_chars
        .iter()
        .rposition(|&ch| ch == '/')
        .map_or(0, |idx| idx + 1);

    let find_slice = |from: usize| -> Option<usize> {
        lower_chars[from..]
            .windows(qlen)
            .position(|window| window == query_lower.as_slice())
            .map(|offset| from + offset)
    };
    let indices_of = |start: usize| -> Vec<usize> {
        let mut indices = Vec::with_capacity(qlen);
        for &idx in &orig_index[start..start + qlen] {
            if indices.last() != Some(&idx) {
                indices.push(idx);
            }
        }
        indices
    };

    if let Some(pos) = find_slice(base) {
        if pos == base {
            return Some((100, indices_of(pos)));
        }
        let orig = orig_index[pos];
        let is_boundary = orig > 0 && matches!(name_chars[orig - 1], '-' | '_' | '.');
        return Some((if is_boundary { 90 } else { 70 }, indices_of(pos)));
    }
    if let Some(pos) = find_slice(0) {
        return Some((60, indices_of(pos)));
    }

    let mut positions = Vec::with_capacity(qlen);
    let mut from = 0;
    for target in query_lower {
        let offset = lower_chars[from..].iter().position(|&ch| ch == target)?;
        let pos = from + offset;
        let orig = orig_index[pos];
        if positions.last() != Some(&orig) {
            positions.push(orig);
        }
        from = pos + 1;
    }
    let spread = positions.last().copied().unwrap_or(0) - positions.first().copied().unwrap_or(0);
    let spread = i32::try_from(spread).unwrap_or(i32::MAX);
    if enforce_spread {
        let limit = i32::try_from(qlen)
            .unwrap_or(i32::MAX)
            .saturating_mul(3)
            .saturating_add(4);
        return (spread < limit).then_some((40 - spread, positions));
    }
    Some((40_i32.saturating_sub(spread), positions))
}

#[cfg(test)]
mod tests {
    use super::{fuzzy_match, fuzzy_match_with_limit};

    #[test]
    fn fuzzy_match_ranks_prefix_boundary_substring_and_subsequence() {
        let (prefix, p_idx) = fuzzy_match("mod", "model").unwrap();
        let (boundary, b_idx) = fuzzy_match("rev", "security-review").unwrap();
        let (sub, _) = fuzzy_match("del", "model").unwrap();
        let (seq, s_idx) = fuzzy_match("sr", "security-review").unwrap();
        assert!(prefix > boundary && boundary > sub && sub > seq);
        assert_eq!(p_idx, [0, 1, 2]);
        assert_eq!(b_idx, [9, 10, 11]);
        assert_eq!(s_idx, [0, 4]);
        assert!(fuzzy_match("zzz", "model").is_none());
    }

    #[test]
    fn fuzzy_match_highlights_wide_paths_and_expanding_unicode_prefixes() {
        let deep = "crates/stead-cli/src/render/very/deep/nested/popover_widget.rs";
        assert!(fuzzy_match("src/pop", deep).is_none());
        let (_, wide) = fuzzy_match_with_limit("src/pop", deep, false).unwrap();
        assert_eq!(wide, [5, 18, 19, 20, 36, 46, 47]);

        // 'İ' expands to two lowercase chars ('i', '\u{0307}') before '/'.
        let (score, idx) = fuzzy_match_with_limit("mod", "İ/mod.rs", true).unwrap();
        assert_eq!(score, 100);
        assert_eq!(idx, [2, 3, 4]);
        let (score, idx) = fuzzy_match_with_limit("src", "İ/src/app.rs", true).unwrap();
        assert_eq!(score, 60);
        assert_eq!(idx, [2, 3, 4]);
    }

    #[test]
    fn resize_mode_takes_precedence_over_popover_and_suggestion() {
        use super::super::open_thread::OpenThread;
        use super::super::{App, Focus};
        use crate::config::ClientState;
        use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
        use serde_json::json;
        use stead_protocol::environment_index::{IndexChange, IndexRecord};
        use stead_protocol::thread_log::ThreadId;

        let thread_id = ThreadId::new("t1");
        let mut app = App::new("/work".to_owned(), ClientState::default());
        app.index.apply(&IndexChange::Upsert {
            record: IndexRecord {
                kind: "thread".to_owned(),
                key: "t1".to_owned(),
                value: json!({
                    "cwd": "/work",
                    "title": "Fix",
                    "profile": "claude",
                    "harness": "claude",
                    "capabilities": ["suggested_replies"],
                    "suggested_reply": "Run checks",
                    "commands": [],
                }),
            },
        });
        app.thread = Some(OpenThread::new(thread_id));
        app.focus = Focus::Composer;
        app.focus_tracker.focus_gained();

        // Open popover with `/`, then enter resize mode: Esc and Enter leave resize mode without
        // accepting the popover item.
        app.composer.insert("/");
        app.sync_popover();
        assert!(app.popover.shown.is_some());
        app.resizing = true;
        assert!(!app.composer_ready());
        let esc = KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE);
        let enter = KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE);
        assert!(app.handle_popover_or_suggestion_key(esc).is_none());
        assert!(app.handle_popover_or_suggestion_key(enter).is_none());
        app.key(esc);
        assert!(!app.resizing);
        assert_eq!(app.composer.text(), "/");

        app.resizing = true;
        app.key(enter);
        assert!(!app.resizing);
        assert_eq!(app.composer.text(), "/");

        // With an empty composer and active Suggested reply, Esc and Enter leave resize mode
        // without dismissing or accepting the suggestion.
        app.composer.replace("");
        assert_eq!(app.active_suggestion(), Some("Run checks"));
        app.resizing = true;
        let effects = app.key(esc);
        assert!(!app.resizing);
        assert!(effects.is_empty());
        assert_eq!(app.composer.text(), "");
        assert!(app.state.dismissed_suggestions.is_empty());

        app.resizing = true;
        let effects = app.key(enter);
        assert!(!app.resizing);
        assert!(effects.is_empty());
        assert_eq!(app.composer.text(), "");
        assert!(app.state.dismissed_suggestions.is_empty());
    }
}
