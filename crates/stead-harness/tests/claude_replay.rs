//! Replays the recorded Claude transcripts in `fixtures/claude/<version>/` through the
//! adapter's public API. `cargo xtask record-harness claude <scenario>` records them, in the
//! format that `replay` describes.
//!
//! `<scenario>.events.jsonl` beside it pins the Harness events. After a deliberate change to
//! them, rewrite it with `UPDATE_HARNESS_EVENTS=<version>/<scenario>` and review the diff.

mod replay;

use std::fs;
use std::path::{Path, PathBuf};

use replay::Record;
use serde::Deserialize;
use stead_harness::adapter::Adapter;
use stead_harness::capabilities::VersionCheck;
use stead_harness::claude::ClaudeAdapter;
use stead_harness::command::ContentBlock;
use stead_harness::event::{Event, EventKind, NativeSessionId, ToolCallStatus, TurnOutcome};

const SCENARIOS: [&str; 5] = ["interrupt", "resume", "slash_command", "steer", "streaming"];

#[derive(Deserialize)]
struct Launch {
    session_id: NativeSessionId,
    /// Whether the process resumed the session rather than starting it.
    resume: bool,
}

struct Transcript {
    /// `<version>/<scenario>`.
    name: String,
    version: String,
    scenario: String,
    path: PathBuf,
    records: Vec<Record>,
}

fn fixtures() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("fixtures/claude")
}

fn versions() -> Vec<String> {
    let mut versions: Vec<String> = fs::read_dir(fixtures())
        .unwrap()
        .map(|entry| entry.unwrap().file_name().into_string().unwrap())
        .collect();
    versions.sort();
    assert!(!versions.is_empty(), "no recorded Claude version");
    versions
}

fn transcript_path(version: &str, scenario: &str) -> PathBuf {
    fixtures().join(version).join(format!("{scenario}.jsonl"))
}

/// The scenarios recorded for a version, from its files, so that none goes unchecked. A
/// version being recorded may not have them all yet, which
/// [`every_version_records_every_scenario`] reports on its own.
fn scenarios(version: &str) -> Vec<String> {
    let mut scenarios: Vec<String> = fs::read_dir(fixtures().join(version))
        .unwrap()
        .filter_map(|entry| {
            let name = entry.unwrap().file_name().into_string().unwrap();
            let scenario = name.strip_suffix(".jsonl")?;
            (!scenario.ends_with(".events")).then(|| scenario.to_owned())
        })
        .collect();
    scenarios.sort();
    scenarios
}

/// Every recorded transcript.
fn transcripts() -> Vec<Transcript> {
    let mut transcripts = Vec::new();
    for version in versions() {
        for scenario in scenarios(&version) {
            let path = transcript_path(&version, &scenario);
            let text = fs::read_to_string(&path).unwrap();
            transcripts.push(Transcript {
                name: format!("{version}/{scenario}"),
                version: version.clone(),
                scenario,
                path,
                records: replay::records(&text),
            });
        }
    }
    transcripts
}

fn launch(value: &str) -> ClaudeAdapter {
    let launch: Launch = serde_json::from_str(value).unwrap();
    ClaudeAdapter::new(launch.session_id)
}

/// What the adapter reports in a replay of the transcript.
fn replayed_events(transcript: &Transcript) -> Vec<Event> {
    replay::events(&replay::replay(
        &transcript.name,
        &transcript.records,
        launch,
        None,
    ))
}

#[test]
fn every_version_records_every_scenario() {
    for version in versions() {
        for scenario in SCENARIOS {
            let path = transcript_path(&version, scenario);
            assert!(path.exists(), "missing {}", path.display());
        }
    }
}

fn event_lines(transcript: &Transcript) -> String {
    replayed_events(transcript)
        .iter()
        .map(|event| format!("{}\n", serde_json::to_string(event).unwrap()))
        .collect()
}

#[test]
fn recorded_events_and_wire_bytes_match() {
    let mut transcripts = transcripts();
    // Rewriting one transcript's events leaves the others alone, stale or not.
    if let Ok(name) = std::env::var("UPDATE_HARNESS_EVENTS") {
        transcripts.retain(|transcript| transcript.name == name);
        let [transcript] = transcripts.as_slice() else {
            panic!("no transcript {name:?}");
        };
        let pinned = transcript.path.with_extension("events.jsonl");
        fs::write(pinned, event_lines(transcript)).unwrap();
    }
    for transcript in &transcripts {
        let pinned = transcript.path.with_extension("events.jsonl");
        let expected =
            fs::read_to_string(&pinned).unwrap_or_else(|err| panic!("{}: {err}", pinned.display()));
        assert_eq!(event_lines(transcript), expected, "{}", transcript.name);
    }
}

#[test]
fn every_record_boundary_resumes_to_the_same_output() {
    for transcript in transcripts() {
        replay::assert_resumes_anywhere(&transcript.name, &transcript.records, launch);
    }
}

fn assistant_text(events: &[Event]) -> String {
    events
        .iter()
        .filter_map(|event| match &event.kind {
            EventKind::AssistantTextDelta { delta, .. } => Some(delta.as_str()),
            _ => None,
        })
        .collect()
}

fn outcomes(events: &[Event]) -> Vec<TurnOutcome> {
    events
        .iter()
        .filter_map(|event| match &event.kind {
            EventKind::TurnFinished { outcome } => Some(outcome.clone()),
            _ => None,
        })
        .collect()
}

/// The commands whose echo is in each finished Turn.
fn echoes_by_turn(events: &[Event]) -> Vec<Vec<&str>> {
    let mut turns = Vec::new();
    let mut open = Vec::new();
    for event in events {
        match &event.kind {
            EventKind::UserMessage {
                command_id: Some(id),
                ..
            } => open.push(id.as_str()),
            EventKind::TurnFinished { .. } => turns.push(std::mem::take(&mut open)),
            _ => {}
        }
    }
    turns
}

/// What each scenario exists to show, stated apart from the pinned events so that a
/// re-recording can't quietly drop it.
#[test]
fn each_scenario_shows_what_it_was_recorded_for() {
    for transcript in transcripts() {
        let name = &transcript.name;
        let events = replayed_events(&transcript);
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
                let launches: Vec<Launch> = transcript
                    .records
                    .iter()
                    .filter_map(|record| match record {
                        Record::Launch(launch) => Some(serde_json::from_str(launch).unwrap()),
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
