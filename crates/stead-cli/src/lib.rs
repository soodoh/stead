//! `stead`, the terminal client for Steady. It talks to Steady only over the protocol
//! (ADR 0014).
//!
//! - [`build`]: this binary's build identity (`version` + `git_sha`);
//! - [`cli`]: the clap command tree, global flags, the `thread` commands, output formats and
//!   the frozen exit-code contract;
//! - [`connect`]: local Environment socket resolution, auto-start and restart of Steady,
//!   build-mismatch diagnostics, and per-Environment client state event streams.
#![deny(missing_docs)]

pub mod build;
pub mod cli;
pub mod connect;

use std::ffi::OsString;
use std::io;

pub use cli::{AutoStartPolicy, Cli, ExitStatus};

/// Runs the `stead` binary entrypoint with the given command-line arguments.
pub fn run<I, T>(args: I) -> ExitStatus
where
    I: IntoIterator<Item = T>,
    T: Into<OsString> + Clone,
{
    let mut stdout = io::stdout();
    let mut stderr = io::stderr();
    cli::run(args, &mut stdout, &mut stderr)
}
