//! What Steady says about itself: the report that answers a
//! [`doctor`](crate::request::RequestBody::Doctor), and the holders that answer a
//! [`holders_list`](crate::request::RequestBody::HoldersList).

use std::fmt::Write as _;

use serde::{Deserialize, Serialize};

use crate::handshake::Build;
use crate::harness::{HarnessBinary, HarnessInfo};
use crate::settings::SettingsStatus;
use crate::terminal::TerminalId;
use crate::thread_log::ThreadId;

/// Steady's health, which `steady doctor` prints.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
pub struct DoctorReport {
    /// What is wrong, the gravest first. Empty when Steady found nothing.
    pub warnings: Vec<DoctorWarning>,
    /// Steady's build.
    pub build: Build,
    /// Where Steady keeps its files.
    pub paths: DoctorPaths,
    /// How many holders are registered, or are running without being registered. They are what a
    /// [`holders_list`](crate::request::RequestBody::HoldersList) lists.
    pub holder_count: u32,
    /// Every Harness that Steady knows, installed or not, with the version of each and the
    /// versions that Stead was tested with.
    pub harnesses: Vec<HarnessInfo>,
    /// Why `steady.toml` is refused, while it is. The settings then are the last good ones.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub settings_error: Option<SettingsStatus>,
    /// Whether each way of showing notifications on the Environment works.
    pub notification_backends: Vec<NotificationBackend>,
    /// What keeps Steady apart from the login session that started it.
    pub placement: ServicePlacement,
    /// Whether systemd keeps the user's services after they log out. It is left out where there
    /// is no systemd user manager, such as in a container or on macOS.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lingering: Option<bool>,
    /// The `PATH` that Steady runs with, which it finds Harnesses on. It is left out when Steady
    /// has none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
    /// The ids of the Harnesses whose own binary isn't on that `PATH`.
    pub missing_from_path: Vec<String>,
    /// Whether there is a GitHub login, from `GH_TOKEN` or `gh auth token`. It is only looked for
    /// while there are Projects, and left out otherwise.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub github_login: Option<bool>,
    /// The network listener and the TLS in front of it. Left out until Steady reports on them.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub listener: Option<DoctorSection>,
    /// Web Push. Left out until Steady reports on it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub web_push: Option<DoctorSection>,
}

impl DoctorReport {
    /// Everything but the [`warnings`](Self::warnings), as lines for people. `steady doctor` and
    /// `stead doctor` print the warnings first, each their own way, and then this.
    pub fn details(&self) -> String {
        let mut text = String::new();
        // Writing to a `String` doesn't fail.
        let _ = write_details(&mut text, self);
        text
    }
}

/// Something in a [`DoctorReport`] that the user should fix.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
pub struct DoctorWarning {
    /// What it is about.
    pub kind: DoctorWarningKind,
    /// What is wrong, and what to do, for people.
    pub message: String,
}

/// What a [`DoctorWarning`] is about.
///
/// Later work may add kinds, so matches outside this crate need a wildcard arm.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum DoctorWarningKind {
    /// systemd lingering is off, so logging out removes `$XDG_RUNTIME_DIR` and the holders'
    /// sockets with it.
    LingeringOff,
    /// `steady.toml` is refused.
    SettingsRefused,
    /// There are Projects and no GitHub login.
    GithubLoginMissing,
}

/// Where Steady keeps its files, each an absolute path on the Environment.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
pub struct DoctorPaths {
    /// The runtime directory, with the holders' sockets.
    pub runtime: String,
    /// The data directory.
    pub data: String,
    /// The state directory.
    pub state: String,
    /// The config directory.
    pub config: String,
    /// The Unix socket that clients connect to.
    pub socket: String,
    /// The database.
    pub database: String,
    /// `steady.toml`, which need not exist.
    pub settings: String,
    /// The log.
    pub log: String,
}

/// Whether one way of showing notifications works.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
pub struct NotificationBackend {
    /// What shows the notifications.
    pub name: String,
    /// Whether that works.
    pub state: NotificationBackendState,
}

/// The state of a [`NotificationBackend`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum NotificationBackendState {
    /// It isn't known yet.
    Connecting,
    /// It works.
    Ready {
        /// What is on the other side, such as a notification server's name and version.
        server: String,
    },
    /// It shows nothing.
    Unavailable {
        /// Why, for people.
        reason: String,
    },
}

/// How Steady was started, which decides what can end it along with a login session.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ServicePlacement {
    /// In a unit of the systemd user manager, which need not be one of its own: a Steady that was
    /// started from a terminal is in that terminal's.
    Systemd {
        /// The unit, such as a `.service` or a transient `.scope`.
        unit: String,
    },
    /// Outside systemd's user manager, where only a session of its own (`setsid`) can keep it
    /// apart.
    Setsid,
}

/// A part of a [`DoctorReport`] on one feature, which clients print as it is.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
pub struct DoctorSection {
    /// What to tell the user, line by line.
    pub lines: Vec<String>,
}

/// A holder: the process that keeps one Harness or Terminal process alive while Steady is away.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
pub struct HolderInfo {
    /// Its id, which a [`holder_kill`](crate::request::RequestBody::HolderKill) names it by.
    pub id: String,
    /// What it holds. It is left out for an orphan, which only its socket tells of.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kind: Option<HolderKind>,
    /// What it runs for. It is left out for an orphan.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub owner: Option<HolderOwner>,
    /// The process id of its child. It is left out once the child has ended, and while nothing
    /// answers on the holder's socket.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub child_pid: Option<u32>,
    /// The child's command line.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub command: Option<String>,
    /// The memory that the child has resident, in bytes, without that of its own children.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(type = "number | null"))]
    pub rss_bytes: Option<u64>,
    /// What has become of it.
    pub state: HolderState,
}

/// What a holder holds.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[serde(rename_all = "snake_case")]
pub enum HolderKind {
    /// The stdio pipes of a headless Harness process.
    Pipe,
    /// A PTY running a Terminal's program.
    Pty,
}

/// What a holder runs for.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum HolderOwner {
    /// A Thread's headless Harness process.
    Thread {
        /// The Thread.
        thread_id: ThreadId,
    },
    /// A Terminal.
    Terminal {
        /// The Terminal.
        terminal_id: TerminalId,
    },
    /// A one-shot run of a Harness, such as for a Thread's title.
    OneShot,
}

/// What has become of a holder.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[serde(rename_all = "snake_case")]
pub enum HolderState {
    /// Steady is starting it.
    Spawning,
    /// It has started.
    Running,
    /// Its child exited and Steady has read all of it, but it is still there.
    Exited,
    /// Steady lost it, but it is there.
    Lost,
    /// Steady can't speak its protocol version.
    Incompatible,
    /// Steady has no record of it. It is left running until the user kills it.
    Orphan,
}

/// The signal that a [`holder_kill`](crate::request::RequestBody::HolderKill) sends.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[serde(rename_all = "snake_case")]
pub enum HolderSignal {
    /// `SIGINT`.
    Interrupt,
    /// `SIGTERM`.
    Terminate,
    /// `SIGKILL`.
    Kill,
    /// `SIGHUP`.
    Hangup,
}

fn write_details(text: &mut String, report: &DoctorReport) -> std::fmt::Result {
    let build = &report.build;
    writeln!(text, "build: {} ({})", build.version, build.git_sha)?;
    let paths = &report.paths;
    writeln!(text, "paths:")?;
    for (name, path) in [
        ("runtime", &paths.runtime),
        ("data", &paths.data),
        ("state", &paths.state),
        ("config", &paths.config),
        ("socket", &paths.socket),
        ("database", &paths.database),
        ("settings", &paths.settings),
        ("log", &paths.log),
    ] {
        writeln!(text, "  {name}: {path}")?;
    }
    writeln!(text, "holders: {}", report.holder_count)?;
    writeln!(text, "harnesses:")?;
    for harness in &report.harnesses {
        write_harness(text, harness)?;
    }
    match &report.settings_error {
        Some(error) => writeln!(text, "settings: refused: {}", error.message)?,
        None => writeln!(text, "settings: ok")?,
    }
    writeln!(text, "notifications:")?;
    for backend in &report.notification_backends {
        let state = match &backend.state {
            NotificationBackendState::Connecting => "connecting".to_owned(),
            NotificationBackendState::Ready { server } => format!("ready ({server})"),
            NotificationBackendState::Unavailable { reason } => format!("unavailable: {reason}"),
        };
        writeln!(text, "  {}: {state}", backend.name)?;
    }
    match &report.placement {
        ServicePlacement::Systemd { unit } => writeln!(text, "service: systemd unit {unit}")?,
        ServicePlacement::Setsid => writeln!(text, "service: setsid")?,
    }
    if let Some(lingering) = report.lingering {
        writeln!(text, "lingering: {}", if lingering { "on" } else { "off" })?;
    }
    writeln!(
        text,
        "PATH: {}",
        report.path.as_deref().unwrap_or("not set")
    )?;
    if !report.missing_from_path.is_empty() {
        let missing = report.missing_from_path.join(", ");
        writeln!(text, "not on PATH: {missing}")?;
    }
    if let Some(login) = report.github_login {
        writeln!(
            text,
            "GitHub login: {}",
            if login { "found" } else { "missing" }
        )?;
    }
    write_section(text, "listener", report.listener.as_ref())?;
    write_section(text, "web push", report.web_push.as_ref())
}

/// A Harness that is there or that the settings have a profile of, with each profile that runs
/// something else.
fn write_harness(text: &mut String, harness: &HarnessInfo) -> std::fmt::Result {
    let is_missing = matches!(harness.binary, HarnessBinary::Missing { .. });
    if is_missing && !harness.profiles.iter().any(|profile| profile.configured) {
        return Ok(());
    }
    let tested = harness.tested_versions.as_deref().unwrap_or("none");
    let describe = |binary: &HarnessBinary| match binary {
        HarnessBinary::Found {
            path,
            version: Some(version),
            tested: is_tested,
        } => {
            let verdict = if *is_tested { "tested" } else { "UNTESTED" };
            format!("{version} ({verdict}; tested: {tested}) at {path}")
        }
        HarnessBinary::Found { path, .. } => format!("unknown version at {path}"),
        HarnessBinary::Missing { looked_for } => {
            let looked_for = looked_for.as_deref().unwrap_or("no binary");
            format!("missing: {looked_for}")
        }
    };
    writeln!(text, "  {}: {}", harness.name, describe(&harness.binary))?;
    for profile in &harness.profiles {
        if profile.binary != harness.binary || is_missing && profile.configured {
            let binary = describe(&profile.binary);
            writeln!(text, "    profile {}: {binary}", profile.slug)?;
        }
    }
    Ok(())
}

fn write_section(
    text: &mut String,
    name: &str,
    section: Option<&DoctorSection>,
) -> std::fmt::Result {
    let Some(section) = section else {
        return Ok(());
    };
    writeln!(text, "{name}:")?;
    for line in &section.lines {
        writeln!(text, "  {line}")?;
    }
    Ok(())
}
