//! `client-state.json`: what `stead` remembers on this Device between runs. It is never synced.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::io::{self, ErrorKind};
use std::path::{Path, PathBuf};
use std::str::FromStr;

use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use stead_protocol::layout::{SplitDirection, TabId};
use stead_protocol::request::Page;
use stead_protocol::thread_log::ThreadId;
use stead_protocol::{Timestamp, Ulid};

use super::files::{self, Exclusive};
use crate::geometry::Pane;

/// What `stead` remembers on this Device.
// Reading it is `parse`'s job, since a part that can't be read must not take the rest along.
#[derive(Clone, Debug, Default, PartialEq, Serialize)]
pub struct ClientState {
    /// Whether each group of rows is folded, by a name that the View with the group gives it. A
    /// group that isn't here is as it comes.
    pub folds: BTreeMap<String, bool>,
    /// The tab that was open last on each page, both by their names.
    pub page_tabs: BTreeMap<String, String>,
    /// What each page's tab is filtered by, by the tab's name. A tab that isn't here isn't
    /// filtered.
    pub page_filters: BTreeMap<String, Filters>,
    /// The Project that was open last.
    pub last_project: Option<ProjectKey>,
    /// The View that was open last in each Project.
    pub last_views: BTreeMap<ProjectKey, View>,
    /// Whether the sidebar is hidden.
    pub sidebar_hidden: bool,
    /// How each Thread's Tabs and Panes were left. A Thread that isn't here is as it comes.
    pub thread_panes: BTreeMap<ThreadId, ThreadPanes>,
    /// The Suggested reply text that the user dismissed in each Thread on this Device.
    pub dismissed_suggestions: BTreeMap<ThreadId, String>,
    /// The one-time hints that were shown, by name.
    pub hints_shown: BTreeSet<String>,
    /// Whether the welcome wizard was finished or skipped.
    pub welcome_done: bool,
    /// Whether a terminal ever reported that it gained or lost the focus, for `stead doctor`.
    pub focus_reports_seen: bool,
    /// Whether an Alt chord ever arrived as one, for `stead doctor`.
    pub alt_chords_seen: bool,
    /// A click on a notification whose View is still to be opened.
    pub pending_click: Option<PendingClick>,
    /// The fields that only another version of `stead` knows, kept as they are. A field that this
    /// one knows but can't read isn't among them.
    #[serde(flatten)]
    pub other: BTreeMap<String, Value>,
}

/// What this Device keeps for itself of a Thread's Tabs and Panes. How they are arranged is in the
/// Project's Open items, which every Device shares. So any Tab or Pane here may be gone by now.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct ThreadPanes {
    /// The Tab that is open. Without one, it is the conversation.
    pub active_tab: Option<TabId>,
    /// The Panes that had the focus in the conversation Tab.
    pub conversation: FocusedPanes,
    /// The same for the other Tabs.
    pub tabs: BTreeMap<TabId, FocusedPanes>,
    /// The Pane that covers its Tab.
    pub zoomed: Option<Pane>,
    /// Where the conversation's terminal Pane goes from the conversation, if the user has chosen.
    /// It then goes before `terminal.panel`.
    pub conversation_side: Option<SplitDirection>,
}

/// Which Panes of a Tab had the focus.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct FocusedPanes {
    /// The Pane that has it. Without one, it is the Tab's first.
    pub focused: Option<Pane>,
    /// The one that had it before.
    pub last: Option<Pane>,
}

impl ThreadPanes {
    /// Whether this Tab is open, and this Pane has the focus there.
    pub(crate) fn is_on(&self, tab: Option<&TabId>, pane: &Pane) -> bool {
        let focused = match tab {
            None => self
                .conversation
                .focused
                .as_ref()
                .or(Some(&Pane::Conversation)),
            Some(id) => self.tabs.get(id).and_then(|panes| panes.focused.as_ref()),
        };
        self.active_tab.as_ref() == tab && focused == Some(pane)
    }

    /// Focuses a Pane, and opens its Tab, which without an id is the conversation. The zoom
    /// follows the focus.
    pub fn focus(&mut self, tab: Option<TabId>, pane: Pane) {
        let (panes, first) = match &tab {
            None => (&mut self.conversation, Some(Pane::Conversation)),
            Some(id) => (self.tabs.entry(id.clone()).or_default(), None),
        };
        let before = panes.focused.clone().or(first);
        if before.as_ref() != Some(&pane) {
            if self.zoomed.is_some() && self.zoomed == before {
                self.zoomed = Some(pane.clone());
            }
            panes.last = before;
            panes.focused = Some(pane);
        }
        self.active_tab = tab;
    }
}

/// What a list is filtered by.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Filters {
    /// The text that is searched for.
    pub text: String,
    /// The options that are chosen of each filter, both by their names. A filter without any
    /// isn't here.
    pub chosen: BTreeMap<String, BTreeSet<String>>,
}

impl Filters {
    /// Whether nothing is filtered.
    pub fn is_empty(&self) -> bool {
        self.text.is_empty() && self.chosen.is_empty()
    }
}

/// A Project on one Environment, or all of them. In the file it is `all` or
/// `<Environment id>/<Project id>`.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(into = "String", try_from = "String")]
pub enum ProjectKey {
    /// All Projects.
    All,
    /// One Project.
    One {
        /// The Environment it is on.
        environment_id: Ulid,
        /// Its id there.
        project_id: String,
    },
}

impl fmt::Display for ProjectKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::All => f.write_str("all"),
            Self::One {
                environment_id,
                project_id,
            } => write!(f, "{environment_id}/{project_id}"),
        }
    }
}

impl From<ProjectKey> for String {
    fn from(key: ProjectKey) -> Self {
        key.to_string()
    }
}

impl FromStr for ProjectKey {
    /// What is wrong with it.
    type Err = String;

    fn from_str(text: &str) -> Result<Self, String> {
        if text == "all" {
            return Ok(Self::All);
        }
        let (environment_id, project_id) = text
            .split_once('/')
            .ok_or_else(|| format!("`{text}` names no Project"))?;
        Ok(Self::One {
            environment_id: environment_id
                .parse()
                .map_err(|error| format!("`{environment_id}` is no Environment id: {error}"))?,
            project_id: project_id.to_owned(),
        })
    }
}

impl TryFrom<String> for ProjectKey {
    type Error = String;

    fn try_from(text: String) -> Result<Self, String> {
        text.parse()
    }
}

/// A View that `stead` can come back to.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum View {
    /// A Thread's conversation.
    Thread {
        /// The Environment it is on. In All Projects, it can be any.
        environment_id: Ulid,
        /// The Thread.
        thread_id: ThreadId,
    },
    /// Needs you.
    NeedsYou,
    /// The Workflows page.
    Workflows,
    /// The Pull requests page.
    PullRequests,
    /// The Issues page.
    Issues,
    /// The Usage page.
    Usage,
    /// The Settings View.
    Settings,
}

impl View {
    /// The View of `page`.
    pub fn of_page(page: Page) -> Self {
        match page {
            Page::Workflows => Self::Workflows,
            Page::PullRequests => Self::PullRequests,
            Page::Issues => Self::Issues,
            Page::Usage => Self::Usage,
        }
    }

    /// The page it shows, if it is one that a page route leads to.
    pub fn page(&self) -> Option<Page> {
        match self {
            Self::Workflows => Some(Page::Workflows),
            Self::PullRequests => Some(Page::PullRequests),
            Self::Issues => Some(Page::Issues),
            Self::Usage => Some(Page::Usage),
            Self::Thread { .. } | Self::NeedsYou | Self::Settings => None,
        }
    }

    /// What a View of its kind is called.
    pub(crate) fn title(&self) -> &'static str {
        match self {
            Self::Thread { .. } => "Thread",
            Self::NeedsYou => "Needs you",
            Self::Workflows => "Workflows",
            Self::PullRequests => "Pull requests",
            Self::Issues => "Issues",
            Self::Usage => "Usage",
            Self::Settings => "Settings",
        }
    }
}

/// A click on a notification.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PendingClick {
    /// The View it asks for.
    pub view: View,
    /// When it was clicked.
    pub clicked_at: Timestamp,
}

/// The `client-state.json` on disk, which every `stead` on this Device shares.
#[derive(Clone, Debug)]
pub struct ClientStateFile {
    path: PathBuf,
}

impl ClientStateFile {
    /// The file at `path`, which may be missing.
    pub fn new(path: impl Into<PathBuf>) -> Self {
        Self { path: path.into() }
    }

    /// Where it is.
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// What it says. A missing or damaged file says nothing, and a part that this `stead` can't
    /// read is left out: a lost fold is no reason to keep the user out.
    pub fn load(&self) -> io::Result<ClientState> {
        parse(files::read(&self.path))
    }

    /// Changes what the file says now, which another `stead` may have written, and returns the
    /// result. It writes only if `change` changed something. What [`load`](Self::load) leaves out
    /// is then gone from the file too.
    pub fn update(&self, change: impl FnOnce(&mut ClientState)) -> io::Result<ClientState> {
        let file = Exclusive::open(&self.path)?;
        let old = parse(file.read())?;
        let mut new = old.clone();
        change(&mut new);
        if new != old {
            let mut text = serde_json::to_string_pretty(&new)?;
            text.push('\n');
            file.write(&text)?;
        }
        Ok(new)
    }
}

fn parse(read: io::Result<Option<String>>) -> io::Result<ClientState> {
    let text = match read {
        Ok(text) => text.unwrap_or_default(),
        // It isn't even text.
        Err(error) if error.kind() == ErrorKind::InvalidData => String::new(),
        Err(error) => return Err(error),
    };
    let mut fields: BTreeMap<String, Value> = serde_json::from_str(&text).unwrap_or_default();
    let views: BTreeMap<String, Value> = take(&mut fields, "last_views");
    let panes: BTreeMap<ThreadId, Value> = take(&mut fields, "thread_panes");
    Ok(ClientState {
        folds: take(&mut fields, "folds"),
        page_tabs: take(&mut fields, "page_tabs"),
        page_filters: take(&mut fields, "page_filters"),
        last_project: take(&mut fields, "last_project"),
        // Another version of `stead` may have Views that this one doesn't.
        last_views: views
            .into_iter()
            .filter_map(|(project, view)| {
                Some((project.parse().ok()?, serde_json::from_value(view).ok()?))
            })
            .collect(),
        sidebar_hidden: take(&mut fields, "sidebar_hidden"),
        thread_panes: panes
            .into_iter()
            .filter_map(|(id, panes)| Some((id, serde_json::from_value(panes).ok()?)))
            .collect(),
        dismissed_suggestions: take(&mut fields, "dismissed_suggestions"),
        hints_shown: take(&mut fields, "hints_shown"),
        welcome_done: take(&mut fields, "welcome_done"),
        focus_reports_seen: take(&mut fields, "focus_reports_seen"),
        alt_chords_seen: take(&mut fields, "alt_chords_seen"),
        pending_click: take(&mut fields, "pending_click"),
        other: fields,
    })
}

fn take<T: DeserializeOwned + Default>(fields: &mut BTreeMap<String, Value>, name: &str) -> T {
    let value = fields.remove(name);
    let value = value.and_then(|value| serde_json::from_value(value).ok());
    value.unwrap_or_default()
}
