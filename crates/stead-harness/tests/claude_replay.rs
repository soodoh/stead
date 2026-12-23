//! Replays the recorded Claude transcripts in `fixtures/claude/<version>/` through the
//! adapter's public API. `cargo xtask record-harness claude <scenario>` records them.
//!
//! A transcript has one record per line:
//!
//! - `{"launch":…}`: a new Claude process, which starts or resumes a session;
//! - `{"command":…}`: a command from Steady;
//! - `{"stdin":…}`: a line the adapter wrote;
//! - `{"stdout":…}`: a line Claude wrote;
//! - `{"eof":true}`: the end of Claude's stdout.
//!
//! `<scenario>.events.jsonl` beside it pins the Harness events. After a deliberate change to
//! them, rewrite it with `UPDATE_HARNESS_EVENTS=<version>/<scenario>` and review the diff.

use std::collections::VecDeque;
use std::fs;
use std::path::{Path, PathBuf};

use serde::Deserialize;
use stead_harness::adapter::{Adapter, AdapterOutput, OutputStream, StateBlob};
use stead_harness::capabilities::{AccessLevel, VersionCheck};
use stead_harness::claude::ClaudeAdapter;
use stead_harness::command::{Command, ContentBlock};
use stead_harness::event::{
    Event, EventKind, NativeSessionId, PlanContent, ToolCallStatus, TurnOutcome,
};

const SCENARIOS: [&str; 14] = [
    "approvals",
    "attachments",
    "compact",
    "goal",
    "interrupt",
    "plan_mode",
    "questions",
    "resume",
    "settings",
    "slash_command",
    "steer",
    "steer_priority",
    "streaming",
    "withdrawn",
];

#[derive(Deserialize)]
struct Launch {
    session_id: NativeSessionId,
    /// Whether the process resumed the session rather than starting it.
    resume: bool,
}

enum Record {
    Launch(Launch),
    Command(Command),
    /// The exact bytes of the line, newline included.
    Stdin(Vec<u8>),
    Stdout(Vec<u8>),
    Eof,
}

/// Reads a record without reserializing what it holds, so the bytes stay as recorded.
fn record(line: &str) -> Record {
    let (kind, value) = line
        .strip_prefix("{\"")
        .and_then(|rest| rest.strip_suffix('}'))
        .and_then(|rest| rest.split_once("\":"))
        .unwrap_or_else(|| panic!("not a record: {line}"));
    let bytes = || format!("{value}\n").into_bytes();
    match kind {
        "launch" => Record::Launch(serde_json::from_str(value).unwrap()),
        "command" => Record::Command(serde_json::from_str(value).unwrap()),
        "stdin" => Record::Stdin(bytes()),
        "stdout" => Record::Stdout(bytes()),
        "eof" => Record::Eof,
        other => panic!("unknown record {other:?}"),
    }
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
                records: text.lines().map(record).collect(),
            });
        }
    }
    transcripts
}

/// Where a replay saves the adapter's state and carries on from the saved copy.
#[derive(Debug, Clone, Copy)]
enum Cut {
    /// After this record, with its outputs drained, as when Steady commits.
    After(usize),
    /// Halfway through this record's line, as when a read ends there.
    Inside(usize),
}

fn save_and_restore(adapter: &mut ClaudeAdapter) {
    let bytes = adapter.save_state().unwrap().to_bytes().unwrap();
    *adapter = ClaudeAdapter::restore_state(&StateBlob::from_bytes(&bytes).unwrap()).unwrap();
}

/// Replays a transcript, asserting that the adapter writes exactly the recorded stdin bytes,
/// each at its place, and returns everything it put out.
fn replay(transcript: &Transcript, cut: Option<Cut>) -> Vec<AdapterOutput> {
    let context = format!("{} cut {cut:?}", transcript.name);
    let mut adapter: Option<ClaudeAdapter> = None;
    let mut outputs = Vec::new();
    // Writes the transcript hasn't shown yet, with the command each should name.
    let mut unwritten = VecDeque::new();
    let mut command_id = None;
    for (number, record) in transcript.records.iter().enumerate() {
        let context = format!("{context}, record {}", number + 1);
        if let Record::Stdin(recorded) = record {
            let write = unwritten
                .pop_front()
                .unwrap_or_else(|| panic!("{context}: the adapter wrote nothing"));
            let AdapterOutput::WriteBytes(write) = write else {
                unreachable!("only writes are queued");
            };
            assert_eq!(
                String::from_utf8_lossy(&write.bytes),
                String::from_utf8_lossy(recorded),
                "{context}"
            );
            assert_eq!(write.command_id, command_id.take(), "{context}");
        } else {
            assert!(unwritten.is_empty(), "{context}: unrecorded {unwritten:?}");
            match record {
                Record::Launch(launch) => {
                    adapter = Some(ClaudeAdapter::new(launch.session_id.clone()));
                }
                Record::Command(command) => {
                    command_id = Some(command.id.clone());
                    adapter.as_mut().unwrap().handle_command(command.clone());
                }
                Record::Stdout(line) => {
                    let adapter = adapter.as_mut().unwrap();
                    let half = match cut {
                        Some(Cut::Inside(at)) if at == number => line.len() / 2,
                        _ => 0,
                    };
                    if half > 0 {
                        adapter.feed_output(OutputStream::Stdout, &line[..half]);
                        save_and_restore(adapter);
                    }
                    adapter.feed_output(OutputStream::Stdout, &line[half..]);
                }
                Record::Eof => adapter
                    .as_mut()
                    .unwrap()
                    .finish_output(OutputStream::Stdout),
                Record::Stdin(_) => unreachable!("handled above"),
            }
            let drained = adapter.as_mut().unwrap().drain_outputs();
            unwritten.extend(
                drained
                    .iter()
                    .filter(|output| matches!(output, AdapterOutput::WriteBytes(_)))
                    .cloned(),
            );
            outputs.extend(drained);
        }
        if matches!(cut, Some(Cut::After(at)) if at == number) {
            save_and_restore(adapter.as_mut().unwrap());
        }
    }
    assert!(unwritten.is_empty(), "{context}: unrecorded {unwritten:?}");
    outputs
}

fn events(outputs: &[AdapterOutput]) -> Vec<Event> {
    outputs
        .iter()
        .filter_map(|output| match output {
            AdapterOutput::Event { event } => Some(event.clone()),
            _ => None,
        })
        .collect()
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
    events(&replay(transcript, None))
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
        let uninterrupted = replay(&transcript, None);
        for (number, record) in transcript.records.iter().enumerate() {
            let mut cuts = vec![Cut::After(number)];
            if matches!(record, Record::Stdout(_)) {
                cuts.push(Cut::Inside(number));
            }
            for cut in cuts {
                assert_eq!(
                    replay(&transcript, Some(cut)),
                    uninterrupted,
                    "{} cut {cut:?}",
                    transcript.name
                );
            }
        }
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

/// How many approvals and questions the user was asked, none of which Claude took back.
fn asked(events: &[Event]) -> usize {
    events
        .iter()
        .filter(|event| match event.kind {
            EventKind::RequestWithdrawn { .. } => panic!("a request was withdrawn"),
            EventKind::ApprovalRequested { .. } | EventKind::QuestionAsked { .. } => true,
            _ => false,
        })
        .count()
}

/// Each access level and plan mode reported, in order.
fn modes(events: &[Event]) -> Vec<(Option<AccessLevel>, bool)> {
    events
        .iter()
        .filter_map(|event| match event.kind {
            EventKind::ModeChanged {
                access_level,
                plan_mode,
            } => Some((access_level, plan_mode)),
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
        let events = events(&replay(&transcript, None));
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
            "steer" | "steer_priority" => {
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
            "approvals" => {
                // The user allowed the first two commands and denied the third.
                let results: Vec<ToolCallStatus> = events
                    .iter()
                    .filter_map(|e| match e.kind {
                        EventKind::ToolCallFinished { status, .. } => Some(status),
                        _ => None,
                    })
                    .collect();
                let (done, failed) = (ToolCallStatus::Completed, ToolCallStatus::Failed);
                assert_eq!(results, [done, done, failed], "{name}");
                assert_eq!(asked(&events), 3, "{name}");
                assert_eq!(modes(&events), [(Some(AccessLevel::Supervised), false)]);
            }
            "withdrawn" => {
                let requests: Vec<(&str, &str)> = events
                    .iter()
                    .filter_map(|e| match &e.kind {
                        EventKind::ApprovalRequested { request_id, .. } => {
                            Some(("asked", request_id.as_str()))
                        }
                        EventKind::RequestWithdrawn { request_id } => {
                            Some(("withdrawn", request_id.as_str()))
                        }
                        _ => None,
                    })
                    .collect();
                let [("asked", asked), ("withdrawn", withdrawn)] = requests.as_slice() else {
                    panic!("{name}: {requests:?}");
                };
                assert_eq!(asked, withdrawn, "{name}");
                assert_eq!(
                    outcomes(&events),
                    [TurnOutcome::Interrupted, TurnOutcome::Completed],
                    "{name}"
                );
            }
            "questions" => {
                assert_eq!(asked(&events), 2, "{name}");
                let reply = assistant_text(&events).to_lowercase();
                for answer in ["blue", "apple", "kumquat", "heron"] {
                    assert!(reply.contains(answer), "{name}: no {answer} in {reply:?}");
                }
                // The message sent instead of the second answer is part of the same Turn.
                assert_eq!(
                    echoes_by_turn(&events),
                    [vec!["cmd-1"], vec!["cmd-3", "cmd-5"]],
                    "{name}"
                );
            }
            "plan_mode" => {
                let plans: Vec<&str> = events
                    .iter()
                    .filter_map(|e| match &e.kind {
                        EventKind::PlanUpdated {
                            plan: PlanContent::Markdown { text },
                        } => Some(text.as_str()),
                        _ => None,
                    })
                    .collect();
                let [first, second] = plans.as_slice() else {
                    panic!("{name}: expected two plans, got {plans:?}");
                };
                assert!(first.contains("hello.txt"), "{name}: {first:?}");
                assert!(second.contains("heron.txt"), "{name}: {second:?}");
                // It was launched accepting edits, and the level set while planning applies.
                assert_eq!(
                    modes(&events),
                    [
                        (Some(AccessLevel::AutoAcceptEdits), false),
                        (Some(AccessLevel::Supervised), true),
                        (Some(AccessLevel::Supervised), false),
                    ],
                    "{name}"
                );
                assert_eq!(asked(&events), 3, "{name}");
            }
            "settings" => {
                let models: Vec<(&str, Option<&str>)> = events
                    .iter()
                    .filter_map(|e| match &e.kind {
                        EventKind::ModelChanged { model, effort } => {
                            Some((model.as_str(), effort.as_deref()))
                        }
                        _ => None,
                    })
                    .collect();
                let [low, unknown, sonnet] = models.as_slice() else {
                    panic!("{name}: expected three changes, got {models:?}");
                };
                assert_eq!(low.1, Some("low"), "{name}");
                assert_eq!(
                    unknown, low,
                    "{name}: Claude took an effort it doesn't know"
                );
                assert!(low.0.contains("haiku"), "{name}: {low:?}");
                assert!(sonnet.0.contains("sonnet"), "{name}: {sonnet:?}");
                assert_eq!(
                    modes(&events),
                    [
                        (Some(AccessLevel::FullAccess), false),
                        (Some(AccessLevel::Supervised), false),
                    ],
                    "{name}"
                );
            }
            "attachments" => {
                let reply = assistant_text(&events).to_lowercase();
                assert!(reply.contains("red"), "{name}: {reply:?}");
                assert!(reply.contains("heron"), "{name}: {reply:?}");
            }
            "compact" => {
                assert_eq!(
                    echoes_by_turn(&events),
                    [["cmd-1"], ["cmd-2"], ["cmd-3"]],
                    "{name}"
                );
                // The summary and the command's output are no messages of the user's.
                let messages = events
                    .iter()
                    .filter(|e| matches!(e.kind, EventKind::UserMessage { .. }));
                assert_eq!(messages.count(), 3, "{name}");
                let reply = assistant_text(&events).to_lowercase();
                assert!(reply.contains("heron"), "{name}: {reply:?}");
            }
            "goal" => {
                // Claude took the goal and worked towards it, all in one Turn.
                assert_eq!(echoes_by_turn(&events), [["cmd-1"]], "{name}");
                assert!(
                    has(|k| matches!(k, EventKind::ToolCallFinished { .. })),
                    "{name}"
                );
                let reply = assistant_text(&events);
                assert!(reply.contains("49"), "{name}: {reply:?}");
            }
            other => panic!("unknown scenario {other}"),
        }
    }
}
