//! Public-seam tests for what the Claude adapter reports about a session beyond its messages:
//! Subagents, todos, usage and limits, its title and Fresh sessions, one-shots and the tested
//! version.
//!
//! The wire lines are trimmed copies of what `claude -p` 2.1.348 writes.

#[path = "common/claude.rs"]
mod common;

use std::path::PathBuf;

use common::{SESSION, assistant, events, feed, ready, restart, startup, tool_result, written};
use serde_json::{Value, json};
use stead_harness::adapter::{Adapter, OutputStream};
use stead_harness::claude::ClaudeAdapter;
use stead_harness::command::{Command, CommandBody, CommandId};
use stead_harness::event::{
    Cost, Event, EventKind, NativeSessionId, NoticeLevel, SubagentOutcome, SubagentScope,
    SwitchCause, TodoItem, TodoStatus, ToolCallId, TurnOutcome,
};
use stead_harness::launch::{
    HeadlessLaunchRequest, LaunchProfile, OneShotLaunchRequest, OutputError, UsageWindow,
};
use stead_harness::time::Timestamp;

fn command(adapter: &mut ClaudeAdapter, id: &str, body: CommandBody) {
    adapter.handle_command(Command::new(CommandId::new(id), body));
}

/// The events a list of stdout lines makes.
fn after(adapter: &mut ClaudeAdapter, lines: &[Value]) -> Vec<Event> {
    feed(adapter, lines);
    events(adapter)
}

/// The Subagent and request events among `events`.
fn about_subagents(events: Vec<Event>) -> Vec<Event> {
    events
        .into_iter()
        .filter(|event| {
            matches!(
                event.kind,
                EventKind::SubagentStarted { .. } | EventKind::SubagentFinished { .. }
            )
        })
        .collect()
}

// --- Subagents ----------------------------------------------------------------------------

fn agent_call(call_id: &str) -> Value {
    assistant(
        "msg_1",
        "00000000-0000-4000-8000-000000000010",
        json!({"type": "tool_use", "id": call_id, "name": "Agent",
            "input": {"description": "count files", "prompt": "Count them."}}),
    )
}

fn task_started(task_id: &str, call_id: &str) -> Value {
    json!({"type": "system", "subtype": "task_started", "task_id": task_id,
        "tool_use_id": call_id, "description": "count files", "subagent_type": "general-purpose",
        "is_backgrounded": false, "task_type": "local_agent", "prompt": "Count them.",
        "session_id": SESSION})
}

fn task_notification(task_id: &str, call_id: &str, status: &str, summary: &str) -> Value {
    let mut line = json!({"type": "system", "subtype": "task_notification", "task_id": task_id,
        "tool_use_id": call_id, "status": status, "summary": summary, "session_id": SESSION});
    if status == "completed" {
        line["report_message_uuids"] = json!(["5a2d72ab-87a9-4a7e-a751-f433a246b7f5"]);
    }
    line
}

/// A message of the Subagent `task_id`, which `call_id` first started.
fn from_subagent(task_id: &str, call_id: &str, uuid: &str, block: Value) -> Value {
    let mut line = assistant("msg_sub", uuid, block);
    line["parent_tool_use_id"] = call_id.into();
    line["agent_id"] = task_id.into();
    line
}

fn started(scope: &str, call_id: &str) -> EventKind {
    EventKind::SubagentStarted {
        subagent: SubagentScope::new(scope),
        call_id: Some(ToolCallId::new(call_id)),
        description: "count files".to_owned(),
        agent_type: Some("general-purpose".to_owned()),
        prompt: Some("Count them.".to_owned()),
    }
}

fn finished(scope: &str, outcome: SubagentOutcome, result: Option<&str>) -> EventKind {
    EventKind::SubagentFinished {
        subagent: SubagentScope::new(scope),
        outcome,
        result: result.map(str::to_owned),
    }
}

#[test]
fn a_subagent_is_reported_with_its_call_as_scope_until_it_ends() {
    let mut adapter = ready();
    after(&mut adapter, &[agent_call("toolu_a")]);

    let events = after(&mut adapter, &[task_started("task-a", "toolu_a")]);
    assert_eq!(events, [Event::new(started("toolu_a", "toolu_a"))]);

    let text = from_subagent(
        "task-a",
        "toolu_a",
        "00000000-0000-4000-8000-000000000011",
        json!({"type": "text", "text": "49"}),
    );
    let events = after(&mut adapter, &[text]);
    assert_eq!(events.len(), 3, "{events:?}");
    let scope = Some(SubagentScope::new("toolu_a"));
    assert!(
        events.iter().all(|event| event.scope == scope),
        "{events:?}"
    );

    let line = task_notification("task-a", "toolu_a", "completed", "49");
    let events = after(&mut restart(&adapter), &[line]);
    assert_eq!(
        events,
        [Event::new(finished(
            "toolu_a",
            SubagentOutcome::Completed,
            Some("49")
        ))]
    );
}

#[test]
fn a_subagent_that_fails_or_is_stopped_says_so() {
    let outcomes = [
        ("stopped", SubagentOutcome::Stopped),
        (
            "failed",
            SubagentOutcome::Failed {
                error: "count files".to_owned(),
            },
        ),
    ];
    for (status, outcome) in outcomes {
        let mut adapter = ready();
        after(
            &mut adapter,
            &[agent_call("toolu_a"), task_started("task-a", "toolu_a")],
        );
        let line = task_notification("task-a", "toolu_a", status, "count files");
        assert_eq!(
            after(&mut adapter, &[line]),
            [Event::new(finished("toolu_a", outcome, None))],
            "{status}"
        );
    }
}

#[test]
fn a_subagents_subagent_is_reported_in_the_scope_that_started_it() {
    let mut adapter = ready();
    after(
        &mut adapter,
        &[agent_call("toolu_a"), task_started("task-a", "toolu_a")],
    );
    let call = from_subagent(
        "task-a",
        "toolu_a",
        "00000000-0000-4000-8000-000000000011",
        json!({"type": "tool_use", "id": "toolu_b", "name": "Agent", "input": {}}),
    );
    after(&mut adapter, &[call]);

    let events = after(&mut adapter, &[task_started("task-b", "toolu_b")]);

    let expected = Event::new(started("toolu_b", "toolu_b")).with_scope("toolu_a".into());
    assert_eq!(events, [expected]);
}

/// `SendMessage` starts a finished Subagent again. Claude names that call in the task's
/// messages, but the Subagent's own keep the first call as their parent.
#[test]
fn a_resumed_subagent_keeps_its_scope() {
    let mut adapter = ready();
    after(
        &mut adapter,
        &[
            agent_call("toolu_a"),
            task_started("task-a", "toolu_a"),
            task_notification("task-a", "toolu_a", "completed", "one"),
        ],
    );

    let events = after(
        &mut adapter,
        &[
            task_started("task-a", "toolu_send"),
            task_notification("task-a", "toolu_send", "completed", "two"),
        ],
    );

    assert_eq!(
        events,
        [
            Event::new(started("toolu_a", "toolu_send")),
            Event::new(finished("toolu_a", SubagentOutcome::Completed, Some("two"))),
        ]
    );
}

/// After a restart the adapter only learns of the call that resumed the Subagent, so its
/// messages take that call as their scope, to match what was reported.
#[test]
fn a_subagent_resumed_in_a_new_process_has_one_scope() {
    let mut adapter = ready();
    after(&mut adapter, &[task_started("task-a", "toolu_send")]);

    let text = from_subagent(
        "task-a",
        "toolu_a",
        "00000000-0000-4000-8000-000000000011",
        json!({"type": "text", "text": "two"}),
    );
    let events = after(&mut adapter, &[text]);

    let scope = Some(SubagentScope::new("toolu_send"));
    assert!(
        events.iter().all(|event| event.scope == scope),
        "{events:?}"
    );
}

#[test]
fn background_commands_and_ambient_tasks_are_no_subagents() {
    let mut adapter = ready();
    let mut command = task_started("task-a", "toolu_a");
    command["task_type"] = "local_bash".into();
    let mut ambient = task_started("task-b", "toolu_b");
    ambient["ambient"] = true.into();

    let events = after(
        &mut adapter,
        &[
            command,
            ambient,
            task_notification("task-a", "toolu_a", "completed", "done"),
            task_notification("task-b", "toolu_b", "completed", "done"),
        ],
    );

    assert_eq!(events, []);
}

#[test]
fn a_subagent_still_running_when_the_process_ends_has_failed() {
    let mut adapter = ready();
    after(
        &mut adapter,
        &[agent_call("toolu_a"), task_started("task-a", "toolu_a")],
    );

    adapter.finish_output(OutputStream::Stdout);

    let error = "Claude's output ended before the Subagent finished".to_owned();
    assert_eq!(
        about_subagents(events(&mut adapter)),
        [Event::new(finished(
            "toolu_a",
            SubagentOutcome::Failed { error },
            None
        ))]
    );
}

fn subagent(scope: &str) -> SubagentScope {
    SubagentScope::new(scope)
}

/// An adapter with one Subagent running.
fn running_subagent() -> ClaudeAdapter {
    let mut adapter = ready();
    after(
        &mut adapter,
        &[agent_call("toolu_a"), task_started("task-a", "toolu_a")],
    );
    adapter
}

fn answered(request: &Value, response: Value) -> Value {
    json!({"type": "control_response", "response": {
        "subtype": "success", "request_id": request["request_id"], "response": response}})
}

fn refused(request: &Value, error: &str) -> Value {
    json!({"type": "control_response", "response": {
        "subtype": "error", "request_id": request["request_id"], "error": error}})
}

fn notice(level: NoticeLevel, text: &str) -> Event {
    Event::new(EventKind::Notice {
        level,
        text: text.to_owned(),
    })
}

#[test]
fn a_subagent_is_stopped_by_its_task() {
    let mut adapter = running_subagent();

    command(
        &mut adapter,
        "cmd-1",
        CommandBody::StopSubagent {
            subagent: subagent("toolu_a"),
        },
    );

    let (command_id, request) = written(&mut adapter);
    assert_eq!(command_id, Some(CommandId::new("cmd-1")));
    assert_eq!(
        request["request"],
        json!({"subtype": "stop_task", "task_id": "task-a"})
    );
    let answer = answered(&request, json!({}));
    assert_eq!(after(&mut restart(&adapter), &[answer]), []);
}

#[test]
fn a_subagent_moves_to_the_background_by_its_call() {
    let mut adapter = running_subagent();

    command(
        &mut adapter,
        "cmd-1",
        CommandBody::BackgroundSubagent {
            subagent: subagent("toolu_a"),
        },
    );

    let (_, request) = written(&mut adapter);
    assert_eq!(
        request["request"],
        json!({"subtype": "background_tasks", "tool_use_id": "toolu_a"})
    );
    let moved = answered(&request, json!({"backgrounded": true}));
    assert_eq!(after(&mut restart(&adapter), &[moved]), []);
    let not_moved = answered(&request, json!({"backgrounded": false}));
    assert_eq!(
        after(&mut adapter, &[not_moved]),
        [notice(
            NoticeLevel::Warning,
            "Claude couldn't move that Subagent to the background"
        )]
    );
}

#[test]
fn a_refused_subagent_control_is_shown() {
    let mut adapter = running_subagent();
    command(
        &mut adapter,
        "cmd-1",
        CommandBody::StopSubagent {
            subagent: subagent("toolu_a"),
        },
    );
    let (_, request) = written(&mut adapter);

    let events = after(&mut adapter, &[refused(&request, "no such task")]);

    assert_eq!(
        events,
        [notice(NoticeLevel::Error, "Claude refused: no such task")]
    );
}

#[test]
fn a_subagent_that_isnt_running_cant_be_controlled() {
    let mut adapter = running_subagent();
    after(
        &mut adapter,
        &[task_notification("task-a", "toolu_a", "stopped", "")],
    );

    for (number, scope) in ["toolu_a", "toolu_other"].into_iter().enumerate() {
        command(
            &mut adapter,
            &format!("cmd-{number}"),
            CommandBody::StopSubagent {
                subagent: subagent(scope),
            },
        );
        assert_eq!(
            events(&mut adapter),
            [notice(NoticeLevel::Warning, "That Subagent isn't running")],
            "{scope}"
        );
    }
}

// --- Todos ---------------------------------------------------------------------------------

/// The events of one tool call and its result, which carries `whole` when Claude sends it.
fn todo_call(
    adapter: &mut ClaudeAdapter,
    call_id: &str,
    name: &str,
    input: Value,
    output: &str,
    whole: Option<Value>,
) -> Vec<Event> {
    let call = assistant(
        "msg_1",
        "00000000-0000-4000-8000-000000000010",
        json!({"type": "tool_use", "id": call_id, "name": name, "input": input}),
    );
    let mut result = tool_result(
        "00000000-0000-4000-8000-000000000020",
        call_id,
        json!(output),
        false,
    );
    if let Some(whole) = whole {
        result["tool_use_result"] = whole;
    }
    after(adapter, &[call, result])
}

fn todos(events: Vec<Event>) -> Vec<Vec<TodoItem>> {
    events
        .into_iter()
        .filter_map(|event| match event.kind {
            EventKind::TodoUpdated { items } => Some(items),
            _ => None,
        })
        .collect()
}

fn todo(text: &str, status: TodoStatus) -> TodoItem {
    TodoItem::new(text, status)
}

fn create(adapter: &mut ClaudeAdapter, number: u32, subject: &str) -> Vec<Vec<TodoItem>> {
    todos(todo_call(
        adapter,
        &format!("toolu_create_{number}"),
        "TaskCreate",
        json!({"subject": subject, "description": subject}),
        &format!("Task #{number} created successfully: {subject}"),
        None,
    ))
}

fn update(adapter: &mut ClaudeAdapter, input: Value, output: &str) -> Vec<Vec<TodoItem>> {
    todos(todo_call(
        adapter,
        "toolu_update",
        "TaskUpdate",
        input,
        output,
        None,
    ))
}

#[test]
fn task_tools_make_one_todo_list() {
    use TodoStatus::{Completed, InProgress, Pending};
    let mut adapter = ready();

    assert_eq!(
        create(&mut adapter, 1, "alpha"),
        [vec![todo("alpha", Pending)]]
    );
    assert_eq!(
        create(&mut adapter, 2, "beta"),
        [vec![todo("alpha", Pending), todo("beta", Pending)]]
    );
    let mut adapter = restart(&adapter);
    assert_eq!(
        update(
            &mut adapter,
            json!({"taskId": "1", "status": "in_progress"}),
            "Updated task #1 status"
        ),
        [vec![todo("alpha", InProgress), todo("beta", Pending)]]
    );
    assert_eq!(
        update(
            &mut adapter,
            json!({"taskId": "1", "status": "completed", "subject": "alpha done"}),
            "Updated task #1 subject, status"
        ),
        [vec![todo("alpha done", Completed), todo("beta", Pending)]]
    );
    assert_eq!(
        update(
            &mut adapter,
            json!({"taskId": "2", "status": "deleted"}),
            "Updated task #2 deleted"
        ),
        [vec![todo("alpha done", Completed)]]
    );
    // Claude answers an update of a missing task without an error.
    let missing = update(
        &mut adapter,
        json!({"taskId": "1", "status": "pending"}),
        "Task not found",
    );
    assert_eq!(missing, Vec::<Vec<TodoItem>>::new());
}

/// A new process only learns the whole list when Claude lists it.
#[test]
fn listing_the_tasks_restores_the_todo_list() {
    let mut adapter = ready();
    let listed = json!({"tasks": [
        {"id": "1", "subject": "alpha", "status": "completed", "blockedBy": []},
        {"id": "2", "subject": "beta", "status": "pending", "blockedBy": ["1"]},
    ]});

    let events = todo_call(
        &mut adapter,
        "toolu_list",
        "TaskList",
        json!({}),
        "#1 [completed] alpha\n#2 [pending] beta",
        Some(listed),
    );

    assert_eq!(
        todos(events),
        [vec![
            todo("alpha", TodoStatus::Completed),
            todo("beta", TodoStatus::Pending)
        ]]
    );
}

#[test]
fn a_resumed_process_waits_for_task_list_after_seeing_a_later_create() {
    let mut adapter = ready();

    assert_eq!(
        create(&mut adapter, 3, "gamma"),
        Vec::<Vec<TodoItem>>::new()
    );
    let mut adapter = restart(&adapter);
    assert_eq!(
        update(
            &mut adapter,
            json!({"taskId": "3", "status": "in_progress"}),
            "Updated task #3 status"
        ),
        Vec::<Vec<TodoItem>>::new()
    );

    // Even when TaskList matches the only task this process saw, listing completes it and emits.
    let listed = json!({"tasks": [
        {"id": "3", "subject": "gamma", "status": "in_progress", "blockedBy": []},
    ]});
    let events = todo_call(
        &mut adapter,
        "toolu_list",
        "TaskList",
        json!({}),
        "#3 [in_progress] gamma",
        Some(listed),
    );
    assert_eq!(todos(events), [vec![todo("gamma", TodoStatus::InProgress)]]);

    // Subsequent creates resume reporting immediately.
    assert_eq!(
        create(&mut adapter, 4, "delta"),
        [vec![
            todo("gamma", TodoStatus::InProgress),
            todo("delta", TodoStatus::Pending)
        ]]
    );
}

#[test]
fn a_resumed_process_waits_for_task_list_after_updating_an_unknown_task() {
    let mut adapter = ready();

    assert_eq!(
        update(
            &mut adapter,
            json!({"taskId": "1", "status": "completed"}),
            "Updated task #1 status"
        ),
        Vec::<Vec<TodoItem>>::new()
    );
    assert_eq!(
        create(&mut adapter, 1, "alpha"),
        Vec::<Vec<TodoItem>>::new()
    );

    let listed = json!({"tasks": [
        {"id": "1", "subject": "alpha", "status": "completed", "blockedBy": []},
        {"id": "2", "subject": "beta", "status": "pending", "blockedBy": []},
    ]});
    let events = todo_call(
        &mut adapter,
        "toolu_list",
        "TaskList",
        json!({}),
        "#1 [completed] alpha\n#2 [pending] beta",
        Some(listed),
    );
    assert_eq!(
        todos(events),
        [vec![
            todo("alpha", TodoStatus::Completed),
            todo("beta", TodoStatus::Pending)
        ]]
    );
}

/// The answer to `TaskList`, which names `(id, subject)` of each pending task.
fn list(adapter: &mut ClaudeAdapter, tasks: &[(&str, &str)]) -> Vec<Vec<TodoItem>> {
    let whole: Vec<Value> = tasks
        .iter()
        .map(|(id, subject)| json!({"id": id, "subject": subject, "status": "pending"}))
        .collect();
    todos(todo_call(
        adapter,
        "toolu_list",
        "TaskList",
        json!({}),
        "",
        Some(json!({"tasks": whole})),
    ))
}

/// Claude never gives the id of a deleted task to another one.
#[test]
fn a_gap_in_the_ids_of_a_known_list_is_no_missed_task() {
    use TodoStatus::{Completed, Pending};
    let mut adapter = ready();
    list(&mut adapter, &[("1", "alpha")]);
    let mut adapter = restart(&adapter);
    assert_eq!(
        create(&mut adapter, 3, "gamma"),
        [vec![todo("alpha", Pending), todo("gamma", Pending)]]
    );
    assert_eq!(
        update(
            &mut adapter,
            json!({"taskId": "1", "status": "completed"}),
            "Updated task #1 status"
        ),
        [vec![todo("alpha", Completed), todo("gamma", Pending)]]
    );

    let mut adapter = ready();
    list(&mut adapter, &[]);
    assert_eq!(
        create(&mut adapter, 5, "epsilon"),
        [vec![todo("epsilon", Pending)]]
    );

    // A new conversation has no tasks, so its list is known too.
    after(&mut adapter, &[conversation_reset(&Value::Null)]);
    assert_eq!(
        create(&mut adapter, 2, "beta"),
        [vec![todo("beta", Pending)]]
    );
}

/// A `TaskCreate` that fails with `error`.
fn fail_to_create(adapter: &mut ClaudeAdapter, error: &str) {
    let call = assistant(
        "msg_1",
        "00000000-0000-4000-8000-000000000010",
        json!({"type": "tool_use", "id": "toolu_failed", "name": "TaskCreate",
            "input": {"subject": "refused", "description": "refused"}}),
    );
    let failed = tool_result(
        "00000000-0000-4000-8000-000000000020",
        "toolu_failed",
        json!(error),
        true,
    );
    assert_eq!(
        todos(after(adapter, &[call, failed])),
        Vec::<Vec<TodoItem>>::new()
    );
}

#[test]
fn a_task_that_a_hook_refuses_uses_up_its_id() {
    let refusal = "TaskCreated hook feedback:\n[./check.sh]: not this one";
    let beta = todo("beta", TodoStatus::Pending);

    // The first task of the session, and one after it.
    let mut adapter = ready();
    fail_to_create(&mut adapter, refusal);
    let mut adapter = restart(&adapter);
    assert_eq!(create(&mut adapter, 2, "beta"), [vec![beta.clone()]]);
    fail_to_create(&mut adapter, refusal);
    assert_eq!(
        create(&mut adapter, 4, "delta"),
        [vec![beta, todo("delta", TodoStatus::Pending)]]
    );

    // A refused task doesn't hide one that this process missed.
    let mut adapter = ready();
    fail_to_create(&mut adapter, refusal);
    assert_eq!(
        create(&mut adapter, 3, "gamma"),
        Vec::<Vec<TodoItem>>::new()
    );
}

#[test]
fn a_create_that_fails_otherwise_uses_up_no_id() {
    let errors = [
        "<tool_use_error>InputValidationError: TaskCreate failed</tool_use_error>",
        "PreToolUse:TaskCreate hook error: [./pre.sh]: blocked\n",
    ];
    for error in errors {
        let mut adapter = ready();
        fail_to_create(&mut adapter, error);
        assert_eq!(
            create(&mut adapter, 2, "beta"),
            Vec::<Vec<TodoItem>>::new(),
            "{error}"
        );
    }
}

#[test]
fn resetting_the_conversation_makes_an_incomplete_task_list_complete_and_empty() {
    let mut adapter = ready();
    assert_eq!(
        create(&mut adapter, 3, "gamma"),
        Vec::<Vec<TodoItem>>::new()
    );

    let events = after(&mut adapter, &[conversation_reset(&Value::Null)]);
    assert_eq!(todos(events), [Vec::new()]);
    assert_eq!(
        create(&mut adapter, 1, "alpha"),
        [vec![todo("alpha", TodoStatus::Pending)]]
    );
}

#[test]
fn deleting_a_known_task_keeps_later_creates_complete() {
    let mut adapter = ready();
    assert_eq!(
        create(&mut adapter, 1, "alpha"),
        [vec![todo("alpha", TodoStatus::Pending)]]
    );
    assert_eq!(
        update(
            &mut adapter,
            json!({"taskId": "1", "status": "deleted"}),
            "Updated task #1 deleted"
        ),
        [Vec::new()]
    );
    assert_eq!(
        create(&mut adapter, 2, "beta"),
        [vec![todo("beta", TodoStatus::Pending)]]
    );
}

#[test]
fn todo_write_reports_the_whole_list() {
    let mut adapter = ready();
    let input = json!({"todos": [
        {"content": "alpha", "status": "in_progress", "activeForm": "Doing alpha"},
        {"content": "beta", "status": "pending", "activeForm": "Doing beta"},
    ]});

    let events = todo_call(
        &mut adapter,
        "toolu_write",
        "TodoWrite",
        input,
        "Todos have been modified successfully.",
        None,
    );

    assert_eq!(
        todos(events),
        [vec![
            todo("alpha", TodoStatus::InProgress),
            todo("beta", TodoStatus::Pending)
        ]]
    );
}

#[test]
fn a_failed_call_leaves_the_todo_list_alone() {
    let mut adapter = ready();
    let call = assistant(
        "msg_1",
        "00000000-0000-4000-8000-000000000010",
        json!({"type": "tool_use", "id": "toolu_w", "name": "TodoWrite",
            "input": {"todos": [{"content": "alpha", "status": "pending"}]}}),
    );
    let denied = tool_result(
        "00000000-0000-4000-8000-000000000020",
        "toolu_w",
        json!("denied"),
        true,
    );

    assert_eq!(
        todos(after(&mut adapter, &[call, denied])),
        Vec::<Vec<TodoItem>>::new()
    );
}

#[test]
fn subagent_task_tools_emit_unscoped_todos_without_subagent_anchor() {
    use stead_harness::event::Anchor;

    let mut adapter = running_subagent();

    // Main-session TaskCreate preserves its main transcript anchor.
    let main_events = todo_call(
        &mut adapter,
        "toolu_main_create",
        "TaskCreate",
        json!({"subject": "main task", "description": "main task"}),
        "Task #1 created successfully: main task",
        None,
    );
    let main_todo = main_events
        .iter()
        .find(|event| matches!(event.kind, EventKind::TodoUpdated { .. }))
        .expect("main TaskCreate emits TodoUpdated");
    assert_eq!(main_todo.scope, None);
    assert_eq!(
        main_todo.anchor,
        Some(Anchor::claude_uuid("00000000-0000-4000-8000-000000000020"))
    );

    // Subagent TaskCreate, TaskUpdate, and TaskList update the shared session list with
    // `scope: None` and `anchor: None` so their Subagent transcript UUIDs never overwrite the
    // main session's last anchor.
    let sub_call = |call_id: &str, name: &str, input: Value, uuid: &str| {
        from_subagent(
            "task-a",
            "toolu_a",
            uuid,
            json!({"type": "tool_use", "id": call_id, "name": name, "input": input}),
        )
    };
    let sub_result = |call_id: &str, output: &str, uuid: &str, whole: Option<Value>| {
        let mut line = tool_result(uuid, call_id, json!(output), false);
        line["parent_tool_use_id"] = "toolu_a".into();
        line["agent_id"] = "task-a".into();
        if let Some(whole) = whole {
            line["tool_use_result"] = whole;
        }
        line
    };

    let sub_create_events = after(
        &mut adapter,
        &[
            sub_call(
                "toolu_sub_create",
                "TaskCreate",
                json!({"subject": "sub task", "description": "sub task"}),
                "00000000-0000-4000-8000-000000000091",
            ),
            sub_result(
                "toolu_sub_create",
                "Task #2 created successfully: sub task",
                "00000000-0000-4000-8000-000000000092",
                None,
            ),
        ],
    );
    let sub_todo = sub_create_events
        .iter()
        .find(|event| matches!(event.kind, EventKind::TodoUpdated { .. }))
        .expect("subagent TaskCreate emits TodoUpdated");
    assert_eq!(sub_todo.scope, None);
    assert_eq!(sub_todo.anchor, None);
    assert_eq!(
        sub_todo.kind,
        EventKind::TodoUpdated {
            items: vec![
                todo("main task", TodoStatus::Pending),
                todo("sub task", TodoStatus::Pending),
            ]
        }
    );
    let sub_tool_finished = sub_create_events
        .iter()
        .find(|event| matches!(event.kind, EventKind::ToolCallFinished { .. }))
        .expect("subagent TaskCreate emits ToolCallFinished");
    assert_eq!(sub_tool_finished.scope, Some(SubagentScope::new("toolu_a")));
    assert_eq!(
        sub_tool_finished.anchor,
        Some(Anchor::claude_uuid("00000000-0000-4000-8000-000000000092"))
    );

    let sub_update_events = after(
        &mut adapter,
        &[
            sub_call(
                "toolu_sub_update",
                "TaskUpdate",
                json!({"taskId": "2", "status": "completed"}),
                "00000000-0000-4000-8000-000000000093",
            ),
            sub_result(
                "toolu_sub_update",
                "Updated task #2 status",
                "00000000-0000-4000-8000-000000000094",
                None,
            ),
        ],
    );
    let sub_update_todo = sub_update_events
        .iter()
        .find(|event| matches!(event.kind, EventKind::TodoUpdated { .. }))
        .expect("subagent TaskUpdate emits TodoUpdated");
    assert_eq!(sub_update_todo.scope, None);
    assert_eq!(sub_update_todo.anchor, None);

    let sub_list_events = after(
        &mut adapter,
        &[
            sub_call(
                "toolu_sub_list",
                "TaskList",
                json!({}),
                "00000000-0000-4000-8000-000000000095",
            ),
            sub_result(
                "toolu_sub_list",
                "#1 [pending] main task",
                "00000000-0000-4000-8000-000000000096",
                Some(json!({"tasks": [
                    {"id": "1", "subject": "main task", "status": "pending"}
                ]})),
            ),
        ],
    );
    let sub_list_todo = sub_list_events
        .iter()
        .find(|event| matches!(event.kind, EventKind::TodoUpdated { .. }))
        .expect("subagent TaskList emits TodoUpdated");
    assert_eq!(sub_list_todo.scope, None);
    assert_eq!(sub_list_todo.anchor, None);
}

// --- Usage and limits ----------------------------------------------------------------------

/// What Claude writes when it sends a request to the model.
fn requesting() -> Value {
    json!({"type": "system", "subtype": "status", "status": "requesting"})
}

fn message_start(model: &str) -> Value {
    json!({"type": "stream_event", "parent_tool_use_id": null,
        "event": {"type": "message_start", "message": {"id": "msg_1", "model": model}}})
}

fn message_delta(usage: [u64; 4]) -> Value {
    let [input, cache_read, cache_write, output] = usage;
    json!({"type": "stream_event", "parent_tool_use_id": null, "event": {
        "type": "message_delta", "delta": {"stop_reason": "end_turn"}, "usage": {
            "input_tokens": input, "cache_read_input_tokens": cache_read,
            "cache_creation_input_tokens": cache_write, "output_tokens": output}}})
}

fn result(usage: [u64; 4], total_cost_usd: f64) -> Value {
    let [input, cache_read, cache_write, output] = usage;
    json!({"type": "result", "subtype": "success", "is_error": false, "result": "ok",
        "terminal_reason": "completed", "total_cost_usd": total_cost_usd,
        "usage": {"input_tokens": input, "cache_read_input_tokens": cache_read,
            "cache_creation_input_tokens": cache_write, "output_tokens": output},
        "modelUsage": {"claude-haiku-5-5": {"contextWindow": 200_000, "costUSD": total_cost_usd}}})
}

/// An adapter whose session had cost `total_cost_usd` when the process started.
fn costing(total_cost_usd: f64) -> ClaudeAdapter {
    let mut adapter = common::adapter();
    let [initialize, _, usage, settings] = startup(&mut adapter);
    let cost = answered(
        &usage,
        json!({"session": {"total_cost_usd": total_cost_usd}, "rate_limits": null}),
    );
    let applied = json!({"model": "claude-haiku-5-5", "effort": "high"});
    feed(
        &mut adapter,
        &[
            common::initialize_response(&initialize["request_id"]),
            cost,
            common::settings_response(&settings["request_id"], applied),
        ],
    );
    adapter.drain_outputs();
    adapter
}

fn turn_usage(events: &[Event]) -> Vec<&EventKind> {
    events
        .iter()
        .map(|event| &event.kind)
        .filter(|kind| matches!(kind, EventKind::TurnUsage { .. }))
        .collect()
}

fn used(tokens: [u64; 4], cost_nanos: Option<u64>) -> EventKind {
    used_by("claude-haiku-5-5", tokens, cost_nanos)
}

fn used_by(model: &str, tokens: [u64; 4], cost_nanos: Option<u64>) -> EventKind {
    let [
        input_tokens,
        cache_read_tokens,
        cache_write_tokens,
        output_tokens,
    ] = tokens;
    EventKind::TurnUsage {
        input_tokens,
        cache_read_tokens,
        cache_write_tokens,
        output_tokens,
        model: model.to_owned(),
        cost: cost_nanos.map(|nanos| Cost {
            nanos,
            currency: "USD".to_owned(),
        }),
        speed: None,
    }
}

#[test]
fn a_new_adapter_turns_off_automatic_continue_and_asks_the_cost_so_far() {
    let [initialize, settings, usage, current] = startup(&mut common::adapter());

    assert_eq!(
        initialize["request"],
        json!({"subtype": "initialize", "perTaskStopAffordance": true})
    );
    assert_eq!(
        settings["request"],
        json!({"subtype": "apply_flag_settings",
            "settings": {"autoContinueAtUsageLimit": false}})
    );
    // Without `skip_behaviors` Claude answers before it takes the first prompt.
    assert_eq!(usage["request"], json!({"subtype": "get_usage"}));
    assert_eq!(current["request"], json!({"subtype": "get_settings"}));
}

#[test]
fn the_fixed_settings_are_applied_quietly_and_a_refusal_is_shown() {
    let mut adapter = common::adapter();
    let [_, settings, usage, _] = startup(&mut adapter);

    let applied = answered(&settings, json!({}));
    assert_eq!(after(&mut adapter, &[applied]), []);
    assert_eq!(adapter.drain_outputs(), []);
    // The answer can hold the account's limits, so none of it is passed on.
    let cost = refused(&usage, "not supported");
    assert_eq!(after(&mut adapter, &[cost]), []);

    let mut adapter = common::adapter();
    let [_, settings, _, _] = startup(&mut adapter);
    assert_eq!(
        after(&mut adapter, &[refused(&settings, "no")]),
        [notice(NoticeLevel::Error, "Claude refused: no")]
    );
}

#[test]
fn each_turn_costs_what_it_added_to_the_sessions_total() {
    let mut adapter = costing(0.5);
    after(&mut adapter, &[message_start("claude-haiku-5-5")]);

    let events = after(&mut adapter, &[result([2, 1100, 451, 4], 0.75)]);
    assert_eq!(
        turn_usage(&events),
        [&used([2, 1100, 451, 4], Some(250_000_000))]
    );
    assert_eq!(
        events.last().map(|event| &event.kind),
        Some(&EventKind::TurnFinished {
            outcome: TurnOutcome::Completed
        }),
        "usage belongs to the Turn it is about"
    );

    let mut adapter = restart(&adapter);
    let events = after(&mut adapter, &[result([3, 0, 0, 7], 1.0)]);
    assert_eq!(
        turn_usage(&events),
        [&used([3, 0, 0, 7], Some(250_000_000))]
    );
}

#[test]
fn a_turn_without_a_known_total_has_no_cost() {
    let mut adapter = ready();
    after(&mut adapter, &[message_start("claude-haiku-5-5")]);

    let events = after(&mut adapter, &[result([2, 0, 0, 4], 0.75)]);
    assert_eq!(turn_usage(&events), [&used([2, 0, 0, 4], None)]);

    let events = after(&mut adapter, &[result([2, 0, 0, 4], 0.85)]);
    assert_eq!(
        turn_usage(&events),
        [&used([2, 0, 0, 4], Some(100_000_000))]
    );
}

#[test]
fn a_turn_that_used_nothing_has_no_usage() {
    let mut adapter = costing(0.5);
    after(&mut adapter, &[message_start("claude-haiku-5-5")]);

    let events = after(&mut adapter, &[result([0, 0, 0, 0], 0.5)]);

    assert_eq!(turn_usage(&events), Vec::<&EventKind>::new());
}

/// Compacting costs money, though `usage` counts no tokens for it.
#[test]
fn a_turn_that_only_cost_money_has_usage() {
    let mut adapter = costing(0.5);
    after(&mut adapter, &[message_start("claude-haiku-5-5")]);

    let events = after(&mut adapter, &[result([0, 0, 0, 0], 0.75)]);

    assert_eq!(turn_usage(&events), [&used([0; 4], Some(250_000_000))]);
}

#[test]
fn turn_usage_records_speed_and_leaves_fast_or_mixed_turns_unpriced() {
    // Hand-written frames modeling Claude's `usage.speed` on `message_start`, `assistant`, and
    // `result` (`fast` and `mixed` frames not recorded against live Claude to avoid extra billing).
    let start_with_speed = |id: &str, model: &str, speed: &str| {
        json!({"type": "stream_event", "parent_tool_use_id": null, "event": {
            "type": "message_start",
            "message": {"id": id, "model": model, "usage": {"speed": speed}},
        }})
    };
    let assistant_with_speed = |id: &str, uuid: &str, speed: &str, parent: Option<&str>| {
        json!({"type": "assistant", "parent_tool_use_id": parent, "uuid": uuid, "message": {
            "id": id, "role": "assistant", "content": [{"type": "text", "text": "ok"}],
            "usage": {"speed": speed},
        }})
    };
    let result_with_speed = |tokens: [u64; 4], total_cost_usd: f64, speed: Option<&str>| {
        let mut frame = result(tokens, total_cost_usd);
        if let Some(speed) = speed {
            frame["usage"]["speed"] = json!(speed);
        }
        frame
    };
    let expected = |tokens: [u64; 4], cost_nanos: Option<u64>, speed: &str| {
        let EventKind::TurnUsage {
            input_tokens,
            cache_read_tokens,
            cache_write_tokens,
            output_tokens,
            model,
            cost,
            ..
        } = used_by("claude-opus-5-5", tokens, cost_nanos)
        else {
            unreachable!();
        };
        EventKind::TurnUsage {
            input_tokens,
            cache_read_tokens,
            cache_write_tokens,
            output_tokens,
            model,
            cost,
            speed: Some(speed.to_owned()),
        }
    };

    let mut adapter = costing(0.5);

    // 1. Standard Turn keeps its reported cost.
    after(
        &mut adapter,
        &[start_with_speed("m1", "claude-opus-5-5", "standard")],
    );
    let events = after(
        &mut adapter,
        &[result_with_speed([10, 0, 0, 5], 0.75, Some("standard"))],
    );
    assert_eq!(
        turn_usage(&events),
        [&expected([10, 0, 0, 5], Some(250_000_000), "standard")]
    );

    // 2. Fast Turn is unpriced (`cost: None`), and a Subagent's standard reply does not make it
    // `mixed`, while the session's running cost still advances for the next Turn.
    after(
        &mut adapter,
        &[
            start_with_speed("m2", "claude-opus-5-5", "fast"),
            assistant_with_speed("m2-sub", "a-sub", "standard", Some("toolu_agent")),
        ],
    );
    let mut adapter = restart(&adapter);
    let events = after(
        &mut adapter,
        &[result_with_speed([20, 0, 0, 10], 1.25, Some("fast"))],
    );
    assert_eq!(
        turn_usage(&events),
        [&expected([20, 0, 0, 10], None, "fast")]
    );

    // 3. Following standard Turn reports only its own delta (1.50 - 1.25 = 0.25), proving the
    // unpriced fast Turn advanced `total_cost`.
    after(
        &mut adapter,
        &[assistant_with_speed("m3", "a-3", "standard", None)],
    );
    let events = after(
        &mut adapter,
        &[result_with_speed([5, 0, 0, 2], 1.50, Some("standard"))],
    );
    assert_eq!(
        turn_usage(&events),
        [&expected([5, 0, 0, 2], Some(250_000_000), "standard")]
    );

    // 4. Turn with both `fast` and `standard` top-level replies reports `mixed` and `cost: None`.
    after(
        &mut adapter,
        &[
            start_with_speed("m4a", "claude-opus-5-5", "fast"),
            start_with_speed("m4b", "claude-opus-5-5", "standard"),
        ],
    );
    let events = after(
        &mut adapter,
        &[result_with_speed([30, 0, 0, 15], 2.0, Some("standard"))],
    );
    assert_eq!(
        turn_usage(&events),
        [&expected([30, 0, 0, 15], None, "mixed")]
    );

    // 5. Turn with no reply frames (such as `/compact`) falls back to `result.usage.speed`.
    let events = after(
        &mut adapter,
        &[result_with_speed([0, 0, 0, 0], 2.25, Some("fast"))],
    );
    assert_eq!(turn_usage(&events), [&expected([0; 4], None, "fast")]);
}

fn contexts(events: &[Event]) -> Vec<(u64, Option<u64>)> {
    events
        .iter()
        .filter_map(|event| match event.kind {
            EventKind::ContextUsage {
                used_tokens,
                window_tokens,
            } => Some((used_tokens, window_tokens)),
            _ => None,
        })
        .collect()
}

#[test]
fn the_context_is_counted_after_each_response_and_after_compacting() {
    let mut adapter = ready();
    let events = after(
        &mut adapter,
        &[
            message_start("claude-haiku-5-5"),
            message_delta([2, 1100, 451, 4]),
        ],
    );
    assert_eq!(contexts(&events), [(1557, None)]);

    // The window is only known once a Turn ends.
    let events = after(&mut adapter, &[result([2, 1100, 451, 4], 0.1)]);
    assert_eq!(contexts(&events), [(1557, Some(200_000))]);

    let boundary = json!({"type": "system", "subtype": "compact_boundary",
        "compact_metadata": {"trigger": "manual", "pre_tokens": 1557, "post_tokens": 784}});
    let events = after(&mut restart(&adapter), &[boundary]);
    assert_eq!(contexts(&events), [(784, Some(200_000))]);
    assert!(
        events
            .iter()
            .any(|e| matches!(e.kind, EventKind::Compacted))
    );
}

#[test]
fn a_switch_to_a_larger_window_variant_is_measured_against_it() {
    let mut adapter = ready();
    let named = |model: &str| {
        let mut line = common::init();
        line["model"] = model.into();
        line
    };
    let answer = |model: &str| [message_start(model), message_delta([2, 1100, 451, 4])];
    let mut both = result([2, 1100, 451, 4], 0.1);
    both["modelUsage"] = json!({"claude-sonnet-4-6": {"contextWindow": 200_000},
        "claude-sonnet-4-6[1m]": {"contextWindow": 1_000_000}});
    after(&mut adapter, &[named("claude-sonnet-4-6")]);
    after(&mut adapter, &answer("claude-sonnet-4-6"));
    after(&mut adapter, &[both]);

    // `init` names the variant, and `message_start` the model alone.
    after(&mut adapter, &[named("claude-sonnet-4-6[1m]")]);
    let events = after(&mut adapter, &answer("claude-sonnet-4-6"));
    assert_eq!(contexts(&events), [(1557, Some(1_000_000))]);

    after(&mut adapter, &[named("claude-sonnet-4-6")]);
    let events = after(&mut adapter, &answer("claude-sonnet-4-6"));
    assert_eq!(contexts(&events), [(1557, Some(200_000))]);
}

/// Switches the model through `SetModel` and returns Claude's answer to the settings check that
/// follows, which names `applied_model`.
fn start_switch(adapter: &mut ClaudeAdapter, applied_model: &str) -> Value {
    let model = applied_model.to_owned();
    command(adapter, "switch", CommandBody::SetModel { model });
    let (_, request) = written(adapter);
    feed(adapter, &[answered(&request, Value::Null)]);
    let (_, request) = written(adapter);
    assert_eq!(request["request"], json!({"subtype": "get_settings"}));
    let applied = json!({"applied": {"model": applied_model, "effort": "high"}});
    answered(&request, applied)
}

fn switch_model(adapter: &mut ClaudeAdapter, applied_model: &str) {
    let answer = start_switch(adapter, applied_model);
    feed(adapter, &[answer]);
    let (_, list_req) = written(adapter);
    assert_eq!(list_req["request"], json!({"subtype": "list_models"}));
    after(adapter, &[answered(&list_req, json!({"models": []}))]);
}

/// The window of a variant says nothing about the model's own, which only `result` tells.
#[test]
fn a_switch_from_a_larger_window_variant_waits_for_the_models_own_window() {
    let init = |model: &str| {
        let mut line = common::init();
        line["model"] = model.into();
        line
    };
    let answer = [
        requesting(),
        message_start("claude-sonnet-4-6"),
        message_delta([2, 1100, 451, 4]),
    ];
    let large = json!({"claude-sonnet-4-6[1m]": {"contextWindow": 1_000_000}});
    let both = json!({"claude-sonnet-4-6": {"contextWindow": 200_000},
        "claude-sonnet-4-6[1m]": {"contextWindow": 1_000_000}});
    let ending = |windows: &Value| {
        let mut line = result([2, 1100, 451, 4], 0.1);
        line["modelUsage"] = windows.clone();
        line
    };
    let mut adapter = ready();
    after(&mut adapter, &[init("claude-sonnet-4-6[1m]")]);
    after(&mut adapter, &answer);
    let events = after(&mut adapter, &[ending(&large)]);
    assert_eq!(contexts(&events), [(1557, Some(1_000_000))]);

    // Between Turns, `init` tells of the switch.
    let mut between = restart(&adapter);
    after(&mut between, &[init("claude-sonnet-4-6")]);
    let events = after(&mut between, &answer);
    assert_eq!(contexts(&events), [(1557, None)]);
    let events = after(&mut between, &[ending(&both)]);
    assert_eq!(contexts(&events), [(1557, Some(200_000))]);

    // An idle switch followed by `/clear` doesn't report the old variant's window.
    let mut reset = restart(&adapter);
    switch_model(&mut reset, "claude-sonnet-4-6");
    let events = after(&mut reset, &[conversation_reset(&Value::Null)]);
    assert_eq!(contexts(&events), [(0, None)]);

    // During a Turn only the settings do. The response that is streaming isn't affected.
    after(&mut adapter, &[init("claude-sonnet-4-6[1m]")]);
    after(&mut adapter, &answer[..2]);
    switch_model(&mut adapter, "claude-sonnet-4-6");
    let events = after(&mut adapter, &answer[2..]);
    assert_eq!(contexts(&events), [(1557, Some(1_000_000))]);
    let mut adapter = restart(&adapter);
    let events = after(&mut adapter, &answer);
    assert_eq!(contexts(&events), [(1557, None)]);
    let events = after(&mut adapter, &[ending(&both)]);
    assert_eq!(contexts(&events), [(1557, Some(200_000))]);

    // Switching back to `[1m]` mid-Turn takes effect on the next response too.
    after(&mut adapter, &[init("claude-sonnet-4-6")]);
    after(&mut adapter, &answer[..2]);
    switch_model(&mut adapter, "claude-sonnet-4-6[1m]");
    let events = after(&mut adapter, &answer[2..]);
    assert_eq!(contexts(&events), [(1557, Some(200_000))]);
    let events = after(&mut adapter, &answer);
    assert_eq!(contexts(&events), [(1557, Some(1_000_000))]);
}

/// Two variants of a model, each with its window, in both orders to switch between them.
const SWITCHES: [[(&str, u64); 2]; 2] = [
    [
        ("claude-sonnet-4-6[1m]", 1_000_000),
        ("claude-sonnet-4-6", 200_000),
    ],
    [
        ("claude-sonnet-4-6", 200_000),
        ("claude-sonnet-4-6[1m]", 1_000_000),
    ],
];

/// An adapter in a Turn of `model` that knows the windows of both variants, and the `result` that
/// ends a Turn.
fn in_a_turn_of(model: &str) -> (ClaudeAdapter, Value) {
    let mut init = common::init();
    init["model"] = model.into();
    let mut ending = result([2, 1100, 451, 4], 0.5);
    ending["modelUsage"] = json!({"claude-sonnet-4-6": {"contextWindow": 200_000},
        "claude-sonnet-4-6[1m]": {"contextWindow": 1_000_000}});
    let mut adapter = costing(0.5);
    after(&mut adapter, &[init.clone(), ending.clone(), init]);
    (adapter, ending)
}

/// Claude answers a request with the variant it was sent to, however late the answer starts.
#[test]
fn a_switch_after_a_request_was_sent_leaves_its_response_to_the_old_variant() {
    let response = [
        message_start("claude-sonnet-4-6"),
        message_delta([2, 1100, 451, 4]),
    ];
    for [(old, old_window), (new, new_window)] in SWITCHES {
        // The Turn's first request, or a later one.
        for earlier in [&[][..], &[requesting(), response[0].clone()][..]] {
            let (mut adapter, ending) = in_a_turn_of(old);
            after(&mut adapter, earlier);
            after(&mut adapter, &[requesting()]);
            switch_model(&mut adapter, new);
            let mut adapter = restart(&adapter);
            let events = after(&mut adapter, &response);
            assert_eq!(contexts(&events), [(1557, Some(old_window))], "{old}");

            let mut ended = restart(&adapter);
            let events = after(&mut ended, std::slice::from_ref(&ending));
            assert_eq!(contexts(&events), [], "{old}");
            let usage = used_by(old, [2, 1100, 451, 4], Some(0));
            assert_eq!(turn_usage(&events), [&usage]);

            // The next request goes to the new variant.
            after(&mut adapter, &[requesting()]);
            let events = after(&mut adapter, &response);
            assert_eq!(contexts(&events), [(1557, Some(new_window))], "{new}");
            let events = after(&mut adapter, &[ending]);
            let usage = used_by(new, [2, 1100, 451, 4], Some(0));
            assert_eq!(turn_usage(&events), [&usage]);
        }
    }
}

/// Claude has switched once it accepts the settings, before it says which model applies.
#[test]
fn a_request_sent_before_the_settings_are_told_goes_to_the_new_variant() {
    for [(old, _), (new, new_window)] in SWITCHES {
        let (mut adapter, _) = in_a_turn_of(old);
        let settings = start_switch(&mut adapter, new);
        after(&mut adapter, &[requesting()]);
        let mut adapter = restart(&adapter);
        feed(&mut adapter, &[settings]);
        let (_, list_req) = written(&mut adapter);
        assert_eq!(list_req["request"], json!({"subtype": "list_models"}));
        let response = [
            answered(&list_req, json!({"models": []})),
            message_start("claude-sonnet-4-6"),
            message_delta([2, 1100, 451, 4]),
        ];
        let events = after(&mut adapter, &response);
        assert_eq!(contexts(&events), [(1557, Some(new_window))], "{new}");
    }
}

/// `modelUsage` lists the window under the alias that was asked for.
#[test]
fn an_answer_that_names_the_dated_snapshot_keeps_the_alias() {
    let cases = [
        ("claude-sonnet-4-5", "claude-sonnet-4-5-20250929", true),
        ("claude-sonnet-4-5[1m]", "claude-sonnet-4-5-20250929", true),
        ("claude-sonnet-4", "claude-sonnet-4-5", false),
        ("claude-sonnet-4", "claude-sonnet-4-5-20250929", false),
    ];
    for (selected, answering, is_same) in cases {
        let mut init = common::init();
        init["model"] = selected.into();
        let mut adapter = costing(0.25);
        let response = [
            init,
            requesting(),
            message_start(answering),
            message_delta([2, 1100, 451, 4]),
        ];
        after(&mut adapter, &response);
        let mut ending = result([2, 1100, 451, 4], 0.5);
        ending["modelUsage"] = json!({ selected: {"contextWindow": 200_000} });
        let events = after(&mut adapter, &[ending]);

        let (model, context) = if is_same {
            (selected, vec![(1557, Some(200_000))])
        } else {
            (answering, vec![])
        };
        assert_eq!(contexts(&events), context, "{selected}, {answering}");
        let usage = used_by(model, [2, 1100, 451, 4], Some(250_000_000));
        assert_eq!(turn_usage(&events), [&usage]);
    }
}

#[test]
fn a_subagents_response_doesnt_count_towards_the_context() {
    let mut adapter = ready();
    let mut delta = message_delta([2, 1100, 451, 4]);
    delta["parent_tool_use_id"] = "toolu_a".into();

    assert_eq!(contexts(&after(&mut adapter, &[delta])), []);
}

/// What Claude writes for a request that a usage limit refused.
fn refusal(uuid: &str) -> Value {
    let mut line = assistant(
        "4ec450fa-bdfd-4c53-b782-574170cd4f5c",
        uuid,
        json!({"type": "text", "text": "You've hit your 5-hour limit"}),
    );
    line["error"] = "rate_limit".into();
    line["api_error"] = "usage_limit_reached".into();
    line["api_error_params"] = json!({"rate_limit_info": {"status": "rejected",
        "resetsAt": 1_798_099_200, "rateLimitType": "five_hour", "overageStatus": "rejected",
        "isUsingOverage": false}});
    line
}

#[test]
fn every_refusal_for_a_usage_limit_says_when_it_resets() {
    let mut adapter = ready();
    let limit = EventKind::UsageLimit {
        limit: Some("five_hour".to_owned()),
        resets_at: Some(Timestamp::from_unix_millis(1_798_099_200_000)),
    };
    let lines = [
        refusal("0bec21ec-3f29-48aa-a83a-b73e82f7eb7e"),
        refusal("daf6dcc2-fc73-4693-864e-a49442573406"),
    ];
    for line in lines {
        let events = after(&mut restart(&adapter), std::slice::from_ref(&line));
        assert_eq!(events, after(&mut adapter, &[line]));
        let limits = events.iter().filter(|event| event.kind == limit);
        assert_eq!(limits.count(), 1, "{events:?}");
    }
}

#[test]
fn getting_close_to_a_usage_limit_is_not_reported() {
    let mut adapter = ready();
    let warning = json!({"type": "rate_limit_event", "rate_limit_info": {
        "status": "allowed_warning", "resetsAt": 1_798_099_200, "rateLimitType": "five_hour"}});

    assert_eq!(after(&mut adapter, &[warning]), []);
}

#[test]
fn rate_limit_events_with_utilization_or_rejection_report_rate_limits() {
    let mut adapter = ready();
    let allowed = json!({
        "type": "rate_limit_event",
        "rate_limit_info": {
            "status": "allowed",
            "rateLimitType": "five_hour",
            "utilization": 0.424,
            "resetsAt": 1_798_099_200
        }
    });
    let rejected = json!({
        "type": "rate_limit_event",
        "rate_limit_info": {
            "status": "rejected",
            "rateLimitType": "seven_day",
            "resetsAt": 1_798_500_000
        }
    });
    assert_eq!(
        after(&mut adapter, &[allowed, rejected]),
        [
            Event::new(EventKind::RateLimits {
                windows: vec![UsageWindow {
                    name: "five_hour".to_owned(),
                    used_percent: 42,
                    resets_at: Some(Timestamp::from_unix_millis(1_798_099_200_000)),
                }],
            }),
            Event::new(EventKind::RateLimits {
                windows: vec![UsageWindow {
                    name: "seven_day".to_owned(),
                    used_percent: 100,
                    resets_at: Some(Timestamp::from_unix_millis(1_798_500_000_000)),
                }],
            }),
        ]
    );
}

#[test]
fn get_usage_reports_rate_limit_windows_when_available() {
    let mut adapter = common::adapter();
    let [_, _, usage, _] = startup(&mut adapter);
    let response = answered(
        &usage,
        json!({
            "session": { "total_cost_usd": 0.25 },
            "rate_limits_available": true,
            "rate_limits": {
                "five_hour": { "utilization": 37.6, "resets_at": "2026-12-28T17:00:00Z" },
                "seven_day": { "utilization": 12.0, "resets_at": "2027-01-03T00:00:00Z" },
                "seven_day_opus": null,
                "model_scoped": [
                    { "display_name": "Opus", "utilization": 65.0, "resets_at": "2027-01-03T00:00:00Z" }
                ],
                "extra_usage": {
                    "is_enabled": true,
                    "monthly_limit": 5000,
                    "used_credits": 1250,
                    "utilization": 25.0,
                    "currency": "USD"
                }
            }
        }),
    );
    assert_eq!(
        after(&mut adapter, &[response]),
        [Event::new(EventKind::RateLimits {
            windows: vec![
                UsageWindow {
                    name: "five_hour".to_owned(),
                    used_percent: 38,
                    resets_at: Timestamp::from_rfc3339("2026-12-28T17:00:00Z"),
                },
                UsageWindow {
                    name: "seven_day".to_owned(),
                    used_percent: 12,
                    resets_at: Timestamp::from_rfc3339("2027-01-03T00:00:00Z"),
                },
                UsageWindow {
                    name: "Opus".to_owned(),
                    used_percent: 65,
                    resets_at: Timestamp::from_rfc3339("2027-01-03T00:00:00Z"),
                },
                UsageWindow {
                    name: "extra_usage".to_owned(),
                    used_percent: 25,
                    resets_at: None,
                },
            ],
        })]
    );
}

// --- Title, compacting and Fresh sessions --------------------------------------------------

fn title_changed(title: &str) -> Value {
    json!({"type": "system", "subtype": "session_title_changed", "title": title,
        "session_id": SESSION})
}

#[test]
fn a_rename_is_sent_to_claude_and_reported_once() {
    let mut adapter = ready();

    command(
        &mut adapter,
        "cmd-1",
        CommandBody::Rename {
            title: "Heron".to_owned(),
        },
    );

    let (command_id, request) = written(&mut adapter);
    assert_eq!(command_id, Some(CommandId::new("cmd-1")));
    assert_eq!(
        request["request"],
        json!({"subtype": "rename_session", "title": "Heron"})
    );
    let events = after(
        &mut adapter,
        &[title_changed("Heron"), answered(&request, json!({}))],
    );
    assert_eq!(
        events,
        [Event::new(EventKind::TitleChanged {
            title: "Heron".to_owned()
        })]
    );
    assert_eq!(after(&mut restart(&adapter), &[title_changed("Heron")]), []);
}

/// The message a command sent, as its text and priority.
fn sent(adapter: &mut ClaudeAdapter) -> (Value, Value) {
    let (_, line) = written(adapter);
    assert_eq!(line["type"], "user");
    (
        line["message"]["content"][0]["text"].clone(),
        line["priority"].clone(),
    )
}

#[test]
fn compacting_sends_the_command_once_the_running_turn_ends() {
    let mut adapter = ready();

    command(
        &mut adapter,
        "cmd-1",
        CommandBody::Compact { instructions: None },
    );
    assert_eq!(sent(&mut adapter), (json!("/compact"), json!("later")));

    let instructions = Some("Keep the word.".to_owned());
    command(&mut adapter, "cmd-2", CommandBody::Compact { instructions });
    assert_eq!(
        sent(&mut adapter),
        (json!("/compact Keep the word."), json!("later"))
    );
}

const NEW_SESSION: &str = "011e12ed-6901-4937-a931-662e125eb9d6";

fn conversation_reset(user_message_uuid: &Value) -> Value {
    json!({"type": "conversation_reset", "new_conversation_id": "42cfc7b9-new",
        "trigger": "clear", "user_message_uuid": user_message_uuid, "session_id": SESSION})
}

fn init_of(session_id: &str) -> Value {
    let mut init = common::init();
    init["session_id"] = session_id.into();
    init
}

fn switched(cause: SwitchCause) -> Event {
    Event::new(EventKind::SessionSwitched {
        from: NativeSessionId::new(SESSION),
        to: NativeSessionId::new(NEW_SESSION),
        cause,
    })
}

fn switches(events: Vec<Event>) -> Vec<Event> {
    events
        .into_iter()
        .filter(|event| matches!(event.kind, EventKind::SessionSwitched { .. }))
        .collect()
}

#[test]
fn a_fresh_session_clears_the_conversation_and_follows_claude_to_the_new_one() {
    let mut adapter = ready();

    command(&mut adapter, "cmd-1", CommandBody::FreshSession);

    let (_, line) = written(&mut adapter);
    assert_eq!(line["message"]["content"][0]["text"], "/clear");
    let lines = [conversation_reset(&line["uuid"]), init_of(NEW_SESSION)];
    let mut adapter = restart(&adapter);
    after(&mut adapter, &lines[..1]);
    let mut adapter = restart(&adapter);
    let events = after(&mut adapter, &lines[1..]);
    assert_eq!(switches(events), [switched(SwitchCause::FreshSession)]);

    // Steady resumes the session Claude is in now.
    let resume = HeadlessLaunchRequest::resume("/work", NativeSessionId::new(NEW_SESSION));
    assert!(adapter.headless_launch_spec(&resume).is_ok());
}

#[test]
fn the_prompt_of_a_fresh_session_is_no_turn_and_the_message_after_it_is() {
    let mut adapter = ready();
    command(&mut adapter, "cmd-1", CommandBody::FreshSession);
    let (_, clear) = written(&mut adapter);
    adapter.handle_command(Command::prompt_text(CommandId::new("cmd-2"), "Hi"));
    let (_, message) = written(&mut adapter);
    let echo = |uuid: &Value, content: &str| {
        json!({"type": "user", "uuid": uuid, "isReplay": true, "session_id": NEW_SESSION,
            "parent_tool_use_id": null, "message": {"role": "user", "content": content}})
    };
    let result = |turns: u32| {
        json!({"type": "result", "subtype": "success", "is_error": false, "num_turns": turns,
            "session_id": NEW_SESSION, "result": ""})
    };

    after(
        &mut adapter,
        &[conversation_reset(&clear["uuid"]), init_of(NEW_SESSION)],
    );
    // Steady can be upgraded at any point.
    let mut adapter = restart(&adapter);
    let echoed = after(
        &mut adapter,
        &[echo(&clear["uuid"], "<command-name>/clear</command-name>")],
    );
    assert_eq!(echoed, []);
    let mut adapter = restart(&adapter);
    assert_eq!(after(&mut adapter, &[result(0)]), []);

    let events = after(&mut adapter, &[echo(&message["uuid"], "Hi"), result(1)]);
    let kinds: Vec<_> = events.iter().map(|event| &event.kind).collect();
    assert!(
        matches!(
            kinds.as_slice(),
            [
                EventKind::TurnStarted { .. },
                EventKind::UserMessage { command_id: Some(id), .. },
                ..,
                EventKind::TurnFinished { .. },
            ] if id.as_str() == "cmd-2"
        ),
        "{kinds:?}"
    );
}

#[test]
fn a_fresh_session_that_claude_reports_an_error_for_gives_a_notice_and_no_turn() {
    let mut adapter = ready();
    command(&mut adapter, "cmd-1", CommandBody::FreshSession);
    let (_, clear) = written(&mut adapter);
    after(
        &mut adapter,
        &[conversation_reset(&clear["uuid"]), init_of(NEW_SESSION)],
    );

    let failed = json!({"type": "result", "subtype": "success", "is_error": true, "num_turns": 0,
        "session_id": NEW_SESSION, "result": "a hook failed"});
    let events = after(&mut adapter, &[failed]);

    let [
        Event {
            kind: EventKind::Notice { text, .. },
            ..
        },
    ] = events.as_slice()
    else {
        panic!("{events:?}");
    };
    assert!(text.ends_with("a hook failed"), "{text}");
}

#[test]
fn a_reset_that_stead_didnt_ask_for_moved_by_itself() {
    let mut adapter = ready();
    command(&mut adapter, "cmd-1", CommandBody::FreshSession);
    let (_, clear_line) = written(&mut adapter);

    let events = after(
        &mut adapter,
        &[conversation_reset(&Value::Null), init_of(NEW_SESSION)],
    );
    assert_eq!(switches(events), [switched(SwitchCause::Harness)]);

    // A queued Fresh session keeps its cause after an unrelated reset (with or without a uuid).
    let third = "011e12ed-6901-4937-a931-662e125eb9d7";
    let events = after(
        &mut adapter,
        &[
            conversation_reset(&json!("other-user-clear")),
            init_of(SESSION),
        ],
    );
    assert_eq!(
        switches(events),
        [Event::new(EventKind::SessionSwitched {
            from: NativeSessionId::new(NEW_SESSION),
            to: NativeSessionId::new(SESSION),
            cause: SwitchCause::Harness,
        })]
    );

    let events = after(
        &mut adapter,
        &[conversation_reset(&clear_line["uuid"]), init_of(third)],
    );
    assert_eq!(
        switches(events),
        [Event::new(EventKind::SessionSwitched {
            from: NativeSessionId::new(SESSION),
            to: NativeSessionId::new(third),
            cause: SwitchCause::FreshSession,
        })]
    );
}

#[test]
fn two_queued_fresh_sessions_both_report_fresh_session() {
    let mut adapter = ready();
    command(&mut adapter, "cmd-1", CommandBody::FreshSession);
    let (_, first_clear) = written(&mut adapter);
    command(&mut adapter, "cmd-2", CommandBody::FreshSession);
    let (_, second_clear) = written(&mut adapter);
    let third = "011e12ed-6901-4937-a931-662e125eb9d7";

    let events = after(
        &mut adapter,
        &[
            conversation_reset(&first_clear["uuid"]),
            init_of(NEW_SESSION),
        ],
    );
    assert_eq!(switches(events), [switched(SwitchCause::FreshSession)]);

    let mut adapter = restart(&adapter);
    let events = after(
        &mut adapter,
        &[conversation_reset(&second_clear["uuid"]), init_of(third)],
    );
    assert_eq!(
        switches(events),
        [Event::new(EventKind::SessionSwitched {
            from: NativeSessionId::new(NEW_SESSION),
            to: NativeSessionId::new(third),
            cause: SwitchCause::FreshSession,
        })]
    );
}

#[test]
fn a_fresh_session_starts_with_nothing_in_it() {
    let mut adapter = costing(0.5);
    after(&mut adapter, &[title_changed("Heron")]);
    create(&mut adapter, 1, "alpha");
    after(
        &mut adapter,
        &[
            message_start("claude-haiku-5-5"),
            message_delta([2, 1100, 451, 4]),
            result([2, 1100, 451, 4], 0.75),
        ],
    );

    let events = after(&mut adapter, &[conversation_reset(&Value::Null)]);
    assert_eq!(contexts(&events), [(0, Some(200_000))]);
    assert_eq!(todos(events), [Vec::new()]);

    // Claude gives the new session its title again, and counts its cost from nothing.
    let events = after(&mut adapter, &[title_changed("Heron")]);
    assert_eq!(events.len(), 1, "{events:?}");
    let events = after(&mut adapter, &[result([1, 0, 0, 1], 0.25)]);
    assert_eq!(
        turn_usage(&events),
        [&used([1, 0, 0, 1], Some(250_000_000))]
    );
}

/// A process that just resumed the session knows neither what was in the context nor the
/// todo list, `TodoWrite`'s included, so a Fresh session empties both regardless.
#[test]
fn a_fresh_session_empties_what_the_process_never_saw() {
    let mut adapter = ready();

    let events = after(&mut adapter, &[conversation_reset(&Value::Null)]);

    assert_eq!(contexts(&events), [(0, None)]);
    assert_eq!(todos(events), [Vec::new()]);
}

// --- One-shots -----------------------------------------------------------------------------

fn one_shot(prompt: &str) -> OneShotLaunchRequest {
    OneShotLaunchRequest {
        cwd: "/work".into(),
        model: "haiku".to_owned(),
        prompt: prompt.to_owned(),
        state_dir: None,
        profile: LaunchProfile::default(),
    }
}

#[test]
fn a_one_shot_asks_the_chosen_model_without_tools_or_a_session() {
    let mut request = one_shot("Name this thread.");
    request.profile.home_dir = Some("/homes/work".into());
    request.profile.extra_args = vec!["--model".to_owned(), "opus".to_owned()];

    let spec = common::adapter().one_shot_launch_spec(&request).unwrap();

    assert_eq!(spec.binary, PathBuf::from("claude"));
    assert_eq!(spec.cwd, PathBuf::from("/work"));
    assert_eq!(spec.env["CLAUDE_CONFIG_DIR"], "/homes/work");
    assert_eq!(spec.env["CLAUDE_CODE_DISABLE_FILE_MENTIONS"], "1");
    assert_eq!(
        spec.args,
        [
            "--model",
            "opus",
            "-p",
            "--output-format",
            "json",
            "--no-session-persistence",
            "--safe-mode",
            "--strict-mcp-config",
            "--disable-slash-commands",
            "--tools",
            "",
            "--model",
            "haiku",
            "--",
            "Name this thread.",
        ]
    );
}

#[test]
fn a_one_shot_prompt_is_never_a_command() {
    let spec = common::adapter()
        .one_shot_launch_spec(&one_shot("/clear is broken"))
        .unwrap();

    assert_eq!(spec.args.last().unwrap(), " /clear is broken");
}

#[test]
fn a_one_shot_prints_its_answer() {
    let stdout = br#"{"type":"result","subtype":"success","is_error":false,"result":"A heron\n"}
"#;

    assert_eq!(
        common::adapter().parse_one_shot(stdout),
        Ok("A heron".to_owned())
    );
}

#[test]
fn a_one_shot_that_failed_says_why() {
    let cases: [(&[u8], OutputError); 4] = [
        (
            br#"{"type":"result","subtype":"success","is_error":true,"result":"API Error: 400"}"#,
            OutputError::Failed("API Error: 400".to_owned()),
        ),
        (
            br#"{"type":"result","subtype":"error_during_execution","is_error":true}"#,
            OutputError::Failed("error_during_execution".to_owned()),
        ),
        (
            br#"{"type":"result","subtype":"success","is_error":false,"result":" "}"#,
            OutputError::Malformed("the answer has no text".to_owned()),
        ),
        (
            b"Not logged in",
            OutputError::Malformed("it has no result".to_owned()),
        ),
    ];
    for (stdout, error) in cases {
        assert_eq!(common::adapter().parse_one_shot(stdout), Err(error));
    }
}

// --- Tested versions -------------------------------------------------------------------------

#[test]
fn an_untested_version_is_noticed_once_and_still_runs() {
    let mut adapter = common::adapter();
    let [initialize, ..] = startup(&mut adapter);
    let mut response = common::initialize_response(&initialize["request_id"]);
    response["response"]["response"]["claude_code_version"] = "2.2.0".into();

    let events = after(&mut adapter, &[response]);

    let text = "Claude Code 2.2.0 is outside the versions Stead was tested with (2.1.348). \
                It still runs, but some things may not work.";
    let notices: Vec<_> = events
        .iter()
        .filter(|event| matches!(event.kind, EventKind::Notice { .. }))
        .collect();
    assert_eq!(notices, [&notice(NoticeLevel::Warning, text)]);

    let mut adapter = restart(&adapter);
    let mut init = common::init();
    init["claude_code_version"] = "2.2.0".into();
    let events = after(&mut adapter, &[init]);
    assert!(
        !events
            .iter()
            .any(|event| matches!(event.kind, EventKind::Notice { .. })),
        "{events:?}"
    );
    command(&mut adapter, "cmd-1", CommandBody::Interrupt);
    assert_eq!(written(&mut adapter).1["request"]["subtype"], "interrupt");
}

// --- Mid-stream resume ---------------------------------------------------------------------

#[test]
fn resuming_mid_stream_across_subagent_usage_limit_and_reset_matches() {
    let mut start = costing(0.5);
    command(&mut start, "cmd-1", CommandBody::FreshSession);
    let (_, clear_line) = written(&mut start);
    let lines = [
        agent_call("toolu_a"),
        task_started("task-a", "toolu_a"),
        from_subagent(
            "task-a",
            "toolu_a",
            "00000000-0000-4000-8000-000000000011",
            json!({"type": "text", "text": "49 — done"}),
        ),
        task_notification("task-a", "toolu_a", "completed", "49"),
        message_start("claude-haiku-5-5"),
        message_delta([2, 1100, 451, 4]),
        refusal("0bec21ec-3f29-48aa-a83a-b73e82f7eb7e"),
        result([2, 1100, 451, 4], 0.75),
        title_changed("Heron notes"),
        conversation_reset(&clear_line["uuid"]),
        init_of(NEW_SESSION),
    ];
    let records: Vec<Vec<u8>> = lines
        .iter()
        .map(|line| format!("{line}\n").into_bytes())
        .collect();
    let bytes = records.concat();

    let mut uninterrupted = start.clone();
    uninterrupted.feed_output(OutputStream::Stdout, &bytes);
    let expected = uninterrupted.drain_outputs();
    assert!(
        expected.iter().any(|out| matches!(
            out,
            stead_harness::adapter::AdapterOutput::Event {
                event: Event {
                    kind: EventKind::UsageLimit { .. },
                    ..
                }
            }
        )),
        "{expected:?}"
    );
    assert!(
        expected.iter().any(|out| matches!(
            out,
            stead_harness::adapter::AdapterOutput::Event {
                event: Event {
                    kind: EventKind::SessionSwitched {
                        cause: SwitchCause::FreshSession,
                        ..
                    },
                    ..
                }
            }
        )),
        "{expected:?}"
    );

    for split in 0..=records.len() {
        let mut adapter = start.clone();
        for record in &records[..split] {
            adapter.feed_output(OutputStream::Stdout, record);
        }
        let mut actual = adapter.drain_outputs();
        let mut restored = restart(&adapter);
        for record in &records[split..] {
            restored.feed_output(OutputStream::Stdout, record);
        }
        actual.extend(restored.drain_outputs());
        assert_eq!(actual, expected, "resuming at record {split}");
    }

    let inside_character = |split: &usize| bytes[*split] & 0b1100_0000 == 0b1000_0000;
    let splits = (0..bytes.len()).filter(|split| split % 17 == 0 || inside_character(split));
    for split in splits {
        let mut adapter = start.clone();
        adapter.feed_output(OutputStream::Stdout, &bytes[..split]);
        let mut restored = restart(&adapter);
        restored.feed_output(OutputStream::Stdout, &bytes[split..]);
        assert_eq!(
            restored.drain_outputs(),
            expected,
            "resuming at byte {split}"
        );
    }
}
