//! `stead`, the terminal client. It talks to Steady only over the protocol (ADR 0014).

use std::process::ExitCode;

fn main() -> ExitCode {
    stead_cli::run(std::env::args_os()).into()
}
