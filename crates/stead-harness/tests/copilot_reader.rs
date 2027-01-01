//! Seam 2 for the Copilot reader: the pinned session files in
//! `fixtures/copilot/<version>/session-state/` go in, and Harness events with anchors and
//! Migration's facts come out. `cargo xtask record-harness copilot <scenario>` records them.
//!
//! The `session` recording is one session that used a Subagent and was resumed once, and a
//! Fork of it. Every other scenario is one session, which ran in `/work/<scenario>`.

#[path = "session_checks/mod.rs"]
mod session_checks;

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::SystemTime;

use stead_harness::copilot::CopilotReader;
use stead_harness::event::{Anchor, AnchorKind, EventKind, NativeSessionId, SubagentOutcome};
use stead_harness::reader::{FlagReason, ParentLink, ReaderError, SessionEvent, SessionReader};
use stead_harness::time::Timestamp;

const VERSION: &str = "1.0.129";
/// The recorded session.
const SESSION: &str = "00000000-0000-4000-8000-000000000001";
/// Its Subagent's scope.
const SUBAGENT: &str = "00000000-0000-4000-8000-000000000016";
/// The Fork of the recorded session.
const FORK: &str = "00000000-0000-4000-8000-000000000058";

fn home() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("fixtures/copilot")
        .join(VERSION)
}

fn id(session: &str) -> NativeSessionId {
    NativeSessionId::new(session)
}

fn read(session: &str) -> Vec<SessionEvent> {
    CopilotReader::new(home()).read(&id(session), None).unwrap()
}

/// The sketch of the session that the scenario `name` recorded.
fn recorded(name: &str) -> Vec<String> {
    let cwd = Path::new("/work").join(name);
    let found = CopilotReader::new(home()).discover().unwrap();
    let session = found
        .iter()
        .find(|session| session.cwd.as_ref() == Some(&cwd))
        .unwrap_or_else(|| panic!("no recording of {name}"));
    sketch(&read(session.session_id.as_str()))
}

/// One line per event: what it is, what it says, and the Subagent it belongs to.
fn sketch(events: &[SessionEvent]) -> Vec<String> {
    events
        .iter()
        .map(|read| {
            let event = &read.event;
            let what = match &event.kind {
                EventKind::TurnStarted { .. } => "turn_started".to_owned(),
                EventKind::TurnFinished { outcome } => format!("turn_finished {outcome:?}"),
                EventKind::UserMessage { content, .. } => {
                    format!("user {}", serde_json::to_value(content).unwrap()[0]["text"])
                }
                EventKind::AssistantTextDelta { delta, .. } => format!("assistant {delta:?}"),
                EventKind::ReasoningDelta { .. } => "reasoning".to_owned(),
                EventKind::ToolCallStarted {
                    tool_name,
                    tool_kind,
                    title,
                    ..
                } => format!("tool {tool_name} {tool_kind:?} {title:?}"),
                EventKind::ToolCallFinished { status, .. } => format!("tool_finished {status:?}"),
                EventKind::SubagentStarted {
                    subagent,
                    description,
                    agent_type,
                    ..
                } => format!("subagent_started {subagent} {description:?} {agent_type:?}"),
                EventKind::SubagentFinished {
                    subagent, outcome, ..
                } => format!("subagent_finished {subagent} {outcome:?}"),
                EventKind::ModelChanged { model, .. } => format!("model_changed {model}"),
                // The framing around the deltas above.
                EventKind::AssistantMessageStarted { .. }
                | EventKind::AssistantMessageFinished { .. }
                | EventKind::ReasoningStarted { .. }
                | EventKind::ReasoningFinished { .. }
                | EventKind::ToolOutputDelta { .. } => return String::new(),
                other => format!("{other:?}"),
            };
            match &event.scope {
                Some(scope) => format!("[{scope}] {what}"),
                None => what,
            }
        })
        .filter(|line| !line.is_empty())
        .collect()
}

#[test]
fn a_full_read_gives_both_turns_and_the_subagents_scope() {
    let sub = |line: &str| format!("[{SUBAGENT}] {line}");
    let lines: Vec<String> = sketch(&read(SESSION))
        .into_iter()
        .filter(|line| !line.ends_with("reasoning"))
        // Its whole text is in the fixture, and is the model's to choose.
        .map(|line| match line.split_once("user \"Read the file") {
            Some((scope, _)) => format!("{scope}user \"Read the file…"),
            None => line,
        })
        .collect();
    assert_eq!(
        lines,
        [
            "turn_started".to_owned(),
            "user \"Use the task tool to have one sub-agent read notes.txt and add up its numbers. \
             Wait for it, then reply with the sum only.\""
                .to_owned(),
            "tool task Other \"Sum numbers in notes.txt\"".to_owned(),
            format!(
                "subagent_started {SUBAGENT} \"Sum numbers in notes.txt\" \
                 Some(\"general-purpose\")"
            ),
            sub("user \"Read the file…"),
            sub("tool view Read \"/work/notes.txt\""),
            sub("tool_finished Completed"),
            sub("assistant \"**Sum: 49**\\n\\nBreakdown:\\n- 12\\n- 7\\n- 30\\n\\n12 + 7 + 30 = 49\""),
            format!("subagent_finished {SUBAGENT} Completed"),
            "tool_finished Completed".to_owned(),
            "assistant \"49\"".to_owned(),
            "turn_finished Completed".to_owned(),
            "turn_started".to_owned(),
            "user \"Which three numbers were in the file? Answer from memory, in one short line.\""
                .to_owned(),
            "assistant \"12, 7, 30\"".to_owned(),
            "turn_finished Completed".to_owned(),
        ]
    );
}

/// The anchor of the event that ended the first Turn.
fn first_turn_end(events: &[SessionEvent]) -> (usize, Anchor) {
    let end = events
        .iter()
        .position(|read| matches!(read.event.kind, EventKind::TurnFinished { .. }))
        .unwrap();
    (end, events[end].event.anchor.clone().unwrap())
}

#[test]
fn every_event_has_an_anchor_and_a_time() {
    for read in read(SESSION) {
        let anchor = read.event.anchor.unwrap();
        assert_eq!(anchor.kind, AnchorKind::CopilotEventId);
        assert!(read.timestamp.is_some());
    }
}

#[test]
fn an_anchor_or_a_session_the_home_does_not_hold_is_an_error() {
    let reader = CopilotReader::new(home());
    for anchor in [
        Anchor::copilot_event_id("00000000-0000-4000-8000-999999999999"),
        Anchor::claude_uuid(first_turn_end(&read(SESSION)).1.value),
    ] {
        let err = reader.read(&id(SESSION), Some(&anchor)).unwrap_err();
        assert!(matches!(err, ReaderError::AnchorNotFound(missing) if missing == anchor));
    }
    for session in [
        "00000000-0000-4000-8000-999999999999",
        "../session-state/00000000-0000-4000-8000-000000000001",
        "",
    ] {
        let err = reader.read(&id(session), None).unwrap_err();
        assert!(matches!(err, ReaderError::SessionNotFound(_)), "{err}");
    }
}

/// `2026-12-23T07:49:00Z`, the minute of the recording.
const RECORDED: i64 = 1_798_012_140_000;

fn at(seconds_and_millis: i64) -> Option<Timestamp> {
    Some(Timestamp::from_unix_millis(RECORDED + seconds_and_millis))
}

#[test]
fn discovery_reports_each_session_and_where_the_fork_came_from() {
    let reader = CopilotReader::new(home());
    let found = reader.discover().unwrap();
    let of = |session: &str| {
        let found = found.iter().find(|found| found.session_id == id(session));
        found.unwrap_or_else(|| panic!("{session} was not discovered"))
    };
    let (source, fork) = (of(SESSION), of(FORK));

    assert_eq!(source.cwd.as_deref(), Some(Path::new("/work")));
    assert_eq!(
        source.title.as_deref(),
        Some(
            "Use the task tool to have one sub-agent read notes.txt and add up its numbers. \
             Wait for it, then reply with the sum only."
        )
    );
    assert_eq!(source.created_at, at(34_358));
    // The last event, not the time `workspace.yaml` stopped at.
    assert_eq!(source.updated_at, at(39_407));
    assert_eq!(source.parent, None);
    assert_eq!(source.fork, None);
    assert!(!source.being_written);
    assert_eq!(source.flagged, None);

    assert_eq!(fork.session_id, id(FORK));
    assert!(fork.title.as_deref().unwrap().ends_with("(fork)"));
    assert_eq!(fork.created_at, at(39_580));
    let origin = fork.fork.as_ref().unwrap();
    assert_eq!(origin.session_id, id(SESSION));
    // The Fork holds the whole source, so nothing of either comes after the fork point.
    let fork_point = origin.at.as_ref().unwrap();
    assert_eq!(reader.read(&id(SESSION), Some(fork_point)).unwrap(), []);
    assert_eq!(reader.read(&id(FORK), Some(fork_point)).unwrap(), []);
    assert_eq!(sketch(&read(FORK)), sketch(&read(SESSION)));
}

#[test]
fn a_message_queued_behind_a_failed_model_call_gets_a_turn_of_its_own() {
    assert_eq!(
        recorded("queued-after-error"),
        [
            "turn_started",
            "user \"Say hello.\"",
            "turn_finished Failed { error: \"400 The scripted model refused the request.\" }",
            "turn_started",
            "user \"Say goodbye instead.\"",
            "assistant \"Goodbye.\"",
            "turn_finished Completed",
        ]
    );
}

#[test]
fn a_reply_that_the_output_limit_cuts_off_goes_on_in_the_same_turn() {
    assert_eq!(
        recorded("cut-off-reply"),
        [
            "turn_started",
            "user \"Count to six.\"",
            "assistant \"One, two, three,\"",
            "assistant \"four, five, six.\"",
            "turn_finished Completed",
            // A reply that is only reasoning, and not cut off, ends its Turn.
            "turn_started",
            "user \"Say nothing.\"",
            "reasoning",
            "turn_finished Completed",
        ]
    );
}

#[test]
fn what_a_blocking_subagent_stop_hook_says_is_not_the_subagents_user_message() {
    let lines = recorded("subagent-stop-hook");
    // The Subagent's id, from the one line that starts it.
    let subagent = lines
        .iter()
        .find_map(|line| line.strip_prefix("subagent_started ")?.split(' ').next())
        .unwrap()
        .to_owned();
    let sub = |line: &str| format!("[{subagent}] {line}");
    assert_eq!(
        lines,
        [
            "turn_started".to_owned(),
            "user \"Have a sub-agent add 12 and 7.\"".to_owned(),
            "tool task Other \"Add two numbers\"".to_owned(),
            format!("subagent_started {subagent} \"Add two numbers\" Some(\"general-purpose\")"),
            sub("user \"Add 12 and 7.\""),
            sub("assistant \"The sum is 19.\""),
            sub("assistant \"The larger number is 12.\""),
            format!("subagent_finished {subagent} Completed"),
            "tool_finished Completed".to_owned(),
            "assistant \"19\"".to_owned(),
            "turn_finished Completed".to_owned(),
        ]
    );
}

/// A Copilot home in the temporary directory, removed when dropped.
struct TempHome(PathBuf);

impl TempHome {
    fn new() -> Self {
        static COUNT: AtomicU32 = AtomicU32::new(0);
        let home = std::env::temp_dir().join(format!(
            "stead-copilot-{}-{}",
            std::process::id(),
            COUNT.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = fs::remove_dir_all(&home);
        fs::create_dir_all(&home).unwrap();
        Self(home)
    }

    /// Writes a file of `session`.
    fn write(&self, session: &str, name: &str, contents: &str) {
        let dir = self.0.join("session-state").join(session);
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join(name), contents).unwrap();
    }

    fn reader(&self) -> CopilotReader {
        CopilotReader::new(&self.0)
    }
}

impl Drop for TempHome {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

/// A line of an event log. `extra` is more members of the record, each followed by a comma.
fn line(number: u32, kind: &str, extra: &str, data: &str) -> String {
    format!(
        "{{\"type\":\"{kind}\",{extra}\"id\":\"e{number}\",\
         \"timestamp\":\"2026-12-23T07:49:00.000Z\",\"data\":{data}}}\n"
    )
}

fn prompt(number: u32, text: &str) -> String {
    line(
        number,
        "user.message",
        "",
        &format!(r#"{{"content":"{text}","delivery":"idle"}}"#),
    )
}

fn reply(number: u32, text: &str) -> String {
    line(
        number,
        "assistant.message",
        "",
        &format!(r#"{{"messageId":"m{number}","content":"{text}","toolRequests":[]}}"#),
    )
}

fn turn_end(number: u32) -> String {
    line(number, "assistant.turn_end", "", "{}")
}

fn sketch_of(home: &TempHome) -> Vec<String> {
    sketch(&session_checks::check_session(&home.reader(), &id(SESSION)))
}

#[test]
fn a_turn_that_is_aborted_fails_or_is_cut_off_says_so() {
    let home = TempHome::new();
    let log = [
        prompt(1, "a"),
        line(2, "abort", "", r#"{"reason":"user_initiated"}"#),
        prompt(3, "b"),
        line(4, "session.error", "", r#"{"message":"quota"}"#),
        prompt(5, "c"),
        line(6, "session.shutdown", "", "{}"),
        prompt(7, "d"),
        // Still being written when it was read.
        "{\"type\":\"assistant.mess".to_owned(),
    ];
    home.write(SESSION, "events.jsonl", &log.concat());
    assert_eq!(
        sketch_of(&home),
        [
            "turn_started",
            "user \"a\"",
            "turn_finished Interrupted",
            "turn_started",
            "user \"b\"",
            "turn_finished Failed { error: \"quota\" }",
            "turn_started",
            "user \"c\"",
            "turn_finished Interrupted",
            "turn_started",
            "user \"d\"",
        ]
    );
}

#[test]
fn a_message_sent_mid_turn_joins_it_and_copilots_own_are_left_out() {
    let home = TempHome::new();
    let log = [
        prompt(1, "a"),
        line(
            2,
            "user.message",
            "",
            r#"{"content":"and b","delivery":"steering"}"#,
        ),
        line(
            3,
            "user.message",
            "",
            r#"{"content":"a skill's text","source":"skill-pdf"}"#,
        ),
        reply(4, "done"),
        turn_end(5),
    ];
    home.write(SESSION, "events.jsonl", &log.concat());
    assert_eq!(
        sketch_of(&home),
        [
            "turn_started",
            "user \"a\"",
            "user \"and b\"",
            "assistant \"done\"",
            "turn_finished Completed",
        ]
    );
}

fn tool(number: u32, kind: &str, data: &str) -> String {
    line(number, kind, "", data)
}

#[test]
fn a_turn_that_autopilot_marks_done_is_completed() {
    let home = TempHome::new();
    let log = [
        prompt(1, "a"),
        line(
            2,
            "assistant.message",
            "",
            r#"{"messageId":"m","content":"","toolRequests":[{"name":"task_complete"}]}"#,
        ),
        tool(
            3,
            "tool.execution_start",
            r#"{"toolCallId":"c","toolName":"task_complete","arguments":{}}"#,
        ),
        tool(
            4,
            "tool.execution_complete",
            r#"{"toolCallId":"c","success":true}"#,
        ),
        line(5, "session.task_complete", "", r#"{"success":true}"#),
        turn_end(6),
        line(7, "session.shutdown", "", "{}"),
    ];
    home.write(SESSION, "events.jsonl", &log.concat());
    assert_eq!(
        sketch_of(&home),
        [
            "turn_started",
            "user \"a\"",
            "tool task_complete Other \"task_complete\"",
            "tool_finished Completed",
            "turn_finished Completed",
        ]
    );
}

/// The user runs `echo hi` with `!`, as the call `c`.
fn command(number: u32) -> String {
    tool(
        number,
        "tool.user_requested",
        r#"{"toolCallId":"c","toolName":"bash","arguments":{"command":"echo hi"}}"#,
    )
}

fn command_started(number: u32) -> String {
    tool(
        number,
        "tool.execution_start",
        r#"{"toolCallId":"c","toolName":"bash","arguments":{"command":"echo hi"}}"#,
    )
}

fn command_finished(number: u32) -> String {
    tool(
        number,
        "tool.execution_complete",
        r#"{"toolCallId":"c","success":true,"isUserRequested":true,"result":{"content":"hi"}}"#,
    )
}

#[test]
fn a_command_the_user_runs_while_the_agent_is_idle_is_outside_any_turn() {
    for started in [String::new(), command_started(2)] {
        let home = TempHome::new();
        let log = [command(1), started.clone(), command_finished(3)];
        home.write(SESSION, "events.jsonl", &log.concat());
        assert_eq!(
            sketch_of(&home),
            ["tool bash Command \"echo hi\"", "tool_finished Completed",],
            "{started}"
        );
    }
}

#[test]
fn a_command_that_never_finished_leaves_no_turn_open() {
    for started in [String::new(), command_started(2)] {
        let home = TempHome::new();
        let log = [
            command(1),
            started.clone(),
            prompt(3, "a"),
            // Were it to finish after all, that isn't the end of the prompt's Turn.
            command_finished(4),
            reply(5, "done"),
            turn_end(6),
        ];
        home.write(SESSION, "events.jsonl", &log.concat());
        assert_eq!(
            sketch_of(&home),
            [
                "tool bash Command \"echo hi\"",
                "turn_started",
                "user \"a\"",
                "tool_finished Completed",
                "assistant \"done\"",
                "turn_finished Completed",
            ],
            "{started}"
        );
    }
}

#[test]
fn a_command_the_user_runs_during_a_turn_does_not_change_how_it_ends() {
    let home = TempHome::new();
    let log = [
        prompt(1, "a"),
        reply(2, "done"),
        command(3),
        command_started(4),
        command_finished(5),
        turn_end(6),
    ];
    home.write(SESSION, "events.jsonl", &log.concat());
    assert_eq!(
        sketch_of(&home),
        [
            "turn_started",
            "user \"a\"",
            "assistant \"done\"",
            "tool bash Command \"echo hi\"",
            "tool_finished Completed",
            "turn_finished Completed",
        ]
    );
}

#[test]
fn a_command_the_user_runs_before_an_autopilot_nudge_does_not_split_the_turn() {
    let home = TempHome::new();
    let log = [
        prompt(1, "a"),
        reply(2, "one"),
        turn_end(3),
        command(4),
        command_started(5),
        command_finished(6),
        nudge(7),
        reply(8, "two"),
        turn_end(9),
    ];
    home.write(SESSION, "events.jsonl", &log.concat());
    let turns: Vec<String> = sketch_of(&home)
        .into_iter()
        .filter(|line| line.starts_with("turn"))
        .collect();
    assert_eq!(turns, ["turn_started", "turn_finished Completed"]);
}

#[test]
fn a_command_the_user_runs_after_an_error_is_not_the_agent_recovering() {
    let home = TempHome::new();
    let log = [
        prompt(1, "a"),
        line(2, "session.error", "", r#"{"message":"quota"}"#),
        command(3),
        command_started(4),
        command_finished(5),
    ];
    home.write(SESSION, "events.jsonl", &log.concat());
    assert_eq!(
        sketch_of(&home),
        [
            "turn_started",
            "user \"a\"",
            "turn_finished Failed { error: \"quota\" }",
            "tool bash Command \"echo hi\"",
            "tool_finished Completed",
        ]
    );
}

#[test]
fn an_error_the_agent_recovers_from_does_not_end_the_turn() {
    let home = TempHome::new();
    let log = [
        prompt(1, "a"),
        line(2, "session.error", "", r#"{"message":"rate limited"}"#),
        nudge(3),
        reply(4, "done"),
        turn_end(5),
    ];
    home.write(SESSION, "events.jsonl", &log.concat());
    assert_eq!(
        sketch_of(&home),
        [
            "turn_started",
            "user \"a\"",
            "assistant \"done\"",
            "turn_finished Completed",
        ]
    );
}

/// The start of a call of the model, counted from 0 since the last message or wake-up.
fn call_start(number: u32, turn_id: u32) -> String {
    let data = format!(r#"{{"turnId":"{turn_id}"}}"#);
    line(number, "assistant.turn_start", "", &data)
}

#[test]
fn only_a_model_call_that_counts_on_from_a_reply_keeps_its_turn_open() {
    for (turn_id, expected) in [
        (1, vec!["turn_finished Failed { error: \"quota\" }"]),
        // Counted from 0 again, so the reply before it had ended its Turn.
        (0, vec!["turn_finished Completed"]),
    ] {
        let home = TempHome::new();
        let log = [
            prompt(1, "a"),
            call_start(2, 0),
            reply(3, "one"),
            turn_end(4),
            call_start(5, turn_id),
            turn_end(6),
            line(7, "session.error", "", r#"{"message":"quota"}"#),
        ];
        home.write(SESSION, "events.jsonl", &log.concat());
        let lines = sketch_of(&home);
        assert_eq!(lines[3..], expected, "{turn_id}");
    }
}

/// A message from `source`, delivered to an idle agent.
fn message_from(number: u32, text: &str, source: &str) -> String {
    line(
        number,
        "user.message",
        "",
        &format!(r#"{{"content":"{text}","source":"{source}","delivery":"idle"}}"#),
    )
}

/// What autopilot sends when the agent stops without saying its task is done.
fn nudge(number: u32) -> String {
    line(
        number,
        "user.message",
        "",
        r#"{"content":"not done yet","source":"autopilot","delivery":"idle","isAutopilotContinuation":true}"#,
    )
}

#[test]
fn an_autopilot_nudge_after_a_reply_keeps_the_turn_open() {
    let home = TempHome::new();
    let log = [
        prompt(1, "a"),
        reply(2, "one"),
        turn_end(3),
        line(4, "session.usage_checkpoint", "", "{}"),
        // An older version's record of what a Subagent in the background said.
        line(
            9,
            "assistant.message",
            "",
            r#"{"content":"","toolRequests":[],"parentToolCallId":"c"}"#,
        ),
        nudge(5),
        reply(6, "two"),
        turn_end(7),
        line(8, "session.shutdown", "", "{}"),
    ];
    home.write(SESSION, "events.jsonl", &log.concat());
    assert_eq!(
        sketch_of(&home),
        [
            "turn_started",
            "user \"a\"",
            "assistant \"one\"",
            "assistant \"two\"",
            "turn_finished Completed",
        ]
    );
}

/// A message Copilot had waiting until the agent stopped, or took in while it worked.
fn queued(number: u32, text: &str) -> String {
    line(
        number,
        "user.message",
        "",
        &format!(r#"{{"content":"{text}","messageId":"u{number}","delivery":"queued"}}"#),
    )
}

/// One call of the model, which answers the message `originating_message`, and the `agentStop`
/// hook that ran as it stopped.
fn stop(first: u32, text: &str, originating_message: &str, hook_output: &str) -> String {
    [
        line(
            first,
            "assistant.message",
            "",
            &format!(
                r#"{{"content":"{text}","toolRequests":[],"originatingMessageId":"{originating_message}"}}"#
            ),
        ),
        turn_end(first + 1),
        line(first + 2, "hook.start", "", r#"{"hookType":"agentStop"}"#),
        line(
            first + 3,
            "hook.end",
            "",
            &format!(r#"{{"hookType":"agentStop","success":true{hook_output}}}"#),
        ),
    ]
    .concat()
}

const BLOCKED: &str = r#","output":{"decision":"block","reason":"keep going"}"#;

#[test]
fn a_stop_hook_that_sends_the_agent_back_keeps_the_turn_open() {
    let home = TempHome::new();
    let log = [
        prompt(1, "a"),
        stop(10, "one", "u1", BLOCKED),
        queued(20, "keep going"),
        stop(30, "two", "u1", BLOCKED),
        queued(40, "keep going"),
        stop(50, "three", "u1", ""),
        // The user's own, though it says the same.
        queued(60, "keep going"),
        stop(70, "four", "u60", BLOCKED),
        queued(80, "keep going"),
        line(90, "session.shutdown", "", "{}"),
    ];
    home.write(SESSION, "events.jsonl", &log.concat());
    assert_eq!(
        sketch_of(&home),
        [
            "turn_started",
            "user \"a\"",
            "assistant \"one\"",
            "assistant \"two\"",
            "assistant \"three\"",
            "turn_finished Completed",
            "turn_started",
            "user \"keep going\"",
            "assistant \"four\"",
            "turn_finished Interrupted",
        ]
    );
}

#[test]
fn an_agent_sent_back_to_work_whose_next_model_call_fails_failed_the_turn() {
    let sent_back = [
        [stop(10, "one", "u1", BLOCKED), queued(20, "keep going")].concat(),
        [reply(10, "one"), turn_end(11), nudge(20)].concat(),
    ];
    for sent_back in sent_back {
        let home = TempHome::new();
        let log = [
            prompt(1, "a"),
            sent_back.clone(),
            // A call that fails ends without a message, before the error.
            line(30, "assistant.turn_start", "", "{}"),
            turn_end(31),
            line(32, "session.error", "", r#"{"message":"400 mock failure"}"#),
            line(33, "session.shutdown", "", "{}"),
        ];
        home.write(SESSION, "events.jsonl", &log.concat());
        assert_eq!(
            sketch_of(&home),
            [
                "turn_started",
                "user \"a\"",
                "assistant \"one\"",
                "turn_finished Failed { error: \"400 mock failure\" }",
            ],
            "{sent_back}"
        );
    }
}

#[test]
fn a_message_the_user_queued_starts_its_own_turn_after_a_stop_hook() {
    // Copilot stops all the same when a hook has blocked it too many times in a row.
    for hook_output in ["", BLOCKED] {
        let home = TempHome::new();
        let log = [
            prompt(1, "a"),
            stop(10, "one", "u1", hook_output),
            queued(20, "b"),
            stop(30, "two", "u20", hook_output),
        ];
        home.write(SESSION, "events.jsonl", &log.concat());
        assert_eq!(
            sketch_of(&home),
            [
                "turn_started",
                "user \"a\"",
                "assistant \"one\"",
                "turn_finished Completed",
                "turn_started",
                "user \"b\"",
                "assistant \"two\"",
                "turn_finished Completed",
            ],
            "{hook_output}"
        );
    }
}

#[test]
fn a_message_that_steers_the_agent_comes_before_what_a_stop_hook_said() {
    let home = TempHome::new();
    let log = [
        prompt(1, "a"),
        stop(10, "one", "u1", BLOCKED),
        queued(20, "and b"),
        stop(30, "two", "u1", ""),
        queued(40, "keep going"),
        stop(50, "three", "u1", ""),
    ];
    home.write(SESSION, "events.jsonl", &log.concat());
    assert_eq!(
        sketch_of(&home),
        [
            "turn_started",
            "user \"a\"",
            "assistant \"one\"",
            "user \"and b\"",
            "assistant \"two\"",
            "assistant \"three\"",
            "turn_finished Completed",
        ]
    );
}

/// The records of one `task_complete` call, numbered from `first`, ending its model call.
fn task_complete(first: u32, verdict: &str) -> String {
    let call = format!(r#""toolCallId":"c{first}""#);
    [
        line(
            first,
            "assistant.message",
            "",
            r#"{"content":"","toolRequests":[{"name":"task_complete"}]}"#,
        ),
        tool(
            first + 1,
            "tool.execution_start",
            &format!(r#"{{{call},"toolName":"task_complete","arguments":{{}}}}"#),
        ),
        tool(
            first + 2,
            "tool.execution_complete",
            &format!(r#"{{{call},"success":true}}"#),
        ),
        line(first + 3, "session.task_complete", "", verdict),
        turn_end(first + 4),
    ]
    .concat()
}

#[test]
fn a_rejected_completion_does_not_end_the_turn() {
    for accepted in [
        r#"{"success":true,"outcome":"completed"}"#,
        r#"{"success":false,"outcome":"blocked"}"#,
        r#"{"success":true}"#,
    ] {
        let home = TempHome::new();
        let log = [
            prompt(1, "a"),
            task_complete(10, r#"{"success":false,"outcome":"continue"}"#),
            // Before Copilot recorded an outcome.
            task_complete(20, r#"{"success":false}"#),
            task_complete(30, accepted),
        ];
        home.write(SESSION, "events.jsonl", &log.concat());
        let turns: Vec<String> = sketch_of(&home)
            .into_iter()
            .filter(|line| !line.starts_with("tool"))
            .collect();
        assert_eq!(
            turns,
            ["turn_started", "user \"a\"", "turn_finished Completed"],
            "{accepted}"
        );
        let events = home.reader().read(&id(SESSION), None).unwrap();
        let finished = events.last().unwrap().event.anchor.as_ref().unwrap();
        assert_eq!(finished.value, "e34", "{accepted}");
    }
}

#[test]
fn only_the_messages_copilot_shows_are_the_users() {
    for (source, shown) in [
        ("user", true),
        ("command-x", true),
        ("schedule-x", true),
        ("autopilot-objective", true),
        ("pr_auto", true),
        ("pr_auto_initial", true),
        ("pr_changed", true),
        ("agent-x", false),
        ("system", false),
        ("thinking-exhausted-continuation", false),
    ] {
        let home = TempHome::new();
        let log = [
            prompt(1, "a"),
            message_from(2, "b", source),
            reply(3, "done"),
            turn_end(4),
        ];
        home.write(SESSION, "events.jsonl", &log.concat());
        let expected: &[&str] = if shown {
            // A message that found the agent idle starts a Turn of its own.
            &[
                "turn_started",
                "user \"a\"",
                "turn_finished Interrupted",
                "turn_started",
                "user \"b\"",
                "assistant \"done\"",
                "turn_finished Completed",
            ]
        } else {
            &[
                "turn_started",
                "user \"a\"",
                "assistant \"done\"",
                "turn_finished Completed",
            ]
        };
        assert_eq!(sketch_of(&home), expected, "{source}");
    }
}

#[test]
fn a_subagents_task_is_its_user_message_and_what_copilot_adds_is_not() {
    let home = TempHome::new();
    let to_subagent =
        |number: u32, data: &str| line(number, "user.message", r#""agentId":"s","#, data);
    let log = [
        prompt(1, "a"),
        to_subagent(2, r#"{"content":"the task","source":"agent-x"}"#),
        to_subagent(3, r#"{"content":"a skill's text","source":"skill-pdf"}"#),
        // The schema lets a message have no source.
        to_subagent(4, r#"{"content":"another task"}"#),
    ];
    home.write(SESSION, "events.jsonl", &log.concat());
    assert_eq!(
        sketch_of(&home),
        [
            "turn_started",
            "user \"a\"",
            "[s] user \"the task\"",
            "[s] user \"another task\"",
        ]
    );
}

/// A record of the Subagent `s`, which the call `c` started.
fn of_subagent(number: u32, kind: &str, data: &str) -> String {
    line(number, kind, r#""agentId":"s","#, data)
}

fn subagent_started(number: u32) -> String {
    of_subagent(number, "subagent.started", r#"{"toolCallId":"c"}"#)
}

fn subagent_completed(number: u32) -> String {
    of_subagent(number, "subagent.completed", r#"{"toolCallId":"c"}"#)
}

/// What Copilot logs when it cancels a Subagent, and as its server ends for one that had
/// already finished.
fn subagent_cancelled(number: u32) -> String {
    let data = r#"{"toolCallId":"c","cancelled":true}"#;
    of_subagent(number, "subagent.completed", data)
}

fn subagent_reply(number: u32, text: &str) -> String {
    let data = format!(r#"{{"content":"{text}","toolRequests":[]}}"#);
    of_subagent(number, "assistant.message", &data)
}

/// One call of the Subagent's model, numbered from `first`, that replies `text`.
fn subagent_call(first: u32, turn_id: u32, text: &str) -> String {
    let turn = format!(r#"{{"turnId":"{turn_id}"}}"#);
    [
        of_subagent(first, "assistant.turn_start", &turn),
        subagent_reply(first + 1, text),
        of_subagent(first + 2, "assistant.turn_end", &turn),
    ]
    .concat()
}

/// What another agent sends the Subagent for it to do.
fn subagent_task(number: u32, text: &str) -> String {
    let data = format!(r#"{{"content":"{text}","source":"agent-x"}}"#);
    of_subagent(number, "user.message", &data)
}

/// The `subagent_finished` lines of the session.
fn finishes(home: &TempHome) -> Vec<String> {
    sketch_of(home)
        .into_iter()
        .filter(|line| line.contains("subagent_finished"))
        .collect()
}

/// The finishes of a session in which the Subagent finished its first task, and then `after`
/// was logged.
fn finishes_after(after: &[String]) -> Vec<String> {
    let home = TempHome::new();
    let log = [
        subagent_started(1),
        subagent_task(2, "a"),
        subagent_call(3, 0, "one"),
        subagent_completed(6),
        after.concat(),
    ];
    home.write(SESSION, "events.jsonl", &log.concat());
    finishes(&home)
}

#[test]
fn a_finished_subagent_that_the_shutdown_cancels_stays_completed() {
    assert_eq!(
        finishes_after(&[subagent_cancelled(10), shutdown(11),]),
        ["subagent_finished s Completed"]
    );
}

#[test]
fn a_subagent_cancelled_before_it_finished_is_stopped() {
    let home = TempHome::new();
    let log = [
        subagent_started(1),
        subagent_task(2, "a"),
        of_subagent(3, "assistant.turn_start", r#"{"turnId":"0"}"#),
        of_subagent(4, "assistant.turn_end", r#"{"turnId":"0"}"#),
        subagent_cancelled(5),
        shutdown(6),
    ];
    home.write(SESSION, "events.jsonl", &log.concat());
    assert_eq!(
        sketch_of(&home),
        [
            "subagent_started s \"\" None",
            "[s] user \"a\"",
            "subagent_finished s Stopped",
        ]
    );
}

/// The result of each finish of a Subagent in the session.
fn results(home: &TempHome) -> Vec<Option<String>> {
    session_checks::check_session(&home.reader(), &id(SESSION))
        .into_iter()
        .filter_map(|read| match read.event.kind {
            EventKind::SubagentFinished { result, .. } => Some(result),
            _ => None,
        })
        .collect()
}

fn shutdown(number: u32) -> String {
    line(number, "session.shutdown", "", "{}")
}

#[test]
fn a_subagent_still_running_when_its_session_shuts_down_is_stopped() {
    let home = TempHome::new();
    let log = [
        prompt(1, "a"),
        subagent_started(2),
        subagent_task(3, "b"),
        subagent_call(4, 0, "one"),
        shutdown(7),
    ];
    home.write(SESSION, "events.jsonl", &log.concat());
    assert_eq!(
        sketch_of(&home),
        [
            "turn_started",
            "user \"a\"",
            "subagent_started s \"\" None",
            "[s] user \"b\"",
            "[s] assistant \"one\"",
            "subagent_finished s Stopped",
            "turn_finished Interrupted",
        ]
    );
    assert_eq!(results(&home), [Some("one".to_owned())]);
}

#[test]
fn a_running_subagent_that_has_not_replied_to_its_new_task_stops_with_no_result() {
    let home = TempHome::new();
    let log = [
        subagent_started(1),
        subagent_task(2, "a"),
        subagent_call(3, 0, "one"),
        subagent_task(6, "b"),
        shutdown(7),
    ];
    home.write(SESSION, "events.jsonl", &log.concat());
    assert_eq!(results(&home), [None]);
}

#[test]
fn further_work_that_the_shutdown_cuts_off_stops_the_subagent_once() {
    for (work, result) in [
        // It hasn't replied to the new task.
        (vec![subagent_task(10, "b")], None),
        // It replied, but the call of the model that replied never ended.
        (
            vec![subagent_task(10, "b"), subagent_reply(11, "two")],
            Some("two".to_owned()),
        ),
    ] {
        let home = TempHome::new();
        let log = [
            subagent_started(1),
            subagent_task(2, "a"),
            subagent_call(3, 0, "one"),
            subagent_completed(6),
            work.concat(),
            shutdown(20),
            shutdown(21),
        ];
        home.write(SESSION, "events.jsonl", &log.concat());
        assert_eq!(
            finishes(&home),
            [
                "subagent_finished s Completed",
                "subagent_finished s Stopped",
            ],
            "{work:?}"
        );
        assert_eq!(results(&home), [Some("one".to_owned()), result], "{work:?}");
    }
}

#[test]
fn a_subagent_with_nothing_new_is_not_finished_again_by_the_shutdown() {
    let failed = of_subagent(
        6,
        "subagent.failed",
        r#"{"toolCallId":"c","error":"quota"}"#,
    );
    // Further work that ended with a reply, and then the stdin-closed case.
    let more_work = [
        subagent_completed(6),
        subagent_task(10, "b"),
        subagent_call(11, 0, "two"),
        subagent_cancelled(14),
    ]
    .concat();
    let completed = "subagent_finished s Completed";
    for (log, expected) in [
        (subagent_completed(6), vec![completed]),
        (subagent_cancelled(6), vec!["subagent_finished s Stopped"]),
        (
            failed,
            vec!["subagent_finished s Failed { error: \"quota\" }"],
        ),
        (more_work, vec![completed, completed]),
    ] {
        let home = TempHome::new();
        let whole = [subagent_started(1), log.clone(), shutdown(20)];
        home.write(SESSION, "events.jsonl", &whole.concat());
        assert_eq!(finishes(&home), expected, "{log}");
    }
}

/// A `task` call that the Subagent `outer` makes.
fn outer_task(number: u32, call: &str) -> String {
    let data = format!(r#"{{"toolCallId":"{call}","toolName":"task","arguments":{{}}}}"#);
    line(
        number,
        "tool.execution_start",
        r#""agentId":"outer","#,
        &data,
    )
}

#[test]
fn running_subagents_stop_in_the_order_they_started_each_in_its_starters_scope() {
    let home = TempHome::new();
    let started = |number: u32, subagent: &str, call: &str| {
        line(
            number,
            "subagent.started",
            &format!(r#""agentId":"{subagent}","#),
            &format!(r#"{{"toolCallId":"{call}"}}"#),
        )
    };
    let log = [
        started(1, "outer", "o"),
        outer_task(2, "n"),
        started(3, "nested", "n"),
        started(4, "b", "2"),
        started(5, "a", "1"),
        shutdown(6),
    ];
    home.write(SESSION, "events.jsonl", &log.concat());
    assert_eq!(
        finishes(&home),
        [
            "subagent_finished outer Stopped",
            "[outer] subagent_finished nested Stopped",
            "subagent_finished b Stopped",
            "subagent_finished a Stopped",
        ]
    );
}

#[test]
fn a_resume_stops_running_subagents_only_if_the_earlier_process_left_nothing_running() {
    for (data, stops) in [
        ("{}", true),
        (r#"{"sessionWasActive":true}"#, false),
        (r#"{"continuePendingWork":true}"#, false),
    ] {
        let home = TempHome::new();
        let log = [
            prompt(1, "a"),
            subagent_started(2),
            line(3, "session.resume", "", data),
        ];
        home.write(SESSION, "events.jsonl", &log.concat());
        let lines = sketch_of(&home);
        let expected: &[&str] = if stops {
            &["subagent_finished s Stopped", "turn_finished Interrupted"]
        } else {
            &[]
        };
        assert_eq!(lines[3..], *expected, "{data}: {lines:?}");
    }
}

#[test]
fn a_finished_subagent_that_is_sent_more_work_finishes_again() {
    // It is cut off before its reply, or between a tool call and the reply to it.
    let tool_call = [
        of_subagent(
            22,
            "assistant.message",
            r#"{"content":"","toolRequests":[{"name":"view"}]}"#,
        ),
        of_subagent(
            23,
            "tool.execution_start",
            r#"{"toolCallId":"v","toolName":"view","arguments":{}}"#,
        ),
        of_subagent(
            24,
            "tool.execution_complete",
            r#"{"toolCallId":"v","success":false}"#,
        ),
    ]
    .concat();
    let turn = r#"{"turnId":"0"}"#;
    let cut_off = |said: &str| {
        [
            subagent_task(20, "b"),
            of_subagent(21, "assistant.turn_start", turn),
            said.to_owned(),
            of_subagent(25, "assistant.turn_end", turn),
        ]
        .concat()
    };
    let failed = of_subagent(
        30,
        "subagent.failed",
        r#"{"toolCallId":"c","error":"quota"}"#,
    );
    for (after, expected) in [
        (
            [cut_off(""), subagent_cancelled(30)].concat(),
            "subagent_finished s Stopped",
        ),
        (
            [cut_off(&tool_call), subagent_cancelled(30)].concat(),
            "subagent_finished s Stopped",
        ),
        // A call of the model after a reply means the reply wasn't the end of the work.
        (
            [
                subagent_task(20, "b"),
                subagent_call(21, 0, "two"),
                of_subagent(24, "assistant.turn_start", r#"{"turnId":"1"}"#),
                subagent_cancelled(30),
            ]
            .concat(),
            "subagent_finished s Stopped",
        ),
        (
            [cut_off(""), failed].concat(),
            "subagent_finished s Failed { error: \"quota\" }",
        ),
        (
            [subagent_task(20, "b"), subagent_completed(30)].concat(),
            "subagent_finished s Completed",
        ),
    ] {
        assert_eq!(
            finishes_after(std::slice::from_ref(&after)),
            ["subagent_finished s Completed", expected],
            "{after}"
        );
    }
}

#[test]
fn more_work_that_ends_with_a_reply_finishes_without_a_record_of_it() {
    let home = TempHome::new();
    let log = [
        subagent_started(1),
        subagent_task(2, "a"),
        subagent_call(3, 0, "one"),
        subagent_completed(6),
        subagent_task(10, "b"),
        subagent_call(11, 0, "two"),
        subagent_task(20, "c"),
        subagent_call(21, 0, "three"),
        // A Copilot that did log it would say nothing new.
        subagent_completed(30),
        subagent_cancelled(31),
        shutdown(32),
    ];
    home.write(SESSION, "events.jsonl", &log.concat());
    let events = session_checks::check_session(&home.reader(), &id(SESSION));
    let finishes: Vec<(&str, Option<&str>)> = events
        .iter()
        .filter_map(|read| match &read.event.kind {
            EventKind::SubagentFinished {
                outcome: SubagentOutcome::Completed,
                result,
                ..
            } => Some((
                read.event.anchor.as_ref().unwrap().value.as_str(),
                result.as_deref(),
            )),
            EventKind::SubagentFinished { outcome, .. } => panic!("{outcome:?}"),
            _ => None,
        })
        .collect();
    assert_eq!(
        finishes,
        [
            ("e6", Some("one")),
            ("e13", Some("two")),
            ("e23", Some("three")),
        ]
    );
}

#[test]
fn more_work_that_never_replied_reports_no_result() {
    let home = TempHome::new();
    let log = [
        subagent_started(1),
        subagent_call(3, 0, "one"),
        subagent_completed(6),
        subagent_task(10, "b"),
        subagent_cancelled(11),
    ];
    home.write(SESSION, "events.jsonl", &log.concat());
    let results: Vec<Option<String>> = session_checks::check_session(&home.reader(), &id(SESSION))
        .into_iter()
        .filter_map(|read| match read.event.kind {
            EventKind::SubagentFinished { result, .. } => Some(result),
            _ => None,
        })
        .collect();
    assert_eq!(results, [Some("one".to_owned()), None]);
}

#[test]
fn more_work_does_not_end_with_a_reply_the_subagent_goes_on_from() {
    // Its reply was cut off, or a `subagentStop` hook sent it back.
    let cut_off = subagent_call(20, 1, "six");
    let sent_back = [
        line(
            20,
            "hook.end",
            "",
            r#"{"hookType":"subagentStop","output":{"decision":"block","reason":"More."}}"#,
        ),
        of_subagent(21, "user.message", r#"{"content":"","source":"system"}"#),
        subagent_call(22, 0, "six"),
    ]
    .concat();
    for goes_on in [cut_off, sent_back] {
        let after = [
            subagent_task(10, "b"),
            subagent_call(11, 0, "five"),
            goes_on,
            subagent_cancelled(30),
        ]
        .concat();
        let home = TempHome::new();
        let log = [
            subagent_started(1),
            subagent_call(3, 0, "one"),
            subagent_completed(6),
            after,
        ];
        home.write(SESSION, "events.jsonl", &log.concat());
        let lines = sketch_of(&home);
        assert_eq!(
            lines[lines.len() - 3..],
            [
                "[s] assistant \"five\"",
                "[s] assistant \"six\"",
                "subagent_finished s Completed",
            ],
            "{lines:?}"
        );
        assert_eq!(finishes(&home).len(), 2, "{lines:?}");
    }
}

#[test]
fn a_nested_subagents_further_work_finishes_in_the_scope_that_started_it() {
    let home = TempHome::new();
    let log = [
        outer_task(1, "c"),
        subagent_started(2),
        subagent_call(3, 0, "one"),
        subagent_completed(6),
        subagent_task(10, "b"),
        subagent_call(11, 0, "two"),
    ];
    home.write(SESSION, "events.jsonl", &log.concat());
    assert_eq!(
        finishes(&home),
        [
            "[outer] subagent_finished s Completed",
            "[outer] subagent_finished s Completed",
        ]
    );
}

#[test]
fn older_history_moved_to_a_numbered_file_is_read_before_the_newer() {
    let home = TempHome::new();
    let older = [prompt(1, "a"), reply(2, "one"), turn_end(3)];
    let newer = [
        line(
            4,
            "session.journal_link",
            "",
            r#"{"version":1,"previousFile":"events.1.jsonl"}"#,
        ),
        // A copy that restores state, not something that happened again.
        line(
            5,
            "user.message",
            r#""checkpoint":true,"#,
            r#"{"content":"a"}"#,
        ),
        prompt(6, "b"),
    ];
    home.write(SESSION, "events.1.jsonl", &older.concat());
    home.write(SESSION, "events.jsonl", &newer.concat());
    assert_eq!(
        sketch_of(&home),
        [
            "turn_started",
            "user \"a\"",
            "assistant \"one\"",
            "turn_finished Completed",
            "turn_started",
            "user \"b\"",
        ]
    );
}

#[test]
fn discovery_flags_the_sessions_it_cannot_read_and_lists_the_others() {
    let home = TempHome::new();
    let [empty_dir, garbled, looped, fine] = [1, 2, 3, 4].map(|number| {
        let digit = char::from_digit(number, 10).unwrap();
        SESSION.replace('1', &digit.to_string())
    });
    home.write(&empty_dir, "workspace.yaml", "name: 'no log'\ncwd: /work\n");
    home.write(&garbled, "events.jsonl", "not json\n");
    let link = line(
        1,
        "session.journal_link",
        "",
        r#"{"previousFile":"../../elsewhere"}"#,
    );
    home.write(&looped, "events.jsonl", &link);
    let parent = "00000000-0000-4000-8000-0000000000aa";
    let start = line(
        1,
        "session.start",
        "",
        &format!(
            r#"{{"context":{{"cwd":"/from/events"}},"detachedFromSpawningParentSessionId":"{parent}"}}"#
        ),
    );
    home.write(&fine, "events.jsonl", &start);
    // Not sessions.
    home.write(".session-operation-locks", "a.lock", "");
    home.write("notes", "events.jsonl", "");

    let found = home.reader().discover().unwrap();
    let flags: Vec<(&str, bool)> = found
        .iter()
        .map(|session| (session.session_id.as_str(), session.flagged.is_some()))
        .collect();
    assert_eq!(
        flags,
        [
            (empty_dir.as_str(), true),
            (garbled.as_str(), true),
            (looped.as_str(), true),
            (fine.as_str(), false),
        ]
    );
    assert_eq!(found[0].flagged, Some(FlagReason::MissingTranscript));
    assert_eq!(found[0].title.as_deref(), Some("no log"));
    assert_eq!(found[3].cwd.as_deref(), Some(Path::new("/from/events")));
    assert_eq!(
        found[3].parent,
        Some(ParentLink {
            session_id: id(parent),
            subagent: None,
        })
    );
    let err = home.reader().read(&id(&garbled), None).unwrap_err();
    assert!(matches!(
        err,
        ReaderError::Flagged(FlagReason::Undecodable { .. })
    ));
}

#[test]
fn a_home_without_sessions_holds_none() {
    assert_eq!(TempHome::new().reader().discover().unwrap(), []);
}

#[test]
fn a_session_is_being_written_while_the_process_that_holds_it_runs() {
    let home = TempHome::new();
    home.write(SESSION, "events.jsonl", &prompt(1, "a"));
    let being_written = || home.reader().discover().unwrap()[0].being_written;
    assert!(!being_written());

    // A Copilot that was killed leaves its lock behind. No process gets an id this high.
    home.write(SESSION, "inuse.2147483646.lock", "2147483646");
    assert!(!being_written());

    let running = std::process::id();
    home.write(
        SESSION,
        &format!("inuse.{running}.lock"),
        &running.to_string(),
    );
    assert!(being_written());
}

/// Every file under `dir`, with its contents and when it last changed.
fn files(dir: &Path) -> BTreeMap<PathBuf, (Vec<u8>, SystemTime)> {
    let mut found = BTreeMap::new();
    for entry in fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        if path.is_dir() {
            found.extend(files(&path));
        } else {
            let changed = path.metadata().unwrap().modified().unwrap();
            found.insert(path.clone(), (fs::read(path).unwrap(), changed));
        }
    }
    found
}

#[test]
fn reading_and_discovery_leave_the_home_as_it_was() {
    let home = TempHome::new();
    for (path, (contents, _)) in files(&self::home().join("session-state")) {
        let session = path.parent().unwrap().file_name().unwrap();
        home.write(
            session.to_str().unwrap(),
            path.file_name().unwrap().to_str().unwrap(),
            std::str::from_utf8(&contents).unwrap(),
        );
    }
    let before = files(&home.0);
    home.reader().discover().unwrap();
    home.reader().read(&id(SESSION), None).unwrap();
    assert_eq!(files(&home.0), before);
}

/// The events of every recorded session, one per line, as the pinned files hold them.
fn event_lines(version: &Path, session: &str) -> String {
    CopilotReader::new(version)
        .read(&id(session), None)
        .unwrap()
        .iter()
        .map(|event| format!("{}\n", serde_json::to_string(event).unwrap()))
        .collect()
}

/// `events/<session>.jsonl` beside `session-state/` pins the events. After a deliberate change
/// to them, rewrite them with `UPDATE_HARNESS_EVENTS=copilot/<version>` and
/// `--test copilot_reader`, and review the diff.
#[test]
fn recorded_events_match() {
    let fixtures = home().parent().unwrap().to_owned();
    let update = std::env::var("UPDATE_HARNESS_EVENTS").ok();
    for version in fs::read_dir(fixtures).unwrap() {
        let version = version.unwrap().path();
        let name = format!("copilot/{}", version.file_name().unwrap().to_str().unwrap());
        let pinned = version.join("events");
        let update = update.as_ref() == Some(&name);
        if update {
            let _ = fs::remove_dir_all(&pinned);
            fs::create_dir_all(&pinned).unwrap();
        }
        for session in CopilotReader::new(&version).discover().unwrap() {
            let session = session.session_id.as_str();
            let path = pinned.join(format!("{session}.jsonl"));
            let events = event_lines(&version, session);
            if update {
                fs::write(&path, &events).unwrap();
            }
            let expected =
                fs::read_to_string(&path).unwrap_or_else(|err| panic!("{}: {err}", path.display()));
            assert_eq!(events, expected, "{name}/{session}");
        }
    }
}

#[test]
fn strips_trailing_stead_instructions_from_user_messages() {
    let wrapped =
        stead_harness::instructions::wrap_prompt_block(&stead_harness::instructions::build());
    let home = TempHome::new();
    let events_jsonl = format!(
        "{}\n{}\n",
        serde_json::json!({
            "type": "session.start",
            "id": "e1",
            "timestamp": "2026-12-23T10:00:00Z",
            "data": { "sessionId": SESSION, "context": { "cwd": "/work" } }
        }),
        serde_json::json!({
            "type": "user.message",
            "id": "e2",
            "timestamp": "2026-12-23T10:00:01Z",
            "data": {
                "content": format!("Hello Copilot\n\n{wrapped}"),
                "attachments": [{ "type": "file", "path": "/work/a.rs" }]
            }
        })
    );
    home.write(SESSION, "events.jsonl", &events_jsonl);
    let messages: Vec<_> = home
        .reader()
        .read(&id(SESSION), None)
        .unwrap()
        .into_iter()
        .filter_map(|ev| match ev.event.kind {
            EventKind::UserMessage { content, .. } => Some(content),
            _ => None,
        })
        .collect();
    assert_eq!(
        messages,
        vec![vec![
            stead_harness::ContentBlock::text("Hello Copilot"),
            stead_harness::ContentBlock::attachment(stead_harness::Attachment::path("/work/a.rs")),
        ]]
    );
}
