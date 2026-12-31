//! Process-level integration tests for the `stead` binary: help and frozen exit codes,
//! no-auto-start guarantees, `STEAD_HOME` isolation, sibling/PATH `steady` resolution,
//! and build-mismatch exit code 3.

mod common;

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use clap::CommandFactory;
use common::{FakeSteady, Scratch, write_script};
use stead_cli::{Cli, build};
use stead_protocol::handshake::Build;
use stead_protocol::request::{Outcome, RequestBody, ResponseBody};

fn copy_stead_to(dir: &Path) -> PathBuf {
    fs::create_dir_all(dir).unwrap();
    let dest = dir.join("stead");
    fs::copy(env!("CARGO_BIN_EXE_stead"), &dest).unwrap();
    dest
}

/// A fake Steady of `build` on the socket at `path`, which has no Threads to list.
fn steady_without_threads(path: PathBuf, build: Build) -> FakeSteady {
    let steady = FakeSteady::listen(path, build);
    let threads = Vec::new();
    steady.respond(
        RequestBody::ThreadList,
        Outcome::Result(ResponseBody::ThreadList { threads }),
    );
    steady
}

#[test]
fn help_documents_global_flags_and_exit_codes() {
    let output = Command::new(env!("CARGO_BIN_EXE_stead"))
        .arg("--help")
        .output()
        .expect("run stead --help");
    assert_eq!(output.status.code(), Some(0));
    let stdout = String::from_utf8(output.stdout).unwrap();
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
        assert!(
            stdout.contains(expected),
            "missing {expected:?} in:\n{stdout}"
        );
    }
}

#[test]
fn help_ends_with_for_agents_section_and_every_named_command_exists() {
    let output = Command::new(env!("CARGO_BIN_EXE_stead"))
        .arg("--help")
        .output()
        .expect("run stead --help");
    assert_eq!(output.status.code(), Some(0));
    let stdout = String::from_utf8(output.stdout).unwrap();
    let expected_section = "\
For agents:
  Use `--json` for machine-readable output (JSON lines with `--follow`). Exit codes: 0 ok, 1 negative answer, 2 usage or request error, 3 version mismatch, 4 Steady unreachable.
  Read and change settings with `stead config get` and `stead config set` (`--device` for this Device's `config.toml`), and Thread options with `stead thread options`.
  A Thread command without `--thread` acts on `$STEAD_THREAD`, your own Thread, so a bare `stead thread stop` stops the agent that ran it.
";
    assert!(
        stdout.ends_with(expected_section),
        "expected help to end with For agents section:\n{stdout}"
    );

    let root = Cli::command();
    let mut named_commands = Vec::new();
    let mut rest = expected_section;
    while let Some(start) = rest.find('`') {
        let after = &rest[start + 1..];
        let end = after.find('`').expect("closing backtick");
        let span = &after[..end];
        if let Some(sub) = span.strip_prefix("stead ") {
            named_commands.push(sub.split_whitespace().collect::<Vec<_>>());
        }
        rest = &after[end + 1..];
    }
    assert!(!named_commands.is_empty());
    for words in named_commands {
        let mut cmd = &root;
        for word in &words {
            cmd = cmd.find_subcommand(word).unwrap_or_else(|| {
                panic!(
                    "command `stead {}` named in For agents does not exist",
                    words.join(" ")
                )
            });
        }
    }
}

#[test]
fn version_and_usage_errors_never_start_steady() {
    let scratch = Scratch::new("cli-no-start");
    let bin_dir = scratch.root.join("bin");
    let stead = copy_stead_to(&bin_dir);
    let marker = scratch.root.join("steady-was-started");
    write_script(
        &bin_dir.join("steady"),
        &format!("#!/bin/sh\ntouch '{}'\nexit 1\n", marker.display()),
    );

    let version = Command::new(&stead)
        .arg("--version")
        .env("STEAD_HOME", scratch.home())
        .output()
        .unwrap();
    assert_eq!(version.status.code(), Some(0));
    assert_eq!(
        String::from_utf8(version.stdout).unwrap(),
        format!("stead {}\n", env!("CARGO_PKG_VERSION"))
    );
    assert!(!marker.exists(), "--version must never start steady");

    let bad_flag = Command::new(&stead)
        .arg("--not-a-flag")
        .env("STEAD_HOME", scratch.home())
        .output()
        .unwrap();
    assert_eq!(bad_flag.status.code(), Some(2));
    assert!(!marker.exists(), "usage errors must never start steady");

    // The TUI has nowhere to go.
    let piped = Command::new(&stead)
        .env("STEAD_HOME", scratch.home())
        .output()
        .unwrap();
    assert_eq!(piped.status.code(), Some(2));
    let stderr = String::from_utf8_lossy(&piped.stderr);
    assert!(stderr.contains("needs a terminal"), "{stderr}");
    assert!(piped.stdout.is_empty());
    assert!(!marker.exists(), "without a terminal nothing starts steady");
}

#[test]
fn stead_home_isolates_socket_resolution_from_xdg_and_tmpdir() {
    let scratch = Scratch::new("cli-stead-home");
    let xdg_runtime = scratch.root.join("xdg-runtime");
    let tmpdir = scratch.root.join("tmp");
    fs::create_dir_all(&xdg_runtime).unwrap();
    fs::create_dir_all(&tmpdir).unwrap();

    let steady = steady_without_threads(scratch.socket(), build::current());

    let output = Command::new(env!("CARGO_BIN_EXE_stead"))
        .args(["thread", "list"])
        .env("STEAD_HOME", scratch.home())
        .env("XDG_RUNTIME_DIR", &xdg_runtime)
        .env("TMPDIR", &tmpdir)
        .output()
        .unwrap();
    assert_eq!(
        output.status.code(),
        Some(0),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        fs::read_dir(&xdg_runtime).unwrap().next().is_none(),
        "XDG_RUNTIME_DIR must stay untouched when STEAD_HOME is set"
    );
    assert!(
        fs::read_dir(&tmpdir).unwrap().next().is_none(),
        "TMPDIR must stay untouched when STEAD_HOME is set"
    );
    drop(steady);
}

#[test]
fn binary_resolves_xdg_runtime_dir_and_tmpdir_fallback_when_stead_home_unset() {
    // 1. XDG_RUNTIME_DIR wins over TMPDIR when STEAD_HOME is unset.
    let scratch = Scratch::new("cli-xdg");
    let xdg_runtime = scratch.root.join("xdg");
    let tmpdir = scratch.root.join("tmp");
    fs::create_dir_all(&tmpdir).unwrap();
    let xdg_socket = xdg_runtime.join("stead/steady.sock");
    let steady = steady_without_threads(xdg_socket, build::current());

    let output = Command::new(env!("CARGO_BIN_EXE_stead"))
        .args(["thread", "list"])
        .env_remove("STEAD_HOME")
        .env("XDG_RUNTIME_DIR", &xdg_runtime)
        .env("TMPDIR", &tmpdir)
        .output()
        .unwrap();
    assert_eq!(
        output.status.code(),
        Some(0),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    drop(steady);

    // 2. TMPDIR fallback when both STEAD_HOME and XDG_RUNTIME_DIR are unset.
    let scratch = Scratch::new("cli-tmpdir");
    let tmpdir = scratch.root.join("t");
    let uid = String::from_utf8(
        Command::new("id")
            .arg("-u")
            .output()
            .expect("run id -u")
            .stdout,
    )
    .unwrap()
    .trim()
    .to_owned();
    let tmp_socket = tmpdir.join(format!("stead-{uid}/steady.sock"));
    let steady = steady_without_threads(tmp_socket, build::current());

    let output = Command::new(env!("CARGO_BIN_EXE_stead"))
        .args(["thread", "list"])
        .env_remove("STEAD_HOME")
        .env_remove("XDG_RUNTIME_DIR")
        .env("TMPDIR", &tmpdir)
        .output()
        .unwrap();
    assert_eq!(
        output.status.code(),
        Some(0),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    drop(steady);
}

#[test]
fn binary_prefers_sibling_steady_and_reports_path_and_stderr_on_failure() {
    let scratch = Scratch::new("cli-sibling");
    let bin_dir = scratch.root.join("bin");
    let path_dir = scratch.root.join("path");
    let stead = copy_stead_to(&bin_dir);

    let sibling_steady = bin_dir.join("steady");
    write_script(
        &sibling_steady,
        "#!/bin/sh\necho 'sibling steady refused to start' >&2\nexit 1\n",
    );
    write_script(
        &path_dir.join("steady"),
        "#!/bin/sh\necho 'path steady should not run' >&2\nexit 1\n",
    );

    let output = Command::new(&stead)
        .args(["thread", "list"])
        .env("STEAD_HOME", scratch.home())
        .env("PATH", &path_dir)
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(4));
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains(&sibling_steady.display().to_string()),
        "{stderr}"
    );
    assert!(
        stderr.contains("sibling steady refused to start"),
        "{stderr}"
    );
}

#[test]
fn binary_falls_back_to_path_when_no_sibling_steady_exists() {
    let scratch = Scratch::new("cli-path-fallback");
    let bin_dir = scratch.root.join("bin");
    let path_dir = scratch.root.join("path");
    let stead = copy_stead_to(&bin_dir);

    let path_steady = path_dir.join("steady");
    write_script(
        &path_steady,
        "#!/bin/sh\necho 'path steady saw STEAD_HOME='\"$STEAD_HOME\" >&2\nexit 1\n",
    );

    let output = Command::new(&stead)
        .args(["thread", "list"])
        .env("STEAD_HOME", scratch.home())
        .env("PATH", &path_dir)
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(4));
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains(&path_steady.display().to_string()),
        "{stderr}"
    );
    assert!(
        stderr.contains(&format!("STEAD_HOME={}", scratch.home().display())),
        "{stderr}"
    );
}

#[test]
fn binary_exits_3_on_build_mismatch_upgrade_and_same_version_diff_build() {
    // 1. Steady runs a higher version -> upgrade stead message + exit 3.
    let scratch = Scratch::new("cli-mismatch-upgrade");
    let newer_steady = FakeSteady::listen(
        scratch.socket(),
        Build {
            version: "99.0.0".to_owned(),
            git_sha: "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa".to_owned(),
        },
    );
    let output = Command::new(env!("CARGO_BIN_EXE_stead"))
        .args(["thread", "list"])
        .env("STEAD_HOME", scratch.home())
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(3));
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.starts_with("upgrade stead: Steady runs 99.0.0 (aaaaaaaa), this stead is "),
        "{stderr}"
    );
    drop(newer_steady);

    // 2. Steady runs the same version with a different git_sha -> `stead steady restart` + exit 3.
    let scratch = Scratch::new("cli-mismatch-same");
    let current = build::current();
    let other_sha = if current.git_sha.starts_with('a') {
        "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb"
    } else {
        "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"
    };
    let diff_build_steady = FakeSteady::listen(
        scratch.socket(),
        Build {
            version: current.version,
            git_sha: other_sha.to_owned(),
        },
    );
    let output = Command::new(env!("CARGO_BIN_EXE_stead"))
        .args(["thread", "list"])
        .env("STEAD_HOME", scratch.home())
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(3));
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("stead steady restart"), "{stderr}");
    drop(diff_build_steady);
}
