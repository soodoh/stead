//! Repository tasks, run as `cargo xtask <task>`.

mod deps;
mod gen_ts;
mod harness_contract;
mod notifier_app;
mod record;
mod record_acp;
mod record_agy;
mod record_codex;
mod record_copilot;
mod record_opencode;
mod record_pi;
mod scripted_model;
mod scrub;
mod update_prices;

use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode};

const USAGE: &str = "usage: cargo xtask <check-deps | gen-ts [--check] | harness-contract [--harness <name>] | notifier-app [...] | record-harness [--bin <path>] <harness> <scenario> | update-prices>";

#[derive(Debug, PartialEq, Eq)]
struct RecordArgs<'a> {
    harness: &'a str,
    scenario: &'a str,
    bin: Option<&'a Path>,
}

fn parse_record_args<'a>(args: &[&'a str]) -> Result<RecordArgs<'a>, String> {
    let mut bin = None;
    let mut positional = Vec::new();
    let mut iter = args.iter().copied();
    while let Some(arg) = iter.next() {
        match arg {
            "--bin" => {
                if bin.is_some() {
                    return Err(format!("duplicate option `--bin`\n{USAGE}"));
                }
                let value = iter
                    .next()
                    .filter(|s| !s.is_empty())
                    .ok_or_else(|| format!("--bin requires a path\n{USAGE}"))?;
                bin = Some(Path::new(value));
            }
            flag if flag.starts_with('-') => {
                return Err(format!("unknown option `{flag}`\n{USAGE}"));
            }
            value => positional.push(value),
        }
    }
    match positional.as_slice() {
        [harness, scenario] => Ok(RecordArgs {
            harness,
            scenario,
            bin,
        }),
        _ => Err(USAGE.to_owned()),
    }
}

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    let result = match args.as_slice() {
        ["check-deps"] => check_deps(),
        ["gen-ts"] => gen_ts::write(&root().join(gen_ts::OUTPUT)),
        ["gen-ts", "--check"] => gen_ts::check(&root().join(gen_ts::OUTPUT)),
        ["harness-contract", rest @ ..] => harness_contract::run(rest),
        ["notifier-app", rest @ ..] => notifier_app::run(&root(), rest),
        ["record-harness", rest @ ..] => parse_record_args(rest)
            .and_then(|args| record::run(&root(), args.harness, args.scenario, args.bin)),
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

#[cfg(test)]
mod tests {
    use std::path::Path;

    use super::{RecordArgs, USAGE, parse_record_args};

    #[test]
    fn parse_record_args_accepts_optional_bin_and_rejects_bad_usage() {
        assert_eq!(
            parse_record_args(&["claude", "streaming"]),
            Ok(RecordArgs {
                harness: "claude",
                scenario: "streaming",
                bin: None,
            })
        );
        assert_eq!(
            parse_record_args(&["--bin", "/opt/claude/2.1.348", "claude", "streaming"]),
            Ok(RecordArgs {
                harness: "claude",
                scenario: "streaming",
                bin: Some(Path::new("/opt/claude/2.1.348")),
            })
        );
        assert_eq!(
            parse_record_args(&["claude", "streaming", "--bin", "./bin/claude"]),
            Ok(RecordArgs {
                harness: "claude",
                scenario: "streaming",
                bin: Some(Path::new("./bin/claude")),
            })
        );

        for invalid in [
            &[][..],
            &["claude"][..],
            &["claude", "streaming", "extra"][..],
            &["--bin"][..],
            &["--bin", "", "claude", "streaming"][..],
            &["--bin", "claude", "streaming"][..],
            &["--bin", "/a", "--bin", "/b", "claude", "streaming"][..],
            &["--unknown", "claude", "streaming"][..],
        ] {
            let err = parse_record_args(invalid).unwrap_err();
            assert!(err.contains(USAGE), "{invalid:?}: {err}");
        }
    }
}
