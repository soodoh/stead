//! Replays the recorded pi transcripts in `fixtures/pi/<version>/` through the adapter's public
//! API. [`replay`] describes their format. A `launch` record holds the [`HeadlessSession`].
//!
//! They are real `pi --mode rpc` processes with the Stead pi extension, answered by a scripted
//! model, so every one behaves the same when it is recorded again.

mod replay;

use serde_json::Value;
use stead_harness::adapter::Adapter;
use stead_harness::capabilities::VersionCheck;
use stead_harness::event::{
    AnchorKind, Event, EventKind, SwitchCause, ToolCallStatus, TurnOutcome, WithdrawalOutcome,
};
use stead_harness::launch::HeadlessSession;
use stead_harness::pi::PiAdapter;

use replay::{
    Fixtures, RED_PNG, Record, Writes, assistant_text, echoes_by_turn, outcomes, returned_images,
    withdrawals,
};

const SCENARIOS: [&str; 15] = [
    "dialogs",
    "interrupt",
    "interrupt_compacting",
    "interrupt_starting",
    "interrupt_tool",
    "questions",
    "rewind_and_fork",
    "sessions",
    "steer",
    "streaming",
    "tool_images",
    "withdraw_all_at_once",
    "withdraw_compacting",
    "withdraw_steer",
    "withdraw_too_late",
];

type Transcript = replay::Transcript<HeadlessSession>;

fn fixtures() -> Fixtures {
    Fixtures::of("pi")
}

fn transcripts() -> Vec<Transcript> {
    fixtures().transcripts()
}

fn launch(session: &HeadlessSession) -> PiAdapter {
    PiAdapter::new(session.clone())
}

#[test]
fn every_version_records_every_scenario() {
    fixtures().assert_every_version_has(&SCENARIOS);
}

#[test]
fn recorded_events_and_wire_bytes_match() {
    replay::assert_pinned_events(transcripts(), launch, Writes::Every);
}

#[test]
fn every_record_boundary_resumes_to_the_same_output() {
    replay::assert_every_cut_resumes(&transcripts(), launch, Writes::Every);
}

fn notices(events: &[Event]) -> Vec<&str> {
    events
        .iter()
        .filter_map(|event| match &event.kind {
            EventKind::Notice { text, .. } => Some(text.as_str()),
            _ => None,
        })
        .collect()
}

fn switches(events: &[Event]) -> Vec<SwitchCause> {
    events
        .iter()
        .filter_map(|event| match &event.kind {
            EventKind::SessionSwitched { cause, .. } => Some(*cause),
            _ => None,
        })
        .collect()
}

/// What holds for every transcript: pi's version is a tested one, nothing is unrecognized, each
/// message and tool call of a model has an anchor, and each Turn a model answered in has its
/// usage.
fn check_events(transcript: &Transcript, events: &[Event]) {
    let name = &transcript.name;
    let version = PiAdapter::new(HeadlessSession::New { session_id: None })
        .tested_versions()
        .check_str(&transcript.version);
    assert_eq!(version, VersionCheck::Tested, "{name}");
    let mut usages = 0;
    let mut answered = 0;
    for event in events {
        match &event.kind {
            EventKind::Unrecognized { wire_type, .. } => {
                panic!("{name}: unrecognized {wire_type:?}")
            }
            EventKind::SessionStarted {
                harness_version, ..
            } => {
                let version = harness_version.as_ref();
                assert_eq!(version, Some(&transcript.version), "{name}");
            }
            EventKind::AssistantMessageFinished { .. }
            | EventKind::ReasoningFinished { .. }
            | EventKind::ToolCallStarted { .. } => {
                let anchor = event.anchor.as_ref();
                assert!(anchor.is_some(), "{name}: no anchor: {event:?}");
                assert_eq!(anchor.unwrap().kind, AnchorKind::PiEntryId, "{name}");
            }
            EventKind::TurnUsage { .. } => usages += 1,
            EventKind::TurnFinished {
                outcome: TurnOutcome::Completed,
            } => answered += 1,
            _ => {}
        }
    }
    // In these, a model also answered in the Turn that is interrupted.
    let interrupts_later = [
        "dialogs",
        "interrupt_compacting",
        "interrupt_starting",
        "interrupt_tool",
        "questions",
    ];
    if !interrupts_later.contains(&transcript.scenario.as_str()) {
        assert_eq!(usages, answered, "{name}");
    }
}

/// The descriptions of the tools with this name that pi declared to the model.
fn declared(transcript: &Transcript, tool: &str) -> Vec<String> {
    let mut descriptions = Vec::new();
    for record in &transcript.records {
        let Record::Stdout(line) = record else {
            continue;
        };
        let record: Value = serde_json::from_slice(line).unwrap();
        if record["type"] != "message_end" {
            continue;
        }
        let added = record["message"]["toolsAdded"].as_array();
        let added = added.into_iter().flatten();
        let named = added.filter(|added| added["name"] == tool);
        descriptions.extend(named.map(|added| added["description"].as_str().unwrap().to_owned()));
    }
    descriptions
}

/// What each scenario exists to show, stated apart from the pinned events so that a
/// re-recording can't quietly drop it.
#[test]
fn each_scenario_shows_what_it_was_recorded_for() {
    use TurnOutcome::{Completed, Interrupted};
    for transcript in transcripts() {
        let name = &transcript.name;
        let events = replay::replayed_events(&transcript, launch, Writes::Every);
        check_events(&transcript, &events);
        let has = |matches: fn(&EventKind) -> bool| events.iter().any(|e| matches(&e.kind));
        let failures = outcomes(&events)
            .iter()
            .filter(|outcome| matches!(outcome, TurnOutcome::Failed { .. }))
            .count();

        match transcript.scenario.as_str() {
            "streaming" => {
                assert_eq!(echoes_by_turn(&events), [["cmd-1"], ["cmd-3"]], "{name}");
                assert_eq!(outcomes(&events), [Completed, Completed], "{name}");
                assert!(has(|k| matches!(k, EventKind::ReasoningDelta { .. })));
                assert!(has(|k| matches!(k, EventKind::TitleChanged { .. })));
                for expected in [ToolCallStatus::Completed, ToolCallStatus::Failed] {
                    let ended = events.iter().any(|e| {
                        matches!(&e.kind, EventKind::ToolCallFinished { status, .. }
                            if *status == expected)
                    });
                    assert!(ended, "{name}: no call {expected:?}");
                }
            }
            "tool_images" => {
                // pi has the image in the result twice.
                let returned = returned_images(&events);
                let [call] = &returned[..] else {
                    panic!("{name}: {returned:?}");
                };
                assert_eq!(call.images, [RED_PNG], "{name}");
                let result = &call.result;
                assert!(result.contains("structuredContent"), "{name}: {result}");
                assert!(!result.contains("iVBOR"), "{name}: {result}");
            }
            "steer" => {
                // One Turn takes the prompt and both messages sent while it ran.
                let echoes = echoes_by_turn(&events);
                assert_eq!(echoes, [["cmd-1", "cmd-2", "cmd-3"]], "{name}");
                assert_eq!(outcomes(&events), [Completed], "{name}");
            }
            "interrupt" => {
                // The message pi hadn't taken starts the next Turn.
                assert_eq!(echoes_by_turn(&events), [["cmd-1"], ["cmd-2"]], "{name}");
                assert_eq!(outcomes(&events), [Interrupted, Completed], "{name}");
            }
            "interrupt_tool" => {
                // pi hadn't acknowledged the steer yet, and the prompt came right after the
                // interrupt. Neither is left in the interrupted Turn without an answer.
                let echoes = echoes_by_turn(&events);
                assert_eq!(echoes, [vec!["cmd-1"], vec!["cmd-2", "cmd-4"]], "{name}");
                assert_eq!(outcomes(&events), [Interrupted, Completed], "{name}");
            }
            "interrupt_compacting" => {
                // pi had taken the first steer before it compacted, so it is read in the
                // interrupted Turn and nowhere else.
                let echoes = echoes_by_turn(&events);
                assert_eq!(echoes, [vec!["cmd-1", "cmd-2"], vec!["cmd-3"]], "{name}");
                assert_eq!(outcomes(&events), [Interrupted, Completed], "{name}");
            }
            "interrupt_starting" => {
                // pi still compacted for the second prompt when it queued the first steer. Neither
                // that one nor the one sent after the interrupt is read in the interrupted Turn.
                let echoes = echoes_by_turn(&events);
                let expected = [vec!["cmd-1"], vec!["cmd-3"], vec!["cmd-4", "cmd-6"]];
                assert_eq!(echoes, expected, "{name}");
                let expected = [Interrupted, Interrupted, Completed];
                assert_eq!(outcomes(&events), expected, "{name}");
            }
            "withdraw_steer" => {
                // The others are read once each, in the order they were sent.
                let echoes = echoes_by_turn(&events);
                assert_eq!(echoes, [["cmd-1", "cmd-2", "cmd-4", "cmd-5"]], "{name}");
                let withdrawn = [("cmd-3", WithdrawalOutcome::Withdrawn)];
                assert_eq!(withdrawals(&events), withdrawn, "{name}");
                assert_eq!(outcomes(&events), [Completed], "{name}");
            }
            "withdraw_too_late" => {
                // pi took the message just before it got the request.
                let echoes = echoes_by_turn(&events);
                // The other one is sent again once the model answers, which this one does at once.
                assert_eq!(echoes, [vec!["cmd-1", "cmd-2"], vec!["cmd-3"]], "{name}");
                let too_late = [("cmd-2", WithdrawalOutcome::AlreadyRead)];
                assert_eq!(withdrawals(&events), too_late, "{name}");
            }
            "withdraw_all_at_once" => {
                // Set to deliver all steers at once, pi had taken the three of them and was
                // resizing the first one's image. It gave the other two back all the same.
                let echoes = echoes_by_turn(&events);
                assert_eq!(echoes, [["cmd-1", "cmd-2", "cmd-3", "cmd-4"]], "{name}");
                let too_late = [("cmd-3", WithdrawalOutcome::AlreadyRead)];
                assert_eq!(withdrawals(&events), too_late, "{name}");
                let messages = events
                    .iter()
                    .filter(|e| matches!(e.kind, EventKind::UserMessage { .. }));
                assert_eq!(messages.count(), 4, "{name}");
                let given_back = transcript.records.iter().any(|record| {
                    matches!(record, Record::Stdout(line) if String::from_utf8_lossy(line)
                        .contains(r#""steering":["kumquat","maple"],"followUp":[]}}"#))
                });
                assert!(given_back, "{name}");
            }
            "withdraw_compacting" => {
                // pi had taken the first steer before it compacted, but not the second.
                assert_eq!(echoes_by_turn(&events), [["cmd-1", "cmd-2"]], "{name}");
                let expected = [
                    ("cmd-2", WithdrawalOutcome::AlreadyRead),
                    ("cmd-3", WithdrawalOutcome::Withdrawn),
                ];
                assert_eq!(withdrawals(&events), expected, "{name}");
            }
            "dialogs" => {
                let asked = events
                    .iter()
                    .filter(|e| matches!(e.kind, EventKind::QuestionAsked { .. }))
                    .count();
                assert_eq!(asked, 5, "{name}");
                assert!(has(|k| matches!(k, EventKind::RequestWithdrawn { .. })));
                // What the extension got for its four dialogs.
                assert!(has(
                    |k| matches!(k, EventKind::ToolOutputDelta { delta, .. }
                    if delta == r#"["blue",true,"Bob",null]"#)
                ));
                assert_eq!(
                    outcomes(&events),
                    [Completed, Interrupted, Completed],
                    "{name}"
                );
                assert_eq!(notices(&events).last(), Some(&"hello!"), "{name}");
            }
            "questions" => {
                // Two other extensions registered the name too: one of the profile's while it
                // loaded, and an installed one once the session started.
                let rivals = [
                    "profile.ts registered ask_user_question",
                    "installed.ts registered ask_user_question",
                ];
                assert_eq!(notices(&events), rivals, "{name}");
                let declared = declared(&transcript, "ask_user_question");
                assert_eq!(declared.len(), 1, "{name}");
                assert!(declared[0].starts_with("Ask the user one or more questions"));
                let asked: Vec<usize> = events
                    .iter()
                    .filter_map(|event| match &event.kind {
                        EventKind::QuestionAsked { questions, .. } => Some(questions.len()),
                        _ => None,
                    })
                    .collect();
                assert_eq!(asked, [3, 3, 3], "{name}");
                // The user answered two and skipped one, then dismissed them all, then stopped.
                let told: Vec<&str> = events
                    .iter()
                    .filter_map(|event| match &event.kind {
                        EventKind::ToolOutputDelta { delta, .. } => Some(delta.as_str()),
                        _ => None,
                    })
                    .collect();
                let expected = [
                    "The user replied to your questions.",
                    "The user closed the questions without answering them",
                    "The user stopped you before answering the questions.",
                ];
                assert_eq!(told.len(), expected.len(), "{name}");
                for (told, expected) in told.iter().zip(expected) {
                    assert!(told.starts_with(expected), "{name}: {told}");
                }
                assert!(told[0].contains("Selected: Small, Large"), "{name}");
                assert!(told[0].contains("Skipped:"), "{name}");
                let expected = [Completed, Completed, Interrupted];
                assert_eq!(outcomes(&events), expected, "{name}");
            }
            "sessions" => {
                assert_eq!(switches(&events), [SwitchCause::FreshSession], "{name}");
                // The compaction succeeded, and one answer took a retry.
                let retried = "The model is overloaded · retrying";
                assert_eq!(notices(&events), [retried], "{name}");
                assert_eq!(outcomes(&events).len(), 4, "{name}");
                assert_eq!(failures, 1, "{name}");
            }
            "rewind_and_fork" => {
                let launches = transcript
                    .records
                    .iter()
                    .filter(|record| matches!(record, Record::Launch(_)))
                    .count();
                assert_eq!(launches, 3, "{name}");
                assert_eq!(switches(&events), [SwitchCause::Fork], "{name}");
                assert_eq!(failures, 0, "{name}");
                assert!(!assistant_text(&events).is_empty(), "{name}");
                let refused = "pi couldn't rewind the session: this session has no entry 00000000";
                assert_eq!(notices(&events), [refused], "{name}");
            }
            other => panic!("unknown scenario {other}"),
        }
    }
}
