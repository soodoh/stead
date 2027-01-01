//! Catching a session up from an anchor.

use serde_json::{Value, json};
use stead_harness::claude::ClaudeReader;
use stead_harness::event::{
    Anchor, EventKind, NativeSessionId, PlanContent, ToolImage, ToolKind, TurnCause,
};
use stead_harness::reader::{FlagReason, GrowthCheck, ReaderError, SessionReader};
use stead_harness::time::Timestamp;

use crate::home::{
    Home, SESSION, after, agent_session, assistant, command_output, launched, meta, millis,
    notifying, outline, over_sdk, prompt, queued, queued_notification, subagent_record, summary,
    text, tool_result, tool_use,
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
fn a_stored_result_keeps_its_images_also_in_a_subagent() {
    let home = Home::new();
    let image = json!({"type": "base64", "media_type": "image/png", "data": "iVBORw=="});
    let calls = |agent: bool| {
        let mut result = tool_result("r1", 2, "toolu_1", "");
        result["message"]["content"][0]["content"] = json!([{"type": "image", "source": image}]);
        let records = [
            prompt("u1", 0, "Look"),
            tool_use("a1", 1, "toolu_1", "Read", json!({"file_path": "a.png"})),
            result,
        ];
        records.map(|record| match agent {
            true => subagent_record("abc", record),
            false => record,
        })
    };
    home.session(SESSION, &calls(false));
    home.subagent(None, "abc", &json!({"toolUseId": "toolu_0"}), &calls(true));
    for session in [SESSION.to_owned(), agent_session("abc")] {
        let events = home.read_of(&session, None);
        let finished = events.iter().find_map(|event| match &event.event.kind {
            EventKind::ToolCallFinished { result, images, .. } => Some((result.clone(), images)),
            _ => None,
        });
        let (result, images) = finished.expect("the call is over");
        let left = json!([{"type": "image", "source": {
            "type": "base64", "media_type": "image/png",
        }}]);
        assert_eq!(result, Some(left));
        let data = b"\x89PNG".to_vec();
        assert_eq!(*images, [ToolImage { data }]);
    }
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

/// A scheduled wake-up as Claude Code stores it: an `isMeta` system prompt with no `origin`.
fn wake_up(uuid: &str, second: u32) -> Value {
    let mut record = meta(uuid, second, "Check the build");
    record["promptSource"] = json!("system");
    record
}

/// Writes `records`, checks session and growth invariants, and returns the cause of each Turn.
fn turn_causes(records: &[Value]) -> Vec<TurnCause> {
    let home = Home::new();
    home.session(SESSION, records);
    check_home(&home.reader());
    check_growth(&home.reader(), &NativeSessionId::new(SESSION));
    home.read(None)
        .into_iter()
        .filter_map(|event| match event.event.kind {
            EventKind::TurnStarted { cause } => Some(cause),
            _ => None,
        })
        .collect()
}

#[test]
fn a_turn_says_why_it_started() {
    let note = "<task-notification>\n<task-id>abc</task-id>\n</task-notification>";
    let causes = turn_causes(&[
        prompt("u1", 0, "Go"),
        text("a1", 1, "msg_1", "Started."),
        notifying(prompt("n1", 10, note)),
        text("a2", 11, "msg_2", "It is done."),
        wake_up("w1", 20),
        text("a3", 21, "msg_3", "Checked."),
        // Claude takes this one during the Turn of the message.
        prompt("u2", 30, "Go on"),
        tool_use("a4", 31, "toolu_1", "Read", json!({})),
        tool_result("r1", 32, "toolu_1", "12"),
        queued_notification("n2", 33, note),
        text("a5", 34, "msg_5", "Both are done."),
        wake_up("w2", 40),
        text("a6", 41, "msg_6", "Checked again."),
        // This one comes after the answer, so it starts a Turn of its own.
        queued_notification("n3", 50, note),
        text("a7", 51, "msg_7", "That is done too."),
    ]);

    let finished = TurnCause::BackgroundWork {
        finished: Vec::new(),
    };
    assert_eq!(
        causes,
        [
            TurnCause::Message,
            finished.clone(),
            TurnCause::Harness,
            TurnCause::Message,
            TurnCause::Harness,
            finished,
        ]
    );
}

#[test]
fn an_unanswered_notification_does_not_claim_a_later_harness_turn() {
    let note = "<task-notification>\n<task-id>abc</task-id>\n</task-notification>";
    let killed = "<task-notification>\n<task-id>abc</task-id>\n<status>killed</status>\n</task-notification>";
    let stopped = "Background agent \"One\" was stopped by the user.";
    let placeholder = |uuid, second| {
        let mut record = text(uuid, second, "msg_s", "No response requested.");
        record["message"]["model"] = json!("<synthetic>");
        record
    };

    // 1a: Mid-turn queued notification followed by user interrupt.
    assert_eq!(
        turn_causes(&[
            prompt("u1", 0, "Work"),
            tool_use("a1", 1, "toolu_1", "Read", json!({})),
            tool_result("r1", 2, "toolu_1", "12"),
            queued_notification("n1", 3, note),
            prompt("i1", 4, "[Request interrupted by user]"),
            text("a2", 10, "msg_2", "Checked."),
        ]),
        [TurnCause::Message, TurnCause::Harness]
    );

    // 1b: Idle task notification interrupted before Claude answers.
    assert_eq!(
        turn_causes(&[
            prompt("u1", 0, "Go"),
            text("a1", 1, "msg_1", "Started."),
            notifying(prompt("n1", 5, note)),
            prompt("i1", 6, "[Request interrupted by user]"),
            text("a2", 10, "msg_2", "Checked."),
        ]),
        [TurnCause::Message, TurnCause::Harness]
    );

    // 2a: Held/quiet notification followed by a scheduled wake-up.
    for held in [
        notifying(prompt("n1", 5, killed)),
        notifying(prompt("n1", 5, stopped)),
    ] {
        assert_eq!(
            turn_causes(&[
                prompt("u1", 0, "Go"),
                text("a1", 1, "msg_1", "Started."),
                held,
                wake_up("w1", 10),
                text("a2", 11, "msg_2", "Checked."),
            ]),
            [TurnCause::Message, TurnCause::Harness]
        );
    }

    // 2b: Held notification followed by a compaction summary.
    assert_eq!(
        turn_causes(&[
            prompt("u1", 0, "Go"),
            text("a1", 1, "msg_1", "Started."),
            notifying(prompt("n1", 5, killed)),
            summary("s1", 10, "This session is being continued from before."),
            text("a2", 11, "msg_2", "Continued."),
        ]),
        [TurnCause::Message, TurnCause::Harness]
    );

    // 2c: A plain system reminder between a notification and its reply preserves the cause.
    let finished = TurnCause::BackgroundWork {
        finished: Vec::new(),
    };
    assert_eq!(
        turn_causes(&[
            prompt("u1", 0, "Go"),
            text("a1", 1, "msg_1", "Started."),
            notifying(prompt("n1", 5, note)),
            meta("m1", 6, "<system-reminder>be brief</system-reminder>"),
            text("a2", 7, "msg_2", "It is done."),
        ]),
        [TurnCause::Message, finished.clone()]
    );

    // 3: Held notification followed by a non-human, non-notification origin.
    for kind in ["peer", "channel", "coordinator"] {
        let mut message = prompt("p1", 6, "Sync up");
        message["origin"] = json!({"kind": kind});
        assert_eq!(
            turn_causes(&[
                prompt("u1", 0, "Go"),
                text("a1", 1, "msg_1", "Started."),
                notifying(prompt("n1", 5, killed)),
                message,
                text("a2", 7, "msg_2", "Synced."),
            ]),
            [TurnCause::Message, TurnCause::Harness],
            "{kind}"
        );
    }

    // 4: Notification closed by a synthetic placeholder reply before a later Harness Turn.
    assert_eq!(
        turn_causes(&[
            prompt("u1", 0, "Go"),
            text("a1", 1, "msg_1", "Started."),
            notifying(prompt("n1", 5, note)),
            placeholder("s1", 6),
            text("a2", 10, "msg_2", "Checked."),
        ]),
        [TurnCause::Message, TurnCause::Harness]
    );

    // 5: Queued non-prompt attachments: peer/meta clear `notified`, while `!` bash lines keep it.
    let mut queued_peer = queued("q1", "", 6, "Sync up");
    queued_peer["attachment"]["origin"] = json!({"kind": "peer"});
    let mut queued_wake = queued("q1", "", 6, "Check the build");
    queued_wake["attachment"]["isMeta"] = json!(true);
    for record in [queued_peer, queued_wake] {
        assert_eq!(
            turn_causes(&[
                prompt("u1", 0, "Go"),
                text("a1", 1, "msg_1", "Started."),
                notifying(prompt("n1", 5, killed)),
                record,
                text("a2", 7, "msg_2", "Handled."),
            ]),
            [TurnCause::Message, TurnCause::Harness]
        );
    }
    let mut queued_bash = queued("q1", "", 6, "ls");
    queued_bash["attachment"]["commandMode"] = json!("bash");
    assert_eq!(
        turn_causes(&[
            prompt("u1", 0, "Go"),
            text("a1", 1, "msg_1", "Started."),
            notifying(prompt("n1", 5, note)),
            queued_bash,
            text("a2", 7, "msg_2", "It is done."),
        ]),
        [TurnCause::Message, finished]
    );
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
        let home = Home::new();
        home.session(SESSION, &[over_sdk(prompt("u1", 0, text))]);
        assert_eq!(
            outline(&home.read(None)),
            ["turn_started @u1".to_owned(), format!("user {text} @u1")]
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
fn a_line_for_claudes_memory_is_left_out() {
    let home = Home::new();
    home.session(
        SESSION,
        &[
            prompt("m1", 0, "<user-memory-input>Use tabs</user-memory-input>"),
            prompt("m2", 1, "(no content)"),
        ],
    );
    assert_eq!(home.read(None), []);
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
fn a_max_tokens_message_with_thinking_and_a_tool_call_stays_in_one_turn() {
    let home = Home::new();
    let thinking = json!({"type": "thinking", "thinking": "Let me run ls."});
    let call =
        json!({"type": "tool_use", "id": "toolu_1", "name": "Bash", "input": {"command": "ls"}});
    home.session(
        SESSION,
        &[
            prompt("u1", 0, "Check"),
            assistant("a1", 1, "msg_1", "max_tokens", thinking),
            assistant("a2", 2, "msg_1", "max_tokens", call),
            tool_result("r1", 3, "toolu_1", "notes.txt"),
            text("a3", 4, "msg_2", "Found notes.txt."),
        ],
    );
    assert_eq!(
        outline(&home.read(None)),
        [
            "turn_started @u1",
            "user Check @u1",
            "reasoning Let me run ls. @a1",
            "call toolu_1 @a2",
            "output notes.txt @r1",
            "done toolu_1 Completed @r1",
            "text Found notes.txt. @a3",
            "turn_finished completed @a3",
        ]
    );
}

#[test]
fn a_max_tokens_message_with_text_and_a_tool_call_stays_in_one_turn() {
    let home = Home::new();
    let before = json!({"type": "text", "text": "Checking."});
    let call =
        json!({"type": "tool_use", "id": "toolu_1", "name": "Bash", "input": {"command": "ls"}});
    home.session(
        SESSION,
        &[
            prompt("u1", 0, "Check"),
            assistant("a1", 1, "msg_1", "max_tokens", before),
            assistant("a2", 2, "msg_1", "max_tokens", call),
            tool_result("r1", 3, "toolu_1", "notes.txt"),
            text("a3", 4, "msg_2", "Found notes.txt."),
        ],
    );
    assert_eq!(
        outline(&home.read(None)),
        [
            "turn_started @u1",
            "user Check @u1",
            "text Checking. @a1",
            "call toolu_1 @a2",
            "output notes.txt @r1",
            "done toolu_1 Completed @r1",
            "text Found notes.txt. @a3",
            "turn_finished completed @a3",
        ]
    );
}

#[test]
fn a_max_tokens_message_that_ends_at_a_tool_call_leaves_its_turn_open() {
    let home = Home::new();
    let mut call = assistant(
        "a1",
        1,
        "msg_1",
        "max_tokens",
        json!({"type": "text", "text": "Checking."}),
    );
    call["message"]["content"].as_array_mut().unwrap().push(
        json!({"type": "tool_use", "id": "toolu_1", "name": "Bash", "input": {"command": "ls"}}),
    );
    home.session(SESSION, &[prompt("u1", 0, "Check"), call]);
    assert_eq!(
        outline(&home.read(None)),
        [
            "turn_started @u1",
            "user Check @u1",
            "text Checking. @a1",
            "call toolu_1 @a1",
        ]
    );
}

#[test]
fn a_max_tokens_message_without_a_tool_call_still_ends_its_turn() {
    let home = Home::new();
    let cut_off = json!({"type": "text", "text": "First half"});
    home.session(
        SESSION,
        &[
            prompt("u1", 0, "Write"),
            assistant("a1", 1, "msg_1", "max_tokens", cut_off),
            text("a2", 2, "msg_2", "Next"),
        ],
    );
    assert_eq!(
        outline(&home.read(None)),
        [
            "turn_started @u1",
            "user Write @u1",
            "text First half @a1",
            "turn_finished completed @a1",
            "turn_started @a2",
            "text Next @a2",
            "turn_finished completed @a2",
        ]
    );
}

#[test]
fn a_tool_result_keeps_the_turn_open_after_a_max_tokens_block_follows_the_call() {
    let home = Home::new();
    let call =
        json!({"type": "tool_use", "id": "toolu_1", "name": "Bash", "input": {"command": "ls"}});
    let after = json!({"type": "text", "text": "Waiting."});
    home.session(
        SESSION,
        &[
            prompt("u1", 0, "Check"),
            assistant("a1", 1, "msg_1", "max_tokens", call),
            assistant("a2", 2, "msg_1", "max_tokens", after),
            tool_result("r1", 3, "toolu_1", "notes.txt"),
            text("a3", 4, "msg_2", "Found notes.txt."),
        ],
    );
    assert_eq!(
        outline(&home.read(None)),
        [
            "turn_started @u1",
            "user Check @u1",
            "call toolu_1 @a1",
            "text Waiting. @a2",
            "output notes.txt @r1",
            "done toolu_1 Completed @r1",
            "text Found notes.txt. @a3",
            "turn_finished completed @a3",
        ]
    );
}

#[test]
fn a_trailing_max_tokens_block_after_an_open_tool_call_keeps_the_turn_open_across_catch_up() {
    let home = Home::new();
    let call =
        json!({"type": "tool_use", "id": "toolu_1", "name": "Bash", "input": {"command": "ls"}});
    let trailing = json!({"type": "text", "text": "Waiting."});
    let mut records = vec![
        prompt("u1", 0, "Check"),
        assistant("a1", 1, "msg_1", "max_tokens", call),
        assistant("a2", 2, "msg_1", "max_tokens", trailing),
    ];
    home.session(SESSION, &records);
    assert_eq!(
        outline(&home.read(None)),
        [
            "turn_started @u1",
            "user Check @u1",
            "call toolu_1 @a1",
            "text Waiting. @a2",
        ]
    );

    records.extend([
        tool_result("r1", 3, "toolu_1", "notes.txt"),
        text("a3", 4, "msg_2", "Found notes.txt."),
    ]);
    home.session(SESSION, &records);
    check_growth(&home.reader(), &NativeSessionId::new(SESSION));
    assert_eq!(
        outline(&home.read(Some("a2"))),
        [
            "output notes.txt @r1",
            "done toolu_1 Completed @r1",
            "text Found notes.txt. @a3",
            "turn_finished completed @a3",
        ]
    );
}

#[test]
fn a_queued_prompt_after_a_trailing_max_tokens_block_stays_in_the_turn() {
    let home = Home::new();
    let call =
        json!({"type": "tool_use", "id": "toolu_1", "name": "Bash", "input": {"command": "ls"}});
    let trailing = json!({"type": "text", "text": "Waiting."});
    home.session(
        SESSION,
        &[
            prompt("u1", 0, "Check"),
            assistant("a1", 1, "msg_1", "max_tokens", call),
            assistant("a2", 2, "msg_1", "max_tokens", trailing),
            queued("q1", "sent-1", 3, "Also check hidden files"),
            tool_result("r1", 4, "toolu_1", "notes.txt"),
            text("a3", 5, "msg_2", "Found notes.txt."),
        ],
    );
    assert_eq!(
        outline(&home.read(None)),
        [
            "turn_started @u1",
            "user Check @u1",
            "call toolu_1 @a1",
            "text Waiting. @a2",
            "user Also check hidden files @sent-1",
            "output notes.txt @r1",
            "done toolu_1 Completed @r1",
            "text Found notes.txt. @a3",
            "turn_finished completed @a3",
        ]
    );
}

#[test]
fn a_notification_after_a_trailing_max_tokens_block_keeps_the_turn_open() {
    let home = Home::new();
    let call =
        json!({"type": "tool_use", "id": "toolu_1", "name": "Bash", "input": {"command": "ls"}});
    let trailing = json!({"type": "text", "text": "Waiting."});
    let mut notification = prompt(
        "n1",
        3,
        "<task-notification>\n<task-id>other</task-id>\n<status>completed</status>\n</task-notification>",
    );
    notification["origin"] = json!({"kind": "task-notification"});
    home.session(
        SESSION,
        &[
            prompt("u1", 0, "Check"),
            assistant("a1", 1, "msg_1", "max_tokens", call),
            assistant("a2", 2, "msg_1", "max_tokens", trailing),
            notification,
            tool_result("r1", 4, "toolu_1", "notes.txt"),
            text("a3", 5, "msg_2", "Found notes.txt."),
        ],
    );
    assert_eq!(
        outline(&home.read(None)),
        [
            "turn_started @u1",
            "user Check @u1",
            "call toolu_1 @a1",
            "text Waiting. @a2",
            "output notes.txt @r1",
            "done toolu_1 Completed @r1",
            "text Found notes.txt. @a3",
            "turn_finished completed @a3",
        ]
    );
}

#[test]
fn a_crash_after_a_trailing_max_tokens_block_fails_the_open_call_and_interrupts_the_turn() {
    let home = Home::new();
    let call =
        json!({"type": "tool_use", "id": "toolu_1", "name": "Bash", "input": {"command": "ls"}});
    let trailing = json!({"type": "text", "text": "Waiting."});
    home.session(
        SESSION,
        &[
            prompt("u1", 0, "Check"),
            assistant("a1", 1, "msg_1", "max_tokens", call),
            assistant("a2", 2, "msg_1", "max_tokens", trailing),
            prompt("u2", 5, "Try again"),
        ],
    );
    assert_eq!(
        outline(&home.read(None)),
        [
            "turn_started @u1",
            "user Check @u1",
            "call toolu_1 @a1",
            "text Waiting. @a2",
            "done toolu_1 Failed @u2",
            "turn_finished interrupted @u2",
            "turn_started @u2",
            "user Try again @u2",
        ]
    );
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
