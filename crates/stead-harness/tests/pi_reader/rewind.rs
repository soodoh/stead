//! Where a Turn was left: reading on after a Rewind or pi's `/tree`, and what a Thread already
//! holds when nothing was added to its conversation.

use serde_json::{Value, json};
use stead_harness::reader::{GrowthCheck, SessionEvent, SessionReader};
use stead_harness::{EventKind, ToolCallStatus, TurnCause, TurnOutcome};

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

fn has_grown(home: &Home, after: &str) -> bool {
    home.reader().has_grown(&id("s"), &anchor(after)).unwrap()
}

fn read(home: &Home, after: &str) -> Vec<SessionEvent> {
    home.reader().read(&id("s"), Some(&anchor(after))).unwrap()
}

/// What a running pi that holds `entries` gives after the anchor.
fn read_running(home: &Home, entries: &[Value], after: &str) -> Vec<SessionEvent> {
    let at = entries.iter().position(|entry| entry["id"] == after);
    let response = json!({
        "type": "response",
        "command": "get_entries",
        "success": true,
        "data": {
            "entries": entries[at.unwrap() + 1..],
            "leafId": entries.last().unwrap()["id"],
        },
    });
    let running = ask(adapter("s"), Some(&anchor(after)), response);
    home.reader().read_running(&id("s"), &running).unwrap()
}

#[test]
fn a_session_read_to_its_end_has_not_grown() {
    let interrupted_tool = vec![
        user("u1", None, "List"),
        call("a1", "u1", "c1"),
        tool_result("t1", "a1", "c1", "aborted"),
        cut("a2", "t1", "aborted"),
    ];
    let failed_without_output = vec![user("u1", None, "List"), cut("a1", "u1", "error")];
    let mut named = tool_turn();
    named.push(name("n1", "a2", "Files"));
    let mut unknown = tool_turn();
    unknown.push(json!({"type": "hologram", "id": "h1", "parentId": "a2"}));

    for (case, entries) in [
        ("an interrupt during a tool", interrupted_tool),
        ("an error without content", failed_without_output),
        ("a name at the end", named),
        ("an entry of an unknown kind", unknown),
    ] {
        let home = Home::empty();
        home.write("s", &entries);
        let whole = home.reader().read(&id("s"), None).unwrap();
        let after = last_anchor(&whole);
        assert_eq!(read(&home, &after), [], "{case}");
        assert!(!has_grown(&home, &after), "{case}");
    }
}

/// Catch-up can read a session while another pi is still at work in it. Whatever ends that work
/// is read later, also when a prompt follows.
#[test]
fn the_end_of_a_turn_that_was_read_while_it_ran_is_read_later() {
    let during_a_tool = vec![user("u1", None, "List"), call("a1", "u1", "c1")];
    let while_thinking = vec![user("u1", None, "List")];
    for (stop, error) in [("aborted", false), ("error", true)] {
        let after_the_tool = vec![
            tool_result("t1", "a1", "c1", "aborted"),
            cut("a2", "t1", stop),
        ];
        let at_once = vec![cut("a1", "u1", stop)];
        for (before, end, output) in [
            (&during_a_tool, after_the_tool, true),
            (&while_thinking, at_once, false),
        ] {
            let home = Home::empty();
            let mut entries = before.clone();
            let path = home.write("s", &entries);
            let first = home.reader().read(&id("s"), None).unwrap();
            assert_eq!(turns(&first), [None]);
            let after = last_anchor(&first);
            assert!(!has_grown(&home, &after));

            for entry in end {
                Home::append(&path, &format!("{entry}\n"));
                entries.push(entry);
            }
            assert!(has_grown(&home, &after));
            let rest = read(&home, &after);
            let results = rest.iter().filter(|event| {
                matches!(
                    event.event.kind,
                    EventKind::ToolCallFinished {
                        result: Some(_),
                        ..
                    }
                )
            });
            assert_eq!(results.count(), usize::from(output));
            let ended = turns(&rest);
            let [Some(outcome)] = &ended[..] else {
                panic!("not one end: {ended:?}");
            };
            assert_eq!(matches!(outcome, TurnOutcome::Failed { .. }), error);
            assert_eq!(read_running(&home, &entries, &after), rest);
            // In parts it is what it is at once.
            let whole = home.reader().read(&id("s"), None).unwrap();
            assert_eq!([first, rest.clone()].concat(), whole);
            let end = last_anchor(&rest);
            assert!(!has_grown(&home, &end));

            let prompt = user("u2", Some(&end), "Again");
            Home::append(&path, &format!("{prompt}\n"));
            entries.push(prompt);
            let with_prompt = read(&home, &after);
            assert!(with_prompt.starts_with(&rest), "{with_prompt:?}");
            assert_eq!(said(&with_prompt), ["Again"]);
            assert_eq!(turns(&with_prompt), [Some(outcome.clone()), None]);
            assert_eq!(read_running(&home, &entries, &after), with_prompt);
            assert_eq!(turns(&read(&home, &end)), [None]);
        }
    }
}

#[test]
fn a_name_is_read_with_what_follows_it() {
    let home = Home::empty();
    let mut entries = tool_turn();
    entries.push(name("n1", "a2", "Files"));
    entries.push(user("u2", Some("n1"), "Again"));
    home.write("s", &entries);
    let events = read(&home, "a2");
    assert_eq!(
        kinds(&events)[..2],
        [
            EventKind::TitleChanged {
                title: "Files".to_owned()
            },
            EventKind::TurnStarted {
                cause: TurnCause::Message
            },
        ]
    );
    assert_eq!(said(&events), ["Again"]);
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

fn then_prompt(mut entries: Vec<Value>, parent: &str) -> Vec<Value> {
    entries.push(user("u3", Some(parent), "Instead"));
    entries.push(answer("a3", "u3", "Sure"));
    entries
}

/// The ways to go back into the middle of a Turn that ended, each followed by a prompt: the
/// entries, and the anchor the Thread ends at. A Rewind takes the Thread back too, and pi's
/// `/tree`, which leaves no marker, doesn't.
fn left_mid_turn() -> [(&'static str, Vec<Value>, &'static str); 4] {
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
        (
            "a `/tree` to a tool result",
            then_prompt(tool_turn(), "t1"),
            "a2",
        ),
        (
            "a `/tree` to a calling message",
            then_prompt(tool_turn(), "a1"),
            "a2",
        ),
    ]
}

#[test]
fn a_prompt_after_a_turn_was_left_starts_a_new_one() {
    for (case, entries, after) in left_mid_turn() {
        let home = Home::empty();
        home.write("s", &entries);
        // Read at once, nothing else ends the Turn that was left.
        let whole = home.reader().read(&id("s"), None).unwrap();
        let turns_of_whole = turns(&whole);
        assert_eq!(
            turns_of_whole[turns_of_whole.len() - 4..],
            [
                None,
                Some(TurnOutcome::Interrupted),
                None,
                Some(TurnOutcome::Completed),
            ],
            "{case}"
        );

        // The Thread has seen it end.
        let events = read(&home, after);
        assert_eq!(
            events[0].event.kind,
            EventKind::TurnStarted {
                cause: TurnCause::Message
            },
            "{case}"
        );
        assert_eq!(
            turns(&events),
            [None, Some(TurnOutcome::Completed)],
            "{case}"
        );
        assert_eq!(said(&events), ["Instead", "Sure"], "{case}");
        assert!(has_grown(&home, after), "{case}");
        assert_eq!(read_running(&home, &entries, after), events, "{case}");
    }
}

/// The Thread was read while the Turn ran, and never saw it end.
#[test]
fn a_turn_that_was_open_at_the_anchor_ends_when_it_was_left() {
    let mut entries = vec![user("u0", None, "Hi"), answer("a0", "u0", "Hello")];
    entries.extend(tool_turn());
    entries[2]["parentId"] = json!("a0");
    // The call has its result where `/tree` went to `t1`, and never gets it where to `a0`.
    for (parent, status) in [
        ("t1", ToolCallStatus::Completed),
        ("a0", ToolCallStatus::Failed),
    ] {
        let home = Home::empty();
        let entries = then_prompt(entries.clone(), parent);
        home.write("s", &entries);
        let events = read(&home, "a1");
        let finished = events.iter().find_map(|event| match event.event.kind {
            EventKind::ToolCallFinished { status, .. } => Some(status),
            _ => None,
        });
        assert_eq!(finished, Some(status), "{parent}");
        assert_eq!(
            turns(&events),
            [
                Some(TurnOutcome::Interrupted),
                None,
                Some(TurnOutcome::Completed)
            ],
            "{parent}"
        );
        assert_eq!(read_running(&home, &entries, "a1"), events, "{parent}");
    }
}

#[test]
fn the_results_a_rewind_kept_are_no_growth() {
    let home = Home::empty();
    let mut entries = tool_turn();
    entries.push(marker("m1", "t1"));
    home.write("s", &entries);
    assert_eq!(read(&home, "a1"), []);
    assert_eq!(read_running(&home, &entries, "a1"), []);
    assert!(!has_grown(&home, "a1"));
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
