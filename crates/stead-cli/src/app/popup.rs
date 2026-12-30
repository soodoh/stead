//! What opens over the shell: the help, the Thread and Project pickers, the Command Palette, a
//! page's filters, a Tab's new name, the question before a Pane or a Tab closes, and what settings are
//! edited in. A popup takes every key but the global layer's, and a click outside it closes it.

use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use stead_client::RequestId;
use stead_protocol::layout::{LayoutOp, TabId};
use stead_protocol::project::ProjectId;
use stead_protocol::request::{
    FileSearchMatch, Outcome, RequestBody, ResponseBody, SearchItemKind, ThreadSearchHit,
};
use stead_protocol::terminal::TerminalId;
use stead_protocol::thread_log::{Origin, ThreadId};

use super::index::Index;
use super::open_thread::Sought;
use super::outline::Move;
use super::pages::{self, route::PageRoute};
use super::{App, Effect, Focus, Form, Sidebar, ViewState};
use crate::config::ProjectKey;
use crate::keymap::{Action, Context, Pending, Resolution};
use crate::render;
use crate::text::one_line;

/// An entry registered in the Command Palette, such as Rename, Archive, or another ticket's
/// `"Attach file…"`.
#[derive(Clone, Debug)]
pub struct PaletteCommand {
    /// Stable identifier; registering a command with the same id replaces the earlier entry.
    pub id: &'static str,
    /// Label shown in the palette and matched when filtering commands.
    pub title: &'static str,
    /// Extra words matched when filtering commands, separated by spaces.
    pub keywords: &'static str,
    /// Optional action whose keybinding is shown as a hint on the right.
    pub action: Option<Action>,
    /// Optional dynamic label (for example `"Unarchive Thread"` when the open Thread is archived).
    label: Option<fn(&ViewState<'_>) -> &'static str>,
    /// Runs after the palette closes when the user chooses this command.
    pub run: fn(&mut App) -> Vec<Effect>,
}

impl PaletteCommand {
    /// A Command Palette entry with `id`, `title`, and callback `run`.
    pub const fn new(
        id: &'static str,
        title: &'static str,
        run: fn(&mut App) -> Vec<Effect>,
    ) -> Self {
        Self {
            id,
            title,
            keywords: "",
            action: None,
            label: None,
            run,
        }
    }

    /// Adds space-separated search keywords for filtering this command.
    pub const fn with_keywords(mut self, keywords: &'static str) -> Self {
        self.keywords = keywords;
        self
    }

    /// Associates a keymap [`Action`] so its binding shows as a hint on the right.
    pub const fn with_action(mut self, action: Action) -> Self {
        self.action = Some(action);
        self
    }

    const fn with_label(mut self, label: fn(&ViewState<'_>) -> &'static str) -> Self {
        self.label = Some(label);
        self
    }

    pub(crate) fn title_for(&self, view: &ViewState<'_>) -> &'static str {
        self.label.map_or(self.title, |label| label(view))
    }

    pub(crate) fn key_hint(&self, view: &ViewState<'_>) -> Option<String> {
        let action = self.action?;
        let context = match action {
            Action::Help => Context::Global,
            _ => Context::Conversation,
        };
        view.loaded.keymap.key_for(context, action)
    }
}

/// Built-in Command Palette actions that have no `/` composer command.
pub(super) fn default_palette_commands() -> Vec<PaletteCommand> {
    vec![
        PaletteCommand::new("rename_thread", "Rename Thread", App::ask_thread_rename)
            .with_keywords("rename title thread"),
        PaletteCommand::new(
            "archive_thread",
            "Archive Thread",
            App::archive_or_unarchive_thread,
        )
        .with_keywords("archive unarchive done thread")
        .with_label(|view| {
            let is_archived = view
                .open_thread()
                .and_then(|id| view.index.thread(id))
                .is_some_and(|thread| thread.archived);
            if is_archived {
                "Unarchive Thread"
            } else {
                "Archive Thread"
            }
        }),
        PaletteCommand::new("open_diff", "Open diff", App::open_diff_from_palette)
            .with_keywords("diff changes patch"),
        PaletteCommand::new("thread_options", "Thread options", |app| {
            app.act(Action::ThreadOptions, None)
        })
        .with_keywords("options model effort harness profile mode")
        .with_action(Action::ThreadOptions),
        PaletteCommand::new("help", "Help", |app| {
            app.toggle_help();
            Vec::new()
        })
        .with_keywords("help keys shortcuts keybindings")
        .with_action(Action::Help),
        PaletteCommand::new("rewind_thread", "Rewind Thread", |app| {
            app.act(Action::RewindThread, None)
        })
        .with_keywords("rewind restore checkpoint")
        .with_action(Action::RewindThread),
    ]
}

/// How many rows PageUp and PageDown move in a popup.
const PAGE: usize = 10;

/// The open popup.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Popup {
    /// The keys that work in `of`, scrolled down by `scroll` lines.
    Help { of: Context, scroll: usize },
    /// A list to choose from, which typing filters.
    Picker {
        kind: PickerKind,
        query: String,
        /// The row the user moved to, or else the first one is selected.
        selected: Option<Choice>,
    },
    /// The open page's filters, with the option at this place selected.
    Filters { at: usize },
    /// Whether to close the Pane of this Terminal, in which a program runs.
    ClosePane(TerminalId),
    /// The new name of this Tab, as far as it is typed.
    RenameTab { tab: TabId, name: String },
    /// The new title of this Thread, as far as it is typed.
    RenameThread { thread_id: ThreadId, title: String },
    /// Whether to close this Tab, in which a program runs.
    CloseTab(TabId),
    /// The form that a setting is edited in.
    Form(Box<Form>),
    /// The settings of the conversation, over it.
    ConversationSettings,
}

/// What a picker lists.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum PickerKind {
    Threads,
    Projects,
    /// What the Command Palette can do. Threads and the other commands are #240's.
    Commands,
    /// Fuzzy workspace file picker opened from `@` or `prefix F`.
    Files,
}

/// A row of a picker.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Choice {
    Thread(ThreadId),
    /// The Project with this id.
    Project(String),
    /// A page, or a tab of it.
    Page(PageRoute),
    /// A registered Command Palette entry, by its [`PaletteCommand::id`].
    Command(&'static str),
    /// A Thread search hit at this index in [`PaletteState::search_hits`].
    SearchHit(usize),
    /// A file search match at this index in [`PaletteState::file_matches`].
    File(usize),
}

/// Which filter chip of the Command Palette's Thread search is selected or clicked.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum PaletteFilter {
    Project,
    Harness,
    Kind,
    Origin,
}

impl PaletteFilter {
    pub(crate) const ALL: [Self; 4] = [Self::Project, Self::Harness, Self::Kind, Self::Origin];

    fn key(self) -> &'static str {
        match self {
            Self::Project => "project",
            Self::Harness => "harness",
            Self::Kind => "kind",
            Self::Origin => "origin",
        }
    }

    fn step(self, back: bool) -> Option<Self> {
        let index = Self::ALL.iter().position(|it| *it == self)?;
        if back {
            index.checked_sub(1).map(|i| Self::ALL[i])
        } else {
            Self::ALL.get(index + 1).copied()
        }
    }
}

/// Filter values chosen via the Command Palette's filter chips.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct SearchFilters {
    pub(crate) project_id: Option<ProjectId>,
    pub(crate) harness: Option<String>,
    pub(crate) kinds: Vec<SearchItemKind>,
    pub(crate) origin: Option<Origin>,
}

/// Parsed Thread search query and merged filters (inline tokens override chip values).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct ParsedSearch {
    pub(crate) query: String,
    pub(crate) filters: SearchFilters,
    pub(crate) invalid_filter: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum TrackedRequest {
    Queued(RequestBody),
    InFlight(RequestId),
}

/// Transient state for the Command Palette's Thread search and the fuzzy file picker.
#[derive(Clone, Debug, Default)]
pub(crate) struct PaletteState {
    pub(crate) chip_filters: SearchFilters,
    pub(crate) focused_filter: Option<PaletteFilter>,
    pub(crate) search_hits: Vec<ThreadSearchHit>,
    pub(crate) search_truncated: bool,
    pub(crate) search_loading: bool,
    pub(crate) search_error: Option<String>,
    search_request: Option<TrackedRequest>,
    pub(crate) file_matches: Vec<FileSearchMatch>,
    pub(crate) file_truncated: bool,
    pub(crate) file_loading: bool,
    pub(crate) file_error: Option<String>,
    file_request: Option<TrackedRequest>,
}

/// Splits an optional `:line` suffix (1-based) from a file picker query.
pub(crate) fn parse_file_query(query: &str) -> (&str, Option<u32>) {
    let Some((path, suffix)) = query.rsplit_once(':') else {
        return (query, None);
    };
    if path.is_empty() || suffix.is_empty() || !suffix.bytes().all(|b| b.is_ascii_digit()) {
        return (query, None);
    }
    match suffix.parse::<u32>() {
        Ok(line) if line >= 1 => (path, Some(line)),
        _ => (query, None),
    }
}

impl PaletteState {
    pub(crate) fn reset(&mut self) {
        *self = Self::default();
    }

    /// Whether a Command Palette query is a Thread search (non-empty and without `>` or `@`).
    pub(crate) fn is_thread_search(kind: PickerKind, query: &str) -> bool {
        kind == PickerKind::Commands
            && !query.is_empty()
            && !query.starts_with('>')
            && !query.starts_with('@')
    }

    /// Parses inline `project:`, `harness:`, `kind:`, and `origin:` tokens and merges them with
    /// [`Self::chip_filters`].
    pub(crate) fn parse_search(&self, raw: &str, index: &Index) -> ParsedSearch {
        let mut filters = self.chip_filters.clone();
        let mut inline_kinds = Vec::new();
        let mut invalid_filter = None;
        let mut terms = Vec::new();

        for token in raw.split_whitespace() {
            let Some((key, value)) = token.split_once(':') else {
                terms.push(token);
                continue;
            };
            match key.to_ascii_lowercase().as_str() {
                "project" => {
                    if !value.is_empty() {
                        filters.project_id = Some(resolve_project_filter(index, value));
                    }
                }
                "harness" => {
                    if !value.is_empty() {
                        filters.harness = Some(value.to_owned());
                    }
                }
                "kind" => {
                    if value.is_empty() {
                        continue;
                    }
                    match parse_item_kind(value) {
                        Some(kind) if !inline_kinds.contains(&kind) => inline_kinds.push(kind),
                        Some(_) => {}
                        None => {
                            invalid_filter.get_or_insert_with(|| {
                                format!(
                                    "Unknown kind `{value}` (user, assistant, plan, subagent, tool)"
                                )
                            });
                        }
                    }
                }
                "origin" => {
                    if value.is_empty() {
                        continue;
                    }
                    match parse_origin(value) {
                        Some(origin) => filters.origin = Some(origin),
                        None => {
                            invalid_filter.get_or_insert_with(|| {
                                format!("Unknown origin `{value}` (live, external, migrated)")
                            });
                        }
                    }
                }
                _ => terms.push(token),
            }
        }

        if !inline_kinds.is_empty() {
            filters.kinds = inline_kinds;
        }

        ParsedSearch {
            query: terms.join(" "),
            filters,
            invalid_filter,
        }
    }
}

fn resolve_project_filter(index: &Index, value: &str) -> ProjectId {
    if !index.is_by_directory() {
        let projects = index.projects();
        if let Some(id) = projects.iter().find(|id| id.as_str() == value) {
            return ProjectId::new(id.clone());
        }
        let lower = value.to_lowercase();
        if let Some(id) = projects
            .iter()
            .find(|id| index.project_name(id).to_lowercase() == lower)
        {
            return ProjectId::new(id.clone());
        }
    }
    ProjectId::new(value.to_owned())
}

fn parse_item_kind(value: &str) -> Option<SearchItemKind> {
    match value.to_ascii_lowercase().as_str() {
        "user" | "user_message" => Some(SearchItemKind::UserMessage),
        "assistant" | "assistant_message" => Some(SearchItemKind::AssistantMessage),
        "plan" => Some(SearchItemKind::Plan),
        "subagent" | "subagent_prompt" => Some(SearchItemKind::SubagentPrompt),
        "tool" | "tool_call" => Some(SearchItemKind::ToolCall),
        _ => None,
    }
}

fn parse_origin(value: &str) -> Option<Origin> {
    match value.to_ascii_lowercase().as_str() {
        "live" => Some(Origin::Live),
        "external" => Some(Origin::External),
        "migrated" => Some(Origin::Migrated),
        _ => None,
    }
}

pub(crate) fn item_kind_label(kind: SearchItemKind) -> &'static str {
    match kind {
        SearchItemKind::UserMessage => "user",
        SearchItemKind::AssistantMessage => "assistant",
        SearchItemKind::Plan => "plan",
        SearchItemKind::SubagentPrompt => "subagent",
        SearchItemKind::ToolCall => "tool",
        _ => "item",
    }
}

pub(crate) fn origin_label(origin: Origin) -> &'static str {
    match origin {
        Origin::Live => "live",
        Origin::External => "external",
        Origin::Migrated => "migrated",
    }
}

fn available_harnesses(index: &Index) -> Vec<String> {
    let mut harnesses: Vec<String> = index
        .thread_ids()
        .filter_map(|id| {
            let harness = index.thread(id)?.harness();
            (!harness.is_empty()).then(|| harness.to_owned())
        })
        .collect();
    harnesses.sort();
    harnesses.dedup();
    harnesses
}

fn cycle_option<T: Clone + PartialEq>(options: &[T], current: Option<&T>, back: bool) -> Option<T> {
    if options.is_empty() {
        return None;
    }
    let at = current.and_then(|value| options.iter().position(|it| it == value));
    match (at, back) {
        (None, false) => Some(options[0].clone()),
        (None, true) => Some(options[options.len() - 1].clone()),
        (Some(0), true) => None,
        (Some(index), true) => Some(options[index - 1].clone()),
        (Some(index), false) => options.get(index + 1).cloned(),
    }
}

/// Removes inline `<key>:...` tokens for `filter` so cycling a chip takes effect immediately.
fn strip_inline_filter(query: &str, filter: PaletteFilter) -> String {
    let key = filter.key();
    query
        .split_whitespace()
        .filter(|token| {
            token
                .split_once(':')
                .is_none_or(|(prefix, _)| !prefix.eq_ignore_ascii_case(key))
        })
        .collect::<Vec<_>>()
        .join(" ")
}

/// How well `name` answers `query`, where less is better: it has the query in one piece, or else
/// its letters in order.
fn rank(name: &str, query: &str) -> Option<u8> {
    let name = one_line(name).to_lowercase();
    let query = query.to_lowercase();
    if name.contains(&query) {
        return Some(0);
    }
    let mut letters = name.chars();
    let is_in_order = query.chars().all(|wanted| letters.any(|it| it == wanted));
    is_in_order.then_some(1)
}

/// Scores a command by its visible title before falling back to its keywords.
fn rank_with_keywords(title: &str, keywords: &str, query: &str) -> Option<u8> {
    if let Some(score) = rank(title, query) {
        return Some(score * 2);
    }
    if keywords.is_empty() {
        return None;
    }
    rank(&format!("{title} {keywords}"), query).map(|score| score * 2 + 1)
}

/// The choices that answer `query`, best first and otherwise in the order they had.
fn matching(choices: Vec<(Choice, String)>, query: &str) -> Vec<Choice> {
    let mut ranked: Vec<_> = choices
        .into_iter()
        .filter_map(|(choice, name)| Some((rank(&name, query)?, choice)))
        .collect();
    ranked.sort_by_key(|(rank, _)| *rank);
    ranked.into_iter().map(|(_, choice)| choice).collect()
}

impl ViewState<'_> {
    /// The rows of a picker with this query.
    pub(crate) fn choices(&self, kind: PickerKind, query: &str) -> Vec<Choice> {
        let choices = match kind {
            // The sidebar's order. Archived Threads show once something is typed.
            PickerKind::Threads => {
                let sidebar = Sidebar::new(
                    self.index,
                    self.project,
                    &self.loaded.config.sidebar,
                    false,
                    |_, _| false,
                );
                let rows = sidebar.rows.iter();
                rows.filter(|row| !(query.is_empty() && row.is_archived()))
                    .filter_map(|row| {
                        let id = row.thread()?;
                        let name = self.index.thread(id)?.name().to_owned();
                        Some((Choice::Thread(id.clone()), name))
                    })
                    .collect()
            }
            PickerKind::Projects => self
                .index
                .projects()
                .into_iter()
                .map(|id| {
                    let name = self.index.project_name(&id);
                    (Choice::Project(id), name)
                })
                .collect(),
            PickerKind::Commands => {
                if PaletteState::is_thread_search(kind, query) {
                    return (0..self.command_palette.search_hits.len())
                        .map(Choice::SearchHit)
                        .collect();
                }
                let query = query.strip_prefix('>').map_or(query, str::trim_start);
                let mut ranked: Vec<(u8, Choice)> = self
                    .palette_commands
                    .iter()
                    .filter_map(|command| {
                        let title = command.title_for(self);
                        let score = rank_with_keywords(title, command.keywords, query)?;
                        Some((score, Choice::Command(command.id)))
                    })
                    .chain(PageRoute::all().into_iter().filter_map(|route| {
                        let score = rank(&route.title(), query)? * 2;
                        Some((score, Choice::Page(route)))
                    }))
                    .collect();
                ranked.sort_by_key(|(score, _)| *score);
                return ranked.into_iter().map(|(_, choice)| choice).collect();
            }
            PickerKind::Files => {
                return (0..self.command_palette.file_matches.len())
                    .map(Choice::File)
                    .collect();
            }
        };
        matching(choices, query)
    }

    /// The row that is selected of `choices`: the one the user moved to, or else the first.
    pub(crate) fn chosen(choices: &[Choice], selected: Option<&Choice>) -> usize {
        let at = choices.iter().position(|it| Some(it) == selected);
        at.unwrap_or(0)
    }
}

impl App {
    /// Opens a picker, with what is open now selected.
    pub(super) fn open_picker(&mut self, kind: PickerKind) {
        let selected = match kind {
            PickerKind::Threads => self.view().open_thread().cloned().map(Choice::Thread),
            PickerKind::Projects => match &self.project {
                Some(ProjectKey::One { project_id, .. }) => {
                    Some(Choice::Project(project_id.clone()))
                }
                _ => None,
            },
            PickerKind::Commands | PickerKind::Files => None,
        };
        self.open_popup(Popup::Picker {
            kind,
            query: String::new(),
            selected,
        });
    }

    /// Opens the fuzzy file picker for the open Thread's workspace.
    pub(super) fn open_file_picker(&mut self) -> Vec<Effect> {
        if self.thread.is_none() {
            self.inform("No Thread is open".to_owned());
            return Vec::new();
        }
        self.open_picker(PickerKind::Files);
        self.sync_palette_query()
    }

    /// Opens the help for what has the focus, or closes it.
    pub(super) fn toggle_help(&mut self) {
        if matches!(self.popup, Some(Popup::Help { .. })) {
            return self.close_popup();
        }
        let of = self.context();
        self.open_popup(Popup::Help { of, scroll: 0 });
    }

    pub(super) fn open_popup(&mut self, popup: Popup) {
        self.command_palette.reset();
        self.popup = Some(popup);
        self.page_state.is_searching = false;
        self.pending = Default::default();
    }

    pub(super) fn close_popup(&mut self) {
        self.command_palette.reset();
        self.popup = None;
        self.pending = Default::default();
    }

    /// Carries out an action while a popup is open. The popup's own act on it, and any other
    /// closes it first.
    pub(super) fn popup_action(&mut self, action: Action) -> Vec<Effect> {
        match action {
            Action::SelectNext => self.move_in_popup(1),
            Action::SelectPrevious => self.move_in_popup(-1),
            Action::Open => return self.choose_selected(),
            Action::Close => self.leave_popup(),
            Action::Help => self.toggle_help(),
            action => {
                self.close_popup();
                return self.act(action, None);
            }
        }
        Vec::new()
    }

    /// Takes a key that isn't bound while a popup is open.
    pub(super) fn popup_key(&mut self, key: KeyEvent) -> Vec<Effect> {
        let control = key.modifiers == KeyModifiers::CONTROL;
        let typed = match key.code {
            KeyCode::Char(typed)
                if matches!(key.modifiers, KeyModifiers::NONE | KeyModifiers::SHIFT) =>
            {
                Some(typed)
            }
            _ => None,
        };
        match &mut self.popup {
            Some(Popup::Help { .. }) => match (key.code, typed) {
                (KeyCode::PageDown, _) => self.move_in_popup(PAGE as isize),
                (KeyCode::PageUp, _) => self.move_in_popup(-(PAGE as isize)),
                (_, Some('j')) => self.move_in_popup(1),
                (_, Some('k')) => self.move_in_popup(-1),
                // Any other key has read enough.
                _ => self.close_popup(),
            },
            Some(Popup::Picker {
                kind,
                query,
                selected,
            }) => {
                let is_search = PaletteState::is_thread_search(*kind, query);
                let focused_filter = self.command_palette.focused_filter;
                match (key.code, typed) {
                    (KeyCode::Char('c'), _) if control => self.close_popup(),
                    (KeyCode::Char('u'), _) if control => {
                        query.clear();
                        *selected = None;
                        self.command_palette.focused_filter = None;
                        return self.sync_palette_query();
                    }
                    (KeyCode::PageDown, _) => self.move_in_popup(PAGE as isize),
                    (KeyCode::PageUp, _) => self.move_in_popup(-(PAGE as isize)),
                    (KeyCode::Tab, _) if is_search => {
                        self.command_palette.focused_filter = match focused_filter {
                            None => Some(PaletteFilter::ALL[0]),
                            Some(current) => current.step(false),
                        };
                    }
                    (KeyCode::BackTab, _) if is_search => {
                        self.command_palette.focused_filter = match focused_filter {
                            None => Some(PaletteFilter::ALL[PaletteFilter::ALL.len() - 1]),
                            Some(current) => current.step(true),
                        };
                    }
                    (KeyCode::Right, _) if is_search && focused_filter.is_some() => {
                        let filter = focused_filter.expect("checked Some");
                        return self.cycle_palette_filter(filter, false);
                    }
                    (KeyCode::Left, _) if is_search && focused_filter.is_some() => {
                        let filter = focused_filter.expect("checked Some");
                        return self.cycle_palette_filter(filter, true);
                    }
                    (_, Some(' ')) if is_search && focused_filter.is_some() => {
                        let filter = focused_filter.expect("checked Some");
                        return self.cycle_palette_filter(filter, false);
                    }
                    (KeyCode::Backspace, _) => {
                        query.pop();
                        *selected = None;
                        self.command_palette.focused_filter = None;
                        return self.sync_palette_query();
                    }
                    (_, Some('@')) if *kind == PickerKind::Commands && query.is_empty() => {
                        *kind = PickerKind::Files;
                        query.clear();
                        *selected = None;
                        self.command_palette.focused_filter = None;
                        return self.sync_palette_query();
                    }
                    (_, Some(typed)) => {
                        query.push(typed);
                        *selected = None;
                        self.command_palette.focused_filter = None;
                        return self.sync_palette_query();
                    }
                    _ => {}
                }
            }
            Some(Popup::Filters { at }) => match (key.code, typed) {
                (KeyCode::Char('c'), _) if control => self.close_popup(),
                (_, Some('j')) => self.move_in_popup(1),
                (_, Some('k')) => self.move_in_popup(-1),
                (_, Some(' ')) => {
                    let at = *at;
                    return self.toggle_filter(at).into_iter().collect();
                }
                _ => {}
            },
            Some(Popup::ClosePane(_) | Popup::CloseTab(_)) => match (key.code, typed) {
                (KeyCode::Char('c'), _) if control => self.close_popup(),
                (_, Some('y' | 'Y')) => return self.confirm_close(),
                (_, Some('n' | 'N')) => self.close_popup(),
                _ => {}
            },
            Some(Popup::Form(_)) if control && key.code == KeyCode::Char('c') => self.leave_popup(),
            Some(Popup::Form(form)) => form.key(key),
            Some(Popup::ConversationSettings) => {
                if control && key.code == KeyCode::Char('c') {
                    self.close_popup();
                    return Vec::new();
                }
                // The keys of the Settings View work here too, as far as there is use for them.
                let keymap = &self.loaded.keymap;
                match keymap.resolve(&mut Pending::default(), Context::Settings, key) {
                    Resolution::Action(Action::SelectNext) => self.move_in_popup(1),
                    Resolution::Action(Action::SelectPrevious) => self.move_in_popup(-1),
                    Resolution::Action(Action::ClearSetting) => return self.clear_setting(),
                    _ => {}
                }
            }
            Some(Popup::RenameTab { name, .. } | Popup::RenameThread { title: name, .. }) => {
                match (key.code, typed) {
                    (KeyCode::Char('c'), _) if control => self.close_popup(),
                    (KeyCode::Char('u'), _) if control => name.clear(),
                    (KeyCode::Backspace, _) => {
                        name.pop();
                    }
                    (_, Some(typed)) => name.push(typed),
                    _ => {}
                }
            }
            None => {}
        }
        Vec::new()
    }

    /// Closes the Pane or the Tab that the popup asks about.
    fn confirm_close(&mut self) -> Vec<Effect> {
        let popup = self.popup.take();
        self.close_popup();
        match popup {
            Some(Popup::ClosePane(terminal)) => self.close_terminal(terminal).into_iter().collect(),
            Some(Popup::CloseTab(tab)) => self.close_terminals_of(&tab),
            _ => Vec::new(),
        }
    }

    /// Gives the Tab the name that was typed, or takes its name away if nothing was.
    fn confirm_name(&mut self) -> Vec<Effect> {
        match self.popup.take() {
            Some(Popup::RenameTab { tab, name }) => {
                self.close_popup();
                let name = Some(name.trim().to_owned()).filter(|name| !name.is_empty());
                let rename = LayoutOp::RenameTab { tab, name };
                self.edit_layout(rename).into_iter().collect()
            }
            Some(Popup::RenameThread { thread_id, title }) => {
                self.close_popup();
                let title = Some(title.trim().to_owned()).filter(|title| !title.is_empty());
                vec![Effect::Request(
                    stead_protocol::request::RequestBody::ThreadRename { thread_id, title },
                )]
            }
            _ => Vec::new(),
        }
    }

    /// Adds pasted text to a picker's query.
    pub(super) fn paste_in_popup(&mut self, text: &str) -> Vec<Effect> {
        match &mut self.popup {
            Some(Popup::Picker {
                kind,
                query,
                selected,
            }) => {
                let pasted = one_line(text);
                let pasted = pasted.trim();
                if *kind == PickerKind::Commands
                    && query.is_empty()
                    && let Some(rest) = pasted.strip_prefix('@')
                {
                    *kind = PickerKind::Files;
                    query.push_str(rest);
                } else {
                    query.push_str(pasted);
                }
                *selected = None;
                self.command_palette.focused_filter = None;
                return self.sync_palette_query();
            }
            Some(Popup::RenameTab { name, .. } | Popup::RenameThread { title: name, .. }) => {
                name.push_str(one_line(text).trim())
            }
            Some(Popup::Form(form)) => form.paste(text),
            _ => {}
        }
        Vec::new()
    }

    /// Moves a popup's selection or a form's cursor, or scrolls the help, by this many lines.
    pub(super) fn move_in_popup(&mut self, by: isize) {
        let moved = |at: usize, last: usize| at.saturating_add_signed(by).min(last);
        match &self.popup {
            Some(Popup::Help { of, scroll }) => {
                let last = render::help_max_scroll(&self.view(), self.size, *of);
                let (of, scroll) = (*of, moved((*scroll).min(last), last));
                self.popup = Some(Popup::Help { of, scroll });
            }
            Some(Popup::Picker {
                kind,
                query,
                selected,
            }) => {
                let mut choices = self.view().choices(*kind, query);
                let at = ViewState::chosen(&choices, selected.as_ref());
                let to = moved(at, choices.len().saturating_sub(1));
                let now = (to < choices.len()).then(|| choices.swap_remove(to));
                if let Some(Popup::Picker { selected, .. }) = &mut self.popup {
                    *selected = now;
                }
            }
            Some(Popup::Filters { at }) => {
                let (offered, _) = self.view().offered_filters();
                let last = pages::filter_options(&offered).count().saturating_sub(1);
                let at = moved(*at, last);
                self.popup = Some(Popup::Filters { at });
            }
            Some(Popup::Form(_)) => {
                if let Some(Popup::Form(form)) = &mut self.popup {
                    form.move_by(by);
                }
            }
            Some(Popup::ConversationSettings) => {
                self.move_over_conversation(if by < 0 { Move::Previous } else { Move::Next });
            }
            Some(
                Popup::ClosePane(_)
                | Popup::RenameTab { .. }
                | Popup::RenameThread { .. }
                | Popup::CloseTab(_),
            )
            | None => {}
        }
    }

    /// Opens the selected row of a picker or a setting, toggles the selected filter, saves a form
    /// or a name, or says yes to a question. The help has none of them, so Enter closes it.
    fn choose_selected(&mut self) -> Vec<Effect> {
        if let Some(Popup::ClosePane(_) | Popup::CloseTab(_)) = self.popup {
            return self.confirm_close();
        }
        if let Some(Popup::RenameTab { .. } | Popup::RenameThread { .. }) = self.popup {
            return self.confirm_name();
        }
        if let Some(Popup::Form(_)) = self.popup {
            return self.save_form();
        }
        if let Some(Popup::ConversationSettings) = self.popup {
            return self.open_over_conversation();
        }
        if let Some(Popup::Filters { at }) = self.popup {
            return self.toggle_filter(at).into_iter().collect();
        }
        let Some(Popup::Picker {
            kind,
            query,
            selected,
        }) = &self.popup
        else {
            self.close_popup();
            return Vec::new();
        };
        let mut choices = self.view().choices(*kind, query);
        let at = ViewState::chosen(&choices, selected.as_ref());
        // With nothing that matches, the picker stays for another query.
        if at >= choices.len() {
            return Vec::new();
        }
        let choice = choices.swap_remove(at);
        self.choose(choice)
    }

    /// Closes the picker and opens what was chosen in it.
    pub(super) fn choose(&mut self, choice: Choice) -> Vec<Effect> {
        let hit = match &choice {
            Choice::SearchHit(index) => self.command_palette.search_hits.get(*index).cloned(),
            _ => None,
        };
        let file = match &choice {
            Choice::File(index) => self
                .command_palette
                .file_matches
                .get(*index)
                .map(|m| m.path.clone()),
            _ => None,
        };
        let line = match &self.popup {
            Some(Popup::Picker {
                kind: PickerKind::Files,
                query,
                ..
            }) => parse_file_query(query).1,
            _ => None,
        };
        self.close_popup();
        match choice {
            Choice::Thread(id) => self.open_thread_anywhere(&id),
            Choice::Project(id) => self.switch_project(&id),
            Choice::Page(route) => self.open_page(route),
            Choice::Command(id) => self
                .palette_commands
                .iter()
                .find(|command| command.id == id)
                .map(|command| command.run)
                .map_or_else(Vec::new, |run| run(self)),
            Choice::SearchHit(_) => hit.map_or_else(Vec::new, |hit| self.open_search_hit(hit)),
            Choice::File(_) => file.map_or_else(Vec::new, |path| self.open_picked_file(path, line)),
        }
    }

    /// Opens a file picked in the fuzzy file picker in `$EDITOR` (with `+line` when given) in a
    /// one-shot Tab on the Thread's Environment.
    fn open_picked_file(&mut self, path: String, line: Option<u32>) -> Vec<Effect> {
        let launch = match line {
            Some(line) => {
                let plus = format!("+{line}");
                super::Launch::editor([plus.as_str(), path.as_str()])
            }
            None => super::Launch::editor([path.as_str()]),
        };
        self.open_one_shot_tab(launch)
    }

    /// Opens the Thread of a search hit and positions the conversation at the matching item.
    fn open_search_hit(&mut self, hit: ThreadSearchHit) -> Vec<Effect> {
        if self.index.thread(&hit.thread_id).is_none() {
            self.inform("That Thread isn't available".to_owned());
            return Vec::new();
        }
        let mut effects = self.open_thread_anywhere(&hit.thread_id);
        if let Some(open) = self.thread.as_mut().filter(|open| open.id == hit.thread_id) {
            open.sought = Some(Sought::Item(hit.item_id));
            self.set_focus(Focus::Conversation);
            effects.extend(self.go_to_request());
        }
        effects
    }

    /// Refreshes the active Command Palette or file picker request after its query or filters
    /// change.
    pub(super) fn sync_palette_query(&mut self) -> Vec<Effect> {
        let Some(Popup::Picker { kind, query, .. }) = &self.popup else {
            return Vec::new();
        };
        if *kind == PickerKind::Files {
            return self.sync_file_search(query.clone());
        }
        if !PaletteState::is_thread_search(*kind, query) {
            self.command_palette.search_hits.clear();
            self.command_palette.search_truncated = false;
            self.command_palette.search_loading = false;
            self.command_palette.search_error = None;
            self.command_palette.search_request = None;
            return Vec::new();
        }
        let parsed = self.command_palette.parse_search(query, &self.index);
        self.command_palette.search_hits.clear();
        self.command_palette.search_truncated = false;
        self.command_palette.search_error = None;
        if parsed.invalid_filter.is_some() || parsed.query.is_empty() {
            self.command_palette.search_loading = false;
            self.command_palette.search_request = None;
            return Vec::new();
        }
        let body = RequestBody::ThreadSearch {
            query: parsed.query,
            project_id: parsed.filters.project_id,
            harness: parsed.filters.harness,
            kinds: parsed.filters.kinds,
            origin: parsed.filters.origin,
            limit: None,
        };
        self.command_palette.search_loading = true;
        self.command_palette.search_request = Some(TrackedRequest::Queued(body.clone()));
        vec![Effect::Request(body)]
    }

    fn sync_file_search(&mut self, raw_query: String) -> Vec<Effect> {
        self.command_palette.file_matches.clear();
        self.command_palette.file_truncated = false;
        self.command_palette.file_error = None;
        let Some(thread) = &self.thread else {
            self.command_palette.file_loading = false;
            self.command_palette.file_request = None;
            self.command_palette.file_error = Some("No Thread is open".to_owned());
            return Vec::new();
        };
        let record = self.index.thread(&thread.id);
        let project_id = record
            .and_then(|record| record.project_id.clone())
            .map(ProjectId::new);
        let cwd = record
            .map(|record| record.cwd.clone())
            .filter(|cwd| !cwd.is_empty());
        if project_id.is_none() && cwd.is_none() {
            self.command_palette.file_loading = false;
            self.command_palette.file_request = None;
            self.command_palette.file_error =
                Some("The Thread has no workspace to search".to_owned());
            return Vec::new();
        }
        let (query, _) = parse_file_query(&raw_query);
        let body = RequestBody::FileSearch {
            project_id,
            cwd,
            query: query.to_owned(),
            limit: None,
        };
        self.command_palette.file_loading = true;
        self.command_palette.file_request = Some(TrackedRequest::Queued(body.clone()));
        vec![Effect::Request(body)]
    }

    /// Cycles one Thread search filter chip and re-runs the search.
    pub(super) fn cycle_palette_filter(
        &mut self,
        filter: PaletteFilter,
        back: bool,
    ) -> Vec<Effect> {
        if let Some(Popup::Picker {
            query, selected, ..
        }) = &mut self.popup
        {
            *query = strip_inline_filter(query, filter);
            *selected = None;
        }
        self.command_palette.focused_filter = Some(filter);
        let filters = &mut self.command_palette.chip_filters;
        match filter {
            PaletteFilter::Project => {
                let options: Vec<ProjectId> = if self.index.is_by_directory() {
                    Vec::new()
                } else {
                    self.index
                        .projects()
                        .into_iter()
                        .map(ProjectId::new)
                        .collect()
                };
                filters.project_id = cycle_option(&options, filters.project_id.as_ref(), back);
            }
            PaletteFilter::Harness => {
                let options = available_harnesses(&self.index);
                filters.harness = cycle_option(&options, filters.harness.as_ref(), back);
            }
            PaletteFilter::Kind => {
                let options = [
                    SearchItemKind::UserMessage,
                    SearchItemKind::AssistantMessage,
                    SearchItemKind::Plan,
                    SearchItemKind::SubagentPrompt,
                    SearchItemKind::ToolCall,
                ];
                let current = filters.kinds.first().copied();
                filters.kinds = cycle_option(&options, current.as_ref(), back)
                    .into_iter()
                    .collect();
            }
            PaletteFilter::Origin => {
                let options = [Origin::Live, Origin::External, Origin::Migrated];
                filters.origin = cycle_option(&options, filters.origin.as_ref(), back);
            }
        }
        self.sync_palette_query()
    }

    /// Records the request id assigned to the latest queued Command Palette or file picker request.
    pub(super) fn palette_requested(&mut self, id: RequestId, body: &RequestBody) {
        if matches!(&self.command_palette.search_request, Some(TrackedRequest::Queued(queued)) if queued == body)
        {
            self.command_palette.search_request = Some(TrackedRequest::InFlight(id));
        }
        if matches!(&self.command_palette.file_request, Some(TrackedRequest::Queued(queued)) if queued == body)
        {
            self.command_palette.file_request = Some(TrackedRequest::InFlight(id));
        }
    }

    /// Applies a `ThreadSearch` or `FileSearch` response if it belongs to the latest in-flight
    /// query.
    pub(super) fn palette_answered(&mut self, request_id: RequestId, outcome: Outcome) {
        if matches!(
            self.command_palette.search_request,
            Some(TrackedRequest::InFlight(id)) if id == request_id
        ) {
            self.command_palette.search_request = None;
            self.command_palette.search_loading = false;
            self.changed = true;
            match outcome {
                Outcome::Result(ResponseBody::ThreadSearchResults { hits, truncated }) => {
                    self.command_palette.search_hits = hits;
                    self.command_palette.search_truncated = truncated;
                    self.command_palette.search_error = None;
                }
                Outcome::Error(error) => {
                    self.command_palette.search_hits.clear();
                    self.command_palette.search_truncated = false;
                    self.command_palette.search_error = Some(error.message);
                }
                Outcome::Result(_) => {}
            }
            return;
        }
        if matches!(
            self.command_palette.file_request,
            Some(TrackedRequest::InFlight(id)) if id == request_id
        ) {
            self.command_palette.file_request = None;
            self.command_palette.file_loading = false;
            self.changed = true;
            match outcome {
                Outcome::Result(ResponseBody::FileSearchResults { matches, truncated }) => {
                    self.command_palette.file_matches = matches;
                    self.command_palette.file_truncated = truncated;
                    self.command_palette.file_error = None;
                }
                Outcome::Error(error) => {
                    self.command_palette.file_matches.clear();
                    self.command_palette.file_truncated = false;
                    self.command_palette.file_error = Some(error.message);
                }
                Outcome::Result(_) => {}
            }
        }
    }

    /// Opens the rename prompt for the open Thread, prefilled with its current title.
    pub(super) fn ask_thread_rename(&mut self) -> Vec<Effect> {
        let Some(thread_id) = self.view().open_thread().cloned() else {
            self.inform("No Thread is open".to_owned());
            return Vec::new();
        };
        let title = self
            .index
            .thread(&thread_id)
            .and_then(|thread| thread.title.clone())
            .unwrap_or_default();
        self.open_popup(Popup::RenameThread { thread_id, title });
        Vec::new()
    }

    /// Archives the open Thread, or unarchives it if it is already archived.
    pub(super) fn archive_or_unarchive_thread(&mut self) -> Vec<Effect> {
        let Some(thread_id) = self.view().open_thread().cloned() else {
            self.inform("No Thread is open".to_owned());
            return Vec::new();
        };
        let is_archived = self
            .index
            .thread(&thread_id)
            .is_some_and(|thread| thread.archived);
        let body = if is_archived {
            stead_protocol::request::RequestBody::ThreadUnarchive { thread_id }
        } else {
            stead_protocol::request::RequestBody::ThreadArchive { thread_id }
        };
        vec![Effect::Request(body)]
    }

    /// Opens and focuses the diff panel for the open Thread.
    pub(super) fn open_diff_from_palette(&mut self) -> Vec<Effect> {
        if self.view().open_thread().is_none() {
            self.inform("No Thread is open".to_owned());
            return Vec::new();
        }
        self.open_diff_panel().into_iter().collect()
    }
}

#[cfg(test)]
mod tests {
    use super::parse_file_query;

    #[test]
    fn parse_file_query_handles_optional_positive_line_suffix() {
        assert_eq!(parse_file_query("src/app.rs:42"), ("src/app.rs", Some(42)));
        assert_eq!(parse_file_query("src/app.rs"), ("src/app.rs", None));
        assert_eq!(parse_file_query("src/app.rs:0"), ("src/app.rs:0", None));
        assert_eq!(parse_file_query(":42"), (":42", None));
        assert_eq!(parse_file_query("foo:bar"), ("foo:bar", None));
        assert_eq!(
            parse_file_query("src/app.rs:999999999999"),
            ("src/app.rs:999999999999", None)
        );
    }
}
