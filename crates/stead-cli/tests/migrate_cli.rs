//! The `stead migrate` command as a process, against a scripted fake Steady.

mod common;

use std::process::{Command, Output};

use common::{FakeSteady, Scratch};
use serde_json::{Value, json};
use stead_cli::build;
use stead_protocol::migration::{
    LeftOutSession, MigrationReport, MigrationSource, MissingContent, T3OverlayReport, T3Problem,
};
use stead_protocol::request::{ErrorCode, Outcome, RequestBody, RequestError, ResponseBody};

struct World {
    steady: FakeSteady,
    scratch: Scratch,
}

impl World {
    fn new(name: &str) -> Self {
        let scratch = Scratch::new(name);
        let steady = FakeSteady::listen(scratch.socket(), build::current());
        Self { steady, scratch }
    }

    fn command(&self, args: &[&str]) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_stead"));
        command
            .args(args)
            .env("STEAD_HOME", self.scratch.home())
            .env_remove("STEAD_THREAD")
            .env_remove("STEAD_PROJECT")
            .current_dir(&self.scratch.root);
        command
    }

    fn stead(&self, args: &[&str]) -> Output {
        self.command(args).output().unwrap()
    }

    fn bodies(&self) -> Vec<RequestBody> {
        self.steady
            .requests()
            .into_iter()
            .map(|req| req.body)
            .collect()
    }
}

fn stdout(output: &Output) -> String {
    String::from_utf8(output.stdout.clone()).unwrap()
}

fn stderr(output: &Output) -> String {
    String::from_utf8_lossy(&output.stderr).into_owned()
}

#[track_caller]
fn assert_exit(output: &Output, code: i32) {
    assert_eq!(
        output.status.code(),
        Some(code),
        "stdout: {}\nstderr: {}",
        stdout(output),
        stderr(output)
    );
}

fn sample_report() -> MigrationReport {
    MigrationReport {
        overlay: T3OverlayReport::Used {
            problems: vec![T3Problem {
                problem: "missing project".to_owned(),
                count: 1,
            }],
        },
        sources: vec![
            MigrationSource {
                harness: "claude".to_owned(),
                home: "/home/me/.claude".to_owned(),
                profile: "claude".to_owned(),
                sessions: 5,
                new_threads: 3,
                new_projects: 2,
                records_appended: 12,
                duplicates_collapsed: 1,
                being_written: 1,
                empty: 0,
                flagged: Vec::new(),
                skipped: vec![LeftOutSession {
                    session_id: "s-skip".to_owned(),
                    reason: "parent missing".to_owned(),
                }],
                missing_content: vec![MissingContent {
                    thread_id: "t3-1".to_owned(),
                    title: "Old thread".to_owned(),
                }],
                failed: None,
            },
            MigrationSource {
                harness: "agy".to_owned(),
                home: "/home/me/.gemini/antigravity-cli".to_owned(),
                profile: "agy".to_owned(),
                sessions: 2,
                new_threads: 1,
                new_projects: 0,
                records_appended: 0,
                duplicates_collapsed: 0,
                being_written: 0,
                empty: 0,
                flagged: vec![LeftOutSession {
                    session_id: "c-flag".to_owned(),
                    reason: "no transcript".to_owned(),
                }],
                skipped: Vec::new(),
                missing_content: Vec::new(),
                failed: None,
            },
        ],
    }
}

#[test]
fn migrate_prints_human_report_and_forwards_flags() {
    let world = World::new("migrate-human");
    world.steady.respond_with(|body, _| match body {
        RequestBody::MigrationRun { dry_run, .. } => {
            Some(Outcome::Result(ResponseBody::MigrationRan {
                dry_run: *dry_run,
                report: sample_report(),
            }))
        }
        _ => None,
    });

    let output = world.stead(&[
        "migrate",
        "--harness",
        "claude",
        "--harness",
        "agy",
        "--dry-run",
    ]);
    assert_exit(&output, 0);
    let out = stdout(&output);
    for expected in [
        "Migration dry run",
        "T3 overlay: used",
        "problem: missing project (1)",
        "claude (claude)  /home/me/.claude",
        "sessions 5 · new threads 3 · new projects 2 · records appended 12 · duplicates collapsed 1 · being written 1 · empty 0",
        "skipped (1):",
        "s-skip: parent missing",
        "missing content (1):",
        "t3-1: Old thread",
        "agy (agy)  /home/me/.gemini/antigravity-cli",
        "flagged (1):",
        "c-flag: no transcript",
        "Total: sessions 7 · new threads 4 · new projects 2 · records appended 12 · duplicates collapsed 1 · flagged 1",
    ] {
        assert!(out.contains(expected), "missing {expected:?} in:\n{out}");
    }
    assert_eq!(
        world.bodies(),
        vec![RequestBody::MigrationRun {
            harnesses: vec!["claude".to_owned(), "agy".to_owned()],
            t3_overlay: true,
            dry_run: true,
        }]
    );
}

#[test]
fn migrate_json_and_no_t3_and_comma_harnesses() {
    let world = World::new("migrate-json");
    world.steady.respond_with(|body, _| match body {
        RequestBody::MigrationRun { dry_run, .. } => {
            Some(Outcome::Result(ResponseBody::MigrationRan {
                dry_run: *dry_run,
                report: sample_report(),
            }))
        }
        _ => None,
    });

    let output = world.stead(&["migrate", "--harness", "claude,pi", "--no-t3", "--json"]);
    assert_exit(&output, 0);
    let parsed: Value = serde_json::from_str(&stdout(&output)).unwrap();
    assert_eq!(parsed["dry_run"], json!(false));
    assert_eq!(parsed["report"]["sources"][0]["sessions"], json!(5));
    assert_eq!(parsed["report"]["sources"][0]["new_projects"], json!(2));
    assert_eq!(
        world.bodies(),
        vec![RequestBody::MigrationRun {
            harnesses: vec!["claude".to_owned(), "pi".to_owned()],
            t3_overlay: false,
            dry_run: false,
        }]
    );
}

#[test]
fn migrate_rejects_unknown_harness_and_surfaces_steady_errors() {
    let world = World::new("migrate-err");
    let invalid = world.stead(&["migrate", "--harness", "bogus"]);
    assert_exit(&invalid, 2);
    assert!(stderr(&invalid).contains("bogus"));

    world.steady.respond_with(|body, _| match body {
        RequestBody::MigrationRun { .. } => Some(Outcome::Error(RequestError::new(
            ErrorCode::MigrationStopped,
            "Steady is stopping",
        ))),
        _ => None,
    });
    let stopped = world.stead(&["migrate"]);
    assert_exit(&stopped, 2);
    assert!(stderr(&stopped).contains("Steady is stopping"));
}

#[test]
fn migrate_quiet_prints_nothing_on_success() {
    let world = World::new("migrate-quiet");
    world.steady.respond_with(|body, _| match body {
        RequestBody::MigrationRun { dry_run, .. } => {
            Some(Outcome::Result(ResponseBody::MigrationRan {
                dry_run: *dry_run,
                report: sample_report(),
            }))
        }
        _ => None,
    });

    let output = world.stead(&["migrate", "--quiet"]);
    assert_exit(&output, 0);
    assert_eq!(stdout(&output), "");
    assert_eq!(stderr(&output), "");
}
