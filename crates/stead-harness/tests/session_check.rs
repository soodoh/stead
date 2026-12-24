//! `examples/session_check.rs`, which this binary includes and runs in a process of its own, so
//! that all it prints on stdout and stderr can be seen.

#[path = "agy_reader/home.rs"]
#[allow(dead_code)]
mod agy_home;
#[path = "../examples/session_check.rs"]
#[allow(dead_code)]
mod example;
#[allow(dead_code)]
mod impl_scan;
#[path = "pi_reader/home.rs"]
#[allow(dead_code)]
mod pi_home;

use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use serde_json::json;

use crate::example::{HARNESSES, Kind};
use crate::impl_scan::implementors;

/// The variable that turns [`the_example`] into a run of the example.
const ARGS: &str = "STEAD_SESSION_CHECK_ARGS";

/// Not a test: the process that [`session_check`] starts.
#[test]
fn the_example() {
    if let Ok(args) = std::env::var(ARGS) {
        let args: Vec<String> = serde_json::from_str(&args).unwrap();
        std::process::exit(i32::from(!example::run(&args)));
    }
}

/// Runs the example, and returns whether it succeeded, its stdout and its stderr.
fn session_check(args: &[&str]) -> (bool, String, String) {
    let output = Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "the_example", "--nocapture", "--quiet"])
        .env(ARGS, serde_json::to_string(args).unwrap())
        .output()
        .unwrap();
    (
        output.status.success(),
        String::from_utf8(output.stdout).unwrap(),
        String::from_utf8(output.stderr).unwrap(),
    )
}

/// The summary of a home, without what the test binary prints before it.
fn summary(harness: &str, home: &Path) -> String {
    let (succeeded, stdout, stderr) = session_check(&[harness, home.to_str().unwrap()]);
    assert!(succeeded, "{stdout}{stderr}");
    let start = stdout.find(&format!("{harness}\n")).expect(&stdout);
    stdout[start..].to_owned()
}

#[test]
fn every_reader_is_accepted() {
    let mut readers = BTreeSet::new();
    let mut growth = BTreeSet::new();
    for harness in HARNESSES {
        let reader = (harness.open)(PathBuf::from("/nowhere"));
        let name = reader.type_name.rsplit("::").next().unwrap().to_owned();
        if matches!(reader.kind, Kind::Growing(_)) {
            growth.insert(name.clone());
        }
        readers.insert(name);
    }

    // `tests/readers.rs` holds its `READERS` to the same scan.
    let [found, found_growth] =
        implementors(["SessionReader", "GrowthCheck"], "tests/session_check.rs");
    assert_eq!(
        readers, found,
        "add each reader to HARNESSES in the example"
    );
    assert_eq!(
        growth, found_growth,
        "open each GrowthCheck with Reader::growing"
    );
}

#[test]
fn a_harness_without_a_home_is_said_so() {
    let dir = tempfile::tempdir().unwrap();
    let missing = dir.path().join("missing");
    for harness in HARNESSES {
        let (succeeded, stdout, stderr) = session_check(&[harness.name, missing.to_str().unwrap()]);
        assert!(succeeded, "{stdout}{stderr}");
        let said = format!("{}: there is no home", harness.name);
        assert!(stdout.contains(&said), "{stdout}");
        assert_eq!(stderr, "");
    }
}

#[test]
fn nothing_from_a_session_is_printed() {
    let dir = tempfile::Builder::new()
        .prefix("zzsecret-home-")
        .tempdir()
        .unwrap();
    let write = |name: &str, lines: &[serde_json::Value]| {
        let path = dir.path().join(pi_home::DIR).join(name);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        let text: String = lines.iter().map(|line| format!("{line}\n")).collect();
        fs::write(&path, text).unwrap();
        pi_home::set_age(&path, pi_home::LONG_AGO);
    };
    let header = |id: &str| {
        json!({
            "type": "session", "version": 3, "id": id,
            "timestamp": "2026-12-20T18:00:00.000Z", "cwd": "/zzsecret/cwd",
        })
    };
    let title = json!({
        "type": "session_info", "id": "zzsecret-title-entry", "parentId": null,
        "timestamp": "2026-12-20T18:00:01.000Z", "name": "zzsecret title",
    });
    // Its last entry reuses the id of its first, so a catch-up from there reads too much.
    write(
        "2026-12-20T18-00-00-000Z_zzsecret-broken.jsonl",
        &[
            header("zzsecret-broken"),
            title,
            pi_home::user("zzsecret-a", None, "zzsecret first"),
            pi_home::answer("zzsecret-b", "zzsecret-a", "zzsecret answer"),
            pi_home::user("zzsecret-a", Some("zzsecret-b"), "<zzsecret> a &amp; b"),
        ],
    );
    write(
        "2026-12-20T18-00-00-000Z_zzsecret-flagged.jsonl",
        &[json!("zzsecret text where the header belongs")],
    );
    write(
        "2026-12-20T18-00-00-000Z_zzsecret-odd.jsonl",
        &[
            header("zzsecret-odd"),
            pi_home::user("zzsecret-c", None, "zzsecret question"),
            pi_home::message(
                "zzsecret-d",
                Some("zzsecret-c"),
                json!({"role": "/zzsecret/role", "content": "zzsecret", "timestamp": 2}),
            ),
        ],
    );

    let (succeeded, stdout, stderr) = session_check(&["pi", dir.path().to_str().unwrap()]);
    assert!(succeeded, "{stdout}{stderr}");
    assert!(
        !format!("{stdout}{stderr}").contains("zzsecret"),
        "{stdout}{stderr}"
    );
    for line in [
        "sessions listed: 3",
        "  flagged: 1\n    can't be decoded: 1",
        "  Turns: 2",
        "Unrecognized events: 1\n    a type that doesn't look like a name: 1",
        "sessions that break a rule: 1",
        "a read from an anchor doesn't give the later events: 1",
        "user messages: 2, 1 with &lt; &gt; or &amp;, 1 starting with a tag",
    ] {
        assert!(stdout.contains(line), "no {line:?} in {stdout}");
    }
}

#[test]
fn an_escaped_subagent_result_is_counted() {
    let home = tempfile::tempdir().unwrap();
    let session = home
        .path()
        .join("session-state/11111111-1111-4111-8111-111111111111");
    fs::create_dir_all(&session).unwrap();
    let record = |id: &str, kind: &str, agent: Option<&str>, data: serde_json::Value| {
        let mut record = json!({
            "type": kind, "id": id, "timestamp": "2026-12-23T07:49:00.000Z", "data": data,
        });
        if let Some(agent) = agent {
            record["agentId"] = json!(agent);
        }
        format!("{record}\n")
    };
    let log = [
        record(
            "e1",
            "user.message",
            None,
            json!({"content": "go", "delivery": "idle"}),
        ),
        record(
            "e2",
            "subagent.started",
            Some("sub"),
            json!({"toolCallId": "call", "agentName": "general-purpose"}),
        ),
        record(
            "e3",
            "assistant.message",
            Some("sub"),
            json!({"messageId": "m3", "content": "a &lt; b", "toolRequests": []}),
        ),
        record(
            "e4",
            "subagent.completed",
            Some("sub"),
            json!({"toolCallId": "call"}),
        ),
    ];
    fs::write(session.join("events.jsonl"), log.concat()).unwrap();

    let summary = summary("copilot", home.path());
    assert!(
        summary.contains("Subagent results: 1, 1 with &lt; &gt; or &amp;, 0 starting with a tag"),
        "{summary}"
    );
}

#[test]
fn a_run_leaves_the_home_as_it_was() {
    let home = agy_home::Home::pinned();
    let before = home.snapshot();
    let summary = summary("agy", home.path());
    assert!(!summary.contains("  read: 0\n"), "{summary}");
    assert_eq!(home.snapshot(), before);
}
