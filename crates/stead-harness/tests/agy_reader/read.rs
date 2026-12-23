//! Reading conversations, whole and from an anchor.

use std::fs;

use stead_harness::reader::{FlagReason, ReaderError, SessionEvent, SessionReader};
use stead_harness::{Anchor, EventKind, NativeSessionId, ToolCallStatus};

use crate::home::{Home, fixtures};

pub const MAIN: &str = "00000000-0000-4000-8000-000000000001";
pub const SUBAGENT: &str = "00000000-0000-4000-8000-000000000002";
pub const FORK: &str = "00000000-0000-4000-8000-000000000003";
pub const FLAGGED: &str = "00000000-0000-4000-8000-000000000004";

pub fn read(home: &Home, conversation: &str, after: Option<u64>) -> Vec<SessionEvent> {
    let after = after.map(|step| Anchor::agy_step_index(step.to_string()));
    home.reader()
        .read(&NativeSessionId::new(conversation), after.as_ref())
        .unwrap()
}

/// Compares a pinned conversation's events with `<conversation>.events.jsonl`. After a
/// deliberate change to them, rewrite the files with `UPDATE_HARNESS_EVENTS=1` and review the
/// diff.
#[test]
fn pinned_conversations_give_the_pinned_events() {
    let home = Home::pinned();
    for conversation in [MAIN, SUBAGENT, FORK] {
        let events: String = read(&home, conversation, None)
            .iter()
            .map(|event| serde_json::to_string(event).unwrap() + "\n")
            .collect();
        let path = fixtures().join(format!("{conversation}.events.jsonl"));
        if std::env::var_os("UPDATE_HARNESS_EVENTS").is_some() {
            fs::write(&path, &events).unwrap();
        }
        assert_eq!(events, fs::read_to_string(&path).unwrap(), "{conversation}");
    }
}

/// A catch-up may start after any step, also between a tool call and its result or after a step
/// that the transcript skips.
#[test]
fn reading_from_an_anchor_gives_the_rest_of_the_whole_read() {
    let home = Home::pinned();
    for (conversation, last_step) in [(MAIN, 15), (SUBAGENT, 5), (FORK, 11)] {
        let whole = read(&home, conversation, None);
        for after in 0..=last_step {
            let is_later = |event: &&SessionEvent| {
                let anchor = event.event.anchor.as_ref().unwrap();
                anchor.value.parse::<u64>().unwrap() > after
            };
            let rest: Vec<SessionEvent> = whole.iter().filter(is_later).cloned().collect();
            assert_eq!(
                read(&home, conversation, Some(after)),
                rest,
                "{conversation} after step {after}"
            );
        }
    }
}

#[test]
fn a_result_goes_to_the_call_at_its_position_when_an_earlier_result_is_missing() {
    let home = Home::pinned();
    // Step 11 calls read_file and edit_file. Step 12 is missing and step 13 failed.
    let events = read(&home, MAIN, Some(10));
    let mut tools = Vec::new();
    for event in events {
        match event.event.kind {
            EventKind::ToolCallStarted {
                call_id, tool_name, ..
            } => tools.push((call_id, tool_name, None)),
            EventKind::ToolCallFinished {
                call_id,
                status,
                result,
            } => {
                let call = tools.iter_mut().find(|(id, ..)| *id == call_id).unwrap();
                call.2 = Some((status, result));
            }
            _ => {}
        }
    }
    let failed = |tool: &str| {
        let (_, _, outcome) = tools.iter().find(|(_, name, _)| name == tool).unwrap();
        let (status, result) = outcome.clone().unwrap();
        assert_eq!(status, ToolCallStatus::Failed);
        result
    };
    assert_eq!(failed("read_file"), None);
    assert_eq!(
        failed("edit_file").unwrap(),
        "Encountered error in step execution: file does not exist"
    );
}

/// A Subagent's scope is its native session id, which is all a catch-up needs to read on.
#[test]
fn a_subagents_own_events_carry_the_scope_its_parent_reported() {
    let home = Home::pinned();
    let subagent = read(&home, MAIN, None)
        .into_iter()
        .find_map(|event| match event.event.kind {
            EventKind::SubagentStarted { subagent, .. } => Some(subagent),
            _ => None,
        })
        .unwrap();

    let events = read(&home, subagent.as_str(), Some(2));
    assert!(!events.is_empty());
    for event in events {
        assert_eq!(event.event.scope.as_ref(), Some(&subagent));
    }
}

#[test]
fn a_conversation_without_a_transcript_is_flagged() {
    let home = Home::pinned();
    let session = NativeSessionId::new(FLAGGED);
    let error = home.reader().read(&session, None).unwrap_err();
    assert!(
        matches!(error, ReaderError::Flagged(FlagReason::MissingTranscript)),
        "{error}"
    );
}

#[test]
fn an_unreadable_record_flags_the_conversation() {
    let home = Home::pinned();
    let path = home.transcript(MAIN);
    let text = fs::read_to_string(&path).unwrap();
    fs::write(&path, text.replacen("}\n{", "}{", 1)).unwrap();
    let session = NativeSessionId::new(MAIN);
    let error = home.reader().read(&session, None).unwrap_err();
    assert!(
        matches!(&error, ReaderError::Flagged(FlagReason::Undecodable { detail })
            if detail.starts_with("line 1: ")),
        "{error}"
    );
}

#[test]
fn a_record_that_is_still_being_written_is_left_for_later() {
    let home = Home::pinned();
    let path = home.transcript(MAIN);
    let text = fs::read_to_string(&path).unwrap();
    let whole = read(&home, MAIN, None);
    let last_line = text.trim_end().rfind('\n').unwrap() + 1;

    fs::write(&path, &text[..last_line + 40]).unwrap();
    let partial = read(&home, MAIN, None);
    assert!(partial.len() < whole.len());

    fs::write(&path, &text).unwrap();
    let rest = read(&home, MAIN, Some(14));
    assert_eq!([partial, rest].concat(), whole);
}

#[test]
fn an_unknown_conversation_is_not_found() {
    let home = Home::pinned();
    let outside = format!("../brain/{MAIN}");
    for id in [
        "00000000-0000-4000-8000-000000000009",
        "",
        ".",
        "..",
        &outside,
    ] {
        let session = NativeSessionId::new(id);
        let error = home.reader().read(&session, None).unwrap_err();
        assert!(
            matches!(error, ReaderError::SessionNotFound(_)),
            "{id:?}: {error}"
        );
    }
}

#[test]
fn an_anchor_the_conversation_does_not_hold_is_not_found() {
    let home = Home::pinned();
    let session = NativeSessionId::new(MAIN);
    let anchors = [
        Anchor::agy_step_index("16"),
        Anchor::agy_step_index("x"),
        Anchor::pi_entry_id("3"),
    ];
    for anchor in anchors {
        let error = home.reader().read(&session, Some(&anchor)).unwrap_err();
        assert!(
            matches!(&error, ReaderError::AnchorNotFound(missing) if *missing == anchor),
            "{error}"
        );
    }
}
