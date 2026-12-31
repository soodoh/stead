//! `stead-notifier`: companion executable inside `Stead Notifier.app`.

use std::process::ExitCode;

use stead_notifier::{CliAction, SOCKET_ENV_VAR, app, parse_args};

const USAGE: &str = "usage: stead-notifier [--socket <path>] [--version] [--help]

Companion macOS notification helper bundled inside Stead Notifier.app.";

fn main() -> ExitCode {
    match parse_args(
        std::env::args_os().skip(1),
        std::env::var_os(SOCKET_ENV_VAR),
    ) {
        Ok(CliAction::Version) => {
            println!("stead-notifier {}", env!("CARGO_PKG_VERSION"));
            ExitCode::SUCCESS
        }
        Ok(CliAction::Help) => {
            println!("{USAGE}");
            ExitCode::SUCCESS
        }
        Ok(CliAction::Run(args)) => match app::run(args) {
            Ok(()) => ExitCode::SUCCESS,
            Err(error) => {
                eprintln!("stead-notifier: {error}");
                ExitCode::FAILURE
            }
        },
        Err(error) => {
            eprintln!("stead-notifier: {error}\n{USAGE}");
            ExitCode::from(2)
        }
    }
}
