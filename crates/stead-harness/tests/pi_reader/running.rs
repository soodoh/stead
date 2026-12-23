//! Reading from a running pi: what pi answered to `get_entries` in `get_entries.jsonl`, recorded
//! with the pinned sessions, goes through the adapter and into the reader.

use serde_json::{Value, json};
use stead_harness::adapter::{Adapter, AdapterOutput, OutputStream, StateBlob};
use stead_harness::launch::HeadlessSession;
use stead_harness::pi::{PiAdapter, PiEntries};
use stead_harness::reader::{ReaderError, SessionReader};
use stead_harness::{Anchor, CommandId, TurnOutcome};

use crate::home::{Home, anchor, answer, fixtures, id, said, turns, user};

/// pi's recorded answer for a case, and the entry it was asked after.
fn recorded(case: &str) -> (Option<String>, Value) {
    let records = std::fs::read_to_string(fixtures().join("get_entries.jsonl")).unwrap();
    let mut record = records
        .lines()
        .map(|line| serde_json::from_str::<Value>(line).unwrap())
        .find(|record| record["case"] == case)
        .unwrap();
    let since = record["since"].as_str().map(str::to_owned);
    (since, record["response"].take())
}

fn written(adapter: &mut PiAdapter) -> Vec<Value> {
    adapter
        .drain_outputs()
        .into_iter()
        .filter_map(|output| match output {
            AdapterOutput::WriteBytes(write) => Some(serde_json::from_slice(&write.bytes).unwrap()),
            _ => None,
        })
        .collect()
}

/// An adapter for a pi that is in `session`.
fn adapter(session: &str) -> PiAdapter {
    let mut adapter = PiAdapter::new(HeadlessSession::Resume {
        session_id: id(session),
    });
    let state = json!({
        "id": "stead-1",
        "type": "response",
        "command": "get_state",
        "success": true,
        "data": {"sessionId": session, "sessionFile": "/s.jsonl"},
    });
    adapter.feed_output(OutputStream::Stdout, format!("{state}\n").as_bytes());
    adapter.drain_outputs();
    adapter
}

/// Asks the adapter for the entries after `since` and has pi answer with `response`.
fn ask(mut adapter: PiAdapter, since: Option<&Anchor>, mut response: Value) -> PiEntries {
    adapter.request_entries(CommandId::new("cmd-9"), since);
    let mut request = json!({"id": "cmd-9", "type": "get_entries"});
    if let Some(since) = since {
        request["since"] = json!(since.value);
    }
    assert_eq!(written(&mut adapter), [request]);

    // Steady may restart before pi answers.
    let blob = adapter.save_state().unwrap().to_bytes().unwrap();
    let mut adapter = PiAdapter::restore_state(&StateBlob::from_bytes(&blob).unwrap()).unwrap();
    response["id"] = json!("cmd-9");
    adapter.feed_output(OutputStream::Stdout, format!("{response}\n").as_bytes());
    match adapter.drain_outputs().as_slice() {
        [AdapterOutput::Entries(entries)] => entries.clone(),
        other => panic!("not just the entries: {other:?}"),
    }
}

#[test]
fn a_running_pi_and_its_file_give_the_same_events() {
    let home = Home::pinned();
    for (case, session) in [
        ("tools", "pi-tools"),
        ("tools_since", "pi-tools"),
        ("branched", "pi-branched"),
        ("branched_since", "pi-branched"),
    ] {
        let (since, response) = recorded(case);
        let since = since.as_deref().map(anchor);
        let running = ask(adapter(session), since.as_ref(), response);
        assert_eq!(running.command_id, CommandId::new("cmd-9"));
        let from_pi = home
            .reader()
            .read_running(&id(session), since.as_ref(), &running);
        let from_file = home.reader().read(&id(session), since.as_ref()).unwrap();
        assert!(!from_file.is_empty(), "{case}");
        assert_eq!(from_pi.unwrap(), from_file, "{case}");
    }
}

#[test]
fn what_a_running_pi_holds_is_read_without_its_file() {
    let home = Home::empty();
    let (since, response) = recorded("tools_since");
    let since = since.as_deref().map(anchor);
    let running = ask(adapter("pi-tools"), since.as_ref(), response);
    let events = home
        .reader()
        .read_running(&id("pi-tools"), since.as_ref(), &running)
        .unwrap();
    assert_eq!(
        said(&events),
        ["Run the tools", "Running them.", "Answer to Run the tools."]
    );
    assert_eq!(turns(&events), [None, Some(TurnOutcome::Completed)]);
}

#[test]
fn a_turn_that_was_open_at_the_anchor_is_not_started_again() {
    let response = json!({
        "type": "response",
        "command": "get_entries",
        "success": true,
        "data": {"entries": [answer("a1", "u1", "First")], "leafId": "a1"},
    });
    let since = anchor("u1");
    let running = ask(adapter("s"), Some(&since), response);
    let events = Home::empty()
        .reader()
        .read_running(&id("s"), Some(&since), &running)
        .unwrap();
    assert_eq!(turns(&events), [Some(TurnOutcome::Completed)]);
}

#[test]
fn a_leaf_that_pi_moved_back_leaves_nothing_new() {
    let home = Home::pinned();
    let (since, mut response) = recorded("tools_since");
    let since = since.as_deref().map(anchor);
    response["data"]["leafId"] = json!(since.as_ref().unwrap().value);
    let running = ask(adapter("pi-tools"), since.as_ref(), response);
    let events = home
        .reader()
        .read_running(&id("pi-tools"), since.as_ref(), &running);
    assert_eq!(events.unwrap(), []);
}

#[test]
fn the_file_answers_when_pi_refuses_or_is_in_another_session() {
    let home = Home::empty();
    home.write(
        "s",
        &[user("u1", None, "One"), answer("a1", "u1", "From the file")],
    );
    let since = anchor("u1");

    let (_, refused) = recorded("unknown_since");
    let running = ask(adapter("s"), Some(&since), refused);
    let events = home.reader().read_running(&id("s"), Some(&since), &running);
    assert_eq!(said(&events.unwrap()), ["From the file"]);

    let (_, other) = recorded("tools");
    let running = ask(adapter("pi-tools"), Some(&since), other);
    let events = home.reader().read_running(&id("s"), Some(&since), &running);
    assert_eq!(said(&events.unwrap()), ["From the file"]);

    let (_, refused) = recorded("unknown_since");
    let unknown = anchor("nothing0");
    let running = ask(adapter("s"), Some(&unknown), refused);
    let events = home
        .reader()
        .read_running(&id("s"), Some(&unknown), &running);
    assert!(
        matches!(events, Err(ReaderError::AnchorNotFound(_))),
        "{events:?}"
    );
}
