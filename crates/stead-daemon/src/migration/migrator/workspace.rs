//! Where a new Thread works, and the profile it runs under.

use std::path::Path;

use stead_harness::DiscoveredSession;
use stead_protocol::migration::MISSING_PROJECT_PATH;
use stead_protocol::project::Project;
use stead_protocol::settings::{SettingsEdit, SettingsScope};
use stead_protocol::thread::{Thread, ThreadOptions, ThreadState};
use stead_protocol::thread_log::ThreadId;

use super::super::sources::SourceProfile;
use super::{Migrator, one_line};
use crate::database::migration::SessionKey;
use crate::database::projects as db_projects;
use crate::harnesses::adapter;
use crate::profile::Profiles;
use crate::projects;
use crate::t3_store::T3Thread;
use crate::threads::{NewThreadDefaults, for_new_thread};

/// How often to try again to add a profile when `steady.toml` changes at the same moment.
const SETTINGS_ATTEMPTS: usize = 3;

/// Where a new Thread works.
pub(super) struct Workspace {
    pub(super) cwd: String,
    pub(super) project: Option<Project>,
    pub(super) created_project: bool,
    pub(super) has_t3_worktree: bool,
}

impl Migrator<'_> {
    /// Where a new Thread works. T3 knows better than the session's own directory.
    pub(super) fn workspace(
        &mut self,
        t3: Option<&T3Thread>,
        session: &DiscoveredSession,
    ) -> rusqlite::Result<Workspace> {
        let text = |path: &Path| path.to_string_lossy().into_owned();
        let worktree = t3.and_then(|t3| t3.worktree.as_ref());
        let t3_project = t3.and_then(|t3| t3.project.as_ref());
        let cwd = worktree
            .map(|worktree| worktree.path.as_path())
            .or(t3_project.map(|project| project.root.as_path()))
            .or(session.cwd.as_deref())
            .map(text);
        let (project, created_project) = match (t3_project, &cwd) {
            (Some(project), _) => {
                self.project_at(&text(&project.root), one_line(&project.title))?
            }
            (None, Some(cwd)) => self.project_at(cwd, None)?,
            (None, None) => {
                let (project, created) = projects::ensure_missing(self.ctx, self.now)?;
                (Some(project), created)
            }
        };
        Ok(Workspace {
            // Nobody knows where it ran, and a Harness has to start somewhere.
            cwd: cwd.unwrap_or_else(|| text(&self.ctx.profiles.current().user_home())),
            project,
            created_project,
            has_t3_worktree: worktree.is_some(),
        })
    }

    /// Returns whether creating a Thread for this session in a dry run would create a new Project.
    pub(super) fn would_create_project(
        &mut self,
        t3: Option<&T3Thread>,
        session: &DiscoveredSession,
    ) -> rusqlite::Result<bool> {
        let text = |path: &Path| path.to_string_lossy().into_owned();
        let worktree = t3.and_then(|t3| t3.worktree.as_ref());
        let t3_project = t3.and_then(|t3| t3.project.as_ref());
        let cwd = worktree
            .map(|worktree| worktree.path.as_path())
            .or(t3_project.map(|project| project.root.as_path()))
            .or(session.cwd.as_deref())
            .map(text);
        let path = match (t3_project, &cwd) {
            (Some(project), _) => {
                let dir = text(&project.root);
                if Path::new(&dir).is_dir() {
                    projects::repo_path(&dir)
                } else {
                    Some(MISSING_PROJECT_PATH.to_owned())
                }
            }
            (None, Some(cwd)) => {
                if Path::new(cwd).is_dir() {
                    projects::repo_path(cwd)
                } else {
                    Some(MISSING_PROJECT_PATH.to_owned())
                }
            }
            (None, None) => Some(MISSING_PROJECT_PATH.to_owned()),
        };
        let Some(path) = path else {
            return Ok(false);
        };
        if self.planned_projects.contains(&path) {
            return Ok(false);
        }
        let exists = self
            .ctx
            .database
            .read(|connection| db_projects::by_path(connection, &path))?
            .is_some();
        if exists {
            return Ok(false);
        }
        self.planned_projects.insert(path);
        Ok(true)
    }

    /// The Project that `dir` is in, or the missing one if it is gone, along with whether this
    /// call created it.
    fn project_at(
        &mut self,
        dir: &str,
        title: Option<String>,
    ) -> rusqlite::Result<(Option<Project>, bool)> {
        if let Some(known) = self.projects.get(dir) {
            return Ok((known.clone(), false));
        }
        let (project, created) = if Path::new(dir).is_dir() {
            match projects::ensure(self.ctx, dir, title, self.now)? {
                Some((project, created)) => (Some(project), created),
                None => (None, false),
            }
        } else {
            let (project, created) = projects::ensure_missing(self.ctx, self.now)?;
            (Some(project), created)
        };
        self.projects.insert(dir.to_owned(), project.clone());
        Ok((project, created))
    }

    /// Makes the profile that the Threads of a session's home run under, if it is still to be made.
    /// Returns whether there is one.
    pub(super) fn add_profile(&mut self, key: &SessionKey) -> rusqlite::Result<bool> {
        let settings = &self.ctx.settings;
        let source = &mut self.sources[self.discovery.found[key].source];
        if source.report.failed.is_some() {
            return Ok(false);
        }
        let SourceProfile::New { slug, home, args } = source.profile.clone() else {
            return Ok(true);
        };
        let set = |name: &str, value| SettingsEdit::Set {
            scope: SettingsScope::Profile { slug: slug.clone() },
            key: vec![name.to_owned()],
            value,
        };
        let mut edits = vec![
            SettingsEdit::AddProfile { slug: slug.clone() },
            set("harness", source.harness.into()),
            set("home", home.into()),
        ];
        if !args.is_empty() {
            edits.push(set("args", args.into()));
        }
        let files = settings.change();
        let mut written = Err(None);
        for _ in 0..SETTINGS_ATTEMPTS {
            written = settings
                .text()
                .and_then(|(base, _)| files.edit(&base, &edits))
                .map_err(Some);
            if written.is_ok() {
                break;
            }
        }
        if let Err(error) = written {
            let reason = error.map_or_else(String::new, |error| error.message);
            source.report.failed =
                Some(format!("cannot add the Harness profile `{slug}`: {reason}"));
            return Ok(false);
        }
        self.ctx.profiles.settings.catch_up_locked(&files);
        drop(files);
        self.ctx.settings_reloader.reload();
        source.profile = SourceProfile::Known(slug);
        Ok(true)
    }
}

/// A Thread that runs under the profile `slug` with what the settings say for a new one, as far as
/// that is possible.
pub(super) fn new_thread(
    id: &ThreadId,
    slug: &str,
    project_path: Option<&str>,
    profiles: &Profiles,
) -> Thread {
    let options = ThreadOptions {
        profile: Some(slug.to_owned()),
        ..ThreadOptions::default()
    };
    let mut thread = Thread {
        id: id.clone(),
        project_id: None,
        cwd: String::new(),
        title: None,
        state: ThreadState::Idle,
        profile: slug.to_owned(),
        model: None,
        effort: None,
        model_options: Default::default(),
        access_level: adapter::wire_access_level(profiles.threads_for(project_path).default_access),
        plan_mode: false,
        parent: None,
    };
    // The Harness need not be installed, or can have been turned off since.
    if let Ok(chosen) = for_new_thread(options, NewThreadDefaults::All, project_path, profiles) {
        thread.model = chosen.model;
        thread.effort = chosen.effort;
        thread.model_options = chosen.model_options;
        thread.access_level = chosen.access_level;
        thread.plan_mode = chosen.plan_mode;
    }
    thread
}
