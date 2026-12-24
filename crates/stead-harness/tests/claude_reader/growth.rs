//! The growth check.

use serde_json::json;
use stead_harness::event::{Anchor, NativeSessionId};
use stead_harness::reader::{GrowthCheck, ReaderError};

use crate::home::{Home, SESSION, agent_session, prompt, queued, subagent_record, text, tool_use};

/// Asks the growth check, and holds it to what `read` returns.
fn grown_in(home: &Home, session: &str, after: &str) -> Result<bool, ReaderError> {
    let anchor = Anchor::claude_uuid(after);
    let grown = home
        .reader()
        .has_grown(&NativeSessionId::new(session), &anchor)?;
    let read = home.read_of(session, Some(after));
    assert_eq!(grown, !read.is_empty(), "{session} after {after}");
    Ok(grown)
}

fn grown(home: &Home, after: &str) -> Result<bool, ReaderError> {
    grown_in(home, SESSION, after)
}

#[test]
fn a_session_has_grown_past_every_anchor_but_its_last() {
    let home = Home::new();
    home.session(
        SESSION,
        &[prompt("u1", 0, "Hi"), text("a1", 1, "msg_1", "Hello")],
    );
    assert!(grown(&home, "u1").unwrap());
    assert!(!grown(&home, "a1").unwrap());
}

#[test]
fn bookkeeping_after_the_anchor_is_not_growth() {
    let home = Home::new();
    let mut meta = prompt("m1", 3, "<system-reminder>x</system-reminder>");
    meta["isMeta"] = json!(true);
    home.session(
        SESSION,
        &[
            text("a1", 1, "msg_1", "Hello"),
            json!({"type": "system", "subtype": "stop_hook_summary", "uuid": "h1", "timestamp": crate::home::at(2)}),
            meta,
            json!({"type": "custom-title", "customTitle": "Renamed", "sessionId": SESSION}),
        ],
    );
    assert!(!grown(&home, "a1").unwrap());
    let path = home.transcript(SESSION);
    home.append(&path, &format!("{}\n", prompt("u2", 10, "More")));
    assert!(grown(&home, "a1").unwrap());
}

#[test]
fn it_finds_an_anchor_far_from_the_end() {
    let home = Home::new();
    let long = "x".repeat(300_000);
    home.session(
        SESSION,
        &[
            prompt("u1", 0, "Hi"),
            text("a1", 1, "msg_1", &long),
            json!({"type": "api-request-blob", "message": long}),
        ],
    );
    assert!(grown(&home, "u1").unwrap());
    assert!(!grown(&home, "a1").unwrap());
}

#[test]
fn an_anchor_cut_off_the_file_is_an_error() {
    let home = Home::new();
    home.session(SESSION, &[prompt("u1", 0, "Hi")]);
    assert!(matches!(
        grown(&home, "a1"),
        Err(ReaderError::AnchorNotFound(_))
    ));
}

#[test]
fn a_subagent_writing_grows_its_own_session_and_not_its_parents() {
    let home = Home::new();
    home.session(
        SESSION,
        &[
            tool_use("a1", 1, "toolu_bg", "Agent", json!({})),
            text("a2", 3, "msg_2", "Started."),
        ],
    );
    home.subagent(
        None,
        "abc",
        &json!({"toolUseId": "toolu_bg"}),
        &[
            subagent_record("abc", text("s1", 2, "msg_s", "Working")),
            subagent_record("abc", text("s2", 40, "msg_s2", "Finished")),
        ],
    );
    assert!(!grown(&home, "a2").unwrap());
    let own = agent_session("abc");
    assert!(grown_in(&home, &own, "s1").unwrap());
    assert!(!grown_in(&home, &own, "s2").unwrap());
}

#[test]
fn what_gives_no_event_in_a_subagent_is_not_growth() {
    let home = Home::new();
    home.session(SESSION, &[tool_use("a1", 1, "toolu_1", "Agent", json!({}))]);
    home.subagent(
        None,
        "abc",
        &json!({"toolUseId": "toolu_1"}),
        &[
            subagent_record("abc", text("s1", 2, "msg_s", "Working")),
            subagent_record("abc", prompt("s2", 3, "[Request interrupted by user]")),
        ],
    );
    assert!(!grown_in(&home, &agent_session("abc"), "s1").unwrap());
}

#[test]
fn a_workflow_agent_stamped_before_the_anchor_is_not_growth() {
    let home = Home::new();
    home.session(SESSION, &[text("a1", 10, "msg_1", "Started.")]);
    home.subagent(
        Some("wf_1"),
        "w1",
        &json!({}),
        &[subagent_record("w1", prompt("s1", 5, "Scout"))],
    );
    assert!(!grown(&home, "a1").unwrap());
}

#[test]
fn another_workflow_agent_of_the_same_millisecond_is_growth() {
    let home = Home::new();
    home.session(SESSION, &[text("a1", 1, "msg_1", "Started.")]);
    for (agent, uuid) in [("aaa", "s1"), ("bbb", "s2")] {
        home.subagent(
            Some("wf_1"),
            agent,
            &json!({}),
            &[subagent_record(agent, prompt(uuid, 20, "Scout"))],
        );
    }
    assert!(grown(&home, "s1").unwrap());
    assert!(!grown(&home, "s2").unwrap());
}

#[test]
fn a_workflow_agent_that_has_only_its_task_is_growth() {
    let home = Home::new();
    home.session(SESSION, &[text("a1", 1, "msg_1", "Started.")]);
    home.subagent(
        Some("wf_1"),
        "w1",
        &json!({}),
        &[subagent_record("w1", prompt("s1", 2, "Scout around"))],
    );
    assert!(grown(&home, "a1").unwrap());
}

#[test]
fn records_that_read_as_nothing_are_not_growth() {
    let home = Home::new();
    let mut peer = prompt("p1", 2, "A message from another agent");
    peer["origin"] = json!({"kind": "peer"});
    home.session(SESSION, &[text("a1", 1, "msg_1", "Hello"), peer]);
    // Complete but for its newline, so Claude is still writing it.
    let path = home.transcript(SESSION);
    home.append(&path, &prompt("u2", 3, "Unfinished").to_string());
    assert!(!grown(&home, "a1").unwrap());
}

#[test]
fn an_empty_anchor_is_not_in_the_session() {
    let home = Home::new();
    home.session(SESSION, &[prompt("u1", 0, "Hi")]);
    assert!(matches!(
        grown(&home, ""),
        Err(ReaderError::AnchorNotFound(_))
    ));
}

#[test]
fn the_uuid_a_queued_message_was_sent_with_is_an_anchor() {
    let home = Home::new();
    home.session(
        SESSION,
        &[
            prompt("u1", 0, "Work"),
            queued("q1", "sent-1", 1, "Also this"),
        ],
    );
    assert!(!grown(&home, "sent-1").unwrap());
    assert!(grown(&home, "u1").unwrap());
    let path = home.transcript(SESSION);
    home.append(&path, &format!("{}\n", text("a1", 2, "msg_1", "Done")));
    assert!(grown(&home, "sent-1").unwrap());
}
