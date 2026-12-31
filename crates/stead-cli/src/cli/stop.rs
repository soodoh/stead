//! `stead stop`, which is `steady stop`. With `--all` it asks first, since that ends every
//! running Harness and Terminal.

use std::io::{self, IsTerminal, Write};

use clap::Args;

use super::service::{exec_steady, for_this_machine};
use super::{Cli, ExitStatus, Failure};

/// The arguments of `stead stop`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Args)]
pub struct StopArgs {
    /// Stop every running Harness and Terminal too.
    #[arg(long)]
    pub all: bool,
    /// Don't ask before `--all` stops them.
    #[arg(long, requires = "all")]
    pub yes: bool,
}

pub(super) fn run(
    args: &StopArgs,
    cli: &Cli,
    stderr: &mut impl Write,
) -> Result<ExitStatus, Failure> {
    for_this_machine(cli, "stead stop")?;
    if args.all && !args.yes {
        confirm(stderr)?;
    }
    let all = args.all.then_some("--all");
    let args: Vec<&str> = std::iter::once("stop").chain(all).collect();
    Err(exec_steady(&args))
}

/// Returns once the user has agreed to stop everything.
fn confirm(stderr: &mut impl Write) -> Result<(), Failure> {
    if !io::stdin().is_terminal() {
        return Err(Failure::request(
            "refusing to stop every running Harness and Terminal without --yes",
        ));
    }
    let question = "Stop Steady, and every running Harness and Terminal with it? [y/N] ";
    write!(stderr, "{question}")
        .and_then(|()| stderr.flush())
        .map_err(|error| Failure::output(&error))?;
    let mut answer = String::new();
    io::stdin()
        .read_line(&mut answer)
        .map_err(|error| Failure::request(format!("can't read the answer: {error}")))?;
    if matches!(answer.trim(), "y" | "Y" | "yes") {
        return Ok(());
    }
    Err(Failure {
        status: ExitStatus::NegativeAnswer,
        message: Some("stead: nothing was stopped".to_owned()),
    })
}
