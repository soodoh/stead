//! Golden JSON for `migration_run`, with its response and errors.

use std::fmt::Debug;

use serde::Serialize;
use serde::de::DeserializeOwned;
use serde_json::{Value, json};
use stead_protocol::migration::{
    LeftOutSession, MigrationReport, MigrationSource, MissingContent, T3OverlayReport, T3Problem,
};
use stead_protocol::request::{ErrorCode, RequestBody, ResponseBody};

/// Asserts that `value` is exactly `golden` on the wire, both ways.
#[track_caller]
fn assert_golden<T: Serialize + DeserializeOwned + PartialEq + Debug>(value: T, golden: Value) {
    assert_eq!(serde_json::to_value(&value).unwrap(), golden);
    assert_eq!(serde_json::from_value::<T>(golden).unwrap(), value);
}

#[test]
fn migration_run_matches_the_wire_and_mutates_even_as_a_dry_run() {
    let all = RequestBody::MigrationRun {
        harnesses: Vec::new(),
        t3_overlay: false,
        dry_run: false,
    };
    assert!(all.mutates());
    assert_golden(all, json!({ "type": "migration_run", "t3_overlay": false }));

    let some = RequestBody::MigrationRun {
        harnesses: vec!["claude".to_owned(), "agy".to_owned()],
        t3_overlay: true,
        dry_run: true,
    };
    assert!(some.mutates());
    assert_golden(
        some,
        json!({
            "type": "migration_run",
            "harnesses": ["claude", "agy"],
            "t3_overlay": true,
            "dry_run": true,
        }),
    );
}

#[test]
fn a_migration_report_has_every_source() {
    let left_out = |session_id: &str, reason: &str| LeftOutSession {
        session_id: session_id.to_owned(),
        reason: reason.to_owned(),
    };
    assert_golden(
        ResponseBody::MigrationRan {
            dry_run: true,
            report: MigrationReport {
                overlay: T3OverlayReport::Used {
                    problems: vec![T3Problem {
                        problem: "a thread's Project is missing".to_owned(),
                        count: 2,
                    }],
                },
                sources: vec![
                    MigrationSource {
                        harness: "agy".to_owned(),
                        home: "/home/me/.gemini/antigravity-cli".to_owned(),
                        profile: "agy".to_owned(),
                        sessions: 12,
                        new_threads: 3,
                        new_projects: 2,
                        records_appended: 40,
                        duplicates_collapsed: 1,
                        being_written: 2,
                        empty: 5,
                        flagged: vec![left_out("c1", "it has no transcript")],
                        skipped: vec![left_out("c2", "its parent session is gone")],
                        missing_content: vec![MissingContent {
                            thread_id: "t3-thread".to_owned(),
                            title: "Fix the build".to_owned(),
                        }],
                        failed: None,
                    },
                    MigrationSource {
                        harness: "opencode".to_owned(),
                        home: "/home/me/.local/share/opencode".to_owned(),
                        profile: "opencode".to_owned(),
                        sessions: 0,
                        new_threads: 0,
                        new_projects: 0,
                        records_appended: 0,
                        duplicates_collapsed: 0,
                        being_written: 0,
                        empty: 0,
                        flagged: Vec::new(),
                        skipped: Vec::new(),
                        missing_content: Vec::new(),
                        failed: Some("cannot read opencode.db".to_owned()),
                    },
                ],
            },
        },
        json!({
            "type": "migration_ran",
            "dry_run": true,
            "report": {
                "overlay": {
                    "type": "used",
                    "problems": [{ "problem": "a thread's Project is missing", "count": 2 }],
                },
                "sources": [
                    {
                        "harness": "agy",
                        "home": "/home/me/.gemini/antigravity-cli",
                        "profile": "agy",
                        "sessions": 12,
                        "new_threads": 3,
                        "new_projects": 2,
                        "records_appended": 40,
                        "duplicates_collapsed": 1,
                        "being_written": 2,
                        "empty": 5,
                        "flagged": [{ "session_id": "c1", "reason": "it has no transcript" }],
                        "skipped": [
                            { "session_id": "c2", "reason": "its parent session is gone" },
                        ],
                        "missing_content": [
                            { "thread_id": "t3-thread", "title": "Fix the build" },
                        ],
                    },
                    {
                        "harness": "opencode",
                        "home": "/home/me/.local/share/opencode",
                        "profile": "opencode",
                        "sessions": 0,
                        "new_threads": 0,
                        "new_projects": 0,
                        "records_appended": 0,
                        "duplicates_collapsed": 0,
                        "being_written": 0,
                        "empty": 0,
                        "failed": "cannot read opencode.db",
                    },
                ],
            },
        }),
    );
}

#[test]
fn an_overlay_that_was_not_used_says_so() {
    assert_golden(T3OverlayReport::NotFound, json!({ "type": "not_found" }));
    assert_golden(
        T3OverlayReport::Used {
            problems: Vec::new(),
        },
        json!({ "type": "used" }),
    );
    assert_golden(
        T3OverlayReport::Skipped {
            reason: "T3's store has schema version 9".to_owned(),
        },
        json!({ "type": "skipped", "reason": "T3's store has schema version 9" }),
    );
}

#[test]
fn migration_errors_match_the_wire() {
    assert_golden(ErrorCode::UnknownHarness, json!("unknown_harness"));
    assert_golden(ErrorCode::MigrationStopped, json!("migration_stopped"));
}
