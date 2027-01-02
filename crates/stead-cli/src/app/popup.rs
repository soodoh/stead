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
use stead_protocol::thread::WorkspaceStrategy;
use stead_protocol::thread_log::{Origin, ThreadId};

use super::attach::{single_path, split_path};
use super::index::Index;
use super::new_thread::{PendingProjectOp, WorkspaceChoice, WorkspaceInputKind};
use super::open_thread::Sought;
use super::outline::Move;
use super::pages::{self, route::PageRoute};
use super::{
    App, ArchiveConfirm, CloseAction, CloseThreadDialog, DeleteConfirm, Effect, Focus, Form,
    REWIND_MODES, Rewinding, Sidebar, ViewState, WorkList, WorkQuestion,
};
use crate::config::ProjectKey;
use crate::connect::EnvironmentName;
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
        PaletteCommand::new("pin_thread", "Pin Thread", App::pin_or_unpin_open_thread)
            .with_keywords("pin unpin top thread")
            .with_label(|view| {
                let is_pinned = view
                    .open_thread()
                    .and_then(|id| view.index.thread(id))
                    .is_some_and(|thread| thread.pinned);
                if is_pinned {
                    "Unpin Thread"
                } else {
                    "Pin Thread"
                }
            }),
        PaletteCommand::new("rename_thread", "Rename Thread", App::ask_thread_rename)
            .with_keywords("rename title thread"),
        PaletteCommand::new(
            "regenerate_thread_title",
            "Regenerate title",
            App::regenerate_open_thread_title,
        )
        .with_keywords("regenerate title retitle thread"),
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
        PaletteCommand::new("delete_thread", "Delete Thread", App::ask_thread_delete)
            .with_keywords("delete remove close thread"),
        PaletteCommand::new("copy_thread_id", "Copy Thread id", |app| {
            app.copy_thread_id().into_iter().collect()
        })
        .with_keywords("copy id ulid thread")
        .with_action(Action::CopyThreadId),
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
        PaletteCommand::new("attach_file", "Attach file…", App::ask_attach_file)
            .with_keywords("attach upload image pdf"),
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
    /// What to rewind.
    Rewind(Box<Rewinding>),
    /// What to do about the Background work that something would stop.
    WorkQuestion(Box<WorkQuestion>),
    /// What runs for the open Thread, to open or to stop.
    RunningWork(WorkList),
    /// Archive (preselected) or Delete close dialog for a Thread.
    CloseThread(CloseThreadDialog),
    /// Plain confirmation before archiving a Thread with running work.
    ConfirmArchive(ArchiveConfirm),
    /// Mandatory second confirmation before permanently deleting a Thread.
    ConfirmDelete(DeleteConfirm),
    /// Single-line prompt for a new Worktree base ref or an existing Worktree path.
    WorkspaceInput {
        kind: WorkspaceInputKind,
        value: String,
    },
    /// Thread options popup for profile, model, effort, model options, access level, and plan mode.
    ThreadOptions(Box<super::ThreadOptionsState>),
}

impl Popup {
    /// The Thread id targeted by a Thread lifecycle popup, if any.
    pub(super) fn target_thread(&self) -> Option<&ThreadId> {
        match self {
            Self::CloseThread(dialog) => Some(&dialog.thread_id),
            Self::ConfirmArchive(confirm) => Some(&confirm.thread_id),
            Self::ConfirmDelete(confirm) => Some(&confirm.thread_id),
            Self::RenameThread { thread_id, .. } => Some(thread_id),
            _ => None,
        }
    }
}

/// What a picker lists.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum PickerKind {
    Threads,
    Projects,
    /// New thread picker in All Projects: Projects, (zoxide in #276), and clone-by-URL.
    NewThread,
    /// Connected Environment picker for New thread's env chip.
    Environments,
    /// Workspace strategy picker for New thread's workspace chip.
    Workspaces,
    /// Model picker backed by `model_list` for New thread's model chip.
    Models,
    /// What the Command Palette can do: commands, pages, and Thread search.
    Commands,
    /// Fuzzy Project file picker opened from `@` or `prefix F`.
    Files,
    /// Harness profile picker opened from the usage-limit banner's Switch profile action.
    Profiles,
    /// File picker opened when pressing Enter on a block with multiple openable files.
    OpenableFiles,
    /// "Attach file…": a path of this machine, with completion.
    Attach,
}

/// A row of a picker.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Choice {
    Thread(ThreadId),
    /// The All Projects pseudo-Project.
    AllProjects,
    /// The Project with this id.
    Project(String),
    /// The Project to create a new Thread Draft in.
    NewThreadProject(String),
    /// An unadded absolute folder path to pass to `project_add` before creating a Draft.
    NewThreadDirectory(String),
    /// A git URL or `owner/repo` shorthand to pass to `project_clone` before creating a Draft.
    NewThreadClone {
        source: String,
        repo_name: String,
    },
    /// A connected Environment.
    Environment(EnvironmentName),
    /// A workspace strategy choice for New thread.
    Workspace(WorkspaceChoice),
    /// A model id from `model_list`, or `""` for the Harness default.
    Model(String),
    /// A typed model id not present in `model_list`.
    ModelCustom(String),
    /// A page, or a tab of it.
    Page(PageRoute),
    /// A registered Command Palette entry, by its [`PaletteCommand::id`].
    Command(&'static str),
    /// A Thread search hit at this index in [`PaletteState::search`].
    SearchHit(usize),
    /// A file search match at this index in [`PaletteState::files`].
    File(usize),
    /// A Harness profile slug.
    Profile(String),
    /// An openable file at this index in [`App::picked_files`].
    OpenableFile(usize),
    /// A file or directory at this index in what "Attach file…" lists.
    PathEntry(usize),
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

impl SearchFilters {
    pub(crate) fn is_empty(&self) -> bool {
        self.project_id.is_none()
            && self.harness.is_none()
            && self.kinds.is_empty()
            && self.origin.is_none()
    }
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

const SEARCH_KINDS: [(SearchItemKind, &str, &str); 5] = [
    (SearchItemKind::UserMessage, "user", "user_message"),
    (
        SearchItemKind::AssistantMessage,
        "assistant",
        "assistant_message",
    ),
    (SearchItemKind::Plan, "plan", "plan"),
    (
        SearchItemKind::SubagentPrompt,
        "subagent",
        "subagent_prompt",
    ),
    (SearchItemKind::ToolCall, "tool", "tool_call"),
];

const SEARCH_ORIGINS: [(Origin, &str); 3] = [
    (Origin::Live, "live"),
    (Origin::External, "external"),
    (Origin::Migrated, "migrated"),
];

/// In-flight state and results for one picker query channel (`ThreadSearch`, `FileSearch` or
/// `DirectorySuggest`).
#[derive(Clone, Debug)]
pub(crate) struct QuerySlot<T> {
    pub(crate) items: Vec<T>,
    pub(crate) truncated: bool,
    pub(crate) loading: bool,
    pub(crate) error: Option<String>,
    request: Option<TrackedRequest>,
    last_body: Option<RequestBody>,
}

impl<T> Default for QuerySlot<T> {
    fn default() -> Self {
        Self {
            items: Vec::new(),
            truncated: false,
            loading: false,
            error: None,
            request: None,
            last_body: None,
        }
    }
}

impl<T> QuerySlot<T> {
    fn clear(&mut self) {
        *self = Self::default();
    }

    fn fail(&mut self, message: String) {
        self.clear();
        self.error = Some(message);
    }

    fn begin(&mut self, body: RequestBody) -> Option<Effect> {
        if self.last_body.as_ref() == Some(&body) {
            return None;
        }
        self.items.clear();
        self.truncated = false;
        self.error = None;
        self.loading = true;
        self.request = Some(TrackedRequest::Queued(body.clone()));
        self.last_body = Some(body.clone());
        Some(Effect::Request(body))
    }

    fn requested(&mut self, id: RequestId, body: &RequestBody) {
        if matches!(&self.request, Some(TrackedRequest::Queued(queued)) if queued == body) {
            self.request = Some(TrackedRequest::InFlight(id));
        }
    }

    fn take_if_in_flight(&mut self, request_id: RequestId) -> bool {
        if matches!(self.request, Some(TrackedRequest::InFlight(id)) if id == request_id) {
            self.request = None;
            self.loading = false;
            return true;
        }
        false
    }

    fn finish(&mut self, items: Vec<T>, truncated: bool) {
        self.items = items;
        self.truncated = truncated;
        self.error = None;
    }

    fn finish_error(&mut self, message: String) {
        self.items.clear();
        self.truncated = false;
        self.error = Some(message);
    }
}

/// Transient state for the Command Palette's Thread search, the fuzzy file picker and the New
/// thread picker's zoxide rows.
#[derive(Clone, Debug, Default)]
pub(crate) struct PaletteState {
    pub(crate) chip_filters: SearchFilters,
    pub(crate) focused_filter: Option<PaletteFilter>,
    /// Keeps the palette in Thread search mode after cycling a chip strips an inline token.
    search_mode: bool,
    pub(crate) search: QuerySlot<ThreadSearchHit>,
    pub(crate) files: QuerySlot<FileSearchMatch>,
    pub(crate) directories: QuerySlot<String>,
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

    /// Whether a Command Palette query is a Thread search (non-empty and without `>` or `@`,
    /// or kept in search mode by active chip filters or filter interaction).
    pub(crate) fn is_thread_search(&self, kind: PickerKind, query: &str) -> bool {
        kind == PickerKind::Commands
            && (self.search_mode
                || !self.chip_filters.is_empty()
                || (!query.is_empty() && !query.starts_with('>') && !query.starts_with('@')))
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
                        filters.harness = Some(resolve_harness_filter(index, value));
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

fn resolve_harness_filter(index: &Index, value: &str) -> String {
    let harnesses = available_harnesses(index);
    if let Some(exact) = harnesses.iter().find(|harness| harness.as_str() == value) {
        return exact.clone();
    }
    let lower = value.to_ascii_lowercase();
    if let Some(matched) = harnesses
        .iter()
        .find(|harness| harness.to_ascii_lowercase() == lower)
    {
        return matched.clone();
    }
    lower
}

fn parse_item_kind(value: &str) -> Option<SearchItemKind> {
    let lower = value.to_ascii_lowercase();
    SEARCH_KINDS
        .into_iter()
        .find(|(_, short, wire)| lower == *short || lower == *wire)
        .map(|(kind, _, _)| kind)
}

fn parse_origin(value: &str) -> Option<Origin> {
    let lower = value.to_ascii_lowercase();
    SEARCH_ORIGINS
        .into_iter()
        .find(|(_, label)| lower == *label)
        .map(|(origin, _)| origin)
}

pub(crate) fn item_kind_label(kind: SearchItemKind) -> &'static str {
    SEARCH_KINDS
        .into_iter()
        .find(|(candidate, _, _)| *candidate == kind)
        .map_or("item", |(_, label, _)| label)
}

pub(crate) fn origin_label(origin: Origin) -> &'static str {
    SEARCH_ORIGINS
        .into_iter()
        .find(|(candidate, _)| *candidate == origin)
        .map_or("live", |(_, label)| label)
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
pub(super) fn rank(name: &str, query: &str) -> Option<u8> {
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
                if let Some(scope) = self.picker_environment
                    && scope != self.environment
                {
                    Vec::new()
                } else {
                    let all_projects = ProjectKey::All;
                    let project = if self.picker_environment.is_some() {
                        Some(&all_projects)
                    } else {
                        self.project
                    };
                    let sidebar = Sidebar::new(
                        self.index,
                        project,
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
            }
            PickerKind::Projects => {
                let entries = self.index.project_entries(&self.loaded.config.sidebar);
                return pages::projects::picker_rows(&entries, query)
                    .into_iter()
                    .map(|row| match row {
                        pages::projects::PickerRow::AllProjects => Choice::AllProjects,
                        pages::projects::PickerRow::Project(entry) => Choice::Project(entry.id),
                    })
                    .collect();
            }
            PickerKind::NewThread => return self.new_thread_choices(query),
            PickerKind::Environments => {
                vec![(
                    Choice::Environment(self.environment.clone()),
                    self.environment.to_string(),
                )]
            }
            PickerKind::Workspaces => return self.workspace_choices(query),
            PickerKind::Models => return self.model_choices(query),
            PickerKind::Commands => {
                if self.command_palette.is_thread_search(kind, query) {
                    return (0..self.command_palette.search.items.len())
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
                return (0..self.command_palette.files.items.len())
                    .map(Choice::File)
                    .collect();
            }
            PickerKind::Profiles => self
                .settings
                .enabled_profiles()
                .map(|(harness, profile)| {
                    let label = profile
                        .name
                        .as_deref()
                        .filter(|n| !n.trim().is_empty())
                        .map(|n| format!("{} {n} {harness}", profile.slug))
                        .unwrap_or_else(|| format!("{} {harness}", profile.slug));
                    (Choice::Profile(profile.slug.clone()), label)
                })
                .collect(),
            PickerKind::OpenableFiles => self
                .picked_files
                .iter()
                .enumerate()
                .map(|(index, file)| (Choice::OpenableFile(index), file.label.clone()))
                .collect(),
            PickerKind::Attach => return self.path_choices(query),
        };
        matching(choices, query)
    }

    /// What "Attach file…" lists for a typed path: what the directory has that begins with the
    /// name, which comes first if one is it. Hidden files show once their dot is typed.
    fn path_choices(&self, typed: &str) -> Vec<Choice> {
        let Ok(entries) = &self.listing.entries else {
            return Vec::new();
        };
        let (_, name) = split_path(typed);
        let begun = name.to_lowercase();
        let mut found: Vec<_> = entries
            .iter()
            .enumerate()
            .filter(|(_, entry)| {
                entry.name.to_lowercase().starts_with(&begun)
                    && (begun.starts_with('.') || !entry.name.starts_with('.'))
            })
            .collect();
        found.sort_by_key(|(_, entry)| entry.name != name);
        let found = found.into_iter();
        found.map(|(at, _)| Choice::PathEntry(at)).collect()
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
                Some(ProjectKey::All) => Some(Choice::AllProjects),
                Some(ProjectKey::One { project_id, .. }) => {
                    Some(Choice::Project(project_id.clone()))
                }
                _ => None,
            },
            PickerKind::Commands
            | PickerKind::Files
            | PickerKind::Profiles
            | PickerKind::OpenableFiles
            | PickerKind::NewThread
            | PickerKind::Environments
            | PickerKind::Workspaces
            | PickerKind::Models
            | PickerKind::Attach => None,
        };
        self.open_popup(Popup::Picker {
            kind,
            query: String::new(),
            selected,
        });
    }

    /// Opens a picker listing the openable files of the block at the cursor.
    pub(super) fn open_files_picker(&mut self, files: Vec<super::OpenableFile>) {
        self.picked_files = files;
        self.open_picker(PickerKind::OpenableFiles);
    }

    /// Opens the fuzzy file picker for the open Thread's Project directory or Worktree.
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

    /// Opens the Thread picker optionally scoped to a specific Environment.
    pub(super) fn open_thread_picker(
        &mut self,
        environment: Option<crate::connect::EnvironmentName>,
    ) {
        self.open_picker(PickerKind::Threads);
        self.picker_environment = environment;
    }

    pub(super) fn open_popup(&mut self, popup: Popup) {
        self.command_palette.reset();
        self.detach_new_thread_picker();
        self.picker_environment = None;
        self.popup = Some(popup);
        self.page_state.is_searching = false;
        self.pending = Default::default();
    }

    pub(super) fn close_popup(&mut self) {
        self.command_palette.reset();
        self.detach_new_thread_picker();
        self.picker_environment = None;
        self.picked_files.clear();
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
            Action::Close if matches!(self.popup, Some(Popup::ThreadOptions(_))) => {
                self.leave_thread_options();
            }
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
        let waiting_new_thread = self.view().is_new_thread_picker_waiting();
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
                if *kind == PickerKind::NewThread && waiting_new_thread {
                    if control && key.code == KeyCode::Char('c') {
                        self.close_popup();
                    }
                    return Vec::new();
                }
                let is_search = self.command_palette.is_thread_search(*kind, query);
                let focused_filter = self.command_palette.focused_filter;
                match (key.code, typed) {
                    (KeyCode::Char('c'), _) if control => self.close_popup(),
                    (KeyCode::Char('u'), _) if control => {
                        query.clear();
                        *selected = None;
                        self.command_palette.focused_filter = None;
                        self.command_palette.search_mode = false;
                        self.clear_new_thread_picker_error();
                        return self.sync_palette_query();
                    }
                    (KeyCode::PageDown, _) => self.move_in_popup(PAGE as isize),
                    (KeyCode::PageUp, _) => self.move_in_popup(-(PAGE as isize)),
                    (KeyCode::Tab, _) if *kind == PickerKind::Attach => {
                        return self.complete_path();
                    }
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
                        let popped = query.pop();
                        if popped.is_none() {
                            self.command_palette.search_mode = false;
                            self.command_palette.chip_filters = SearchFilters::default();
                        } else if query.is_empty() && self.command_palette.chip_filters.is_empty() {
                            self.command_palette.search_mode = false;
                        }
                        *selected = None;
                        self.command_palette.focused_filter = None;
                        self.clear_new_thread_picker_error();
                        return self.sync_palette_query();
                    }
                    (_, Some('@'))
                        if *kind == PickerKind::Commands && query.is_empty() && !is_search =>
                    {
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
                        self.clear_new_thread_picker_error();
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
            Some(Popup::Rewind(_) | Popup::WorkQuestion(_)) => match (key.code, typed) {
                (KeyCode::Char('c'), _) if control => self.close_popup(),
                (_, Some('j')) => self.move_in_popup(1),
                (_, Some('k')) => self.move_in_popup(-1),
                _ => {}
            },
            Some(Popup::RunningWork(_)) => match (key.code, typed) {
                (KeyCode::Char('c'), _) if control => self.close_popup(),
                (_, Some('j')) => self.move_in_popup(1),
                (_, Some('k')) => self.move_in_popup(-1),
                (_, Some('x')) => return self.stop_work(),
                _ => {}
            },
            Some(Popup::ClosePane(_) | Popup::CloseTab(_)) => match (key.code, typed) {
                (KeyCode::Char('c'), _) if control => self.close_popup(),
                (_, Some('y' | 'Y')) => return self.confirm_close(),
                (_, Some('n' | 'N')) => self.close_popup(),
                _ => {}
            },
            Some(Popup::CloseThread(_)) => match (key.code, typed) {
                (KeyCode::Char('c'), _) if control => self.close_popup(),
                (_, Some('j')) => self.move_in_popup(1),
                (_, Some('k')) => self.move_in_popup(-1),
                (_, Some('a' | 'A')) => return self.confirm_close_thread(CloseAction::Archive),
                (_, Some('d' | 'D')) => return self.confirm_close_thread(CloseAction::Delete),
                _ => {}
            },
            Some(Popup::ConfirmArchive(_)) => match (key.code, typed) {
                (KeyCode::Char('c'), _) if control => self.close_popup(),
                (_, Some('y' | 'Y')) => return self.confirm_archive_thread(),
                (_, Some('n' | 'N')) => self.close_popup(),
                _ => {}
            },
            Some(Popup::ConfirmDelete(_)) => match (key.code, typed) {
                (KeyCode::Char('c'), _) if control => self.close_popup(),
                (_, Some('y' | 'Y')) => return self.confirm_delete_thread(),
                (_, Some('n' | 'N')) => self.close_popup(),
                (_, Some(' ' | 'w' | 'W')) => self.toggle_delete_worktree(),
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
            Some(
                Popup::RenameTab { name, .. }
                | Popup::RenameThread { title: name, .. }
                | Popup::WorkspaceInput { value: name, .. },
            ) => match (key.code, typed) {
                (KeyCode::Char('c'), _) if control => self.close_popup(),
                (KeyCode::Char('u'), _) if control => name.clear(),
                (KeyCode::Backspace, _) => {
                    name.pop();
                }
                (_, Some(typed)) => name.push(typed),
                _ => {}
            },
            Some(Popup::ThreadOptions(_)) => return self.thread_options_key(key),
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
        let waiting_new_thread = self.view().is_new_thread_picker_waiting();
        match &mut self.popup {
            Some(Popup::Picker {
                kind,
                query,
                selected,
            }) => {
                if *kind == PickerKind::NewThread && waiting_new_thread {
                    return Vec::new();
                }
                let pasted = one_line(text);
                let pasted = pasted.trim();
                let path = (*kind == PickerKind::Attach)
                    .then(|| single_path(pasted))
                    .flatten();
                if let Some(path) = path {
                    // A dropped file takes the place of what is typed.
                    if path.starts_with(['/', '~']) {
                        query.clear();
                    }
                    query.push_str(&path);
                } else if *kind == PickerKind::Commands
                    && query.is_empty()
                    && !self.command_palette.is_thread_search(*kind, query)
                    && let Some(rest) = pasted.strip_prefix('@')
                {
                    *kind = PickerKind::Files;
                    query.push_str(rest);
                } else {
                    query.push_str(pasted);
                }
                *selected = None;
                self.command_palette.focused_filter = None;
                self.clear_new_thread_picker_error();
                return self.sync_palette_query();
            }
            Some(
                Popup::RenameTab { name, .. }
                | Popup::RenameThread { title: name, .. }
                | Popup::WorkspaceInput { value: name, .. },
            ) => name.push_str(one_line(text).trim()),
            Some(Popup::Form(form)) => form.paste(text),
            Some(Popup::ThreadOptions(_)) => self.paste_in_thread_options(text),
            _ => {}
        }
        Vec::new()
    }

    /// Moves a popup's selection or a form's cursor, or scrolls the help, by this many lines.
    pub(super) fn move_in_popup(&mut self, by: isize) {
        let waiting_new_thread = self.view().is_new_thread_picker_waiting();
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
                if *kind == PickerKind::NewThread && waiting_new_thread {
                    return;
                }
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
            Some(Popup::Rewind(_)) => {
                if let Some(Popup::Rewind(rewinding)) = &mut self.popup {
                    let last = REWIND_MODES.len() - 1;
                    rewinding.at = moved(rewinding.at, last);
                }
            }
            Some(Popup::CloseThread(_)) => {
                if let Some(Popup::CloseThread(dialog)) = &mut self.popup {
                    dialog.selected = dialog.selected.step(by);
                }
            }
            Some(Popup::ThreadOptions(_)) => self.move_in_thread_options(by),
            Some(Popup::RunningWork(_)) => self.move_in_work_list(by),
            Some(Popup::WorkQuestion(_)) => {
                if let Some(Popup::WorkQuestion(question)) = &mut self.popup {
                    let last = question.choices.len().saturating_sub(1);
                    question.at = question.at.saturating_add_signed(by).min(last);
                }
            }
            Some(
                Popup::ClosePane(_)
                | Popup::RenameTab { .. }
                | Popup::RenameThread { .. }
                | Popup::CloseTab(_)
                | Popup::ConfirmArchive(_)
                | Popup::ConfirmDelete(_)
                | Popup::WorkspaceInput { .. },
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
        if let Some(Popup::CloseThread(dialog)) = &self.popup {
            return self.confirm_close_thread(dialog.selected);
        }
        if let Some(Popup::ConfirmArchive(_)) = self.popup {
            return self.confirm_archive_thread();
        }
        if let Some(Popup::ConfirmDelete(_)) = self.popup {
            return self.confirm_delete_thread();
        }
        if let Some(Popup::WorkspaceInput { kind, value }) = &self.popup {
            let (kind, value) = (*kind, value.clone());
            return self.confirm_workspace_input(kind, value);
        }
        if let Some(Popup::RenameTab { .. } | Popup::RenameThread { .. }) = self.popup {
            return self.confirm_name();
        }
        if let Some(Popup::Form(_)) = self.popup {
            return self.save_form();
        }
        if let Some(Popup::Rewind(_)) = self.popup {
            return self.confirm_rewind();
        }
        if let Some(Popup::WorkQuestion(_)) = self.popup {
            return self.answer_work_question();
        }
        if let Some(Popup::RunningWork(_)) = self.popup {
            self.open_work();
            return Vec::new();
        }
        if let Some(Popup::ConversationSettings) = self.popup {
            return self.open_over_conversation();
        }
        if let Some(Popup::Filters { at }) = self.popup {
            return self.toggle_filter(at).into_iter().collect();
        }
        if let Some(Popup::ThreadOptions(_)) = self.popup {
            return self.confirm_thread_option();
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
        // With nothing that matches, the path is tried as it is, which says what is wrong with it.
        if at >= choices.len() && *kind == PickerKind::Attach {
            let typed = query.clone();
            return self.attach_path(&typed);
        }
        // With nothing that matches, the picker stays for another query.
        if at >= choices.len() {
            return Vec::new();
        }
        let choice = choices.swap_remove(at);
        self.choose(choice)
    }

    /// Rewinds as the row at this place of the popup says.
    pub(super) fn choose_rewind(&mut self, at: usize) -> Vec<Effect> {
        if let Some(Popup::Rewind(rewinding)) = &mut self.popup {
            rewinding.at = at;
        }
        self.confirm_rewind()
    }

    /// Closes the picker and opens what was chosen in it.
    pub(super) fn choose(&mut self, choice: Choice) -> Vec<Effect> {
        let hit = match &choice {
            Choice::SearchHit(index) => self.command_palette.search.items.get(*index).cloned(),
            _ => None,
        };
        let file = match &choice {
            Choice::File(index) => self
                .command_palette
                .files
                .items
                .get(*index)
                .map(|m| m.path.clone()),
            _ => None,
        };
        let openable_file = match &choice {
            Choice::OpenableFile(index) => self
                .picked_files
                .get(*index)
                .map(|file| file.target.clone()),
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
        if matches!(
            choice,
            Choice::NewThreadProject(_)
                | Choice::NewThreadDirectory(_)
                | Choice::NewThreadClone { .. }
        ) && self.view().is_new_thread_picker_waiting()
        {
            return Vec::new();
        }
        // A directory keeps "Attach file…" open.
        if let Choice::PathEntry(index) = choice {
            return self.choose_path(index);
        }
        let project_op = match &choice {
            Choice::NewThreadDirectory(path) => Some(PendingProjectOp::Add { path: path.clone() }),
            Choice::NewThreadClone { source, .. } => Some(PendingProjectOp::Clone {
                source: source.clone(),
            }),
            _ => None,
        };
        if let Some(op) = project_op {
            if let Some(Popup::Picker {
                kind: PickerKind::NewThread,
                selected,
                ..
            }) = &mut self.popup
            {
                *selected = Some(choice);
            }
            return self.start_project_op(op);
        }
        self.close_popup();
        match choice {
            Choice::Thread(id) => self.open_thread_anywhere(&id),
            Choice::AllProjects => self.switch_to_all_projects(),
            Choice::Project(id) => self.switch_project(&id),
            Choice::NewThreadProject(id) => self.new_thread_in_project(&id),
            Choice::NewThreadDirectory(_) | Choice::NewThreadClone { .. } => Vec::new(),
            Choice::Environment(env) => {
                self.inform(format!("Using Environment {env}"));
                Vec::new()
            }
            Choice::Workspace(WorkspaceChoice::Checkout) => {
                self.apply_workspace_strategy(WorkspaceStrategy::Checkout)
            }
            Choice::Workspace(WorkspaceChoice::NewWorktree) => {
                self.open_workspace_input(WorkspaceInputKind::NewWorktreeBase);
                Vec::new()
            }
            Choice::Workspace(WorkspaceChoice::ExistingWorktree(path)) => {
                self.apply_workspace_strategy(WorkspaceStrategy::ExistingWorktree { path })
            }
            Choice::Workspace(WorkspaceChoice::ExistingWorktreePrompt) => {
                self.open_workspace_input(WorkspaceInputKind::ExistingWorktreePath);
                Vec::new()
            }
            Choice::Model(model) | Choice::ModelCustom(model) => self.choose_model(model),
            Choice::Page(route) => self.open_page(route),
            Choice::Command(id) => self
                .palette_commands
                .iter()
                .find(|command| command.id == id)
                .map(|command| command.run)
                .map_or_else(Vec::new, |run| run(self)),
            Choice::SearchHit(_) => hit.map_or_else(Vec::new, |hit| self.open_search_hit(hit)),
            Choice::File(_) => file.map_or_else(Vec::new, |path| self.open_picked_file(path, line)),
            Choice::Profile(slug) => self.switch_profile(slug),
            Choice::OpenableFile(_) => openable_file
                .map(|target| self.open_file(target))
                .into_iter()
                .collect(),
            // Taken before the popup was closed.
            Choice::PathEntry(_) => Vec::new(),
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
            effects.extend(self.go_to_sought());
        }
        effects
    }

    /// Refreshes the active Command Palette, file picker or New thread picker request after its
    /// query or filters change.
    pub(super) fn sync_palette_query(&mut self) -> Vec<Effect> {
        let Some(Popup::Picker { kind, query, .. }) = &self.popup else {
            return Vec::new();
        };
        if *kind == PickerKind::Files {
            return self.sync_file_search(query.clone());
        }
        if *kind == PickerKind::Attach {
            let query = query.clone();
            return self.sync_listing(&query);
        }
        if *kind == PickerKind::NewThread {
            let query = query.clone();
            return self.sync_directory_suggest(&query);
        }
        if !self.command_palette.is_thread_search(*kind, query) {
            self.command_palette.search.clear();
            return Vec::new();
        }
        let parsed = self.command_palette.parse_search(query, &self.index);
        if parsed.invalid_filter.is_some() || parsed.query.is_empty() {
            self.command_palette.search.clear();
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
        self.command_palette
            .search
            .begin(body)
            .into_iter()
            .collect()
    }

    fn sync_file_search(&mut self, raw_query: String) -> Vec<Effect> {
        let Some(thread) = &self.thread else {
            self.command_palette
                .files
                .fail("No Thread is open".to_owned());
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
            self.command_palette
                .files
                .fail("The Thread has no Project or directory to search".to_owned());
            return Vec::new();
        }
        let (query, _) = parse_file_query(&raw_query);
        let body = RequestBody::FileSearch {
            project_id,
            cwd,
            query: query.to_owned(),
            limit: None,
        };
        self.command_palette.files.begin(body).into_iter().collect()
    }

    /// Asks for the zoxide rows that answer the New thread picker's query, unless
    /// `new_thread.zoxide` turns them off.
    fn sync_directory_suggest(&mut self, query: &str) -> Vec<Effect> {
        if !self.loaded.config.new_thread.zoxide {
            self.command_palette.directories.clear();
            return Vec::new();
        }
        let query = query.trim();
        let body = RequestBody::DirectorySuggest {
            query: (!query.is_empty()).then(|| query.to_owned()),
            limit: None,
        };
        self.command_palette
            .directories
            .begin(body)
            .into_iter()
            .collect()
    }

    /// Cycles one Thread search filter chip and re-runs the search.
    pub(super) fn cycle_palette_filter(
        &mut self,
        filter: PaletteFilter,
        back: bool,
    ) -> Vec<Effect> {
        let current = match &self.popup {
            Some(Popup::Picker { query, .. }) => {
                self.command_palette
                    .parse_search(query, &self.index)
                    .filters
            }
            _ => self.command_palette.chip_filters.clone(),
        };
        if let Some(Popup::Picker {
            query, selected, ..
        }) = &mut self.popup
        {
            *query = strip_inline_filter(query, filter);
            *selected = None;
        }
        self.command_palette.search_mode = true;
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
                filters.project_id = cycle_option(&options, current.project_id.as_ref(), back);
            }
            PaletteFilter::Harness => {
                let options = available_harnesses(&self.index);
                filters.harness = cycle_option(&options, current.harness.as_ref(), back);
            }
            PaletteFilter::Kind => {
                let options: [SearchItemKind; 5] = SEARCH_KINDS.map(|(kind, _, _)| kind);
                let current_kind = current.kinds.first().copied();
                filters.kinds = cycle_option(&options, current_kind.as_ref(), back)
                    .into_iter()
                    .collect();
            }
            PaletteFilter::Origin => {
                let options: [Origin; 3] = SEARCH_ORIGINS.map(|(origin, _)| origin);
                filters.origin = cycle_option(&options, current.origin.as_ref(), back);
            }
        }
        self.sync_palette_query()
    }

    /// Records the request id assigned to the latest queued Command Palette or file picker request.
    pub(super) fn palette_requested(&mut self, id: RequestId, body: &RequestBody) {
        self.command_palette.search.requested(id, body);
        self.command_palette.files.requested(id, body);
        self.command_palette.directories.requested(id, body);
    }

    /// Applies a `ThreadSearch`, `FileSearch` or `DirectorySuggest` response if it belongs to the
    /// latest in-flight query.
    pub(super) fn palette_answered(&mut self, request_id: RequestId, outcome: Outcome) {
        if self.command_palette.search.take_if_in_flight(request_id) {
            self.changed = true;
            match outcome {
                Outcome::Result(ResponseBody::ThreadSearchResults { hits, truncated }) => {
                    self.command_palette.search.finish(hits, truncated);
                }
                Outcome::Error(error) => self.command_palette.search.finish_error(error.message),
                Outcome::Result(_) => {}
            }
            return;
        }
        if self
            .command_palette
            .directories
            .take_if_in_flight(request_id)
        {
            self.changed = true;
            // A refusal only means that there are no zoxide rows.
            if let Outcome::Result(ResponseBody::DirectorySuggestions { directories }) = outcome {
                self.command_palette.directories.finish(directories, false);
            }
            return;
        }
        if self.command_palette.files.take_if_in_flight(request_id) {
            self.changed = true;
            match outcome {
                Outcome::Result(ResponseBody::FileSearchResults { matches, truncated }) => {
                    self.command_palette.files.finish(matches, truncated);
                }
                Outcome::Error(error) => self.command_palette.files.finish_error(error.message),
                Outcome::Result(_) => {}
            }
        }
    }

    /// Opens the rename prompt for the open Thread, prefilled with its current title.
    pub(super) fn ask_thread_rename(&mut self) -> Vec<Effect> {
        let Some(thread_id) = self.require_open_thread() else {
            return Vec::new();
        };
        self.ask_thread_rename_for(thread_id)
    }

    /// Opens the rename prompt for the target Thread (selected in sidebar or open).
    pub(super) fn ask_thread_rename_selected(&mut self) -> Vec<Effect> {
        let Some(thread_id) = self.require_target_thread() else {
            return Vec::new();
        };
        self.ask_thread_rename_for(thread_id)
    }

    fn ask_thread_rename_for(&mut self, thread_id: ThreadId) -> Vec<Effect> {
        let title = self
            .index
            .thread(&thread_id)
            .and_then(|thread| thread.title.as_deref())
            .map(one_line)
            .unwrap_or_default();
        self.open_popup(Popup::RenameThread { thread_id, title });
        Vec::new()
    }

    /// Pins or unpins the open Thread from the Command Palette.
    fn pin_or_unpin_open_thread(&mut self) -> Vec<Effect> {
        let Some(thread_id) = self.require_open_thread() else {
            return Vec::new();
        };
        self.pin_or_unpin_for(thread_id)
    }

    /// Regenerates the open Thread's title from the Command Palette.
    fn regenerate_open_thread_title(&mut self) -> Vec<Effect> {
        let Some(thread_id) = self.require_open_thread() else {
            return Vec::new();
        };
        self.regenerate_title_for(thread_id)
    }

    /// Opens the mandatory Delete confirmation for the open Thread from the Command Palette.
    fn ask_thread_delete(&mut self) -> Vec<Effect> {
        let Some(thread_id) = self.require_open_thread() else {
            return Vec::new();
        };
        self.open_delete_confirm(thread_id);
        Vec::new()
    }

    /// Archives the open Thread, or unarchives it if it is already archived.
    pub(super) fn archive_or_unarchive_thread(&mut self) -> Vec<Effect> {
        let Some(thread_id) = self.require_open_thread() else {
            return Vec::new();
        };
        self.archive_or_unarchive_target(thread_id)
    }

    /// Opens and focuses the diff panel for the open Thread.
    pub(super) fn open_diff_from_palette(&mut self) -> Vec<Effect> {
        if self.require_open_thread().is_none() {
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
