//! Replays whole ACP conversations, one per protocol version, in the format that `replay`
//! describes. They are written by hand after the protocol's documentation, to have every kind
//! of unfinished business open at some point: requests, held commands, streamed text, tool
//! calls, terminals and usage.
//!
//! `transcripts/<name>.events.jsonl` pins the Harness events. After a deliberate change to
//! them, rewrite them with `UPDATE_HARNESS_EVENTS=<name>` and review the diff.

mod replay;

use std::fs;
use std::path::{Path, PathBuf};

use replay::Record;
use serde::Deserialize;
use stead_harness::acp::AcpAdapter;
use stead_harness::event::{Event, EventKind, NativeSessionId};
use stead_harness::launch::HeadlessSession;

const NAMES: [&str; 2] = ["acp-v1", "acp-v2"];

#[derive(Deserialize)]
struct Launch {
    cwd: PathBuf,
    /// The session the process resumes, or `None` when it starts one.
    session_id: Option<NativeSessionId>,
}

fn launch(value: &str) -> AcpAdapter {
    let Launch { cwd, session_id } = serde_json::from_str(value).unwrap();
    let session = match session_id {
        None => HeadlessSession::New { session_id: None },
        Some(session_id) => HeadlessSession::Resume { session_id },
    };
    AcpAdapter::new(cwd, session).unwrap()
}

fn path(name: &str) -> PathBuf {
    let directory = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/transcripts");
    directory.join(format!("{name}.jsonl"))
}

fn records(name: &str) -> Vec<Record> {
    let transcript = fs::read_to_string(path(name)).unwrap();
    // Stead tells the agent its own version.
    replay::records(&transcript.replace("$VERSION", env!("CARGO_PKG_VERSION")))
}

fn events(name: &str) -> Vec<Event> {
    replay::events(&replay::replay(name, &records(name), launch, None))
}

#[test]
fn events_and_wire_bytes_match() {
    for name in NAMES {
        let lines: String = events(name)
            .iter()
            .map(|event| format!("{}\n", serde_json::to_string(event).unwrap()))
            .collect();
        let pinned = path(name).with_extension("events.jsonl");
        if std::env::var("UPDATE_HARNESS_EVENTS").is_ok_and(|update| update == name) {
            fs::write(&pinned, &lines).unwrap();
        }
        let expected =
            fs::read_to_string(&pinned).unwrap_or_else(|err| panic!("{}: {err}", pinned.display()));
        assert_eq!(lines, expected, "{name}");
    }
}

#[test]
fn every_record_boundary_resumes_to_the_same_output() {
    for name in NAMES {
        replay::assert_resumes_anywhere(name, &records(name), launch);
    }
}

/// Stated apart from the pinned events, so that rewriting them can't quietly drop it.
#[test]
fn the_adapter_recognizes_everything_in_the_transcripts() {
    for name in NAMES {
        for event in events(name) {
            assert!(
                !matches!(event.kind, EventKind::Unrecognized { .. }),
                "{name}: {event:?}"
            );
        }
    }
}
