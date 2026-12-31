//! What Steady says about itself: the [`doctor`](Diagnostics::doctor) report, the
//! [holders](Diagnostics::holders_list) and their processes, and
//! [`holder_kill`](Diagnostics::holder_kill). `steady doctor` prints the report.

use std::sync::Arc;

use stead_protocol::diagnostics::{
    DoctorPaths, DoctorReport, DoctorWarning, DoctorWarningKind, NotificationBackend,
    NotificationBackendState,
};
use stead_protocol::handshake::Build;
use stead_protocol::settings::{SETTINGS_STATUS_KEY, SETTINGS_STATUS_KIND, SettingsStatus};

use crate::database::{Database, environment_index, projects};
use crate::forge::github;
use crate::harness_list;
use crate::notifications;
use crate::notifications::sink::{BackendState, Sink};
use crate::paths::Paths;
use crate::profile::ProfileSource;
use crate::upgrade::Upgrader;

pub mod cli;
pub(crate) mod holders;
mod processes;
pub(crate) mod systemd;

/// What the diagnostics look at.
pub struct Diagnostics {
    /// This Steady's build.
    pub build: Build,
    /// Where Steady keeps its files.
    pub paths: Paths,
    /// The database.
    pub database: Arc<Database>,
    /// The Harness profiles, and the environment that Steady runs in.
    pub profiles: ProfileSource,
    /// Held off while a program is started.
    pub upgrader: Arc<Upgrader>,
    /// Where notifications go.
    pub sinks: Arc<[Box<dyn Sink>]>,
}

impl Diagnostics {
    /// The report. It runs every Harness to ask for its version, and `gh` and `loginctl` where
    /// they have something to say, so it can take some seconds. Once `is_stopping`, it goes on
    /// without their answers.
    pub fn doctor(
        &self,
        is_stopping: &(dyn Fn() -> bool + Sync),
    ) -> rusqlite::Result<DoctorReport> {
        let variables = &self.profiles.variables;
        let harnesses = harness_list::list(&self.profiles, &self.upgrader, is_stopping);
        let (settings_error, has_projects) = self.database.read(|connection| {
            let status =
                environment_index::get(connection, SETTINGS_STATUS_KIND, SETTINGS_STATUS_KEY)?;
            let status: Option<SettingsStatus> =
                status.and_then(|value| serde_json::from_value(value).ok());
            Ok((status, !projects::paths(connection)?.is_empty()))
        })?;
        let github_login = has_projects
            .then(|| github::find_login(variables, &self.upgrader, is_stopping).is_some());
        let lingering = systemd::lingering(variables, &self.upgrader, is_stopping);
        let holder_count = self.holders_list()?.len().try_into().unwrap_or(u32::MAX);
        Ok(DoctorReport {
            warnings: warnings(lingering, settings_error.as_ref(), github_login),
            build: self.build.clone(),
            paths: self.doctor_paths(),
            holder_count,
            harnesses,
            settings_error,
            notification_backends: notifications::backends(&self.sinks)
                .into_iter()
                .map(|status| NotificationBackend {
                    name: status.backend.to_owned(),
                    state: match status.state {
                        BackendState::Connecting => NotificationBackendState::Connecting,
                        BackendState::Ready { server } => {
                            NotificationBackendState::Ready { server }
                        }
                        BackendState::Unavailable { reason } => {
                            NotificationBackendState::Unavailable { reason }
                        }
                    },
                })
                .collect(),
            placement: systemd::placement(),
            lingering,
            path: variables("PATH").map(|path| path.to_string_lossy().into_owned()),
            missing_from_path: harness_list::missing_from_path(&self.profiles.current()),
            github_login,
            // #214 and #342 fill these in.
            listener: None,
            web_push: None,
        })
    }

    fn doctor_paths(&self) -> DoctorPaths {
        let paths = &self.paths;
        let text = |path: std::path::PathBuf| path.to_string_lossy().into_owned();
        DoctorPaths {
            runtime: text(paths.runtime.clone()),
            data: text(paths.data.clone()),
            state: text(paths.state.clone()),
            config: text(paths.config.clone()),
            socket: text(paths.socket()),
            database: text(paths.database()),
            settings: text(paths.settings()),
            log: text(paths.log()),
        }
    }
}

/// Loud warning shown by `steady doctor` and `steady service install` when systemd lingering is
/// off on Linux.
pub(crate) const LINGERING_OFF_WARNING: &str = "LINGERING IS OFF. Logging out removes $XDG_RUNTIME_DIR, and with it the sockets of \
     the holders, so Steady can no longer reach your running agents and Terminals. Turn \
     it on with: loginctl enable-linger $USER";

/// What the user should fix, the gravest first.
fn warnings(
    lingering: Option<bool>,
    settings_error: Option<&SettingsStatus>,
    github_login: Option<bool>,
) -> Vec<DoctorWarning> {
    let warning = |kind, message| DoctorWarning { kind, message };
    let mut warnings = Vec::new();
    if lingering == Some(false) {
        warnings.push(warning(
            DoctorWarningKind::LingeringOff,
            LINGERING_OFF_WARNING.to_owned(),
        ));
    }
    if let Some(error) = settings_error {
        let line = error.line.map(|line| format!(" at line {line}"));
        warnings.push(warning(
            DoctorWarningKind::SettingsRefused,
            format!(
                "{} is refused{}, so the last good settings stay: {}",
                error.file,
                line.unwrap_or_default(),
                error.message
            ),
        ));
    }
    if github_login == Some(false) {
        warnings.push(warning(
            DoctorWarningKind::GithubLoginMissing,
            "There is no GitHub login, so pull requests and issues don't work. Run `gh auth \
             login` on this Environment, or set GH_TOKEN for Steady."
                .to_owned(),
        ));
    }
    warnings
}
