//! Replays the recorded Claude transcripts in `fixtures/claude/<version>/` through the
//! adapter's public API. `cargo xtask record-harness claude <scenario>` records them, and
//! [`replay`] describes their format.

mod replay;

use serde::Deserialize;
use stead_harness::adapter::Adapter;
use stead_harness::capabilities::{AccessLevel, VersionCheck};
use stead_harness::claude::ClaudeAdapter;
use stead_harness::command::{CommandId, ContentBlock};
use stead_harness::event::{
    Event, EventKind, NativeSessionId, PlanContent, ToolCallStatus, TurnOutcome, WithdrawalOutcome,
};
use stead_harness::request::QuestionOption;

use replay::{Fixtures, Record, Writes, assistant_text, echoes_by_turn, outcomes, withdrawals};

const SCENARIOS: [&str; 18] = [
    "approvals",
    "attachments",
    "compact",
    "goal",
    "interrupt",
    "plan_mode",
    "question_previews",
    "questions",
    "resume",
    "settings",
    "slash_command",
    "steer",
    "steer_priority",
    "streaming",
    "withdraw_prompt",
    "withdraw_steer",
    "withdraw_too_late",
    "withdrawn",
];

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
    replay::assert_pinned_events(transcripts(), launch, Writes::MayBeSilent);
}

#[test]
fn every_record_boundary_resumes_to_the_same_output() {
    replay::assert_every_cut_resumes(&transcripts(), launch, Writes::MayBeSilent);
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

/// The command and content of each user message.
fn messages(events: &[Event]) -> Vec<(Option<&str>, &[ContentBlock])> {
    events
        .iter()
        .filter_map(|event| match &event.kind {
            EventKind::UserMessage {
                command_id,
                content,
            } => Some((command_id.as_ref().map(CommandId::as_str), &content[..])),
            _ => None,
        })
        .collect()
}

/// What each scenario exists to show, stated apart from the pinned events so that a
/// re-recording can't quietly drop it.
#[test]
fn each_scenario_shows_what_it_was_recorded_for() {
    for transcript in transcripts() {
        let name = &transcript.name;
        let events = replay::replayed_events(&transcript, launch, Writes::MayBeSilent);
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
                let ran_as_a_command = transcript.records.iter().any(|record| {
                    matches!(record, Record::Stdout(line) if String::from_utf8_lossy(line)
                        .contains("\"<command-name>/context</command-name>"))
                });
                assert!(ran_as_a_command, "{name}");
                // The message is still what the user typed.
                let typed = ContentBlock::text("/context");
                assert_eq!(messages(&events)[0].1, [typed], "{name}");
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
            "withdraw_steer" => {
                // Three steers wait for a command, and the one in the middle is taken back.
                let steers = echoes_by_turn(&events);
                assert_eq!(steers, [["cmd-1", "cmd-2", "cmd-4"]], "{name}");
                let withdrawn = [("cmd-3", WithdrawalOutcome::Withdrawn)];
                assert_eq!(withdrawals(&events), withdrawn, "{name}");
                assert_eq!(outcomes(&events), [TurnOutcome::Completed], "{name}");
                let reply = assistant_text(&events).to_lowercase();
                assert!(reply.contains("heron"), "{name}: {reply:?}");
                assert!(!reply.contains("kumquat"), "{name}: {reply:?}");
                assert!(reply.contains("maple"), "{name}: {reply:?}");
            }
            "withdraw_too_late" => {
                // Claude had nothing to stop at in the first Turn, so it joined both steers into
                // the next one.
                assert_eq!(
                    echoes_by_turn(&events),
                    [vec!["cmd-1"], vec!["cmd-2", "cmd-3"]],
                    "{name}"
                );
                let too_late = [("cmd-3", WithdrawalOutcome::AlreadyRead)];
                assert_eq!(withdrawals(&events), too_late, "{name}");
                let joined = transcript.records.iter().any(|record| {
                    matches!(record, Record::Stdout(line) if {
                        let line = String::from_utf8_lossy(line);
                        line.contains("isReplay") && line.contains("heron") && line.contains("maple")
                    })
                });
                assert!(joined, "{name}: no echo holds both messages");
                for (_, content) in messages(&events) {
                    let [ContentBlock::Text { text }] = content else {
                        panic!("{name}: {content:?}");
                    };
                    assert!(
                        !(text.contains("heron") && text.contains("maple")),
                        "{name}"
                    );
                }
            }
            "withdraw_prompt" => {
                // Claude says that it didn't cancel the message, and then drops it.
                let refused = transcript.records.iter().any(|record| {
                    matches!(record, Record::Stdout(line)
                        if String::from_utf8_lossy(line).contains(r#""cancelled":false"#))
                });
                assert!(refused, "{name}");
                let withdrawn = [("cmd-1", WithdrawalOutcome::Withdrawn)];
                assert_eq!(withdrawals(&events), withdrawn, "{name}");
                assert_eq!(echoes_by_turn(&events), [["cmd-3"]], "{name}");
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
            "question_previews" => {
                let options: Vec<&QuestionOption> = events
                    .iter()
                    .filter_map(|e| match &e.kind {
                        EventKind::QuestionAsked { questions, .. } => Some(questions),
                        _ => None,
                    })
                    .flatten()
                    .flat_map(|question| &question.options)
                    .collect();
                let [python, rust] = options.as_slice() else {
                    panic!("{name}: expected two options, got {options:?}");
                };
                for (option, code) in [(python, "print("), (rust, "println!")] {
                    let preview = option.preview.as_deref().unwrap_or_default();
                    assert!(preview.contains(code), "{name}: {option:?}");
                    // Claude writes HTML instead when the launch asks for that.
                    assert!(!preview.contains("<pre"), "{name}: {option:?}");
                }
                // It names the format that only the launch could have told it.
                let reply = assistant_text(&events).to_lowercase();
                assert!(reply.contains("markdown"), "{name}: {reply:?}");
                assert!(reply.contains("rust"), "{name}: {reply:?}");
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
