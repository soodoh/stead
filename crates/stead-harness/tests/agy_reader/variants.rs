//! Records that the pinned conversations don't have.

use serde_json::{Value, json};
use stead_harness::reader::SessionEvent;
use stead_harness::{
    EventKind, NativeSessionId, NoticeLevel, SubagentOutcome, SubagentScope, ToolCallStatus,
    TurnCause, TurnOutcome,
};

use crate::home::Home;
use crate::session_checks::{check_growth, check_session};

const ID: &str = "conversation";

/// Reads a transcript with these records, numbered from 0. `null` is a step it skips.
fn events(records: &[Value]) -> Vec<EventKind> {
    let numbered = records.iter().enumerate().filter(|(_, it)| !it.is_null());
    let records: Vec<Value> = numbered
        .map(|(index, record)| {
            let mut record = record.clone();
            record["step_index"] = index.into();
            record
        })
        .collect();
    let home = Home::empty();
    home.write_transcript(ID, &records);
    let events = checked_read(&home);
    events.into_iter().map(|event| event.event.kind).collect()
}

/// Reads the handwritten conversation, which has to pass the checks of every reader.
///
/// Agy is exempt from what the `reader` docs say about rewinds: no conversation here is a rewound
/// one, because it isn't known what a rewind does to the transcript.
fn checked_read(home: &Home) -> Vec<SessionEvent> {
    let (reader, session) = (home.reader(), NativeSessionId::new(ID));
    check_growth(&reader, &session);
    check_session(&reader, &session)
}

fn user() -> Value {
    json!({"type": "USER_INPUT", "status": "DONE",
           "content": "<USER_REQUEST>\nGo\n</USER_REQUEST>\n<ADDITIONAL_METADATA>\n</ADDITIONAL_METADATA>"})
}

fn answer(text: &str) -> Value {
    json!({"type": "PLANNER_RESPONSE", "status": "DONE", "content": text})
}

fn call(name: &str, args: &Value) -> Value {
    json!({"type": "PLANNER_RESPONSE", "status": "DONE",
           "tool_calls": [{"name": name, "args": args}]})
}

fn result(text: &str) -> Value {
    json!({"type": "GENERIC", "status": "DONE",
           "content": format!("Created At: 2026-12-20T10:00:03-08:00\nCompleted At: 2026-12-20T10:00:04-08:00\n{text}")})
}

fn message(sender: &str, text: &str) -> Value {
    json!({"type": "SYSTEM_MESSAGE", "status": "DONE", "content": format!(
        "Not sent by the user.\n\n<SYSTEM_MESSAGE>\n[Message] timestamp=2026-12-20T18:00:00Z \
         sender={sender} priority=MESSAGE_PRIORITY_HIGH content={text}\n</SYSTEM_MESSAGE>")})
}

fn idle(subagent: &str, response: &str) -> Value {
    let text = format!(
        "Subagent {subagent} has gone idle. This was the subagent's most recent response: {response}"
    );
    message("system", &text)
}

/// What agy writes when it starts again, or when the user stopped everything.
fn stopped(reason: &str) -> Value {
    let text = format!(
        "[Notice] All your subagents and background tasks have been stopped due to {reason}."
    );
    message("system", &text)
}

fn start_subagent() -> [Value; 2] {
    [
        call(
            "invoke_subagent",
            &json!({"TypeName": "research", "Prompt": "Look."}),
        ),
        result("Created the following subagent:\n{\"conversationId\": \"child\"}\nIt will report."),
    ]
}

/// Which Turns start and end, and how.
fn turns(events: &[EventKind]) -> Vec<Option<TurnOutcome>> {
    let boundary = |event: &EventKind| match event {
        EventKind::TurnStarted { .. } => Some(None),
        EventKind::TurnFinished { outcome } => Some(Some(outcome.clone())),
        _ => None,
    };
    events.iter().filter_map(boundary).collect()
}

fn finished_calls(events: &[EventKind]) -> Vec<(ToolCallStatus, Option<Value>)> {
    let finished = |event: &EventKind| match event {
        EventKind::ToolCallFinished { status, result, .. } => Some((*status, result.clone())),
        _ => None,
    };
    events.iter().filter_map(finished).collect()
}

#[test]
fn a_result_whose_call_is_missing_is_kept_as_unrecognized() {
    let events = events(&[user(), Value::Null, result("OK"), answer("Done.")]);
    let unrecognized = events.iter().find_map(|event| match event {
        EventKind::Unrecognized { wire_type, raw } => Some((wire_type.as_deref(), raw)),
        _ => None,
    });
    let (wire_type, raw) = unrecognized.unwrap();
    assert_eq!(wire_type, Some("GENERIC"));
    assert_eq!(raw["step_index"], 2);
    assert_eq!(finished_calls(&events), []);
}

#[test]
fn an_unknown_record_is_kept_as_unrecognized() {
    let record = json!({"type": "HOLOGRAM", "content": "?"});
    let events = events(&[record]);
    let [EventKind::Unrecognized { wire_type, raw }] = &events[..] else {
        panic!("{events:?}");
    };
    assert_eq!(wire_type.as_deref(), Some("HOLOGRAM"));
    assert_eq!(raw["content"], "?");
}

#[test]
fn a_command_that_exits_with_an_error_failed() {
    let mut exited = result("Command exited with code 101.");
    exited["exit_code"] = 101.into();
    let run = call("run_command", &json!({"CommandLine": "cargo test"}));
    let events = events(&[user(), run, exited]);
    let text = Value::from("Command exited with code 101.");
    assert_eq!(
        finished_calls(&events),
        [(ToolCallStatus::Failed, Some(text))]
    );
}

#[test]
fn a_result_keeps_the_images_it_returned() {
    let media = json!([{"mime_type": "image/png", "uri": "file:///tmp/step_2_media_0.png"}]);
    let mut image = result("An image.");
    image["media"] = media.clone();
    let events = events(&[user(), call("read_file", &json!({"Path": "a.png"})), image]);
    let expected = json!({"content": "An image.", "media": media});
    assert_eq!(
        finished_calls(&events),
        [(ToolCallStatus::Completed, Some(expected))]
    );
}

#[test]
fn a_canceled_response_interrupts_the_turn_and_fails_its_calls() {
    let mut canceled = call("run_command", &json!({"CommandLine": "ls"}));
    canceled["status"] = "CANCELED".into();
    let events = events(&[user(), canceled, user(), answer("Done.")]);
    assert_eq!(finished_calls(&events), [(ToolCallStatus::Failed, None)]);
    assert_eq!(
        turns(&events),
        [
            None,
            Some(TurnOutcome::Interrupted),
            None,
            Some(TurnOutcome::Completed)
        ]
    );
}

/// `check_growth` in [`events`] fails when the growth check counts the last step, which gives no
/// event.
#[test]
fn an_empty_answer_is_no_growth() {
    let read = call("read_file", &json!({"Path": "a"}));
    let events = events(&[user(), read, result("a"), answer("")]);
    assert!(matches!(
        events.last(),
        Some(EventKind::ToolCallFinished { .. })
    ));
}

#[test]
fn a_message_during_a_turn_belongs_to_it() {
    let read = call("read_file", &json!({"Path": "a"}));
    let events = events(&[user(), read, result("a"), user(), answer("Done.")]);
    assert_eq!(turns(&events), [None, Some(TurnOutcome::Completed)]);
}

/// The notice that everything was stopped comes right after the first prompt that the new process
/// got, and is all that tells this prompt from one sent during the Turn.
#[test]
fn a_prompt_after_agy_was_killed_starts_its_own_turn() {
    let read = call("read_file", &json!({"Path": "a"}));
    let [start, started] = start_subagent();
    let killed: [&[Value]; 4] = [
        &[],
        std::slice::from_ref(&read),
        &[read.clone(), result("a")],
        &[start, started, answer("Waiting.")],
    ];
    for work in killed {
        for reasons in [
            &["server restart"][..],
            &["user force cancellation", "server restart"],
        ] {
            let notices: Vec<Value> = reasons.iter().map(|reason| stopped(reason)).collect();
            let events =
                events(&[&[user()], work, &[user()], &notices, &[answer("Done.")]].concat());
            assert_eq!(
                turns(&events),
                [
                    None,
                    Some(TurnOutcome::Interrupted),
                    None,
                    Some(TurnOutcome::Completed)
                ]
            );
            let second_turn = events
                .iter()
                .rposition(|event| {
                    *event
                        == EventKind::TurnStarted {
                            cause: TurnCause::Message,
                        }
                })
                .unwrap();
            assert!(matches!(
                events[second_turn + 1],
                EventKind::UserMessage { .. }
            ));
            // What the killed process was doing ends with its Turn.
            let ends = |event: &EventKind| {
                matches!(
                    event,
                    EventKind::ToolCallFinished { .. } | EventKind::SubagentFinished { .. }
                )
            };
            assert!(!events[second_turn..].iter().any(ends));
        }
    }
}

/// When a Subagent's report was waiting at the cancel, agy writes the notice that everything was
/// stopped before the next prompt instead of after it.
#[test]
fn a_stop_notice_before_a_prompt_interrupts_the_turn() {
    let read = call("read_file", &json!({"Path": "a"}));
    let [start, started] = start_subagent();
    let cases: [&[Value]; 3] = [
        &[start.clone(), started.clone(), idle("child", "CHILD-1")],
        &[start, started, answer("Waiting.")],
        std::slice::from_ref(&read),
    ];
    for work in cases {
        for reasons in [
            &["user force cancellation"][..],
            &["user force cancellation", "server restart"],
        ] {
            let notices: Vec<Value> = reasons.iter().map(|reason| stopped(reason)).collect();
            let events = events(&[&[user()], work, &notices, &[user(), answer("Done.")]].concat());
            assert_eq!(
                turns(&events),
                [
                    None,
                    Some(TurnOutcome::Interrupted),
                    None,
                    Some(TurnOutcome::Completed),
                ]
            );
            let second_turn = events
                .iter()
                .rposition(|event| {
                    *event
                        == EventKind::TurnStarted {
                            cause: TurnCause::Message,
                        }
                })
                .unwrap();
            let first_end = events
                .iter()
                .position(|event| {
                    *event
                        == EventKind::TurnFinished {
                            outcome: TurnOutcome::Interrupted,
                        }
                })
                .unwrap();
            assert!(first_end < second_turn);
            let expected_notices: Vec<EventKind> = reasons
                .iter()
                .map(|reason| EventKind::Notice {
                    level: NoticeLevel::Info,
                    text: format!(
                        "[Notice] All your subagents and background tasks have been stopped due to {reason}."
                    ),
                })
                .collect();
            let first_turn_notices: Vec<EventKind> = events[..first_end]
                .iter()
                .filter(|event| matches!(event, EventKind::Notice { .. }))
                .cloned()
                .collect();
            // The first stop notice ends Turn 1 immediately (no lookahead); any consecutive stop
            // notice sits between Turn 1 and Turn 2 rather than inside Turn 2.
            assert_eq!(first_turn_notices, &expected_notices[..1]);
            let before_second_turn: Vec<EventKind> = events[..second_turn]
                .iter()
                .filter(|event| matches!(event, EventKind::Notice { .. }))
                .cloned()
                .collect();
            assert_eq!(before_second_turn, expected_notices);
            assert!(matches!(
                events[second_turn + 1],
                EventKind::UserMessage { .. }
            ));
            let ends = |event: &EventKind| {
                matches!(
                    event,
                    EventKind::ToolCallFinished { .. } | EventKind::SubagentFinished { .. }
                )
            };
            assert!(!events[second_turn..].iter().any(ends));
        }
    }
}

#[test]
fn stop_notice_suppression_covers_only_the_prompts_system_messages() {
    let [start, started] = start_subagent();
    // An idle report between the prompt and its trailing stop notice does not cause the stop
    // notice to interrupt the prompt's Turn.
    let interleaved = events(&[
        user(),
        start.clone(),
        started.clone(),
        user(),
        idle("child", "CHILD-1"),
        stopped("server restart"),
        answer("Done."),
    ]);
    assert_eq!(
        turns(&interleaved),
        [
            None,
            Some(TurnOutcome::Interrupted),
            None,
            Some(TurnOutcome::Completed),
        ]
    );
    // Once a non-system record follows the prompt, a later stop notice interrupts that Turn.
    let later_stop = events(&[
        user(),
        start,
        started,
        user(),
        stopped("server restart"),
        call("read_file", &json!({"Path": "a"})),
        stopped("user force cancellation"),
        user(),
        answer("Done."),
    ]);
    assert_eq!(
        turns(&later_stop),
        [
            None,
            Some(TurnOutcome::Interrupted),
            None,
            Some(TurnOutcome::Interrupted),
            None,
            Some(TurnOutcome::Completed),
        ]
    );
}

/// Only a Subagent gets its task from another conversation.
#[test]
fn a_message_from_an_unknown_conversation_is_not_the_users() {
    let events = events(&[user(), answer("Done."), message("stranger", "Hello.")]);
    let notice = EventKind::Notice {
        level: NoticeLevel::Info,
        text: "Hello.".to_owned(),
    };
    assert_eq!(events.last(), Some(&notice));
}

/// Nobody has to write a message for this Turn: the end of a background task wakes agy.
#[test]
fn agy_going_on_after_its_answer_starts_another_turn() {
    let events = events(&[
        user(),
        answer("The server is up."),
        message("conversation/task-4", "Task id 4 finished."),
        answer("The server stopped."),
    ]);
    assert_eq!(
        turns(&events),
        [
            None,
            Some(TurnOutcome::Completed),
            None,
            Some(TurnOutcome::Completed)
        ]
    );
}

#[test]
fn stopped_subagents_no_longer_hold_up_the_turn() {
    let [start, started] = start_subagent();
    let kill = [
        call("manage_subagents", &json!({"Action": "kill_all"})),
        result("Successfully killed 1 subagent(s)."),
    ];
    let kill_one = [
        call(
            "manage_subagents",
            &json!({"Action": "kill", "ConversationIds": ["child"]}),
        ),
        result("Successfully killed 1 subagent(s)."),
    ];
    let restart = [stopped("server restart")];
    // `manage_subagents` kills keep the Turn open until the next answer; a stop notice interrupts
    // the open Turn so the later answer starts a new Turn.
    for (stop, expected_turns) in [
        (&kill[..], &[None, Some(TurnOutcome::Completed)][..]),
        (&kill_one[..], &[None, Some(TurnOutcome::Completed)][..]),
        (
            &restart[..],
            &[
                None,
                Some(TurnOutcome::Interrupted),
                None,
                Some(TurnOutcome::Completed),
            ][..],
        ),
    ] {
        let begin = [user(), start.clone(), started.clone(), answer("Waiting.")];
        let events = events(&[&begin[..], stop, &[answer("Done.")]].concat());
        let outcomes: Vec<&SubagentOutcome> = events
            .iter()
            .filter_map(|event| match event {
                EventKind::SubagentFinished { outcome, .. } => Some(outcome),
                _ => None,
            })
            .collect();
        assert_eq!(outcomes, [&SubagentOutcome::Stopped]);
        assert_eq!(turns(&events), expected_turns);
    }
}

#[test]
fn a_subagent_that_gets_another_task_holds_up_the_turn_again() {
    let [start, started] = start_subagent();
    let events = events(&[
        user(),
        start,
        started,
        message("child", "Which file?"),
        call(
            "send_message",
            &json!({"Recipient": "child", "Message": "lib.rs"}),
        ),
        result("Message sent."),
        answer("Waiting."),
        message("child", "No problems."),
        answer("Done."),
    ]);
    assert_eq!(turns(&events), [None, Some(TurnOutcome::Completed)]);
}

/// Agy's index knows which conversations are Subagents. A conversation it doesn't list yet is
/// one when another conversation gave it its first task.
#[test]
fn a_subagent_missing_from_the_index_still_has_its_scope() {
    let home = Home::empty();
    let mut task = message("parent", "Look.");
    task["step_index"] = 0.into();
    home.write_transcript(ID, &[task]);
    let events = checked_read(&home);
    let [event] = &events[..] else {
        panic!("{events:?}");
    };
    assert_eq!(event.event.scope, Some(SubagentScope::new(ID)));
}

#[test]
fn a_known_record_with_an_unknown_shape_is_kept_as_unrecognized() {
    let mut drifted = answer("");
    drifted["content"] = json!({"text": "Hello."});
    let events = events(&[user(), drifted, answer("Done.")]);
    let unrecognized: Vec<_> = events
        .iter()
        .filter(|event| matches!(event, EventKind::Unrecognized { wire_type: Some(kind), .. } if kind == "PLANNER_RESPONSE"))
        .collect();
    assert_eq!(unrecognized.len(), 1);
    assert_eq!(turns(&events), [None, Some(TurnOutcome::Completed)]);
}

#[test]
fn a_compaction_and_an_error_become_notices() {
    let compaction = json!({"type": "CHECKPOINT", "content": "# Resuming from a compaction"});
    let error = json!({"type": "ERROR_MESSAGE", "content": "Error: model output error"});
    let events = events(&[compaction, error]);
    let notice = |level, text: &str| EventKind::Notice {
        level,
        text: text.to_owned(),
    };
    assert_eq!(
        events,
        [
            notice(NoticeLevel::Info, "Antigravity compacted the conversation."),
            notice(NoticeLevel::Error, "Error: model output error"),
        ]
    );
}

fn finished_subagents(events: &[EventKind]) -> Vec<(&str, SubagentOutcome, Option<&str>)> {
    events
        .iter()
        .filter_map(|event| match event {
            EventKind::SubagentFinished {
                subagent,
                outcome,
                result,
            } => Some((subagent.as_str(), outcome.clone(), result.as_deref())),
            _ => None,
        })
        .collect()
}

#[test]
fn a_subagent_that_goes_idle_completes_with_its_response_and_ends_the_turn() {
    let [start, started] = start_subagent();
    let events = events(&[
        user(),
        start,
        started,
        answer("Waiting."),
        idle("child", "No problems."),
        answer("Done."),
    ]);
    assert_eq!(
        finished_subagents(&events),
        [("child", SubagentOutcome::Completed, Some("No problems."))]
    );
    assert_eq!(turns(&events), [None, Some(TurnOutcome::Completed)]);
}

#[test]
fn an_idle_report_after_a_direct_message_does_not_complete_the_same_run_twice() {
    let [start, started] = start_subagent();
    let events = events(&[
        user(),
        start,
        started,
        answer("Waiting."),
        message("child", "Answer 1"),
        idle("child", "Trailing text 1"),
        answer("Done 1."),
        // A later idle report without another direct message (for example after the root
        // messaged a nested Subagent) still completes that run.
        idle("child", "Answer 2"),
        // And after this conversation sends another message, the next idle report completes it.
        call(
            "send_message",
            &json!({"Recipient": "child", "Message": "More"}),
        ),
        result("Message sent."),
        answer("Waiting 2."),
        idle("child", "Answer 3"),
        answer("Done 2."),
    ]);
    assert_eq!(
        finished_subagents(&events),
        [
            ("child", SubagentOutcome::Completed, Some("Answer 1")),
            ("child", SubagentOutcome::Completed, Some("Answer 2")),
            ("child", SubagentOutcome::Completed, Some("Answer 3")),
        ]
    );
    assert_eq!(
        turns(&events),
        [
            None,
            Some(TurnOutcome::Completed),
            None,
            Some(TurnOutcome::Completed),
        ]
    );
}

#[test]
fn idle_reports_keep_the_turn_open_until_every_subagent_is_idle() {
    let start_two = [
        call(
            "invoke_subagent",
            &json!({"TypeName": "research", "Prompt": "One."}),
        ),
        result("Created the following subagent:\n{\"conversationId\": \"first\"}\nIt will report."),
        call(
            "invoke_subagent",
            &json!({"TypeName": "research", "Prompt": "Two."}),
        ),
        result(
            "Created the following subagent:\n{\"conversationId\": \"second\"}\nIt will report.",
        ),
    ];
    let body = "All your subagents look fine.\nLine 2.";
    let events = events(
        &[
            &[user()],
            &start_two[..],
            &[
                answer("Waiting."),
                idle("first", body),
                answer("Still waiting."),
                idle("second", "Finished."),
                answer("Done."),
            ],
        ]
        .concat(),
    );
    assert_eq!(
        finished_subagents(&events),
        [
            ("first", SubagentOutcome::Completed, Some(body)),
            ("second", SubagentOutcome::Completed, Some("Finished.")),
        ]
    );
    assert_eq!(turns(&events), [None, Some(TurnOutcome::Completed)]);
}

#[test]
fn only_strict_system_idle_reports_for_known_subagents_complete_them() {
    let [start, started] = start_subagent();
    let empty = idle("child", "");
    let bare_colon = message(
        "system",
        "Subagent child has gone idle. This was the subagent's most recent response:",
    );
    let prefix_mismatch =
        "Note: Subagent child has gone idle. This was the subagent's most recent response: Hi";
    let missing_separator =
        "Subagent child has gone idle. This was the subagent's most recent response:Hi";
    let newline_separator =
        "Subagent child has gone idle. This was the subagent's most recent response:\nNext line.";
    let unknown_id =
        "Subagent other has gone idle. This was the subagent's most recent response: Hi";
    let spaced_id = "Subagent a b has gone idle. This was the subagent's most recent response: Hi";
    let wrong_sender =
        "Subagent child has gone idle. This was the subagent's most recent response: Hi";

    let events = events(&[
        user(),
        start,
        started,
        message("system", prefix_mismatch),
        message("system", missing_separator),
        message("system", newline_separator),
        message("system", unknown_id),
        message("system", spaced_id),
        message("other", wrong_sender),
        empty,
        bare_colon,
        answer("Done."),
    ]);
    let notices: Vec<_> = events
        .iter()
        .filter_map(|event| match event {
            EventKind::Notice {
                level: NoticeLevel::Info,
                text,
            } => Some(text.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(
        notices,
        [
            prefix_mismatch,
            missing_separator,
            newline_separator,
            unknown_id,
            spaced_id,
            wrong_sender,
        ]
    );
    assert_eq!(
        finished_subagents(&events),
        [
            ("child", SubagentOutcome::Completed, Some("")),
            ("child", SubagentOutcome::Completed, Some("")),
        ]
    );
    assert_eq!(turns(&events), [None, Some(TurnOutcome::Completed)]);
}

#[test]
fn a_steer_before_an_idle_report_mentioning_all_subagents_does_not_interrupt_the_turn() {
    let [start, started] = start_subagent();
    let body = "All your subagents look fine.";
    let events = events(&[
        user(),
        start,
        started,
        answer("Waiting."),
        user(),
        idle("child", body),
        answer("Done."),
    ]);
    assert_eq!(
        finished_subagents(&events),
        [("child", SubagentOutcome::Completed, Some(body))]
    );
    assert_eq!(turns(&events), [None, Some(TurnOutcome::Completed)]);
}

#[test]
fn an_unknown_idle_report_mentioning_all_subagents_does_not_stop_running_subagents() {
    let [start, started] = start_subagent();
    let unknown_text = "Subagent other has gone idle. This was the subagent's most recent response: All your subagents look fine.";
    let events = events(&[
        user(),
        start,
        started,
        answer("Waiting."),
        idle("other", "All your subagents look fine."),
        idle("child", "Done."),
        answer("All done."),
    ]);
    assert_eq!(
        finished_subagents(&events),
        [("child", SubagentOutcome::Completed, Some("Done."))]
    );
    assert!(events.contains(&EventKind::Notice {
        level: NoticeLevel::Info,
        text: unknown_text.to_owned(),
    }));
    assert_eq!(turns(&events), [None, Some(TurnOutcome::Completed)]);
}
