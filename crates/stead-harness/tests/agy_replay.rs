//! Replays recorded `agy acp` 1.6.4 conversations through [`AgyAdapter`] in the format that
//! [`replay`] describes.

#[allow(dead_code)] // `replay` also checks coverage helpers that recorded ACP suites omit.
mod replay;

use std::fs;
use std::path::{Path, PathBuf};

use serde::Deserialize;
use stead_harness::agy::AgyAdapter;
use stead_harness::event::{Anchor, EventKind, NativeSessionId};
use stead_harness::launch::HeadlessSession;

use replay::Writes;

#[derive(Deserialize)]
struct Launch {
    cwd: PathBuf,
    /// The session the process resumes, or `None` when it starts one.
    #[serde(default)]
    session_id: Option<NativeSessionId>,
    /// The parent session to fork from, when launching a native Fork.
    #[serde(default)]
    fork_from: Option<NativeSessionId>,
    /// Optional anchor for a Fork (rejected by `AgyAdapter`).
    #[serde(default)]
    fork_at: Option<Anchor>,
}

type Transcript = replay::Transcript<Launch>;

fn transcripts() -> Vec<Transcript> {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("fixtures/agy");
    let mut versions: Vec<_> = fs::read_dir(&root)
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .filter(|path| path.is_dir())
        .collect();
    versions.sort();
    let mut transcripts = Vec::new();
    for dir in versions {
        let version = dir.file_name().unwrap().to_str().unwrap();
        let mut files: Vec<_> = fs::read_dir(&dir)
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .filter(|path| {
                path.file_name()
                    .and_then(|name| name.to_str())
                    .is_some_and(|name| {
                        name.ends_with(".jsonl") && !name.ends_with(".events.jsonl")
                    })
            })
            .collect();
        files.sort();
        for path in files {
            let scenario = path
                .file_name()
                .unwrap()
                .to_str()
                .unwrap()
                .strip_suffix(".jsonl")
                .unwrap()
                .to_owned();
            let text = fs::read_to_string(&path)
                .unwrap()
                .replace("$VERSION", env!("CARGO_PKG_VERSION"));
            transcripts.push(Transcript::new(version, &scenario, path, &text));
        }
    }
    assert!(
        transcripts.iter().any(|t| t.version == "1.6.4"),
        "expected recorded agy 1.6.4 fixtures"
    );
    transcripts
}

fn launch(launch: &Launch) -> AgyAdapter {
    let session = match (&launch.fork_from, &launch.session_id) {
        (Some(parent_session_id), _) => HeadlessSession::Fork {
            parent_session_id: parent_session_id.clone(),
            at: launch.fork_at.clone(),
            session_id: None,
        },
        (None, None) => HeadlessSession::New { session_id: None },
        (None, Some(session_id)) => HeadlessSession::Resume {
            session_id: session_id.clone(),
        },
    };
    AgyAdapter::new(&launch.cwd, session).unwrap()
}

#[test]
fn events_and_wire_bytes_match() {
    replay::assert_pinned_events(transcripts(), launch, Writes::MayBeSilent);
}

#[test]
fn every_record_boundary_resumes_to_the_same_output() {
    replay::assert_every_cut_resumes(&transcripts(), launch, Writes::MayBeSilent);
}

/// Stated apart from the pinned events, so that rewriting them can't quietly drop it.
#[test]
fn the_adapter_recognizes_everything_in_the_transcripts() {
    for transcript in transcripts() {
        for event in replay::replayed_events(&transcript, launch, Writes::MayBeSilent) {
            assert!(
                !matches!(event.kind, EventKind::Unrecognized { .. }),
                "{}: {event:?}",
                transcript.name
            );
        }
    }
}

#[test]
fn recorded_streaming_and_approvals_verify_usage_and_permissions() {
    use stead_harness::event::{ToolCallStatus, TurnOutcome};

    for transcript in transcripts() {
        if transcript.version != "1.6.4" {
            continue;
        }
        let name = &transcript.name;
        let events = replay::replayed_events(&transcript, launch, Writes::MayBeSilent);
        assert!(
            events.iter().any(|e| matches!(
                &e.kind,
                EventKind::SessionStarted { harness_version, .. }
                    if harness_version.as_deref() == Some("1.6.4")
            )),
            "{name}: missing SessionStarted 1.6.4"
        );
        match transcript.scenario.as_str() {
            "streaming" => {
                assert_eq!(
                    replay::outcomes(&events),
                    [TurnOutcome::Completed, TurnOutcome::Completed],
                    "{name}"
                );
                let usages: Vec<(u64, u64)> = events
                    .iter()
                    .filter_map(|e| match e.kind {
                        EventKind::TurnUsage {
                            input_tokens,
                            output_tokens,
                            ..
                        } => Some((input_tokens, output_tokens)),
                        _ => None,
                    })
                    .collect();
                assert_eq!(usages, [(300, 10), (300, 5)], "{name}");
                assert!(
                    events
                        .iter()
                        .any(|e| matches!(e.kind, EventKind::ApprovalRequested { .. })),
                    "{name}"
                );
            }
            "approvals" => {
                let asked = events
                    .iter()
                    .filter(|e| matches!(e.kind, EventKind::ApprovalRequested { .. }))
                    .count();
                assert_eq!(asked, 2, "{name}");
                let statuses: Vec<ToolCallStatus> = events
                    .iter()
                    .filter_map(|e| match e.kind {
                        EventKind::ToolCallFinished { status, .. } => Some(status),
                        _ => None,
                    })
                    .collect();
                assert_eq!(
                    statuses,
                    [ToolCallStatus::Completed, ToolCallStatus::Failed],
                    "{name}"
                );
            }
            _ => {}
        }
    }
}
