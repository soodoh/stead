//! Where `stead` opens (#52): in the current directory's Project, or else in the last one, and
//! never on a blank page.

use stead_protocol::Ulid;
use stead_protocol::thread_log::ThreadId;

use super::index::{Index, ThreadRecord};
use super::sidebar::is_hidden;
use crate::config::{self, ClientState, ProjectKey, View};

/// The Project to open, and what to open in it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Start {
    pub(super) project: ProjectKey,
    pub(super) open: Open,
    /// Which Project it is and why, for the bottom bar.
    pub(super) announcement: String,
}

/// What to open in a Project.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum Open {
    View(View),
    /// A new Draft in this directory.
    NewDraft(String),
}

/// Chooses where to open, for a `stead` started in `cwd`.
pub(super) fn choose(
    index: &Index,
    environment_id: Ulid,
    cwd: &str,
    state: &ClientState,
    settings: &config::Sidebar,
) -> Start {
    if let Some((project_id, directory)) = index.project_at(cwd) {
        let name = index.project_name(&project_id);
        let project = ProjectKey::One {
            environment_id,
            project_id,
        };
        let threads = active(index, &project, settings);
        // A blank Draft is as good as a new one, and taking it keeps every start from leaving
        // another one behind.
        let thread = newest(&threads).or(threads.first().copied());
        return Start {
            open: thread.map_or(Open::NewDraft(directory), |it| {
                Open::View(view_of(environment_id, it))
            }),
            project,
            announcement: format!("Opened {name}, the Project of this directory"),
        };
    }

    let last = state.last_project.as_ref().and_then(|last| match last {
        ProjectKey::One {
            environment_id: on,
            project_id,
        } if *on == environment_id && index.has_project(project_id) => {
            let name = index.project_name(project_id);
            Some((last.clone(), format!("Opened {name}, the last Project")))
        }
        _ => None,
    });
    let (project, announcement) =
        last.unwrap_or_else(|| (ProjectKey::All, "Opened All Projects".to_owned()));
    let view = landing(index, environment_id, &project, state, settings);
    Start {
        project,
        open: Open::View(view),
        announcement,
    }
}

/// The View that a Project which isn't the current directory's opens on: the one last used in it,
/// or else its newest active Thread, or else Needs you.
pub(super) fn landing(
    index: &Index,
    environment_id: Ulid,
    project: &ProjectKey,
    state: &ClientState,
    settings: &config::Sidebar,
) -> View {
    let last_view = state.last_views.get(project).filter(|view| match view {
        View::Thread {
            environment_id: on,
            thread_id,
        } => {
            let mut threads = index.threads_of(project).into_iter();
            let is_usable =
                |(id, it): (_, &ThreadRecord)| id == thread_id && !it.archived && !it.is_blank();
            *on == environment_id && threads.any(is_usable)
        }
        view => **view == View::NeedsYou,
    });
    let newest_active = || {
        let threads = active(index, project, settings);
        newest(&threads).map(|it| view_of(environment_id, it))
    };
    let view = last_view.cloned().or_else(newest_active);
    view.unwrap_or(View::NeedsYou)
}

/// The View that switching to a Project returns to: its last View (any page or non-archived Thread,
/// including a blank Draft), else its newest active Thread (or a blank Draft if that is all it
/// has), else Needs you.
pub(super) fn project_landing(
    index: &Index,
    environment_id: Ulid,
    project: &ProjectKey,
    state: &ClientState,
    settings: &config::Sidebar,
) -> View {
    let last_view = state.last_views.get(project).filter(|view| match view {
        View::Thread {
            environment_id: on,
            thread_id,
        } => {
            let mut threads = index.threads_of(project).into_iter();
            let is_usable = |(id, it): (_, &ThreadRecord)| id == thread_id && !it.archived;
            *on == environment_id && threads.any(is_usable)
        }
        View::NeedsYou
        | View::Workflows
        | View::PullRequests
        | View::Issues
        | View::Usage
        | View::Settings => true,
    });
    let fallback = || {
        let threads = active(index, project, settings);
        newest(&threads)
            .or(threads.first().copied())
            .map(|it| view_of(environment_id, it))
    };
    last_view
        .cloned()
        .or_else(fallback)
        .unwrap_or(View::NeedsYou)
}

fn view_of(environment_id: Ulid, (thread_id, _): (&ThreadId, &ThreadRecord)) -> View {
    View::Thread {
        environment_id,
        thread_id: thread_id.clone(),
    }
}

/// The Threads of `project` that could be opened, the newest first.
fn active<'a>(
    index: &'a Index,
    project: &ProjectKey,
    settings: &config::Sidebar,
) -> Vec<(&'a ThreadId, &'a ThreadRecord)> {
    let mut threads = index.threads_of(project);
    threads.retain(|(_, thread)| !thread.archived && !is_hidden(thread, settings));
    threads
}

/// The first of `threads`, which are the newest first, that isn't a Draft, or else the first Draft
/// with something in it.
fn newest<'a>(
    threads: &[(&'a ThreadId, &'a ThreadRecord)],
) -> Option<(&'a ThreadId, &'a ThreadRecord)> {
    let started = threads.iter().find(|(_, thread)| !thread.empty);
    let written = || threads.iter().find(|(_, thread)| !thread.is_blank());
    started.or_else(written).copied()
}
