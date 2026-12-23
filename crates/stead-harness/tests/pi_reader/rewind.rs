//! Where a Turn was left: reading on after a Rewind or pi's `/tree`, and what a Thread already
//! holds when nothing was added to its conversation.

use serde_json::{Value, json};
use stead_harness::reader::{GrowthCheck, SessionEvent, SessionReader};
use stead_harness::{EventKind, TurnOutcome};

use crate::home::{
    Home, anchor, answer, assistant, call, id, kinds, message, said, tool_result, turns, user,
};
use crate::running::{adapter, ask};

/// The marker the Stead pi extension leaves after the entry a Rewind kept last.
pub fn marker(entry: &str, kept: &str) -> Value {
    json!({
        "type": "custom",
        "customType": "stead",
        "data": {"rewoundTo": kept},
        "id": entry,
        "parentId": kept,
    })
}

fn name(entry: &str, parent: &str, name: &str) -> Value {
    json!({"type": "session_info", "id": entry, "parentId": parent, "name": name})
}

/// An answer that was cut before it said anything.
fn cut(entry: &str, parent: &str, stop: &str) -> Value {
    assistant(entry, parent, stop, json!([]))
}

/// A Turn with one call: `u1`, `a1` calls, `t1` answers and `a2` ends it.
fn tool_turn() -> Vec<Value> {
    vec![
        user("u1", None, "List"),
        call("a1", "u1", "c1"),
        tool_result("t1", "a1", "c1", "a.txt"),
        answer("a2", "t1", "Listed"),
    ]
}

fn last_anchor(events: &[SessionEvent]) -> String {
    let anchors = events.iter().rev();
    let mut anchors = anchors.filter_map(|event| event.event.anchor.as_ref());
    anchors.next().unwrap().value.clone()
}

#[test]
fn what_only_finishes_the_last_message_is_no_growth() {
    let interrupted_tool = vec![
        user("u1", None, "List"),
        call("a1", "u1", "c1"),
        tool_result("t1", "a1", "c1", "aborted"),
        cut("a2", "t1", "aborted"),
    ];
    let failed_without_output = vec![user("u1", None, "List"), cut("a1", "u1", "error")];
    let mut rewound_to_a_call = tool_turn();
    rewound_to_a_call.push(marker("m1", "t1"));
    let mut named = tool_turn();
    named.push(name("n1", "a2", "Files"));

    for (case, entries) in [
        ("an interrupt during a tool", interrupted_tool),
        ("an error without content", failed_without_output),
        ("a Rewind to a calling message", rewound_to_a_call),
        ("a name at the end", named),
    ] {
        let home = Home::empty();
        home.write("s", &entries);
        let whole = home.reader().read(&id("s"), None).unwrap();
        let after = anchor(&last_anchor(&whole));
        let read = home.reader().read(&id("s"), Some(&after)).unwrap();
        assert_eq!(read, [], "{case}");
        assert!(
            !home.reader().has_grown(&id("s"), &after).unwrap(),
            "{case}"
        );
    }
}

#[test]
fn what_finished_the_anchored_work_is_not_read_again_before_a_new_prompt() {
    let home = Home::empty();
    home.write(
        "s",
        &[
            user("u1", None, "List"),
            call("a1", "u1", "c1"),
            tool_result("t1", "a1", "c1", "aborted"),
            cut("a2", "t1", "aborted"),
            // A name is kept, since nothing else would say it.
            name("n1", "a2", "Files"),
            user("u2", Some("n1"), "Again"),
        ],
    );
    let events = home.reader().read(&id("s"), Some(&anchor("a1"))).unwrap();
    assert_eq!(
        kinds(&events)[..2],
        [
            EventKind::TitleChanged {
                title: "Files".to_owned()
            },
            EventKind::TurnStarted,
        ]
    );
    assert_eq!(said(&events), ["Again"]);
    assert_eq!(turns(&events), [None]);
}

#[test]
fn results_the_model_or_a_steering_message_goes_on_from_are_read() {
    for next in [answer("x", "t1", "Listed"), user("x", Some("t1"), "Faster")] {
        let home = Home::empty();
        let mut entries = tool_turn()[..3].to_vec();
        entries.push(next);
        home.write("s", &entries);
        let events = home.reader().read(&id("s"), Some(&anchor("a1"))).unwrap();
        assert!(
            matches!(events[0].event.kind, EventKind::ToolOutputDelta { .. }),
            "{events:?}"
        );
    }
}

#[test]
fn an_answer_that_said_nothing_after_a_prompt_is_part_of_reading_that_prompt() {
    let home = Home::empty();
    home.write("s", &[user("u1", None, "One"), cut("a1", "u1", "error")]);
    let events = home.reader().read(&id("s"), None).unwrap();
    assert!(matches!(
        turns(&events)[..],
        [None, Some(TurnOutcome::Failed { .. })]
    ));
}

/// The three ways to leave a Turn in its middle, each followed by a prompt: the entries, and
/// the anchor the Thread ends at.
fn left_mid_turn() -> [(&'static str, Vec<Value>, &'static str); 3] {
    let then_prompt = |mut entries: Vec<Value>, parent: &str| {
        entries.push(user("u3", Some(parent), "Instead"));
        entries.push(answer("a3", "u3", "Sure"));
        entries
    };

    let mut to_a_call = tool_turn();
    to_a_call.push(marker("m1", "t1"));

    let mut to_a_prompt = vec![
        user("u1", None, "Hi"),
        answer("a1", "u1", "Hello"),
        user("u2", Some("a1"), "List"),
        answer("a2", "u2", "Listed"),
    ];
    to_a_prompt.push(marker("m1", "u2"));

    [
        (
            "a Rewind to a calling message",
            then_prompt(to_a_call, "m1"),
            "a1",
        ),
        ("a Rewind to a prompt", then_prompt(to_a_prompt, "m1"), "u2"),
        // pi's `/tree` leaves no marker.
        (
            "a `/tree` to a tool result",
            then_prompt(tool_turn(), "t1"),
            "a1",
        ),
    ]
}

/// The Turn that was left and the one the prompt starts.
fn interrupted_then_completed() -> [Option<TurnOutcome>; 4] {
    [
        None,
        Some(TurnOutcome::Interrupted),
        None,
        Some(TurnOutcome::Completed),
    ]
}

#[test]
fn a_prompt_after_a_turn_was_left_starts_a_new_one() {
    for (case, entries, after) in left_mid_turn() {
        let home = Home::empty();
        home.write("s", &entries);
        let whole = home.reader().read(&id("s"), None).unwrap();
        let turns_of_whole = turns(&whole);
        let last_two = &turns_of_whole[turns_of_whole.len() - 4..];
        assert_eq!(last_two, interrupted_then_completed(), "{case}");

        let after = anchor(after);
        let read = home.reader().read(&id("s"), Some(&after)).unwrap();
        assert_eq!(turns(&read), interrupted_then_completed()[1..], "{case}");
        assert_eq!(said(&read), ["Instead", "Sure"], "{case}");
        assert!(home.reader().has_grown(&id("s"), &after).unwrap(), "{case}");

        // pi holds what came after the anchor.
        let at = entries
            .iter()
            .position(|entry| entry["id"] == after.value.as_str());
        let response = json!({
            "type": "response",
            "command": "get_entries",
            "success": true,
            "data": {"entries": entries[at.unwrap() + 1..], "leafId": "a3"},
        });
        let running = ask(adapter("s"), Some(&after), response);
        let from_pi = home.reader().read_running(&id("s"), &running).unwrap();
        assert_eq!(from_pi, read, "{case}");
    }
}

#[test]
fn a_rewind_alone_ends_no_turn_and_is_no_growth() {
    let home = Home::empty();
    home.write(
        "s",
        &[
            user("u1", None, "Hi"),
            message(
                "u2",
                Some("u1"),
                json!({"role": "user", "content": "More", "timestamp": 2}),
            ),
            marker("m1", "u1"),
        ],
    );
    let events = home.reader().read(&id("s"), None).unwrap();
    assert_eq!(turns(&events), [None]);
    assert!(!home.reader().has_grown(&id("s"), &anchor("u1")).unwrap());
}
