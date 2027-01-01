//! Reads Gemini CLI sessions through the session reader's public API.
//!
//! `fixtures/gemini/<version>/<scenario>/` holds the files that `cargo xtask record-harness
//! gemini <scenario>` recorded, as they were under `.gemini`, and `<scenario>.events.jsonl`
//! beside it pins what a full read of each of its sessions returns, in the order of their ids, or
//! why one isn't read. After a deliberate change to the events, rewrite it with
//! `UPDATE_HARNESS_EVENTS=<version>/<scenario>` and review the diff.
//!
//! What the recordings don't hold is written out here in the format that Gemini CLI writes since
//! 0.65.0.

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

use crate::gemini_home::{Home, VERSION, fixtures, recordings, snapshot};

const SESSION: &str = "00000000-0000-4000-8000-000000000001";
const SUBAGENT: &str = "00000000-0000-4000-8000-000000000002";
/// The id of the environment message, which starts every history of a main session.
const ENV: &str = "d04923d38bb0f6017037e74183378ef4";

/// One line that shows what an event is, with `>` before a Subagent's events.
fn line(event: &Event) -> String {
    let scope = if event.scope.is_some() { "> " } else { "" };
    let text = match &event.kind {
        EventKind::TurnStarted { .. } => "turn_started".to_owned(),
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
fn recorded_sessions_read_as_pinned() {
    let updated = std::env::var("UPDATE_HARNESS_EVENTS").unwrap_or_default();
    let recordings = recordings();
    assert!(!recordings.is_empty());
    for (version, scenario) in recordings {
        let name = format!("{version}/{scenario}");
        let home = Home::scenario(&version, &scenario);
        let mut read = String::new();
        for session in home.reader().discover().unwrap() {
            if let Some(reason) = session.flagged {
                let flagged = json!({ "session_id": session.session_id, "flagged": reason });
                read += &format!("{flagged}\n");
                continue;
            }
            for event in home.read(session.session_id.as_str()) {
                read += &(serde_json::to_string(&event).unwrap() + "\n");
            }
        }
        let pinned = fixtures().join(format!("{name}.events.jsonl"));
        if updated == name {
            fs::write(&pinned, &read).unwrap();
        }
        assert_eq!(read, fs::read_to_string(&pinned).unwrap(), "{name}");
    }
}

const HERON: [&str; 2] = [
    "user Name a bird that stands still in shallow water.",
    "gemini A heron.",
];
const SWIFT: [&str; 2] = [
    "user Name a bird that sleeps on the wing.",
    "gemini A swift.",
];
const CUCKOO: [&str; 2] = [
    "user Name a bird that lays its eggs in other nests.",
    "gemini A cuckoo.",
];
const TERN: [&str; 2] = [
    "user Name a bird that flies from pole to pole.",
    "gemini An arctic tern.",
];

const WREN: [&str; 2] = [
    "user Name a small bird that sings loudly.",
    "gemini A wren.",
];

/// The log of a recorded session, record by record.
fn log_of(home: &Home, session: &str) -> Vec<Value> {
    let files = snapshot(home.path()).into_iter();
    files
        .filter(|(path, _)| path.extension().is_some_and(|it| it == "jsonl"))
        .map(|(_, (contents, _))| {
            let lines = std::str::from_utf8(&contents).unwrap().lines();
            let records = lines.map(|line| serde_json::from_str(line).unwrap());
            records.collect::<Vec<Value>>()
        })
        .find(|log| log[0]["sessionId"] == session)
        .unwrap()
}

/// What a logged message says, as [`said`] has it.
fn logged_line(message: &Value) -> String {
    let content = &message["content"];
    let text = content.as_str().or(content[0]["text"].as_str()).unwrap();
    format!("{} {text}", message["type"].as_str().unwrap())
}

/// What happened in a recorded session, by what its scenario in `xtask/src/record/gemini.rs` did.
struct Happened<'a> {
    session: &'a str,
    /// The Turns that are part of the conversation, in order, as a prompt and its reply. Every
    /// one of them completed.
    told: &'a [[&'a str; 2]],
    /// What the user or Gemini CLI took back.
    taken_back: &'a [&'a str],
}

impl Happened<'_> {
    /// Asserts that the reader tells this, and that the log holds what it leaves out.
    fn assert_read(&self, home: &Home) {
        let events = home.read(self.session);
        assert_eq!(said(&events), self.told.as_flattened());
        let completed = vec![TurnOutcome::Completed; self.told.len()];
        assert_eq!(outcomes(&events), completed);

        let log = log_of(home, self.session);
        let messages = log.iter().filter(|record| record["id"].is_string());
        let logged: Vec<String> = messages.map(logged_line).collect();
        for line in self.taken_back {
            assert!(logged.iter().any(|logged| logged == line), "{line}");
        }
    }

    /// Asserts that the reader says it doesn't support the session, rather than read it wrong.
    /// What it would have to tell is checked against the messages that loading the checkpoint left
    /// in the log: the Turns in `told` but the first `summarized`, for which the summary stands.
    fn assert_unsupported(&self, home: &Home, summarized: usize) {
        assert_flagged_for_checkpoint(home, self.session, self.session);

        let log = log_of(home, self.session);
        let patches = log
            .iter()
            .filter_map(|record| record["$patch"]["removeIds"].as_array());
        let removed: Vec<&Value> = patches.flatten().collect();
        let messages = log
            .iter()
            .filter(|record| record["type"] == "user" || record["type"] == "gemini");
        let (gone, left): (Vec<&Value>, Vec<&Value>) =
            messages.partition(|message| removed.contains(&&message["id"]));
        let [gone, left] =
            [gone, left].map(|messages| messages.into_iter().map(logged_line).collect::<Vec<_>>());
        // The first two are the environment message, which holds the summary, and its answer.
        assert!(left[0].starts_with("user <session_context>"), "{left:?}");
        assert_eq!(left[1], format!("gemini {ANSWER}"));
        assert_eq!(left[2..], *self.told[summarized..].as_flattened());
        for line in self.taken_back {
            assert!(gone.iter().any(|gone| gone == line), "{line}");
        }
        // No request failed, so every Turn completed.
        assert!(log.iter().all(|record| record["type"] != "error"));
    }
}

#[test]
fn a_recorded_rewind_takes_back_a_prompt_from_before_the_compression() {
    let home = Home::scenario(VERSION, "compression-rewind");
    // The compression summarized the first Turn and kept a copy of the second, to which the
    // rewind went.
    let session = Happened {
        session: SESSION,
        told: &[HERON, CUCKOO],
        taken_back: &SWIFT,
    };
    session.assert_read(&home);
}

#[test]
fn a_recorded_request_that_failed_is_taken_back_and_its_prompt_read_once() {
    let home = Home::scenario(VERSION, "failed-request");
    // The first Turn of the second prompt ended with an error and was taken back whole, so only
    // the one that answered it is told.
    let session = Happened {
        session: SESSION,
        told: &[HERON, SWIFT],
        taken_back: &SWIFT[..1],
    };
    session.assert_read(&home);

    let log = log_of(&home, SESSION);
    let errors = log.iter().filter(|record| record["type"] == "error");
    assert_eq!(errors.count(), 1);
    let prompts = log
        .iter()
        .filter(|record| record["type"] == "user" && logged_line(record) == SWIFT[0]);
    assert_eq!(prompts.count(), 2);
}

#[test]
fn a_recorded_checkpoint_loaded_in_a_fresh_session_leaves_the_one_that_saved_it_readable() {
    let home = Home::scenario(VERSION, "checkpoint-fresh-session");
    let saved = Happened {
        session: SESSION,
        told: &[HERON, SWIFT],
        taken_back: &[],
    };
    saved.assert_read(&home);

    // The checkpoint holds a summary of the first Turn, which only the other session tells, and
    // a copy of the second.
    let loaded = Happened {
        session: "00000000-0000-4000-8000-000000000012",
        told: &[SWIFT, CUCKOO],
        taken_back: &[],
    };
    loaded.assert_unsupported(&home, 0);
}

#[test]
fn a_recorded_checkpoint_loaded_in_the_session_that_saved_it_is_reported_as_unsupported() {
    let home = Home::scenario(VERSION, "checkpoint-same-session");
    // Loading it took back what was said since it was saved.
    let session = Happened {
        session: SESSION,
        told: &[HERON, SWIFT, WREN],
        taken_back: &[CUCKOO, TERN].concat(),
    };
    session.assert_unsupported(&home, 1);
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
        "model": "gemini-3-flash",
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
fn a_patch_changes_the_order_of_what_was_said_and_nothing_else() {
    let home = Home::new();
    home.log(
        "work/chats/session-a.jsonl",
        &[
            header("a"),
            user("1", "first"),
            gemini("2", "one"),
            user("3", "left out"),
            gemini("4", "two"),
            // Gemini CLI logs what it now sends the model, which isn't what was said.
            json!({ "$patch": {
                "updates": [{ "id": "2", "content": [{ "text": "rewritten" }] }],
                "removeIds": ["3"],
                "orderIds": ["4", "2"],
            } }),
            json!({ "$patch": { "id": "4", "content": "rewritten too" } }),
            json!("not a record"),
        ],
    );

    assert_eq!(
        said(&home.read("a")),
        ["user first", "gemini two", "user left out", "gemini one"]
    );
}

#[test]
fn a_session_that_a_version_before_0_65_wrote_is_reported_as_unsupported() {
    let supported = [header("a"), user("1", "first"), gemini("2", "one")];
    let list = json!([user("1", "first"), gemini("2", "one")]);
    let mut whole = header("a");
    whole["messages"] = list.clone();
    let spread = serde_json::to_string_pretty(&whole).unwrap();
    let checkpoint = json!({ "$set": { "messages": list } });
    let logged = |records: &[Value]| -> String {
        records.iter().map(|record| format!("{record}\n")).collect()
    };
    let going_on = logged(&[&supported[..], &[checkpoint.clone(), user("3", "on")]].concat());
    let subagent = || ("a/b.jsonl", logged(&[header("b"), user("4", "look")]));
    let older_subagent = logged(&[header("b"), checkpoint]);
    let cases = [
        vec![("session-a.json", spread.clone())],
        // 0.65 resumed it.
        vec![
            ("session-a.json", spread),
            ("session-a.jsonl", logged(&supported)),
        ],
        vec![("session-a.jsonl", going_on.clone())],
        vec![("session-a.jsonl", logged(&[whole]))],
        // A session and its Subagents are one.
        vec![("session-a.jsonl", going_on), subagent()],
        vec![
            ("session-a.jsonl", logged(&supported)),
            ("a/b.jsonl", older_subagent),
        ],
    ];
    for files in cases {
        let home = Home::new();
        for (name, contents) in &files {
            home.write(&format!("work/chats/{name}"), contents);
        }
        home.log(
            "work/chats/session-c.jsonl",
            &[header("c"), user("5", "newer")],
        );

        let found = home.reader().discover().unwrap();

        let (newer, older) = found.split_last().unwrap();
        assert_eq!(newer.flagged, None);
        assert_eq!(said(&home.read("c")), ["user newer"]);
        let has_subagent = files.iter().any(|(name, _)| name.starts_with("a/"));
        assert_eq!(older.len(), if has_subagent { 2 } else { 1 }, "{files:?}");
        for session in older {
            let reason = session.flagged.clone().unwrap();
            assert!(
                matches!(&reason, FlagReason::Unsupported { detail } if detail.contains("0.65.0")),
                "{reason}"
            );
            let read = home.reader().read(&session.session_id, None);
            assert!(
                matches!(&read, Err(ReaderError::Flagged(why)) if *why == reason),
                "{read:?}"
            );
        }
    }
}

#[test]
fn a_session_with_several_copies_is_discovered_once_and_read_from_the_latest() {
    let home = Home::new();
    // A copy of the project's directory, from before the session went on.
    home.log(
        "copy/chats/session-a.jsonl",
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
fn a_directory_without_a_project_marker_has_no_cwd() {
    let home = Home::new();
    home.log(
        "work/chats/session-a.jsonl",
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
fn a_subagent_of_a_request_that_was_taken_back_is_neither_told_nor_listed() {
    // The user stopped the answer after the call had finished, or cancelled the call, which then
    // names no Subagent.
    for agent in [json!("b"), Value::Null] {
        for rollback in rollbacks(&["3", "4", "5"]) {
            for goes_on in [true, false] {
                let home = Home::new();
                let mut call = calling("4", "c1", "success");
                call["toolCalls"][0]["agentId"] = agent.clone();
                let result = json!({ "id": "5", "type": "user",
                    "content": [response("c1", "output", "found")] });
                let mut log = vec![
                    header("a"),
                    user("1", "go"),
                    gemini("2", "done"),
                    at("10:01:00", user("3", "research X")),
                    at("10:01:02", call),
                    at("10:01:10", result),
                    rollback.clone(),
                ];
                if goes_on {
                    log.push(at("10:05:00", user("6", "next")));
                }
                home.log("work/chats/session-a.jsonl", &log);
                let mut child = header("b");
                child["startTime"] = json!("2026-12-23T10:01:03.000Z");
                home.log("work/chats/a/b.jsonl", &[child, user("7", "look")]);

                assert_eq!(told(&home.read("a")), [""; 0], "{agent} {rollback}");
                let found = home.reader().discover().unwrap();
                let ids: Vec<&str> = found.iter().map(|it| it.session_id.as_str()).collect();
                assert_eq!(ids, ["a"], "{agent} {rollback}");
            }
        }
    }
}

#[test]
fn a_subagent_that_took_back_all_it_was_told_is_still_told() {
    let home = Home::new();
    let mut child = header("b");
    child["startTime"] = json!("2026-12-23T10:00:03.000Z");
    let mut mixed = calling("2", "c", "cancelled");
    let done = json!({ "id": "d", "name": "glob", "args": {}, "status": "success" });
    mixed["toolCalls"].as_array_mut().unwrap().push(done);
    home.log(
        "work/chats/session-a.jsonl",
        &[header("a"), user("1", "go"), mixed],
    );
    home.log(
        "work/chats/a/b.jsonl",
        &[child, user("3", "look"), json!({ "$rewindTo": "3" })],
    );

    // This also checks that whatever discovery links to a session is told there.
    assert_eq!(told(&home.read("a")), ["subagent b ?"]);
    assert_eq!(home.read("b"), []);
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
    let ends: [(&str, Vec<Value>, TurnOutcome); 7] = [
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
        // Gemini CLI takes back a reply once the user declined all that it wanted to do.
        (
            "declined calls",
            vec![
                calling("2", "c", "cancelled"),
                shown_line("2b", "info", "Request cancelled."),
                json!({ "$rewindTo": "2" }),
            ],
            TurnOutcome::Interrupted,
        ),
        (
            "declined calls, without a notice",
            vec![
                calling("2", "c", "cancelled"),
                json!({ "$patch": { "removeIds": ["2"] } }),
            ],
            TurnOutcome::Interrupted,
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

/// The two ways in which Gemini CLI logs that it took back the messages `ids`, which end its
/// history: alone, or with a change to a message that stays.
fn rollbacks(ids: &[&str]) -> [Value; 2] {
    let synced = json!([{ "id": "2", "content": [{ "text": "done" }] }]);
    [
        json!({ "$rewindTo": ids[0] }),
        json!({ "$patch": { "updates": synced, "removeIds": ids } }),
    ]
}

#[test]
fn a_request_that_failed_and_was_taken_back_leaves_the_turn_before_it_as_it_ended() {
    let ends = [
        (gemini("2", "done"), TurnOutcome::Completed),
        // Gemini CLI died while it worked on this one.
        (calling("2", "c", "success"), TurnOutcome::Interrupted),
    ];
    for (end, outcome) in ends {
        for rollback in rollbacks(&["3"]) {
            for next in [None, Some(user("5", "next"))] {
                let home = Home::new();
                let mut log = vec![header("a"), user("1", "go"), end.clone()];
                log.extend([user("3", "more"), rollback.clone()]);
                log.push(shown_line("4", "error", "[API Error: quota]"));
                log.extend(next.clone());
                home.log("work/chats/session-a.jsonl", &log);

                let events = home.read("a");

                let case = format!("{outcome:?}, {rollback}, {next:?}");
                assert_eq!(outcomes(&events), std::slice::from_ref(&outcome), "{case}");
                assert!(!said(&events).contains(&"user more".to_owned()), "{case}");
            }
        }
    }
}

#[test]
fn a_turn_whose_next_request_failed_and_was_taken_back_failed() {
    // What an `AfterAgent` hook sent, and what Gemini CLI sends after an empty response.
    let nudge = "[System: You successfully executed a tool but returned an empty response.";
    let cases = [
        (
            gemini("2", "done"),
            shown_as("3", "tests still fail", json!({ "text": "go" })),
        ),
        (calling("2", "c", "success"), user("3", nudge)),
    ];
    for (reply, request) in cases {
        let home = Home::new();
        home.log(
            "work/chats/session-a.jsonl",
            &[
                header("a"),
                user("1", "go"),
                reply,
                request,
                json!({ "$rewindTo": "3" }),
                shown_line("4", "error", "[API Error: quota]"),
                user("5", "next"),
            ],
        );

        let failed = TurnOutcome::Failed {
            error: "[API Error: quota]".to_owned(),
        };
        assert_eq!(outcomes(&home.read("a")), [failed]);
    }
}

#[test]
fn a_turn_after_one_that_was_taken_back_ends_as_its_own_records_say() {
    let home = Home::new();
    home.log(
        "work/chats/session-a.jsonl",
        &[
            header("a"),
            user("1", "go"),
            json!({ "$rewindTo": "1" }),
            shown_line("2", "error", "[API Error: quota]"),
            user("3", "again"),
            calling("4", "c", "success"),
            shown_line("5", "error", "[API Error: offline]"),
        ],
    );

    let events = home.read("a");

    assert_eq!(said(&events), ["user again"]);
    let failed = TurnOutcome::Failed {
        error: "[API Error: offline]".to_owned(),
    };
    assert_eq!(outcomes(&events), [failed]);
}

#[test]
fn what_gemini_shows_survives_that_it_writes_its_history_again() {
    let home = Home::new();
    let mut own = at("10:05:01", gemini("4", ""));
    own["toolCalls"] = json!([slash_command_call("save_memory", json!({}))]);
    home.log(
        "work/chats/session-a.jsonl",
        &[
            header("a"),
            user(ENV, "<session_context>\nToday"),
            user("0", "<hook_context>added by a hook</hook_context>"),
            user("1", "go"),
            calling("2", "c", "success"),
            shown_line("3", "error", "[API Error: offline]"),
            own,
            user("5", "? means what"),
            gemini("6", "a question"),
            // The model never saw the error, nor the command's call. A resumed session also
            // leaves out its old context, and what looks like a command.
            json!({ "$patch": { "removeIds": ["0", "3", "4", "5"] } }),
        ],
    );

    let events = home.read("a");

    assert_eq!(
        said(&events),
        ["user go", "user ? means what", "gemini a question"]
    );
    let failed = TurnOutcome::Failed {
        error: "[API Error: offline]".to_owned(),
    };
    assert_eq!(outcomes(&events), [failed, TurnOutcome::Completed]);
    let found = lines(&events);
    assert!(
        found.contains(&r#"call save_memory Other "save_memory""#.to_owned()),
        "{found:#?}"
    );
}

#[test]
fn a_command_before_a_request_that_was_taken_back_is_still_told() {
    // The notice and the call were never sent, so they are removed along with the prompt.
    for rollback in rollbacks(&["3", "4", "5"]) {
        let home = Home::new();
        let mut own = at("10:05:01", gemini("4", ""));
        own["toolCalls"] = json!([slash_command_call("save_memory", json!({}))]);
        home.log(
            "work/chats/session-a.jsonl",
            &[
                header("a"),
                user("1", "go"),
                gemini("2", "done"),
                shown_line("3", "info", "Attempting to save to memory: \"x\""),
                own,
                at("10:06:00", user("5", "more")),
                rollback.clone(),
                shown_line("6", "error", "[API Error: quota]"),
            ],
        );

        let events = home.read("a");

        assert_eq!(said(&events), ["user go", "gemini done"], "{rollback}");
        assert_eq!(outcomes(&events), [TurnOutcome::Completed], "{rollback}");
        let found = lines(&events);
        assert!(
            found.contains(&r#"call save_memory Other "save_memory""#.to_owned()),
            "{rollback}: {found:#?}"
        );
    }
}

#[test]
fn a_new_order_leaves_what_was_taken_back_where_it_was() {
    let home = Home::new();
    home.log(
        "work/chats/session-a.jsonl",
        &[
            header("a"),
            user("1", "go"),
            gemini("2", "done"),
            user("3", "failed"),
            json!({ "$rewindTo": "3" }),
            shown_line("4", "error", "[API Error: quota]"),
            user("5", "next"),
            gemini("6", "ok"),
            user("7", "why"),
            json!({ "$patch": { "orderIds": ["1", "2", "7", "6"] } }),
        ],
    );

    let events = home.read("a");

    assert_eq!(
        said(&events),
        [
            "user next",
            "user go",
            "gemini done",
            "user why",
            "gemini ok"
        ]
    );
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
            user(ENV, "<session_context>\nsetup"),
            typed,
            thinking,
        ],
    );

    assert_eq!(
        lines(&home.read("a"))[..4],
        [
            "turn_started",
            r#"user [{"type":"text","text":"/review"},{"type":"attachment","attachment":{"type":"native","media_type":"image/png","block":{"inlineData":{"mimeType":"image/png","data":"AA=="}}}}]"#,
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
            user(ENV, CONTEXT),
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
        let mut log = vec![header("a"), user(ENV, "<session_context>\nToday"), own];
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
        user(ENV, CONTEXT),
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
        // The summary goes back to before the copies after it.
        ("s", &["user first", "gemini one", "user again"]),
    ];
    for (to, expected) in cases {
        let home = Home::new();
        let mut records = compressed();
        records.extend([json!({ "$rewindTo": to }), user("7", "again")]);
        home.log("work/chats/session-a.jsonl", &records);

        assert_eq!(said(&home.read("a")), expected, "rewind to {to}");
    }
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
            user(ENV, CONTEXT),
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

/// What Gemini CLI logs when it writes its whole history again, message by message, to shorten
/// what tools returned: the messages `copies` in place of `removed`.
fn rewritten(copies: &[Value], removed: &[&str]) -> Vec<Value> {
    let noted = json!({ "$set": { "lastUpdated": "2026-12-23T10:30:00.000Z" } });
    let mut records: Vec<Value> = copies
        .iter()
        .flat_map(|copy| [at("10:30:00", copy.clone()), noted.clone()])
        .collect();
    records.push(json!({ "$patch": { "removeIds": removed } }));
    records
}

#[test]
fn a_history_that_gemini_wrote_again_keeps_what_was_said() {
    let result = |id: &str, text: &str| {
        json!({ "id": id, "timestamp": "2026-12-23T10:00:03.000Z", "type": "user",
            "content": [response("c", "output", text)] })
    };
    let call = json!({ "functionCall": { "id": "c", "name": "run_shell_command", "args": {} } });
    let mut calls = rebuilt("2b", "gemini", "");
    calls["content"] = json!([call]);
    let mut log = vec![
        header("a"),
        shown_as("1", "expanded", json!({ "text": "/review" })),
        calling("2", "c", "success"),
        result("3", "a long output"),
        gemini("4", "done"),
    ];
    let home = Home::new();
    home.log("work/chats/session-a.jsonl", &log);
    let before = home.read("a");

    log.extend(rewritten(
        &[
            rebuilt("1b", "user", "expanded"),
            calls,
            result("3b", "masked"),
            rebuilt("4b", "gemini", "done"),
        ],
        &["1", "2", "3", "4"],
    ));
    home.log("work/chats/session-a.jsonl", &log);
    assert_eq!(home.read("a"), before);

    // A copy that is taken back takes back its original.
    log.push(json!({ "$rewindTo": "4b" }));
    home.log("work/chats/session-a.jsonl", &log);
    assert_eq!(home.read("a"), before[..before.len() - 4]);
}

#[test]
fn a_compressed_history_that_gemini_wrote_again_stays_as_it_was() {
    let mut log = compressed();
    log.extend([
        user("7", "fourth"),
        calling("8", "d", "success"),
        result("r8", "d", "a long output"),
        gemini("9", "four"),
    ]);
    let home = Home::new();
    home.log("work/chats/session-a.jsonl", &log);
    let before = home.read("a");

    let copy = |id: &str, as_id: &str| {
        let found = log.iter().find(|record| record["id"] == id);
        let mut copy = found.unwrap().clone();
        copy["id"] = json!(as_id);
        copy
    };
    let copies = [
        rebuilt("envc", "user", CONTEXT),
        rebuilt("sc", "user", SUMMARY),
        rebuilt("kc", "gemini", ANSWER),
        rebuilt("3c", "user", "second"),
        copy("4b", "4c"),
        rebuilt("5c", "user", "third"),
        rebuilt("6c", "gemini", "three"),
        rebuilt("7c", "user", "fourth"),
        copy("8", "8c"),
        result("r8c", "d", "masked"),
        rebuilt("9c", "gemini", "four"),
    ];
    let removed = [ENV, "s", "s-ack", "3b", "4b", "5", "6", "7", "8", "r8", "9"];
    log.extend(rewritten(&copies, &removed));
    home.log("work/chats/session-a.jsonl", &log);

    assert_eq!(home.read("a"), before);
}

#[test]
fn a_copy_without_its_image_still_stands_for_its_original() {
    let image = json!({ "inlineData": { "mimeType": "image/png", "data": "AA==" } });
    let omitted = "[Binary content omitted from previous turn to conserve memory]";
    let with = |id: &str, part: Value| {
        let mut message = user(id, "look");
        message["content"].as_array_mut().unwrap().push(part);
        message
    };
    let mut log = vec![header("a"), user(ENV, CONTEXT)];
    log.extend([user("1", "first"), gemini("2", "one")]);
    log.extend([with("3", image), gemini("4", "a cat")]);
    log.extend(compression(
        "s",
        &[with("3b", json!({ "text": omitted }))],
        &["1", "2", "3", "4"],
    ));
    log.extend([json!({ "$rewindTo": "3b" }), user("5", "again")]);
    let home = Home::new();
    home.log("work/chats/session-a.jsonl", &log);

    assert_eq!(
        said(&home.read("a")),
        ["user first", "gemini one", "user again"]
    );
}

#[test]
fn a_rollback_after_a_compression_takes_back_the_original_of_a_copy() {
    let home = Home::new();
    let mut log = compressed();
    log.push(json!({ "$patch": { "removeIds": ["4b", "5", "6"] } }));
    log.push(user("7", "again"));
    home.log("work/chats/session-a.jsonl", &log);

    let events = home.read("a");

    assert_eq!(
        said(&events),
        ["user first", "gemini one", "user second", "user again"]
    );
    assert!(lines(&events).iter().all(|line| !line.starts_with("call ")));
}

#[test]
fn a_rewind_to_a_message_the_log_never_held_removes_everything() {
    let home = Home::new();
    let mut records = compressed();
    records.extend([json!({ "$rewindTo": "gone" }), user("7", "again")]);
    home.log("work/chats/session-a.jsonl", &records);

    assert_eq!(said(&home.read("a")), ["user again"]);
}

/// The environment message, which starts every history of a main session under the same id.
const CONTEXT: &str = "<session_context>\nThis is the Gemini CLI.\n</session_context>";
const SUMMARY: &str = "<state_snapshot>what happened</state_snapshot>";
const ANSWER: &str = "Got it. Thanks for the additional context!";

/// An update of a `$patch` that gives the message `id` these texts.
fn update(id: &str, texts: &[&str]) -> Value {
    let parts: Vec<Value> = texts.iter().map(|text| json!({ "text": text })).collect();
    json!({ "id": id, "content": parts })
}

fn patch(updates: &[Value], removed: &[&str]) -> Value {
    json!({ "$patch": { "updates": updates, "removeIds": removed } })
}

fn result(id: &str, call: &str, output: &str) -> Value {
    json!({ "id": id, "timestamp": "2026-12-23T10:00:03.000Z", "type": "user",
        "content": [response(call, "output", output)] })
}

/// What `log` reads as.
fn read(log: &[Value]) -> Vec<SessionEvent> {
    let home = Home::new();
    home.log("work/chats/session-a.jsonl", log);
    home.read("a")
}

/// A first Turn whose prompt Gemini CLI merges into the environment message when it shortens what
/// the tool returned. The two parts are the Turn and what that logs.
fn shortened() -> (Vec<Value>, Value) {
    let mut call = calling("g1", "c1", "success");
    call["toolCalls"][0]["result"] = json!([response("c1", "output", "a long output")]);
    let turn = vec![
        header("a"),
        user(ENV, CONTEXT),
        shown_as("p1", "expanded", json!({ "text": "/review" })),
        call,
        result("r1", "c1", "a long output"),
        gemini("g2", "one"),
    ];
    let shorter = response("c1", "output", "a [Tool output collapsed]");
    let shortened = patch(
        &[
            update(ENV, &[CONTEXT, "expanded"]),
            json!({ "id": "g1", "content": [
                { "functionCall": { "id": "c1", "name": "run_shell_command", "args": {} } },
            ], "toolCalls": [{ "id": "c1", "result": [shorter] }] }),
            json!({ "id": "r1", "content": [shorter] }),
            // Replies are logged without comments and the space around them.
            update("g2", &["one<!-- note -->\n"]),
        ],
        &["p1"],
    );
    (turn, shortened)
}

#[test]
fn shortening_what_tools_returned_changes_nothing_that_was_said() {
    let (turn, shortened) = shortened();
    let before = read(&turn);
    let log = [turn, vec![shortened]].concat();
    assert_eq!(read(&log), before);

    let home = Home::new();
    home.log("work/chats/session-a.jsonl", &log);
    let prompt = Anchor::gemini_message_id("p1");
    let rest = home
        .reader()
        .read(&NativeSessionId::new("a"), Some(&prompt));
    assert_eq!(rest.unwrap(), before[2..]);
}

#[test]
fn a_prompt_merged_into_the_environment_message_outlives_it() {
    let (turn, shortened) = shortened();
    let before = read(&turn);
    let log = [turn, vec![shortened]].concat();
    let fresh = "<session_context>\nThis is the Gemini CLI, a day later.\n</session_context>";
    let later: [(&str, Vec<Value>); 3] = [
        ("resume", vec![patch(&[update(ENV, &[fresh])], &[])]),
        (
            "compression",
            vec![
                rebuilt("s", "user", SUMMARY),
                rebuilt("k", "gemini", ANSWER),
                patch(&[update(ENV, &[fresh])], &["g1", "r1", "g2"]),
            ],
        ),
        (
            "rewind to a later prompt",
            vec![
                user("p2", "no"),
                gemini("g3", "two"),
                json!({ "$rewindTo": "p2" }),
                patch(&[], &[ENV]),
            ],
        ),
    ];
    for (name, records) in later {
        let log = [log.clone(), records].concat();
        assert_eq!(read(&log), before, "{name}");

        // Rewinding to all that is left removes the summary and the environment message at last.
        if name == "compression" {
            let rewound = [json!({ "$rewindTo": "s" }), json!({ "$rewindTo": ENV })];
            assert_eq!(read(&[&log[..], &rewound].concat()), before, "{name}");
        }
        let next = [log, vec![user("p3", "next"), gemini("g4", "three")]].concat();
        assert_eq!(
            said(&read(&next)),
            ["user /review", "gemini one", "user next", "gemini three"],
            "{name}"
        );
    }
}

#[test]
fn shortening_after_a_compression_keeps_what_was_said_since() {
    let mut log = vec![
        header("a"),
        user(ENV, CONTEXT),
        user("p1", "first"),
        gemini("g1", "one"),
        user("p2", "second"),
        gemini("g2", "two"),
    ];
    log.extend(compression(
        "s",
        &[
            rebuilt("p2b", "user", "second"),
            rebuilt("g2b", "gemini", "two"),
        ],
        &["p1", "g1", "p2", "g2"],
    ));
    log.extend([
        user("p3", "third"),
        calling("g3", "c", "success"),
        result("r3", "c", "a long output"),
        gemini("g4", "three"),
    ]);
    let before = read(&log);
    let all = [
        "user first",
        "gemini one",
        "user second",
        "gemini two",
        "user third",
        "gemini three",
    ];
    assert_eq!(said(&before), all);

    // The environment message takes in the summary after it.
    log.push(patch(
        &[
            update(ENV, &[CONTEXT, SUMMARY]),
            json!({ "id": "r3", "content": [response("c", "output", "a")] }),
        ],
        &["s"],
    ));
    assert_eq!(read(&log), before);

    let resumed = [log.clone(), vec![patch(&[update(ENV, &[CONTEXT])], &[])]].concat();
    assert_eq!(read(&resumed), before);

    let rewound = [json!({ "$rewindTo": "p3" }), patch(&[], &[ENV])];
    assert_eq!(said(&read(&[&log[..], &rewound].concat())), all[..4]);

    let again = [
        rebuilt("t", "user", "<state_snapshot>more</state_snapshot>"),
        rebuilt("t-ack", "gemini", ANSWER),
        rebuilt("p3b", "user", "third"),
        patch(
            &[update(ENV, &[CONTEXT])],
            &["s-ack", "p2b", "g2b", "p3", "g3", "r3", "g4"],
        ),
    ];
    assert_eq!(read(&[&log[..], &again].concat()), before);
}

#[test]
fn a_history_written_again_with_merged_messages_keeps_what_was_said() {
    // Gemini CLI 0.65.0 writes the whole history again to shorten it, with the environment message
    // and the prompt after it as one.
    let copy = |id: &str, texts: &[&str]| {
        let mut message = update(id, texts);
        message["type"] = json!("user");
        message
    };
    let mut log = vec![
        header("a"),
        user(ENV, CONTEXT),
        user("p1", "first"),
        calling("c1", "c", "success"),
        result("r1", "c", "a long output"),
        gemini("g1", "one"),
    ];
    let before = read(&log);
    let mut call = calling("c1b", "c", "success");
    call["model"] = Value::Null;
    log.extend(rewritten(
        &[
            copy("env-b", &[CONTEXT, "first"]),
            call,
            result("r1b", "c", "masked"),
            rebuilt("g1b", "gemini", "one<!-- note -->\n"),
        ],
        &[ENV, "p1", "c1", "r1", "g1"],
    ));
    assert_eq!(read(&log), before);

    // Resuming leaves the merged message out and starts with the environment message again.
    log.extend([
        user(ENV, CONTEXT),
        json!({ "$patch": { "removeIds": ["env-b"], "orderIds": [ENV, "c1b", "r1b", "g1b"] } }),
    ]);
    assert_eq!(read(&log), before);

    // A compression, after which the summary is merged the same way, and a resume.
    log.extend([user("p2", "second"), gemini("g2", "two")]);
    let before = read(&log);
    log.extend(compression("s", &[], &["c1b", "r1b", "g1b", "p2", "g2"]));
    log.extend([
        user("p3", "third"),
        calling("c3", "d", "success"),
        result("r3", "d", "a long output"),
        gemini("g3", "three"),
    ]);
    let added = read(&log);
    assert_eq!(added[..before.len()], before);
    let mut call = calling("c3b", "d", "success");
    call["model"] = Value::Null;
    log.extend(rewritten(
        &[
            copy("env-c", &[CONTEXT, SUMMARY]),
            rebuilt("kc", "gemini", ANSWER),
            rebuilt("p3b", "user", "third"),
            call,
            result("r3b", "d", "masked"),
            rebuilt("g3b", "gemini", "three"),
        ],
        &[ENV, "s", "s-ack", "p3", "c3", "r3", "g3"],
    ));
    assert_eq!(read(&log), added);
    log.extend([
        user(ENV, CONTEXT),
        json!({ "$patch": {
            "removeIds": ["env-c"],
            "orderIds": [ENV, "kc", "p3b", "c3b", "r3b", "g3b"],
        } }),
    ]);
    assert_eq!(read(&log), added);
}

/// The log of a Subagent that was compressed after a hint, up to the compression, which writes the
/// summary and the latest messages over its first messages.
fn compressed_subagent() -> Vec<Value> {
    let mut nested = calling("g2", "c2", "success");
    nested["toolCalls"][0]["agentId"] = json!("c");
    let call = |id: &str| json!({ "functionCall": { "id": id, "name": "glob", "args": {} } });
    vec![
        header("b"),
        user("t", "research X"),
        calling("g1", "c1", "success"),
        result("r1", "c1", "found"),
        nested,
        result("r2", "c2", "found more"),
        gemini("g3", "half done"),
        user("h", "also Y"),
        calling("g4", "c4", "success"),
        patch(
            &[
                update("t", &[SUMMARY]),
                update("g1", &[ANSWER]),
                update("r1", &["also Y"]),
                json!({ "id": "g2", "content": [call("c4")] }),
            ],
            &["r2", "g3", "h", "g4"],
        ),
    ]
}

#[test]
fn a_compressed_subagent_keeps_its_task_and_conversation() {
    let home = Home::new();
    let read = |log: &[Value]| {
        home.log("work/chats/a/b.jsonl", log);
        home.read("b")
    };
    let mut naming = calling("2", "call-b", "success");
    naming["toolCalls"][0]["agentId"] = json!("b");
    home.log(
        "work/chats/session-a.jsonl",
        &[header("a"), user("1", "go"), naming],
    );
    home.log(
        "work/chats/a/c.jsonl",
        &[header("c"), user("n", "look closer")],
    );
    let mut log = compressed_subagent();
    let before = read(&log[..log.len() - 1]);
    assert_eq!(said(&before), ["user research X", "gemini half done"]);

    assert_eq!(read(&log), before);
    // The Subagent that a removed call names is still one of the session's.
    let found = home.reader().discover().unwrap();
    let ids: Vec<&str> = found.iter().map(|it| it.session_id.as_str()).collect();
    assert_eq!(ids, ["a", "b", "c"]);

    // The next compression changes the summary but not its answer.
    log.extend([
        result("r4", "c4", "found Y"),
        gemini("g5", "nearly done"),
        user("h2", "and Z"),
    ]);
    let before = read(&log);
    log.push(patch(
        &[
            update("t", &["<state_snapshot>more</state_snapshot>"]),
            update("r1", &["and Z"]),
        ],
        &["g2", "r4", "g5", "h2"],
    ));
    assert_eq!(read(&log), before);

    // A message whose id now stands for a later one takes back that one.
    log.push(json!({ "$rewindTo": "r1" }));
    log.push(gemini("g6", "done"));
    assert_eq!(
        said(&read(&log)),
        [
            "user research X",
            "gemini half done",
            "gemini nearly done",
            "gemini done"
        ]
    );
}

/// What Gemini CLI logs when the user loads a checkpoint: the messages of the checkpoint under new
/// ids, and then the removal of all that was there.
fn loaded(checkpoint: &[Value], removed: &[&str]) -> Vec<Value> {
    rewritten(checkpoint, removed)
}

/// Asserts that the session `a` that `log` records is flagged as unsupported and never read.
fn assert_loaded_checkpoint(log: &[Value], case: &str) {
    let home = Home::new();
    home.log("work/chats/session-a.jsonl", log);
    assert_eq!(home.reader().discover().unwrap().len(), 1, "{case}");
    assert_flagged_for_checkpoint(&home, "a", case);
}

/// Asserts that `session` is flagged as unsupported, for its checkpoint, and never read.
fn assert_flagged_for_checkpoint(home: &Home, session: &str, case: &str) {
    let id = NativeSessionId::new(session);
    let found = home.reader().discover().unwrap();

    let Some(session) = found.iter().find(|found| found.session_id == id) else {
        panic!("{case}: {found:#?}");
    };
    let Some(FlagReason::Unsupported { detail }) = &session.flagged else {
        panic!("{case}: {:?}", session.flagged);
    };
    assert!(detail.contains("checkpoint"), "{case}: {detail}");
    let error = home.reader().read(&id, None);
    assert!(
        matches!(
            error,
            Err(ReaderError::Flagged(FlagReason::Unsupported { .. }))
        ),
        "{case}: {error:?}"
    );
}

/// The first message of a checkpoint: what Gemini CLI merged of the environment message and the
/// user message after it, under a new id.
fn merged(id: &str, texts: &[&str]) -> Value {
    let mut message = update(id, texts);
    message["type"] = json!("user");
    message
}

#[test]
fn a_session_with_a_loaded_checkpoint_is_reported_as_unsupported() {
    let fresh = vec![header("a"), user(ENV, CONTEXT)];
    let turns = [
        fresh.clone(),
        vec![user("p1", "first"), gemini("g1", "Done.")],
    ]
    .concat();
    let second = vec![user("p2", "second"), gemini("g2", "Done.")];

    // A checkpoint of a compressed chat, loaded in a fresh session.
    let of_compressed = [
        merged("c0", &[CONTEXT, SUMMARY]),
        rebuilt("k", "gemini", ANSWER),
        rebuilt("p2c", "user", "second"),
        rebuilt("g2c", "gemini", "two"),
    ];
    let log = [
        fresh.clone(),
        loaded(&of_compressed, &[ENV]),
        vec![user("p3", "third"), gemini("g3", "three")],
    ]
    .concat();
    assert_loaded_checkpoint(&log, "compressed, in a fresh session");

    // A checkpoint saved right after a `/compress`, loaded in the same session.
    let log = [
        turns.clone(),
        compression("s", &[], &["p1", "g1"]),
        vec![user("p4", "more"), gemini("g4", "four")],
        loaded(&of_compressed[..2], &[ENV, "s", "s-ack", "p4", "g4"]),
    ]
    .concat();
    assert_loaded_checkpoint(&log, "after a /compress, in the same session");

    // A checkpoint without a compression, with a reply that was repeated since.
    let checkpoint = [
        merged("c0", &[CONTEXT, "first"]),
        rebuilt("gc", "gemini", "Done."),
    ];
    let all = [ENV, "p1", "g1", "p2", "g2"];
    let log = [turns.clone(), second.clone(), loaded(&checkpoint, &all)].concat();
    assert_loaded_checkpoint(&log, "a repeated reply");

    // One of the conversation as it is can't be told apart from the history that Gemini CLI
    // writes again to shorten it, but that shortens something.
    let log = [turns.clone(), loaded(&checkpoint, &[ENV, "p1", "g1"])].concat();
    assert_loaded_checkpoint(&log, "of the conversation as it is");

    // One of another conversation.
    let other = [
        merged("c0", &[CONTEXT, "other"]),
        rebuilt("gc", "gemini", "else"),
    ];
    let log = [fresh.clone(), loaded(&other, &[ENV])].concat();
    assert_loaded_checkpoint(&log, "of another conversation");

    // A rewind removes the environment message, so a checkpoint saved after one holds none.
    let rewound = [
        turns.clone(),
        second.clone(),
        vec![json!({ "$rewindTo": "p2" }), patch(&[], &[ENV])],
    ]
    .concat();
    let without = [
        rebuilt("c0", "user", "other"),
        rebuilt("gc", "gemini", "else"),
    ];
    let log = [rewound.clone(), loaded(&without, &["p1", "g1"])].concat();
    assert_loaded_checkpoint(&log, "without the environment message");
    let log = [fresh, loaded(&without, &[ENV])].concat();
    assert_loaded_checkpoint(&log, "without it, in a fresh session");

    // Loaded after a rewind to the first prompt, nothing is removed.
    let emptied = [turns.clone(), vec![json!({ "$rewindTo": "p1" })]].concat();
    let cleanup = json!({ "$rewindTo": ENV });
    for checkpoint in [&checkpoint, &without] {
        let log = [emptied.clone(), vec![cleanup.clone()], checkpoint.to_vec()].concat();
        assert_loaded_checkpoint(&log, "after a rewind to the start");
    }

    // A first request that failed is taken back as a rewind is logged.
    let failed = vec![user("p0", "lost"), json!({ "$rewindTo": "p0" })];
    let log = [
        vec![header("a"), user(ENV, CONTEXT)],
        failed,
        loaded(&without, &[ENV]),
    ]
    .concat();
    assert_loaded_checkpoint(&log, "after a request that failed");

    // Loaded right after a rewind.
    let log = [rewound, vec![json!({ "$rewindTo": "p1" })]].concat();
    let log = [log, without.to_vec()].concat();
    assert_loaded_checkpoint(&log, "into an emptied history");
}

#[test]
fn a_rewind_alone_is_not_taken_for_a_loaded_checkpoint() {
    let turns = [
        header("a"),
        user(ENV, CONTEXT),
        user("p1", "first"),
        gemini("g1", "one"),
        user("p2", "second"),
        gemini("g2", "two"),
    ];
    let cases = [
        vec![json!({ "$rewindTo": "p2" }), patch(&[], &[ENV])],
        vec![json!({ "$rewindTo": "p1" }), json!({ "$rewindTo": ENV })],
        vec![json!({ "$rewindTo": "p1" }), patch(&[], &[ENV])],
    ];
    for rewind in cases {
        let next = [user("p3", "third"), gemini("g3", "three")];
        let log = [&turns[..], &rewind, &next].concat();

        let said = said(&read(&log));

        assert_eq!(
            said[said.len() - 2..],
            ["user third", "gemini three"],
            "{rewind:?}"
        );
    }
}

#[test]
fn a_loaded_checkpoint_flags_the_subagents_of_its_session() {
    let home = Home::new();
    let checkpoint = [
        merged("c0", &[CONTEXT, "other"]),
        rebuilt("gc", "gemini", "else"),
    ];
    let log = [
        vec![header("a"), user(ENV, CONTEXT)],
        loaded(&checkpoint, &[ENV]),
    ]
    .concat();
    home.log("work/chats/session-a.jsonl", &log);
    home.log(
        "work/chats/a/b.jsonl",
        &[header("b"), user("t", "research X"), gemini("r", "found")],
    );
    home.log(
        "work/chats/session-d.jsonl",
        &[header("d"), user("1", "hi")],
    );

    let found = home.reader().discover().unwrap();

    let flagged: Vec<(&str, bool)> = found
        .iter()
        .map(|it| {
            let is_unsupported = matches!(it.flagged, Some(FlagReason::Unsupported { .. }));
            (it.session_id.as_str(), is_unsupported)
        })
        .collect();
    assert_eq!(flagged, [("a", true), ("b", true), ("d", false)]);
    let error = home.reader().read(&NativeSessionId::new("b"), None);
    assert!(
        matches!(
            error,
            Err(ReaderError::Flagged(FlagReason::Unsupported { .. }))
        ),
        "{error:?}"
    );
}

#[test]
fn a_compressed_session_is_read_in_full() {
    let log = [compressed(), vec![user("7", "fourth"), gemini("8", "four")]].concat();
    let home = Home::new();
    home.log("work/chats/session-a.jsonl", &log);

    let found = home.reader().discover().unwrap();

    assert_eq!(found[0].flagged, None);
    assert_eq!(
        said(&home.read("a")),
        [
            "user first",
            "gemini one",
            "user second",
            "user third",
            "gemini three",
            "user fourth",
            "gemini four"
        ]
    );
}

#[test]
fn a_session_whose_context_a_hook_cleared_is_read_from_all_its_logs() {
    let home = Home::new();
    let mut later = header("a");
    later["startTime"] = json!("2026-12-23T10:05:00.000Z");
    // A cleared context starts a new log of the same session.
    home.log(
        "work/chats/session-2026-12-23T10-00-a.jsonl",
        &[
            header("a"),
            user(ENV, CONTEXT),
            user("p1", "first"),
            gemini("g1", "one"),
        ],
    );
    home.log(
        "work/chats/session-2026-12-23T10-05-a.jsonl",
        &[
            later,
            user(ENV, CONTEXT),
            at(
                "10:05:01",
                shown_as("p2", "keep going", json!({ "text": "first" })),
            ),
            at("10:05:02", gemini("g2", "two")),
        ],
    );

    let events = home.read("a");

    assert_eq!(said(&events), ["user first", "gemini one", "gemini two"]);
    assert_eq!(outcomes(&events), [TurnOutcome::Completed]);
    let found = home.reader().discover().unwrap();
    assert_eq!(found.len(), 1);
    assert_eq!(
        found[0].created_at,
        Some(Timestamp::from_unix_millis(1_798_020_000_000))
    );
}

#[test]
fn a_command_that_runs_after_a_compression_is_told() {
    // Its call is added to the last message, which is a copy or the answer to the summary.
    for copies in [
        vec![],
        vec![
            rebuilt("p1b", "user", "first"),
            rebuilt("g1b", "gemini", "one"),
        ],
    ] {
        let mut log = vec![header("a"), user(ENV, CONTEXT)];
        log.extend([user("p1", "first"), gemini("g1", "one")]);
        log.extend(compression("s", &copies, &["p1", "g1"]));
        let last = copies.last().cloned();
        let mut last = last.unwrap_or_else(|| rebuilt("s-ack", "gemini", ANSWER));
        last["toolCalls"] = json!([slash_command_call("save_memory", json!({}))]);
        log.push(last);

        let events = read(&log);

        assert_eq!(said(&events), ["user first", "gemini one"]);
        assert!(
            lines(&events).contains(&r#"call save_memory Other "save_memory""#.to_owned()),
            "{events:#?}"
        );
        assert_eq!(outcomes(&events), [TurnOutcome::Completed]);
    }
}

#[test]
fn what_gemini_fills_an_empty_message_with_was_not_said() {
    let mut thinking = gemini("g2", "");
    thinking["thoughts"] = json!([{ "subject": "", "description": "hm" }]);
    let log = [
        header("a"),
        user("p1", "go"),
        calling("g1", "c", "success"),
        result("r1", "c", "ok"),
        thinking,
        user("p2", ""),
    ];
    let before = read(&log);
    let filled = patch(
        &[
            update(
                "g2",
                &["[The previous response was interrupted before it completed.]"],
            ),
            update("p2", &["Please continue."]),
        ],
        &[],
    );
    assert_eq!(read(&[&log[..], &[filled]].concat()), before);
}

#[test]
fn a_file_that_a_tool_returned_merges_into_its_result() {
    let image = json!({ "inlineData": { "mimeType": "image/png", "data": "AA==" } });
    let received = "Binary content received. Proceeding with analysis.";
    let mut noted = rebuilt("k", "gemini", received);
    noted["content"][0]["thought"] = json!(true);
    noted["thoughts"] = json!([]);
    let log = [
        header("a"),
        user("p1", "look"),
        calling("g1", "c", "success"),
        result("r1", "c", "a file"),
        noted,
        json!({ "id": "i", "type": "info", "content": [image] }),
        gemini("g2", "a cat"),
    ];
    let before = read(&log);
    let merged = json!({ "id": "r1", "content": [response("c", "output", "a file"), image] });

    assert_eq!(
        read(&[&log[..], &[patch(&[merged], &["k", "i"])]].concat()),
        before
    );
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

#[test]
fn strips_trailing_stead_instructions_from_user_messages() {
    let wrapped =
        stead_harness::instructions::wrap_prompt_block(&stead_harness::instructions::build());
    let home = Home::new();
    let msg = json!({
        "id": "1",
        "timestamp": "2026-12-23T10:00:01.000Z",
        "type": "user",
        "content": [
            { "text": "Hello Gemini" },
            { "text": wrapped },
        ],
    });
    home.log(
        "work/chats/session-a.jsonl",
        &[header("a"), msg, gemini("2", "ok")],
    );
    // A Subagent task that quotes a trailing `<stead_instructions>` block must stay untouched,
    // both when reading the Subagent directly and in the parent's `SubagentStarted.prompt`.
    let subagent_task = format!("Inspect this quote:\n\n{wrapped}");
    home.log(
        "work/chats/a/sub.jsonl",
        &[
            header("sub"),
            user("s1", &subagent_task),
            gemini("s2", "done"),
        ],
    );
    let parent_events = home.read("a");
    let messages: Vec<_> = parent_events
        .iter()
        .filter_map(|ev| match &ev.event.kind {
            EventKind::UserMessage { content, .. } if ev.event.scope.is_none() => {
                Some(content.clone())
            }
            _ => None,
        })
        .collect();
    assert_eq!(
        messages,
        vec![vec![stead_harness::ContentBlock::text("Hello Gemini")]]
    );
    let subagent_prompt = parent_events.iter().find_map(|ev| match &ev.event.kind {
        EventKind::SubagentStarted { prompt, .. } => prompt.clone(),
        _ => None,
    });
    assert_eq!(subagent_prompt.as_deref(), Some(subagent_task.as_str()));

    let subagent_messages: Vec<_> = home
        .read("sub")
        .into_iter()
        .filter_map(|ev| match ev.event.kind {
            EventKind::UserMessage { content, .. } => Some(content),
            _ => None,
        })
        .collect();
    assert_eq!(
        subagent_messages,
        vec![vec![stead_harness::ContentBlock::text(subagent_task)]]
    );
}
