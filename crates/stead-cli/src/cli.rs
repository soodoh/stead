//! The `stead` command-line interface: global flags, command tree and frozen exit codes.

mod config;
mod link;
mod output;
mod secret;
mod thread;
mod turn;

use std::ffi::OsString;
use std::io::{self, IsTerminal, Write};
use std::process::ExitCode;

use clap::builder::NonEmptyStringValueParser;
use clap::error::ErrorKind;
use clap::{Parser, Subcommand};

use crate::app::Exit;
use crate::connect::{Connections, EnvironmentName, LocalConnectConfig};
use crate::tui;
pub use config::{ConfigAction, ConfigArgs};
use link::{Failure, Link};
pub use secret::SecretCommand;
use stead_protocol::Ulid;
pub use thread::ThreadCommand;

/// Frozen exit-code contract documented in `stead --help`.
///
/// Changing any code's meaning or adding a new one is a breaking change to the CLI.
pub const EXIT_CODES_HELP: &str = "\
Exit codes:
  0  ok
  1  negative answer (for example, `stead busy` when idle, or an incomplete Turn)
  2  usage or request error
  3  version mismatch
  4  Steady unreachable";

/// The frozen CLI exit-code contract.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[repr(u8)]
pub enum ExitStatus {
    /// Command succeeded.
    Ok = 0,
    /// Command succeeded with a negative answer (for example, `stead busy` when idle, or a
    /// Turn that did not complete).
    NegativeAnswer = 1,
    /// Invalid CLI usage or a rejected/failed request.
    UsageOrRequestError = 2,
    /// Protocol or build version mismatch between `stead` and Steady.
    VersionMismatch = 3,
    /// Steady could not be reached or started.
    SteadyUnreachable = 4,
}

impl ExitStatus {
    /// The numeric process exit code.
    pub const fn code(self) -> u8 {
        self as u8
    }
}

impl From<ExitStatus> for ExitCode {
    fn from(status: ExitStatus) -> Self {
        ExitCode::from(status.code())
    }
}

/// Whether a command may auto-start the local Steady when it is not running.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum AutoStartPolicy {
    /// Start the local Steady on missing socket, refused connection, or after repeated
    /// reconnect failures.
    AutoStart,
    /// Never start Steady (used by `--version` and operational commands such as `busy`,
    /// `doctor`, `stop`, `service`, `steady restart`, and `env`).
    NoAutoStart,
}

impl AutoStartPolicy {
    /// Returns `true` when auto-starting the local Steady is permitted.
    pub const fn allows_auto_start(self) -> bool {
        matches!(self, Self::AutoStart)
    }
}

/// Top-level `stead` command-line arguments.
#[derive(Clone, Debug, PartialEq, Eq, Parser)]
#[command(
    name = "stead",
    version,
    about = "Stead terminal client for Steady.",
    after_help = EXIT_CODES_HELP
)]
pub struct Cli {
    /// Target Environment name (defaults to the local Environment).
    #[arg(
        long,
        value_name = "NAME",
        global = true,
        value_parser = NonEmptyStringValueParser::new()
    )]
    pub env: Option<String>,

    /// Emit machine-readable JSON output.
    #[arg(long, global = true)]
    pub json: bool,

    /// Suppress non-essential output.
    #[arg(long, global = true)]
    pub quiet: bool,

    /// What to do. Without it, `stead` opens the TUI, on the current directory's Project or else
    /// the last one.
    #[command(subcommand)]
    pub command: Option<Command>,
}

/// The nouns of `stead`'s noun-verb commands.
#[derive(Clone, Debug, PartialEq, Eq, Subcommand)]
pub enum Command {
    /// Create, list, message, interrupt and show Threads.
    #[command(subcommand)]
    Thread(ThreadCommand),
    /// Read, change, edit or print the schema of settings.
    Config(ConfigArgs),
    /// Manage secrets in Steady's secret store.
    #[command(subcommand)]
    Secret(SecretCommand),
}

impl Cli {
    /// The Environment selected by `--env`, defaulting to [`EnvironmentName::Local`].
    pub fn target_environment(&self) -> EnvironmentName {
        EnvironmentName::from_flag(self.env.as_deref())
    }

    /// Whether this invocation may auto-start the local Steady.
    pub fn auto_start_policy(&self) -> AutoStartPolicy {
        AutoStartPolicy::AutoStart
    }
}

/// Runs the `stead` CLI for `args`, writing output to `stdout` and errors to `stderr`.
pub fn run<I, T>(args: I, stdout: &mut impl Write, stderr: &mut impl Write) -> ExitStatus
where
    I: IntoIterator<Item = T>,
    T: Into<OsString> + Clone,
{
    let cli = match Cli::try_parse_from(args) {
        Ok(cli) => cli,
        Err(error) => {
            let status = match error.kind() {
                ErrorKind::DisplayHelp | ErrorKind::DisplayVersion => {
                    let _ = write!(stdout, "{error}");
                    ExitStatus::Ok
                }
                _ => {
                    let _ = write!(stderr, "{error}");
                    ExitStatus::UsageOrRequestError
                }
            };
            return status;
        }
    };

    run_parsed(&cli, LocalConnectConfig::from_env(), stdout, stderr)
}

/// Executes a parsed [`Cli`] against the given local connection configuration.
pub fn run_parsed(
    cli: &Cli,
    mut local_config: LocalConnectConfig,
    stdout: &mut impl Write,
    stderr: &mut impl Write,
) -> ExitStatus {
    // Device config commands operate on the local `config.toml` directly without Steady.
    if let Some(Command::Config(args)) = &cli.command
        && args.device
    {
        if cli.env.is_some() {
            let _ = writeln!(stderr, "stead: --device cannot be combined with --env");
            return ExitStatus::UsageOrRequestError;
        }
        return match config::run_device(args, cli, stdout) {
            Ok(status) => status,
            Err(failure) => {
                if let Some(message) = &failure.message {
                    let _ = writeln!(stderr, "{message}");
                }
                failure.status
            }
        };
    }

    let target = cli.target_environment();
    if !target.is_local() {
        let _ = writeln!(
            stderr,
            "stead: unknown environment '{target}' (remote environments are not configured)"
        );
        return ExitStatus::UsageOrRequestError;
    }

    // Checked first, so that a script's mistake doesn't start Steady.
    if cli.command.is_none() && !(io::stdin().is_terminal() && io::stdout().is_terminal()) {
        let _ = writeln!(
            stderr,
            "stead: the TUI needs a terminal; `stead --help` lists the commands that don't"
        );
        return ExitStatus::UsageOrRequestError;
    }

    if !cli.auto_start_policy().allows_auto_start() {
        local_config.auto_start = AutoStartPolicy::NoAutoStart;
    }
    match connect_and_run(cli, local_config, stdout) {
        Ok(status) => status,
        Err(failure) => {
            if let Some(message) = &failure.message {
                let _ = writeln!(stderr, "{message}");
            }
            failure.status
        }
    }
}

/// Connects to the local Steady, then runs the command, or the TUI if there is none.
fn connect_and_run(
    cli: &Cli,
    local_config: LocalConnectConfig,
    stdout: &mut impl Write,
) -> Result<ExitStatus, Failure> {
    let timeout = local_config.start_timeout;
    let connections =
        Connections::connect_local(local_config).map_err(|error| Failure::connect(&error))?;
    let environment_id = connections
        .wait_connected(&EnvironmentName::Local, timeout)
        .map_err(|error| Failure::connect(&error))?;

    let Some(command) = &cli.command else {
        return run_tui(&connections, environment_id);
    };
    let client = connections
        .local()
        .expect("connect_local connects the local Environment");
    let mut link = Link::new(client, timeout);
    match command {
        Command::Thread(command) => thread::run(command, cli, &mut link, stdout),
        Command::Config(args) => config::run_env(args, cli, &mut link, stdout),
        Command::Secret(command) => secret::run(command, cli, &mut link, stdout),
    }
}

/// Runs the TUI for the current directory until the user quits.
fn run_tui(connections: &Connections, environment_id: Ulid) -> Result<ExitStatus, Failure> {
    let cwd = thread::absolute(".")?;
    let exit = tui::run(connections, environment_id, cwd)
        .map_err(|error| Failure::request(format!("the TUI stopped: {error}")))?;
    match exit {
        Exit::Quit => Ok(ExitStatus::Ok),
        Exit::Rejected(reason) => Err(Failure::rejected(reason)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exit_status_codes_match_the_frozen_contract() {
        assert_eq!(ExitStatus::Ok.code(), 0);
        assert_eq!(ExitStatus::NegativeAnswer.code(), 1);
        assert_eq!(ExitStatus::UsageOrRequestError.code(), 2);
        assert_eq!(ExitStatus::VersionMismatch.code(), 3);
        assert_eq!(ExitStatus::SteadyUnreachable.code(), 4);
    }

    #[test]
    fn parses_global_flags_and_defaults() {
        let default = Cli::try_parse_from(["stead"]).unwrap();
        assert_eq!(default.env, None);
        assert!(!default.json);
        assert!(!default.quiet);
        assert_eq!(default.target_environment(), EnvironmentName::Local);
        assert_eq!(default.auto_start_policy(), AutoStartPolicy::AutoStart);

        let flags = Cli::try_parse_from(["stead", "--env", "prod", "--json", "--quiet"]).unwrap();
        assert_eq!(flags.env.as_deref(), Some("prod"));
        assert!(flags.json);
        assert!(flags.quiet);
        assert_eq!(
            flags.target_environment(),
            EnvironmentName::Named("prod".to_owned())
        );
    }

    #[test]
    fn help_documents_global_flags_and_frozen_exit_codes() {
        let mut stdout = Vec::new();
        let mut stderr = Vec::new();
        let status = run(["stead", "--help"], &mut stdout, &mut stderr);
        assert_eq!(status, ExitStatus::Ok);
        assert!(stderr.is_empty());
        let help = String::from_utf8(stdout).unwrap();
        for expected in [
            "--env",
            "--json",
            "--quiet",
            "--version",
            "0  ok",
            "1  negative answer",
            "2  usage or request error",
            "3  version mismatch",
            "4  Steady unreachable",
        ] {
            assert!(help.contains(expected), "missing {expected:?} in:\n{help}");
        }
    }

    #[test]
    fn version_prints_package_version_and_exits_ok() {
        let mut stdout = Vec::new();
        let mut stderr = Vec::new();
        let status = run(["stead", "--version"], &mut stdout, &mut stderr);
        assert_eq!(status, ExitStatus::Ok);
        assert!(stderr.is_empty());
        assert_eq!(
            String::from_utf8(stdout).unwrap(),
            format!("stead {}\n", env!("CARGO_PKG_VERSION"))
        );
    }

    #[test]
    fn invalid_flag_exits_with_usage_error_code_2() {
        let mut stdout = Vec::new();
        let mut stderr = Vec::new();
        let status = run(["stead", "--no-such-flag"], &mut stdout, &mut stderr);
        assert_eq!(status, ExitStatus::UsageOrRequestError);
        assert!(stdout.is_empty());
        assert!(!stderr.is_empty());
    }

    #[test]
    fn empty_env_flag_is_rejected_with_usage_error_code_2() {
        let mut stdout = Vec::new();
        let mut stderr = Vec::new();
        let status = run(["stead", "--env", ""], &mut stdout, &mut stderr);
        assert_eq!(status, ExitStatus::UsageOrRequestError);
        assert!(stdout.is_empty());
        assert!(!stderr.is_empty());
    }

    #[test]
    fn unknown_remote_env_exits_with_code_2() {
        let mut stdout = Vec::new();
        let mut stderr = Vec::new();
        let status = run(["stead", "--env", "staging"], &mut stdout, &mut stderr);
        assert_eq!(status, ExitStatus::UsageOrRequestError);
        assert!(stdout.is_empty());
        let err = String::from_utf8(stderr).unwrap();
        assert!(err.contains("staging"), "{err}");
    }
}
