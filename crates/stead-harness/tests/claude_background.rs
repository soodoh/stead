//! Public-seam tests for Claude's Background work: what runs, stopping it, and what it has to do
//! with why a Turn starts.
//!
//! The wire lines are trimmed copies of what `claude -p` 2.1.348 writes.

#[path = "common/claude.rs"]
mod common;

use common::{
    adapter, assistant, events, feed, init, initialize_response, no_background_work, ready, replay,
    restart, startup, success, tool_result, written,
};
use serde_json::{Value, json};
use stead_harness::adapter::Adapter;
use stead_harness::claude::ClaudeAdapter;
use stead_harness::command::{Command, CommandBody, CommandId, ContentBlock};
use stead_harness::event::{
    BackgroundWork, BackgroundWorkId, BackgroundWorkKind, BackgroundWorkReport, Event, EventKind,
    NoticeLevel, SubagentScope, TurnCause, TurnOutcome,
};
use stead_harness::request::{OptionId, RequestId};
use stead_harness::time::Timestamp;

const STARTED_AT: i64 = 1_798_148_772_373;

// --- Wire lines -----------------------------------------------------------------------------

/// An entry of a type that isn't ambient.
fn task(id: &str, task_type: &str) -> Value {
    json!({"task_id": id, "run_id": format!("run-{id}"), "task_type": task_type,
        "description": format!("do {id}"), "start_time": STARTED_AT})
}

fn command_task(id: &str) -> Value {
    task(id, "local_bash")
}

fn running(tasks: &[Value]) -> Value {
    json!({"type": "system", "subtype": "background_tasks_changed", "tasks": tasks})
}

fn task_started(id: &str, call_id: &str, task_type: &str) -> Value {
    json!({"type": "system", "subtype": "task_started", "task_id": id,
        "run_id": format!("run-{id}"), "tool_use_id": call_id, "description": format!("do {id}"),
        "is_backgrounded": true, "task_type": task_type})
}

fn task_ended(id: &str, status: &str) -> Value {
    json!({"type": "system", "subtype": "task_notification", "task_id": id,
        "run_id": format!("run-{id}"), "tool_use_id": format!("toolu_{id}"), "status": status,
        "summary": format!("Background command \"do {id}\" completed (exit code 0)")})
}

/// The `init` of a Turn that a message starts.
fn message_init() -> Value {
    let mut line = init();
    line["user_message_uuids"] = json!(["u-1"]);
    line
}

fn reply(text: &str) -> Value {
    assistant("msg_1", "a-1", json!({"type": "text", "text": text}))
}

/// The `result` of a Turn that the end of `id` started.
fn woken_result(id: &str) -> Value {
    let mut line = success();
    line["num_turns"] = json!(1);
    line["origin"] = json!({"kind": "task-notification", "producer": "session-task",
        "runId": format!("run-{id}")});
    line
}

/// The `result` that Claude sends for the end of `id` when it tells the model with another one.
fn empty_result(id: &str) -> Value {
    json!({"type": "result", "subtype": "success", "is_error": false, "num_turns": 0,
        "total_cost_usd": 0.0035318, "result": "", "usage": {"input_tokens": 0},
        "origin": {"kind": "task-notification", "producer": "session-task",
            "runId": format!("run-{id}")}})
}

/// Claude's note to the model about the end of `id`, which it adds to a Turn.
fn told_the_model(id: &str) -> Value {
    let note = format!("<task-notification>\n<task-id>{id}</task-id>\n</task-notification>");
    let mut line = replay("n-1", json!(note));
    line["origin"] = json!({"kind": "task-notification", "runId": format!("run-{id}")});
    line
}

// --- Events ---------------------------------------------------------------------------------

fn work(id: &str, kind: BackgroundWorkKind) -> BackgroundWork {
    BackgroundWork {
        id: BackgroundWorkId::new(id),
        kind,
        description: format!("do {id}"),
        started_at: Some(Timestamp::from_unix_millis(STARTED_AT)),
    }
}

fn command_work(id: &str) -> BackgroundWork {
    work(id, BackgroundWorkKind::Command)
}

fn reported(entries: Vec<BackgroundWork>) -> Event {
    Event::new(EventKind::BackgroundWorkChanged {
        report: BackgroundWorkReport::Reported { entries },
    })
}

/// What `lines` lead to.
fn after(adapter: &mut ClaudeAdapter, lines: &[Value]) -> Vec<Event> {
    feed(adapter, lines);
    events(adapter)
}

/// Why each Turn that `lines` start did.
fn causes(adapter: &mut ClaudeAdapter, lines: &[Value]) -> Vec<TurnCause> {
    let started = after(adapter, lines).into_iter();
    started
        .filter_map(|event| match event.kind {
            EventKind::TurnStarted { cause } => Some(cause),
            _ => None,
        })
        .collect()
}

fn finished(entries: Vec<BackgroundWork>) -> TurnCause {
    TurnCause::BackgroundWork { finished: entries }
}

/// An idle adapter with this Background work.
fn idle_with(tasks: &[Value]) -> ClaudeAdapter {
    let mut adapter = ready();
    feed(&mut adapter, &[running(tasks)]);
    adapter.drain_outputs();
    adapter
}

fn stop(adapter: &mut ClaudeAdapter, id: &str) {
    let body = CommandBody::StopBackgroundWork {
        work: BackgroundWorkId::new(id),
    };
    adapter.handle_command(Command::new(CommandId::new("cmd-1"), body));
}

/// Interrupts `adapter`, and returns Claude's answer to it.
fn interrupt(adapter: &mut ClaudeAdapter) -> Value {
    adapter.handle_command(Command::interrupt(CommandId::new("cmd-1")));
    let (_, request) = written(adapter);
    json!({"type": "control_response", "response": {"subtype": "success",
        "request_id": request["request_id"], "response": {"still_queued": []}}})
}

fn notice(level: NoticeLevel, text: &str) -> Event {
    let text = text.to_owned();
    Event::new(EventKind::Notice { level, text })
}

// --- What runs ------------------------------------------------------------------------------

#[test]
fn a_new_process_has_no_background_work() {
    let mut adapter = adapter();
    let [request, ..] = startup(&mut adapter);

    let events = after(
        &mut adapter,
        &[initialize_response(&request["request_id"]), init()],
    );

    let reports = events.iter().filter(|event| {
        matches!(
            event.kind,
            EventKind::SessionStarted { .. } | EventKind::BackgroundWorkChanged { .. }
        )
    });
    let reports: Vec<&Event> = reports.collect();
    assert!(
        matches!(reports[0].kind, EventKind::SessionStarted { .. }),
        "{reports:?}"
    );
    assert_eq!(reports[1..], [&no_background_work()]);
}

#[test]
fn the_whole_list_replaces_the_one_before() {
    let mut adapter = ready();
    let mut unknown_start = task("w", "local_workflow");
    unknown_start.as_object_mut().unwrap().remove("start_time");
    let mut housekeeping = command_task("h");
    housekeeping["ambient"] = json!(true);
    let tasks = [
        command_task("c"),
        task("s", "local_agent"),
        task("m", "monitor_mcp"),
        task("n", "monitor_ws"),
        unknown_start,
        housekeeping,
    ];

    assert_eq!(
        after(&mut adapter, &[running(&tasks)]),
        [reported(vec![
            command_work("c"),
            work("s", BackgroundWorkKind::Subagent),
            work("m", BackgroundWorkKind::Monitor),
            work("n", BackgroundWorkKind::Monitor),
            BackgroundWork {
                started_at: None,
                ..work("w", BackgroundWorkKind::Other)
            },
        ])]
    );
    assert_eq!(
        after(&mut adapter, &[running(&[command_task("c")])]),
        [reported(vec![command_work("c")])]
    );
    assert_eq!(after(&mut adapter, &[running(&[])]), [no_background_work()]);
}

#[test]
fn a_list_that_claude_repeats_is_reported_once() {
    let adapter = idle_with(&[command_task("c")]);
    let mut housekeeping = command_task("h");
    housekeeping["ambient"] = json!(true);

    let same = running(&[command_task("c"), housekeeping]);

    assert_eq!(after(&mut restart(&adapter), &[same]), []);
}

#[test]
fn a_monitor_is_told_from_a_command_by_the_tool_that_started_it() {
    // Claude lists both as `local_bash`, and only then says which call started it.
    let mut adapter = ready();
    let call = |id: &str, tool: &str| {
        let input = json!({"command": "tail -f log"});
        let block = json!({"type": "tool_use", "id": id, "name": tool, "input": input});
        assistant("msg_1", &format!("a-{id}"), block)
    };
    feed(
        &mut adapter,
        &[call("toolu_m", "Monitor"), call("toolu_c", "Bash")],
    );
    adapter.drain_outputs();
    let both = running(&[command_task("m"), command_task("c")]);

    let events = after(
        &mut adapter,
        &[
            both.clone(),
            task_started("m", "toolu_m", "local_bash"),
            task_started("c", "toolu_c", "local_bash"),
            both,
        ],
    );

    let monitor = work("m", BackgroundWorkKind::Monitor);
    assert_eq!(
        events,
        [
            reported(vec![command_work("m"), command_work("c")]),
            reported(vec![monitor, command_work("c")]),
        ]
    );
}

/// A Claude process outlives an upgrade of Steady. What it ran before isn't known until Claude
/// lists it again, and until then nothing says that there is none.
#[test]
fn a_state_saved_before_background_work_was_reported_still_loads() {
    let mut blob = ready().save_state().unwrap();
    let fields = blob.payload.as_object_mut().unwrap();
    assert!(fields.remove("background").is_some());
    let mut restored = ClaudeAdapter::restore_state(&blob).unwrap();

    assert_eq!(after(&mut restored, &[init()]), []);
    assert_eq!(
        after(&mut restored, &[running(&[])]),
        [no_background_work()]
    );
}

// --- Why a Turn starts ----------------------------------------------------------------------

#[test]
fn finished_work_starts_a_turn_that_names_it() {
    let mut adapter = idle_with(&[command_task("a"), command_task("b")]);

    let causes = causes(
        &mut adapter,
        &[
            task_ended("a", "completed"),
            running(&[command_task("b")]),
            init(),
            reply("noticed"),
            woken_result("a"),
            // The next one is only about what ended since.
            task_ended("b", "failed"),
            running(&[]),
            init(),
            reply("noticed"),
            woken_result("b"),
        ],
    );

    assert_eq!(
        causes,
        [
            finished(vec![command_work("a")]),
            finished(vec![command_work("b")]),
        ]
    );
}

#[test]
fn tasks_that_finish_together_start_no_empty_turn() {
    let mut adapter = idle_with(&[command_task("a"), command_task("b"), command_task("c")]);
    // The Turn for the first has begun, so it knows nothing of the other two.
    let first = causes(
        &mut adapter,
        &[
            task_ended("a", "completed"),
            running(&[command_task("b"), command_task("c")]),
            init(),
            task_ended("b", "completed"),
            running(&[command_task("c")]),
            task_ended("c", "completed"),
            running(&[]),
            reply("one is done"),
            woken_result("a"),
        ],
    );
    assert_eq!(first, [finished(vec![command_work("a")])]);

    assert_eq!(after(&mut adapter, &[init(), empty_result("b")]), []);

    let last = causes(
        &mut restart(&adapter),
        &[init(), reply("all are done"), woken_result("c")],
    );
    assert_eq!(last, [finished(vec![command_work("b"), command_work("c")])]);
}

#[test]
fn a_failed_turn_without_an_answer_is_still_a_turn() {
    let mut adapter = idle_with(&[command_task("a")]);
    let mut failure = empty_result("a");
    failure["is_error"] = json!(true);
    failure["result"] = json!("Not logged in");

    let causes = causes(
        &mut adapter,
        &[task_ended("a", "completed"), running(&[]), init(), failure],
    );

    assert_eq!(causes, [finished(vec![command_work("a")])]);
}

#[test]
fn work_that_claude_told_the_model_about_in_another_turn_starts_none() {
    // It ends while a message's Turn runs, which takes the note.
    let mut adapter = idle_with(&[command_task("a"), command_task("b")]);
    let causes = causes(
        &mut adapter,
        &[
            message_init(),
            reply("working"),
            task_ended("a", "completed"),
            running(&[command_task("b")]),
            told_the_model("a"),
            success(),
            task_ended("b", "completed"),
            running(&[]),
            init(),
            reply("noticed"),
            woken_result("b"),
        ],
    );

    assert_eq!(
        causes,
        [TurnCause::Message, finished(vec![command_work("b")])]
    );
}

#[test]
fn a_message_starts_its_turn_even_if_work_has_just_finished() {
    let mut adapter = idle_with(&[command_task("a")]);

    let causes = causes(
        &mut adapter,
        &[
            task_ended("a", "completed"),
            running(&[]),
            message_init(),
            told_the_model("a"),
            reply("ok"),
            success(),
        ],
    );

    assert_eq!(causes, [TurnCause::Message]);
}

#[test]
fn a_scheduled_wake_up_is_no_background_work() {
    for source in ["loop_wakeup", "schedule_wakeup"] {
        let mut adapter = idle_with(&[command_task("a")]);
        let wake_up = json!({"type": "command_lifecycle", "command_uuid": "w-1",
            "state": "started", "wakeup_source": source});

        let causes = causes(
            &mut adapter,
            &[
                wake_up,
                init(),
                reply("awake"),
                success(),
                // It says nothing about the next Turn.
                task_ended("a", "completed"),
                running(&[]),
                init(),
                reply("noticed"),
                woken_result("a"),
            ],
        );

        assert_eq!(
            causes,
            [TurnCause::Harness, finished(vec![command_work("a")])],
            "{source}"
        );
    }
}

#[test]
fn a_turn_nothing_explains_has_the_harness_cause() {
    let mut adapter = ready();

    let causes = causes(&mut adapter, &[init(), reply("hello"), success()]);

    assert_eq!(causes, [TurnCause::Harness]);
}

#[test]
fn work_that_reports_while_it_runs_starts_a_turn_too() {
    let mut adapter = idle_with(&[task("m", "monitor_ws")]);

    let mut tick = woken_result("m");
    tick["origin"].as_object_mut().unwrap().remove("runId");
    let causes = causes(&mut adapter, &[init(), reply("seen"), tick]);

    assert_eq!(causes, [finished(Vec::new())]);
}

#[test]
fn only_a_stopped_subagent_starts_a_turn() {
    // Claude tells the model about a stopped command with the next message.
    let mut adapter = idle_with(&[command_task("c"), task("s", "local_agent")]);

    let causes = causes(
        &mut adapter,
        &[
            task_ended("c", "stopped"),
            running(&[task("s", "local_agent")]),
            task_ended("s", "stopped"),
            running(&[]),
            init(),
            reply("it was stopped"),
            woken_result("s"),
        ],
    );

    let subagent = work("s", BackgroundWorkKind::Subagent);
    assert_eq!(causes, [finished(vec![subagent])]);
}

#[test]
fn a_subagents_own_background_work_wakes_only_the_subagent() {
    let mut inner = command_task("inner");
    inner["parent_task_id"] = json!("s");
    let mut adapter = idle_with(&[task("s", "local_agent"), inner]);
    let mut inner_ended = task_ended("inner", "completed");
    inner_ended["owned_by_subagent"] = json!(true);

    let causes = causes(
        &mut adapter,
        &[
            inner_ended,
            running(&[task("s", "local_agent")]),
            task_ended("s", "completed"),
            running(&[]),
            init(),
            reply("noticed"),
            woken_result("s"),
        ],
    );

    let subagent = work("s", BackgroundWorkKind::Subagent);
    assert_eq!(causes, [finished(vec![subagent])]);
}

// --- Stopping it ----------------------------------------------------------------------------

#[test]
fn an_entry_is_stopped_by_its_id() {
    let mut adapter = idle_with(&[command_task("a"), command_task("b")]);

    stop(&mut adapter, "b");

    let (command_id, request) = written(&mut adapter);
    assert_eq!(command_id, Some(CommandId::new("cmd-1")));
    assert_eq!(
        request["request"],
        json!({"subtype": "stop_task", "task_id": "b"})
    );
    let done = json!({"type": "control_response", "response": {"subtype": "success",
        "request_id": request["request_id"], "response": {}}});
    assert_eq!(
        after(
            &mut restart(&adapter),
            &[
                task_ended("b", "stopped"),
                running(&[command_task("a")]),
                done,
            ],
        ),
        [reported(vec![command_work("a")])]
    );
}

#[test]
fn work_that_isnt_running_cant_be_stopped() {
    let mut adapter = idle_with(&[command_task("a")]);
    feed(&mut adapter, &[running(&[])]);
    adapter.drain_outputs();

    stop(&mut adapter, "a");

    assert_eq!(
        events(&mut adapter),
        [notice(
            NoticeLevel::Warning,
            "That Background work isn't running"
        )]
    );
}

// --- A background Subagent's approval --------------------------------------------------------

/// An idle adapter with a background Subagent `s` launched by tool call `toolu_s`.
fn idle_with_background_subagent() -> ClaudeAdapter {
    let mut adapter = ready();
    let input = json!({"description": "do s", "prompt": "Make a file.",
        "run_in_background": true});
    let launch = json!({"type": "tool_use", "id": "toolu_s", "name": "Agent", "input": input});
    feed(
        &mut adapter,
        &[
            message_init(),
            assistant("msg_1", "a-1", launch),
            running(&[task("s", "local_agent")]),
            task_started("s", "toolu_s", "local_agent"),
            tool_result("t-1", "toolu_s", json!("launched"), false),
            success(),
        ],
    );
    adapter.drain_outputs();
    adapter
}

#[test]
fn a_background_subagent_asks_for_approval_with_no_turn_running() {
    let mut adapter = idle_with_background_subagent();
    let touch = json!({"type": "tool_use", "id": "toolu_t", "name": "Bash",
        "input": {"command": "touch one.txt"}});
    let mut inside = assistant("msg_2", "a-2", touch);
    inside["parent_tool_use_id"] = json!("toolu_s");
    inside["agent_id"] = json!("s");
    feed(&mut adapter, &[inside]);
    adapter.drain_outputs();

    let ask = json!({"type": "control_request", "request_id": "ask-1", "request": {
        "subtype": "can_use_tool", "tool_name": "Bash", "tool_use_id": "toolu_t",
        "agent_id": "s", "input": {"command": "touch one.txt"}}});
    let asked = after(&mut adapter, &[ask]);

    let [event] = asked.as_slice() else {
        panic!("expected only the request, got {asked:?}");
    };
    assert_eq!(event.scope, Some(SubagentScope::new("toolu_s")));
    assert!(matches!(event.kind, EventKind::ApprovalRequested { .. }));

    let mut adapter = restart(&adapter);
    let body = CommandBody::AnswerApproval {
        request_id: RequestId::new("ask-1"),
        option_id: OptionId::new("allow"),
        message: None,
    };
    adapter.handle_command(Command::new(CommandId::new("cmd-2"), body));
    let (_, answer) = written(&mut adapter);
    assert_eq!(answer["response"]["request_id"], "ask-1");
    assert_eq!(answer["response"]["response"]["behavior"], "allow");

    let mut done = tool_result("t-2", "toolu_t", json!(""), false);
    done["parent_tool_use_id"] = json!("toolu_s");
    done["agent_id"] = json!("s");
    assert_eq!(causes(&mut adapter, &[answer, done]), []);
}

#[test]
fn an_unexplained_turn_while_a_command_runs_has_the_harness_cause() {
    let mut adapter = idle_with(&[command_task("c")]);

    let causes = causes(&mut adapter, &[init(), reply("hello"), success()]);

    assert_eq!(causes, [TurnCause::Harness]);
}

#[test]
fn a_message_turn_does_not_clear_an_announced_wake_up() {
    let mut adapter = idle_with(&[task("m", "monitor_ws")]);
    let wake_up = json!({"type": "command_lifecycle", "command_uuid": "w-1",
        "state": "started", "wakeup_source": "loop_wakeup"});

    let causes = causes(
        &mut adapter,
        &[
            message_init(),
            wake_up,
            reply("for the message"),
            success(),
            init(),
            reply("awake"),
            success(),
        ],
    );

    assert_eq!(causes, [TurnCause::Message, TurnCause::Harness]);
}

/// A wake-up that joins the Turn a message starts has no Turn of its own.
#[test]
fn a_wake_up_that_claude_is_done_with_does_not_hide_finished_work() {
    let lifecycle =
        |state: &str| json!({"type": "command_lifecycle", "command_uuid": "w-1", "state": state});
    let mut started = lifecycle("started");
    started["wakeup_source"] = json!("loop_wakeup");
    for done in ["completed", "cancelled"] {
        let mut adapter = idle_with(&[command_task("a")]);

        let causes = causes(
            &mut adapter,
            &[
                started.clone(),
                message_init(),
                reply("for both"),
                success(),
                lifecycle(done),
                task_ended("a", "completed"),
                running(&[]),
                init(),
                reply("noticed"),
                woken_result("a"),
            ],
        );

        assert_eq!(
            causes,
            [TurnCause::Message, finished(vec![command_work("a")])],
            "{done}"
        );
    }
}

#[test]
fn a_result_without_prior_activity_gets_its_cause_from_its_origin() {
    // Even if nothing was tracked (as after restoring older state), the result's origin tells.
    let mut adapter = ready();
    let mut task_failure = empty_result("a");
    task_failure["is_error"] = json!(true);
    task_failure["result"] = json!("Not logged in");
    assert_eq!(
        causes(&mut adapter, &[task_failure]),
        [finished(Vec::new())]
    );

    // Without a task origin, running background work doesn't turn an unexplained result into one.
    let mut adapter = idle_with(&[task("m", "monitor_ws")]);
    let mut harness_failure = success();
    harness_failure["is_error"] = json!(true);
    harness_failure["result"] = json!("Not logged in");
    assert_eq!(
        causes(&mut adapter, &[init(), harness_failure]),
        [TurnCause::Harness]
    );
}

#[test]
fn a_cancelled_scheduled_wake_up_does_not_hide_finished_work() {
    let mut adapter = idle_with(&[command_task("a")]);
    let started = json!({"type": "command_lifecycle", "command_uuid": "w-1",
        "state": "started", "wakeup_source": "loop_wakeup"});
    let cancelled = json!({"type": "command_lifecycle", "command_uuid": "w-1",
        "state": "cancelled", "wakeup_source": "loop_wakeup"});

    let causes = causes(
        &mut adapter,
        &[
            started,
            cancelled,
            task_ended("a", "completed"),
            running(&[]),
            init(),
            reply("noticed"),
            woken_result("a"),
        ],
    );

    assert_eq!(causes, [finished(vec![command_work("a")])]);
}

#[test]
fn a_background_subagents_approval_is_scoped_even_before_its_tool_call_is_seen() {
    let mut adapter = idle_with_background_subagent();

    let ask = json!({"type": "control_request", "request_id": "ask-1", "request": {
        "subtype": "can_use_tool", "tool_name": "Bash", "tool_use_id": "toolu_unseen",
        "agent_id": "s", "input": {"command": "touch one.txt"}}});
    let asked = after(&mut adapter, &[ask]);

    let [event] = asked.as_slice() else {
        panic!("expected only the request, got {asked:?}");
    };
    assert_eq!(event.scope, Some(SubagentScope::new("toolu_s")));
    assert!(matches!(event.kind, EventKind::ApprovalRequested { .. }));
}

/// Stead tells Claude that it can stop each one by itself, so an interrupt ends only the Turn.
#[test]
fn a_subagent_that_an_interrupt_spared_starts_a_turn_when_it_is_stopped() {
    for via_subagent in [false, true] {
        let mut adapter = idle_with_background_subagent();
        feed(&mut adapter, &[message_init(), reply("working")]);
        adapter.drain_outputs();
        let answer = interrupt(&mut adapter);
        let mut aborted = success();
        aborted["is_error"] = json!(true);
        aborted["terminal_reason"] = json!("aborted_streaming");
        let interrupted = after(&mut adapter, &[answer, aborted]);
        let is_over = |event: &Event| {
            let interrupted = TurnOutcome::Interrupted;
            matches!(&event.kind, EventKind::TurnFinished { outcome } if *outcome == interrupted)
        };
        assert!(interrupted.iter().any(is_over), "{interrupted:?}");
        let ends_work = |event: &Event| {
            matches!(
                event.kind,
                EventKind::BackgroundWorkChanged { .. } | EventKind::SubagentFinished { .. }
            )
        };
        assert!(!interrupted.iter().any(ends_work), "{interrupted:?}");

        let mut adapter = restart(&adapter);
        if via_subagent {
            let body = CommandBody::StopSubagent {
                subagent: SubagentScope::new("toolu_s"),
            };
            adapter.handle_command(Command::new(CommandId::new("cmd-2"), body));
        } else {
            stop(&mut adapter, "s");
        }
        let (_, request) = written(&mut adapter);
        assert_eq!(request["request"]["subtype"], "stop_task");
        let done = json!({"type": "control_response", "response": {"subtype": "success",
            "request_id": request["request_id"], "response": {}}});
        let causes = causes(
            &mut adapter,
            &[
                task_ended("s", "stopped"),
                running(&[]),
                done,
                init(),
                reply("stopped"),
                woken_result("s"),
            ],
        );
        let stopped = work("s", BackgroundWorkKind::Subagent);
        assert_eq!(causes, [finished(vec![stopped])], "{via_subagent}");
    }
}

// --- Processes that an older Steady launched ------------------------------------------------

/// `adapter` as it would be for a process that wasn't told that Stead can stop each Subagent by
/// itself, whose interrupts end them.
fn launched_before(adapter: &ClaudeAdapter) -> ClaudeAdapter {
    let mut blob = adapter.save_state().unwrap();
    let background = blob.payload["background"].as_object_mut().unwrap();
    assert!(background.remove("is_spared_by_interrupts").is_some());
    ClaudeAdapter::restore_state(&blob).unwrap()
}

fn older_idle_with(tasks: &[Value]) -> ClaudeAdapter {
    launched_before(&idle_with(tasks))
}

#[test]
fn a_subagent_killed_by_an_interrupt_does_not_claim_a_later_turn() {
    let mut adapter = older_idle_with(&[task("s", "local_agent"), command_task("c")]);
    let interrupted = interrupt(&mut adapter);

    let causes = causes(
        &mut adapter,
        &[
            task_ended("s", "stopped"),
            running(&[command_task("c")]),
            interrupted,
            task_ended("c", "completed"),
            running(&[]),
            init(),
            reply("noticed"),
            woken_result("c"),
        ],
    );

    assert_eq!(causes, [finished(vec![command_work("c")])]);
}

#[test]
fn a_subagent_killed_while_a_turn_aborts_after_the_interrupt_answer_does_not_claim_a_later_turn() {
    let mut adapter = older_idle_with(&[task("s", "local_agent"), command_task("c")]);
    feed(&mut adapter, &[message_init(), reply("working")]);
    adapter.drain_outputs();
    let interrupted = interrupt(&mut adapter);
    let mut aborted = success();
    aborted["is_error"] = json!(true);
    aborted["terminal_reason"] = json!("aborted_tools");

    let causes = causes(
        &mut adapter,
        &[
            interrupted,
            task_ended("s", "stopped"),
            running(&[command_task("c")]),
            aborted,
            task_ended("c", "completed"),
            running(&[]),
            init(),
            reply("noticed"),
            woken_result("c"),
        ],
    );

    assert_eq!(causes, [finished(vec![command_work("c")])]);
}

/// Claude announces a Turn with its `init` well before the model answers.
#[test]
fn a_subagent_killed_before_a_turn_shows_activity_does_not_claim_a_later_turn() {
    let subagent = task("s", "local_agent");
    for answers_first in [false, true] {
        let mut adapter =
            older_idle_with(&[subagent.clone(), command_task("a"), command_task("b")]);
        feed(
            &mut adapter,
            &[
                task_ended("a", "completed"),
                running(&[subagent.clone(), command_task("b")]),
                init(),
            ],
        );
        adapter.drain_outputs();
        let answer = interrupt(&mut adapter);
        let mut killed = vec![task_ended("s", "stopped"), running(&[command_task("b")])];
        killed.insert(if answers_first { 0 } else { 2 }, answer);
        let mut aborted = woken_result("a");
        aborted["terminal_reason"] = json!("aborted_streaming");
        killed.push(aborted);

        let mut adapter = restart(&adapter);
        let first = causes(&mut adapter, &killed);
        let next = causes(
            &mut adapter,
            &[
                task_ended("b", "completed"),
                running(&[]),
                init(),
                reply("noticed"),
                woken_result("b"),
            ],
        );

        assert_eq!(first, [finished(vec![command_work("a")])]);
        assert_eq!(next, [finished(vec![command_work("b")])], "{answers_first}");
    }
}

/// The same between Turns, and for a message that Claude hasn't started on.
#[test]
fn a_subagent_killed_after_the_interrupt_answer_with_no_turn_does_not_claim_a_later_turn() {
    for is_prompted in [false, true] {
        let mut adapter = older_idle_with(&[task("s", "local_agent"), command_task("c")]);
        if is_prompted {
            let content = vec![ContentBlock::Text {
                text: "go".to_owned(),
            }];
            let body = CommandBody::Prompt { content };
            adapter.handle_command(Command::new(CommandId::new("cmd-0"), body));
            adapter.drain_outputs();
        }
        let answer = interrupt(&mut adapter);

        let causes = causes(
            &mut adapter,
            &[
                answer,
                task_ended("s", "stopped"),
                running(&[command_task("c")]),
                task_ended("c", "completed"),
                running(&[]),
                init(),
                reply("noticed"),
                woken_result("c"),
            ],
        );

        assert_eq!(causes, [finished(vec![command_work("c")])], "{is_prompted}");
    }
}

#[test]
fn an_interrupt_does_not_keep_a_subagent_marked_after_it_leaves_or_is_explicitly_stopped() {
    let subagent = task("s", "local_agent");
    // If `control_response(Interrupt)` arrives before the list drops `s`, pruning clears `s`
    // so a later resumed run of `s` that is explicitly stopped still starts a Turn naming it.
    let mut adapter = older_idle_with(std::slice::from_ref(&subagent));
    let answer = interrupt(&mut adapter);
    feed(&mut adapter, &[answer, running(&[]), running(&[subagent])]);
    adapter.drain_outputs();
    let resumed_stop = causes(
        &mut adapter,
        &[
            task_ended("s", "stopped"),
            running(&[]),
            init(),
            reply("stopped"),
            woken_result("s"),
        ],
    );
    assert_eq!(
        resumed_stop,
        [finished(vec![work("s", BackgroundWorkKind::Subagent)])]
    );

    // An interrupt marks only Subagents, not commands, monitors or other tasks.
    let mut adapter = older_idle_with(&[command_task("c"), task("w", "local_workflow")]);
    let answer = interrupt(&mut adapter);
    let other_stop = causes(
        &mut restart(&adapter),
        &[
            answer,
            task_ended("w", "stopped"),
            running(&[command_task("c")]),
            init(),
            reply("stopped"),
            woken_result("w"),
        ],
    );
    assert_eq!(
        other_stop,
        [finished(vec![work("w", BackgroundWorkKind::Other)])]
    );

    // A process that an older Steady launched is expected to lose a Subagent to an interrupt. If
    // one runs on nonetheless, stopping it explicitly via either StopBackgroundWork or
    // StopSubagent clears the interrupt mark.
    for via_subagent in [false, true] {
        let mut adapter = launched_before(&idle_with_background_subagent());
        let answer = interrupt(&mut adapter);
        feed(&mut adapter, &[answer]);
        adapter.drain_outputs();
        if via_subagent {
            let body = CommandBody::StopSubagent {
                subagent: SubagentScope::new("toolu_s"),
            };
            adapter.handle_command(Command::new(CommandId::new("cmd-2"), body));
        } else {
            stop(&mut adapter, "s");
        }
        let (_, request) = written(&mut adapter);
        let done = json!({"type": "control_response", "response": {"subtype": "success",
            "request_id": request["request_id"], "response": {}}});
        let explicit_stop = causes(
            &mut adapter,
            &[
                task_ended("s", "stopped"),
                running(&[]),
                done,
                init(),
                reply("stopped"),
                woken_result("s"),
            ],
        );
        assert_eq!(
            explicit_stop,
            [finished(vec![work("s", BackgroundWorkKind::Subagent)])],
            "{via_subagent}"
        );
    }
}
