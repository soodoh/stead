//! Catching a session up from an anchor.

use serde_json::json;
use stead_harness::claude::ClaudeReader;
use stead_harness::event::{Anchor, EventKind, NativeSessionId, ToolKind};
use stead_harness::reader::{FlagReason, ReaderError, SessionReader};
use stead_harness::time::Timestamp;

use crate::home::{
    Home, SESSION, assistant, command_output, meta, millis, outline, prompt, queued, sidechain,
    text, tool_result, tool_use,
};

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
    let mut summary = prompt("m2", 2, "This session is being continued from before.");
    summary["isCompactSummary"] = json!(true);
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
fn slash_commands_and_bash_lines_read_as_what_the_user_typed() {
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
        ],
    );
    assert_eq!(
        outline(&home.read(None)),
        [
            "turn_started @u1",
            "user /goal ship it @u1",
            "text Goal set @o1",
            "turn_finished completed @o1",
            "turn_started @u2",
            "user !ls @u2",
            "text notes.txt @o2",
            "turn_finished completed @o2",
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
fn a_turn_that_never_finished_ends_at_the_next_prompt() {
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
            "turn_finished failed @u2",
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
fn a_subagents_events_carry_its_scope_after_the_call_that_started_it() {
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
            sidechain("abc", prompt("s1", 2, "Add them")),
            sidechain("abc", tool_use("s2", 3, "toolu_read", "Read", json!({}))),
            sidechain("abc", tool_result("s3", 4, "toolu_read", "1")),
            sidechain("abc", text("s4", 5, "msg_s", "49")),
        ],
    );
    let expected = [
        "turn_started @u1",
        "user Sum @u1",
        "call toolu_agent @a1",
        "spawned toolu_agent @a1",
        "[toolu_agent] call toolu_read @s2",
        "[toolu_agent] output 1 @s3",
        "[toolu_agent] done toolu_read Completed @s3",
        "[toolu_agent] text 49 @s4",
        "output 49 @r1",
        "done toolu_agent Completed @r1",
        "ended toolu_agent completed @r1",
        "text 49 @a2",
        "turn_finished completed @a2",
    ];
    assert_eq!(outline(&home.read(None)), expected);
    // Anchors in either file split the conversation at the same place.
    assert_eq!(outline(&home.read(Some("s3"))), expected[7..]);
    assert_eq!(outline(&home.read(Some("a1"))), expected[4..]);
}

#[test]
fn a_background_subagent_ends_with_its_notification() {
    let home = Home::new();
    let mut launched = tool_result("r1", 2, "toolu_bg", "Launched");
    launched["toolUseResult"] = json!({"status": "async_launched", "isAsync": true});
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
            launched,
            text("a2", 3, "msg_2", "Started."),
            notification,
            text("a3", 31, "msg_3", "It is done."),
        ],
    );
    home.subagent(
        None,
        "abc",
        &json!({"toolUseId": "toolu_bg", "agentType": "claude", "description": "Bg"}),
        &[sidechain("abc", text("s1", 10, "msg_s", "Working"))],
    );
    // The Subagent outlived the Turn, so its events come after the Turn finished.
    assert_eq!(
        outline(&home.read(Some("a2"))),
        [
            "[toolu_bg] text Working @s1",
            "ended toolu_bg completed @n1",
            "turn_started @a3",
            "text It is done. @a3",
            "turn_finished completed @a3",
        ]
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
        &[sidechain("w1", text("s1", 10, "msg_s", "Found"))],
    );
    assert_eq!(
        outline(&home.read(Some("a1"))),
        [
            "output Running @r1",
            "done toolu_wf Completed @r1",
            "spawned agent-w1 @s1",
            "[agent-w1] text Found @s1",
            "ended agent-w1 failed @n1",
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
fn a_subagents_record_inside_the_sessions_transcript_is_not_the_users() {
    let home = Home::new();
    home.session(
        SESSION,
        &[
            prompt("u1", 0, "Real"),
            sidechain("old", prompt("s1", 1, "A task for a Subagent")),
        ],
    );
    assert_eq!(
        outline(&home.read(None)),
        ["turn_started @u1", "user Real @u1"]
    );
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
fn a_turn_ends_before_what_a_background_subagent_does_after_it() {
    let home = Home::new();
    let mut launched = tool_result("r1", 2, "toolu_bg", "Launched");
    launched["toolUseResult"] = json!({"status": "async_launched", "isAsync": true});
    home.session(
        SESSION,
        &[
            prompt("u1", 0, "Go"),
            tool_use("a1", 1, "toolu_bg", "Agent", json!({"description": "Bg"})),
            launched,
            text("a2", 3, "msg_2", "Started."),
        ],
    );
    home.subagent(
        None,
        "abc",
        &json!({"toolUseId": "toolu_bg"}),
        &[sidechain("abc", text("s1", 10, "msg_s", "Working"))],
    );
    let events = home.read(None);
    let lines = outline(&events);
    assert_eq!(
        lines[lines.len() - 3..],
        [
            "text Started. @a2",
            "turn_finished completed @a2",
            "[toolu_bg] text Working @s1",
        ]
    );
    let last = events.last().unwrap().event.anchor.clone().unwrap();
    assert_eq!(home.read(Some(&last.value)), []);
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
