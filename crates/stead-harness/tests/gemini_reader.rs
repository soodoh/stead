//! Reads Gemini CLI sessions through the session reader's public API.
//!
//! `fixtures/gemini/<version>/<scenario>/` holds the files that `cargo xtask record-harness
//! gemini <scenario>` recorded, as they were under `.gemini`, and `<scenario>.events.jsonl`
//! beside it pins what a full read of each of its sessions returns, in the order of their ids. After a deliberate change to the events, rewrite
//! it with `UPDATE_HARNESS_EVENTS=<version>/<scenario>` and review the diff.
//!
//! What the recording doesn't hold, such as a rewind or a legacy file, is written out here in
//! the format Gemini CLI 0.74.1 writes.

mod gemini_home;
mod session_checks;

use std::fs;
use std::path::Path;
use std::time::Duration;

use serde_json::{Value, json};
use stead_harness::command::ContentBlock;
use stead_harness::event::{Anchor, Event, EventKind, NativeSessionId, SubagentScope, TurnOutcome};
use stead_harness::reader::{
    DiscoveredSession, FlagReason, ParentLink, ReaderError, SessionEvent, SessionReader,
};
use stead_harness::time::Timestamp;

use crate::gemini_home::{Home, fixtures, snapshot};

const SESSION: &str = "00000000-0000-4000-8000-000000000001";
const SUBAGENT: &str = "00000000-0000-4000-8000-000000000002";

/// One line that shows what an event is, with `>` before a Subagent's events.
fn line(event: &Event) -> String {
    let scope = if event.scope.is_some() { "> " } else { "" };
    let text = match &event.kind {
        EventKind::TurnStarted => "turn_started".to_owned(),
        EventKind::TurnFinished { outcome } => {
            format!("turn_finished {}", serde_json::to_string(outcome).unwrap())
        }
        EventKind::UserMessage { content, .. } => {
            format!("user {}", serde_json::to_string(content).unwrap())
        }
        EventKind::AssistantMessageStarted { .. } => "assistant_started".to_owned(),
        EventKind::AssistantTextDelta { delta, .. } => format!("text {delta:?}"),
        EventKind::AssistantMessageFinished { .. } => "assistant_finished".to_owned(),
        EventKind::ReasoningStarted { .. } => "reasoning_started".to_owned(),
        EventKind::ReasoningDelta { delta, .. } => format!("reasoning {delta:?}"),
        EventKind::ReasoningFinished { .. } => "reasoning_finished".to_owned(),
        EventKind::ToolCallStarted {
            tool_name,
            tool_kind,
            title,
            ..
        } => format!("call {tool_name} {tool_kind:?} {title:?}"),
        EventKind::ToolCallFinished { status, result, .. } => format!(
            "called {status:?} {}",
            result
                .as_ref()
                .map_or_else(String::new, ToString::to_string)
        ),
        EventKind::SubagentStarted {
            subagent,
            agent_type,
            ..
        } => format!(
            "subagent {subagent} {}",
            agent_type.as_deref().unwrap_or("?")
        ),
        EventKind::SubagentFinished { outcome, .. } => {
            format!("subagent_done {}", serde_json::to_string(outcome).unwrap())
        }
        other => panic!("unexpected event {other:?}"),
    };
    format!("{scope}{text}")
}

fn lines(events: &[SessionEvent]) -> Vec<String> {
    events.iter().map(|event| line(&event.event)).collect()
}

#[test]
fn recorded_session_reads_as_pinned() {
    let updated = std::env::var("UPDATE_HARNESS_EVENTS").unwrap_or_default();
    for version in fs::read_dir(fixtures()).unwrap() {
        let version = version.unwrap().file_name().into_string().unwrap();
        let name = format!("{version}/session");
        let home = Home::recorded_by(&version);
        let events: String = [SESSION, SUBAGENT]
            .iter()
            .flat_map(|session| home.read(session))
            .map(|event| serde_json::to_string(&event).unwrap() + "\n")
            .collect();
        let pinned = fixtures().join(format!("{name}.events.jsonl"));
        if updated == name {
            fs::write(&pinned, &events).unwrap();
        }
        assert_eq!(events, fs::read_to_string(&pinned).unwrap(), "{name}");
    }
}

#[test]
fn a_full_read_returns_the_turns_and_tells_of_the_subagent_inside_its_call() {
    let found = lines(&Home::recorded().read(SESSION));

    let at = |start: &str| {
        found
            .iter()
            .position(|line| line.starts_with(start))
            .unwrap_or_else(|| panic!("nothing starts with {start:?} in {found:#?}"))
    };
    assert_eq!(found[0], "turn_started");
    assert!(found[1].starts_with(r#"user [{"type":"text","text":"First read notes.txt"#));
    assert_eq!(
        found[at("call read_file")..][..2],
        [
            r#"call read_file Read "notes.txt""#,
            r#"called Completed "12\n7\n30\n""#,
        ]
    );
    let started = at("call invoke_agent");
    assert_eq!(
        found[started + 1],
        format!("subagent {SUBAGENT} generalist")
    );
    assert_eq!(found[started + 2], r#"subagent_done {"type":"completed"}"#);
    assert!(found[started + 3].starts_with("called Completed"));
    assert_eq!(
        found[started + 4..],
        [
            "assistant_started",
            r#"text "The sum of the numbers is 49.""#,
            "assistant_finished",
            r#"turn_finished {"type":"completed"}"#,
            "turn_started",
            r#"user [{"type":"text","text":"Which file did you read? Reply with its name only."}]"#,
            "assistant_started",
            r#"text "notes.txt""#,
            "assistant_finished",
            r#"turn_finished {"type":"completed"}"#,
        ]
    );
}

/// The anchor of the first event that shows as `wanted`.
fn anchor_of(events: &[SessionEvent], wanted: &str) -> Anchor {
    let found = events.iter().find(|event| line(&event.event) == wanted);
    found.unwrap().event.anchor.clone().unwrap()
}

#[test]
fn a_read_from_an_anchor_returns_what_follows_its_record() {
    let home = Home::recorded();
    let all = home.read(SESSION);
    let anchor = anchor_of(&all, r#"text "The sum of the numbers is 49.""#);

    let rest = home
        .reader()
        .read(&NativeSessionId::new(SESSION), Some(&anchor))
        .unwrap();

    assert_eq!(rest, all[all.len() - 6..]);
    assert_eq!(lines(&rest)[0], "turn_started");
}

#[test]
fn a_missing_anchor_or_session_is_an_error() {
    let home = Home::recorded();
    let reader = home.reader();
    let session = NativeSessionId::new(SESSION);
    let known = anchor_of(&home.read(SESSION), "turn_started");

    for anchor in [
        Anchor::gemini_message_id("gone"),
        Anchor::claude_uuid(known.value),
    ] {
        let found = reader.read(&session, Some(&anchor));
        assert!(
            matches!(&found, Err(ReaderError::AnchorNotFound(missing)) if *missing == anchor),
            "{found:?}"
        );
    }
    let found = reader.read(&NativeSessionId::new("gone"), None);
    assert!(
        matches!(found, Err(ReaderError::SessionNotFound(_))),
        "{found:?}"
    );
}

#[test]
fn discovery_reports_the_recorded_session_and_its_subagent() {
    let home = Home::recorded();
    home.age(Duration::from_secs(24 * 60 * 60));

    let found = home.reader().discover().unwrap();

    let mut main = DiscoveredSession::new(NativeSessionId::new(SESSION));
    main.cwd = Some("/work".into());
    main.created_at = Some(Timestamp::from_unix_millis(1_798_012_621_772));
    main.updated_at = Some(Timestamp::from_unix_millis(1_798_012_642_512));
    let mut child = DiscoveredSession::new(NativeSessionId::new(SUBAGENT));
    child.cwd = Some("/work".into());
    child.created_at = Some(Timestamp::from_unix_millis(1_798_012_633_300));
    child.updated_at = Some(Timestamp::from_unix_millis(1_798_012_636_369));
    child.parent = Some(ParentLink {
        session_id: NativeSessionId::new(SESSION),
        subagent: Some(SubagentScope::new(SUBAGENT)),
    });
    assert_eq!(found, [main, child]);
}

#[test]
fn a_subagents_session_holds_its_task_and_conversation_in_its_scope() {
    let events = Home::recorded().read(SUBAGENT);

    let scope = SubagentScope::new(SUBAGENT);
    assert!(
        events
            .iter()
            .all(|event| event.event.scope.as_ref() == Some(&scope))
    );
    let found = lines(&events);
    assert!(
        found[0].starts_with("> user ") && found[0].contains("return their sum"),
        "{found:#?}"
    );
    assert!(found.contains(&r#"> call read_file Read "/work/notes.txt""#.to_owned()));
    assert!(found.iter().all(|line| !line.contains("turn_")));
}

#[test]
fn reading_and_discovery_change_nothing() {
    let home = Home::recorded();
    let before = snapshot(home.path());

    home.read(SESSION);
    home.reader().discover().unwrap();

    assert_eq!(snapshot(home.path()), before);
}

#[test]
fn a_home_without_sessions_discovers_none() {
    assert_eq!(Home::new().reader().discover().unwrap(), []);
}

const DAY: Duration = Duration::from_secs(24 * 60 * 60);

/// The first record of a session's log.
fn header(session: &str) -> Value {
    json!({
        "sessionId": session,
        "projectHash": "hash",
        "startTime": "2026-12-23T10:00:00.000Z",
        "lastUpdated": "2026-12-23T10:00:00.000Z",
    })
}

fn user(id: &str, text: &str) -> Value {
    json!({
        "id": id,
        "timestamp": "2026-12-23T10:00:01.000Z",
        "type": "user",
        "content": [{ "text": text }],
    })
}

fn gemini(id: &str, text: &str) -> Value {
    json!({
        "id": id,
        "timestamp": "2026-12-23T10:00:02.000Z",
        "type": "gemini",
        "content": text,
        "thoughts": [],
    })
}

/// A reply that only calls one tool.
fn calling(id: &str, call: &str, status: &str) -> Value {
    let mut message = gemini(id, "");
    message["toolCalls"] = json!([{ "id": call, "name": "run_shell_command",
        "args": { "command": "make" }, "status": status }]);
    message
}

fn response(call: &str, member: &str, text: &str) -> Value {
    let mut response = json!({ "functionResponse": { "id": call, "response": {} } });
    response["functionResponse"]["response"][member] = json!(text);
    response
}

/// The user messages and replies, in order.
fn said(events: &[SessionEvent]) -> Vec<String> {
    events
        .iter()
        .filter_map(|event| match &event.event.kind {
            EventKind::UserMessage { content, .. } => match &content[..] {
                [ContentBlock::Text { text }] => Some(format!("user {text}")),
                other => Some(format!("user {other:?}")),
            },
            EventKind::AssistantTextDelta { delta, .. } => Some(format!("gemini {delta}")),
            _ => None,
        })
        .collect()
}

/// How each Turn ended.
fn outcomes(events: &[SessionEvent]) -> Vec<TurnOutcome> {
    events
        .iter()
        .filter_map(|event| match &event.event.kind {
            EventKind::TurnFinished { outcome } => Some(outcome.clone()),
            _ => None,
        })
        .collect()
}

#[test]
fn what_a_rewind_removed_is_not_read() {
    let home = Home::new();
    home.log(
        "work/chats/session-a.jsonl",
        &[
            header("a"),
            user("1", "first"),
            gemini("2", "one"),
            user("3", "second"),
            gemini("4", "two"),
            json!({ "$rewindTo": "3" }),
            user("5", "again"),
        ],
    );

    assert_eq!(
        said(&home.read("a")),
        ["user first", "gemini one", "user again"]
    );
}

#[test]
fn patches_and_checkpoints_are_applied_as_gemini_applies_them() {
    let home = Home::new();
    home.log(
        "work/chats/session-a.jsonl",
        &[
            header("a"),
            user("0", "replaced by the checkpoint"),
            json!({ "$set": { "messages": [
                user("1", "first"), gemini("2", "one"), user("3", "drop me"),
                gemini("4", "two"),
            ] } }),
            json!({ "$patch": {
                "updates": [{ "id": "2", "content": [{ "text": "edited" }] }],
                "removeIds": ["3"],
                "orderIds": ["4", "2"],
            } }),
            json!({ "$patch": { "id": "4", "content": "single" } }),
            json!("not a record"),
        ],
    );

    assert_eq!(
        said(&home.read("a")),
        ["user first", "gemini single", "gemini edited"]
    );
}

#[test]
fn a_json_file_of_an_older_version_is_read() {
    let home = Home::new();
    let mut record = header("a");
    record["messages"] = json!([user("1", "first"), gemini("2", "one")]);
    home.write(
        "work/chats/session-a.json",
        &serde_json::to_string_pretty(&record).unwrap(),
    );

    assert_eq!(said(&home.read("a")), ["user first", "gemini one"]);
    assert_eq!(home.reader().discover().unwrap().len(), 1);
}

#[test]
fn a_session_with_several_copies_is_discovered_once_and_read_from_the_latest() {
    let home = Home::new();
    // Gemini CLI copied the hashed directory to its new name and went on there.
    home.log(
        "0a1b/chats/session-a.jsonl",
        &[header("a"), user("1", "first")],
    );
    home.log(
        "work/chats/session-a.jsonl",
        &[
            header("a"),
            user("1", "first"),
            gemini("2", "one"),
            json!({ "$set": { "lastUpdated": "2026-12-23T11:00:00.000Z",
                "summary": " Count things " } }),
        ],
    );
    home.write("work/.project_root", "/home/user/work\n");

    let found = home.reader().discover().unwrap();

    assert_eq!(found.len(), 1);
    assert_eq!(found[0].title.as_deref(), Some("Count things"));
    assert_eq!(found[0].cwd.as_deref(), Some(Path::new("/home/user/work")));
    assert_eq!(
        found[0].updated_at,
        Some(Timestamp::from_unix_millis(1_798_023_600_000))
    );
    assert_eq!(said(&home.read("a")), ["user first", "gemini one"]);
}

#[test]
fn a_hashed_directory_without_a_project_marker_has_no_cwd() {
    let home = Home::new();
    home.log(
        "0a1b/chats/session-a.jsonl",
        &[header("a"), user("1", "hi")],
    );

    let found = home.reader().discover().unwrap();

    assert_eq!(found[0].cwd, None);
    assert_eq!(found[0].title, None);
}

#[test]
fn a_file_that_cannot_be_decoded_is_flagged_and_hides_no_other_session() {
    let home = Home::new();
    home.log(
        "work/chats/session-a.jsonl",
        &[header("a"), user("1", "hi")],
    );
    home.write("work/chats/session-broken.jsonl", "{\"sessionId\":");
    home.write("work/chats/session-a.jsonl.unreadable-1", "not a chat file");

    let found = home.reader().discover().unwrap();

    let ids: Vec<&str> = found.iter().map(|it| it.session_id.as_str()).collect();
    assert_eq!(ids, ["a", "session-broken"]);
    assert_eq!(found[0].flagged, None);
    assert!(matches!(
        found[1].flagged,
        Some(FlagReason::Undecodable { .. })
    ));
    let read = home
        .reader()
        .read(&NativeSessionId::new("session-broken"), None);
    assert!(matches!(read, Err(ReaderError::Flagged(_))), "{read:?}");
}

#[test]
fn a_session_is_being_written_right_after_a_write_or_while_its_turn_is_open() {
    let home = Home::new();
    let answered = "work/chats/session-answered.jsonl";
    let waiting = "work/chats/session-waiting.jsonl";
    home.log(
        answered,
        &[header("answered"), user("1", "hi"), gemini("2", "hello")],
    );
    home.log(
        waiting,
        &[
            header("waiting"),
            user("1", "hi"),
            calling("2", "c", "scheduled"),
        ],
    );
    let being_written = || -> Vec<bool> {
        let found = home.reader().discover().unwrap();
        found.iter().map(|session| session.being_written).collect()
    };

    assert_eq!(being_written(), [true, true]);

    let ten_minutes = Duration::from_secs(10 * 60);
    home.age_one(answered, ten_minutes);
    home.age_one(waiting, ten_minutes);
    assert_eq!(being_written(), [false, true]);

    // A Gemini CLI that was killed leaves a Turn open for good.
    home.age_one(waiting, DAY);
    assert_eq!(being_written(), [false, false]);

    // What Gemini CLI writes after a Turn doesn't open it again.
    let over = [
        vec![
            gemini("2", "hello"),
            user("3", "User has manually exited Plan Mode."),
        ],
        vec![shown_line("2", "info", "Request cancelled.")],
    ];
    for end in over {
        let mut log = vec![header("answered"), user("1", "hi")];
        log.extend(end);
        home.log(answered, &log);
        home.age_one(answered, ten_minutes);
        assert_eq!(being_written(), [false, false]);
    }
}

#[test]
fn a_session_is_being_written_while_its_subagent_writes() {
    let home = Home::new();
    home.log(
        "work/chats/session-a.jsonl",
        &[header("a"), user("1", "hi"), gemini("2", "on it")],
    );
    home.log("work/chats/a/b.jsonl", &[header("b"), user("3", "look")]);
    home.age_one("work/chats/session-a.jsonl", DAY);

    let found = home.reader().discover().unwrap();

    assert!(found[0].being_written, "{found:?}");
}

#[test]
fn a_subagent_of_a_subagent_is_linked_to_the_one_that_started_it() {
    let home = Home::new();
    let mut first = gemini("2", "");
    first["toolCalls"] = json!([{ "id": "c1", "name": "invoke_agent", "status": "success",
        "args": { "agent_name": "lead", "prompt": "plan" }, "agentId": "b" }]);
    home.log(
        "work/chats/session-a.jsonl",
        &[header("a"), user("1", "go"), first],
    );
    let mut second = gemini("4", "");
    second["toolCalls"] = json!([{ "id": "c2", "name": "codebase_investigator",
        "status": "success", "args": { "objective": "look" }, "agentId": "c" }]);
    // Gemini CLI logs every depth beside the main session.
    home.log(
        "work/chats/a/b.jsonl",
        &[header("b"), user("3", "plan"), second],
    );
    home.log(
        "work/chats/a/c.jsonl",
        &[header("c"), user("5", "look"), gemini("6", "found it")],
    );

    let found = home.reader().discover().unwrap();
    let parents: Vec<Option<&str>> = found
        .iter()
        .map(|it| Some(it.parent.as_ref()?.session_id.as_str()))
        .collect();
    assert_eq!(parents, [None, Some("a"), Some("b")]);

    // Each session tells only of the Subagents that it started itself.
    assert_eq!(told(&home.read("a"))[0], "subagent b lead");
    assert_eq!(told(&home.read("a")).len(), 2);
    assert_eq!(
        told(&home.read("b")),
        [
            "> subagent c codebase_investigator",
            r#"> subagent_done {"type":"completed"}"#
        ]
    );
    assert_eq!(said(&home.read("c")), ["user look", "gemini found it"]);
}

/// The Subagents that started and finished.
fn told(events: &[SessionEvent]) -> Vec<String> {
    lines(events)
        .into_iter()
        .filter(|line| line.contains("subagent"))
        .collect()
}

#[test]
fn a_subagent_that_no_call_names_is_read_where_it_started() {
    let home = Home::new();
    let mut late = header("b");
    late["startTime"] = json!("2026-12-23T10:00:01.500Z");
    home.log(
        "work/chats/session-a.jsonl",
        &[
            header("a"),
            user("1", "go"),
            calling("2", "c1", "cancelled"),
            json!({ "id": "3", "timestamp": "2026-12-23T10:05:00.000Z", "type": "user",
                "content": [{ "text": "next" }] }),
        ],
    );
    let mut from_b = gemini("5", "half done");
    from_b["timestamp"] = json!("2026-12-23T10:00:03.000Z");
    home.log("work/chats/a/b.jsonl", &[late, user("4", "look"), from_b]);

    assert_eq!(
        lines(&home.read("a"))[..5],
        [
            "turn_started",
            r#"user [{"type":"text","text":"go"}]"#,
            "subagent b ?",
            r#"subagent_done {"type":"stopped"}"#,
            r#"call run_shell_command Command "make""#,
        ]
    );
    assert_eq!(said(&home.read("b")), ["user look", "gemini half done"]);
}

#[test]
fn a_call_and_its_subagent_that_may_still_be_at_work_are_not_finished() {
    let home = Home::new();
    let mut late = header("b");
    late["startTime"] = json!("2026-12-23T10:00:02.500Z");
    let mut log = vec![
        header("a"),
        user("1", "go"),
        calling("2", "c1", "scheduled"),
    ];
    home.log("work/chats/session-a.jsonl", &log);
    home.log("work/chats/a/b.jsonl", &[late, user("4", "look")]);

    let found = lines(&home.read("a"));
    assert_eq!(
        found[2..],
        [r#"call run_shell_command Command "make""#, "subagent b ?"]
    );

    // The next prompt shows that Gemini CLI died.
    let mut next = user("3", "next");
    next["timestamp"] = json!("2026-12-23T10:05:00.000Z");
    log.push(next);
    home.log("work/chats/session-a.jsonl", &log);

    let found = lines(&home.read("a"));
    assert_eq!(
        found[3..7],
        [
            "called Failed ",
            "subagent b ?",
            r#"subagent_done {"type":"stopped"}"#,
            r#"turn_finished {"type":"interrupted"}"#,
        ]
    );
}

#[test]
fn a_subagent_that_a_rewind_took_back_is_neither_told_nor_listed() {
    let home = Home::new();
    let calling = |id: &str, agent: &str| {
        let mut reply = gemini(id, "");
        reply["toolCalls"] = json!([{ "id": format!("call-{agent}"), "name": "invoke_agent",
            "status": "success", "args": { "agent_name": "lead", "prompt": "plan" },
            "agentId": agent }]);
        reply
    };
    home.log(
        "work/chats/session-a.jsonl",
        &[
            header("a"),
            user("1", "go"),
            calling("2", "b"),
            json!({ "$rewindTo": "1" }),
            user("3", "again"),
            calling("4", "d"),
        ],
    );
    home.log(
        "work/chats/a/b.jsonl",
        &[header("b"), user("5", "plan"), calling("6", "c")],
    );
    home.log("work/chats/a/c.jsonl", &[header("c"), user("7", "plan")]);
    home.log("work/chats/a/d.jsonl", &[header("d"), user("8", "plan")]);

    assert_eq!(
        told(&home.read("a")),
        ["subagent d lead", r#"subagent_done {"type":"completed"}"#]
    );
    let found = home.reader().discover().unwrap();
    let ids: Vec<&str> = found.iter().map(|it| it.session_id.as_str()).collect();
    assert_eq!(ids, ["a", "d"]);
}

#[test]
fn an_unnamed_subagent_of_what_a_rewind_removed_is_neither_told_nor_listed() {
    let removed = [
        at("10:01:00", user("3", "research X")),
        // Gemini CLI gives a call that the user cancelled no `agentId`.
        at("10:01:02", calling("4", "c1", "cancelled")),
        json!({ "$rewindTo": "3" }),
    ];
    let later = at("10:05:00", user("5", "research Y"));
    for goes_on in [true, false] {
        let home = Home::new();
        let mut log = vec![
            header("a"),
            user("1", "go"),
            calling("2", "c0", "cancelled"),
        ];
        log.extend(removed.clone());
        if goes_on {
            log.push(later.clone());
            log.push(at("10:05:01", calling("6", "c2", "cancelled")));
        }
        home.log("work/chats/session-a.jsonl", &log);
        let subagent = |id: &str, time: &str| {
            let mut header = header(id);
            header["startTime"] = json!(format!("2026-12-23T{time}.000Z"));
            let path = format!("work/chats/a/{id}.jsonl");
            home.log(&path, &[header, at(time, user("t", "look"))]);
        };
        subagent("before", "10:00:03");
        subagent("removed", "10:01:03");
        if goes_on {
            subagent("later", "10:05:02");
        }

        let mut expected = vec!["before"];
        expected.extend(goes_on.then_some("later"));
        let started: Vec<String> = told(&home.read("a"))
            .iter()
            .filter_map(|line| Some(line.strip_prefix("subagent ")?.replace(" ?", "")))
            .collect();
        assert_eq!(started, expected);
        let found = home.reader().discover().unwrap();
        let ids: Vec<&str> = found.iter().map(|it| it.session_id.as_str()).collect();
        assert_eq!(ids, [vec!["a"], expected].concat());
    }
}

#[test]
fn a_named_subagent_keeps_what_it_started_whatever_the_time() {
    let home = Home::new();
    let naming = |id: &str, agent: &str| {
        let mut reply = calling(id, &format!("call-{agent}"), "success");
        reply["toolCalls"][0]["agentId"] = json!(agent);
        reply
    };
    home.log(
        "work/chats/session-a.jsonl",
        &[
            header("a"),
            user("1", "go"),
            naming("2", "b"),
            at("10:00:03", user("3", "more")),
            json!({ "$rewindTo": "3" }),
        ],
    );
    let mut child = header("c");
    child["startTime"] = json!("2026-12-23T10:00:04.000Z");
    home.log(
        "work/chats/a/b.jsonl",
        &[header("b"), user("4", "plan"), naming("5", "c")],
    );
    home.log("work/chats/a/c.jsonl", &[child, user("6", "look")]);

    let found = home.reader().discover().unwrap();
    let ids: Vec<&str> = found.iter().map(|it| it.session_id.as_str()).collect();
    assert_eq!(ids, ["a", "b", "c"]);
    assert_eq!(told(&home.read("a")).len(), 2);
}

/// `message` as logged at `time` that day.
fn at(time: &str, mut message: Value) -> Value {
    message["timestamp"] = json!(format!("2026-12-23T{time}.000Z"));
    message
}

/// A line that Gemini CLI showed, which it logs as a message of the type `kind`.
fn shown_line(id: &str, kind: &str, text: &str) -> Value {
    json!({ "id": id, "timestamp": "2026-12-23T10:04:00.000Z", "type": kind, "content": text })
}

#[test]
fn what_a_slash_command_shows_leaves_the_turn_as_it_ended() {
    let ends: [(&str, Vec<Value>, TurnOutcome); 6] = [
        (
            "answered",
            vec![gemini("2", "done")],
            TurnOutcome::Completed,
        ),
        (
            "cancelled calls",
            vec![calling("2", "c", "cancelled")],
            TurnOutcome::Interrupted,
        ),
        (
            "cancelled before an answer",
            vec![shown_line("2", "info", "Request cancelled.")],
            TurnOutcome::Interrupted,
        ),
        (
            "stopped by a hook",
            vec![
                calling("2", "c", "success"),
                shown_line("2b", "info", "Agent execution stopped: enough"),
            ],
            TurnOutcome::Interrupted,
        ),
        (
            "failed",
            vec![shown_line("2", "error", "[API Error: quota]")],
            TurnOutcome::Failed {
                error: "[API Error: quota]".to_owned(),
            },
        ),
        (
            "answer that was cut off",
            vec![
                gemini("2", "do"),
                shown_line("2b", "error", "[API Error: no finish reason]"),
            ],
            TurnOutcome::Failed {
                error: "[API Error: no finish reason]".to_owned(),
            },
        ),
    ];
    for (name, end, outcome) in ends {
        for kind in ["info", "warning", "error"] {
            for next in [None, Some(user("4", "next"))] {
                let home = Home::new();
                let mut log = vec![header("a"), user("1", "go")];
                log.extend(end.clone());
                log.push(shown_line("3", kind, "File not found: x.json"));
                log.extend(next.clone());
                home.log("work/chats/session-a.jsonl", &log);

                let events = home.read("a");

                let case = format!("{name}, then {kind}");
                assert_eq!(outcomes(&events), std::slice::from_ref(&outcome), "{case}");
            }
        }
    }
}

#[test]
fn what_a_slash_command_shows_before_the_first_prompt_starts_no_turn() {
    for kind in ["info", "warning", "error"] {
        let home = Home::new();
        let line = shown_line("1", kind, "Please provide at least one path to add.");
        let mut log = vec![header("a"), line];
        home.log("work/chats/session-a.jsonl", &log);
        assert_eq!(home.read("a"), []);

        log.push(user("2", "go"));
        home.log("work/chats/session-a.jsonl", &log);
        assert_eq!(
            lines(&home.read("a")),
            ["turn_started", r#"user [{"type":"text","text":"go"}]"#],
            "{kind}"
        );
    }
}

#[test]
fn a_call_is_still_running_after_a_notice_but_not_after_a_stop() {
    let running = |notice: &str| {
        let home = Home::new();
        home.log(
            "work/chats/session-a.jsonl",
            &[
                header("a"),
                user("1", "go"),
                calling("2", "c", "scheduled"),
                shown_line("3", "info", notice),
            ],
        );
        lines(&home.read("a"))[3..].to_vec()
    };

    assert_eq!(running("Model set to pro"), [""; 0]);
    assert_eq!(
        running("Request cancelled."),
        ["called Failed ", r#"turn_finished {"type":"interrupted"}"#]
    );
}

#[test]
fn a_turn_ends_as_its_last_record_says() {
    let home = Home::new();
    home.log(
        "work/chats/session-a.jsonl",
        &[
            header("a"),
            user("1", "cut short"),
            gemini(
                "2",
                "[The previous response was interrupted before it completed.]",
            ),
            user("3", "no answer"),
            user("4", "an error"),
            json!({ "id": "5", "type": "error", "content": "quota exceeded" }),
            user("6", "fine"),
            gemini("7", "done"),
            user("8", "no result followed up"),
            calling("9", "c", "success"),
            user("10", "stopped"),
            calling("11", "d", "cancelled"),
        ],
    );

    assert_eq!(
        outcomes(&home.read("a")),
        [
            TurnOutcome::Interrupted,
            TurnOutcome::Interrupted,
            TurnOutcome::Failed {
                error: "quota exceeded".to_owned()
            },
            TurnOutcome::Completed,
            TurnOutcome::Interrupted,
            TurnOutcome::Interrupted,
        ]
    );
}

#[test]
fn a_last_turn_that_gemini_may_still_be_working_on_stays_open() {
    let mut half_cancelled = calling("2", "c", "cancelled");
    let done = json!({ "id": "d", "name": "glob", "args": {}, "status": "success" });
    half_cancelled["toolCalls"]
        .as_array_mut()
        .unwrap()
        .push(done);
    for last in [
        user("2", "<hook_context>added by a hook</hook_context>"),
        calling("2", "c", "success"),
        // Gemini CLI goes on with the calls that the user let through.
        half_cancelled,
    ] {
        let home = Home::new();
        home.log(
            "work/chats/session-a.jsonl",
            &[header("a"), user("1", "go"), last],
        );

        assert_eq!(outcomes(&home.read("a")), []);
    }
}

#[test]
fn tool_results_come_from_the_call_or_a_later_message() {
    let home = Home::new();
    let mut calls = gemini("2", "");
    calls["toolCalls"] = json!([
        { "id": "ok", "name": "mcp_bank_balance", "args": { "query": "x" }, "status": "scheduled" },
        { "id": "bad", "name": "replace", "args": { "file_path": "a.txt" }, "status": "error",
          // Gemini CLI can store every response of a reply with each call.
          "result": [response("ok", "output", "41"), response("bad", "error", "no match")] },
        { "id": "lost", "name": "glob", "args": {}, "status": "executing" },
    ]);
    home.log(
        "work/chats/session-a.jsonl",
        &[
            header("a"),
            user("1", "go"),
            calls,
            json!({ "id": "3", "type": "user", "content": [response("ok", "output", "41")] }),
        ],
    );

    let found: Vec<String> = lines(&home.read("a"))
        .into_iter()
        .filter(|line| line.starts_with("call"))
        .collect();

    assert_eq!(
        found,
        [
            r#"call mcp_bank_balance Mcp "mcp_bank_balance""#,
            r#"called Completed "41""#,
            r#"call replace Edit "a.txt""#,
            r#"called Failed "no match""#,
            r#"call glob Search "glob""#,
            "called Failed ",
        ]
    );
}

#[test]
fn thoughts_attachments_and_what_the_user_typed_are_read() {
    let home = Home::new();
    let mut typed = user("1", "");
    typed["content"] = json!([
        { "text": "expanded prompt" },
    ]);
    typed["displayContent"] = json!([
        { "text": "/review" },
        { "inlineData": { "mimeType": "image/png", "data": "AA==" } },
        { "text": "<hook_context>added by a hook</hook_context>" },
    ]);
    let mut thinking = gemini("2", "ok");
    thinking["thoughts"] = json!([{ "subject": "Plan", "description": "look first" }]);
    home.log(
        "work/chats/session-a.jsonl",
        &[
            header("a"),
            user("0", "<session_context>\nsetup"),
            typed,
            thinking,
        ],
    );

    assert_eq!(
        lines(&home.read("a"))[..4],
        [
            "turn_started",
            r#"user [{"type":"text","text":"/review"},{"type":"attachment","attachment":{"type":"native","media_type":"image/png","block":{"inlineData":{"data":"AA==","mimeType":"image/png"}}}}]"#,
            "reasoning_started",
            r#"reasoning "**Plan** look first""#,
        ]
    );
}

/// What Gemini CLI sends the model when it detects a loop.
const LOOP: &str = "System: Potential loop detected. Details: Repeated tool call. Please take a \
                    step back and confirm you're making forward progress.";

/// A message as Gemini CLI records one that it rebuilds from its history.
fn rebuilt(id: &str, kind: &str, text: &str) -> Value {
    json!({ "id": id, "type": kind, "content": [{ "text": text }] })
}

#[test]
fn compression_keeps_the_conversation_that_it_summarized() {
    let home = Home::new();
    let session = json!({ "$set": { "sessionId": "a" } });
    let noted = json!({ "$set": { "lastUpdated": "2026-12-23T10:00:03.000Z" } });
    let summary = "<state_snapshot>what happened</state_snapshot>";
    let ack = "Got it. Thanks for the additional context!";
    home.log(
        "work/chats/session-a.jsonl",
        &[
            header("a"),
            user("1", "first"),
            noted.clone(),
            gemini("2", "one"),
            noted.clone(),
            // The summary, its acknowledgment and copies of the latest messages replace the
            // history.
            session.clone(),
            rebuilt("s", "user", summary),
            rebuilt("k", "gemini", ack),
            rebuilt("1b", "user", "first"),
            json!({ "$patch": { "removeIds": ["1", "2"] } }),
            user("3", "second"),
            noted.clone(),
            gemini("4", "two"),
            noted,
            // And again later.
            session,
            rebuilt("s2", "user", summary),
            rebuilt("k2", "gemini", ack),
            json!({ "$patch": { "removeIds": ["s", "k", "1b", "3", "4"] } }),
            user("5", "third"),
        ],
    );

    assert_eq!(
        said(&home.read("a")),
        [
            "user first",
            "gemini one",
            "user second",
            "gemini two",
            "user third"
        ]
    );
}

#[test]
fn what_comes_with_a_tool_result_is_no_user_message() {
    let home = Home::new();
    home.log(
        "work/chats/session-a.jsonl",
        &[
            header("a"),
            user("1", "look at it"),
            calling("2", "c", "success"),
            // Models before Gemini 3 get a file that a tool read beside its response.
            json!({ "id": "3", "type": "user", "content": [
                response("c", "output", "Binary content provided"),
                { "inlineData": { "mimeType": "image/png", "data": "AA==" } },
            ] }),
            gemini("4", "a cat"),
        ],
    );

    let events = home.read("a");

    assert_eq!(said(&events), ["user look at it", "gemini a cat"]);
    assert_eq!(outcomes(&events), [TurnOutcome::Completed]);
}

#[test]
fn what_gemini_writes_itself_is_no_part_of_the_conversation() {
    let home = Home::new();
    home.log(
        "work/chats/session-a.jsonl",
        &[
            header("a"),
            user(
                "0",
                "Here is the user's editor context as a JSON object. This is for your information only.",
            ),
            user("1", "go"),
            user(
                "2",
                "Here is a summary of changes in the user's editor context, in JSON format.",
            ),
            gemini("3", "[The previous response was interrupted before it completed.]"),
            user("4", LOOP),
            gemini("5", "trying another way"),
        ],
    );

    let events = home.read("a");

    assert_eq!(said(&events), ["user go", "gemini trying another way"]);
    assert_eq!(outcomes(&events), [TurnOutcome::Completed]);
}

#[test]
fn a_turn_that_gemini_nudged_after_an_empty_response_is_read_as_one() {
    let home = Home::new();
    home.log(
        "work/chats/session-a.jsonl",
        &[
            header("a"),
            user("1", "go"),
            calling("2", "c", "success"),
            json!({ "id": "3", "type": "user", "content": [response("c", "output", "ok")] }),
            gemini(
                "4",
                "[The previous response was interrupted before it completed.]",
            ),
            user(
                "5",
                "[System: You successfully executed a tool but returned an empty response. Please \
                 analyze the tool output and explain your progress or final answer.]",
            ),
            gemini("6", "done"),
        ],
    );

    let events = home.read("a");

    assert_eq!(said(&events), ["user go", "gemini done"]);
    assert_eq!(outcomes(&events), [TurnOutcome::Completed]);
}

#[test]
fn what_gemini_notes_between_turns_is_no_turn() {
    let notes = [
        // Leaving Plan Mode by hand.
        "User has manually exited Plan Mode. Switching to Default mode (edits will require \
         confirmation).",
        // `/directory add`.
        "- **Workspace Directories:**\n  - /work\n- **Directory Structure:**\n\nShowing up to 200 \
         items",
        // `!ls`.
        "I ran the following shell command:\n```sh\nls\n```\n\nThis produced the following \
         result:\n```\nmain.rs\n```",
    ];
    for note in notes {
        let home = Home::new();
        home.log(
            "work/chats/session-a.jsonl",
            &[
                header("a"),
                user("1", "go"),
                gemini("2", "done"),
                user("3", note),
                user("4", "next"),
                gemini("5", "ok"),
            ],
        );

        let events = home.read("a");

        assert_eq!(
            said(&events),
            ["user go", "gemini done", "user next", "gemini ok"]
        );
        assert_eq!(
            outcomes(&events),
            [TurnOutcome::Completed, TurnOutcome::Completed]
        );
    }
}

/// The call that a slash command makes, as Gemini CLI logs it once it is done. It was made at
/// 10:05, after the replies that [`gemini`] gives.
fn slash_command_call(name: &str, args: Value) -> Value {
    let id = format!("{name}-1798020300000-9f3b1c2d4e5a6");
    let mut result = response(&id, "output", "ok");
    result["functionResponse"]["name"] = json!(name);
    json!({ "id": id, "name": name, "args": args, "status": "success", "result": [result] })
}

/// What Gemini CLI logs for `/my-skill` after its call, up to the model's reply. It gives
/// `stand_in`, the call that the model sees, an id when it writes the message again.
fn skill_prompt(call: &Value, stand_in: Value) -> Vec<Value> {
    let mut activation = gemini("a", "");
    activation["content"] = json!([{ "functionCall": stand_in }]);
    let mut result = user("b", "");
    result["content"] = call["result"].clone();
    result["timestamp"] = json!("2026-12-23T11:00:00.000Z");
    vec![
        activation,
        result,
        gemini(
            "c",
            "[The previous response was interrupted before it completed.]",
        ),
        shown_as(
            "d",
            "Use the skill my-skill",
            json!({ "text": "/my-skill" }),
        ),
        gemini("e", "ok"),
    ]
}

#[test]
fn a_skill_that_the_user_runs_belongs_to_the_turn_of_its_prompt() {
    let skill_turn = [
        "turn_started",
        r#"user [{"type":"text","text":"/my-skill"}]"#,
        r#"call activate_skill Other "activate_skill""#,
        r#"called Completed "ok""#,
        "assistant_started",
        r#"text "ok""#,
        "assistant_finished",
        r#"turn_finished {"type":"completed"}"#,
    ];
    let args = json!({ "name": "my-skill" });
    let call = slash_command_call("activate_skill", args.clone());
    let stand_ins = [
        json!({ "name": "activate_skill", "args": args }),
        json!({ "name": "activate_skill", "args": args, "id": "synth_activate_skill_0a1b2c" }),
    ];
    for stand_in in stand_ins {
        // After a finished Turn, the call is added to its last reply.
        let home = Home::new();
        let mut answer = gemini("2", "done");
        let mut log = vec![header("a"), user("1", "go"), answer.clone()];
        answer["toolCalls"] = json!([call]);
        log.push(answer);
        log.extend(skill_prompt(&call, stand_in.clone()));
        home.log("work/chats/session-a.jsonl", &log);

        let events = home.read("a");

        assert_eq!(
            outcomes(&events),
            [TurnOutcome::Completed, TurnOutcome::Completed]
        );
        assert_eq!(lines(&events)[6..], skill_turn);
        // The first Turn ended with its answer, not when the skill ran.
        assert_eq!(events[5].event.anchor, events[4].event.anchor);
        let rest = home
            .reader()
            .read(
                &NativeSessionId::new("a"),
                Some(&Anchor::gemini_message_id("2")),
            )
            .unwrap();
        assert_eq!(rest, events[6..]);

        // As the first prompt, it gets a reply of its own.
        let home = Home::new();
        let mut own = gemini("2", "");
        own["toolCalls"] = json!([call]);
        let mut log = vec![header("a"), user("1", "<session_context>\nToday"), own];
        log.extend(skill_prompt(&call, stand_in));
        home.log("work/chats/session-a.jsonl", &log);

        assert_eq!(lines(&home.read("a")), skill_turn);
    }
}

#[test]
fn a_command_that_gemini_runs_for_the_user_leaves_the_turn_as_it_ended() {
    let home = Home::new();
    let mut answer = gemini("2", "done");
    // `/setup-github`.
    answer["toolCalls"] = json!([slash_command_call(
        "run_shell_command",
        json!({ "command": "echo" })
    )]);
    let mut cancelled = calling("4", "run_shell_command-1798020300000-0", "cancelled");
    cancelled["content"] = json!("let me look");
    home.log(
        "work/chats/session-a.jsonl",
        &[
            header("a"),
            user("1", "go"),
            answer,
            // The model's own call, which Gemini CLI named when the user cancelled it.
            user("3", "next"),
            cancelled,
        ],
    );

    let events = home.read("a");

    assert_eq!(
        outcomes(&events),
        [TurnOutcome::Completed, TurnOutcome::Interrupted]
    );
    let calls = lines(&events)
        .iter()
        .filter(|line| line.starts_with("call "))
        .count();
    assert_eq!(calls, 2);
}

#[test]
fn a_command_that_runs_after_a_notice_leaves_the_turn_as_it_ended() {
    let ends = [
        (gemini("2", "done"), TurnOutcome::Completed),
        (
            shown_line("2", "info", "Request cancelled."),
            TurnOutcome::Interrupted,
        ),
        (
            shown_line("2", "error", "[API Error: quota]"),
            TurnOutcome::Failed {
                error: "[API Error: quota]".to_owned(),
            },
        ),
    ];
    for (end, outcome) in ends {
        for tool in ["save_memory", "activate_skill"] {
            for kind in ["info", "warning", "error"] {
                for next in [None, Some(at("10:06:00", user("5", "next")))] {
                    // The notice is the last message, so the call gets a reply of its own once
                    // it is done.
                    let home = Home::new();
                    let mut own = at("10:05:01", gemini("4", ""));
                    own["toolCalls"] = json!([slash_command_call(tool, json!({}))]);
                    let notice = shown_line("3", kind, "Attempting to save to memory: \"x\"");
                    let mut log = vec![header("a"), user("1", "go"), end.clone(), notice, own];
                    log.extend(next.clone());
                    home.log("work/chats/session-a.jsonl", &log);

                    let events = home.read("a");

                    let case = format!("{outcome:?}, {kind}, {tool}, {next:?}");
                    let found = lines(&events);
                    assert_eq!(outcomes(&events), std::slice::from_ref(&outcome), "{case}");
                    let index = |start: &str| {
                        let found = found.iter().position(|line| line.starts_with(start));
                        found.unwrap_or_else(|| panic!("no {start}: {case}"))
                    };
                    // A skill belongs to the prompt after it.
                    let is_in_next = tool == "activate_skill" && next.is_some();
                    assert_eq!(
                        index("call ") > index("turn_finished"),
                        is_in_next,
                        "{case}: {found:#?}"
                    );
                    // Reading on after the end of the Turn skips nothing.
                    let rest = home
                        .reader()
                        .read(
                            &NativeSessionId::new("a"),
                            Some(&Anchor::gemini_message_id("2")),
                        )
                        .unwrap();
                    assert_eq!(rest, events[index("turn_finished") + 1..], "{case}");
                }
            }
        }
    }
}

#[test]
fn the_models_call_that_follows_a_notice_in_an_older_session_is_its_own() {
    // A notice came while the tool ran, so the call that the reply made at 10:00:01.9 got a
    // message of its own.
    let mut own = at("10:00:05", gemini("4", ""));
    own["toolCalls"] = json!([older_call("run_shell_command", 1_900, "success")]);
    let notice = shown_line("3", "info", "Model set to pro");
    let mut messages = vec![
        user("1", "run the tests"),
        gemini("2", "Let me run them."),
        notice,
        own,
    ];
    let home = Home::new();
    older_log(&home, json!(messages));
    assert_eq!(outcomes(&home.read("a")), []);

    messages.push(at("10:06:00", user("5", "next")));
    older_log(&home, json!(messages));
    let events = home.read("a");
    assert_eq!(outcomes(&events), [TurnOutcome::Interrupted]);
    let call = r#"call run_shell_command Command "run_shell_command""#;
    assert_eq!(anchor_of(&events, call).value, "4");
}

#[test]
fn a_skill_whose_prompt_was_never_logged_stays_in_the_last_turn() {
    let home = Home::new();
    let mut answer = gemini("2", "done");
    answer["toolCalls"] = json!([slash_command_call("activate_skill", json!({}))]);
    home.log(
        "work/chats/session-a.jsonl",
        &[header("a"), user("1", "go"), answer],
    );

    assert_eq!(
        lines(&home.read("a"))[5..],
        [
            r#"call activate_skill Other "activate_skill""#,
            r#"called Completed "ok""#,
            r#"turn_finished {"type":"completed"}"#,
        ]
    );
}

/// A session as versions before 0.29 wrote it: one record with every message.
fn older_log(home: &Home, messages: Value) {
    let mut record = header("a");
    record["messages"] = messages;
    let record = serde_json::to_string_pretty(&record).unwrap();
    home.write("work/chats/session-a.json", &record);
}

/// A call of the model that has no id from the API, as versions before 0.29 named it. It was
/// made `millis` after 10:00:00, while the reply of [`gemini`] at 10:00:02 streamed in.
fn older_call(name: &str, millis: i64, status: &str) -> Value {
    let id = format!("{name}-{}-9f3b1c2d4e5a6", 1_798_020_000_000 + millis);
    json!({ "id": id, "name": name, "args": {}, "status": status })
}

#[test]
fn the_models_calls_in_an_older_session_are_its_own() {
    let mut reply = gemini("2", "Let me run them.");
    reply["thoughts"] = json!([{ "subject": "Plan", "description": "run them" }]);
    let first = [
        "turn_started",
        r#"user [{"type":"text","text":"run the tests"}]"#,
        "reasoning_started",
        r#"reasoning "**Plan** run them""#,
        "reasoning_finished",
        "assistant_started",
        r#"text "Let me run them.""#,
        "assistant_finished",
        r#"call run_shell_command Command "run_shell_command""#,
    ];

    // The user cancelled the call, which ended the Turn.
    let home = Home::new();
    reply["toolCalls"] = json!([older_call("run_shell_command", 1_900, "cancelled")]);
    older_log(&home, json!([user("1", "run the tests"), reply]));
    let found = lines(&home.read("a"));
    assert_eq!(found[..9], first);
    assert_eq!(
        found[9..],
        ["called Failed ", r#"turn_finished {"type":"interrupted"}"#]
    );

    // Gemini CLI exited before the next reply.
    reply["toolCalls"] = json!([older_call("run_shell_command", 1_900, "success")]);
    older_log(
        &home,
        json!([user("1", "run the tests"), reply, user("3", "next")]),
    );
    let events = home.read("a");
    assert_eq!(lines(&events)[..9], first);
    assert_eq!(outcomes(&events), [TurnOutcome::Interrupted]);

    // The call of a later reply without text is added to the same message, and was made after
    // that was logged.
    reply["toolCalls"] = json!([
        older_call("run_shell_command", 1_900, "success"),
        older_call("activate_skill", 60_000, "success"),
    ]);
    older_log(
        &home,
        json!([
            user("1", "run the tests"),
            reply,
            gemini("3", "done"),
            user("4", "next")
        ]),
    );
    let events = home.read("a");
    let found = lines(&events);
    assert_eq!(found[..9], first);
    assert_eq!(found[10], r#"call activate_skill Other "activate_skill""#);
    assert_eq!(outcomes(&events), [TurnOutcome::Completed]);
}

#[test]
fn a_skill_that_the_model_loaded_in_an_older_session_stays_in_its_turn() {
    let home = Home::new();
    let mut loading = gemini("2", "");
    loading["toolCalls"] = json!([older_call("activate_skill", 1_900, "success")]);
    let turn = [
        "turn_started",
        r#"user [{"type":"text","text":"refactor"}]"#,
        r#"call activate_skill Other "activate_skill""#,
        "called Completed ",
        "assistant_started",
        r#"text "done""#,
        "assistant_finished",
        r#"turn_finished {"type":"completed"}"#,
    ];
    let mut messages = vec![user("1", "refactor"), loading, gemini("3", "done")];
    older_log(&home, json!(messages));
    assert_eq!(lines(&home.read("a")), turn);

    messages.push(user("4", "next"));
    older_log(&home, json!(messages));
    let found = lines(&home.read("a"));
    assert_eq!(found[..8], turn);
    assert_eq!(
        found[8..],
        ["turn_started", r#"user [{"type":"text","text":"next"}]"#]
    );
}

#[test]
fn a_prompt_that_loop_recovery_took_over_is_read_once() {
    let home = Home::new();
    // A loop in a Turn's first response makes Gemini CLI remove the prompt, and its own
    // message then holds what the user typed.
    let mut feedback = user("2", LOOP);
    feedback["displayContent"] = json!([{ "text": "go" }]);
    home.log(
        "work/chats/session-a.jsonl",
        &[
            header("a"),
            user("1", "go"),
            json!({ "$rewindTo": "1" }),
            feedback,
            gemini("3", "trying another way"),
        ],
    );

    let events = home.read("a");

    assert_eq!(said(&events), ["user go", "gemini trying another way"]);
    assert_eq!(outcomes(&events), [TurnOutcome::Completed]);
}

/// A user message whose content isn't what Gemini CLI shows for it.
fn shown_as(id: &str, content: &str, shown: Value) -> Value {
    let mut message = user(id, content);
    message["displayContent"] = json!([shown]);
    message
}

#[test]
fn a_turn_that_a_hook_kept_going_is_read_as_one() {
    let home = Home::new();
    let typed = json!({ "text": "go" });
    let result = response("c", "output", "ok");
    home.log(
        "work/chats/session-a.jsonl",
        &[
            header("a"),
            user("1", "go"),
            gemini("2", "done"),
            // An `AfterAgent` hook that blocks sends its reason, shown as the prompt.
            shown_as("3", "tests still fail, keep going", typed.clone()),
            gemini("4", "fixed"),
            shown_as("5", "tests still fail, keep going", typed),
            calling("6", "c", "success"),
            json!({ "id": "7", "type": "user", "content": [result.clone()] }),
            gemini("8", "fixed again"),
            // After a tool call it is shown as the call's result.
            shown_as("9", "one more", result),
            gemini("10", "all done"),
        ],
    );

    let events = home.read("a");

    assert_eq!(
        said(&events),
        [
            "user go",
            "gemini done",
            "gemini fixed",
            "gemini fixed again",
            "gemini all done"
        ]
    );
    assert_eq!(outcomes(&events), [TurnOutcome::Completed]);
}

#[test]
fn a_prompt_that_the_user_sent_again_is_read_again() {
    let command = json!({ "text": "/review" });
    let file = json!({ "text": "look at @main.rs" });
    let cases = [
        // A custom command whose expansion holds what a shell command printed.
        [
            shown_as("1", "Review this diff:\n+a", command.clone()),
            shown_as("3", "Review this diff:\n+b", command),
        ],
        // A path that Gemini CLI resolved.
        [
            shown_as("1", "look at @src/main.rs", file.clone()),
            shown_as("3", "look at @src/main.rs", file.clone()),
        ],
        // A file that wasn't there the first time.
        [
            user("1", "look at @main.rs"),
            shown_as("3", "look at @main.rs\n--- Content", file),
        ],
        [user("1", "go"), user("3", "go")],
    ];
    for [first, second] in cases {
        let home = Home::new();
        home.log(
            "work/chats/session-a.jsonl",
            &[
                header("a"),
                first,
                gemini("2", "one"),
                second,
                gemini("4", "two"),
            ],
        );

        let events = home.read("a");

        let said = said(&events);
        assert_eq!(said.len(), 4, "{said:?}");
        assert_eq!(said[0], said[2]);
        assert_eq!(
            outcomes(&events),
            [TurnOutcome::Completed, TurnOutcome::Completed]
        );
    }
}

#[test]
fn a_write_cut_off_inside_a_character_costs_only_its_line() {
    let home = Home::new();
    let lines = format!("{}\n{}\n", header("a"), user("1", "hi"));
    let mut bytes = lines.into_bytes();
    bytes.extend(b"{\"id\":\"2\",\"content\":\"\xe2\x80");
    home.write("work/chats/session-a.jsonl", "");
    fs::write(
        home.path().join(".gemini/tmp/work/chats/session-a.jsonl"),
        bytes,
    )
    .unwrap();

    assert_eq!(said(&home.read("a")), ["user hi"]);
}

#[test]
fn sessions_recorded_under_the_macos_sandbox_are_found() {
    let home = Home::new();
    let chats = home.path().join(".cache/.gemini/tmp/work/chats");
    fs::create_dir_all(&chats).unwrap();
    let lines = format!("{}\n{}\n", header("a"), user("1", "hi"));
    fs::write(chats.join("session-a.jsonl"), lines).unwrap();

    assert_eq!(home.reader().discover().unwrap().len(), 1);
    assert_eq!(said(&home.read("a")), ["user hi"]);
}

#[cfg(unix)]
#[test]
fn a_directory_that_cannot_be_listed_is_flagged_and_hides_no_other_session() {
    let home = Home::new();
    home.log(
        "work/chats/session-a.jsonl",
        &[header("a"), user("1", "hi")],
    );
    home.write("broken/.project_root", "/home/user/broken");
    // A link to itself, which not even root can list.
    let chats = home.path().join(".gemini/tmp/broken/chats");
    std::os::unix::fs::symlink(&chats, &chats).unwrap();

    let found = home.reader().discover().unwrap();

    let ids: Vec<&str> = found.iter().map(|it| it.session_id.as_str()).collect();
    assert_eq!(ids, ["a", "broken/chats"]);
    assert!(matches!(
        found[1].flagged,
        Some(FlagReason::Undecodable { .. })
    ));
    assert_eq!(said(&home.read("a")), ["user hi"]);
}

/// A compression of the messages `removed`, which Gemini CLI replaces with a summary `summary`,
/// its acknowledgment and `copies` of the latest messages.
fn compression(summary: &str, copies: &[Value], removed: &[&str]) -> Vec<Value> {
    let mut records = vec![
        json!({ "$set": { "sessionId": "a" } }),
        rebuilt(
            summary,
            "user",
            "<state_snapshot>what happened</state_snapshot>",
        ),
        rebuilt(
            &format!("{summary}-ack"),
            "gemini",
            "Got it. Thanks for the additional context!",
        ),
    ];
    records.extend_from_slice(copies);
    records.push(json!({ "$patch": { "removeIds": removed } }));
    records
}

/// A session that was compressed after two Turns, with copies of the second one, and then had a
/// third Turn.
fn compressed() -> Vec<Value> {
    let call = json!({ "id": "4b", "type": "gemini", "content": [
        { "functionCall": { "id": "c", "name": "run_shell_command", "args": {} } },
    ] });
    let mut records = vec![
        header("a"),
        user("1", "first"),
        gemini("2", "one"),
        user("3", "second"),
        calling("4", "c", "success"),
    ];
    records.extend(compression(
        "s",
        &[rebuilt("3b", "user", "second"), call],
        &["1", "2", "3", "4"],
    ));
    records.extend([user("5", "third"), gemini("6", "three")]);
    records
}

#[test]
fn a_rewind_after_compression_goes_back_to_what_the_copy_stands_for() {
    let cases: [(&str, &[&str]); 3] = [
        // A copy stands for its original.
        ("3b", &["user first", "gemini one", "user again"]),
        (
            "4b",
            &["user first", "gemini one", "user second", "user again"],
        ),
        // The summary goes back to where the history was compressed.
        (
            "s",
            &["user first", "gemini one", "user second", "user again"],
        ),
    ];
    for (to, expected) in cases {
        let home = Home::new();
        let mut records = compressed();
        records.extend([json!({ "$rewindTo": to }), user("7", "again")]);
        home.log("work/chats/session-a.jsonl", &records);

        assert_eq!(said(&home.read("a")), expected, "rewind to {to}");
    }
    // The summary's rewind keeps the calls of the compressed history too.
    let home = Home::new();
    let mut records = compressed();
    records.push(json!({ "$rewindTo": "s" }));
    home.log("work/chats/session-a.jsonl", &records);
    let found = lines(&home.read("a"));
    assert!(
        found.iter().any(|line| line.starts_with("call ")),
        "{found:#?}"
    );
}

#[test]
fn a_rewind_after_a_second_compression_goes_back_to_the_original() {
    let home = Home::new();
    let mut records = compressed();
    records.extend(compression(
        "t",
        &[rebuilt("5b", "user", "third")],
        &["s", "s-ack", "3b", "4b", "5", "6"],
    ));
    records.extend([json!({ "$rewindTo": "5b" }), user("7", "again")]);
    home.log("work/chats/session-a.jsonl", &records);

    assert_eq!(
        said(&home.read("a")),
        ["user first", "gemini one", "user second", "user again"]
    );
}

#[test]
fn a_rewind_to_a_copy_of_merged_messages_goes_back_to_the_first_of_them() {
    let context = "Here is a summary of changes in the user's editor context, in JSON format.";
    let merged = json!({ "id": "3b", "type": "user", "content": [
        { "text": context }, { "text": "second" },
    ] });
    let notice = json!({ "id": "n", "type": "info", "content": "Model set to pro" });
    // What Gemini CLI doesn't send the model keeps no messages apart.
    for between in [vec![], vec![notice, gemini("t", "")]] {
        let home = Home::new();
        let mut records = vec![
            header("a"),
            user("1", "first"),
            gemini("2", "one"),
            user("3", context),
        ];
        records.extend(between);
        records.extend([user("4", "second"), gemini("5", "two")]);
        records.extend(compression(
            "s",
            &[merged.clone(), rebuilt("5b", "gemini", "two")],
            &["1", "2", "3", "n", "t", "4", "5"],
        ));
        let compressed = records.clone();
        records.extend([json!({ "$rewindTo": "3b" }), user("6", "again")]);
        home.log("work/chats/session-a.jsonl", &records);

        assert_eq!(
            said(&home.read("a")),
            ["user first", "gemini one", "user again"]
        );

        // The copy after the merged one still stands for its own original.
        let mut records = compressed;
        records.extend([json!({ "$rewindTo": "5b" }), user("6", "again")]);
        home.log("work/chats/session-a.jsonl", &records);

        assert_eq!(
            said(&home.read("a")),
            ["user first", "gemini one", "user second", "user again"]
        );
    }
}

#[test]
fn a_rewind_to_a_message_the_log_never_held_removes_everything() {
    let home = Home::new();
    let mut records = compressed();
    records.extend([json!({ "$rewindTo": "gone" }), user("7", "again")]);
    home.log("work/chats/session-a.jsonl", &records);

    assert_eq!(said(&home.read("a")), ["user again"]);
}

#[test]
fn a_lone_surrogate_costs_no_record() {
    let home = Home::new();
    // Gemini CLI cuts a long output by UTF-16 units, which can leave half an emoji.
    let cut = |record: Value| record.to_string().replace("CUT", "\\ud83d");
    let mut done = calling("2", "c", "success");
    done["toolCalls"][0]["result"] = json!([response("c", "output", "half CUT")]);
    let answered =
        json!({ "id": "3", "type": "user", "content": [response("c", "output", "half CUT")] });
    let records = [
        cut(header("CUT-is-not-in-the-id")).replace("\\ud83d-is-not-in-the-id", "a"),
        user("1", "go").to_string(),
        calling("2", "c", "scheduled").to_string(),
        cut(done),
        cut(answered),
    ];
    home.write("work/chats/session-a.jsonl", &records.join("\n"));

    let found = lines(&home.read("a"));

    assert!(
        found.contains(&"called Completed \"half \u{fffd}\"".to_owned()),
        "{found:#?}"
    );
}

#[test]
fn a_session_whose_first_record_has_a_lone_surrogate_keeps_its_id() {
    let home = Home::new();
    let mut first = header("a");
    first["summary"] = json!("half CUT");
    let lines = format!(
        "{}\n{}\n",
        first.to_string().replace("CUT", "\\ud83d"),
        user("1", "hi")
    );
    home.write("work/chats/session-named.jsonl", &lines);

    let found = home.reader().discover().unwrap();

    assert_eq!(found[0].session_id.as_str(), "a");
    assert_eq!(found[0].title.as_deref(), Some("half \u{fffd}"));
}

#[test]
fn a_subagent_that_failed_or_was_cancelled_is_not_reported_as_completed() {
    let home = Home::new();
    // Gemini CLI records a Subagent that died on an error as a successful call.
    let call = |id: &str, agent: &str, state: &str| {
        json!({ "id": id, "name": "invoke_agent", "status": "success", "agentId": agent,
            "args": { "agent_name": "generalist", "prompt": "look" },
            "resultDisplay": { "isSubagentProgress": true, "state": state },
            "result": [response(id, "output", "Subagent 'generalist' failed. Error: quota")] })
    };
    let mut reply = gemini("2", "");
    reply["toolCalls"] = json!([call("c1", "b", "error"), call("c2", "c", "cancelled")]);
    home.log(
        "work/chats/session-a.jsonl",
        &[header("a"), user("1", "go"), reply],
    );

    let found: Vec<String> = lines(&home.read("a"))
        .into_iter()
        .filter(|line| line.starts_with("subagent_done"))
        .collect();

    assert_eq!(
        found,
        [
            r#"subagent_done {"type":"failed","error":"Subagent 'generalist' failed. Error: quota"}"#,
            r#"subagent_done {"type":"stopped"}"#,
        ]
    );
}

#[test]
fn a_subagent_that_stopped_early_is_not_reported_as_completed() {
    let home = Home::new();
    // Gemini CLI shows a Subagent that hit a limit as completed, with the reason beside it.
    let call = |id: &str, agent: &str, reason: &str, result: &str| {
        json!({ "id": id, "name": "invoke_agent", "status": "success", "agentId": agent,
            "args": { "agent_name": "generalist", "prompt": "look" },
            "resultDisplay": { "isSubagentProgress": true, "state": "completed",
                "terminateReason": reason, "result": result } })
    };
    let mut reply = gemini("2", "");
    reply["toolCalls"] = json!([
        call("c1", "b", "TIMEOUT", "Agent timed out after 10 minutes."),
        call("c2", "c", "GOAL", "found it"),
        call("c3", "d", "ABORTED", ""),
    ]);
    home.log(
        "work/chats/session-a.jsonl",
        &[header("a"), user("1", "go"), reply],
    );

    let found: Vec<String> = lines(&home.read("a"))
        .into_iter()
        .filter(|line| line.starts_with("subagent_done"))
        .collect();

    assert_eq!(
        found,
        [
            r#"subagent_done {"type":"failed","error":"Agent timed out after 10 minutes."}"#,
            r#"subagent_done {"type":"completed"}"#,
            r#"subagent_done {"type":"stopped"}"#,
        ]
    );
}

#[test]
fn an_unnamed_subagent_is_never_placed_before_the_first_turn() {
    let home = Home::new();
    let mut early = header("b");
    early["startTime"] = json!("2026-12-23T09:00:00.000Z");
    home.log(
        "work/chats/session-a.jsonl",
        &[header("a"), user("1", "go"), gemini("2", "done")],
    );
    home.log("work/chats/a/b.jsonl", &[early, user("3", "look")]);

    assert_eq!(
        lines(&home.read("a"))[..2],
        ["turn_started", "subagent b ?"]
    );
}

#[test]
fn a_file_that_names_no_session_says_so_once() {
    let home = Home::new();
    home.write("work/chats/session-broken.jsonl", "{}");

    let found = home.reader().discover().unwrap();

    assert_eq!(
        found[0].flagged,
        Some(FlagReason::Undecodable {
            detail: "it names no session".to_owned()
        })
    );
}
