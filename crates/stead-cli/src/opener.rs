//! Opens web addresses in the user's browser and raises the terminal app after a notification
//! click, with the platform's own command.

use std::ffi::OsString;
use std::io::{self, ErrorKind};
use std::os::unix::process::CommandExt;
use std::process::{Command, Stdio};
use std::sync::mpsc::{Receiver, Sender, channel};
use std::thread;

use crate::text::is_url;

/// The command that opens an address in the default browser.
const PLATFORM_COMMAND: &str = if cfg!(target_os = "macos") {
    "open"
} else {
    "xdg-open"
};

/// The default command that raises the terminal app. On Linux there is no universal standalone CLI
/// binary that consumes `XDG_ACTIVATION_TOKEN`, so raising runs `terminal.raise_command` from
/// `config.toml` when set and no-ops otherwise.
const PLATFORM_RAISE_COMMAND: Option<&str> = if cfg!(target_os = "macos") {
    Some("open")
} else {
    None
};

/// How to ask the desktop to raise the terminal app that runs `stead`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RaiseCommand {
    /// macOS: run `open -b <bundle_id>` when `$__CFBundleIdentifier` is set.
    MacOsBundle(String),
    /// Linux: raise using the `XDG_ACTIVATION_TOKEN` passed by Steady with the click.
    LinuxActivation {
        /// The activation token from the desktop notification click.
        token: String,
    },
}

/// Decides how to raise the terminal app from the platform, macOS bundle identifier, and Linux
/// activation token. Performs zero multiplexer detection or queries (ADR 0004).
pub fn plan_raise(
    is_macos: bool,
    bundle_id: Option<&str>,
    activation_token: Option<&str>,
) -> Option<RaiseCommand> {
    if is_macos {
        let bundle_id = bundle_id.map(str::trim).filter(|id| {
            !id.is_empty()
                && !id.starts_with('-')
                && !id.chars().any(|ch| ch.is_control() || ch.is_whitespace())
        })?;
        return Some(RaiseCommand::MacOsBundle(bundle_id.to_owned()));
    }
    let token = activation_token
        .map(str::trim)
        .filter(|token| !token.is_empty() && !token.chars().any(char::is_control))?;
    Some(RaiseCommand::LinuxActivation {
        token: token.to_owned(),
    })
}

/// Opens addresses and raises the terminal app with commands, without waiting for them.
#[derive(Debug)]
pub struct Opener {
    command: OsString,
    raise_command: Option<Vec<OsString>>,
    failed: Sender<String>,
    failures: Receiver<String>,
}

impl Default for Opener {
    /// The platform's: `open` on macOS and `xdg-open` elsewhere (and `open -b` for raising on
    /// macOS).
    fn default() -> Self {
        let mut opener = Self::new(PLATFORM_COMMAND);
        opener.raise_command = PLATFORM_RAISE_COMMAND.map(|command| vec![OsString::from(command)]);
        opener
    }
}

impl Opener {
    /// An opener that runs `command` with the address for its argument.
    pub fn new(command: impl Into<OsString>) -> Self {
        let (failed, failures) = channel();
        Self {
            command: command.into(),
            raise_command: None,
            failed,
            failures,
        }
    }

    /// Configures the command used to raise the terminal app.
    pub fn with_raise_command(mut self, command: impl Into<OsString>) -> Self {
        self.raise_command = Some(vec![command.into()]);
        self
    }

    /// Starts opening `url`. If the command fails later, [`failure`](Self::failure) says so.
    pub fn open(&self, url: &str) -> io::Result<()> {
        // The command would open files and start programs as well, and pages show what others
        // have written.
        if !is_url(url) {
            let refusal = format!("{url:?} is no web address");
            return Err(io::Error::new(ErrorKind::InvalidInput, refusal));
        }
        let name = self.command.to_string_lossy().into_owned();
        let mut child = Command::new(&self.command)
            .arg(url)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            // In the background of the terminal, a text browser can't take it from the TUI.
            .process_group(0)
            .spawn()
            .map_err(|error| io::Error::new(error.kind(), format!("{name}: {error}")))?;
        let failed = self.failed.clone();
        // Some browsers only return once they are closed.
        thread::spawn(move || {
            let failure = match child.wait() {
                Ok(status) if status.success() => return,
                Ok(status) => format!("{name} ended with {status}"),
                Err(error) => format!("{name}: {error}"),
            };
            // It fails only once `stead` is done.
            let _ = failed.send(failure);
        });
        Ok(())
    }

    /// Raises the terminal app using `$__CFBundleIdentifier` on macOS or `activation_token` on
    /// Linux, and no-ops otherwise.
    pub fn raise(&self, activation_token: Option<&str>) -> io::Result<()> {
        self.raise_with(&[], activation_token)
    }

    /// Raises the terminal app using `$__CFBundleIdentifier` on macOS, or `configured` (falling
    /// back to this opener's default raise command) with `XDG_ACTIVATION_TOKEN` set on Linux, and
    /// no-ops otherwise.
    pub fn raise_with(
        &self,
        configured: &[String],
        activation_token: Option<&str>,
    ) -> io::Result<()> {
        let bundle_id = if cfg!(target_os = "macos") {
            std::env::var("__CFBundleIdentifier").ok()
        } else {
            None
        };
        self.raise_with_env_and_args(
            cfg!(target_os = "macos"),
            bundle_id.as_deref(),
            activation_token,
            configured,
        )
    }

    /// Raises the terminal app from explicit platform inputs without reading process environment
    /// variables.
    pub fn raise_with_env(
        &self,
        is_macos: bool,
        bundle_id: Option<&str>,
        activation_token: Option<&str>,
    ) -> io::Result<()> {
        self.raise_with_env_and_args(is_macos, bundle_id, activation_token, &[])
    }

    /// Like [`raise_with_env`](Self::raise_with_env), overriding the Linux command and arguments
    /// when `configured` is non-empty.
    pub fn raise_with_env_and_args(
        &self,
        is_macos: bool,
        bundle_id: Option<&str>,
        activation_token: Option<&str>,
        configured: &[String],
    ) -> io::Result<()> {
        let Some(plan) = plan_raise(is_macos, bundle_id, activation_token) else {
            return Ok(());
        };
        let owned_command: Option<Vec<OsString>> = if !is_macos && !configured.is_empty() {
            configured
                .first()
                .is_some_and(|program| !program.trim().is_empty())
                .then(|| configured.iter().map(OsString::from).collect())
        } else {
            None
        };
        let command = match owned_command.as_deref().or(self.raise_command.as_deref()) {
            Some(command) if !command.is_empty() => command,
            _ => return Ok(()),
        };
        let (program, args) = (&command[0], &command[1..]);
        let mut cmd = Command::new(program);
        cmd.args(args);
        match plan {
            RaiseCommand::MacOsBundle(bundle_id) => {
                cmd.args(["-b", &bundle_id]);
            }
            RaiseCommand::LinuxActivation { token } => {
                cmd.env("XDG_ACTIVATION_TOKEN", token);
            }
        }
        let name = program.to_string_lossy().into_owned();
        let mut child = cmd
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .process_group(0)
            .spawn()
            .map_err(|error| io::Error::new(error.kind(), format!("{name}: {error}")))?;
        // Reap the spawned command in the background without blocking the TUI loop.
        thread::spawn(move || {
            let _ = child.wait();
        });
        Ok(())
    }

    /// Why a command that was started has failed, if one has since the last call.
    pub fn failure(&self) -> Option<String> {
        self.failures.try_recv().ok()
    }
}
