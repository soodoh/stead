//! New thread Drafts: the All Projects picker hook, empty-state setup chips, workspace switching,
//! and cached `model_list` choices (without hidden models, allowing unlisted models to be typed).

use std::collections::{BTreeMap, HashSet};
use std::path::Path;

use stead_client::RequestId;
use stead_protocol::harness::ModelInfo;
use stead_protocol::request::{Outcome, RequestBody, ResponseBody};
use stead_protocol::thread::{ThreadOptions, WorkspaceStrategy};
use stead_protocol::thread_log::{ItemKind, ThreadId};

use super::index::{is_same_or_descendant, trim_trailing_slash};
use super::pages::projects::{NewThreadRow, new_thread_rows};
use super::popup::{Choice, PickerKind, Popup, rank};
use super::{App, Effect, ThreadStatus, ViewState};
use crate::config::{ProjectKey, View};
use crate::text::one_line;

/// The four interactive setup chips shown on an empty New thread Draft.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum NewThreadChip {
    #[default]
    Environment,
    Workspace,
    Profile,
    Model,
}

impl NewThreadChip {
    /// Display order of the setup chips.
    pub(crate) const ALL: [Self; 4] = [
        Self::Environment,
        Self::Workspace,
        Self::Profile,
        Self::Model,
    ];

    /// Short label shown before the chip's current value.
    pub(crate) fn label(self) -> &'static str {
        match self {
            Self::Environment => "env",
            Self::Workspace => "workspace",
            Self::Profile => "profile",
            Self::Model => "model",
        }
    }

    /// Moves to the next or previous chip, wrapping at both ends.
    pub(crate) fn step(self, back: bool) -> Self {
        let at = Self::ALL.iter().position(|chip| *chip == self).unwrap_or(0);
        let len = Self::ALL.len();
        let next = if back {
            (at + len - 1) % len
        } else {
            (at + 1) % len
        };
        Self::ALL[next]
    }
}

/// An option shown inside the workspace chip picker.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum WorkspaceChoice {
    Checkout,
    NewWorktree,
    ExistingWorktree(String),
    ExistingWorktreePrompt,
}

/// Which text prompt is open for configuring a workspace strategy.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum WorkspaceInputKind {
    NewWorktreeBase,
    ExistingWorktreePath,
}

/// Cached `model_list` state for one Harness profile.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct ModelListState {
    pub(crate) models: Vec<ModelInfo>,
    pub(crate) default_model: Option<String>,
    pub(crate) loading: bool,
    pub(crate) error: Option<String>,
    queued: bool,
    request_id: Option<RequestId>,
}

/// A `thread_create` issued to replace an empty Draft with a different workspace strategy.
#[derive(Debug)]
pub(super) struct PendingWorkspaceSwitch {
    pub(super) old_thread_id: ThreadId,
    pub(super) strategy: WorkspaceStrategy,
}

/// A `project_add` or `project_clone` started from the New thread picker.
#[derive(Clone, Debug, PartialEq, Eq)]
enum PendingProjectOp {
    Add { path: String },
    Clone { source: String },
}

impl PendingProjectOp {
    fn waiting_label(&self) -> String {
        match self {
            Self::Add { path } => format!("Adding {}…", one_line(path)),
            Self::Clone { source } => format!("Cloning {}…", one_line(source)),
        }
    }
}

/// Whether the open New thread picker is waiting for a queued or in-flight Project request.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PickerWait {
    Queued,
    InFlight(RequestId),
}

/// State owned by the New thread empty-state chips, picker, and workspace/model pickers.
#[derive(Debug, Default)]
pub(crate) struct NewThreadState {
    /// Hook registered by #132's New thread picker when `A-n` runs in All Projects.
    picker_hook: Option<fn(&mut App) -> Vec<Effect>>,
    /// Project add/clone queued by the New thread picker before `App::requested` records its id.
    queued_project_op: Option<PendingProjectOp>,
    /// In-flight `project_add` / `project_clone` requests started from the New thread picker.
    pending_project_ops: BTreeMap<RequestId, PendingProjectOp>,
    /// Waiting request currently attached to the open New thread picker, if any.
    picker_wait: Option<PickerWait>,
    /// Last refusal or failure message shown inside the open New thread picker.
    picker_error: Option<String>,
    /// The chip highlighted when `Focus::Conversation` is active on an empty Draft.
    selected_chip: NewThreadChip,
    /// Chosen workspace strategy per newly created empty Draft.
    workspaces: BTreeMap<ThreadId, WorkspaceStrategy>,
    /// Workspace switch queued before `App::requested` records its `RequestId`.
    queued_workspace: Option<(ThreadId, WorkspaceStrategy)>,
    /// In-flight workspace switch requests keyed by `RequestId`.
    pending_workspaces: BTreeMap<RequestId, PendingWorkspaceSwitch>,
    /// Blank Drafts deleted silently after switching to a replacement workspace Draft.
    replaced_drafts: HashSet<ThreadId>,
    /// Cached `model_list` results keyed by Harness profile slug.
    model_lists: BTreeMap<String, ModelListState>,
}

impl ViewState<'_> {
    /// Whether the open View should render the New thread empty-state heading and setup chips.
    /// Matches `stead-daemon`'s `thread_log::has_conversation`, so non-conversation entries such
    /// as `ProfileChanged`, `Notice`, and `FreshSession` keep the chips visible.
    pub(crate) fn shows_new_thread_chips(&self) -> bool {
        if self.open_subagent().is_some()
            || self.status == ThreadStatus::Opening
            || self.items.as_slice().iter().any(|item| {
                matches!(
                    item.kind,
                    ItemKind::UserMessage { .. } | ItemKind::TurnStarted { .. }
                )
            })
            || self.copying_on(&super::CopySource::Conversation).is_some()
        {
            return false;
        }
        self.open_thread()
            .and_then(|id| self.index.thread(id))
            .is_some_and(|record| record.empty)
    }

    /// Which New thread setup chip is currently highlighted for keyboard activation.
    pub(crate) fn new_thread_chip(&self) -> NewThreadChip {
        self.new_thread.selected_chip
    }

    /// The heading shown above the New thread chips.
    pub(crate) fn new_thread_heading(&self) -> String {
        let project = self
            .open_thread_record()
            .and_then(|(_, thread)| self.index.project_id(thread))
            .map(|id| self.index.project_name(id));
        match project.filter(|name| !name.trim().is_empty()) {
            Some(name) => format!("What should we work on in {name}?"),
            None => "What should we work on?".to_owned(),
        }
    }

    /// Current display value for one New thread setup chip.
    pub(crate) fn new_thread_chip_value(&self, chip: NewThreadChip) -> String {
        let thread = self.open_thread_record();
        match chip {
            NewThreadChip::Environment => self.environment.to_string(),
            NewThreadChip::Workspace => match thread {
                Some((id, record)) => {
                    if let Some(strategy) = self.new_thread.workspaces.get(id) {
                        format_workspace_strategy(strategy)
                    } else if let Some(project_id) = self.index.project_id(record)
                        && let Some(project_path) = self.index.project_path(project_id)
                        && !trim_trailing_slash(&project_path).is_empty()
                        && !is_same_or_descendant(&record.cwd, &project_path)
                        && !record.cwd.trim().is_empty()
                    {
                        format!("worktree ({})", dir_label(&record.cwd))
                    } else {
                        "checkout".to_owned()
                    }
                }
                None => "checkout".to_owned(),
            },
            NewThreadChip::Profile => thread
                .map(|(_, record)| record.profile.as_str())
                .filter(|profile| !profile.is_empty())
                .unwrap_or("default")
                .to_owned(),
            NewThreadChip::Model => thread
                .and_then(|(_, record)| record.model.as_deref())
                .filter(|model| !model.trim().is_empty())
                .unwrap_or("default")
                .to_owned(),
        }
    }

    /// Cached `model_list` state for `profile`, if any request has been made.
    pub(crate) fn model_list_state(&self, profile: &str) -> Option<&ModelListState> {
        self.new_thread.model_lists.get(profile)
    }

    /// Visible choices for the All Projects New thread picker.
    pub(crate) fn new_thread_choices(&self, query: &str) -> Vec<Choice> {
        let entries = self.index.project_entries(&self.loaded.config.sidebar);
        new_thread_rows(&entries, |id| self.index.project_path(id), query)
            .into_iter()
            .map(|row| match row {
                NewThreadRow::Project(entry) => Choice::NewThreadProject(entry.id),
                NewThreadRow::Directory(path) => Choice::NewThreadDirectory(path),
                NewThreadRow::Clone { source, repo_name } => {
                    Choice::NewThreadClone { source, repo_name }
                }
            })
            .collect()
    }

    /// Whether the open New thread picker is waiting on a `project_add` or `project_clone`.
    pub(crate) fn is_new_thread_picker_waiting(&self) -> bool {
        self.new_thread.picker_wait.is_some()
    }

    /// Status banner text for the New thread picker (`(text, is_warning)`).
    pub(crate) fn new_thread_picker_status(&self) -> Option<(String, bool)> {
        if let Some(wait) = self.new_thread.picker_wait {
            let op = match wait {
                PickerWait::Queued => self.new_thread.queued_project_op.as_ref(),
                PickerWait::InFlight(id) => self.new_thread.pending_project_ops.get(&id),
            };
            return op.map(|op| (op.waiting_label(), false));
        }
        self.new_thread
            .picker_error
            .as_deref()
            .map(|error| (one_line(error), true))
    }

    /// Visible choices for the workspace chip picker.
    pub(crate) fn workspace_choices(&self, query: &str) -> Vec<Choice> {
        let mut items = vec![
            (
                Choice::Workspace(WorkspaceChoice::Checkout),
                "Checkout".to_owned(),
            ),
            (
                Choice::Workspace(WorkspaceChoice::NewWorktree),
                "New worktree… from base ref".to_owned(),
            ),
        ];
        if let Some(project_id) = self
            .open_thread_record()
            .and_then(|(_, thread)| self.index.project_id(thread))
        {
            for path in self.index.project_worktrees(project_id) {
                let label = format!("Worktree {} {path}", dir_label(&path));
                items.push((
                    Choice::Workspace(WorkspaceChoice::ExistingWorktree(path)),
                    label,
                ));
            }
        }
        items.push((
            Choice::Workspace(WorkspaceChoice::ExistingWorktreePrompt),
            "Existing worktree path…".to_owned(),
        ));
        if query.is_empty() {
            return items.into_iter().map(|(choice, _)| choice).collect();
        }
        let mut ranked: Vec<_> = items
            .into_iter()
            .filter_map(|(choice, text)| Some((rank(&text, query)?, choice)))
            .collect();
        ranked.sort_by_key(|(score, _)| *score);
        ranked.into_iter().map(|(_, choice)| choice).collect()
    }

    /// Visible choices for the model chip picker, excluding hidden models and offering any typed
    /// unlisted model id.
    pub(crate) fn model_choices(&self, query: &str) -> Vec<Choice> {
        let profile = self
            .open_thread_record()
            .map(|(_, record)| record.profile.as_str())
            .unwrap_or_default();
        let trimmed = query.trim();
        let mut choices = Vec::new();
        if trimmed.is_empty() {
            choices.push(Choice::Model(String::new()));
        }
        let mut exact_listed = false;
        if let Some(state) = self.new_thread.model_lists.get(profile) {
            let mut ranked: Vec<(u8, String)> = state
                .models
                .iter()
                .filter(|model| !model.hidden)
                .filter_map(|model| {
                    if !trimmed.is_empty() && model.id == trimmed {
                        exact_listed = true;
                    }
                    if trimmed.is_empty() {
                        return Some((0, model.id.clone()));
                    }
                    let id_rank = rank(&model.id, trimmed);
                    let name_rank = rank(&model.name, trimmed);
                    let score = id_rank.into_iter().chain(name_rank).min()?;
                    Some((score, model.id.clone()))
                })
                .collect();
            if !trimmed.is_empty() {
                ranked.sort_by_key(|(score, _)| *score);
            }
            choices.extend(ranked.into_iter().map(|(_, id)| Choice::Model(id)));
        }
        if !trimmed.is_empty() && !exact_listed {
            choices.push(Choice::ModelCustom(trimmed.to_owned()));
        }
        choices
    }

    /// Looks up a non-hidden `ModelInfo` by id for the open Thread's profile.
    pub(crate) fn model_info(&self, model_id: &str) -> Option<&ModelInfo> {
        let (_, record) = self.open_thread_record()?;
        self.new_thread
            .model_lists
            .get(record.profile.as_str())?
            .models
            .iter()
            .find(|model| !model.hidden && model.id == model_id)
    }

    /// The open Thread's Harness profile's default model id, if `model_list` reported one.
    pub(crate) fn default_model_id(&self) -> Option<&str> {
        let (_, record) = self.open_thread_record()?;
        self.new_thread
            .model_lists
            .get(record.profile.as_str())?
            .default_model
            .as_deref()
    }
}

impl App {
    /// Registers #132's picker hook invoked when New thread runs while viewing All Projects.
    pub fn set_new_thread_picker(&mut self, picker: fn(&mut App) -> Vec<Effect>) {
        self.new_thread.picker_hook = Some(picker);
    }

    /// Creates a new Draft in the open Project, or invokes the All Projects New thread picker.
    pub(super) fn new_thread(&mut self) -> Vec<Effect> {
        // One that is being created comes first.
        if self.view.is_none() {
            return Vec::new();
        }
        match &self.project {
            None => Vec::new(),
            Some(ProjectKey::All) => {
                if let Some(hook) = self.new_thread.picker_hook {
                    hook(self)
                } else {
                    self.open_picker(PickerKind::NewThread);
                    Vec::new()
                }
            }
            Some(ProjectKey::One { project_id, .. }) => match self.index.project_path(project_id) {
                Some(path) => self.await_new_thread(path),
                None => Vec::new(),
            },
        }
    }

    /// Switches to `project_id` and creates a new Draft in it.
    pub(super) fn new_thread_in_project(&mut self, project_id: &str) -> Vec<Effect> {
        let Some(environment_id) = self.environment_id else {
            return Vec::new();
        };
        let Some(path) = self.index.project_path(project_id) else {
            return Vec::new();
        };
        self.project = Some(ProjectKey::One {
            environment_id,
            project_id: project_id.to_owned(),
        });
        self.await_new_thread(path)
    }

    /// Sends `project_add` for an unadded folder picked in the New thread picker and waits inside
    /// the picker for the answer.
    pub(super) fn start_project_add(&mut self, path: String) -> Vec<Effect> {
        if self.new_thread.picker_wait.is_some() {
            return Vec::new();
        }
        self.new_thread.picker_error = None;
        self.new_thread.picker_wait = Some(PickerWait::Queued);
        self.new_thread.queued_project_op = Some(PendingProjectOp::Add { path: path.clone() });
        self.changed = true;
        vec![Effect::Request(RequestBody::ProjectAdd {
            path,
            title: None,
        })]
    }

    /// Sends `project_clone` for a git URL or `owner/repo` picked in the New thread picker and
    /// waits inside the picker for the answer.
    pub(super) fn start_project_clone(&mut self, source: String) -> Vec<Effect> {
        if self.new_thread.picker_wait.is_some() {
            return Vec::new();
        }
        self.new_thread.picker_error = None;
        self.new_thread.picker_wait = Some(PickerWait::Queued);
        self.new_thread.queued_project_op = Some(PendingProjectOp::Clone {
            source: source.clone(),
        });
        self.changed = true;
        vec![Effect::Request(RequestBody::ProjectClone {
            source,
            destination: None,
            title: None,
        })]
    }

    /// Clears the last refusal/failure message shown in the New thread picker.
    pub(super) fn clear_new_thread_picker_error(&mut self) {
        self.new_thread.picker_error = None;
    }

    /// Detaches any waiting request from the closed New thread picker while letting in-flight
    /// requests keep running in the background.
    pub(super) fn detach_new_thread_picker(&mut self) {
        self.new_thread.picker_wait = None;
        self.new_thread.picker_error = None;
    }

    /// Focuses the setup chips on the current chip, or moves forward/backward once focused.
    pub(super) fn step_new_thread_chip(&mut self, back: bool) {
        if self.focus == super::Focus::Conversation {
            self.new_thread.selected_chip = self.new_thread.selected_chip.step(back);
        } else {
            self.set_focus(super::Focus::Conversation);
        }
        self.changed = true;
    }

    /// Activates one of the New thread setup chips.
    pub(super) fn activate_new_thread_chip(&mut self, chip: NewThreadChip) -> Vec<Effect> {
        if !self.view().shows_new_thread_chips() {
            return Vec::new();
        }
        self.new_thread.selected_chip = chip;
        match chip {
            NewThreadChip::Environment => {
                self.open_picker(PickerKind::Environments);
                Vec::new()
            }
            NewThreadChip::Workspace => {
                self.open_picker(PickerKind::Workspaces);
                Vec::new()
            }
            NewThreadChip::Profile => {
                self.open_picker(PickerKind::Profiles);
                self.request_harnesses_if_needed().into_iter().collect()
            }
            NewThreadChip::Model => {
                let profile = self
                    .view()
                    .open_thread()
                    .and_then(|id| self.index.thread(id))
                    .map(|record| record.profile.clone())
                    .unwrap_or_default();
                self.open_picker(PickerKind::Models);
                if profile.is_empty() {
                    Vec::new()
                } else {
                    self.request_model_list_if_needed(profile)
                        .into_iter()
                        .collect()
                }
            }
        }
    }

    /// Opens the single-line prompt for a new Worktree base ref or an existing Worktree path.
    pub(super) fn open_workspace_input(&mut self, kind: WorkspaceInputKind) {
        self.open_popup(Popup::WorkspaceInput {
            kind,
            value: String::new(),
        });
    }

    /// Applies the entered new Worktree base ref or existing Worktree path.
    pub(super) fn confirm_workspace_input(
        &mut self,
        kind: WorkspaceInputKind,
        value: String,
    ) -> Vec<Effect> {
        let trimmed = value.trim();
        match kind {
            WorkspaceInputKind::NewWorktreeBase => {
                self.close_popup();
                let base = (!trimmed.is_empty()).then(|| trimmed.to_owned());
                self.apply_workspace_strategy(WorkspaceStrategy::NewWorktree { base, branch: None })
            }
            WorkspaceInputKind::ExistingWorktreePath => {
                if trimmed.is_empty() {
                    self.inform("Enter a worktree path".to_owned());
                    return Vec::new();
                }
                self.close_popup();
                self.apply_workspace_strategy(WorkspaceStrategy::ExistingWorktree {
                    path: trimmed.to_owned(),
                })
            }
        }
    }

    /// Replaces the open empty Draft with a new Draft created using `strategy`, carrying over its
    /// options and unsent composer text.
    pub(super) fn apply_workspace_strategy(&mut self, strategy: WorkspaceStrategy) -> Vec<Effect> {
        let Some(old_thread_id) = self.view().open_thread().cloned() else {
            return Vec::new();
        };
        if !self.view().shows_new_thread_chips() {
            return Vec::new();
        }
        let Some(record) = self.index.thread(&old_thread_id).cloned() else {
            return Vec::new();
        };
        let project_path = self
            .index
            .project_id(&record)
            .and_then(|id| self.index.project_path(id));
        let cwd = project_path.clone().unwrap_or_else(|| record.cwd.clone());
        let is_same = match &strategy {
            WorkspaceStrategy::Checkout => {
                project_path
                    .as_deref()
                    .is_some_and(|p| is_same_or_descendant(&record.cwd, p))
                    && !matches!(
                        self.new_thread.workspaces.get(&old_thread_id),
                        Some(WorkspaceStrategy::NewWorktree { .. })
                    )
            }
            WorkspaceStrategy::ExistingWorktree { path } => {
                trim_trailing_slash(&record.cwd) == trim_trailing_slash(path)
            }
            WorkspaceStrategy::NewWorktree { .. } => false,
        };
        if is_same {
            self.inform("Already using that workspace".to_owned());
            return Vec::new();
        }
        let model_options = record
            .model_options
            .into_iter()
            .map(|(k, v)| (k, Some(v)))
            .collect();
        let options = ThreadOptions {
            profile: (!record.profile.is_empty()).then_some(record.profile),
            model: record.model,
            effort: record.effort,
            model_options,
            access_level: Some(record.access_level),
            plan_mode: Some(record.plan_mode),
        };
        self.new_thread.queued_workspace = Some((old_thread_id, strategy.clone()));
        self.await_new_thread_with(cwd, Some(Box::new(options)), Some(Box::new(strategy)))
    }

    /// Requests `model_list` for `profile` (`refresh: false`, letting Steady serve its cached
    /// list or re-read after sign-in/settings changes) while keeping any prior models visible.
    /// Skips only when a request for `profile` is already queued or in flight.
    pub(super) fn request_model_list_if_needed(&mut self, profile: String) -> Option<Effect> {
        let entry = self
            .new_thread
            .model_lists
            .entry(profile.clone())
            .or_default();
        if entry.loading || entry.queued || entry.request_id.is_some() {
            return None;
        }
        entry.queued = true;
        entry.loading = true;
        entry.error = None;
        let thread_id = self.view().open_thread().cloned();
        Some(Effect::Request(RequestBody::ModelList {
            profile,
            refresh: false,
            thread_id,
        }))
    }

    /// Applies the chosen model id (or empty string for Harness default) to the open Thread.
    pub(super) fn choose_model(&mut self, model: String) -> Vec<Effect> {
        let Some(thread_id) = self.view().open_thread().cloned() else {
            return Vec::new();
        };
        vec![Effect::Request(RequestBody::ThreadSetOptions {
            thread_id,
            options: ThreadOptions {
                model: Some(model),
                ..ThreadOptions::default()
            },
            on_background_work: None,
        })]
    }

    /// Tracks `RequestId`s for queued `ModelList`, workspace-switch `ThreadCreate`, and
    /// New thread picker `ProjectAdd`/`ProjectClone` requests.
    pub(super) fn new_thread_requested(&mut self, id: RequestId, body: &RequestBody) {
        match body {
            RequestBody::ModelList { profile, .. } => {
                let entry = self
                    .new_thread
                    .model_lists
                    .entry(profile.clone())
                    .or_default();
                if entry.queued {
                    entry.queued = false;
                    entry.request_id = Some(id);
                }
            }
            RequestBody::ThreadCreate { .. } => {
                if let Some((old_thread_id, strategy)) = self.new_thread.queued_workspace.take() {
                    self.new_thread.pending_workspaces.insert(
                        id,
                        PendingWorkspaceSwitch {
                            old_thread_id,
                            strategy,
                        },
                    );
                }
            }
            RequestBody::ProjectAdd { .. }
                if matches!(
                    self.new_thread.queued_project_op,
                    Some(PendingProjectOp::Add { .. })
                ) =>
            {
                let op = self
                    .new_thread
                    .queued_project_op
                    .take()
                    .expect("checked Some");
                self.new_thread.pending_project_ops.insert(id, op);
                if self.new_thread.picker_wait == Some(PickerWait::Queued) {
                    self.new_thread.picker_wait = Some(PickerWait::InFlight(id));
                }
            }
            RequestBody::ProjectClone { .. }
                if matches!(
                    self.new_thread.queued_project_op,
                    Some(PendingProjectOp::Clone { .. })
                ) =>
            {
                let op = self
                    .new_thread
                    .queued_project_op
                    .take()
                    .expect("checked Some");
                self.new_thread.pending_project_ops.insert(id, op);
                if self.new_thread.picker_wait == Some(PickerWait::Queued) {
                    self.new_thread.picker_wait = Some(PickerWait::InFlight(id));
                }
            }
            _ => {}
        }
    }

    /// Handles a `ProjectAdd` or `ProjectClone` answer owned by the New thread picker, matching
    /// strictly by `RequestId`.
    pub(super) fn new_thread_project_answered(
        &mut self,
        request_id: RequestId,
        outcome: Outcome,
    ) -> Option<Vec<Effect>> {
        let op = self.new_thread.pending_project_ops.remove(&request_id)?;
        let is_attached = self.new_thread.picker_wait == Some(PickerWait::InFlight(request_id))
            && matches!(
                self.popup,
                Some(Popup::Picker {
                    kind: PickerKind::NewThread,
                    ..
                })
            );
        if is_attached {
            self.new_thread.picker_wait = None;
        }
        match outcome {
            Outcome::Result(
                ResponseBody::ProjectAdded { project } | ResponseBody::ProjectCloned { project },
            ) => {
                let project_id = project.id.as_str().to_owned();
                let project_path = project.path.clone();
                let label = project
                    .title
                    .as_deref()
                    .filter(|title| !title.trim().is_empty())
                    .map_or_else(|| dir_label(&project.path), str::to_owned);
                self.index.upsert_project(&project);
                self.changed = true;
                if is_attached && let Some(environment_id) = self.environment_id {
                    self.close_popup();
                    self.project = Some(ProjectKey::One {
                        environment_id,
                        project_id,
                    });
                    return Some(self.await_new_thread(project_path));
                }
                let verb = match op {
                    PendingProjectOp::Add { .. } => "Added",
                    PendingProjectOp::Clone { .. } => "Cloned",
                };
                self.inform(format!("{verb} Project {label}"));
                Some(Vec::new())
            }
            Outcome::Error(error) => {
                if is_attached {
                    self.new_thread.picker_error = Some(error.message);
                    self.changed = true;
                } else {
                    self.fail(error.message);
                }
                Some(Vec::new())
            }
            Outcome::Result(_) => Some(Vec::new()),
        }
    }

    /// Applies a `ModelList` response or error to the cached profile state.
    pub(super) fn new_thread_model_list_answered(
        &mut self,
        request_id: RequestId,
        profile: String,
        outcome: Outcome,
    ) {
        let entry = self.new_thread.model_lists.entry(profile).or_default();
        if entry.request_id.is_some() && entry.request_id != Some(request_id) {
            return;
        }
        entry.request_id = None;
        entry.queued = false;
        entry.loading = false;
        match outcome {
            Outcome::Result(ResponseBody::ModelList {
                models,
                default_model,
                error,
                ..
            }) => {
                entry.models = models;
                entry.default_model = default_model;
                entry.error = error.map(|error| error.message);
            }
            Outcome::Error(error) => {
                entry.error = Some(error.message);
            }
            Outcome::Result(_) => {}
        }
        self.changed = true;
    }

    pub(super) fn take_workspace_switch(
        &mut self,
        request_id: RequestId,
    ) -> Option<PendingWorkspaceSwitch> {
        self.new_thread.pending_workspaces.remove(&request_id)
    }

    /// Records the workspace strategy on `new_thread_id`, carries over any draft written on the
    /// old empty Draft, and deletes the replaced blank Draft unless the user returned to it or it
    /// is no longer empty.
    pub(super) fn finish_workspace_switch(
        &mut self,
        switch: PendingWorkspaceSwitch,
        new_thread_id: &ThreadId,
    ) -> Option<Effect> {
        self.new_thread
            .workspaces
            .insert(new_thread_id.clone(), switch.strategy);
        let is_open = self.view().open_thread() == Some(new_thread_id);
        if self.view().open_thread() == Some(&switch.old_thread_id) {
            self.inform("The new Thread is in the sidebar".to_owned());
            return None;
        }
        if self
            .index
            .thread(&switch.old_thread_id)
            .is_some_and(|record| record.empty)
        {
            if let Some(old_composer) = self.composers.remove(&switch.old_thread_id) {
                super::add_before(self.composer_of(new_thread_id.clone()), old_composer);
            }
            let remove_worktree = matches!(
                self.new_thread.workspaces.get(&switch.old_thread_id),
                Some(WorkspaceStrategy::NewWorktree { .. })
            );
            self.new_thread
                .replaced_drafts
                .insert(switch.old_thread_id.clone());
            self.inform(if is_open {
                "Updated workspace".to_owned()
            } else {
                "The new Thread is in the sidebar".to_owned()
            });
            return Some(Effect::Request(RequestBody::ThreadDelete {
                thread_id: switch.old_thread_id,
                remove_worktree,
            }));
        }
        self.inform(if is_open {
            "Updated workspace".to_owned()
        } else {
            "The new Thread is in the sidebar".to_owned()
        });
        None
    }

    /// Returns whether `thread_id` was silently deleted as a replaced empty workspace Draft.
    pub(super) fn take_replaced_draft(&mut self, thread_id: &ThreadId) -> bool {
        self.new_thread.replaced_drafts.remove(thread_id)
    }

    /// Drops cached New thread metadata for a deleted Thread.
    pub(super) fn forget_new_thread(&mut self, id: &ThreadId) {
        self.new_thread.workspaces.remove(id);
        self.new_thread.replaced_drafts.remove(id);
    }

    /// Keeps `new_thread`'s workspace chip in sync if a newly opened View is the current Draft.
    pub(super) fn reset_new_thread_chip(&mut self) {
        if self
            .view
            .as_ref()
            .is_some_and(|view| matches!(view, View::Thread { .. }))
        {
            self.new_thread.selected_chip = NewThreadChip::Environment;
        }
    }
}

fn format_workspace_strategy(strategy: &WorkspaceStrategy) -> String {
    match strategy {
        WorkspaceStrategy::Checkout => "checkout".to_owned(),
        WorkspaceStrategy::NewWorktree {
            base: Some(base), ..
        } => {
            format!("new worktree ({base})")
        }
        WorkspaceStrategy::NewWorktree { base: None, .. } => "new worktree".to_owned(),
        WorkspaceStrategy::ExistingWorktree { path } => {
            format!("worktree ({})", dir_label(path))
        }
    }
}

pub(crate) fn dir_label(path: &str) -> String {
    let trimmed = trim_trailing_slash(path);
    Path::new(trimmed).file_name().map_or_else(
        || trimmed.to_owned(),
        |name| name.to_string_lossy().into_owned(),
    )
}
