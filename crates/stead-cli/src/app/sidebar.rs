//! What the sidebar lists, from the [`Index`], `[sidebar]` in `config.toml` and the folds.

use stead_protocol::thread_log::ThreadId;

use super::index::{Index, ThreadRecord};
use crate::config::{self, ProjectKey, SidebarGroup, View};

/// The Archived group's name among the folds in the client state.
pub(super) const ARCHIVED: &str = "sidebar.archived";

/// The pages that the sidebar ends with.
pub(crate) const PAGES: [View; 5] = [
    View::Workflows,
    View::PullRequests,
    View::Issues,
    View::Usage,
    View::Settings,
];

/// Something in the sidebar that can be selected.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Entry {
    /// The Command Palette.
    Palette,
    /// New thread.
    NewThread,
    /// A Thread, Needs you or a page.
    View(View),
    /// The Archived group's own row.
    Archived,
}

/// A row of the list of Threads.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Row {
    /// A Thread on two lines.
    Card(ThreadId),
    /// The Archived group's own row, with how many Threads it has.
    Archived { count: usize, folded: bool },
    /// An archived Thread, on one line.
    ArchivedThread(ThreadId),
}

impl Row {
    /// The Thread it shows, if it shows one.
    pub(crate) fn thread(&self) -> Option<&ThreadId> {
        match self {
            Self::Card(id) | Self::ArchivedThread(id) => Some(id),
            Self::Archived { .. } => None,
        }
    }

    /// Whether it is in the Archived group.
    pub(crate) fn is_archived(&self) -> bool {
        !matches!(self, Self::Card(_))
    }

    /// What selecting it selects. `view_of` gives the View of a Thread.
    pub(crate) fn entry(&self, view_of: impl Fn(&ThreadId) -> View) -> Entry {
        self.thread()
            .map_or(Entry::Archived, |id| Entry::View(view_of(id)))
    }
}

/// Everything in the sidebar, from the top.
#[derive(Clone, Debug)]
pub(crate) struct Sidebar {
    /// The entries over the list.
    pub(crate) top: Vec<Entry>,
    /// The Threads.
    pub(crate) rows: Vec<Row>,
}

impl Sidebar {
    /// The sidebar for `project`, or without Threads if none is open yet. `is_draft` says whether
    /// a Thread shows as a Draft.
    pub(super) fn new(
        index: &Index,
        project: Option<&ProjectKey>,
        settings: &config::Sidebar,
        archived_folded: bool,
        is_draft: impl Fn(&ThreadId, &ThreadRecord) -> bool,
    ) -> Self {
        let mut top = Vec::new();
        if settings.show_palette {
            top.push(Entry::Palette);
        }
        if settings.show_new_thread {
            top.push(Entry::NewThread);
        }
        top.push(Entry::View(View::NeedsYou));

        let mut threads = project.map_or_else(Vec::new, |it| index.threads_of(it));
        threads.retain(|(_, thread)| !is_hidden(thread, settings));
        let mut rows = Vec::new();
        for group in &settings.groups {
            let of_group = threads.iter().filter(|(_, it)| group_of(it) == *group);
            match group {
                SidebarGroup::Drafts => rows.extend(of_group.map(|(id, _)| card(id))),
                SidebarGroup::Active => {
                    let (pinned, others): (Vec<_>, Vec<_>) =
                        of_group.partition(|(_, thread)| thread.pinned);
                    rows.extend(pinned.into_iter().chain(others).map(|(id, _)| card(id)));
                }
                SidebarGroup::Archived => {
                    let archived: Vec<_> = of_group.collect();
                    if archived.is_empty() {
                        continue;
                    }
                    rows.push(Row::Archived {
                        count: archived.len(),
                        folded: archived_folded,
                    });
                    rows.extend(
                        archived
                            .into_iter()
                            .filter(|(id, thread)| !archived_folded || is_draft(id, thread))
                            .map(|(id, _)| Row::ArchivedThread((*id).clone())),
                    );
                }
            }
        }
        Self { top, rows }
    }

    /// Everything that can be selected, from the top. `view_of` gives the View of a Thread.
    pub(crate) fn entries(&self, view_of: impl Fn(&ThreadId) -> View) -> Vec<Entry> {
        let rows = self.rows.iter().map(|row| row.entry(&view_of));
        let pages = PAGES.into_iter().map(Entry::View);
        self.top.iter().cloned().chain(rows).chain(pages).collect()
    }

    /// The place of a Thread among the ones that aren't archived, from 1, and how many there are.
    pub(crate) fn position(&self, id: &ThreadId) -> Option<(usize, usize)> {
        let cards = || self.rows.iter().filter(|row| !row.is_archived());
        let at = cards().position(|row| row.thread() == Some(id))?;
        Some((at + 1, cards().count()))
    }
}

/// Whether `sidebar.hide_tagged` hides a Thread.
pub(super) fn is_hidden(thread: &ThreadRecord, settings: &config::Sidebar) -> bool {
    let is_tagged = |tag| thread.tags.contains(tag);
    settings.hide_tagged.iter().any(is_tagged)
}

fn group_of(thread: &ThreadRecord) -> SidebarGroup {
    if thread.archived {
        SidebarGroup::Archived
    } else if thread.empty {
        SidebarGroup::Drafts
    } else {
        SidebarGroup::Active
    }
}

fn card(id: &ThreadId) -> Row {
    Row::Card(id.clone())
}
