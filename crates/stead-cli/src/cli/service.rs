//! `stead service`, which is `steady service`: the user manages Steady from the one binary they
//! use. Like everything here that runs `steady`, it replaces `stead` with it, so that what it
//! says, and how it exits, are its own.

use std::os::unix::process::CommandExt;
use std::process::Command;

use clap::Subcommand;

use super::{Cli, ExitStatus, Failure};
use crate::connect::{ProcessSteadyLauncher, steady_beside_stead};

/// Subcommands of `stead service`. `stead` starts no Steady for them: what they start or stop is
/// up to `steady service`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Subcommand)]
pub enum ServiceCommand {
    /// Write, enable and start the service that runs Steady, or bring it up to date.
    Install,
    /// Stop Steady, leaving Harnesses and Terminals running, and remove the service.
    Uninstall,
    /// Say whether the service is installed and running.
    Status,
}

pub(super) fn run(command: &ServiceCommand, cli: &Cli) -> Result<ExitStatus, Failure> {
    for_this_machine(cli, "stead service")?;
    let action = match command {
        ServiceCommand::Install => "install",
        ServiceCommand::Uninstall => "uninstall",
        ServiceCommand::Status => "status",
    };
    Err(exec_steady(&["service", action]))
}

/// Refuses the flags that mean nothing to `steady`, for the `command` that runs it.
pub(super) fn for_this_machine(cli: &Cli, command: &str) -> Result<(), Failure> {
    if !cli.target_environment().is_local() {
        return Err(Failure::request(format!(
            "`{command}` acts on this machine's Steady, so it takes no --env"
        )));
    }
    if cli.json {
        return Err(Failure::request(format!(
            "`{command}` has no --json output"
        )));
    }
    Ok(())
}

/// Replaces `stead` with the `steady` beside it, or else the one on `PATH`, run with `args`. It
/// returns only why it couldn't.
pub(super) fn exec_steady(args: &[&str]) -> Failure {
    let steady =
        steady_beside_stead().unwrap_or_else(|| ProcessSteadyLauncher::new().resolved_path());
    let error = Command::new(&steady).args(args).exec();
    Failure::request(format!("can't run {}: {error}", steady.display()))
}
