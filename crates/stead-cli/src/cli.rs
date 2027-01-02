//! The `stead` command-line interface: global flags, command tree and frozen exit codes.

mod config;
mod doctor;
mod link;
mod migrate;
mod needs;
mod output;
mod project;
mod secret;
mod service;
mod steady;
mod stop;
mod terminal;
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
pub use migrate::{MIGRATION_HARNESSES, MigrateArgs};
pub use needs::NeedsCommand;
pub use project::{ProjectCommand, ProjectTarget, ProjectTrustArg};
pub use secret::SecretCommand;
pub use service::ServiceCommand;
use stead_protocol::Ulid;
pub use steady::SteadyCommand;
pub use stop::StopArgs;
pub use terminal::TerminalCommand;
pub use thread::{AccessLevelArg, OriginArg, PlanModeArg, SearchKindArg, Target, ThreadCommand};

macro_rules! exit_codes_help {
    () => {
        "\
Exit codes:
  0  ok
  1  negative answer (for example, `stead busy` when idle, or an incomplete Turn)
  2  usage or request error
  3  version mismatch
  4  Steady unreachable"
    };
}

macro_rules! for_agents_help {
    () => {
        "\
For agents:
  Use `--json` for machine-readable output (JSON lines with `--follow`). Exit codes: 0 ok, 1 negative answer, 2 usage or request error, 3 version mismatch, 4 Steady unreachable.
  Read and change settings with `stead config get` and `stead config set` (`--device` for this Device's `config.toml`), and Thread options with `stead thread options`.
  A Thread command without `--thread` acts on `$STEAD_THREAD`, your own Thread, so a bare `stead thread stop` stops the agent that ran it."
    };
}

/// Frozen exit-code contract documented in `stead --help`.
///
/// Changing any code's meaning or adding a new one is a breaking change to the CLI.
pub const EXIT_CODES_HELP: &str = exit_codes_help!();

/// Agent-facing guidance appended at the end of `stead --help`.
pub const FOR_AGENTS_HELP: &str = for_agents_help!();

/// Environment variable Steady sets to the caller's Project id.
pub(super) const PROJECT_VARIABLE: &str = "STEAD_PROJECT";

const AFTER_HELP: &str = concat!(exit_codes_help!(), "\n\n", for_agents_help!());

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
    after_help = AFTER_HELP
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
    /// Manage Threads: create, list, message, control, inspect and search.
    #[command(subcommand)]
    Thread(ThreadCommand),
    /// Open, list, restart and close the Terminals that the user sees in a Thread.
    #[command(subcommand)]
    Terminal(TerminalCommand),
    /// Manage Projects: list, add, clone, rename, move, remove, delete and trust.
    #[command(subcommand)]
    Project(ProjectCommand),
    /// List and answer Needs you items.
    #[command(subcommand)]
    Needs(NeedsCommand),
    /// Bring existing Harness sessions on this machine into Stead as Threads.
    Migrate(MigrateArgs),
    /// Open the full-screen welcome wizard for the local Environment.
    Welcome,
    /// Read, change, edit or print the schema of settings.
    Config(ConfigArgs),
    /// Manage secrets in Steady's secret store.
    #[command(subcommand)]
    Secret(SecretCommand),
    /// Check this Device's setup, and what Steady says is wrong with its own.
    Doctor,
    /// Run Steady as a systemd or launchd service of this machine, with `steady service`.
    #[command(subcommand)]
    Service(ServiceCommand),
    /// Stop this machine's Steady, with `steady stop`.
    Stop(StopArgs),
    /// Manage the running Steady.
    #[command(subcommand)]
    Steady(SteadyCommand),
}

impl Cli {
    /// The Environment selected by `--env`, defaulting to [`EnvironmentName::Local`].
    pub fn target_environment(&self) -> EnvironmentName {
        EnvironmentName::from_flag(self.env.as_deref())
    }

    /// Whether this invocation may auto-start the local Steady.
    pub fn auto_start_policy(&self) -> AutoStartPolicy {
        match self.command {
            Some(Command::Doctor | Command::Service(_) | Command::Stop(_) | Command::Steady(_)) => {
                AutoStartPolicy::NoAutoStart
            }
            _ => AutoStartPolicy::AutoStart,
        }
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
        return finish(config::run_device(args, cli, stdout), stderr);
    }

    // What runs `steady`, or talks to it in its own way, never connects as other commands do.
    match &cli.command {
        Some(Command::Service(command)) => {
            return finish(service::run(command, cli), stderr);
        }
        Some(Command::Stop(args)) => {
            return finish(stop::run(args, cli), stderr);
        }
        Some(Command::Steady(command)) => {
            let done = steady::run(command, cli, &local_config.socket_path, stdout);
            return finish(done, stderr);
        }
        _ => {}
    }

    let target = cli.target_environment();
    if !target.is_local() {
        return finish(Err(unknown_environment(&target)), stderr);
    }

    // Checked first, so that a script's mistake doesn't start Steady.
    let opens_tui = cli.command.is_none() || matches!(cli.command, Some(Command::Welcome));
    if opens_tui && !(io::stdin().is_terminal() && io::stdout().is_terminal()) {
        let _ = writeln!(
            stderr,
            "stead: the TUI needs a terminal; `stead --help` lists the commands that don't"
        );
        return ExitStatus::UsageOrRequestError;
    }

    if !cli.auto_start_policy().allows_auto_start() {
        local_config.auto_start = AutoStartPolicy::NoAutoStart;
    }
    if let Some(Command::Doctor) = cli.command {
        return finish(doctor::run(cli, local_config, stdout), stderr);
    }
    if cli.command.is_none() {
        local_config = local_config.with_notification_clicks();
    }
    finish(connect_and_run(cli, local_config, stdout), stderr)
}

/// Why nothing can be done with the Environment that `--env` names.
fn unknown_environment(target: &EnvironmentName) -> Failure {
    Failure::request(format!(
        "unknown environment '{target}' (remote environments are not configured)"
    ))
}

fn finish(result: Result<ExitStatus, Failure>, stderr: &mut impl Write) -> ExitStatus {
    match result {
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
        return run_tui(&connections, environment_id, false);
    };
    if matches!(command, Command::Welcome) {
        return run_tui(&connections, environment_id, true);
    }
    let client = connections
        .local()
        .expect("connect_local connects the local Environment");
    let mut link = Link::new(client, timeout);
    match command {
        Command::Thread(command) => thread::run(command, cli, &mut link, stdout),
        Command::Terminal(command) => terminal::run(command, cli, &mut link, stdout),
        Command::Project(command) => project::run(command, cli, &mut link, stdout),
        Command::Needs(command) => needs::run(command, cli, &mut link, stdout),
        Command::Migrate(args) => migrate::run(args, cli, &mut link, stdout),
        Command::Config(args) => config::run_env(args, cli, &mut link, stdout),
        Command::Secret(command) => secret::run(command, cli, &mut link, stdout),
        Command::Welcome
        | Command::Doctor
        | Command::Service(_)
        | Command::Stop(_)
        | Command::Steady(_) => {
            unreachable!("run_parsed handles these without this connection")
        }
    }
}

/// Runs the TUI for the current directory until the user quits.
fn run_tui(
    connections: &Connections,
    environment_id: Ulid,
    force_welcome: bool,
) -> Result<ExitStatus, Failure> {
    let cwd = thread::absolute(".")?;
    let exit = tui::run(connections, environment_id, cwd, force_welcome)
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
