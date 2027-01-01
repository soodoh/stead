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
    BackgroundWork, BackgroundWorkKind, BackgroundWorkReport, Cost, Event, EventKind,
    NativeSessionId, PlanContent, SubagentOutcome, SwitchCause, TodoStatus, ToolCallStatus,
    TurnCause, TurnOutcome, WithdrawalOutcome,
};
use stead_harness::request::QuestionOption;

use replay::{
    Fixtures, RED_PNG, Record, Writes, assistant_text, echoes_by_turn, outcomes, returned_images,
    withdrawals,
};

macro_rules! scenarios {
    ($($name:ident),+ $(,)?) => {
        const SCENARIOS: &[&str] = &[$(stringify!($name)),+];

        mod every_record_boundary_resumes_to_the_same_output {
            use super::*;

            $(
                #[test]
                fn $name() {
                    assert_scenario_resumes(stringify!($name));
                }
            )+
        }
    };
}

scenarios!(
    approvals,
    attachments,
    background_approval,
    background_clear,
    background_command,
    background_interrupt,
    background_interrupt_agent,
    background_monitor,
    background_several,
    background_stop,
    compact,
    fast_mode,
    fresh_session,
    goal,
    interrupt,
    plan_mode,
    prompt_suggestion,
    question_previews,
    questions,
    resume,
    settings,
    slash_command,
    steer,
    steer_priority,
    streaming,
    subagent,
    subagent_controls,
    todo_write,
    todos,
    tool_images,
    ultracode,
    withdraw_prompt,
    withdraw_steer,
    withdraw_too_late,
    withdrawn,
);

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

fn assert_scenario_resumes(scenario: &str) {
    let transcripts: Vec<Transcript> = fixtures().scenario_transcripts(scenario);
    assert!(
        !transcripts.is_empty(),
        "no recorded transcripts for scenario {scenario}"
    );
    replay::assert_every_cut_resumes(&transcripts, launch, Writes::MayBeSilent);
}

#[test]
fn every_version_records_every_scenario() {
    fixtures().assert_every_version_has(SCENARIOS);
}

#[test]
fn recorded_events_and_wire_bytes_match() {
    replay::assert_pinned_events(transcripts(), launch, Writes::MayBeSilent);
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

/// The scope of each Subagent that started, and the scope and outcome of each that ended.
fn subagents(events: &[Event]) -> (Vec<&str>, Vec<(&str, &SubagentOutcome)>) {
    let mut started = Vec::new();
    let mut finished = Vec::new();
    for event in events {
        match &event.kind {
            EventKind::SubagentStarted { subagent, .. } => started.push(subagent.as_str()),
            EventKind::SubagentFinished {
                subagent, outcome, ..
            } => finished.push((subagent.as_str(), outcome)),
            _ => {}
        }
    }
    (started, finished)
}

fn descriptions(work: &[BackgroundWork]) -> Vec<&str> {
    work.iter().map(|work| work.description.as_str()).collect()
}

/// The descriptions in each list of Background work reported, without the empty one that every
/// process starts with.
fn background_lists(events: &[Event]) -> Vec<Vec<&str>> {
    let lists = events.iter().filter_map(|event| match &event.kind {
        EventKind::BackgroundWorkChanged {
            report: BackgroundWorkReport::Reported { entries },
        } => Some(descriptions(entries)),
        _ => None,
    });
    let mut lists: Vec<Vec<&str>> = lists.collect();
    assert!(lists.remove(0).is_empty());
    lists
}

/// Why each Turn started: `message`, `harness`, or what finished.
fn causes(events: &[Event]) -> Vec<Vec<&str>> {
    let causes = events.iter().filter_map(|event| match &event.kind {
        EventKind::TurnStarted { cause } => Some(cause),
        _ => None,
    });
    causes
        .map(|cause| match cause {
            TurnCause::Message => vec!["message"],
            TurnCause::Harness => vec!["harness"],
            TurnCause::BackgroundWork { finished } => descriptions(finished),
            other => panic!("unknown cause {other:?}"),
        })
        .collect()
}

/// Each todo list reported, as its entries.
fn todo_lists(events: &[Event]) -> Vec<Vec<(&str, TodoStatus)>> {
    events
        .iter()
        .filter_map(|event| match &event.kind {
            EventKind::TodoUpdated { items } => Some(items),
            _ => None,
        })
        .map(|items| {
            let entries = items.iter();
            entries
                .map(|item| (item.text.as_str(), item.status))
                .collect()
        })
        .collect()
}

/// Each Turn's cost, in billionths of a dollar.
fn costs(events: &[Event]) -> Vec<u64> {
    events
        .iter()
        .filter_map(|event| match &event.kind {
            EventKind::TurnUsage { cost, .. } => Some(cost.as_ref().expect("a cost").nanos),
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

/// What the session had cost in all, as the last `result` of each process says.
fn total_cost(transcript: &Transcript) -> u64 {
    let totals = transcript.records.iter().filter_map(|record| match record {
        Record::Stdout(line) => serde_json::from_slice::<serde_json::Value>(line).ok(),
        _ => None,
    });
    let total = totals
        .filter(|line| line["type"] == "result")
        .filter_map(|line| line["total_cost_usd"].as_f64())
        .next_back()
        .expect("a result");
    Cost::from_amount(total, "USD").unwrap().nanos
}

/// Claude says why a Turn started only once it ends, and the adapter tells from the start.
#[test]
fn each_turns_cause_is_the_one_that_claude_names_when_it_ends() {
    for transcript in transcripts() {
        // The first `result` after a reset ends Stead's own `/clear`, which is no Turn.
        let mut is_clearing = false;
        let results = transcript.records.iter().filter_map(|record| {
            let Record::Stdout(line) = record else {
                return None;
            };
            let line: serde_json::Value = serde_json::from_slice(line).unwrap();
            let is_task = line["origin"]["kind"] == "task-notification";
            is_clearing |= line["type"] == "conversation_reset";
            let is_result = line["type"] == "result";
            let is_empty = line["num_turns"] == 0
                && (is_task || is_result && std::mem::take(&mut is_clearing));
            let is_turn = is_result && !is_empty;
            is_turn.then_some(is_task)
        });
        let events = replay::replayed_events(&transcript, launch, Writes::MayBeSilent);
        let causes = events.iter().filter_map(|event| match &event.kind {
            EventKind::TurnStarted { cause } => Some(cause),
            _ => None,
        });
        let from_work = causes.map(|cause| match cause {
            TurnCause::Message => false,
            TurnCause::BackgroundWork { .. } => true,
            other => panic!("{}: {other:?}", transcript.name),
        });
        assert_eq!(
            from_work.collect::<Vec<_>>(),
            results.collect::<Vec<_>>(),
            "{}",
            transcript.name
        );
    }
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

        // Every Turn that a model answered reports what it used and how full the context is.
        if has(|k| matches!(k, EventKind::AssistantTextDelta { .. })) {
            assert!(has(|k| matches!(k, EventKind::TurnUsage { .. })), "{name}");
            assert!(
                has(|k| matches!(
                    k,
                    EventKind::ContextUsage {
                        window_tokens: Some(_),
                        ..
                    }
                )),
                "{name}"
            );
        }

        match transcript.scenario.as_str() {
            "tool_images" => {
                // The agent reads it, and then its Subagent.
                let returned = returned_images(&events);
                let is_scoped: Vec<bool> =
                    returned.iter().map(|call| call.scope.is_some()).collect();
                assert_eq!(is_scoped, [false, true], "{name}");
                for call in &returned {
                    assert_eq!(call.images, [RED_PNG], "{name}");
                    assert!(!call.result.contains("iVBOR"), "{name}: {}", call.result);
                }
            }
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
                // The resumed process counts from what the first one spent.
                let costs = costs(&events);
                assert_eq!(costs.len(), 2, "{name}");
                assert_eq!(costs.iter().sum::<u64>(), total_cost(&transcript), "{name}");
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
            "ultracode" => {
                use stead_harness::model_option::ModelOptionValue;
                let models: Vec<(&str, Option<&str>)> = events
                    .iter()
                    .filter_map(|e| match &e.kind {
                        EventKind::ModelChanged { model, effort } => {
                            Some((model.as_str(), effort.as_deref()))
                        }
                        _ => None,
                    })
                    .collect();
                let [effort_low, haiku_45, back] = models.as_slice() else {
                    panic!("{name}: expected three model changes, got {models:?}");
                };
                assert_eq!(effort_low.1, Some("low"), "{name}: {effort_low:?}");
                assert_eq!(*haiku_45, ("claude-haiku-4-5", None), "{name}");
                assert_eq!(back.0, effort_low.0, "{name}: {models:?}");
                assert_eq!(back.1, Some("low"), "{name}: {back:?}");
                let ultracode: Vec<Option<bool>> = events
                    .iter()
                    .filter_map(|e| match &e.kind {
                        EventKind::ModelOptionsChanged { options } => {
                            Some(options.iter().find(|opt| opt.option.id == "ultracode").map(
                                |opt| match opt.value {
                                    ModelOptionValue::Switch(on) => on,
                                    _ => panic!("{name}: expected switch, got {:?}", opt.value),
                                },
                            ))
                        }
                        _ => None,
                    })
                    .collect();
                assert_eq!(
                    ultracode,
                    [Some(false), Some(true), None, Some(false)],
                    "{name}"
                );
                assert!(
                    !events
                        .iter()
                        .any(|e| matches!(e.kind, EventKind::TurnStarted { .. })),
                    "{name}: expected no prompt or Turn"
                );
            }
            "fast_mode" => {
                use stead_harness::model_option::ModelOptionValue;
                let models: Vec<&str> = events
                    .iter()
                    .filter_map(|e| match &e.kind {
                        EventKind::ModelChanged { model, .. } => Some(model.as_str()),
                        _ => None,
                    })
                    .collect();
                assert_eq!(models.len(), 3, "{name}: {models:?}");
                assert_eq!(models[0], "claude-opus-5-5", "{name}");
                assert_eq!(models[1], "claude-fable-5-2", "{name}");
                assert_eq!(models[2], "claude-opus-4-8", "{name}");
                let fast: Vec<Option<bool>> = events
                    .iter()
                    .filter_map(|e| match &e.kind {
                        EventKind::ModelOptionsChanged { options } => Some(
                            options
                                .iter()
                                .find(|opt| opt.option.id == "fast")
                                .map(|opt| match opt.value {
                                    ModelOptionValue::Switch(on) => on,
                                    _ => panic!("{name}: expected switch, got {:?}", opt.value),
                                }),
                        ),
                        _ => None,
                    })
                    .collect();
                assert_eq!(
                    fast,
                    [None, Some(false), Some(true), Some(true), Some(false), None,],
                    "{name}"
                );
                assert!(
                    !events
                        .iter()
                        .any(|e| matches!(e.kind, EventKind::TurnStarted { .. })),
                    "{name}: expected no prompt or Turn"
                );
                assert_eq!(
                    events
                        .iter()
                        .filter(|e| matches!(e.kind, EventKind::SessionStarted { .. }))
                        .count(),
                    1,
                    "{name}: second initialize must not start a second session"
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
                // Compacting costs money and leaves less in the context.
                assert_eq!(costs(&events).len(), 3, "{name}");
                let contexts: Vec<u64> = events
                    .iter()
                    .filter_map(|e| match e.kind {
                        EventKind::ContextUsage { used_tokens, .. } => Some(used_tokens),
                        _ => None,
                    })
                    .collect();
                assert!(
                    contexts.windows(2).any(|pair| pair[1] < pair[0]),
                    "{name}: {contexts:?}"
                );
                assert!(
                    events
                        .iter()
                        .any(|e| matches!(e.kind, EventKind::Compacted)),
                    "{name}: expected Compacted event"
                );
            }
            "subagent" => {
                // The same Subagent ran twice, under one scope.
                let completed = SubagentOutcome::Completed;
                let (started, finished) = subagents(&events);
                let [scope, again] = started.as_slice() else {
                    panic!("{name}: {started:?}");
                };
                assert_eq!(scope, again, "{name}");
                assert_eq!(finished, [(*scope, &completed); 2], "{name}");
                // Its text is forwarded, under that scope.
                let inside: Vec<Event> = events
                    .iter()
                    .filter(|e| e.scope.as_ref().is_some_and(|s| s.as_str() == *scope))
                    .cloned()
                    .collect();
                let said = assistant_text(&inside).to_lowercase();
                assert!(said.contains("49"), "{name}: {said:?}");
                assert!(said.contains("heron"), "{name}: {said:?}");
            }
            "subagent_controls" => {
                let (started, finished) = subagents(&events);
                let [moved, stopped] = started.as_slice() else {
                    panic!("{name}: {started:?}");
                };
                assert_eq!(
                    finished,
                    [
                        (*moved, &SubagentOutcome::Completed),
                        (*stopped, &SubagentOutcome::Stopped)
                    ],
                    "{name}"
                );
                // The Turn went on without the Subagent in the background.
                let position = |matches: fn(&EventKind) -> bool| {
                    events.iter().position(|e| matches(&e.kind)).unwrap()
                };
                assert!(
                    position(|k| matches!(k, EventKind::TurnFinished { .. }))
                        < position(|k| matches!(k, EventKind::SubagentFinished { .. })),
                    "{name}"
                );
            }
            "todos" => {
                use TodoStatus::{Completed, InProgress, Pending};
                assert_eq!(
                    todo_lists(&events),
                    [
                        vec![("alpha", Pending)],
                        vec![("alpha", Pending), ("beta", Pending)],
                        vec![("alpha", InProgress), ("beta", Pending)],
                        vec![("alpha", Completed), ("beta", Pending)],
                        vec![("alpha", Completed)],
                    ],
                    "{name}"
                );
            }
            "todo_write" => {
                use TodoStatus::{Completed, Pending};
                assert_eq!(
                    todo_lists(&events),
                    [
                        vec![("alpha", Pending), ("beta", Pending)],
                        vec![("alpha", Completed), ("beta", Pending)],
                    ],
                    "{name}"
                );
            }
            "fresh_session" => {
                assert!(
                    has(|k| matches!(k, EventKind::TitleChanged { title }
                        if title == "Heron notes")),
                    "{name}"
                );
                let switched: Vec<(&NativeSessionId, SwitchCause)> = events
                    .iter()
                    .filter_map(|e| match &e.kind {
                        EventKind::SessionSwitched { to, cause, .. } => Some((to, *cause)),
                        _ => None,
                    })
                    .collect();
                let [(to, SwitchCause::FreshSession)] = switched.as_slice() else {
                    panic!("{name}: {switched:?}");
                };
                // The second process resumes the new session.
                let resumed = transcript.records.iter().rev().find_map(|r| match r {
                    Record::Launch(launch) => Some(launch),
                    _ => None,
                });
                assert_eq!(resumed.map(|l| &l.session_id), Some(*to), "{name}");
                assert_eq!(costs(&events).len(), 3, "{name}");
                // Its `/clear` is no Turn, and no message of the user's.
                assert_eq!(causes(&events), [["message"]; 3], "{name}");
            }
            "background_command" => {
                assert_eq!(
                    background_lists(&events),
                    [vec!["short wait"], vec![]],
                    "{name}"
                );
                assert_eq!(causes(&events), [["message"], ["short wait"]], "{name}");
                let kind = |k: &EventKind| match k {
                    EventKind::BackgroundWorkChanged {
                        report: BackgroundWorkReport::Reported { entries },
                    } => entries.first().map(|work| (work.kind, work.started_at)),
                    _ => None,
                };
                let (kind, started_at) = events.iter().find_map(|e| kind(&e.kind)).unwrap();
                assert_eq!(kind, BackgroundWorkKind::Command, "{name}");
                assert!(started_at.is_some(), "{name}");
            }
            "background_several" => {
                assert_eq!(
                    background_lists(&events),
                    [
                        vec!["a"],
                        vec!["a", "b"],
                        vec!["a", "b", "c"],
                        vec!["b", "c"],
                        vec!["c"],
                        vec![],
                    ],
                    "{name}"
                );
                // Claude sent a result for each command, and the one in the middle is empty.
                assert_eq!(
                    causes(&events),
                    [vec!["message"], vec!["a"], vec!["b", "c"]],
                    "{name}"
                );
                assert_eq!(outcomes(&events), vec![TurnOutcome::Completed; 3], "{name}");
            }
            "background_interrupt" => {
                assert_eq!(
                    outcomes(&events),
                    [
                        TurnOutcome::Interrupted,
                        TurnOutcome::Completed,
                        TurnOutcome::Completed,
                    ],
                    "{name}"
                );
                // The command went on through the interrupt and the next Turn.
                assert_eq!(
                    background_lists(&events),
                    [vec!["slow wait"], vec![]],
                    "{name}"
                );
                assert_eq!(
                    causes(&events),
                    [["message"], ["message"], ["slow wait"]],
                    "{name}"
                );
            }
            "background_interrupt_agent" => {
                assert_eq!(
                    outcomes(&events),
                    [
                        TurnOutcome::Interrupted,
                        TurnOutcome::Completed,
                        TurnOutcome::Completed,
                    ],
                    "{name}"
                );
                // The Subagent went on through the interrupt and the next Turn.
                assert_eq!(
                    background_lists(&events),
                    [vec!["slow agent"], vec![]],
                    "{name}"
                );
                assert_eq!(
                    causes(&events),
                    [["message"], ["message"], ["slow agent"]],
                    "{name}"
                );
            }
            "background_stop" => {
                assert_eq!(
                    background_lists(&events),
                    [vec!["slow wait"], vec![], vec!["slow agent"], vec![]],
                    "{name}"
                );
                // Claude starts no Turn for a stopped command, but does for a Subagent.
                assert_eq!(
                    causes(&events),
                    [["message"], ["message"], ["slow agent"]],
                    "{name}"
                );
                let stopped = SubagentOutcome::Stopped;
                let (started, finished) = subagents(&events);
                assert_eq!(finished, [(started[0], &stopped)], "{name}");
            }
            "background_clear" => {
                let position = |matches: fn(&EventKind) -> bool| {
                    events.iter().rposition(|e| matches(&e.kind)).unwrap()
                };
                let switched = position(|k| matches!(k, EventKind::SessionSwitched { .. }));
                let changed = position(|k| matches!(k, EventKind::BackgroundWorkChanged { .. }));
                // It is stopped in the new session, and until then nothing says that it ended.
                assert!(switched < changed, "{name}");
                assert_eq!(
                    background_lists(&events),
                    [vec!["slow wait"], vec![]],
                    "{name}"
                );
                // The `/clear` itself is no Turn.
                assert_eq!(causes(&events), [["message"]; 2], "{name}");
            }
            "background_approval" => {
                let position = |matches: fn(&EventKind) -> bool| {
                    events.iter().position(|e| matches(&e.kind)).unwrap()
                };
                let replied = position(|k| matches!(k, EventKind::TurnFinished { .. }));
                let asked_at = position(|k| matches!(k, EventKind::ApprovalRequested { .. }));
                let reported = position(|k| matches!(k, EventKind::SubagentFinished { .. }));
                assert!(replied < asked_at && asked_at < reported, "{name}");
                assert_eq!(asked(&events), 1, "{name}");
                let (started, _) = subagents(&events);
                let scope = events[asked_at].scope.as_ref().map(|scope| scope.as_str());
                assert_eq!(scope, Some(started[0]), "{name}");
                // The command ran, and only the Subagent's report started a Turn.
                let is_turn = |e: &Event| matches!(e.kind, EventKind::TurnStarted { .. });
                assert!(!events[asked_at..reported].iter().any(is_turn), "{name}");
                assert!(
                    !has(|k| matches!(
                        k,
                        EventKind::ToolCallFinished {
                            status: ToolCallStatus::Failed,
                            ..
                        }
                    )),
                    "{name}"
                );
                assert_eq!(causes(&events), [["message"], ["make file"]], "{name}");
            }
            "background_monitor" => {
                assert!(
                    has(|k| matches!(k, EventKind::BackgroundWorkChanged {
                        report: BackgroundWorkReport::Reported { entries },
                    } if entries.iter().any(|work| work.kind == BackgroundWorkKind::Monitor))),
                    "{name}"
                );
                // What it saw while it ran started a Turn too.
                assert_eq!(
                    causes(&events),
                    [vec!["message"], vec![], vec!["ticks"]],
                    "{name}"
                );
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
            "prompt_suggestion" => {
                assert_eq!(
                    outcomes(&events),
                    [TurnOutcome::Completed, TurnOutcome::Completed],
                    "{name}"
                );
                let suggestions: Vec<&str> = events
                    .iter()
                    .filter_map(|e| match &e.kind {
                        EventKind::SuggestedReply { text } => Some(text.as_str()),
                        _ => None,
                    })
                    .collect();
                assert_eq!(suggestions.len(), 1, "{name}: {suggestions:?}");
                assert!(!suggestions[0].trim().is_empty(), "{name}: {suggestions:?}");
                let finished = events
                    .iter()
                    .rposition(|e| matches!(e.kind, EventKind::TurnFinished { .. }))
                    .unwrap();
                let suggested = events
                    .iter()
                    .position(|e| matches!(e.kind, EventKind::SuggestedReply { .. }))
                    .unwrap();
                assert!(finished < suggested, "{name}");
            }
            other => panic!("unknown scenario {other}"),
        }
    }
}
