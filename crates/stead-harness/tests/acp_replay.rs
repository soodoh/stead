//! Replays ACP conversations in the format that [`replay`] describes:
//!
//! - hand-written protocol transcripts `tests/transcripts/acp-v1.jsonl` (`v1/conversation`) and
//!   `tests/transcripts/acp-v2.jsonl` (`v2/conversation`);
//! - recorded reference-agent transcripts under `fixtures/pi-acp/<version>/<scenario>.jsonl`
//!   (`pi-acp/<version>/<scenario>`) and `fixtures/claude-agent-acp/<version>/<scenario>.jsonl`
//!   (`claude-agent-acp/<version>/<scenario>`).

#[allow(dead_code)] // It also reads recorded transcripts, which these aren't.
mod replay;

use std::fs;
use std::path::{Path, PathBuf};

use serde::Deserialize;
use stead_harness::acp::AcpAdapter;
use stead_harness::capabilities::AccessLevel;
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
    /// Optional anchor for a cursor-based Fork.
    #[serde(default)]
    fork_at: Option<Anchor>,
    /// Optional initial access level passed to [`AcpAdapter::with_access_level`].
    #[serde(default)]
    access_level: Option<AccessLevel>,
}

type Transcript = replay::Transcript<Launch>;

fn transcripts() -> Vec<Transcript> {
    let manifest = Path::new(env!("CARGO_MANIFEST_DIR"));
    let directory = manifest.join("tests/transcripts");
    let hand_written = |version: &str| {
        let path = directory.join(format!("acp-{version}.jsonl"));
        let text = fs::read_to_string(&path).unwrap();
        // Stead tells the agent its own version.
        let text = text.replace("$VERSION", env!("CARGO_PKG_VERSION"));
        Transcript::new(version, "conversation", path, &text)
    };
    let mut all = vec![hand_written("v1"), hand_written("v2")];
    for harness in ["pi-acp", "claude-agent-acp"] {
        let root = manifest.join("fixtures").join(harness);
        if !root.exists() {
            continue;
        }
        let mut versions: Vec<_> = fs::read_dir(&root)
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .filter(|path| path.is_dir())
            .collect();
        versions.sort();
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
                all.push(Transcript::new(
                    &format!("{harness}/{version}"),
                    &scenario,
                    path,
                    &text,
                ));
            }
        }
    }
    all
}

fn launch(launch: &Launch) -> AcpAdapter {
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
    let adapter = AcpAdapter::new(&launch.cwd, session).unwrap();
    match launch.access_level {
        Some(level) => adapter.with_access_level(level),
        None => adapter,
    }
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

/// Checks the behavior each recorded reference-agent scenario exists to prove, apart from the
/// pinned `.events.jsonl` snapshots.
#[test]
fn each_recorded_scenario_shows_what_it_was_recorded_for() {
    use stead_harness::event::{SubagentOutcome, SwitchCause, ToolCallStatus, TurnOutcome};

    for transcript in transcripts() {
        if !transcript.version.contains('/') {
            continue;
        }
        let name = &transcript.name;
        let events = replay::replayed_events(&transcript, launch, Writes::MayBeSilent);
        let usages: Vec<(u64, u64, u64, u64)> = events
            .iter()
            .filter_map(|e| match &e.kind {
                EventKind::TurnUsage {
                    input_tokens,
                    cache_read_tokens,
                    cache_write_tokens,
                    output_tokens,
                    ..
                } => Some((
                    *input_tokens,
                    *cache_read_tokens,
                    *cache_write_tokens,
                    *output_tokens,
                )),
                _ => None,
            })
            .collect();
        let tool_statuses: Vec<ToolCallStatus> = events
            .iter()
            .filter_map(|e| match e.kind {
                EventKind::ToolCallFinished { status, .. } => Some(status),
                _ => None,
            })
            .collect();
        let expected_version = transcript.version.rsplit('/').next().unwrap();
        assert!(
            events.iter().any(|e| matches!(
                &e.kind,
                EventKind::SessionStarted { harness_version, .. }
                    if harness_version.as_deref() == Some(expected_version)
            )),
            "{name}: missing SessionStarted with version {expected_version}"
        );

        match name.as_str() {
            "pi-acp/0.0.36/streaming" => {
                assert_eq!(
                    replay::outcomes(&events),
                    [TurnOutcome::Completed, TurnOutcome::Completed],
                    "{name}"
                );
                assert!(
                    events
                        .iter()
                        .any(|e| matches!(e.kind, EventKind::ReasoningDelta { .. })),
                    "{name}"
                );
                assert_eq!(tool_statuses, [ToolCallStatus::Completed], "{name}");
                assert!(
                    events
                        .iter()
                        .any(|e| matches!(e.kind, EventKind::ContextUsage { .. })),
                    "{name}"
                );
            }
            "pi-acp/0.0.36/resume" => {
                assert_eq!(
                    replay::outcomes(&events),
                    [TurnOutcome::Completed, TurnOutcome::Completed],
                    "{name}"
                );
                assert!(replay::assistant_text(&events).contains("heron"), "{name}");
            }
            "claude-agent-acp/0.120.1/streaming" => {
                assert_eq!(
                    replay::outcomes(&events),
                    [TurnOutcome::Completed, TurnOutcome::Completed],
                    "{name}"
                );
                assert!(
                    events
                        .iter()
                        .any(|e| matches!(e.kind, EventKind::ReasoningDelta { .. })),
                    "{name}"
                );
                assert_eq!(tool_statuses, [ToolCallStatus::Completed], "{name}");
                // Each Turn's usage counts only its own calls, not running session totals.
                assert_eq!(usages, [(300, 120, 15, 27), (300, 120, 0, 20)], "{name}");
            }
            "claude-agent-acp/0.120.1/approvals" => {
                let asked = events
                    .iter()
                    .filter(|e| matches!(e.kind, EventKind::ApprovalRequested { .. }))
                    .count();
                assert_eq!(asked, 2, "{name}");
                assert_eq!(
                    tool_statuses,
                    [ToolCallStatus::Completed, ToolCallStatus::Failed],
                    "{name}"
                );
                assert_eq!(
                    replay::outcomes(&events),
                    [TurnOutcome::Completed],
                    "{name}"
                );
            }
            "claude-agent-acp/0.120.1/subagents" => {
                let subagent = events
                    .iter()
                    .find_map(|e| match &e.kind {
                        EventKind::SubagentStarted { subagent, .. } => Some(subagent.clone()),
                        _ => None,
                    })
                    .unwrap_or_else(|| panic!("{name}: no SubagentStarted"));
                assert!(
                    events.iter().any(|e| {
                        e.scope.as_ref() == Some(&subagent)
                            && matches!(&e.kind, EventKind::AssistantTextDelta { delta, .. } if delta == "49")
                    }),
                    "{name}: missing scoped subagent text"
                );
                assert!(
                    events.iter().any(|e| matches!(
                        &e.kind,
                        EventKind::SubagentFinished { subagent: done, outcome: SubagentOutcome::Completed, .. }
                            if done == &subagent
                    )),
                    "{name}: missing SubagentFinished"
                );
                assert_eq!(usages, [(280, 90, 0, 21)], "{name}");
            }
            "claude-agent-acp/0.120.1/fork_and_rewind" => {
                assert_eq!(
                    replay::outcomes(&events),
                    [
                        TurnOutcome::Completed,
                        TurnOutcome::Completed,
                        TurnOutcome::Completed,
                        TurnOutcome::Completed,
                    ],
                    "{name}"
                );
                assert!(
                    !events
                        .iter()
                        .any(|e| matches!(e.kind, EventKind::Notice { .. })),
                    "{name}: unexpected Notice during rewind/fork"
                );
                assert!(
                    transcript.records.iter().any(|record| matches!(
                        record,
                        replay::Record::Stdin(line)
                            if String::from_utf8_lossy(line).contains(r#""method":"session/rewind""#)
                    )),
                    "{name}: missing session/rewind request on wire"
                );
                assert!(
                    events.iter().any(|e| matches!(
                        e.kind,
                        EventKind::SessionSwitched {
                            cause: SwitchCause::Fork,
                            ..
                        }
                    )),
                    "{name}: missing Fork switch"
                );
            }
            other => panic!("unhandled recorded ACP scenario {other}"),
        }
    }
}
