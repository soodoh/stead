//! Catching a session up from an anchor.

use serde_json::{Value, json};
use stead_harness::claude::ClaudeReader;
use stead_harness::event::{
    Anchor, EventKind, NativeSessionId, PlanContent, SubagentOutcome, ToolKind,
};
use stead_harness::reader::{FlagReason, GrowthCheck, ReaderError, SessionReader};
use stead_harness::time::Timestamp;

use crate::home::{
    Home, SESSION, after, agent_result, agent_session, assistant, command_output, launched, meta,
    millis, outline, over_sdk, prompt, queued, subagent_record, summary, text, tool_result,
    tool_use, written_by,
};
use crate::session_checks::{check_growth, check_home};

fn two_turns(home: &Home) {
    home.session(
        SESSION,
        &[
            prompt("u1", 0, "Read notes.txt"),
            assistant(
                "a1",
                1,
                "msg_1",
                "tool_use",
                json!({"type": "thinking", "thinking": "I should read it."}),
            ),
            tool_use(
                "a2",
                2,
                "toolu_1",
                "Read",
                json!({"file_path": "notes.txt"}),
            ),
            tool_result("r1", 3, "toolu_1", "12"),
            text("a3", 4, "msg_2", "It says 12."),
            json!({"type": "last-prompt", "lastPrompt": "Read notes.txt", "leafUuid": "a3"}),
            prompt("u2", 10, "Thanks"),
            text("a4", 11, "msg_3", "Welcome."),
        ],
    );
}

const SECOND_TURN: [&str; 4] = [
    "turn_started @u2",
    "user Thanks @u2",
    "text Welcome. @a4",
    "turn_finished completed @a4",
];

#[test]
fn without_an_anchor_it_reads_every_turn() {
    let home = Home::new();
    two_turns(&home);
    let events = home.read(None);
    let mut expected = vec![
        "turn_started @u1",
        "user Read notes.txt @u1",
        "reasoning I should read it. @a1",
        "call toolu_1 @a2",
        "output 12 @r1",
        "done toolu_1 Completed @r1",
        "text It says 12. @a3",
        "turn_finished completed @a3",
    ];
    expected.extend(SECOND_TURN);
    assert_eq!(outline(&events), expected);
    assert!(events.iter().all(|event| {
        event
            .event
            .anchor
            .as_ref()
            .is_some_and(|anchor| *anchor == Anchor::claude_uuid(anchor.value.clone()))
    }));
    assert_eq!(events[0].timestamp, Some(Timestamp(millis(0))));
    assert_eq!(
        events.last().unwrap().timestamp,
        Some(Timestamp(millis(11)))
    );
    let started = events.iter().find_map(|event| match &event.event.kind {
        EventKind::ToolCallStarted {
            tool_name,
            tool_kind,
            title,
            ..
        } => Some((tool_name.as_str(), *tool_kind, title.as_str())),
        _ => None,
    });
    assert_eq!(started, Some(("Read", ToolKind::Read, "notes.txt")));
}

#[test]
fn an_anchor_leaves_out_its_record_and_everything_before_it() {
    let home = Home::new();
    two_turns(&home);
    assert_eq!(outline(&home.read(Some("a3"))), SECOND_TURN);
    // A call that was made before the anchor still pairs with its result.
    assert_eq!(
        outline(&home.read(Some("a2")))[..2],
        ["output 12 @r1", "done toolu_1 Completed @r1"]
    );
    assert_eq!(home.read(Some("a4")), []);
}

#[test]
fn a_file_truncated_in_place_is_read_again_by_uuid() {
    let home = Home::new();
    two_turns(&home);
    // Claude cuts the end off and writes on, so byte offsets move.
    home.session(
        SESSION,
        &[
            prompt("u1", 0, "Read notes.txt"),
            text(
                "b1",
                20,
                "msg_9",
                "A longer answer than any that was cut off before.",
            ),
        ],
    );
    assert_eq!(
        outline(&home.read(Some("u1"))),
        [
            "text A longer answer than any that was cut off before. @b1",
            "turn_finished completed @b1"
        ]
    );
    let gone = home.reader().read(
        &NativeSessionId::new(SESSION),
        Some(&Anchor::claude_uuid("a3")),
    );
    assert!(
        matches!(gone, Err(ReaderError::AnchorNotFound(ref anchor)) if anchor.value == "a3"),
        "{gone:?}"
    );
}

#[test]
fn a_line_that_is_still_being_written_is_left_for_later() {
    let home = Home::new();
    home.session(SESSION, &[prompt("u1", 0, "Hi")]);
    let path = home.transcript(SESSION);
    home.append(
        &path,
        "\0\0\0\n{\"type\":\"assistant\",\"uuid\":\"a1\",\"mess",
    );
    assert_eq!(
        outline(&home.read(None)),
        ["turn_started @u1", "user Hi @u1"]
    );
}

#[test]
fn what_claude_wrote_itself_is_not_the_users_message() {
    let home = Home::new();
    let mut meta = prompt("m1", 1, "<system-reminder>be brief</system-reminder>");
    meta["isMeta"] = json!(true);
    let summary = summary("m2", 2, "This session is being continued from before.");
    let synthetic = {
        let mut record = text("m3", 3, "msg_s", "No response requested.");
        record["message"]["model"] = json!("<synthetic>");
        record
    };
    home.session(
        SESSION,
        &[meta, summary, synthetic, prompt("u1", 4, "Real")],
    );
    assert_eq!(
        outline(&home.read(None)),
        ["turn_started @u1", "user Real @u1"]
    );
}

#[test]
fn a_slash_command_reads_as_what_the_user_typed_and_a_shell_line_is_left_out() {
    let home = Home::new();
    home.session(
        SESSION,
        &[
            prompt(
                "u1",
                0,
                "<command-message>goal</command-message>\n<command-name>/goal</command-name>\n<command-args>ship it</command-args>",
            ),
            command_output("o1", 1, "Goal set"),
            prompt("u2", 2, "<bash-input>ls</bash-input>"),
            prompt("o2", 3, "<bash-stdout>notes.txt</bash-stdout><bash-stderr></bash-stderr>"),
            prompt("u3", 4, "What is there?"),
        ],
    );
    assert_eq!(
        outline(&home.read(None)),
        [
            "turn_started @u1",
            "user /goal ship it @u1",
            "text Goal set @o1",
            "turn_finished completed @o1",
            "turn_started @u3",
            "user What is there? @u3",
        ]
    );
}

#[test]
fn an_interrupted_turn_fails_its_open_calls() {
    let home = Home::new();
    home.session(
        SESSION,
        &[
            prompt("u1", 0, "Sleep"),
            tool_use("a1", 1, "toolu_1", "Bash", json!({"command": "sleep 60"})),
            prompt("i1", 2, "[Request interrupted by user for tool use]"),
        ],
    );
    assert_eq!(
        outline(&home.read(None))[3..],
        ["done toolu_1 Failed @i1", "turn_finished interrupted @i1"]
    );
}

#[test]
fn a_turn_whose_process_died_is_interrupted_at_the_next_prompt() {
    let home = Home::new();
    let mut first = prompt("u1", 0, "One");
    first["promptId"] = json!("p1");
    let mut second = prompt("u2", 5, "Two");
    second["promptId"] = json!("p2");
    home.session(SESSION, &[first, second]);
    assert_eq!(
        outline(&home.read(None)),
        [
            "turn_started @u1",
            "user One @u1",
            "turn_finished interrupted @u2",
            "turn_started @u2",
            "user Two @u2",
        ]
    );
}

#[test]
fn an_api_error_fails_the_turn() {
    let home = Home::new();
    let mut error = text("a1", 1, "msg_e", "API Error: overloaded");
    error["isApiErrorMessage"] = json!(true);
    error["message"]["model"] = json!("<synthetic>");
    home.session(SESSION, &[prompt("u1", 0, "Hi"), error]);
    assert_eq!(
        outline(&home.read(None))[2..],
        ["text API Error: overloaded @a1", "turn_finished failed @a1"]
    );
}

#[test]
fn a_message_queued_during_a_turn_stays_in_it() {
    let home = Home::new();
    home.session(
        SESSION,
        &[
            prompt("u1", 0, "Work"),
            tool_use("a1", 1, "toolu_1", "Bash", json!({"command": "ls"})),
            json!({"type": "attachment", "uuid": "q1", "timestamp": crate::home::at(2),
                "attachment": {"type": "queued_command", "commandMode": "prompt", "prompt": "Also this"}}),
            tool_result("r1", 3, "toolu_1", "ok"),
            text("a2", 4, "msg_2", "Done."),
        ],
    );
    let lines = outline(&home.read(None));
    assert_eq!(lines[3], "user Also this @q1");
    assert_eq!(
        lines
            .iter()
            .filter(|line| line.starts_with("turn_"))
            .count(),
        2
    );
}

#[test]
fn an_unknown_record_of_the_conversation_is_unrecognized() {
    let home = Home::new();
    home.session(
        SESSION,
        &[
            json!({"type": "hologram", "uuid": "h1", "timestamp": crate::home::at(0)}),
            // Without a uuid it is bookkeeping, not conversation.
            json!({"type": "some-new-state", "sessionId": SESSION}),
        ],
    );
    let events = home.read(None);
    assert_eq!(events.len(), 1);
    assert!(matches!(
        &events[0].event.kind,
        EventKind::Unrecognized { wire_type: Some(kind), .. } if kind == "hologram"
    ));
}

#[test]
fn a_subagents_conversation_is_in_its_own_session_and_its_parent_tells_it_ran() {
    let home = Home::new();
    let input = json!({"description": "Sum", "prompt": "Add them", "subagent_type": "Explore"});
    let mut result = tool_result("r1", 8, "toolu_agent", "49");
    result["toolUseResult"] =
        json!({"status": "completed", "content": [{"type": "text", "text": "49"}]});
    home.session(
        SESSION,
        &[
            prompt("u1", 0, "Sum"),
            tool_use("a1", 1, "toolu_agent", "Agent", input),
            result,
            text("a2", 9, "msg_2", "49"),
        ],
    );
    home.subagent(
        None,
        "abc",
        &json!({"toolUseId": "toolu_agent", "agentType": "Explore", "description": "Sum"}),
        &[
            subagent_record("abc", prompt("s1", 2, "Add them")),
            subagent_record("abc", tool_use("s2", 3, "toolu_read", "Read", json!({}))),
            subagent_record("abc", tool_result("s3", 4, "toolu_read", "1")),
            subagent_record("abc", text("s4", 5, "msg_s", "49")),
        ],
    );
    assert_eq!(
        outline(&home.read(None)),
        [
            "turn_started @u1",
            "user Sum @u1",
            "call toolu_agent @a1",
            "spawned toolu_agent @a1",
            "output 49 @r1",
            "done toolu_agent Completed @r1",
            "ended toolu_agent completed @r1",
            "text 49 @a2",
            "turn_finished completed @a2",
        ]
    );
    let own = [
        "[toolu_agent] user Add them @s1",
        "[toolu_agent] call toolu_read @s2",
        "[toolu_agent] output 1 @s3",
        "[toolu_agent] done toolu_read Completed @s3",
        "[toolu_agent] text 49 @s4",
    ];
    let session = agent_session("abc");
    assert_eq!(outline(&home.read_of(&session, None)), own);
    assert_eq!(outline(&home.read_of(&session, Some("s2"))), own[2..]);
    // The Subagent's records are not the parent's.
    let foreign = home.reader().read(
        &NativeSessionId::new(SESSION),
        Some(&Anchor::claude_uuid("s2")),
    );
    assert!(
        matches!(foreign, Err(ReaderError::AnchorNotFound(_))),
        "{foreign:?}"
    );
}

#[test]
fn a_background_subagent_ends_with_its_notification() {
    let home = Home::new();
    let mut notification = prompt(
        "n1",
        30,
        "<task-notification>\n<task-id>abc</task-id>\n<tool-use-id>toolu_bg</tool-use-id>\n<status>completed</status>\n<result>All good</result>\n</task-notification>",
    );
    notification["origin"] = json!({"kind": "task-notification"});
    home.session(
        SESSION,
        &[
            prompt("u1", 0, "Go"),
            tool_use("a1", 1, "toolu_bg", "Agent", json!({"description": "Bg"})),
            launched("r1", 2, "toolu_bg", "abc"),
            text("a2", 3, "msg_2", "Started."),
            notification,
            text("a3", 31, "msg_3", "It is done."),
        ],
    );
    assert_eq!(
        outline(&home.read(Some("a2"))),
        [
            "ended toolu_bg completed @n1",
            "turn_started @a3",
            "text It is done. @a3",
            "turn_finished completed @a3",
        ]
    );
}

#[test]
fn a_notification_that_names_no_call_ends_the_subagent_it_names() {
    // Claude Code named only the Subagent up to 2.1.45.
    for while_working in [false, true] {
        let notification = |uuid: &str, second, task: &str| {
            let note = format!(
                "<task-notification>\n<task-id>{task}</task-id>\n<status>completed</status>\n<summary>Agent \"Bg\" completed</summary>\n<result>All good</result>\n</task-notification>"
            );
            if !while_working {
                return written_by("2.1.45", prompt(uuid, second, &note));
            }
            let mut record = queued(uuid, "", second, &note);
            record["attachment"]["commandMode"] = json!("task-notification");
            written_by("2.1.45", record)
        };
        let home = Home::new();
        let resume = json!({"description": "Bg", "resume": "abc"});
        home.session(
            SESSION,
            &[
                prompt("u1", 0, "Go"),
                tool_use("a1", 1, "toolu_1", "Task", json!({"description": "Bg"})),
                launched("r1", 2, "toolu_1", "abc"),
                // A command in the background is no Subagent.
                notification("n1", 3, "b0123"),
                notification("n2", 4, "abc"),
                // A later call goes on with the same Subagent.
                tool_use("a2", 5, "toolu_2", "Task", resume),
                launched("r2", 6, "toolu_2", "abc"),
                notification("n3", 7, "abc"),
            ],
        );
        let events = home.read(Some("r1"));
        let ended: Vec<String> = outline(&events)
            .into_iter()
            .filter(|line| line.starts_with("ended"))
            .collect();
        assert_eq!(
            ended,
            ["ended toolu_1 completed @n2", "ended toolu_2 completed @n3"]
        );
        let result = events.iter().find_map(|event| match &event.event.kind {
            EventKind::SubagentFinished { result, .. } => result.as_deref(),
            _ => None,
        });
        assert_eq!(result, Some("All good"));
        check_growth(&home.reader(), &NativeSessionId::new(SESSION));
    }
}

/// Two Subagents and a command go to the background in one Turn, and then `records` follow.
fn read_after_background_work(records: Vec<Value>) -> Vec<String> {
    let home = Home::new();
    let mut session = vec![
        prompt("u1", 0, "Go"),
        tool_use("a1", 1, "toolu_1", "Task", json!({"description": "One"})),
        launched("r1", 2, "toolu_1", "abc"),
        tool_use("a2", 3, "toolu_2", "Task", json!({"description": "Two"})),
        launched("r2", 4, "toolu_2", "def"),
        text("a3", 5, "msg_3", "Started."),
    ];
    session.extend(records);
    home.session(SESSION, &session);
    check_growth(&home.reader(), &NativeSessionId::new(SESSION));
    outline(&home.read(Some("a3")))
}

/// A notification as Claude Code 2.1.10 wrote it, with the note that follows it.
fn task_notification(task: &str, status: &str, result: &str) -> String {
    format!(
        "<task-notification>\n<task-id>{task}</task-id>\n<status>{status}</status>\n<summary>Agent \"Bg\" {status}</summary>\n<result>{result}</result>\n</task-notification>\nFull transcript available at: /tmp/{task}.output"
    )
}

/// The notification of a Subagent as Claude Code 2.0.76 wrote it.
fn agent_notification(agent: &str, status: &str) -> String {
    format!(
        "<agent-notification>\n<agent-id>{agent}</agent-id>\n<output-file>/tmp/{agent}.output</output-file>\n<status>{status}</status>\n<summary>Agent \"Bg\" {status}.</summary>\nRead the output file to retrieve the full result.\n</agent-notification>"
    )
}

/// The notification of a command as Claude Code 2.0.76 wrote it.
const BASH_NOTIFICATION: &str = "<bash-notification>\n<shell-id>b0123</shell-id>\n<output-file>/tmp/b0123.output</output-file>\n<status>completed</status>\n<summary>Background command \"ls\" completed (exit code 0).</summary>\nRead the output file to retrieve the output.\n</bash-notification>";

#[test]
fn the_notifications_of_older_versions_are_not_the_users_message() {
    let note = agent_notification("abc", "completed");
    assert_eq!(
        read_after_background_work(vec![
            written_by("2.0.76", prompt("n1", 6, &note)),
            written_by("2.0.76", prompt("n2", 7, BASH_NOTIFICATION)),
            written_by(
                "2.0.76",
                prompt("n3", 8, &agent_notification("def", "failed"))
            ),
        ]),
        ["ended toolu_1 completed @n1", "ended toolu_2 failed @n3"]
    );
}

#[test]
fn notifications_that_share_a_record_each_end_their_subagent() {
    let old = [
        agent_notification("abc", "completed"),
        BASH_NOTIFICATION.to_owned(),
        agent_notification("def", "killed"),
    ];
    let newer = [
        task_notification("abc", "completed", "Good"),
        "<task-notification>\n<task-id>b0123</task-id>\n<output-file>/tmp/b0123.output</output-file>\n<status>completed</status>\n<summary>Background command \"ls\" completed</summary>\n</task-notification>\nRead the output file to retrieve the result: /tmp/b0123.output".to_owned(),
        task_notification("def", "killed", "Half"),
    ];
    for (version, notes) in [("2.0.76", old), ("2.1.10", newer)] {
        let record = prompt("n1", 6, &notes.join("\n"));
        assert_eq!(
            read_after_background_work(vec![written_by(version, record)]),
            ["ended toolu_1 completed @n1", "ended toolu_2 stopped @n1"]
        );
    }
}

#[test]
fn what_the_user_typed_beside_a_notification_is_their_message() {
    let note = task_notification("abc", "completed", "Good");
    let ended = "ended toolu_1 completed @n1";
    for joined in [
        format!("Look\nhere\n{note}"),
        format!("{note}\nLook\nhere"),
        format!("Look\n{note}\nhere"),
    ] {
        assert_eq!(
            read_after_background_work(vec![written_by("2.1.10", prompt("n1", 6, &joined))]),
            [ended, "turn_started @n1", "user Look\nhere @n1"],
            "{joined}"
        );
        // The user took the queue back into the input and sent it while Claude was working. Old
        // versions didn't record the mode.
        let mut sent = queued("n1", "", 6, &joined);
        sent["attachment"]["source_uuid"] = json!(null);
        sent["attachment"]["commandMode"] = json!(null);
        assert_eq!(
            read_after_background_work(vec![written_by("2.0.76", sent)]),
            [ended, "turn_started @n1", "user Look\nhere @n1"],
            "{joined}"
        );
    }
    // Pasted images are blocks beside the text.
    let mut with_image = prompt("n1", 6, "");
    let image = json!({"type": "image", "source": {"type": "base64", "media_type": "image/png", "data": ""}});
    with_image["message"]["content"] = json!([{"type": "text", "text": note}, image]);
    assert_eq!(
        read_after_background_work(vec![written_by("2.1.10", with_image)]),
        [ended, "turn_started @n1", "user ? @n1"]
    );
}

#[test]
fn a_notification_the_user_quotes_stays_in_their_message() {
    let note = task_notification("abc", "completed", "Good");
    let turn = |text: &str| vec!["turn_started @u2".to_owned(), format!("user {text} @u2")];
    for text in [
        format!("What is this?\n{note}"),
        format!("{note}\nWhat is this?"),
        note.clone(),
        STOPPED_ONE.to_owned(),
    ] {
        let mut typed = prompt("u2", 6, &text);
        typed["origin"] = json!({"kind": "human"});
        let mut with_source = prompt("u2", 6, &text);
        with_source["promptSource"] = json!("typed");
        // Claude Code names no origin for what comes over the SDK or while it is working.
        for message in [
            typed,
            with_source,
            written_by("2.1.353", over_sdk(prompt("u2", 6, &text))),
            written_by("2.1.353", queued("x1", "u2", 6, &text)),
            written_by("2.1.100", queued("x1", "u2", 6, &text)),
        ] {
            assert_eq!(
                read_after_background_work(vec![message.clone()]),
                turn(&text),
                "{message}"
            );
        }
    }
}

/// What Claude Code 2.1.70 to 2.1.330 told Claude when the user stopped every Subagent.
const STOPPED_ONE: &str = "Background agent \"One\" was stopped by the user.";

#[test]
fn a_notification_that_a_fork_copied_ends_its_subagent() {
    let note = task_notification("abc", "completed", "Good");
    let later = task_notification("def", "failed", "Bad");
    // Claude Code 2.1.74 to 2.1.270 put their own version on what `--fork-session` copies. The
    // notification can be older than the origins.
    for version in ["2.1.112", "2.1.150", "2.1.200", "2.1.353"] {
        let mut in_blocks = prompt("n2", 7, "");
        in_blocks["message"]["content"] = json!([{"type": "text", "text": later}]);
        assert_eq!(
            read_after_background_work(vec![
                written_by(version, prompt("n1", 6, &note)),
                written_by(version, in_blocks),
            ]),
            ["ended toolu_1 completed @n1", "ended toolu_2 failed @n2"],
            "{version}"
        );
        // Several that an old version joined.
        let joined = prompt("n1", 6, &format!("{note}\n{later}"));
        assert_eq!(
            read_after_background_work(vec![written_by(version, joined)]),
            ["ended toolu_1 completed @n1", "ended toolu_2 failed @n1"],
            "{version}"
        );
        // Nobody can tell an old joined message from a question about a notification.
        let question = format!("What is this?\n{note}");
        let lines =
            read_after_background_work(vec![written_by(version, prompt("u2", 6, &question))]);
        assert_eq!(lines[1], format!("user {question} @u2"), "{version}");
    }
}

/// `record` as a notification that names its origin.
fn named(mut record: Value) -> Value {
    record["origin"] = json!({"kind": "task-notification"});
    record
}

/// `text` as a notification that came while Claude was working.
fn notified_while_working(uuid: &str, second: u32, text: &str) -> Value {
    let mut record = queued(uuid, "", second, text);
    record["attachment"]["commandMode"] = json!("task-notification");
    record
}

#[test]
fn stopping_every_subagent_ends_those_that_the_note_names() {
    let both = ["ended toolu_1 stopped @n1", "ended toolu_2 stopped @n1"];
    for (version, text, ended) in [
        (
            "2.1.62",
            "Background agent \"One\" was killed by the user.",
            &both[..1],
        ),
        (
            "2.1.62",
            "2 background agents were killed by the user: \"One\", \"Two\".",
            &both[..],
        ),
        ("2.1.80", STOPPED_ONE, &both[..1]),
        (
            "2.1.80",
            "2 background agents were stopped by the user: \"One\", \"Two\".",
            &both[..],
        ),
        // One that a later version copied into a Fork.
        ("2.1.200", STOPPED_ONE, &both[..1]),
        // What 2.1.300 to 2.1.330 can write instead, always with an origin.
        (
            "2.1.330",
            "1 background agent was interrupted by the user and parked: \"One\". Progress is preserved; resume an agent by sending it a message.",
            &both[..1],
        ),
        (
            "2.1.330",
            "1 background agent was interrupted by the user and parked: \"One\". Progress is preserved; resume an agent by sending it a message. 1 background task was stopped by the user: \"Two\".",
            &both[..],
        ),
        (
            "2.1.330",
            "2 background tasks were stopped by the user: \"One\", \"Two\".",
            &both[..],
        ),
    ] {
        let mut in_blocks = prompt("n1", 6, "");
        in_blocks["message"]["content"] = json!([{"type": "text", "text": text}]);
        for record in [
            prompt("n1", 6, text),
            in_blocks,
            named(prompt("n1", 6, text)),
            notified_while_working("n1", 6, text),
        ] {
            let record = written_by(version, record);
            assert_eq!(
                read_after_background_work(vec![record.clone()]),
                ended,
                "{record}"
            );
        }
    }
}

#[test]
fn a_subagent_that_was_not_stopped_with_the_others_ends_with_its_own_notification() {
    // It had finished by itself, but Claude is told after the user stopped the others.
    let note = task_notification("def", "completed", "Good");
    assert_eq!(
        read_after_background_work(vec![
            named(prompt("n1", 6, STOPPED_ONE)),
            named(prompt("n2", 7, &note)),
        ]),
        ["ended toolu_1 stopped @n1", "ended toolu_2 completed @n2"]
    );
}

#[test]
fn a_message_about_stopped_subagents_is_the_users() {
    for text in [
        format!("What does this mean? {STOPPED_ONE}"),
        format!("{STOPPED_ONE} Start it again."),
        "2 background agents were stopped by the user: why?".to_owned(),
    ] {
        assert_eq!(
            read_after_background_work(vec![written_by("2.1.80", prompt("u2", 6, &text))]),
            ["turn_started @u2".to_owned(), format!("user {text} @u2")]
        );
    }
    // No version wrote it yet.
    let lines =
        read_after_background_work(vec![written_by("2.1.10", prompt("u2", 6, STOPPED_ONE))]);
    assert_eq!(lines[1], format!("user {STOPPED_ONE} @u2"));
}

#[test]
fn what_claude_code_told_claude_without_an_origin_is_not_the_users_message() {
    let hook = "<system-reminder>\nStop hook blocking error from command \"check.sh\": Tests fail\n</system-reminder>";
    let planned = task_notification("abc", "failed", "");
    let planned = format!(
        "{planned}\nThe remote Ultraplan session did not produce a plan (timed out). Inspect the session at https://example.com and tell the user to retry locally with plan mode."
    );
    let lines = read_after_background_work(vec![
        written_by("2.1.80", prompt("n1", 6, hook)),
        written_by(
            "2.1.75",
            prompt("n2", 7, "Ultraplan completed. Call ExitPlanMode now."),
        ),
        written_by("2.1.72", prompt("n3", 8, &planned)),
    ]);
    assert_eq!(lines, ["ended toolu_1 failed @n3"]);
}

#[test]
fn a_prompt_over_the_sdk_that_looks_like_claude_codes_own_record_is_the_users() {
    for text in [
        "<bash-input>ls</bash-input>",
        "<user-memory-input>Use tabs</user-memory-input>",
        "(no content)",
        "[Request interrupted by user] Why does it say this?",
        "<local-command-stdout>hi</local-command-stdout>",
        "<command-name>/x</command-name>",
    ] {
        assert_eq!(
            read_after_background_work(vec![over_sdk(prompt("u2", 6, text))]),
            ["turn_started @u2".to_owned(), format!("user {text} @u2")]
        );
    }
    // It is also a prompt that a rewind can lead to.
    let text = "[Request interrupted by user] Why?";
    let lines = read_after_a_rewind(vec![after(Some("a1"), over_sdk(prompt("u3", 4, text)))]);
    assert_eq!(
        lines,
        ["turn_started @u3".to_owned(), format!("user {text} @u3")]
    );
}

#[test]
fn a_result_that_quotes_a_notification_does_not_change_how_its_subagent_ended() {
    let quoted = task_notification("def", "failed", "Bad");
    let result = format!("It wrote </status> and:\n{quoted}\nThat is all.");
    let note = task_notification("abc", "completed", &result);
    assert_eq!(
        read_after_background_work(vec![written_by("2.1.10", prompt("n1", 6, &note))]),
        ["ended toolu_1 completed @n1"]
    );
}

#[test]
fn a_notification_that_an_sdk_session_stored_without_an_origin_ends_its_subagent() {
    // Claude Code 2.1.83 to 2.1.109 recorded the origin only in the TUI.
    let note = task_notification("abc", "completed", "Good");
    let stuck = "<task-notification>\n<task-id>b0123</task-id>\n<summary>Background command \"ls\" appears to be waiting for interactive input</summary>\n</task-notification>\nLast output:\nContinue? [y/n]\n\nThe command is likely blocked on an interactive prompt.";
    for version in ["2.1.14", "2.1.83", "2.1.109"] {
        assert_eq!(
            read_after_background_work(vec![
                written_by(version, prompt("n1", 6, &note)),
                written_by(version, prompt("n2", 7, stuck)),
            ]),
            ["ended toolu_1 completed @n1"],
            "{version}"
        );
        // It is stored alone, so what is beside it says that the user quoted it.
        let question = format!("What is this?\n{note}");
        let lines =
            read_after_background_work(vec![written_by(version, prompt("u2", 6, &question))]);
        assert_eq!(lines[1], format!("user {question} @u2"), "{version}");
    }
}

/// What the first Subagent answered and why the second failed, when Claude Code `version` wrote `written`
/// as the result and in the summary.
fn told_by(version: &str, written: &str, while_working: bool) -> (Option<String>, Option<String>) {
    let home = Home::new();
    let notification = |uuid: &str, second, call: &str, status: &str| {
        let note = format!(
            "<task-notification>\n<tool-use-id>{call}</tool-use-id>\n<status>{status}</status>\n<summary>Agent \"Bg\" failed: {written}</summary>\n<result>{written}</result>\n<usage><tool_uses>0</tool_uses></usage>\n</task-notification>"
        );
        let record = if while_working {
            let mut record = queued(uuid, "", second, &note);
            record["attachment"]["commandMode"] = json!("task-notification");
            record
        } else {
            let mut record = prompt(uuid, second, &note);
            record["origin"] = json!({"kind": "task-notification"});
            record
        };
        written_by(version, record)
    };
    home.session(
        SESSION,
        &[
            prompt("u1", 0, "Go"),
            tool_use("a1", 1, "toolu_1", "Agent", json!({"description": "One"})),
            launched("r1", 2, "toolu_1", "abc"),
            tool_use("a2", 3, "toolu_2", "Agent", json!({"description": "Two"})),
            launched("r2", 4, "toolu_2", "def"),
            notification("n1", 5, "toolu_1", "completed"),
            notification("n2", 6, "toolu_2", "failed"),
        ],
    );
    let mut told = (None, None);
    for event in home.read(None) {
        if let EventKind::SubagentFinished {
            outcome, result, ..
        } = event.event.kind
        {
            match outcome {
                SubagentOutcome::Failed { error } => told.1 = Some(error),
                _ => told.0 = result,
            }
        }
    }
    told
}

#[test]
fn what_a_notification_tells_is_what_the_subagent_wrote() {
    let answer = "Use Vec<String> && return, not &lt;b&gt;";
    let error = format!("Agent \"Bg\" failed: {answer}");
    let escaped = "Use Vec&lt;String&gt; &amp;&amp; return, not &amp;lt;b&amp;gt;";
    // Claude Code escapes them since 2.1.90.
    for (version, written) in [
        ("2.1.89", answer),
        ("2.1.90", escaped),
        ("2.1.353", escaped),
    ] {
        for while_working in [false, true] {
            assert_eq!(
                told_by(version, written, while_working),
                (Some(answer.to_owned()), Some(error.clone())),
                "{version}"
            );
        }
    }
}

#[test]
fn what_was_never_escaped_stays_as_it_is_in_a_fork() {
    // A Fork of a later version copied them, and put its own version on them.
    for answer in ["Write &lt;b&gt; for <b>", "a > b, not a &gt; b"] {
        let error = format!("Agent \"Bg\" failed: {answer}");
        assert_eq!(
            told_by("2.1.150", answer, false),
            (Some(answer.to_owned()), Some(error)),
        );
    }
}

#[test]
fn an_attachment_that_tells_how_a_subagent_ended_ends_it() {
    let status = |uuid: &str, second, attachment: Value| {
        let mut record = queued(uuid, "", second, "");
        record["attachment"] = attachment;
        record
    };
    assert_eq!(
        read_after_background_work(vec![
            // Claude Code 2.0.28 to 2.0.64.
            status(
                "s1",
                6,
                json!({"type": "async_agent_status", "agentId": "abc", "status": "failed", "error": "Overloaded"}),
            ),
            // Later ones, which also say that one is still running.
            status(
                "s2",
                7,
                json!({"type": "task_status", "taskId": "def", "taskType": "local_agent", "status": "running"}),
            ),
            status(
                "s3",
                8,
                json!({"type": "task_status", "taskId": "b0123", "taskType": "local_bash", "status": "completed"}),
            ),
            status(
                "s4",
                9,
                json!({"type": "task_status", "taskId": "def", "taskType": "local_agent", "status": "killed"}),
            ),
        ]),
        ["ended toolu_1 failed @s1", "ended toolu_2 stopped @s4"]
    );
}

#[test]
fn a_line_for_claudes_memory_or_for_a_remote_session_is_left_out() {
    assert_eq!(
        read_after_background_work(vec![
            prompt("m1", 6, "<user-memory-input>Use tabs</user-memory-input>"),
            prompt("m2", 7, "(no content)"),
            prompt(
                "b1",
                8,
                "<background-task-input>Fix it</background-task-input>"
            ),
            prompt(
                "b2",
                9,
                "<background-task-output>This task is now running in the background.</background-task-output>",
            ),
        ]),
        Vec::<String>::new()
    );
}

#[test]
fn workflow_agents_start_with_their_run_and_end_with_it() {
    let home = Home::new();
    let mut launched = tool_result("r1", 2, "toolu_wf", "Running");
    launched["toolUseResult"] = json!({"status": "async_launched", "runId": "wf_1"});
    let mut notification = prompt(
        "n1",
        30,
        "<task-notification>\n<tool-use-id>toolu_wf</tool-use-id>\n<status>failed</status>\n<summary>It broke</summary>\n</task-notification>",
    );
    notification["origin"] = json!({"kind": "task-notification"});
    home.session(
        SESSION,
        &[
            prompt("u1", 0, "Go"),
            tool_use("a1", 1, "toolu_wf", "Workflow", json!({})),
            launched,
            notification,
        ],
    );
    home.subagent(
        Some("wf_1"),
        "w1",
        &json!({"agentType": "workflow-subagent", "description": "Scout"}),
        &[
            subagent_record("w1", prompt("s0", 9, "Scout around")),
            subagent_record("w1", text("s1", 10, "msg_s", "Found")),
        ],
    );
    assert_eq!(
        outline(&home.read(Some("a1"))),
        [
            "output Running @r1",
            "done toolu_wf Completed @r1",
            "spawned agent-w1 @s0",
            "ended agent-w1 failed @n1",
        ]
    );
    assert_eq!(
        outline(&home.read_of(&agent_session("w1"), None)),
        [
            "[agent-w1] user Scout around @s0",
            "[agent-w1] text Found @s1",
        ]
    );
}

#[test]
fn a_session_that_is_not_there_is_not_found() {
    let home = Home::new();
    home.session(SESSION, &[prompt("u1", 0, "Hi")]);
    for id in [
        "22222222-2222-4222-8222-222222222222",
        "../-work/11111111-1111-4111-8111-111111111111",
        "11111111-1111-4111-8111-111111111111/agent-nope",
    ] {
        let missing = home.reader().read(&NativeSessionId::new(id), None);
        assert!(
            matches!(missing, Err(ReaderError::SessionNotFound(_))),
            "{id}: {missing:?}"
        );
    }
    let nowhere = ClaudeReader::new("/nonexistent/claude-home");
    assert_eq!(nowhere.discover().unwrap(), []);
}

#[test]
fn a_command_the_tui_records_on_its_own_reads_as_a_turn() {
    let home = Home::new();
    let command = |uuid: &str, second, content: &str| {
        let mut record = command_output(uuid, second, "");
        record["content"] = json!(content);
        record
    };
    home.session(
        SESSION,
        &[
            command(
                "c1",
                0,
                "<command-name>/branch</command-name>\n<command-args>mine</command-args>",
            ),
            command_output("o1", 1, "Branched session"),
        ],
    );
    assert_eq!(
        outline(&home.read(None)),
        [
            "turn_started @c1",
            "user /branch mine @c1",
            "text Branched session @o1",
            "turn_finished completed @o1",
        ]
    );
}

#[test]
fn a_transcript_with_no_readable_line_is_flagged() {
    let home = Home::new();
    home.session(SESSION, &[]);
    home.append(&home.transcript(SESSION), "not json\n");
    let read = home.reader().read(&NativeSessionId::new(SESSION), None);
    assert!(
        matches!(
            read,
            Err(ReaderError::Flagged(FlagReason::Undecodable { .. }))
        ),
        "{read:?}"
    );
}

#[test]
fn a_subagents_records_inside_the_sessions_transcript_leave_its_own_conversation_whole() {
    let home = Home::new();
    // Each Subagent's chain starts without a parent, as the session's own does.
    home.session(
        SESSION,
        &[
            after(None, prompt("u1", 0, "Real")),
            after(Some("u1"), tool_use("a1", 1, "toolu_1", "Task", json!({}))),
            subagent_record("old", after(None, prompt("s1", 2, "A task"))),
            subagent_record("old", after(Some("s1"), text("s2", 3, "msg_s", "Found"))),
            after(Some("a1"), tool_result("r1", 4, "toolu_1", "Found")),
            after(Some("r1"), text("a2", 5, "msg_2", "It is there.")),
        ],
    );
    assert_eq!(
        outline(&home.read(None)),
        [
            "turn_started @u1",
            "user Real @u1",
            "call toolu_1 @a1",
            "spawned toolu_1 @a1",
            "output Found @r1",
            "done toolu_1 Completed @r1",
            "ended toolu_1 completed @r1",
            "text It is there. @a2",
            "turn_finished completed @a2",
        ]
    );
}

#[test]
fn a_subagent_whose_metadata_names_no_call_has_the_scope_of_its_call() {
    // Claude Code 2.1.100 wrote metadata without the call, and 2.1.62 wrote none.
    for metadata in [json!({"agentType": "Explore"}), json!(null)] {
        let home = Home::new();
        home.session(
            SESSION,
            &[
                after(None, prompt("u1", 0, "Look")),
                after(Some("u1"), tool_use("a1", 1, "toolu_1", "Agent", json!({}))),
                after(Some("a1"), agent_result("r1", 5, "toolu_1", "abc")),
            ],
        );
        home.subagent(
            None,
            "abc",
            &metadata,
            &[subagent_record("abc", text("s1", 2, "msg_s", "Found"))],
        );
        assert_eq!(
            outline(&home.read(None))[2..],
            [
                "call toolu_1 @a1",
                "spawned toolu_1 @a1",
                "output Done @r1",
                "done toolu_1 Completed @r1",
                "ended toolu_1 completed @r1",
            ],
            "{metadata}"
        );
        assert_eq!(
            outline(&home.read_of(&agent_session("abc"), None)),
            ["[toolu_1] text Found @s1"],
            "{metadata}"
        );
        check_home(&home.reader());
        check_growth(&home.reader(), &NativeSessionId::new(SESSION));
    }
}

#[test]
fn the_progress_of_a_call_names_the_subagent_of_one_that_has_no_result() {
    let home = Home::new();
    let progress = json!({"type": "progress", "uuid": "p1", "timestamp": crate::home::at(2),
        "toolUseID": "agent_msg_1", "parentToolUseID": "toolu_1",
        "data": {"type": "agent_progress", "agentId": "abc"}});
    home.session(
        SESSION,
        &[
            prompt("u1", 0, "Look"),
            tool_use("a1", 1, "toolu_1", "Agent", json!({})),
            progress,
        ],
    );
    let records = [subagent_record("abc", text("s1", 2, "msg_s", "Looking"))];
    home.subagent(None, "abc", &json!(null), &records);
    assert_eq!(
        outline(&home.read_of(&agent_session("abc"), None)),
        ["[toolu_1] text Looking @s1"]
    );
}

#[test]
fn a_subagent_without_a_known_call_is_only_in_its_own_session() {
    let home = Home::new();
    // The call failed, so its result names no Subagent.
    let mut failed = tool_result("r1", 5, "toolu_1", "Error");
    failed["message"]["content"][0]["is_error"] = json!(true);
    failed["toolUseResult"] = json!("Error: aborted");
    home.session(
        SESSION,
        &[
            prompt("u1", 0, "Look"),
            tool_use("a1", 1, "toolu_1", "Agent", json!({})),
            failed,
        ],
    );
    let records = [subagent_record("abc", text("s1", 2, "msg_s", "Looking"))];
    home.subagent(None, "abc", &json!({"agentType": "Explore"}), &records);
    let started: Vec<String> = outline(&home.read(None))
        .into_iter()
        .filter(|line| line.starts_with("spawned") || line.starts_with("ended"))
        .collect();
    assert_eq!(started, ["spawned toolu_1 @a1", "ended toolu_1 failed @r1"]);
    assert_eq!(
        outline(&home.read_of(&agent_session("abc"), None)),
        ["[agent-abc] text Looking @s1"]
    );
    let sessions = home.reader().discover().unwrap();
    let link = sessions[1].parent.as_ref().unwrap();
    assert_eq!(link.session_id.as_str(), SESSION);
    assert_eq!(link.subagent, None);
    check_home(&home.reader());
    check_growth(&home.reader(), &NativeSessionId::new(SESSION));
}

#[test]
fn a_message_sent_while_claude_works_keeps_the_uuid_it_was_sent_with() {
    let home = Home::new();
    home.session(
        SESSION,
        &[
            prompt("u1", 0, "Work"),
            tool_use("a1", 1, "toolu_1", "Bash", json!({"command": "ls"})),
            queued("q1", "sent-1", 2, "Also this"),
            tool_result("r1", 3, "toolu_1", "ok"),
        ],
    );
    assert_eq!(outline(&home.read(None))[3], "user Also this @sent-1");
    assert_eq!(
        outline(&home.read(Some("sent-1"))),
        ["output ok @r1", "done toolu_1 Completed @r1"]
    );
}

/// Messages that were sent while Claude worked, which it joined to start a Turn with.
fn joined(content: &Value) -> Home {
    let home = Home::new();
    let mut record = after(Some("a1"), prompt("sent-3", 5, ""));
    record["mergedSendUuids"] = json!(["sent-1", "sent-2"]);
    record["promptId"] = json!("p2");
    record["message"]["content"] = content.clone();
    home.session(
        SESSION,
        &[
            after(None, prompt("u1", 0, "Work")),
            after(Some("u1"), text("a1", 1, "msg_1", "Done")),
            record,
            after(Some("sent-3"), text("a2", 6, "msg_2", "All read")),
        ],
    );
    check_home(&home.reader());
    check_growth(&home.reader(), &NativeSessionId::new(SESSION));
    home
}

#[test]
fn messages_that_claude_joined_are_each_read_as_they_were_sent() {
    let block = |text: &str| json!({"type": "text", "text": text});
    // Claude ends each but the last with a newline.
    let home = joined(&json!([block("One\n"), block("Two\n\n"), block("Three\n")]));
    let added = [
        "turn_started @sent-1",
        "user One @sent-1",
        "user Two\n @sent-2",
        "user Three\n @sent-3",
        "text All read @a2",
        "turn_finished completed @a2",
    ];
    assert_eq!(outline(&home.read(Some("a1"))), added);
    assert_eq!(outline(&home.read(Some("sent-1"))), added[2..]);
    assert_eq!(outline(&home.read(Some("sent-3"))), added[4..]);
}

#[test]
fn joined_messages_that_cannot_be_told_apart_stay_one_that_follows_the_earlier_anchors() {
    let block = |text: &str| json!({"type": "text", "text": text});
    // One message had two blocks, but nothing says which.
    let blocks = json!([
        block("One\n"),
        block("Two"),
        block("more\n"),
        block("Three")
    ]);
    for content in [blocks, json!("One\nTwo\nThree")] {
        let home = joined(&content);
        let whole = outline(&home.read(Some("a1")));
        assert_eq!(whole[0], "turn_started @sent-3");
        assert_eq!(whole.len(), 4);
        for anchor in ["sent-1", "sent-2"] {
            assert_eq!(outline(&home.read(Some(anchor))), whole, "{anchor}");
            let session = NativeSessionId::new(SESSION);
            let grown = home
                .reader()
                .has_grown(&session, &Anchor::claude_uuid(anchor));
            assert!(grown.unwrap(), "{anchor}");
        }
    }
}

#[test]
fn a_reply_that_claude_goes_on_with_by_itself_does_not_end_the_turn() {
    for (stop, note) in [
        ("max_tokens", "Output token limit hit. Resume directly"),
        (
            "max_tokens",
            "Your response was cut off because it exceeded the output token limit.",
        ),
        (
            "end_turn",
            "Your response above was cut off mid-stream. Resume directly",
        ),
        (
            "refusal",
            "Your response above was stopped by a safety classifier",
        ),
        (
            "end_turn",
            "[Your previous response had no visible output. Please continue.]",
        ),
        ("end_turn", "Stop hook feedback:\nRun the tests"),
    ] {
        let home = Home::new();
        let block = json!({"type": "text", "text": "First half"});
        home.session(
            SESSION,
            &[
                prompt("u1", 0, "Write"),
                assistant("a1", 1, "msg_1", stop, block),
                meta("m1", 2, note),
                text("a2", 3, "msg_2", "Second half"),
            ],
        );
        assert_eq!(
            outline(&home.read(None)),
            [
                "turn_started @u1",
                "user Write @u1",
                "text First half @a1",
                "text Second half @a2",
                "turn_finished completed @a2",
            ],
            "{note}"
        );
    }
}

#[test]
fn a_goal_that_claude_works_towards_stays_in_the_turn_of_its_command() {
    let home = Home::new();
    let mut records = vec![
        prompt(
            "u1",
            0,
            "<command-name>/goal</command-name>\n<command-args>Sum it</command-args>",
        ),
        command_output("o1", 1, "Goal set: Sum it"),
    ];
    home.session(SESSION, &records);
    let set = [
        "turn_started @u1",
        "user /goal Sum it @u1",
        "text Goal set: Sum it @o1",
    ];
    // Nothing says yet that Claude goes on.
    let lines = outline(&home.read(None));
    assert_eq!(lines[..3], set);
    assert_eq!(lines[3..], ["turn_finished completed @o1"]);

    let note = "A session-scoped Stop hook is now active with condition: \"Sum it\".";
    records.extend([meta("m1", 2, note), text("a1", 3, "msg_1", "It is 49.")]);
    home.session(SESSION, &records);
    let lines = outline(&home.read(None));
    assert_eq!(lines[..3], set);
    assert_eq!(
        lines[3..],
        ["text It is 49. @a1", "turn_finished completed @a1"]
    );
    check_growth(&home.reader(), &NativeSessionId::new(SESSION));
}

#[test]
fn a_plan_that_claude_hands_over_is_reported_with_its_call() {
    let home = Home::new();
    let input = json!({"plan": "Create hello.txt", "planFilePath": "/work/plans/a.md"});
    home.session(
        SESSION,
        &[
            prompt("u1", 0, "Plan it"),
            tool_use("a1", 1, "toolu_1", "ExitPlanMode", input),
        ],
    );
    let events = home.read(Some("u1"));
    assert_eq!(events.len(), 2);
    assert!(matches!(
        events[0].event.kind,
        EventKind::ToolCallStarted { .. }
    ));
    let plan = PlanContent::Markdown {
        text: "Create hello.txt".to_owned(),
    };
    assert_eq!(events[1].event.kind, EventKind::PlanUpdated { plan });
    assert_eq!(events[1].event.anchor, Some(Anchor::claude_uuid("a1")));
}

#[test]
fn a_reminder_after_a_reply_leaves_its_turn_ended() {
    let home = Home::new();
    home.session(
        SESSION,
        &[
            prompt("u1", 0, "Hi"),
            text("a1", 1, "msg_1", "Hello"),
            meta("m1", 2, "<system-reminder>be brief</system-reminder>"),
            text("a2", 3, "msg_2", "One more thing"),
        ],
    );
    assert_eq!(outline(&home.read(None))[3], "turn_finished completed @a1");
}

#[test]
fn a_turn_ends_before_what_starts_after_it() {
    let home = Home::new();
    home.session(
        SESSION,
        &[prompt("u1", 0, "Go"), text("a1", 3, "msg_1", "Started.")],
    );
    home.subagent(
        Some("wf_1"),
        "w1",
        &json!({}),
        &[subagent_record("w1", prompt("s1", 10, "Scout"))],
    );
    let events = home.read(None);
    assert_eq!(
        outline(&events)[2..],
        [
            "text Started. @a1",
            "turn_finished completed @a1",
            "spawned agent-w1 @s1",
        ]
    );
    assert_eq!(home.read(Some("s1")), []);
}

/// Two Turns, then the user rewinds to the first answer and asks something else.
fn rewound(home: &Home) {
    home.session(
        SESSION,
        &[
            after(None, prompt("u1", 0, "One")),
            after(Some("u1"), text("a1", 1, "msg_1", "First")),
            after(Some("a1"), prompt("u2", 2, "Two")),
            after(Some("u2"), text("a2", 3, "msg_2", "Second")),
            after(Some("a1"), prompt("u3", 4, "Three")),
            after(Some("u3"), text("a3", 5, "msg_3", "Third")),
        ],
    );
}

#[test]
fn what_a_rewind_took_back_is_left_out() {
    let home = Home::new();
    rewound(&home);
    let added = [
        "turn_started @u3",
        "user Three @u3",
        "text Third @a3",
        "turn_finished completed @a3",
    ];
    let lines = outline(&home.read(None));
    assert_eq!(
        lines[..4],
        [
            "turn_started @u1",
            "user One @u1",
            "text First @a1",
            "turn_finished completed @a1",
        ]
    );
    assert_eq!(lines[4..], added);
    // A caller that was at the answer that was taken back goes on with what replaced it.
    assert_eq!(outline(&home.read(Some("a2"))), added);
}

#[test]
fn a_rewind_to_before_the_first_prompt_leaves_only_what_followed() {
    let home = Home::new();
    home.session(
        SESSION,
        &[
            after(None, prompt("u1", 0, "One")),
            after(Some("u1"), text("a1", 1, "msg_1", "First")),
            after(None, prompt("u2", 2, "Again")),
        ],
    );
    assert_eq!(
        outline(&home.read(None)),
        ["turn_started @u2", "user Again @u2"]
    );
}

/// The records that follow the first answer `a1` of a conversation that was rewound to it.
fn read_after_a_rewind(records: Vec<Value>) -> Vec<String> {
    let home = Home::new();
    let mut session = vec![
        after(None, prompt("u1", 0, "One")),
        after(Some("u1"), text("a1", 1, "msg_1", "First")),
        after(Some("a1"), prompt("u2", 2, "Two")),
        after(Some("u2"), text("a2", 3, "msg_2", "Second")),
    ];
    session.extend(records);
    home.session(SESSION, &session);
    check_growth(&home.reader(), &NativeSessionId::new(SESSION));
    let lines = outline(&home.read(None));
    assert_eq!(lines[3], "turn_finished completed @a1");
    lines[4..].to_vec()
}

#[test]
fn a_rewind_is_noticed_whatever_claude_writes_first_after_it() {
    let command = "<command-name>/context</command-name>";
    let typed = |uuid: &str| {
        [
            format!("turn_started @{uuid}"),
            format!("user /context @{uuid}"),
        ]
    };
    let printed = ["text Fine @o1", "turn_finished completed @o1"];

    let caveat = "<local-command-caveat>Not for you</local-command-caveat>";
    let lines = read_after_a_rewind(vec![
        after(Some("a1"), meta("c1", 4, caveat)),
        after(Some("c1"), prompt("k1", 5, command)),
        after(Some("k1"), command_output("o1", 6, "Fine")),
        after(Some("o1"), prompt("u3", 7, "Three")),
    ]);
    assert_eq!(lines[..2], typed("k1"));
    assert_eq!(lines[2..4], printed);
    assert_eq!(lines[4..], ["turn_started @u3", "user Three @u3"]);

    let mut local = command_output("k1", 4, "");
    local["content"] = json!(command);
    let lines = read_after_a_rewind(vec![
        after(Some("a1"), local),
        after(Some("k1"), command_output("o1", 5, "Fine")),
    ]);
    assert_eq!(lines[..2], typed("k1"));
    assert_eq!(lines[2..], printed);

    let mut attachment = queued("x1", "", 4, "");
    attachment["attachment"] = json!({"type": "model"});
    let lines = read_after_a_rewind(vec![
        after(Some("a1"), attachment),
        after(Some("x1"), prompt("u3", 5, "Three")),
    ]);
    assert_eq!(lines, ["turn_started @u3", "user Three @u3"]);

    // Something in the background ended after the rewind.
    let mut notification = prompt("n1", 4, "<task-notification></task-notification>");
    notification["origin"] = json!({"kind": "task-notification"});
    let lines = read_after_a_rewind(vec![
        after(Some("a1"), notification),
        after(Some("n1"), text("a3", 5, "msg_3", "It ended.")),
    ]);
    assert_eq!(lines[..2], ["turn_started @a3", "text It ended. @a3"]);
}

#[test]
fn what_claude_summarized_from_a_message_on_stays() {
    // The compaction names the last message before the one the user picked.
    let mut boundary = after(None, command_output("b1", 4, ""));
    boundary["subtype"] = json!("compact_boundary");
    boundary["logicalParentUuid"] = json!("a1");
    let lines = read_after_a_rewind(vec![
        boundary,
        after(Some("b1"), summary("m1", 5, "What was said")),
        after(Some("m1"), prompt("u3", 6, "Three")),
    ]);
    assert_eq!(lines[2], "text Second @a2");
    assert_eq!(lines[4..], ["turn_started @u3", "user Three @u3"]);
}

#[test]
fn what_an_older_claude_compacted_stays() {
    // Claude Code 1.0.60 wrote no boundary. The summary starts over by itself.
    let lines = read_after_a_rewind(vec![
        after(None, summary("m1", 4, "What was said")),
        after(
            Some("m1"),
            prompt("k1", 5, "<command-name>/compact</command-name>"),
        ),
        after(Some("k1"), command_output("o1", 6, "Compacted")),
        after(Some("o1"), prompt("u3", 7, "Three")),
    ]);
    assert_eq!(
        lines,
        [
            "turn_started @u2",
            "user Two @u2",
            "text Second @a2",
            "turn_finished completed @a2",
            "turn_started @k1",
            "user /compact @k1",
            "text Compacted @o1",
            "turn_finished completed @o1",
            "turn_started @u3",
            "user Three @u3",
        ]
    );
}

#[test]
fn a_call_that_claude_dropped_after_a_crash_is_left_out() {
    let home = Home::new();
    // Claude died during the call, and went on from the text before it when it was resumed.
    home.session(
        SESSION,
        &[
            after(None, prompt("u1", 0, "Look")),
            after(
                Some("u1"),
                assistant(
                    "a1",
                    1,
                    "msg_1",
                    "tool_use",
                    json!({"type": "text", "text": "Looking"}),
                ),
            ),
            after(Some("a1"), tool_use("a2", 2, "toolu_1", "Agent", json!({}))),
            after(Some("a1"), prompt("u2", 9, "Are you there?")),
        ],
    );
    assert_eq!(
        outline(&home.read(None)),
        [
            "turn_started @u1",
            "user Look @u1",
            "text Looking @a1",
            "turn_finished interrupted @u2",
            "turn_started @u2",
            "user Are you there? @u2",
        ]
    );
}

#[test]
fn a_workflow_agent_that_was_taken_back_is_still_an_anchor() {
    let home = Home::new();
    let mut launched = tool_result("r1", 2, "toolu_wf", "Running");
    launched["toolUseResult"] = json!({"status": "async_launched", "runId": "wf_1"});
    let mut records = vec![
        after(None, prompt("u1", 0, "Go")),
        after(
            Some("u1"),
            tool_use("a1", 1, "toolu_wf", "Workflow", json!({})),
        ),
        after(Some("a1"), launched),
    ];
    home.session(SESSION, &records);
    home.subagent(
        Some("wf_1"),
        "w1",
        &json!({}),
        &[subagent_record("w1", prompt("s1", 3, "Scout"))],
    );
    assert_eq!(outline(&home.read(Some("r1"))), ["spawned agent-w1 @s1"]);
    records.push(after(None, prompt("u2", 5, "Again")));
    home.session(SESSION, &records);
    let added = ["turn_started @u2", "user Again @u2"];
    assert_eq!(outline(&home.read(None)), added);
    assert_eq!(outline(&home.read(Some("s1"))), added);
}

#[test]
fn parallel_tool_calls_and_a_compaction_leave_nothing_out() {
    let home = Home::new();
    // Each result hangs off its own call, so every call but the last has two children.
    let mut boundary = after(None, meta("b1", 6, "Conversation compacted"));
    boundary["type"] = json!("system");
    boundary["subtype"] = json!("compact_boundary");
    boundary["logicalParentUuid"] = json!("a3");
    home.session(
        SESSION,
        &[
            after(None, prompt("u1", 0, "Look")),
            after(Some("u1"), tool_use("a1", 1, "toolu_1", "Read", json!({}))),
            after(Some("a1"), tool_use("a2", 2, "toolu_2", "Read", json!({}))),
            after(Some("a1"), tool_result("r1", 3, "toolu_1", "one")),
            after(Some("a2"), tool_result("r2", 4, "toolu_2", "two")),
            after(Some("r2"), text("a3", 5, "msg_3", "Both read.")),
            boundary,
            after(Some("b1"), prompt("u2", 7, "Thanks")),
        ],
    );
    let lines = outline(&home.read(None));
    assert_eq!(
        lines
            .iter()
            .filter(|line| line.contains("done toolu_"))
            .count(),
        2
    );
    assert!(
        lines.contains(&"text Both read. @a3".to_owned()),
        "{lines:?}"
    );
}

#[test]
fn an_unknown_block_beside_a_tool_result_is_unrecognized() {
    let home = Home::new();
    let mut result = tool_result("r1", 2, "toolu_1", "ok");
    let blocks = result["message"]["content"].as_array_mut().unwrap();
    blocks.push(json!({"type": "text", "text": "A note"}));
    blocks.push(json!({"type": "hologram"}));
    home.session(
        SESSION,
        &[
            tool_use("a1", 1, "toolu_1", "Bash", json!({"command": "ls"})),
            result,
        ],
    );
    let unrecognized: Vec<String> = home
        .read(Some("a1"))
        .into_iter()
        .filter_map(|event| match event.event.kind {
            EventKind::Unrecognized { wire_type, .. } => wire_type,
            _ => None,
        })
        .collect();
    assert_eq!(unrecognized, ["user/hologram"]);
}
