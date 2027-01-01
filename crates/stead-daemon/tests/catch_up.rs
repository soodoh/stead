//! Seam 1 tests for external-writer detection and catch-up: a real Steady, real `steady hold`
//! holders, and `stead-fake-harness` / scripted harnesses driven through `stead-client`.

mod common;

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use common::claude::{FakeClaude, Follower, outcomes, says, session_after, shape};
use common::pi::{FakePi, pi_scenario};
use common::{Home, PATIENCE, wait_for};
use serde_json::{Value, json};
use stead_daemon::database::{Database, MIGRATIONS};
use stead_daemon::serve::Options;
use stead_daemon::session::SteadyRequests;
use stead_fake_harness::Scenario;
use stead_harness::CommandBody;
use stead_protocol::Timestamp;
use stead_protocol::thread::ThreadOptions;
use stead_protocol::thread_log::{Item, ItemKind, Origin, ThreadId};

fn options(home: &Home) -> Options {
    Options {
        requests: Arc::new(SteadyRequests),
        ..home.options()
    }
}

fn user_home(home: &Home) -> PathBuf {
    home.claude().with_file_name("user")
}

fn claude_transcript_path(home: &Home, session_id: &str) -> PathBuf {
    user_home(home)
        .join(".claude/projects/-work")
        .join(format!("{session_id}.jsonl"))
}

fn pi_session_path(home: &Home, session_id: &str) -> PathBuf {
    user_home(home)
        .join(".pi/agent/sessions/--work--")
        .join(format!("2026-12-24T00-00-00-000Z_{session_id}.jsonl"))
}

fn write_jsonl(path: &Path, lines: &[Value]) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    let content: String = lines.iter().map(|line| format!("{line}\n")).collect();
    fs::write(path, content).unwrap();
}

fn claude_at(second: u32) -> String {
    format!("2026-12-24T10:{:02}:{:02}.000Z", second / 60, second % 60)
}

fn claude_user(
    session_id: &str,
    uuid: &str,
    parent: Option<&str>,
    second: u32,
    text: &str,
) -> Value {
    json!({
        "type": "user",
        "uuid": uuid,
        "parentUuid": parent,
        "timestamp": claude_at(second),
        "sessionId": session_id,
        "cwd": "/",
        "isSidechain": false,
        "version": "2.1.348",
        "message": { "role": "user", "content": text },
    })
}

fn claude_assistant(
    session_id: &str,
    uuid: &str,
    parent: &str,
    second: u32,
    message_id: &str,
    text: &str,
) -> Value {
    json!({
        "type": "assistant",
        "uuid": uuid,
        "parentUuid": parent,
        "timestamp": claude_at(second),
        "sessionId": session_id,
        "cwd": "/",
        "isSidechain": false,
        "version": "2.1.348",
        "message": {
            "id": message_id,
            "role": "assistant",
            "model": "claude-sonnet-4-6",
            "content": [{ "type": "text", "text": text }],
            "stop_reason": "end_turn",
        },
    })
}

fn claude_task_notification(
    session_id: &str,
    uuid: &str,
    parent: &str,
    second: u32,
    task_id: &str,
    summary: &str,
) -> Value {
    json!({
        "type": "user",
        "uuid": uuid,
        "parentUuid": parent,
        "timestamp": claude_at(second),
        "sessionId": session_id,
        "cwd": "/",
        "isSidechain": false,
        "version": "2.1.348",
        "origin": { "kind": "task-notification" },
        "promptSource": "system",
        "message": {
            "role": "user",
            "content": format!(
                "<task-notification><task-id>{task_id}</task-id><status>completed</status><summary>{summary}</summary></task-notification>"
            ),
        },
    })
}

fn pi_header(session_id: &str, parent_session: Option<&Path>) -> Value {
    let mut header = json!({
        "type": "session",
        "version": 3,
        "id": session_id,
        "timestamp": "2026-12-24T10:00:00.000Z",
        "cwd": "/",
    });
    if let Some(parent) = parent_session {
        header["parentSession"] = json!(parent.to_string_lossy());
    }
    header
}

fn pi_user(id: &str, parent: Option<&str>, text: &str) -> Value {
    json!({
        "type": "message",
        "id": id,
        "parentId": parent,
        "timestamp": "2026-12-24T10:00:01.000Z",
        "message": { "role": "user", "content": text, "timestamp": 1 },
    })
}

fn pi_assistant_text(id: &str, parent: &str, text: &str) -> Value {
    json!({
        "type": "message",
        "id": id,
        "parentId": parent,
        "timestamp": "2026-12-24T10:00:02.000Z",
        "message": {
            "role": "assistant",
            "content": [{ "type": "text", "text": text }],
            "provider": "scripted",
            "model": "small",
            "stopReason": "stop",
            "timestamp": 2,
        },
    })
}

fn pi_assistant_tool_call(id: &str, parent: &str, call_id: &str) -> Value {
    json!({
        "type": "message",
        "id": id,
        "parentId": parent,
        "timestamp": "2026-12-24T10:00:02.000Z",
        "message": {
            "role": "assistant",
            "content": [{
                "type": "toolCall",
                "id": call_id,
                "name": "bash",
                "arguments": { "command": "echo hi" },
            }],
            "provider": "scripted",
            "model": "small",
            "stopReason": "toolUse",
            "timestamp": 2,
        },
    })
}

fn pi_tool_result(id: &str, parent: &str, call_id: &str, text: &str) -> Value {
    json!({
        "type": "message",
        "id": id,
        "parentId": parent,
        "timestamp": "2026-12-24T10:00:03.000Z",
        "message": {
            "role": "toolResult",
            "toolCallId": call_id,
            "toolName": "bash",
            "content": [{ "type": "text", "text": text }],
            "isError": false,
            "timestamp": 3,
        },
    })
}

fn wait_for_no_process(home: &Home) {
    wait_for("the stale process to exit", || {
        home.holder_sockets().is_empty().then_some(())
    });
}

fn anchor_of(items: &[Item], predicate: impl Fn(&ItemKind) -> bool) -> String {
    items
        .iter()
        .rev()
        .find(|item| predicate(&item.kind))
        .and_then(|item| item.anchor.as_ref())
        .map(|anchor| anchor.as_str().to_owned())
        .expect("expected an anchored item")
}

fn set_pending_rewind(home: &Home, thread_id: &ThreadId, anchor_uuid: &str) {
    let db = rusqlite::Connection::open(home.paths().database()).unwrap();
    db.busy_timeout(PATIENCE).unwrap();
    let payload = json!({ "kind": "claude_uuid", "value": anchor_uuid }).to_string();
    db.execute(
        "UPDATE harness_sessions SET pending_rewind = ?2 WHERE thread_id = ?1",
        rusqlite::params![thread_id.as_str(), payload],
    )
    .unwrap();
}

fn queue_outbox_command(home: &Home, thread_id: &ThreadId, command_id: &str, body: &CommandBody) {
    let db = rusqlite::Connection::open(home.paths().database()).unwrap();
    db.busy_timeout(PATIENCE).unwrap();
    let payload = serde_json::to_string(body).unwrap();
    db.execute(
        "INSERT INTO outbox (command_id, thread_id, body) VALUES (?1, ?2, ?3)",
        rusqlite::params![command_id, thread_id.as_str(), payload],
    )
    .unwrap();
}

fn wait_for_empty_outbox(home: &Home, thread_id: &ThreadId) {
    wait_for("the outbox to drain", || {
        let db = rusqlite::Connection::open(home.paths().database()).ok()?;
        let _ = db.busy_timeout(PATIENCE);
        let count: i64 = db
            .query_row(
                "SELECT count(*) FROM outbox WHERE thread_id = ?1",
                [thread_id.as_str()],
                |row| row.get(0),
            )
            .ok()?;
        (count == 0).then_some(())
    });
}

#[test]
fn external_turns_are_detected_before_a_turn_and_replace_a_stale_headless_process() {
    let home = Home::new();
    let claude = FakeClaude::install(&home, &Scenario::claude().with_turn(says("One")));
    let _steady = home.start(options(&home));
    let thread = Follower::of_a_new_thread(&home);

    thread.send("First");
    let after_turn_1 = thread.wait_for_turns(1);
    assert_eq!(
        home.holder_sockets().len(),
        1,
        "headless process stays alive"
    );

    let session_id = session_after(&claude.launches()[0].1, "--session-id").unwrap();
    let u1 = anchor_of(&after_turn_1, |k| matches!(k, ItemKind::UserMessage { .. }));
    let a1 = anchor_of(&after_turn_1, |k| {
        matches!(k, ItemKind::AssistantMessage { .. })
    });

    // Simulate another program (such as `claude --resume`) appending a Turn to the same session.
    let transcript = claude_transcript_path(&home, &session_id);
    write_jsonl(
        &transcript,
        &[
            claude_user(&session_id, &u1, None, 1, "First"),
            claude_assistant(&session_id, &a1, &u1, 2, "msg_1", "One"),
            claude_user(&session_id, "u-ext-1", Some(&a1), 10, "From terminal"),
            claude_assistant(
                &session_id,
                "a-ext-1",
                "u-ext-1",
                11,
                "msg_ext_1",
                "External reply",
            ),
        ],
    );

    // Prepare the scenario for the replacement process and send the next Turn without opening any
    // new View first.
    claude.script(&Scenario::claude().with_turn(says("Two")));
    thread.send("Second");
    let items = thread.wait_for_turns(3);

    assert_eq!(
        shape(&items),
        [
            "user: First",
            "started",
            "assistant: One",
            "context: 10/None",
            "completed",
            "ExternalCatchUp",
            "started",
            "user: From terminal",
            "assistant: External reply",
            "completed",
            "user: Second",
            "started",
            "assistant: Two",
            "context: 10/None",
            "completed",
        ]
    );
    assert_eq!(items[5].kind, ItemKind::ExternalCatchUp);
    assert_eq!(items[5].origin, Origin::Live);
    assert_eq!(items[5].turn_id, None);
    for item in &items[6..=9] {
        assert_eq!(item.origin, Origin::External, "{item:?}");
        assert_eq!(item.session_index, 0);
    }
    for item in &items[10..] {
        assert_eq!(item.origin, Origin::Live, "{item:?}");
    }

    let launches = claude.launches();
    assert_eq!(launches.len(), 2, "stale headless process must be replaced");
    assert_eq!(
        session_after(&launches[1].1, "--resume").as_deref(),
        Some(session_id.as_str())
    );
    assert_eq!(
        claude.received(),
        ["initialize", "First", "initialize", "Second"],
        "stale process must never receive the next Turn's prompt"
    );
}

#[test]
fn external_turns_are_detected_on_view_open_and_replace_a_stale_headless_process() {
    let home = Home::new();
    let claude = FakeClaude::install(&home, &Scenario::claude().with_turn(says("One")));
    let _steady = home.start(options(&home));
    let thread = Follower::of_a_new_thread(&home);

    thread.send("First");
    let after_turn_1 = thread.wait_for_turns(1);
    assert_eq!(home.holder_sockets().len(), 1);

    let session_id = session_after(&claude.launches()[0].1, "--session-id").unwrap();
    let u1 = anchor_of(&after_turn_1, |k| matches!(k, ItemKind::UserMessage { .. }));
    let a1 = anchor_of(&after_turn_1, |k| {
        matches!(k, ItemKind::AssistantMessage { .. })
    });
    write_jsonl(
        &claude_transcript_path(&home, &session_id),
        &[
            claude_user(&session_id, &u1, None, 1, "First"),
            claude_assistant(&session_id, &a1, &u1, 2, "msg_1", "One"),
            claude_user(&session_id, "u-ext-view", Some(&a1), 10, "In terminal"),
            claude_assistant(
                &session_id,
                "a-ext-view",
                "u-ext-view",
                11,
                "msg_ext_view",
                "CLI reply",
            ),
        ],
    );

    // Opening a View with a tail window (just as `stead` does) triggers catch-up immediately.
    let (viewer, _) = home.connect();
    let tail_sub = viewer.subscribe_thread_log_tail(thread.thread_id.clone(), 50);
    let view_items = wait_for("View snapshot with caught-up items", || {
        let (_, items) = viewer.thread_log(tail_sub)?;
        (outcomes(items.as_slice()).len() == 2).then(|| items.as_slice().to_vec())
    });
    assert_eq!(
        shape(&view_items),
        [
            "user: First",
            "started",
            "assistant: One",
            "context: 10/None",
            "completed",
            "ExternalCatchUp",
            "started",
            "user: In terminal",
            "assistant: CLI reply",
            "completed",
        ]
    );
    assert_eq!(view_items[5].origin, Origin::Live);
    for item in &view_items[6..=9] {
        assert_eq!(item.origin, Origin::External);
    }

    // The stale headless process is replaced immediately even before another Turn is sent.
    wait_for_no_process(&home);

    // Opening another View with no further external writes does not duplicate anything.
    let (second_viewer, _) = home.connect();
    let second = Follower::follow(second_viewer, thread.thread_id.clone());
    assert_eq!(second.wait_for_turns(2), view_items);

    // The next Turn launches a fresh resumed process.
    claude.script(&Scenario::claude().with_turn(says("After view")));
    thread.send("Third");
    let final_items = thread.wait_for_turns(3);
    assert_eq!(
        shape(&final_items)[10..],
        [
            "user: Third",
            "started",
            "assistant: After view",
            "context: 10/None",
            "completed"
        ]
    );
    assert_eq!(claude.launches().len(), 2);
}

#[test]
fn no_growth_keeps_the_running_process_and_writes_no_catch_up_item() {
    let home = Home::new();
    let scenario = Scenario::claude()
        .with_turn(says("One"))
        .with_turn(says("Two"));
    let claude = FakeClaude::install(&home, &scenario);
    let _steady = home.start(options(&home));
    let thread = Follower::of_a_new_thread(&home);

    thread.send("First");
    let after_turn_1 = thread.wait_for_turns(1);
    let session_id = session_after(&claude.launches()[0].1, "--session-id").unwrap();
    let u1 = anchor_of(&after_turn_1, |k| matches!(k, ItemKind::UserMessage { .. }));
    let a1 = anchor_of(&after_turn_1, |k| {
        matches!(k, ItemKind::AssistantMessage { .. })
    });

    // Session file exists on disk, matching Turn 1 with zero growth past `a1`.
    write_jsonl(
        &claude_transcript_path(&home, &session_id),
        &[
            claude_user(&session_id, &u1, None, 1, "First"),
            claude_assistant(&session_id, &a1, &u1, 2, "msg_1", "One"),
        ],
    );

    // Opening a new View sees no growth and leaves the running process alone.
    let (viewer, _) = home.connect();
    let other = Follower::follow(viewer, thread.thread_id.clone());
    assert_eq!(other.wait_for_turns(1), after_turn_1);
    assert_eq!(home.holder_sockets().len(), 1);

    // Sending Turn 2 reuses the exact same process and writes no ExternalCatchUp item.
    thread.send("Second");
    let items = thread.wait_for_turns(2);
    assert_eq!(
        shape(&items),
        [
            "user: First",
            "started",
            "assistant: One",
            "context: 10/None",
            "completed",
            "user: Second",
            "started",
            "assistant: Two",
            "context: 10/None",
            "completed",
        ]
    );
    assert_eq!(claude.launches().len(), 1);
}

#[test]
fn a_session_moved_by_another_program_is_not_followed() {
    let home = Home::new();
    let mut scenario = Scenario::claude().with_turn(says("One"));
    scenario.exit_after_turns = true;
    let claude = FakeClaude::install(&home, &scenario);
    let pi = FakePi::install(&home, &pi_scenario(&["Pi one", "Pi two"]));
    let _steady = home.start(options(&home));

    // --- Claude: another program runs `/branch` and `/clear` into new sessions ---
    let claude_thread = Follower::of_a_new_thread(&home);
    claude_thread.send("First");
    let c1 = claude_thread.wait_for_turns(1);
    wait_for_no_process(&home);
    let c_session = session_after(&claude.launches()[0].1, "--session-id").unwrap();
    let u1 = anchor_of(&c1, |k| matches!(k, ItemKind::UserMessage { .. }));
    let a1 = anchor_of(&c1, |k| matches!(k, ItemKind::AssistantMessage { .. }));

    // Current session did not grow.
    write_jsonl(
        &claude_transcript_path(&home, &c_session),
        &[
            claude_user(&c_session, &u1, None, 1, "First"),
            claude_assistant(&c_session, &a1, &u1, 2, "msg_1", "One"),
        ],
    );
    // Sibling `/branch` session pointing at `c_session` via `forkedFrom`, plus a `/clear` session.
    let branched_id = "22222222-2222-4222-8222-222222222222";
    let mut copied_a1 = claude_assistant(branched_id, "b-a1", &u1, 2, "msg_1", "One");
    copied_a1["forkedFrom"] = json!({ "sessionId": c_session, "messageUuid": a1 });
    write_jsonl(
        &claude_transcript_path(&home, branched_id),
        &[
            copied_a1,
            claude_user(branched_id, "b-u2", Some("b-a1"), 10, "Branched prompt"),
            claude_assistant(branched_id, "b-a2", "b-u2", 11, "msg_b2", "Branched reply"),
        ],
    );
    let cleared_id = "33333333-3333-4333-8333-333333333333";
    write_jsonl(
        &claude_transcript_path(&home, cleared_id),
        &[
            claude_user(cleared_id, "c-u1", None, 20, "Cleared prompt"),
            claude_assistant(cleared_id, "c-a1", "c-u1", 21, "msg_c1", "Cleared reply"),
        ],
    );

    let (viewer, _) = home.connect();
    let check_view = Follower::follow(viewer, claude_thread.thread_id.clone());
    assert_eq!(check_view.wait_for_turns(1), c1);

    let mut next = Scenario::claude().with_turn(says("Two"));
    next.exit_after_turns = true;
    claude.script(&next);
    claude_thread.send("Second");
    let c2 = claude_thread.wait_for_turns(2);
    assert!(
        !c2.iter().any(|item| item.kind == ItemKind::ExternalCatchUp),
        "must not import branched or cleared sessions: {:#?}",
        shape(&c2)
    );
    assert_eq!(
        session_after(&claude.launches()[1].1, "--resume").as_deref(),
        Some(c_session.as_str()),
        "Thread must stay on its current Claude session"
    );

    // --- pi: another program runs `/fork` or `/new` into another session file ---
    let pi_options = ThreadOptions {
        profile: Some("pi".to_owned()),
        ..ThreadOptions::default()
    };
    let pi_thread = Follower::of_a_new_thread_with(home.connect().0, Some(pi_options));
    pi_thread.send("Pi first");
    let p1 = pi_thread.wait_for_turns(1);
    let p_session = session_after(&pi.launches()[0].1, "--session-id").unwrap();
    let pu1 = anchor_of(&p1, |k| matches!(k, ItemKind::UserMessage { .. }));
    let pa1 = anchor_of(&p1, |k| matches!(k, ItemKind::AssistantMessage { .. }));

    let p_path = pi_session_path(&home, &p_session);
    write_jsonl(
        &p_path,
        &[
            pi_header(&p_session, None),
            pi_user(&pu1, None, "Pi first"),
            pi_assistant_text(&pa1, &pu1, "Pi one"),
        ],
    );
    // Forked pi session referencing `p_path` via `parentSession`.
    let pi_fork_id = "44444444-4444-4444-8444-444444444444";
    write_jsonl(
        &pi_session_path(&home, pi_fork_id),
        &[
            pi_header(pi_fork_id, Some(&p_path)),
            pi_user(&pu1, None, "Pi first"),
            pi_assistant_text(&pa1, &pu1, "Pi one"),
            pi_user("pf-u2", Some(&pa1), "Forked pi prompt"),
            pi_assistant_text("pf-a2", "pf-u2", "Forked pi reply"),
        ],
    );

    let (pi_viewer, _) = home.connect();
    assert_eq!(
        Follower::follow(pi_viewer, pi_thread.thread_id.clone()).wait_for_turns(1),
        p1
    );
    pi_thread.send("Pi second");
    let p2 = pi_thread.wait_for_turns(2);
    assert!(
        !p2.iter().any(|item| item.kind == ItemKind::ExternalCatchUp),
        "must not follow pi /fork or /new"
    );
    assert_eq!(
        pi.launches().len(),
        1,
        "pi process stayed on current session"
    );
}

#[test]
fn external_turns_added_while_a_claude_rewind_cut_is_pending_are_imported_and_never_cut_away() {
    // 1. Control check: with a pending Rewind cut and NO external writes, the next launch passes
    //    `--resume-session-at <cut>`, and once that Turn persists, the cut clears.
    {
        let home = Home::new();
        let mut scenario = Scenario::claude()
            .with_turn(says("One"))
            .with_turn(says("Two"));
        scenario.exit_after_turns = true;
        let claude = FakeClaude::install(&home, &scenario);
        let _steady = home.start(options(&home));
        let thread = Follower::of_a_new_thread(&home);

        thread.send("First");
        let after_1 = thread.wait_for_turns(1);
        thread.send("Second");
        let after_2 = thread.wait_for_turns(2);
        wait_for_no_process(&home);

        let session_id = session_after(&claude.launches()[0].1, "--session-id").unwrap();
        let u1 = anchor_of(&after_1, |k| matches!(k, ItemKind::UserMessage { .. }));
        let a1 = anchor_of(&after_1, |k| matches!(k, ItemKind::AssistantMessage { .. }));
        let u2 = anchor_of(&after_2, |k| matches!(k, ItemKind::UserMessage { .. }));
        let a2 = anchor_of(&after_2, |k| matches!(k, ItemKind::AssistantMessage { .. }));

        write_jsonl(
            &claude_transcript_path(&home, &session_id),
            &[
                claude_user(&session_id, &u1, None, 1, "First"),
                claude_assistant(&session_id, &a1, &u1, 2, "msg_1", "One"),
                claude_user(&session_id, &u2, Some(&a1), 3, "Second"),
                claude_assistant(&session_id, &a2, &u2, 4, "msg_2", "Two"),
            ],
        );
        set_pending_rewind(&home, &thread.thread_id, &a1);

        let mut after_cut = Scenario::claude().with_turn(says("Rewound reply"));
        after_cut.exit_after_turns = true;
        claude.script(&after_cut);
        thread.send("From a1");
        let after_3 = thread.wait_for_turns(3);
        wait_for_no_process(&home);

        let launches = claude.launches();
        assert_eq!(
            session_after(&launches[1].1, "--resume-session-at").as_deref(),
            Some(a1.as_str()),
            "pending rewind cut must be passed when no external Turns arrived"
        );

        // Real Claude persists the post-rewind Turn as a child of `a1` on disk.
        let u3 = anchor_of(&after_3, |k| matches!(k, ItemKind::UserMessage { .. }));
        let a3 = anchor_of(&after_3, |k| matches!(k, ItemKind::AssistantMessage { .. }));
        write_jsonl(
            &claude_transcript_path(&home, &session_id),
            &[
                claude_user(&session_id, &u1, None, 1, "First"),
                claude_assistant(&session_id, &a1, &u1, 2, "msg_1", "One"),
                claude_user(&session_id, &u2, Some(&a1), 3, "Second"),
                claude_assistant(&session_id, &a2, &u2, 4, "msg_2", "Two"),
                claude_user(&session_id, &u3, Some(&a1), 5, "From a1"),
                claude_assistant(&session_id, &a3, &u3, 6, "msg_3", "Rewound reply"),
            ],
        );

        // Next launch after the cut settled must NOT pass `--resume-session-at` again.
        let mut settled = Scenario::claude().with_turn(says("Settled"));
        settled.exit_after_turns = true;
        claude.script(&settled);
        thread.send("After settled");
        thread.wait_for_turns(4);
        let launches = claude.launches();
        assert_eq!(launches.len(), 3);
        assert_eq!(session_after(&launches[2].1, "--resume-session-at"), None);
    }

    // 2. External Turn added after disk tip (`a2`) while a Claude Rewind cut (`a1`) is pending
    //    AND while a stale headless process is running: imported before Turn, stale process
    //    replaced, and next launch omits `--resume-session-at`.
    {
        let home = Home::new();
        let scenario = Scenario::claude()
            .with_turn(says("One"))
            .with_turn(says("Two"));
        let claude = FakeClaude::install(&home, &scenario);
        let _steady = home.start(options(&home));
        let thread = Follower::of_a_new_thread(&home);

        thread.send("First");
        let after_1 = thread.wait_for_turns(1);
        thread.send("Second");
        let after_2 = thread.wait_for_turns(2);
        assert_eq!(home.holder_sockets().len(), 1);

        let session_id = session_after(&claude.launches()[0].1, "--session-id").unwrap();
        let u1 = anchor_of(&after_1, |k| matches!(k, ItemKind::UserMessage { .. }));
        let a1 = anchor_of(&after_1, |k| matches!(k, ItemKind::AssistantMessage { .. }));
        let u2 = anchor_of(&after_2, |k| matches!(k, ItemKind::UserMessage { .. }));
        let a2 = anchor_of(&after_2, |k| matches!(k, ItemKind::AssistantMessage { .. }));
        set_pending_rewind(&home, &thread.thread_id, &a1);

        write_jsonl(
            &claude_transcript_path(&home, &session_id),
            &[
                claude_user(&session_id, &u1, None, 1, "First"),
                claude_assistant(&session_id, &a1, &u1, 2, "msg_1", "One"),
                claude_user(&session_id, &u2, Some(&a1), 3, "Second"),
                claude_assistant(&session_id, &a2, &u2, 4, "msg_2", "Two"),
                claude_user(&session_id, "u-ext-rw", Some(&a2), 10, "External turn"),
                claude_assistant(
                    &session_id,
                    "a-ext-rw",
                    "u-ext-rw",
                    11,
                    "msg_ext_rw",
                    "External answer",
                ),
            ],
        );

        claude.script(&Scenario::claude().with_turn(says("Kept external")));
        thread.send("Next turn");
        let items = thread.wait_for_turns(4);

        assert_eq!(
            shape(&items)[10..],
            [
                "ExternalCatchUp",
                "started",
                "user: External turn",
                "assistant: External answer",
                "completed",
                "user: Next turn",
                "started",
                "assistant: Kept external",
                "context: 10/None",
                "completed",
            ]
        );
        for item in &items[11..=14] {
            assert_eq!(item.origin, Origin::External);
        }
        let launches = claude.launches();
        assert_eq!(launches.len(), 2);
        assert_eq!(
            session_after(&launches[1].1, "--resume").as_deref(),
            Some(session_id.as_str())
        );
        assert_eq!(
            session_after(&launches[1].1, "--resume-session-at"),
            None,
            "next Turn must NOT cut away the imported external Turn"
        );
    }

    // 3. External Turn branched from `a1` while a Claude Rewind cut (`a1`) is pending (no running
    //    process), caught up on View open: imported, cut cleared, next Turn omits
    //    `--resume-session-at`.
    {
        let home = Home::new();
        let mut scenario = Scenario::claude()
            .with_turn(says("One"))
            .with_turn(says("Two"));
        scenario.exit_after_turns = true;
        let claude = FakeClaude::install(&home, &scenario);
        let _steady = home.start(options(&home));
        let thread = Follower::of_a_new_thread(&home);

        thread.send("First");
        let after_1 = thread.wait_for_turns(1);
        thread.send("Second");
        let after_2 = thread.wait_for_turns(2);
        wait_for_no_process(&home);

        let session_id = session_after(&claude.launches()[0].1, "--session-id").unwrap();
        let u1 = anchor_of(&after_1, |k| matches!(k, ItemKind::UserMessage { .. }));
        let a1 = anchor_of(&after_1, |k| matches!(k, ItemKind::AssistantMessage { .. }));
        let u2 = anchor_of(&after_2, |k| matches!(k, ItemKind::UserMessage { .. }));
        let a2 = anchor_of(&after_2, |k| matches!(k, ItemKind::AssistantMessage { .. }));
        set_pending_rewind(&home, &thread.thread_id, &a1);

        // External writer rewound to `a1` and wrote a new branch (`parentUuid: a1`).
        write_jsonl(
            &claude_transcript_path(&home, &session_id),
            &[
                claude_user(&session_id, &u1, None, 1, "First"),
                claude_assistant(&session_id, &a1, &u1, 2, "msg_1", "One"),
                claude_user(&session_id, &u2, Some(&a1), 3, "Second"),
                claude_assistant(&session_id, &a2, &u2, 4, "msg_2", "Two"),
                claude_user(&session_id, "u-ext-br", Some(&a1), 10, "Branched ext"),
                claude_assistant(
                    &session_id,
                    "a-ext-br",
                    "u-ext-br",
                    11,
                    "msg_ext_br",
                    "Branched ext answer",
                ),
            ],
        );

        // View open catches up the branched external Turn and clears the pending cut.
        let (viewer, _) = home.connect();
        let viewed = Follower::follow(viewer, thread.thread_id.clone()).wait_for_turns(3);
        assert_eq!(
            shape(&viewed)[10..],
            [
                "ExternalCatchUp",
                "started",
                "user: Branched ext",
                "assistant: Branched ext answer",
                "completed",
            ]
        );

        claude.script(&Scenario::claude().with_turn(says("After branch")));
        thread.send("Follow up");
        thread.wait_for_turns(4);
        let launches = claude.launches();
        assert_eq!(launches.len(), 2);
        assert_eq!(
            session_after(&launches[1].1, "--resume-session-at"),
            None,
            "pending rewind cut must stay cleared so the next Turn keeps the external Turn"
        );
    }

    // 4. A live idle Claude process ALREADY launched with `--resume-session-at <a1>` before an
    //    external Turn arrives: View open imports the external Turn, replaces the live
    //    `--resume-session-at` process without its exit re-arming `pending_rewind`, and the next
    //    Turn launches WITHOUT `--resume-session-at`.
    {
        let home = Home::new();
        let mut scenario = Scenario::claude()
            .with_turn(says("One"))
            .with_turn(says("Two"));
        scenario.exit_after_turns = true;
        let claude = FakeClaude::install(&home, &scenario);
        let steady = home.start(options(&home));
        let thread = Follower::of_a_new_thread(&home);
        let thread_id = thread.thread_id.clone();

        thread.send("First");
        let after_1 = thread.wait_for_turns(1);
        thread.send("Second");
        let after_2 = thread.wait_for_turns(2);
        wait_for_no_process(&home);

        let session_id = session_after(&claude.launches()[0].1, "--session-id").unwrap();
        let u1 = anchor_of(&after_1, |k| matches!(k, ItemKind::UserMessage { .. }));
        let a1 = anchor_of(&after_1, |k| matches!(k, ItemKind::AssistantMessage { .. }));
        let u2 = anchor_of(&after_2, |k| matches!(k, ItemKind::UserMessage { .. }));
        let a2 = anchor_of(&after_2, |k| matches!(k, ItemKind::AssistantMessage { .. }));
        write_jsonl(
            &claude_transcript_path(&home, &session_id),
            &[
                claude_user(&session_id, &u1, None, 1, "First"),
                claude_assistant(&session_id, &a1, &u1, 2, "msg_1", "One"),
                claude_user(&session_id, &u2, Some(&a1), 3, "Second"),
                claude_assistant(&session_id, &a2, &u2, 4, "msg_2", "Two"),
            ],
        );

        // Restart Steady with a pending Rewind cut and a non-prompt command so Steady launches a
        // live idle Claude process with `--resume-session-at <a1>` without starting a Turn.
        drop(thread);
        drop(steady);
        set_pending_rewind(&home, &thread_id, &a1);
        queue_outbox_command(
            &home,
            &thread_id,
            "cmd-launch-at-cut",
            &CommandBody::SetModel {
                model: "claude-sonnet-4-6".to_owned(),
            },
        );
        claude.script(&Scenario::claude());
        let _steady = home.start(options(&home));

        wait_for(
            "the `--resume-session-at` process to launch and go idle",
            || (claude.launches().len() == 2 && home.holder_sockets().len() == 1).then_some(()),
        );
        wait_for_empty_outbox(&home, &thread_id);
        assert_eq!(
            session_after(&claude.launches()[1].1, "--resume-session-at").as_deref(),
            Some(a1.as_str()),
            "second process must already be running with `--resume-session-at`"
        );

        // Another program writes an external Turn to the session file while the `--resume-session-at`
        // process sits idle.
        write_jsonl(
            &claude_transcript_path(&home, &session_id),
            &[
                claude_user(&session_id, &u1, None, 1, "First"),
                claude_assistant(&session_id, &a1, &u1, 2, "msg_1", "One"),
                claude_user(&session_id, &u2, Some(&a1), 3, "Second"),
                claude_assistant(&session_id, &a2, &u2, 4, "msg_2", "Two"),
                claude_user(
                    &session_id,
                    "u-ext-live-rw",
                    Some(&a2),
                    10,
                    "External while cut live",
                ),
                claude_assistant(
                    &session_id,
                    "a-ext-live-rw",
                    "u-ext-live-rw",
                    11,
                    "msg_ext_live_rw",
                    "External kept",
                ),
            ],
        );

        // Opening a View imports the external Turn and replaces the live `--resume-session-at`
        // process.
        let (viewer, _) = home.connect();
        let thread = Follower::follow(viewer, thread_id);
        let caught_up = thread.wait_for_turns(3);
        assert_eq!(
            shape(&caught_up)[10..],
            [
                "ExternalCatchUp",
                "started",
                "user: External while cut live",
                "assistant: External kept",
                "completed",
            ]
        );
        wait_for_no_process(&home);

        // The next Turn must launch WITHOUT `--resume-session-at`: the dying adapter must not have
        // re-armed the pending Rewind cut.
        claude.script(&Scenario::claude().with_turn(says("After live cut replacement")));
        thread.send("Third turn");
        thread.wait_for_turns(4);
        let launches = claude.launches();
        assert_eq!(launches.len(), 3);
        assert_eq!(
            session_after(&launches[2].1, "--resume").as_deref(),
            Some(session_id.as_str())
        );
        assert_eq!(
            session_after(&launches[2].1, "--resume-session-at"),
            None,
            "replacing a live `--resume-session-at` process must leave the cut cleared"
        );
    }
}

#[test]
fn a_turn_the_harness_started_itself_is_not_external() {
    let home = Home::new();
    let scenario = Scenario::claude()
        .with_turn(says("One"))
        .with_turn(says("Two"));
    let claude = FakeClaude::install(&home, &scenario);
    let _steady = home.start(options(&home));
    let thread = Follower::of_a_new_thread(&home);

    thread.send("First");
    let after_1 = thread.wait_for_turns(1);
    let session_id = session_after(&claude.launches()[0].1, "--session-id").unwrap();
    let u1 = anchor_of(&after_1, |k| matches!(k, ItemKind::UserMessage { .. }));
    let a1 = anchor_of(&after_1, |k| matches!(k, ItemKind::AssistantMessage { .. }));

    // While Stead's own live headless process is alive, a Background-work Turn written to disk
    // (task-notification + assistant reply, no external user prompt) belongs to the live process
    // and must NOT be imported as external or replace the running process.
    write_jsonl(
        &claude_transcript_path(&home, &session_id),
        &[
            claude_user(&session_id, &u1, None, 1, "First"),
            claude_assistant(&session_id, &a1, &u1, 2, "msg_1", "One"),
            claude_task_notification(&session_id, "n-bg-1", &a1, 5, "bg-1", "sleep done"),
            claude_assistant(
                &session_id,
                "a-bg-1",
                "n-bg-1",
                6,
                "msg_bg_1",
                "Background task finished",
            ),
        ],
    );

    let (viewer, _) = home.connect();
    let viewed = Follower::follow(viewer, thread.thread_id.clone()).wait_for_turns(1);
    assert_eq!(viewed, after_1);
    assert!(
        !viewed
            .iter()
            .any(|item| item.kind == ItemKind::ExternalCatchUp),
        "a Turn started by the live Harness itself is not external"
    );
    assert_eq!(home.holder_sockets().len(), 1);

    // Sending Turn 2 still reuses the same live process.
    thread.send("Second");
    let items = thread.wait_for_turns(2);
    assert!(
        !items
            .iter()
            .any(|item| item.kind == ItemKind::ExternalCatchUp)
    );
    assert_eq!(claude.launches().len(), 1);

    // Same for pi: a self-started Turn (assistant message with no external user prompt, which
    // PiReader maps as `TurnStarted { cause: Message }`) must not be treated as external while
    // Stead's own live pi process is running.
    let pi = FakePi::install(&home, &pi_scenario(&["Pi one", "Pi two"]));
    let pi_options = ThreadOptions {
        profile: Some("pi".to_owned()),
        ..ThreadOptions::default()
    };
    let pi_thread = Follower::of_a_new_thread_with(home.connect().0, Some(pi_options));
    pi_thread.send("Pi first");
    let pi_1 = pi_thread.wait_for_turns(1);
    let pi_session = session_after(&pi.launches()[0].1, "--session-id").unwrap();
    let pu1 = anchor_of(&pi_1, |k| matches!(k, ItemKind::UserMessage { .. }));
    let pa1 = anchor_of(&pi_1, |k| matches!(k, ItemKind::AssistantMessage { .. }));
    write_jsonl(
        &pi_session_path(&home, &pi_session),
        &[
            pi_header(&pi_session, None),
            pi_user(&pu1, None, "Pi first"),
            pi_assistant_text(&pa1, &pu1, "Pi one"),
            pi_assistant_text("pa-self-2", &pa1, "Pi extension wake-up"),
        ],
    );
    let (pi_viewer, _) = home.connect();
    let pi_viewed = Follower::follow(pi_viewer, pi_thread.thread_id.clone()).wait_for_turns(1);
    assert_eq!(pi_viewed, pi_1);
    pi_thread.send("Pi second");
    let pi_2 = pi_thread.wait_for_turns(2);
    assert!(
        !pi_2
            .iter()
            .any(|item| item.kind == ItemKind::ExternalCatchUp)
    );
    assert_eq!(pi.launches().len(), 1);
}

#[test]
fn a_live_harness_self_started_turn_records_live_and_updates_last_anchor() {
    let home = Home::new();
    let launches_log = home.claude().with_file_name("self-turn-launches");
    let transcript_dir = user_home(&home).join(".claude/projects/-work");
    // A minimal scripted Claude process that completes Turn 1, then starts Turn 2 on its own
    // (simulating finished Background work) and writes both Turns to Claude's JSONL transcript.
    let log_launch = common::sh_log_launch("", &launches_log.display().to_string());
    let script = format!(
        r#"
{log_launch}
case " $* " in
    *" --mcp-config "*)
        if [ -n "${{STEAD_HOLDER_SOCKET:-}}" ]; then
            printf '{{"jsonrpc":"2.0","id":1,"method":"tools/list","params":{{}}}}\n' | "{steady}" mcp >/dev/null 2>&1 || true
        fi
        ;;
esac
session=""
while [ $# -gt 0 ]; do
    case "$1" in
        --session-id|--resume) session="$2"; shift 2 ;;
        *) shift ;;
    esac
done
mkdir -p "{dir}"
file="{dir}/$session.jsonl"
while IFS= read -r line; do
    case "$line" in
        *'"subtype":"initialize"'*)
            req_id=$(printf '%s' "$line" | sed -n 's/.*"request_id":"\([^"]*\)".*/\1/p')
            printf '{{"type":"control_response","response":{{"subtype":"success","request_id":"%s","response":{{"commands":[],"models":[],"claude_code_version":"2.1.348"}}}}}}\n' "$req_id"
            ;;
        *'"subtype":"apply_flag_settings"'*|*'"subtype":"get_usage"'*)
            req_id=$(printf '%s' "$line" | sed -n 's/.*"request_id":"\([^"]*\)".*/\1/p')
            printf '{{"type":"control_response","response":{{"subtype":"success","request_id":"%s","response":{{}}}}}}\n' "$req_id"
            ;;
        *'"subtype":"get_settings"'*)
            req_id=$(printf '%s' "$line" | sed -n 's/.*"request_id":"\([^"]*\)".*/\1/p')
            printf '{{"type":"control_response","response":{{"subtype":"success","request_id":"%s","response":{{"applied":{{"model":"claude-haiku-5-5","effort":"high"}}}}}}}}\n' "$req_id"
            ;;
        *'"type":"user"'*)
            uuid=$(printf '%s' "$line" | sed -n 's/.*"uuid":"\([^"]*\)".*/\1/p')
            printf '{{"type":"system","subtype":"init","session_id":"%s","claude_code_version":"2.1.348","user_message_uuids":["%s"]}}\n' "$session" "$uuid"
            printf '{{"type":"user","uuid":"%s","session_id":"%s","message":{{"role":"user","content":[{{"type":"text","text":"Start bg"}}]}}}}\n' "$uuid" "$session"
            printf '{{"type":"assistant","uuid":"a-live-1","session_id":"%s","message":{{"id":"msg_1","role":"assistant","model":"claude-sonnet-4-6","content":[{{"type":"text","text":"Started"}}],"stop_reason":"end_turn"}}}}\n' "$session"
            printf '{{"type":"result","subtype":"success","is_error":false,"num_turns":1,"session_id":"%s","result":"Started"}}\n' "$session"
            # Write Turn 1 + self-started Turn 2 to disk.
            printf '{{"type":"user","uuid":"%s","parentUuid":null,"timestamp":"2026-12-24T10:00:01.000Z","sessionId":"%s","cwd":"/","isSidechain":false,"version":"2.1.348","message":{{"role":"user","content":"Start bg"}}}}\n' "$uuid" "$session" >> "$file"
            printf '{{"type":"assistant","uuid":"a-live-1","parentUuid":"%s","timestamp":"2026-12-24T10:00:02.000Z","sessionId":"%s","cwd":"/","isSidechain":false,"version":"2.1.348","message":{{"id":"msg_1","role":"assistant","model":"claude-sonnet-4-6","content":[{{"type":"text","text":"Started"}}],"stop_reason":"end_turn"}}}}\n' "$uuid" "$session" >> "$file"
            printf '{{"type":"user","uuid":"n-live-bg","parentUuid":"a-live-1","timestamp":"2026-12-24T10:00:05.000Z","sessionId":"%s","cwd":"/","isSidechain":false,"version":"2.1.348","origin":{{"kind":"task-notification"}},"promptSource":"system","message":{{"role":"user","content":"<task-notification><task-id>bg-1</task-id><status>completed</status><summary>done</summary></task-notification>"}}}}\n' "$session" >> "$file"
            printf '{{"type":"assistant","uuid":"a-live-2","parentUuid":"n-live-bg","timestamp":"2026-12-24T10:00:06.000Z","sessionId":"%s","cwd":"/","isSidechain":false,"version":"2.1.348","message":{{"id":"msg_2","role":"assistant","model":"claude-sonnet-4-6","content":[{{"type":"text","text":"Bg done"}}],"stop_reason":"end_turn"}}}}\n' "$session" >> "$file"
            # Now emit the self-started Turn 2 on stdout.
            printf '{{"type":"system","subtype":"task_notification","task_id":"bg-1","status":"completed","summary":"done"}}\n'
            printf '{{"type":"system","subtype":"init","session_id":"%s","claude_code_version":"2.1.348","user_message_uuids":[]}}\n' "$session"
            printf '{{"type":"assistant","uuid":"a-live-2","session_id":"%s","message":{{"id":"msg_2","role":"assistant","model":"claude-sonnet-4-6","content":[{{"type":"text","text":"Bg done"}}],"stop_reason":"end_turn"}}}}\n' "$session"
            printf '{{"type":"result","subtype":"success","is_error":false,"num_turns":1,"session_id":"%s","result":"Bg done","origin":{{"kind":"task-notification","runId":"bg-1"}}}}\n' "$session"
            ;;
    esac
done
"#,
        dir = transcript_dir.display(),
        steady = env!("CARGO_BIN_EXE_steady"),
    );
    home.install(&script);
    let _steady = home.start(options(&home));
    let thread = Follower::of_a_new_thread(&home);

    thread.send("Start bg");
    let items = thread.wait_for_turns(2);
    assert_eq!(
        shape(&items),
        [
            "user: Start bg",
            "started",
            "assistant: Started",
            "completed",
            "started (harness)",
            "assistant: Bg done",
            "completed",
        ]
    );
    for item in &items {
        assert_eq!(item.origin, Origin::Live, "{item:?}");
    }

    // Opening a View sees that `last_anchor` is already at `a-live-2`: no catch-up, process kept.
    let (viewer, _) = home.connect();
    let viewed = Follower::follow(viewer, thread.thread_id.clone()).wait_for_turns(2);
    assert_eq!(viewed, items);
    assert_eq!(home.holder_sockets().len(), 1);
    assert_eq!(
        fs::read_to_string(&launches_log).unwrap().lines().count(),
        1
    );
}

#[test]
fn pi_external_turns_are_imported_and_replace_a_stale_pi_process() {
    let home = Home::new();
    let pi = FakePi::install(&home, &pi_scenario(&["Pi one", "Pi two"]));
    let _steady = home.start(options(&home));

    let pi_options = ThreadOptions {
        profile: Some("pi".to_owned()),
        ..ThreadOptions::default()
    };
    let thread = Follower::of_a_new_thread_with(home.connect().0, Some(pi_options));
    thread.send("Pi first");
    let after_1 = thread.wait_for_turns(1);
    assert_eq!(home.holder_sockets().len(), 1);

    let session_id = session_after(&pi.launches()[0].1, "--session-id").unwrap();
    let pu1 = anchor_of(&after_1, |k| matches!(k, ItemKind::UserMessage { .. }));
    let pa1 = anchor_of(&after_1, |k| matches!(k, ItemKind::AssistantMessage { .. }));

    // External pi appends a Turn that includes a tool call and tool result, so we also verify
    // `last_anchor` advances across tool-result / TurnFinished anchors.
    let session_path = pi_session_path(&home, &session_id);
    let mut lines = vec![
        pi_header(&session_id, None),
        pi_user(&pu1, None, "Pi first"),
        pi_assistant_text(&pa1, &pu1, "Pi one"),
        pi_user("e-ext-u", Some(&pa1), "Run bash externally"),
        pi_assistant_tool_call("e-ext-call", "e-ext-u", "call_ext_1"),
        pi_tool_result("e-ext-res", "e-ext-call", "call_ext_1", "hi"),
        pi_assistant_text("e-ext-a", "e-ext-res", "Done externally"),
    ];
    write_jsonl(&session_path, &lines);

    thread.send("Pi second");
    let items = thread.wait_for_turns(3);
    assert_eq!(
        shape(&items),
        [
            "user: Pi first",
            "started",
            "assistant: Pi one",
            "completed",
            "ExternalCatchUp",
            "started",
            "user: Run bash externally",
            "bash: hi (Completed)",
            "assistant: Done externally",
            "completed",
            "user: Pi second",
            "started",
            "assistant: Pi two",
            "completed",
        ]
    );
    assert_eq!(items[4].origin, Origin::Live);
    for item in &items[5..=9] {
        assert_eq!(item.origin, Origin::External);
    }

    let launches = pi.launches();
    assert_eq!(launches.len(), 2, "stale pi process must be replaced");
    assert_eq!(
        session_after(&launches[1].1, "--session").as_deref(),
        Some(session_id.as_str())
    );

    // Real pi appends Turn 2's entries onto the session file; opening a View afterward sees no
    // growth because `last_anchor` is at Turn 2's end.
    let pu2 = anchor_of(&items[10..], |k| matches!(k, ItemKind::UserMessage { .. }));
    let pa2 = anchor_of(&items[10..], |k| {
        matches!(k, ItemKind::AssistantMessage { .. })
    });
    lines.push(pi_user(&pu2, Some("e-ext-a"), "Pi second"));
    lines.push(pi_assistant_text(&pa2, &pu2, "Pi two"));
    write_jsonl(&session_path, &lines);

    let (viewer, _) = home.connect();
    let viewed = Follower::follow(viewer, thread.thread_id.clone()).wait_for_turns(3);
    assert_eq!(viewed, items);
}

#[test]
fn an_image_from_an_external_turn_is_stored_with_its_call() {
    let home = Home::new();
    let pi = FakePi::install(&home, &pi_scenario(&["Pi one"]));
    let _steady = home.start(options(&home));
    let on_pi = ThreadOptions {
        profile: Some("pi".to_owned()),
        ..ThreadOptions::default()
    };
    let thread = Follower::of_a_new_thread_with(home.connect().0, Some(on_pi));
    thread.send("Pi first");
    let items = thread.wait_for_turns(1);
    let session_id = session_after(&pi.launches()[0].1, "--session-id").unwrap();
    let user = anchor_of(&items, |k| matches!(k, ItemKind::UserMessage { .. }));
    let answer = anchor_of(&items, |k| matches!(k, ItemKind::AssistantMessage { .. }));

    let mut result = pi_tool_result("e-res", "e-call", "call_ext", "Read image file");
    let blocks = result["message"]["content"].as_array_mut().unwrap();
    blocks.push(json!({ "type": "image", "data": "iVBORw0KGgoAAAAA", "mimeType": "image/png" }));
    let lines = [
        pi_header(&session_id, None),
        pi_user(&user, None, "Pi first"),
        pi_assistant_text(&answer, &user, "Pi one"),
        pi_user("e-user", Some(&answer), "Look"),
        pi_assistant_tool_call("e-call", "e-user", "call_ext"),
        result,
        pi_assistant_text("e-done", "e-res", "Done"),
    ];
    write_jsonl(&pi_session_path(&home, &session_id), &lines);

    let viewed = Follower::follow(home.connect().0, thread.thread_id.clone()).wait_for_turns(2);
    let returned = viewed.iter().find_map(|item| match &item.kind {
        ItemKind::ToolCall { attachments, .. } => Some(attachments),
        _ => None,
    });
    let image = returned.unwrap()[0].stored().expect("it is stored");
    assert_eq!((image.media_type.as_str(), image.size), ("image/png", 12));
    let files = fs::read_dir(home.paths().data.join("attachments")).unwrap();
    let files: Vec<_> = files.map(|file| file.unwrap().path()).collect();
    assert_eq!(files.len(), 1);
    assert_eq!(fs::read(&files[0]).unwrap(), b"\x89PNG\r\n\x1a\n\0\0\0\0");
}

#[test]
fn truncated_session_and_migrated_database_catch_up_cleanly() {
    // 1. Truncation (`ReaderError::AnchorNotFound`): skips already-known anchors and imports only
    //    the genuinely new external Turn.
    {
        let home = Home::new();
        let mut scenario = Scenario::claude()
            .with_turn(says("One"))
            .with_turn(says("Two"));
        scenario.exit_after_turns = true;
        let claude = FakeClaude::install(&home, &scenario);
        let _steady = home.start(options(&home));
        let thread = Follower::of_a_new_thread(&home);

        thread.send("First");
        let after_1 = thread.wait_for_turns(1);
        thread.send("Second");
        thread.wait_for_turns(2);
        wait_for_no_process(&home);

        let session_id = session_after(&claude.launches()[0].1, "--session-id").unwrap();
        let u1 = anchor_of(&after_1, |k| matches!(k, ItemKind::UserMessage { .. }));
        let a1 = anchor_of(&after_1, |k| matches!(k, ItemKind::AssistantMessage { .. }));

        // Transcript on disk is missing Turn 2's anchor (`a2`), keeping Turn 1 and adding Turn 3.
        write_jsonl(
            &claude_transcript_path(&home, &session_id),
            &[
                claude_user(&session_id, &u1, None, 1, "First"),
                claude_assistant(&session_id, &a1, &u1, 2, "msg_1", "One"),
                claude_user(&session_id, "u-trunc-3", Some(&a1), 10, "After truncation"),
                claude_assistant(
                    &session_id,
                    "a-trunc-3",
                    "u-trunc-3",
                    11,
                    "msg_t3",
                    "Recovered reply",
                ),
            ],
        );

        let (viewer, _) = home.connect();
        let viewed = Follower::follow(viewer, thread.thread_id.clone()).wait_for_turns(3);
        assert_eq!(
            shape(&viewed)[10..],
            [
                "ExternalCatchUp",
                "started",
                "user: After truncation",
                "assistant: Recovered reply",
                "completed",
            ]
        );
        // Subsequent View open sees no growth because `last_anchor` advanced to `a-trunc-3`.
        let (viewer2, _) = home.connect();
        assert_eq!(
            Follower::follow(viewer2, thread.thread_id.clone()).wait_for_turns(3),
            viewed
        );

        // Truncating away Turn 3 without adding new Turns repairs `last_anchor` to `a1` without
        // emitting an `ExternalCatchUp` item.
        write_jsonl(
            &claude_transcript_path(&home, &session_id),
            &[
                claude_user(&session_id, &u1, None, 1, "First"),
                claude_assistant(&session_id, &a1, &u1, 2, "msg_1", "One"),
            ],
        );
        let (viewer3, _) = home.connect();
        assert_eq!(
            Follower::follow(viewer3, thread.thread_id.clone()).wait_for_turns(3),
            viewed
        );
        let db = rusqlite::Connection::open(home.paths().database()).unwrap();
        db.busy_timeout(PATIENCE).unwrap();
        let repaired_anchor: String = db
            .query_row(
                "SELECT last_anchor ->> '$.value' FROM harness_sessions WHERE thread_id = ?1",
                [thread.thread_id.as_str()],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(
            repaired_anchor, a1,
            "truncation with no new Turns must heal last_anchor to the last surviving known anchor"
        );
    }

    // 2. Database migrated from schema version 8 backfills `last_anchor` from existing Thread log
    //    items so external catch-up works immediately after upgrade.
    {
        const SESSION: &str = "99999999-9999-4999-8999-999999999999";
        let home = Home::new();
        let paths = home.paths();
        paths.prepare().unwrap();
        let old = Database::open(
            &paths.database(),
            &paths.progress_note(),
            &MIGRATIONS[..8],
            Timestamp::from_unix_millis(0).unwrap(),
            |_| (),
        )
        .unwrap();
        let thread_id = ThreadId::new("01HF7YAT00MIGRATED00000001");
        old.write({
            let thread_id = thread_id.clone();
            move |tx| {
                tx.execute_batch(&format!(
                    r#"
                    INSERT INTO threads (id, cwd, state, profile)
                    VALUES ('{thread_id}', '/', '"idle"', 'claude');
                    INSERT INTO harness_sessions (thread_id, session_index, native_id, resumable, mapping_state)
                    VALUES ('{thread_id}', 0, '{SESSION}', 1, '{{}}');
                    INSERT INTO thread_log (thread_id, seq, entry)
                    VALUES ('{thread_id}', 1, '{{"seq":1,"timestamp":"2026-12-24T10:00:01.000Z","body":{{"type":"create","item":{{"id":"i-1","session_index":0,"anchor":"u-old-1","origin":"live","type":"user_message","text":"Before upgrade","attachments":[]}}}}}}');
                    INSERT INTO thread_log (thread_id, seq, entry)
                    VALUES ('{thread_id}', 2, '{{"seq":2,"timestamp":"2026-12-24T10:00:02.000Z","body":{{"type":"create","item":{{"id":"i-2","session_index":0,"anchor":"a-old-1","origin":"live","type":"assistant_message","text":"Old reply"}}}}}}');
                    "#
                ))
            }
        })
        .unwrap();
        drop(old);

        write_jsonl(
            &claude_transcript_path(&home, SESSION),
            &[
                claude_user(SESSION, "u-old-1", None, 1, "Before upgrade"),
                claude_assistant(SESSION, "a-old-1", "u-old-1", 2, "msg_old", "Old reply"),
                claude_user(SESSION, "u-new-2", Some("a-old-1"), 10, "After upgrade"),
                claude_assistant(SESSION, "a-new-2", "u-new-2", 11, "msg_new", "Caught up"),
            ],
        );

        let _steady = home.start(options(&home));
        let (viewer, _) = home.connect();
        let items = Follower::follow(viewer, thread_id).wait_for_turns(1);
        assert_eq!(
            shape(&items),
            [
                "user: Before upgrade",
                "assistant: Old reply",
                "ExternalCatchUp",
                "started",
                "user: After upgrade",
                "assistant: Caught up",
                "completed",
            ]
        );
    }
}

#[test]
fn an_external_writer_found_by_a_view_ends_the_background_work_and_the_next_message_says_so() {
    lose_background_work_to_an_external_writer(false);
}

#[test]
fn an_external_writer_found_by_a_message_ends_the_background_work_and_that_message_says_so() {
    lose_background_work_to_an_external_writer(true);
}

fn lose_background_work_to_an_external_writer(is_found_by_message: bool) {
    use common::write_script;
    use stead_protocol::thread_log::{MessageSender, NoticeLevel, SteadReason, SteadReasonKind};

    let home = Home::new();
    let dir = home.paths().state.join("catchup-bg");
    fs::create_dir_all(&dir).unwrap();
    let launches_file = dir.join("launches");
    let tasks_file = dir.join("tasks.json");
    let stdin_file = dir.join("stdin.jsonl");
    fs::write(
        &tasks_file,
        r#"[{"task_id":"bg-1","task_type":"local_bash","description":"cargo watch"}]"#,
    )
    .unwrap();
    let log_launch = common::sh_log_launch("$PPID", &launches_file.display().to_string());
    let script = format!(
        r#"
trap 'exit 143' TERM
{log_launch}
session_id="s-ext"
prev=""
for arg in "$@"; do
    if [ "$prev" = "--session-id" ] || [ "$prev" = "--resume" ]; then
        session_id="$arg"
    fi
    prev="$arg"
done
field() {{ printf '%s' "$line" | sed -n "s/.*\"$1\":\"\([^\"]*\)\".*/\1/p"; }}
answer() {{ printf '{{"type":"control_response","response":{{"subtype":"success","request_id":"%s","response":%s}}}}\n' "$(field request_id)" "$1"; }}
while IFS= read -r line; do
    printf '%s\n' "$line" >> "{stdin}"
    case "$line" in
        *'"subtype":"initialize"'*)
            answer '{{"claude_code_version":"2.1.348","current_permission_mode":"bypassPermissions","commands":[],"models":[]}}'
            ;;
        *'"subtype":"get_settings"'*)
            answer '{{"applied":{{"model":"claude-haiku-5-5","effort":"high"}}}}'
            ;;
        *'"type":"control_request"'*)
            answer '{{}}'
            ;;
        *'"type":"user"'*)
            uuid=$(field uuid)
            tasks=$(cat "{tasks}")
            printf '{{"type":"system","subtype":"init","session_id":"%s","claude_code_version":"2.1.348","user_message_uuids":["%s"]}}\n' "$session_id" "$uuid"
            printf '{{"type":"user","uuid":"%s","isReplay":true,"session_id":"%s","message":{{"role":"user","content":[{{"type":"text","text":"ok"}}]}}}}\n' "$uuid" "$session_id"
            if [ -n "$tasks" ] && [ "$tasks" != "[]" ]; then
                printf '{{"type":"system","subtype":"background_tasks_changed","tasks":%s}}\n' "$tasks"
            fi
            printf '{{"type":"assistant","uuid":"a-%s","session_id":"%s","message":{{"id":"m-%s","role":"assistant","model":"claude-haiku-5-5","content":[{{"type":"text","text":"Done"}}],"stop_reason":"end_turn"}}}}\n' "$uuid" "$session_id" "$uuid"
            printf '{{"type":"result","subtype":"success","is_error":false,"num_turns":1,"session_id":"%s","result":"Done"}}\n' "$session_id"
            ;;
    esac
done
"#,
        stdin = stdin_file.display(),
        tasks = tasks_file.display(),
    );
    write_script(&home.claude(), &script);
    let _steady = home.start(options(&home));
    let thread = Follower::of_a_new_thread(&home);
    thread.send("First");
    let after_1 = thread.wait_for_turns(1);
    let launches = fs::read_to_string(&launches_file).unwrap();
    let session_id = session_after(launches.lines().next().unwrap(), "--session-id").unwrap();
    let u1 = anchor_of(&after_1, |k| matches!(k, ItemKind::UserMessage { .. }));
    let a1 = anchor_of(&after_1, |k| matches!(k, ItemKind::AssistantMessage { .. }));

    // External writer adds Turn 2 while Background work (`cargo watch`) is still running.
    fs::write(&tasks_file, "[]").unwrap();
    write_jsonl(
        &claude_transcript_path(&home, &session_id),
        &[
            claude_user(&session_id, &u1, None, 1, "First"),
            claude_assistant(&session_id, &a1, &u1, 2, "msg_1", "Done"),
            claude_user(&session_id, "u-ext-2", Some(&a1), 10, "From CLI"),
            claude_assistant(
                &session_id,
                "a-ext-2",
                "u-ext-2",
                11,
                "msg_2",
                "External reply",
            ),
        ],
    );

    // The stale process must be replaced at once despite active Background work, and the Thread log
    // gets a Warning notice listing what stopped.
    if is_found_by_message {
        thread.send("After external");
    } else {
        let (viewer, _) = home.connect();
        let _viewed = Follower::follow(viewer, thread.thread_id.clone()).wait_for_turns(2);
        wait_for_no_process(&home);
    }

    let items = thread.wait_until("lost-work notice after external catch-up", |items| {
        items.iter().any(|item| {
            matches!(
                &item.kind,
                ItemKind::Notice {
                    level: NoticeLevel::Warning,
                    text,
                } if text.contains("command: cargo watch")
            )
        })
    });

    // The message launches process #2 and delivers the note from Stead.
    if !is_found_by_message {
        assert_eq!(outcomes(&items).len(), 2);
        thread.send("After external");
    }
    let items = thread.wait_for_turns(3);
    assert!(
        items.iter().any(|item| {
            matches!(
                &item.kind,
                ItemKind::UserMessage {
                    text,
                    sender: Some(MessageSender::Stead { reasons }),
                    ..
                } if text.contains("command: cargo watch")
                    && reasons.as_slice()
                        == [SteadReason {
                            kind: SteadReasonKind::LostBackgroundWork,
                            threads: Vec::new(),
                        }]
            )
        }),
        "expected LostBackgroundWork note on replacement process: {:?}",
        shape(&items)
    );
    let given = fs::read_to_string(&stdin_file).unwrap();
    let last_message = given
        .lines()
        .rfind(|line| line.contains(r#""type":"user""#));
    let last_message = last_message.unwrap();
    assert!(last_message.contains("After external") && last_message.contains("cargo watch"));
    assert_eq!(
        fs::read_to_string(&launches_file).unwrap().lines().count(),
        2
    );
}
