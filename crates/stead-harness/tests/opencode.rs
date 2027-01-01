//! The opencode session reader, over databases rebuilt from the sessions recorded in
//! `fixtures/opencode/<version>/`. `cargo xtask record-harness opencode <scenario>` records
//! them, and its module docs say what each scenario captures.
//!
//! A fixture has one record per line: `{"schema":…}` creates a table and `{"<table>":{…}}` is
//! one row of it. `<scenario>.events.jsonl` beside it pins what every session reads as. After a
//! deliberate change to them, rewrite it with `UPDATE_HARNESS_EVENTS=<version>/<scenario>` and
//! review the diff.

mod opencode_home;
mod session_checks;

use std::collections::BTreeMap;
use std::fs;
use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

use serde_json::{Value, json};
use stead_harness::event::{
    Anchor, Event, EventKind, NativeSessionId, SubagentOutcome, SubagentScope, ToolCallStatus,
    ToolKind, TurnOutcome,
};
use stead_harness::reader::{
    DiscoveredSession, FlagReason, ForkOrigin, ParentLink, ReaderError, SessionEvent, SessionReader,
};
use stead_harness::{ContentBlock, Timestamp};

use crate::opencode_home::{Home, V1, V2, fixture, recordings};
use crate::session_checks::{check_home, check_session};

impl Home {
    fn execute(&self, sql: &str) {
        self.database().execute_batch(sql).unwrap();
    }

    fn discover(&self) -> Vec<DiscoveredSession> {
        self.reader().discover().unwrap()
    }

    /// The top-level session that isn't a fork, and its Subagent's session.
    fn main_and_child(&self) -> (NativeSessionId, NativeSessionId) {
        let sessions = self.discover();
        let main = sessions
            .iter()
            .find(|session| session.parent.is_none() && session.fork.is_none())
            .unwrap();
        let child = sessions
            .iter()
            .find(|session| session.parent.is_some())
            .unwrap();
        (main.session_id.clone(), child.session_id.clone())
    }

    fn titled(&self, title: &str) -> NativeSessionId {
        let sessions = self.discover();
        let titled = sessions
            .into_iter()
            .find(|session| session.title.as_deref() == Some(title));
        titled.unwrap().session_id
    }

    fn read(&self, session: &NativeSessionId) -> Vec<SessionEvent> {
        self.reader().read(session, None).unwrap()
    }

    fn files(&self) -> BTreeMap<String, Vec<u8>> {
        fs::read_dir(&self.path)
            .unwrap()
            .map(|entry| {
                let entry = entry.unwrap();
                let name = entry.file_name().into_string().unwrap();
                (name, fs::read(entry.path()).unwrap())
            })
            .collect()
    }
}

fn now() -> i64 {
    let since = SystemTime::now().duration_since(UNIX_EPOCH).unwrap();
    since.as_millis().try_into().unwrap()
}

/// What each event is, in a word, with a `>` for one of a Subagent.
fn shape(events: &[SessionEvent]) -> Vec<String> {
    events
        .iter()
        .map(|SessionEvent { event, .. }| {
            let value = serde_json::to_value(event).unwrap();
            let scope = if event.scope.is_some() { ">" } else { "" };
            format!("{scope}{}", value["type"].as_str().unwrap())
        })
        .collect()
}

fn texts(events: &[SessionEvent]) -> Vec<&str> {
    events
        .iter()
        .filter_map(|SessionEvent { event, .. }| match &event.kind {
            EventKind::AssistantTextDelta { delta, .. } => Some(delta.as_str()),
            _ => None,
        })
        .collect()
}

fn prompts(events: &[SessionEvent]) -> Vec<&str> {
    events
        .iter()
        .filter_map(|SessionEvent { event, .. }| match &event.kind {
            EventKind::UserMessage { content, .. } => match content.as_slice() {
                [ContentBlock::Text { text }] => Some(text.as_str()),
                other => panic!("not one text block: {other:?}"),
            },
            _ => None,
        })
        .collect()
}

fn outcomes(events: &[SessionEvent]) -> Vec<TurnOutcome> {
    turn_ends(events)
        .into_iter()
        .map(|(_, outcome)| outcome)
        .collect()
}

/// Where each Turn of `events` ended, and how.
fn turn_ends(events: &[SessionEvent]) -> Vec<(Option<Anchor>, TurnOutcome)> {
    events
        .iter()
        .filter_map(|told| match &told.event.kind {
            EventKind::TurnFinished { outcome } => {
                Some((told.event.anchor.clone(), outcome.clone()))
            }
            _ => None,
        })
        .collect()
}

#[test]
fn a_full_read_tells_only_that_the_subagent_started_and_finished() {
    let home = Home::recorded(V2);
    let (main, child) = home.main_and_child();
    let events = home.read(&main);

    assert_eq!(
        shape(&events),
        [
            "turn_started",
            "user_message",
            "reasoning_started",
            "reasoning_delta",
            "reasoning_finished",
            "tool_call_started",
            "subagent_started",
            "tool_call_finished",
            // The model read the file itself too.
            "tool_call_started",
            "tool_call_finished",
            "reasoning_started",
            "reasoning_delta",
            "reasoning_finished",
            "assistant_message_started",
            "assistant_text_delta",
            "assistant_message_finished",
            "turn_finished",
            "subagent_finished",
            // The Subagent's report wakes the session for a second Turn.
            "turn_started",
            "reasoning_started",
            "reasoning_delta",
            "reasoning_finished",
            "assistant_message_started",
            "assistant_text_delta",
            "assistant_message_finished",
            "turn_finished",
        ]
    );
    assert_eq!(
        outcomes(&events),
        [TurnOutcome::Completed, TurnOutcome::Completed]
    );
    assert!(prompts(&events)[0].starts_with("Start a general subagent"));
    assert_eq!(
        texts(&events).last().unwrap(),
        &"The sum of the numbers in `notes.txt` (12, 7, 30) is 49."
    );
    for SessionEvent { timestamp, event } in &events {
        assert!(timestamp.is_some(), "{event:?}");
        assert!(event.anchor.is_some(), "{event:?}");
    }

    let scope = SubagentScope::new(child.as_str());
    for SessionEvent { event, .. } in &events {
        match &event.kind {
            EventKind::SubagentStarted {
                subagent,
                call_id,
                agent_type,
                ..
            } => {
                assert_eq!(subagent, &scope);
                assert!(call_id.is_some());
                assert_eq!(agent_type.as_deref(), Some("general"));
            }
            EventKind::SubagentFinished {
                subagent,
                outcome,
                result,
            } => {
                assert_eq!(subagent, &scope);
                assert_eq!(outcome, &SubagentOutcome::Completed);
                assert!(result.as_deref().unwrap().contains("49"));
            }
            _ => {}
        }
    }
}

#[test]
fn a_subagents_session_reads_as_its_conversation_in_its_scope() {
    let home = Home::recorded(V2);
    let (_, child) = home.main_and_child();
    let events = home.read(&child);

    assert_eq!(
        shape(&events),
        [
            ">user_message",
            ">assistant_message_started",
            ">assistant_text_delta",
            ">assistant_message_finished",
            ">tool_call_started",
            ">tool_call_finished",
            ">reasoning_started",
            ">reasoning_delta",
            ">reasoning_finished",
            ">assistant_message_started",
            ">assistant_text_delta",
            ">assistant_message_finished",
        ]
    );
    let scope = Some(SubagentScope::new(child.as_str()));
    assert!(events.iter().all(|event| event.event.scope == scope));
}

/// Adds a Subagent of `parent` to a 2.x database: a session with a prompt, an answer and the end.
fn add_subagent(home: &Home, id: &str, parent: &NativeSessionId) {
    let time = 1_798_012_508_000_i64;
    home.execute(&format!(
        "CREATE TEMP TABLE added AS SELECT * FROM session_v2 WHERE id = '{parent}'; \
         UPDATE added SET id = '{id}', parent_id = '{parent}', time_created = {time}; \
         INSERT INTO session_v2 SELECT * FROM added; \
         INSERT INTO session_message VALUES \
         ('msg_{id}_asked', '{id}', 'user', 1, {time}, {time}, '{{\"text\":\"look\"}}'), \
         ('msg_{id}_said', '{id}', 'assistant', 2, {time} + 1, {time} + 1, \
         '{{\"finish\":\"stop\",\"content\":[{{\"type\":\"text\",\"text\":\"found\"}}]}}'), \
         ('msg_{id}_idle', '{id}', 'idle', 3, {time} + 2, {time} + 2, \
         '{{\"outcome\":\"succeeded\"}}')"
    ));
}

#[test]
fn a_nested_subagent_is_told_by_the_session_that_started_it() {
    let home = Home::recorded(V2);
    let (main, child) = home.main_and_child();
    let before = shape(&home.read(&main));
    add_subagent(&home, "ses_nested", &child);

    check_home(&home.reader());

    assert_eq!(shape(&home.read(&main)), before);
    let scope = Some(SubagentScope::new(child.as_str()));
    let nested = SubagentScope::new("ses_nested");
    let told: Vec<Event> = home
        .read(&child)
        .into_iter()
        .map(|event| event.event)
        .filter(|event| {
            matches!(
                &event.kind,
                EventKind::SubagentStarted { subagent, .. }
                | EventKind::SubagentFinished { subagent, .. } if *subagent == nested
            )
        })
        .collect();
    assert_eq!(told.len(), 2);
    assert!(told.iter().all(|event| event.scope == scope));
}

#[test]
fn a_tool_call_carries_its_input_and_result() {
    let home = Home::recorded(V2);
    let (_, child) = home.main_and_child();
    let events = home.read(&child);

    let started = events
        .iter()
        .find_map(|SessionEvent { event, .. }| match &event.kind {
            EventKind::ToolCallStarted {
                tool_name,
                tool_kind,
                input,
                title,
                ..
            } => Some((tool_name.clone(), *tool_kind, input.clone(), title.clone())),
            _ => None,
        })
        .unwrap();
    assert_eq!(
        started,
        (
            "read".to_owned(),
            ToolKind::Read,
            json!({"path": "notes.txt"}),
            "notes.txt".to_owned()
        )
    );
    let (status, result) = events
        .iter()
        .find_map(|SessionEvent { event, .. }| match &event.kind {
            EventKind::ToolCallFinished { status, result, .. } => Some((*status, result.clone())),
            _ => None,
        })
        .unwrap();
    assert_eq!(status, ToolCallStatus::Completed);
    assert_eq!(
        result,
        Some(json!("Read file notes.txt, lines 1-3\n1: 12\n2: 7\n3: 30"))
    );
}

#[test]
fn a_1x_database_reads_the_same_conversation() {
    let home = Home::recorded(V1);
    let (main, child) = home.main_and_child();
    let events = home.read(&main);

    let shape = shape(&events);
    assert_eq!(
        shape[..6],
        [
            "turn_started",
            "user_message",
            "reasoning_started",
            "reasoning_delta",
            "reasoning_finished",
            "tool_call_started",
        ]
    );
    assert_eq!(shape.last().unwrap(), "turn_finished");
    assert_eq!(outcomes(&events), [TurnOutcome::Completed]);
    for expected in ["subagent_started", "subagent_finished"] {
        assert!(shape.iter().any(|kind| kind == expected), "{expected}");
    }
    assert!(prompts(&events)[0].contains("Start a general subagent"));
    assert!(texts(&events).last().unwrap().contains("49"));
    assert!(events.iter().all(|event| event.event.scope.is_none()));

    let scope = Some(SubagentScope::new(child.as_str()));
    let own = home.read(&child);
    assert!(prompts(&own)[0].contains("notes.txt"));
    assert!(own.iter().all(|event| event.event.scope == scope));
    assert_eq!(outcomes(&own), []);
}

#[test]
fn an_anchor_or_session_the_database_lacks_is_an_error() {
    let home = Home::recorded(V2);
    let (main, _) = home.main_and_child();

    for anchor in [
        Anchor::opencode_message_id("msg_none"),
        // Another Harness's anchor, even with a value this session has.
        Anchor::claude_uuid(home.read(&main)[0].event.anchor.clone().unwrap().value),
    ] {
        let read = home.reader().read(&main, Some(&anchor));
        assert!(matches!(read, Err(ReaderError::AnchorNotFound(found)) if found == anchor));
    }
    let missing = NativeSessionId::new("ses_none");
    assert!(matches!(
        home.reader().read(&missing, None),
        Err(ReaderError::SessionNotFound(found)) if found == missing
    ));
}

#[test]
fn discovery_reports_every_session_with_its_links() {
    let home = Home::recorded(V2);
    let sessions = home.discover();
    let (main, child) = home.main_and_child();
    let by_id = |id: &NativeSessionId| {
        sessions
            .iter()
            .find(|session| &session.session_id == id)
            .unwrap()
    };
    assert_eq!(sessions.len(), 3);

    let parent = by_id(&main);
    assert_eq!(parent.cwd.as_deref(), Some(Path::new("/work")));
    assert!(
        parent
            .title
            .as_deref()
            .unwrap()
            .to_lowercase()
            .contains("sum")
    );
    assert!(parent.created_at.unwrap() < parent.updated_at.unwrap());
    assert_eq!((&parent.parent, &parent.fork), (&None, &None));
    assert!(!parent.being_written);
    assert_eq!(parent.flagged, None);

    assert_eq!(
        by_id(&child).parent,
        Some(ParentLink {
            session_id: main.clone(),
            subagent: Some(SubagentScope::new(child.as_str())),
        })
    );

    let fork = sessions
        .iter()
        .find(|session| session.fork.is_some())
        .unwrap();
    let last = home.read(&main).last().unwrap().event.anchor.clone();
    assert_eq!(
        fork.fork,
        Some(ForkOrigin {
            session_id: main,
            at: last,
        })
    );
    assert_eq!(fork.parent, None);
}

#[test]
fn reading_a_fork_from_its_fork_point_leaves_out_what_it_copied() {
    let home = Home::recorded(V2);
    let fork = home
        .discover()
        .into_iter()
        .find(|session| session.fork.is_some())
        .unwrap();
    let at = fork.fork.unwrap().at.unwrap();

    let all = home.read(&fork.session_id);
    // The fork has no Subagent of its own: the one it copied a call to is the original's.
    assert!(all.iter().all(|event| event.event.scope.is_none()));
    assert!(!shape(&all).contains(&"subagent_started".to_owned()));

    let own = home.reader().read(&fork.session_id, Some(&at)).unwrap();
    assert_eq!(prompts(&own), ["Reply with the single word: ok"]);
    assert_eq!(texts(&own), ["ok"]);
    assert_eq!(shape(&own)[0], "turn_started");
    assert!(all.ends_with(&own));
}

#[test]
fn a_1x_discovery_reports_the_child_and_no_fork() {
    let home = Home::recorded(V1);
    let sessions = home.discover();
    let (main, child) = home.main_and_child();

    assert_eq!(sessions.len(), 2);
    assert!(sessions.iter().all(|session| session.fork.is_none()));
    assert!(sessions.iter().all(|session| !session.being_written));
    let cwd = sessions[0].cwd.as_deref();
    assert_eq!(cwd, Some(Path::new("/work")));
    let parent = sessions.iter().find(|s| s.session_id == child).unwrap();
    assert_eq!(parent.parent.as_ref().unwrap().session_id, main);
}

#[test]
fn a_running_turn_marks_the_session_and_its_parent_as_being_written() {
    let home = Home::recorded(V2);
    let (main, child) = home.main_and_child();
    let now = now();
    home.execute(&format!(
        "UPDATE session_v2 SET time_busy = {now}, time_idle = NULL, time_updated = {now} \
         WHERE id = '{child}'"
    ));

    let written: Vec<NativeSessionId> = home
        .discover()
        .into_iter()
        .filter(|session| session.being_written)
        .map(|session| session.session_id)
        .collect();
    assert_eq!(written.len(), 2);
    assert!(written.contains(&main) && written.contains(&child));
}

#[test]
fn a_turn_left_running_long_ago_is_not_being_written() {
    let home = Home::recorded(V2);
    let (main, _) = home.main_and_child();
    home.execute(
        "UPDATE session_v2 SET time_busy = 1, time_idle = NULL, time_updated = 0; \
         UPDATE session_message SET time_updated = 0; UPDATE session_part SET time_updated = 0",
    );

    assert!(home.discover().iter().all(|session| !session.being_written));
    assert_eq!(outcomes(&home.read(&main)).len(), 2);
}

#[test]
fn an_unanswered_prompt_leaves_the_turn_open_however_long_ago_it_was_sent() {
    let home = Home::recorded(V1);
    let (main, _) = home.main_and_child();
    let insert = |time: i64| {
        home.execute(&format!(
            "DELETE FROM message WHERE id = 'msg_new'; \
             INSERT INTO message VALUES ('msg_new', '{main}', {time}, {time}, \
             '{{\"role\":\"user\",\"time\":{{\"created\":{time}}}}}'); \
             DELETE FROM part WHERE id = 'prt_new'; \
             INSERT INTO part VALUES ('prt_new', 'msg_new', '{main}', {time}, {time}, \
             '{{\"type\":\"text\",\"text\":\"and again\"}}')"
        ));
    };

    insert(now());
    assert!(
        home.discover()
            .iter()
            .any(|s| s.session_id == main && s.being_written)
    );
    let events = home.read(&main);
    assert_eq!(shape(&events).last().unwrap(), "user_message");
    assert_eq!(outcomes(&events), [TurnOutcome::Completed]);

    // Long after, the prompt is still the last thing in the session.
    insert(1_798_100_000_000);
    home.execute(
        "UPDATE session SET time_updated = 0; UPDATE message SET time_updated = 0; \
         UPDATE part SET time_updated = 0",
    );
    assert!(home.discover().iter().all(|session| !session.being_written));
    let later = home.read(&main);
    assert_eq!(shape(&later), shape(&events));
    assert_eq!(outcomes(&later), [TurnOutcome::Completed]);
    check_session(&home.reader(), &main);
}

#[test]
fn an_unfinished_step_at_the_end_leaves_a_turn_and_a_subagent_open() {
    let home = Home::recorded(V2);
    let (main, child) = home.main_and_child();
    // Both died in their last step, long ago, before writing the end.
    home.execute(&format!(
        "DELETE FROM session_message WHERE type = 'idle' AND (session_id = '{child}' OR seq = 41); \
         UPDATE session_message SET data = json_remove(data, '$.finish', '$.time.completed') \
         WHERE (session_id = '{main}' AND seq = 33) OR (session_id = '{child}' AND seq = 15); \
         UPDATE session_v2 SET time_busy = 1, time_idle = NULL, time_updated = 0; \
         UPDATE session_message SET time_updated = 0; UPDATE session_part SET time_updated = 0"
    ));

    check_home(&home.reader());

    let events = home.read(&main);
    assert_eq!(outcomes(&events), [TurnOutcome::Completed]);
    let shape = shape(&events);
    assert!(shape.contains(&"subagent_started".to_owned()));
    assert!(!shape.contains(&"subagent_finished".to_owned()));
}

#[test]
fn a_staged_revert_takes_its_subagents_with_it() {
    let home = Home::recorded(V2);
    let (main, child) = home.main_and_child();
    add_subagent(&home, "ses_nested", &child);
    let prompt = home.read(&main)[0].event.anchor.clone().unwrap();
    home.execute(&format!(
        "UPDATE session_v2 SET revert = '{{\"messageID\":\"{}\"}}' WHERE id = '{main}'",
        prompt.value
    ));

    assert_eq!(home.read(&main), []);
    // What was taken back isn't listed either, down to the Subagents' own.
    assert!(
        home.discover()
            .iter()
            .all(|session| session.parent.is_none())
    );
    check_home(&home.reader());
}

#[test]
fn a_fork_taken_mid_turn_starts_its_own_turn() {
    let home = Home::recorded(V2);
    let (main, _) = home.main_and_child();
    let fork = home
        .discover()
        .into_iter()
        .find(|session| session.fork.is_some())
        .unwrap()
        .session_id;
    // Through the original's first step, which called tools and waited for them.
    let step = home.read(&main)[2].event.anchor.clone().unwrap();
    home.execute(&format!(
        "UPDATE session_v2 SET fork_boundary = \
         '{{\"type\":\"through\",\"messageID\":\"{}\"}}' WHERE id = '{fork}'; \
         DELETE FROM session_message WHERE session_id = '{fork}' AND seq BETWEEN 6 AND 41",
        step.value
    ));

    let at = home
        .discover()
        .into_iter()
        .find_map(|session| session.fork)
        .and_then(|fork| fork.at);
    assert_eq!(at, Some(step.clone()));
    let own = home.reader().read(&fork, Some(&step)).unwrap();
    assert_eq!(shape(&own)[..2], ["turn_started", "user_message"]);
    check_home(&home.reader());
}

#[test]
fn a_fork_taken_mid_step_points_at_the_last_message_it_copied() {
    let home = Home::recorded(V2);
    let (main, _) = home.main_and_child();
    let fork = home
        .discover()
        .into_iter()
        .find(|session| session.fork.is_some())
        .unwrap()
        .session_id;
    let all = home.read(&main);
    let prompt = all[0].event.anchor.clone().unwrap();
    let step = all[2].event.anchor.clone().unwrap();
    // The fork's boundary is the running step, which opencode doesn't copy.
    home.execute(&format!(
        "UPDATE session_message SET data = json_remove(data, '$.time.completed') \
         WHERE id = '{}'; \
         UPDATE session_v2 SET fork_boundary = \
         '{{\"type\":\"through\",\"messageID\":\"{}\"}}' WHERE id = '{fork}'; \
         DELETE FROM session_message WHERE session_id = '{fork}' AND seq BETWEEN 5 AND 41",
        step.value, step.value
    ));

    let at = home
        .discover()
        .into_iter()
        .find_map(|session| session.fork)
        .and_then(|fork| fork.at);
    assert_eq!(at, Some(prompt.clone()));
    let own = home.reader().read(&fork, Some(&prompt)).unwrap();
    assert_eq!(shape(&own)[..2], ["turn_started", "user_message"]);
    check_home(&home.reader());
}

/// Adds what 1.x stores for a `!command`: a prompt of its own making and a step that holds the
/// call, with no `finish`.
fn run_a_1x_command(home: &Home, session: &NativeSessionId, time: i64) {
    home.execute(&format!(
        "INSERT INTO message VALUES ('msg_cmd', '{session}', {time}, {time}, \
         '{{\"role\":\"user\",\"time\":{{\"created\":{time}}}}}'); \
         INSERT INTO part VALUES ('prt_cmd', 'msg_cmd', '{session}', {time}, {time}, \
         '{{\"type\":\"text\",\"synthetic\":true,\
         \"text\":\"The following tool was executed by the user\"}}'); \
         INSERT INTO message VALUES ('msg_ran', '{session}', {time} + 1, {time} + 1, \
         '{{\"role\":\"assistant\",\
         \"time\":{{\"created\":{time},\"completed\":{time}}}}}'); \
         INSERT INTO part VALUES ('prt_ran', 'msg_ran', '{session}', {time}, {time}, \
         '{{\"type\":\"tool\",\"tool\":\"bash\",\"callID\":\"call_ran\",\
         \"state\":{{\"status\":\"completed\",\"input\":{{\"command\":\"ls\"}},\
         \"output\":\"notes.txt\"}}}}')"
    ));
}

/// The command a `!ls` reads as, and its result.
fn assert_tells_the_command(events: &[SessionEvent]) {
    let call = events
        .iter()
        .find_map(|SessionEvent { event, .. }| match &event.kind {
            EventKind::ToolCallStarted {
                call_id,
                tool_kind,
                title,
                ..
            } if title == "ls" => Some((call_id.clone(), *tool_kind)),
            _ => None,
        })
        .unwrap();
    assert_eq!(call.1, ToolKind::Command);
    assert!(events.iter().any(|SessionEvent { event, .. }| matches!(
        &event.kind,
        EventKind::ToolCallFinished { call_id, status: ToolCallStatus::Completed, result, .. }
            if *call_id == call.0 && *result == Some(json!("notes.txt"))
    )));
}

#[test]
fn a_1x_shell_command_reads_outside_any_turn() {
    let home = Home::recorded(V1);
    let (main, _) = home.main_and_child();
    let before = home.read(&main);
    let time = now();
    run_a_1x_command(&home, &main, time);

    // It has finished, so nothing is writing the session.
    assert!(home.discover().iter().all(|session| !session.being_written));
    let events = home.read(&main);
    assert_eq!(events[..before.len()], before);
    assert_eq!(
        shape(&events[before.len()..]),
        ["tool_call_started", "tool_call_finished"]
    );
    assert_tells_the_command(&events);

    // The prompt after it starts its own Turn.
    let next = time + 2;
    home.execute(&format!(
        "INSERT INTO message VALUES ('msg_next', '{main}', {next}, {next}, \
         '{{\"role\":\"user\"}}'); \
         INSERT INTO part VALUES ('prt_next', 'msg_next', '{main}', {next}, {next}, \
         '{{\"type\":\"text\",\"text\":\"and again\"}}'); \
         INSERT INTO message VALUES ('msg_said', '{main}', {next} + 1, {next} + 1, \
         '{{\"role\":\"assistant\",\"finish\":\"stop\"}}'); \
         INSERT INTO part VALUES ('prt_said', 'msg_said', '{main}', {next}, {next}, \
         '{{\"type\":\"text\",\"text\":\"done\"}}')"
    ));
    let events = home.read(&main);
    assert_eq!(
        shape(&events[before.len()..]),
        [
            "tool_call_started",
            "tool_call_finished",
            "turn_started",
            "user_message",
            "assistant_message_started",
            "assistant_text_delta",
            "assistant_message_finished",
            "turn_finished",
        ]
    );
    assert_eq!(
        outcomes(&events),
        [TurnOutcome::Completed, TurnOutcome::Completed]
    );
    check_home(&home.reader());
}

#[test]
fn a_shell_command_2x_imported_from_1x_reads_outside_any_turn() {
    let home = Home::recorded(V2);
    let (main, _) = home.main_and_child();
    let before = home.read(&main);
    // A prompt and its answer, then a `!ls`, with no end-of-Turn markers, as 2.x imports them.
    home.execute(&format!(
        "INSERT INTO session_message VALUES \
         ('msg_a', '{main}', 'user', 90, 1798100000000, 1798100000000, \
         '{{\"text\":\"first\"}}'), \
         ('msg_b', '{main}', 'assistant', 91, 1798100000001, 1798100000001, \
         '{{\"finish\":\"stop\",\"content\":[]}}'), \
         ('msg_c', '{main}', 'synthetic', 92, 1798100000002, 1798100000002, \
         '{{\"text\":\"The following tool was executed by the user\"}}'), \
         ('msg_d', '{main}', 'assistant', 93, 1798100000003, 1798100000003, \
         '{{\"time\":{{\"completed\":1798100000003}},\"content\":[{{\"type\":\"tool\",\
         \"id\":\"call_ran\",\"name\":\"shell\",\"state\":{{\"status\":\"completed\",\
         \"input\":{{\"command\":\"ls\"}},\
         \"content\":[{{\"type\":\"text\",\"text\":\"notes.txt\"}}]}}}}]}}'), \
         ('msg_e', '{main}', 'user', 94, 1798100000004, 1798100000004, \
         '{{\"text\":\"second\"}}')"
    ));

    let events = home.read(&main);
    assert_eq!(
        shape(&events[before.len()..]),
        [
            "turn_started",
            "user_message",
            "turn_finished",
            "tool_call_started",
            "tool_call_finished",
            "turn_started",
            "user_message",
        ]
    );
    assert_tells_the_command(&events);
    check_home(&home.reader());
}

/// Adds a message with one text part to a 1.x session. `data` is what else it holds.
fn say_in_1x(home: &Home, session: &NativeSessionId, id: &str, time: i64, data: &Value) {
    let part = json!({"type": "text", "text": id});
    home.execute(&format!(
        "INSERT INTO message VALUES ('msg_{id}', '{session}', {time}, {time}, '{data}'); \
         INSERT INTO part VALUES ('prt_{id}', 'msg_{id}', '{session}', {time}, {time}, '{part}')"
    ));
}

#[test]
fn a_1x_turn_that_opencode_died_in_ends_at_the_next_prompt() {
    let home = Home::recorded(V1);
    let (main, _) = home.main_and_child();
    let before = home.read(&main).len();
    let time = now();
    say_in_1x(&home, &main, "first", time, &json!({"role": "user"}));
    let step = json!({"role": "assistant", "time": {"created": time}});
    say_in_1x(&home, &main, "partial", time + 1, &step);
    let call = json!({
        "type": "tool", "tool": "bash", "callID": "call_cut",
        "state": {"status": "running", "input": {"command": "ls"}},
    });
    home.execute(&format!(
        "INSERT INTO part VALUES ('prt_z', 'msg_partial', '{main}', {time}, {time}, '{call}')"
    ));
    say_in_1x(&home, &main, "next", time + 2, &json!({"role": "user"}));

    // The step may still be running, with the prompt queued behind it.
    let open = [
        "turn_started",
        "user_message",
        "assistant_message_started",
        "assistant_text_delta",
        "assistant_message_finished",
        "tool_call_started",
        "user_message",
    ];
    assert_eq!(shape(&home.read(&main)[before..]), open);

    // A later step says that it isn't, even while that one runs.
    let interrupted = [
        "turn_started",
        "user_message",
        "assistant_message_started",
        "assistant_text_delta",
        "assistant_message_finished",
        "tool_call_started",
        "tool_call_finished",
        "turn_finished",
    ];
    let answered = [
        "turn_started",
        "user_message",
        "assistant_message_started",
        "assistant_text_delta",
        "assistant_message_finished",
    ];
    let step = json!({"role": "assistant", "time": {"created": time + 3}});
    say_in_1x(&home, &main, "answer", time + 3, &step);
    let events = home.read(&main);
    assert_eq!(
        shape(&events[before..]),
        [&interrupted[..], &answered].concat()
    );

    home.execute(
        "UPDATE message SET data = json_set(data, '$.finish', 'stop', '$.time.completed', 1) \
         WHERE id = 'msg_answer'",
    );
    let events = home.read(&main);
    assert_eq!(
        shape(&events[before..]),
        [&interrupted[..], &answered, &["turn_finished"]].concat()
    );
    assert_eq!(
        outcomes(&events[before..]),
        [TurnOutcome::Interrupted, TurnOutcome::Completed]
    );
    check_home(&home.reader());
}

/// Adds a prompt `first` to a 1.x session at `time`, a step with no end whose `bash` call last
/// wrote its row at `time + 5`, and a prompt `next` at `time + 2`, with the session last changed
/// at `time`.
fn prompt_during_a_1x_call(home: &Home, session: &NativeSessionId, time: i64) {
    say_in_1x(home, session, "first", time, &json!({"role": "user"}));
    let step = json!({"role": "assistant", "time": {"created": time + 1}});
    say_in_1x(home, session, "partial", time + 1, &step);
    let call = json!({
        "type": "tool", "tool": "bash", "callID": "call_cut",
        "state": {"status": "running", "input": {"command": "ls"}},
    });
    home.execute(&format!(
        "INSERT INTO part VALUES \
         ('prt_z', 'msg_partial', '{session}', {}, {}, '{call}')",
        time + 1,
        time + 5,
    ));
    say_in_1x(home, session, "next", time + 2, &json!({"role": "user"}));
    home.execute(&format!(
        "UPDATE session SET time_updated = {time} WHERE id = '{session}'"
    ));
}

#[test]
fn a_1x_prompt_sent_while_a_call_still_wrote_stays_in_the_turn_opencode_died_in() {
    let home = Home::recorded(V1);
    let (main, _) = home.main_and_child();
    let before = home.read(&main).len();
    let time = now() - 2 * 60 * 60 * 1000;
    prompt_during_a_1x_call(&home, &main, time);

    let events = home.read(&main);
    assert!(!is_listed_as_being_written(&home, &main));
    assert_eq!(turns(&events[before..]), "first next: open");

    // The next prompt came after the call's last write.
    say_in_1x(&home, &main, "third", time + 100, &json!({"role": "user"}));
    let events = home.read(&main);
    assert_eq!(
        turns(&events[before..]),
        "first next: interrupted | third: open"
    );
    check_home(&home.reader());
}

#[test]
fn a_1x_step_written_again_with_the_prompt_does_not_say_when_opencode_was_working() {
    let home = Home::recorded(V1);
    let (main, _) = home.main_and_child();
    let before = home.read(&main).len();
    let time = now() - 2 * 60 * 60 * 1000;
    prompt_during_a_1x_call(&home, &main, time);
    // A fork and `opencode import` write every row anew. They keep when each was made.
    set_1x_updated(&home, time + 1000);

    let events = home.read(&main);
    assert_eq!(turns(&events[before..]), "first: interrupted | next: open");
    check_home(&home.reader());
}

#[test]
fn a_1x_step_written_again_after_the_next_one_does_not_say_when_opencode_was_working() {
    let home = Home::recorded(V1);
    let (main, _) = home.main_and_child();
    let before = home.read(&main).len();
    let time = now() - 2 * 60 * 60 * 1000;
    prompt_during_a_1x_call(&home, &main, time);
    say_in_1x(&home, &main, "third", time + 100, &json!({"role": "user"}));
    answer_in_1x(&home, &main, "answer", time + 101);
    let events = home.read(&main);
    let expected = "first next: interrupted | third: completed";
    assert_eq!(turns(&events[before..]), expected);

    // Pruning old output writes the row again, after that answer.
    home.execute("UPDATE part SET time_updated = time_updated + 1000 WHERE id = 'prt_z'");
    let events = home.read(&main);
    let expected = "first: interrupted | next third: completed";
    assert_eq!(turns(&events[before..]), expected);
    check_home(&home.reader());
}

/// Adds a prompt `first` to a 1.x session at `time`, an unfinished step at `time + 1` with a
/// running `task` call naming `child`, and a prompt `next` at `time + 2`.
fn prompt_during_a_1x_task_call(
    home: &Home,
    session: &NativeSessionId,
    child: &NativeSessionId,
    time: i64,
    input: &Value,
) {
    say_in_1x(home, session, "first", time, &json!({"role": "user"}));
    let step = json!({"role": "assistant", "time": {"created": time + 1}});
    say_in_1x(home, session, "partial", time + 1, &step);
    let call = json!({
        "type": "tool", "tool": "task", "callID": "call_task",
        "state": {
            "status": "running", "input": input,
            "metadata": {"sessionId": child.as_str()},
        },
    });
    home.execute(&format!(
        "INSERT INTO part VALUES ('prt_task', 'msg_partial', '{session}', {}, {}, '{call}')",
        time + 1,
        time + 1,
    ));
    say_in_1x(home, session, "next", time + 2, &json!({"role": "user"}));
    home.execute(&format!(
        "UPDATE session SET time_updated = {time} WHERE id = '{session}'"
    ));
}

#[test]
fn a_1x_prompt_queued_behind_a_running_task_call_stays_in_its_turn_while_the_subagent_works() {
    let home = Home::recorded(V1);
    let (main, child) = home.main_and_child();
    let time = now() - 2 * 60 * 60 * 1000;
    prompt_during_a_1x_task_call(&home, &main, &child, time, &json!({}));
    let child_step = json!({"role": "assistant", "time": {"created": time + 3}});
    say_in_1x(&home, &child, "child_step", time + 3, &child_step);

    let events = home.read(&main);
    assert!(!is_listed_as_being_written(&home, &main));
    assert_eq!(turns_from(&events, "first"), "first next: open");
    check_home(&home.reader());

    // A main-session prompt sent after the Subagent's last write ends the Turn.
    say_in_1x(&home, &main, "third", time + 4, &json!({"role": "user"}));
    let events = home.read(&main);
    assert_eq!(
        turns_from(&events, "first"),
        "first next: interrupted | third: open"
    );
    check_home(&home.reader());
}

#[test]
fn a_1x_later_task_call_continuing_the_subagent_does_not_keep_the_turn_open() {
    let home = Home::recorded(V1);
    let (main, child) = home.main_and_child();
    let time = now() - 2 * 60 * 60 * 1000;
    prompt_during_a_1x_task_call(&home, &main, &child, time, &json!({}));
    let later =
        json!({"role": "assistant", "finish": "tool-calls", "time": {"completed": time + 12}});
    say_in_1x(&home, &main, "later", time + 10, &later);
    let continued = json!({
        "type": "tool", "tool": "task", "callID": "call_continued",
        "state": {
            "status": "completed", "input": {"prompt": "again", "task_id": child.as_str()},
            "output": "done", "metadata": {"sessionId": child.as_str()},
            "time": {"start": time + 10, "end": time + 12},
        },
    });
    home.execute(&format!(
        "INSERT INTO part VALUES ('prt_continued', 'msg_later', '{main}', {}, {}, '{continued}')",
        time + 10,
        time + 12,
    ));
    say_in_1x(&home, &child, "again", time + 11, &json!({"role": "user"}));
    answer_in_1x(&home, &child, "child_answer", time + 12);
    answer_in_1x(&home, &main, "answer", time + 13);

    let events = home.read(&main);
    assert_eq!(
        turns_from(&events, "first"),
        "first: interrupted | next: completed"
    );
    check_home(&home.reader());
}

#[test]
fn a_1x_direct_prompt_to_the_subagent_does_not_keep_the_turn_open() {
    // Without a matching `input.prompt`, a user message in the Subagent doesn't count.
    for (input, child_prompt, expected) in [
        (json!({}), "direct", "first: interrupted | next: open"),
        (
            json!({"prompt": "work"}),
            "direct",
            "first: interrupted | next: open",
        ),
    ] {
        let home = Home::recorded(V1);
        let (main, child) = home.main_and_child();
        let time = now() - 2 * 60 * 60 * 1000;
        prompt_during_a_1x_task_call(&home, &main, &child, time, &input);
        say_in_1x(
            &home,
            &child,
            child_prompt,
            time + 3,
            &json!({"role": "user"}),
        );
        let reply = json!({
            "role": "assistant", "parentID": format!("msg_{child_prompt}"),
            "time": {"created": time + 4},
        });
        say_in_1x(&home, &child, "reply", time + 4, &reply);

        let events = home.read(&main);
        assert_eq!(turns_from(&events, "first"), expected);
        check_home(&home.reader());
    }

    // With the call's own prompt matching `input.prompt`, its step counts, while a later direct
    // prompt (even with the same text) and its reply do not.
    let home = Home::recorded(V1);
    let (main, child) = home.main_and_child();
    let time = now() - 2 * 60 * 60 * 1000;
    prompt_during_a_1x_task_call(&home, &main, &child, time, &json!({"prompt": "work"}));
    say_in_1x(&home, &child, "work", time + 1, &json!({"role": "user"}));
    let child_step =
        json!({"role": "assistant", "parentID": "msg_work", "time": {"created": time + 3}});
    say_in_1x(&home, &child, "child_step", time + 3, &child_step);
    let direct_part = json!({"type": "text", "text": "work"});
    home.execute(&format!(
        "INSERT INTO message VALUES ('msg_direct', '{child}', {}, {}, '{{\"role\":\"user\"}}'); \
         INSERT INTO part VALUES ('prt_direct', 'msg_direct', '{child}', {}, {}, '{direct_part}')",
        time + 4,
        time + 4,
        time + 4,
        time + 4,
    ));
    let reply =
        json!({"role": "assistant", "parentID": "msg_direct", "time": {"created": time + 5}});
    say_in_1x(&home, &child, "reply", time + 5, &reply);

    assert_eq!(turns_from(&home.read(&main), "first"), "first next: open");

    say_in_1x(&home, &main, "third", time + 4, &json!({"role": "user"}));
    let events = home.read(&main);
    assert_eq!(
        turns_from(&events, "first"),
        "first next: interrupted | third: open"
    );
    check_home(&home.reader());
}

#[test]
fn a_1x_subagent_direct_shell_command_does_not_keep_the_turn_open() {
    let home = Home::recorded(V1);
    let (main, child) = home.main_and_child();
    let time = now() - 2 * 60 * 60 * 1000;
    prompt_during_a_1x_task_call(&home, &main, &child, time, &json!({}));
    run_a_1x_command(&home, &child, time + 3);

    let events = home.read(&main);
    assert_eq!(
        turns_from(&events, "first"),
        "first: interrupted | next: open"
    );
    check_home(&home.reader());
}

/// Adds an unfinished step `id` at `created` to a 1.x session with a `bash` tool part whose
/// `time_updated` is `part_updated`.
fn add_1x_step_with_bash(
    home: &Home,
    session: &NativeSessionId,
    id: &str,
    created: i64,
    part_updated: i64,
    state: Value,
) {
    let step = json!({"role": "assistant", "time": {"created": created}});
    say_in_1x(home, session, id, created, &step);
    let call = json!({
        "type": "tool", "tool": "bash", "callID": format!("call_{id}"), "state": state,
    });
    home.execute(&format!(
        "INSERT INTO part VALUES ('prt_{id}_bash', 'msg_{id}', '{session}', {created}, \
         {part_updated}, '{call}')"
    ));
}

#[test]
fn a_1x_subagent_rows_rewritten_by_fork_import_or_pruning_do_not_keep_the_turn_open() {
    let running = json!({"status": "running", "input": {"command": "ls"}});
    let completed = json!({"status": "completed", "input": {"command": "ls"}, "output": "ok"});

    // Rewritten together with the prompt, as a fork or `opencode import` leaves them.
    let home = Home::recorded(V1);
    let (main, child) = home.main_and_child();
    let time = now() - 2 * 60 * 60 * 1000;
    prompt_during_a_1x_task_call(&home, &main, &child, time, &json!({}));
    add_1x_step_with_bash(&home, &child, "child_step", time + 1, time + 5, running);

    // While the row's update is from the run, it keeps `next` in the Turn.
    assert_eq!(turns_from(&home.read(&main), "first"), "first next: open");

    set_1x_updated(&home, time + 1000);
    assert_eq!(
        turns_from(&home.read(&main), "first"),
        "first: interrupted | next: open"
    );
    check_home(&home.reader());

    // Pruning after a later step in the main session does not count either.
    let home = Home::recorded(V1);
    let (main, child) = home.main_and_child();
    let time = now() - 2 * 60 * 60 * 1000;
    prompt_during_a_1x_task_call(&home, &main, &child, time, &json!({}));
    add_1x_step_with_bash(
        &home,
        &child,
        "child_step",
        time + 1,
        time + 5,
        completed.clone(),
    );
    say_in_1x(&home, &main, "third", time + 100, &json!({"role": "user"}));
    answer_in_1x(&home, &main, "answer", time + 101);
    assert_eq!(
        turns_from(&home.read(&main), "first"),
        "first next: interrupted | third: completed"
    );

    home.execute(
        "UPDATE part SET time_updated = time_updated + 1000 WHERE id = 'prt_child_step_bash'",
    );
    assert_eq!(
        turns_from(&home.read(&main), "first"),
        "first: interrupted | next third: completed"
    );
    check_home(&home.reader());

    // Pruning after a later direct user prompt in the Subagent does not count either.
    let home = Home::recorded(V1);
    let (main, child) = home.main_and_child();
    let time = now() - 2 * 60 * 60 * 1000;
    prompt_during_a_1x_task_call(&home, &main, &child, time, &json!({}));
    add_1x_step_with_bash(&home, &child, "child_step", time + 1, time + 5, completed);
    assert_eq!(turns_from(&home.read(&main), "first"), "first next: open");

    say_in_1x(
        &home,
        &child,
        "direct",
        time + 100,
        &json!({"role": "user"}),
    );
    home.execute(
        "UPDATE part SET time_updated = time_updated + 1000 WHERE id = 'prt_child_step_bash'",
    );
    assert_eq!(
        turns_from(&home.read(&main), "first"),
        "first: interrupted | next: open"
    );
    check_home(&home.reader());
}

#[test]
fn a_1x_nested_subagent_keeps_the_parents_turn_open() {
    let home = Home::recorded(V1);
    let (main, child) = home.main_and_child();
    let time = now() - 2 * 60 * 60 * 1000;
    home.execute(&format!(
        "CREATE TEMP TABLE added AS SELECT * FROM session WHERE id = '{child}'; \
         UPDATE added SET id = 'ses_nested', parent_id = '{child}', \
         time_created = {time} + 1, time_updated = {time} + 1; \
         INSERT INTO session SELECT * FROM added"
    ));
    let nested = NativeSessionId::new("ses_nested");
    prompt_during_a_1x_task_call(&home, &main, &child, time, &json!({}));
    let child_step = json!({"role": "assistant", "time": {"created": time + 1}});
    say_in_1x(&home, &child, "child_step", time + 1, &child_step);
    let call = json!({
        "type": "tool", "tool": "task", "callID": "call_nested",
        "state": {
            "status": "running", "input": {},
            "metadata": {"sessionId": nested.as_str()},
        },
    });
    home.execute(&format!(
        "INSERT INTO part VALUES ('prt_nested', 'msg_child_step', '{child}', {}, {}, '{call}')",
        time + 1,
        time + 1,
    ));
    let grand_step = json!({"role": "assistant", "time": {"created": time + 3}});
    say_in_1x(&home, &nested, "grand_step", time + 3, &grand_step);

    let events = home.read(&main);
    assert_eq!(turns_from(&events, "first"), "first next: open");
    // The grandchild itself is still only told by the Subagent that started it.
    let nested_scope = SubagentScope::new(nested.as_str());
    assert!(!events.iter().any(|told| matches!(
        &told.event.kind,
        EventKind::SubagentStarted { subagent, .. }
        | EventKind::SubagentFinished { subagent, .. } if *subagent == nested_scope
    )));

    say_in_1x(&home, &main, "third", time + 4, &json!({"role": "user"}));
    assert_eq!(
        turns_from(&home.read(&main), "first"),
        "first next: interrupted | third: open"
    );
    check_home(&home.reader());
}

#[test]
fn a_1x_background_task_call_does_not_keep_the_parents_turn_open() {
    let home = Home::recorded(V1);
    let (main, child) = home.main_and_child();
    let time = now() - 2 * 60 * 60 * 1000;
    prompt_during_a_1x_task_call(&home, &main, &child, time, &json!({}));
    home.execute(
        "UPDATE part SET data = json_set(data, '$.state.metadata.background', json('true')) \
         WHERE id = 'prt_task'",
    );
    let child_step = json!({"role": "assistant", "time": {"created": time + 3}});
    say_in_1x(&home, &child, "child_step", time + 3, &child_step);

    let events = home.read(&main);
    assert_eq!(
        turns_from(&events, "first"),
        "first: interrupted | next: open"
    );
    check_home(&home.reader());
}

#[test]
fn a_1x_task_call_ignores_subagent_messages_from_before_it_started() {
    let home = Home::recorded(V1);
    let (main, child) = home.main_and_child();
    let time = now() - 2 * 60 * 60 * 1000;
    let completed = json!({"status": "completed", "input": {"command": "ls"}, "output": "ok"});
    add_1x_step_with_bash(&home, &child, "old_step", time - 10, time + 5, completed);
    prompt_during_a_1x_task_call(&home, &main, &child, time, &json!({}));

    let events = home.read(&main);
    assert_eq!(
        turns_from(&events, "first"),
        "first: interrupted | next: open"
    );
    check_home(&home.reader());
}

#[test]
fn a_1x_subagent_overflow_compaction_replay_keeps_the_turn_open() {
    let home = Home::recorded(V1);
    let (main, child) = home.main_and_child();
    let time = now() - 2 * 60 * 60 * 1000;
    prompt_during_a_1x_task_call(&home, &main, &child, time, &json!({"prompt": "work"}));
    say_in_1x(&home, &child, "work", time + 1, &json!({"role": "user"}));
    let overflowed = json!({
        "role": "assistant", "parentID": "msg_work",
        "time": {"created": time + 2, "completed": time + 2},
    });
    say_in_1x(&home, &child, "overflowed", time + 2, &overflowed);
    let ovf_part = json!({"type": "compaction", "auto": true, "overflow": true});
    home.execute(&format!(
        "INSERT INTO message VALUES ('msg_ovf', '{child}', {}, {}, '{{\"role\":\"user\"}}'); \
         INSERT INTO part VALUES ('prt_ovf', 'msg_ovf', '{child}', {}, {}, '{ovf_part}')",
        time + 3,
        time + 3,
        time + 3,
        time + 3,
    ));
    let summary = json!({
        "role": "assistant", "parentID": "msg_ovf", "summary": true, "finish": "stop",
        "time": {"created": time + 4, "completed": time + 4},
    });
    say_in_1x(&home, &child, "summary", time + 4, &summary);
    let replay_part = json!({"type": "text", "text": "work"});
    home.execute(&format!(
        "INSERT INTO message VALUES ('msg_replay', '{child}', {}, {}, '{{\"role\":\"user\"}}'); \
         INSERT INTO part VALUES ('prt_replay', 'msg_replay', '{child}', {}, {}, '{replay_part}')",
        time + 5,
        time + 5,
        time + 5,
        time + 5,
    ));
    let after_ovf =
        json!({"role": "assistant", "parentID": "msg_replay", "time": {"created": time + 7}});
    say_in_1x(&home, &child, "after_ovf", time + 7, &after_ovf);

    // Move `next` past the summary step so only the post-replay work keeps it in `first`.
    home.execute(&format!(
        "UPDATE message SET time_created = {}, time_updated = {} WHERE id = 'msg_next'; \
         UPDATE part SET time_created = {}, time_updated = {} WHERE id = 'prt_next'",
        time + 6,
        time + 6,
        time + 6,
        time + 6,
    ));
    assert_eq!(turns_from(&home.read(&main), "first"), "first next: open");

    // Once the post-replay assistant step starts, a later direct prompt with the same text does
    // not count.
    home.execute(&format!(
        "INSERT INTO message VALUES ('msg_direct', '{child}', {}, {}, '{{\"role\":\"user\"}}'); \
         INSERT INTO part VALUES ('prt_direct', 'msg_direct', '{child}', {}, {}, '{replay_part}')",
        time + 8,
        time + 8,
        time + 8,
        time + 8,
    ));
    let reply =
        json!({"role": "assistant", "parentID": "msg_direct", "time": {"created": time + 9}});
    say_in_1x(&home, &child, "reply", time + 9, &reply);
    say_in_1x(&home, &main, "third", time + 8, &json!({"role": "user"}));
    assert_eq!(
        turns_from(&home.read(&main), "first"),
        "first next: interrupted | third: open"
    );
    check_home(&home.reader());
}

#[test]
fn a_1x_direct_manual_compaction_in_subagent_does_not_keep_the_turn_open() {
    let home = Home::recorded(V1);
    let (main, child) = home.main_and_child();
    let time = now() - 2 * 60 * 60 * 1000;
    prompt_during_a_1x_task_call(&home, &main, &child, time, &json!({"prompt": "work"}));
    say_in_1x(&home, &child, "work", time + 1, &json!({"role": "user"}));
    let compact_part = json!({"type": "compaction", "auto": false});
    home.execute(&format!(
        "INSERT INTO message VALUES ('msg_compact', '{child}', {}, {}, '{{\"role\":\"user\"}}'); \
         INSERT INTO part VALUES ('prt_compact', 'msg_compact', '{child}', {}, {}, '{compact_part}')",
        time + 100,
        time + 100,
        time + 100,
        time + 100,
    ));
    let failed_summary = json!({
        "role": "assistant", "parentID": "msg_compact", "summary": true,
        "error": {"name": "MessageAbortedError", "data": {"message": "Aborted"}},
        "time": {"created": time + 101, "completed": time + 101},
    });
    say_in_1x(&home, &child, "failed_summary", time + 101, &failed_summary);

    let events = home.read(&main);
    assert_eq!(
        turns_from(&events, "first"),
        "first: interrupted | next: open"
    );
    check_home(&home.reader());
}

#[test]
fn a_1x_subagent_non_streaming_rows_imported_later_do_not_keep_the_turn_open() {
    // Parent imported at `time + 1000`, child imported later at `time + 2000`: mutable
    // `time_updated` on non-streaming child rows must not keep `next` in `first`'s Turn.
    let home = Home::recorded(V1);
    let (main, child) = home.main_and_child();
    let time = now() - 2 * 60 * 60 * 1000;
    prompt_during_a_1x_task_call(&home, &main, &child, time, &json!({"prompt": "work"}));
    say_in_1x(&home, &child, "work", time + 1, &json!({"role": "user"}));
    home.execute(&format!(
        "UPDATE message SET time_updated = {} WHERE session_id = '{main}'; \
         UPDATE part SET time_updated = {} WHERE session_id = '{main}'; \
         UPDATE message SET time_updated = {} WHERE session_id = '{child}'; \
         UPDATE part SET time_updated = {} WHERE session_id = '{child}'",
        time + 1000,
        time + 1000,
        time + 2000,
        time + 2000,
    ));
    assert_eq!(
        turns_from(&home.read(&main), "first"),
        "first: interrupted | next: open"
    );

    home.execute(&format!(
        "UPDATE message SET time_created = {} WHERE id = 'msg_next'; \
         UPDATE part SET time_created = {} WHERE id = 'prt_next'",
        time + 6,
        time + 6,
    ));
    let completed = json!({
        "role": "assistant", "parentID": "msg_work", "finish": "stop",
        "time": {"created": time + 2, "completed": time + 2},
    });
    say_in_1x(&home, &child, "child_done", time + 2, &completed);
    let ovf_part = json!({"type": "compaction", "auto": true, "overflow": true});
    home.execute(&format!(
        "INSERT INTO message VALUES ('msg_ovf', '{child}', {}, {}, '{{\"role\":\"user\"}}'); \
         INSERT INTO part VALUES ('prt_ovf', 'msg_ovf', '{child}', {}, {}, '{ovf_part}')",
        time + 3,
        time + 2000,
        time + 3,
        time + 2000,
    ));
    let summary = json!({
        "role": "assistant", "parentID": "msg_ovf", "summary": true, "finish": "stop",
        "time": {"created": time + 4, "completed": time + 4},
    });
    say_in_1x(&home, &child, "summary", time + 4, &summary);
    let report = json!({"type": "text", "synthetic": true, "text": "<task id=\"ses_bg\">done"});
    home.execute(&format!(
        "INSERT INTO message VALUES ('msg_report', '{child}', {}, {}, '{{\"role\":\"user\"}}'); \
         INSERT INTO part VALUES ('prt_report', 'msg_report', '{child}', {}, {}, '{report}'); \
         UPDATE message SET time_updated = {} WHERE session_id = '{child}'; \
         UPDATE part SET time_updated = {} WHERE session_id = '{child}'",
        time + 5,
        time + 2000,
        time + 5,
        time + 2000,
        time + 2000,
        time + 2000,
    ));
    assert_eq!(
        turns_from(&home.read(&main), "first"),
        "first: interrupted | next: open"
    );
    check_home(&home.reader());
}

#[test]
fn a_1x_subagent_completed_step_after_prompt_survives_rewritten_updated_times() {
    // Completed assistant step ending at `time + 4` after `next` at `time + 3`.
    let home = Home::recorded(V1);
    let (main, child) = home.main_and_child();
    let time = now() - 2 * 60 * 60 * 1000;
    prompt_during_a_1x_task_call(&home, &main, &child, time, &json!({"prompt": "work"}));
    say_in_1x(&home, &child, "work", time + 1, &json!({"role": "user"}));
    home.execute(&format!(
        "UPDATE message SET time_created = {} WHERE id = 'msg_next'; \
         UPDATE part SET time_created = {} WHERE id = 'prt_next'",
        time + 3,
        time + 3,
    ));
    let completed = json!({
        "role": "assistant", "parentID": "msg_work", "finish": "stop",
        "time": {"created": time + 2, "completed": time + 4},
    });
    say_in_1x(&home, &child, "child_done", time + 2, &completed);
    set_1x_updated(&home, time + 1000);
    assert_eq!(turns_from(&home.read(&main), "first"), "first next: open");

    say_in_1x(&home, &main, "third", time + 5, &json!({"role": "user"}));
    set_1x_updated(&home, time + 1000);
    assert_eq!(
        turns_from(&home.read(&main), "first"),
        "first next: interrupted | third: open"
    );
    check_home(&home.reader());

    // Compaction summary step ending at `time + 5` after `next` at `time + 4`.
    let home = Home::recorded(V1);
    let (main, child) = home.main_and_child();
    let time = now() - 2 * 60 * 60 * 1000;
    prompt_during_a_1x_task_call(&home, &main, &child, time, &json!({"prompt": "work"}));
    say_in_1x(&home, &child, "work", time + 1, &json!({"role": "user"}));
    let ovf_part = json!({"type": "compaction", "auto": true, "overflow": true});
    home.execute(&format!(
        "INSERT INTO message VALUES ('msg_ovf', '{child}', {}, {}, '{{\"role\":\"user\"}}'); \
         INSERT INTO part VALUES ('prt_ovf', 'msg_ovf', '{child}', {}, {}, '{ovf_part}')",
        time + 2,
        time + 2,
        time + 2,
        time + 2,
    ));
    home.execute(&format!(
        "UPDATE message SET time_created = {} WHERE id = 'msg_next'; \
         UPDATE part SET time_created = {} WHERE id = 'prt_next'",
        time + 4,
        time + 4,
    ));
    let summary = json!({
        "role": "assistant", "parentID": "msg_ovf", "summary": true, "finish": "stop",
        "time": {"created": time + 3, "completed": time + 5},
    });
    say_in_1x(&home, &child, "summary", time + 3, &summary);
    set_1x_updated(&home, time + 1000);
    assert_eq!(turns_from(&home.read(&main), "first"), "first next: open");

    say_in_1x(&home, &main, "third", time + 6, &json!({"role": "user"}));
    set_1x_updated(&home, time + 1000);
    assert_eq!(
        turns_from(&home.read(&main), "first"),
        "first next: interrupted | third: open"
    );
    check_home(&home.reader());
}

#[test]
fn a_1x_subagent_step_or_summary_completing_after_a_queued_direct_action_keeps_the_turn_open() {
    // A running child step completing at `time + 5` after `next` at `time + 3` still counts when
    // a direct prompt or `/compact` was saved to the Subagent while the step ran (`time + 4`).
    for queued_part in [
        json!({"type": "text", "text": "direct"}),
        json!({"type": "compaction", "auto": false}),
    ] {
        let home = Home::recorded(V1);
        let (main, child) = home.main_and_child();
        let time = now() - 2 * 60 * 60 * 1000;
        prompt_during_a_1x_task_call(&home, &main, &child, time, &json!({"prompt": "work"}));
        home.execute(&format!(
            "UPDATE message SET time_created = {} WHERE id = 'msg_next'; \
             UPDATE part SET time_created = {} WHERE id = 'prt_next'",
            time + 3,
            time + 3,
        ));
        say_in_1x(&home, &child, "work", time + 1, &json!({"role": "user"}));
        let completed = json!({
            "role": "assistant", "parentID": "msg_work", "finish": "stop",
            "time": {"created": time + 2, "completed": time + 5},
        });
        say_in_1x(&home, &child, "child_done", time + 2, &completed);
        send_part_in_1x(&home, &child, "queued", time + 4, &queued_part);
        set_1x_updated(&home, time + 1000);
        assert_eq!(turns_from(&home.read(&main), "first"), "first next: open");

        say_in_1x(&home, &main, "third", time + 6, &json!({"role": "user"}));
        set_1x_updated(&home, time + 1000);
        assert_eq!(
            turns_from(&home.read(&main), "first"),
            "first next: interrupted | third: open"
        );
        check_home(&home.reader());
    }

    // Same for an overflow compaction's `SummaryInRun` completing at `time + 6` after `next` at
    // `time + 4`, when a `/compact` or direct prompt was saved while the summary ran (`time + 5`).
    for queued_part in [
        json!({"type": "compaction", "auto": false}),
        json!({"type": "text", "text": "direct"}),
    ] {
        let home = Home::recorded(V1);
        let (main, child) = home.main_and_child();
        let time = now() - 2 * 60 * 60 * 1000;
        prompt_during_a_1x_task_call(&home, &main, &child, time, &json!({"prompt": "work"}));
        home.execute(&format!(
            "UPDATE message SET time_created = {} WHERE id = 'msg_next'; \
             UPDATE part SET time_created = {} WHERE id = 'prt_next'",
            time + 4,
            time + 4,
        ));
        say_in_1x(&home, &child, "work", time + 1, &json!({"role": "user"}));
        send_part_in_1x(
            &home,
            &child,
            "ovf",
            time + 2,
            &json!({"type": "compaction", "auto": true, "overflow": true}),
        );
        let summary = json!({
            "role": "assistant", "parentID": "msg_ovf", "summary": true, "finish": "stop",
            "time": {"created": time + 3, "completed": time + 6},
        });
        say_in_1x(&home, &child, "summary", time + 3, &summary);
        send_part_in_1x(&home, &child, "queued", time + 5, &queued_part);
        set_1x_updated(&home, time + 1000);
        assert_eq!(turns_from(&home.read(&main), "first"), "first next: open");

        say_in_1x(&home, &main, "third", time + 7, &json!({"role": "user"}));
        set_1x_updated(&home, time + 1000);
        assert_eq!(
            turns_from(&home.read(&main), "first"),
            "first next: interrupted | third: open"
        );
        check_home(&home.reader());
    }
}

#[test]
fn a_1x_subagent_overflow_without_replay_does_not_accept_a_later_same_text_direct_prompt() {
    // Brand-new Subagent overflow compaction writes a synthetic continuation (`Body::Quiet`)
    // instead of replaying the prompt. If opencode dies before the next step, a later direct
    // prompt with the same text as `state.input.prompt` must not count as a replay.
    let home = Home::recorded(V1);
    let (main, child) = home.main_and_child();
    let time = now() - 2 * 60 * 60 * 1000;
    prompt_during_a_1x_task_call(&home, &main, &child, time, &json!({"prompt": "work"}));
    home.execute(&format!(
        "UPDATE message SET time_created = {}, time_updated = {} WHERE id = 'msg_next'; \
         UPDATE part SET time_created = {}, time_updated = {} WHERE id = 'prt_next'",
        time + 6,
        time + 6,
        time + 6,
        time + 6,
    ));
    say_in_1x(&home, &child, "work", time + 1, &json!({"role": "user"}));
    let overflowed = json!({
        "role": "assistant", "parentID": "msg_work",
        "time": {"created": time + 2, "completed": time + 2},
    });
    say_in_1x(&home, &child, "overflowed", time + 2, &overflowed);
    send_part_in_1x(
        &home,
        &child,
        "ovf",
        time + 3,
        &json!({"type": "compaction", "auto": true, "overflow": true}),
    );
    let summary = json!({
        "role": "assistant", "parentID": "msg_ovf", "summary": true, "finish": "stop",
        "time": {"created": time + 4, "completed": time + 4},
    });
    say_in_1x(&home, &child, "summary", time + 4, &summary);
    add_synthetic_to_1x(
        &home,
        &child,
        "continue",
        time + 5,
        "Continue if you have next steps.",
    );
    send_part_in_1x(
        &home,
        &child,
        "direct",
        time + 100,
        &json!({"type": "text", "text": "work"}),
    );
    let reply =
        json!({"role": "assistant", "parentID": "msg_direct", "time": {"created": time + 101}});
    say_in_1x(&home, &child, "reply", time + 101, &reply);

    assert_eq!(
        turns_from(&home.read(&main), "first"),
        "first: interrupted | next: open"
    );
    check_home(&home.reader());

    // An aborted/failed overflow compaction summary (`Body::Assistant`) clears the overflow state
    // so a later non-overflow `SummaryInRun` does not arm prompt replay for a same-text direct
    // prompt.
    let home = Home::recorded(V1);
    let (main, child) = home.main_and_child();
    let time = now() - 2 * 60 * 60 * 1000;
    prompt_during_a_1x_task_call(&home, &main, &child, time, &json!({"prompt": "work"}));
    home.execute(&format!(
        "UPDATE message SET time_created = {}, time_updated = {} WHERE id = 'msg_next'; \
         UPDATE part SET time_created = {}, time_updated = {} WHERE id = 'prt_next'",
        time + 7,
        time + 7,
        time + 7,
        time + 7,
    ));
    say_in_1x(&home, &child, "work", time + 1, &json!({"role": "user"}));
    let overflowed = json!({
        "role": "assistant", "parentID": "msg_work",
        "time": {"created": time + 2, "completed": time + 2},
    });
    say_in_1x(&home, &child, "overflowed", time + 2, &overflowed);
    send_part_in_1x(
        &home,
        &child,
        "ovf",
        time + 3,
        &json!({"type": "compaction", "auto": true, "overflow": true}),
    );
    let failed_summary = json!({
        "role": "assistant", "parentID": "msg_ovf", "summary": true,
        "error": {"name": "MessageAbortedError", "data": {"message": "Aborted"}},
        "time": {"created": time + 4, "completed": time + 4},
    });
    say_in_1x(&home, &child, "failed_summary", time + 4, &failed_summary);
    send_part_in_1x(
        &home,
        &child,
        "auto_compact",
        time + 5,
        &json!({"type": "compaction", "auto": true}),
    );
    let auto_summary = json!({
        "role": "assistant", "parentID": "msg_auto_compact", "summary": true, "finish": "stop",
        "time": {"created": time + 6, "completed": time + 6},
    });
    say_in_1x(&home, &child, "auto_summary", time + 6, &auto_summary);
    send_part_in_1x(
        &home,
        &child,
        "direct",
        time + 100,
        &json!({"type": "text", "text": "work"}),
    );
    let reply =
        json!({"role": "assistant", "parentID": "msg_direct", "time": {"created": time + 101}});
    say_in_1x(&home, &child, "reply", time + 101, &reply);

    assert_eq!(
        turns_from(&home.read(&main), "first"),
        "first: interrupted | next: open"
    );
    check_home(&home.reader());
}

/// How the read of `session` says that Subagents ended, with the scope and anchor of each.
fn finished(home: &Home, session: &NativeSessionId) -> Vec<(Event, SubagentOutcome)> {
    home.read(session)
        .into_iter()
        .filter_map(|SessionEvent { event, .. }| match &event.kind {
            EventKind::SubagentFinished { outcome, .. } => Some((event.clone(), outcome.clone())),
            _ => None,
        })
        .collect()
}

/// Makes every row of a 1.x database one that was last written at `time`.
fn set_1x_updated(home: &Home, time: i64) {
    home.execute(&format!(
        "UPDATE session SET time_updated = {time}; UPDATE message SET time_updated = {time}; \
         UPDATE part SET time_updated = {time}"
    ));
}

#[test]
fn a_1x_subagent_stops_when_the_call_that_waited_for_it_failed() {
    let home = Home::recorded(V1);
    let (main, child) = home.main_and_child();
    // The user rejected what the Subagent asked permission for, which ended it after that step.
    // The `task` call failed, and the model answered without it.
    home.execute(
        "DELETE FROM part WHERE message_id = 'msg_0003'; \
         DELETE FROM message WHERE id = 'msg_0003'; \
         UPDATE part SET data = json_set(json_remove(data, '$.state.output'), \
         '$.state.status', 'error', '$.state.error', 'rejected') \
         WHERE message_id IN ('msg_0002', 'msg_0005') AND json_extract(data, '$.type') = 'tool'",
    );

    // Also while the Subagent's step still counts as being written.
    for updated in [now(), 0] {
        set_1x_updated(&home, updated);
        let [(event, outcome)] = &finished(&home, &main)[..] else {
            panic!("{:?}", shape(&home.read(&main)));
        };
        assert_eq!(outcome, &SubagentOutcome::Stopped);
        assert_eq!(event.anchor, Some(Anchor::opencode_message_id("msg_0002")));
        assert_eq!(outcomes(&home.read(&main)), [TurnOutcome::Completed]);
        check_home(&home.reader());
    }

    // Once it goes on after the call, the call says nothing about it anymore.
    say_in_1x(&home, &child, "more", now(), &json!({"role": "user"}));
    assert_eq!(finished(&home, &main), []);
}

#[test]
fn a_1x_background_call_does_not_say_that_its_subagent_is_over() {
    let home = Home::recorded(V1);
    let (main, _) = home.main_and_child();
    home.execute(
        "UPDATE message SET data = json_remove(data, '$.finish', '$.time.completed') \
         WHERE id = 'msg_0003'; \
         UPDATE part SET data = json_set(data, '$.state.metadata.background', json('true')) \
         WHERE message_id = 'msg_0005' AND json_extract(data, '$.type') = 'tool'",
    );
    set_1x_updated(&home, now());

    assert_eq!(finished(&home, &main), []);
    check_home(&home.reader());
}

/// Leaves a 1.x database as if opencode was killed while the `task` call ran, so that neither
/// session's last step ended. The last write was at `time`.
fn kill_during_the_1x_task_call(home: &Home, time: i64) {
    home.execute(
        "DELETE FROM part WHERE message_id = 'msg_0006'; \
         DELETE FROM message WHERE id = 'msg_0006'; \
         UPDATE message SET data = json_remove(data, '$.finish', '$.time.completed') \
         WHERE id IN ('msg_0003', 'msg_0005'); \
         UPDATE part SET data = \
         json_set(json_remove(data, '$.state.output'), '$.state.status', 'running') \
         WHERE message_id = 'msg_0005' AND json_extract(data, '$.type') = 'tool'",
    );
    set_1x_updated(home, time);
}

#[test]
fn a_1x_subagent_whose_process_just_died_stops_once_the_model_answers_again() {
    let home = Home::recorded(V1);
    let (main, _) = home.main_and_child();
    let time = now();
    kill_during_the_1x_task_call(&home, time);

    // The call may still be running, with the prompt queued behind it.
    say_in_1x(&home, &main, "next", time, &json!({"role": "user"}));
    assert_eq!(finished(&home, &main), []);

    let step = json!({"role": "assistant", "time": {"created": time + 1}});
    say_in_1x(&home, &main, "answer", time + 1, &step);
    let [(event, outcome)] = &finished(&home, &main)[..] else {
        panic!("{:?}", shape(&home.read(&main)));
    };
    assert_eq!(outcome, &SubagentOutcome::Stopped);
    assert_eq!(event.anchor, Some(Anchor::opencode_message_id("msg_0003")));
    check_home(&home.reader());
}

#[test]
fn a_1x_subagent_whose_process_died_stops_at_the_next_prompt() {
    let home = Home::recorded(V1);
    let (main, child) = home.main_and_child();
    kill_during_the_1x_task_call(&home, 0);
    // Nothing says yet that the Subagent is over.
    assert_eq!(finished(&home, &main), []);
    let before = home.read(&main).len();

    let time = now();
    say_in_1x(&home, &main, "next", time, &json!({"role": "user"}));
    let answer = json!({"role": "assistant", "finish": "stop", "time": {"completed": time}});
    say_in_1x(&home, &main, "answer", time + 1, &answer);

    let [(event, outcome)] = &finished(&home, &main)[..] else {
        panic!("{:?}", shape(&home.read(&main)));
    };
    assert_eq!(outcome, &SubagentOutcome::Stopped);
    assert_eq!(event.scope, None);
    assert_eq!(event.anchor, Some(Anchor::opencode_message_id("msg_0003")));
    // It comes after the end of the Turn it ran in, and before what the user did next.
    assert_eq!(
        shape(&home.read(&main)[before..])[..4],
        [
            "turn_finished",
            "subagent_finished",
            "turn_started",
            "user_message"
        ]
    );
    assert!(
        shape(&home.read(&child))
            .iter()
            .all(|kind| kind.starts_with('>'))
    );
    check_home(&home.reader());
}

#[test]
fn a_subagent_stays_open_past_a_prompt_while_it_is_being_written() {
    let home = Home::recorded(V2);
    let (main, child) = home.main_and_child();
    add_subagent(&home, "ses_nested", &child);
    // Neither Subagent's last step ended, and the user has prompted the main session since.
    let now = now();
    home.execute(&format!(
        "DELETE FROM session_message WHERE type = 'idle' \
         AND session_id IN ('{child}', 'ses_nested'); \
         UPDATE session_message SET data = json_remove(data, '$.finish', '$.time.completed') \
         WHERE (session_id = '{child}' AND seq = 15) OR id = 'msg_ses_nested_said'; \
         UPDATE session_v2 SET time_busy = {now}, time_idle = NULL, time_updated = {now} \
         WHERE id IN ('{child}', 'ses_nested'); \
         INSERT INTO session_message VALUES \
         ('msg_new', '{main}', 'user', 90, {now}, {now}, '{{\"text\":\"and again\"}}')"
    ));

    // They run in the background.
    let of_child = finished(&home, &main);
    assert_eq!(of_child, []);
    assert_eq!(finished(&home, &child), []);

    home.execute(
        "UPDATE session_v2 SET time_busy = 1, time_updated = 0 WHERE time_idle IS NULL; \
         UPDATE session_message SET time_updated = 0 WHERE id != 'msg_new'; \
         UPDATE session_part SET time_updated = 0",
    );

    for session in [&main, &child] {
        let ended: Vec<SubagentOutcome> = finished(&home, session)
            .into_iter()
            .map(|(_, outcome)| outcome)
            .collect();
        assert_eq!(ended, [SubagentOutcome::Stopped], "{session}");
    }
    check_home(&home.reader());
}

#[test]
fn a_parent_read_goes_on_from_a_finish_that_has_since_moved() {
    let home = Home::recorded(V1);
    let (main, child) = home.main_and_child();
    let [(event, _)] = &finished(&home, &main)[..] else {
        panic!("no finish");
    };
    let anchor = event.anchor.clone().unwrap();
    // The Subagent goes on by itself, as after a compaction, and finishes at its new answer.
    let answer = json!({"role": "assistant", "finish": "stop"});
    say_in_1x(&home, &child, "more", now(), &answer);

    let rest = home.reader().read(&main, Some(&anchor)).unwrap();
    assert_eq!(shape(&rest).last().unwrap(), "subagent_finished");
    check_home(&home.reader());
}

/// Adds `first` to a 1.x session at `time`, a step that answers it, made at `time + 1` and over at
/// `completed`, if that was recorded, and `queued`, sent at `sent`.
fn prompt_after_an_answer_in_1x(
    home: &Home,
    session: &NativeSessionId,
    time: i64,
    completed: Option<i64>,
    sent: i64,
) {
    say_in_1x(home, session, "first", time, &json!({"role": "user"}));
    let step = json!({
        "role": "assistant", "finish": "stop",
        "time": {"created": time + 1, "completed": completed},
    });
    say_in_1x(home, session, "working", time + 1, &step);
    say_in_1x(home, session, "queued", sent, &json!({"role": "user"}));
}

#[test]
fn a_1x_prompt_sent_while_a_step_answered_stays_in_its_turn() {
    // opencode can record why a step finished before it records that the step ended.
    for ended in [true, false] {
        let home = Home::recorded(V1);
        let (main, _) = home.main_and_child();
        let before = home.read(&main).len();
        let time = now();
        let completed = ended.then_some(time + 3);
        prompt_after_an_answer_in_1x(&home, &main, time, completed, time + 2);
        set_1x_updated(&home, time);

        // The same run has yet to answer the prompt.
        let events = home.read(&main);
        assert_eq!(outcomes(&events[before..]), [], "ended: {ended}");
        assert!(is_listed_as_being_written(&home, &main));
        check_home(&home.reader());

        home.execute(&format!(
            "UPDATE message SET data = json_set(data, '$.time.completed', {time} + 3) \
             WHERE id = 'msg_working'"
        ));
        answer_in_1x(&home, &main, "answer", time + 4);
        let events = home.read(&main);
        assert_eq!(prompts_by_turn(&events[before..]), [["first", "queued"]]);
        assert_eq!(outcomes(&events[before..]), [TurnOutcome::Completed]);
        check_home(&home.reader());
    }
}

#[test]
fn a_1x_prompt_that_opencode_died_before_answering_ends_with_the_answers_turn() {
    let home = Home::recorded(V1);
    let (main, _) = home.main_and_child();
    let before = home.read(&main).len();
    let time = now();
    prompt_after_an_answer_in_1x(&home, &main, time, Some(time + 3), time + 2);
    set_1x_updated(&home, time);

    let events = home.read(&main);
    assert_eq!(outcomes(&events[before..]), []);
    assert!(is_listed_as_being_written(&home, &main));
    check_home(&home.reader());

    // Long after the session last changed, nothing is going to answer it.
    let long_ago = time - 24 * 60 * 60 * 1000;
    home.execute(&format!(
        "UPDATE message SET time_updated = {long_ago}; \
         UPDATE part SET time_updated = {long_ago}"
    ));
    set_1x_updated(&home, long_ago);
    let events = home.read(&main);
    assert_eq!(prompts_by_turn(&events[before..]), [["first", "queued"]]);
    assert_eq!(outcomes(&events[before..]), [TurnOutcome::Completed]);
    assert_eq!(shape(&events).last().unwrap(), "turn_finished");
    check_home(&home.reader());

    say_in_1x(&home, &main, "next", time + 10, &json!({"role": "user"}));
    answer_in_1x(&home, &main, "answer", time + 11);
    let events = home.read(&main);
    assert_eq!(
        prompts_by_turn(&events[before..]),
        [vec!["first", "queued"], vec!["next"]]
    );
    assert_eq!(
        outcomes(&events[before..]),
        [TurnOutcome::Completed, TurnOutcome::Completed]
    );
    check_home(&home.reader());
}

#[test]
fn a_1x_prompt_sent_after_opencode_died_without_recording_an_answers_end_starts_a_turn() {
    let home = Home::recorded(V1);
    let (main, _) = home.main_and_child();
    let before = home.read(&main).len();
    let time = now();
    say_in_1x(&home, &main, "first", time, &json!({"role": "user"}));
    let step = json!({"role": "assistant", "finish": "stop", "time": {"created": time + 1}});
    say_in_1x(&home, &main, "working", time + 1, &step);
    say_in_1x(&home, &main, "next", time + 10, &json!({"role": "user"}));
    answer_in_1x(&home, &main, "answer", time + 11);

    // 1.x records that a step ended before it makes another.
    let events = home.read(&main);
    assert_eq!(prompts_by_turn(&events[before..]), [["first"], ["next"]]);
    check_home(&home.reader());
}

#[test]
fn a_prompt_2x_took_does_not_join_the_answer_1x_never_recorded_the_end_of() {
    let (home, main) = imported_home();
    let before = home.read(&main).len();
    let time = 1_798_100_000_000_i64;
    say_in_both(&home, &main, "first", time);
    // opencode 1.x died before it recorded that the step ended.
    let step = json!({"role": "assistant", "finish": "stop", "time": {"created": time + 1}});
    say_in_1x(&home, &main, "working", time + 1, &step);
    let imported = json!({
        "finish": "stop", "time": {"created": time + 1, "completed": time + 1},
        "content": [{"type": "text", "text": "working"}],
    });
    add_to_2x(&home, &main, "working", "assistant", time + 1, &imported);
    // Much later, 2.x takes a prompt and is interrupted before it makes a step.
    say_in_2x(&home, &main, "next", time + 100);
    let idle = json!({"outcome": "interrupted"});
    add_to_2x(&home, &main, "idle", "idle", time + 101, &idle);

    let events = home.read(&main);
    assert_eq!(prompts_by_turn(&events[before..]), [["first"], ["next"]]);
    assert_eq!(
        outcomes(&events[before..]),
        [TurnOutcome::Completed, TurnOutcome::Interrupted]
    );
    check_home(&home.reader());
}

#[test]
fn an_imported_prompt_sent_while_a_step_answered_stays_in_its_turn() {
    let (home, main) = imported_home();
    let before = home.read(&main).len();
    let time = 1_798_100_000_000_i64;
    say_in_both(&home, &main, "first", time);
    // The import dates the step's end from when its row was last written, long after.
    let step = json!({
        "role": "assistant", "finish": "stop",
        "time": {"created": time + 1, "completed": time + 3},
    });
    say_in_1x(&home, &main, "working", time + 1, &step);
    home.execute(&format!(
        "UPDATE message SET time_updated = {time} + 60 WHERE id = 'msg_working'"
    ));
    let imported = json!({
        "finish": "stop", "time": {"created": time + 1, "completed": time + 60},
        "content": [{"type": "text", "text": "working"}],
    });
    add_to_2x(&home, &main, "working", "assistant", time + 1, &imported);
    say_in_both(&home, &main, "queued", time + 2);
    answer_in_both(&home, &main, "answer", time + 4);
    // Sent once the step ended, though before 2.x's date for that.
    say_in_both(&home, &main, "next", time + 10);
    answer_in_both(&home, &main, "more", time + 11);

    let events = home.read(&main);
    assert_eq!(
        prompts_by_turn(&events[before..]),
        [vec!["first", "queued"], vec!["next"]]
    );
    check_home(&home.reader());
}

/// A compaction that 2.x then runs adds no prompt or step, only its marker.
#[test]
fn a_compaction_2x_then_ran_leaves_an_unanswered_prompt_in_its_answers_turn() {
    let (home, main) = imported_home();
    let before = home.read(&main).len();
    let time = 1_798_100_000_000_i64;
    say_in_both(&home, &main, "first", time);
    let ran = json!({"created": time + 1, "completed": time + 3});
    let step = json!({"role": "assistant", "finish": "stop", "time": ran});
    say_in_1x(&home, &main, "working", time + 1, &step);
    let step = json!({"finish": "stop", "time": ran, "content": []});
    add_to_2x(&home, &main, "working", "assistant", time + 1, &step);
    // opencode died before it answered this.
    say_in_both(&home, &main, "queued", time + 2);
    let idle = json!({"outcome": "interrupted"});
    add_to_2x(&home, &main, "compacted", "idle", time + 100, &idle);

    let events = home.read(&main);
    assert_eq!(prompts_by_turn(&events[before..]), [["first", "queued"]]);
    assert_eq!(outcomes(&events[before..]), [TurnOutcome::Completed]);
    check_home(&home.reader());
}

/// What opencode 1.19.6 stores as the error of a call that the user turned down: a rejected
/// permission, and a dismissed question.
const REJECTED: &str = "The user rejected permission to use this specific tool call.";
const DISMISSED: &str = "The user dismissed this question";
/// A rejection with feedback, which opencode goes on after.
const CORRECTED: &str = "The user rejected permission to use this specific tool call with the \
                         following feedback: use rg";

/// Adds a step of a 1.x session whose tool call failed with `error`. The call got its result, and
/// the step ended, at `time + 2`.
fn fail_a_call_in_1x(
    home: &Home,
    session: &NativeSessionId,
    id: &str,
    time: i64,
    finish: &str,
    error: &str,
) {
    let step = json!({
        "role": "assistant", "finish": finish,
        "time": {"created": time, "completed": time + 2},
    });
    say_in_1x(home, session, id, time, &step);
    let call = json!({
        "type": "tool", "tool": "bash", "callID": format!("call_{id}"),
        "state": {
            "status": "error", "input": {"command": "ls"}, "error": error,
            "time": {"start": time, "end": time + 2},
        },
    });
    home.execute(&format!(
        "INSERT INTO part VALUES \
         ('prt_{id}_call', 'msg_{id}', '{session}', {time}, {time}, '{call}')"
    ));
}

/// A step of a 1.x session that answered at `time`.
fn answer_in_1x(home: &Home, session: &NativeSessionId, id: &str, time: i64) {
    let step = json!({
        "role": "assistant", "finish": "stop",
        "time": {"created": time, "completed": time},
    });
    say_in_1x(home, session, id, time, &step);
}

#[test]
fn a_1x_turn_that_the_user_stopped_by_rejecting_a_call_ends_at_the_next_prompt() {
    // Some providers say `stop` for a step that called a tool.
    for (finish, error) in [
        ("tool-calls", REJECTED),
        ("tool-calls", DISMISSED),
        ("stop", REJECTED),
    ] {
        let home = Home::recorded(V1);
        let (main, _) = home.main_and_child();
        let before = home.read(&main).len();
        let time = now();
        say_in_1x(&home, &main, "first", time, &json!({"role": "user"}));
        fail_a_call_in_1x(&home, &main, "turned_down", time + 1, finish, error);
        say_in_1x(&home, &main, "next", time + 10, &json!({"role": "user"}));
        answer_in_1x(&home, &main, "answer", time + 11);

        let events = home.read(&main);
        assert_eq!(
            shape(&events[before..]),
            [
                "turn_started",
                "user_message",
                "assistant_message_started",
                "assistant_text_delta",
                "assistant_message_finished",
                "tool_call_started",
                "tool_call_finished",
                "turn_finished",
                "turn_started",
                "user_message",
                "assistant_message_started",
                "assistant_text_delta",
                "assistant_message_finished",
                "turn_finished",
            ],
            "{finish}: {error}"
        );
        assert_eq!(
            outcomes(&events[before..]),
            [TurnOutcome::Interrupted, TurnOutcome::Completed]
        );
        check_home(&home.reader());
    }
}

#[test]
fn a_1x_turn_that_went_on_after_a_rejection_stays_one_turn() {
    // With `experimental.continue_loop_on_deny`, opencode makes another step after a rejection.
    for error in [REJECTED, DISMISSED, CORRECTED] {
        let home = Home::recorded(V1);
        let (main, _) = home.main_and_child();
        let before = home.read(&main).len();
        let time = now();
        say_in_1x(&home, &main, "first", time, &json!({"role": "user"}));
        fail_a_call_in_1x(&home, &main, "turned_down", time + 1, "tool-calls", error);
        answer_in_1x(&home, &main, "answer", time + 10);
        say_in_1x(&home, &main, "next", time + 11, &json!({"role": "user"}));

        let events = home.read(&main);
        assert_eq!(prompts(&events[before..]), ["first", "next"], "{error}");
        assert_eq!(
            outcomes(&events[before..]),
            [TurnOutcome::Completed],
            "{error}"
        );
        check_home(&home.reader());
    }
}

#[test]
fn a_1x_rejection_with_feedback_does_not_end_the_turn() {
    let home = Home::recorded(V1);
    let (main, _) = home.main_and_child();
    let before = home.read(&main).len();
    let time = now();
    say_in_1x(&home, &main, "first", time, &json!({"role": "user"}));
    fail_a_call_in_1x(&home, &main, "corrected", time + 1, "tool-calls", CORRECTED);
    say_in_1x(&home, &main, "more", time + 10, &json!({"role": "user"}));

    let events = home.read(&main);
    assert_eq!(prompts(&events[before..]), ["first", "more"]);
    assert_eq!(outcomes(&events[before..]), []);
    check_home(&home.reader());
}

#[test]
fn a_1x_prompt_sent_before_the_user_rejected_a_call_stays_in_that_turn() {
    let home = Home::recorded(V1);
    let (main, _) = home.main_and_child();
    let before = home.read(&main).len();
    let time = now();
    say_in_1x(&home, &main, "first", time, &json!({"role": "user"}));
    fail_a_call_in_1x(
        &home,
        &main,
        "turned_down",
        time + 1,
        "tool-calls",
        REJECTED,
    );
    // Sent while the step, made at `time + 1`, waited for the user until `time + 3`.
    say_in_1x(
        &home,
        &main,
        "meanwhile",
        time + 2,
        &json!({"role": "user"}),
    );
    say_in_1x(&home, &main, "next", time + 10, &json!({"role": "user"}));
    answer_in_1x(&home, &main, "answer", time + 11);

    let events = home.read(&main);
    let told = shape(&events[before..]);
    let ended = told
        .iter()
        .position(|kind| kind == "turn_finished")
        .unwrap();
    assert_eq!(prompts(&events[before..][..ended]), ["first", "meanwhile"]);
    assert_eq!(prompts(&events[before..][ended..]), ["next"]);
    assert_eq!(
        outcomes(&events[before..]),
        [TurnOutcome::Interrupted, TurnOutcome::Completed]
    );
    check_home(&home.reader());
}

#[test]
fn a_1x_prompt_sent_after_a_rejected_call_ended_starts_a_turn_before_its_step_ends() {
    let home = Home::recorded(V1);
    let (main, _) = home.main_and_child();
    let before = home.read(&main).len();
    let time = now();
    say_in_1x(&home, &main, "first", time, &json!({"role": "user"}));
    fail_a_call_in_1x(
        &home,
        &main,
        "turned_down",
        time + 1,
        "tool-calls",
        REJECTED,
    );
    home.execute(&format!(
        "UPDATE message SET data = json_set(data, '$.time.completed', {time} + 60) \
         WHERE id = 'msg_turned_down'"
    ));
    say_in_1x(&home, &main, "next", time + 10, &json!({"role": "user"}));
    answer_in_1x(&home, &main, "answer", time + 61);

    let events = home.read(&main);
    assert_eq!(
        outcomes(&events[before..]),
        [TurnOutcome::Interrupted, TurnOutcome::Completed]
    );
    check_home(&home.reader());
}

#[test]
fn a_1x_turn_whose_last_step_the_user_turned_down_is_over() {
    let home = Home::recorded(V1);
    let (main, _) = home.main_and_child();
    let before = home.read(&main).len();
    let time = now();
    say_in_1x(&home, &main, "first", time, &json!({"role": "user"}));
    fail_a_call_in_1x(
        &home,
        &main,
        "turned_down",
        time + 1,
        "tool-calls",
        DISMISSED,
    );

    assert!(home.discover().iter().all(|session| !session.being_written));
    let events = home.read(&main);
    assert_eq!(shape(&events).last().unwrap(), "turn_finished");
    assert_eq!(outcomes(&events[before..]), [TurnOutcome::Interrupted]);
    check_home(&home.reader());
}

/// Makes the recorded 1.x Subagent stop at its first step, because the user rejected its call.
fn reject_the_1x_subagents_call(home: &Home) {
    home.execute(&format!(
        "DELETE FROM part WHERE message_id = 'msg_0003'; \
         DELETE FROM message WHERE id = 'msg_0003'; \
         UPDATE part SET data = json_set(json_remove(data, '$.state.output'), \
         '$.state.status', 'error', '$.state.error', '{REJECTED}') \
         WHERE message_id = 'msg_0002' AND json_extract(data, '$.type') = 'tool'"
    ));
}

#[test]
fn a_1x_subagent_whose_last_step_the_user_turned_down_has_stopped() {
    let home = Home::recorded(V1);
    let (main, _) = home.main_and_child();
    reject_the_1x_subagents_call(&home);
    // Only the step itself says that it is over: the call left it in the background.
    home.execute(
        "UPDATE part SET data = json_set(data, '$.state.metadata.background', json('true')) \
         WHERE message_id = 'msg_0005' AND json_extract(data, '$.type') = 'tool'",
    );
    set_1x_updated(&home, now());

    let [(event, outcome)] = &finished(&home, &main)[..] else {
        panic!("{:?}", shape(&home.read(&main)));
    };
    assert_eq!(outcome, &SubagentOutcome::Stopped);
    assert_eq!(event.anchor, Some(Anchor::opencode_message_id("msg_0002")));
    check_home(&home.reader());
}

#[test]
fn a_1x_subagent_that_the_user_stopped_and_a_later_call_continued_finishes_twice() {
    let home = Home::recorded(V1);
    let (main, child) = home.main_and_child();
    reject_the_1x_subagents_call(&home);
    let time = now();
    say_in_1x(&home, &main, "again", time, &json!({"role": "user"}));
    let step =
        json!({"role": "assistant", "finish": "tool-calls", "time": {"completed": time + 4}});
    say_in_1x(&home, &main, "calls", time + 1, &step);
    let call = json!({
        "type": "tool", "tool": "task", "callID": "call_again",
        "state": {
            "status": "completed", "input": {}, "output": "done",
            "metadata": {"sessionId": child.as_str()}, "time": {"end": time + 4},
        },
    });
    home.execute(&format!(
        "INSERT INTO part VALUES ('prt_task', 'msg_calls', '{main}', {time}, {time}, '{call}')"
    ));
    say_in_1x(&home, &child, "more", time + 2, &json!({"role": "user"}));
    answer_in_1x(&home, &child, "found", time + 3);
    answer_in_1x(&home, &main, "answer", time + 5);

    let ended: Vec<(Option<Anchor>, SubagentOutcome)> = finished(&home, &main)
        .into_iter()
        .map(|(event, outcome)| (event.anchor, outcome))
        .collect();
    let at = |id| Some(Anchor::opencode_message_id(id));
    assert_eq!(
        ended,
        [
            (at("msg_0002"), SubagentOutcome::Stopped),
            (at("msg_found"), SubagentOutcome::Completed),
        ]
    );
    check_home(&home.reader());
}

#[test]
fn an_unfinished_turn_2x_imported_from_1x_ends_at_the_next_prompt() {
    let home = Home::recorded(V2);
    let (main, _) = home.main_and_child();
    let before = home.read(&main).len();
    // The import leaves out when the step completed, and writes no end-of-Turn markers.
    home.execute(&format!(
        "INSERT INTO session_message VALUES \
         ('msg_a', '{main}', 'user', 90, 1798100000000, 1798100000000, \
         '{{\"text\":\"first\"}}'), \
         ('msg_b', '{main}', 'assistant', 91, 1798100000001, 1798100000001, \
         '{{\"time\":{{\"created\":1798100000001}},\"content\":[]}}'), \
         ('msg_c', '{main}', 'user', 92, 1798100000002, 1798100000002, \
         '{{\"text\":\"next\"}}'), \
         ('msg_d', '{main}', 'assistant', 93, 1798100000003, 1798100000003, \
         '{{\"finish\":\"stop\",\"content\":[],\
         \"time\":{{\"created\":1798100000003,\"completed\":1798100000003}}}}')"
    ));

    let events = home.read(&main);
    assert_eq!(
        shape(&events[before..]),
        [
            "turn_started",
            "user_message",
            "turn_finished",
            "turn_started",
            "user_message",
            "turn_finished",
        ]
    );
    assert_eq!(
        outcomes(&events[before..]),
        [TurnOutcome::Interrupted, TurnOutcome::Completed]
    );
    check_home(&home.reader());
}

/// Adds a message to the end of a 2.x session, made at `time`.
fn add_to_2x(
    home: &Home,
    session: &NativeSessionId,
    id: &str,
    kind: &str,
    time: i64,
    data: &Value,
) {
    home.execute(&format!(
        "INSERT INTO session_message \
         SELECT 'msg_{id}', '{session}', '{kind}', coalesce(max(seq), 0) + 1, {time}, {time}, '{data}' \
         FROM session_message WHERE session_id = '{session}'"
    ));
}

fn say_in_2x(home: &Home, session: &NativeSessionId, id: &str, time: i64) {
    add_to_2x(home, session, id, "user", time, &json!({"text": id}));
}

/// A step that answered at `time`, in the shape that 2.x imports it from 1.x.
fn answer_in_2x(home: &Home, session: &NativeSessionId, id: &str, time: i64) {
    let step = json!({
        "finish": "stop", "time": {"created": time, "completed": time},
        "content": [{"type": "text", "text": id}],
    });
    add_to_2x(home, session, id, "assistant", time, &step);
}

/// A step as 2.x imports one from 1.x, whose call failed with `error` at `time + 2`. The import
/// takes `completed` from when the step's row was last written.
fn import_a_failed_call(
    home: &Home,
    session: &NativeSessionId,
    id: &str,
    time: i64,
    completed: i64,
    error: &str,
) {
    let step = json!({
        "finish": "tool-calls", "time": {"created": time, "completed": completed},
        "content": [{
            "type": "tool", "id": format!("call_{id}"), "name": "bash",
            "state": {
                "status": "error", "input": {"command": "ls"},
                "error": {"type": "tool.execution", "message": error},
            },
            "time": {"created": time, "completed": time + 2},
        }],
    });
    add_to_2x(home, session, id, "assistant", time, &step);
}

#[test]
fn an_imported_turn_that_the_user_stopped_by_rejecting_a_call_ends_at_the_next_prompt() {
    let time = 1_798_100_000_000_i64;
    for error in [REJECTED, DISMISSED] {
        // The step's row can have been written again after the next prompt.
        for completed in [time + 3, time + 60] {
            // The next Turn was imported too, or 2.x ran it and marked its end.
            for marked in [false, true] {
                let home = Home::recorded(V2);
                let (main, _) = home.main_and_child();
                let before = home.read(&main).len();
                say_in_2x(&home, &main, "first", time);
                import_a_failed_call(&home, &main, "turned_down", time + 1, completed, error);
                say_in_2x(&home, &main, "next", time + 10);
                answer_in_2x(&home, &main, "answer", time + 11);
                if marked {
                    let idle = json!({"outcome": "succeeded"});
                    add_to_2x(&home, &main, "idle", "idle", time + 12, &idle);
                }

                let events = home.read(&main);
                let case = format!("{error}, completed at {completed}, marked: {marked}");
                assert_eq!(
                    shape(&events[before..]),
                    [
                        "turn_started",
                        "user_message",
                        "tool_call_started",
                        "tool_call_finished",
                        "turn_finished",
                        "turn_started",
                        "user_message",
                        "assistant_message_started",
                        "assistant_text_delta",
                        "assistant_message_finished",
                        "turn_finished",
                    ],
                    "{case}"
                );
                assert_eq!(
                    outcomes(&events[before..]),
                    [TurnOutcome::Interrupted, TurnOutcome::Completed],
                    "{case}"
                );
                check_home(&home.reader());
            }
        }
    }
}

#[test]
fn an_imported_turn_that_went_on_after_a_rejection_stays_one_turn() {
    for error in [REJECTED, DISMISSED, CORRECTED] {
        let home = Home::recorded(V2);
        let (main, _) = home.main_and_child();
        let before = home.read(&main).len();
        let time = 1_798_100_000_000_i64;
        say_in_2x(&home, &main, "first", time);
        import_a_failed_call(&home, &main, "turned_down", time + 1, time + 3, error);
        answer_in_2x(&home, &main, "answer", time + 10);
        say_in_2x(&home, &main, "next", time + 11);

        let events = home.read(&main);
        assert_eq!(prompts(&events[before..]), ["first", "next"], "{error}");
        assert_eq!(
            outcomes(&events[before..]),
            [TurnOutcome::Completed],
            "{error}"
        );
        check_home(&home.reader());
    }
}

#[test]
fn an_imported_rejection_with_feedback_does_not_end_the_turn() {
    let home = Home::recorded(V2);
    let (main, _) = home.main_and_child();
    let before = home.read(&main).len();
    let time = 1_798_100_000_000_i64;
    say_in_2x(&home, &main, "first", time);
    import_a_failed_call(&home, &main, "corrected", time + 1, time + 3, CORRECTED);
    say_in_2x(&home, &main, "more", time + 10);

    let events = home.read(&main);
    assert_eq!(prompts(&events[before..]), ["first", "more"]);
    assert_eq!(outcomes(&events[before..]), []);
    check_home(&home.reader());
}

#[test]
fn an_imported_prompt_sent_before_the_user_rejected_a_call_stays_in_that_turn() {
    let home = Home::recorded(V2);
    let (main, _) = home.main_and_child();
    let before = home.read(&main).len();
    let time = 1_798_100_000_000_i64;
    say_in_2x(&home, &main, "first", time);
    import_a_failed_call(&home, &main, "turned_down", time + 1, time + 60, REJECTED);
    // Sent while the call, made at `time + 1`, waited for the user until `time + 3`.
    say_in_2x(&home, &main, "meanwhile", time + 2);
    say_in_2x(&home, &main, "next", time + 10);
    answer_in_2x(&home, &main, "answer", time + 11);

    let events = home.read(&main);
    let told = shape(&events[before..]);
    let ended = told
        .iter()
        .position(|kind| kind == "turn_finished")
        .unwrap();
    assert_eq!(prompts(&events[before..][..ended]), ["first", "meanwhile"]);
    assert_eq!(prompts(&events[before..][ended..]), ["next"]);
    assert_eq!(
        outcomes(&events[before..]),
        [TurnOutcome::Interrupted, TurnOutcome::Completed]
    );
    check_home(&home.reader());
}

#[test]
fn an_imported_prompt_that_nothing_answers_after_a_rejected_step_stays_in_a_finished_turn() {
    let time = 1_798_100_000_000_i64;
    for error in [REJECTED, DISMISSED] {
        // The import dates the step's end from when its row was last written, which can be long
        // after the call's. 1.x's own row, if there is one, says when the step ended.
        for (completed, kept) in [(time + 3, false), (time + 60, false), (time + 60, true)] {
            let home = Home::recorded(V2);
            let (main, _) = home.main_and_child();
            let before = home.read(&main).len();
            if kept {
                keep_in_1x(
                    &home,
                    &main,
                    "turned_down",
                    time + 1,
                    "tool-calls",
                    time + 3,
                    completed,
                );
            }
            say_in_2x(&home, &main, "first", time);
            import_a_failed_call(&home, &main, "turned_down", time + 1, completed, error);
            // Sent while the call waited for the user until `time + 3`.
            say_in_2x(&home, &main, "meanwhile", time + 2);
            let case = format!("{error}, completed at {completed}, kept: {kept}");

            let events = home.read(&main);
            assert_eq!(
                prompts_by_turn(&events[before..]),
                [["first", "meanwhile"]],
                "{case}"
            );
            assert_eq!(
                outcomes(&events[before..]),
                [TurnOutcome::Interrupted],
                "{case}"
            );
            assert_eq!(shape(&events).last().unwrap(), "turn_finished", "{case}");
            assert!(!is_listed_as_being_written(&home, &main), "{case}");
            check_home(&home.reader());

            say_in_2x(&home, &main, "next", time + 10);
            answer_in_2x(&home, &main, "answer", time + 11);
            let events = home.read(&main);
            assert_eq!(
                prompts_by_turn(&events[before..]),
                [vec!["first", "meanwhile"], vec!["next"]],
                "{case}"
            );
            assert_eq!(
                outcomes(&events[before..]),
                [TurnOutcome::Interrupted, TurnOutcome::Completed],
                "{case}"
            );
            check_home(&home.reader());
        }
    }
}

#[test]
fn an_imported_prompt_sent_after_the_rejection_but_before_its_step_ended_joins_its_turn() {
    let home = Home::recorded(V2);
    let (main, _) = home.main_and_child();
    let before = home.read(&main).len();
    let time = 1_798_100_000_000_i64;
    // Another call kept the step running until `time + 60`, after the user turned one down.
    keep_in_1x(
        &home,
        &main,
        "turned_down",
        time + 1,
        "tool-calls",
        time + 60,
        time + 90,
    );
    say_in_2x(&home, &main, "first", time);
    import_a_failed_call(&home, &main, "turned_down", time + 1, time + 90, REJECTED);
    say_in_2x(&home, &main, "meanwhile", time + 10);

    let events = home.read(&main);
    assert_eq!(prompts_by_turn(&events[before..]), [["first", "meanwhile"]]);
    assert_eq!(outcomes(&events[before..]), [TurnOutcome::Interrupted]);
    check_home(&home.reader());
}

#[test]
fn an_imported_prompt_sent_during_a_rejected_step_that_a_later_step_answers_stays_in_its_turn() {
    let home = Home::recorded(V2);
    let (main, _) = home.main_and_child();
    let before = home.read(&main).len();
    let time = 1_798_100_000_000_i64;
    say_in_2x(&home, &main, "first", time);
    import_a_failed_call(&home, &main, "turned_down", time + 1, time + 60, REJECTED);
    say_in_2x(&home, &main, "meanwhile", time + 2);
    // opencode went on, as it does with `experimental.continue_loop_on_deny`.
    answer_in_2x(&home, &main, "answer", time + 10);

    let events = home.read(&main);
    assert_eq!(prompts_by_turn(&events[before..]), [["first", "meanwhile"]]);
    assert_eq!(outcomes(&events[before..]), [TurnOutcome::Completed]);
    check_home(&home.reader());
}

/// How 2.x's import words the errors of 1.x's aborted and failed steps, with the outcome of each.
fn imported_errors() -> [(&'static str, TurnOutcome); 2] {
    let error = "Overloaded".to_owned();
    [
        ("aborted", TurnOutcome::Interrupted),
        ("provider.error", TurnOutcome::Failed { error }),
    ]
}

/// Adds a step with an error of `kind`, holding `content`, in the shape that 2.x imports one from
/// 1.x and also fails one of its own. It was made at `time` and has `completed` for its end.
fn add_errored_step(
    home: &Home,
    session: &NativeSessionId,
    id: &str,
    time: i64,
    completed: i64,
    kind: &str,
    content: &Value,
) {
    let step = json!({
        "time": {"created": time, "completed": completed},
        "error": {"type": kind, "message": "Overloaded"},
        "content": content,
    });
    add_to_2x(home, session, id, "assistant", time, &step);
}

/// The content of a step made at `time` whose call the user rejected at `time + 2`.
fn rejected_call(time: i64) -> Value {
    json!([{
        "type": "tool", "id": "call_stopped", "name": "bash",
        "state": {
            "status": "error", "input": {"command": "ls"},
            "error": {"type": "tool.execution", "message": REJECTED},
        },
        "time": {"created": time, "completed": time + 2},
    }])
}

#[test]
fn an_imported_prompt_that_nothing_answers_after_a_failed_or_aborted_step_stays_in_a_finished_turn()
{
    let time = 1_798_100_000_000_i64;
    let rejected = rejected_call(time + 1);
    for (kind, outcome) in imported_errors() {
        // A step can also hold a call that the user rejected, here at `time + 3`.
        for content in [&json!([]), &rejected] {
            // 1.x saw the step end at `time + 40`. The import's date can be long after that.
            for (sent, completed) in [(2, time + 40), (10, time + 40), (10, time + 90)] {
                let home = Home::recorded(V2);
                let (main, _) = home.main_and_child();
                let before = home.read(&main).len();
                keep_in_1x(
                    &home,
                    &main,
                    "stopped",
                    time + 1,
                    None,
                    time + 40,
                    completed,
                );
                say_in_2x(&home, &main, "first", time);
                add_errored_step(&home, &main, "stopped", time + 1, completed, kind, content);
                say_in_2x(&home, &main, "meanwhile", time + sent);
                let case = format!("{kind}, {content}, sent at {sent}, completed at {completed}");

                let events = home.read(&main);
                assert_eq!(
                    prompts_by_turn(&events[before..]),
                    [["first", "meanwhile"]],
                    "{case}"
                );
                assert_eq!(
                    outcomes(&events[before..]),
                    std::slice::from_ref(&outcome),
                    "{case}"
                );
                assert_eq!(shape(&events).last().unwrap(), "turn_finished", "{case}");
                assert!(!is_listed_as_being_written(&home, &main), "{case}");
                check_home(&home.reader());

                say_in_2x(&home, &main, "next", time + 50);
                answer_in_2x(&home, &main, "answer", time + 51);
                let events = home.read(&main);
                assert_eq!(
                    prompts_by_turn(&events[before..]),
                    [vec!["first", "meanwhile"], vec!["next"]],
                    "{case}"
                );
                assert_eq!(
                    outcomes(&events[before..]),
                    [outcome.clone(), TurnOutcome::Completed],
                    "{case}"
                );
                check_home(&home.reader());
            }
        }
    }
}

/// A run of 2.x's that only compacts a session adds no prompt or step, and still writes a marker.
/// The import writes none, so that marker says nothing of how the imported Turn ended: it ends at
/// the step that stopped opencode, or at a prompt that joined its run.
#[test]
fn a_compaction_2x_then_ran_leaves_an_imported_stopped_turn_ending_as_it_did() {
    let time = 1_798_100_000_000_i64;
    let rejected = rejected_call(time + 1);
    let failed = json!({"type": "unknown", "message": "Compaction failed"});
    let errored = imported_errors().into_iter().flat_map(|(kind, outcome)| {
        [json!([]), rejected.clone()].map(|content| (Some(kind), content, true, outcome.clone()))
    });
    // A rejected call shows that a step without an error was imported, also without 1.x's row.
    let turned_down =
        [true, false].map(|kept| (None, rejected.clone(), kept, TurnOutcome::Interrupted));
    // So is one that was cut off, which only 1.x's row shows to have been imported.
    let cut_off = (None, json!([]), true, TurnOutcome::Interrupted);
    for (kind, content, kept, outcome) in errored.chain(turned_down).chain([cut_off]) {
        // Alone, or with prompts sent while the step ran.
        for sent in [&["first"][..], &["first", "meanwhile", "also"]] {
            for marker in [
                json!({"outcome": "succeeded"}),
                json!({"outcome": "failed", "error": failed}),
                json!({"outcome": "interrupted"}),
            ] {
                let home = Home::recorded(V2);
                let (main, _) = home.main_and_child();
                let before = home.read(&main).len();
                // Neither an error nor a call that failed.
                let is_cut_off = kind.is_none() && content == json!([]);
                if kept {
                    let finish = (kind.is_none() && !is_cut_off).then_some("tool-calls");
                    keep_in_1x(
                        &home,
                        &main,
                        "stopped",
                        time + 1,
                        finish,
                        time + 40,
                        time + 40,
                    );
                }
                say_in_2x(&home, &main, sent[0], time);
                if let Some(kind) = kind {
                    add_errored_step(&home, &main, "stopped", time + 1, time + 40, kind, &content);
                } else if is_cut_off {
                    let step = json!({
                        "time": {"created": time + 1, "completed": time + 40}, "content": content,
                    });
                    add_to_2x(&home, &main, "stopped", "assistant", time + 1, &step);
                } else {
                    import_a_failed_call(&home, &main, "stopped", time + 1, time + 40, REJECTED);
                }
                // With 1.x's row, after the call ended and before the step did. Without it, only
                // the call, which ended at `time + 3`, says when the run did.
                let during = if kept { time + 10 } else { time + 2 };
                for id in &sent[1..] {
                    say_in_2x(&home, &main, id, during);
                }
                let compaction = json!({"time": {"created": time + 45}});
                add_to_2x(
                    &home,
                    &main,
                    "compacted",
                    "compaction",
                    time + 45,
                    &compaction,
                );
                add_to_2x(&home, &main, "idle", "idle", time + 50, &marker);
                let case = format!("{kind:?}, {content}, kept: {kept}, {sent:?}, {marker}");

                let events = home.read(&main);
                assert_eq!(prompts_by_turn(&events[before..]), [sent], "{case}");
                let last = match sent {
                    [_] => "msg_stopped",
                    _ => "msg_also",
                };
                assert_eq!(
                    turn_ends(&events[before..]),
                    [(Some(Anchor::opencode_message_id(last)), outcome.clone())],
                    "{case}"
                );
                check_home(&home.reader());
            }
        }
    }
}

#[test]
fn an_imported_prompt_or_report_answered_after_a_failed_or_aborted_step_starts_its_own_turn() {
    let time = 1_798_100_000_000_i64;
    for (kind, outcome) in imported_errors() {
        // Both are dated before 1.x saw the step end, at `time + 40`.
        for reported in [false, true] {
            let home = Home::recorded(V2);
            let (main, _) = home.main_and_child();
            let before = home.read(&main).len();
            keep_in_1x(
                &home,
                &main,
                "stopped",
                time + 1,
                None,
                time + 40,
                time + 90,
            );
            say_in_2x(&home, &main, "first", time);
            let none = json!([]);
            add_errored_step(&home, &main, "stopped", time + 1, time + 90, kind, &none);
            if reported {
                add_synthetic_to_2x(&home, &main, "report", time + 20, REPORT);
            } else {
                say_in_2x(&home, &main, "meanwhile", time + 20);
            }
            answer_in_2x(&home, &main, "answer", time + 21);
            let case = format!("{kind}, reported: {reported}");

            let events = home.read(&main);
            let second = if reported { vec![] } else { vec!["meanwhile"] };
            assert_eq!(
                prompts_by_turn(&events[before..]),
                [vec!["first"], second],
                "{case}"
            );
            assert_eq!(
                outcomes(&events[before..]),
                [outcome.clone(), TurnOutcome::Completed],
                "{case}"
            );
            check_home(&home.reader());
        }
    }
}

#[test]
fn a_failed_or_aborted_step_2x_ran_itself_in_an_imported_session_takes_in_no_prompt() {
    let time = 1_798_100_000_000_i64;
    for (kind, outcome) in imported_errors() {
        let home = Home::recorded(V2);
        let (main, _) = home.main_and_child();
        let before = home.read(&main).len();
        // Only the earlier step was imported: 1.x has no row for the one that 2.x fails.
        keep_in_1x(
            &home,
            &main,
            "earlier",
            time - 9,
            "stop",
            time - 8,
            time - 8,
        );
        say_in_2x(&home, &main, "imported", time - 10);
        answer_in_2x(&home, &main, "earlier", time - 9);
        say_in_2x(&home, &main, "first", time);
        add_errored_step(
            &home,
            &main,
            "stopped",
            time + 1,
            time + 40,
            kind,
            &json!([]),
        );
        say_in_2x(&home, &main, "meanwhile", time + 10);

        let events = home.read(&main);
        assert_eq!(
            prompts_by_turn(&events[before..]),
            [["imported"], ["first"], ["meanwhile"]],
            "{kind}"
        );
        assert_eq!(
            outcomes(&events[before..]),
            [TurnOutcome::Completed, outcome.clone()],
            "{kind}"
        );

        // The marker ends the Turn that the prompt started.
        let idle = json!({"outcome": "succeeded"});
        add_to_2x(&home, &main, "idle", "idle", time + 50, &idle);
        let events = home.read(&main);
        assert_eq!(
            outcomes(&events[before..]),
            [TurnOutcome::Completed, outcome, TurnOutcome::Completed],
            "{kind}"
        );
        check_home(&home.reader());
    }
}

#[test]
fn an_imported_subagent_that_the_user_stopped_and_a_later_call_continued_finishes_twice() {
    let home = Home::recorded(V2);
    let (main, child) = home.main_and_child();
    home.execute(&format!(
        "DELETE FROM session_part WHERE session_id IN ('{main}', '{child}'); \
         DELETE FROM session_message WHERE session_id IN ('{main}', '{child}'); \
         INSERT INTO session_message VALUES \
         ('msg_asked', '{main}', 'user', 0, 1, 1, '{{\"text\":\"ask\"}}'), \
         ('msg_look', '{child}', 'user', 0, 2, 2, '{{\"text\":\"look\"}}')"
    ));
    let time = 1_798_100_000_000_i64;
    import_a_failed_call(&home, &child, "turned_down", time, time + 2, REJECTED);
    say_in_2x(&home, &child, "more", time + 10);
    answer_in_2x(&home, &child, "found", time + 11);
    for (id, at, ended) in [
        ("calls", time - 1, time + 3),
        ("again", time + 9, time + 12),
    ] {
        let step = json!({
            "finish": "tool-calls", "time": {"created": at, "completed": ended},
            "content": [{
                "type": "tool", "id": format!("call_{id}"), "name": "task",
                "state": {
                    "status": "completed", "input": {},
                    "content": [{"type": "text", "text": "done"}],
                    "metadata": {"sessionId": child.as_str()},
                },
                "time": {"created": at, "completed": ended},
            }],
        });
        add_to_2x(&home, &main, id, "assistant", at, &step);
    }
    answer_in_2x(&home, &main, "answer", time + 13);

    let ended: Vec<(Option<Anchor>, SubagentOutcome)> = finished(&home, &main)
        .into_iter()
        .map(|(event, outcome)| (event.anchor, outcome))
        .collect();
    let at = |id| Some(Anchor::opencode_message_id(id));
    assert_eq!(
        ended,
        [
            (at("msg_turned_down"), SubagentOutcome::Stopped),
            (at("msg_found"), SubagentOutcome::Completed),
        ]
    );
    check_home(&home.reader());
}

#[test]
fn a_turn_2x_ran_itself_reads_by_its_marker() {
    let time = 1_798_100_000_000_i64;
    let call = |state: Value| {
        json!({
            "type": "tool", "id": "call_run", "name": "question", "state": state,
            "time": {"created": time + 1, "completed": time + 3},
        })
    };
    // A step that 2.x goes on from, with a prompt queued behind it.
    let answered = json!({
        "finish": "tool-calls", "time": {"created": time + 1, "completed": time + 3},
        "content": [call(json!({"status": "completed", "input": {}, "content": []}))],
    });
    // A dismissed question, with the message 1.x has. 2.x fails the step it stops.
    let dismissed = json!({
        "time": {"created": time + 1, "completed": time + 3},
        "error": {"type": "aborted", "message": "Step interrupted"},
        "content": [call(json!({
            "status": "error", "input": {},
            "error": {"type": "tool.execution", "message": DISMISSED},
        }))],
    });
    // A step the model's API failed.
    let error = json!({"type": "provider.error", "message": "Overloaded"});
    let failed = json!({
        "time": {"created": time + 1, "completed": time + 3},
        "error": error,
        "content": [],
    });
    for (step, queued, marker, ended) in [
        (
            &answered,
            true,
            json!({"outcome": "succeeded"}),
            TurnOutcome::Completed,
        ),
        (
            &dismissed,
            false,
            json!({"outcome": "interrupted"}),
            TurnOutcome::Interrupted,
        ),
        (
            &failed,
            false,
            json!({"outcome": "failed", "error": error}),
            TurnOutcome::Failed {
                error: "Overloaded".to_owned(),
            },
        ),
    ] {
        let home = Home::recorded(V2);
        let (main, _) = home.main_and_child();
        let before = home.read(&main).len();
        say_in_2x(&home, &main, "first", time);
        add_to_2x(&home, &main, "step", "assistant", time + 1, step);
        if queued {
            say_in_2x(&home, &main, "queued", time + 10);
            answer_in_2x(&home, &main, "answer", time + 11);
        }
        add_to_2x(&home, &main, "idle", "idle", time + 12, &marker);

        let events = home.read(&main);
        let at_marker = Some(Anchor::opencode_message_id("msg_idle"));
        assert_eq!(
            turn_ends(&events[before..]),
            [(at_marker, ended)],
            "{marker}"
        );
        check_home(&home.reader());
    }
}

#[test]
fn a_2x_prompt_followed_by_just_a_marker_ends_at_the_marker() {
    let time = 1_798_100_000_000_i64;
    let error = json!({"type": "provider.error", "message": "Overloaded"});
    for imported in [false, true] {
        for (marker, ended) in [
            (json!({"outcome": "succeeded"}), TurnOutcome::Completed),
            (json!({"outcome": "interrupted"}), TurnOutcome::Interrupted),
            (
                json!({"outcome": "failed", "error": error}),
                TurnOutcome::Failed {
                    error: "Overloaded".to_owned(),
                },
            ),
        ] {
            let (home, main) = if imported {
                imported_home()
            } else {
                let home = Home::recorded(V2);
                let (main, _) = home.main_and_child();
                (home, main)
            };
            let before = home.read(&main).len();
            say_in_2x(&home, &main, "first", time);
            add_to_2x(&home, &main, "idle", "idle", time + 1, &marker);

            let events = home.read(&main);
            let tail = &events[before..];
            assert_eq!(
                prompts_by_turn(tail),
                [["first"]],
                "imported={imported}, {marker}"
            );
            assert_eq!(
                turn_ends(tail),
                [(Some(Anchor::opencode_message_id("msg_idle")), ended)],
                "imported={imported}, {marker}"
            );
            assert_eq!(
                tail.iter()
                    .rfind(|told| matches!(told.event.kind, EventKind::TurnFinished { .. }))
                    .and_then(|told| told.timestamp),
                Some(Timestamp::from_unix_millis(time + 1)),
                "imported={imported}, {marker}"
            );
            check_home(&home.reader());
        }
    }
}

#[test]
fn an_imported_turn_that_the_user_stopped_during_a_retry_wait_ends_at_the_next_prompt() {
    let time = 1_798_100_000_000_i64;
    // Without 1.x's row, nothing says that the step was imported, and it reads as 2.x's own.
    for kept in [true, false] {
        let home = Home::recorded(V2);
        let (main, _) = home.main_and_child();
        let before = home.read(&main).len();
        if kept {
            keep_in_1x(&home, &main, "stopped", time + 1, None, time + 5, time + 60);
        }
        say_in_2x(&home, &main, "first", time);
        let step = json!({"time": {"created": time + 1, "completed": time + 60}, "content": []});
        add_to_2x(&home, &main, "stopped", "assistant", time + 1, &step);
        say_in_2x(&home, &main, "next", time + 10);
        answer_in_2x(&home, &main, "answer", time + 11);

        let events = home.read(&main);
        let (turns, ended) = if kept {
            (
                vec![vec!["first"], vec!["next"]],
                vec![TurnOutcome::Interrupted, TurnOutcome::Completed],
            )
        } else {
            (vec![vec!["first", "next"]], vec![TurnOutcome::Completed])
        };
        assert_eq!(prompts_by_turn(&events[before..]), turns, "kept: {kept}");
        assert_eq!(outcomes(&events[before..]), ended, "kept: {kept}");
        check_home(&home.reader());
    }
}

#[test]
fn an_imported_step_that_only_called_the_shell_before_the_user_stopped_a_retry_wait_is_no_command()
{
    let time = 1_798_100_000_000_i64;
    // What the call is left with, in 1.x's rows and in 2.x's, by whether it was over when the user
    // stopped.
    for (state, imported) in [
        (
            json!({"status": "completed", "input": {"command": "ls"}, "output": "notes.txt"}),
            json!({
                "status": "completed", "input": {"command": "ls"},
                "content": [{"type": "text", "text": "notes.txt"}],
            }),
        ),
        (
            json!({"status": "error", "input": {"command": "ls"}, "error": "Tool execution aborted"}),
            json!({
                "status": "error", "input": {"command": "ls"},
                "error": {"type": "tool.execution", "message": "Tool execution aborted"},
            }),
        ),
    ] {
        let home = Home::recorded(V2);
        let (main, _) = home.main_and_child();
        let before = home.read(&main).len();
        keep_in_1x(&home, &main, "stopped", time + 1, None, time + 5, time + 60);
        // A step of the model's starts with `step-start`, which the import leaves out.
        let start = json!({"type": "step-start"});
        let call = json!({"type": "tool", "tool": "bash", "callID": "call_cut", "state": state});
        home.execute(&format!(
            "DELETE FROM part WHERE message_id = 'msg_stopped'; \
             INSERT INTO part VALUES \
             ('prt_stopped_0', 'msg_stopped', '{main}', {time}, {time}, '{start}'), \
             ('prt_stopped_1', 'msg_stopped', '{main}', {time}, {time}, '{call}')"
        ));
        say_in_2x(&home, &main, "first", time);
        let step = json!({
            "time": {"created": time + 1, "completed": time + 60},
            "content": [{
                "type": "tool", "id": "call_cut", "name": "bash", "state": imported,
                "time": {"created": time + 1, "completed": time + 3},
            }],
        });
        add_to_2x(&home, &main, "stopped", "assistant", time + 1, &step);

        let events = home.read(&main);
        assert_eq!(outcomes(&events[before..]), [TurnOutcome::Interrupted]);
        check_home(&home.reader());

        say_in_2x(&home, &main, "next", time + 10);
        answer_in_2x(&home, &main, "answer", time + 11);
        let events = home.read(&main);
        assert_eq!(
            prompts_by_turn(&events[before..]),
            [vec!["first"], vec!["next"]]
        );
        assert_eq!(
            outcomes(&events[before..]),
            [TurnOutcome::Interrupted, TurnOutcome::Completed]
        );
        check_home(&home.reader());
    }
}

/// What filled the context, so that opencode started a compaction after it.
#[derive(Debug, Clone, Copy, PartialEq)]
enum Filled {
    /// A step that overflowed it, and so was stored with no `finish`.
    Overflowed,
    /// A step that called a tool, after which the run goes on.
    CalledTool,
}

fn auto_compaction_rows(
    home: &Home,
    session: &NativeSessionId,
    time: i64,
    overflow: bool,
    finish: Option<&str>,
    error: Option<&str>,
    layout: Layout,
) {
    let part = json!({"type": "compaction", "auto": true, "overflow": overflow});
    send_part_in_1x(home, session, "compact", time, &part);
    summarize_in_1x(
        home,
        session,
        ("summary", "compact"),
        time + 1,
        finish,
        error,
    );
    if layout == Layout::Imported && error.is_none() {
        let compaction = json!({"time": {"created": time}});
        add_to_2x(home, session, "compact", "compaction", time, &compaction);
    }
}

/// Adds 1.x's rows of a compaction that opencode started after the context was `filled`: the
/// request, made at `time`, and its summary step, made a moment later, which ended with `finish`
/// and an error named `error`. For an import, adds what 2.x keeps of them too: no summary step,
/// and the request as a `compaction` row unless that step failed.
fn auto_compaction(
    home: &Home,
    session: &NativeSessionId,
    filled: Filled,
    time: i64,
    finish: Option<&str>,
    error: Option<&str>,
    layout: Layout,
) {
    auto_compaction_rows(
        home,
        session,
        time,
        filled == Filled::Overflowed,
        finish,
        error,
        layout,
    );
}

#[test]
fn an_imported_context_overflow_and_the_replay_of_its_prompt_stay_in_one_turn() {
    let time = 1_798_100_000_000_i64;
    // With and without a prompt sent while the step ran, which the compaction then replays.
    for sent_meanwhile in [false, true] {
        let home = Home::recorded(V2);
        let (main, _) = home.main_and_child();
        let before = home.read(&main).len();
        keep_in_1x(
            &home,
            &main,
            "overflowed",
            time + 1,
            None,
            time + 5,
            time + 60,
        );
        say_in_2x(&home, &main, "first", time);
        let step = json!({"time": {"created": time + 1, "completed": time + 60}, "content": []});
        add_to_2x(&home, &main, "overflowed", "assistant", time + 1, &step);
        let mut prompts = vec!["first"];
        if sent_meanwhile {
            say_in_both(&home, &main, "meanwhile", time + 2);
            prompts.push("meanwhile");
        }
        let finish = Some("stop");
        let overflowed = Filled::Overflowed;
        auto_compaction(
            &home,
            &main,
            overflowed,
            time + 10,
            finish,
            None,
            Layout::Imported,
        );
        say_in_both(&home, &main, "replayed", time + 13);
        answer_in_both(&home, &main, "answer", time + 14);
        prompts.push("replayed");

        let events = home.read(&main);
        assert_eq!(prompts_by_turn(&events[before..]), [prompts]);
        assert_eq!(outcomes(&events[before..]), [TurnOutcome::Completed]);
        check_home(&home.reader());
    }
}

/// A history in `layout` to add to.
fn empty_home(layout: Layout) -> (Home, NativeSessionId) {
    match layout {
        Layout::V1 => {
            let home = Home::recorded(V1);
            let (main, _) = home.main_and_child();
            (home, main)
        }
        Layout::Imported => imported_home(),
    }
}

fn say(home: &Home, session: &NativeSessionId, id: &str, time: i64, layout: Layout) {
    match layout {
        Layout::V1 => say_in_1x(home, session, id, time, &json!({"role": "user"})),
        Layout::Imported => say_in_both(home, session, id, time),
    }
}

fn answer(home: &Home, session: &NativeSessionId, id: &str, time: i64, layout: Layout) {
    match layout {
        Layout::V1 => answer_in_1x(home, session, id, time),
        Layout::Imported => answer_in_both(home, session, id, time),
    }
}

fn report(home: &Home, session: &NativeSessionId, id: &str, time: i64, layout: Layout) {
    report_in_1x(home, session, id, time);
    if layout == Layout::Imported {
        add_synthetic_to_2x(home, session, id, time, REPORT);
    }
}

/// A history of the prompt `first`, or the command for `CommandInterrupted`, sent at `time`, and its
/// step, which ended as `last` says.
fn stepped_home(last: LastStep, layout: Layout, time: i64) -> (Home, NativeSessionId) {
    let (home, main) = empty_home(layout);
    // The import drops a command and the step that runs its Subagent.
    if last == LastStep::CommandInterrupted {
        command_in_1x(&home, &main, "first", time);
        run_subtask_of_command_in_1x(&home, &main, "first", "last", time + 1, Some(CANCELLED));
    } else {
        say(&home, &main, "first", time, layout);
        add_last_step(&home, &main, last, time + 1, layout);
    }
    (home, main)
}

/// A history of the prompt `first`, sent at `time`, and the step that `filled` the context, which
/// was over at most 5 ms later.
fn filled_home(filled: Filled, layout: Layout, time: i64) -> (Home, NativeSessionId) {
    if filled == Filled::CalledTool {
        return stepped_home(LastStep::CalledTool, layout, time);
    }
    let (home, main) = empty_home(layout);
    end_without_finish_in_1x(&home, &main, "overflowed", time + 1);
    match layout {
        Layout::V1 => say_in_1x(&home, &main, "first", time, &json!({"role": "user"})),
        Layout::Imported => {
            say_in_both(&home, &main, "first", time);
            // The import dates the step's end from when 1.x last wrote its row.
            let step =
                json!({"time": {"created": time + 1, "completed": time + 90}, "content": []});
            add_to_2x(&home, &main, "overflowed", "assistant", time + 1, &step);
        }
    }
    (home, main)
}

/// The Turns of the history that `filled_home` starts, once `next` has been sent and answered
/// if `answered`.
fn turns_after_compaction(
    home: &Home,
    session: &NativeSessionId,
    time: i64,
    answered: bool,
    layout: Layout,
) -> String {
    if answered {
        match layout {
            Layout::V1 => {
                say_in_1x(home, session, "next", time + 70, &json!({"role": "user"}));
                answer_in_1x(home, session, "answer", time + 71);
            }
            Layout::Imported => {
                say_in_both(home, session, "next", time + 70);
                answer_in_both(home, session, "answer", time + 71);
            }
        }
    }
    if layout == Layout::V1 {
        set_1x_updated(home, time);
    }
    turns_from(&check_session(&home.reader(), session), "first")
}

/// A compaction that never wrote its summary ends the run, when its summary step ended and as that
/// one did, whether a step overflowed the context or called a tool before it. So the Turn holds
/// what was sent while it ran, and ends as it does in 1.x's own layout, though the import leaves
/// the summary step out.
#[test]
fn an_imported_compaction_that_wrote_no_summary_ends_its_turn_as_the_compaction_did() {
    let time = now();
    for (error, outcome) in unwritten_summaries() {
        let outcome = in_turns_notation(&outcome);
        // Nothing, or what was sent while the compaction ran, and the prompts its Turn then has.
        for (sent, prompts) in [
            (None, "first"),
            (Some(Next::Prompt), "first meanwhile"),
            (Some(Next::Report), "first"),
            (Some(Next::Command), "first"),
        ] {
            for (filled, answered, layout) in compaction_cases() {
                let case =
                    format!("{filled:?}, {error:?}, {sent:?}, answered: {answered}, {layout:?}");
                println!("{case}");
                let (home, main) = filled_home(filled, layout, time);
                auto_compaction(&home, &main, filled, time + 10, None, error, layout);
                // The summary step takes a while.
                home.execute(&format!(
                    "UPDATE message SET data = json_set(data, '$.time.completed', {}) \
                             WHERE id = 'msg_summary'",
                    time + 60
                ));
                match sent {
                    None => {}
                    Some(Next::Prompt) if layout == Layout::Imported => {
                        say_in_both(&home, &main, "meanwhile", time + 20);
                    }
                    Some(Next::Prompt) => {
                        let user = json!({"role": "user"});
                        say_in_1x(&home, &main, "meanwhile", time + 20, &user);
                    }
                    Some(Next::Report) => {
                        report_in_1x(&home, &main, "report", time + 20);
                        if layout == Layout::Imported {
                            add_synthetic_to_2x(&home, &main, "report", time + 20, REPORT);
                        }
                    }
                    Some(Next::Command) => command_in_1x(&home, &main, "command", time + 20),
                }

                let read = turns_after_compaction(&home, &main, time, answered, layout);
                let mut expected = format!("{prompts}: {outcome}");
                if answered {
                    expected.push_str(" | next: completed");
                }
                assert_eq!(read, expected, "{case}");
            }
        }
    }
}

/// How `turns` writes the outcome of a Turn.
fn in_turns_notation(outcome: &TurnOutcome) -> &'static str {
    match outcome {
        TurnOutcome::Completed => "completed",
        TurnOutcome::Failed { .. } => "failed",
        _ => "interrupted",
    }
}

/// Each way the context filled, with and without a later prompt's answer, in each layout.
fn compaction_cases() -> impl Iterator<Item = (Filled, bool, Layout)> {
    [Filled::Overflowed, Filled::CalledTool]
        .into_iter()
        .flat_map(|filled| [true, false].map(|answered| (filled, answered)))
        .flat_map(|(filled, answered)| {
            [Layout::V1, Layout::Imported].map(|layout| (filled, answered, layout))
        })
}

fn unended_compaction_in_1x(
    home: &Home,
    session: &NativeSessionId,
    (request, summary): (&str, &str),
    time: i64,
    is_auto: bool,
) {
    let part = if is_auto {
        json!({"type": "compaction", "auto": true, "overflow": false})
    } else {
        json!({"type": "compaction", "auto": false})
    };
    send_part_in_1x(home, session, request, time, &part);
    let row = json!({
        "role": "assistant", "parentID": format!("msg_{request}"), "summary": true,
        "time": {"created": time + 1},
    });
    say_in_1x(home, session, summary, time + 1, &row);
}

fn unwritten_auto_compaction(
    home: &Home,
    session: &NativeSessionId,
    time: i64,
    overflow: bool,
    error: Option<&str>,
    layout: Layout,
) {
    auto_compaction_rows(home, session, time, overflow, None, error, layout);
}

fn asked_compaction(
    home: &Home,
    session: &NativeSessionId,
    (request, summary): (&str, &str),
    time: i64,
    finish: Option<&str>,
    error: Option<&str>,
    layout: Layout,
) {
    let part = json!({"type": "compaction", "auto": false});
    send_part_in_1x(home, session, request, time, &part);
    summarize_in_1x(home, session, (summary, request), time + 1, finish, error);
    if layout == Layout::Imported && error.is_none() {
        let compaction = json!({"time": {"created": time}});
        add_to_2x(home, session, request, "compaction", time, &compaction);
    }
}

/// When an automatic compaction after an answer ended without writing a summary (or opencode died
/// during it), the imported session reads the summary step from 1.x's rows so Turn 1 keeps the
/// compaction's outcome and error, matching 1.x.
#[test]
fn an_imported_auto_compaction_that_wrote_no_summary_after_an_answer_matches_1x() {
    let day = 24 * 60 * 60 * 1000;
    for (error, expected) in unwritten_summaries() {
        for layout in [Layout::V1, Layout::Imported] {
            let time = now() - 1000;
            let (home, main) = stepped_home(LastStep::Answered, layout, time);
            unwritten_auto_compaction(&home, &main, time + 10, false, error, layout);
            say(&home, &main, "next", time + 20, layout);
            answer(&home, &main, "answer", time + 21, layout);
            if layout == Layout::V1 {
                set_1x_updated(&home, time);
            }
            let events = check_session(&home.reader(), &main);
            let from = events
                .iter()
                .position(|told| {
                    told.event.anchor == Some(Anchor::opencode_message_id("msg_first"))
                })
                .unwrap();
            let tail = &events[from..];
            assert_eq!(
                prompts_by_turn(tail),
                [vec!["first"], vec!["next"]],
                "{error:?}, {layout:?}"
            );
            assert_eq!(
                texts_by_turn(tail),
                [vec!["working"], vec!["answer"]],
                "{error:?}, {layout:?}"
            );
            assert_eq!(
                outcomes(tail),
                [expected.clone(), TurnOutcome::Completed],
                "{error:?}, {layout:?}"
            );
        }
    }

    for layout in [Layout::V1, Layout::Imported] {
        let time = now() - day;
        let (home, main) = stepped_home(LastStep::Answered, layout, time);
        unended_compaction_in_1x(&home, &main, ("compact", "summary"), time + 10, true);
        let read = turns_after_compaction(&home, &main, time, true, layout);
        assert_eq!(read, "first: interrupted | next: completed", "{layout:?}");
    }
}

/// A prompt whose run stopped in an automatic compaction before its first step keeps that
/// compaction's outcome and error instead of merging with the next prompt's Turn, in both 1.x and
/// imported layouts, unless a staged or committed revert took the prompt or compaction back.
#[test]
fn an_imported_prompt_whose_run_stopped_in_its_own_compaction_matches_1x() {
    let time = now() - 1000;
    let cases = [
        ("MessageAbortedError", TurnOutcome::Interrupted),
        (
            "APIError",
            TurnOutcome::Failed {
                error: "Overloaded".to_owned(),
            },
        ),
    ];
    for (error, expected_outcome) in cases {
        for layout in [Layout::V1, Layout::Imported] {
            let (home, main) = stepped_home(LastStep::Answered, layout, time);
            say(&home, &main, "second", time + 70, layout);
            send_part_in_1x(
                &home,
                &main,
                "compact",
                time + 80,
                &json!({"type": "compaction", "auto": true}),
            );
            summarize_in_1x(
                &home,
                &main,
                ("summary", "compact"),
                time + 81,
                None,
                Some(error),
            );
            say(&home, &main, "third", time + 200, layout);
            answer(&home, &main, "answer", time + 201, layout);
            if layout == Layout::V1 {
                set_1x_updated(&home, time);
            }
            let events = check_session(&home.reader(), &main);
            let from = events
                .iter()
                .position(|told| {
                    told.event.anchor == Some(Anchor::opencode_message_id("msg_first"))
                })
                .unwrap();
            let tail = &events[from..];
            assert_eq!(
                prompts_by_turn(tail),
                [vec!["first"], vec!["second"], vec!["third"]],
                "{error}, {layout:?}"
            );
            assert_eq!(
                outcomes(tail),
                [
                    TurnOutcome::Completed,
                    expected_outcome.clone(),
                    TurnOutcome::Completed,
                ],
                "{error}, {layout:?}"
            );
        }
    }

    // Staged and committed reverts starting at `second` drop `second` and its auto compaction.
    for revert in [Revert::Staged, Revert::Committed] {
        let (home, main) = stepped_home(LastStep::Answered, Layout::Imported, time);
        say_in_both(&home, &main, "second", time + 70);
        unwritten_auto_compaction(
            &home,
            &main,
            time + 80,
            false,
            Some("APIError"),
            Layout::Imported,
        );
        let read = turns_after_revert(&home, &main, "first", "second", revert, time + 200);
        assert_eq!(
            read,
            with_the_next_turn("first: completed", revert),
            "{revert:?}"
        );
    }

    // A staged revert starting at the compaction request drops the compaction while keeping
    // `second`.
    let (home, main) = stepped_home(LastStep::Answered, Layout::Imported, time);
    say_in_both(&home, &main, "second", time + 70);
    unwritten_auto_compaction(
        &home,
        &main,
        time + 80,
        false,
        Some("APIError"),
        Layout::Imported,
    );
    home.execute(&format!(
        "UPDATE session_v2 SET revert = '{{\"messageID\":\"msg_compact\"}}' WHERE id = '{main}'"
    ));
    let events = check_session(&home.reader(), &main);
    assert_eq!(
        turns_from(&events, "first"),
        "first: completed | second: open",
        "staged revert at compact"
    );
}

/// Later-run dropped compactions (both `auto: true` and `/compact`) are restored after every
/// prior-step state that ends or leaves open a run: `Rejected` (`finish: "tool-calls"`),
/// `CommandInterrupted`, unended (`Died`, `stop`, `tool-calls`), and errored steps followed by a
/// prompt, report, or command dated before `step.ended`.
#[test]
fn a_later_runs_dropped_compaction_matches_1x_after_every_prior_step() {
    let day = 24 * 60 * 60 * 1000;
    let time = now() - 1000;
    let add_compaction = |home: &Home,
                          session: &NativeSessionId,
                          is_auto: bool,
                          finish: Option<&str>,
                          error: Option<&str>,
                          completed: bool,
                          at: i64,
                          layout: Layout| {
        let part = if is_auto {
            json!({"type": "compaction", "auto": true})
        } else {
            json!({"type": "compaction", "auto": false})
        };
        send_part_in_1x(home, session, "compact", at, &part);
        if completed {
            summarize_in_1x(home, session, ("summary", "compact"), at + 1, finish, error);
            if layout == Layout::Imported && error.is_none() {
                let row = json!({"time": {"created": at}});
                add_to_2x(home, session, "compact", "compaction", at, &row);
            }
        } else {
            let row = json!({
                "role": "assistant", "parentID": "msg_compact", "summary": true,
                "time": {"created": at + 1},
            });
            say_in_1x(home, session, "summary", at + 1, &row);
        }
    };
    let read_turns =
        |home: &Home, main: &NativeSessionId, from: &str, layout: Layout, base: i64| {
            if layout == Layout::V1 {
                set_1x_updated(home, base);
            }
            turns_from(&check_session(&home.reader(), main), from)
        };

    // 1. `Rejected` (`finish: "tool-calls"`) and `CommandInterrupted` with `second` after
    // `step.ended`.
    let endings = [
        ("auto_failed", true, None, Some("APIError"), true, "failed"),
        (
            "auto_aborted",
            true,
            None,
            Some("MessageAbortedError"),
            true,
            "interrupted",
        ),
        (
            "auto_too_large",
            true,
            Some("error"),
            Some("ContextOverflowError"),
            true,
            "failed",
        ),
        ("auto_cut_off", true, None, None, true, "interrupted"),
        ("auto_died", true, None, None, false, "interrupted"),
        (
            "asked_written",
            false,
            Some("stop"),
            None,
            true,
            "interrupted",
        ),
        (
            "asked_failed",
            false,
            None,
            Some("APIError"),
            true,
            "failed",
        ),
        (
            "asked_aborted",
            false,
            None,
            Some("MessageAbortedError"),
            true,
            "interrupted",
        ),
        ("asked_died", false, None, None, false, "interrupted"),
    ];
    for (last, turn1) in [
        (LastStep::Rejected, "first: interrupted"),
        (LastStep::CommandInterrupted, "-: interrupted"),
    ] {
        for (name, is_auto, finish, error, completed, turn2) in endings {
            let base = if completed { time } else { now() - day };
            for layout in [Layout::V1, Layout::Imported] {
                let (home, main) = stepped_home(last, layout, base);
                say(&home, &main, "second", base + 70, layout);
                add_compaction(
                    &home,
                    &main,
                    is_auto,
                    finish,
                    error,
                    completed,
                    base + 80,
                    layout,
                );
                say(&home, &main, "third", base + 200, layout);
                answer(&home, &main, "answer", base + 201, layout);
                let expected = format!("{turn1} | second: {turn2} | third: completed");
                assert_eq!(
                    read_turns(&home, &main, "first", layout, base),
                    expected,
                    "{last:?}, {name}, {layout:?}"
                );
            }
        }
    }

    // 2. `LastStep::Died` (`ended: None`, 2.x `time.completed` absent) and unended prior steps
    // with `finish: None`, `Some("stop")`, and `Some("tool-calls")` (matching `add_last_step`,
    // omitting 2.x's `time.completed` for `None`/`tool-calls`; `events.rs`'s `is_abandoned`
    // only inspects `completed_at`, while `Some("stop")` uses `V1End::Unrecorded` in `joins_run`).
    for (name, is_auto, s_finish, s_error, turn2) in [
        ("auto_failed", true, None, Some("APIError"), "failed"),
        (
            "auto_aborted",
            true,
            None,
            Some("MessageAbortedError"),
            "interrupted",
        ),
        ("asked_written", false, Some("stop"), None, "interrupted"),
        ("asked_failed", false, None, Some("APIError"), "failed"),
    ] {
        for layout in [Layout::V1, Layout::Imported] {
            let (home, main) = stepped_home(LastStep::Died, layout, time);
            say(&home, &main, "second", time + 70, layout);
            add_compaction(
                &home,
                &main,
                is_auto,
                s_finish,
                s_error,
                true,
                time + 80,
                layout,
            );
            say(&home, &main, "third", time + 200, layout);
            answer(&home, &main, "answer", time + 201, layout);
            let expected = format!("first: interrupted | second: {turn2} | third: completed");
            assert_eq!(
                read_turns(&home, &main, "first", layout, time),
                expected,
                "Died, {name}, {layout:?}"
            );
        }
    }
    for (finish, turn1) in [
        (None, "first: interrupted"),
        (Some("stop"), "first: completed"),
        (Some("tool-calls"), "first: interrupted"),
    ] {
        for (name, is_auto, s_finish, s_error, turn2) in [
            ("auto_failed", true, None, Some("APIError"), "failed"),
            (
                "auto_aborted",
                true,
                None,
                Some("MessageAbortedError"),
                "interrupted",
            ),
            ("asked_written", false, Some("stop"), None, "interrupted"),
            (
                "asked_failed",
                false,
                None,
                Some("APIError"),
                // For an unended `finish: "stop"` step, `open_turn_at_compaction` returns
                // `OpenTurn::Answered` when `parent` is `msg_compact`, so even a failed asked
                // compaction ends the Turn as `interrupted` in both layouts.
                if finish == Some("stop") {
                    "interrupted"
                } else {
                    "failed"
                },
            ),
        ] {
            for layout in [Layout::V1, Layout::Imported] {
                let (home, main) = empty_home(layout);
                say(&home, &main, "first", time, layout);
                let v1_step = json!({
                    "role": "assistant", "finish": finish,
                    "time": {"created": time + 1},
                });
                say_in_1x(&home, &main, "last", time + 1, &v1_step);
                if layout == Layout::Imported {
                    let v2_step = if finish == Some("stop") {
                        json!({
                            "finish": finish, "content": [],
                            "time": {"created": time + 1, "completed": time + 60},
                        })
                    } else {
                        json!({
                            "finish": finish, "content": [],
                            "time": {"created": time + 1},
                        })
                    };
                    add_to_2x(&home, &main, "last", "assistant", time + 1, &v2_step);
                }
                say(&home, &main, "second", time + 70, layout);
                add_compaction(
                    &home,
                    &main,
                    is_auto,
                    s_finish,
                    s_error,
                    true,
                    time + 80,
                    layout,
                );
                say(&home, &main, "third", time + 200, layout);
                answer(&home, &main, "answer", time + 201, layout);
                let expected = format!("{turn1} | second: {turn2} | third: completed");
                assert_eq!(
                    read_turns(&home, &main, "first", layout, time),
                    expected,
                    "unended {finish:?}, {name}, {layout:?}"
                );
            }
        }
    }

    // 3. Errored steps (`Failed`, `Aborted`, `CommandInterrupted`) with a prompt, report, or
    // subtask command dated `< step.ended` followed by a dropped `auto: true` compaction.
    for (last, turn1) in [
        (LastStep::Failed, "first: failed"),
        (LastStep::Aborted, "first: interrupted"),
        (LastStep::CommandInterrupted, "-: interrupted"),
    ] {
        for (wait, turn2_label) in [
            (Next::Prompt, "second"),
            (Next::Report, "-"),
            (Next::Command, "-"),
        ] {
            for layout in [Layout::V1, Layout::Imported] {
                let (home, main) = stepped_home(last, layout, time);
                match wait {
                    Next::Prompt => say(&home, &main, "second", time + 2, layout),
                    Next::Report => report(&home, &main, "report", time + 2, layout),
                    Next::Command => command_in_1x(&home, &main, "cmd", time + 2),
                }
                add_compaction(
                    &home,
                    &main,
                    true,
                    None,
                    Some("APIError"),
                    true,
                    time + 80,
                    layout,
                );
                say(&home, &main, "third", time + 200, layout);
                answer(&home, &main, "answer", time + 201, layout);
                let expected = format!("{turn1} | {turn2_label}: failed | third: completed");
                assert_eq!(
                    read_turns(&home, &main, "first", layout, time),
                    expected,
                    "{last:?}, {wait:?}, {layout:?}"
                );
            }
        }
    }

    // Control: `Failed` + `< step.ended` prompt + dropped `/compact` parented on `msg_compact`
    // stays `Body::Quiet` in both layouts (leaving `second` in Turn 1), whereas a kept summary
    // parented on `msg_second` starts a run for `second`.
    for (parent_on_prompt, expected) in [
        (false, "first second: failed | third: completed"),
        (
            true,
            "first: failed | second: interrupted | third: completed",
        ),
    ] {
        for layout in [Layout::V1, Layout::Imported] {
            let (home, main) = stepped_home(LastStep::Failed, layout, time);
            let compact_at = if parent_on_prompt {
                time + 2
            } else {
                time + 80
            };
            say(&home, &main, "second", time + 2, layout);
            send_part_in_1x(
                &home,
                &main,
                "compact",
                compact_at,
                &json!({"type": "compaction", "auto": false}),
            );
            let parent = if parent_on_prompt {
                "second"
            } else {
                "compact"
            };
            summarize_in_1x(
                &home,
                &main,
                ("summary", parent),
                time + 81,
                Some("stop"),
                None,
            );
            if layout == Layout::Imported {
                if parent_on_prompt {
                    add_kept_summary_to_2x(
                        &home,
                        &main,
                        "summary",
                        (time + 81, time + 82),
                        (Some("stop"), None),
                    );
                } else {
                    add_to_2x(
                        &home,
                        &main,
                        "compact",
                        "compaction",
                        compact_at,
                        &json!({"time": {"created": compact_at}}),
                    );
                }
            }
            say(&home, &main, "third", time + 200, layout);
            answer(&home, &main, "answer", time + 201, layout);
            assert_eq!(
                read_turns(&home, &main, "first", layout, time),
                expected,
                "failed during asked parent_on_prompt={parent_on_prompt}, {layout:?}"
            );
        }
    }
}

/// Later-run compactions after `TurnedDown`, `CutOff`, and `Unended` prior steps match 1.x across
/// in-step waiting messages, advanced `seen_at`, `summarized_overflow`, and quiet `/compact`
/// summaries (including an unended `finish: "stop"` step followed by a died `/compact` and a
/// second `/compact`).
#[test]
fn a_later_runs_compaction_matches_1x_after_turned_down_cut_off_and_unended_steps() {
    let time = now() - 1000;
    let read_turns = |home: &Home, main: &NativeSessionId, layout: Layout| {
        if layout == Layout::V1 {
            set_1x_updated(home, time);
        }
        turns_from(&check_session(&home.reader(), main), "first")
    };
    let rejected_home = |finish: &str, td_at: i64, step_end: i64, layout: Layout| {
        let (home, main) = empty_home(layout);
        say(&home, &main, "first", time, layout);
        let v1_step = json!({
            "role": "assistant", "finish": finish,
            "time": {"created": time + 1, "completed": step_end},
        });
        let v1_tool = json!({
            "type": "tool", "tool": "bash", "callID": "call_rejected",
            "state": {
                "status": "error", "input": {"command": "ls"}, "error": REJECTED,
                "time": {"start": time + 1, "end": td_at},
            },
        });
        say_in_1x(&home, &main, "last", time + 1, &v1_step);
        home.execute(&format!(
            "INSERT INTO part VALUES ('prt_last_0', 'msg_last', '{main}', {}, {}, '{v1_tool}')",
            time + 1,
            td_at,
        ));
        if layout == Layout::Imported {
            let v2_step = json!({
                "finish": finish,
                "time": {"created": time + 1, "completed": step_end + 10},
                "content": [{
                    "type": "tool", "id": "call_rejected", "name": "bash",
                    "state": {
                        "status": "error", "input": {"command": "ls"},
                        "error": {"type": "tool.execution", "message": REJECTED},
                    },
                    "time": {"created": time + 1, "completed": td_at},
                }],
            });
            add_to_2x(&home, &main, "last", "assistant", time + 1, &v2_step);
        }
        (home, main)
    };
    let cutoff_home = |step_end: i64, layout: Layout| {
        let (home, main) = empty_home(layout);
        say(&home, &main, "first", time, layout);
        let v1_step = json!({
            "role": "assistant",
            "time": {"created": time + 1, "completed": step_end},
        });
        say_in_1x(&home, &main, "last", time + 1, &v1_step);
        home.execute(&format!(
            "INSERT INTO part VALUES ('prt_last_0', 'msg_last', '{main}', {}, {}, \
             '{{\"type\":\"step-start\"}}')",
            time + 1,
            time + 1,
        ));
        if layout == Layout::Imported {
            let v2_step = json!({
                "content": [],
                "time": {"created": time + 1, "completed": step_end + 10},
            });
            add_to_2x(&home, &main, "last", "assistant", time + 1, &v2_step);
        }
        (home, main)
    };

    // 1. `TurnedDown` (`finish: "tool-calls"` and `"stop"`) with waiting message `< step.ended`,
    // both `>= turned_down_at` and `< turned_down_at`, followed by a dropped `auto: true` APIError.
    for finish in ["tool-calls", "stop"] {
        for (wait, at, expected) in [
            (
                Next::Prompt,
                time + 20,
                "first: interrupted | second: failed | third: completed",
            ),
            (
                Next::Prompt,
                time + 5,
                "first second: failed | third: completed",
            ),
            (Next::Report, time + 20, "first: failed | third: completed"),
            (Next::Report, time + 5, "first: failed | third: completed"),
            (
                Next::Command,
                time + 20,
                "first: interrupted | -: failed | third: completed",
            ),
            (Next::Command, time + 5, "first: failed | third: completed"),
        ] {
            for layout in [Layout::V1, Layout::Imported] {
                let (home, main) = rejected_home(finish, time + 10, time + 60, layout);
                match wait {
                    Next::Prompt => say(&home, &main, "second", at, layout),
                    Next::Report => report(&home, &main, "report", at, layout),
                    Next::Command => command_in_1x(&home, &main, "cmd", at),
                }
                send_part_in_1x(
                    &home,
                    &main,
                    "compact",
                    time + 80,
                    &json!({"type": "compaction", "auto": true}),
                );
                summarize_in_1x(
                    &home,
                    &main,
                    ("summary", "compact"),
                    time + 81,
                    None,
                    Some("APIError"),
                );
                say(&home, &main, "third", time + 200, layout);
                answer(&home, &main, "answer", time + 201, layout);
                assert_eq!(
                    read_turns(&home, &main, layout),
                    expected,
                    "TurnedDown({finish}), {wait:?}, at={at}, {layout:?}"
                );
            }
        }
    }

    // `TurnedDown` + `< step.ended` prompt + `/compact`: `parent_is_waiting == false` stays Quiet
    // (leaving a later `auto: true` APIError active), while `parent_is_waiting == true` (both kept
    // and dropped) starts a run matching 1.x.
    for (parent_on_prompt, s_finish, s_error, expected) in [
        (
            false,
            Some("stop"),
            None,
            "first second: interrupted | third: completed",
        ),
        (
            false,
            None,
            Some("APIError"),
            "first second: interrupted | third: completed",
        ),
        (
            true,
            Some("stop"),
            None,
            "first second: interrupted | third: completed",
        ),
        (
            true,
            None,
            Some("APIError"),
            "first: interrupted | second: failed | third: completed",
        ),
    ] {
        for layout in [Layout::V1, Layout::Imported] {
            let (home, main) = rejected_home("tool-calls", time + 10, time + 60, layout);
            let compact_at = if parent_on_prompt {
                time + 15
            } else {
                time + 80
            };
            say(&home, &main, "second", time + 20, layout);
            send_part_in_1x(
                &home,
                &main,
                "compact",
                compact_at,
                &json!({"type": "compaction", "auto": false}),
            );
            let parent = if parent_on_prompt {
                "second"
            } else {
                "compact"
            };
            summarize_in_1x(
                &home,
                &main,
                ("summary", parent),
                time + 81,
                s_finish,
                s_error,
            );
            if layout == Layout::Imported {
                if parent_on_prompt {
                    add_kept_summary_to_2x(
                        &home,
                        &main,
                        "summary",
                        (time + 81, time + 82),
                        (s_finish, s_error),
                    );
                } else if s_error.is_none() {
                    add_to_2x(
                        &home,
                        &main,
                        "compact",
                        "compaction",
                        compact_at,
                        &json!({"time": {"created": compact_at}}),
                    );
                }
            }
            say(&home, &main, "third", time + 200, layout);
            answer(&home, &main, "answer", time + 201, layout);
            assert_eq!(
                read_turns(&home, &main, layout),
                expected,
                "TurnedDown asked parent_on_prompt={parent_on_prompt}, {s_error:?}, {layout:?}"
            );
            if !parent_on_prompt {
                // `parent_is_waiting == false` stayed Quiet, leaving a later `auto: true` APIError
                // active in both layouts.
                send_part_in_1x(
                    &home,
                    &main,
                    "compact2",
                    time + 90,
                    &json!({"type": "compaction", "auto": true}),
                );
                summarize_in_1x(
                    &home,
                    &main,
                    ("summary2", "compact2"),
                    time + 91,
                    None,
                    Some("APIError"),
                );
                assert_eq!(
                    read_turns(&home, &main, layout),
                    "first: interrupted | second: failed | third: completed",
                    "TurnedDown quiet asked + auto, {s_error:?}, {layout:?}"
                );
            }
        }
    }
    // Dropped `/compact` on a waiting message (prompt text + compaction part) after `TurnedDown`:
    for layout in [Layout::V1, Layout::Imported] {
        let (home, main) = rejected_home("tool-calls", time + 10, time + 60, layout);
        say(&home, &main, "second", time + 20, layout);
        home.execute(&format!(
            "INSERT INTO part VALUES ('prt_second_compact', 'msg_second', '{main}', {}, {}, \
             '{{\"type\":\"compaction\",\"auto\":false}}')",
            time + 20,
            time + 20,
        ));
        summarize_in_1x(
            &home,
            &main,
            ("summary", "second"),
            time + 81,
            None,
            Some("APIError"),
        );
        say(&home, &main, "third", time + 200, layout);
        answer(&home, &main, "answer", time + 201, layout);
        assert_eq!(
            read_turns(&home, &main, layout),
            "first: interrupted | second: failed | third: completed",
            "TurnedDown dropped asked on waiting parent, {layout:?}"
        );
    }

    // 2a. `CutOff` with waiting message `< step.ended`: dropped `auto: true, overflow: false`
    // APIError, and dropped `/compact` asked `< step.ended` vs `>= step.ended`.
    for (wait, expected) in [
        (Next::Prompt, "first second: failed | third: completed"),
        (Next::Report, "first: failed | third: completed"),
        (Next::Command, "first: failed | third: completed"),
    ] {
        for layout in [Layout::V1, Layout::Imported] {
            let (home, main) = cutoff_home(time + 60, layout);
            match wait {
                Next::Prompt => say(&home, &main, "second", time + 2, layout),
                Next::Report => report(&home, &main, "report", time + 2, layout),
                Next::Command => command_in_1x(&home, &main, "cmd", time + 2),
            }
            send_part_in_1x(
                &home,
                &main,
                "compact",
                time + 80,
                &json!({"type": "compaction", "auto": true}),
            );
            summarize_in_1x(
                &home,
                &main,
                ("summary", "compact"),
                time + 81,
                None,
                Some("APIError"),
            );
            say(&home, &main, "third", time + 200, layout);
            answer(&home, &main, "answer", time + 201, layout);
            assert_eq!(
                read_turns(&home, &main, layout),
                expected,
                "CutOff during auto, {wait:?}, {layout:?}"
            );
        }
    }
    for (asked_at, expected) in [
        (time + 5, "first second: failed | third: completed"),
        (time + 80, "first second: interrupted | third: completed"),
    ] {
        for layout in [Layout::V1, Layout::Imported] {
            let (home, main) = cutoff_home(time + 60, layout);
            say(&home, &main, "second", time + 2, layout);
            send_part_in_1x(
                &home,
                &main,
                "compact",
                asked_at,
                &json!({"type": "compaction", "auto": false}),
            );
            summarize_in_1x(
                &home,
                &main,
                ("summary", "compact"),
                time + 81,
                None,
                Some("APIError"),
            );
            say(&home, &main, "third", time + 200, layout);
            answer(&home, &main, "answer", time + 201, layout);
            assert_eq!(
                read_turns(&home, &main, layout),
                expected,
                "CutOff during asked at={asked_at}, {layout:?}"
            );
        }
    }

    // 2b. `CutOff` + dropped written `auto: true, overflow: false` summary advancing `seen_at`
    // (`time + 5..time + 10`) + `second` at `time + 7` (`step.ended <= sent < seen_at`), followed
    // by dropped `auto: true` APIError, dropped `/compact` asked `< seen_at`, or dropped/kept
    // `/compact` asked `>= seen_at`.
    for (case, is_auto, asked_at, kept_summary, expected) in [
        (
            "auto_failed",
            true,
            time + 11,
            false,
            "first: interrupted | second: failed | third: completed",
        ),
        (
            "asked_before_seen_failed",
            false,
            time + 8,
            false,
            "first: interrupted | second: failed | third: completed",
        ),
        (
            "asked_after_seen_dropped",
            false,
            time + 11,
            false,
            "first: interrupted | second third: completed",
        ),
        (
            "asked_after_seen_kept",
            false,
            time + 11,
            true,
            "first: interrupted | second third: completed",
        ),
    ] {
        for layout in [Layout::V1, Layout::Imported] {
            let (home, main) = cutoff_home(time + 5, layout);
            send_part_in_1x(
                &home,
                &main,
                "written_req",
                time + 5,
                &json!({"type": "compaction", "auto": true}),
            );
            add_1x_summary_row(
                &home,
                &main,
                "written_sum",
                Some("written_req"),
                (time + 6, Some(time + 10), time + 10),
                (Some("stop"), None),
                &[],
            );
            if layout == Layout::Imported {
                add_to_2x(
                    &home,
                    &main,
                    "written_req",
                    "compaction",
                    time + 5,
                    &json!({"time": {"created": time + 5}}),
                );
            }
            say(&home, &main, "second", time + 7, layout);
            send_part_in_1x(
                &home,
                &main,
                "compact2",
                asked_at,
                &json!({"type": "compaction", "auto": is_auto}),
            );
            let parent = if kept_summary {
                add_synthetic_to_1x(&home, &main, "cont", asked_at + 1, "Continue");
                if layout == Layout::Imported {
                    add_synthetic_to_2x(&home, &main, "cont", asked_at + 1, "Continue");
                }
                "cont"
            } else {
                "compact2"
            };
            summarize_in_1x(
                &home,
                &main,
                ("summary2", parent),
                time + 13,
                None,
                Some("APIError"),
            );
            if layout == Layout::Imported && kept_summary {
                add_kept_summary_to_2x(
                    &home,
                    &main,
                    "summary2",
                    (time + 13, time + 14),
                    (None, Some("APIError")),
                );
            }
            say(&home, &main, "third", time + 200, layout);
            answer(&home, &main, "answer", time + 201, layout);
            assert_eq!(
                read_turns(&home, &main, layout),
                expected,
                "CutOff advanced seen, {case}, {layout:?}"
            );
        }
    }
    // `CutOff` + `< step.ended` prompt + dropped written `auto: true` summary advancing `seen_at`
    // to `time + 10` + dropped `/compact` asked at `time + 8` (`step.ended <= asked < seen_at`).
    for layout in [Layout::V1, Layout::Imported] {
        let (home, main) = cutoff_home(time + 5, layout);
        say(&home, &main, "second", time + 2, layout);
        send_part_in_1x(
            &home,
            &main,
            "written_req",
            time + 3,
            &json!({"type": "compaction", "auto": true}),
        );
        add_1x_summary_row(
            &home,
            &main,
            "written_sum",
            Some("written_req"),
            (time + 4, Some(time + 10), time + 10),
            (Some("stop"), None),
            &[],
        );
        if layout == Layout::Imported {
            add_to_2x(
                &home,
                &main,
                "written_req",
                "compaction",
                time + 3,
                &json!({"time": {"created": time + 3}}),
            );
        }
        send_part_in_1x(
            &home,
            &main,
            "compact2",
            time + 8,
            &json!({"type": "compaction", "auto": false}),
        );
        summarize_in_1x(
            &home,
            &main,
            ("summary2", "compact2"),
            time + 12,
            None,
            Some("APIError"),
        );
        say(&home, &main, "third", time + 200, layout);
        answer(&home, &main, "answer", time + 201, layout);
        assert_eq!(
            read_turns(&home, &main, layout),
            "first second: failed | third: completed",
            "CutOff during prompt + advanced seen + asked, {layout:?}"
        );
    }

    // 2c. `CutOff` + written `overflow: true` compaction (`summarized_overflow = true`) +
    // `replayed` prompt (or synthetic `Continue`) + dropped `auto: true, overflow: false` APIError.
    for (with_replay, expected) in [
        (true, "first replayed: failed | next: completed"),
        (false, "first: failed | next: completed"),
    ] {
        for layout in [Layout::V1, Layout::Imported] {
            let (home, main) = cutoff_home(time + 5, layout);
            send_part_in_1x(
                &home,
                &main,
                "overflow_req",
                time + 5,
                &json!({"type": "compaction", "auto": true, "overflow": true}),
            );
            add_1x_summary_row(
                &home,
                &main,
                "overflow_sum",
                Some("overflow_req"),
                (time + 6, Some(time + 10), time + 10),
                (Some("stop"), None),
                &[],
            );
            if layout == Layout::Imported {
                add_to_2x(
                    &home,
                    &main,
                    "overflow_req",
                    "compaction",
                    time + 5,
                    &json!({"time": {"created": time + 5}}),
                );
            }
            continue_after_auto_compaction(&home, &main, with_replay, time + 11, layout);
            send_part_in_1x(
                &home,
                &main,
                "auto_req",
                time + 12,
                &json!({"type": "compaction", "auto": true}),
            );
            summarize_in_1x(
                &home,
                &main,
                ("auto_sum", "auto_req"),
                time + 13,
                None,
                Some("APIError"),
            );
            say(&home, &main, "next", time + 200, layout);
            answer(&home, &main, "answer", time + 201, layout);
            assert_eq!(
                read_turns(&home, &main, layout),
                expected,
                "CutOff summarized_overflow + auto, with_replay={with_replay}, {layout:?}"
            );
        }
    }

    // 3. `Unended` `finish: "stop"` + `second` + died `/compact` (returns `Body::Quiet`) + second
    // `/compact` (written) or dropped `auto: true` APIError.
    for (second_is_auto, expected) in [
        (
            false,
            "first: completed | second: interrupted | third: completed",
        ),
        (true, "first: completed | second: failed | third: completed"),
    ] {
        for layout in [Layout::V1, Layout::Imported] {
            let (home, main) = empty_home(layout);
            say(&home, &main, "first", time, layout);
            let v1_step = json!({
                "role": "assistant", "finish": "stop",
                "time": {"created": time + 1},
            });
            say_in_1x(&home, &main, "last", time + 1, &v1_step);
            if layout == Layout::Imported {
                let v2_step = json!({
                    "finish": "stop", "content": [],
                    "time": {"created": time + 1, "completed": time + 60},
                });
                add_to_2x(&home, &main, "last", "assistant", time + 1, &v2_step);
            }
            say(&home, &main, "second", time + 70, layout);
            send_part_in_1x(
                &home,
                &main,
                "compact1",
                time + 80,
                &json!({"type": "compaction", "auto": false}),
            );
            // Died during first `/compact` (`ended: None`).
            add_1x_summary_row(
                &home,
                &main,
                "summary1",
                Some("compact1"),
                (time + 81, None, time + 81),
                (None, None),
                &[],
            );
            send_part_in_1x(
                &home,
                &main,
                "compact2",
                time + 90,
                &json!({"type": "compaction", "auto": second_is_auto}),
            );
            let (s_finish, s_error) = if second_is_auto {
                (None, Some("APIError"))
            } else {
                (Some("stop"), None)
            };
            summarize_in_1x(
                &home,
                &main,
                ("summary2", "compact2"),
                time + 91,
                s_finish,
                s_error,
            );
            if layout == Layout::Imported && s_error.is_none() {
                add_to_2x(
                    &home,
                    &main,
                    "compact2",
                    "compaction",
                    time + 90,
                    &json!({"time": {"created": time + 90}}),
                );
            }
            say(&home, &main, "third", time + 200, layout);
            answer(&home, &main, "answer", time + 201, layout);
            assert_eq!(
                read_turns(&home, &main, layout),
                expected,
                "Unended stop + died compact + second_is_auto={second_is_auto}, {layout:?}"
            );
        }
    }

    // Unended step with `has_error` + `second` + quiet `/compact` (`parent: compact1`, returns
    // `Body::Quiet`) must not prematurely end the run before a subsequent `auto: true` APIError;
    // when `parent` is `second` (`parent_is_waiting == true`), it does end Turn 2.
    for layout in [Layout::V1, Layout::Imported] {
        let (home, main) = empty_home(layout);
        say(&home, &main, "first", time, layout);
        let v1_step = json!({
            "role": "assistant",
            "error": {"name": "APIError", "data": {"message": "Overloaded"}},
            "time": {"created": time + 1},
        });
        say_in_1x(&home, &main, "last", time + 1, &v1_step);
        if layout == Layout::Imported {
            let v2_step = json!({
                "error": {"type": "provider.error", "message": "Overloaded"},
                "content": [],
                "time": {"created": time + 1, "completed": time + 60},
            });
            add_to_2x(&home, &main, "last", "assistant", time + 1, &v2_step);
        }
        say(&home, &main, "second", time + 70, layout);
        send_part_in_1x(
            &home,
            &main,
            "compact1",
            time + 80,
            &json!({"type": "compaction", "auto": false}),
        );
        summarize_in_1x(
            &home,
            &main,
            ("summary1", "compact1"),
            time + 81,
            Some("stop"),
            None,
        );
        if layout == Layout::Imported {
            add_to_2x(
                &home,
                &main,
                "compact1",
                "compaction",
                time + 80,
                &json!({"time": {"created": time + 80}}),
            );
        }
        send_part_in_1x(
            &home,
            &main,
            "compact2",
            time + 90,
            &json!({"type": "compaction", "auto": true}),
        );
        summarize_in_1x(
            &home,
            &main,
            ("summary2", "compact2"),
            time + 91,
            None,
            Some("APIError"),
        );
        say(&home, &main, "third", time + 200, layout);
        answer(&home, &main, "answer", time + 201, layout);
        assert_eq!(
            read_turns(&home, &main, layout),
            "first: failed | second: failed | third: completed",
            "Unended errored + quiet compact + auto, {layout:?}"
        );

        // With `parent_is_waiting == true`, the asked compaction DOES end Turn 2.
        let (home, main) = empty_home(layout);
        say(&home, &main, "first", time, layout);
        say_in_1x(&home, &main, "last", time + 1, &v1_step);
        if layout == Layout::Imported {
            let v2_step = json!({
                "error": {"type": "provider.error", "message": "Overloaded"},
                "content": [],
                "time": {"created": time + 1, "completed": time + 60},
            });
            add_to_2x(&home, &main, "last", "assistant", time + 1, &v2_step);
        }
        say(&home, &main, "second", time + 70, layout);
        send_part_in_1x(
            &home,
            &main,
            "compact1",
            time + 69,
            &json!({"type": "compaction", "auto": false}),
        );
        summarize_in_1x(
            &home,
            &main,
            ("summary1", "second"),
            time + 81,
            Some("stop"),
            None,
        );
        if layout == Layout::Imported {
            add_kept_summary_to_2x(
                &home,
                &main,
                "summary1",
                (time + 81, time + 82),
                (Some("stop"), None),
            );
        }
        say(&home, &main, "third", time + 200, layout);
        answer(&home, &main, "answer", time + 201, layout);
        assert_eq!(
            read_turns(&home, &main, layout),
            "first: failed | second: interrupted | third: completed",
            "Unended errored + asked on waiting parent, {layout:?}"
        );
    }

    // Unended step with a turned-down call (with 2.x `time.completed` populated as 2.6.7 import
    // does): quiet `/compact` (`parent: compact1`) must not prematurely end the run before a
    // subsequent `auto: true` APIError.
    {
        let layout = Layout::Imported;
        let (home, main) = empty_home(layout);
        say(&home, &main, "first", time, layout);
        let v1_step = json!({
            "role": "assistant", "finish": "tool-calls",
            "time": {"created": time + 1},
        });
        let v1_tool = json!({
            "type": "tool", "tool": "bash", "callID": "call_rejected",
            "state": {
                "status": "error", "input": {"command": "ls"}, "error": REJECTED,
                "time": {"start": time + 1, "end": time + 2},
            },
        });
        say_in_1x(&home, &main, "last", time + 1, &v1_step);
        home.execute(&format!(
            "INSERT INTO part VALUES ('prt_last_0', 'msg_last', '{main}', {}, {}, '{v1_tool}')",
            time + 1,
            time + 2,
        ));
        let v2_step = json!({
            "finish": "tool-calls",
            "time": {"created": time + 1, "completed": time + 60},
            "content": [{
                "type": "tool", "id": "call_rejected", "name": "bash",
                "state": {
                    "status": "error", "input": {"command": "ls"},
                    "error": {"type": "tool.execution", "message": REJECTED},
                },
                "time": {"created": time + 1, "completed": time + 2},
            }],
        });
        add_to_2x(&home, &main, "last", "assistant", time + 1, &v2_step);
        say(&home, &main, "second", time + 70, layout);
        send_part_in_1x(
            &home,
            &main,
            "compact1",
            time + 80,
            &json!({"type": "compaction", "auto": false}),
        );
        summarize_in_1x(
            &home,
            &main,
            ("summary1", "compact1"),
            time + 81,
            Some("stop"),
            None,
        );
        add_to_2x(
            &home,
            &main,
            "compact1",
            "compaction",
            time + 80,
            &json!({"time": {"created": time + 80}}),
        );
        send_part_in_1x(
            &home,
            &main,
            "compact2",
            time + 90,
            &json!({"type": "compaction", "auto": true}),
        );
        summarize_in_1x(
            &home,
            &main,
            ("summary2", "compact2"),
            time + 91,
            None,
            Some("APIError"),
        );
        say(&home, &main, "third", time + 200, layout);
        answer(&home, &main, "answer", time + 201, layout);
        assert_eq!(
            read_turns(&home, &main, layout),
            "first: interrupted | second: failed | third: completed",
            "Unended turned-down + quiet compact + auto, Imported"
        );
    }
}

/// Restored/kept unwritten compaction summaries (which decode as `Body::Assistant`) keep
/// `V1RunTracker` in sync with `open_turn_at_compaction` across all four unwritten summary kinds
/// (`EndedRun`, `CutOff`, `Unended(NonAnswer)`, `Unended(EndedRun)`) when further compactions
/// follow.
#[test]
fn unwritten_compaction_summaries_and_stopped_steps_keep_subsequent_compactions_in_sync_with_1x() {
    let time = now() - 1000;
    let day = 24 * 60 * 60 * 1000;
    let read_turns = |home: &Home, main: &NativeSessionId, layout: Layout, updated_at: i64| {
        if layout == Layout::V1 {
            home.execute(&format!("UPDATE session SET time_updated = {updated_at}"));
        }
        let events = check_session(&home.reader(), main);
        assert!(
            layout == Layout::V1 || !texts(&events).iter().any(|t| t.starts_with("summary")),
            "summary text leaked in {layout:?}"
        );
        turns_from(&events, "first")
    };
    let turn_errors =
        |home: &Home, main: &NativeSessionId, layout: Layout, updated_at: i64| -> Vec<String> {
            if layout == Layout::V1 {
                home.execute(&format!("UPDATE session SET time_updated = {updated_at}"));
            }
            check_session(&home.reader(), main)
                .into_iter()
                .filter_map(|SessionEvent { event, .. }| match event.kind {
                    EventKind::TurnFinished {
                        outcome: TurnOutcome::Failed { error },
                    } => Some(error),
                    _ => None,
                })
                .collect()
        };

    let finish_with_quiet_compact_and_auto =
        |home: &Home, main: &NativeSessionId, base: i64, layout: Layout| {
            send_part_in_1x(
                home,
                main,
                "compact2",
                base + 80,
                &json!({"type": "compaction", "auto": false}),
            );
            summarize_in_1x(
                home,
                main,
                ("summary2", "compact2"),
                base + 81,
                Some("stop"),
                None,
            );
            if layout == Layout::Imported {
                add_to_2x(
                    home,
                    main,
                    "compact2",
                    "compaction",
                    base + 80,
                    &json!({"time": {"created": base + 80}}),
                );
            }
            send_part_in_1x(
                home,
                main,
                "compact3",
                base + 90,
                &json!({"type": "compaction", "auto": true}),
            );
            summarize_in_1x(
                home,
                main,
                ("summary3", "compact3"),
                base + 91,
                None,
                Some("APIError"),
            );
            say(home, main, "third", base + 200, layout);
            answer(home, main, "ans3", base + 201, layout);
        };
    let add_tool_step = |home: &Home,
                         main: &NativeSessionId,
                         base: i64,
                         ended: i64,
                         layout: Layout| {
        let v1_step = json!({
            "role": "assistant", "finish": "tool-calls",
            "time": {"created": base + 1, "completed": ended},
        });
        say_in_1x(home, main, "last", base + 1, &v1_step);
        if layout == Layout::Imported {
            add_to_2x(
                home,
                main,
                "last",
                "assistant",
                base + 1,
                &json!({"finish": "tool-calls", "content": [], "time": {"created": base + 1, "completed": ended}}),
            );
        }
    };

    // (a1) Unwritten failed/aborted summaries (`EndedRun`) in `AskedClassification::Unanswered`
    // (`auto: false`) and `auto_requests` later-run (`auto: true`): a prompt before `summary1.ended`
    // + quiet `/compact` (`parent: compact2`) must leave a trailing `auto: true` APIError active.
    for is_auto in [true, false] {
        for (err_name, turn2_outcome) in [
            ("APIError", "failed"),
            ("MessageAbortedError", "interrupted"),
        ] {
            for layout in [Layout::V1, Layout::Imported] {
                let (home, main) = empty_home(layout);
                say(&home, &main, "first", time, layout);
                answer(&home, &main, "ans1", time + 1, layout);
                say(&home, &main, "second", time + 10, layout);
                send_part_in_1x(
                    &home,
                    &main,
                    "compact1",
                    time + 20,
                    &json!({"type": "compaction", "auto": is_auto}),
                );
                add_1x_summary_row(
                    &home,
                    &main,
                    "summary1",
                    Some("compact1"),
                    (time + 21, Some(time + 60), time + 60),
                    (None, Some(err_name)),
                    &[],
                );
                say(&home, &main, "second2", time + 30, layout);
                finish_with_quiet_compact_and_auto(&home, &main, time, layout);
                let expected = format!(
                    "first: completed | second: {turn2_outcome} | second2: failed | third: completed"
                );
                assert_eq!(
                    read_turns(&home, &main, layout, time),
                    expected,
                    "(a1) is_auto={is_auto}, {err_name}, {layout:?}"
                );
                assert!(
                    turn_errors(&home, &main, layout, time).contains(&"Overloaded".to_owned()),
                    "(a1) error preserved: is_auto={is_auto}, {err_name}, {layout:?}"
                );
            }
        }
    }

    // (a2) Ended unwritten `auto: true` summaries after `ToolCalls` (`overflow: false`) or
    // `CutOff` (`overflow: true`), plus a non-matching `auto: true` after `EndedRun`.
    for (case, finish, step_err, overflow) in [
        ("tool_calls", Some("tool-calls"), None, false),
        ("cutoff_overflow", None, None, true),
        ("non_matching_ended_run", None, Some("APIError"), false),
    ] {
        for layout in [Layout::V1, Layout::Imported] {
            let (home, main) = empty_home(layout);
            say(&home, &main, "first", time, layout);
            let step_end = if step_err.is_some() {
                time + 60
            } else {
                time + 5
            };
            let v1_err = step_err.map(|n| json!({"name": n, "data": {"message": "Overloaded"}}));
            let v1_step = json!({
                "role": "assistant", "finish": finish, "error": v1_err,
                "time": {"created": time + 1, "completed": step_end},
            });
            say_in_1x(&home, &main, "last", time + 1, &v1_step);
            home.execute(&format!(
                "INSERT INTO part VALUES ('prt_last_0', 'msg_last', '{main}', {}, {}, \
                 '{{\"type\":\"step-start\"}}')",
                time + 1,
                time + 1,
            ));
            if layout == Layout::Imported {
                let v2_step = json!({
                    "finish": finish, "error": v2_error_json(step_err),
                    "content": [],
                    "time": {"created": time + 1, "completed": step_end + 5},
                });
                add_to_2x(&home, &main, "last", "assistant", time + 1, &v2_step);
            }
            send_part_in_1x(
                &home,
                &main,
                "compact1",
                time + 10,
                &json!({"type": "compaction", "auto": true, "overflow": overflow}),
            );
            add_1x_summary_row(
                &home,
                &main,
                "summary1",
                Some("compact1"),
                (time + 11, Some(time + 60), time + 60),
                (None, Some("APIError")),
                &[],
            );
            say(&home, &main, "second2", time + 30, layout);
            finish_with_quiet_compact_and_auto(&home, &main, time, layout);
            assert_eq!(
                read_turns(&home, &main, layout, time),
                "first: failed | second2: failed | third: completed",
                "(a2) {case}, {layout:?}"
            );
        }
    }

    // (a3) `restores_answer_summary`, `record_precomputed` (dropped & kept), and kept redone
    // `auto: true` (`else` branch) unwritten summaries: each updates tracker as `AfterStep` so a
    // `< summary.ended` prompt + quiet `/compact` keeps a trailing `auto: true` APIError active.
    for case in [
        "answer_auto",
        "tool_asked_dropped",
        "tool_asked_kept",
        "kept_redone_auto",
    ] {
        for layout in [Layout::V1, Layout::Imported] {
            let (home, main) = empty_home(layout);
            say(&home, &main, "first", time, layout);
            match case {
                "answer_auto" => {
                    answer(&home, &main, "ans1", time + 1, layout);
                    send_part_in_1x(
                        &home,
                        &main,
                        "compact1",
                        time + 10,
                        &json!({"type": "compaction", "auto": true}),
                    );
                    add_1x_summary_row(
                        &home,
                        &main,
                        "summary1",
                        Some("compact1"),
                        (time + 11, Some(time + 60), time + 60),
                        (None, Some("APIError")),
                        &[],
                    );
                }
                "tool_asked_dropped" | "tool_asked_kept" => {
                    add_tool_step(&home, &main, time, time + 10, layout);
                    send_part_in_1x(
                        &home,
                        &main,
                        "compact1",
                        time + 5,
                        &json!({"type": "compaction", "auto": false}),
                    );
                    let parent = if case == "tool_asked_kept" {
                        add_synthetic_to_1x(&home, &main, "cont1", time + 6, "Continue");
                        if layout == Layout::Imported {
                            add_synthetic_to_2x(&home, &main, "cont1", time + 6, "Continue");
                        }
                        "cont1"
                    } else {
                        "compact1"
                    };
                    add_1x_summary_row(
                        &home,
                        &main,
                        "summary1",
                        Some(parent),
                        (time + 11, Some(time + 60), time + 60),
                        (None, Some("APIError")),
                        &[],
                    );
                    if layout == Layout::Imported && case == "tool_asked_kept" {
                        add_kept_summary_to_2x(
                            &home,
                            &main,
                            "summary1",
                            (time + 11, time + 60),
                            (None, Some("APIError")),
                        );
                    }
                }
                "kept_redone_auto" => {
                    answer(&home, &main, "ans1", time + 1, layout);
                    send_part_in_1x(
                        &home,
                        &main,
                        "compact0",
                        time + 6,
                        &json!({"type": "compaction", "auto": true}),
                    );
                    summarize_in_1x(
                        &home,
                        &main,
                        ("summary0", "compact0"),
                        time + 7,
                        None,
                        Some("APIError"),
                    );
                    say(&home, &main, "second", time + 10, layout);
                    add_1x_summary_row(
                        &home,
                        &main,
                        "summary1",
                        Some("second"),
                        (time + 11, Some(time + 60), time + 60),
                        (None, Some("APIError")),
                        &[],
                    );
                    if layout == Layout::Imported {
                        add_kept_summary_to_2x(
                            &home,
                            &main,
                            "summary1",
                            (time + 11, time + 60),
                            (None, Some("APIError")),
                        );
                    }
                }
                _ => unreachable!(),
            }
            say(&home, &main, "second2", time + 30, layout);
            finish_with_quiet_compact_and_auto(&home, &main, time, layout);
            let expected = if case == "kept_redone_auto" {
                "first: failed | second: failed | second2: failed | third: completed"
            } else {
                "first: failed | second2: failed | third: completed"
            };
            assert_eq!(
                read_turns(&home, &main, layout, time),
                expected,
                "(a3) {case}, {layout:?}"
            );
        }
    }

    // (b) Cut-off (`CutOff`) unwritten summary (`auto: true`, `auto: false`, and after `ToolCalls`)
    // followed by a dropped written `auto: true` summary advancing `seen_at`:
    // both the `second2(t+30)` + `compact2(t+40)` (`Quiet`) and `second2(t+22)` + `compact2(t+32)`
    // (active `APIError`) timings match 1.x.
    for is_auto in [true, false] {
        for (case, second2_at, compact2_at, expected) in [
            (
                "after_seen_quiet",
                time + 30,
                time + 40,
                "first: completed | second: interrupted | second2 third: completed",
            ),
            (
                "before_seen_active",
                time + 22,
                time + 32,
                "first: completed | second second2: failed | third: completed",
            ),
        ] {
            for layout in [Layout::V1, Layout::Imported] {
                let (home, main) = empty_home(layout);
                say(&home, &main, "first", time, layout);
                answer(&home, &main, "ans1", time + 1, layout);
                say(&home, &main, "second", time + 10, layout);
                send_part_in_1x(
                    &home,
                    &main,
                    "compact1",
                    time + 20,
                    &json!({"type": "compaction", "auto": is_auto}),
                );
                add_1x_summary_row(
                    &home,
                    &main,
                    "summary1",
                    Some("compact1"),
                    (time + 21, Some(time + 25), time + 25),
                    (None, None),
                    &[],
                );
                if second2_at < time + 25 {
                    say(&home, &main, "second2", second2_at, layout);
                }
                send_part_in_1x(
                    &home,
                    &main,
                    "written_req",
                    time + 25,
                    &json!({"type": "compaction", "auto": true}),
                );
                add_1x_summary_row(
                    &home,
                    &main,
                    "written_sum",
                    Some("written_req"),
                    (time + 26, Some(time + 35), time + 35),
                    (Some("stop"), None),
                    &[],
                );
                if layout == Layout::Imported {
                    add_to_2x(
                        &home,
                        &main,
                        "written_req",
                        "compaction",
                        time + 25,
                        &json!({"time": {"created": time + 25}}),
                    );
                }
                if second2_at >= time + 25 {
                    say(&home, &main, "second2", second2_at, layout);
                }
                send_part_in_1x(
                    &home,
                    &main,
                    "compact2",
                    compact2_at,
                    &json!({"type": "compaction", "auto": false}),
                );
                summarize_in_1x(
                    &home,
                    &main,
                    ("summary2", "compact2"),
                    time + 41,
                    None,
                    Some("APIError"),
                );
                say(&home, &main, "third", time + 200, layout);
                answer(&home, &main, "ans3", time + 201, layout);
                assert_eq!(
                    read_turns(&home, &main, layout, time),
                    expected,
                    "(b) is_auto={is_auto}, {case}, {layout:?}"
                );
            }
        }
    }
    // Dropped cut-off `auto: true` summary after `ToolCalls` + written summary advancing
    // `seen_at` -> `compact2` stays `Body::Quiet`.
    for layout in [Layout::V1, Layout::Imported] {
        let (home, main) = empty_home(layout);
        say(&home, &main, "first", time, layout);
        add_tool_step(&home, &main, time, time + 5, layout);
        send_part_in_1x(
            &home,
            &main,
            "compact1",
            time + 10,
            &json!({"type": "compaction", "auto": true}),
        );
        add_1x_summary_row(
            &home,
            &main,
            "summary1",
            Some("compact1"),
            (time + 11, Some(time + 25), time + 25),
            (None, None),
            &[],
        );
        send_part_in_1x(
            &home,
            &main,
            "written_req",
            time + 25,
            &json!({"type": "compaction", "auto": true}),
        );
        add_1x_summary_row(
            &home,
            &main,
            "written_sum",
            Some("written_req"),
            (time + 26, Some(time + 35), time + 35),
            (Some("stop"), None),
            &[],
        );
        if layout == Layout::Imported {
            add_to_2x(
                &home,
                &main,
                "written_req",
                "compaction",
                time + 25,
                &json!({"time": {"created": time + 25}}),
            );
        }
        say(&home, &main, "second2", time + 30, layout);
        send_part_in_1x(
            &home,
            &main,
            "compact2",
            time + 40,
            &json!({"type": "compaction", "auto": false}),
        );
        summarize_in_1x(
            &home,
            &main,
            ("summary2", "compact2"),
            time + 41,
            None,
            Some("APIError"),
        );
        say(&home, &main, "third", time + 200, layout);
        answer(&home, &main, "ans3", time + 201, layout);
        assert_eq!(
            read_turns(&home, &main, layout, time),
            "first: interrupted | second2 third: completed",
            "(b) mutated ToolCalls -> CutOff advanced seen, {layout:?}"
        );
    }

    // (c) Unended `Died` (`Unended(NonAnswer)`) unwritten summary (`ended: None, updated: t+60`)
    // across `auto: true`, `auto: false`, and `!overflow && target.kind == StepKind::ToolCalls`:
    // a waiting message at `t+30 < t+60` + quiet `/compact(t+80 >= t+60)` leaves a trailing
    // `auto: true` APIError active with `"Overloaded"` preserved.
    let old = now() - day;
    for case in ["later_auto", "later_asked", "tool_calls_unended_auto"] {
        for wait_kind in [Next::Report, Next::Prompt] {
            for layout in [Layout::V1, Layout::Imported] {
                let (home, main) = empty_home(layout);
                say(&home, &main, "first", old, layout);
                if case == "tool_calls_unended_auto" {
                    add_tool_step(&home, &main, old, old + 5, layout);
                } else {
                    answer(&home, &main, "ans1", old + 1, layout);
                    say(&home, &main, "second", old + 10, layout);
                }
                send_part_in_1x(
                    &home,
                    &main,
                    "compact1",
                    old + 20,
                    &json!({"type": "compaction", "auto": case != "later_asked"}),
                );
                add_1x_summary_row(
                    &home,
                    &main,
                    "summary1",
                    Some("compact1"),
                    (old + 21, None, old + 60),
                    (None, None),
                    &[],
                );
                match wait_kind {
                    Next::Report => report(&home, &main, "rep", old + 30, layout),
                    Next::Prompt => {
                        say(&home, &main, "second2", old + 30, layout);
                        // Keep `second2.updated >= summary1.updated` so 1.x's `last_written`
                        // doesn't fold `second2` into Turn 2 while still exercising
                        // `open_turn_at_compaction`'s `sent < updated` guard.
                        home.execute(&format!(
                            "UPDATE message SET time_updated = {} WHERE id = 'msg_second2'",
                            old + 60
                        ));
                    }
                    Next::Command => unreachable!(),
                }
                finish_with_quiet_compact_and_auto(&home, &main, old, layout);
                let expected = match (case, wait_kind) {
                    ("tool_calls_unended_auto", Next::Report) => "first: failed | third: completed",
                    ("tool_calls_unended_auto", Next::Prompt) => {
                        "first: interrupted | second2: failed | third: completed"
                    }
                    (_, Next::Report) => "first: completed | second: failed | third: completed",
                    (_, Next::Prompt) => {
                        "first: completed | second: interrupted | second2: failed | third: completed"
                    }
                    (_, Next::Command) => unreachable!(),
                };
                assert_eq!(
                    read_turns(&home, &main, layout, old),
                    expected,
                    "(c) {case}, {wait_kind:?}, {layout:?}"
                );
                assert!(
                    turn_errors(&home, &main, layout, old).contains(&"Overloaded".to_owned()),
                    "(c) error preserved: {case}, {wait_kind:?}, {layout:?}"
                );
            }
        }
    }

    // (d) Unended with error (`Unended(EndedRun)`) unwritten summary (`ended: None, APIError`):
    // `second2(t+70)` + quiet `/compact(parent: compact2)` leaves a trailing `auto: true` APIError
    // active instead of dropping it and merging `second2` into `third`.
    for is_auto in [true, false] {
        for layout in [Layout::V1, Layout::Imported] {
            let (home, main) = empty_home(layout);
            say(&home, &main, "first", time, layout);
            answer(&home, &main, "ans1", time + 1, layout);
            say(&home, &main, "second", time + 10, layout);
            send_part_in_1x(
                &home,
                &main,
                "compact1",
                time + 20,
                &json!({"type": "compaction", "auto": is_auto}),
            );
            add_1x_summary_row(
                &home,
                &main,
                "summary1",
                Some("compact1"),
                (time + 21, None, time + 21),
                (None, Some("APIError")),
                &[],
            );
            say(&home, &main, "second2", time + 70, layout);
            finish_with_quiet_compact_and_auto(&home, &main, time, layout);
            assert_eq!(
                read_turns(&home, &main, layout, time),
                "first: completed | second: failed | second2: failed | third: completed",
                "(d) is_auto={is_auto}, {layout:?}"
            );
        }
    }
}

/// An automatic compaction that stopped after a prompt or report came reads as in 1.x: its summary
/// step ended the run after that message, so later compactions go by the summary step.
#[test]
fn a_waiting_message_before_a_stopped_auto_compaction_matches_1x() {
    let time = now() - 1000;
    let add_prior_step =
        |home: &Home, main: &NativeSessionId, finish: Option<&str>, ended: i64, layout: Layout| {
            let v1_step = json!({
                "role": "assistant", "finish": finish,
                "time": {"created": time + 1, "completed": ended},
            });
            say_in_1x(home, main, "last", time + 1, &v1_step);
            home.execute(&format!(
                "INSERT INTO part VALUES ('prt_last_0', 'msg_last', '{main}', {}, {}, \
             '{{\"type\":\"step-start\"}}')",
                time + 1,
                time + 1,
            ));
            if layout == Layout::Imported {
                add_to_2x(
                    home,
                    main,
                    "last",
                    "assistant",
                    time + 1,
                    &json!({
                        "finish": finish, "content": [],
                        "time": {"created": time + 1, "completed": ended + 5},
                    }),
                );
            }
        };
    let read_turns_and_errors =
        |home: &Home, main: &NativeSessionId, layout: Layout| -> (String, Vec<String>) {
            if layout == Layout::V1 {
                home.execute(&format!("UPDATE session SET time_updated = {time}"));
            }
            let events = check_session(&home.reader(), main);
            let errors = events
                .iter()
                .filter_map(|SessionEvent { event, .. }| match &event.kind {
                    EventKind::TurnFinished {
                        outcome: TurnOutcome::Failed { error },
                    } => Some(error.clone()),
                    _ => None,
                })
                .collect();
            (turns_from(&events, "first"), errors)
        };

    for (step_name, finish, overflow) in [
        ("tool_calls", Some("tool-calls"), false),
        ("cutoff_overflow", None, true),
    ] {
        // Trigger (1): Cut-off summary1 after waiting message (prompt or report) + `/compact`
        // asked before summary1.ended -> summary2 must stay `Body::Quiet` (no `"Overloaded"`).
        for wait_kind in [Next::Prompt, Next::Report] {
            for layout in [Layout::V1, Layout::Imported] {
                let (home, main) = empty_home(layout);
                say(&home, &main, "first", time, layout);
                add_prior_step(&home, &main, finish, time + 10, layout);
                match wait_kind {
                    Next::Prompt => say(&home, &main, "second", time + 5, layout),
                    Next::Report => report(&home, &main, "rep", time + 5, layout),
                    Next::Command => unreachable!(),
                }
                send_part_in_1x(
                    &home,
                    &main,
                    "compact1",
                    time + 11,
                    &json!({"type": "compaction", "auto": true, "overflow": overflow}),
                );
                add_1x_summary_row(
                    &home,
                    &main,
                    "summary1",
                    Some("compact1"),
                    (time + 12, Some(time + 60), time + 60),
                    (None, None),
                    &[],
                );
                send_part_in_1x(
                    &home,
                    &main,
                    "compact2",
                    time + 15,
                    &json!({"type": "compaction", "auto": false}),
                );
                add_1x_summary_row(
                    &home,
                    &main,
                    "summary2",
                    Some("compact2"),
                    (time + 65, Some(time + 66), time + 66),
                    (None, Some("APIError")),
                    &[],
                );
                say(&home, &main, "third", time + 200, layout);
                answer(&home, &main, "ans3", time + 201, layout);
                let (turns, errors) = read_turns_and_errors(&home, &main, layout);
                let expected = if wait_kind == Next::Prompt {
                    "first second: interrupted | third: completed"
                } else {
                    "first: interrupted | third: completed"
                };
                assert_eq!(
                    turns, expected,
                    "trigger 1: {step_name}, {wait_kind:?}, {layout:?}"
                );
                assert!(
                    errors.is_empty(),
                    "trigger 1 unexpected error: {errors:?}, {step_name}, {wait_kind:?}, {layout:?}"
                );
            }
        }

        // Trigger (2): Errored/aborted summary1 after waiting `second` + follow-up `auto: true`
        // compaction must not split `second` out of Turn 1.
        for (err1, err2, expected) in [
            (
                "APIError",
                "APIError",
                "first second: failed | third: completed",
            ),
            (
                "MessageAbortedError",
                "MessageAbortedError",
                "first second: interrupted | third: completed",
            ),
            (
                "MessageAbortedError",
                "APIError",
                "first second: failed | third: completed",
            ),
        ] {
            for layout in [Layout::V1, Layout::Imported] {
                let (home, main) = empty_home(layout);
                say(&home, &main, "first", time, layout);
                add_prior_step(&home, &main, finish, time + 10, layout);
                say(&home, &main, "second", time + 5, layout);
                send_part_in_1x(
                    &home,
                    &main,
                    "compact1",
                    time + 11,
                    &json!({"type": "compaction", "auto": true, "overflow": overflow}),
                );
                add_1x_summary_row(
                    &home,
                    &main,
                    "summary1",
                    Some("compact1"),
                    (time + 12, Some(time + 60), time + 60),
                    (None, Some(err1)),
                    &[],
                );
                send_part_in_1x(
                    &home,
                    &main,
                    "compact2",
                    time + 70,
                    &json!({"type": "compaction", "auto": true}),
                );
                add_1x_summary_row(
                    &home,
                    &main,
                    "summary2",
                    Some("compact2"),
                    (time + 71, Some(time + 72), time + 72),
                    (None, Some(err2)),
                    &[],
                );
                say(&home, &main, "third", time + 200, layout);
                answer(&home, &main, "ans3", time + 201, layout);
                let (turns, _) = read_turns_and_errors(&home, &main, layout);
                assert_eq!(
                    turns, expected,
                    "trigger 2: {step_name}, {err1}/{err2}, {layout:?}"
                );
            }
        }

        // Trigger (3): Errored/aborted summary1 after `compact2(auto: false)` + `second` + kept
        // redone `/compact` summary2 (`parent: second, finish: "stop"`) must leave summary2
        // `Body::Quiet` and keep Turn 1 whole.
        for (err_name, expected) in [
            ("APIError", "first second: failed | third: completed"),
            (
                "MessageAbortedError",
                "first second: interrupted | third: completed",
            ),
        ] {
            for layout in [Layout::V1, Layout::Imported] {
                let (home, main) = empty_home(layout);
                say(&home, &main, "first", time, layout);
                add_prior_step(&home, &main, finish, time + 10, layout);
                send_part_in_1x(
                    &home,
                    &main,
                    "compact1",
                    time + 11,
                    &json!({"type": "compaction", "auto": true, "overflow": overflow}),
                );
                send_part_in_1x(
                    &home,
                    &main,
                    "compact2",
                    time + 13,
                    &json!({"type": "compaction", "auto": false}),
                );
                say(&home, &main, "second", time + 14, layout);
                add_1x_summary_row(
                    &home,
                    &main,
                    "summary1",
                    Some("compact1"),
                    (time + 15, Some(time + 60), time + 60),
                    (None, Some(err_name)),
                    &[],
                );
                add_1x_summary_row(
                    &home,
                    &main,
                    "summary2",
                    Some("second"),
                    (time + 65, Some(time + 66), time + 66),
                    (Some("stop"), None),
                    &[],
                );
                if layout == Layout::Imported {
                    add_kept_summary_to_2x(
                        &home,
                        &main,
                        "summary2",
                        (time + 65, time + 66),
                        (Some("stop"), None),
                    );
                }
                say(&home, &main, "third", time + 200, layout);
                answer(&home, &main, "ans3", time + 201, layout);
                let (turns, errors) = read_turns_and_errors(&home, &main, layout);
                assert_eq!(
                    turns, expected,
                    "trigger 3: {step_name}, {err_name}, {layout:?}"
                );
                if err_name == "APIError" {
                    assert_eq!(errors, ["Overloaded"], "trigger 3 error: {layout:?}");
                }
            }
        }

        // Trigger (4): Same-millisecond `second(t+16)` and `summary1(t+16..t+16, APIError)`
        // (`"msg_second" < "msg_summary1"`), plus post-step `second(t+11)` before `summary1`
        // (which also verifies `CutOff`'s `cut_off` flag is cleared by
        // `Compaction::OverflowExplained`).
        for (case, second_at, summary_created, summary_ended) in [
            ("same_ms", time + 16, time + 16, time + 16),
            ("post_step_before_summary", time + 11, time + 13, time + 60),
        ] {
            for layout in [Layout::V1, Layout::Imported] {
                let (home, main) = empty_home(layout);
                say(&home, &main, "first", time, layout);
                add_prior_step(&home, &main, finish, time + 10, layout);
                send_part_in_1x(
                    &home,
                    &main,
                    "compact1",
                    time + 12,
                    &json!({"type": "compaction", "auto": true, "overflow": overflow}),
                );
                say(&home, &main, "second", second_at, layout);
                add_1x_summary_row(
                    &home,
                    &main,
                    "summary1",
                    Some("compact1"),
                    (summary_created, Some(summary_ended), summary_ended),
                    (None, Some("APIError")),
                    &[],
                );
                say(&home, &main, "third", time + 200, layout);
                answer(&home, &main, "ans3", time + 201, layout);
                let (turns, errors) = read_turns_and_errors(&home, &main, layout);
                assert_eq!(
                    turns, "first second: failed | third: completed",
                    "trigger 4 ({case}): {step_name}, {layout:?}"
                );
                assert_eq!(
                    errors,
                    ["Overloaded"],
                    "trigger 4 error: {case}, {layout:?}"
                );
            }
        }

        // Chained overflow compaction after a cut-off summary (without a waiting message before
        // `summary1`): the second one's error is told, though `S1` already ends as the first did.
        for layout in [Layout::V1, Layout::Imported] {
            let (home, main) = empty_home(layout);
            say(&home, &main, "first", time, layout);
            add_prior_step(&home, &main, finish, time + 10, layout);
            send_part_in_1x(
                &home,
                &main,
                "compact1",
                time + 11,
                &json!({"type": "compaction", "auto": true, "overflow": overflow}),
            );
            add_1x_summary_row(
                &home,
                &main,
                "summary1",
                Some("compact1"),
                (time + 12, Some(time + 20), time + 20),
                (None, None),
                &[],
            );
            send_part_in_1x(
                &home,
                &main,
                "compact2",
                time + 25,
                &json!({"type": "compaction", "auto": true, "overflow": true}),
            );
            add_1x_summary_row(
                &home,
                &main,
                "summary2",
                Some("compact2"),
                (time + 26, Some(time + 60), time + 60),
                (None, Some("APIError")),
                &[],
            );
            say(&home, &main, "third", time + 200, layout);
            answer(&home, &main, "ans3", time + 201, layout);
            let (turns, errors) = read_turns_and_errors(&home, &main, layout);
            assert_eq!(
                turns, "first: failed | third: completed",
                "chained overflow after cut-off summary: {step_name}, {layout:?}"
            );
            assert_eq!(
                errors,
                ["Overloaded"],
                "chained overflow error: {step_name}, {layout:?}"
            );
        }
    }
}

/// An `overflow: true` automatic compaction that never ended, after an ordinary cut-off step with a
/// prompt or report after the step, reads as in 1.x: the compaction explains the overflow, so the
/// message after the step joins the Turn and the unended summary step is abandoned at the next
/// prompt.
#[test]
fn an_unended_overflow_compaction_after_a_cut_off_step_and_a_waiting_message_matches_1x() {
    let old = now() - 24 * 60 * 60 * 1000;
    for (wait_kind, tail, expected) in [
        (
            Next::Prompt,
            "with_third",
            "first second: interrupted | third: completed",
        ),
        (Next::Prompt, "nothing_after", "first second: open"),
        (
            Next::Report,
            "with_third",
            "first: interrupted | third: completed",
        ),
        (Next::Report, "nothing_after", "first: open"),
    ] {
        for layout in [Layout::V1, Layout::Imported] {
            let (home, main) = empty_home(layout);
            say(&home, &main, "first", old, layout);
            let v1_step = json!({
                "role": "assistant", "finish": null, "error": null,
                "time": {"created": old + 1, "completed": old + 10},
            });
            say_in_1x(&home, &main, "last", old + 1, &v1_step);
            home.execute(&format!(
                "INSERT INTO part VALUES ('prt_last_0', 'msg_last', '{main}', {}, {}, \
             '{{\"type\":\"step-start\"}}')",
                old + 1,
                old + 1,
            ));
            if layout == Layout::Imported {
                add_to_2x(
                    &home,
                    &main,
                    "last",
                    "assistant",
                    old + 1,
                    &json!({
                        "finish": null, "content": [],
                        "time": {"created": old + 1, "completed": old + 15},
                    }),
                );
            }
            match wait_kind {
                Next::Prompt => say(&home, &main, "second", old + 11, layout),
                Next::Report => report(&home, &main, "rep", old + 11, layout),
                Next::Command => unreachable!(),
            }
            send_part_in_1x(
                &home,
                &main,
                "compact1",
                old + 12,
                &json!({"type": "compaction", "auto": true, "overflow": true}),
            );
            add_1x_summary_row(
                &home,
                &main,
                "summary1",
                Some("compact1"),
                (old + 13, None, old + 13),
                (None, None),
                &[],
            );
            if tail == "with_third" {
                say(&home, &main, "third", old + 200, layout);
                answer(&home, &main, "ans3", old + 201, layout);
            }
            if layout == Layout::V1 {
                home.execute(&format!("UPDATE session SET time_updated = {old}"));
            }
            let events = check_session(&home.reader(), &main);
            assert_eq!(
                turns_from(&events, "first"),
                expected,
                "{wait_kind:?}, {tail}, {layout:?}"
            );
        }
    }
}

/// An overflow compaction that a later prompt came after takes its summary step on that prompt.
/// Its summary step still explains the overflow, so the prompt joins the Turn as in 1.x.
#[test]
fn an_overflow_compaction_summary_on_a_waiting_prompt_matches_1x() {
    let old = now() - 24 * 60 * 60 * 1000;
    // A written summary keeps the run going, so `third` joins too.
    for (finish, completed, expected) in [
        (None, None, "first second: interrupted | third: completed"),
        (
            Some("stop"),
            Some(old + 20),
            "first second third: completed",
        ),
    ] {
        for layout in [Layout::V1, Layout::Imported] {
            let case = format!("{finish:?}, {layout:?}");
            let (home, main) = filled_home(Filled::Overflowed, layout, old);
            end_in_1x(&home, "overflowed", old + 10);
            let part = json!({"type": "compaction", "auto": true, "overflow": true});
            send_part_in_1x(&home, &main, "compact1", old + 12, &part);
            say(&home, &main, "second", old + 13, layout);
            add_1x_summary_row(
                &home,
                &main,
                "summary1",
                Some("second"),
                (old + 14, completed, old + 14),
                (finish, None),
                &[],
            );
            if layout == Layout::Imported {
                add_kept_summary_to_2x(
                    &home,
                    &main,
                    "summary1",
                    (old + 14, old + 20),
                    (finish, None),
                );
            }
            say(&home, &main, "third", old + 200, layout);
            answer(&home, &main, "ans3", old + 201, layout);
            if layout == Layout::V1 {
                set_1x_updated(&home, old);
            }
            let events = check_session(&home.reader(), &main);
            assert_eq!(turns_from(&events, "first"), expected, "{case}");
        }
    }
}

/// An `overflow: true` automatic compaction after a cut-off summary step clears `cut_off` on the
/// prior step (including one mutated in place by `Compaction::Stopped { error: None }`) across
/// written, kept, ended unwritten, and unended summary shapes, while a duplicate kept summary for
/// an earlier overflow request does not clear a later cut-off summary.
#[test]
fn a_chained_overflow_compaction_after_a_cut_off_summary_matches_1x() {
    let old = now() - 24 * 60 * 60 * 1000;
    let add_prior_step =
        |home: &Home, main: &NativeSessionId, finish: Option<&str>, ended: i64, layout: Layout| {
            let v1_step = json!({
                "role": "assistant", "finish": finish,
                "time": {"created": old + 1, "completed": ended},
            });
            say_in_1x(home, main, "last", old + 1, &v1_step);
            home.execute(&format!(
                "INSERT INTO part VALUES ('prt_last_0', 'msg_last', '{main}', {}, {}, \
             '{{\"type\":\"step-start\"}}')",
                old + 1,
                old + 1,
            ));
            if layout == Layout::Imported {
                add_to_2x(
                    home,
                    main,
                    "last",
                    "assistant",
                    old + 1,
                    &json!({
                        "finish": finish, "content": [],
                        "time": {"created": old + 1, "completed": ended + 5},
                    }),
                );
            }
        };
    let read_turns_and_errors =
        |home: &Home, main: &NativeSessionId, layout: Layout| -> (String, Vec<String>) {
            if layout == Layout::V1 {
                home.execute(&format!("UPDATE session SET time_updated = {old}"));
            }
            let events = check_session(&home.reader(), main);
            let errors = events
                .iter()
                .filter_map(|SessionEvent { event, .. }| match &event.kind {
                    EventKind::TurnFinished {
                        outcome: TurnOutcome::Failed { error },
                    } => Some(error.clone()),
                    _ => None,
                })
                .collect();
            (turns_from(&events, "first"), errors)
        };

    for (step_name, finish, overflow1) in [
        ("tool_calls", Some("tool-calls"), false),
        ("cutoff_overflow", None, true),
    ] {
        // (1) Written chained overflow after `Compaction::Stopped { error: None }`:
        // (1a) followed by `third` + `ans3`, (1b) with nothing after, and (1c) with a `/compact`
        // asked during `summary2` (`compact3` + `second` + kept `summary3`).
        for (tail, expected) in [
            ("followed_by_third", "first third: completed"),
            ("nothing_after", "first: open"),
            (
                "asked_during_summary2",
                "first second: completed | third: completed",
            ),
        ] {
            for layout in [Layout::V1, Layout::Imported] {
                let (home, main) = empty_home(layout);
                say(&home, &main, "first", old, layout);
                add_prior_step(&home, &main, finish, old + 10, layout);
                send_part_in_1x(
                    &home,
                    &main,
                    "compact1",
                    old + 11,
                    &json!({"type": "compaction", "auto": true, "overflow": overflow1}),
                );
                add_1x_summary_row(
                    &home,
                    &main,
                    "summary1",
                    Some("compact1"),
                    (old + 12, Some(old + 20), old + 20),
                    (None, None),
                    &[],
                );
                send_part_in_1x(
                    &home,
                    &main,
                    "compact2",
                    old + 25,
                    &json!({"type": "compaction", "auto": true, "overflow": true}),
                );
                add_1x_summary_row(
                    &home,
                    &main,
                    "summary2",
                    Some("compact2"),
                    (old + 26, Some(old + 30), old + 30),
                    (Some("stop"), None),
                    &[],
                );
                if layout == Layout::Imported {
                    add_to_2x(
                        &home,
                        &main,
                        "compact1",
                        "compaction",
                        old + 11,
                        &json!({"time": {"created": old + 11}}),
                    );
                    add_to_2x(
                        &home,
                        &main,
                        "compact2",
                        "compaction",
                        old + 25,
                        &json!({"time": {"created": old + 25}}),
                    );
                }
                match tail {
                    "followed_by_third" => {
                        say(&home, &main, "third", old + 200, layout);
                        answer(&home, &main, "ans3", old + 201, layout);
                    }
                    "nothing_after" => {}
                    "asked_during_summary2" => {
                        send_part_in_1x(
                            &home,
                            &main,
                            "compact3",
                            old + 27,
                            &json!({"type": "compaction", "auto": false}),
                        );
                        say(&home, &main, "second", old + 28, layout);
                        add_1x_summary_row(
                            &home,
                            &main,
                            "summary3",
                            Some("second"),
                            (old + 35, Some(old + 36), old + 36),
                            (Some("stop"), None),
                            &[],
                        );
                        if layout == Layout::Imported {
                            add_kept_summary_to_2x(
                                &home,
                                &main,
                                "summary3",
                                (old + 35, old + 36),
                                (Some("stop"), None),
                            );
                        }
                        say(&home, &main, "third", old + 200, layout);
                        answer(&home, &main, "ans3", old + 201, layout);
                    }
                    _ => unreachable!(),
                }
                let (turns, errors) = read_turns_and_errors(&home, &main, layout);
                assert_eq!(
                    turns, expected,
                    "(1) written chained overflow ({tail}): {step_name}, {layout:?}"
                );
                assert!(
                    errors.is_empty(),
                    "(1) unexpected error ({tail}): {errors:?}, {step_name}, {layout:?}"
                );
            }
        }

        // (2) Ended unwritten chained overflow after `Compaction::Stopped { error: None }` with
        // a Prompt, Report, or Subtask between `summary1` and `compact2`.
        for (wait_kind, expected) in [
            (Next::Prompt, "first second: failed | third: completed"),
            (Next::Report, "first: failed | third: completed"),
            (Next::Command, "first: failed | third: completed"),
        ] {
            for layout in [Layout::V1, Layout::Imported] {
                let (home, main) = empty_home(layout);
                say(&home, &main, "first", old, layout);
                add_prior_step(&home, &main, finish, old + 10, layout);
                send_part_in_1x(
                    &home,
                    &main,
                    "compact1",
                    old + 11,
                    &json!({"type": "compaction", "auto": true, "overflow": overflow1}),
                );
                add_1x_summary_row(
                    &home,
                    &main,
                    "summary1",
                    Some("compact1"),
                    (old + 12, Some(old + 20), old + 20),
                    (None, None),
                    &[],
                );
                match wait_kind {
                    Next::Prompt => say(&home, &main, "second", old + 22, layout),
                    Next::Report => report(&home, &main, "rep", old + 22, layout),
                    Next::Command => command_in_1x(&home, &main, "cmd", old + 22),
                }
                send_part_in_1x(
                    &home,
                    &main,
                    "compact2",
                    old + 25,
                    &json!({"type": "compaction", "auto": true, "overflow": true}),
                );
                add_1x_summary_row(
                    &home,
                    &main,
                    "summary2",
                    Some("compact2"),
                    (old + 26, Some(old + 60), old + 60),
                    (None, Some("APIError")),
                    &[],
                );
                say(&home, &main, "third", old + 200, layout);
                answer(&home, &main, "ans3", old + 201, layout);
                let (turns, errors) = read_turns_and_errors(&home, &main, layout);
                assert_eq!(
                    turns, expected,
                    "(2) ended unwritten chained overflow ({wait_kind:?}): {step_name}, {layout:?}"
                );
                assert_eq!(
                    errors,
                    ["Overloaded"],
                    "(2) error ({wait_kind:?}): {step_name}, {layout:?}"
                );
            }
        }

        // (3b) Unended (`ended: None`) chained overflow after `Compaction::Stopped { error: None }`
        // with a waiting message between `summary1` and `compact2`.
        for layout in [Layout::V1, Layout::Imported] {
            let (home, main) = empty_home(layout);
            say(&home, &main, "first", old, layout);
            add_prior_step(&home, &main, finish, old + 10, layout);
            send_part_in_1x(
                &home,
                &main,
                "compact1",
                old + 11,
                &json!({"type": "compaction", "auto": true, "overflow": overflow1}),
            );
            add_1x_summary_row(
                &home,
                &main,
                "summary1",
                Some("compact1"),
                (old + 12, Some(old + 20), old + 20),
                (None, None),
                &[],
            );
            say(&home, &main, "second", old + 22, layout);
            send_part_in_1x(
                &home,
                &main,
                "compact2",
                old + 25,
                &json!({"type": "compaction", "auto": true, "overflow": true}),
            );
            add_1x_summary_row(
                &home,
                &main,
                "summary2",
                Some("compact2"),
                (old + 26, None, old + 26),
                (None, None),
                &[],
            );
            say(&home, &main, "third", old + 200, layout);
            answer(&home, &main, "ans3", old + 201, layout);
            let (turns, errors) = read_turns_and_errors(&home, &main, layout);
            assert_eq!(
                turns, "first second: interrupted | third: completed",
                "(3b) unended chained overflow after Compaction::Stopped: {step_name}, {layout:?}"
            );
            assert!(
                errors.is_empty(),
                "(3b) unexpected error: {errors:?}, {step_name}, {layout:?}"
            );
        }

        // (4a) Kept unwritten `summary2` for `compact2(overflow: true)` after
        // `Compaction::Stopped { error: None }` + waiting `second` clears `cut_off`.
        for layout in [Layout::V1, Layout::Imported] {
            let (home, main) = empty_home(layout);
            say(&home, &main, "first", old, layout);
            add_prior_step(&home, &main, finish, old + 10, layout);
            send_part_in_1x(
                &home,
                &main,
                "compact1",
                old + 11,
                &json!({"type": "compaction", "auto": true, "overflow": overflow1}),
            );
            add_1x_summary_row(
                &home,
                &main,
                "summary1",
                Some("compact1"),
                (old + 12, Some(old + 20), old + 20),
                (None, None),
                &[],
            );
            say(&home, &main, "second", old + 22, layout);
            send_part_in_1x(
                &home,
                &main,
                "compact2",
                old + 25,
                &json!({"type": "compaction", "auto": true, "overflow": true}),
            );
            add_1x_summary_row(
                &home,
                &main,
                "summary2",
                Some("compact2"),
                (old + 26, Some(old + 60), old + 60),
                (None, Some("APIError")),
                &[],
            );
            if layout == Layout::Imported {
                add_kept_summary_to_2x(
                    &home,
                    &main,
                    "summary2",
                    (old + 26, old + 60),
                    (None, Some("APIError")),
                );
            }
            say(&home, &main, "third", old + 200, layout);
            answer(&home, &main, "ans3", old + 201, layout);
            let (turns, errors) = read_turns_and_errors(&home, &main, layout);
            assert_eq!(
                turns, "first second: failed | third: completed",
                "(4a) kept unwritten chained overflow: {step_name}, {layout:?}"
            );
            assert_eq!(
                errors,
                ["Overloaded"],
                "(4a) error: {step_name}, {layout:?}"
            );
        }
    }

    // (3a) Unended (`ended: None`) chained overflow after a restored `CutOff` summary with a
    // waiting message between `summary1` and `compact2`.
    for layout in [Layout::V1, Layout::Imported] {
        let (home, main) = empty_home(layout);
        say(&home, &main, "first", old, layout);
        answer(&home, &main, "ans1", old + 1, layout);
        say(&home, &main, "second", old + 10, layout);
        send_part_in_1x(
            &home,
            &main,
            "compact1",
            old + 11,
            &json!({"type": "compaction", "auto": true}),
        );
        add_1x_summary_row(
            &home,
            &main,
            "summary1",
            Some("compact1"),
            (old + 12, Some(old + 20), old + 20),
            (None, None),
            &[],
        );
        say(&home, &main, "second2", old + 22, layout);
        send_part_in_1x(
            &home,
            &main,
            "compact2",
            old + 25,
            &json!({"type": "compaction", "auto": true, "overflow": true}),
        );
        add_1x_summary_row(
            &home,
            &main,
            "summary2",
            Some("compact2"),
            (old + 26, None, old + 26),
            (None, None),
            &[],
        );
        say(&home, &main, "third", old + 200, layout);
        answer(&home, &main, "ans3", old + 201, layout);
        let (turns, errors) = read_turns_and_errors(&home, &main, layout);
        assert_eq!(
            turns, "first: completed | second second2: interrupted | third: completed",
            "(3a) unended chained overflow after restored CutOff summary: {layout:?}"
        );
        assert!(errors.is_empty(), "(3a) unexpected error: {errors:?}");
    }

    // (4b) Control: a duplicate kept summary sharing an earlier `compact1(overflow: true)` that
    // came *before* `summary1a(CutOff)` must not clear `summary1a`'s `cut_off`.
    for layout in [Layout::V1, Layout::Imported] {
        let (home, main) = empty_home(layout);
        say(&home, &main, "first", old, layout);
        add_prior_step(&home, &main, None, old + 10, layout);
        send_part_in_1x(
            &home,
            &main,
            "compact1",
            old + 11,
            &json!({"type": "compaction", "auto": true, "overflow": true}),
        );
        add_1x_summary_row(
            &home,
            &main,
            "summary1a",
            Some("compact1"),
            (old + 12, Some(old + 20), old + 20),
            (None, None),
            &[],
        );
        say(&home, &main, "second", old + 22, layout);
        add_1x_summary_row(
            &home,
            &main,
            "summary1b",
            Some("compact1"),
            (old + 26, Some(old + 60), old + 60),
            (None, Some("APIError")),
            &[],
        );
        if layout == Layout::Imported {
            add_kept_summary_to_2x(
                &home,
                &main,
                "summary1b",
                (old + 26, old + 60),
                (None, Some("APIError")),
            );
        }
        say(&home, &main, "third", old + 200, layout);
        answer(&home, &main, "ans3", old + 201, layout);
        let (turns, errors) = read_turns_and_errors(&home, &main, layout);
        assert_eq!(
            turns, "first: interrupted | second: failed | third: completed",
            "(4b) duplicate kept summary for earlier overflow: {layout:?}"
        );
        assert_eq!(errors, ["Overloaded"], "(4b) error: {layout:?}");
    }
}

/// A dropped unended summary step uses `MAX(message.time_updated, part.time_updated)` across all
/// 1.x parts (including non-visible parts like `retry`), matching 1.x's `updated` timestamp so a
/// later `/compact` after a prompt sent before `part.time_updated` stays `Body::Quiet`.
#[test]
fn a_dropped_unended_summary_uses_its_1x_part_updated_time() {
    let old = now() - 24 * 60 * 60 * 1000;
    for (part_kind, part_json) in [
        ("text", json!({"type": "text", "text": "partial summary"})),
        ("retry", json!({"type": "retry", "attempt": 1})),
    ] {
        for layout in [Layout::V1, Layout::Imported] {
            let (home, main) = empty_home(layout);
            say(&home, &main, "first", old, layout);
            answer(&home, &main, "ans1", old + 1, layout);
            say(&home, &main, "second", old + 10, layout);
            send_part_in_1x(
                &home,
                &main,
                "compact1",
                old + 20,
                &json!({"type": "compaction", "auto": true}),
            );
            add_1x_summary_row(
                &home,
                &main,
                "summary1",
                Some("compact1"),
                (old + 21, None, old + 21),
                (None, None),
                &[],
            );
            home.execute(&format!(
                "INSERT INTO part VALUES ('prt_summary1_0', 'msg_summary1', '{main}', {}, {}, \
                 '{part_json}')",
                old + 22,
                old + 60,
            ));
            say(&home, &main, "second2", old + 30, layout);
            home.execute(&format!(
                "UPDATE message SET time_updated = {} WHERE id = 'msg_second2'",
                old + 60
            ));
            send_part_in_1x(
                &home,
                &main,
                "compact2",
                old + 80,
                &json!({"type": "compaction", "auto": false}),
            );
            summarize_in_1x(
                &home,
                &main,
                ("summary2", "compact2"),
                old + 81,
                Some("stop"),
                None,
            );
            if layout == Layout::Imported {
                add_to_2x(
                    &home,
                    &main,
                    "compact2",
                    "compaction",
                    old + 80,
                    &json!({"time": {"created": old + 80}}),
                );
            }
            send_part_in_1x(
                &home,
                &main,
                "compact3",
                old + 90,
                &json!({"type": "compaction", "auto": true}),
            );
            summarize_in_1x(
                &home,
                &main,
                ("summary3", "compact3"),
                old + 91,
                None,
                Some("APIError"),
            );
            say(&home, &main, "third", old + 200, layout);
            answer(&home, &main, "ans3", old + 201, layout);
            if layout == Layout::V1 {
                home.execute(&format!("UPDATE session SET time_updated = {old}"));
            }
            let events = check_session(&home.reader(), &main);
            assert_eq!(
                turns_from(&events, "first"),
                "first: completed | second: interrupted | second2: failed | third: completed",
                "part={part_kind}, {layout:?}"
            );
            assert!(
                events.iter().any(|SessionEvent { event, .. }| matches!(
                    &event.kind,
                    EventKind::TurnFinished {
                        outcome: TurnOutcome::Failed { error }
                    } if error == "Overloaded"
                )),
                "error preserved: part={part_kind}, {layout:?}"
            );
        }
    }
}

/// A 1.x `!command` row decodes as `Body::Shell` outside any Turn, so `Database::v1_rows` must
/// skip it rather than misclassifying it as `StepKind::CutOff` and wiping the prior step or
/// waiting state before a subsequent dropped compaction. A cut-off model step calling only `bash`
/// (with `step-start`) still counts as a step.
#[test]
fn a_1x_shell_command_does_not_wipe_compaction_tracking_on_import() {
    let time = now() - 1000;
    let add_shell_cmd = |home: &Home,
                         main: &NativeSessionId,
                         tool: &str,
                         status: &str,
                         with_step_start: bool,
                         at: i64,
                         layout: Layout| {
        let user_text = "The following tool was executed by the user";
        home.execute(&format!(
            "INSERT INTO message VALUES ('msg_cmd', '{main}', {at}, {at}, \
             '{{\"role\":\"user\",\"time\":{{\"created\":{at}}}}}'); \
             INSERT INTO part VALUES ('prt_cmd', 'msg_cmd', '{main}', {at}, {at}, \
             '{{\"type\":\"text\",\"synthetic\":true,\"text\":\"{user_text}\"}}'); \
             INSERT INTO message VALUES ('msg_ran', '{main}', {}, {}, \
             '{{\"role\":\"assistant\",\"time\":{{\"created\":{},\"completed\":{}}}}}');",
            at + 1,
            at + 1,
            at + 1,
            at + 1,
        ));
        if with_step_start {
            home.execute(&format!(
                "INSERT INTO part VALUES ('prt_ran_0', 'msg_ran', '{main}', {}, {}, \
                 '{{\"type\":\"step-start\"}}')",
                at + 1,
                at + 1,
            ));
        }
        let v1_state = if status == "error" {
            json!({"status": "error", "input": {"command": "ls"}, "error": "boom"})
        } else {
            json!({"status": "completed", "input": {"command": "ls"}, "output": "notes.txt"})
        };
        let v1_part =
            json!({"type": "tool", "tool": tool, "callID": "call_ran", "state": v1_state});
        home.execute(&format!(
            "INSERT INTO part VALUES ('prt_ran_1', 'msg_ran', '{main}', {}, {}, '{v1_part}')",
            at + 1,
            at + 1,
        ));
        if layout == Layout::Imported {
            add_synthetic_to_2x(home, main, "cmd", at, user_text);
            let v2_state = if status == "error" {
                json!({
                    "status": "error", "input": {"command": "ls"},
                    "error": {"type": "tool.execution", "message": "boom"},
                })
            } else {
                json!({
                    "status": "completed", "input": {"command": "ls"},
                    "content": [{"type": "text", "text": "notes.txt"}],
                })
            };
            let v2_step = json!({
                "time": {"created": at + 1, "completed": at + 1},
                "content": [{"type": "tool", "id": "call_ran", "name": tool, "state": v2_state}],
            });
            add_to_2x(home, main, "ran", "assistant", at + 1, &v2_step);
        }
    };

    // 1. `!command` between `second` and a dropped `auto: true` APIError or dropped written
    // `/compact` (covering completed/errored `bash` and `shell`).
    for (tool, status) in [
        ("bash", "completed"),
        ("bash", "error"),
        ("shell", "completed"),
    ] {
        for (is_auto, s_finish, s_error, expected) in [
            (
                true,
                None,
                Some("APIError"),
                "first: completed | second: failed | third: completed",
            ),
            (
                false,
                Some("stop"),
                None,
                "first: completed | second: interrupted | third: completed",
            ),
        ] {
            for layout in [Layout::V1, Layout::Imported] {
                let (home, main) = empty_home(layout);
                say(&home, &main, "first", time, layout);
                answer(&home, &main, "ans1", time + 1, layout);
                say(&home, &main, "second", time + 10, layout);
                add_shell_cmd(&home, &main, tool, status, false, time + 15, layout);
                send_part_in_1x(
                    &home,
                    &main,
                    "compact",
                    time + 20,
                    &json!({"type": "compaction", "auto": is_auto}),
                );
                summarize_in_1x(
                    &home,
                    &main,
                    ("summary", "compact"),
                    time + 21,
                    s_finish,
                    s_error,
                );
                if layout == Layout::Imported && s_error.is_none() {
                    add_to_2x(
                        &home,
                        &main,
                        "compact",
                        "compaction",
                        time + 20,
                        &json!({"time": {"created": time + 20}}),
                    );
                }
                say(&home, &main, "third", time + 200, layout);
                answer(&home, &main, "ans3", time + 201, layout);
                if layout == Layout::V1 {
                    set_1x_updated(&home, time);
                }
                let events = check_session(&home.reader(), &main);
                assert_eq!(
                    turns_from(&events, "first"),
                    expected,
                    "after second: {tool}/{status}, is_auto={is_auto}, {layout:?}"
                );
                if s_error.is_some() {
                    assert!(
                        events.iter().any(|SessionEvent { event, .. }| matches!(
                            &event.kind,
                            EventKind::TurnFinished {
                                outcome: TurnOutcome::Failed { error }
                            } if error == "Overloaded"
                        )),
                        "error preserved: {tool}/{status}, {layout:?}"
                    );
                }
            }
        }
    }

    // 2. `!command` after `ToolCalls` (followed by dropped `auto: true` APIError or `/compact`
    // asked during the tool call) vs a cut-off model step calling only `bash` (with `step-start`).
    // For `/compact`, place `!command` before the request (`t+12` vs `t+15 < step.ended = t+20`)
    // so `!command`'s synthetic user row precedes `parent = compact` and doesn't trigger
    // `went_on_to_answer`.
    for (with_step_start, is_auto, expected) in [
        (false, true, "first: failed | third: completed"),
        (false, false, "first: completed | third: completed"),
        (true, false, "first: interrupted | third: completed"),
    ] {
        for layout in [Layout::V1, Layout::Imported] {
            let (home, main) = empty_home(layout);
            say(&home, &main, "first", time, layout);
            let step_end = if is_auto { time + 10 } else { time + 20 };
            let v1_step = json!({
                "role": "assistant", "finish": "tool-calls",
                "time": {"created": time + 1, "completed": step_end},
            });
            say_in_1x(&home, &main, "last", time + 1, &v1_step);
            if layout == Layout::Imported {
                add_to_2x(
                    &home,
                    &main,
                    "last",
                    "assistant",
                    time + 1,
                    &json!({"finish": "tool-calls", "content": [], "time": {"created": time + 1, "completed": step_end}}),
                );
            }
            let cmd_at = if is_auto { time + 15 } else { time + 12 };
            add_shell_cmd(
                &home,
                &main,
                "bash",
                "completed",
                with_step_start,
                cmd_at,
                layout,
            );
            let compact_at = if is_auto { time + 20 } else { time + 15 };
            send_part_in_1x(
                &home,
                &main,
                "compact",
                compact_at,
                &json!({"type": "compaction", "auto": is_auto}),
            );
            let (s_finish, s_error) = if is_auto {
                (None, Some("APIError"))
            } else {
                (Some("stop"), None)
            };
            summarize_in_1x(
                &home,
                &main,
                ("summary", "compact"),
                time + 21,
                s_finish,
                s_error,
            );
            if layout == Layout::Imported && s_error.is_none() {
                add_to_2x(
                    &home,
                    &main,
                    "compact",
                    "compaction",
                    compact_at,
                    &json!({"time": {"created": compact_at}}),
                );
            }
            say(&home, &main, "third", time + 200, layout);
            answer(&home, &main, "ans3", time + 201, layout);
            if layout == Layout::V1 {
                set_1x_updated(&home, time);
            }
            let events = check_session(&home.reader(), &main);
            assert_eq!(
                turns_from(&events, "first"),
                expected,
                "after ToolCalls: step_start={with_step_start}, is_auto={is_auto}, {layout:?}"
            );
        }
    }

    // 3. `!command` after `Answer` with an in-step waiting message, followed by dropped
    // `auto: true` APIError.
    for layout in [Layout::V1, Layout::Imported] {
        let (home, main) = empty_home(layout);
        say(&home, &main, "first", time, layout);
        let v1_step = json!({
            "role": "assistant", "finish": "stop",
            "time": {"created": time + 1, "completed": time + 10},
        });
        say_in_1x(&home, &main, "ans1", time + 1, &v1_step);
        if layout == Layout::Imported {
            add_to_2x(
                &home,
                &main,
                "ans1",
                "assistant",
                time + 1,
                &json!({"finish": "stop", "content": [], "time": {"created": time + 1, "completed": time + 10}}),
            );
        }
        say(&home, &main, "meanwhile", time + 5, layout);
        add_shell_cmd(&home, &main, "bash", "completed", false, time + 15, layout);
        send_part_in_1x(
            &home,
            &main,
            "compact",
            time + 20,
            &json!({"type": "compaction", "auto": true}),
        );
        summarize_in_1x(
            &home,
            &main,
            ("summary", "compact"),
            time + 21,
            None,
            Some("APIError"),
        );
        say(&home, &main, "third", time + 200, layout);
        answer(&home, &main, "ans3", time + 201, layout);
        if layout == Layout::V1 {
            set_1x_updated(&home, time);
        }
        let events = check_session(&home.reader(), &main);
        assert_eq!(
            turns_from(&events, "first"),
            "first meanwhile: failed | third: completed",
            "after Answer + in-step prompt + !command, {layout:?}"
        );
    }
}

/// A prompt sent while an answer was still being written stays in its Turn and ends with an
/// unwritten automatic compaction after the answer, while a prompt or report sent after the answer
/// ended starts its own Turn and ends with that compaction, matching 1.x.
#[test]
fn a_prompt_sent_during_an_answer_shares_its_failed_compaction_turn() {
    for layout in [Layout::V1, Layout::Imported] {
        let time = now() - 1000;
        let (home, main) = stepped_home(LastStep::Answered, layout, time);
        say(&home, &main, "meanwhile", time + 2, layout);
        unwritten_auto_compaction(&home, &main, time + 10, false, Some("APIError"), layout);
        let read = turns_after_compaction(&home, &main, time, true, layout);
        assert_eq!(
            read, "first meanwhile: failed | next: completed",
            "during, {layout:?}"
        );

        let (home, main) = stepped_home(LastStep::Answered, layout, time);
        say(&home, &main, "second", time + STEP_ENDED, layout);
        unwritten_auto_compaction(&home, &main, time + 10, false, Some("APIError"), layout);
        if layout == Layout::V1 {
            set_1x_updated(&home, time);
        }
        let read = turns_from(&check_session(&home.reader(), &main), "first");
        assert_eq!(
            read, "first: completed | second: failed",
            "after prompt, {layout:?}"
        );

        let (home, main) = stepped_home(LastStep::Answered, layout, time);
        report(&home, &main, "report", time + STEP_ENDED, layout);
        unwritten_auto_compaction(&home, &main, time + 10, false, Some("APIError"), layout);
        if layout == Layout::V1 {
            set_1x_updated(&home, time);
        }
        let read = turns_from(&check_session(&home.reader(), &main), "first");
        assert_eq!(
            read, "first: completed | -: failed",
            "after report, {layout:?}"
        );
    }
}

/// A background report sent at or after an answer ended does not end Turn 1 when an earlier
/// in-step prompt, subtask command, or report (`created < STEP_ENDED`) kept Turn 1's run open,
/// whereas a prompt sent at or after `STEP_ENDED` still ends Turn 1 as Completed.
#[test]
fn a_post_answer_report_after_an_in_step_message_keeps_the_failed_compaction_turn() {
    let time = now() - 1000;
    let failed = TurnOutcome::Failed {
        error: "Overloaded".to_owned(),
    };
    for (first_wait, expected_turns) in [
        (Next::Prompt, "first meanwhile: failed | next: completed"),
        (Next::Command, "first: failed | next: completed"),
        (Next::Report, "first: failed | next: completed"),
    ] {
        for layout in [Layout::V1, Layout::Imported] {
            let (home, main) = stepped_home(LastStep::Answered, layout, time);
            match first_wait {
                Next::Prompt => say(&home, &main, "meanwhile", time + 2, layout),
                Next::Command => command_in_1x(&home, &main, "meanwhile", time + 2),
                Next::Report => report(&home, &main, "meanwhile", time + 2, layout),
            }
            report(&home, &main, "report", time + STEP_ENDED, layout);
            unwritten_auto_compaction(&home, &main, time + 10, false, Some("APIError"), layout);
            say(&home, &main, "next", time + 20, layout);
            answer(&home, &main, "answer", time + 21, layout);
            if layout == Layout::V1 {
                set_1x_updated(&home, time);
            }
            let events = check_session(&home.reader(), &main);
            let from = events
                .iter()
                .position(|told| {
                    told.event.anchor == Some(Anchor::opencode_message_id("msg_first"))
                })
                .unwrap();
            let tail = &events[from..];
            assert_eq!(
                turns_from(tail, "first"),
                expected_turns,
                "{first_wait:?}, {layout:?}"
            );
            assert_eq!(
                outcomes(tail),
                [failed.clone(), TurnOutcome::Completed],
                "{first_wait:?}, {layout:?}"
            );
        }
    }

    // A prompt at or after `STEP_ENDED` still ends Turn 1 even after an in-step message and report.
    for layout in [Layout::V1, Layout::Imported] {
        let (home, main) = stepped_home(LastStep::Answered, layout, time);
        say(&home, &main, "meanwhile", time + 2, layout);
        report(&home, &main, "report", time + STEP_ENDED, layout);
        say(&home, &main, "second", time + STEP_ENDED + 1, layout);
        unwritten_auto_compaction(&home, &main, time + 10, false, Some("APIError"), layout);
        if layout == Layout::V1 {
            set_1x_updated(&home, time);
        }
        let read = turns_from(&check_session(&home.reader(), &main), "first");
        assert_eq!(
            read, "first meanwhile: completed | second: failed",
            "prompt after report, {layout:?}"
        );
    }
}

/// When `/compact` (`auto: false`) ends an answer's run after an in-step waiting message — either
/// before or after a post-answer report — a later run's unwritten automatic compaction must not be
/// restored onto Turn 1, while an asked compaction that went on to answer (or never ended before a
/// post-answer report) still leaves Turn 1's run open.
#[test]
fn an_asked_compaction_ending_an_answer_run_keeps_later_auto_compaction_off_turn_1() {
    let time = now() - 1000;
    let day = 24 * 60 * 60 * 1000;
    let add_waiting =
        |home: &Home, main: &NativeSessionId, wait: Next, at: i64, layout: Layout| match wait {
            Next::Prompt => say(home, main, "meanwhile", at, layout),
            Next::Command => command_in_1x(home, main, "meanwhile", at),
            Next::Report => report(home, main, "meanwhile", at, layout),
        };

    // Case 1: [Answer(1..E), in-step waiting(< E), /compact + dropped summary (ended, !went_on),
    // Report(>= E), unwritten auto compaction] -> Turn 1 stays Completed in both layouts.
    let asked_endings = [
        ("written", Some("stop"), None),
        ("failed", None, Some("APIError")),
        ("aborted", None, Some("MessageAbortedError")),
        ("too_large", Some("error"), Some("ContextOverflowError")),
        ("cut_off", None, None),
    ];
    for (first_wait, turn1) in [
        (Next::Prompt, "first meanwhile"),
        (Next::Command, "first"),
        (Next::Report, "first"),
    ] {
        for (kind, finish, error) in asked_endings {
            for layout in [Layout::V1, Layout::Imported] {
                let (home, main) = stepped_home(LastStep::Answered, layout, time);
                add_waiting(&home, &main, first_wait, time + 2, layout);
                asked_compaction(
                    &home,
                    &main,
                    ("asked", "asked_summary"),
                    time + STEP_ENDED + 1,
                    finish,
                    error,
                    layout,
                );
                report(&home, &main, "report", time + 8, layout);
                unwritten_auto_compaction(&home, &main, time + 10, false, Some("APIError"), layout);
                let read = turns_after_compaction(&home, &main, time, true, layout);
                let expected = format!("{turn1}: completed | -: failed | next: completed");
                assert_eq!(read, expected, "case 1 {first_wait:?}, {kind}, {layout:?}");
            }
        }
    }

    // Case 1 with other unwritten auto-compaction endings (MessageAbortedError, CutOff, Died).
    for (auto_kind, auto_error) in [("aborted", Some("MessageAbortedError")), ("cut_off", None)] {
        for (asked_kind, finish, error) in [
            ("written", Some("stop"), None),
            ("failed", None, Some("APIError")),
        ] {
            for layout in [Layout::V1, Layout::Imported] {
                let (home, main) = stepped_home(LastStep::Answered, layout, time);
                say(&home, &main, "meanwhile", time + 2, layout);
                asked_compaction(
                    &home,
                    &main,
                    ("asked", "asked_summary"),
                    time + STEP_ENDED + 1,
                    finish,
                    error,
                    layout,
                );
                report(&home, &main, "report", time + 8, layout);
                unwritten_auto_compaction(&home, &main, time + 10, false, auto_error, layout);
                let read = turns_after_compaction(&home, &main, time, true, layout);
                assert_eq!(
                    read, "first meanwhile: completed | -: interrupted | next: completed",
                    "case 1 {asked_kind} + auto {auto_kind}, {layout:?}"
                );
            }
        }
    }
    for layout in [Layout::V1, Layout::Imported] {
        let old = now() - day;
        let (home, main) = stepped_home(LastStep::Answered, layout, old);
        say(&home, &main, "meanwhile", old + 2, layout);
        asked_compaction(
            &home,
            &main,
            ("asked", "asked_summary"),
            old + STEP_ENDED + 1,
            Some("stop"),
            None,
            layout,
        );
        report(&home, &main, "report", old + 8, layout);
        unended_compaction_in_1x(&home, &main, ("compact", "summary"), old + 10, true);
        let read = turns_after_compaction(&home, &main, old, true, layout);
        assert_eq!(
            read, "first meanwhile: completed | -: interrupted | next: completed",
            "case 1 written + auto died, {layout:?}"
        );
    }

    // Case 2: [Answer(1..E), in-step waiting(< E), Report(>= E), /compact + dropped summary,
    // (Report2), unwritten auto compaction] -> Turn 1 never takes the later auto compaction.
    for (first_wait, turn1) in [
        (Next::Prompt, "first meanwhile"),
        (Next::Command, "first"),
        (Next::Report, "first"),
    ] {
        for layout in [Layout::V1, Layout::Imported] {
            // Written asked summary (`stops_at: Some`, `!went_on_to_answer`): ends Turn 1 as
            // Completed in both layouts.
            let (home, main) = stepped_home(LastStep::Answered, layout, time);
            add_waiting(&home, &main, first_wait, time + 2, layout);
            report(&home, &main, "report", time + STEP_ENDED, layout);
            asked_compaction(
                &home,
                &main,
                ("asked", "asked_summary"),
                time + 5,
                Some("stop"),
                None,
                layout,
            );
            unwritten_auto_compaction(&home, &main, time + 10, false, Some("APIError"), layout);
            let read = turns_after_compaction(&home, &main, time, true, layout);
            let expected = if layout == Layout::V1 {
                format!("{turn1}: completed | -: failed | next: completed")
            } else {
                format!("{turn1}: completed | next: completed")
            };
            assert_eq!(read, expected, "case 2 written {first_wait:?}, {layout:?}");

            // Unwritten asked summaries (`!wrote_summary`: Aborted, Failed, TooLarge, CutOff)
            // followed by Report2 and a failed auto compaction: both Turn 1's `/compact` and the
            // later run's auto compaction are restored, matching 1.x.
            for (kind, finish, error, v1_turn1_outcome) in [
                ("aborted", None, Some("MessageAbortedError"), "interrupted"),
                ("failed", None, Some("APIError"), "failed"),
                (
                    "too_large",
                    Some("error"),
                    Some("ContextOverflowError"),
                    "failed",
                ),
                ("cut_off", None, None, "interrupted"),
            ] {
                let (home, main) = stepped_home(LastStep::Answered, layout, time);
                add_waiting(&home, &main, first_wait, time + 2, layout);
                report(&home, &main, "report", time + STEP_ENDED, layout);
                asked_compaction(
                    &home,
                    &main,
                    ("asked", "asked_summary"),
                    time + 5,
                    finish,
                    error,
                    layout,
                );
                report(&home, &main, "report2", time + 8, layout);
                unwritten_auto_compaction(&home, &main, time + 10, false, Some("APIError"), layout);
                let read = turns_after_compaction(&home, &main, time, true, layout);
                let expected = format!("{turn1}: {v1_turn1_outcome} | -: failed | next: completed");
                assert_eq!(read, expected, "case 2 {kind} {first_wait:?}, {layout:?}");
            }
        }
    }

    // Positive controls: when `/compact` did NOT end Turn 1 (went on to answer a Report arriving
    // before it completed, died before a post-answer report, or finished with `"tool-calls"` after
    // a post-answer report), the later unwritten automatic compaction still belongs to Turn 1.
    for layout in [Layout::V1, Layout::Imported] {
        // Control A: Case 1 where Report arrives while `asked_summary` still runs (`went_on`).
        let (home, main) = stepped_home(LastStep::Answered, layout, time);
        say(&home, &main, "meanwhile", time + 2, layout);
        asked_compaction(
            &home,
            &main,
            ("asked", "asked_summary"),
            time + STEP_ENDED + 1,
            Some("stop"),
            None,
            layout,
        );
        home.execute(&format!(
            "UPDATE message SET data = json_set(data, '$.time.completed', {}) \
             WHERE id = 'msg_asked_summary'",
            time + 9
        ));
        report(&home, &main, "report", time + 7, layout);
        unwritten_auto_compaction(&home, &main, time + 10, false, Some("APIError"), layout);
        let read = turns_after_compaction(&home, &main, time, true, layout);
        assert_eq!(
            read, "first meanwhile: failed | next: completed",
            "control A went_on case 1, {layout:?}"
        );

        // Control B: Case 1 where `asked_summary` has no `time.completed` (`Body::Quiet`).
        let (home, main) = stepped_home(LastStep::Answered, layout, time);
        say(&home, &main, "meanwhile", time + 2, layout);
        unended_compaction_in_1x(
            &home,
            &main,
            ("asked", "asked_summary"),
            time + STEP_ENDED + 1,
            false,
        );
        report(&home, &main, "report", time + 8, layout);
        unwritten_auto_compaction(&home, &main, time + 10, false, Some("APIError"), layout);
        let read = turns_after_compaction(&home, &main, time, true, layout);
        assert_eq!(
            read, "first meanwhile: failed | next: completed",
            "control B unended asked case 1, {layout:?}"
        );

        // Control C: Case 2 where `asked_summary` wrote summary with `finish: "tool-calls"`
        // (`stops_at: None`, `wrote_summary: true` -> `Body::SummaryInRun`).
        let (home, main) = stepped_home(LastStep::Answered, layout, time);
        say(&home, &main, "meanwhile", time + 2, layout);
        report(&home, &main, "report", time + STEP_ENDED, layout);
        asked_compaction(
            &home,
            &main,
            ("asked", "asked_summary"),
            time + 5,
            Some("tool-calls"),
            None,
            layout,
        );
        unwritten_auto_compaction(&home, &main, time + 10, false, Some("APIError"), layout);
        let read = turns_after_compaction(&home, &main, time, true, layout);
        assert_eq!(
            read, "first meanwhile: failed | next: completed",
            "control C tool-calls asked case 2, {layout:?}"
        );

        // Control D: Case 2 where `asked_summary` wrote summary and Report2 arrived before it
        // completed (`went_on_to_answer` is true -> `Body::SummaryInRun`).
        let (home, main) = stepped_home(LastStep::Answered, layout, time);
        say(&home, &main, "meanwhile", time + 2, layout);
        report(&home, &main, "report", time + STEP_ENDED, layout);
        asked_compaction(
            &home,
            &main,
            ("asked", "asked_summary"),
            time + 5,
            Some("stop"),
            None,
            layout,
        );
        home.execute(&format!(
            "UPDATE message SET data = json_set(data, '$.time.completed', {}) \
             WHERE id = 'msg_asked_summary'",
            time + 9
        ));
        report(&home, &main, "report2", time + 8, layout);
        unwritten_auto_compaction(&home, &main, time + 10, false, Some("APIError"), layout);
        let read = turns_after_compaction(&home, &main, time, true, layout);
        assert_eq!(
            read, "first meanwhile: failed | next: completed",
            "control D went_on case 2, {layout:?}"
        );
    }
}

/// An unwritten automatic compaction leaves a `finish: "stop"` step with a turned-down call, a
/// cut-off step, and an answer whose compaction was taken back by a staged or committed revert
/// unchanged, and matches 1.x even if a synthetic `overflow: true` compaction follows an answer.
#[test]
fn an_unwritten_auto_compaction_leaves_a_turned_down_answer_or_reverted_turn_alone() {
    let time = now() - 1000;

    // `finish: "stop"` with a turned-down tool call keeps its own Interrupted outcome.
    let (home, main) = imported_home();
    say_in_both(&home, &main, "first", time);
    let step = json!({
        "role": "assistant", "finish": "stop",
        "time": {"created": time + 1, "completed": time + STEP_ENDED},
    });
    let v1_tool = json!({
        "type": "tool", "tool": "bash", "callID": "call_rejected",
        "state": {
            "status": "error", "input": {"command": "ls"}, "error": REJECTED,
            "time": {"start": time + 1, "end": time + 2},
        },
    });
    say_in_1x(&home, &main, "last", time + 1, &step);
    home.execute(&format!(
        "INSERT INTO part VALUES ('prt_last_0', 'msg_last', '{main}', {}, {}, '{v1_tool}')",
        time + 1,
        time + 2,
    ));
    let v2_step = json!({
        "finish": "stop",
        "time": {"created": time + 1, "completed": time + 61},
        "content": [{
            "type": "tool", "id": "call_rejected", "name": "bash",
            "state": {
                "status": "error", "input": {"command": "ls"},
                "error": {"type": "tool.execution", "message": REJECTED},
            },
            "time": {"created": time + 1, "completed": time + 2},
        }],
    });
    add_to_2x(&home, &main, "last", "assistant", time + 1, &v2_step);
    unwritten_auto_compaction(
        &home,
        &main,
        time + 10,
        false,
        Some("APIError"),
        Layout::Imported,
    );
    let read = turns_after_compaction(&home, &main, time, true, Layout::Imported);
    assert_eq!(
        read, "first: interrupted | next: completed",
        "turned-down stop"
    );

    // Cut-off step keeps Interrupted; synthetic `overflow: true` after an answer matches 1.x.
    let (home, main) = stepped_home(LastStep::CutOff, Layout::Imported, time);
    unwritten_auto_compaction(
        &home,
        &main,
        time + 10,
        false,
        Some("APIError"),
        Layout::Imported,
    );
    let read = turns_after_compaction(&home, &main, time, true, Layout::Imported);
    assert_eq!(read, "first: interrupted | next: completed", "cut-off");

    for layout in [Layout::V1, Layout::Imported] {
        let (home, main) = stepped_home(LastStep::Answered, layout, time);
        unwritten_auto_compaction(&home, &main, time + 10, true, Some("APIError"), layout);
        let read = turns_after_compaction(&home, &main, time, true, layout);
        assert_eq!(
            read, "first: failed | next: completed",
            "overflow after answer, {layout:?}"
        );
    }

    // Staged and committed reverts starting at `meanwhile` drop the later auto compaction.
    for revert in [Revert::Staged, Revert::Committed] {
        let (home, main) = stepped_home(LastStep::Answered, Layout::Imported, time);
        say_in_both(&home, &main, "meanwhile", time + 2);
        unwritten_auto_compaction(
            &home,
            &main,
            time + 10,
            false,
            Some("APIError"),
            Layout::Imported,
        );
        let read = turns_after_revert(&home, &main, "first", "meanwhile", revert, time + 100);
        assert_eq!(
            read,
            with_the_next_turn("first: completed", revert),
            "{revert:?}"
        );
    }
}

/// When opencode died compacting after a `tool-calls` step, the import drops both the request and
/// its uncompleted summary step, yet the Turn still ends as Interrupted before the next prompt,
/// matching 1.x.
#[test]
fn an_imported_auto_compaction_whose_summary_never_ended_ends_its_turn() {
    let time = now() - 1000;
    for layout in [Layout::V1, Layout::Imported] {
        let (home, main) = stepped_home(LastStep::CalledTool, layout, time);
        unended_compaction_in_1x(&home, &main, ("compact", "summary"), time + 10, true);
        let read = turns_after_compaction(&home, &main, time, true, layout);
        assert_eq!(read, "first: interrupted | next: completed", "{layout:?}");
    }
}

/// An unended user-requested compaction (`auto: false`) after the `tool-calls` step ended ends the
/// Turn as interrupted in both layouts, and an unended compaction (automatic or user-requested)
/// taken back by a staged or committed revert still ends no Turn.
#[test]
fn an_unended_asked_or_reverted_compaction_after_a_tool_call_matches_1x() {
    let time = now() - 1000;
    for layout in [Layout::V1, Layout::Imported] {
        let (home, main) = stepped_home(LastStep::CalledTool, layout, time);
        unended_compaction_in_1x(&home, &main, ("compact", "summary"), time + 10, false);
        let read = turns_after_compaction(&home, &main, time, true, layout);
        assert_eq!(
            read, "first: interrupted | next: completed",
            "auto: false, {layout:?}"
        );
    }

    for is_auto in [true, false] {
        for revert in [Revert::Staged, Revert::Committed] {
            let (home, main) = stepped_home(LastStep::CalledTool, Layout::Imported, time);
            say_in_both(&home, &main, "meanwhile", time + 2);
            unended_compaction_in_1x(&home, &main, ("compact", "summary"), time + 10, is_auto);
            let read = turns_after_revert(&home, &main, "first", "meanwhile", revert, time + 100);
            assert_eq!(
                read,
                with_the_next_turn("first: interrupted", revert),
                "auto: {is_auto}, {revert:?}"
            );
        }
    }
}

/// A dropped unended `/compact` summary (`auto: false`, no `time.completed`, `finish`, or `error`)
/// after a `tool-calls` step or a written overflow compaction is restored as an unended step in
/// imported sessions, so a kept redone or duplicate summary leaves Turn 1 open without leaking text
/// and a later prompt ends Turn 1 as interrupted.
#[test]
fn a_dropped_unended_asked_summary_after_a_tool_call_or_overflow_compaction_matches_1x() {
    #[derive(Debug, Clone, Copy)]
    enum Base {
        CalledTool,
        Overflowed,
    }
    #[derive(Debug, Clone, Copy)]
    enum FollowUp {
        Redone,
        Duplicate,
        Prompted,
    }

    let time = now() - 1000;
    for base in [Base::CalledTool, Base::Overflowed] {
        for follow_up in [FollowUp::Redone, FollowUp::Duplicate, FollowUp::Prompted] {
            for layout in [Layout::V1, Layout::Imported] {
                let case = format!("{base:?}, {follow_up:?}, {layout:?}");
                let (home, main) = match base {
                    Base::CalledTool => {
                        let (home, main) = stepped_home(LastStep::CalledTool, layout, time);
                        end_in_1x(&home, "last", time + 20);
                        ask_for_compaction_in_1x(&home, &main, "asked", time + 15);
                        (home, main)
                    }
                    Base::Overflowed => asked_during_overflow_home(layout, time),
                };
                let summary = json!({
                    "role": "assistant", "parentID": "msg_asked", "summary": true,
                    "time": {"created": time + 21},
                });
                say_in_1x(&home, &main, "s1", time + 21, &summary);
                let (answered, expected) = match follow_up {
                    FollowUp::Redone | FollowUp::Duplicate => {
                        let parent = match follow_up {
                            FollowUp::Redone => {
                                add_synthetic_to_1x(&home, &main, "move", time + 30, "Moved");
                                if layout == Layout::Imported {
                                    add_synthetic_to_2x(&home, &main, "move", time + 30, "Moved");
                                }
                                "move"
                            }
                            FollowUp::Duplicate => "asked",
                            FollowUp::Prompted => unreachable!(),
                        };
                        summarize_until_in_1x(
                            &home,
                            &main,
                            ("last_summary", parent),
                            (time + 31, time + 35),
                            (Some("stop"), None),
                        );
                        if layout == Layout::Imported {
                            add_kept_summary_to_2x(
                                &home,
                                &main,
                                "last_summary",
                                (time + 31, time + 40),
                                (Some("stop"), None),
                            );
                        }
                        (false, "first: open")
                    }
                    FollowUp::Prompted => (true, "first: interrupted | next: completed"),
                };
                let read = turns_after_compaction(&home, &main, time, answered, layout);
                assert_eq!(read, expected, "{case}");
                let events = check_session(&home.reader(), &main);
                let session_texts = texts(&events);
                assert!(!session_texts.contains(&"s1"), "{case}");
                assert!(!session_texts.contains(&"last_summary"), "{case}");
            }
        }
    }
}

/// A kept `/move`-parented asked summary after a dropped uncompleted automatic compaction does not
/// see the preceding `tool-calls` step as still going on and falsely complete Turn 1.
#[test]
fn a_kept_asked_summary_after_an_unended_auto_compaction_leaves_the_turn_uncompleted() {
    let time = now() - 1000;
    for answered in [false, true] {
        for layout in [Layout::V1, Layout::Imported] {
            let (home, main) = stepped_home(LastStep::CalledTool, layout, time);
            end_in_1x(&home, "last", time + 10);
            unended_compaction_in_1x(&home, &main, ("auto", "auto_summary"), time + 6, true);
            ask_for_compaction_in_1x(&home, &main, "asked", time + 8);
            add_synthetic_to_1x(&home, &main, "move", time + 9, "Moved");
            summarize_until_in_1x(
                &home,
                &main,
                ("asked_summary", "move"),
                (time + 11, time + 12),
                (Some("stop"), None),
            );
            if layout == Layout::Imported {
                add_synthetic_to_2x(&home, &main, "move", time + 9, "Moved");
                add_kept_summary_to_2x(
                    &home,
                    &main,
                    "asked_summary",
                    (time + 11, time + 40),
                    (Some("stop"), None),
                );
            }
            let expected = if answered {
                "first: interrupted | next: completed"
            } else {
                "first: open"
            };
            let read = turns_after_compaction(&home, &main, time, answered, layout);
            assert_eq!(read, expected, "answered: {answered}, {layout:?}");
        }
    }
}

/// Without a summary step that ended, nothing says when the compaction did, so the Turn ends where
/// the step that overflowed did.
#[test]
fn an_imported_context_overflow_whose_compaction_never_ended_ends_at_its_step() {
    let time = now();
    for has_summary in [false, true] {
        let (home, main) = filled_home(Filled::Overflowed, Layout::Imported, time);
        let part = json!({"type": "compaction", "auto": true, "overflow": true});
        send_part_in_1x(&home, &main, "compact", time + 10, &part);
        if has_summary {
            let summary = json!({
                "role": "assistant", "parentID": "msg_compact", "summary": true,
                "time": {"created": time + 11},
            });
            say_in_1x(&home, &main, "summary", time + 11, &summary);
        }

        let read = turns_after_compaction(&home, &main, time, true, Layout::Imported);
        assert_eq!(
            read, "first: interrupted | next: completed",
            "{has_summary}"
        );
    }
}

/// After a step that called a tool, the run goes on past a compaction that wrote its summary,
/// and finishes its Turn at the model's continuation answer.
#[test]
fn a_written_auto_compaction_after_a_tool_call_continues_its_turn() {
    let time = now() - 1000;
    for layout in [Layout::V1, Layout::Imported] {
        // Written, so opencode tells the model to go on, and it answers.
        let (home, main) = filled_home(Filled::CalledTool, layout, time);
        let finish = Some("stop");
        auto_compaction(
            &home,
            &main,
            Filled::CalledTool,
            time + 10,
            finish,
            None,
            layout,
        );
        add_synthetic_to_1x(&home, &main, "continue", time + 13, "Continue");
        match layout {
            Layout::V1 => answer_in_1x(&home, &main, "continued", time + 14),
            Layout::Imported => {
                add_synthetic_to_2x(&home, &main, "continue", time + 13, "Continue");
                answer_in_both(&home, &main, "continued", time + 14);
            }
        }
        let read = turns_after_compaction(&home, &main, time, true, layout);
        assert_eq!(read, "first: completed | next: completed", "{layout:?}");
    }
}

/// Edge cases for a written non-overflow automatic compaction after a 1.x answer: stale 1.x
/// sessions outside the writing window, waking reports before compaction, in-step prompts paired
/// with post-answer reports, post-summary reports, later 2.x `idle` markers, reverts, and chained
/// compactions.
#[test]
fn a_written_auto_compaction_after_an_answer_edge_cases_match_1x() {
    let day = 24 * 60 * 60 * 1000;
    let add_written_auto = |home: &Home,
                            session: &NativeSessionId,
                            (req, sum, cont): (&str, &str, &str),
                            at: i64,
                            layout: Layout| {
        let part = json!({"type": "compaction", "auto": true, "overflow": false});
        send_part_in_1x(home, session, req, at, &part);
        add_1x_summary_row(
            home,
            session,
            sum,
            Some(req),
            (at + 1, Some(at + 2), at + 2),
            (Some("stop"), None),
            &[(
                &format!("prt_{sum}"),
                json!({"type": "text", "text": "SUMMARY"}),
            )],
        );
        maybe_add_compaction_to_2x(home, session, req, at, None, layout);
        add_synthetic_to_1x(home, session, cont, at + 3, "Continue");
        if layout == Layout::Imported {
            add_synthetic_to_2x(home, session, cont, at + 3, "Continue");
        }
    };
    let assert_case = |home: &Home,
                       main: &NativeSessionId,
                       layout: Layout,
                       time: i64,
                       expected_turns: &str,
                       expected_listed: Option<Listed>,
                       label: &str| {
        if layout == Layout::V1 {
            set_1x_updated(home, time);
        }
        let events = check_session(&home.reader(), main);
        assert_eq!(turns_from(&events, "first"), expected_turns, "{label}");
        if let Some(listed) = expected_listed {
            assert_eq!(listed_as(home, main), listed, "{label}");
        }
        assert!(!texts(&events).contains(&"SUMMARY"), "{label}");
    };

    // 1. V1 outside the writing window closes the Turn as the answer did.
    for (with_next, expected) in [(false, "first: completed"), (true, "first next: completed")] {
        let time = now() - day;
        let (home, main) = stepped_home(LastStep::Answered, Layout::V1, time);
        add_written_auto(
            &home,
            &main,
            ("compact", "summary", "continue"),
            time + 10,
            Layout::V1,
        );
        if with_next {
            say(&home, &main, "next", time + 20, Layout::V1);
        }
        assert_case(
            &home,
            &main,
            Layout::V1,
            time,
            expected,
            Some(Listed::Idle),
            &format!("with_next: {with_next}"),
        );
    }

    let time = now() - 1000;
    for layout in [Layout::V1, Layout::Imported] {
        let open_listed = match layout {
            Layout::V1 => Listed::Written,
            Layout::Imported => Listed::Idle,
        };

        // 2. A waking report after the answer ends Turn 1 before the auto compaction runs.
        let (home, main) = stepped_home(LastStep::Answered, layout, time);
        report(&home, &main, "report", time + 5, layout);
        add_written_auto(
            &home,
            &main,
            ("compact", "summary", "continue"),
            time + 10,
            layout,
        );
        say(&home, &main, "next", time + 20, layout);
        answer(&home, &main, "answer", time + 21, layout);
        assert_case(
            &home,
            &main,
            layout,
            time,
            "first: completed | next: completed",
            None,
            &format!("waking report, {layout:?}"),
        );

        // 3. An in-step prompt keeps the post-answer report and compaction in Turn 1.
        let (home, main) = stepped_home(LastStep::Answered, layout, time);
        say(&home, &main, "meanwhile", time + 2, layout);
        report(&home, &main, "report", time + 5, layout);
        add_written_auto(
            &home,
            &main,
            ("compact", "summary", "continue"),
            time + 10,
            layout,
        );
        say(&home, &main, "next", time + 20, layout);
        let expected_turns = match layout {
            Layout::V1 => "first meanwhile next: open",
            Layout::Imported => "first meanwhile next: completed",
        };
        assert_case(
            &home,
            &main,
            layout,
            time,
            expected_turns,
            Some(open_listed),
            &format!("in-step + report, {layout:?}"),
        );

        // 4. A report after the summary's Continue does not split Turn 1.
        for with_next in [false, true] {
            let (home, main) = stepped_home(LastStep::Answered, layout, time);
            add_written_auto(
                &home,
                &main,
                ("compact", "summary", "continue"),
                time + 10,
                layout,
            );
            report(&home, &main, "report", time + 14, layout);
            if with_next {
                say(&home, &main, "next", time + 20, layout);
            }
            let expected_turns = match (layout, with_next) {
                (Layout::V1, false) => "first: open",
                (Layout::V1, true) => "first next: open",
                (Layout::Imported, false) => "first: completed",
                (Layout::Imported, true) => "first next: completed",
            };
            assert_case(
                &home,
                &main,
                layout,
                time,
                expected_turns,
                Some(open_listed),
                &format!("post-summary report, with_next: {with_next}, {layout:?}"),
            );
        }

        // 5. Chained written non-overflow auto compactions keep both prompts in Turn 1.
        let (home, main) = stepped_home(LastStep::Answered, layout, time);
        add_written_auto(
            &home,
            &main,
            ("compact", "summary", "continue"),
            time + 10,
            layout,
        );
        say(&home, &main, "next", time + 20, layout);
        answer(&home, &main, "answer", time + 21, layout);
        add_written_auto(
            &home,
            &main,
            ("compact2", "summary2", "continue2"),
            time + 30,
            layout,
        );
        let expected_turns = match layout {
            Layout::V1 => "first next: open",
            Layout::Imported => "first next: completed",
        };
        assert_case(
            &home,
            &main,
            layout,
            time,
            expected_turns,
            Some(open_listed),
            &format!("chained, {layout:?}"),
        );
    }

    // 6. A later 2.x idle marker after an imported written auto compaction preserves Completed.
    let (home, main) = stepped_home(LastStep::Answered, Layout::Imported, time);
    add_written_auto(
        &home,
        &main,
        ("compact", "summary", "continue"),
        time + 10,
        Layout::Imported,
    );
    let marker = json!({"outcome": "interrupted"});
    add_to_2x(&home, &main, "idle", "idle", time + 100, &marker);
    assert_case(
        &home,
        &main,
        Layout::Imported,
        time,
        "first: completed",
        Some(Listed::Idle),
        "2x idle marker",
    );

    // 7. Staged and committed reverts starting at `meanwhile` drop the later compaction.
    for revert in [Revert::Staged, Revert::Committed] {
        let (home, main) = stepped_home(LastStep::Answered, Layout::Imported, time);
        say_in_both(&home, &main, "meanwhile", time + 2);
        add_written_auto(
            &home,
            &main,
            ("compact", "summary", "continue"),
            time + 10,
            Layout::Imported,
        );
        let read = turns_after_revert(&home, &main, "first", "meanwhile", revert, time + 100);
        assert_eq!(
            read,
            with_the_next_turn("first: completed", revert),
            "{revert:?}"
        );
    }
}

/// A 2.x follow-up prompt appended after a 1.x written non-overflow automatic compaction (directly
/// or after an unanswered 1.x prompt) starts its own Turn instead of merging into Turn 1, in both
/// full and incremental reads.
#[test]
fn a_2x_prompt_after_an_imported_written_auto_compaction_starts_its_own_turn() {
    #[derive(Debug, Clone, Copy)]
    enum FollowUp {
        Interrupted,
        Answered,
        Live,
    }

    let time = now() - 1000;
    for with_queued in [false, true] {
        for follow_up in [FollowUp::Interrupted, FollowUp::Answered, FollowUp::Live] {
            let case = format!("with_queued: {with_queued}, {follow_up:?}");
            let (home, main) = stepped_home(LastStep::Answered, Layout::Imported, time);
            let part = json!({"type": "compaction", "auto": true, "overflow": false});
            send_part_in_1x(&home, &main, "compact", time + 10, &part);
            add_1x_summary_row(
                &home,
                &main,
                "summary",
                Some("compact"),
                (time + 11, Some(time + 12), time + 12),
                (Some("stop"), None),
                &[("prt_summary", json!({"type": "text", "text": "SUMMARY"}))],
            );
            maybe_add_compaction_to_2x(&home, &main, "compact", time + 10, None, Layout::Imported);
            add_synthetic_to_1x(&home, &main, "continue", time + 13, "Continue");
            add_synthetic_to_2x(&home, &main, "continue", time + 13, "Continue");
            let anchor_id = if with_queued {
                say(&home, &main, "queued", time + 20, Layout::Imported);
                "msg_queued"
            } else {
                "msg_summary"
            };

            let first_turn = if with_queued {
                "first queued: completed"
            } else {
                "first: completed"
            };
            say_in_2x(&home, &main, "later", time + 100);
            let (expected_second, expected_listed) = match follow_up {
                FollowUp::Interrupted => {
                    let idle = json!({"outcome": "interrupted"});
                    add_to_2x(&home, &main, "idle", "idle", time + 105, &idle);
                    ("later: interrupted", Listed::Idle)
                }
                FollowUp::Answered => {
                    let step = json!({
                        "finish": "stop",
                        "time": {"created": time + 101, "completed": time + 102},
                        "content": [{"type": "text", "text": "done"}],
                    });
                    add_to_2x(&home, &main, "answer", "assistant", time + 101, &step);
                    let idle = json!({"outcome": "succeeded"});
                    add_to_2x(&home, &main, "idle", "idle", time + 105, &idle);
                    ("later: completed", Listed::Idle)
                }
                FollowUp::Live => {
                    home.execute(&format!(
                        "UPDATE session_v2 SET time_busy = {}, time_idle = {} WHERE id = '{main}'",
                        time + 100,
                        time + 50,
                    ));
                    ("later: open", Listed::Written)
                }
            };

            let events = check_session(&home.reader(), &main);
            assert_eq!(
                turns_from(&events, "first"),
                format!("{first_turn} | {expected_second}"),
                "{case}"
            );
            assert_eq!(listed_as(&home, &main), expected_listed, "{case}");
            assert!(!texts(&events).contains(&"SUMMARY"), "{case}");

            let tail = home
                .reader()
                .read(&main, Some(&Anchor::opencode_message_id(anchor_id)))
                .unwrap();
            assert!(
                matches!(
                    tail.first().map(|told| &told.event.kind),
                    Some(EventKind::TurnStarted { .. })
                ),
                "incremental read from {anchor_id} must start a Turn, {case}: {tail:?}"
            );
        }
    }
}

/// A user `/compact` requested while or after a written non-overflow automatic compaction runs
/// after a 1.x answer ends Turn 1 where that `/compact` ends, in both `Layout::V1` and
/// `Layout::Imported`, instead of leaving Turn 1 open or merging a follow-up prompt.
#[test]
fn a_compact_after_a_written_auto_compaction_after_an_answer_ends_the_turn() {
    let time = now();
    for layout in [Layout::V1, Layout::Imported] {
        for (req_at, parent) in [(time + 12, "continue"), (time + 14, "asked")] {
            for (finish, error, outcome) in [
                (Some("stop"), None, "completed"),
                (None, Some("MessageAbortedError"), "interrupted"),
                (None, Some("APIError"), "failed"),
                (None, None, "interrupted"),
            ] {
                for next in [
                    AfterCompaction::Nothing,
                    AfterCompaction::Unanswered,
                    AfterCompaction::Answered,
                ] {
                    let case = format!(
                        "{layout:?}, req_at +{}, parent: {parent}, {finish:?}, {error:?}, {next:?}",
                        req_at - time
                    );
                    let (home, main) = stepped_home(LastStep::Answered, layout, time);
                    let part = json!({"type": "compaction", "auto": true, "overflow": false});
                    send_part_in_1x(&home, &main, "compact", time + 10, &part);
                    add_1x_summary_row(
                        &home,
                        &main,
                        "summary",
                        Some("compact"),
                        (time + 11, Some(time + 13), time + 13),
                        (Some("stop"), None),
                        &[("prt_summary", json!({"type": "text", "text": "SUMMARY"}))],
                    );
                    maybe_add_compaction_to_2x(&home, &main, "compact", time + 10, None, layout);
                    ask_for_compaction_in_1x(&home, &main, "asked", req_at);
                    add_synthetic_to_1x(&home, &main, "continue", time + 13, "Continue");
                    if layout == Layout::Imported {
                        add_synthetic_to_2x(&home, &main, "continue", time + 13, "Continue");
                    }
                    add_1x_summary_row(
                        &home,
                        &main,
                        "asked_summary",
                        Some(parent),
                        (time + 15, Some(time + 16), time + 16),
                        (finish, error),
                        &[(
                            "prt_asked_summary",
                            json!({"type": "text", "text": "ASKED_SUMMARY"}),
                        )],
                    );
                    if layout == Layout::Imported {
                        if parent == "asked" {
                            maybe_add_compaction_to_2x(
                                &home, &main, "asked", req_at, error, layout,
                            );
                        } else {
                            add_kept_summary_to_2x(
                                &home,
                                &main,
                                "asked_summary",
                                (time + 15, time + 40),
                                (finish, error),
                            );
                        }
                    }
                    let (expected_turns, expected_listed) = match next {
                        AfterCompaction::Nothing => (format!("first: {outcome}"), Listed::Idle),
                        AfterCompaction::Unanswered => {
                            say(&home, &main, "next", time + 20, layout);
                            let listed = match layout {
                                Layout::V1 => Listed::Written,
                                Layout::Imported => Listed::Idle,
                            };
                            (format!("first: {outcome} | next: open"), listed)
                        }
                        AfterCompaction::Answered => {
                            say(&home, &main, "next", time + 20, layout);
                            answer(&home, &main, "answer", time + 21, layout);
                            (format!("first: {outcome} | next: completed"), Listed::Idle)
                        }
                        _ => unreachable!(),
                    };
                    if layout == Layout::V1 {
                        set_1x_updated(&home, time);
                    }
                    let events = check_session(&home.reader(), &main);
                    assert_eq!(turns_from(&events, "first"), expected_turns, "{case}");
                    assert_eq!(listed_as(&home, &main), expected_listed, "{case}");
                    let seen = texts(&events);
                    assert!(!seen.contains(&"SUMMARY"), "{case}");
                    assert!(!seen.contains(&"ASKED_SUMMARY"), "{case}");
                }
            }
        }
    }
}

/// Adds the 2.x `compaction` row that 2.6.7's import keeps for a compaction request whose paired
/// summary step has `time.completed` and no `error` (including retry-wait stops with no `finish`).
fn maybe_add_compaction_to_2x(
    home: &Home,
    session: &NativeSessionId,
    id: &str,
    time: i64,
    error: Option<&str>,
    layout: Layout,
) {
    if layout == Layout::Imported && error.is_none() {
        let compaction = json!({"time": {"created": time}});
        add_to_2x(home, session, id, "compaction", time, &compaction);
    }
}

fn v2_error_json(error: Option<&str>) -> Option<Value> {
    error.map(|name| {
        let kind = match name {
            "MessageAbortedError" => "aborted",
            "ContextOverflowError" => "provider.invalid-request",
            _ => "provider.error",
        };
        json!({"type": kind, "message": "Overloaded"})
    })
}

/// Adds a 1.x `summary: true` assistant step that 2.6.7's import keeps in `session_message`
/// (because its `parentID` is not a compaction request, or it is a second summary for one).
fn add_kept_summary_to_2x(
    home: &Home,
    session: &NativeSessionId,
    id: &str,
    (created, completed): (i64, i64),
    (finish, error): (Option<&str>, Option<&str>),
) {
    let step = json!({
        "finish": finish, "error": v2_error_json(error),
        "time": {"created": created, "completed": completed},
        "content": [{"type": "text", "text": id}],
    });
    add_to_2x(home, session, id, "assistant", created, &step);
}

/// A summary step that finished with `"unknown"` and no error doesn't stop the run in 1.x, so an
/// imported session keeps going too.
#[test]
fn an_asked_compaction_with_unknown_finish_does_not_stop_its_turn() {
    let time = now() - 1000;
    for layout in [Layout::V1, Layout::Imported] {
        let (home, main) = stepped_home(LastStep::CalledTool, layout, time);
        ask_for_compaction_in_1x(&home, &main, "compact", time + 2);
        let finish = Some("unknown");
        summarize_in_1x(
            &home,
            &main,
            ("summary", "compact"),
            time + 11,
            finish,
            None,
        );
        maybe_add_compaction_to_2x(&home, &main, "compact", time + 2, None, layout);
        let read = turns_after_compaction(&home, &main, time, true, layout);
        assert_eq!(read, "first next: completed", "{layout:?}");
    }
}

/// A revert in 2.x that takes back a `/compact` asked for during a tool call leaves the Turn
/// ending as interrupted where the revert cut it short.
#[test]
fn a_revert_in_2x_takes_back_an_asked_compaction_during_a_tool_call() {
    let time = now() - 1000;
    for (finish, error, _) in summary_endings() {
        for revert in [Revert::Staged, Revert::Committed] {
            let case = format!("{finish:?}, {error:?}, {revert:?}");
            let (home, main) = stepped_home(LastStep::CalledTool, Layout::Imported, time);
            end_in_1x(&home, "last", time + 10);
            say_in_both(&home, &main, "meanwhile", time + 2);
            ask_for_compaction_in_1x(&home, &main, "compact", time + 5);
            summarize_in_1x(
                &home,
                &main,
                ("summary", "compact"),
                time + 11,
                finish,
                error,
            );
            maybe_add_compaction_to_2x(&home, &main, "compact", time + 5, error, Layout::Imported);

            let read = turns_after_revert(&home, &main, "first", "meanwhile", revert, time + 100);
            assert_eq!(
                read,
                with_the_next_turn("first: interrupted", revert),
                "{case}"
            );
        }
    }
}

/// A prompt or report sent around a `/compact` asked for during a tool call matches 1.x's reading
/// once 2.6.7 has imported the session, including summary steps that 2.6.7 keeps because their
/// `parentID` is the prompt or report rather than the compaction request.
#[test]
fn an_imported_prompt_around_an_asked_compaction_matches_1x() {
    let time = now() - 1000;
    for (sent, parent, is_report, expected) in [
        (
            3,
            "compact",
            false,
            "first meanwhile: completed | next: completed",
        ),
        (
            7,
            "meanwhile",
            false,
            "first meanwhile: completed | next: completed",
        ),
        (
            11,
            "meanwhile",
            false,
            "first meanwhile: interrupted | next: completed",
        ),
        (11, "report", true, "first: interrupted | next: completed"),
        (12, "compact", false, "first meanwhile: completed"),
    ] {
        for layout in [Layout::V1, Layout::Imported] {
            let case = format!("sent: {sent}, parent: {parent}, report: {is_report}, {layout:?}");
            let (home, main) = stepped_home(LastStep::CalledTool, layout, time);
            end_in_1x(&home, "last", time + 10);
            ask_for_compaction_in_1x(&home, &main, "compact", time + 5);
            if is_report {
                report_in_1x(&home, &main, "report", time + sent);
                if layout == Layout::Imported {
                    add_synthetic_to_2x(&home, &main, "report", time + sent, REPORT);
                }
            } else {
                say(&home, &main, "meanwhile", time + sent, layout);
            }
            let summary_at = if sent == 11 { time + 12 } else { time + 11 };
            summarize_until_in_1x(
                &home,
                &main,
                ("summary", parent),
                (summary_at, time + 14),
                (Some("stop"), None),
            );
            if layout == Layout::Imported {
                if parent == "compact" {
                    maybe_add_compaction_to_2x(&home, &main, "compact", time + 5, None, layout);
                } else {
                    add_kept_summary_to_2x(
                        &home,
                        &main,
                        "summary",
                        (summary_at, time + 40),
                        (Some("stop"), None),
                    );
                }
            }
            if sent == 12 {
                match layout {
                    Layout::V1 => answer_in_1x(&home, &main, "answer", time + 15),
                    Layout::Imported => answer_in_both(&home, &main, "answer", time + 15),
                }
            }
            let read = turns_after_compaction(&home, &main, time, sent != 12, layout);
            assert_eq!(read, expected, "{case}");
        }
    }
}

/// An aborted, failed, or retry-wait-stopped summary step kept by 2.6.7 (whose `parentID` is a
/// prompt sent during the tool call or `Continue` after an earlier auto-compaction) stays in
/// Turn 1 instead of splitting before the prompt.
#[test]
fn an_imported_unwritten_kept_summary_keeps_meanwhile_in_its_turn() {
    let time = now() - 1000;
    for after_auto in [false, true] {
        for (error, outcome) in unwritten_summaries() {
            let outcome = in_turns_notation(&outcome);
            for layout in [Layout::V1, Layout::Imported] {
                let case = format!("after_auto: {after_auto}, {error:?}, {layout:?}");
                let (home, main) = stepped_home(LastStep::CalledTool, layout, time);
                end_in_1x(&home, "last", time + 10);
                say(&home, &main, "meanwhile", time + 7, layout);
                let parent = if after_auto {
                    let part = json!({"type": "compaction", "auto": true, "overflow": false});
                    send_part_in_1x(&home, &main, "earlier", time + 10, &part);
                    summarize_until_in_1x(
                        &home,
                        &main,
                        ("earlier_summary", "earlier"),
                        (time + 11, time + 20),
                        (Some("stop"), None),
                    );
                    ask_for_compaction_in_1x(&home, &main, "asked", time + 15);
                    add_synthetic_to_1x(&home, &main, "continue", time + 20, "Continue");
                    if layout == Layout::Imported {
                        maybe_add_compaction_to_2x(
                            &home,
                            &main,
                            "earlier",
                            time + 10,
                            None,
                            layout,
                        );
                        add_synthetic_to_2x(&home, &main, "continue", time + 20, "Continue");
                    }
                    "continue"
                } else {
                    ask_for_compaction_in_1x(&home, &main, "compact", time + 5);
                    "meanwhile"
                };
                let times = if after_auto {
                    (time + 21, time + 24)
                } else {
                    (time + 11, time + 14)
                };
                summarize_until_in_1x(&home, &main, ("summary", parent), times, (None, error));
                if layout == Layout::Imported {
                    add_kept_summary_to_2x(
                        &home,
                        &main,
                        "summary",
                        (times.0, time + 40),
                        (None, error),
                    );
                }
                let read = turns_after_compaction(&home, &main, time, true, layout);
                assert_eq!(
                    read,
                    format!("first meanwhile: {outcome} | next: completed"),
                    "{case}"
                );
            }
        }
    }
}

/// A `/compact` asked for while an earlier automatic compaction ran after a tool call still ends
/// that Turn once 2.6.7 has imported the session: when `Continue` is its parent (kept by 2.6.7)
/// and when the request itself is its parent (dropped by 2.6.7).
#[test]
fn an_imported_compaction_asked_for_during_an_earlier_auto_compaction_ends_its_turn() {
    let time = now() - 1000;
    for continues in [true, false] {
        for (finish, error, outcome) in summary_endings() {
            let outcome = in_turns_notation(&outcome);
            for layout in [Layout::V1, Layout::Imported] {
                let case = format!("continues: {continues}, {finish:?}, {error:?}, {layout:?}");
                let (home, main) = stepped_home(LastStep::CalledTool, layout, time);
                end_in_1x(&home, "last", time + 10);
                let part = json!({"type": "compaction", "auto": true, "overflow": false});
                send_part_in_1x(&home, &main, "earlier", time + 10, &part);
                summarize_until_in_1x(
                    &home,
                    &main,
                    ("summary", "earlier"),
                    (time + 11, time + 20),
                    (Some("stop"), None),
                );
                ask_for_compaction_in_1x(&home, &main, "asked", time + 15);
                let parent = if continues {
                    add_synthetic_to_1x(&home, &main, "continue", time + 20, "Continue");
                    "continue"
                } else {
                    "asked"
                };
                summarize_until_in_1x(
                    &home,
                    &main,
                    ("last_summary", parent),
                    (time + 21, time + 30),
                    (finish, error),
                );
                if layout == Layout::Imported {
                    maybe_add_compaction_to_2x(&home, &main, "earlier", time + 10, None, layout);
                    if continues {
                        add_synthetic_to_2x(&home, &main, "continue", time + 20, "Continue");
                        add_kept_summary_to_2x(
                            &home,
                            &main,
                            "last_summary",
                            (time + 21, time + 40),
                            (finish, error),
                        );
                    } else {
                        maybe_add_compaction_to_2x(&home, &main, "asked", time + 15, error, layout);
                    }
                }
                let read = turns_after_compaction(&home, &main, time, true, layout);
                assert_eq!(
                    read,
                    format!("first: {outcome} | next: completed"),
                    "{case}"
                );
            }
        }
    }
}

/// A prompt or report sent while a dropped written summary ran (followed by a second `/compact`
/// so the run did not go on to answer it) starts its own Turn in both layouts rather than merging
/// into Turn 1. The same holds for a written summary that left an earlier post-step prompt
/// unanswered (`completes == false`).
#[test]
fn an_imported_dropped_written_summary_splits_at_its_boundary() {
    let time = now() - 1000;
    for (completes, is_report, expected) in [
        (true, false, "first: completed | meanwhile: completed"),
        (true, true, "first: completed | -: completed"),
        (
            false,
            false,
            "first pre: interrupted | meanwhile: completed",
        ),
    ] {
        for layout in [Layout::V1, Layout::Imported] {
            let case = format!("completes: {completes}, report: {is_report}, {layout:?}");
            let (home, main) = stepped_home(LastStep::CalledTool, layout, time);
            end_in_1x(&home, "last", time + 10);
            ask_for_compaction_in_1x(&home, &main, "compact1", time + 5);
            if !completes {
                say(&home, &main, "pre", time + 10, layout);
            }
            summarize_until_in_1x(
                &home,
                &main,
                ("summary1", "compact1"),
                (time + 11, time + 20),
                (Some("stop"), None),
            );
            if is_report {
                report_in_1x(&home, &main, "report", time + 12);
                if layout == Layout::Imported {
                    add_synthetic_to_2x(&home, &main, "report", time + 12, REPORT);
                }
            } else {
                say(&home, &main, "meanwhile", time + 12, layout);
            }
            ask_for_compaction_in_1x(&home, &main, "compact2", time + 15);
            match layout {
                Layout::V1 => answer_in_1x(&home, &main, "answer", time + 25),
                Layout::Imported => {
                    maybe_add_compaction_to_2x(&home, &main, "compact1", time + 5, None, layout);
                    answer_in_both(&home, &main, "answer", time + 25);
                }
            }
            let read = turns_after_compaction(&home, &main, time, false, layout);
            assert_eq!(read, expected, "{case}");
        }
    }
}

/// A second summary step sharing the same compaction-request `parentID` is kept by 2.6.7, and
/// emits no extra Turn after the first (dropped) summary already ended Turn 1.
#[test]
fn an_imported_duplicate_summary_for_the_same_request_adds_no_turn() {
    let time = now() - 1000;
    for layout in [Layout::V1, Layout::Imported] {
        let (home, main) = stepped_home(LastStep::CalledTool, layout, time);
        end_in_1x(&home, "last", time + 10);
        ask_for_compaction_in_1x(&home, &main, "compact", time + 5);
        summarize_until_in_1x(
            &home,
            &main,
            ("summary1", "compact"),
            (time + 11, time + 20),
            (Some("stop"), None),
        );
        summarize_until_in_1x(
            &home,
            &main,
            ("summary2", "compact"),
            (time + 21, time + 25),
            (Some("stop"), None),
        );
        if layout == Layout::Imported {
            maybe_add_compaction_to_2x(&home, &main, "compact", time + 5, None, layout);
            add_kept_summary_to_2x(
                &home,
                &main,
                "summary2",
                (time + 21, time + 40),
                (Some("stop"), None),
            );
        }
        let read = turns_after_compaction(&home, &main, time, true, layout);
        assert_eq!(read, "first: completed | next: completed", "{layout:?}");
    }
}

/// A dropped written summary ends Turn 1 at its own position even when a pre-compact prompt,
/// subtask command, or background report preceded it, so a later background report still starts
/// Turn 2 in both layouts.
#[test]
fn an_imported_dropped_written_summary_splits_report_turn_after_pre_compact_message() {
    let time = now() - 1000;
    for (pre, expected) in [
        (Next::Prompt, "first meanwhile: completed | -: completed"),
        (Next::Command, "first: completed | -: completed"),
        (Next::Report, "first: completed | -: completed"),
    ] {
        for during_summary in [false, true] {
            for layout in [Layout::V1, Layout::Imported] {
                let case = format!("{pre:?}, during_summary: {during_summary}, {layout:?}");
                let (home, main) = stepped_home(LastStep::CalledTool, layout, time);
                end_in_1x(&home, "last", time + 10);
                match pre {
                    Next::Prompt => say(&home, &main, "meanwhile", time + 3, layout),
                    Next::Command => command_in_1x(&home, &main, "command", time + 3),
                    Next::Report => {
                        report_in_1x(&home, &main, "report1", time + 3);
                        if layout == Layout::Imported {
                            add_synthetic_to_2x(&home, &main, "report1", time + 3, REPORT);
                        }
                    }
                }
                ask_for_compaction_in_1x(&home, &main, "compact", time + 5);
                summarize_until_in_1x(
                    &home,
                    &main,
                    ("summary", "compact"),
                    (time + 11, time + 20),
                    (Some("stop"), None),
                );
                let (report_at, answer_at) = if during_summary {
                    ask_for_compaction_in_1x(&home, &main, "compact2", time + 15);
                    (time + 12, time + 25)
                } else {
                    (time + 70, time + 71)
                };
                report_in_1x(&home, &main, "report2", report_at);
                if layout == Layout::Imported {
                    maybe_add_compaction_to_2x(&home, &main, "compact", time + 5, None, layout);
                    add_synthetic_to_2x(&home, &main, "report2", report_at, REPORT);
                    answer_in_both(&home, &main, "answer", answer_at);
                } else {
                    answer_in_1x(&home, &main, "answer", answer_at);
                }
                let read = turns_after_compaction(&home, &main, time, false, layout);
                assert_eq!(read, expected, "{case}");
            }
        }
    }
}

/// When a post-step prompt shares the same creation millisecond as a dropped written summary
/// (`completes == false`) and sorts before it by message id, the prompt stays in Turn 1 in both
/// layouts.
#[test]
fn an_imported_dropped_written_summary_same_timestamp_as_pre_prompt_keeps_pre_in_turn() {
    let time = now() - 1000;
    for (during_summary, expected) in [
        (false, "first pre: interrupted | next: completed"),
        (true, "first pre: interrupted | meanwhile: completed"),
    ] {
        for layout in [Layout::V1, Layout::Imported] {
            let case = format!("during_summary: {during_summary}, {layout:?}");
            let (home, main) = stepped_home(LastStep::CalledTool, layout, time);
            end_in_1x(&home, "last", time + 10);
            say(&home, &main, "pre", time + 10, layout);
            // When `during_summary` is false, place the request at `time + 10` after `msg_pre` so
            // 1.x does not treat `pre` as a later user message that the run went on to answer.
            let (compact_id, compact_at, summary_id) = if during_summary {
                ("compact1", time + 5, "summary1")
            } else {
                ("z_compact1", time + 10, "z_summary1")
            };
            ask_for_compaction_in_1x(&home, &main, compact_id, compact_at);
            summarize_until_in_1x(
                &home,
                &main,
                (summary_id, compact_id),
                (time + 10, time + 20),
                (Some("stop"), None),
            );
            maybe_add_compaction_to_2x(&home, &main, compact_id, compact_at, None, layout);
            if during_summary {
                say(&home, &main, "meanwhile", time + 12, layout);
                ask_for_compaction_in_1x(&home, &main, "compact2", time + 15);
                match layout {
                    Layout::V1 => answer_in_1x(&home, &main, "answer", time + 25),
                    Layout::Imported => answer_in_both(&home, &main, "answer", time + 25),
                }
            }
            let read = turns_after_compaction(&home, &main, time, !during_summary, layout);
            assert_eq!(read, expected, "{case}");
        }
    }
}

/// A dropped unwritten asked-compaction summary restored at its own position keeps a pre-compact
/// prompt in Turn 1 even when a prompt or report arrives before the summary records its end and
/// starts the next run.
#[test]
fn an_imported_dropped_unwritten_summary_keeps_pre_prompt_in_its_turn() {
    let time = now() - 1000;
    for (error, outcome) in [
        ("MessageAbortedError", "interrupted"),
        ("APIError", "failed"),
    ] {
        for is_report in [false, true] {
            for layout in [Layout::V1, Layout::Imported] {
                let case = format!("{error}, report: {is_report}, {layout:?}");
                let (home, main) = stepped_home(LastStep::CalledTool, layout, time);
                end_in_1x(&home, "last", time + 10);
                say(&home, &main, "pre", time + 3, layout);
                ask_for_compaction_in_1x(&home, &main, "compact", time + 5);
                summarize_until_in_1x(
                    &home,
                    &main,
                    ("summary", "compact"),
                    (time + 11, time + 20),
                    (None, Some(error)),
                );
                if is_report {
                    report_in_1x(&home, &main, "report", time + 15);
                    if layout == Layout::Imported {
                        add_synthetic_to_2x(&home, &main, "report", time + 15, REPORT);
                    }
                } else {
                    say(&home, &main, "next", time + 15, layout);
                }
                match layout {
                    Layout::V1 => answer_in_1x(&home, &main, "answer", time + 25),
                    Layout::Imported => answer_in_both(&home, &main, "answer", time + 25),
                }
                let expected = if is_report {
                    format!("first pre: {outcome} | -: completed")
                } else {
                    format!("first pre: {outcome} | next: completed")
                };
                let read = turns_after_compaction(&home, &main, time, false, layout);
                assert_eq!(read, expected, "{case}");
            }
        }
    }
}

/// A `/compact` asked for during a mid-run summary step after a post-step prompt still ends Turn 1
/// without leaking summary text, both after an auto-compaction (kept or dropped) and in a
/// two-compaction chain.
#[test]
fn an_imported_compaction_asked_during_mid_run_summary_after_post_step_prompt_ends_its_turn() {
    let time = now() - 1000;
    // Member 1: post-step prompt + auto-compaction + `/compact` during the auto-compaction.
    for continues in [true, false] {
        for (finish, error, outcome) in summary_endings() {
            let outcome = in_turns_notation(&left_unanswered(outcome));
            for layout in [Layout::V1, Layout::Imported] {
                let case =
                    format!("auto continues: {continues}, {finish:?}, {error:?}, {layout:?}");
                let (home, main) = stepped_home(LastStep::CalledTool, layout, time);
                end_in_1x(&home, "last", time + 10);
                say(&home, &main, "meanwhile", time + 10, layout);
                let part = json!({"type": "compaction", "auto": true, "overflow": false});
                send_part_in_1x(&home, &main, "earlier", time + 10, &part);
                summarize_until_in_1x(
                    &home,
                    &main,
                    ("earlier_summary", "earlier"),
                    (time + 11, time + 20),
                    (Some("stop"), None),
                );
                ask_for_compaction_in_1x(&home, &main, "asked", time + 15);
                let parent = if continues {
                    add_synthetic_to_1x(&home, &main, "continue", time + 20, "Continue");
                    "continue"
                } else {
                    "asked"
                };
                summarize_until_in_1x(
                    &home,
                    &main,
                    ("last_summary", parent),
                    (time + 21, time + 30),
                    (finish, error),
                );
                if layout == Layout::Imported {
                    maybe_add_compaction_to_2x(&home, &main, "earlier", time + 10, None, layout);
                    if continues {
                        add_synthetic_to_2x(&home, &main, "continue", time + 20, "Continue");
                        add_kept_summary_to_2x(
                            &home,
                            &main,
                            "last_summary",
                            (time + 21, time + 40),
                            (finish, error),
                        );
                    } else {
                        maybe_add_compaction_to_2x(&home, &main, "asked", time + 15, error, layout);
                    }
                }
                say(&home, &main, "next", time + 70, layout);
                match layout {
                    Layout::V1 => {
                        answer_in_1x(&home, &main, "answer", time + 71);
                        set_1x_updated(&home, time);
                    }
                    Layout::Imported => answer_in_both(&home, &main, "answer", time + 71),
                }
                let events = check_session(&home.reader(), &main);
                assert_eq!(
                    turns_from(&events, "first"),
                    format!("first meanwhile: {outcome} | next: completed"),
                    "{case}"
                );
                assert!(!texts(&events).contains(&"last_summary"), "{case}");
            }
        }
    }

    // Member 2: two-compaction chain after a post-step prompt.
    for (finish, error, outcome) in summary_endings() {
        let outcome = in_turns_notation(&left_unanswered(outcome));
        for layout in [Layout::V1, Layout::Imported] {
            let case = format!("chain {finish:?}, {error:?}, {layout:?}");
            let (home, main) = stepped_home(LastStep::CalledTool, layout, time);
            end_in_1x(&home, "last", time + 10);
            ask_for_compaction_in_1x(&home, &main, "compact1", time + 5);
            say(&home, &main, "meanwhile", time + 11, layout);
            summarize_until_in_1x(
                &home,
                &main,
                ("summary1", "meanwhile"),
                (time + 12, time + 20),
                (Some("stop"), None),
            );
            ask_for_compaction_in_1x(&home, &main, "compact2", time + 14);
            say(&home, &main, "prompt2", time + 15, layout);
            summarize_until_in_1x(
                &home,
                &main,
                ("summary2", "prompt2"),
                (time + 21, time + 30),
                (finish, error),
            );
            if layout == Layout::Imported {
                add_kept_summary_to_2x(
                    &home,
                    &main,
                    "summary1",
                    (time + 12, time + 40),
                    (Some("stop"), None),
                );
                add_kept_summary_to_2x(
                    &home,
                    &main,
                    "summary2",
                    (time + 21, time + 41),
                    (finish, error),
                );
            }
            say(&home, &main, "next", time + 70, layout);
            match layout {
                Layout::V1 => {
                    answer_in_1x(&home, &main, "answer", time + 71);
                    set_1x_updated(&home, time);
                }
                Layout::Imported => answer_in_both(&home, &main, "answer", time + 71),
            }
            let events = check_session(&home.reader(), &main);
            assert_eq!(
                turns_from(&events, "first"),
                format!("first meanwhile prompt2: {outcome} | next: completed"),
                "{case}"
            );
            assert!(!texts(&events).contains(&"summary1"), "{case}");
            assert!(!texts(&events).contains(&"summary2"), "{case}");
        }
    }
}

/// Only an overflow explains a step with no `finish`, and a step whose call the user turned down
/// stopped opencode by itself. A compaction that a later prompt's run then starts and that writes
/// no summary does not date their end.
#[test]
fn a_later_runs_compaction_leaves_an_imported_step_that_stopped_opencode_as_it_ended() {
    let time = now() - 1000;
    for last in [LastStep::CutOff, LastStep::Rejected] {
        for (error, outcome) in unwritten_summaries() {
            let outcome = in_turns_notation(&outcome);
            for layout in [Layout::V1, Layout::Imported] {
                let case = format!("{last:?}, {error:?}, {layout:?}");
                let (home, main) = stepped_home(last, layout, time);
                say(&home, &main, "next", time + 70, layout);
                let filled = Filled::CalledTool;
                auto_compaction(&home, &main, filled, time + 80, None, error, layout);

                let read = turns_after_compaction(&home, &main, time, false, layout);
                let (first, later) = read.split_once(" | ").unwrap();
                assert_eq!(first, "first: interrupted", "{case}");
                assert_eq!(later, format!("next: {outcome}"), "{case}");
            }
        }
    }
}

/// A `!command` has no `step-start` in 1.x's rows, which is what tells it from a step of the
/// model's that was cut off.
#[test]
fn a_shell_command_2x_imported_with_its_1x_rows_reads_outside_any_turn() {
    let (home, main) = imported_home();
    let before = home.read(&main).len();
    let time = 1_798_100_000_000_i64;
    run_a_1x_command(&home, &main, time);
    let text = "The following tool was executed by the user";
    add_synthetic_to_2x(&home, &main, "cmd", time, text);
    let step = json!({
        "time": {"created": time, "completed": time},
        "content": [{
            "type": "tool", "id": "call_ran", "name": "bash",
            "state": {
                "status": "completed", "input": {"command": "ls"},
                "content": [{"type": "text", "text": "notes.txt"}],
            },
        }],
    });
    add_to_2x(&home, &main, "ran", "assistant", time + 1, &step);

    let events = home.read(&main);
    assert_eq!(
        shape(&events[before..]),
        ["tool_call_started", "tool_call_finished"]
    );
    assert_tells_the_command(&events);
    check_home(&home.reader());
}

/// A `synthetic` row that 2.x imported from 1.x: text that opencode added by itself.
fn add_synthetic_to_2x(home: &Home, session: &NativeSessionId, id: &str, time: i64, text: &str) {
    let row = json!({"text": text, "time": {"created": time}});
    add_to_2x(home, session, id, "synthetic", time, &row);
}

#[test]
fn an_imported_background_subagents_report_starts_another_turn() {
    let home = Home::recorded(V2);
    let (main, _) = home.main_and_child();
    let before = home.read(&main).len();
    let time = 1_798_100_000_000_i64;
    say_in_2x(&home, &main, "first", time);
    answer_in_2x(&home, &main, "started", time + 1);
    add_synthetic_to_2x(&home, &main, "report", time + 10, REPORT);
    answer_in_2x(&home, &main, "reported", time + 11);

    let events = home.read(&main);
    assert_eq!(
        outcomes(&events[before..]),
        [TurnOutcome::Completed, TurnOutcome::Completed]
    );
    // The report is opencode's own, not a prompt.
    assert_eq!(prompts(&events[before..]), ["first"]);
    check_home(&home.reader());
}

/// Gives a step of a session that 2.x imported the row that 1.x keeps of it, made at `time`. 1.x
/// saw the step end at `ended`, and last wrote the row at `written`, which the import takes for
/// the step's end.
fn keep_in_1x(
    home: &Home,
    session: &NativeSessionId,
    id: &str,
    time: i64,
    finish: impl Into<Option<&'static str>>,
    ended: i64,
    written: i64,
) {
    let finish = finish.into();
    home.load(V1, "session");
    set_import_phase(home, "completed");
    let step = json!({
        "role": "assistant", "finish": finish, "time": {"created": time, "completed": ended},
    });
    say_in_1x(home, session, id, time, &step);
    home.execute(&format!(
        "UPDATE message SET time_updated = {written} WHERE id = 'msg_{id}'"
    ));
}

#[test]
fn an_imported_report_after_a_rejection_starts_a_turn_though_the_step_is_dated_later() {
    let time = 1_798_100_000_000_i64;
    // With and without a second prompt, sent while the step waited for the user.
    for queued in [false, true] {
        let home = Home::recorded(V2);
        let (main, _) = home.main_and_child();
        let before = home.read(&main).len();
        keep_in_1x(
            &home,
            &main,
            "turned_down",
            time + 1,
            "tool-calls",
            time + 3,
            time + 60,
        );
        say_in_2x(&home, &main, "first", time);
        import_a_failed_call(&home, &main, "turned_down", time + 1, time + 60, REJECTED);
        if queued {
            say_in_2x(&home, &main, "meanwhile", time + 2);
        }
        add_synthetic_to_2x(&home, &main, "report", time + 10, REPORT);
        answer_in_2x(&home, &main, "answer", time + 11);

        let events = home.read(&main);
        assert_eq!(
            outcomes(&events[before..]),
            [TurnOutcome::Interrupted, TurnOutcome::Completed],
            "queued: {queued}"
        );
        check_home(&home.reader());
    }
}

/// Only a report splits a Turn: not other text that opencode added, and not what a prompt held
/// beside the user's own text, which the import makes a row of its own.
#[test]
fn an_imported_synthetic_row_that_is_no_report_splits_no_turn() {
    let time = 1_798_100_000_000_i64;
    let shell = "The following tool was executed by the user";
    for (beside_a_prompt, text) in [(false, shell), (true, shell), (true, REPORT)] {
        let home = Home::recorded(V2);
        let (main, _) = home.main_and_child();
        let before = home.read(&main).len();
        say_in_2x(&home, &main, "first", time);
        answer_in_2x(&home, &main, "started", time + 1);
        if beside_a_prompt {
            say_in_2x(&home, &main, "next", time + 10);
        }
        add_synthetic_to_2x(&home, &main, "added", time + 10, text);
        answer_in_2x(&home, &main, "more", time + 11);

        let events = home.read(&main);
        // Each prompt starts a Turn, and nothing else does.
        let turns = if beside_a_prompt { 2 } else { 1 };
        assert_eq!(
            outcomes(&events[before..]),
            vec![TurnOutcome::Completed; turns],
            "{beside_a_prompt}, {text}"
        );
        check_home(&home.reader());
    }
}

/// A 2.x session with 1.x's tables beside it, as a complete import leaves them. A history that 2.x
/// imported has rows in both, under the same ids, except for what the import dropped.
fn imported_home() -> (Home, NativeSessionId) {
    let home = Home::recorded(V2);
    let (main, _) = home.main_and_child();
    home.load(V1, "session");
    set_import_phase(&home, "completed");
    (home, main)
}

fn say_in_both(home: &Home, session: &NativeSessionId, id: &str, time: i64) {
    say_in_1x(home, session, id, time, &json!({"role": "user"}));
    say_in_2x(home, session, id, time);
}

fn answer_in_both(home: &Home, session: &NativeSessionId, id: &str, time: i64) {
    answer_in_1x(home, session, id, time);
    answer_in_2x(home, session, id, time);
}

/// The message that has the model go on after a command's Subagent, which the import keeps.
fn summarize_in_both(home: &Home, session: &NativeSessionId, time: i64) {
    add_synthetic_to_1x(home, session, "summarize", time, SUMMARIZE);
    add_synthetic_to_2x(home, session, "summarize", time, SUMMARIZE);
}

/// Reverts a 2.x session back to the message `msg_{id}`. 2.x first only stages that, and commits it
/// at the next prompt, which deletes its own rows and leaves 1.x's.
fn revert_in_2x(home: &Home, session: &NativeSessionId, id: &str, revert: Revert) {
    match revert {
        Revert::Staged => home.execute(&format!(
            "UPDATE session_v2 SET revert = '{{\"messageID\":\"msg_{id}\"}}' \
             WHERE id = '{session}'"
        )),
        Revert::Committed => home.execute(&format!(
            "DELETE FROM session_message WHERE session_id = '{session}' AND seq >= \
             (SELECT seq FROM session_message WHERE id = 'msg_{id}')"
        )),
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum Revert {
    Staged,
    Committed,
}

/// The texts of each Turn of `events`, which start at a Turn.
fn texts_by_turn(events: &[SessionEvent]) -> Vec<Vec<&str>> {
    events
        .split_inclusive(|told| matches!(told.event.kind, EventKind::TurnFinished { .. }))
        .map(texts)
        .collect()
}

#[test]
fn a_1x_subtask_command_starts_a_turn_of_its_own_once_2x_has_imported_it() {
    let (home, main) = imported_home();
    let before = home.read(&main).len();
    let time = 1_798_100_000_000_i64;
    say_in_both(&home, &main, "first", time);
    answer_in_both(&home, &main, "answer", time + 1);
    // The import drops the command and the step that ran its Subagent.
    command_in_1x(&home, &main, "command", time + 10);
    run_a_subtask_in_1x(&home, &main, "ran", time + 11, None);
    summarize_in_both(&home, &main, time + 13);
    answer_in_both(&home, &main, "reviewed", time + 14);

    let events = home.read(&main);
    assert_eq!(
        outcomes(&events[before..]),
        [TurnOutcome::Completed, TurnOutcome::Completed]
    );
    assert_eq!(prompts_by_turn(&events[before..]), [vec!["first"], vec![]]);
    assert_eq!(texts_by_turn(&events[before..]), [["answer"], ["reviewed"]]);
    assert_eq!(
        shape(&events[before..])[6..],
        [
            "turn_started",
            "tool_call_started",
            "tool_call_finished",
            "assistant_message_started",
            "assistant_text_delta",
            "assistant_message_finished",
            "turn_finished",
        ]
    );
    check_home(&home.reader());
}

/// An interrupted command gets no Summarize message, so the import leaves no trace of it.
#[test]
fn an_imported_subtask_command_that_opencode_was_interrupted_in_ends_as_interrupted() {
    let (home, main) = imported_home();
    let before = home.read(&main).len();
    let time = 1_798_100_000_000_i64;
    command_in_1x(&home, &main, "command", time);
    run_a_subtask_in_1x(&home, &main, "stopped", time + 1, Some(CANCELLED));
    // It only joined the run that the interrupt then ended.
    say_in_both(&home, &main, "meanwhile", time + 2);
    say_in_both(&home, &main, "next", time + 10);
    answer_in_both(&home, &main, "answer", time + 11);

    let events = home.read(&main);
    assert_eq!(
        prompts_by_turn(&events[before..]),
        [["meanwhile"], ["next"]]
    );
    assert_eq!(
        outcomes(&events[before..]),
        [TurnOutcome::Interrupted, TurnOutcome::Completed]
    );
    check_home(&home.reader());
}

/// 2.x's revert deletes its own rows and leaves 1.x's, so a command after what it still has must
/// not come back.
#[test]
fn a_subtask_command_that_2x_reverted_stays_gone() {
    for revert in [Revert::Staged, Revert::Committed] {
        let (home, main) = imported_home();
        let before = home.read(&main).len();
        let time = 1_798_100_000_000_i64;
        say_in_both(&home, &main, "first", time);
        answer_in_both(&home, &main, "answer", time + 1);
        say_in_both(&home, &main, "second", time + 5);
        answer_in_both(&home, &main, "answered", time + 6);
        command_in_1x(&home, &main, "command", time + 10);
        run_a_subtask_in_1x(&home, &main, "ran", time + 11, None);
        summarize_in_both(&home, &main, time + 13);
        answer_in_both(&home, &main, "reviewed", time + 14);
        revert_in_2x(&home, &main, "second", revert);
        if revert == Revert::Committed {
            // What 2.x then ran itself is not in 1.x's tables.
            say_in_2x(&home, &main, "again", time + 30);
            answer_in_2x(&home, &main, "fresh", time + 31);
        }

        let events = home.read(&main);
        let kept: &[&str] = if revert == Revert::Staged {
            &["answer"]
        } else {
            &["answer", "fresh"]
        };
        assert_eq!(texts(&events[before..]), kept, "{revert:?}");
        assert_eq!(
            outcomes(&events[before..]),
            vec![TurnOutcome::Completed; kept.len()],
            "{revert:?}"
        );
        check_home(&home.reader());
    }
}

/// Nothing comes before a command that opened the session, so no revert has taken it back.
#[test]
fn an_imported_subtask_command_that_opened_the_session_is_told() {
    for interrupted in [false, true] {
        let (home, main) = imported_home();
        home.execute(&format!(
            "DELETE FROM session_part WHERE session_id = '{main}'; \
             DELETE FROM session_message WHERE session_id = '{main}'"
        ));
        let time = 1_798_100_000_000_i64;
        command_in_1x(&home, &main, "command", time);
        if interrupted {
            run_a_subtask_in_1x(&home, &main, "stopped", time + 1, Some(CANCELLED));
            // The prompt after it, which 2.x then reverts, so it has no row of 2.x's left.
            say_in_1x(&home, &main, "next", time + 10, &json!({"role": "user"}));
        } else {
            run_a_subtask_in_1x(&home, &main, "ran", time + 1, None);
            summarize_in_both(&home, &main, time + 3);
            answer_in_both(&home, &main, "reviewed", time + 4);
        }

        let events = home.read(&main);
        let outcome = if interrupted {
            TurnOutcome::Interrupted
        } else {
            TurnOutcome::Completed
        };
        assert_eq!(outcomes(&events), [outcome]);
        assert!(shape(&events).contains(&"tool_call_started".to_owned()));
        check_home(&home.reader());
    }
}

/// 2.x can have no row of its own after an interrupted command: the message before it then says
/// whether a revert took it back.
#[test]
fn a_revert_after_an_imported_subtask_command_keeps_it() {
    // A compaction has a row in 2.x only if it wrote its summary.
    for compacted in [None, Some(true), Some(false)] {
        for revert in [Revert::Staged, Revert::Committed] {
            let (home, main) = imported_home();
            let before = home.read(&main).len();
            let time = 1_798_100_000_000_i64;
            say_in_both(&home, &main, "first", time);
            answer_in_both(&home, &main, "answer", time + 1);
            if let Some(succeeded) = compacted {
                let part = json!({"type": "compaction", "auto": false});
                send_part_in_1x(&home, &main, "compact", time + 3, &part);
                let summary = json!({
                    "role": "assistant", "finish": "stop", "summary": true,
                    "time": {"created": time + 4, "completed": time + 5},
                });
                say_in_1x(&home, &main, "summary", time + 4, &summary);
                if succeeded {
                    let row = json!({"status": "completed", "time": {"created": time + 3}});
                    add_to_2x(&home, &main, "compact", "compaction", time + 3, &row);
                }
            }
            command_in_1x(&home, &main, "command", time + 10);
            run_a_subtask_in_1x(&home, &main, "stopped", time + 11, Some(CANCELLED));
            say_in_both(&home, &main, "next", time + 20);
            revert_in_2x(&home, &main, "next", revert);

            let events = home.read(&main);
            assert_eq!(
                outcomes(&events[before..]),
                [TurnOutcome::Completed, TurnOutcome::Interrupted],
                "compacted: {compacted:?}, {revert:?}"
            );
            check_home(&home.reader());
        }
    }
}

/// The Turns from the message `msg_{first}` on once a 2.x session has been reverted back to
/// `msg_{reverted}`, after which 2.x runs the prompt `again` if the revert is committed. Checks that
/// they are the same while `again` still runs, and that the home reads well.
fn turns_after_revert(
    home: &Home,
    session: &NativeSessionId,
    first: &str,
    reverted: &str,
    revert: Revert,
    time: i64,
) -> String {
    revert_in_2x(home, session, reverted, revert);
    if revert == Revert::Committed {
        say_in_2x(home, session, "again", time);
        // While its run goes on, the Turn before it is over all the same.
        home.execute(&format!(
            "UPDATE session_v2 SET time_busy = {time}, time_idle = NULL WHERE id = '{session}'"
        ));
        let running = turns_from(&check_session(&home.reader(), session), first);
        answer_in_2x(home, session, "fresh", time + 1);
        let idle = json!({"outcome": "succeeded"});
        add_to_2x(home, session, "idle", "idle", time + 2, &idle);
        home.execute(&format!(
            "UPDATE session_v2 SET time_idle = {time} + 2 WHERE id = '{session}'"
        ));
        let done = turns_from(&check_session(&home.reader(), session), first);
        assert_eq!(running, done.replace("again: completed", "again: open"));
    }
    check_home(&home.reader());
    turns_from(&home.read(session), first)
}

/// What `turns_after_revert` gives if what the revert left of the Turn before reads as `left`.
fn with_the_next_turn(left: &str, revert: Revert) -> String {
    match revert {
        Revert::Staged => left.to_owned(),
        Revert::Committed => format!("{left} | again: completed"),
    }
}

/// A revert can start at a prompt that was sent while a step of an earlier one's Turn ran. What it
/// leaves of that Turn has no end of its own, and 1.x's rows still hold what followed.
#[test]
fn an_imported_turn_that_a_revert_in_2x_cut_short_ends_as_interrupted() {
    let time = now() - 1000;
    for revert in [Revert::Staged, Revert::Committed] {
        // With and without another prompt that really joined the Turn.
        for joined in [false, true] {
            let (home, main) = imported_home();
            say_in_both(&home, &main, "first", time);
            add_last_step(
                &home,
                &main,
                LastStep::CalledTool,
                time + 1,
                Layout::Imported,
            );
            if joined {
                say_in_both(&home, &main, "joined", time + 2);
            }
            say_in_both(&home, &main, "meanwhile", time + 3);
            answer_in_both(&home, &main, "answer", time + 6);

            let read = turns_after_revert(&home, &main, "first", "meanwhile", revert, time + 100);
            let left = if joined {
                "first joined: interrupted"
            } else {
                "first: interrupted"
            };
            assert_eq!(
                read,
                with_the_next_turn(left, revert),
                "{revert:?}, joined: {joined}"
            );
        }
    }
}

/// The import drops the command and its step, and only 1.x's rows hold them.
#[test]
fn an_imported_subtask_command_that_a_revert_in_2x_cut_short_ends_as_interrupted() {
    let time = now() - 1000;
    for revert in [Revert::Staged, Revert::Committed] {
        let (home, main) = imported_home();
        command_in_1x(&home, &main, "command", time);
        run_a_subtask_in_1x(&home, &main, "ran", time + 1, None);
        say_in_both(&home, &main, "meanwhile", time + 2);
        summarize_in_both(&home, &main, time + 4);
        answer_in_both(&home, &main, "reviewed", time + 5);

        let read = turns_after_revert(&home, &main, "command", "meanwhile", revert, time + 100);
        assert_eq!(
            read,
            with_the_next_turn("-: interrupted", revert),
            "{revert:?}"
        );
    }
}

/// The compaction after a step can say how its run went on or ended, unless the revert took that
/// compaction back too.
#[test]
fn a_revert_in_2x_takes_back_the_compaction_of_an_imported_step() {
    let time = now() - 1000;
    let written = (Some("stop"), None);
    let unwritten = unwritten_summaries().map(|(error, _)| (None, error));
    for (finish, error) in unwritten.into_iter().chain([written]) {
        for (filled, revert) in [Filled::Overflowed, Filled::CalledTool]
            .into_iter()
            .flat_map(|filled| [Revert::Staged, Revert::Committed].map(|revert| (filled, revert)))
        {
            let (home, main) = filled_home(filled, Layout::Imported, time);
            say_in_both(&home, &main, "meanwhile", time + 2);
            let imported = Layout::Imported;
            auto_compaction(&home, &main, filled, time + 10, finish, error, imported);
            if finish.is_some() {
                say_in_both(&home, &main, "replayed", time + 13);
                answer_in_both(&home, &main, "answer", time + 14);
            }

            let read = turns_after_revert(&home, &main, "first", "meanwhile", revert, time + 100);
            assert_eq!(
                read,
                with_the_next_turn("first: interrupted", revert),
                "{filled:?}, {finish:?}, {error:?}, {revert:?}"
            );
        }
    }
}

/// Adds a Turn that 2.x ran itself: the prompt `first`, a step that called a tool, and the prompt
/// `meanwhile`, which joined it, with its answer and the marker that ends the Turn.
fn run_a_2x_turn(home: &Home, session: &NativeSessionId, time: i64) {
    say_in_2x(home, session, "first", time);
    let step = json!({
        "finish": "tool-calls", "time": {"created": time + 1, "completed": time + 3},
        "content": [{"type": "text", "text": "working"}],
    });
    add_to_2x(home, session, "last", "assistant", time + 1, &step);
    say_in_2x(home, session, "meanwhile", time + 4);
    answer_in_2x(home, session, "answer", time + 5);
    let idle = json!({"outcome": "succeeded"});
    add_to_2x(home, session, "idle", "idle", time + 6, &idle);
}

/// A revert is only staged in a session that nothing runs in, whichever opencode wrote it.
#[test]
fn a_turn_that_a_staged_revert_cut_short_ends_as_interrupted_in_a_history_of_either_opencode() {
    let time = now();
    for layout in [V1, V2] {
        let home = Home::recorded(layout);
        let (main, _) = home.main_and_child();
        if layout == V1 {
            let user = json!({"role": "user"});
            say_in_1x(&home, &main, "first", time, &user);
            add_last_step(&home, &main, LastStep::CalledTool, time + 1, Layout::V1);
            say_in_1x(&home, &main, "meanwhile", time + 10, &user);
            answer_in_1x(&home, &main, "answer", time + 11);
            home.execute(&format!(
                "UPDATE session SET revert = '{{\"messageID\":\"msg_meanwhile\"}}' \
                 WHERE id = '{main}'"
            ));
        } else {
            run_a_2x_turn(&home, &main, time);
            revert_in_2x(&home, &main, "meanwhile", Revert::Staged);
        }

        let read = turns_from(&check_session(&home.reader(), &main), "first");
        assert_eq!(read, "first: interrupted", "{layout}");
        assert!(!is_listed_as_being_written(&home, &main), "{layout}");
    }
}

/// Once 2.x has deleted what a revert took back from its own history, the rows left look as if the
/// next prompt had joined the Turn. `docs/agents/harness-quirks.md` says why nothing else tells.
#[test]
fn a_2x_turn_that_a_committed_revert_cut_short_takes_in_the_next_prompt() {
    let time = 1_798_100_000_000_i64;
    let home = Home::recorded(V2);
    let (main, _) = home.main_and_child();
    run_a_2x_turn(&home, &main, time);

    let read = turns_after_revert(
        &home,
        &main,
        "first",
        "meanwhile",
        Revert::Committed,
        time + 100,
    );
    assert_eq!(read, "first again: completed");
}

/// The import keeps a message that holds text beside its subtask, and still drops the step that
/// called `task` for it.
/// A step that the import dropped, and the reader gets back, can be cut off too: one that went on
/// from a command's Subagent to call `task` again.
#[test]
fn a_dropped_step_stopped_during_a_retry_wait_ends_its_turn_once_2x_has_imported_it() {
    let (home, main) = imported_home();
    let before = home.read(&main).len();
    let time = now();
    say_in_both(&home, &main, "earlier", time - 10);
    answer_in_both(&home, &main, "earlier_answer", time - 9);
    command_in_1x(&home, &main, "command", time);
    run_subtask_of_command_in_1x(&home, &main, "command", "ran", time + 1, None);
    run_subtask_of_command_in_1x(&home, &main, "command", "again", time + 4, None);
    home.execute("UPDATE message SET data = json_remove(data, '$.finish') WHERE id = 'msg_again'");
    say_in_both(&home, &main, "next", time + 20);
    answer_in_both(&home, &main, "answer", time + 21);

    let events = home.read(&main);
    assert_eq!(
        outcomes(&events[before..]),
        [
            TurnOutcome::Completed,
            TurnOutcome::Interrupted,
            TurnOutcome::Completed
        ]
    );
    check_home(&home.reader());
}

#[test]
fn a_prompt_with_text_and_a_subtask_gets_back_the_step_the_import_dropped() {
    let (home, main) = imported_home();
    let before = home.read(&main).len();
    let time = 1_798_100_000_000_i64;
    say_in_both(&home, &main, "command", time);
    let part = json!({"type": "subtask", "prompt": "review", "agent": "general"});
    home.execute(&format!(
        "INSERT INTO part VALUES \
         ('prt_subtask', 'msg_command', '{main}', {time}, {time}, '{part}')"
    ));
    run_a_subtask_in_1x(&home, &main, "ran", time + 1, None);
    answer_in_both(&home, &main, "reviewed", time + 4);

    let events = home.read(&main);
    assert_eq!(prompts_by_turn(&events[before..]), [["command"]]);
    assert_eq!(
        shape(&events[before..])[..4],
        [
            "turn_started",
            "user_message",
            "tool_call_started",
            "tool_call_finished",
        ]
    );
    check_home(&home.reader());
}

/// The import skips a message or a part that it can't read, so one neither flags an imported
/// session nor says that a revert took back what follows it.
#[test]
fn an_unreadable_1x_row_leaves_an_imported_session_readable() {
    let (home, main) = imported_home();
    let before = home.read(&main).len();
    let time = 1_798_100_000_000_i64;
    home.execute(&format!(
        "INSERT INTO message VALUES ('msg_bad', '{main}', {time}, {time}, 'not json'); \
         INSERT INTO part VALUES ('prt_bad', 'msg_bad', '{main}', {time}, {time}, 'not json')"
    ));
    command_in_1x(&home, &main, "command", time + 1);
    home.execute(&format!(
        "INSERT INTO part VALUES \
         ('prt_worse', 'msg_command', '{main}', {time}, {time}, 'not json')"
    ));
    run_a_subtask_in_1x(&home, &main, "ran", time + 2, None);
    summarize_in_both(&home, &main, time + 5);
    answer_in_both(&home, &main, "reviewed", time + 6);

    let events = home.read(&main);
    assert_eq!(texts(&events[before..]), ["reviewed"]);
    assert!(shape(&events[before..]).contains(&"tool_call_started".to_owned()));
    check_home(&home.reader());
}

#[test]
fn a_fork_point_names_a_message_the_original_reads_as_events() {
    let home = Home::recorded(V2);
    let (main, _) = home.main_and_child();
    let last = home.read(&main).last().unwrap().event.anchor.clone();
    // An empty prompt just before the end of what was copied, which reads as nothing.
    home.execute(&format!(
        "UPDATE session_message SET seq = 39 WHERE seq = 41; \
         INSERT INTO session_message VALUES \
         ('msg_new', '{main}', 'user', 40, 1798100000000, 1798100000000, '{{\"text\":\"\"}}'); \
         UPDATE session_v2 SET fork_boundary = \
         '{{\"type\":\"through\",\"messageID\":\"msg_new\"}}' \
         WHERE fork_session_id = '{main}'"
    ));

    let at = home
        .discover()
        .into_iter()
        .find_map(|session| session.fork)
        .and_then(|fork| fork.at);
    assert_eq!(at, last);
}

/// Records how far 2.x's import of 1.x's sessions has got.
fn set_import_phase(home: &Home, phase: &str) {
    let state = json!({"phase": phase});
    home.execute(&format!(
        "CREATE TABLE kv (key TEXT PRIMARY KEY, value TEXT NOT NULL); \
         INSERT INTO kv VALUES ('migration.v1-v2', '{state}')"
    ));
}

#[test]
fn sessions_2x_has_not_brought_over_yet_are_read_from_1x() {
    let home = Home::recorded(V2);
    home.load(V1, "session");
    set_import_phase(&home, "sessions");
    let sessions = home.discover();
    assert_eq!(sessions.len(), 5);
    for session in sessions {
        assert!(!home.read(&session.session_id).is_empty());
    }
    check_home(&home.reader());

    // Once it has, what is only in 1.x's tables was deleted since.
    home.execute("UPDATE kv SET value = '{\"phase\":\"completed\"}'");
    assert_eq!(home.discover().len(), 3);
}

#[test]
fn a_staged_revert_hides_what_it_took_back() {
    let home = Home::recorded(V2);
    let fork = home
        .discover()
        .into_iter()
        .find(|session| session.fork.is_some())
        .unwrap()
        .session_id;
    let prompt = home
        .read(&fork)
        .into_iter()
        .rfind(|event| matches!(event.event.kind, EventKind::UserMessage { .. }))
        .and_then(|event| event.event.anchor)
        .unwrap();
    home.execute(&format!(
        "UPDATE session_v2 SET revert = '{{\"messageID\":\"{}\"}}' WHERE id = '{fork}'",
        prompt.value
    ));

    assert!(!texts(&home.read(&fork)).contains(&"ok"));
    check_home(&home.reader());
}

#[test]
fn a_message_that_is_not_json_flags_only_its_session() {
    let home = Home::recorded(V2);
    let (main, child) = home.main_and_child();
    home.execute(&format!(
        "UPDATE session_message SET data = '{{' WHERE session_id = '{child}' AND type = 'user'"
    ));

    let flagged: Vec<NativeSessionId> = home
        .discover()
        .into_iter()
        .filter(|session| matches!(session.flagged, Some(FlagReason::Undecodable { .. })))
        .map(|session| session.session_id)
        .collect();
    assert_eq!(flagged, std::slice::from_ref(&child));
    assert!(matches!(
        home.reader().read(&child, None),
        Err(ReaderError::Flagged(FlagReason::Undecodable { .. }))
    ));
    // The parent still tells that it started it, but not how it ended.
    let shape = shape(&home.read(&main));
    assert!(shape.contains(&"subagent_started".to_owned()));
    assert!(!shape.contains(&"subagent_finished".to_owned()));
    check_home(&home.reader());
}

#[test]
fn a_column_of_the_wrong_type_flags_only_its_session() {
    let home = Home::recorded(V2);
    let (_, child) = home.main_and_child();
    home.execute(&format!(
        "UPDATE session_message SET data = x'00' WHERE session_id = '{child}' AND type = 'user'"
    ));

    let sessions = home.discover();
    assert_eq!(sessions.len(), 3);
    assert_eq!(sessions.iter().filter(|s| s.flagged.is_some()).count(), 1);
}

#[test]
fn a_staged_revert_at_an_unreadable_message_flags_only_its_session() {
    let home = Home::recorded(V2);
    let (main, _) = home.main_and_child();
    let prompt = home.read(&main)[0].event.anchor.clone().unwrap().value;
    home.execute(&format!(
        "UPDATE session_v2 SET revert = '{{\"messageID\":\"{prompt}\"}}' WHERE id = '{main}'; \
         UPDATE session_message SET time_created = x'00' WHERE id = '{prompt}'"
    ));

    let sessions = home.discover();
    assert_eq!(sessions.len(), 3);
    let flagged: Vec<&NativeSessionId> = sessions
        .iter()
        .filter(|session| session.flagged.is_some())
        .map(|session| &session.session_id)
        .collect();
    assert_eq!(flagged, [&main]);
}

#[test]
fn a_message_type_the_reader_does_not_know_is_reported() {
    let home = Home::recorded(V2);
    let (main, _) = home.main_and_child();
    home.execute(&format!(
        "INSERT INTO session_message VALUES \
         ('msg_new', '{main}', 'hologram', 99, 1798100000000, 1798100000000, '{{\"a\":1}}')"
    ));

    let events = home.read(&main);
    let Event { kind, .. } = &events.last().unwrap().event;
    assert_eq!(
        kind,
        &EventKind::Unrecognized {
            wire_type: Some("hologram".to_owned()),
            raw: json!({"a": 1}),
        }
    );
}

#[test]
fn a_home_without_a_database_holds_no_sessions() {
    let home = Home::empty();

    assert_eq!(home.discover(), []);
    assert!(matches!(
        home.reader().read(&NativeSessionId::new("ses_1"), None),
        Err(ReaderError::SessionNotFound(_))
    ));
    assert_eq!(home.files(), BTreeMap::new());
}

#[test]
fn a_database_with_no_session_tables_is_an_error() {
    let home = Home::empty();
    home.execute("CREATE TABLE other (id TEXT)");

    assert!(matches!(
        home.reader().discover(),
        Err(ReaderError::Flagged(FlagReason::Undecodable { .. }))
    ));
}

#[test]
fn reading_an_idle_database_leaves_the_home_as_it_was() {
    let home = Home::recorded(V2);
    home.execute("PRAGMA journal_mode = WAL");
    let before = home.files();
    assert_eq!(before.keys().collect::<Vec<_>>(), ["opencode.db"]);

    let (main, _) = home.main_and_child();
    home.read(&main);

    assert_eq!(home.files(), before);
}

#[test]
fn reading_while_opencode_writes_sees_what_it_committed_and_writes_no_data() {
    let home = Home::recorded(V2);
    let (main, _) = home.main_and_child();
    let writer = home.database();
    writer
        .execute_batch(&format!(
            "PRAGMA journal_mode = WAL; \
             INSERT INTO session_message VALUES \
             ('msg_new', '{main}', 'user', 99, 1798100000000, 1798100000000, \
             '{{\"text\":\"still here\"}}')"
        ))
        .unwrap();
    let before = home.files();

    assert_eq!(prompts(&home.read(&main)).last().unwrap(), &"still here");

    let after = home.files();
    for file in ["opencode.db", "opencode.db-wal"] {
        assert_eq!(after[file], before[file], "{file}");
    }
}

#[test]
fn reading_a_log_that_lost_its_shm_file_leaves_the_home_as_it_was() {
    let home = Home::recorded(V2);
    let (main, _) = home.main_and_child();
    let writer = home.database();
    writer
        .execute_batch(&format!(
            "PRAGMA journal_mode = WAL; \
             INSERT INTO session_message VALUES \
             ('msg_new', '{main}', 'user', 99, 1798100000000, 1798100000000, \
             '{{\"text\":\"still here\"}}')"
        ))
        .unwrap();
    // What a crash or a copy leaves: the database and its log, with nobody holding them.
    let left = Home::empty();
    for file in ["opencode.db", "opencode.db-wal"] {
        fs::copy(home.path.join(file), left.path.join(file)).unwrap();
    }
    let before = left.files();

    assert_eq!(prompts(&left.read(&main)).last().unwrap(), &"still here");

    assert_eq!(left.files(), before);
}

/// The 1.x home of `scenario`, and its top-level session. Every session in it passes the shared
/// checks.
fn recorded_1x(scenario: &str) -> (Home, NativeSessionId) {
    let home = Home::scenario(V1, scenario);
    check_home(&home.reader());
    let main = home
        .discover()
        .into_iter()
        .find(|session| session.parent.is_none())
        .unwrap();
    (home, main.session_id)
}

/// How each Subagent that a read of `session` tells of finished.
fn subagent_outcomes(home: &Home, session: &NativeSessionId) -> Vec<SubagentOutcome> {
    finished(home, session)
        .into_iter()
        .map(|(_, outcome)| outcome)
        .collect()
}

fn failed_calls(events: &[SessionEvent]) -> Vec<Option<Value>> {
    events
        .iter()
        .filter_map(|SessionEvent { event, .. }| match &event.kind {
            EventKind::ToolCallFinished {
                status: ToolCallStatus::Failed,
                result,
                ..
            } => Some(result.clone()),
            _ => None,
        })
        .collect()
}

#[test]
fn a_recorded_1x_rejection_ends_its_turn_as_interrupted() {
    let (home, main) = recorded_1x("rejected");
    let events = home.read(&main);

    assert_eq!(
        outcomes(&events),
        [TurnOutcome::Interrupted, TurnOutcome::Completed]
    );
    assert_eq!(failed_calls(&events), [Some(json!(REJECTED))]);
    let told = shape(&events);
    let ended = told
        .iter()
        .position(|kind| kind == "turn_finished")
        .unwrap();
    assert_eq!(told[ended - 1], "tool_call_finished");
    assert_eq!(told[ended + 1], "turn_started");
}

#[test]
fn a_recorded_1x_rejection_stops_the_subagent_and_its_parent_goes_on() {
    let (home, main) = recorded_1x("rejected-subagent");
    let events = home.read(&main);

    assert_eq!(subagent_outcomes(&home, &main), [SubagentOutcome::Stopped]);
    assert_eq!(outcomes(&events), [TurnOutcome::Completed]);
    let (_, child) = home.main_and_child();
    assert_eq!(failed_calls(&home.read(&child)), [Some(json!(REJECTED))]);
}

#[test]
fn a_recorded_1x_kill_stops_the_subagent_and_interrupts_the_turn() {
    let (home, main) = recorded_1x("killed");
    let events = home.read(&main);

    assert_eq!(
        outcomes(&events),
        [TurnOutcome::Interrupted, TurnOutcome::Completed]
    );
    assert_eq!(subagent_outcomes(&home, &main), [SubagentOutcome::Stopped]);
    // The call that opencode died in never got a result.
    assert_eq!(failed_calls(&events), [None]);
}

#[test]
fn a_recorded_1x_background_subagents_report_starts_another_turn() {
    let (home, main) = recorded_1x("background");
    let events = home.read(&main);

    assert_eq!(
        outcomes(&events),
        [TurnOutcome::Completed, TurnOutcome::Completed]
    );
    assert_eq!(
        subagent_outcomes(&home, &main),
        [SubagentOutcome::Completed]
    );
    // The report is opencode's own, not a prompt.
    assert_eq!(prompts(&events).len(), 1);
    let told = shape(&events);
    let ended = told
        .iter()
        .position(|kind| kind == "turn_finished")
        .unwrap();
    let next = told
        .iter()
        .rposition(|kind| kind == "turn_started")
        .unwrap();
    assert!(ended < next, "{told:?}");
}

/// What a recorded session has to read as.
struct Recorded {
    title: &'static str,
    /// Its Turns, as `turns` gives them.
    turns: &'static str,
    /// How its Subagent ended.
    subagent: Option<SubagentOutcome>,
}

/// The 1.x scenarios that a scripted model answers. The `import` recording holds a session of the
/// same title for each.
const RECORDED_STOPS: [(&str, Recorded); 4] = [
    (
        "retry-stopped",
        Recorded {
            title: "Stopped in a retry wait",
            turns: "Name a colour.: interrupted | Name a tree.: completed",
            subagent: None,
        },
    ),
    // opencode sends the prompt again after the compaction.
    (
        "overflow",
        Recorded {
            title: "Overflowed the context",
            turns: "Name a colour.: completed | Name a tree. Name a tree.: completed",
            subagent: None,
        },
    ),
    (
        "command-disposed",
        Recorded {
            title: "Disposed of during a command",
            turns: "-: interrupted | Name a tree.: completed",
            subagent: Some(SubagentOutcome::Stopped),
        },
    ),
    (
        "command-aborted",
        Recorded {
            title: "Aborted during a command",
            turns: "-: interrupted | Name a tree.: completed",
            subagent: Some(SubagentOutcome::Stopped),
        },
    ),
];

/// Checks what the session with the title of `expected` reads as.
fn assert_reads_as(home: &Home, expected: &Recorded) {
    let title = expected.title;
    let session = home.titled(title);
    assert_eq!(turns(&home.read(&session)), expected.turns, "{title}");
    let subagents = Vec::from_iter(expected.subagent.clone());
    assert_eq!(subagent_outcomes(home, &session), subagents, "{title}");
}

#[test]
fn a_recorded_1x_run_that_was_stopped_or_compacted_ends_its_turn_where_it_ended() {
    for (scenario, expected) in &RECORDED_STOPS {
        let (home, _) = recorded_1x(scenario);
        assert_reads_as(&home, expected);
    }
}

#[test]
fn a_recorded_import_reads_as_the_1x_sessions_it_was_made_from() {
    let imported = Home::scenario(V2, "import");
    check_home(&imported.reader());
    // The same database as 1.x left it.
    let before = Home::scenario(V2, "import");
    before.execute(
        "DROP TABLE session_part; DROP TABLE session_message; DROP TABLE session_v2; DROP TABLE kv",
    );
    check_home(&before.reader());

    let others = [
        Recorded {
            title: "Completed a command",
            turns: "-: completed | Name a tree.: completed",
            subagent: Some(SubagentOutcome::Completed),
        },
        Recorded {
            title: "Stopped in a retry wait after a shell call",
            turns: "Read the notes.: interrupted | Name a tree.: completed",
            subagent: None,
        },
    ];
    let stops = RECORDED_STOPS.map(|(_, expected)| expected);
    for expected in stops.iter().chain(&others) {
        assert_reads_as(&imported, expected);
        assert_reads_as(&before, expected);
    }

    // opencode does the stopped compaction again in the next prompt's run, and then sends the
    // prompt that had overflowed the context once more.
    let title = "Stopped in a compaction's retry wait";
    for home in [&before, &imported] {
        let events = home.read(&home.titled(title));
        assert_eq!(
            turns(&events),
            "Name a colour.: completed | Name a tree.: interrupted | \
             Name a metal. Name a tree.: completed"
        );
        assert_eq!(texts(&events), ["Blue.", "Oak."]);
    }
}

/// How opencode 1.19.6 words the report of a background Subagent.
const REPORT: &str = "<task id=\"ses_child\" state=\"completed\">\n</task>";

/// Adds a user message with one `part`, which may be one the user didn't write, to a 1.x
/// session.
fn send_part_in_1x(home: &Home, session: &NativeSessionId, id: &str, time: i64, part: &Value) {
    let message = json!({"role": "user", "time": {"created": time}});
    home.execute(&format!(
        "INSERT INTO message VALUES ('msg_{id}', '{session}', {time}, {time}, '{message}'); \
         INSERT INTO part VALUES ('prt_{id}', 'msg_{id}', '{session}', {time}, {time}, '{part}')"
    ));
}

/// Adds a message of text that opencode wrote itself to a 1.x session.
fn add_synthetic_to_1x(home: &Home, session: &NativeSessionId, id: &str, time: i64, text: &str) {
    let part = json!({"type": "text", "synthetic": true, "text": text});
    send_part_in_1x(home, session, id, time, &part);
}

/// Adds the report of a background Subagent to a 1.x session.
fn report_in_1x(home: &Home, session: &NativeSessionId, id: &str, time: i64) {
    add_synthetic_to_1x(home, session, id, time, REPORT);
}

#[test]
fn a_1x_report_that_came_during_a_step_that_stopped_opencode_leaves_the_turn_over() {
    let home = Home::recorded(V1);
    let (main, _) = home.main_and_child();
    let before = home.read(&main).len();
    let time = now();
    say_in_1x(&home, &main, "first", time, &json!({"role": "user"}));
    // The report came while the step waited for the user, who then rejected its call, so
    // opencode never answered it.
    fail_a_call_in_1x(
        &home,
        &main,
        "turned_down",
        time + 1,
        "tool-calls",
        REJECTED,
    );
    report_in_1x(&home, &main, "report", time + 2);
    say_in_1x(&home, &main, "next", time + 10, &json!({"role": "user"}));
    answer_in_1x(&home, &main, "answer", time + 11);

    let events = home.read(&main);
    assert_eq!(
        outcomes(&events[before..]),
        [TurnOutcome::Interrupted, TurnOutcome::Completed]
    );
    check_home(&home.reader());
}

/// The outcomes of two kinds of step that stop opencode: one whose call the user rejected, and
/// one that the model's API failed.
fn stopped_outcomes() -> [TurnOutcome; 2] {
    let error = "Overloaded".to_owned();
    [TurnOutcome::Interrupted, TurnOutcome::Failed { error }]
}

/// Adds a prompt to a 1.x session at `time`, and a step that stops opencode with `outcome`,
/// made at `time + 1` and over at `time + 3`.
fn stop_in_1x(home: &Home, session: &NativeSessionId, time: i64, outcome: &TurnOutcome) {
    say_in_1x(home, session, "first", time, &json!({"role": "user"}));
    let TurnOutcome::Failed { error } = outcome else {
        return fail_a_call_in_1x(home, session, "stopped", time + 1, "tool-calls", REJECTED);
    };
    let step = json!({
        "role": "assistant", "error": {"name": "APIError", "data": {"message": error}},
        "time": {"created": time + 1, "completed": time + 3},
    });
    say_in_1x(home, session, "stopped", time + 1, &step);
}

fn is_listed_as_being_written(home: &Home, session: &NativeSessionId) -> bool {
    let sessions = home.discover();
    let found = sessions.iter().find(|found| found.session_id == *session);
    found.unwrap().being_written
}

#[test]
fn a_1x_report_after_a_stopped_step_starts_a_turn_despite_an_earlier_one_during_it() {
    for outcome in stopped_outcomes() {
        let home = Home::recorded(V1);
        let (main, _) = home.main_and_child();
        let before = home.read(&main).len();
        let time = now();
        stop_in_1x(&home, &main, time, &outcome);
        report_in_1x(&home, &main, "during", time + 2);
        report_in_1x(&home, &main, "after", time + 10);
        set_1x_updated(&home, time);

        // The later report woke the session, which has yet to answer it.
        let events = home.read(&main);
        assert_eq!(outcomes(&events[before..]), std::slice::from_ref(&outcome));
        assert!(is_listed_as_being_written(&home, &main));

        answer_in_1x(&home, &main, "answer", time + 11);
        let events = home.read(&main);
        assert_eq!(
            outcomes(&events[before..]),
            [outcome, TurnOutcome::Completed]
        );
        check_home(&home.reader());
    }
}

/// Adds a prompt to a 1.x session at `time`, a step that stops opencode with `outcome`, and a
/// second prompt sent at `time + 2`, while the step ran.
fn prompt_during_a_stopped_step_in_1x(
    home: &Home,
    session: &NativeSessionId,
    time: i64,
    outcome: &TurnOutcome,
) {
    stop_in_1x(home, session, time, outcome);
    say_in_1x(
        home,
        session,
        "meanwhile",
        time + 2,
        &json!({"role": "user"}),
    );
}

/// The prompts of each Turn of `events`, which start at a Turn.
fn prompts_by_turn(events: &[SessionEvent]) -> Vec<Vec<&str>> {
    events
        .split_inclusive(|told| matches!(told.event.kind, EventKind::TurnFinished { .. }))
        .map(prompts)
        .collect()
}

#[test]
fn a_1x_prompt_sent_after_a_stopped_step_ended_starts_its_own_turn() {
    for outcome in stopped_outcomes() {
        let home = Home::recorded(V1);
        let (main, _) = home.main_and_child();
        let before = home.read(&main).len();
        let time = now();
        prompt_during_a_stopped_step_in_1x(&home, &main, time, &outcome);
        say_in_1x(&home, &main, "next", time + 10, &json!({"role": "user"}));
        answer_in_1x(&home, &main, "answer", time + 11);

        let events = home.read(&main);
        assert_eq!(
            prompts_by_turn(&events[before..]),
            [vec!["first", "meanwhile"], vec!["next"]]
        );
        assert_eq!(
            outcomes(&events[before..]),
            [outcome, TurnOutcome::Completed]
        );
        check_home(&home.reader());
    }
}

#[test]
fn a_1x_report_after_a_stopped_step_starts_a_turn_despite_a_prompt_sent_before_it() {
    for outcome in stopped_outcomes() {
        let home = Home::recorded(V1);
        let (main, _) = home.main_and_child();
        let before = home.read(&main).len();
        let time = now();
        prompt_during_a_stopped_step_in_1x(&home, &main, time, &outcome);
        report_in_1x(&home, &main, "report", time + 10);
        set_1x_updated(&home, time);

        // The report woke the session, which has yet to answer it.
        let events = home.read(&main);
        assert_eq!(outcomes(&events[before..]), std::slice::from_ref(&outcome));
        assert!(is_listed_as_being_written(&home, &main));
        check_home(&home.reader());

        answer_in_1x(&home, &main, "answer", time + 11);
        let events = home.read(&main);
        assert_eq!(
            outcomes(&events[before..]),
            [outcome, TurnOutcome::Completed]
        );
        // The stopped step ended the run that the second prompt had joined.
        assert_eq!(
            prompts_by_turn(&events[before..]),
            [vec!["first", "meanwhile"], vec![]]
        );
        check_home(&home.reader());
    }
}

#[test]
fn a_1x_report_during_a_stopped_step_does_not_split_its_turn() {
    for outcome in stopped_outcomes() {
        let home = Home::recorded(V1);
        let (main, _) = home.main_and_child();
        let time = now();
        prompt_during_a_stopped_step_in_1x(&home, &main, time, &outcome);
        let unreported = home.read(&main);
        report_in_1x(&home, &main, "report", time + 2);

        assert_eq!(home.read(&main), unreported);
        check_home(&home.reader());
    }
}

#[test]
fn a_1x_prompt_sent_while_an_aborted_step_cleaned_up_and_answered_starts_its_own_turn() {
    let home = Home::recorded(V1);
    let (main, _) = home.main_and_child();
    let before = home.read(&main).len();
    let time = now();
    say_in_1x(&home, &main, "first", time, &json!({"role": "user"}));
    // opencode is idle once the user stops it, before it records that the step ended.
    let step = json!({
        "role": "assistant",
        "error": {"name": "MessageAbortedError", "data": {"message": "Aborted"}},
        "time": {"created": time + 1, "completed": time + 40},
    });
    say_in_1x(&home, &main, "aborted", time + 1, &step);
    say_in_1x(
        &home,
        &main,
        "meanwhile",
        time + 20,
        &json!({"role": "user"}),
    );
    answer_in_1x(&home, &main, "answer", time + 21);

    let events = home.read(&main);
    assert_eq!(
        prompts_by_turn(&events[before..]),
        [["first"], ["meanwhile"]]
    );
    assert_eq!(
        outcomes(&events[before..]),
        [TurnOutcome::Interrupted, TurnOutcome::Completed]
    );
    check_home(&home.reader());
}

#[test]
fn a_1x_report_dated_before_a_failed_or_aborted_step_ended_and_answered_starts_its_own_turn() {
    let error = "Overloaded".to_owned();
    // opencode is idle before it records that an aborted step ended, and it dates a report before
    // it saves it, so the run of a failed step can end in between.
    for (name, outcome, reported, answered) in [
        ("MessageAbortedError", TurnOutcome::Interrupted, 20, 21),
        ("APIError", TurnOutcome::Failed { error }, 39, 46),
    ] {
        let home = Home::recorded(V1);
        let (main, _) = home.main_and_child();
        let before = home.read(&main).len();
        let time = now();
        say_in_1x(&home, &main, "first", time, &json!({"role": "user"}));
        let step = json!({
            "role": "assistant",
            "error": {"name": name, "data": {"message": "Overloaded"}},
            "time": {"created": time + 1, "completed": time + 40},
        });
        say_in_1x(&home, &main, "stopped", time + 1, &step);
        report_in_1x(&home, &main, "report", time + reported);
        set_1x_updated(&home, time);
        let events = home.read(&main);
        assert_eq!(outcomes(&events[before..]), std::slice::from_ref(&outcome));
        assert!(!is_listed_as_being_written(&home, &main));

        answer_in_1x(&home, &main, "answer", time + answered);
        let events = home.read(&main);
        assert_eq!(
            outcomes(&events[before..]),
            [outcome, TurnOutcome::Completed]
        );
        assert_eq!(prompts_by_turn(&events[before..]), [vec!["first"], vec![]]);
        check_home(&home.reader());
    }
}

/// Adds what 1.x stores for a command that runs a Subagent, such as `/review`: a message whose
/// only part is a `subtask`.
fn command_in_1x(home: &Home, session: &NativeSessionId, id: &str, time: i64) {
    let part = json!({
        "type": "subtask", "prompt": "review", "agent": "general", "command": "review",
    });
    send_part_in_1x(home, session, id, time, &part);
}

#[test]
fn a_1x_subtask_command_starts_a_turn_of_its_own() {
    let home = Home::recorded(V1);
    let (main, _) = home.main_and_child();
    let before = home.read(&main).len();
    let time = now();
    say_in_1x(&home, &main, "first", time, &json!({"role": "user"}));
    answer_in_1x(&home, &main, "answer", time + 1);
    let read = home.read(&main);
    let anchor = read.last().unwrap().event.anchor.clone().unwrap();
    set_1x_updated(&home, time);
    assert!(!is_listed_as_being_written(&home, &main));

    command_in_1x(&home, &main, "command", time + 10);
    set_1x_updated(&home, time);
    assert!(is_listed_as_being_written(&home, &main));
    let rest = home.reader().read(&main, Some(&anchor)).unwrap();
    assert_eq!(shape(&rest), ["turn_started"]);

    answer_in_1x(&home, &main, "reviewed", time + 11);
    let events = home.read(&main);
    assert_eq!(prompts_by_turn(&events[before..]), [vec!["first"], vec![]]);
    assert_eq!(
        outcomes(&events[before..]),
        [TurnOutcome::Completed, TurnOutcome::Completed]
    );
    let rest = home.reader().read(&main, Some(&anchor)).unwrap();
    assert_eq!(
        shape(&rest),
        [
            "turn_started",
            "assistant_message_started",
            "assistant_text_delta",
            "assistant_message_finished",
            "turn_finished",
        ]
    );
    check_home(&home.reader());
}

/// What opencode 1.19.6 adds after the subtask of a command, to have the model go on.
const SUMMARIZE: &str = "Summarize the task tool output above and continue with your task.";

#[test]
fn what_opencode_adds_while_it_runs_a_1x_subtask_command_does_not_split_its_turn() {
    let home = Home::recorded(V1);
    let (main, _) = home.main_and_child();
    let before = home.read(&main).len();
    let time = now();
    say_in_1x(&home, &main, "first", time, &json!({"role": "user"}));
    answer_in_1x(&home, &main, "answer", time + 1);
    command_in_1x(&home, &main, "command", time + 10);
    // The step that runs the subtask, and the message that has the model go on after it.
    let step = json!({
        "role": "assistant", "finish": "tool-calls",
        "time": {"created": time + 11, "completed": time + 12},
    });
    say_in_1x(&home, &main, "ran", time + 11, &step);
    add_synthetic_to_1x(&home, &main, "summarize", time + 13, SUMMARIZE);
    // A compaction in the middle of the run: its request, its summary and its nudge.
    let part = json!({"type": "compaction", "auto": true});
    send_part_in_1x(&home, &main, "compact", time + 14, &part);
    let summary = json!({
        "role": "assistant", "finish": "stop", "summary": true,
        "time": {"created": time + 15, "completed": time + 15},
    });
    say_in_1x(&home, &main, "summary", time + 15, &summary);
    add_synthetic_to_1x(
        &home,
        &main,
        "continue",
        time + 16,
        "Continue if you have next steps",
    );
    set_1x_updated(&home, time);

    let events = home.read(&main);
    assert_eq!(outcomes(&events[before..]), [TurnOutcome::Completed]);
    assert!(is_listed_as_being_written(&home, &main));

    answer_in_1x(&home, &main, "reviewed", time + 17);
    let events = home.read(&main);
    assert_eq!(
        outcomes(&events[before..]),
        [TurnOutcome::Completed, TurnOutcome::Completed]
    );
    check_home(&home.reader());
}

#[test]
fn a_1x_subtask_command_sent_while_a_step_answered_stays_in_its_turn() {
    // opencode can record why a step finished before it records that the step ended.
    for ended in [true, false] {
        let home = Home::recorded(V1);
        let (main, _) = home.main_and_child();
        let before = home.read(&main).len();
        let time = now();
        say_in_1x(&home, &main, "first", time, &json!({"role": "user"}));
        let step = json!({
            "role": "assistant", "finish": "stop",
            "time": {"created": time + 1, "completed": ended.then_some(time + 3)},
        });
        say_in_1x(&home, &main, "working", time + 1, &step);
        command_in_1x(&home, &main, "command", time + 2);
        set_1x_updated(&home, time);

        // The same run has yet to run the command.
        let events = home.read(&main);
        assert_eq!(outcomes(&events[before..]), [], "ended: {ended}");
        assert!(is_listed_as_being_written(&home, &main));
        check_home(&home.reader());

        home.execute(&format!(
            "UPDATE message SET data = json_set(data, '$.time.completed', {time} + 3) \
             WHERE id = 'msg_working'"
        ));
        answer_in_1x(&home, &main, "reviewed", time + 4);
        let events = home.read(&main);
        assert_eq!(outcomes(&events[before..]), [TurnOutcome::Completed]);
        check_home(&home.reader());
    }
}

#[test]
fn a_1x_subtask_command_that_opencode_died_before_running_leaves_no_turn_open() {
    let home = Home::recorded(V1);
    let (main, _) = home.main_and_child();
    let before = home.read(&main).len();
    // Long enough ago that the session isn't being written.
    let time = now() - 24 * 60 * 60 * 1000;
    say_in_1x(&home, &main, "first", time, &json!({"role": "user"}));
    let step = json!({"role": "assistant", "finish": "stop", "time": {"created": time + 1}});
    say_in_1x(&home, &main, "working", time + 1, &step);
    command_in_1x(&home, &main, "command", time + 2);
    set_1x_updated(&home, time);

    let events = home.read(&main);
    assert_eq!(outcomes(&events[before..]), [TurnOutcome::Completed]);
    assert_eq!(shape(&events).last().unwrap(), "turn_finished");
    check_home(&home.reader());
}

#[test]
fn a_1x_subtask_command_sent_while_an_aborted_step_cleaned_up_starts_its_own_turn() {
    let home = Home::recorded(V1);
    let (main, _) = home.main_and_child();
    let before = home.read(&main).len();
    let time = now();
    say_in_1x(&home, &main, "first", time, &json!({"role": "user"}));
    // opencode is idle once the user stops it, before it records that the step ended.
    let step = json!({
        "role": "assistant",
        "error": {"name": "MessageAbortedError", "data": {"message": "Aborted"}},
        "time": {"created": time + 1, "completed": time + 40},
    });
    say_in_1x(&home, &main, "aborted", time + 1, &step);
    command_in_1x(&home, &main, "command", time + 20);
    answer_in_1x(&home, &main, "reviewed", time + 21);

    let events = home.read(&main);
    assert_eq!(
        outcomes(&events[before..]),
        [TurnOutcome::Interrupted, TurnOutcome::Completed]
    );
    check_home(&home.reader());
}

#[test]
fn a_1x_subtask_command_shows_that_a_subagent_whose_process_died_has_stopped() {
    let home = Home::recorded(V1);
    let (main, _) = home.main_and_child();
    kill_during_the_1x_task_call(&home, 0);
    assert_eq!(finished(&home, &main), []);

    command_in_1x(&home, &main, "command", now());

    let [(_, outcome)] = &finished(&home, &main)[..] else {
        panic!("{:?}", shape(&home.read(&main)));
    };
    assert_eq!(outcome, &SubagentOutcome::Stopped);
    check_home(&home.reader());
}

#[test]
fn a_1x_prompt_sent_during_a_stopped_step_stays_in_its_turn_before_a_subtask_command() {
    for outcome in stopped_outcomes() {
        let home = Home::recorded(V1);
        let (main, _) = home.main_and_child();
        let before = home.read(&main).len();
        let time = now();
        prompt_during_a_stopped_step_in_1x(&home, &main, time, &outcome);
        // The command wakes opencode. The second prompt had only joined the run that ended.
        command_in_1x(&home, &main, "command", time + 10);
        set_1x_updated(&home, time);

        let events = home.read(&main);
        assert_eq!(outcomes(&events[before..]), std::slice::from_ref(&outcome));
        assert!(is_listed_as_being_written(&home, &main));
        check_home(&home.reader());

        answer_in_1x(&home, &main, "reviewed", time + 11);
        let events = home.read(&main);
        assert_eq!(
            prompts_by_turn(&events[before..]),
            [vec!["first", "meanwhile"], vec![]]
        );
        assert_eq!(
            outcomes(&events[before..]),
            [outcome, TurnOutcome::Completed]
        );
        check_home(&home.reader());
    }
}

#[test]
fn a_1x_prompt_sent_after_the_rejection_but_before_its_step_ended_joins_its_turn() {
    let home = Home::recorded(V1);
    let (main, _) = home.main_and_child();
    let before = home.read(&main).len();
    let time = now();
    stop_in_1x(&home, &main, time, &TurnOutcome::Interrupted);
    // Another call kept the step running after the user turned one down.
    home.execute(&format!(
        "UPDATE message SET data = json_set(data, '$.time.completed', {time} + 60) \
         WHERE id = 'msg_stopped'"
    ));
    say_in_1x(
        &home,
        &main,
        "meanwhile",
        time + 10,
        &json!({"role": "user"}),
    );
    set_1x_updated(&home, time);

    let events = home.read(&main);
    assert_eq!(prompts_by_turn(&events[before..]), [["first", "meanwhile"]]);
    assert_eq!(outcomes(&events[before..]), [TurnOutcome::Interrupted]);
    assert!(!is_listed_as_being_written(&home, &main));
    check_home(&home.reader());

    // A report that wakes the session starts a Turn without the prompt.
    report_in_1x(&home, &main, "report", time + 70);
    answer_in_1x(&home, &main, "answer", time + 71);
    let events = home.read(&main);
    assert_eq!(
        prompts_by_turn(&events[before..]),
        [vec!["first", "meanwhile"], vec![]]
    );
    assert_eq!(
        outcomes(&events[before..]),
        [TurnOutcome::Interrupted, TurnOutcome::Completed]
    );
    check_home(&home.reader());
}

/// Adds a step of a 1.x session made at `time` and over at `time + 4`, with neither a `finish`
/// nor an error. A stop while opencode waits to retry a request leaves one.
fn end_without_finish_in_1x(home: &Home, session: &NativeSessionId, id: &str, time: i64) {
    let step = json!({"role": "assistant", "time": {"created": time, "completed": time + 4}});
    say_in_1x(home, session, id, time, &step);
}

#[test]
fn a_1x_turn_that_the_user_stopped_during_a_retry_wait_ends_at_the_next_prompt() {
    let home = Home::recorded(V1);
    let (main, _) = home.main_and_child();
    let before = home.read(&main).len();
    let time = now();
    say_in_1x(&home, &main, "first", time, &json!({"role": "user"}));
    end_without_finish_in_1x(&home, &main, "stopped", time + 1);

    let events = home.read(&main);
    assert_eq!(shape(&events).last().unwrap(), "turn_finished");
    assert_eq!(outcomes(&events[before..]), [TurnOutcome::Interrupted]);
    assert!(!is_listed_as_being_written(&home, &main));
    check_home(&home.reader());

    say_in_1x(&home, &main, "next", time + 10, &json!({"role": "user"}));
    answer_in_1x(&home, &main, "answer", time + 11);
    let events = home.read(&main);
    assert_eq!(
        prompts_by_turn(&events[before..]),
        [vec!["first"], vec!["next"]]
    );
    assert_eq!(
        outcomes(&events[before..]),
        [TurnOutcome::Interrupted, TurnOutcome::Completed]
    );
    check_home(&home.reader());
}

#[test]
fn a_1x_step_that_only_called_the_shell_before_the_user_stopped_a_retry_wait_is_no_command() {
    // What the call is left with, by whether it was over when the user stopped.
    for call_state in [
        json!({"status": "completed", "input": {"command": "ls"}, "output": "notes.txt"}),
        json!({"status": "error", "input": {"command": "ls"}, "error": "Tool execution aborted"}),
    ] {
        let home = Home::recorded(V1);
        let (main, _) = home.main_and_child();
        let before = home.read(&main).len();
        let time = now();
        say_in_1x(&home, &main, "first", time, &json!({"role": "user"}));
        let step =
            json!({"role": "assistant", "time": {"created": time + 1, "completed": time + 5}});
        // A step of the model's starts with `step-start`, which a `!command` has none of.
        let start = json!({"type": "step-start"});
        let call =
            json!({"type": "tool", "tool": "bash", "callID": "call_cut", "state": call_state});
        home.execute(&format!(
            "INSERT INTO message VALUES ('msg_stopped', '{main}', {time} + 1, {time} + 1, '{step}'); \
             INSERT INTO part VALUES \
             ('prt_stopped_0', 'msg_stopped', '{main}', {time}, {time}, '{start}'), \
             ('prt_stopped_1', 'msg_stopped', '{main}', {time}, {time}, '{call}')"
        ));

        let events = home.read(&main);
        assert_eq!(outcomes(&events[before..]), [TurnOutcome::Interrupted]);
        assert!(!is_listed_as_being_written(&home, &main));
        check_home(&home.reader());

        say_in_1x(&home, &main, "next", time + 10, &json!({"role": "user"}));
        answer_in_1x(&home, &main, "answer", time + 11);
        let events = home.read(&main);
        assert_eq!(
            prompts_by_turn(&events[before..]),
            [vec!["first"], vec!["next"]]
        );
        assert_eq!(
            outcomes(&events[before..]),
            [TurnOutcome::Interrupted, TurnOutcome::Completed]
        );
        check_home(&home.reader());
    }
}

#[test]
fn a_1x_context_overflow_and_the_replay_of_its_prompt_stay_in_one_turn() {
    // With and without a prompt sent while the step ran, which the compaction then replays.
    for sent_meanwhile in [false, true] {
        let home = Home::recorded(V1);
        let (main, _) = home.main_and_child();
        let before = home.read(&main).len();
        let time = now();
        say_in_1x(&home, &main, "first", time, &json!({"role": "user"}));
        end_without_finish_in_1x(&home, &main, "overflowed", time + 1);
        let mut prompts = vec!["first"];
        if sent_meanwhile {
            say_in_1x(
                &home,
                &main,
                "meanwhile",
                time + 2,
                &json!({"role": "user"}),
            );
            prompts.push("meanwhile");
        }
        // What 1.x writes to compact the session before it goes on.
        let part = json!({"type": "compaction", "auto": true, "overflow": true});
        send_part_in_1x(&home, &main, "compact", time + 10, &part);
        set_1x_updated(&home, time);
        assert_eq!(outcomes(&home.read(&main)[before..]), []);
        assert!(is_listed_as_being_written(&home, &main));

        summarize_in_1x(
            &home,
            &main,
            ("summary", "compact"),
            time + 11,
            Some("stop"),
            None,
        );
        say_in_1x(
            &home,
            &main,
            "replayed",
            time + 13,
            &json!({"role": "user"}),
        );
        set_1x_updated(&home, time);
        prompts.push("replayed");
        assert_eq!(outcomes(&home.read(&main)[before..]), []);
        assert!(is_listed_as_being_written(&home, &main));

        answer_in_1x(&home, &main, "answer", time + 14);
        let events = home.read(&main);
        assert_eq!(prompts_by_turn(&events[before..]), [prompts]);
        assert_eq!(texts(&events[before..]), ["overflowed", "answer"]);
        assert_eq!(outcomes(&events[before..]), [TurnOutcome::Completed]);
        check_home(&home.reader());
    }
}

/// Adds a summary step of a 1.x compaction, made at `time` and over at `time + 1`, with
/// `finish` and an error named `error`. It holds the text `id`. One that wrote its summary has a
/// `finish` and no error. Its `parent` is the message that its run took it on: the compaction's
/// request or, once 1.x does it again, the latest prompt.
fn summarize_in_1x(
    home: &Home,
    session: &NativeSessionId,
    (id, parent): (&str, &str),
    time: i64,
    finish: Option<&str>,
    error: Option<&str>,
) {
    let error = error.map(|name| json!({"name": name, "data": {"message": "Overloaded"}}));
    let step = json!({
        "role": "assistant", "parentID": format!("msg_{parent}"), "summary": true,
        "finish": finish, "error": error,
        "time": {"created": time, "completed": time + 1},
    });
    say_in_1x(home, session, id, time, &step);
}

/// The ways a 1.x summary step ends without writing its summary, as the name of its error if it
/// has one, each with how that ends its Turn: stopped during a retry wait, aborted, or failed.
fn unwritten_summaries() -> [(Option<&'static str>, TurnOutcome); 3] {
    let error = "Overloaded".to_owned();
    [
        (None, TurnOutcome::Interrupted),
        (Some("MessageAbortedError"), TurnOutcome::Interrupted),
        (Some("APIError"), TurnOutcome::Failed { error }),
    ]
}

#[test]
fn a_1x_compaction_that_never_wrote_its_summary_ignores_an_earlier_completed_compaction() {
    for (error, outcome) in unwritten_summaries() {
        let home = Home::recorded(V1);
        let (main, _) = home.main_and_child();
        let part = json!({"type": "compaction", "auto": false});
        send_part_in_1x(&home, &main, "asked", now() - 10, &part);
        let finish = Some("stop");
        summarize_in_1x(&home, &main, ("done", "asked"), now() - 9, finish, None);
        let before = home.read(&main).len();
        let time = now();
        say_in_1x(&home, &main, "first", time, &json!({"role": "user"}));
        let step = json!({
            "role": "assistant", "finish": "tool-calls",
            "time": {"created": time + 1, "completed": time + 5},
        });
        say_in_1x(&home, &main, "filled", time + 1, &step);
        let part = json!({"type": "compaction", "auto": true, "overflow": false});
        send_part_in_1x(&home, &main, "compact", time + 10, &part);
        summarize_in_1x(&home, &main, ("summary", "compact"), time + 11, None, error);
        set_1x_updated(&home, time);

        let events = home.read(&main);
        assert_eq!(outcomes(&events[before..]), std::slice::from_ref(&outcome));
        assert_eq!(shape(&events).last().unwrap(), "turn_finished");
        assert!(!is_listed_as_being_written(&home, &main));
        check_home(&home.reader());

        // 1.x runs the compaction again for the next prompt, with no new request.
        say_in_1x(&home, &main, "next", time + 20, &json!({"role": "user"}));
        summarize_in_1x(
            &home,
            &main,
            ("again", "next"),
            time + 21,
            Some("stop"),
            None,
        );
        add_synthetic_to_1x(&home, &main, "continue", time + 23, "Continue");
        answer_in_1x(&home, &main, "answer", time + 24);
        let events = home.read(&main);
        assert_eq!(
            prompts_by_turn(&events[before..]),
            [vec!["first"], vec!["next"]]
        );
        assert_eq!(
            texts_by_turn(&events[before..]),
            [vec!["filled"], vec!["answer"]]
        );
        assert_eq!(
            outcomes(&events[before..]),
            [outcome, TurnOutcome::Completed]
        );
        check_home(&home.reader());
    }
}

#[test]
fn a_1x_compaction_the_user_asked_for_opens_no_turn_and_leaves_an_earlier_one_as_it_was() {
    // The earlier Turn's step: an answer, or one stopped during a retry wait.
    for (finish, outcome) in [
        (Some("stop"), TurnOutcome::Completed),
        (None, TurnOutcome::Interrupted),
    ] {
        // No summary step yet, one that wrote its summary, or one that didn't.
        let written = (Some("stop"), None);
        let unwritten = unwritten_summaries().map(|(error, _)| Some((None, error)));
        for (summary, asked_at) in [None, Some(written)]
            .into_iter()
            .chain(unwritten)
            .flat_map(|summary| [3, 10].map(|asked_at| (summary, asked_at)))
        {
            let home = Home::recorded(V1);
            let (main, _) = home.main_and_child();
            let before = home.read(&main).len();
            let time = now();
            say_in_1x(&home, &main, "first", time, &json!({"role": "user"}));
            let step = json!({
                "role": "assistant", "finish": finish,
                "time": {"created": time + 1, "completed": time + 5},
            });
            say_in_1x(&home, &main, "step", time + 1, &step);
            let part = json!({"type": "compaction", "auto": false});
            // While the step was still going, or after it.
            send_part_in_1x(&home, &main, "compact", time + asked_at, &part);
            if let Some((finish, error)) = summary {
                summarize_in_1x(
                    &home,
                    &main,
                    ("summary", "compact"),
                    time + 11,
                    finish,
                    error,
                );
            }
            set_1x_updated(&home, time);

            let events = home.read(&main);
            let told = shape(&events[before..]);
            assert_eq!(
                told.iter().filter(|kind| *kind == "turn_started").count(),
                1
            );
            assert_eq!(texts(&events[before..]), ["step"]);
            assert_eq!(outcomes(&events[before..]), std::slice::from_ref(&outcome));
            assert!(!is_listed_as_being_written(&home, &main));
            check_home(&home.reader());
        }
    }
}

/// Adds to a 1.x session, from `time` on, a prompt `first`, its step, which calls a tool and is
/// over at `time + 10`, and a compaction that the user asked for while it ran.
fn ask_for_compaction_during_a_1x_call(home: &Home, session: &NativeSessionId, time: i64) {
    say_in_1x(home, session, "first", time, &json!({"role": "user"}));
    let step = json!({
        "role": "assistant", "finish": "tool-calls",
        "time": {"created": time + 1, "completed": time + 10},
    });
    say_in_1x(home, session, "called", time + 1, &step);
    ask_for_compaction_in_1x(home, session, "compact", time + 5);
}

/// The ways the summary step of a compaction ends, as its `finish` and the name of its error, each
/// with how that ends the Turn of the run that the compaction was part of.
fn summary_endings()
-> impl Iterator<Item = (Option<&'static str>, Option<&'static str>, TurnOutcome)> {
    let unwritten = unwritten_summaries().map(|(error, outcome)| (None, error, outcome));
    [(Some("stop"), None, TurnOutcome::Completed)]
        .into_iter()
        .chain(unwritten)
}

/// How the Turn of a prompt ends whose run ended at a compaction without answering it: a written
/// summary doesn't complete it.
fn left_unanswered(compaction: TurnOutcome) -> TurnOutcome {
    match compaction {
        TurnOutcome::Completed => TurnOutcome::Interrupted,
        outcome => outcome,
    }
}

/// 1.x does a compaction that wrote no summary again in the next prompt's run, which then ends
/// without answering.
#[test]
fn a_1x_compaction_stopped_during_a_call_and_redone_leaves_the_next_prompt_a_turn() {
    for (error, outcome) in unwritten_summaries() {
        // The redone one wrote its summary, or was stopped or failed like the first.
        for (finish, again_error, again) in summary_endings() {
            let case = format!("{error:?}, redone: {finish:?}, {again_error:?}");
            let home = Home::recorded(V1);
            let (main, _) = home.main_and_child();
            let before = home.read(&main).len();
            let time = now();
            ask_for_compaction_during_a_1x_call(&home, &main, time);
            summarize_in_1x(&home, &main, ("summary", "compact"), time + 11, None, error);
            say_in_1x(&home, &main, "next", time + 20, &json!({"role": "user"}));
            let ids = ("again", "next");
            summarize_in_1x(&home, &main, ids, time + 21, finish, again_error);
            set_1x_updated(&home, time);

            let events = home.read(&main);
            let again = left_unanswered(again);
            assert_eq!(
                prompts_by_turn(&events[before..]),
                [vec!["first"], vec!["next"]],
                "{case}"
            );
            assert_eq!(
                outcomes(&events[before..]),
                [outcome.clone(), again],
                "{case}"
            );
            assert!(!is_listed_as_being_written(&home, &main), "{case}");
            check_home(&home.reader());
        }
    }
}

/// How the run before a prompt's own was over by the time the prompt's run made its first step.
#[derive(Debug, Clone, Copy, PartialEq)]
enum RunBefore {
    /// Its step has the error named, and the prompt is dated before it records that it ended.
    StepFailed(&'static str),
    /// The same for the summary step of a compaction that the user asked for during a call.
    SummaryFailed(&'static str),
    /// opencode died before its answer recorded that it ended, and the user asked for a compaction
    /// before that, or once opencode ran again.
    DiedAnswering { asked_after: bool },
}

/// The user sends the next prompt as soon as a run is over, and it starts a run of its own. That
/// one does the compaction asked for earlier, so the prompt's Turn ends as the compaction does.
#[test]
fn a_1x_compaction_redone_for_a_prompt_sent_as_the_run_before_it_ended_is_of_the_prompts_turn() {
    use RunBefore::{DiedAnswering, StepFailed, SummaryFailed};

    let failed = |name| match name {
        "APIError" => TurnOutcome::Failed {
            error: "Overloaded".to_owned(),
        },
        _ => TurnOutcome::Interrupted,
    };
    for (run_before, first) in [
        (
            StepFailed("MessageAbortedError"),
            failed("MessageAbortedError"),
        ),
        (StepFailed("APIError"), failed("APIError")),
        (
            SummaryFailed("MessageAbortedError"),
            failed("MessageAbortedError"),
        ),
        (SummaryFailed("APIError"), failed("APIError")),
        (DiedAnswering { asked_after: false }, TurnOutcome::Completed),
        (DiedAnswering { asked_after: true }, TurnOutcome::Completed),
    ] {
        for (finish, error, outcome) in summary_endings() {
            let case = format!("{run_before:?}, {finish:?}, {error:?}");
            let home = Home::recorded(V1);
            let (main, _) = home.main_and_child();
            let before = home.read(&main).len();
            let time = now();
            let user = json!({"role": "user"});
            let sent = match run_before {
                StepFailed(name) => {
                    say_in_1x(&home, &main, "first", time, &user);
                    let step = json!({
                        "role": "assistant",
                        "error": {"name": name, "data": {"message": "Overloaded"}},
                        "time": {"created": time + 1, "completed": time + 10},
                    });
                    say_in_1x(&home, &main, "stopped", time + 1, &step);
                    ask_for_compaction_in_1x(&home, &main, "compact", time + 5);
                    time + 9
                }
                SummaryFailed(name) => {
                    ask_for_compaction_during_a_1x_call(&home, &main, time);
                    let (ids, times) = (("summary", "compact"), (time + 11, time + 20));
                    summarize_until_in_1x(&home, &main, ids, times, (None, Some(name)));
                    time + 19
                }
                DiedAnswering { asked_after } => {
                    say_in_1x(&home, &main, "first", time, &user);
                    let step = json!({
                        "role": "assistant", "finish": "stop", "time": {"created": time + 1},
                    });
                    say_in_1x(&home, &main, "answered", time + 1, &step);
                    let asked = time + if asked_after { 50 } else { 5 };
                    ask_for_compaction_in_1x(&home, &main, "compact", asked);
                    time + 100
                }
            };
            say_in_1x(&home, &main, "next", sent, &user);
            let summary = json!({
                "role": "assistant", "parentID": "msg_next", "summary": true,
                "time": {"created": sent + 2},
            });
            say_in_1x(&home, &main, "again", sent + 2, &summary);
            set_1x_updated(&home, time);

            // While the compaction runs.
            let events = home.read(&main);
            let prompts = [vec!["first"], vec!["next"]];
            assert_eq!(prompts_by_turn(&events[before..]), prompts, "{case}");
            assert_eq!(
                outcomes(&events[before..]),
                std::slice::from_ref(&first),
                "{case}"
            );
            assert!(is_listed_as_being_written(&home, &main), "{case}");

            home.execute("DELETE FROM part WHERE id = 'prt_again'");
            home.execute("DELETE FROM message WHERE id = 'msg_again'");
            let ids = ("again", "next");
            summarize_until_in_1x(&home, &main, ids, (sent + 2, sent + 9), (finish, error));
            set_1x_updated(&home, time);
            let events = home.read(&main);
            assert_eq!(prompts_by_turn(&events[before..]), prompts, "{case}");
            assert_eq!(
                outcomes(&events[before..]),
                [first.clone(), left_unanswered(outcome)],
                "{case}"
            );
            assert!(!is_listed_as_being_written(&home, &main), "{case}");
            check_home(&home.reader());
        }
    }
}

/// opencode died after the call, and the next prompt's run ends at a compaction that the user asked
/// for without answering: the one asked for during the call, which it does then, or one asked for
/// while it runs a compaction of its own.
#[test]
fn a_1x_compaction_that_a_later_prompts_run_ends_at_does_not_complete_the_turn() {
    for compacts_first in [false, true] {
        let home = Home::recorded(V1);
        let (main, _) = home.main_and_child();
        let before = home.read(&main).len();
        let time = now();
        ask_for_compaction_during_a_1x_call(&home, &main, time);
        say_in_1x(&home, &main, "next", time + 100, &json!({"role": "user"}));
        let mut parent = "next";
        if compacts_first {
            home.execute("DELETE FROM message WHERE id = 'msg_compact'");
            let part = json!({"type": "compaction", "auto": true});
            send_part_in_1x(&home, &main, "own", time + 101, &part);
            let written = (Some("stop"), None);
            let ids = ("summary", "own");
            summarize_until_in_1x(&home, &main, ids, (time + 102, time + 104), written);
            ask_for_compaction_in_1x(&home, &main, "asked", time + 103);
            add_synthetic_to_1x(&home, &main, "continue", time + 104, "Continue");
            parent = "continue";
        }
        let finish = Some("stop");
        summarize_in_1x(&home, &main, ("again", parent), time + 105, finish, None);
        set_1x_updated(&home, time);

        let events = home.read(&main);
        assert_eq!(
            outcomes(&events[before..]).last(),
            Some(&TurnOutcome::Interrupted),
            "{compacts_first}"
        );
        assert!(
            !is_listed_as_being_written(&home, &main),
            "{compacts_first}"
        );
        check_home(&home.reader());
    }
}

/// The run takes the request on the last user message it has, so a prompt sent during the call
/// joins it, before or after the request. One sent while the compaction runs is answered if the
/// compaction writes its summary.
#[test]
fn a_1x_prompt_sent_around_a_compaction_asked_for_during_a_call_joins_its_turn() {
    for (sent, parent) in [(3, "compact"), (7, "meanwhile"), (12, "compact")] {
        let home = Home::recorded(V1);
        let (main, _) = home.main_and_child();
        let before = home.read(&main).len();
        let time = now();
        ask_for_compaction_during_a_1x_call(&home, &main, time);
        let user = json!({"role": "user"});
        say_in_1x(&home, &main, "meanwhile", time + sent, &user);
        let ids = ("summary", parent);
        summarize_in_1x(&home, &main, ids, time + 11, Some("stop"), None);
        // The compaction takes a while.
        home.execute(&format!(
            "UPDATE message SET data = json_set(data, '$.time.completed', {}) \
             WHERE id = 'msg_summary'",
            time + 14
        ));
        set_1x_updated(&home, time);

        // Sent while the compaction ran, so the run goes on to answer it.
        let goes_on = sent == 12;
        let events = home.read(&main);
        let expected = if goes_on {
            vec![]
        } else {
            vec![TurnOutcome::Completed]
        };
        assert_eq!(outcomes(&events[before..]), expected, "{sent}");
        assert_eq!(is_listed_as_being_written(&home, &main), goes_on, "{sent}");

        if goes_on {
            answer_in_1x(&home, &main, "answer", time + 15);
        }
        let events = home.read(&main);
        assert_eq!(
            prompts_by_turn(&events[before..]),
            [vec!["first", "meanwhile"]],
            "{sent}"
        );
        assert_eq!(
            outcomes(&events[before..]),
            [TurnOutcome::Completed],
            "{sent}"
        );
        check_home(&home.reader());
    }
}

/// Sets when the 1.x message `id` records that it ended.
fn end_in_1x(home: &Home, id: &str, time: i64) {
    home.execute(&format!(
        "UPDATE message SET data = json_set(data, '$.time.completed', {time}) WHERE id = 'msg_{id}'"
    ));
}

/// Adds to a 1.x session the summary step `id`, which its run took on `parent`, made at `made` and
/// over at `over`, with `finish` and an error named `error`.
fn summarize_until_in_1x(
    home: &Home,
    session: &NativeSessionId,
    (id, parent): (&str, &str),
    (made, over): (i64, i64),
    (finish, error): (Option<&str>, Option<&str>),
) {
    summarize_in_1x(home, session, (id, parent), made, finish, error);
    end_in_1x(home, id, over);
}

/// How the run of a prompt went on to another compaction, during which the user sent `/compact`.
#[derive(Debug, Clone, Copy, PartialEq)]
enum CompactedMidTurn {
    /// opencode's own, after a step that called a tool.
    AfterACall,
    /// opencode's own, after a step that overflowed the context, with no prompt to send again.
    AfterAnOverflow,
    /// opencode's own, after a step that called a tool, with a plugin turning auto-continue off.
    WithoutContinuing,
    /// One the user asked for during the call. A message of only synthetic text, as the TUI's
    /// `/move` sends, lets the run go on past it.
    Asked,
}

#[test]
fn a_1x_compaction_asked_for_while_an_earlier_one_runs_mid_turn_ends_its_turn() {
    use CompactedMidTurn::{AfterACall, AfterAnOverflow, Asked, WithoutContinuing};

    for mid_turn in [AfterACall, AfterAnOverflow, WithoutContinuing, Asked] {
        for (finish, error, outcome) in summary_endings() {
            let case = format!("{mid_turn:?}, {finish:?}, {error:?}");
            let home = Home::recorded(V1);
            let (main, _) = home.main_and_child();
            let before = home.read(&main).len();
            let time = now();
            say_in_1x(&home, &main, "first", time, &json!({"role": "user"}));
            let step = json!({
                "role": "assistant",
                "finish": (mid_turn != AfterAnOverflow).then_some("tool-calls"),
                "time": {"created": time + 1, "completed": time + 10},
            });
            say_in_1x(&home, &main, "called", time + 1, &step);
            if mid_turn == Asked {
                ask_for_compaction_in_1x(&home, &main, "earlier", time + 5);
            } else {
                let overflow = mid_turn == AfterAnOverflow;
                let part = json!({"type": "compaction", "auto": true, "overflow": overflow});
                send_part_in_1x(&home, &main, "earlier", time + 10, &part);
            }
            let ids = ("summary", "earlier");
            let written = (Some("stop"), None);
            summarize_until_in_1x(&home, &main, ids, (time + 11, time + 20), written);
            ask_for_compaction_in_1x(&home, &main, "asked", time + 15);
            let parent = match mid_turn {
                AfterACall | AfterAnOverflow => {
                    add_synthetic_to_1x(&home, &main, "continue", time + 20, "Continue");
                    "continue"
                }
                WithoutContinuing => "asked",
                Asked => {
                    add_synthetic_to_1x(&home, &main, "moved", time + 16, "The session moved.");
                    "moved"
                }
            };
            let ids = ("last", parent);
            summarize_until_in_1x(&home, &main, ids, (time + 21, time + 30), (finish, error));
            set_1x_updated(&home, time);

            let events = home.read(&main);
            assert_eq!(
                outcomes(&events[before..]),
                std::slice::from_ref(&outcome),
                "{case}"
            );
            assert!(!is_listed_as_being_written(&home, &main), "{case}");

            say_in_1x(&home, &main, "next", time + 40, &json!({"role": "user"}));
            answer_in_1x(&home, &main, "answer", time + 41);
            let events = home.read(&main);
            assert_eq!(
                prompts_by_turn(&events[before..]),
                [vec!["first"], vec!["next"]],
                "{case}"
            );
            assert_eq!(
                outcomes(&events[before..]),
                [outcome, TurnOutcome::Completed],
                "{case}"
            );
            check_home(&home.reader());
        }
    }
}

/// A prompt was sent during a step that stopped short of an answer, and nothing ran after it. A
/// compaction asked for later leaves the Turn as it was when the step stopped opencode, and ends
/// it after a `tool-calls` step that recorded its end (nothing says its run had stopped).
#[test]
fn a_1x_compaction_asked_for_after_a_step_ended_matches_whether_it_stopped() {
    // The step: stopped while it waited to retry, or one opencode died after, or died in.
    for (finish, completed) in [(None, true), (Some("tool-calls"), true), (None, false)] {
        for (summary, error, outcome) in summary_endings() {
            let case = format!("{finish:?}, completed: {completed}, {summary:?}, {error:?}");
            let home = Home::recorded(V1);
            let (main, _) = home.main_and_child();
            let before = home.read(&main).len();
            let time = now();
            say_in_1x(&home, &main, "first", time, &json!({"role": "user"}));
            let step = json!({
                "role": "assistant", "finish": finish,
                "time": {"created": time + 1, "completed": completed.then_some(time + 14)},
            });
            say_in_1x(&home, &main, "stopped", time + 1, &step);
            say_in_1x(&home, &main, "queued", time + 5, &json!({"role": "user"}));
            ask_for_compaction_in_1x(&home, &main, "compact", time + 30);
            let ids = ("summary", "compact");
            summarize_until_in_1x(&home, &main, ids, (time + 31, time + 40), (summary, error));
            set_1x_updated(&home, time);
            // opencode last wrote the step after the prompt that waited for it.
            home.execute(&format!(
                "UPDATE message SET time_updated = {} WHERE id = 'msg_stopped'",
                time + 14
            ));

            say_in_1x(&home, &main, "next", time + 50, &json!({"role": "user"}));
            answer_in_1x(&home, &main, "answer", time + 51);
            let events = home.read(&main);
            let ended = outcomes(&events[before..]);
            // A call's step that records its end doesn't say that opencode stopped, so the later
            // compaction ends Turn 1 with its own outcome (`queued` arrived before the step ended).
            let first = if finish.is_some() {
                outcome
            } else {
                TurnOutcome::Interrupted
            };
            assert_eq!(ended, [first, TurnOutcome::Completed], "{case}");
            check_home(&home.reader());
        }
    }
}

/// The answer's run takes the request after the answer, though a prompt joined it too, so the
/// Turn ends as the answer did, and as soon as the compaction does.
#[test]
fn a_1x_compaction_asked_for_after_a_prompt_that_joined_an_answer_ends_its_turn_as_the_answer_did()
{
    for (finish, error, _) in summary_endings() {
        let case = format!("{finish:?}, {error:?}");
        let home = Home::recorded(V1);
        let (main, _) = home.main_and_child();
        let before = home.read(&main).len();
        let time = now();
        say_in_1x(&home, &main, "first", time, &json!({"role": "user"}));
        let step = json!({
            "role": "assistant", "finish": "stop",
            "time": {"created": time + 1, "completed": time + 10},
        });
        say_in_1x(&home, &main, "answered", time + 1, &step);
        say_in_1x(
            &home,
            &main,
            "meanwhile",
            time + 3,
            &json!({"role": "user"}),
        );
        ask_for_compaction_in_1x(&home, &main, "compact", time + 5);
        summarize_in_1x(
            &home,
            &main,
            ("summary", "compact"),
            time + 11,
            finish,
            error,
        );
        set_1x_updated(&home, time);

        let events = home.read(&main);
        assert_eq!(
            outcomes(&events[before..]),
            [TurnOutcome::Completed],
            "{case}"
        );
        assert!(!is_listed_as_being_written(&home, &main), "{case}");

        say_in_1x(&home, &main, "next", time + 20, &json!({"role": "user"}));
        answer_in_1x(&home, &main, "answer", time + 21);
        let events = home.read(&main);
        assert_eq!(
            prompts_by_turn(&events[before..]),
            [vec!["first", "meanwhile"], vec!["next"]],
            "{case}"
        );
        check_home(&home.reader());
    }
}

/// A request made after a prompt that no step has answered is the run's next task, and the run
/// ends with it.
#[test]
fn a_1x_compaction_asked_for_after_an_unanswered_prompt_ends_its_turn() {
    // Whether the prompt and the request came while a redone compaction ran, or after it.
    for during_a_redone_one in [false, true] {
        for (finish, error, outcome) in summary_endings() {
            let case = format!("{during_a_redone_one}, {finish:?}, {error:?}");
            let home = Home::recorded(V1);
            let (main, _) = home.main_and_child();
            let before = home.read(&main).len();
            let time = now();
            stop_an_asked_compaction_in_1x(&home, &main, time);
            let mut prompts = vec![vec!["first"], vec!["next"]];
            let user = json!({"role": "user"});
            say_in_1x(&home, &main, "next", time + 20, &user);
            if during_a_redone_one {
                let summary = json!({
                    "role": "assistant", "parentID": "msg_next", "summary": true,
                    "finish": "stop", "time": {"created": time + 22, "completed": time + 40},
                });
                say_in_1x(&home, &main, "again", time + 22, &summary);
                say_in_1x(&home, &main, "queued", time + 30, &user);
                prompts.push(vec!["queued"]);
            }
            ask_for_compaction_in_1x(&home, &main, "second", time + 31);
            let ids = ("last", "second");
            summarize_in_1x(&home, &main, ids, time + 41, finish, error);
            set_1x_updated(&home, time);

            let events = home.read(&main);
            let outcome = left_unanswered(outcome);
            assert_eq!(prompts_by_turn(&events[before..]), prompts, "{case}");
            assert_eq!(outcomes(&events[before..]).last(), Some(&outcome), "{case}");
            assert!(!is_listed_as_being_written(&home, &main), "{case}");

            say_in_1x(&home, &main, "third", time + 50, &user);
            answer_in_1x(&home, &main, "answer", time + 51);
            let events = home.read(&main);
            prompts.push(vec!["third"]);
            assert_eq!(prompts_by_turn(&events[before..]), prompts, "{case}");
            check_home(&home.reader());
        }
    }
}

#[test]
fn a_1x_prompt_whose_run_was_stopped_redoing_a_compaction_ends_as_the_compaction_did() {
    for (error, outcome) in unwritten_summaries() {
        let home = Home::recorded(V1);
        let (main, _) = home.main_and_child();
        let before = home.read(&main).len();
        let time = now();
        stop_an_asked_compaction_in_1x(&home, &main, time);
        say_in_1x(&home, &main, "next", time + 20, &json!({"role": "user"}));
        summarize_in_1x(&home, &main, ("again", "next"), time + 21, None, error);
        set_1x_updated(&home, time);

        let events = home.read(&main);
        assert_eq!(
            prompts_by_turn(&events[before..]),
            [vec!["first"], vec!["next"]]
        );
        assert_eq!(
            outcomes(&events[before..]),
            [TurnOutcome::Completed, outcome]
        );
        assert!(!is_listed_as_being_written(&home, &main));
        check_home(&home.reader());
    }
}

/// Adds to a 1.x session, from `time` on, an answered prompt `first` and a compaction that the
/// user asked for and stopped during a retry wait, so 1.x still has it to do.
fn stop_an_asked_compaction_in_1x(home: &Home, session: &NativeSessionId, time: i64) {
    say_in_1x(home, session, "first", time, &json!({"role": "user"}));
    answer_in_1x(home, session, "answered", time + 1);
    ask_for_compaction_in_1x(home, session, "compact", time + 10);
    summarize_in_1x(home, session, ("summary", "compact"), time + 11, None, None);
}

#[test]
fn a_1x_run_that_only_redid_a_compaction_the_user_asked_for_leaves_its_prompt_a_turn() {
    let home = Home::recorded(V1);
    let (main, _) = home.main_and_child();
    let before = home.read(&main).len();
    let time = now();
    stop_an_asked_compaction_in_1x(&home, &main, time);
    say_in_1x(&home, &main, "next", time + 20, &json!({"role": "user"}));
    let summary = json!({
        "role": "assistant", "parentID": "msg_next", "summary": true,
        "time": {"created": time + 21},
    });
    say_in_1x(&home, &main, "again", time + 21, &summary);
    set_1x_updated(&home, time);

    // While the summary step runs.
    let events = home.read(&main);
    assert_eq!(outcomes(&events[before..]), [TurnOutcome::Completed]);
    assert!(is_listed_as_being_written(&home, &main));

    home.execute(&format!(
        "UPDATE message SET data = json_set(data, '$.finish', 'stop', '$.time.completed', {}) \
         WHERE id = 'msg_again'",
        time + 22
    ));
    let events = home.read(&main);
    assert_eq!(
        outcomes(&events[before..]),
        [TurnOutcome::Completed, TurnOutcome::Interrupted]
    );
    assert_eq!(shape(&events).last().unwrap(), "turn_finished");
    assert!(!is_listed_as_being_written(&home, &main));
    check_home(&home.reader());

    say_in_1x(&home, &main, "third", time + 30, &json!({"role": "user"}));
    set_1x_updated(&home, time);
    assert!(is_listed_as_being_written(&home, &main));

    answer_in_1x(&home, &main, "answer", time + 31);
    let events = home.read(&main);
    assert_eq!(
        prompts_by_turn(&events[before..]),
        [vec!["first"], vec!["next"], vec!["third"]]
    );
    assert_eq!(
        texts_by_turn(&events[before..]),
        [vec!["answered"], vec![], vec!["answer"]]
    );
    assert_eq!(
        outcomes(&events[before..]),
        [
            TurnOutcome::Completed,
            TurnOutcome::Interrupted,
            TurnOutcome::Completed
        ]
    );
    check_home(&home.reader());
}

#[test]
fn a_1x_prompt_sent_while_a_compaction_was_redone_stays_in_the_run_that_takes_it() {
    let time = now();
    // Sent after the run took `next` and before it made the summary step, or while that ran.
    for sent in [time + 21, time + 30] {
        let home = Home::recorded(V1);
        let (main, _) = home.main_and_child();
        let before = home.read(&main).len();
        redo_a_compaction_in_1x(&home, &main, time);
        say_in_1x(&home, &main, "meanwhile", sent, &json!({"role": "user"}));
        set_1x_updated(&home, time);

        let events = home.read(&main);
        assert_eq!(outcomes(&events[before..]), [TurnOutcome::Completed]);
        assert!(is_listed_as_being_written(&home, &main));

        answer_in_1x(&home, &main, "answer", time + 41);
        let events = home.read(&main);
        assert_eq!(
            prompts_by_turn(&events[before..]),
            [vec!["first"], vec!["next", "meanwhile"]]
        );
        assert_eq!(
            outcomes(&events[before..]),
            [TurnOutcome::Completed, TurnOutcome::Completed]
        );
        check_home(&home.reader());
    }
}

/// Adds to a 1.x session, from `time` on, what `stop_an_asked_compaction_in_1x` does, a prompt
/// `next` at `time + 20`, and the summary step `again` of the compaction redone for it, made at
/// `time + 22` and over at `time + 40`.
fn redo_a_compaction_in_1x(home: &Home, session: &NativeSessionId, time: i64) {
    stop_an_asked_compaction_in_1x(home, session, time);
    say_in_1x(home, session, "next", time + 20, &json!({"role": "user"}));
    let finish = Some("stop");
    summarize_in_1x(home, session, ("again", "next"), time + 22, finish, None);
    home.execute(&format!(
        "UPDATE message SET data = json_set(data, '$.time.completed', {}) WHERE id = 'msg_again'",
        time + 40
    ));
}

/// Adds the request of a compaction that the user asked for.
fn ask_for_compaction_in_1x(home: &Home, session: &NativeSessionId, id: &str, time: i64) {
    let part = json!({"type": "compaction", "auto": false});
    send_part_in_1x(home, session, id, time, &part);
}

/// The redone summary step ends its run only if the run's last user message is its parent.
#[test]
fn a_1x_run_that_redid_a_compaction_goes_on_to_any_user_message_it_got_meanwhile() {
    let time = now();
    // Text that opencode added, as `/move` sends it, before the summary step is made or while it
    // runs. Or a second request, before the step is made: the run has read its messages and no
    // longer takes that one as a task, so it answers.
    for (asked, sent) in [(false, time + 21), (false, time + 30), (true, time + 21)] {
        let case = format!("asked: {asked}, sent at {}", sent - time);
        let home = Home::recorded(V1);
        let (main, _) = home.main_and_child();
        let before = home.read(&main).len();
        redo_a_compaction_in_1x(&home, &main, time);
        if asked {
            ask_for_compaction_in_1x(&home, &main, "meanwhile", sent);
        } else {
            add_synthetic_to_1x(&home, &main, "meanwhile", sent, "The session moved.");
        }
        set_1x_updated(&home, time);

        let events = home.read(&main);
        assert_eq!(
            outcomes(&events[before..]),
            [TurnOutcome::Completed],
            "{case}"
        );
        assert!(is_listed_as_being_written(&home, &main), "{case}");

        answer_in_1x(&home, &main, "answer", time + 41);
        let events = home.read(&main);
        assert_eq!(
            prompts_by_turn(&events[before..]),
            [vec!["first"], vec!["next"]],
            "{case}"
        );
        assert_eq!(
            texts_by_turn(&events[before..]),
            [vec!["answered"], vec!["answer"]],
            "{case}"
        );
        assert_eq!(
            outcomes(&events[before..]),
            [TurnOutcome::Completed, TurnOutcome::Completed],
            "{case}"
        );
        check_home(&home.reader());
    }
}

/// A request made while the redone summary step runs is a task of its own, which the run does
/// next and ends with.
#[test]
fn a_1x_compaction_asked_for_while_one_is_redone_leaves_the_prompt_unanswered() {
    let time = now();
    // The request alone, or with text that opencode added before or after it. The run takes the
    // request on the last of them.
    for (before_it, after_it) in [(false, false), (true, false), (false, true)] {
        let case = format!("text before: {before_it}, after: {after_it}");
        let home = Home::recorded(V1);
        let (main, _) = home.main_and_child();
        let before = home.read(&main).len();
        redo_a_compaction_in_1x(&home, &main, time);
        if before_it {
            add_synthetic_to_1x(&home, &main, "moved", time + 29, "The session moved.");
        }
        ask_for_compaction_in_1x(&home, &main, "meanwhile", time + 30);
        let mut parent = "meanwhile";
        if after_it {
            add_synthetic_to_1x(&home, &main, "moved", time + 31, "The session moved.");
            parent = "moved";
        }
        let finish = Some("stop");
        summarize_in_1x(&home, &main, ("last", parent), time + 41, finish, None);
        set_1x_updated(&home, time);

        let events = home.read(&main);
        assert_eq!(
            outcomes(&events[before..]),
            [TurnOutcome::Completed, TurnOutcome::Interrupted],
            "{case}"
        );
        assert!(!is_listed_as_being_written(&home, &main), "{case}");

        say_in_1x(&home, &main, "third", time + 50, &json!({"role": "user"}));
        answer_in_1x(&home, &main, "answer", time + 51);
        let events = home.read(&main);
        assert_eq!(
            prompts_by_turn(&events[before..]),
            [vec!["first"], vec!["next"], vec!["third"]],
            "{case}"
        );
        check_home(&home.reader());
    }
}

#[test]
fn a_1x_report_whose_run_only_redid_a_compaction_leaves_the_session_idle() {
    let home = Home::recorded(V1);
    let (main, _) = home.main_and_child();
    let before = home.read(&main).len();
    let time = now();
    stop_an_asked_compaction_in_1x(&home, &main, time);
    report_in_1x(&home, &main, "report", time + 20);
    let finish = Some("stop");
    summarize_in_1x(&home, &main, ("again", "report"), time + 21, finish, None);
    set_1x_updated(&home, time);

    let events = home.read(&main);
    assert_eq!(outcomes(&events[before..]), [TurnOutcome::Completed]);
    assert!(!is_listed_as_being_written(&home, &main));
    check_home(&home.reader());
}

/// The run that started a compaction itself goes on, also when the user asks for another one
/// before its summary step is made.
#[test]
fn a_1x_compaction_asked_for_while_an_automatic_one_started_leaves_its_turn_whole() {
    // Whether the automatic one is done again, in the run of a later prompt.
    for redone in [false, true] {
        let home = Home::recorded(V1);
        let (main, _) = home.main_and_child();
        let before = home.read(&main).len();
        let time = now();
        say_in_1x(&home, &main, "first", time, &json!({"role": "user"}));
        answer_in_1x(&home, &main, "filled", time + 1);
        let part = json!({"type": "compaction", "auto": true});
        send_part_in_1x(&home, &main, "compact", time + 10, &part);
        let mut parent = "compact";
        if redone {
            summarize_in_1x(&home, &main, ("summary", "compact"), time + 11, None, None);
            say_in_1x(&home, &main, "next", time + 20, &json!({"role": "user"}));
            parent = "next";
        }
        ask_for_compaction_in_1x(&home, &main, "asked", time + 21);
        let finish = Some("stop");
        summarize_in_1x(&home, &main, ("again", parent), time + 22, finish, None);
        set_1x_updated(&home, time);
        if redone {
            assert!(is_listed_as_being_written(&home, &main));
        }

        add_synthetic_to_1x(&home, &main, "continue", time + 24, "Continue");
        answer_in_1x(&home, &main, "answer", time + 25);
        let events = home.read(&main);
        let expected = if redone {
            vec![vec!["filled"], vec!["answer"]]
        } else {
            vec![vec!["filled", "answer"]]
        };
        assert_eq!(texts_by_turn(&events[before..]), expected, "{redone}");
        check_home(&home.reader());
    }
}

/// Adds to a 1.x session, from `time` on, an answered prompt `earlier`, a prompt `first` whose
/// step `filled` the context, the automatic compaction `auto` of that, whose summary step
/// `failed` ended with the error named `error`, and one that the user asked for, whose summary
/// step failed too. `tail_start` is the first message that 1.x keeps after the latter's summary.
/// Then a prompt `next` and the summary step `again` of the compaction redone for it.
fn redo_one_of_two_compactions_in_1x(
    home: &Home,
    session: &NativeSessionId,
    time: i64,
    (overflow, error): (bool, Option<&str>),
    tail_start: Option<&str>,
) {
    say_in_1x(home, session, "earlier", time, &json!({"role": "user"}));
    answer_in_1x(home, session, "answered", time + 1);
    say_in_1x(home, session, "first", time + 5, &json!({"role": "user"}));
    if overflow {
        end_without_finish_in_1x(home, session, "filled", time + 6);
    } else {
        let step = json!({
            "role": "assistant", "finish": "tool-calls",
            "time": {"created": time + 6, "completed": time + 7},
        });
        say_in_1x(home, session, "filled", time + 6, &step);
    }
    let part = json!({"type": "compaction", "auto": true, "overflow": overflow});
    send_part_in_1x(home, session, "auto", time + 10, &part);
    summarize_in_1x(home, session, ("failed", "auto"), time + 11, None, error);

    let mut part = json!({"type": "compaction", "auto": false});
    if let Some(id) = tail_start {
        part["tail_start_id"] = json!(format!("msg_{id}"));
    }
    send_part_in_1x(home, session, "asked", time + 20, &part);
    let error = Some("APIError");
    summarize_in_1x(home, session, ("summary", "asked"), time + 21, None, error);

    say_in_1x(home, session, "next", time + 30, &json!({"role": "user"}));
    let finish = Some("stop");
    summarize_in_1x(home, session, ("again", "next"), time + 31, finish, None);
    set_1x_updated(home, time);
}

/// 1.x puts a request that has a tail before that tail, so an automatic one in the tail is the
/// last one, which it does again.
#[test]
fn a_1x_run_that_redid_an_automatic_compaction_older_than_an_asked_one_goes_on_to_its_prompt() {
    let time = now();
    for overflow in [false, true] {
        for (error, outcome) in unwritten_summaries() {
            let case = format!("overflow: {overflow}, error: {error:?}");
            let home = Home::recorded(V1);
            let (main, _) = home.main_and_child();
            let before = home.read(&main).len();
            // 1.x sends the prompt that overflowed again only if the tail holds an earlier one.
            let tail_start = if overflow { "earlier" } else { "first" };
            let compaction = (overflow, error);
            redo_one_of_two_compactions_in_1x(&home, &main, time, compaction, Some(tail_start));

            let events = home.read(&main);
            assert_eq!(
                outcomes(&events[before..]),
                [TurnOutcome::Completed, outcome.clone()],
                "{case}"
            );
            assert!(is_listed_as_being_written(&home, &main), "{case}");

            let mut last_prompts = vec!["next"];
            if overflow {
                let prompt = json!({"role": "user"});
                say_in_1x(&home, &main, "first again", time + 33, &prompt);
                last_prompts.push("first again");
            } else {
                add_synthetic_to_1x(&home, &main, "continue", time + 33, "Continue");
            }
            answer_in_1x(&home, &main, "answer", time + 34);
            let events = home.read(&main);
            assert_eq!(
                prompts_by_turn(&events[before..]),
                [vec!["earlier"], vec!["first"], last_prompts],
                "{case}"
            );
            assert_eq!(
                texts_by_turn(&events[before..]),
                [vec!["answered"], vec!["filled"], vec!["answer"]],
                "{case}"
            );
            assert_eq!(
                outcomes(&events[before..]),
                [TurnOutcome::Completed, outcome, TurnOutcome::Completed],
                "{case}"
            );
            check_home(&home.reader());
        }
    }
}

#[test]
fn a_1x_run_that_redid_an_asked_compaction_newer_than_an_automatic_one_leaves_its_prompt() {
    let time = now();
    // The tail starts after the automatic request, or there is none.
    for tail_start in [Some("failed"), None] {
        let home = Home::recorded(V1);
        let (main, _) = home.main_and_child();
        let before = home.read(&main).len();
        let compaction = (false, None);
        redo_one_of_two_compactions_in_1x(&home, &main, time, compaction, tail_start);

        let events = home.read(&main);
        assert_eq!(
            prompts_by_turn(&events[before..]),
            [vec!["earlier"], vec!["first"], vec!["next"]],
            "{tail_start:?}"
        );
        assert_eq!(
            outcomes(&events[before..]),
            [
                TurnOutcome::Completed,
                TurnOutcome::Interrupted,
                TurnOutcome::Interrupted
            ],
            "{tail_start:?}"
        );
        assert!(!is_listed_as_being_written(&home, &main), "{tail_start:?}");
        check_home(&home.reader());
    }
}

/// The redone summary step is one that 1.x made after the step it died in.
#[test]
fn a_1x_redone_compaction_shows_that_opencode_died_in_an_earlier_step() {
    let home = Home::recorded(V1);
    let (main, _) = home.main_and_child();
    let before = home.read(&main).len();
    let time = now();
    say_in_1x(&home, &main, "first", time, &json!({"role": "user"}));
    let step = json!({"role": "assistant", "time": {"created": time + 1}});
    say_in_1x(&home, &main, "partial", time + 1, &step);
    ask_for_compaction_in_1x(&home, &main, "compact", time + 10);
    summarize_in_1x(&home, &main, ("summary", "compact"), time + 11, None, None);
    say_in_1x(&home, &main, "next", time + 20, &json!({"role": "user"}));
    let finish = Some("stop");
    summarize_in_1x(&home, &main, ("again", "next"), time + 21, finish, None);
    set_1x_updated(&home, time);

    let events = home.read(&main);
    assert_eq!(
        prompts_by_turn(&events[before..]),
        [vec!["first"], vec!["next"]]
    );
    assert_eq!(
        outcomes(&events[before..]),
        [TurnOutcome::Interrupted, TurnOutcome::Interrupted]
    );
    check_home(&home.reader());
}

/// Once 2.x has imported a redone manual compaction, its summary step reads as in 1.x: none of its
/// text is told, and it ends the prompt's Turn as interrupted.
#[test]
fn an_imported_redone_compaction_leaves_the_next_prompt_a_turn_of_its_own() {
    let (home, main) = imported_home();
    let before = home.read(&main).len();
    let time = 1_798_100_000_000_i64;
    say_in_both(&home, &main, "first", time);
    answer_in_both(&home, &main, "answered", time + 1);
    let part = json!({"type": "compaction", "auto": false});
    send_part_in_1x(&home, &main, "compact", time + 10, &part);
    say_in_both(&home, &main, "next", time + 20);
    let finish = Some("stop");
    summarize_in_1x(&home, &main, ("again", "next"), time + 21, finish, None);
    answer_in_2x(&home, &main, "again", time + 21);
    say_in_both(&home, &main, "third", time + 30);
    answer_in_both(&home, &main, "answer", time + 31);

    let events = home.read(&main);
    assert_eq!(
        prompts_by_turn(&events[before..]),
        [vec!["first"], vec!["next"], vec!["third"]]
    );
    assert_eq!(
        texts_by_turn(&events[before..]),
        [vec!["answered"], vec![], vec!["answer"]]
    );
    assert_eq!(
        outcomes(&events[before..]),
        [
            TurnOutcome::Completed,
            TurnOutcome::Interrupted,
            TurnOutcome::Completed,
        ]
    );
    check_home(&home.reader());
}

fn add_1x_summary_row(
    home: &Home,
    session: &NativeSessionId,
    id: &str,
    parent: Option<&str>,
    (created, completed, updated): (i64, Option<i64>, i64),
    (finish, error): (Option<&str>, Option<&str>),
    parts: &[(&str, Value)],
) {
    let v1_error = error.map(|name| json!({"name": name, "data": {"message": "Overloaded"}}));
    let mut time = json!({"created": created});
    if let Some(completed) = completed {
        time["completed"] = completed.into();
    }
    let mut step = json!({
        "role": "assistant", "summary": true,
        "finish": finish, "error": v1_error,
        "time": time,
    });
    if let Some(parent) = parent {
        step["parentID"] = format!("msg_{parent}").into();
    }
    home.execute(&format!(
        "INSERT INTO message VALUES ('msg_{id}', '{session}', {created}, {updated}, '{step}')"
    ));
    for (part_id, part) in parts {
        home.execute(&format!(
            "INSERT INTO part VALUES ('{part_id}', 'msg_{id}', '{session}', {created}, {updated}, \
             '{part}')"
        ));
    }
}

#[test]
fn an_imported_redone_auto_compaction_hides_its_summary_and_keeps_the_turn_whole() {
    let (home, main) = imported_home();
    let before = home.read(&main).len();
    let time = 1_798_100_000_000_i64;
    say_in_both(&home, &main, "first", time);
    answer_in_both(&home, &main, "answered", time + 1);
    let part = json!({"type": "compaction", "auto": true});
    send_part_in_1x(&home, &main, "compact", time + 10, &part);
    summarize_in_1x(
        &home,
        &main,
        ("summary", "compact"),
        time + 11,
        None,
        Some("MessageAbortedError"),
    );
    say_in_both(&home, &main, "next", time + 20);
    add_1x_summary_row(
        &home,
        &main,
        "again",
        Some("next"),
        (time + 21, Some(time + 22), time + 22),
        (Some("stop"), None),
        &[("prt_again", json!({"type": "text", "text": "SUMMARY"}))],
    );
    let v2_step = json!({
        "agent": "compaction", "finish": "stop",
        "time": {"created": time + 21, "completed": time + 22},
        "content": [{"type": "text", "text": "SUMMARY"}],
    });
    add_to_2x(&home, &main, "again", "assistant", time + 21, &v2_step);
    answer_in_both(&home, &main, "answer", time + 23);

    let events = home.read(&main);
    assert_eq!(
        prompts_by_turn(&events[before..]),
        [vec!["first"], vec!["next"]]
    );
    assert_eq!(
        texts_by_turn(&events[before..]),
        [vec!["answered"], vec!["answer"]]
    );
    assert_eq!(
        outcomes(&events[before..]),
        [TurnOutcome::Interrupted, TurnOutcome::Completed]
    );
    check_home(&home.reader());
}

#[test]
fn an_imported_redone_unwritten_summary_hides_its_parts_and_keeps_its_outcome() {
    let time = 1_798_100_000_000_i64;
    let failed = TurnOutcome::Failed {
        error: "Overloaded".to_owned(),
    };
    let endings = unwritten_summaries()
        .map(|(error, outcome)| (None, error, outcome))
        .into_iter()
        .chain([(Some("stop"), Some("APIError"), failed)]);
    for is_auto in [true, false] {
        for (finish, error, outcome) in endings.clone() {
            for layout in [Layout::V1, Layout::Imported] {
                let case = format!("auto: {is_auto}, {finish:?}, {error:?}, {layout:?}");
                let (home, main) = empty_home(layout);
                let before = home.read(&main).len();
                say(&home, &main, "first", time, layout);
                match layout {
                    Layout::V1 => answer_in_1x(&home, &main, "answered", time + 1),
                    Layout::Imported => answer_in_both(&home, &main, "answered", time + 1),
                }
                let part = json!({"type": "compaction", "auto": is_auto});
                send_part_in_1x(&home, &main, "compact", time + 10, &part);
                summarize_in_1x(
                    &home,
                    &main,
                    ("summary", "compact"),
                    time + 11,
                    None,
                    Some("MessageAbortedError"),
                );
                say(&home, &main, "next", time + 20, layout);
                let v1_parts = [
                    ("prt_again_t", json!({"type": "text", "text": "SUMMARY"})),
                    (
                        "prt_again_r",
                        json!({"type": "reasoning", "text": "THINKING"}),
                    ),
                    (
                        "prt_again_c",
                        json!({
                            "type": "tool", "tool": "bash", "callID": "call_summary",
                            "state": {
                                "status": "completed", "input": {"command": "ls"},
                                "output": "notes.txt",
                            },
                        }),
                    ),
                ];
                add_1x_summary_row(
                    &home,
                    &main,
                    "again",
                    Some("next"),
                    (time + 21, Some(time + 22), time + 22),
                    (finish, error),
                    &v1_parts,
                );
                if layout == Layout::Imported {
                    let v2_step = json!({
                        "agent": "compaction", "finish": finish, "error": v2_error_json(error),
                        "time": {"created": time + 21, "completed": time + 90},
                        "content": [
                            {"type": "text", "text": "SUMMARY"},
                            {"type": "reasoning", "text": "THINKING"},
                            {
                                "type": "tool", "id": "call_summary", "name": "bash",
                                "state": {
                                    "status": "completed", "input": {"command": "ls"},
                                    "content": [{"type": "text", "text": "notes.txt"}],
                                },
                            },
                        ],
                    });
                    add_to_2x(&home, &main, "again", "assistant", time + 21, &v2_step);
                    let session_part = json!({"type": "text", "text": "PART_SUMMARY"});
                    home.execute(&format!(
                        "INSERT INTO session_part VALUES \
                         ('msg_again', '{main}', 0, 'text', NULL, {}, {}, '{session_part}')",
                        time + 21,
                        time + 90,
                    ));
                }

                let events = home.read(&main);
                assert_eq!(
                    prompts_by_turn(&events[before..]),
                    [vec!["first"], vec!["next"]],
                    "{case}"
                );
                assert_eq!(
                    texts_by_turn(&events[before..]),
                    [vec!["answered"], vec![]],
                    "{case}"
                );
                assert!(
                    !shape(&events[before..])
                        .iter()
                        .any(|kind| { kind == "reasoning_delta" || kind == "tool_call_started" }),
                    "{case}"
                );
                let first = if is_auto {
                    TurnOutcome::Interrupted
                } else {
                    TurnOutcome::Completed
                };
                assert_eq!(
                    outcomes(&events[before..]),
                    [first, outcome.clone()],
                    "{case}"
                );
                check_home(&home.reader());
            }
        }
    }
}

#[test]
fn an_imported_redone_summary_without_1x_completed_matches_1x() {
    let time = 1_798_100_000_000_i64;
    // Written with no 1.x `time.completed` (quiet), and unwritten with no 1.x `time.completed`
    // (leaves the Turn open until another prompt follows).
    for finish in [Some("stop"), None] {
        let (home, main) = imported_home();
        let before = home.read(&main).len();
        say_in_both(&home, &main, "first", time);
        answer_in_both(&home, &main, "answered", time + 1);
        let part = json!({"type": "compaction", "auto": true});
        send_part_in_1x(&home, &main, "compact", time + 10, &part);
        say_in_both(&home, &main, "next", time + 20);
        add_1x_summary_row(
            &home,
            &main,
            "again",
            Some("next"),
            (time + 21, None, time + 90),
            (finish, None),
            &[("prt_again", json!({"type": "text", "text": "SUMMARY"}))],
        );
        let v2_step = json!({
            "agent": "compaction", "finish": finish,
            "time": {"created": time + 21, "completed": time + 90},
            "content": [{"type": "text", "text": "SUMMARY"}],
        });
        add_to_2x(&home, &main, "again", "assistant", time + 21, &v2_step);

        let events = home.read(&main);
        assert_eq!(texts(&events[before..]), ["answered"], "{finish:?}");
        assert_eq!(
            outcomes(&events[before..]),
            [TurnOutcome::Completed],
            "{finish:?}"
        );
        assert_eq!(shape(&events[before..]).last().unwrap(), "user_message");

        say_in_both(&home, &main, "third", time + 30);
        answer_in_both(&home, &main, "answer", time + 31);
        let events = home.read(&main);
        let expected_prompts = if finish.is_some() {
            vec![vec!["first"], vec!["next", "third"]]
        } else {
            vec![vec!["first"], vec!["next"], vec!["third"]]
        };
        let expected_outcomes = if finish.is_some() {
            vec![TurnOutcome::Completed, TurnOutcome::Completed]
        } else {
            vec![
                TurnOutcome::Completed,
                TurnOutcome::Interrupted,
                TurnOutcome::Completed,
            ]
        };
        assert_eq!(
            prompts_by_turn(&events[before..]),
            expected_prompts,
            "{finish:?}"
        );
        assert_eq!(
            texts_by_turn(&events[before..]),
            if finish.is_some() {
                vec![vec!["answered"], vec!["answer"]]
            } else {
                vec![vec!["answered"], vec![], vec!["answer"]]
            },
            "{finish:?}"
        );
        assert_eq!(outcomes(&events[before..]), expected_outcomes, "{finish:?}");
        check_home(&home.reader());
    }

    // Retry-wait summary where 2.x omits `time.completed` while 1.x recorded it: still ends as
    // Interrupted using 1.x's row.
    let (home, main) = imported_home();
    let before = home.read(&main).len();
    say_in_both(&home, &main, "first", time);
    add_1x_summary_row(
        &home,
        &main,
        "again",
        Some("first"),
        (time + 1, Some(time + 2), time + 2),
        (None, None),
        &[("prt_again", json!({"type": "text", "text": "SUMMARY"}))],
    );
    let v2_step = json!({
        "agent": "compaction",
        "time": {"created": time + 1},
        "content": [{"type": "text", "text": "SUMMARY"}],
    });
    add_to_2x(&home, &main, "again", "assistant", time + 1, &v2_step);
    let events = home.read(&main);
    assert_eq!(texts(&events[before..]), Vec::<&str>::new());
    assert_eq!(outcomes(&events[before..]), [TurnOutcome::Interrupted]);
    check_home(&home.reader());
}

#[test]
fn a_kept_imported_summary_without_parent_matches_1x() {
    let time = 1_798_100_000_000_i64;
    let failed = TurnOutcome::Failed {
        error: "Overloaded".to_owned(),
    };
    for (finish, error, expected) in [
        (Some("stop"), None, TurnOutcome::Completed),
        (None, Some("APIError"), failed),
    ] {
        let (home, main) = imported_home();
        let before = home.read(&main).len();
        say_in_both(&home, &main, "first", time);
        add_1x_summary_row(
            &home,
            &main,
            "again",
            None,
            (time + 1, Some(time + 2), time + 2),
            (finish, error),
            &[],
        );
        add_kept_summary_to_2x(&home, &main, "again", (time + 1, time + 2), (finish, error));
        if finish.is_some() {
            answer_in_both(&home, &main, "answer", time + 3);
        }
        let events = home.read(&main);
        assert_eq!(
            texts(&events[before..]),
            if finish.is_some() {
                vec!["answer"]
            } else {
                vec![]
            }
        );
        assert_eq!(outcomes(&events[before..]), [expected]);
        check_home(&home.reader());
    }
}

#[test]
fn an_idle_errored_kept_imported_summary_leaves_the_turn_completed() {
    let time = 1_798_100_000_000_i64;
    let (home, main) = imported_home();
    let before = home.read(&main).len();
    say_in_both(&home, &main, "first", time);
    answer_in_both(&home, &main, "answered", time + 1);
    ask_for_compaction_in_1x(&home, &main, "compact", time + 10);
    summarize_in_1x(
        &home,
        &main,
        ("again", "compact"),
        time + 11,
        None,
        Some("APIError"),
    );
    add_kept_summary_to_2x(
        &home,
        &main,
        "again",
        (time + 11, time + 12),
        (None, Some("APIError")),
    );
    let events = home.read(&main);
    assert_eq!(texts(&events[before..]), ["answered"]);
    assert_eq!(outcomes(&events[before..]), [TurnOutcome::Completed]);
    check_home(&home.reader());
}

#[test]
fn a_continuing_redone_asked_imported_summary_keeps_prompts_in_one_turn() {
    let time = 1_798_100_000_000_i64;
    let (home, main) = imported_home();
    let before = home.read(&main).len();
    say_in_both(&home, &main, "first", time);
    answer_in_both(&home, &main, "answered", time + 1);
    ask_for_compaction_in_1x(&home, &main, "compact", time + 10);
    say_in_both(&home, &main, "next", time + 20);
    summarize_until_in_1x(
        &home,
        &main,
        ("again", "next"),
        (time + 21, time + 25),
        (Some("stop"), None),
    );
    add_kept_summary_to_2x(
        &home,
        &main,
        "again",
        (time + 21, time + 40),
        (Some("stop"), None),
    );
    say_in_both(&home, &main, "third", time + 22);
    answer_in_both(&home, &main, "answer", time + 26);
    let events = home.read(&main);
    assert_eq!(
        prompts_by_turn(&events[before..]),
        [vec!["first"], vec!["next", "third"]]
    );
    assert_eq!(
        texts_by_turn(&events[before..]),
        [vec!["answered"], vec!["answer"]]
    );
    assert_eq!(
        outcomes(&events[before..]),
        [TurnOutcome::Completed, TurnOutcome::Completed]
    );
    check_home(&home.reader());
}

#[test]
fn a_kept_asked_summary_after_a_rejected_call_matches_1x() {
    let time = 1_798_100_000_000_i64;
    // Asked compaction after a rejected `tool-calls` step whose kept summary took a prompt sent
    // during that step keeps that prompt in the Turn and ends it as Interrupted with no summary
    // text, matching 1.x.
    for layout in [Layout::V1, Layout::Imported] {
        let (home, main) = stepped_home(LastStep::Rejected, layout, time);
        end_in_1x(&home, "last", time + 10);
        say(&home, &main, "meanwhile", time + 3, layout);
        ask_for_compaction_in_1x(&home, &main, "compact", time + 5);
        summarize_until_in_1x(
            &home,
            &main,
            ("again", "meanwhile"),
            (time + 11, time + 14),
            (Some("stop"), None),
        );
        if layout == Layout::Imported {
            add_kept_summary_to_2x(
                &home,
                &main,
                "again",
                (time + 11, time + 40),
                (Some("stop"), None),
            );
        }
        let events = home.read(&main);
        assert_eq!(
            turns_from(&events, "first"),
            "first meanwhile: interrupted",
            "{layout:?}"
        );
        assert!(!texts(&events).contains(&"again"), "{layout:?}");
        check_home(&home.reader());
    }
}

/// An imported 1.x step whose `time.completed` was unrecorded (filled from `time_updated` by
/// 2.6.7) must still be treated as having no recorded end when reading a kept asked compaction
/// summary, matching 1.x.
#[test]
fn a_kept_asked_summary_after_a_step_without_1x_completed_matches_1x() {
    let time = now() - 2000;
    let failed = TurnOutcome::Failed {
        error: "Overloaded".to_owned(),
    };
    let add_unended_step = |home: &Home,
                            main: &NativeSessionId,
                            layout: Layout,
                            finish: &str,
                            updated_offset: i64,
                            text: Option<&str>| {
        let v1_step = json!({
            "role": "assistant", "finish": finish, "time": {"created": time + 1},
        });
        home.execute(&format!(
            "INSERT INTO message VALUES ('msg_unended', '{main}', {}, {}, '{v1_step}')",
            time + 1,
            time + updated_offset,
        ));
        let content = match text {
            Some(text) => {
                let part = json!({"type": "text", "text": text});
                home.execute(&format!(
                    "INSERT INTO part VALUES ('prt_unended', 'msg_unended', '{main}', {}, {}, \
                     '{part}')",
                    time + 1,
                    time + updated_offset,
                ));
                json!([part])
            }
            None => json!([]),
        };
        if layout == Layout::Imported {
            let v2_step = json!({
                "finish": finish,
                "time": {"created": time + 1, "completed": time + updated_offset},
                "content": content,
            });
            add_to_2x(home, main, "unended", "assistant", time + 1, &v2_step);
        }
    };

    // Unended answered step (`finish: "stop"` without 1.x `time.completed`), followed by
    // `/compact`, `meanwhile` (or a forked `time_updated = t + 1000`), and an errored or open
    // summary.
    for (step_updated, sent_at, summary_completed, error, expected_second) in [
        (10, 5, Some(12), Some("APIError"), Some(failed.clone())),
        (1000, 20, Some(22), Some("APIError"), Some(failed)),
        (10, 5, None, None, None),
    ] {
        for layout in [Layout::V1, Layout::Imported] {
            let case = format!(
                "updated: {step_updated}, sent: {sent_at}, summary_end: {summary_completed:?}, \
                 {error:?}, {layout:?}"
            );
            let (home, main) = empty_home(layout);
            let before = home.read(&main).len();
            say(&home, &main, "first", time, layout);
            add_unended_step(&home, &main, layout, "stop", step_updated, Some("partial"));
            ask_for_compaction_in_1x(&home, &main, "compact", time + 4);
            say(&home, &main, "meanwhile", time + sent_at, layout);
            let summary_at = time + sent_at + 6;
            let summary_end = summary_completed.map(|offset| time + offset);
            add_1x_summary_row(
                &home,
                &main,
                "again",
                Some("meanwhile"),
                (summary_at, summary_end, time + sent_at + 7),
                (None, error),
                &[("prt_again", json!({"type": "text", "text": "SUMMARY"}))],
            );
            if layout == Layout::Imported {
                let v2_summary = json!({
                    "agent": "compaction", "error": v2_error_json(error),
                    "time": {"created": summary_at, "completed": time + sent_at + 7},
                    "content": [{"type": "text", "text": "SUMMARY"}],
                });
                add_to_2x(&home, &main, "again", "assistant", summary_at, &v2_summary);
            }

            let events = home.read(&main);
            assert!(!texts(&events[before..]).contains(&"SUMMARY"), "{case}");
            let expected_outcomes = match expected_second {
                Some(ref second) => vec![TurnOutcome::Completed, second.clone()],
                None => vec![TurnOutcome::Completed],
            };
            assert_eq!(outcomes(&events[before..]), expected_outcomes, "{case}");
            if expected_second.is_none() {
                assert_eq!(
                    shape(&events[before..]).last().unwrap(),
                    "user_message",
                    "{case}"
                );
            }
            check_home(&home.reader());
        }
    }

    // Unended `tool-calls` step (without 1.x `time.completed`), followed by `/compact`,
    // `meanwhile`, and a kept written summary: Turn 1 stays Interrupted rather than Completed.
    for layout in [Layout::V1, Layout::Imported] {
        let (home, main) = empty_home(layout);
        let before = home.read(&main).len();
        say(&home, &main, "first", time, layout);
        add_unended_step(&home, &main, layout, "tool-calls", 10, None);
        ask_for_compaction_in_1x(&home, &main, "compact", time + 4);
        say(&home, &main, "meanwhile", time + 5, layout);
        add_1x_summary_row(
            &home,
            &main,
            "again",
            Some("meanwhile"),
            (time + 20, Some(time + 22), time + 22),
            (Some("stop"), None),
            &[("prt_again", json!({"type": "text", "text": "SUMMARY"}))],
        );
        if layout == Layout::Imported {
            add_kept_summary_to_2x(
                &home,
                &main,
                "again",
                (time + 20, time + 22),
                (Some("stop"), None),
            );
        }

        let events = home.read(&main);
        assert_eq!(
            turns_from(&events[before..], "first"),
            "first meanwhile: interrupted",
            "{layout:?}"
        );
        assert!(!texts(&events[before..]).contains(&"SUMMARY"), "{layout:?}");
        assert!(!texts(&events[before..]).contains(&"again"), "{layout:?}");
        check_home(&home.reader());
    }
}

/// Adds prompt `first`, an overflowed step ending at `time + 10`, a written overflow
/// auto-compaction (`earlier`, `time + 11..time + 20`), and a `/compact` (`asked`, `time + 15`)
/// sent while that overflow compaction ran.
fn asked_during_overflow_home(layout: Layout, time: i64) -> (Home, NativeSessionId) {
    let (home, main) = filled_home(Filled::Overflowed, layout, time);
    end_in_1x(&home, "overflowed", time + 10);
    let part = json!({"type": "compaction", "auto": true, "overflow": true});
    send_part_in_1x(&home, &main, "earlier", time + 10, &part);
    summarize_until_in_1x(
        &home,
        &main,
        ("earlier_summary", "earlier"),
        (time + 11, time + 20),
        (Some("stop"), None),
    );
    maybe_add_compaction_to_2x(&home, &main, "earlier", time + 10, None, layout);
    ask_for_compaction_in_1x(&home, &main, "asked", time + 15);
    (home, main)
}

/// A kept `Continue`-parented summary of a `/compact` asked during an overflow auto-compaction
/// ends the Turn as 1.x does without leaking summary text.
#[test]
fn an_imported_asked_summary_during_an_overflow_compaction_matches_1x() {
    let time = now() - 1000;
    for (finish, error, outcome) in summary_endings() {
        let outcome = in_turns_notation(&outcome);
        for layout in [Layout::V1, Layout::Imported] {
            let case = format!("{finish:?}, {error:?}, {layout:?}");
            let (home, main) = asked_during_overflow_home(layout, time);
            add_synthetic_to_1x(&home, &main, "continue", time + 20, "Continue");
            summarize_until_in_1x(
                &home,
                &main,
                ("last_summary", "continue"),
                (time + 21, time + 30),
                (finish, error),
            );
            if layout == Layout::Imported {
                add_synthetic_to_2x(&home, &main, "continue", time + 20, "Continue");
                add_kept_summary_to_2x(
                    &home,
                    &main,
                    "last_summary",
                    (time + 21, time + 40),
                    (finish, error),
                );
            }
            let read = turns_after_compaction(&home, &main, time, true, layout);
            assert_eq!(
                read,
                format!("first: {outcome} | next: completed"),
                "{case}"
            );
            assert!(
                !texts(&check_session(&home.reader(), &main)).contains(&"last_summary"),
                "{case}"
            );
        }
    }
}

/// A dropped paired summary of a `/compact` asked during a written overflow auto-compaction ends
/// the Turn as 1.x does without leaking summary text, and a kept duplicate summary sharing that
/// request is ignored as `Quiet`.
#[test]
fn a_dropped_asked_summary_during_an_overflow_compaction_matches_1x() {
    let time = now() - 1000;
    for (finish, error, outcome) in summary_endings() {
        let outcome = in_turns_notation(&outcome);
        for answered in [false, true] {
            for duplicate in [
                None,
                Some((Some("stop"), None)),
                Some((None, Some("APIError"))),
            ] {
                for layout in [Layout::V1, Layout::Imported] {
                    let case = format!(
                        "{finish:?}, {error:?}, answered: {answered}, duplicate: {duplicate:?}, \
                         {layout:?}"
                    );
                    let (home, main) = asked_during_overflow_home(layout, time);
                    summarize_until_in_1x(
                        &home,
                        &main,
                        ("last_summary", "asked"),
                        (time + 21, time + 30),
                        (finish, error),
                    );
                    maybe_add_compaction_to_2x(&home, &main, "asked", time + 15, error, layout);
                    if let Some((dup_finish, dup_error)) = duplicate {
                        summarize_until_in_1x(
                            &home,
                            &main,
                            ("dup_summary", "asked"),
                            (time + 31, time + 35),
                            (dup_finish, dup_error),
                        );
                        if layout == Layout::Imported {
                            add_kept_summary_to_2x(
                                &home,
                                &main,
                                "dup_summary",
                                (time + 31, time + 40),
                                (dup_finish, dup_error),
                            );
                        }
                    }
                    let read = turns_after_compaction(&home, &main, time, answered, layout);
                    let expected = if answered {
                        format!("first: {outcome} | next: completed")
                    } else {
                        format!("first: {outcome}")
                    };
                    assert_eq!(read, expected, "{case}");
                    assert!(!is_listed_as_being_written(&home, &main), "{case}");
                    let events = check_session(&home.reader(), &main);
                    let session_texts = texts(&events);
                    assert!(!session_texts.contains(&"last_summary"), "{case}");
                    assert!(!session_texts.contains(&"dup_summary"), "{case}");
                }
            }
        }
    }
}

fn expected_queued_turn(error: Option<&str>, answered: bool) -> String {
    let outcome = if error.is_some() {
        "failed"
    } else {
        "completed"
    };
    if answered {
        format!("first queued: {outcome} | next: completed")
    } else {
        format!("first queued: {outcome}")
    }
}

/// A kept asked summary after a dropped written summary (`overflow: true`, `auto: true` after
/// `tool-calls`, `went_on_to_answer`, or `finish: "unknown"`) with a waiting prompt sent during
/// that earlier summary ends the Turn matching 1.x without leaking summary text.
#[test]
fn a_kept_asked_summary_after_a_dropped_written_summary_matches_1x() {
    #[derive(Debug, Clone, Copy)]
    enum Earlier {
        Overflow,
        AutoAfterToolCalls,
        AskedWentOnToAnswer,
        AskedUnknownFinish,
    }

    let time = now() - 1000;
    for earlier in [
        Earlier::Overflow,
        Earlier::AutoAfterToolCalls,
        Earlier::AskedWentOnToAnswer,
        Earlier::AskedUnknownFinish,
    ] {
        for (finish, error) in [(Some("stop"), None), (None, Some("APIError"))] {
            for answered in [false, true] {
                for layout in [Layout::V1, Layout::Imported] {
                    let case = format!(
                        "{earlier:?}, {finish:?}, {error:?}, answered: {answered}, {layout:?}"
                    );
                    let (home, main) = match earlier {
                        Earlier::Overflow => {
                            let (home, main) = filled_home(Filled::Overflowed, layout, time);
                            end_in_1x(&home, "overflowed", time + 10);
                            (home, main)
                        }
                        Earlier::AutoAfterToolCalls
                        | Earlier::AskedWentOnToAnswer
                        | Earlier::AskedUnknownFinish => {
                            let (home, main) = stepped_home(LastStep::CalledTool, layout, time);
                            end_in_1x(&home, "last", time + 10);
                            (home, main)
                        }
                    };
                    let (req_time, earlier_finish) = match earlier {
                        Earlier::Overflow => {
                            let part =
                                json!({"type": "compaction", "auto": true, "overflow": true});
                            send_part_in_1x(&home, &main, "earlier", time + 10, &part);
                            (time + 10, Some("stop"))
                        }
                        Earlier::AutoAfterToolCalls => {
                            let part =
                                json!({"type": "compaction", "auto": true, "overflow": false});
                            send_part_in_1x(&home, &main, "earlier", time + 10, &part);
                            (time + 10, Some("stop"))
                        }
                        Earlier::AskedWentOnToAnswer => {
                            ask_for_compaction_in_1x(&home, &main, "earlier", time + 5);
                            (time + 5, Some("stop"))
                        }
                        Earlier::AskedUnknownFinish => {
                            ask_for_compaction_in_1x(&home, &main, "earlier", time + 5);
                            (time + 5, Some("unknown"))
                        }
                    };
                    summarize_until_in_1x(
                        &home,
                        &main,
                        ("earlier_summary", "earlier"),
                        (time + 11, time + 20),
                        (earlier_finish, None),
                    );
                    maybe_add_compaction_to_2x(&home, &main, "earlier", req_time, None, layout);

                    say(&home, &main, "queued", time + 15, layout);
                    ask_for_compaction_in_1x(&home, &main, "asked", time + 25);
                    add_synthetic_to_1x(&home, &main, "move", time + 26, "Moved");
                    summarize_until_in_1x(
                        &home,
                        &main,
                        ("last_summary", "move"),
                        (time + 27, time + 30),
                        (finish, error),
                    );
                    if layout == Layout::Imported {
                        add_synthetic_to_2x(&home, &main, "move", time + 26, "Moved");
                        add_kept_summary_to_2x(
                            &home,
                            &main,
                            "last_summary",
                            (time + 27, time + 40),
                            (finish, error),
                        );
                    }

                    let read = turns_after_compaction(&home, &main, time, answered, layout);
                    let expected = expected_queued_turn(error, answered);
                    assert_eq!(read, expected, "{case}");
                    assert!(
                        !texts(&check_session(&home.reader(), &main)).contains(&"last_summary"),
                        "{case}"
                    );
                }
            }
        }
    }
}

/// How a dropped asked summary taken after a written overflow compaction lets its run go on.
#[derive(Debug, Clone, Copy)]
enum DroppedGoingOn {
    /// `finish: "unknown"`, which never stops the run.
    UnknownFinish,
    /// `finish: "stop"`, with a user message sent before it ended.
    WentOnToAnswer,
}

/// Adds a prompt `first`, a step that overflowed, a written overflow compaction whose summary
/// ends at `time + 20`, and a `/compact` sent at `time + 15` whose dropped summary goes on and
/// ends at `time + 30`.
fn dropped_going_on_after_overflow_home(
    going_on: DroppedGoingOn,
    layout: Layout,
    time: i64,
) -> (Home, NativeSessionId) {
    let (home, main) = filled_home(Filled::Overflowed, layout, time);
    end_in_1x(&home, "overflowed", time + 10);
    let part = json!({"type": "compaction", "auto": true, "overflow": true});
    send_part_in_1x(&home, &main, "ovf", time + 10, &part);
    summarize_until_in_1x(
        &home,
        &main,
        ("ovf_summary", "ovf"),
        (time + 11, time + 20),
        (Some("stop"), None),
    );
    maybe_add_compaction_to_2x(&home, &main, "ovf", time + 10, None, layout);
    ask_for_compaction_in_1x(&home, &main, "asked1", time + 15);
    let finish = match going_on {
        DroppedGoingOn::UnknownFinish => "unknown",
        DroppedGoingOn::WentOnToAnswer => "stop",
    };
    summarize_until_in_1x(
        &home,
        &main,
        ("dropped_summary", "asked1"),
        (time + 21, time + 30),
        (Some(finish), None),
    );
    maybe_add_compaction_to_2x(&home, &main, "asked1", time + 15, None, layout);
    (home, main)
}

/// A dropped asked summary that goes on after a written overflow compaction moves the run on to
/// its end, so a following kept asked summary reads against it as in 1.x: a `/compact` sent
/// before that end ends the Turn, and a prompt sent before it stays in the run.
#[test]
fn a_dropped_going_on_asked_summary_after_an_overflow_compaction_matches_1x() {
    let time = now() - 1000;
    for going_on in [
        DroppedGoingOn::UnknownFinish,
        DroppedGoingOn::WentOnToAnswer,
    ] {
        // A `/compact` sent while the dropped summary was written ends the Turn at its summary.
        for layout in [Layout::V1, Layout::Imported] {
            let case = format!("ends the turn, {going_on:?}, {layout:?}");
            let (home, main) = dropped_going_on_after_overflow_home(going_on, layout, time);
            ask_for_compaction_in_1x(&home, &main, "asked2", time + 26);
            add_synthetic_to_1x(&home, &main, "move", time + 28, "Moved");
            summarize_until_in_1x(
                &home,
                &main,
                ("last_summary", "move"),
                (time + 32, time + 35),
                (Some("stop"), None),
            );
            if layout == Layout::Imported {
                add_synthetic_to_2x(&home, &main, "move", time + 28, "Moved");
                add_kept_summary_to_2x(
                    &home,
                    &main,
                    "last_summary",
                    (time + 32, time + 40),
                    (Some("stop"), None),
                );
            }
            let read = turns_after_compaction(&home, &main, time, true, layout);
            assert_eq!(read, "first: completed | next: completed", "{case}");
            assert!(
                !texts(&check_session(&home.reader(), &main)).contains(&"last_summary"),
                "{case}"
            );
        }

        // A prompt sent while the dropped summary was written stays before `seen`, so the later
        // `/compact` completes Turn 1 (when written) or fails it, matching 1.x.
        for (finish, error) in [(Some("stop"), None), (None, Some("APIError"))] {
            for answered in [false, true] {
                for layout in [Layout::V1, Layout::Imported] {
                    let case = format!(
                        "after_queued, {going_on:?}, {finish:?}, {error:?}, answered: {answered}, \
                         {layout:?}"
                    );
                    let (home, main) = dropped_going_on_after_overflow_home(going_on, layout, time);
                    say(&home, &main, "queued", time + 25, layout);
                    ask_for_compaction_in_1x(&home, &main, "asked2", time + 35);
                    add_synthetic_to_1x(&home, &main, "move", time + 36, "Moved");
                    summarize_until_in_1x(
                        &home,
                        &main,
                        ("last_summary", "move"),
                        (time + 37, time + 40),
                        (finish, error),
                    );
                    if layout == Layout::Imported {
                        add_synthetic_to_2x(&home, &main, "move", time + 36, "Moved");
                        add_kept_summary_to_2x(
                            &home,
                            &main,
                            "last_summary",
                            (time + 37, time + 45),
                            (finish, error),
                        );
                    }
                    let read = turns_after_compaction(&home, &main, time, answered, layout);
                    let expected = expected_queued_turn(error, answered);
                    assert_eq!(read, expected, "{case}");
                    assert!(
                        !texts(&check_session(&home.reader(), &main)).contains(&"last_summary"),
                        "{case}"
                    );
                }
            }
        }
    }
}

/// A kept non-asked summary (written or unwritten, with or without a parent) updates run tracking
/// in `v1_rows` so a following kept asked summary matches 1.x.
#[test]
fn a_kept_non_asked_summary_before_a_kept_asked_summary_matches_1x() {
    let time = now() - 1000;

    // Written kept non-asked summary advances `seen` past the `tool-calls` step, so a `/compact`
    // requested during that summary still completes the Turn.
    for parent in [Some("move1"), None] {
        for layout in [Layout::V1, Layout::Imported] {
            let case = format!("written, parent: {parent:?}, {layout:?}");
            let (home, main) = stepped_home(LastStep::CalledTool, layout, time);
            end_in_1x(&home, "last", time + 10);
            if let Some(move1) = parent {
                add_synthetic_to_1x(&home, &main, move1, time + 10, "Moved");
                if layout == Layout::Imported {
                    add_synthetic_to_2x(&home, &main, move1, time + 10, "Moved");
                }
            }
            add_1x_summary_row(
                &home,
                &main,
                "mid",
                parent,
                (time + 11, Some(time + 20), time + 20),
                (Some("stop"), None),
                &[("prt_mid", json!({"type": "text", "text": "MID"}))],
            );
            ask_for_compaction_in_1x(&home, &main, "asked", time + 15);
            add_synthetic_to_1x(&home, &main, "move2", time + 21, "Moved again");
            summarize_until_in_1x(
                &home,
                &main,
                ("last_summary", "move2"),
                (time + 22, time + 25),
                (Some("stop"), None),
            );
            if layout == Layout::Imported {
                add_kept_summary_to_2x(
                    &home,
                    &main,
                    "mid",
                    (time + 11, time + 40),
                    (Some("stop"), None),
                );
                add_synthetic_to_2x(&home, &main, "move2", time + 21, "Moved again");
                add_kept_summary_to_2x(
                    &home,
                    &main,
                    "last_summary",
                    (time + 22, time + 45),
                    (Some("stop"), None),
                );
            }

            let read = turns_after_compaction(&home, &main, time, true, layout);
            assert_eq!(read, "first: completed | next: completed", "{case}");
            let events = check_session(&home.reader(), &main);
            let session_texts = texts(&events);
            assert!(!session_texts.contains(&"MID"), "{case}");
            assert!(!session_texts.contains(&"mid"), "{case}");
            assert!(!session_texts.contains(&"last_summary"), "{case}");
        }
    }

    // Unwritten kept non-asked summary (`APIError`) ends the `tool-calls` run, so a following
    // kept asked summary reads against that failed summary rather than the earlier `tool-calls`
    // step.
    for layout in [Layout::V1, Layout::Imported] {
        let case = format!("unwritten, {layout:?}");
        let (home, main) = stepped_home(LastStep::CalledTool, layout, time);
        end_in_1x(&home, "last", time + 10);
        add_synthetic_to_1x(&home, &main, "move1", time + 10, "Moved");
        summarize_until_in_1x(
            &home,
            &main,
            ("mid", "move1"),
            (time + 11, time + 20),
            (None, Some("APIError")),
        );
        say(&home, &main, "queued", time + 15, layout);
        ask_for_compaction_in_1x(&home, &main, "asked", time + 18);
        add_synthetic_to_1x(&home, &main, "move2", time + 21, "Moved again");
        summarize_until_in_1x(
            &home,
            &main,
            ("last_summary", "move2"),
            (time + 22, time + 25),
            (Some("stop"), None),
        );
        if layout == Layout::Imported {
            add_synthetic_to_2x(&home, &main, "move1", time + 10, "Moved");
            add_kept_summary_to_2x(
                &home,
                &main,
                "mid",
                (time + 11, time + 40),
                (None, Some("APIError")),
            );
            add_synthetic_to_2x(&home, &main, "move2", time + 21, "Moved again");
            add_kept_summary_to_2x(
                &home,
                &main,
                "last_summary",
                (time + 22, time + 45),
                (Some("stop"), None),
            );
        }

        let read = turns_after_compaction(&home, &main, time, true, layout);
        assert_eq!(read, "first queued: failed | next: completed", "{case}");
        let events = check_session(&home.reader(), &main);
        let session_texts = texts(&events);
        assert!(!session_texts.contains(&"mid"), "{case}");
        assert!(!session_texts.contains(&"last_summary"), "{case}");
    }
}

#[test]
fn a_1x_report_that_is_yet_to_be_answered_marks_the_session_as_being_written() {
    let home = Home::recorded(V1);
    let (main, _) = home.main_and_child();
    let time = now();
    report_in_1x(&home, &main, "report", time);
    set_1x_updated(&home, time);

    assert!(is_listed_as_being_written(&home, &main));
}

/// Adds the step that runs the Subagent of the command `msg_command`, made at `time` and over at
/// `time + 2`, whose `task` call failed with `error`, if it did.
fn run_a_subtask_in_1x(
    home: &Home,
    session: &NativeSessionId,
    id: &str,
    time: i64,
    error: Option<&str>,
) {
    run_subtask_of_command_in_1x(home, session, "command", id, time, error);
}

/// As `run_a_subtask_in_1x`, for the command `msg_{command}`.
fn run_subtask_of_command_in_1x(
    home: &Home,
    session: &NativeSessionId,
    command: &str,
    id: &str,
    time: i64,
    error: Option<&str>,
) {
    let step = json!({
        "role": "assistant", "parentID": format!("msg_{command}"), "finish": "tool-calls",
        "time": {"created": time, "completed": time + 2},
    });
    let mut state = json!({
        "status": "completed", "input": {"prompt": "review"}, "output": "done",
        "time": {"start": time, "end": time + 2},
    });
    if let Some(error) = error {
        state["status"] = "error".into();
        state["error"] = error.into();
    }
    let call = json!({
        "type": "tool", "tool": "task", "callID": format!("call_{id}"), "state": state,
    });
    home.execute(&format!(
        "INSERT INTO message VALUES ('msg_{id}', '{session}', {time}, {time}, '{step}'); \
         INSERT INTO part VALUES ('prt_{id}', 'msg_{id}', '{session}', {time}, {time}, '{call}')"
    ));
}

/// The error 1.x leaves on the `task` call when it is interrupted while the call runs a
/// command's Subagent, as when its instance is disposed of.
const CANCELLED: &str = "Cancelled";

#[test]
fn a_1x_subtask_command_that_opencode_was_interrupted_in_ends_as_interrupted() {
    let home = Home::recorded(V1);
    let (main, _) = home.main_and_child();
    let before = home.read(&main).len();
    let time = now();
    command_in_1x(&home, &main, "command", time);
    run_a_subtask_in_1x(&home, &main, "stopped", time + 1, Some(CANCELLED));
    set_1x_updated(&home, time);

    let events = home.read(&main);
    assert_eq!(outcomes(&events[before..]), [TurnOutcome::Interrupted]);
    assert_eq!(shape(&events).last().unwrap(), "turn_finished");
    assert!(!is_listed_as_being_written(&home, &main));
    check_home(&home.reader());

    say_in_1x(&home, &main, "next", time + 10, &json!({"role": "user"}));
    answer_in_1x(&home, &main, "answer", time + 11);
    let events = home.read(&main);
    assert_eq!(prompts_by_turn(&events[before..]), [vec![], vec!["next"]]);
    assert_eq!(
        outcomes(&events[before..]),
        [TurnOutcome::Interrupted, TurnOutcome::Completed]
    );
    check_home(&home.reader());
}

#[test]
fn a_1x_subtask_command_whose_task_failed_does_not_end_its_turn() {
    let home = Home::recorded(V1);
    let (main, _) = home.main_and_child();
    let before = home.read(&main).len();
    let time = now();
    command_in_1x(&home, &main, "command", time);
    // How the call reads when its Subagent was cancelled, as `/abort` does first. The run goes on.
    let error = "Tool execution failed: Task cancelled";
    run_a_subtask_in_1x(&home, &main, "ran", time + 1, Some(error));
    set_1x_updated(&home, time);

    let events = home.read(&main);
    assert_eq!(outcomes(&events[before..]), []);
    assert!(is_listed_as_being_written(&home, &main));

    add_synthetic_to_1x(&home, &main, "summarize", time + 4, SUMMARIZE);
    answer_in_1x(&home, &main, "reviewed", time + 5);
    let events = home.read(&main);
    assert_eq!(outcomes(&events[before..]), [TurnOutcome::Completed]);
    check_home(&home.reader());
}

/// The last step of the Turn that something is then sent after.
#[derive(Debug, Clone, Copy, PartialEq)]
enum LastStep {
    /// The model finished its answer.
    Answered,
    /// It called a tool and ended, so its run goes on to another step.
    CalledTool,
    /// It still runs a tool.
    RunningTool,
    /// The model's API failed it.
    Failed,
    /// The user stopped it.
    Aborted,
    /// The user rejected its call. opencode stops there, unless the user has set
    /// `experimental.continue_loop_on_deny`, so a later step can only be the same run's if it
    /// answers what came before the rejection.
    Rejected,
    /// It ended with neither a `finish` nor an error: it was stopped during a retry wait or, if a
    /// later step answers what came before its end, its stream ended without a finish.
    CutOff,
    /// It ran a command's Subagent when opencode was interrupted. The command is its Turn's
    /// prompt, so nothing is told for one.
    CommandInterrupted,
    /// opencode died during it. It was last written long ago, as until then it may still run.
    Died,
}

/// What is sent after the step was made.
#[derive(Debug, Clone, Copy, PartialEq)]
enum Next {
    Prompt,
    /// A background Subagent's, for which nothing is told.
    Report,
    /// One that runs a Subagent, for which nothing is told either.
    Command,
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum Sent {
    /// Before the step ended, or for a `Died` one before its last write.
    During,
    /// When the step ended, or later.
    After,
}

/// What follows the message.
#[derive(Debug, Clone, Copy, PartialEq)]
enum Then {
    Answer,
    Nothing,
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum Layout {
    /// 1.x's own.
    V1,
    /// 2.x's, once it has imported the same history from 1.x.
    Imported,
}

/// Whether 1.x's session is listed as being written.
#[derive(Debug, Clone, Copy, PartialEq)]
enum Listed {
    Written,
    Idle,
}

/// How the history reads once 2.x has imported it. 1.x's runs are over by then and no run of 2.x's
/// has started, so the session is never listed as being written.
#[derive(Debug, Clone, Copy)]
enum Import {
    /// The Turns are those of the 1.x session.
    Same,
    /// The Turns are these.
    Reads(&'static str),
    /// There is no such import, for this reason.
    Impossible(&'static str),
}

type Combination = (LastStep, Next, Sent, Then);

/// Where a Turn ends, for each combination of its last step, what is sent next, when that was, and
/// what follows. A row covers both layouts. The expected values come from the opencode section of
/// `docs/agents/harness-quirks.md` and opencode's source, not from what the reader returns.
///
/// Each Turn is given as its prompts and its outcome, with a `|` between Turns. `-` is a Turn
/// without prompts, and `open` one that isn't told as finished. A `Died` step is only known to be
/// over by its age, so those rows are never `Written`. Its running call's last write stands for its
/// end, as opencode was still working then.
#[rustfmt::skip]
const TURN_BOUNDARIES: &[(LastStep, Next, Sent, Then, &str, Listed, Import)] = {
    use {Import::*, LastStep::*, Listed::*, Next::*, Sent::*, Then::*};
    &[
        // The run goes on to what came before the answer's end. If opencode dies first, as it has
        // by the time of the import, the answer still ends the Turn.
        (Answered, Prompt, During, Answer, "first next: completed", Idle, Same),
        (Answered, Prompt, During, Nothing, "first next: open", Written, Reads("first next: completed")),
        (Answered, Prompt, After, Answer, "first: completed | next: completed", Idle, Same),
        (Answered, Prompt, After, Nothing, "first: completed | next: open", Written, Same),
        (Answered, Report, During, Answer, "first: completed", Idle, Same),
        (Answered, Report, During, Nothing, "first: open", Written, Reads("first: completed")),
        (Answered, Report, After, Answer, "first: completed | -: completed", Idle, Same),
        (Answered, Report, After, Nothing, "first: completed", Written, Same),
        (Answered, Command, During, Answer, "first: completed", Idle, Same),
        (Answered, Command, During, Nothing, "first: open", Written, Reads("first: completed")),
        (Answered, Command, After, Answer, "first: completed | -: completed", Idle, Same),
        (Answered, Command, After, Nothing, "first: completed | -: open", Written, Same),
        // The run makes another step whatever is sent, and takes that in.
        (CalledTool, Prompt, During, Answer, "first next: completed", Idle, Same),
        (CalledTool, Prompt, During, Nothing, "first next: open", Written, Same),
        (CalledTool, Prompt, After, Answer, "first next: completed", Idle, Same),
        (CalledTool, Prompt, After, Nothing, "first next: open", Written, Same),
        (CalledTool, Report, During, Answer, "first: completed", Idle, Same),
        (CalledTool, Report, During, Nothing, "first: open", Written, Same),
        (CalledTool, Report, After, Answer, "first: completed", Idle, Same),
        (CalledTool, Report, After, Nothing, "first: open", Written, Same),
        (CalledTool, Command, During, Answer, "first: completed", Idle, Same),
        (CalledTool, Command, During, Nothing, "first: open", Written, Same),
        (CalledTool, Command, After, Answer, "first: completed", Idle, Same),
        (CalledTool, Command, After, Nothing, "first: open", Written, Same),
        // What is sent waits for the step to end.
        (RunningTool, Prompt, During, Nothing, "first next: open", Written, Impossible(NOT_RUNNING)),
        (RunningTool, Report, During, Nothing, "first: open", Written, Impossible(NOT_RUNNING)),
        (RunningTool, Command, During, Nothing, "first: open", Written, Impossible(NOT_RUNNING)),
        // The step ends its run, and what had joined that is never answered. So an answer is a new
        // run's, even to what is dated before the step's end.
        (Failed, Prompt, During, Answer, "first: failed | next: completed", Idle, Same),
        (Failed, Prompt, During, Nothing, "first next: failed", Idle, Same),
        (Failed, Prompt, After, Answer, "first: failed | next: completed", Idle, Same),
        (Failed, Prompt, After, Nothing, "first: failed | next: open", Written, Same),
        (Failed, Report, During, Answer, "first: failed | -: completed", Idle, Same),
        (Failed, Report, During, Nothing, "first: failed", Idle, Same),
        (Failed, Report, After, Answer, "first: failed | -: completed", Idle, Same),
        (Failed, Report, After, Nothing, "first: failed", Written, Same),
        (Failed, Command, During, Answer, "first: failed | -: completed", Idle, Same),
        (Failed, Command, During, Nothing, "first: failed", Idle, Same),
        (Failed, Command, After, Answer, "first: failed | -: completed", Idle, Same),
        (Failed, Command, After, Nothing, "first: failed | -: open", Written, Same),
        (Aborted, Prompt, During, Answer, "first: interrupted | next: completed", Idle, Same),
        (Aborted, Prompt, During, Nothing, "first next: interrupted", Idle, Same),
        (Aborted, Prompt, After, Answer, "first: interrupted | next: completed", Idle, Same),
        (Aborted, Prompt, After, Nothing, "first: interrupted | next: open", Written, Same),
        (Aborted, Report, During, Answer, "first: interrupted | -: completed", Idle, Same),
        (Aborted, Report, During, Nothing, "first: interrupted", Idle, Same),
        (Aborted, Report, After, Answer, "first: interrupted | -: completed", Idle, Same),
        (Aborted, Report, After, Nothing, "first: interrupted", Written, Same),
        (Aborted, Command, During, Answer, "first: interrupted | -: completed", Idle, Same),
        (Aborted, Command, During, Nothing, "first: interrupted", Idle, Same),
        (Aborted, Command, After, Answer, "first: interrupted | -: completed", Idle, Same),
        (Aborted, Command, After, Nothing, "first: interrupted | -: open", Written, Same),
        // An answer to what came before the step's end is the same run's, which went on.
        (Rejected, Prompt, During, Answer, "first next: completed", Idle, Same),
        (Rejected, Prompt, During, Nothing, "first next: interrupted", Idle, Same),
        (Rejected, Prompt, After, Answer, "first: interrupted | next: completed", Idle, Same),
        (Rejected, Prompt, After, Nothing, "first: interrupted | next: open", Written, Same),
        (Rejected, Report, During, Answer, "first: completed", Idle, Same),
        (Rejected, Report, During, Nothing, "first: interrupted", Idle, Same),
        (Rejected, Report, After, Answer, "first: interrupted | -: completed", Idle, Same),
        (Rejected, Report, After, Nothing, "first: interrupted", Written, Same),
        (Rejected, Command, During, Answer, "first: completed", Idle, Same),
        (Rejected, Command, During, Nothing, "first: interrupted", Idle, Same),
        (Rejected, Command, After, Answer, "first: interrupted | -: completed", Idle, Same),
        (Rejected, Command, After, Nothing, "first: interrupted | -: open", Written, Same),
        (CutOff, Prompt, During, Answer, "first next: completed", Idle, Same),
        (CutOff, Prompt, During, Nothing, "first next: interrupted", Idle, Same),
        (CutOff, Prompt, After, Answer, "first: interrupted | next: completed", Idle, Same),
        (CutOff, Prompt, After, Nothing, "first: interrupted | next: open", Written, Same),
        (CutOff, Report, During, Answer, "first: completed", Idle, Same),
        (CutOff, Report, During, Nothing, "first: interrupted", Idle, Same),
        (CutOff, Report, After, Answer, "first: interrupted | -: completed", Idle, Same),
        (CutOff, Report, After, Nothing, "first: interrupted", Written, Same),
        (CutOff, Command, During, Answer, "first: completed", Idle, Same),
        (CutOff, Command, During, Nothing, "first: interrupted", Idle, Same),
        (CutOff, Command, After, Answer, "first: interrupted | -: completed", Idle, Same),
        (CutOff, Command, After, Nothing, "first: interrupted | -: open", Written, Same),
        // The interrupt ends the run as an abort does.
        (CommandInterrupted, Prompt, During, Answer, "-: interrupted | next: completed", Idle, Same),
        (CommandInterrupted, Prompt, During, Nothing, "next: interrupted", Idle, Same),
        (CommandInterrupted, Prompt, After, Answer, "-: interrupted | next: completed", Idle, Same),
        (CommandInterrupted, Prompt, After, Nothing, "-: interrupted | next: open", Written, Same),
        (CommandInterrupted, Report, During, Answer, "-: interrupted | -: completed", Idle, Same),
        (CommandInterrupted, Report, During, Nothing, "-: interrupted", Idle, Same),
        (CommandInterrupted, Report, After, Answer, "-: interrupted | -: completed", Idle, Same),
        (CommandInterrupted, Report, After, Nothing, "-: interrupted", Written, Same),
        (CommandInterrupted, Command, During, Answer, "-: interrupted | -: completed", Idle, Same),
        (CommandInterrupted, Command, During, Nothing, "-: interrupted", Idle, Same),
        (CommandInterrupted, Command, After, Answer, "-: interrupted | -: completed", Idle, Same),
        (CommandInterrupted, Command, After, Nothing, "-: interrupted | -: open", Written, Same),
        // What was sent before the call's last write was sent while opencode worked, and waits in
        // the Turn. The import's rows don't say when that was.
        (Died, Prompt, During, Nothing, "first next: open", Idle, Reads("first: interrupted | next: open")),
        (Died, Report, During, Nothing, "first: open", Idle, Same),
        (Died, Command, During, Nothing, "first: open", Idle, Reads("first: interrupted | -: open")),
        // What the user sends next went to a new process. A report doesn't show that there is one,
        // and until something does, the Turn stays open, as the `reader` docs ask.
        (Died, Prompt, After, Answer, "first: interrupted | next: completed", Idle, Same),
        (Died, Prompt, After, Nothing, "first: interrupted | next: open", Idle, Same),
        (Died, Report, After, Nothing, "first: open", Idle, Same),
        (Died, Command, After, Answer, "first: interrupted | -: completed", Idle, Same),
        (Died, Command, After, Nothing, "first: interrupted | -: open", Idle, Same),
    ]
};

const NOT_RUNNING: &str = "no step of 1.x's runs once 2.x has imported it, so it is a `Died` one";
const STILL_RUNS: &str = "the step hasn't ended";
const ONE_BY_ONE: &str = "opencode ends a step before it makes the next";
const NOT_RESUMED: &str = "nothing resumes a run that opencode died in, and its background \
                           Subagents die with it, so no step answers what it was sent, or a \
                           report";

/// The combinations that no history of either layout can hold, or hold apart from a row's, and why.
#[rustfmt::skip]
const IMPOSSIBLE: &[(LastStep, Next, Sent, Then, &str)] = {
    use {LastStep::*, Next::*, Sent::*, Then::*};
    &[
        (RunningTool, Prompt, During, Answer, ONE_BY_ONE),
        (RunningTool, Prompt, After, Answer, STILL_RUNS),
        (RunningTool, Prompt, After, Nothing, STILL_RUNS),
        (RunningTool, Report, During, Answer, ONE_BY_ONE),
        (RunningTool, Report, After, Answer, STILL_RUNS),
        (RunningTool, Report, After, Nothing, STILL_RUNS),
        (RunningTool, Command, During, Answer, ONE_BY_ONE),
        (RunningTool, Command, After, Answer, STILL_RUNS),
        (RunningTool, Command, After, Nothing, STILL_RUNS),
        (Died, Prompt, During, Answer, NOT_RESUMED),
        (Died, Report, During, Answer, NOT_RESUMED),
        (Died, Report, After, Answer, NOT_RESUMED),
        (Died, Command, During, Answer, NOT_RESUMED),
    ]
};

/// When the step of a `TURN_BOUNDARIES` history ends, after its first prompt.
const STEP_ENDED: i64 = 3;

/// Stores the history of a `TURN_BOUNDARIES` row, with its next message `sent` after the first
/// prompt.
fn turn_boundary_home(
    last: LastStep,
    next: Next,
    sent: i64,
    then: Then,
    layout: Layout,
) -> (Home, NativeSessionId) {
    let day = 24 * 60 * 60 * 1000;
    let time = now() - if last == LastStep::Died { day } else { 0 };
    let (home, main) = stepped_home(last, layout, time);

    match next {
        Next::Prompt => say(&home, &main, "next", time + sent, layout),
        Next::Report => {
            report_in_1x(&home, &main, "next", time + sent);
            if layout == Layout::Imported {
                add_synthetic_to_2x(&home, &main, "next", time + sent, REPORT);
            }
        }
        Next::Command => command_in_1x(&home, &main, "next", time + sent),
    }

    if then == Then::Answer {
        if next == Next::Command {
            run_subtask_of_command_in_1x(&home, &main, "next", "ran", time + 20, None);
        }
        match layout {
            Layout::V1 => {
                if next == Next::Command {
                    add_synthetic_to_1x(&home, &main, "summarize", time + 23, SUMMARIZE);
                }
                answer_in_1x(&home, &main, "answer", time + 24);
            }
            Layout::Imported => {
                if next == Next::Command {
                    summarize_in_both(&home, &main, time + 23);
                }
                answer_in_both(&home, &main, "answer", time + 24);
            }
        }
    }
    if layout == Layout::V1 {
        set_1x_updated(&home, time);
    }
    if last == LastStep::Died {
        // Its running call, the step's third part, reported output until opencode died.
        home.execute(&format!(
            "UPDATE part SET time_updated = {} WHERE id = 'prt_last_2'",
            time + STEP_ENDED
        ));
    }
    (home, main)
}

/// Adds the last step of a `TURN_BOUNDARIES` history, made at `time`, to 1.x's tables, and for an
/// import to 2.x's too, as `v1-migration.bun.ts` of 2.6.7 makes it.
fn add_last_step(
    home: &Home,
    session: &NativeSessionId,
    last: LastStep,
    time: i64,
    layout: Layout,
) {
    let unfinished = matches!(last, LastStep::RunningTool | LastStep::Died);
    let ended = (!unfinished).then_some(time - 1 + STEP_ENDED);
    // The import dates the end from when 1.x last wrote the row, which can be long after.
    let written = time + 60;
    let imported_end = (!unfinished).then_some(written);

    let failed = |name: &str, kind: &str| {
        let error = json!({"name": name, "data": {"message": "Overloaded"}});
        Some((error, json!({"type": kind, "message": "Overloaded"})))
    };
    let failed_call = |kind: &str, message: &str| json!({"status": "error", "error": {"type": kind, "message": message}});
    // Its finish, and its error and the state of its call, each with what the import makes of it.
    let (finish, error, call) = match last {
        LastStep::Answered => (Some("stop"), None, None),
        LastStep::CalledTool => {
            let content = json!([{"type": "text", "text": "notes.txt"}]);
            let state = json!({"status": "completed", "output": "notes.txt"});
            let import = json!({"status": "completed", "content": content});
            (Some("tool-calls"), None, Some((state, import)))
        }
        LastStep::Rejected => {
            let state = json!({"status": "error", "error": REJECTED});
            let import = failed_call("tool.execution", REJECTED);
            (Some("tool-calls"), None, Some((state, import)))
        }
        LastStep::RunningTool | LastStep::Died => {
            let message = "Tool execution was interrupted before V2 migration";
            let import = failed_call("tool.interrupted", message);
            (None, None, Some((json!({"status": "running"}), import)))
        }
        LastStep::Failed => (None, failed("APIError", "provider.error"), None),
        LastStep::Aborted => (None, failed("MessageAbortedError", "aborted"), None),
        LastStep::CutOff => (None, None, None),
        LastStep::CommandInterrupted => unreachable!("its step runs a command's Subagent"),
    };
    let (error, imported_error) = error.unzip();
    let step = json!({
        "role": "assistant", "finish": finish, "error": error,
        "time": {"created": time, "completed": ended},
    });

    let mut parts = vec![
        json!({"type": "step-start"}),
        json!({"type": "text", "text": "working"}),
    ];
    let mut content = vec![json!({"type": "text", "text": "working"})];
    if let Some((mut state, mut imported_state)) = call {
        let input = json!({"command": "ls"});
        state["input"] = input.clone();
        state["time"] = json!({"start": time, "end": ended});
        parts.push(json!({"type": "tool", "tool": "bash", "callID": "call_last", "state": state}));
        imported_state["input"] = input;
        content.push(json!({
            "type": "tool", "id": "call_last", "name": "bash", "state": imported_state,
            "time": {"created": time, "completed": ended},
        }));
    }
    home.execute(&format!(
        "INSERT INTO message VALUES ('msg_last', '{session}', {time}, {written}, '{step}')"
    ));
    for (number, part) in parts.iter().enumerate() {
        home.execute(&format!(
            "INSERT INTO part VALUES \
             ('prt_last_{number}', 'msg_last', '{session}', {time}, {time}, '{part}')"
        ));
    }

    if layout == Layout::Imported {
        let step = json!({
            "finish": finish, "error": imported_error, "content": content,
            "time": {"created": time, "completed": imported_end},
        });
        add_to_2x(home, session, "last", "assistant", time, &step);
    }
}

/// What `events` tell from the message `msg_{id}` on, which starts a Turn, as `turns` gives it.
fn turns_from(events: &[SessionEvent], id: &str) -> String {
    let first = Some(Anchor::opencode_message_id(format!("msg_{id}")));
    let from = events.iter().position(|told| told.event.anchor == first);
    turns(&events[from.unwrap_or(events.len())..])
}

/// What `events` tell, in the notation of `TURN_BOUNDARIES`.
fn turns(events: &[SessionEvent]) -> String {
    let mut turns: Vec<(Vec<&str>, String)> = Vec::new();
    for told in events {
        match &told.event.kind {
            EventKind::TurnStarted { .. } => turns.push((Vec::new(), "open".to_owned())),
            EventKind::UserMessage { .. } => {
                let prompt = prompts(std::slice::from_ref(told));
                match turns.last_mut() {
                    Some((sent, outcome)) if outcome == "open" => sent.extend(prompt),
                    _ => turns.push((prompt, "outside any Turn".to_owned())),
                }
            }
            EventKind::TurnFinished { outcome } => {
                turns.last_mut().unwrap().1 = match outcome {
                    TurnOutcome::Completed => "completed".to_owned(),
                    TurnOutcome::Interrupted => "interrupted".to_owned(),
                    TurnOutcome::Failed { error } if error == "Overloaded" => "failed".to_owned(),
                    other => format!("{other:?}"),
                }
            }
            _ => {}
        }
    }
    let turns: Vec<String> = turns
        .into_iter()
        .map(|(sent, outcome)| {
            let sent = if sent.is_empty() {
                "-".to_owned()
            } else {
                sent.join(" ")
            };
            format!("{sent}: {outcome}")
        })
        .collect();
    turns.join(" | ")
}

fn listed_as(home: &Home, session: &NativeSessionId) -> Listed {
    if is_listed_as_being_written(home, session) {
        Listed::Written
    } else {
        Listed::Idle
    }
}

#[test]
fn turns_end_where_opencodes_runs_do() {
    let mut wrong = Vec::new();
    for &(last, next, sent, then, expected, listed, import) in TURN_BOUNDARIES {
        for layout in [Layout::V1, Layout::Imported] {
            let (expected, listed) = match (layout, import) {
                (Layout::V1, _) => (expected, listed),
                (Layout::Imported, Import::Same) => (expected, Listed::Idle),
                (Layout::Imported, Import::Reads(turns)) => (turns, Listed::Idle),
                (Layout::Imported, Import::Impossible(_)) => continue,
            };
            let times = match sent {
                Sent::During => &[STEP_ENDED - 1][..],
                Sent::After => &[STEP_ENDED, STEP_ENDED + 7],
            };
            for &at in times {
                let case = format!("{last:?}, {next:?}, {sent:?} (at {at}), {then:?}, {layout:?}");
                // Names the row that a panic below comes from.
                println!("{case}");
                let (home, main) = turn_boundary_home(last, next, at, then, layout);
                let events = check_session(&home.reader(), &main);
                // What the recording holds comes before it.
                let read = turns_from(&events, "first");
                let read_listed = listed_as(&home, &main);
                if read != expected || read_listed != listed {
                    wrong.push(format!(
                        "{case}:\n  expected {expected} ({listed:?})\n  read     {read} ({read_listed:?})"
                    ));
                }
            }
        }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

#[test]
fn every_turn_boundary_is_in_the_table_or_impossible() {
    use {LastStep::*, Next::*, Sent::*, Then::*};
    let imports = TURN_BOUNDARIES.iter().filter_map(|row| match row.6 {
        Import::Impossible(reason) => Some(reason),
        _ => None,
    });
    let mut reasons = imports.chain(IMPOSSIBLE.iter().map(|row| row.4));
    assert!(reasons.all(|reason| !reason.is_empty() && !reason.contains('\n')));
    let listed: Vec<Combination> = TURN_BOUNDARIES
        .iter()
        .map(|&(last, next, sent, then, ..)| (last, next, sent, then))
        .chain(
            IMPOSSIBLE
                .iter()
                .map(|&(last, next, sent, then, _)| (last, next, sent, then)),
        )
        .collect();
    for last in [
        Answered,
        CalledTool,
        RunningTool,
        Failed,
        Aborted,
        Rejected,
        CutOff,
        CommandInterrupted,
        Died,
    ] {
        for next in [Prompt, Report, Command] {
            for sent in [During, After] {
                for then in [Answer, Nothing] {
                    let combination = (last, next, sent, then);
                    let found = listed.iter().filter(|&&found| found == combination).count();
                    assert_eq!(found, 1, "{combination:?} must be listed once");
                }
            }
        }
    }
}

/// How the compaction that 2.x ran after the import ended, in its `idle` row.
#[derive(Debug, Clone, Copy, PartialEq)]
enum V2Compaction {
    Completed,
    Interrupted,
    Failed,
}

/// The imported Turn's last step if it got one, how 2.x's compaction ended, the Turns that this
/// reads as, and the message that the last of them ends at.
type ImportedThen2x = (Option<LastStep>, V2Compaction, &'static str, &'static str);

/// How an imported 1.x Turn, which ended with the given step or got none, reads once 2.x runs a
/// compaction of its own. That adds a `compaction` row and an `idle` row, and no prompt or step.
/// The `idle` row says how the compaction ended, so the Turn keeps its own outcome, anchor and
/// time, and never tells the summary.
#[rustfmt::skip]
const IMPORTED_THEN_2X_COMPACTION: &[ImportedThen2x] = {
    use LastStep::*;
    use V2Compaction as Marker;
    &[
        (Some(Answered), Marker::Completed, "first: completed", "msg_last"),
        (Some(Answered), Marker::Interrupted, "first: completed", "msg_last"),
        (Some(Answered), Marker::Failed, "first: completed", "msg_last"),
        (None, Marker::Completed, "first: interrupted", "msg_first"),
        (None, Marker::Interrupted, "first: interrupted", "msg_first"),
        (None, Marker::Failed, "first: interrupted", "msg_first"),
        (Some(CalledTool), Marker::Completed, "first: interrupted", "msg_last"),
        (Some(CalledTool), Marker::Interrupted, "first: interrupted", "msg_last"),
        (Some(CalledTool), Marker::Failed, "first: interrupted", "msg_last"),
        (Some(Died), Marker::Completed, "first: interrupted", "msg_last"),
        (Some(Died), Marker::Interrupted, "first: interrupted", "msg_last"),
        (Some(Died), Marker::Failed, "first: interrupted", "msg_last"),
        (Some(Failed), Marker::Completed, "first: failed", "msg_last"),
        (Some(Failed), Marker::Interrupted, "first: failed", "msg_last"),
        (Some(Failed), Marker::Failed, "first: failed", "msg_last"),
        (Some(Aborted), Marker::Completed, "first: interrupted", "msg_last"),
        (Some(Aborted), Marker::Interrupted, "first: interrupted", "msg_last"),
        (Some(Aborted), Marker::Failed, "first: interrupted", "msg_last"),
        (Some(Rejected), Marker::Completed, "first: interrupted", "msg_last"),
        (Some(Rejected), Marker::Interrupted, "first: interrupted", "msg_last"),
        (Some(Rejected), Marker::Failed, "first: interrupted", "msg_last"),
        (Some(CutOff), Marker::Completed, "first: interrupted", "msg_last"),
        (Some(CutOff), Marker::Interrupted, "first: interrupted", "msg_last"),
        (Some(CutOff), Marker::Failed, "first: interrupted", "msg_last"),
        (Some(CommandInterrupted), Marker::Completed, "-: interrupted", "msg_last"),
        (Some(CommandInterrupted), Marker::Interrupted, "-: interrupted", "msg_last"),
        (Some(CommandInterrupted), Marker::Failed, "-: interrupted", "msg_last"),
    ]
};

#[test]
fn a_2x_compaction_after_an_import_leaves_the_imported_turn_as_it_ended() {
    let time = 1_798_100_000_000_i64;
    let mut wrong = Vec::new();
    for &(before, compaction, expected_turns, expected_anchor) in IMPORTED_THEN_2X_COMPACTION {
        let case = format!("{before:?}, {compaction:?}, Imported");
        println!("{case}");
        let (home, main) = match before {
            Some(last) => stepped_home(last, Layout::Imported, time),
            None => {
                let (home, main) = imported_home();
                say_in_both(&home, &main, "first", time);
                (home, main)
            }
        };
        let overloaded = json!({"type": "unknown", "message": "Overloaded"});
        let mut compacted = json!({
            "status": "failed", "reason": "manual", "error": overloaded,
            "time": {"created": time + 45},
        });
        if compaction == V2Compaction::Completed {
            compacted = json!({
                "status": "completed", "reason": "manual", "summary": "SUMMARY",
                "time": {"created": time + 45},
            });
        }
        add_to_2x(
            &home,
            &main,
            "compacted",
            "compaction",
            time + 45,
            &compacted,
        );
        let marker = match compaction {
            V2Compaction::Completed => json!({"outcome": "succeeded"}),
            V2Compaction::Interrupted => json!({"outcome": "interrupted"}),
            V2Compaction::Failed => json!({"outcome": "failed", "error": overloaded}),
        };
        add_to_2x(&home, &main, "idle", "idle", time + 100, &marker);

        let events = check_session(&home.reader(), &main);
        let from = events
            .iter()
            .position(|told| told.event.anchor == Some(Anchor::opencode_message_id("msg_first")))
            .unwrap_or(events.len());
        let tail = &events[from..];
        let read_turns = turns(tail);
        let read_anchor = turn_ends(tail)
            .last()
            .and_then(|(anchor, _)| anchor.as_ref().map(|anchor| anchor.value.clone()));
        let expected_time =
            Timestamp::from_unix_millis(if before.is_none() { time } else { time + 1 });
        let read_time = tail
            .iter()
            .rfind(|told| matches!(told.event.kind, EventKind::TurnFinished { .. }))
            .and_then(|told| told.timestamp);
        let leaked = texts(tail).contains(&"SUMMARY");
        if leaked {
            wrong.push(format!(
                "{case}:\n  compaction summary was told as the model's answer"
            ));
            continue;
        }

        let is_right = read_turns == expected_turns
            && read_anchor.as_deref() == Some(expected_anchor)
            && read_time == Some(expected_time);
        if !is_right {
            wrong.push(format!(
                "{case}:\n  expected {expected_turns} (at {expected_anchor}, {expected_time:?})\n  \
                 read     {read_turns} (at {read_anchor:?}, {read_time:?})"
            ));
        }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

#[test]
fn every_2x_compaction_after_an_import_is_in_the_table() {
    use LastStep::*;
    use V2Compaction as Marker;
    let befores = [
        None,
        Some(Answered),
        Some(CalledTool),
        Some(RunningTool),
        Some(Failed),
        Some(Aborted),
        Some(Rejected),
        Some(CutOff),
        Some(CommandInterrupted),
        Some(Died),
    ];
    for before in befores {
        let impossible = match before {
            Some(RunningTool) => Some(NOT_RUNNING),
            _ => None,
        };
        assert!(impossible.is_none_or(|reason| !reason.is_empty() && !reason.contains('\n')));
        for compaction in [Marker::Completed, Marker::Interrupted, Marker::Failed] {
            let rows = IMPORTED_THEN_2X_COMPACTION
                .iter()
                .filter(|&&(b, c, ..)| b == before && c == compaction)
                .count();
            let found = rows + usize::from(impossible.is_some());
            assert_eq!(found, 1, "({before:?}, {compaction:?}) must be listed once");
        }
    }
}

/// The step before a 1.x compaction.
#[derive(Debug, Clone, Copy, PartialEq)]
enum CompactedStep {
    /// The model finished its answer (`finish: "stop"`).
    Answered,
    /// It called a tool and ended (`finish: "tool-calls"`), so its run goes on.
    CalledTool,
    /// Its request overflowed the context (neither `finish` nor `error`, followed by an
    /// automatic `overflow: true` compaction).
    Overflowed,
}

/// Who asked for the compaction (`auto: false` vs `auto: true`).
#[derive(Debug, Clone, Copy, PartialEq)]
enum AskedBy {
    User,
    Opencode,
}

/// When the compaction was requested relative to the step before it.
#[derive(Debug, Clone, Copy, PartialEq)]
enum Requested {
    /// Before the step ended.
    During,
    /// After the step ended. After an `Overflowed` one, the user's request comes while opencode's own
    /// compaction for that runs, which then writes its summary.
    After,
    /// After a new prompt `second` arrived, before its first step. After an `Overflowed` step,
    /// opencode asks at once, so `second` came while the step ran.
    BeforeNextStep,
}

/// How the compaction's first summary step ended.
#[derive(Debug, Clone, Copy, PartialEq)]
enum SummaryEnd {
    /// It wrote its summary (`finish: "stop"`, no error).
    Written,
    /// The user stopped it (`MessageAbortedError`).
    Aborted,
    /// The model's API failed it (`APIError`).
    Failed,
    /// It overflowed the context itself (`finish: "error"`, `ContextOverflowError`).
    TooLarge,
    /// Stopped during a retry wait (`time.completed`, neither `finish` nor `error`).
    CutOff,
    /// It still runs (no `finish`, `error` or `time.completed`, recent).
    Running,
    /// opencode died during it (no `finish`, `error` or `time.completed`, old).
    Died,
}

/// What follows the compaction's summary step. No other message comes while one is done again:
/// `a_1x_run_that_redid_a_compaction_goes_on_to_any_user_message_it_got_meanwhile` has those.
#[derive(Debug, Clone, Copy, PartialEq)]
enum AfterCompaction {
    Nothing,
    /// A prompt `next` with no step after it.
    Unanswered,
    /// A prompt `next` answered directly without redoing the compaction.
    Answered,
    /// A prompt `next` whose run only wrote the redone summary step (plus opencode's `Continue`
    /// or replayed prompt for an automatic compaction).
    RedoneOnly,
    /// A prompt `next` whose run wrote the redone summary step and then answered.
    RedoneAnswered,
}

/// The Turns of a `COMPACTION_BOUNDARIES` history in 1.x's layout.
#[derive(Debug, Clone, Copy)]
enum CompactionV1 {
    Right(&'static str, Listed),
}

/// How a `COMPACTION_BOUNDARIES` row reads once 2.x has imported the history, when its session is
/// never listed as being written.
#[derive(Debug, Clone, Copy)]
enum CompactionImport {
    /// The Turns are those of the 1.x session.
    Same,
    /// The Turns are these.
    Reads(&'static str),
    /// There is no such import, for this reason.
    Impossible(&'static str),
}

type CompactionCombination = (
    CompactedStep,
    AskedBy,
    Requested,
    SummaryEnd,
    AfterCompaction,
);

const OPENCODE_AFTER_STEP: &str = "opencode starts an automatic compaction only after a step ends";
const OVERFLOW_DROPS_REQUEST: &str = "opencode requests its own compaction for the overflow later, so it does that one, and drops the user's older request once the summary is written";
const TOO_LARGE_NOT_REDONE: &str = "a compaction that overflowed has a finish, and 1.x does no request from before the last finish again";
const WRITTEN_NOT_REDONE: &str =
    "a written summary finishes the compaction, so the next run doesn't do it again";
const UNWRITTEN_REDONE: &str =
    "1.x keeps an unwritten compaction in its task list and does it again before answering";
const USER_REDO_STOPS: &str = "a run that does the user's compaction again ends there, unless another message comes meanwhile, which no `AfterCompaction` has";

/// Where a Turn ends around a 1.x compaction, for each combination of the step before it, who
/// asked for it, when it was requested, how its summary step ended, and what follows. Expected
/// values come from `docs/agents/harness-quirks.md` and opencode's source at v1.19.6 and v2.6.7,
/// not from what the reader returns.
#[rustfmt::skip]
const COMPACTION_BOUNDARIES: &[(
    CompactedStep,
    AskedBy,
    Requested,
    SummaryEnd,
    AfterCompaction,
    CompactionV1,
    CompactionImport,
)] = {
    use AfterCompaction as After;
    use AskedBy::*;
    use CompactedStep::*;
    use CompactionImport::{Impossible, Reads, Same};
    use CompactionV1::Right;
    use Listed::Idle;
    use Requested::*;
    use SummaryEnd::*;
    &[
        // Answered + User + During: the answer already completed Turn 1.
        (Answered, User, During, Written, After::Nothing, Right("first: completed", Idle), Same),
        (Answered, User, During, Written, After::Unanswered, Right("first: completed | next: open", Listed::Written), Same),
        (Answered, User, During, Written, After::Answered, Right("first: completed | next: completed", Idle), Same),
        (Answered, User, During, Aborted, After::Nothing, Right("first: completed", Idle), Same),
        (Answered, User, During, Aborted, After::Unanswered, Right("first: completed | next: open", Listed::Written), Same),
        (Answered, User, During, Aborted, After::RedoneOnly, Right("first: completed | next: interrupted", Idle), Same),
        (Answered, User, During, Failed, After::Nothing, Right("first: completed", Idle), Same),
        (Answered, User, During, Failed, After::Unanswered, Right("first: completed | next: open", Listed::Written), Same),
        (Answered, User, During, Failed, After::RedoneOnly, Right("first: completed | next: interrupted", Idle), Same),
        (Answered, User, During, TooLarge, After::Nothing, Right("first: completed", Idle), Same),
        (Answered, User, During, TooLarge, After::Unanswered, Right("first: completed | next: open", Listed::Written), Same),
        (Answered, User, During, TooLarge, After::Answered, Right("first: completed | next: completed", Idle), Same),
        (Answered, User, During, CutOff, After::Nothing, Right("first: completed", Idle), Same),
        (Answered, User, During, CutOff, After::Unanswered, Right("first: completed | next: open", Listed::Written), Same),
        (Answered, User, During, CutOff, After::RedoneOnly, Right("first: completed | next: interrupted", Idle), Same),
        (Answered, User, During, Running, After::Nothing, Right("first: completed", Idle), Impossible(NOT_RUNNING)),
        (Answered, User, During, Running, After::Unanswered, Right("first: completed | next: open", Listed::Written), Impossible(NOT_RUNNING)),
        (Answered, User, During, Died, After::Nothing, Right("first: completed", Idle), Same),
        (Answered, User, During, Died, After::Unanswered, Right("first: completed | next: open", Idle), Same),
        (Answered, User, During, Died, After::RedoneOnly, Right("first: completed | next: interrupted", Idle), Same),

        // Answered + User + After: idle compaction after an answer opens no Turn.
        (Answered, User, After, Written, After::Nothing, Right("first: completed", Idle), Same),
        (Answered, User, After, Written, After::Unanswered, Right("first: completed | next: open", Listed::Written), Same),
        (Answered, User, After, Written, After::Answered, Right("first: completed | next: completed", Idle), Same),
        (Answered, User, After, Aborted, After::Nothing, Right("first: completed", Idle), Same),
        (Answered, User, After, Aborted, After::Unanswered, Right("first: completed | next: open", Listed::Written), Same),
        (Answered, User, After, Aborted, After::RedoneOnly, Right("first: completed | next: interrupted", Idle), Same),
        (Answered, User, After, Failed, After::Nothing, Right("first: completed", Idle), Same),
        (Answered, User, After, Failed, After::Unanswered, Right("first: completed | next: open", Listed::Written), Same),
        (Answered, User, After, Failed, After::RedoneOnly, Right("first: completed | next: interrupted", Idle), Same),
        (Answered, User, After, TooLarge, After::Nothing, Right("first: completed", Idle), Same),
        (Answered, User, After, TooLarge, After::Unanswered, Right("first: completed | next: open", Listed::Written), Same),
        (Answered, User, After, TooLarge, After::Answered, Right("first: completed | next: completed", Idle), Same),
        (Answered, User, After, CutOff, After::Nothing, Right("first: completed", Idle), Same),
        (Answered, User, After, CutOff, After::Unanswered, Right("first: completed | next: open", Listed::Written), Same),
        (Answered, User, After, CutOff, After::RedoneOnly, Right("first: completed | next: interrupted", Idle), Same),
        (Answered, User, After, Running, After::Nothing, Right("first: completed", Idle), Impossible(NOT_RUNNING)),
        (Answered, User, After, Running, After::Unanswered, Right("first: completed | next: open", Listed::Written), Impossible(NOT_RUNNING)),
        (Answered, User, After, Died, After::Nothing, Right("first: completed", Idle), Same),
        (Answered, User, After, Died, After::Unanswered, Right("first: completed | next: open", Idle), Same),
        (Answered, User, After, Died, After::RedoneOnly, Right("first: completed | next: interrupted", Idle), Same),

        // Answered + User + BeforeNextStep: `/compact` sent after `second` before any step.
        (Answered, User, BeforeNextStep, Written, After::Nothing, Right("first: completed | second: interrupted", Idle), Same),
        (Answered, User, BeforeNextStep, Written, After::Unanswered, Right("first: completed | second: interrupted | next: open", Listed::Written), Same),
        (Answered, User, BeforeNextStep, Written, After::Answered, Right("first: completed | second: interrupted | next: completed", Idle), Same),
        (Answered, User, BeforeNextStep, Aborted, After::Nothing, Right("first: completed | second: interrupted", Idle), Same),
        (Answered, User, BeforeNextStep, Aborted, After::Unanswered, Right("first: completed | second: interrupted | next: open", Listed::Written), Same),
        (Answered, User, BeforeNextStep, Aborted, After::RedoneOnly, Right("first: completed | second: interrupted | next: interrupted", Idle), Same),
        (Answered, User, BeforeNextStep, Failed, After::Nothing, Right("first: completed | second: failed", Idle), Same),
        (Answered, User, BeforeNextStep, Failed, After::Unanswered, Right("first: completed | second: failed | next: open", Listed::Written), Same),
        (Answered, User, BeforeNextStep, Failed, After::RedoneOnly, Right("first: completed | second: failed | next: interrupted", Idle), Same),
        (Answered, User, BeforeNextStep, TooLarge, After::Nothing, Right("first: completed | second: failed", Idle), Same),
        (Answered, User, BeforeNextStep, TooLarge, After::Unanswered, Right("first: completed | second: failed | next: open", Listed::Written), Same),
        (Answered, User, BeforeNextStep, TooLarge, After::Answered, Right("first: completed | second: failed | next: completed", Idle), Same),
        (Answered, User, BeforeNextStep, CutOff, After::Nothing, Right("first: completed | second: interrupted", Idle), Same),
        (Answered, User, BeforeNextStep, CutOff, After::Unanswered, Right("first: completed | second: interrupted | next: open", Listed::Written), Same),
        (Answered, User, BeforeNextStep, CutOff, After::RedoneOnly, Right("first: completed | second: interrupted | next: interrupted", Idle), Same),
        (Answered, User, BeforeNextStep, Running, After::Nothing, Right("first: completed | second: open", Listed::Written), Impossible(NOT_RUNNING)),
        (Answered, User, BeforeNextStep, Running, After::Unanswered, Right("first: completed | second next: open", Listed::Written), Impossible(NOT_RUNNING)),
        (Answered, User, BeforeNextStep, Died, After::Nothing, Right("first: completed | second: open", Idle), Same),
        (Answered, User, BeforeNextStep, Died, After::Unanswered, Right("first: completed | second: interrupted | next: open", Idle), Same),
        (Answered, User, BeforeNextStep, Died, After::RedoneOnly, Right("first: completed | second: interrupted | next: interrupted", Idle), Same),

        // Answered + Opencode + After: answer's tokens overflowed, so opencode compacts in Turn 1.
        // opencode then tells the model to go on, and the same run answers that and `next`. If
        // opencode dies first, as it has by the time of the import, the answer still ends the Turn
        // that `next` joined, as in `TURN_BOUNDARIES` for a prompt that joined an answer's run.
        (Answered, Opencode, After, Written, After::Nothing, Right("first: open", Listed::Written), Reads("first: completed")),
        (Answered, Opencode, After, Written, After::Unanswered, Right("first next: open", Listed::Written), Reads("first next: completed")),
        (Answered, Opencode, After, Written, After::Answered, Right("first next: completed", Idle), Same),
        (Answered, Opencode, After, Aborted, After::Nothing, Right("first: interrupted", Idle), Same),
        (Answered, Opencode, After, Aborted, After::Unanswered, Right("first: interrupted | next: open", Listed::Written), Same),
        (Answered, Opencode, After, Aborted, After::RedoneOnly, Right("first: interrupted | next: open", Listed::Written), Same),
        (Answered, Opencode, After, Aborted, After::RedoneAnswered, Right("first: interrupted | next: completed", Idle), Same),
        (Answered, Opencode, After, Failed, After::Nothing, Right("first: failed", Idle), Same),
        (Answered, Opencode, After, Failed, After::Unanswered, Right("first: failed | next: open", Listed::Written), Same),
        (Answered, Opencode, After, Failed, After::RedoneOnly, Right("first: failed | next: open", Listed::Written), Same),
        (Answered, Opencode, After, Failed, After::RedoneAnswered, Right("first: failed | next: completed", Idle), Same),
        (Answered, Opencode, After, TooLarge, After::Nothing, Right("first: failed", Idle), Same),
        (Answered, Opencode, After, TooLarge, After::Unanswered, Right("first: failed | next: open", Listed::Written), Same),
        (Answered, Opencode, After, TooLarge, After::Answered, Right("first: failed | next: completed", Idle), Same),
        (Answered, Opencode, After, CutOff, After::Nothing, Right("first: interrupted", Idle), Same),
        (Answered, Opencode, After, CutOff, After::Unanswered, Right("first: interrupted | next: open", Listed::Written), Same),
        (Answered, Opencode, After, CutOff, After::RedoneOnly, Right("first: interrupted | next: open", Listed::Written), Same),
        (Answered, Opencode, After, CutOff, After::RedoneAnswered, Right("first: interrupted | next: completed", Idle), Same),
        (Answered, Opencode, After, Running, After::Nothing, Right("first: open", Listed::Written), Impossible(NOT_RUNNING)),
        (Answered, Opencode, After, Running, After::Unanswered, Right("first next: open", Listed::Written), Impossible(NOT_RUNNING)),
        (Answered, Opencode, After, Died, After::Nothing, Right("first: open", Idle), Same),
        (Answered, Opencode, After, Died, After::Unanswered, Right("first: interrupted | next: open", Idle), Same),
        (Answered, Opencode, After, Died, After::RedoneOnly, Right("first: interrupted | next: open", Idle), Same),
        (Answered, Opencode, After, Died, After::RedoneAnswered, Right("first: interrupted | next: completed", Idle), Same),

        // Answered + Opencode + BeforeNextStep: `second` triggers auto-compaction before its first step.
        (Answered, Opencode, BeforeNextStep, Written, After::Nothing, Right("first: completed | second: open", Listed::Written), Same),
        (Answered, Opencode, BeforeNextStep, Written, After::Unanswered, Right("first: completed | second next: open", Listed::Written), Same),
        (Answered, Opencode, BeforeNextStep, Written, After::Answered, Right("first: completed | second next: completed", Idle), Same),
        (Answered, Opencode, BeforeNextStep, Aborted, After::Nothing, Right("first: completed | second: interrupted", Idle), Same),
        (Answered, Opencode, BeforeNextStep, Aborted, After::Unanswered, Right("first: completed | second: interrupted | next: open", Listed::Written), Same),
        (Answered, Opencode, BeforeNextStep, Aborted, After::RedoneOnly, Right("first: completed | second: interrupted | next: open", Listed::Written), Same),
        (Answered, Opencode, BeforeNextStep, Aborted, After::RedoneAnswered, Right("first: completed | second: interrupted | next: completed", Idle), Same),
        (Answered, Opencode, BeforeNextStep, Failed, After::Nothing, Right("first: completed | second: failed", Idle), Same),
        (Answered, Opencode, BeforeNextStep, Failed, After::Unanswered, Right("first: completed | second: failed | next: open", Listed::Written), Same),
        (Answered, Opencode, BeforeNextStep, Failed, After::RedoneOnly, Right("first: completed | second: failed | next: open", Listed::Written), Same),
        (Answered, Opencode, BeforeNextStep, Failed, After::RedoneAnswered, Right("first: completed | second: failed | next: completed", Idle), Same),
        (Answered, Opencode, BeforeNextStep, TooLarge, After::Nothing, Right("first: completed | second: failed", Idle), Same),
        (Answered, Opencode, BeforeNextStep, TooLarge, After::Unanswered, Right("first: completed | second: failed | next: open", Listed::Written), Same),
        (Answered, Opencode, BeforeNextStep, TooLarge, After::Answered, Right("first: completed | second: failed | next: completed", Idle), Same),
        (Answered, Opencode, BeforeNextStep, CutOff, After::Nothing, Right("first: completed | second: interrupted", Idle), Same),
        (Answered, Opencode, BeforeNextStep, CutOff, After::Unanswered, Right("first: completed | second: interrupted | next: open", Listed::Written), Same),
        (Answered, Opencode, BeforeNextStep, CutOff, After::RedoneOnly, Right("first: completed | second: interrupted | next: open", Listed::Written), Same),
        (Answered, Opencode, BeforeNextStep, CutOff, After::RedoneAnswered, Right("first: completed | second: interrupted | next: completed", Idle), Same),
        (Answered, Opencode, BeforeNextStep, Running, After::Nothing, Right("first: completed | second: open", Listed::Written), Impossible(NOT_RUNNING)),
        (Answered, Opencode, BeforeNextStep, Running, After::Unanswered, Right("first: completed | second next: open", Listed::Written), Impossible(NOT_RUNNING)),
        (Answered, Opencode, BeforeNextStep, Died, After::Nothing, Right("first: completed | second: open", Idle), Same),
        (Answered, Opencode, BeforeNextStep, Died, After::Unanswered, Right("first: completed | second: interrupted | next: open", Idle), Same),
        (Answered, Opencode, BeforeNextStep, Died, After::RedoneOnly, Right("first: completed | second: interrupted | next: open", Idle), Same),
        (Answered, Opencode, BeforeNextStep, Died, After::RedoneAnswered, Right("first: completed | second: interrupted | next: completed", Idle), Same),

        // CalledTool + User + During: `/compact` sent while tool call ran cuts short and ends Turn 1.
        (CalledTool, User, During, Written, After::Nothing, Right("first: completed", Idle), Same),
        (CalledTool, User, During, Written, After::Unanswered, Right("first: completed | next: open", Listed::Written), Same),
        (CalledTool, User, During, Written, After::Answered, Right("first: completed | next: completed", Idle), Same),
        (CalledTool, User, During, Aborted, After::Nothing, Right("first: interrupted", Idle), Same),
        (CalledTool, User, During, Aborted, After::Unanswered, Right("first: interrupted | next: open", Listed::Written), Same),
        (CalledTool, User, During, Aborted, After::RedoneOnly, Right("first: interrupted | next: interrupted", Idle), Same),
        (CalledTool, User, During, Failed, After::Nothing, Right("first: failed", Idle), Same),
        (CalledTool, User, During, Failed, After::Unanswered, Right("first: failed | next: open", Listed::Written), Same),
        (CalledTool, User, During, Failed, After::RedoneOnly, Right("first: failed | next: interrupted", Idle), Same),
        (CalledTool, User, During, TooLarge, After::Nothing, Right("first: failed", Idle), Same),
        (CalledTool, User, During, TooLarge, After::Unanswered, Right("first: failed | next: open", Listed::Written), Same),
        (CalledTool, User, During, TooLarge, After::Answered, Right("first: failed | next: completed", Idle), Same),
        (CalledTool, User, During, CutOff, After::Nothing, Right("first: interrupted", Idle), Same),
        (CalledTool, User, During, CutOff, After::Unanswered, Right("first: interrupted | next: open", Listed::Written), Same),
        (CalledTool, User, During, CutOff, After::RedoneOnly, Right("first: interrupted | next: interrupted", Idle), Same),
        (CalledTool, User, During, Running, After::Nothing, Right("first: open", Listed::Written), Impossible(NOT_RUNNING)),
        (CalledTool, User, During, Running, After::Unanswered, Right("first next: open", Listed::Written), Impossible(NOT_RUNNING)),
        (CalledTool, User, During, Died, After::Nothing, Right("first: open", Idle), Same),
        (CalledTool, User, During, Died, After::Unanswered, Right("first: interrupted | next: open", Idle), Same),
        (CalledTool, User, During, Died, After::RedoneOnly, Right("first: interrupted | next: interrupted", Idle), Same),

        // CalledTool + User + After: `/compact` sent at or after the tool call ended while the run
        // goes on cuts short and ends Turn 1, matching `CalledTool + User + During`.
        (CalledTool, User, After, Written, After::Nothing, Right("first: completed", Idle), Same),
        (CalledTool, User, After, Written, After::Unanswered, Right("first: completed | next: open", Listed::Written), Same),
        (CalledTool, User, After, Written, After::Answered, Right("first: completed | next: completed", Idle), Same),
        (CalledTool, User, After, Aborted, After::Nothing, Right("first: interrupted", Idle), Same),
        (CalledTool, User, After, Aborted, After::Unanswered, Right("first: interrupted | next: open", Listed::Written), Same),
        (CalledTool, User, After, Aborted, After::RedoneOnly, Right("first: interrupted | next: interrupted", Idle), Same),
        (CalledTool, User, After, Failed, After::Nothing, Right("first: failed", Idle), Same),
        (CalledTool, User, After, Failed, After::Unanswered, Right("first: failed | next: open", Listed::Written), Same),
        (CalledTool, User, After, Failed, After::RedoneOnly, Right("first: failed | next: interrupted", Idle), Same),
        (CalledTool, User, After, TooLarge, After::Nothing, Right("first: failed", Idle), Same),
        (CalledTool, User, After, TooLarge, After::Unanswered, Right("first: failed | next: open", Listed::Written), Same),
        (CalledTool, User, After, TooLarge, After::Answered, Right("first: failed | next: completed", Idle), Same),
        (CalledTool, User, After, CutOff, After::Nothing, Right("first: interrupted", Idle), Same),
        (CalledTool, User, After, CutOff, After::Unanswered, Right("first: interrupted | next: open", Listed::Written), Same),
        (CalledTool, User, After, CutOff, After::RedoneOnly, Right("first: interrupted | next: interrupted", Idle), Same),
        (CalledTool, User, After, Running, After::Nothing, Right("first: open", Listed::Written), Impossible(NOT_RUNNING)),
        (CalledTool, User, After, Running, After::Unanswered, Right("first next: open", Listed::Written), Impossible(NOT_RUNNING)),
        (CalledTool, User, After, Died, After::Nothing, Right("first: open", Idle), Same),
        (CalledTool, User, After, Died, After::Unanswered, Right("first: interrupted | next: open", Idle), Same),
        (CalledTool, User, After, Died, After::RedoneOnly, Right("first: interrupted | next: interrupted", Idle), Same),

        // CalledTool + User + BeforeNextStep: `second` joined Turn 1, then `/compact` ended Turn 1.
        (CalledTool, User, BeforeNextStep, Written, After::Nothing, Right("first second: interrupted", Idle), Same),
        (CalledTool, User, BeforeNextStep, Written, After::Unanswered, Right("first second: interrupted | next: open", Listed::Written), Same),
        (CalledTool, User, BeforeNextStep, Written, After::Answered, Right("first second: interrupted | next: completed", Idle), Same),
        (CalledTool, User, BeforeNextStep, Aborted, After::Nothing, Right("first second: interrupted", Idle), Same),
        (CalledTool, User, BeforeNextStep, Aborted, After::Unanswered, Right("first second: interrupted | next: open", Listed::Written), Same),
        (CalledTool, User, BeforeNextStep, Aborted, After::RedoneOnly, Right("first second: interrupted | next: interrupted", Idle), Same),
        (CalledTool, User, BeforeNextStep, Failed, After::Nothing, Right("first second: failed", Idle), Same),
        (CalledTool, User, BeforeNextStep, Failed, After::Unanswered, Right("first second: failed | next: open", Listed::Written), Same),
        (CalledTool, User, BeforeNextStep, Failed, After::RedoneOnly, Right("first second: failed | next: interrupted", Idle), Same),
        (CalledTool, User, BeforeNextStep, TooLarge, After::Nothing, Right("first second: failed", Idle), Same),
        (CalledTool, User, BeforeNextStep, TooLarge, After::Unanswered, Right("first second: failed | next: open", Listed::Written), Same),
        (CalledTool, User, BeforeNextStep, TooLarge, After::Answered, Right("first second: failed | next: completed", Idle), Same),
        (CalledTool, User, BeforeNextStep, CutOff, After::Nothing, Right("first second: interrupted", Idle), Same),
        (CalledTool, User, BeforeNextStep, CutOff, After::Unanswered, Right("first second: interrupted | next: open", Listed::Written), Same),
        (CalledTool, User, BeforeNextStep, CutOff, After::RedoneOnly, Right("first second: interrupted | next: interrupted", Idle), Same),
        (CalledTool, User, BeforeNextStep, Running, After::Nothing, Right("first second: open", Listed::Written), Impossible(NOT_RUNNING)),
        (CalledTool, User, BeforeNextStep, Running, After::Unanswered, Right("first second next: open", Listed::Written), Impossible(NOT_RUNNING)),
        (CalledTool, User, BeforeNextStep, Died, After::Nothing, Right("first second: open", Idle), Same),
        (CalledTool, User, BeforeNextStep, Died, After::Unanswered, Right("first second: interrupted | next: open", Idle), Same),
        (CalledTool, User, BeforeNextStep, Died, After::RedoneOnly, Right("first second: interrupted | next: interrupted", Idle), Same),

        // CalledTool + Opencode + After: tool call filled context, opencode compacts and continues.
        (CalledTool, Opencode, After, Written, After::Nothing, Right("first: open", Listed::Written), Same),
        (CalledTool, Opencode, After, Written, After::Unanswered, Right("first next: open", Listed::Written), Same),
        (CalledTool, Opencode, After, Written, After::Answered, Right("first next: completed", Idle), Same),
        (CalledTool, Opencode, After, Aborted, After::Nothing, Right("first: interrupted", Idle), Same),
        (CalledTool, Opencode, After, Aborted, After::Unanswered, Right("first: interrupted | next: open", Listed::Written), Same),
        (CalledTool, Opencode, After, Aborted, After::RedoneOnly, Right("first: interrupted | next: open", Listed::Written), Same),
        (CalledTool, Opencode, After, Aborted, After::RedoneAnswered, Right("first: interrupted | next: completed", Idle), Same),
        (CalledTool, Opencode, After, Failed, After::Nothing, Right("first: failed", Idle), Same),
        (CalledTool, Opencode, After, Failed, After::Unanswered, Right("first: failed | next: open", Listed::Written), Same),
        (CalledTool, Opencode, After, Failed, After::RedoneOnly, Right("first: failed | next: open", Listed::Written), Same),
        (CalledTool, Opencode, After, Failed, After::RedoneAnswered, Right("first: failed | next: completed", Idle), Same),
        (CalledTool, Opencode, After, TooLarge, After::Nothing, Right("first: failed", Idle), Same),
        (CalledTool, Opencode, After, TooLarge, After::Unanswered, Right("first: failed | next: open", Listed::Written), Same),
        (CalledTool, Opencode, After, TooLarge, After::Answered, Right("first: failed | next: completed", Idle), Same),
        (CalledTool, Opencode, After, CutOff, After::Nothing, Right("first: interrupted", Idle), Same),
        (CalledTool, Opencode, After, CutOff, After::Unanswered, Right("first: interrupted | next: open", Listed::Written), Same),
        (CalledTool, Opencode, After, CutOff, After::RedoneOnly, Right("first: interrupted | next: open", Listed::Written), Same),
        (CalledTool, Opencode, After, CutOff, After::RedoneAnswered, Right("first: interrupted | next: completed", Idle), Same),
        (CalledTool, Opencode, After, Running, After::Nothing, Right("first: open", Listed::Written), Impossible(NOT_RUNNING)),
        (CalledTool, Opencode, After, Running, After::Unanswered, Right("first next: open", Listed::Written), Impossible(NOT_RUNNING)),
        (CalledTool, Opencode, After, Died, After::Nothing, Right("first: open", Idle), Same),
        (CalledTool, Opencode, After, Died, After::Unanswered, Right("first: interrupted | next: open", Idle), Same),
        (CalledTool, Opencode, After, Died, After::RedoneOnly, Right("first: interrupted | next: open", Idle), Same),
        (CalledTool, Opencode, After, Died, After::RedoneAnswered, Right("first: interrupted | next: completed", Idle), Same),

        // CalledTool + Opencode + BeforeNextStep: `second` joined Turn 1, then opencode compacts.
        (CalledTool, Opencode, BeforeNextStep, Written, After::Nothing, Right("first second: open", Listed::Written), Same),
        (CalledTool, Opencode, BeforeNextStep, Written, After::Unanswered, Right("first second next: open", Listed::Written), Same),
        (CalledTool, Opencode, BeforeNextStep, Written, After::Answered, Right("first second next: completed", Idle), Same),
        (CalledTool, Opencode, BeforeNextStep, Aborted, After::Nothing, Right("first second: interrupted", Idle), Same),
        (CalledTool, Opencode, BeforeNextStep, Aborted, After::Unanswered, Right("first second: interrupted | next: open", Listed::Written), Same),
        (CalledTool, Opencode, BeforeNextStep, Aborted, After::RedoneOnly, Right("first second: interrupted | next: open", Listed::Written), Same),
        (CalledTool, Opencode, BeforeNextStep, Aborted, After::RedoneAnswered, Right("first second: interrupted | next: completed", Idle), Same),
        (CalledTool, Opencode, BeforeNextStep, Failed, After::Nothing, Right("first second: failed", Idle), Same),
        (CalledTool, Opencode, BeforeNextStep, Failed, After::Unanswered, Right("first second: failed | next: open", Listed::Written), Same),
        (CalledTool, Opencode, BeforeNextStep, Failed, After::RedoneOnly, Right("first second: failed | next: open", Listed::Written), Same),
        (CalledTool, Opencode, BeforeNextStep, Failed, After::RedoneAnswered, Right("first second: failed | next: completed", Idle), Same),
        (CalledTool, Opencode, BeforeNextStep, TooLarge, After::Nothing, Right("first second: failed", Idle), Same),
        (CalledTool, Opencode, BeforeNextStep, TooLarge, After::Unanswered, Right("first second: failed | next: open", Listed::Written), Same),
        (CalledTool, Opencode, BeforeNextStep, TooLarge, After::Answered, Right("first second: failed | next: completed", Idle), Same),
        (CalledTool, Opencode, BeforeNextStep, CutOff, After::Nothing, Right("first second: interrupted", Idle), Same),
        (CalledTool, Opencode, BeforeNextStep, CutOff, After::Unanswered, Right("first second: interrupted | next: open", Listed::Written), Same),
        (CalledTool, Opencode, BeforeNextStep, CutOff, After::RedoneOnly, Right("first second: interrupted | next: open", Listed::Written), Same),
        (CalledTool, Opencode, BeforeNextStep, CutOff, After::RedoneAnswered, Right("first second: interrupted | next: completed", Idle), Same),
        (CalledTool, Opencode, BeforeNextStep, Running, After::Nothing, Right("first second: open", Listed::Written), Impossible(NOT_RUNNING)),
        (CalledTool, Opencode, BeforeNextStep, Running, After::Unanswered, Right("first second next: open", Listed::Written), Impossible(NOT_RUNNING)),
        (CalledTool, Opencode, BeforeNextStep, Died, After::Nothing, Right("first second: open", Idle), Same),
        (CalledTool, Opencode, BeforeNextStep, Died, After::Unanswered, Right("first second: interrupted | next: open", Idle), Same),
        (CalledTool, Opencode, BeforeNextStep, Died, After::RedoneOnly, Right("first second: interrupted | next: open", Idle), Same),
        (CalledTool, Opencode, BeforeNextStep, Died, After::RedoneAnswered, Right("first second: interrupted | next: completed", Idle), Same),

        // Overflowed + Opencode + After: overflow compaction replays `first` once written (since an
        // earlier Turn exists in the session).
        (Overflowed, Opencode, After, Written, After::Nothing, Right("first replayed: open", Listed::Written), Same),
        (Overflowed, Opencode, After, Written, After::Unanswered, Right("first replayed next: open", Listed::Written), Same),
        (Overflowed, Opencode, After, Written, After::Answered, Right("first replayed next: completed", Idle), Same),
        (Overflowed, Opencode, After, Aborted, After::Nothing, Right("first: interrupted", Idle), Same),
        (Overflowed, Opencode, After, Aborted, After::Unanswered, Right("first: interrupted | next: open", Listed::Written), Same),
        (Overflowed, Opencode, After, Aborted, After::RedoneOnly, Right("first: interrupted | next replayed: open", Listed::Written), Same),
        (Overflowed, Opencode, After, Aborted, After::RedoneAnswered, Right("first: interrupted | next replayed: completed", Idle), Same),
        (Overflowed, Opencode, After, Failed, After::Nothing, Right("first: failed", Idle), Same),
        (Overflowed, Opencode, After, Failed, After::Unanswered, Right("first: failed | next: open", Listed::Written), Same),
        (Overflowed, Opencode, After, Failed, After::RedoneOnly, Right("first: failed | next replayed: open", Listed::Written), Same),
        (Overflowed, Opencode, After, Failed, After::RedoneAnswered, Right("first: failed | next replayed: completed", Idle), Same),
        (Overflowed, Opencode, After, TooLarge, After::Nothing, Right("first: failed", Idle), Same),
        (Overflowed, Opencode, After, TooLarge, After::Unanswered, Right("first: failed | next: open", Listed::Written), Same),
        (Overflowed, Opencode, After, TooLarge, After::Answered, Right("first: failed | next: completed", Idle), Same),
        (Overflowed, Opencode, After, CutOff, After::Nothing, Right("first: interrupted", Idle), Same),
        (Overflowed, Opencode, After, CutOff, After::Unanswered, Right("first: interrupted | next: open", Listed::Written), Same),
        (Overflowed, Opencode, After, CutOff, After::RedoneOnly, Right("first: interrupted | next replayed: open", Listed::Written), Same),
        (Overflowed, Opencode, After, CutOff, After::RedoneAnswered, Right("first: interrupted | next replayed: completed", Idle), Same),
        (Overflowed, Opencode, After, Running, After::Nothing, Right("first: open", Listed::Written), Impossible(NOT_RUNNING)),
        (Overflowed, Opencode, After, Running, After::Unanswered, Right("first next: open", Listed::Written), Impossible(NOT_RUNNING)),
        // Without a summary step that ended, the import has nothing to explain the overflowed step,
        // so the Turn ends where that step did.
        (Overflowed, Opencode, After, Died, After::Nothing, Right("first: open", Idle), Reads("first: interrupted")),
        (Overflowed, Opencode, After, Died, After::Unanswered, Right("first: interrupted | next: open", Idle), Same),
        (Overflowed, Opencode, After, Died, After::RedoneOnly, Right("first: interrupted | next replayed: open", Idle), Same),
        (Overflowed, Opencode, After, Died, After::RedoneAnswered, Right("first: interrupted | next replayed: completed", Idle), Same),

        // Overflowed + Opencode + BeforeNextStep: `second` joined the step's run, so it is what
        // opencode sends again.
        (Overflowed, Opencode, BeforeNextStep, Written, After::Nothing, Right("first second replayed: open", Listed::Written), Same),
        (Overflowed, Opencode, BeforeNextStep, Written, After::Unanswered, Right("first second replayed next: open", Listed::Written), Same),
        (Overflowed, Opencode, BeforeNextStep, Written, After::Answered, Right("first second replayed next: completed", Idle), Same),
        (Overflowed, Opencode, BeforeNextStep, Aborted, After::Nothing, Right("first second: interrupted", Idle), Same),
        (Overflowed, Opencode, BeforeNextStep, Aborted, After::Unanswered, Right("first second: interrupted | next: open", Listed::Written), Same),
        (Overflowed, Opencode, BeforeNextStep, Aborted, After::RedoneOnly, Right("first second: interrupted | next replayed: open", Listed::Written), Same),
        (Overflowed, Opencode, BeforeNextStep, Aborted, After::RedoneAnswered, Right("first second: interrupted | next replayed: completed", Idle), Same),
        (Overflowed, Opencode, BeforeNextStep, Failed, After::Nothing, Right("first second: failed", Idle), Same),
        (Overflowed, Opencode, BeforeNextStep, Failed, After::Unanswered, Right("first second: failed | next: open", Listed::Written), Same),
        (Overflowed, Opencode, BeforeNextStep, Failed, After::RedoneOnly, Right("first second: failed | next replayed: open", Listed::Written), Same),
        (Overflowed, Opencode, BeforeNextStep, Failed, After::RedoneAnswered, Right("first second: failed | next replayed: completed", Idle), Same),
        (Overflowed, Opencode, BeforeNextStep, TooLarge, After::Nothing, Right("first second: failed", Idle), Same),
        (Overflowed, Opencode, BeforeNextStep, TooLarge, After::Unanswered, Right("first second: failed | next: open", Listed::Written), Same),
        (Overflowed, Opencode, BeforeNextStep, TooLarge, After::Answered, Right("first second: failed | next: completed", Idle), Same),
        (Overflowed, Opencode, BeforeNextStep, CutOff, After::Nothing, Right("first second: interrupted", Idle), Same),
        (Overflowed, Opencode, BeforeNextStep, CutOff, After::Unanswered, Right("first second: interrupted | next: open", Listed::Written), Same),
        (Overflowed, Opencode, BeforeNextStep, CutOff, After::RedoneOnly, Right("first second: interrupted | next replayed: open", Listed::Written), Same),
        (Overflowed, Opencode, BeforeNextStep, CutOff, After::RedoneAnswered, Right("first second: interrupted | next replayed: completed", Idle), Same),
        (Overflowed, Opencode, BeforeNextStep, Running, After::Nothing, Right("first second: open", Listed::Written), Impossible(NOT_RUNNING)),
        (Overflowed, Opencode, BeforeNextStep, Running, After::Unanswered, Right("first second next: open", Listed::Written), Impossible(NOT_RUNNING)),
        (Overflowed, Opencode, BeforeNextStep, Died, After::Nothing, Right("first second: open", Idle), Reads("first second: interrupted")),
        (Overflowed, Opencode, BeforeNextStep, Died, After::Unanswered, Right("first second: interrupted | next: open", Idle), Same),
        (Overflowed, Opencode, BeforeNextStep, Died, After::RedoneOnly, Right("first second: interrupted | next replayed: open", Idle), Same),
        (Overflowed, Opencode, BeforeNextStep, Died, After::RedoneAnswered, Right("first second: interrupted | next replayed: completed", Idle), Same),

        // Overflowed + User: `/compact` sent while opencode's own compaction for the overflow ran.
        // That one wrote its summary and sent `first` again. The run then does the user's, and ends
        // without answering what it sent again.
        (Overflowed, User, After, Written, After::Nothing, Right("first replayed: interrupted", Idle), Same),
        (Overflowed, User, After, Written, After::Unanswered, Right("first replayed: interrupted | next: open", Listed::Written), Same),
        (Overflowed, User, After, Written, After::Answered, Right("first replayed: interrupted | next: completed", Idle), Same),
        (Overflowed, User, After, Aborted, After::Nothing, Right("first replayed: interrupted", Idle), Same),
        (Overflowed, User, After, Aborted, After::Unanswered, Right("first replayed: interrupted | next: open", Listed::Written), Same),
        (Overflowed, User, After, Aborted, After::RedoneOnly, Right("first replayed: interrupted | next: interrupted", Idle), Same),
        (Overflowed, User, After, Failed, After::Nothing, Right("first replayed: failed", Idle), Same),
        (Overflowed, User, After, Failed, After::Unanswered, Right("first replayed: failed | next: open", Listed::Written), Same),
        (Overflowed, User, After, Failed, After::RedoneOnly, Right("first replayed: failed | next: interrupted", Idle), Same),
        (Overflowed, User, After, TooLarge, After::Nothing, Right("first replayed: failed", Idle), Same),
        (Overflowed, User, After, TooLarge, After::Unanswered, Right("first replayed: failed | next: open", Listed::Written), Same),
        (Overflowed, User, After, TooLarge, After::Answered, Right("first replayed: failed | next: completed", Idle), Same),
        (Overflowed, User, After, CutOff, After::Nothing, Right("first replayed: interrupted", Idle), Same),
        (Overflowed, User, After, CutOff, After::Unanswered, Right("first replayed: interrupted | next: open", Listed::Written), Same),
        (Overflowed, User, After, CutOff, After::RedoneOnly, Right("first replayed: interrupted | next: interrupted", Idle), Same),
        (Overflowed, User, After, Running, After::Nothing, Right("first replayed: open", Listed::Written), Impossible(NOT_RUNNING)),
        (Overflowed, User, After, Running, After::Unanswered, Right("first replayed next: open", Listed::Written), Impossible(NOT_RUNNING)),
        (Overflowed, User, After, Died, After::Nothing, Right("first replayed: open", Idle), Same),
        (Overflowed, User, After, Died, After::Unanswered, Right("first replayed: interrupted | next: open", Idle), Same),
        (Overflowed, User, After, Died, After::RedoneOnly, Right("first replayed: interrupted | next: interrupted", Idle), Same),
        (Overflowed, User, BeforeNextStep, Written, After::Nothing, Right("first second replayed: interrupted", Idle), Same),
        (Overflowed, User, BeforeNextStep, Written, After::Unanswered, Right("first second replayed: interrupted | next: open", Listed::Written), Same),
        (Overflowed, User, BeforeNextStep, Written, After::Answered, Right("first second replayed: interrupted | next: completed", Idle), Same),
        (Overflowed, User, BeforeNextStep, Aborted, After::Nothing, Right("first second replayed: interrupted", Idle), Same),
        (Overflowed, User, BeforeNextStep, Aborted, After::Unanswered, Right("first second replayed: interrupted | next: open", Listed::Written), Same),
        (Overflowed, User, BeforeNextStep, Aborted, After::RedoneOnly, Right("first second replayed: interrupted | next: interrupted", Idle), Same),
        (Overflowed, User, BeforeNextStep, Failed, After::Nothing, Right("first second replayed: failed", Idle), Same),
        (Overflowed, User, BeforeNextStep, Failed, After::Unanswered, Right("first second replayed: failed | next: open", Listed::Written), Same),
        (Overflowed, User, BeforeNextStep, Failed, After::RedoneOnly, Right("first second replayed: failed | next: interrupted", Idle), Same),
        (Overflowed, User, BeforeNextStep, TooLarge, After::Nothing, Right("first second replayed: failed", Idle), Same),
        (Overflowed, User, BeforeNextStep, TooLarge, After::Unanswered, Right("first second replayed: failed | next: open", Listed::Written), Same),
        (Overflowed, User, BeforeNextStep, TooLarge, After::Answered, Right("first second replayed: failed | next: completed", Idle), Same),
        (Overflowed, User, BeforeNextStep, CutOff, After::Nothing, Right("first second replayed: interrupted", Idle), Same),
        (Overflowed, User, BeforeNextStep, CutOff, After::Unanswered, Right("first second replayed: interrupted | next: open", Listed::Written), Same),
        (Overflowed, User, BeforeNextStep, CutOff, After::RedoneOnly, Right("first second replayed: interrupted | next: interrupted", Idle), Same),
        (Overflowed, User, BeforeNextStep, Running, After::Nothing, Right("first second replayed: open", Listed::Written), Impossible(NOT_RUNNING)),
        (Overflowed, User, BeforeNextStep, Running, After::Unanswered, Right("first second replayed next: open", Listed::Written), Impossible(NOT_RUNNING)),
        (Overflowed, User, BeforeNextStep, Died, After::Nothing, Right("first second replayed: open", Idle), Same),
        (Overflowed, User, BeforeNextStep, Died, After::Unanswered, Right("first second replayed: interrupted | next: open", Idle), Same),
        (Overflowed, User, BeforeNextStep, Died, After::RedoneOnly, Right("first second replayed: interrupted | next: interrupted", Idle), Same),
    ]
};

/// Why a compaction combination is impossible in either layout, if it is.
fn compaction_impossible_reason(combination: CompactionCombination) -> Option<&'static str> {
    use AfterCompaction as After;
    use AskedBy::*;
    use CompactedStep::*;
    use Requested::*;
    use SummaryEnd::*;
    match combination {
        (_, Opencode, During, _, _) => Some(OPENCODE_AFTER_STEP),
        (Overflowed, User, During, _, _) => Some(OVERFLOW_DROPS_REQUEST),
        (_, _, _, Written, After::RedoneOnly | After::RedoneAnswered) => Some(WRITTEN_NOT_REDONE),
        (_, _, _, TooLarge, After::RedoneOnly | After::RedoneAnswered) => {
            Some(TOO_LARGE_NOT_REDONE)
        }
        (_, _, _, Running, After::Answered | After::RedoneOnly | After::RedoneAnswered) => {
            Some(ONE_BY_ONE)
        }
        (_, _, _, Aborted | Failed | CutOff | Died, After::Answered) => Some(UNWRITTEN_REDONE),
        (_, User, _, Aborted | Failed | CutOff | Died, After::RedoneAnswered) => {
            Some(USER_REDO_STOPS)
        }
        _ => None,
    }
}

/// Adds what 1.x writes after a written automatic compaction: a replay of the overflowed prompt
/// (when an earlier Turn exists in the session) or synthetic `Continue`.
fn continue_after_auto_compaction(
    home: &Home,
    session: &NativeSessionId,
    overflow: bool,
    time: i64,
    layout: Layout,
) {
    if overflow {
        say(home, session, "replayed", time, layout);
    } else {
        add_synthetic_to_1x(home, session, "continue", time, "Continue");
        if layout == Layout::Imported {
            add_synthetic_to_2x(home, session, "continue", time, "Continue");
        }
    }
}

/// Builds the history of a `COMPACTION_BOUNDARIES` row in `layout`, with the compaction requested
/// at `requested_at` ms after the first prompt.
fn compaction_boundary_home(
    combination: CompactionCombination,
    requested_at: i64,
    layout: Layout,
) -> (Home, NativeSessionId) {
    let (before, who, when, summary, follows) = combination;
    let (home, main) = empty_home(layout);
    let day = 24 * 60 * 60 * 1000;
    let time = now() - if summary == SummaryEnd::Died { day } else { 0 };
    say(&home, &main, "first", time, layout);
    let last = match before {
        CompactedStep::Answered => LastStep::Answered,
        CompactedStep::CalledTool => LastStep::CalledTool,
        CompactedStep::Overflowed => LastStep::CutOff,
    };
    add_last_step(&home, &main, last, time + 1, layout);

    let req_time = time + requested_at;
    let overflow = before == CompactedStep::Overflowed;
    // opencode does a compaction that the user asks for after an overflow only once its own for that
    // has written its summary.
    let during_own = overflow && who == AskedBy::User;
    if during_own {
        let part = json!({"type": "compaction", "auto": true, "overflow": true});
        let requested = time + STEP_ENDED;
        send_part_in_1x(&home, &main, "own", requested, &part);
        add_1x_summary_row(
            &home,
            &main,
            "own_summary",
            Some("own"),
            (time + 4, Some(time + 9), time + 9),
            (Some("stop"), None),
            &[(
                "prt_own_summary",
                json!({"type": "text", "text": "SUMMARY"}),
            )],
        );
        maybe_add_compaction_to_2x(&home, &main, "own", requested, None, layout);
    }
    if when == Requested::BeforeNextStep {
        say(&home, &main, "second", req_time - 2, layout);
    }

    let part = match who {
        AskedBy::User => json!({"type": "compaction", "auto": false}),
        AskedBy::Opencode => json!({"type": "compaction", "auto": true, "overflow": overflow}),
    };
    send_part_in_1x(&home, &main, "compact", req_time, &part);
    if during_own {
        continue_after_auto_compaction(&home, &main, overflow, time + 10, layout);
    }

    let (finish, error, completed) = match summary {
        SummaryEnd::Written => (Some("stop"), None, Some(time + 12)),
        SummaryEnd::Aborted => (None, Some("MessageAbortedError"), Some(time + 12)),
        SummaryEnd::Failed => (None, Some("APIError"), Some(time + 12)),
        SummaryEnd::TooLarge => (Some("error"), Some("ContextOverflowError"), Some(time + 12)),
        SummaryEnd::CutOff => (None, None, Some(time + 12)),
        SummaryEnd::Running | SummaryEnd::Died => (None, None, None),
    };
    add_1x_summary_row(
        &home,
        &main,
        "summary",
        // The run takes a compaction on the last user message.
        Some(if during_own { "replayed" } else { "compact" }),
        (time + 11, completed, completed.unwrap_or(time + 11)),
        (finish, error),
        &[("prt_summary", json!({"type": "text", "text": "SUMMARY"}))],
    );
    if layout == Layout::Imported && during_own {
        // 2.6.7 keeps a summary step whose `parentID` is no compaction request, and drops the
        // request that so has none.
        let kept = json!({
            "agent": "compaction", "finish": finish, "error": v2_error_json(error),
            "time": {"created": time + 11, "completed": completed},
            "content": [{"type": "text", "text": "SUMMARY"}],
        });
        add_to_2x(&home, &main, "summary", "assistant", time + 11, &kept);
    } else if layout == Layout::Imported && error.is_none() && completed.is_some() {
        // It drops one whose `parentID` is the request, and keeps that as a `compaction` row only
        // if the step has `time.completed` and no `error`.
        let reason = if who == AskedBy::Opencode {
            "auto"
        } else {
            "manual"
        };
        let text = if finish.is_some() { "SUMMARY" } else { "" };
        let row = json!({
            "status": "completed", "reason": reason, "summary": text,
            "time": {"created": req_time},
        });
        add_to_2x(&home, &main, "compact", "compaction", req_time, &row);
    }

    if summary == SummaryEnd::Written && who == AskedBy::Opencode {
        continue_after_auto_compaction(&home, &main, overflow, time + 13, layout);
    }

    match follows {
        AfterCompaction::Nothing => {}
        AfterCompaction::Unanswered => say(&home, &main, "next", time + 20, layout),
        AfterCompaction::Answered => {
            say(&home, &main, "next", time + 20, layout);
            answer(&home, &main, "answer", time + 21, layout);
        }
        AfterCompaction::RedoneOnly | AfterCompaction::RedoneAnswered => {
            say(&home, &main, "next", time + 20, layout);
            add_1x_summary_row(
                &home,
                &main,
                "again",
                Some("next"),
                (time + 21, Some(time + 22), time + 22),
                (Some("stop"), None),
                &[(
                    "prt_again",
                    json!({"type": "text", "text": "REDONE_SUMMARY"}),
                )],
            );
            // 2.6.7 keeps a redone summary step because its `parentID` (`msg_next`) has no
            // compaction part.
            if layout == Layout::Imported {
                let kept = json!({
                    "agent": "compaction", "finish": "stop",
                    "time": {"created": time + 21, "completed": time + 22},
                    "content": [{"type": "text", "text": "REDONE_SUMMARY"}],
                });
                add_to_2x(&home, &main, "again", "assistant", time + 21, &kept);
            }
            if who == AskedBy::Opencode {
                continue_after_auto_compaction(&home, &main, overflow, time + 23, layout);
            }
            if follows == AfterCompaction::RedoneAnswered {
                answer(&home, &main, "answer", time + 24, layout);
            }
        }
    }

    if layout == Layout::V1 {
        set_1x_updated(&home, time);
    }
    (home, main)
}

fn check_compactions(step: CompactedStep) {
    let mut wrong = Vec::new();
    for &(before, who, when, summary, follows, v1, import) in COMPACTION_BOUNDARIES {
        if before != step {
            continue;
        }
        let CompactionV1::Right(v1_turns, v1_listed) = v1;
        for layout in [Layout::V1, Layout::Imported] {
            let (expected, listed) = match (layout, import) {
                (Layout::V1, _) => (v1_turns, v1_listed),
                (Layout::Imported, CompactionImport::Same) => (v1_turns, Listed::Idle),
                (Layout::Imported, CompactionImport::Reads(turns)) => (turns, Listed::Idle),
                (Layout::Imported, CompactionImport::Impossible(_)) => continue,
            };
            let times: &[i64] = match (before, who, when) {
                (_, _, Requested::During) => &[STEP_ENDED - 1],
                // While opencode's own compaction runs.
                (CompactedStep::Overflowed, AskedBy::User, Requested::After) => &[5, 7],
                (CompactedStep::Overflowed, AskedBy::User, Requested::BeforeNextStep) => &[7],
                // `second` comes 2 ms earlier, while the step ran.
                (CompactedStep::Overflowed, AskedBy::Opencode, Requested::BeforeNextStep) => {
                    &[STEP_ENDED + 1]
                }
                (_, _, Requested::After) => &[STEP_ENDED, STEP_ENDED + 7],
                (_, _, Requested::BeforeNextStep) => &[STEP_ENDED + 7],
            };
            for &at in times {
                let case = format!(
                    "{before:?}, {who:?}, {when:?} (at {at}), {summary:?}, {follows:?}, {layout:?}"
                );
                println!("{case}");
                let combination = (before, who, when, summary, follows);
                let (home, main) = compaction_boundary_home(combination, at, layout);
                let events = check_session(&home.reader(), &main);
                let read = turns_from(&events, "first");
                let read_listed = listed_as(&home, &main);
                let leaked: Vec<&str> = texts(&events)
                    .into_iter()
                    .filter(|text| matches!(*text, "SUMMARY" | "REDONE_SUMMARY"))
                    .collect();
                if !leaked.is_empty() {
                    wrong.push(format!(
                        "{case}:\n  compaction summary was told as the model's answer: {leaked:?}"
                    ));
                    continue;
                }
                let is_right = read == expected && read_listed == listed;
                if !is_right {
                    wrong.push(format!(
                        "{case}:\n  expected {expected} ({listed:?})\n  read     {read} ({read_listed:?})"
                    ));
                }
            }
        }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

#[test]
fn compactions_after_an_answer_end_where_opencodes_runs_do() {
    check_compactions(CompactedStep::Answered);
}

#[test]
fn compactions_after_a_tool_call_end_where_opencodes_runs_do() {
    check_compactions(CompactedStep::CalledTool);
}

#[test]
fn compactions_after_an_overflow_end_where_opencodes_runs_do() {
    check_compactions(CompactedStep::Overflowed);
}

#[test]
fn every_compaction_boundary_is_in_the_table_or_impossible() {
    use AfterCompaction as After;
    use AskedBy::*;
    use CompactedStep::*;
    use Requested::*;
    use SummaryEnd::*;

    for row in COMPACTION_BOUNDARIES {
        if let CompactionImport::Impossible(reason) = row.6 {
            assert!(!reason.is_empty() && !reason.contains('\n'), "{row:?}");
        }
    }
    let rows: Vec<CompactionCombination> = COMPACTION_BOUNDARIES
        .iter()
        .map(|&(before, who, when, summary, follows, ..)| (before, who, when, summary, follows))
        .collect();
    for before in [Answered, CalledTool, Overflowed] {
        for who in [User, Opencode] {
            for when in [During, After, BeforeNextStep] {
                for summary in [Written, Aborted, Failed, TooLarge, CutOff, Running, Died] {
                    for follows in [
                        After::Nothing,
                        After::Unanswered,
                        After::Answered,
                        After::RedoneOnly,
                        After::RedoneAnswered,
                    ] {
                        let combination = (before, who, when, summary, follows);
                        let in_table = rows.iter().filter(|&&row| row == combination).count();
                        let reason = compaction_impossible_reason(combination);
                        if let Some(reason) = reason {
                            assert!(
                                !reason.is_empty() && !reason.contains('\n'),
                                "{combination:?}"
                            );
                        }
                        let total = in_table + usize::from(reason.is_some());
                        assert_eq!(
                            total,
                            1,
                            "{combination:?} must be listed once (table: {in_table}, impossible: {})",
                            reason.is_some()
                        );
                    }
                }
            }
        }
    }
}

fn event_lines(home: &Home) -> String {
    let mut lines = String::new();
    let mut sessions = home.discover();
    sessions.sort_by_key(|session| session.created_at);
    for session in sessions {
        for event in home.read(&session.session_id) {
            lines.push_str(&serde_json::to_string(&event).unwrap());
            lines.push('\n');
        }
    }
    lines
}

#[test]
fn recorded_events_match() {
    let mut recordings = recordings();
    // Rewriting one fixture's events leaves the others alone, stale or not.
    if let Ok(name) = std::env::var("UPDATE_HARNESS_EVENTS") {
        let (version, scenario) = name.split_once('/').unwrap();
        let pinned = fixture(version, scenario).with_extension("events.jsonl");
        fs::write(pinned, event_lines(&Home::scenario(version, scenario))).unwrap();
        recordings = vec![(version.to_owned(), scenario.to_owned())];
    }
    for (version, scenario) in recordings {
        let pinned = fixture(&version, &scenario).with_extension("events.jsonl");
        let expected =
            fs::read_to_string(&pinned).unwrap_or_else(|err| panic!("{}: {err}", pinned.display()));
        assert_eq!(
            event_lines(&Home::scenario(&version, &scenario)),
            expected,
            "{version}/{scenario}"
        );
    }
}

/// What 2.x's `session_v2` row says while it runs the prompt `next`, once `next` is in 2.x's table
/// and before it has written the first step of its run.
fn run_next_in_2x(home: &Home, session: &NativeSessionId, time: i64) {
    say_in_2x(home, session, "next", time);
    home.execute(&format!(
        "UPDATE session_v2 SET time_busy = {time}, time_idle = NULL WHERE id = '{session}'"
    ));
}

/// The imported 1.x histories whose last step has no `time.completed`: an ordinary step that
/// opencode died in, the unended summary of an automatic compaction that the import dropped, a
/// kept unended summary, and the unended step that runs a command's Subagent, which the import
/// drops. With the notation of the Turn they end.
fn unended_imported_steps(time: i64) -> Vec<(&'static str, Home, NativeSessionId, &'static str)> {
    let mut homes = Vec::new();

    let (home, main) = stepped_home(LastStep::Died, Layout::Imported, time);
    homes.push(("died", home, main, "first"));

    let (home, main) = stepped_home(LastStep::CalledTool, Layout::Imported, time);
    let part = json!({"type": "compaction", "auto": true, "overflow": false});
    send_part_in_1x(&home, &main, "compact", time + 5, &part);
    let summary = json!({
        "role": "assistant", "parentID": "msg_compact", "summary": true,
        "time": {"created": time + 6},
    });
    say_in_1x(&home, &main, "summary", time + 6, &summary);
    homes.push(("dropped auto summary", home, main, "first"));

    let (home, main) = stepped_home(LastStep::CalledTool, Layout::Imported, time);
    ask_for_compaction_in_1x(&home, &main, "compact", time + 5);
    let parts = [("prt_summary", json!({"type": "text", "text": "SUMMARY"}))];
    let times = (time + 6, None, time + 7);
    add_1x_summary_row(
        &home,
        &main,
        "summary",
        Some("compact"),
        times,
        (None, None),
        &parts,
    );
    let created = (time + 6, time + 7);
    add_kept_summary_to_2x(&home, &main, "summary", created, (None, None));
    homes.push(("kept summary", home, main, "first"));

    let (home, main) = empty_home(Layout::Imported);
    command_in_1x(&home, &main, "first", time);
    let step = json!({
        "role": "assistant", "parentID": "msg_first", "time": {"created": time + 1},
    });
    let state = json!({
        "status": "running", "input": {"prompt": "review"}, "time": {"start": time + 1},
    });
    let call = json!({"type": "tool", "tool": "task", "callID": "call_task", "state": state});
    home.execute(&format!(
        "INSERT INTO message VALUES ('msg_task', '{main}', {0}, {0}, '{step}'); \
         INSERT INTO part VALUES ('prt_task', 'msg_task', '{main}', {0}, {0}, '{call}')",
        time + 1
    ));
    homes.push(("dropped subtask", home, main, "-"));
    homes
}

/// 2.x has imported a session, so 1.x runs none of its steps: one without an end is already
/// abandoned when 2.x starts the run of the next prompt, before it writes that run's first step.
#[test]
fn an_imported_1x_step_without_an_end_is_abandoned_while_2x_starts_the_next_run() {
    let time = now() - 1000;
    for (case, home, main, prompt) in unended_imported_steps(time) {
        run_next_in_2x(&home, &main, now());

        let events = check_session(&home.reader(), &main);
        let started = turns_from(&events, if prompt == "-" { "first" } else { prompt });
        assert_eq!(
            started,
            format!("{prompt}: interrupted | next: open"),
            "{case}"
        );
        if case == "dropped subtask" {
            assert_eq!(failed_calls(&events).len(), 1, "{case}");
        }

        answer_in_2x(&home, &main, "fresh", now() + 1);
        let events = check_session(&home.reader(), &main);
        assert_eq!(
            turns_from(&events, if prompt == "-" { "first" } else { prompt }),
            format!("{prompt}: interrupted | next: open"),
            "{case}, once 2.x writes a step"
        );
    }
}

#[test]
fn strips_trailing_stead_instructions_from_v1_and_v2_user_messages() {
    let wrapped =
        stead_harness::instructions::wrap_prompt_block(&stead_harness::instructions::build());
    let time = now();

    let sql_esc = |s: &str| s.replace('\'', "''");

    // 2.x user row with trailing block concatenated into text.
    let (home_v2, main_v2) = empty_home(Layout::Imported);
    let v2_data = json!({"text": format!("Hello v2\n\n{wrapped}")}).to_string();
    home_v2.execute(&format!(
        "INSERT INTO session_message \
         SELECT 'msg_stead_v2', '{main_v2}', 'user', coalesce(max(seq), 0) + 1, {time}, {time}, '{}' \
         FROM session_message WHERE session_id = '{main_v2}'",
        sql_esc(&v2_data),
    ));
    let v2_msgs: Vec<_> = home_v2
        .reader()
        .read(&main_v2, None)
        .unwrap()
        .into_iter()
        .filter_map(|ev| match ev.event.kind {
            EventKind::UserMessage { content, .. } => Some(content),
            _ => None,
        })
        .collect();
    assert!(
        v2_msgs
            .iter()
            .any(|blocks| blocks == &[stead_harness::ContentBlock::text("Hello v2")]),
        "v2 messages: {v2_msgs:?}"
    );
    assert!(
        !v2_msgs
            .iter()
            .flatten()
            .any(|block| matches!(block, stead_harness::ContentBlock::Text { text } if text.contains("<stead_instructions>"))),
        "v2 leaked instructions: {v2_msgs:?}"
    );

    // 1.x user row with separate text parts joined by `\n`.
    let (home_v1, main_v1) = empty_home(Layout::V1);
    let msg_json = json!({"role": "user", "time": {"created": time}}).to_string();
    let p1 = json!({"type": "text", "text": "Hello v1"}).to_string();
    let p2 = json!({"type": "text", "text": wrapped}).to_string();
    let t2 = time + 1;
    home_v1.execute(&format!(
        "INSERT INTO message VALUES ('msg_stead_test', '{main_v1}', {time}, {time}, '{}'); \
         INSERT INTO part VALUES ('prt_stead_1', 'msg_stead_test', '{main_v1}', {time}, {time}, '{}'); \
         INSERT INTO part VALUES ('prt_stead_2', 'msg_stead_test', '{main_v1}', {t2}, {t2}, '{}')",
        sql_esc(&msg_json),
        sql_esc(&p1),
        sql_esc(&p2),
    ));
    let v1_msgs: Vec<_> = home_v1
        .reader()
        .read(&main_v1, None)
        .unwrap()
        .into_iter()
        .filter_map(|ev| match ev.event.kind {
            EventKind::UserMessage { content, .. } => Some(content),
            _ => None,
        })
        .collect();
    assert!(
        v1_msgs
            .iter()
            .any(|blocks| blocks == &[stead_harness::ContentBlock::text("Hello v1")]),
        "v1 messages: {v1_msgs:?}"
    );
    assert!(
        !v1_msgs
            .iter()
            .flatten()
            .any(|block| matches!(block, stead_harness::ContentBlock::Text { text } if text.contains("<stead_instructions>"))),
        "v1 leaked instructions: {v1_msgs:?}"
    );

    // Subagent sessions (parent_id IS NOT NULL) must preserve quoted `<stead_instructions>` blocks
    // untouched in both 2.x and 1.x layouts.
    let quoted_task = format!("Inspect this block:\n\n{wrapped}");
    let v2_sub_data = json!({"text": quoted_task}).to_string();
    home_v2.execute(&format!(
        "CREATE TEMP TABLE added_sub_v2 AS SELECT * FROM session_v2 WHERE id = '{main_v2}'; \
         UPDATE added_sub_v2 SET id = 'ses_sub_v2', parent_id = '{main_v2}', time_created = {time}; \
         INSERT INTO session_v2 SELECT * FROM added_sub_v2; \
         INSERT INTO session_message VALUES \
         ('msg_sub_v2_u', 'ses_sub_v2', 'user', 1, {time}, {time}, '{}'), \
         ('msg_sub_v2_a', 'ses_sub_v2', 'assistant', 2, {time} + 1, {time} + 1, \
          '{{\"finish\":\"stop\",\"content\":[{{\"type\":\"text\",\"text\":\"ok\"}}]}}'), \
         ('msg_sub_v2_i', 'ses_sub_v2', 'idle', 3, {time} + 2, {time} + 2, \
          '{{\"outcome\":\"succeeded\"}}')",
        sql_esc(&v2_sub_data),
    ));
    let v2_sub_msgs: Vec<_> = home_v2
        .reader()
        .read(&NativeSessionId::new("ses_sub_v2"), None)
        .unwrap()
        .into_iter()
        .filter_map(|ev| match ev.event.kind {
            EventKind::UserMessage { content, .. } => Some(content),
            _ => None,
        })
        .collect();
    assert_eq!(
        v2_sub_msgs,
        vec![vec![stead_harness::ContentBlock::text(quoted_task.clone())]]
    );

    let v1_sub_part = json!({"type": "text", "text": quoted_task}).to_string();
    home_v1.execute(&format!(
        "CREATE TEMP TABLE added_sub_v1 AS SELECT * FROM session WHERE id = '{main_v1}'; \
         UPDATE added_sub_v1 SET id = 'ses_sub_v1', parent_id = '{main_v1}', time_created = {time}; \
         INSERT INTO session SELECT * FROM added_sub_v1; \
         INSERT INTO message VALUES ('msg_sub_v1_u', 'ses_sub_v1', {time}, {time}, '{}'); \
         INSERT INTO part VALUES ('prt_sub_v1_1', 'msg_sub_v1_u', 'ses_sub_v1', {time}, {time}, '{}')",
        sql_esc(&msg_json),
        sql_esc(&v1_sub_part),
    ));
    let v1_sub_msgs: Vec<_> = home_v1
        .reader()
        .read(&NativeSessionId::new("ses_sub_v1"), None)
        .unwrap()
        .into_iter()
        .filter_map(|ev| match ev.event.kind {
            EventKind::UserMessage { content, .. } => Some(content),
            _ => None,
        })
        .collect();
    assert_eq!(
        v1_sub_msgs,
        vec![vec![stead_harness::ContentBlock::text(quoted_task)]]
    );
}
