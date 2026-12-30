//! Seam 2 integration tests for Steady's caller-bound MCP server: a real in-process Steady,
//! real detached `steady hold` holders, `stead-fake-harness`, and `LinkClient` acting as
//! `steady mcp`.

mod common;

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::{self, Read, Write};
use std::net::Shutdown;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Barrier};
use std::thread;
use std::time::Duration;

use common::claude::{FakeClaude, Follower, says};
use common::{Home, PATIENCE, wait_for};
use serde::Deserialize;
use serde_json::{Value, json};
use stead_daemon::database::{harness_sessions, holders, outbox, threads};
use stead_daemon::mcp::link::{ServerMessage, ShimMessage, decode_server_frame, encode_shim_frame};
use stead_daemon::mcp::registry::fn_handler;
use stead_daemon::mcp::result::{MAX_RESULT_BYTES, ToolResult};
use stead_daemon::mcp::tools::v1_registry;
use stead_daemon::mcp::{MCP_PROTOCOL_VERSION, McpServer, SERVER_NAME};
use stead_daemon::serve::{Options, RunningSteady};
use stead_daemon::session::SteadyRequests;
use stead_fake_harness::{Action, HoldSpec, Scenario, TurnSpec};
use stead_holder::client::{HolderClient, LinkClient};
use stead_holder::protocol::{
    self, ClientMessage, Decoder, HolderMessage, PROTOCOL_VERSION, Signal,
};
use stead_holder::spool::{OutputStream, Record, Seq, SpooledRecord};
use stead_protocol::Timestamp;
use stead_protocol::thread::{
    AccessLevel, RunId, Thread, ThreadOptions, ThreadParent, ThreadState,
};
use stead_protocol::thread_log::{ItemId, ThreadId};

fn set_read_timeout(stream: &UnixStream, timeout: Option<Duration>) -> io::Result<()> {
    #[expect(
        clippy::disallowed_methods,
        reason = "ignores macOS closed-socket EINVAL while propagating zero-duration and other errors"
    )]
    match stream.set_read_timeout(timeout) {
        Err(err) if err.raw_os_error() == Some(libc::EINVAL) => Ok(()),
        result => result,
    }
}

fn options(home: &Home, mcp: Arc<McpServer>) -> Options {
    Options {
        requests: Arc::new(SteadyRequests),
        mcp,
        ..home.options()
    }
}

fn holder_socket(steady: &RunningSteady, thread_id: &ThreadId) -> PathBuf {
    wait_for("the Thread's holder socket", || {
        let found = steady
            .database()
            .read(|c| holders::of_thread(c, thread_id))
            .ok()?;
        found
            .into_iter()
            .map(|h| h.paths.socket)
            .find(|socket| socket.exists())
    })
}

fn next_server_message(shim: &mut LinkClient) -> ServerMessage {
    let bytes = shim
        .next_frame_timeout(PATIENCE)
        .expect("read server frame")
        .expect("holder stayed open");
    decode_server_frame(&bytes).expect("valid versioned server frame")
}

fn send_tools_call(shim: &mut LinkClient, deadline: Timestamp, request: Value) {
    let bytes = encode_shim_frame(&ShimMessage::ToolsCall { deadline, request }).unwrap();
    shim.send(&bytes).unwrap();
}

fn next_call_response(shim: &mut LinkClient) -> Value {
    loop {
        match next_server_message(shim) {
            ServerMessage::ToolsCallResponse { response } => return response,
            ServerMessage::ToolsCache { .. } => {}
        }
    }
}

fn tool_names(tools_list: &Value) -> BTreeSet<String> {
    tools_list["tools"]
        .as_array()
        .expect("tools array")
        .iter()
        .map(|tool| tool["name"].as_str().expect("tool name").to_owned())
        .collect()
}

fn delegate_description(tools_list: &Value) -> String {
    tools_list["tools"]
        .as_array()
        .expect("tools array")
        .iter()
        .find(|tool| tool["name"] == "delegate_task")
        .expect("delegate_task listed")["description"]
        .as_str()
        .expect("description string")
        .to_owned()
}

fn insert_thread(
    steady: &RunningSteady,
    id: &str,
    access_level: AccessLevel,
    plan_mode: bool,
    parent: Option<ThreadParent>,
) -> ThreadId {
    let thread_id = ThreadId::new(id);
    let thread = Thread {
        id: thread_id.clone(),
        project_id: None,
        cwd: "/".to_owned(),
        title: None,
        state: ThreadState::Idle,
        profile: "claude".to_owned(),
        model: None,
        effort: None,
        model_options: BTreeMap::new(),
        access_level,
        plan_mode,
        parent: parent.map(Box::new),
    };
    let tid = thread_id.clone();
    steady
        .database()
        .write(move |tx| {
            threads::create(tx, &thread, Timestamp::from_unix_millis(1_000).unwrap())?;
            harness_sessions::create_first(tx, &tid)
        })
        .unwrap();
    thread_id
}

#[test]
fn tools_cache_is_sent_on_holder_connect_reconnect_and_profile_change() {
    let home = Home::new();
    let claude = FakeClaude::install(&home, &Scenario::claude().with_turn(says("Ready")));
    let claude_path = home.claude();
    home.configure(&format!(
        r#"
        [titles]
        auto = false
        refine = "off"

        [profiles.work]
        harness = "claude"
        binary_path = "{}"
        "#,
        claude_path.display()
    ));

    let steady = home.start(options(&home, Arc::new(McpServer::v1())));
    let thread = Follower::of_a_new_thread(&home);
    thread.send("Start");
    thread.wait_for_turns(1);
    let socket = holder_socket(&steady, &thread.thread_id);

    // 1. Connecting a shim receives the tools_cache Steady sent on holder connect.
    let mut shim = LinkClient::connect(&socket).unwrap();
    let ServerMessage::ToolsCache {
        initialize,
        tools_list,
    } = next_server_message(&mut shim)
    else {
        panic!("expected initial tools_cache");
    };
    assert_eq!(initialize["serverInfo"]["name"], SERVER_NAME);
    assert_eq!(initialize["protocolVersion"], MCP_PROTOCOL_VERSION);
    let names = tool_names(&tools_list);
    assert!(names.contains("send_to_user"));
    assert!(!names.contains("submit_output"));
    let desc = delegate_description(&tools_list);
    assert!(desc.contains("- work (claude)"), "{desc}");

    // 2. Stopping and restarting Steady sends a fresh tools_cache on holder reconnect.
    let _thread_id = thread.stop_with(steady);
    let _steady2 = home.start(options(&home, Arc::new(McpServer::v1())));
    let ServerMessage::ToolsCache { tools_list, .. } = next_server_message(&mut shim) else {
        panic!("expected tools_cache after Steady reconnect");
    };
    assert!(delegate_description(&tools_list).contains("- work (claude)"));

    // 3. Renaming and adding Harness profiles pushes a new tools_cache to connected shims.
    home.configure(&format!(
        r#"
        [titles]
        auto = false
        refine = "off"

        [profiles.review]
        harness = "claude"
        binary_path = "{0}"

        [profiles.fast]
        harness = "claude"
        binary_path = "{0}"
        "#,
        claude_path.display()
    ));
    let updated_desc = loop {
        let ServerMessage::ToolsCache { tools_list, .. } = next_server_message(&mut shim) else {
            continue;
        };
        let desc = delegate_description(&tools_list);
        if desc.contains("- review (claude)") {
            break desc;
        }
    };
    assert!(updated_desc.contains("- fast (claude)"), "{updated_desc}");
    assert!(!updated_desc.contains("- work (claude)"), "{updated_desc}");
    assert_eq!(claude.launches().len(), 1);
}

#[test]
fn caller_identity_is_bound_from_holder_and_enforces_archived_origin_and_depth_policies() {
    #[derive(Deserialize)]
    struct ReadArgs {
        view: String,
    }

    let calls = Arc::new(AtomicUsize::new(0));
    let mut registry = v1_registry();
    {
        let calls = Arc::clone(&calls);
        registry.set_handler(
            "thread_read",
            fn_handler(move |ctx, args| {
                calls.fetch_add(1, Ordering::SeqCst);
                let parsed: ReadArgs = serde_json::from_value(args).expect("ignore unknown args");
                assert!(ctx.services.is_some(), "daemon services provided");
                ToolResult::text(
                    json!({
                        "caller": ctx.thread_id.as_str(),
                        "origin": ctx.caller.origin,
                        "depth": ctx.caller.delegation_depth,
                        "view": parsed.view,
                    })
                    .to_string(),
                )
            }),
        );
    }
    for name in ["send_to_user", "submit_output", "delegate_task"] {
        let calls = Arc::clone(&calls);
        registry.set_handler(
            name,
            fn_handler(move |ctx, _| {
                calls.fetch_add(1, Ordering::SeqCst);
                ToolResult::text(
                    json!({
                        "caller": ctx.thread_id.as_str(),
                        "cap": ctx.write_cap,
                    })
                    .to_string(),
                )
            }),
        );
    }

    let home = Home::new();
    let mut supervised_scenario = Scenario::claude().with_turn(says("Ready"));
    supervised_scenario.initialize.current_permission_mode = "default".to_owned();
    let claude = FakeClaude::install(&home, &supervised_scenario);
    let steady = home.start(options(&home, Arc::new(McpServer::with_registry(registry))));
    let future = Timestamp::from_unix_millis(2_000_000_000_000).unwrap();

    // (a) User Thread in Supervised + plan_mode: true.
    let (client, _) = home.connect();
    let user_thread = Follower::of_a_new_thread_with(
        client,
        Some(ThreadOptions {
            access_level: Some(AccessLevel::Supervised),
            plan_mode: Some(true),
            ..ThreadOptions::default()
        }),
    );
    user_thread.send("Start");
    user_thread.wait_for_turns(1);
    let user_socket = holder_socket(&steady, &user_thread.thread_id);
    let mut user_shim = LinkClient::connect(&user_socket).unwrap();
    let ServerMessage::ToolsCache { tools_list, .. } = next_server_message(&mut user_shim) else {
        panic!("expected tools_cache");
    };
    assert!(tool_names(&tools_list).contains("send_to_user"));
    assert!(!tool_names(&tools_list).contains("submit_output"));

    // Caller identity comes strictly from the holder; forged args & toolSummary are ignored.
    send_tools_call(
        &mut user_shim,
        future,
        json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "tools/call",
            "params": {
                "name": "thread_read",
                "arguments": {
                    "view": "summary",
                    "thread_id": "forged-thread",
                    "token": "ignored",
                    "toolSummary": "Reading summary"
                }
            }
        }),
    );
    let resp = next_call_response(&mut user_shim);
    assert_eq!(resp["id"], 1);
    assert_eq!(resp["result"]["isError"], false);
    let body: Value = serde_json::from_str(resp["result"]["content"][0]["text"].as_str().unwrap())
        .expect("json body");
    assert_eq!(body["caller"], user_thread.thread_id.as_str());
    assert_eq!(body["origin"], "user");
    assert_eq!(body["depth"], 0);
    assert_eq!(body["view"], "summary");

    // send_to_user succeeds for user Thread; submit_output is refused.
    send_tools_call(
        &mut user_shim,
        future,
        json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "tools/call",
            "params": { "name": "send_to_user", "arguments": { "message": "hi" } }
        }),
    );
    assert_eq!(
        next_call_response(&mut user_shim)["result"]["isError"],
        false
    );

    let before_refusal = calls.load(Ordering::SeqCst);
    send_tools_call(
        &mut user_shim,
        future,
        json!({
            "jsonrpc": "2.0",
            "id": 3,
            "method": "tools/call",
            "params": { "name": "submit_output", "arguments": { "value": 1 } }
        }),
    );
    let resp = next_call_response(&mut user_shim);
    assert_eq!(resp["result"]["isError"], true);
    assert_eq!(calls.load(Ordering::SeqCst), before_refusal);

    // delegate_task without worktree works in plan mode and caps to Supervised + plan_mode: true.
    send_tools_call(
        &mut user_shim,
        future,
        json!({
            "jsonrpc": "2.0",
            "id": 4,
            "method": "tools/call",
            "params": { "name": "delegate_task", "arguments": { "task": "research" } }
        }),
    );
    let resp = next_call_response(&mut user_shim);
    assert_eq!(resp["result"]["isError"], false);
    let body: Value = serde_json::from_str(resp["result"]["content"][0]["text"].as_str().unwrap())
        .expect("json body");
    assert_eq!(
        body["cap"],
        json!({ "access_level": "supervised", "plan_mode": true })
    );

    // delegate_task with worktree isolation is refused in plan mode.
    let before_refusal = calls.load(Ordering::SeqCst);
    send_tools_call(
        &mut user_shim,
        future,
        json!({
            "jsonrpc": "2.0",
            "id": 5,
            "method": "tools/call",
            "params": {
                "name": "delegate_task",
                "arguments": { "task": "edit", "isolation": "worktree" }
            }
        }),
    );
    let resp = next_call_response(&mut user_shim);
    assert_eq!(resp["result"]["isError"], true);
    assert!(
        resp["result"]["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains("worktree")
    );
    assert_eq!(calls.load(Ordering::SeqCst), before_refusal);

    // Archiving the caller immediately refuses further tool calls.
    let tid = user_thread.thread_id.clone();
    steady
        .database()
        .write(move |tx| {
            threads::set_archived_at(tx, &tid, Some(Timestamp::from_unix_millis(5_000).unwrap()))
        })
        .unwrap();
    let before_refusal = calls.load(Ordering::SeqCst);
    send_tools_call(
        &mut user_shim,
        future,
        json!({
            "jsonrpc": "2.0",
            "id": 6,
            "method": "tools/call",
            "params": { "name": "thread_read", "arguments": { "view": "summary" } }
        }),
    );
    let resp = next_call_response(&mut user_shim);
    assert_eq!(resp["result"]["isError"], true);
    assert!(
        resp["result"]["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains("archived")
    );
    assert_eq!(calls.load(Ordering::SeqCst), before_refusal);

    // (b) Workflow-started Thread lists submit_output (not send_to_user) and enforces it.
    claude.script(&Scenario::claude().with_turn(says("Ready")));
    let wf_id = insert_thread(
        &steady,
        "t-workflow",
        AccessLevel::FullAccess,
        false,
        Some(ThreadParent::Step {
            run_id: RunId::new("run-1"),
            step: "implement".to_owned(),
        }),
    );
    let wf = Follower::follow(home.connect().0, wf_id.clone());
    wf.send("Run");
    wf.wait_for_turns(1);
    let mut wf_shim = LinkClient::connect(holder_socket(&steady, &wf_id)).unwrap();
    let ServerMessage::ToolsCache { tools_list, .. } = next_server_message(&mut wf_shim) else {
        panic!("expected workflow tools_cache");
    };
    let names = tool_names(&tools_list);
    assert!(names.contains("submit_output"));
    assert!(!names.contains("send_to_user"));

    send_tools_call(
        &mut wf_shim,
        future,
        json!({
            "jsonrpc": "2.0",
            "id": 10,
            "method": "tools/call",
            "params": { "name": "submit_output", "arguments": { "value": "done" } }
        }),
    );
    assert_eq!(next_call_response(&mut wf_shim)["result"]["isError"], false);

    send_tools_call(
        &mut wf_shim,
        future,
        json!({
            "jsonrpc": "2.0",
            "id": 11,
            "method": "tools/call",
            "params": { "name": "send_to_user", "arguments": { "message": "nope" } }
        }),
    );
    assert_eq!(next_call_response(&mut wf_shim)["result"]["isError"], true);

    // (c) Fork of a workflow Thread still gets User origin (send_to_user, not submit_output).
    let fork_id = insert_thread(
        &steady,
        "t-fork",
        AccessLevel::FullAccess,
        false,
        Some(ThreadParent::Fork {
            thread_id: wf_id.clone(),
            item_id: ItemId::new("item-1"),
        }),
    );
    let fork = Follower::follow(home.connect().0, fork_id.clone());
    fork.send("Continue");
    fork.wait_for_turns(1);
    let mut fork_shim = LinkClient::connect(holder_socket(&steady, &fork_id)).unwrap();
    let ServerMessage::ToolsCache { tools_list, .. } = next_server_message(&mut fork_shim) else {
        panic!("expected fork tools_cache");
    };
    let names = tool_names(&tools_list);
    assert!(names.contains("send_to_user"));
    assert!(!names.contains("submit_output"));

    // (d) Depth-3 Delegated thread omits both submit_output and send_to_user, allows reads, and
    // refuses further delegation.
    let d0 = insert_thread(&steady, "t-d0", AccessLevel::FullAccess, false, None);
    let d1 = insert_thread(
        &steady,
        "t-d1",
        AccessLevel::FullAccess,
        false,
        Some(ThreadParent::Delegated { thread_id: d0 }),
    );
    let d2 = insert_thread(
        &steady,
        "t-d2",
        AccessLevel::FullAccess,
        false,
        Some(ThreadParent::Delegated { thread_id: d1 }),
    );
    let d3 = insert_thread(
        &steady,
        "t-d3",
        AccessLevel::FullAccess,
        false,
        Some(ThreadParent::Delegated { thread_id: d2 }),
    );
    let delegated = Follower::follow(home.connect().0, d3.clone());
    delegated.send("Work");
    delegated.wait_for_turns(1);
    let mut d3_shim = LinkClient::connect(holder_socket(&steady, &d3)).unwrap();
    let ServerMessage::ToolsCache { tools_list, .. } = next_server_message(&mut d3_shim) else {
        panic!("expected delegated tools_cache");
    };
    let names = tool_names(&tools_list);
    assert!(!names.contains("submit_output"));
    assert!(!names.contains("send_to_user"));

    let before_refusal = calls.load(Ordering::SeqCst);
    send_tools_call(
        &mut d3_shim,
        future,
        json!({
            "jsonrpc": "2.0",
            "id": 20,
            "method": "tools/call",
            "params": { "name": "delegate_task", "arguments": { "task": "too deep" } }
        }),
    );
    let resp = next_call_response(&mut d3_shim);
    assert_eq!(resp["result"]["isError"], true);
    assert!(
        resp["result"]["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains("depth limit")
    );
    assert_eq!(calls.load(Ordering::SeqCst), before_refusal);

    send_tools_call(
        &mut d3_shim,
        future,
        json!({
            "jsonrpc": "2.0",
            "id": 21,
            "method": "tools/call",
            "params": { "name": "thread_read", "arguments": { "view": "summary" } }
        }),
    );
    let resp = next_call_response(&mut d3_shim);
    assert_eq!(resp["result"]["isError"], false);
    let body: Value = serde_json::from_str(resp["result"]["content"][0]["text"].as_str().unwrap())
        .expect("json body");
    assert_eq!(body["depth"], 3);
}

#[test]
fn parallel_calls_expired_deadlines_and_8kb_result_cap_work_over_holder_relay() {
    #[derive(Deserialize)]
    struct TestArgs {
        view: String,
    }

    let barrier = Arc::new(Barrier::new(2));
    let calls = Arc::new(AtomicUsize::new(0));
    let mut registry = v1_registry();
    {
        let barrier = Arc::clone(&barrier);
        let calls = Arc::clone(&calls);
        registry.set_handler(
            "thread_read",
            fn_handler(move |_, args| {
                calls.fetch_add(1, Ordering::SeqCst);
                let parsed: TestArgs = serde_json::from_value(args).unwrap();
                match parsed.view.as_str() {
                    "parallel" => {
                        // Only completes if Steady runs both read-only handlers concurrently.
                        barrier.wait();
                        ToolResult::text("parallel-ok")
                    }
                    "huge" => ToolResult::text("🦀".repeat(3_000)),
                    other => ToolResult::text(format!("ok:{other}")),
                }
            }),
        );
    }

    let mcp = Arc::new(McpServer::with_registry(registry));
    let home = Home::new();
    FakeClaude::install(&home, &Scenario::claude().with_turn(says("Ready")));
    let steady = home.start(options(&home, Arc::clone(&mcp)));
    let thread = Follower::of_a_new_thread(&home);
    thread.send("Start");
    thread.wait_for_turns(1);
    let socket = holder_socket(&steady, &thread.thread_id);

    let mut shim = LinkClient::connect(&socket).unwrap();
    let ServerMessage::ToolsCache { .. } = next_server_message(&mut shim) else {
        panic!("expected tools_cache");
    };

    let future = Timestamp::from_unix_millis(2_000_000_000_000).unwrap();

    // 1. Two concurrent read-only calls execute in parallel (crossing a 2-thread barrier).
    send_tools_call(
        &mut shim,
        future,
        json!({
            "jsonrpc": "2.0",
            "id": "p1",
            "method": "tools/call",
            "params": { "name": "thread_read", "arguments": { "view": "parallel" } }
        }),
    );
    send_tools_call(
        &mut shim,
        future,
        json!({
            "jsonrpc": "2.0",
            "id": "p2",
            "method": "tools/call",
            "params": { "name": "thread_read", "arguments": { "view": "parallel" } }
        }),
    );
    let r1 = next_call_response(&mut shim);
    let r2 = next_call_response(&mut shim);
    let ids: BTreeSet<String> = [
        r1["id"].as_str().unwrap().to_owned(),
        r2["id"].as_str().unwrap().to_owned(),
    ]
    .into_iter()
    .collect();
    assert_eq!(ids, BTreeSet::from(["p1".to_owned(), "p2".to_owned()]));
    assert_eq!(r1["result"]["content"][0]["text"], "parallel-ok");
    assert_eq!(r2["result"]["content"][0]["text"], "parallel-ok");

    // 2. Oversized result is capped at 8 KB of UTF-8 with cut notice and offset.
    send_tools_call(
        &mut shim,
        future,
        json!({
            "jsonrpc": "2.0",
            "id": "big",
            "method": "tools/call",
            "params": { "name": "thread_read", "arguments": { "view": "huge" } }
        }),
    );
    let big = next_call_response(&mut shim);
    assert_eq!(big["result"]["isError"], false);
    let text = big["result"]["content"][0]["text"].as_str().unwrap();
    assert!(text.len() <= MAX_RESULT_BYTES);
    assert!(text.contains("truncated") && text.contains("offset="));

    // 3. Spooled calls while Steady is down: one whose deadline expires before Steady comes back
    //    is never started, while one still within its deadline runs and replies.
    let _thread_id = thread.stop_with(steady);
    let before_restart = calls.load(Ordering::SeqCst);

    // Home's clock starts at 1_700_000_000_000 ms; advance by 120 s before Steady restarts.
    let expiring_deadline = Timestamp::from_unix_millis(1_700_000_060_000).unwrap();
    let live_deadline = Timestamp::from_unix_millis(1_700_000_300_000).unwrap();
    send_tools_call(
        &mut shim,
        expiring_deadline,
        json!({
            "jsonrpc": "2.0",
            "id": "expired",
            "method": "tools/call",
            "params": { "name": "thread_read", "arguments": { "view": "summary" } }
        }),
    );
    send_tools_call(
        &mut shim,
        live_deadline,
        json!({
            "jsonrpc": "2.0",
            "id": "in-time",
            "method": "tools/call",
            "params": { "name": "thread_read", "arguments": { "view": "summary" } }
        }),
    );
    home.advance_clock(Duration::from_secs(120));

    let _steady2 = home.start(options(&home, mcp));
    let mut responses = BTreeMap::new();
    while responses.len() < 2 {
        let resp = next_call_response(&mut shim);
        responses.insert(resp["id"].as_str().unwrap().to_owned(), resp);
    }
    assert_eq!(responses["expired"]["result"]["isError"], true);
    assert!(
        responses["expired"]["result"]["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains("deadline")
    );
    assert_eq!(responses["in-time"]["result"]["isError"], false);
    assert_eq!(
        responses["in-time"]["result"]["content"][0]["text"],
        "ok:summary"
    );
    assert_eq!(
        calls.load(Ordering::SeqCst),
        before_restart + 1,
        "only the non-expired spooled call may run"
    );
}

#[test]
fn pre_v1_holder_is_replaced_without_sending_link_broadcast() {
    let home = Home::new();
    let gate = home.claude().with_file_name("v0-holder-gate");
    let turn = TurnSpec::new()
        .with_action(Action::held_text_burst(
            2,
            "part",
            true,
            0,
            HoldSpec {
                before_chunk: 1,
                until_exists: gate.clone(),
            },
        ))
        .with_action(Action::wait_for_interrupt());
    let claude = FakeClaude::install(&home, &Scenario::claude().with_turn(turn));
    let steady = home.start(options(&home, Arc::new(McpServer::v1())));
    let thread = Follower::of_a_new_thread(&home);
    thread.send("Go");
    thread.wait_for_text("part0");

    let socket = holder_socket(&steady, &thread.thread_id);
    let thread_id = thread.stop_with(steady);
    fs::write(&gate, "").unwrap();

    // Wait until the real holder has spooled "part1" without acknowledging anything.
    {
        let mut reader = HolderClient::connect(&socket).unwrap();
        reader.read_from(0).unwrap();
        loop {
            match reader.next_message_timeout(PATIENCE).unwrap().unwrap() {
                HolderMessage::Record(rec) => {
                    if let Record::Output { bytes, .. } = rec.record
                        && String::from_utf8_lossy(&bytes).contains("part1")
                    {
                        break;
                    }
                }
                HolderMessage::CursorOutOfRange { acknowledged, .. } => {
                    reader.read_from(acknowledged).unwrap();
                }
                _ => {}
            }
        }
    }

    // Put a simulated pre-PR v0 holder on the socket: it rejects Hello(v1) with v0 and verifies
    // Steady never sends LinkBroadcast (tag 10).
    let aside = home.claude().with_file_name("v0-aside");
    fs::rename(&socket, &aside).unwrap();
    let listener = UnixListener::bind(&socket).unwrap();
    let saw_v1_hello = Arc::new(AtomicBool::new(false));
    let saw_broadcast = Arc::new(AtomicBool::new(false));
    {
        let saw_v1_hello = Arc::clone(&saw_v1_hello);
        let saw_broadcast = Arc::clone(&saw_broadcast);
        thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else {
                    return;
                };
                let _ = set_read_timeout(&stream, Some(PATIENCE));
                let mut decoder = Decoder::<ClientMessage>::new();
                let mut buf = [0u8; 1024];
                if let Ok(n) = stream.read(&mut buf) {
                    decoder.push(&buf[..n]);
                    while let Ok(Some(msg)) = decoder.next_message() {
                        match msg {
                            ClientMessage::Hello {
                                protocol_version, ..
                            } if protocol_version == PROTOCOL_VERSION => {
                                saw_v1_hello.store(true, Ordering::SeqCst);
                            }
                            ClientMessage::LinkBroadcast { .. } => {
                                saw_broadcast.store(true, Ordering::SeqCst);
                            }
                            _ => {}
                        }
                    }
                }
                let refusal = HolderMessage::Rejected {
                    protocol_version: 0,
                    reason: "protocol version 1 is unsupported (this holder speaks 0)".to_owned(),
                };
                let _ = stream.write_all(&protocol::encode(&refusal).unwrap());
                let _ = stream.shutdown(Shutdown::Both);
            }
        });
    }

    claude.script(&Scenario::claude().with_turn(says("Finished")));
    let _steady2 = home.start(options(&home, Arc::new(McpServer::v1())));
    let thread = Follower::follow(home.connect().0, thread_id);
    thread.wait_for_turns(2);

    assert!(saw_v1_hello.load(Ordering::SeqCst));
    assert!(
        !saw_broadcast.load(Ordering::SeqCst),
        "Steady must never send LinkBroadcast to a pre-v1 holder"
    );
    assert!(
        !socket.exists(),
        "incompatible v0 holder socket must be cleaned up after replacement"
    );
}

#[test]
fn mid_turn_widening_before_replacement_stays_capped_at_runs_with() {
    let calls = Arc::new(AtomicUsize::new(0));
    let mut registry = v1_registry();
    {
        let calls = Arc::clone(&calls);
        registry.set_handler(
            "delegate_task",
            fn_handler(move |ctx, _| {
                calls.fetch_add(1, Ordering::SeqCst);
                ToolResult::text(
                    json!({
                        "caller": ctx.thread_id.as_str(),
                        "cap": ctx.write_cap,
                    })
                    .to_string(),
                )
            }),
        );
    }

    let home = Home::new();
    let gate = home.claude().with_file_name("mid-turn-gate");
    let claude_path = home.claude();
    home.configure(&format!(
        r#"
        [profiles.work]
        harness = "claude"
        binary_path = "{0}"

        [profiles.wide]
        harness = "claude"
        binary_path = "{0}"
        "#,
        claude_path.display()
    ));

    let mut scenario =
        Scenario::claude().with_turn(TurnSpec::new().with_action(Action::held_text_burst(
            2,
            "working",
            true,
            0,
            HoldSpec {
                before_chunk: 1,
                until_exists: gate.clone(),
            },
        )));
    scenario.initialize.current_permission_mode = "default".to_owned();
    FakeClaude::install(&home, &scenario);

    let steady = home.start(options(&home, Arc::new(McpServer::with_registry(registry))));
    let (client, _) = home.connect();
    let thread = Follower::of_a_new_thread_with(
        client,
        Some(ThreadOptions {
            profile: Some("work".to_owned()),
            access_level: Some(AccessLevel::Supervised),
            plan_mode: Some(true),
            ..ThreadOptions::default()
        }),
    );
    thread.send("Start");
    thread.wait_for_text("working0");

    // Mid-Turn, switch profiles and widen access_level + disable plan_mode. Because a profile
    // switch waits for Replacement::AfterTurn, threads is updated immediately while runs_with
    // remains Supervised + plan_mode: true.
    thread.set(ThreadOptions {
        profile: Some("wide".to_owned()),
        access_level: Some(AccessLevel::FullAccess),
        plan_mode: Some(false),
        ..ThreadOptions::default()
    });

    let (thread_row, runs_with) = steady
        .database()
        .read(|connection| {
            let t = threads::get(connection, &thread.thread_id)?.expect("thread exists");
            let rw = harness_sessions::current(connection, &thread.thread_id)?
                .process
                .expect("process still running")
                .runs_with
                .expect("runs_with recorded");
            Ok((t, rw))
        })
        .unwrap();
    assert_eq!(thread_row.access_level, AccessLevel::FullAccess);
    assert!(!thread_row.plan_mode);
    assert_eq!(runs_with.access_level, AccessLevel::Supervised);
    assert!(runs_with.plan_mode);

    let socket = holder_socket(&steady, &thread.thread_id);
    let mut shim = LinkClient::connect(&socket).unwrap();
    let ServerMessage::ToolsCache { .. } = next_server_message(&mut shim) else {
        panic!("expected tools_cache");
    };

    let future = Timestamp::from_unix_millis(2_000_000_000_000).unwrap();

    // 1. isolation: "worktree" must still be refused because the running Turn is in plan mode.
    send_tools_call(
        &mut shim,
        future,
        json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "tools/call",
            "params": {
                "name": "delegate_task",
                "arguments": { "task": "edit", "isolation": "worktree" }
            }
        }),
    );
    let resp = next_call_response(&mut shim);
    assert_eq!(resp["result"]["isError"], true);
    assert!(
        resp["result"]["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains("worktree")
    );
    assert_eq!(calls.load(Ordering::SeqCst), 0);

    // 2. delegate_task without worktree runs with the running Turn's stricter runs_with cap.
    send_tools_call(
        &mut shim,
        future,
        json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "tools/call",
            "params": {
                "name": "delegate_task",
                "arguments": { "task": "research" }
            }
        }),
    );
    let resp = next_call_response(&mut shim);
    assert_eq!(resp["result"]["isError"], false);
    let body: Value = serde_json::from_str(resp["result"]["content"][0]["text"].as_str().unwrap())
        .expect("json body");
    assert_eq!(
        body["cap"],
        json!({ "access_level": "supervised", "plan_mode": true })
    );
    assert_eq!(calls.load(Ordering::SeqCst), 1);

    fs::write(&gate, "").unwrap();
    thread.wait_for_turns(1);
}

#[test]
fn spooled_link_frame_in_same_batch_as_exit_is_not_dispatched() {
    let calls = Arc::new(AtomicUsize::new(0));
    let mut registry = v1_registry();
    {
        let calls = Arc::clone(&calls);
        registry.set_handler(
            "delegate_task",
            fn_handler(move |_, _| {
                calls.fetch_add(1, Ordering::SeqCst);
                ToolResult::text("should-not-run")
            }),
        );
    }

    let mcp = Arc::new(McpServer::with_registry(registry));
    let home = Home::new();
    let gate = home.claude().with_file_name("exit-batch-gate");
    let turn = TurnSpec::new()
        .with_action(Action::held_text_burst(
            2,
            "part",
            true,
            0,
            HoldSpec {
                before_chunk: 1,
                until_exists: gate.clone(),
            },
        ))
        .with_action(Action::exit(0));
    FakeClaude::install(&home, &Scenario::claude().with_turn(turn));

    let steady = home.start(options(&home, Arc::clone(&mcp)));
    let thread = Follower::of_a_new_thread(&home);
    thread.send("Go");
    thread.wait_for_text("part0");

    let socket = holder_socket(&steady, &thread.thread_id);
    let thread_id = thread.stop_with(steady);

    // While Steady is down, spool a LinkFrame and immediately let the child exit so LinkFrame
    // and Record::Exit land in the same recovery batch.
    let mut shim = LinkClient::connect(&socket).unwrap();
    let ServerMessage::ToolsCache { .. } = next_server_message(&mut shim) else {
        panic!("expected tools_cache");
    };
    let future = Timestamp::from_unix_millis(2_000_000_000_000).unwrap();
    send_tools_call(
        &mut shim,
        future,
        json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "tools/call",
            "params": { "name": "delegate_task", "arguments": { "task": "after-exit" } }
        }),
    );
    fs::write(&gate, "").unwrap();

    // Wait until Record::Exit is durably in the holder spool without acknowledging it.
    {
        let mut reader = HolderClient::connect(&socket).unwrap();
        reader.read_from(0).unwrap();
        loop {
            match reader.next_message_timeout(PATIENCE).unwrap().unwrap() {
                HolderMessage::Record(SpooledRecord {
                    record: Record::Exit { .. },
                    ..
                }) => break,
                HolderMessage::CursorOutOfRange { acknowledged, .. } => {
                    reader.read_from(acknowledged).unwrap();
                }
                _ => {}
            }
        }
    }

    let steady2 = home.start(options(&home, mcp));
    wait_for("exited process to be cleared", || {
        let session = steady2
            .database()
            .read(|c| harness_sessions::current(c, &thread_id))
            .ok()?;
        session.process.is_none().then_some(())
    });

    assert_eq!(
        calls.load(Ordering::SeqCst),
        0,
        "LinkFrame in the same batch as Record::Exit must not be dispatched"
    );
}

#[test]
fn link_frame_with_same_batch_disconnect_replays_on_reconnect() {
    let calls = Arc::new(AtomicUsize::new(0));
    let mut registry = v1_registry();
    {
        let calls = Arc::clone(&calls);
        registry.set_handler(
            "thread_read",
            fn_handler(move |_, _| {
                calls.fetch_add(1, Ordering::SeqCst);
                ToolResult::text("replayed-ok")
            }),
        );
    }

    let mcp = Arc::new(McpServer::with_registry(registry));
    let home = Home::new();
    FakeClaude::install(&home, &Scenario::claude().with_turn(says("Ready")));
    let steady = home.start(options(&home, Arc::clone(&mcp)));
    let thread = Follower::of_a_new_thread(&home);
    thread.send("Start");
    thread.wait_for_turns(1);

    // Wait for Record::InputWritten to be ingested before stopping Steady: the holder writes child
    // stdin outside its lock, so child stdout and TurnFinished can commit first, and otherwise
    // steady2 replays the unwritten Turn 1 prompt via WriteInput on reconnect.
    wait_for("Turn 1 input to be recorded as written", || {
        steady
            .database()
            .read(|c| Ok(outbox::unwritten(c, &thread.thread_id)?.is_empty()))
            .ok()?
            .then_some(())
    });
    // Read base_cursor only after stop_with joins every runner thread so trailing stdout frames
    // (such as FakeClaude's command_lifecycle after result) cannot advance holders.cursor between
    // reading it and Steady exiting. Drop db before steady2 opens SQLite so WAL closes cleanly.
    let db = Arc::clone(steady.database());
    let thread_id = thread.stop_with(steady);
    let (socket, base_cursor) = db
        .read(|c| {
            let holder = holders::of_thread(c, &thread_id)?
                .into_iter()
                .next()
                .expect("holder recorded");
            Ok((holder.paths.socket, holder.cursor))
        })
        .unwrap();
    drop(db);

    // Stop the real holder cleanly and wait until it closes the connection (after unlinking its
    // own socket) so it cannot unlink our scripted holder's socket afterwards.
    if let Ok(mut client) = HolderClient::connect(&socket) {
        let _ = client.signal(Signal::Kill);
        let _ = client.read_from(0);
        while let Ok(Some(msg)) = client.next_message_timeout(PATIENCE) {
            match msg {
                HolderMessage::Record(SpooledRecord {
                    seq,
                    record: Record::Exit { .. },
                }) => {
                    let _ = client.acknowledge(seq);
                }
                HolderMessage::CursorOutOfRange { acknowledged, .. } => {
                    let _ = client.read_from(acknowledged);
                }
                _ => {}
            }
        }
    }
    let _ = fs::remove_file(&socket);

    let future = Timestamp::from_unix_millis(2_000_000_000_000).unwrap();
    let call_bytes = encode_shim_frame(&ShimMessage::ToolsCall {
        deadline: future,
        request: json!({
            "jsonrpc": "2.0",
            "id": 42,
            "method": "tools/call",
            "params": { "name": "thread_read", "arguments": { "view": "summary" } }
        }),
    })
    .unwrap();

    let output_seq = base_cursor + 1;
    let link_seq = base_cursor + 2;

    fn read_client_msg(
        stream: &mut UnixStream,
        decoder: &mut Decoder<ClientMessage>,
    ) -> ClientMessage {
        let mut buf = [0u8; 4096];
        loop {
            if let Some(msg) = decoder.next_message().expect("valid client frame") {
                return msg;
            }
            let n = stream.read(&mut buf).expect("read client bytes");
            assert!(n > 0, "unexpected EOF from Steady");
            decoder.push(&buf[..n]);
        }
    }

    fn handshake_until_read_from(
        stream: &mut UnixStream,
        decoder: &mut Decoder<ClientMessage>,
        acknowledged: Seq,
        last: Seq,
    ) -> Seq {
        let hello = read_client_msg(stream, decoder);
        assert!(matches!(
            hello,
            ClientMessage::Hello {
                protocol_version: PROTOCOL_VERSION,
                ..
            }
        ));
        stream
            .write_all(
                &protocol::encode(&HolderMessage::Welcome {
                    protocol_version: PROTOCOL_VERSION,
                })
                .unwrap(),
            )
            .unwrap();
        loop {
            match read_client_msg(stream, decoder) {
                ClientMessage::ReadFrom { cursor: Seq::MAX } => {
                    stream
                        .write_all(
                            &protocol::encode(&HolderMessage::CursorOutOfRange {
                                cursor: Seq::MAX,
                                acknowledged,
                                last,
                            })
                            .unwrap(),
                        )
                        .unwrap();
                }
                ClientMessage::ReadFrom { cursor } => return cursor,
                ClientMessage::LinkBroadcast { .. } => {}
                other => panic!("unexpected pre-ReadFrom message: {other:?}"),
            }
        }
    }

    let listener = UnixListener::bind(&socket).unwrap();
    let calls_check = Arc::clone(&calls);
    let scripted = thread::spawn(move || {
        // Connection 1: deliver Output(C+1) + LinkFrame(C+2) in a single write and immediately
        // close the socket so Output, LinkFrame, and Wake::Disconnected arrive in one batch.
        let (mut conn1, _) = listener.accept().unwrap();
        set_read_timeout(&conn1, Some(PATIENCE)).unwrap();
        let mut dec1 = Decoder::new();
        let cursor1 = handshake_until_read_from(&mut conn1, &mut dec1, base_cursor, link_seq);
        assert_eq!(cursor1, base_cursor);

        let mut combined = protocol::encode(&HolderMessage::Record(SpooledRecord {
            seq: output_seq,
            record: Record::Output {
                stream: OutputStream::Stderr,
                bytes: b"diagnostic line\n".to_vec(),
            },
        }))
        .unwrap();
        combined.extend_from_slice(
            &protocol::encode(&HolderMessage::Record(SpooledRecord {
                seq: link_seq,
                record: Record::LinkFrame {
                    link: 7,
                    bytes: call_bytes.clone(),
                },
            }))
            .unwrap(),
        );
        conn1.write_all(&combined).unwrap();
        conn1.shutdown(Shutdown::Both).unwrap();
        drop(conn1);

        // Connection 2: Steady must resume from output_seq (C+1), leaving link_seq (C+2)
        // unacknowledged and undispatched until now.
        let (mut conn2, _) = listener.accept().unwrap();
        set_read_timeout(&conn2, Some(PATIENCE)).unwrap();
        let mut dec2 = Decoder::new();
        let cursor2 = handshake_until_read_from(&mut conn2, &mut dec2, output_seq, link_seq);
        assert_eq!(
            cursor2, output_seq,
            "Output must commit while same-batch LinkFrame stays unacknowledged for replay"
        );
        assert_eq!(
            calls_check.load(Ordering::SeqCst),
            0,
            "LinkFrame must not run against a disconnected writer"
        );

        // Replay LinkFrame(C+2) on the live connection and wait for Acknowledge + LinkReply.
        conn2
            .write_all(
                &protocol::encode(&HolderMessage::Record(SpooledRecord {
                    seq: link_seq,
                    record: Record::LinkFrame {
                        link: 7,
                        bytes: call_bytes,
                    },
                }))
                .unwrap(),
            )
            .unwrap();

        let mut acked = false;
        let mut reply_bytes = None;
        while !acked || reply_bytes.is_none() {
            match read_client_msg(&mut conn2, &mut dec2) {
                ClientMessage::Acknowledge { seq } if seq >= link_seq => acked = true,
                ClientMessage::LinkReply { link: 7, bytes } => reply_bytes = Some(bytes),
                ClientMessage::LinkBroadcast { .. } | ClientMessage::Acknowledge { .. } => {}
                other => panic!("unexpected message on connection 2: {other:?}"),
            }
        }
        reply_bytes.unwrap()
    });

    let _steady2 = home.start(options(&home, mcp));
    let reply_bytes = scripted.join().expect("scripted holder succeeded");
    let ServerMessage::ToolsCallResponse { response } =
        decode_server_frame(&reply_bytes).expect("valid server frame")
    else {
        panic!("expected tools_call_response");
    };
    assert_eq!(response["id"], 42);
    assert_eq!(response["result"]["isError"], false);
    assert_eq!(response["result"]["content"][0]["text"], "replayed-ok");
    assert_eq!(calls.load(Ordering::SeqCst), 1);
}

#[test]
fn mid_turn_widening_exiting_holder_signals_stopping_and_never_escalates() {
    let delegate_calls = Arc::new(AtomicUsize::new(0));
    let (entered_tx, entered_rx) = std::sync::mpsc::channel();
    let (stopped_tx, stopped_rx) = std::sync::mpsc::channel();
    let mut registry = v1_registry();
    {
        let delegate_calls = Arc::clone(&delegate_calls);
        registry.set_handler(
            "delegate_task",
            fn_handler(move |_, _| {
                delegate_calls.fetch_add(1, Ordering::SeqCst);
                ToolResult::text("should-not-escalate")
            }),
        );
    }
    {
        let entered_tx = std::sync::Mutex::new(Some(entered_tx));
        let stopped_tx = std::sync::Mutex::new(Some(stopped_tx));
        registry.set_handler(
            "thread_read",
            fn_handler(move |ctx, _| {
                if let Some(tx) = entered_tx.lock().unwrap().take() {
                    let _ = tx.send(());
                }
                let deadline = std::time::Instant::now() + PATIENCE;
                while std::time::Instant::now() < deadline {
                    if ctx.stopping.load(Ordering::Acquire) {
                        if let Some(tx) = stopped_tx.lock().unwrap().take() {
                            let _ = tx.send(true);
                        }
                        return ToolResult::error("stopped");
                    }
                    thread::sleep(Duration::from_millis(1));
                }
                if let Some(tx) = stopped_tx.lock().unwrap().take() {
                    let _ = tx.send(false);
                }
                ToolResult::text("timed-out-waiting-for-stop")
            }),
        );
    }

    let home = Home::new();
    let gate = home.claude().with_file_name("mid-turn-exit-gate");
    let claude_path = home.claude();
    home.configure(&format!(
        r#"
        [profiles.work]
        harness = "claude"
        binary_path = "{0}"

        [profiles.wide]
        harness = "claude"
        binary_path = "{0}"
        "#,
        claude_path.display()
    ));

    let mut scenario = Scenario::claude().with_turn(
        TurnSpec::new()
            .with_action(Action::held_text_burst(
                2,
                "working",
                true,
                0,
                HoldSpec {
                    before_chunk: 1,
                    until_exists: gate.clone(),
                },
            ))
            .with_action(Action::exit(0)),
    );
    scenario.initialize.current_permission_mode = "default".to_owned();
    FakeClaude::install(&home, &scenario);

    let steady = home.start(options(&home, Arc::new(McpServer::with_registry(registry))));
    let (client, _) = home.connect();
    let thread = Follower::of_a_new_thread_with(
        client,
        Some(ThreadOptions {
            profile: Some("work".to_owned()),
            access_level: Some(AccessLevel::Supervised),
            plan_mode: Some(true),
            ..ThreadOptions::default()
        }),
    );
    thread.send("Start");
    thread.wait_for_text("working0");

    // Mid-Turn, widen Thread options while waiting for Replacement::AfterTurn.
    thread.set(ThreadOptions {
        profile: Some("wide".to_owned()),
        access_level: Some(AccessLevel::FullAccess),
        plan_mode: Some(false),
        ..ThreadOptions::default()
    });

    let socket = holder_socket(&steady, &thread.thread_id);
    let mut shim = LinkClient::connect(&socket).unwrap();
    let ServerMessage::ToolsCache { .. } = next_server_message(&mut shim) else {
        panic!("expected tools_cache");
    };

    let future = Timestamp::from_unix_millis(2_000_000_000_000).unwrap();
    // Start a blocking read call so a worker is in flight when the holder exits.
    send_tools_call(
        &mut shim,
        future,
        json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "tools/call",
            "params": { "name": "thread_read", "arguments": { "view": "summary" } }
        }),
    );
    entered_rx
        .recv_timeout(PATIENCE)
        .expect("read worker entered handler");

    // Queue an escalated worktree delegation right before releasing the gate so the holder exits.
    send_tools_call(
        &mut shim,
        future,
        json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "tools/call",
            "params": {
                "name": "delegate_task",
                "arguments": { "task": "edit", "isolation": "worktree" }
            }
        }),
    );
    fs::write(&gate, "").unwrap();

    wait_for("exited process to be cleared", || {
        let session = steady
            .database()
            .read(|c| harness_sessions::current(c, &thread.thread_id))
            .ok()?;
        session.process.is_none().then_some(())
    });

    // Must observe stopping=true from the holder exit itself (before shutting down Steady).
    assert!(
        stopped_rx
            .recv_timeout(PATIENCE)
            .expect("in-flight worker finished after holder exit"),
        "in-flight worker must observe stopping=true when the holder exits"
    );

    // Join Steady's runner and every MCP worker before asserting delegate_task never ran.
    let _thread_id = thread.stop_with(steady);
    assert_eq!(
        delegate_calls.load(Ordering::SeqCst),
        0,
        "exiting mid-Turn widened holder must never run escalated worktree delegate_task"
    );
}
