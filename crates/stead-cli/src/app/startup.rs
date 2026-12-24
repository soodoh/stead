//! Where `stead` opens (#52): in the current directory's Project, or else in the last one, and
//! never on a blank page.

use stead_protocol::Ulid;
use stead_protocol::thread_log::ThreadId;

use super::index::Index;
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
    if let Some((project_id, checkout)) = index.project_at(cwd) {
        let name = index.project_name(&project_id);
        let project = ProjectKey::One {
            environment_id,
            project_id,
        };
        let open = match newest(index, &project, settings) {
            Some(thread_id) => Open::View(View::Thread {
                environment_id,
                thread_id,
            }),
            None => Open::NewDraft(checkout),
        };
        return Start {
            project,
            open,
            announcement: format!("Opened {name}, the Project of this directory"),
        };
    }

    let last = state.last_project.clone().filter(|last| match last {
        ProjectKey::All => true,
        ProjectKey::One {
            environment_id: on,
            project_id,
        } => *on == environment_id && index.has_project(project_id),
    });
    let (project, announcement) = match last {
        Some(ProjectKey::One {
            environment_id,
            project_id,
        }) => {
            let name = index.project_name(&project_id);
            let project = ProjectKey::One {
                environment_id,
                project_id,
            };
            (project, format!("Opened {name}, the last Project"))
        }
        _ => (ProjectKey::All, "Opened All Projects".to_owned()),
    };
    let last_view = state.last_views.get(&project).filter(|view| match view {
        View::Thread {
            environment_id: on,
            thread_id,
        } => {
            let mut threads = index.threads_of(&project).into_iter();
            *on == environment_id && threads.any(|(id, it)| id == thread_id && !it.archived)
        }
        view => **view == View::NeedsYou,
    });
    let view = last_view.cloned().unwrap_or_else(|| {
        newest(index, &project, settings).map_or(View::NeedsYou, |thread_id| View::Thread {
            environment_id,
            thread_id,
        })
    });
    Start {
        project,
        open: Open::View(view),
        announcement,
    }
}

/// The newest active Thread of `project` that the sidebar doesn't hide. An empty Draft is only
/// taken when there is nothing else, which keeps every start from leaving another one behind.
pub(super) fn newest(
    index: &Index,
    project: &ProjectKey,
    settings: &config::Sidebar,
) -> Option<ThreadId> {
    let mut threads = index.threads_of(project);
    threads.retain(|(_, thread)| !thread.archived && !is_hidden(thread, settings));
    let started = threads.iter().find(|(_, thread)| !thread.empty);
    let (id, _) = started.or(threads.first())?;
    Some((*id).clone())
}
