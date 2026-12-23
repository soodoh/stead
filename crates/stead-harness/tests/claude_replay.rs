//! Replays the recorded Claude transcripts in `fixtures/claude/<version>/` through the
//! adapter's public API. `cargo xtask record-harness claude <scenario>` records them, and
//! [`replay`] describes their format.

mod replay;

use serde::Deserialize;
use stead_harness::adapter::Adapter;
use stead_harness::capabilities::VersionCheck;
use stead_harness::claude::ClaudeAdapter;
use stead_harness::command::ContentBlock;
use stead_harness::event::{EventKind, NativeSessionId, ToolCallStatus, TurnOutcome};

use replay::{Fixtures, Record, assistant_text, echoes_by_turn, outcomes};

const SCENARIOS: [&str; 5] = ["interrupt", "resume", "slash_command", "steer", "streaming"];

#[derive(Deserialize)]
struct Launch {
    session_id: NativeSessionId,
    /// Whether the process resumed the session rather than starting it.
    resume: bool,
}

type Transcript = replay::Transcript<Launch>;

fn fixtures() -> Fixtures {
    Fixtures::of("claude")
}

fn transcripts() -> Vec<Transcript> {
    fixtures().transcripts()
}

fn launch(launch: &Launch) -> ClaudeAdapter {
    ClaudeAdapter::new(launch.session_id.clone())
}

#[test]
fn every_version_records_every_scenario() {
    fixtures().assert_every_version_has(&SCENARIOS);
}

#[test]
fn recorded_events_and_wire_bytes_match() {
    replay::assert_pinned_events(transcripts(), launch);
}

#[test]
fn every_record_boundary_resumes_to_the_same_output() {
    replay::assert_every_cut_resumes(&transcripts(), launch);
}

/// What each scenario exists to show, stated apart from the pinned events so that a
/// re-recording can't quietly drop it.
#[test]
fn each_scenario_shows_what_it_was_recorded_for() {
    for transcript in transcripts() {
        let name = &transcript.name;
        let events = replay::replayed_events(&transcript, launch);
        let has = |matches: fn(&EventKind) -> bool| events.iter().any(|e| matches(&e.kind));

        for event in &events {
            match &event.kind {
                EventKind::Unrecognized { wire_type, .. } => {
                    panic!("{name}: unrecognized {wire_type:?}")
                }
                EventKind::SessionStarted {
                    harness_version, ..
                } => assert_eq!(
                    harness_version.as_ref(),
                    Some(&transcript.version),
                    "{name}"
                ),
                _ => {}
            }
            // A `claude_uuid` anchor names a line Claude wrote.
            if let Some(anchor) = &event.anchor {
                let uuid = format!("\"uuid\":\"{}\"", anchor.value);
                let written = transcript.records.iter().any(|record| {
                    matches!(record, Record::Stdout(line)
                        if String::from_utf8_lossy(line).contains(&uuid))
                });
                assert!(written, "{name}: no line has anchor {}", anchor.value);
            }
        }
        assert_eq!(
            ClaudeAdapter::new(NativeSessionId::new("unused"))
                .tested_versions()
                .check_str(&transcript.version),
            VersionCheck::Tested,
            "{name}"
        );

        match transcript.scenario.as_str() {
            "streaming" => {
                assert!(
                    has(|k| matches!(k, EventKind::ReasoningDelta { .. })),
                    "{name}"
                );
                assert!(
                    has(|k| matches!(k, EventKind::ToolCallStarted { tool_name, .. }
                        if tool_name == "Read")),
                    "{name}"
                );
                assert!(
                    has(|k| matches!(
                        k,
                        EventKind::ToolCallFinished {
                            status: ToolCallStatus::Completed,
                            ..
                        }
                    )),
                    "{name}"
                );
                assert!(!assistant_text(&events).is_empty(), "{name}");
                assert_eq!(outcomes(&events), [TurnOutcome::Completed], "{name}");
            }
            "interrupt" => {
                assert!(!assistant_text(&events).is_empty(), "{name}");
                assert_eq!(
                    outcomes(&events),
                    [TurnOutcome::Interrupted, TurnOutcome::Completed],
                    "{name}"
                );
            }
            "resume" => {
                let launches: Vec<&Launch> = transcript
                    .records
                    .iter()
                    .filter_map(|record| match record {
                        Record::Launch(launch) => Some(launch),
                        _ => None,
                    })
                    .collect();
                let [first, second] = launches.as_slice() else {
                    panic!("{name}: expected two processes");
                };
                assert!(!first.resume && second.resume, "{name}");
                assert_eq!(first.session_id, second.session_id, "{name}");
                assert_eq!(
                    outcomes(&events),
                    [TurnOutcome::Completed, TurnOutcome::Completed],
                    "{name}"
                );
                // Only the resumed process is asked for the word the first one was told.
                let second = events
                    .iter()
                    .rposition(|e| matches!(e.kind, EventKind::SessionStarted { .. }))
                    .unwrap();
                let reply = assistant_text(&events[second..]).to_lowercase();
                assert!(reply.contains("heron"), "{name}: {reply:?}");
            }
            "slash_command" => {
                // Claude ran the slash command itself, rather than sending its text to the model.
                let ran_as_a_command = events.iter().any(|e| {
                    matches!(&e.kind, EventKind::UserMessage { content, .. }
                        if matches!(content.as_slice(), [ContentBlock::Text { text }]
                            if text.starts_with("<command-name>/context</command-name>")))
                });
                assert!(ran_as_a_command, "{name}");
                assert_eq!(echoes_by_turn(&events), [["cmd-1"], ["cmd-2"]], "{name}");
                assert_eq!(
                    outcomes(&events),
                    [TurnOutcome::Completed, TurnOutcome::Completed],
                    "{name}"
                );
            }
            "steer" => {
                // One Turn takes both the prompt and the message sent while it ran.
                assert_eq!(echoes_by_turn(&events), [["cmd-1", "cmd-2"]], "{name}");
                assert_eq!(outcomes(&events), [TurnOutcome::Completed], "{name}");
                let tool_done = events
                    .iter()
                    .position(|e| matches!(e.kind, EventKind::ToolCallFinished { .. }))
                    .unwrap();
                let steered = events
                    .iter()
                    .rposition(|e| matches!(e.kind, EventKind::UserMessage { .. }))
                    .unwrap();
                assert!(tool_done < steered, "{name}");
                // Only the second message asks for this word.
                let reply = assistant_text(&events[steered..]).to_lowercase();
                assert!(reply.contains("heron"), "{name}: {reply:?}");
            }
            other => panic!("unknown scenario {other}"),
        }
    }
}
