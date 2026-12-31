//! Repository tasks, run as `cargo xtask <task>`.

mod deps;
mod gen_ts;
mod notifier_app;
mod record;
mod record_codex;
mod record_copilot;
mod record_opencode;
mod scripted_model;
mod scrub;
mod update_prices;

use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode};

const USAGE: &str = "usage: cargo xtask <check-deps | gen-ts [--check] | notifier-app [...] | record-harness <harness> <scenario> | update-prices>";

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    let result = match args.as_slice() {
        ["check-deps"] => check_deps(),
        ["gen-ts"] => gen_ts::write(&root().join(gen_ts::OUTPUT)),
        ["gen-ts", "--check"] => gen_ts::check(&root().join(gen_ts::OUTPUT)),
        ["notifier-app", rest @ ..] => notifier_app::run(&root(), rest),
        ["record-harness", harness, scenario] => record::run(&root(), harness, scenario),
        ["update-prices"] => update_prices::run(&root().join(update_prices::OUTPUT)),
        _ => Err(USAGE.to_owned()),
    };
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(message) => {
            eprintln!("{message}");
            ExitCode::FAILURE
        }
    }
}

fn root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("xtask lives in the workspace root")
        .to_path_buf()
}

fn check_deps() -> Result<(), String> {
    let cargo = std::env::var("CARGO").unwrap_or_else(|_| "cargo".to_owned());
    let output = Command::new(cargo)
        .args(["metadata", "--no-deps", "--format-version", "1", "--locked"])
        .current_dir(root())
        .output()
        .map_err(|err| format!("cargo metadata: {err}"))?;
    if !output.status.success() {
        return Err(format!(
            "cargo metadata failed:\n{}",
            String::from_utf8_lossy(&output.stderr)
        ));
    }
    let metadata =
        serde_json::from_slice(&output.stdout).map_err(|err| format!("cargo metadata: {err}"))?;
    let found = deps::violations(&metadata);
    if found.is_empty() {
        println!("Workspace dependencies follow ADR 0014.");
        return Ok(());
    }
    Err(format!(
        "Workspace dependencies break ADR 0014:\n  {}",
        found.join("\n  ")
    ))
}
