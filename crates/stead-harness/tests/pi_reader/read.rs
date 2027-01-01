use serde_json::json;
use stead_harness::reader::{GrowthCheck, ReaderError, SessionReader};
use stead_harness::{
    Anchor, ContentBlock, Cost, EventKind, MessageId, ReasoningId, Timestamp, ToolCallId,
    ToolCallStatus, ToolImage, ToolKind, TurnCause, TurnOutcome,
};

use crate::home::{
    DIR, Home, anchor, anchors, answer, assistant, call, fixtures, id, kinds, message, said,
    tool_result, turns, user,
};

fn usage(turns: u64) -> EventKind {
    EventKind::TurnUsage {
        input_tokens: 400 * turns,
        cache_read_tokens: 600 * turns,
        cache_write_tokens: 0,
        output_tokens: 20 * turns,
        model: "scripted/small".to_owned(),
        cost: Some(Cost {
            nanos: 560_000 * turns,
            currency: "USD".to_owned(),
        }),
        speed: None,
    }
}

fn prompt(text: &str) -> EventKind {
    EventKind::UserMessage {
        command_id: None,
        content: vec![ContentBlock::text(text)],
    }
}

fn text(message: &str, delta: &str) -> [EventKind; 2] {
    let message_id = MessageId::new(message);
    [
        EventKind::AssistantMessageStarted {
            message_id: message_id.clone(),
        },
        EventKind::AssistantTextDelta {
            message_id,
            delta: delta.to_owned(),
        },
    ]
}

fn text_finished(message: &str) -> EventKind {
    EventKind::AssistantMessageFinished {
        message_id: MessageId::new(message),
    }
}

fn thought(reasoning: &str, delta: &str) -> [EventKind; 2] {
    let reasoning_id = ReasoningId::new(reasoning);
    [
        EventKind::ReasoningStarted {
            reasoning_id: reasoning_id.clone(),
        },
        EventKind::ReasoningDelta {
            reasoning_id,
            delta: delta.to_owned(),
        },
    ]
}

fn thought_finished(reasoning: &str) -> EventKind {
    EventKind::ReasoningFinished {
        reasoning_id: ReasoningId::new(reasoning),
    }
}

#[test]
fn a_session_reads_as_the_events_the_adapter_would_emit() {
    let home = Home::pinned();
    let events = home.reader().read(&id("pi-tools"), None).unwrap();

    // The message timestamps in the fixture name the text and reasoning blocks.
    let stamps: Vec<String> = fs_timestamps(&home);
    let [first, calls, last] = stamps.as_slice() else {
        panic!("three assistant messages, not {stamps:?}");
    };
    let block = |stamp: &str, index: usize| format!("{stamp}:{index}");

    let mut expected = vec![(
        None,
        EventKind::TurnStarted {
            cause: TurnCause::Message,
        },
    )];
    let mut push = |anchor: Option<&'static str>, kinds: Vec<EventKind>| {
        expected.extend(kinds.into_iter().map(|kind| (anchor, kind)));
    };
    push(Some("u1"), vec![prompt("Hello")]);
    push(
        None,
        thought(&block(first, 0), "Thinking about it.").to_vec(),
    );
    push(None, text(&block(first, 1), "Answer to Hello.").to_vec());
    push(
        Some("a1"),
        vec![
            thought_finished(&block(first, 0)),
            text_finished(&block(first, 1)),
            usage(1),
            completed(),
        ],
    );
    push(
        None,
        vec![EventKind::TurnStarted {
            cause: TurnCause::Message,
        }],
    );
    push(Some("u2"), vec![prompt("Run the tools")]);
    push(None, text(&block(calls, 0), "Running them.").to_vec());
    push(Some("a2"), vec![text_finished(&block(calls, 0))]);
    push(
        Some("a2"),
        vec![
            EventKind::ToolCallStarted {
                call_id: ToolCallId::new("call_bash"),
                tool_name: "bash".to_owned(),
                tool_kind: ToolKind::Command,
                input: json!({"command": "echo hello"}),
                title: "echo hello".to_owned(),
            },
            EventKind::ToolCallStarted {
                call_id: ToolCallId::new("call_read"),
                tool_name: "read".to_owned(),
                tool_kind: ToolKind::Read,
                input: json!({"path": "missing.txt"}),
                title: "missing.txt".to_owned(),
            },
        ],
    );
    let missing = "ENOENT: no such file or directory, access '/work/missing.txt'";
    push(
        Some("t1"),
        vec![
            EventKind::ToolOutputDelta {
                call_id: ToolCallId::new("call_bash"),
                delta: "hello\n".to_owned(),
            },
            EventKind::ToolCallFinished {
                call_id: ToolCallId::new("call_bash"),
                status: ToolCallStatus::Completed,
                result: Some(json!({"content": [{"type": "text", "text": "hello\n"}]})),
                images: Vec::new(),
            },
        ],
    );
    push(
        Some("t2"),
        vec![
            EventKind::ToolOutputDelta {
                call_id: ToolCallId::new("call_read"),
                delta: missing.to_owned(),
            },
            EventKind::ToolCallFinished {
                call_id: ToolCallId::new("call_read"),
                status: ToolCallStatus::Failed,
                result: Some(json!({
                    "content": [{"type": "text", "text": missing}],
                    "details": {},
                })),
                images: Vec::new(),
            },
        ],
    );
    push(
        None,
        thought(&block(last, 0), "Thinking about it.").to_vec(),
    );
    push(
        None,
        text(&block(last, 1), "Answer to Run the tools.").to_vec(),
    );
    push(
        Some("a3"),
        vec![
            thought_finished(&block(last, 0)),
            text_finished(&block(last, 1)),
            usage(2),
            completed(),
        ],
    );
    push(
        None,
        vec![EventKind::TitleChanged {
            title: "Try the tools".to_owned(),
        }],
    );

    let entries = entry_ids(&home);
    let name = |anchor: Option<&str>| {
        anchor.map(|anchor| {
            let at = ["u1", "a1", "u2", "a2", "t1", "t2", "a3"]
                .iter()
                .position(|name| *name == anchor)
                .unwrap();
            entries[at].clone()
        })
    };
    let expected_kinds: Vec<&EventKind> = expected.iter().map(|(_, kind)| kind).collect();
    let kinds: Vec<&EventKind> = events.iter().map(|event| &event.event.kind).collect();
    assert_eq!(kinds, expected_kinds);
    let expected_anchors: Vec<Option<String>> =
        expected.iter().map(|(anchor, _)| name(*anchor)).collect();
    let got: Vec<Option<String>> = anchors(&events)
        .into_iter()
        .map(|anchor| anchor.map(str::to_owned))
        .collect();
    assert_eq!(got, expected_anchors);
    assert!(events.iter().all(|event| event.event.scope.is_none()));
}

fn completed() -> EventKind {
    EventKind::TurnFinished {
        outcome: TurnOutcome::Completed,
    }
}

/// The message entries of `pi-tools` with a role, from its file.
fn entries(home: &Home, roles: &[&str]) -> Vec<serde_json::Value> {
    std::fs::read_to_string(home.file("pi-tools"))
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str::<serde_json::Value>(line).unwrap())
        .filter(|entry| {
            let role = entry["message"]["role"].as_str();
            role.is_some_and(|role| roles.contains(&role))
        })
        .collect()
}

fn entry_ids(home: &Home) -> Vec<String> {
    entries(home, &["user", "assistant", "toolResult"])
        .iter()
        .map(|entry| entry["id"].as_str().unwrap().to_owned())
        .collect()
}

fn fs_timestamps(home: &Home) -> Vec<String> {
    entries(home, &["assistant"])
        .iter()
        .map(|entry| entry["message"]["timestamp"].to_string())
        .collect()
}

#[test]
fn events_carry_the_time_pi_recorded_their_entry() {
    let home = Home::empty();
    home.write("s", &[user("e1", None, "Hi")]);
    let events = home.reader().read(&id("s"), None).unwrap();
    // 2026-12-20T18:05:08Z, from GNU `date`.
    let recorded = Some(Timestamp::from_unix_millis(1_797_789_908_000));
    assert!(events.iter().all(|event| event.timestamp == recorded));
}

#[test]
fn a_session_that_is_not_there_is_not_found() {
    let home = Home::pinned();
    let read = home.reader().read(&id("nothing"), None);
    assert!(
        matches!(read, Err(ReaderError::SessionNotFound(_))),
        "{read:?}"
    );
}

#[test]
fn reading_from_an_anchor_leaves_out_every_event_of_its_entry() {
    let home = Home::pinned();
    let whole = home.reader().read(&id("pi-tools"), None).unwrap();
    let anchored: Vec<&Anchor> = whole
        .iter()
        .filter_map(|e| e.event.anchor.as_ref())
        .collect();
    assert!(anchored.len() > 5);
    for after in anchored {
        let rest = home.reader().read(&id("pi-tools"), Some(after)).unwrap();
        // Everything after the anchor's last event, less what else its entry held.
        let last = whole
            .iter()
            .rposition(|e| e.event.anchor.as_ref() == Some(after));
        assert!(whole.ends_with(&rest), "after {after:?}");
        assert!(rest.len() < whole.len() - last.unwrap(), "after {after:?}");
        assert!(rest.iter().all(|e| e.event.anchor.as_ref() != Some(after)));
    }
}

#[test]
fn what_a_rewind_left_behind_is_not_read() {
    let home = Home::pinned();
    let events = home.reader().read(&id("pi-branched"), None).unwrap();
    assert_eq!(
        said(&events),
        ["One", "Answer to One.", "Three", "Answer to Three."]
    );
}

#[test]
fn reading_after_an_anchor_on_a_branch_that_was_left_gives_only_what_came_since() {
    let home = Home::empty();
    home.write(
        "s",
        &[
            user("u1", None, "One"),
            answer("a1", "u1", "First"),
            user("u2", Some("a1"), "Two"),
            answer("a2", "u2", "Second"),
            // pi's `/tree` went back to the first answer.
            user("u3", Some("a1"), "Three"),
            answer("a3", "u3", "Third"),
        ],
    );
    let events = home.reader().read(&id("s"), Some(&anchor("a2"))).unwrap();
    assert_eq!(said(&events), ["Three", "Third"]);
    let whole = home.reader().read(&id("s"), None).unwrap();
    assert_eq!(said(&whole), ["One", "First", "Three", "Third"]);
}

#[test]
fn a_steering_message_stays_in_the_turn_it_went_into() {
    let home = Home::empty();
    home.write(
        "s",
        &[
            user("u1", None, "List"),
            call("a1", "u1", "c1"),
            tool_result("t1", "a1", "c1", "a.txt"),
            user("u2", Some("t1"), "Faster"),
            answer("a2", "u2", "Done"),
        ],
    );
    let events = home.reader().read(&id("s"), None).unwrap();
    assert_eq!(turns(&events), [None, Some(TurnOutcome::Completed)]);
}

#[test]
fn a_stored_result_keeps_its_images() {
    let home = Home::empty();
    let mut result = tool_result("t1", "a1", "c1", "Read image file");
    let blocks = result["message"]["content"].as_array_mut().unwrap();
    blocks.push(json!({"type": "image", "data": "iVBORw==", "mimeType": "image/png"}));
    home.write(
        "s",
        &[user("u1", None, "Look"), call("a1", "u1", "c1"), result],
    );
    let events = home.reader().read(&id("s"), None).unwrap();
    assert_eq!(
        kinds(&events).pop().unwrap(),
        EventKind::ToolCallFinished {
            call_id: ToolCallId::new("c1"),
            status: ToolCallStatus::Completed,
            result: Some(json!({"content": [
                {"type": "text", "text": "Read image file"},
                {"type": "image", "mimeType": "image/png"},
            ]})),
            images: vec![ToolImage {
                data: b"\x89PNG".to_vec(),
            }],
        }
    );
}

#[test]
fn a_call_pi_died_during_fails_when_the_conversation_goes_on() {
    let home = Home::empty();
    home.write("s", &[user("u1", None, "List"), call("a1", "u1", "c1")]);
    // Nothing says yet whether the call is still running.
    let open = home.reader().read(&id("s"), None).unwrap();
    assert_eq!(turns(&open), [None]);

    let path = home.file("s");
    Home::append(&path, &format!("{}\n", user("u2", Some("a1"), "Again")));
    let events = home.reader().read(&id("s"), Some(&anchor("a1"))).unwrap();
    assert_eq!(
        kinds(&events)[..3],
        [
            EventKind::ToolCallFinished {
                call_id: ToolCallId::new("c1"),
                status: ToolCallStatus::Failed,
                result: None,
                images: Vec::new(),
            },
            EventKind::TurnFinished {
                outcome: TurnOutcome::Interrupted
            },
            EventKind::TurnStarted {
                cause: TurnCause::Message
            },
        ]
    );
    // They came with the prompt's entry, which a Rewind to them must not keep.
    assert_eq!(anchors(&events), [None, None, None, Some("u2")]);
}

#[test]
fn a_failed_or_aborted_answer_ends_its_turn_as_such() {
    let home = Home::empty();
    let mut failed = assistant("a1", "u1", "error", json!([]));
    failed["message"]["errorMessage"] = json!("overloaded");
    home.write(
        "s",
        &[
            user("u1", None, "One"),
            failed,
            user("u2", Some("a1"), "Two"),
            assistant("a2", "u2", "aborted", json!([])),
        ],
    );
    let events = home.reader().read(&id("s"), None).unwrap();
    let error = "overloaded".to_owned();
    assert_eq!(
        turns(&events),
        [
            None,
            Some(TurnOutcome::Failed { error }),
            None,
            Some(TurnOutcome::Interrupted)
        ]
    );
}

#[test]
fn a_line_pi_is_still_writing_and_a_broken_one_are_left_out() {
    let home = Home::empty();
    let path = home.write("s", &[user("u1", None, "One")]);
    Home::append(&path, "{\"type\":\"mess\n");
    let whole = answer("a1", "u1", "Answer").to_string();
    Home::append(&path, &whole);
    let events = home.reader().read(&id("s"), None).unwrap();
    assert_eq!(said(&events), ["One"]);
    Home::append(&path, "\n");
    let events = home.reader().read(&id("s"), None).unwrap();
    assert_eq!(said(&events), ["One", "Answer"]);
}

#[test]
fn an_entry_of_a_kind_the_reader_does_not_know_is_reported_as_unrecognized() {
    let home = Home::empty();
    let odd = json!({"type": "hologram", "id": "h1", "parentId": null});
    home.write("s", std::slice::from_ref(&odd));
    let events = home.reader().read(&id("s"), None).unwrap();
    assert_eq!(
        kinds(&events),
        [EventKind::Unrecognized {
            wire_type: Some("hologram".to_owned()),
            raw: odd,
        }]
    );
}

#[test]
fn an_anchor_the_session_does_not_hold_is_not_found() {
    let home = Home::pinned();
    for after in [anchor("nothing"), Anchor::claude_uuid("u1")] {
        let read = home.reader().read(&id("pi-tools"), Some(&after));
        assert!(
            matches!(read, Err(ReaderError::AnchorNotFound(_))),
            "{read:?}"
        );
    }
}

#[test]
fn a_session_in_format_version_1_is_flagged() {
    let home = Home::empty();
    let header = json!({"type": "session", "id": "old", "cwd": "/work"});
    home.write_lines(
        &format!("{DIR}/2026-01-01T00-00-00-000Z_old.jsonl"),
        &[header],
    );
    let read = home.reader().read(&id("old"), None);
    assert!(matches!(read, Err(ReaderError::Flagged(_))), "{read:?}");
}

#[test]
fn reading_the_pinned_sessions_gives_the_pinned_events() {
    let home = Home::pinned();
    let update = std::env::var_os("UPDATE_HARNESS_EVENTS").is_some();
    for session in ["pi-tools", "pi-branched", "pi-fork"] {
        let events = home.reader().read(&id(session), None).unwrap();
        let lines: String = events
            .iter()
            .map(|event| format!("{}\n", serde_json::to_string(event).unwrap()))
            .collect();
        let pinned = fixtures().join(format!("{session}.events.jsonl"));
        if update {
            std::fs::write(&pinned, &lines).unwrap();
        }
        assert_eq!(
            lines,
            std::fs::read_to_string(&pinned).unwrap(),
            "{session}"
        );
    }
}

#[test]
fn the_calls_of_an_answer_that_failed_or_was_aborted_are_left_out_as_pi_never_runs_them() {
    let home = Home::empty();
    let mut aborted = call("a1", "u1", "c1");
    aborted["message"]["stopReason"] = json!("aborted");
    home.write("s", &[user("u1", None, "List"), aborted]);
    let events = home.reader().read(&id("s"), None).unwrap();
    assert_eq!(
        kinds(&events)[2..],
        [EventKind::TurnFinished {
            outcome: TurnOutcome::Interrupted
        }]
    );
}

#[test]
fn a_role_that_version_2_named_otherwise_holds_nothing_either() {
    let home = Home::empty();
    let hook = json!({"role": "hookMessage", "content": "from a hook", "timestamp": 1});
    home.write(
        "s",
        &[user("u1", None, "One"), message("h1", Some("u1"), hook)],
    );
    let events = home.reader().read(&id("s"), Some(&anchor("u1"))).unwrap();
    assert_eq!(events, []);
    assert!(!home.reader().has_grown(&id("s"), &anchor("u1")).unwrap());
}
