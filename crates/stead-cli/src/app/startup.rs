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
    let newest = |project: &ProjectKey| {
        newest(index, project, settings).map(|thread_id| View::Thread {
            environment_id,
            thread_id,
        })
    };
    if let Some((project_id, directory)) = index.project_at(cwd) {
        let name = index.project_name(&project_id);
        let project = ProjectKey::One {
            environment_id,
            project_id,
        };
        return Start {
            open: newest(&project).map_or(Open::NewDraft(directory), Open::View),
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
    let view = last_view.cloned().or_else(|| newest(&project));
    Start {
        project,
        open: Open::View(view.unwrap_or(View::NeedsYou)),
        announcement,
    }
}

/// The newest active Thread of `project` that the sidebar doesn't hide. An empty Draft is only
/// taken when there is nothing else, which keeps every start from leaving another one behind.
fn newest(index: &Index, project: &ProjectKey, settings: &config::Sidebar) -> Option<ThreadId> {
    let mut threads = index.threads_of(project);
    threads.retain(|(_, thread)| !thread.archived && !is_hidden(thread, settings));
    let started = threads.iter().find(|(_, thread)| !thread.empty);
    let (id, _) = started.or(threads.first())?;
    Some((*id).clone())
}
