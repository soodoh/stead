//! Runs the T3 store reader on this machine's T3 store and prints only counts and schema
//! problems, to find real-world quirks the synthetic fixture misses:
//!
//! ```sh
//! cargo run -p stead-daemon --example t3_store_check
//! ```
//!
//! Set `T3CODE_HOME` for a T3 home other than `~/.t3`. Add each quirk it turns up to
//! `tests/fixtures/t3` as a made-up case, never as a copy of the real row.

use std::process::ExitCode;

use stead_daemon::t3_store::{self, Location};

fn main() -> ExitCode {
    let Some(location) = Location::local() else {
        eprintln!("HOME is not set");
        return ExitCode::FAILURE;
    };
    match t3_store::read(&location) {
        Ok(found) => {
            print!("{}", found.summary());
            ExitCode::SUCCESS
        }
        Err(error) => {
            eprintln!("T3 store: could not be read: {error}");
            ExitCode::FAILURE
        }
    }
}
