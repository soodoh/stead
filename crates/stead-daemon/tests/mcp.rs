//! Seam 2 integration tests for Steady's caller-bound MCP server: a real in-process Steady,
//! real detached `steady hold` holders, `stead-fake-harness`, and `LinkClient` acting as
//! `steady mcp`.

mod common;

use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Barrier};
use std::time::Duration;

use common::claude::{FakeClaude, Follower, says};
use common::{Home, PATIENCE, wait_for};
use serde::Deserialize;
use serde_json::{Value, json};
use stead_daemon::database::{harness_sessions, holders, threads};
use stead_daemon::mcp::link::{ServerMessage, ShimMessage, decode_server_frame, encode_shim_frame};
use stead_daemon::mcp::registry::fn_handler;
use stead_daemon::mcp::result::{MAX_RESULT_BYTES, ToolResult};
use stead_daemon::mcp::tools::v1_registry;
use stead_daemon::mcp::{MCP_PROTOCOL_VERSION, McpServer, SERVER_NAME};
use stead_daemon::serve::{Options, RunningSteady};
use stead_daemon::session::SteadyRequests;
use stead_fake_harness::Scenario;
use stead_holder::client::LinkClient;
use stead_protocol::Timestamp;
use stead_protocol::thread::{
    AccessLevel, RunId, Thread, ThreadOptions, ThreadParent, ThreadState,
};
use stead_protocol::thread_log::{ItemId, ThreadId};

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
