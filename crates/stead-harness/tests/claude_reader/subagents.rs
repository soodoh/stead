//! How a conversation tells of the Subagents it started: that they ran, again too, and how they
//! ended.

use serde_json::{Value, json};
use stead_harness::event::{EventKind, NativeSessionId, SubagentOutcome};
use stead_harness::reader::{SessionEvent, SessionReader};

use crate::home::{
    Home, REJECTED, SESSION, agent_result, agent_session, failed_result, interrupted_result,
    launched, meta, notifying, outline, over_sdk, prompt, queued, queued_notification,
    subagent_record, text, tool_result, tool_use,
};
use crate::session_checks::{check_growth, check_home};

/// The metadata of the Subagent that `call` started.
fn started_by(call: &str) -> Value {
    json!({"toolUseId": call, "agentType": "general-purpose", "description": "One"})
}

/// A home with one session and the Subagents `agents`, each by id with the call that started it.
fn with_agents(records: &[Value], agents: &[(&str, &str)]) -> Home {
    let home = Home::new();
    home.session(SESSION, records);
    for (agent, call) in agents {
        let task = subagent_record(agent, prompt(&format!("{agent}-1"), 2, "Look"));
        home.subagent(None, agent, &started_by(call), &[task]);
    }
    check_home(&home.reader());
    check_growth(&home.reader(), &NativeSessionId::new(SESSION));
    home
}

/// What the events tell of Subagents starting and ending.
fn told(events: &[SessionEvent]) -> Vec<String> {
    let lines = outline(events).into_iter();
    lines
        .filter(|line| line.contains("spawned ") || line.contains("ended "))
        .collect()
}

/// The outcome and result of each Subagent that ended.
fn endings(events: Vec<SessionEvent>) -> Vec<(SubagentOutcome, Option<String>)> {
    let kinds = events.into_iter().map(|event| event.event.kind);
    kinds
        .filter_map(|kind| match kind {
            EventKind::SubagentFinished {
                outcome, result, ..
            } => Some((outcome, result)),
            _ => None,
        })
        .collect()
}

fn completed(result: &str) -> (SubagentOutcome, Option<String>) {
    (SubagentOutcome::Completed, Some(result.to_owned()))
}

/// A notification as Claude Code 2.1.353 writes it. The one of a Subagent that went on with a
/// message that waited for it has no `call`.
fn note(task: &str, call: Option<&str>, status: &str, result: &str) -> String {
    let call = call.map_or(String::new(), |call| {
        format!("<tool-use-id>{call}</tool-use-id>\n")
    });
    format!(
        "<task-notification>\n<task-id>{task}</task-id>\n{call}<output-file>/tmp/{task}.output</output-file>\n<status>{status}</status>\n<summary>Agent \"One\" finished</summary>\n<note>It fires each time.</note>\n<result>{result}</result>\n<usage><tool_uses>0</tool_uses></usage>\n</task-notification>"
    )
}

/// The result of a `SendMessage` call that set the Subagent `agent` to work again.
fn resumed(uuid: &str, second: u32, call: &str, agent: &str) -> Value {
    let answer = json!({"success": true, "message": "Resuming agent", "resumedAgentId": agent});
    let mut record = tool_result(uuid, second, call, &answer.to_string());
    record["toolUseResult"] = answer;
    record
}

fn send_message(uuid: &str, second: u32, call: &str, agent: &str, message: &str) -> Value {
    let input = json!({"to": agent, "message": message, "summary": "Go on"});
    tool_use(uuid, second, call, "SendMessage", input)
}

/// The framed output of a Subagent's call, whose report is `report`.
fn handed_back(report: &str) -> String {
    let report: String = report.lines().map(|line| format!("  {line}\n")).collect();
    format!(
        "  <tools-used-before-summary>Read</tools-used-before-summary>\n  \n[Subagent hand-back] The text below is the final report of a subagent. The report follows:\n{report}agentId: abc\n<usage>tool_uses: 1</usage>"
    )
}

#[test]
fn the_result_of_a_subagent_is_its_report_without_what_claude_puts_around_it() {
    let input = json!({"description": "One"});
    for report in [
        "49",
        "**49**\n\n  Numbers added: 12\n[Subagent hand-back] is quoted",
    ] {
        let records = [
            tool_use("a1", 1, "toolu_1", "Agent", input.clone()),
            tool_result("r1", 5, "toolu_1", &handed_back(report)),
        ];
        let home = with_agents(&records, &[("abc", "toolu_1")]);
        assert_eq!(endings(home.read(None)), [completed(report)]);
    }
}

#[test]
fn a_subagent_has_the_type_that_claude_chose_when_its_call_names_none() {
    let records = [tool_use("a1", 1, "toolu_1", "Agent", json!({}))];
    let events = with_agents(&records, &[("abc", "toolu_1")]).read(None);
    let types: Vec<_> = events
        .iter()
        .filter_map(|event| match &event.event.kind {
            EventKind::SubagentStarted { agent_type, .. } => agent_type.as_deref(),
            _ => None,
        })
        .collect();
    assert_eq!(types, ["general-purpose"]);
}

#[test]
fn a_subagent_that_the_user_stopped_is_stopped_and_its_turn_goes_on() {
    let interrupted = "[Request interrupted by user for tool use]";
    let records = [
        prompt("u1", 0, "Go"),
        tool_use("a1", 1, "toolu_1", "Agent", json!({"description": "One"})),
        failed_result("r1", 5, "toolu_1", interrupted),
        text("a2", 6, "msg_2", "You stopped it."),
    ];
    let events = with_agents(&records, &[("abc", "toolu_1")]).read(None);
    assert_eq!(
        outline(&events)[3..],
        [
            "spawned toolu_1 @a1".to_owned(),
            format!("output {interrupted} @r1"),
            "done toolu_1 Failed @r1".to_owned(),
            "ended toolu_1 stopped @r1".to_owned(),
            "text You stopped it. @a2".to_owned(),
            "turn_finished completed @a2".to_owned(),
        ]
    );
    assert_eq!(endings(events), [(SubagentOutcome::Stopped, None)]);
}

#[test]
fn an_interrupt_stops_every_subagent_that_the_turn_waits_for() {
    for interrupt in [
        "[Request interrupted by user]",
        "[Request interrupted by user for tool use]",
    ] {
        let one = [
            prompt("u1", 0, "Go"),
            tool_use("a1", 1, "toolu_1", "Agent", json!({})),
            interrupted_result("r1", 5, "toolu_1"),
            prompt("i1", 6, interrupt),
        ];
        let events = with_agents(&one, &[("abc", "toolu_1")]).read(None);
        assert_eq!(
            outline(&events).last().unwrap(),
            "turn_finished interrupted @i1"
        );
        assert_eq!(endings(events), [(SubagentOutcome::Stopped, None)]);

        let two = [
            prompt("u1", 0, "Go"),
            tool_use("a1", 1, "toolu_1", "Agent", json!({})),
            tool_use("a2", 2, "toolu_2", "Agent", json!({})),
            interrupted_result("r1", 5, "toolu_1"),
            interrupted_result("r2", 6, "toolu_2"),
            prompt("i1", 7, interrupt),
        ];
        // A Fork has none of the Subagents' files.
        assert_eq!(told(&with_agents(&two, &[]).read(None)).len(), 4);
        let home = with_agents(&two, &[("abc", "toolu_1"), ("def", "toolu_2")]);
        assert_eq!(
            told(&home.read(Some("a2"))),
            ["ended toolu_1 stopped @r1", "ended toolu_2 stopped @r2"]
        );
        let stopped = (SubagentOutcome::Stopped, None);
        assert_eq!(endings(home.read(None)), [stopped.clone(), stopped]);
    }
}

#[test]
fn a_subagent_that_failed_has_an_error_and_no_result() {
    let error = "Agent terminated early due to an API error: Overloaded";
    let records = [
        tool_use("a1", 1, "toolu_1", "Agent", json!({})),
        failed_result("r1", 5, "toolu_1", error),
    ];
    let failed = SubagentOutcome::Failed {
        error: error.to_owned(),
    };
    let home = with_agents(&records, &[("abc", "toolu_1")]);
    assert_eq!(endings(home.read(None)), [(failed.clone(), None)]);
    // A Fork has none of the Subagents' files.
    let fork = with_agents(&records, &[]);
    assert_eq!(endings(fork.read(None)), [(failed, None)]);
}

#[test]
fn a_call_that_failed_before_its_subagent_ran_started_none() {
    for result in [
        failed_result("r1", 5, "toolu_1", REJECTED),
        failed_result("r1", 5, "toolu_1", "Agent type 'nope' not found."),
        failed_result(
            "r1",
            5,
            "toolu_1",
            "<tool_use_error>InputValidationError: Agent failed</tool_use_error>",
        ),
    ] {
        let records = [tool_use("a1", 1, "toolu_1", "Agent", json!({})), result];
        let events = with_agents(&records, &[]).read(None);
        assert_eq!(told(&events), Vec::<String>::new());
        assert!(outline(&events).contains(&"done toolu_1 Failed @r1".to_owned()));
    }
}

#[test]
fn a_subagent_without_metadata_is_not_linked_to_its_call() {
    let records = [
        tool_use("a1", 1, "toolu_1", "Agent", json!({})),
        agent_result("r1", 5, "toolu_1", "abc"),
    ];
    let home = Home::new();
    home.session(SESSION, &records);
    let own = [subagent_record("abc", text("s1", 2, "msg_s", "Looking"))];
    home.subagent(None, "abc", &json!(null), &own);
    check_home(&home.reader());
    assert_eq!(
        told(&home.read(None)),
        ["spawned toolu_1 @a1", "ended toolu_1 completed @r1"]
    );
    assert_eq!(
        outline(&home.read_of(&agent_session("abc"), None)),
        ["[agent-abc] text Looking @s1"]
    );
    let sessions = home.reader().discover().unwrap();
    let link = sessions[1].parent.as_ref().unwrap();
    assert_eq!(link.session_id.as_str(), SESSION);
    assert_eq!(link.subagent, None);
}

/// Two Subagents and a command go to the background in one Turn, and then `records` follow.
fn in_background(records: Vec<Value>) -> Home {
    let mut session = vec![
        prompt("u1", 0, "Go"),
        tool_use("a1", 1, "toolu_1", "Agent", json!({"description": "One"})),
        launched("r1", 2, "toolu_1", "abc"),
        tool_use("a2", 3, "toolu_2", "Agent", json!({"description": "Two"})),
        launched("r2", 4, "toolu_2", "def"),
        text("a3", 5, "msg_3", "Started."),
    ];
    session.extend(records);
    with_agents(&session, &[("abc", "toolu_1"), ("def", "toolu_2")])
}

fn read_after_background_work(records: Vec<Value>) -> Vec<String> {
    outline(&in_background(records).read(Some("a3")))
}

#[test]
fn notifications_that_share_a_record_each_end_their_subagent() {
    let command = "<task-notification>\n<task-id>b0123</task-id>\n<tool-use-id>toolu_9</tool-use-id>\n<status>completed</status>\n<summary>Background command \"ls\" completed</summary>\n</task-notification>\nRead the output file to retrieve the result: /tmp/b0123.output";
    let notes = [
        note("abc", Some("toolu_1"), "completed", "Good"),
        command.to_owned(),
        note("def", Some("toolu_2"), "killed", "Half"),
    ];
    let joined = notes.join("\n");
    let mut in_blocks = prompt("n1", 6, "");
    let blocks = notes.map(|text| json!({"type": "text", "text": text}));
    in_blocks["message"]["content"] = json!(blocks);
    for record in [
        notifying(prompt("n1", 6, &joined)),
        notifying(in_blocks),
        queued_notification("n1", 6, &joined),
    ] {
        let home = in_background(vec![record]);
        assert_eq!(
            outline(&home.read(Some("a3"))),
            ["ended toolu_1 completed @n1", "ended toolu_2 stopped @n1"]
        );
        let stopped = (SubagentOutcome::Stopped, None);
        assert_eq!(endings(home.read(None)), [completed("Good"), stopped]);
    }
}

/// What Claude Code 2.1.346 and 2.1.347 tell Claude when the user stops the only Subagent.
const STOPPED_ONE: &str = "Background agent \"One\" was stopped by the user.";

#[test]
fn a_notification_the_user_quotes_stays_in_their_message() {
    let note = note("abc", Some("toolu_1"), "completed", "Good");
    for text in [
        format!("What is this?\n{note}"),
        format!("{note}\nWhat is this?"),
        note.clone(),
        STOPPED_ONE.to_owned(),
    ] {
        let mut typed = prompt("u2", 6, &text);
        typed["origin"] = json!({"kind": "human"});
        // Claude Code names no origin for what comes over the SDK or while it is working.
        for message in [
            prompt("u2", 6, &text),
            typed,
            over_sdk(prompt("u2", 6, &text)),
            queued("x1", "u2", 6, &text),
        ] {
            assert_eq!(
                read_after_background_work(vec![message.clone()]),
                ["turn_started @u2".to_owned(), format!("user {text} @u2")],
                "{message}"
            );
        }
    }
}

#[test]
fn stopping_every_subagent_ends_those_that_the_note_names() {
    let both = ["ended toolu_1 stopped @n1", "ended toolu_2 stopped @n1"];
    for (text, ended) in [
        (STOPPED_ONE, &both[..1]),
        (
            "2 background agents were stopped by the user: \"One\", \"Two\".",
            &both[..],
        ),
        // What newer versions can write too.
        (
            "1 background agent was interrupted by the user and parked: \"One\". Progress is preserved; resume an agent by sending it a message.",
            &both[..1],
        ),
        (
            "2 background agents were interrupted by the user and parked: \"One\", \"Two\". Progress is preserved; resume an agent by sending it a message.",
            &both[..],
        ),
    ] {
        for record in [
            notifying(prompt("n1", 6, text)),
            queued_notification("n1", 6, text),
        ] {
            assert_eq!(read_after_background_work(vec![record]), ended, "{text}");
        }
    }
}

#[test]
fn a_subagent_that_was_not_stopped_with_the_others_ends_with_its_own_notification() {
    // It had finished by itself, but Claude is told after the user stopped the others.
    let note = note("def", Some("toolu_2"), "completed", "Good");
    assert_eq!(
        read_after_background_work(vec![
            notifying(prompt("n1", 6, STOPPED_ONE)),
            notifying(prompt("n2", 7, &note)),
        ]),
        ["ended toolu_1 stopped @n1", "ended toolu_2 completed @n2"]
    );
}

#[test]
fn what_a_notification_tells_is_what_the_subagent_wrote() {
    let answer =
        "Use Vec<String> && return, not &lt;b&gt; or <task-notification>x</task-notification>";
    let escaped = "Use Vec&lt;String&gt; &amp;&amp; return, not &amp;lt;b&amp;gt; or &lt;task-notification&gt;x&lt;/task-notification&gt;";
    let good = note("abc", Some("toolu_1"), "completed", escaped);
    let bad = note("def", Some("toolu_2"), "failed", "").replace(
        "Agent \"One\" finished",
        &format!("Agent \"Two\" failed: {escaped}"),
    );
    let failed = SubagentOutcome::Failed {
        error: answer.to_owned(),
    };
    for records in [
        vec![
            notifying(prompt("n1", 6, &good)),
            notifying(prompt("n2", 7, &bad)),
        ],
        vec![
            queued_notification("n1", 6, &good),
            queued_notification("n2", 7, &bad),
        ],
    ] {
        assert_eq!(
            endings(in_background(records).read(None)),
            [completed(answer), (failed.clone(), None)]
        );
    }
}

#[test]
fn an_attachment_that_tells_how_a_subagent_ended_ends_it() {
    let status = |uuid: &str, second, task: &str, status: &str| {
        let mut record = queued(uuid, "", second, "");
        record["attachment"] = json!({"type": "task_status", "taskId": task, "status": status});
        record
    };
    assert_eq!(
        read_after_background_work(vec![
            status("s1", 6, "def", "running"),
            status("s2", 7, "b0123", "completed"),
            status("s3", 8, "def", "killed"),
            status("s4", 9, "abc", "failed"),
        ]),
        ["ended toolu_2 stopped @s3", "ended toolu_1 failed @s4"]
    );
}

/// The answer to a `TaskStop` call that stopped `task`.
fn stopped_task(uuid: &str, second: u32, call: &str, task: &str) -> Value {
    let answer = json!({"message": "Successfully stopped task", "task_id": task});
    let mut record = tool_result(uuid, second, call, &answer.to_string());
    record["toolUseResult"] = answer;
    record
}

#[test]
fn what_claude_stops_itself_has_stopped() {
    let stop = |uuid: &str, second, call: &str, task: &str| {
        tool_use(uuid, second, call, "TaskStop", json!({"task_id": task}))
    };
    let killed = note("abc", Some("toolu_1"), "killed", "");
    assert_eq!(
        told(
            &in_background(vec![
                stop("a4", 6, "toolu_3", "abc"),
                stopped_task("r3", 7, "toolu_3", "abc"),
                // The process can end before Claude is told.
                notifying(prompt("n1", 8, &killed)),
                stop("a5", 9, "toolu_4", "def"),
                failed_result("r4", 10, "toolu_4", "No task found with ID: def"),
            ])
            .read(Some("a3"))
        ),
        ["ended toolu_1 stopped @r3"]
    );

    // A Workflow's agents end with it, and no notification tells that.
    let home = Home::new();
    let mut started = tool_result("r1", 2, "toolu_wf", "Running");
    started["toolUseResult"] =
        json!({"status": "async_launched", "runId": "wf_1", "taskId": "w01"});
    home.session(
        SESSION,
        &[
            tool_use("a1", 1, "toolu_wf", "Workflow", json!({})),
            started,
            stop("a2", 9, "toolu_1", "w01"),
            stopped_task("r2", 10, "toolu_1", "w01"),
        ],
    );
    let task = [subagent_record("w1", prompt("s1", 3, "Scout"))];
    home.subagent(Some("wf_1"), "w1", &json!({}), &task);
    check_home(&home.reader());
    check_growth(&home.reader(), &NativeSessionId::new(SESSION));
    assert_eq!(
        told(&home.read(None)),
        ["spawned agent-w1 @s1", "ended agent-w1 stopped @r2"]
    );
}

#[test]
fn a_call_that_was_stopped_with_the_subagent_that_made_it_has_stopped() {
    let output = "[Tool call not completed: your task was stopped. The call may have run in part or in full.]";
    let records = [
        tool_use("s1", 2, "toolu_2", "Agent", json!({"description": "One"})),
        failed_result("s2", 5, "toolu_2", output),
    ];
    let events = nested(&records, &[]).read_of(&agent_session("abc"), None);
    assert_eq!(endings(events), [(SubagentOutcome::Stopped, None)]);
    // Also in a Fork, which has none of the Subagents' files.
    let fork = with_agents(&records, &[]).read(None);
    assert_eq!(endings(fork), [(SubagentOutcome::Stopped, None)]);
}

/// Checks that the events tell that `toolu_1` started again with the call `call` and `message`.
fn assert_started_again(events: &[SessionEvent], call: &str, message: &str) {
    let started = events.iter().find_map(|event| match &event.event.kind {
        kind @ EventKind::SubagentStarted {
            call_id: Some(id), ..
        } if id.as_str() == call => Some(serde_json::to_value(kind).unwrap()),
        _ => None,
    });
    let expected = json!({
        "type": "subagent_started",
        "subagent": "toolu_1",
        "call_id": call,
        "description": "One",
        "agent_type": "general-purpose",
        "prompt": message,
    });
    assert_eq!(started, Some(expected));
}

#[test]
fn a_subagent_that_claude_sends_a_message_after_it_ended_starts_again() {
    let input = json!({"description": "One", "subagent_type": "general-purpose"});
    let first_ends = [
        (agent_result("r1", 5, "toolu_1", "abc"), "completed"),
        (interrupted_result("r1", 5, "toolu_1"), "stopped"),
        (
            failed_result("r1", 5, "toolu_1", "Agent terminated early"),
            "failed",
        ),
    ];
    for (first_end, how) in first_ends {
        let answer = |uuid: &str, second, call: &str, result: &str, while_working| {
            let text = note("abc", Some(call), "completed", result);
            if while_working {
                queued_notification(uuid, second, &text)
            } else {
                notifying(prompt(uuid, second, &text))
            }
        };
        let records = [
            prompt("u1", 0, "Go"),
            tool_use("a1", 1, "toolu_1", "Agent", input.clone()),
            first_end,
            send_message("a2", 6, "toolu_2", "abc", "Say heron"),
            resumed("r2", 7, "toolu_2", "abc"),
            answer("n1", 8, "toolu_2", "heron", true),
            send_message("a3", 9, "toolu_3", "abc", "Say egret"),
            resumed("r3", 10, "toolu_3", "abc"),
            text("a4", 11, "msg_4", "Waiting."),
            answer("n2", 12, "toolu_3", "egret", false),
        ];
        let home = with_agents(&records, &[("abc", "toolu_1")]);
        let events = home.read(None);
        let ended = [
            "ended toolu_1 completed @n1",
            "spawned toolu_1 @r3",
            "ended toolu_1 completed @n2",
        ];
        let lines = told(&events);
        assert_eq!(
            lines[..3],
            [
                "spawned toolu_1 @a1".to_owned(),
                format!("ended toolu_1 {how} @r1"),
                "spawned toolu_1 @r2".to_owned(),
            ]
        );
        assert_eq!(lines[3..], ended);
        assert_started_again(&events, "toolu_2", "Say heron");
        assert_started_again(&events, "toolu_3", "Say egret");
        // From between the resume and its end.
        assert_eq!(told(&home.read(Some("r2"))), ended);
        assert_eq!(told(&home.read(Some("r3"))), ended[2..]);
        assert_eq!(
            endings(events)[1..],
            [completed("heron"), completed("egret")]
        );
    }
}

#[test]
fn a_subagent_that_starts_again_in_a_fork_is_known_by_its_first_call() {
    // A Fork has none of the Subagents' files, so only the result of the call names it.
    let input = json!({"description": "One", "subagent_type": "general-purpose"});
    let ended = note("abc", Some("toolu_2"), "completed", "heron");
    let mut records = vec![
        tool_use("a1", 1, "toolu_1", "Agent", input),
        agent_result("r1", 5, "toolu_1", "abc"),
        send_message("a2", 6, "toolu_2", "abc", "Say heron"),
        resumed("r2", 7, "toolu_2", "abc"),
        notifying(prompt("n1", 8, &ended)),
    ];
    let home = with_agents(&records, &[]);
    assert_started_again(&home.read(None), "toolu_2", "Say heron");
    assert_eq!(
        told(&home.read(Some("r2"))),
        ["ended toolu_1 completed @n1"]
    );
    // Nothing names the first call when it failed.
    records[1] = failed_result("r1", 5, "toolu_1", "Agent terminated early");
    let home = with_agents(&records, &[]);
    assert_eq!(
        told(&home.read(Some("r1"))),
        ["spawned toolu_2 @r2", "ended toolu_2 completed @n1"]
    );
}

#[test]
fn a_message_to_a_subagent_that_still_works_starts_nothing() {
    let answer = json!({"success": true, "message": "Message queued", "pin": {"id": "abc"}});
    let mut waits = tool_result("r3", 7, "toolu_3", &answer.to_string());
    waits["toolUseResult"] = answer;
    let mut records = vec![send_message("a4", 6, "toolu_3", "abc", "Hurry"), waits];
    assert_eq!(
        told(&in_background(records.clone()).read(Some("a3"))),
        Vec::<String>::new()
    );
    // A failed SendMessage also starts nothing, even if its output quotes JSON.
    let mut failed = records.clone();
    failed.push(send_message("a5", 7, "toolu_4", "abc", "Again"));
    failed.push(failed_result(
        "r4",
        7,
        "toolu_4",
        r#"{"resumedAgentId":"abc"}"#,
    ));
    assert_eq!(
        told(&in_background(failed).read(Some("a3"))),
        Vec::<String>::new()
    );
    let first = note("abc", Some("toolu_1"), "completed", "First");
    records.push(notifying(prompt("n1", 8, &first)));
    assert_eq!(
        told(&in_background(records.clone()).read(Some("a3"))),
        ["ended toolu_1 completed @n1"]
    );
    // It ended before it took the message, which then set it to work again.
    let second = note("abc", None, "completed", "Second");
    records.push(notifying(prompt("n2", 9, &second)));
    let home = in_background(records);
    assert_eq!(
        told(&home.read(Some("n1"))),
        ["spawned toolu_1 @n2", "ended toolu_1 completed @n2"]
    );
    assert_eq!(
        endings(home.read(None)),
        [completed("First"), completed("Second")]
    );
}

#[test]
fn a_notification_from_before_a_subagent_started_again_does_not_end_it() {
    let first = note("abc", Some("toolu_1"), "completed", "First");
    let second = note("abc", Some("toolu_3"), "completed", "Second");
    let home = in_background(vec![
        send_message("a4", 6, "toolu_3", "abc", "Again"),
        resumed("r3", 7, "toolu_3", "abc"),
        queued_notification("n1", 8, &first),
        queued_notification("n2", 9, &second),
    ]);
    assert_eq!(
        told(&home.read(None)),
        [
            "spawned toolu_1 @a1",
            "spawned toolu_2 @a2",
            "ended toolu_1 completed @r3",
            "spawned toolu_1 @r3",
            "ended toolu_1 completed @n2",
        ]
    );
    assert_eq!(
        told(&home.read(Some("a3"))),
        [
            "ended toolu_1 completed @r3",
            "spawned toolu_1 @r3",
            "ended toolu_1 completed @n2",
        ]
    );
    assert_eq!(
        told(&home.read(Some("r3"))),
        ["ended toolu_1 completed @n2"]
    );
    assert_eq!(
        told(&home.read(Some("n1"))),
        ["ended toolu_1 completed @n2"]
    );
    assert_eq!(
        endings(home.read(None)),
        [completed("First"), completed("Second")]
    );
    assert_eq!(endings(home.read(Some("r3"))), [completed("Second")]);
}

#[test]
fn an_early_resume_keeps_a_failed_first_run_and_defaults_without_a_notification() {
    let failed_note = note("abc", Some("toolu_1"), "failed", "ignored")
        .replace("Agent \"One\" finished", "Agent \"One\" failed: Overloaded");
    let second = note("abc", Some("toolu_3"), "completed", "Second");
    let home = in_background(vec![
        send_message("a4", 6, "toolu_3", "abc", "Retry"),
        resumed("r3", 7, "toolu_3", "abc"),
        queued_notification("n1", 8, &failed_note),
        queued_notification("n2", 9, &second),
    ]);
    assert_eq!(
        told(&home.read(Some("a3"))),
        [
            "ended toolu_1 failed @r3",
            "spawned toolu_1 @r3",
            "ended toolu_1 completed @n2",
        ]
    );
    assert_eq!(
        endings(home.read(None)),
        [
            (
                SubagentOutcome::Failed {
                    error: "Overloaded".to_owned(),
                },
                None,
            ),
            completed("Second"),
        ]
    );

    // Without a real notification (a user-quoted one does not count), the first run completes
    // without a result.
    let quoted = note("abc", Some("toolu_1"), "completed", "Quoted");
    let home = in_background(vec![
        send_message("a4", 6, "toolu_3", "abc", "Again"),
        resumed("r3", 7, "toolu_3", "abc"),
        prompt("u2", 8, &quoted),
        queued_notification("n2", 9, &second),
    ]);
    assert_eq!(
        told(&home.read(None)),
        [
            "spawned toolu_1 @a1",
            "spawned toolu_2 @a2",
            "ended toolu_1 completed @r3",
            "spawned toolu_1 @r3",
            "ended toolu_1 completed @n2",
        ]
    );
    assert_eq!(
        told(&home.read(Some("a3"))),
        [
            "ended toolu_1 completed @r3",
            "spawned toolu_1 @r3",
            "ended toolu_1 completed @n2",
        ]
    );
    assert_eq!(
        endings(home.read(None)),
        [(SubagentOutcome::Completed, None), completed("Second")]
    );
}

/// A session whose Subagent `abc` has done `records`, and started `deep` with the call `toolu_2`.
/// `later` follows the call that started `abc`.
fn nested(records: &[Value], later: &[Value]) -> Home {
    let home = Home::new();
    let input = json!({"description": "One"});
    let mut main = vec![
        prompt("u1", 0, "Go"),
        tool_use("a1", 1, "toolu_1", "Agent", input),
    ];
    main.extend_from_slice(later);
    home.session(SESSION, &main);
    let own = |agent: &str, record: &Value| subagent_record(agent, record.clone());
    let records: Vec<Value> = records.iter().map(|record| own("abc", record)).collect();
    home.subagent(None, "abc", &started_by("toolu_1"), &records);
    let mut meta = started_by("toolu_2");
    (meta["parentAgentId"], meta["spawnDepth"]) = (json!("abc"), json!(2));
    let task = own("deep", &prompt("d1", 3, "Look deeper"));
    home.subagent(None, "deep", &meta, &[task]);
    check_home(&home.reader());
    for session in home.reader().discover().unwrap() {
        check_growth(&home.reader(), &session.session_id);
    }
    home
}

/// Claude Code stores the results of a Subagent's own calls without their outcome.
fn launched_by_subagent(uuid: &str, second: u32, call: &str, agent: &str) -> Value {
    let output = format!("Async agent launched successfully. (Internal.)\nagentId: {agent}");
    tool_result(uuid, second, call, &output)
}

#[test]
fn a_subagents_own_subagent_in_the_background_ends_with_its_notification() {
    let start = [
        tool_use("s1", 2, "toolu_2", "Agent", json!({"description": "One"})),
        launched_by_subagent("s2", 3, "toolu_2", "deep"),
    ];
    let session = agent_session("abc");
    let running = nested(&start, &[]);
    assert_eq!(
        told(&running.read_of(&session, None)),
        ["[toolu_1] spawned toolu_2 @s1"]
    );

    // It ends while the one that started it still works.
    let ended = note("deep", Some("toolu_2"), "completed", "Found");
    let mut records = start.to_vec();
    records.push(queued_notification("s3", 5, &ended));
    let home = nested(&records, &[]);
    assert_eq!(
        told(&home.read_of(&session, Some("s2"))),
        ["[toolu_1] ended toolu_2 completed @s3"]
    );

    // Claude Code tells the session when the one that started it has ended.
    let later = [
        agent_result("r1", 4, "toolu_1", "abc"),
        text("a2", 5, "msg_2", "Done."),
        meta("m1", 9, "<system-reminder>x</system-reminder>"),
        notifying(prompt("n1", 9, &ended)),
    ];
    let home = nested(&start, &later);
    let events = home.read_of(&session, Some("s2"));
    assert_eq!(outline(&events), ["[toolu_1] ended toolu_2 completed @n1"]);
    assert_eq!(home.read_of(&session, Some("n1")), []);
    assert_eq!(endings(events), [completed("Found")]);
    assert_eq!(
        told(&home.read(None)),
        ["spawned toolu_1 @a1", "ended toolu_1 completed @r1"]
    );
}

#[test]
fn a_subagent_can_send_its_own_subagent_a_message_after_it_ended() {
    // Without the outcome, only the text of the result names the Subagent.
    let answer = json!({"success": true, "resumedAgentId": "deep"}).to_string();
    let ended = note("deep", Some("toolu_3"), "completed", "heron");
    let records = [
        tool_use("s1", 2, "toolu_2", "Agent", json!({"description": "One"})),
        tool_result("s2", 3, "toolu_2", &handed_back("49")),
        send_message("s3", 4, "toolu_3", "deep", "Say heron"),
        tool_result("s4", 5, "toolu_3", &answer),
        queued_notification("s5", 6, &ended),
    ];
    let home = nested(&records, &[]);
    let events = home.read_of(&agent_session("abc"), None);
    assert_eq!(
        told(&events),
        [
            "[toolu_1] spawned toolu_2 @s1",
            "[toolu_1] ended toolu_2 completed @s2",
            "[toolu_1] spawned toolu_2 @s4",
            "[toolu_1] ended toolu_2 completed @s5",
        ]
    );
    assert_eq!(endings(events), [completed("49"), completed("heron")]);
}

#[test]
fn a_subagent_can_resume_its_own_subagent_before_the_first_notification() {
    // Without the outcome, only the text of the result names the Subagent.
    let answer = json!({"success": true, "resumedAgentId": "deep"}).to_string();
    let first = note("deep", Some("toolu_2"), "completed", "First");
    let second = note("deep", Some("toolu_3"), "completed", "Second");
    let start = [
        tool_use("s1", 2, "toolu_2", "Agent", json!({"description": "One"})),
        launched_by_subagent("s2", 3, "toolu_2", "deep"),
        send_message("s3", 4, "toolu_3", "deep", "Again"),
        tool_result("s4", 5, "toolu_3", &answer),
    ];

    // Both notifications in the parent Subagent's own transcript.
    let mut own = start.to_vec();
    own.push(queued_notification("s5", 6, &first));
    own.push(queued_notification("s6", 7, &second));
    let home = nested(&own, &[]);
    let session = agent_session("abc");
    let events = home.read_of(&session, None);
    assert_eq!(
        told(&events),
        [
            "[toolu_1] spawned toolu_2 @s1",
            "[toolu_1] ended toolu_2 completed @s4",
            "[toolu_1] spawned toolu_2 @s4",
            "[toolu_1] ended toolu_2 completed @s6",
        ]
    );
    assert_eq!(endings(events), [completed("First"), completed("Second")]);
    assert_eq!(
        told(&home.read_of(&session, Some("s4"))),
        ["[toolu_1] ended toolu_2 completed @s6"]
    );

    // Late notifications delivered to the root session's transcript after `abc` ended.
    let later = [
        agent_result("r1", 6, "toolu_1", "abc"),
        notifying(prompt("n1", 7, &first)),
        notifying(prompt("n2", 8, &second)),
    ];
    let home = nested(&start, &later);
    let events = home.read_of(&session, None);
    assert_eq!(
        told(&events),
        [
            "[toolu_1] spawned toolu_2 @s1",
            "[toolu_1] ended toolu_2 completed @s4",
            "[toolu_1] spawned toolu_2 @s4",
            "[toolu_1] ended toolu_2 completed @n2",
        ]
    );
    assert_eq!(endings(events), [completed("First"), completed("Second")]);
    assert_eq!(
        told(&home.read_of(&session, Some("s4"))),
        ["[toolu_1] ended toolu_2 completed @n2"]
    );
}
