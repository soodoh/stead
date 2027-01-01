//! Going from Thread to Thread and from Project to Project, which the global keys do from
//! anywhere.

use stead_protocol::thread_log::ThreadId;

use super::{Activity, App, Effect, Memory, Sidebar, pages, startup};
use crate::config::{ProjectKey, View};

impl App {
    /// The Threads of `project` that aren't archived, in the sidebar's order, which `A-1..9`
    /// counts in.
    fn cards(&self, project: &ProjectKey) -> Vec<ThreadId> {
        let settings = &self.loaded.config.sidebar;
        // Only archived Threads depend on the fold and on what is a Draft.
        let sidebar = Sidebar::new(&self.index, Some(project), settings, true, |_, _| false);
        let cards = sidebar.rows.iter().filter(|row| !row.is_archived());
        cards.filter_map(|row| row.thread().cloned()).collect()
    }

    /// Goes to the next Thread of the open Project, or with `back` the one before, around the
    /// ends.
    pub(super) fn step_thread(&mut self, back: bool) -> Vec<Effect> {
        let Some(project) = &self.project else {
            return Vec::new();
        };
        let threads = self.cards(project);
        let open = self.view().open_thread().cloned();
        let at = threads.iter().position(|id| Some(id) == open.as_ref());
        match step(&threads, at, back) {
            Some(id) => self.open_thread_anywhere(&id),
            None => Vec::new(),
        }
    }

    /// Goes on to the next Thread that waits on the user, in whichever Project it is, and
    /// whether or not the sidebar shows it.
    pub(super) fn step_needs_you(&mut self, back: bool) -> Vec<Effect> {
        if self.project.is_none() {
            return Vec::new();
        }
        let open = self.view().open_thread().cloned();
        // The ones that the sidebar lists come first, in its order, and then the others by id.
        let listed = self.cards(&ProjectKey::All);
        let others = self.index.thread_ids().filter(|id| !listed.contains(id));
        // The open Thread keeps its place, though it may not wait for anything.
        let waiting: Vec<ThreadId> = listed
            .iter()
            .chain(others)
            .filter(|id| Some(*id) == open.as_ref() || self.is_waiting(id))
            .cloned()
            .collect();
        let at = waiting.iter().position(|id| Some(id) == open.as_ref());
        match step(&waiting, at, back) {
            Some(id) if Some(&id) != open.as_ref() => self.open_thread_anywhere(&id),
            _ => {
                let other = if open.is_some() { "other " } else { "" };
                self.inform(format!("No {other}Thread needs you"));
                Vec::new()
            }
        }
    }

    fn is_waiting(&self, id: &ThreadId) -> bool {
        let thread = self.index.thread(id);
        self.index.needs_you_in(id) > 0
            || thread.is_some_and(|thread| thread.state == Activity::WaitingOnUser)
    }

    /// Goes to the Thread at this place in the list, from 1.
    pub(super) fn open_thread_number(&mut self, number: u8) -> Vec<Effect> {
        let Some(project) = &self.project else {
            return Vec::new();
        };
        let at = usize::from(number).saturating_sub(1);
        match self.cards(project).get(at) {
            Some(id) => self.open_thread_anywhere(&id.clone()),
            None => {
                self.inform(format!("There is no Thread {number}"));
                Vec::new()
            }
        }
    }

    /// Goes back to the Thread that was open before this one, or from a page to the one that was
    /// left for it.
    pub(super) fn open_last_thread(&mut self) -> Vec<Effect> {
        let open = self.view().open_thread().cloned();
        let mut recent = self.recent.iter().flatten();
        let last = recent.find(|id| Some(*id) != open.as_ref() && self.index.thread(id).is_some());
        match last.cloned() {
            Some(id) => self.open_thread_anywhere(&id),
            None => {
                self.inform("No last Thread".to_owned());
                Vec::new()
            }
        }
    }

    /// Opens a Thread, after its Project if the open one doesn't have it.
    pub(super) fn open_thread_anywhere(&mut self, id: &ThreadId) -> Vec<Effect> {
        let Some(thread) = self.index.thread(id) else {
            return Vec::new();
        };
        let project_id = self.index.project_id(thread);
        if let Some(ProjectKey::One {
            project_id: open, ..
        }) = &self.project
            && project_id != Some(open)
        {
            let project_id = project_id.map(str::to_owned);
            self.project = Some(self.project_with(project_id));
            self.announce_project();
        }
        let view = self.view().view_of(id);
        self.show(view)
    }

    /// The Project with this id, or All Projects if there is none with it.
    pub(super) fn project_with(&self, project_id: Option<String>) -> ProjectKey {
        let project_id = project_id.filter(|id| self.index.has_project(id));
        let project = project_id
            .zip(self.environment_id)
            .map(|(project_id, environment_id)| ProjectKey::One {
                environment_id,
                project_id,
            });
        project.unwrap_or(ProjectKey::All)
    }

    fn announce_project(&mut self) {
        if let Some(name) = self.view().project_name() {
            self.inform(format!("Switched to {name}"));
        }
    }

    /// Goes to the next Project in the project picker's order, or with `back` the one before,
    /// around the ends.
    pub(super) fn step_project(&mut self, back: bool) -> Vec<Effect> {
        let entries = self.index.project_entries(&self.loaded.config.sidebar);
        let rows = pages::projects::picker_rows(&entries, "");
        let at = match &self.project {
            None => return Vec::new(),
            Some(ProjectKey::All) => rows
                .iter()
                .position(|row| matches!(row, pages::projects::PickerRow::AllProjects)),
            Some(ProjectKey::One { project_id, .. }) => rows.iter().position(|row| {
                matches!(row, pages::projects::PickerRow::Project(entry) if entry.id == *project_id)
            }),
        };
        match step(&rows, at, back) {
            Some(pages::projects::PickerRow::AllProjects) => self.switch_to_all_projects(),
            Some(pages::projects::PickerRow::Project(entry)) => self.switch_project(&entry.id),
            None => Vec::new(),
        }
    }

    /// Opens a Project on the View last used in it, or else its newest active Thread. An inactive
    /// Project opens a new Draft in it (unless its directory is missing, which lands in Needs you).
    pub(super) fn switch_project(&mut self, project_id: &str) -> Vec<Effect> {
        let Some(environment_id) = self.environment_id else {
            return Vec::new();
        };
        let project = ProjectKey::One {
            environment_id,
            project_id: project_id.to_owned(),
        };
        if self.project.as_ref() == Some(&project) {
            return Vec::new();
        }
        self.project = Some(project.clone());
        if !self
            .index
            .has_active_threads(project_id, &self.loaded.config.sidebar)
            && !self.index.is_project_missing(project_id)
            && let Some(path) = self
                .index
                .project_path(project_id)
                .filter(|path| !path.is_empty())
        {
            let effects = self.await_new_thread(path);
            // If creating the Draft fails, stay on this Project's Needs you instead of returning
            // to the previous Project's View.
            self.left_for_new_thread = Some(View::NeedsYou);
            self.announce_project();
            return effects;
        }
        let view = startup::project_landing(
            &self.index,
            environment_id,
            &project,
            &self.state,
            &self.loaded.config.sidebar,
        );
        let mut effects = self.go_to(view.clone());
        // Remembered even where the View is the same page, since the Project isn't.
        effects.push(self.remember(Memory::Opened { project, view }));
        self.announce_project();
        effects
    }

    /// Navigates to All Projects on the View last used there, or else the newest active Thread or
    /// Needs you.
    pub(super) fn switch_to_all_projects(&mut self) -> Vec<Effect> {
        let Some(environment_id) = self.environment_id else {
            return Vec::new();
        };
        let project = ProjectKey::All;
        if self.project.as_ref() == Some(&project) {
            return Vec::new();
        }
        self.project = Some(project.clone());
        let view = startup::project_landing(
            &self.index,
            environment_id,
            &project,
            &self.state,
            &self.loaded.config.sidebar,
        );
        let mut effects = self.go_to(view.clone());
        effects.push(self.remember(Memory::Opened { project, view }));
        self.announce_project();
        effects
    }
}

/// The item after the one at `at`, or with `back` before it, around the ends. From nowhere it is
/// the first, or the last.
pub(super) fn step<T: Clone>(items: &[T], at: Option<usize>, back: bool) -> Option<T> {
    let count = items.len();
    if count == 0 {
        return None;
    }
    let to = match (at, back) {
        (Some(at), false) => (at + 1) % count,
        (Some(at), true) => (at + count - 1) % count,
        (None, false) => 0,
        (None, true) => count - 1,
    };
    items.get(to).cloned()
}
