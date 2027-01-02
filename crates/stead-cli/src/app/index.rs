//! What the shell knows of an Environment's Threads, Projects and Needs you: the Environment
//! index, read into types.
//!
//! The protocol carries any kind of record and says nothing about what is in one. The kinds here
//! are the ones the shell shows. Every field has a default, so a record from another version of
//! Steady loses only what this `stead` can't read.
//!
//! An Environment without any Project is shown by directory: each directory that a Thread runs in
//! stands in for a Project. A Steady that keeps no Environment index is one of those, and its
//! Threads come from a `thread_list` instead.

use std::cmp::Reverse;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use serde::de::DeserializeOwned;
use serde::{Deserialize, Deserializer};
use serde_json::Value;
use stead_protocol::Timestamp;
use stead_protocol::environment_index::{IndexChange, IndexRecords};
use stead_protocol::forge::THREAD_LINKS_RECORD_KIND;
use stead_protocol::layout::ThreadLayout;
use stead_protocol::open_items::OPEN_ITEMS_RECORD_KIND;
use stead_protocol::project::Project;
use stead_protocol::quota::{QUOTA_RECORD_KIND, QuotaRecord};
use stead_protocol::terminal::{
    ForegroundProgram, TERMINAL_RECORD_KIND, TerminalEndReason, TerminalId,
};
use stead_protocol::thread::{
    AccessLevel, BackgroundWorkReport, ContextUsage, HarnessCommand, ModelOption, ModelOptionValue,
    RunId, THREAD_QUEUE_RECORD_KIND, Thread, ThreadQueue, ThreadState, UsageLimitResume,
};
use stead_protocol::thread_log::{StoredAttachment, ThreadId};

use super::pages::projects::ProjectEntry;
use super::sidebar::is_hidden;
use crate::config::{self, ProjectKey};
use crate::text::created_at;

fn default_access_level() -> AccessLevel {
    AccessLevel::Supervised
}

/// A `thread` record, whose key is the Thread's id.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
#[serde(default)]
pub(crate) struct ThreadRecord {
    /// The directory its Harness runs in.
    pub(crate) cwd: String,
    pub(crate) title: Option<String>,
    /// The slug of its Harness profile.
    pub(crate) profile: String,
    /// The name of its Harness.
    pub(crate) harness: Option<String>,
    /// The model it is configured with, if any.
    pub(crate) model: Option<String>,
    /// The effort level it is configured with, if any.
    pub(crate) effort: Option<String>,
    /// The model options chosen for this Thread, by option id.
    pub(crate) model_options: BTreeMap<String, ModelOptionValue>,
    /// The model options currently on offer for this Thread's model.
    pub(crate) offered_model_options: Vec<ModelOption>,
    /// What its agent may do without asking.
    #[serde(default = "default_access_level")]
    pub(crate) access_level: AccessLevel,
    /// Whether plan mode is enabled.
    pub(crate) plan_mode: bool,
    pub(crate) state: Activity,
    /// Its live Background work report, beside its state.
    pub(crate) background_work: BackgroundWorkReport,
    /// Set while changed settings of its Harness profile wait for its Background work.
    pub(crate) pending_profile_settings: bool,
    /// The Harness profile that it switches to once its Background work finishes.
    pub(crate) pending_profile_switch: Option<String>,
    /// The key of its `project` record.
    pub(crate) project_id: Option<String>,
    /// The Thread that started it, or that it was forked from.
    pub(crate) parent_id: Option<ThreadId>,
    pub(crate) pinned: bool,
    pub(crate) archived: bool,
    /// Set while no message has been sent in it: it is an empty Draft.
    pub(crate) empty: bool,
    /// The text in its composer.
    pub(crate) draft: Option<String>,
    /// The files in its composer.
    pub(crate) draft_attachments: Vec<StoredAttachment>,
    pub(crate) tags: Vec<String>,
    /// What its Harness session can do now, by the names of `stead-harness`'s capabilities, as
    /// far as Steady says.
    pub(crate) capabilities: Vec<String>,
    /// Whether `model` can be changed at launch when live capabilities omit `set_model`.
    pub(crate) model_at_launch: bool,
    /// Whether `effort` can be changed at launch when live capabilities omit `set_effort`.
    pub(crate) effort_at_launch: bool,
    /// Slash commands and skills advertised by the running Harness.
    pub(crate) commands: Vec<HarnessCommand>,
    /// The latest Suggested reply offered by the Harness, if any.
    pub(crate) suggested_reply: Option<String>,
    /// How full the context window of its own agent is, if it has said so.
    pub(crate) context_usage: Option<ContextUsage>,
    /// When a usage limit resets, while `state == WaitingForReset`.
    pub(crate) resets_at: Option<Timestamp>,
    /// Scheduled resume or refusal state, while `state == WaitingForReset`.
    pub(crate) usage_limit_resume: Option<UsageLimitResume>,
    /// The Run that started it, if a Workflow did.
    pub(crate) run_id: Option<RunId>,
    /// The name of the Step in that Run.
    pub(crate) step: Option<String>,
    /// When its owner last acted in it, or a Turn that they started ended.
    pub(crate) updated_at: Option<Timestamp>,
}

impl Default for ThreadRecord {
    fn default() -> Self {
        Self {
            cwd: String::new(),
            title: None,
            profile: String::new(),
            harness: None,
            model: None,
            effort: None,
            model_options: BTreeMap::new(),
            offered_model_options: Vec::new(),
            access_level: AccessLevel::Supervised,
            plan_mode: false,
            state: Activity::default(),
            background_work: BackgroundWorkReport::default(),
            pending_profile_settings: false,
            pending_profile_switch: None,
            project_id: None,
            parent_id: None,
            pinned: false,
            archived: false,
            empty: false,
            draft: None,
            draft_attachments: Vec::new(),
            tags: Vec::new(),
            capabilities: Vec::new(),
            model_at_launch: false,
            effort_at_launch: false,
            commands: Vec::new(),
            suggested_reply: None,
            context_usage: None,
            resets_at: None,
            usage_limit_resume: None,
            run_id: None,
            step: None,
            updated_at: None,
        }
    }
}

impl ThreadRecord {
    /// The name its Harness has under `[harness]` in `config.toml`.
    pub(crate) fn harness(&self) -> &str {
        // A native Harness's default profile has its name.
        self.harness.as_deref().unwrap_or(&self.profile)
    }

    /// What it is called.
    pub(crate) fn name(&self) -> &str {
        match self.title.as_deref() {
            Some(title) if !title.trim().is_empty() => title,
            _ if self.empty => "New thread",
            _ => "Untitled thread",
        }
    }

    /// Whether the live capabilities name this one.
    pub(crate) fn lists_capability(&self, capability: &str) -> bool {
        self.capabilities.iter().any(|it| it == capability)
    }

    /// Whether it has unsent text or Attachments, or no message yet.
    pub(crate) fn is_draft(&self) -> bool {
        self.empty || self.has_unsent_text()
    }

    /// Whether there is nothing in it at all: no message, and no unsent text or Attachments.
    pub(crate) fn is_blank(&self) -> bool {
        self.empty && !self.has_unsent_text()
    }

    fn has_unsent_text(&self) -> bool {
        let text = self.draft.as_deref().unwrap_or_default();
        !text.trim().is_empty() || !self.draft_attachments.is_empty()
    }
}

/// What a Thread is doing, as its record says: the protocol's `ThreadState`, or `Unknown` for one
/// that this `stead` doesn't know.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Activity {
    #[default]
    Idle,
    Working,
    WaitingOnUser,
    WaitingForReset,
    SetupFailed,
    Interrupted,
    #[serde(other)]
    Unknown,
}

/// A `project` record, whose key is the Project's id.
#[derive(Clone, Debug, Default, PartialEq, Eq, Deserialize)]
#[serde(default)]
struct ProjectRecord {
    /// Its repository's directory.
    path: String,
    title: Option<String>,
    /// Whether the repository's directory is currently missing from disk.
    missing: bool,
}

/// A `needs_you` record.
#[derive(Clone, Debug, Default, PartialEq, Eq, Deserialize)]
#[serde(default)]
pub(crate) struct NeedsYouRecord {
    /// Such as `approval` or `question`.
    pub(crate) kind: String,
    pub(crate) title: String,
    pub(crate) summary: Option<String>,
    /// The Thread it belongs to, if it belongs to one.
    pub(crate) thread_id: Option<ThreadId>,
    /// The Run it belongs to, if it belongs to one.
    pub(crate) run_id: Option<RunId>,
    pub(crate) created_at: Option<Timestamp>,
    /// The file that a settings error is in, on the Environment.
    pub(crate) file: Option<String>,
    /// The line of the file that it is on, from 1, if it is on one.
    pub(crate) line: Option<u32>,
}

/// What the shell shows of a `git_status` record, whose key is a Thread's id or a Project's.
#[derive(Clone, Debug, Default, PartialEq, Eq, Deserialize)]
#[serde(default)]
pub(crate) struct GitStatusRecord {
    /// None while `HEAD` is detached.
    pub(crate) branch: Option<String>,
    pub(crate) dirty_count: u64,
    /// None without an upstream, as is `behind`.
    pub(crate) ahead: Option<u64>,
    pub(crate) behind: Option<u64>,
    pub(crate) pull_request: Option<PullRequest>,
}

/// What the shell shows of a `thread_links` record, whose key is the Thread's id.
#[derive(Clone, Debug, Default, PartialEq, Eq, Deserialize)]
#[serde(default)]
struct ThreadLinksRecord {
    pull_requests: Vec<PullRequestCard>,
}

/// A pull request that a Thread is linked to. What only the forge can say may be missing.
#[derive(Clone, Debug, Default, PartialEq, Eq, Deserialize)]
#[serde(default)]
pub(crate) struct PullRequestCard {
    pub(crate) url: String,
    /// As `owner/name`.
    pub(crate) repository: String,
    pub(crate) number: u64,
    /// Whether the Thread owns it. Any other is only context.
    pub(crate) owned: bool,
    pub(crate) title: Option<String>,
    pub(crate) state: Option<PullRequestState>,
    pub(crate) failing_checks: Vec<String>,
    /// The protocol's `ReviewDecision` by its name.
    pub(crate) review_decision: Option<String>,
    /// The protocol's `Mergeability` by its name.
    pub(crate) mergeability: Option<String>,
}

/// A Thread's pull request.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize)]
pub(crate) struct PullRequest {
    pub(crate) number: u64,
    #[serde(default)]
    pub(crate) state: PullRequestState,
}

/// Where a pull request has got to.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum PullRequestState {
    #[default]
    Open,
    Draft,
    Merged,
    Closed,
    #[serde(other)]
    Unknown,
}

/// What the shell shows of a `terminal` record, whose key is the Terminal's id.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
#[serde(default)]
pub(crate) struct TerminalRecord {
    /// The protocol's `TerminalKind` by its name, which may be one that this `stead` doesn't know.
    kind: String,
    pub(crate) state: TerminalState,
    /// The directory it is in now.
    pub(crate) cwd: String,
    pub(crate) foreground_program: Option<ForegroundProgram>,
    /// Whether Steady can speak to its holder.
    pub(crate) attachable: bool,
    pub(crate) bell_count: u64,
    pub(crate) output_count: u64,
}

impl Default for TerminalRecord {
    fn default() -> Self {
        Self {
            kind: "shell".to_owned(),
            state: TerminalState::default(),
            cwd: String::new(),
            foreground_program: None,
            attachable: true,
            bell_count: 0,
            output_count: 0,
        }
    }
}

impl TerminalRecord {
    /// Whether a program runs in it that isn't just its shell waiting for a command. Steady
    /// goes by the same, for the Terminals that a layout can have.
    pub(crate) fn is_running_program(&self) -> bool {
        if self.state != TerminalState::Running {
            return false;
        }
        // A command's own shell has no job control, so what it runs can pass for the shell itself.
        let has_shell = self.kind == "shell";
        let program = self.foreground_program.as_ref();
        !has_shell || program.is_some_and(|program| !program.is_shell)
    }
}

/// Whether a Terminal's program still runs.
#[derive(Clone, Debug, Default, PartialEq, Eq, Deserialize)]
#[serde(from = "Value")]
pub(crate) enum TerminalState {
    #[default]
    Running,
    /// It has ended, for this reason if this `stead` knows it.
    Ended(Option<TerminalEndReason>),
}

impl From<Value> for TerminalState {
    fn from(state: Value) -> Self {
        if state["type"] == "ended" {
            Self::Ended(read(&state["reason"]))
        } else {
            Self::Running
        }
    }
}

/// What the shell shows of an `open_items` record, whose key is a Project's id.
#[derive(Clone, Debug, Default, PartialEq, Deserialize)]
#[serde(default)]
struct OpenItemsRecord {
    /// By their Threads.
    #[serde(deserialize_with = "readable_layouts")]
    layouts: BTreeMap<ThreadId, ThreadLayout>,
}

/// The layouts that this `stead` can read. One that it can't doesn't keep it from the others.
fn readable_layouts<'de, D: Deserializer<'de>>(
    deserializer: D,
) -> Result<BTreeMap<ThreadId, ThreadLayout>, D::Error> {
    let layouts = BTreeMap::<ThreadId, Value>::deserialize(deserializer)?;
    let layouts = layouts.into_iter();
    Ok(layouts
        .filter_map(|(id, layout)| Some((id, layout.try_into().ok()?)))
        .collect())
}

/// The records of an Environment that the shell shows.
#[derive(Clone, Debug, Default)]
pub(crate) struct Index {
    threads: BTreeMap<ThreadId, ThreadRecord>,
    /// The messages that Steady holds for the Threads.
    queues: BTreeMap<ThreadId, ThreadQueue>,
    projects: BTreeMap<String, ProjectRecord>,
    needs_you: BTreeMap<String, NeedsYouRecord>,
    git_status: BTreeMap<String, GitStatusRecord>,
    thread_links: BTreeMap<String, ThreadLinksRecord>,
    terminals: BTreeMap<TerminalId, TerminalRecord>,
    /// By the ids of their Projects.
    open_items: BTreeMap<String, OpenItemsRecord>,
    /// Per-billing-account quota records keyed by billing account id.
    quotas: BTreeMap<String, QuotaRecord>,
    /// Whether the Environment index has said anything of Threads or Projects.
    is_live: bool,
}

impl Index {
    /// Takes a whole snapshot. When it says nothing of Threads or Projects, the Threads there are
    /// stay, until [`list`](Self::list) replaces them.
    pub(crate) fn replace(&mut self, records: &IndexRecords) {
        fn all<K: Ord, T: DeserializeOwned>(
            records: &IndexRecords,
            kind: &str,
            key: impl Fn(&str) -> K,
        ) -> BTreeMap<K, T> {
            let records = records.of_kind(kind);
            records
                .filter_map(|(id, value)| Some((key(id), read(value)?)))
                .collect()
        }
        let threads = all(records, "thread", |id| ThreadId::new(id));
        self.queues = all(records, THREAD_QUEUE_RECORD_KIND, |id| ThreadId::new(id));
        self.projects = all(records, "project", str::to_owned);
        self.needs_you = all(records, "needs_you", str::to_owned);
        self.git_status = all(records, "git_status", str::to_owned);
        self.thread_links = all(records, THREAD_LINKS_RECORD_KIND, str::to_owned);
        self.terminals = all(records, TERMINAL_RECORD_KIND, |id| TerminalId::new(id));
        self.open_items = all(records, OPEN_ITEMS_RECORD_KIND, str::to_owned);
        self.quotas = all(records, QUOTA_RECORD_KIND, str::to_owned);
        self.is_live = !threads.is_empty() || !self.projects.is_empty();
        if self.is_live {
            self.threads = threads;
        }
    }

    /// Whether the index has said anything of Threads or Projects. If not, the Threads have to
    /// come from a `thread_list`.
    pub(crate) fn is_live(&self) -> bool {
        self.is_live
    }

    /// Takes one change. A record that can't be read changes nothing.
    pub(crate) fn apply(&mut self, change: &IndexChange) {
        fn set<K: Ord, T: DeserializeOwned>(
            records: &mut BTreeMap<K, T>,
            key: K,
            value: Option<&Value>,
        ) {
            match value {
                Some(value) => {
                    if let Some(record) = read(value) {
                        records.insert(key, record);
                    }
                }
                None => {
                    records.remove(&key);
                }
            }
        }
        let (kind, key, value) = match change {
            IndexChange::Upsert { record } => (&record.kind, &record.key, Some(&record.value)),
            IndexChange::Delete { kind, key } => (kind, key, None),
        };
        self.is_live |= matches!(kind.as_str(), "thread" | "project");
        match kind.as_str() {
            "thread" => set(&mut self.threads, ThreadId::new(key), value),
            THREAD_QUEUE_RECORD_KIND => set(&mut self.queues, ThreadId::new(key), value),
            "project" => set(&mut self.projects, key.clone(), value),
            "needs_you" => set(&mut self.needs_you, key.clone(), value),
            "git_status" => set(&mut self.git_status, key.clone(), value),
            THREAD_LINKS_RECORD_KIND => set(&mut self.thread_links, key.clone(), value),
            TERMINAL_RECORD_KIND => set(&mut self.terminals, TerminalId::new(key), value),
            OPEN_ITEMS_RECORD_KIND => set(&mut self.open_items, key.clone(), value),
            QUOTA_RECORD_KIND => set(&mut self.quotas, key.clone(), value),
            _ => {}
        }
    }

    /// Takes the answer to a `thread_list`, in place of the Threads there are. It does nothing
    /// once the index has records of its own, which say more.
    pub(crate) fn list(&mut self, threads: Vec<Thread>) {
        if self.is_live {
            return;
        }
        let old = std::mem::take(&mut self.threads);
        for thread in threads {
            // The answer doesn't say whether a Thread has a message yet.
            let empty = old.get(&thread.id).is_some_and(|old| old.empty);
            self.add(thread, None, empty);
        }
    }

    /// Inserts or updates a Project returned by `project_add` or `project_clone` so it is known
    /// before the matching Environment index change arrives.
    pub(crate) fn upsert_project(&mut self, project: &Project) {
        self.is_live = true;
        self.projects.insert(
            project.id.as_str().to_owned(),
            ProjectRecord {
                path: project.path.clone(),
                title: project.title.clone(),
                missing: project.missing,
            },
        );
    }

    /// Adds a Thread that Steady has just created, unless its record is here already.
    pub(crate) fn created(&mut self, thread: Thread, project: Option<&ProjectKey>) {
        if !self.threads.contains_key(&thread.id) {
            let project_id = match project {
                Some(ProjectKey::One { project_id, .. }) => Some(project_id.clone()),
                _ => None,
            };
            self.add(thread, project_id, true);
        }
    }

    fn add(&mut self, thread: Thread, project_id: Option<String>, empty: bool) {
        // Steady knows better than the paths do, which don't show whose a git worktree is.
        let project_id = thread
            .project_id
            .map(|project_id| project_id.as_str().to_owned())
            .or(project_id);
        let record = ThreadRecord {
            cwd: thread.cwd,
            title: thread.title,
            profile: thread.profile,
            model: thread.model,
            effort: thread.effort,
            model_options: thread.model_options,
            access_level: thread.access_level,
            plan_mode: thread.plan_mode,
            state: match thread.state {
                ThreadState::Idle => Activity::Idle,
                ThreadState::Working => Activity::Working,
                ThreadState::WaitingOnUser => Activity::WaitingOnUser,
                ThreadState::WaitingForReset => Activity::WaitingForReset,
                ThreadState::SetupFailed => Activity::SetupFailed,
                ThreadState::Interrupted => Activity::Interrupted,
                _ => Activity::Unknown,
            },
            project_id,
            empty,
            updated_at: created_at(thread.id.as_str()),
            ..ThreadRecord::default()
        };
        self.threads.insert(thread.id, record);
    }

    /// Records that a message was sent in this Thread, which Steady's record says a little later.
    pub(crate) fn sent(&mut self, id: &ThreadId) {
        if let Some(thread) = self.threads.get_mut(id) {
            thread.empty = false;
        }
    }

    /// Records that a Thread was archived, before its updated index record arrives.
    pub(crate) fn mark_archived(&mut self, id: &ThreadId) {
        if let Some(thread) = self.threads.get_mut(id) {
            thread.archived = true;
            thread.pinned = false;
        }
    }

    /// Applies updated profile, model, effort, model options, access level, and plan mode from
    /// a `ThreadOptionsSet` response.
    pub(crate) fn apply_options(&mut self, thread: &Thread) {
        if let Some(record) = self.threads.get_mut(&thread.id) {
            record.profile.clone_from(&thread.profile);
            record.model.clone_from(&thread.model);
            record.effort.clone_from(&thread.effort);
            record.model_options.clone_from(&thread.model_options);
            record.access_level = thread.access_level;
            record.plan_mode = thread.plan_mode;
        }
    }

    /// The quota record for a specific billing account id, if published.
    pub(crate) fn quota_for_account(&self, account: &str) -> Option<&QuotaRecord> {
        self.quotas.get(account)
    }

    /// The quota record whose enabled `profiles` list includes `profile`, if published.
    pub(crate) fn quota_for_profile(&self, profile: &str) -> Option<&QuotaRecord> {
        self.quotas
            .values()
            .find(|quota| quota.profiles.iter().any(|slug| slug == profile))
    }

    /// Every billing account's quota record, in the accounts' own order.
    pub(crate) fn quotas(&self) -> impl Iterator<Item = &QuotaRecord> {
        self.quotas.values()
    }

    /// Whether `project_id` still has any non-archived, non-hidden Thread.
    pub(crate) fn has_active_threads(&self, project_id: &str, settings: &config::Sidebar) -> bool {
        self.threads.values().any(|thread| {
            self.project_id(thread) == Some(project_id)
                && !thread.archived
                && !is_hidden(thread, settings)
        })
    }

    /// Known Worktree directories used by Threads in `project_id` (excluding the Project's own
    /// checkout and subdirectories inside it), sorted and deduplicated.
    pub(crate) fn project_worktrees(&self, project_id: &str) -> Vec<String> {
        let Some(project_path) = self.project_path(project_id) else {
            return Vec::new();
        };
        if trim_trailing_slash(&project_path).is_empty() {
            return Vec::new();
        }
        let mut worktrees: Vec<String> = self
            .threads
            .values()
            .filter(|thread| self.project_id(thread) == Some(project_id))
            .map(|thread| trim_trailing_slash(&thread.cwd))
            .filter(|cwd| !cwd.is_empty() && !is_same_or_descendant(cwd, &project_path))
            .map(str::to_owned)
            .collect();
        worktrees.sort();
        worktrees.dedup();
        worktrees
    }

    /// Returns the Thread's Worktree directory when it lies outside its Project's checkout and no
    /// other Thread (active or archived) shares that directory or a subdirectory/parent of it.
    pub(crate) fn unshared_worktree(&self, id: &ThreadId) -> Option<&str> {
        let thread = self.threads.get(id)?;
        let cwd = trim_trailing_slash(&thread.cwd);
        if cwd.is_empty() {
            return None;
        }
        let project_id = self.project_id(thread)?;
        let project_path = self.project_path(project_id)?;
        if trim_trailing_slash(&project_path).is_empty()
            || is_same_or_descendant(cwd, &project_path)
        {
            return None;
        }
        let shared = self
            .threads
            .iter()
            .any(|(other_id, other)| other_id != id && paths_overlap(&other.cwd, cwd));
        (!shared).then_some(thread.cwd.as_str())
    }

    /// Counts Terminals in `id`'s persisted layout that are running a foreground program.
    pub(crate) fn running_terminals_of(&self, id: &ThreadId) -> usize {
        let Some((_, layout)) = self.layout(id) else {
            return 0;
        };
        layout
            .terminals()
            .into_iter()
            .filter(|tid| {
                self.terminal(tid)
                    .is_some_and(TerminalRecord::is_running_program)
            })
            .count()
    }

    /// The unsent text that Steady has of this Thread, if there is such a Thread.
    pub(crate) fn draft(&self, id: &ThreadId) -> Option<&str> {
        let thread = self.threads.get(id)?;
        Some(thread.draft.as_deref().unwrap_or_default())
    }

    /// The files that Steady has of this Thread's Draft.
    pub(crate) fn draft_attachments(&self, id: &ThreadId) -> &[StoredAttachment] {
        let thread = self.threads.get(id);
        thread.map_or(&[], |thread| &thread.draft_attachments)
    }

    /// The messages that Steady holds for this Thread, if there are any.
    pub(crate) fn queue(&self, id: &ThreadId) -> Option<&ThreadQueue> {
        self.queues.get(id)
    }

    /// The same, to make a change that Steady has made before its record comes.
    pub(crate) fn queue_mut(&mut self, id: &ThreadId) -> Option<&mut ThreadQueue> {
        self.queues.get_mut(id)
    }

    /// The `needs_you` record with this key.
    pub(crate) fn needs_you_record(&self, id: &str) -> Option<&NeedsYouRecord> {
        self.needs_you.get(id)
    }

    pub(crate) fn thread(&self, id: &ThreadId) -> Option<&ThreadRecord> {
        self.threads.get(id)
    }

    pub(crate) fn terminal(&self, id: &TerminalId) -> Option<&TerminalRecord> {
        self.terminals.get(id)
    }

    /// Every Terminal, with its id.
    pub(crate) fn terminals(&self) -> impl Iterator<Item = (&TerminalId, &TerminalRecord)> {
        self.terminals.iter()
    }

    /// How a Thread arranges its Terminals, if it is open in a Project, with the Project's id.
    pub(crate) fn layout(&self, id: &ThreadId) -> Option<(&str, &ThreadLayout)> {
        let mut projects = self.open_items.iter();
        projects
            .find_map(|(project_id, project)| Some((project_id.as_str(), project.layouts.get(id)?)))
    }

    /// The times whose age shows somewhere.
    pub(crate) fn times(&self) -> impl Iterator<Item = Timestamp> {
        let threads = self.threads.values().filter_map(|it| it.updated_at);
        let needs_you = self.needs_you.values().filter_map(|it| it.created_at);
        threads.chain(needs_you)
    }

    /// The id of every Thread, in the ids' own order.
    pub(crate) fn thread_ids(&self) -> impl Iterator<Item = &ThreadId> {
        self.threads.keys()
    }

    /// The Threads of `project`, with the one that something happened in last first.
    pub(crate) fn threads_of(&self, project: &ProjectKey) -> Vec<(&ThreadId, &ThreadRecord)> {
        let mut threads: Vec<_> = self
            .threads
            .iter()
            .filter(|(_, thread)| match project {
                ProjectKey::All => true,
                ProjectKey::One { project_id, .. } => {
                    self.project_id(thread) == Some(project_id.as_str())
                }
            })
            .collect();
        threads.sort_by_key(|(id, thread)| Reverse((thread.updated_at, *id)));
        threads
    }

    /// The ids of the Projects, in the alphabet of their names, whatever the case.
    pub(crate) fn projects(&self) -> Vec<String> {
        let mut projects: Vec<String> = if self.is_by_directory() {
            let threads = self.threads.values();
            let directories = threads.map(|thread| thread.cwd.clone());
            directories.filter(|cwd| !cwd.is_empty()).collect()
        } else {
            self.projects.keys().cloned().collect()
        };
        projects.sort_by_cached_key(|id| (self.project_name(id).to_lowercase(), id.clone()));
        projects.dedup();
        projects
    }

    /// The id of the Project a Thread is in.
    pub(crate) fn project_id<'a>(&self, thread: &'a ThreadRecord) -> Option<&'a str> {
        if self.is_by_directory() {
            Some(&thread.cwd)
        } else {
            thread.project_id.as_deref()
        }
    }

    /// Whether directories stand in for Projects.
    pub(crate) fn is_by_directory(&self) -> bool {
        self.projects.is_empty()
    }

    /// Whether there is a Project with this id.
    pub(crate) fn has_project(&self, project_id: &str) -> bool {
        self.is_by_directory() || self.projects.contains_key(project_id)
    }

    /// What the Project with this id is called.
    pub(crate) fn project_name(&self, project_id: &str) -> String {
        let project = self.projects.get(project_id);
        let title = project.and_then(|project| project.title.as_deref());
        if let Some(title) = title.filter(|title| !title.trim().is_empty()) {
            return title.to_owned();
        }
        let path = project.map_or(project_id, |project| &project.path);
        let name = Path::new(path).file_name();
        name.map_or_else(|| path.to_owned(), |name| name.to_string_lossy().into())
    }

    /// The directory of the Project with this id.
    pub(crate) fn project_path(&self, project_id: &str) -> Option<String> {
        match self.projects.get(project_id) {
            Some(project) => Some(project.path.clone()),
            None => self.is_by_directory().then(|| project_id.to_owned()),
        }
    }

    /// Whether the Project with this id is missing from disk.
    pub(crate) fn is_project_missing(&self, project_id: &str) -> bool {
        self.projects
            .get(project_id)
            .is_some_and(|project| project.missing)
    }

    /// The Projects as inputs to [`pages::projects`](super::pages::projects).
    pub(crate) fn project_entries(&self, settings: &config::Sidebar) -> Vec<ProjectEntry> {
        self.projects()
            .into_iter()
            .map(|id| {
                let name = self.project_name(&id);
                let active = self.has_active_threads(&id, settings);
                let missing = self.is_project_missing(&id);
                ProjectEntry {
                    id,
                    name,
                    active,
                    missing,
                }
            })
            .collect()
    }

    /// The id of the Project that `directory` is in, and where its Threads run there: in the
    /// Project's own directory, or in a Worktree that one of its Threads has.
    pub(crate) fn project_at(&self, directory: &str) -> Option<(String, String)> {
        if self.is_by_directory() {
            return Some((directory.to_owned(), directory.to_owned()));
        }
        let projects = self.projects.iter();
        let projects = projects.map(|(id, project)| (id.as_str(), project.path.as_str()));
        let threads = self.threads.values().filter_map(|thread| {
            let project_id = thread.project_id.as_deref()?;
            self.projects
                .contains_key(project_id)
                .then_some((project_id, thread.cwd.as_str()))
        });
        projects
            .chain(threads)
            .filter(|(_, path)| !path.is_empty() && Path::new(directory).starts_with(path))
            .max_by_key(|(_, path)| PathBuf::from(path).components().count())
            .map(|(id, path)| (id.to_owned(), path.to_owned()))
    }

    /// Everything that needs the user, with the key of its record, oldest first.
    pub(crate) fn needs_you(&self) -> Vec<(&str, &NeedsYouRecord)> {
        let records = self.needs_you.iter();
        let mut records: Vec<_> = records.map(|(id, it)| (id.as_str(), it)).collect();
        records.sort_by_key(|(_, record)| record.created_at);
        records
    }

    /// How many things need the user in this Thread.
    pub(crate) fn needs_you_in(&self, id: &ThreadId) -> usize {
        let in_thread = |record: &&NeedsYouRecord| record.thread_id.as_ref() == Some(id);
        self.needs_you.values().filter(in_thread).count()
    }

    /// The pull request of this Thread, if it has one.
    pub(crate) fn pull_request(&self, id: &ThreadId) -> Option<PullRequest> {
        self.git_status.get(id.as_str())?.pull_request
    }

    /// The git status of this Thread's directory, if Steady has told it.
    pub(crate) fn git_status(&self, id: &ThreadId) -> Option<&GitStatusRecord> {
        self.git_status.get(id.as_str())
    }

    /// The card of the pull request that the Thread's badge names. The badge has only a number,
    /// which one that is only context may have in another repository.
    pub(crate) fn badge_card(&self, id: &ThreadId) -> Option<&PullRequestCard> {
        let number = self.pull_request(id)?.number;
        let cards = self.pull_requests(id).iter().rev();
        let named = cards.filter(|card| card.number == number);
        named.max_by_key(|card| card.owned)
    }

    /// The pull requests that this Thread is linked to.
    pub(crate) fn pull_requests(&self, id: &ThreadId) -> &[PullRequestCard] {
        let links = self.thread_links.get(id.as_str());
        links.map_or(&[], |links| &links.pull_requests)
    }
}

pub(crate) fn trim_trailing_slash(path: &str) -> &str {
    let trimmed = path.trim_end_matches('/');
    if trimmed.is_empty() && !path.is_empty() {
        "/"
    } else {
        trimmed
    }
}

/// Whether `path` equals `root` or lies inside it (component-wise).
pub(crate) fn is_same_or_descendant(path: &str, root: &str) -> bool {
    let path = trim_trailing_slash(path);
    let root = trim_trailing_slash(root);
    !path.is_empty() && !root.is_empty() && Path::new(path).starts_with(Path::new(root))
}

/// Whether two directories are equal or one lies inside the other (component-wise).
pub(crate) fn paths_overlap(a: &str, b: &str) -> bool {
    is_same_or_descendant(a, b) || is_same_or_descendant(b, a)
}

fn read<T: DeserializeOwned>(value: &Value) -> Option<T> {
    T::deserialize(value).ok()
}
