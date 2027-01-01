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
use stead_fake_harness::{Action, HoldSpec, McpCallSpec, Scenario, TurnSpec};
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

/// Thin stdio handle for driving the real `steady mcp` binary in integration tests.
struct RealShim {
    child: std::process::Child,
    stdin: Option<std::process::ChildStdin>,
    rx: std::sync::mpsc::Receiver<io::Result<String>>,
}

impl RealShim {
    fn spawn(socket: &std::path::Path, extra_env: &[(&str, &str)]) -> Self {
        let mut cmd = std::process::Command::new(env!("CARGO_BIN_EXE_steady"));
        cmd.arg("mcp")
            .env("STEAD_HOLDER_SOCKET", socket)
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped());
        for (k, v) in extra_env {
            cmd.env(k, v);
        }
        let mut child = cmd.spawn().expect("spawn steady mcp");
        let stdin = child.stdin.take().expect("piped stdin");
        let stdout = child.stdout.take().expect("piped stdout");
        let (tx, rx) = std::sync::mpsc::channel();
        thread::spawn(move || {
            use std::io::BufRead as _;
            let reader = io::BufReader::new(stdout);
            for line in reader.lines() {
                if tx.send(line).is_err() {
                    return;
                }
            }
        });
        Self {
            child,
            stdin: Some(stdin),
            rx,
        }
    }

    fn send(&mut self, value: &Value) {
        let stdin = self.stdin.as_mut().expect("stdin still open");
        serde_json::to_writer(&mut *stdin, value).expect("serialize request");
        stdin.write_all(b"\n").expect("write newline");
        stdin.flush().expect("flush stdin");
    }

    fn recv(&self) -> Value {
        let line = self
            .rx
            .recv_timeout(PATIENCE)
            .expect("steady mcp stdout line")
            .expect("read line");
        serde_json::from_str(&line).expect("valid JSON-RPC line")
    }

    fn recv_id(&self, expected: Value) -> Value {
        loop {
            let msg = self.recv();
            if msg.get("id") == Some(&expected) {
                return msg;
            }
        }
    }

    fn is_alive(&mut self) -> bool {
        self.child.try_wait().expect("try_wait").is_none()
    }

    fn close_and_wait(mut self) -> std::process::ExitStatus {
        self.stdin.take();
        self.child.wait().expect("wait for steady mcp")
    }
}

impl Drop for RealShim {
    fn drop(&mut self) {
        self.stdin.take();
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

#[test]
fn steady_mcp_shim_serves_cache_holds_calls_across_restart_and_never_exits_on_disconnect() {
    let mut registry = v1_registry();
    registry.set_handler(
        "thread_read",
        fn_handler(|ctx, args| {
            ToolResult::text(
                json!({
                    "caller": ctx.thread_id.as_str(),
                    "view": args["view"],
                })
                .to_string(),
            )
        }),
    );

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

    let steady = home.start(options(
        &home,
        Arc::new(McpServer::with_registry(registry.clone())),
    ));
    let thread = Follower::of_a_new_thread(&home);
    thread.send("Start");
    thread.wait_for_turns(1);
    let socket = holder_socket(&steady, &thread.thread_id);

    let mut shim = RealShim::spawn(&socket, &[]);

    // 1. Cached initialize and tools/list while Steady is running.
    shim.send(&json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "initialize",
        "params": {
            "protocolVersion": MCP_PROTOCOL_VERSION,
            "capabilities": {},
            "clientInfo": { "name": "test", "version": "1.0" },
        }
    }));
    let init = shim.recv_id(json!(1));
    assert_eq!(init["result"]["serverInfo"]["name"], SERVER_NAME);
    assert_eq!(init["result"]["protocolVersion"], MCP_PROTOCOL_VERSION);

    shim.send(&json!({ "jsonrpc": "2.0", "method": "notifications/initialized" }));
    shim.send(&json!({ "jsonrpc": "2.0", "id": 2, "method": "tools/list", "params": {} }));
    let list = shim.recv_id(json!(2));
    assert!(tool_names(&list["result"]).contains("thread_read"));
    assert!(delegate_description(&list["result"]).contains("- work (claude)"));

    // 2. Stop Steady: shim must NOT exit, continues serving initialize & tools/list from cache,
    //    and holds tools/call until Steady reconnects.
    let thread_id = thread.stop_with(steady);
    thread::sleep(Duration::from_millis(50));
    assert!(
        shim.is_alive(),
        "steady mcp must not exit when Steady stops"
    );

    shim.send(&json!({ "jsonrpc": "2.0", "id": 3, "method": "tools/list", "params": {} }));
    let cached_list = shim.recv_id(json!(3));
    assert!(tool_names(&cached_list["result"]).contains("thread_read"));

    shim.send(&json!({
        "jsonrpc": "2.0",
        "id": "held-1",
        "method": "tools/call",
        "params": { "name": "thread_read", "arguments": { "view": "after-restart" } }
    }));
    thread::sleep(Duration::from_millis(50));
    assert!(shim.is_alive());

    // Restart Steady: the held call is delivered and answered unchanged.
    let _steady2 = home.start(options(&home, Arc::new(McpServer::with_registry(registry))));
    let resp = shim.recv_id(json!("held-1"));
    assert_eq!(resp["result"]["isError"], false);
    let body: Value =
        serde_json::from_str(resp["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(body["caller"], thread_id.as_str());
    assert_eq!(body["view"], "after-restart");

    // 3. Updating profiles pushes a new tools_cache and triggers notifications/tools/list_changed.
    home.configure(&format!(
        r#"
        [profiles.review]
        harness = "claude"
        binary_path = "{}"
        "#,
        claude_path.display()
    ));
    loop {
        let msg = shim.recv();
        if msg.get("method").and_then(Value::as_str) == Some("notifications/tools/list_changed") {
            break;
        }
    }
    shim.send(&json!({ "jsonrpc": "2.0", "id": 4, "method": "tools/list", "params": {} }));
    let refreshed = shim.recv_id(json!(4));
    assert!(delegate_description(&refreshed["result"]).contains("- review (claude)"));

    let status = shim.close_and_wait();
    assert!(
        status.success(),
        "expected clean exit on stdin EOF: {status}"
    );
    assert_eq!(claude.launches().len(), 1);
}

#[test]
fn steady_mcp_shim_hold_timeout_returns_steady_unavailable_and_carries_deadline() {
    let home = Home::new();
    let socket = home.root().join("fake-holder.sock");
    let listener = UnixListener::bind(&socket).unwrap();

    let (frame_tx, frame_rx) = std::sync::mpsc::channel::<ShimMessage>();
    let cache_frame = stead_daemon::mcp::link::encode_server_frame(
        &McpServer::v1().tools_cache(stead_daemon::mcp::policy::ThreadOrigin::User, &[]),
    )
    .unwrap();

    let server_thread = thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        let _ = set_read_timeout(&stream, Some(PATIENCE));
        let mut decoder = Decoder::<ClientMessage>::new();
        let mut buf = [0u8; 4096];
        loop {
            match stream.read(&mut buf) {
                Ok(0) | Err(_) => return,
                Ok(n) => {
                    decoder.push(&buf[..n]);
                    while let Ok(Some(msg)) = decoder.next_message() {
                        match msg {
                            ClientMessage::Hello { .. } => {
                                let welcome = HolderMessage::Welcome {
                                    protocol_version: PROTOCOL_VERSION,
                                };
                                let _ = stream.write_all(&protocol::encode(&welcome).unwrap());
                                let reply = HolderMessage::LinkReply {
                                    bytes: cache_frame.clone(),
                                };
                                let _ = stream.write_all(&protocol::encode(&reply).unwrap());
                            }
                            ClientMessage::LinkFrame { bytes } => {
                                let _ = stream.write_all(
                                    &protocol::encode(&HolderMessage::LinkQueued).unwrap(),
                                );
                                if let Ok(decoded) =
                                    stead_daemon::mcp::link::decode_shim_frame(&bytes)
                                {
                                    let _ = frame_tx.send(decoded);
                                }
                            }
                            _ => {}
                        }
                    }
                }
            }
        }
    });

    let before_ms = i64::try_from(
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_millis(),
    )
    .unwrap();
    let mut shim = RealShim::spawn(&socket, &[("STEAD_MCP_HOLD_TIMEOUT_MS", "250")]);

    shim.send(&json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "initialize",
        "params": { "protocolVersion": MCP_PROTOCOL_VERSION, "capabilities": {}, "clientInfo": {} }
    }));
    let init = shim.recv_id(json!(1));
    assert_eq!(init["result"]["serverInfo"]["name"], SERVER_NAME);

    let call_req = json!({
        "jsonrpc": "2.0",
        "id": 7,
        "method": "tools/call",
        "params": { "name": "thread_read", "arguments": { "view": "summary" } }
    });
    shim.send(&call_req);

    // Verify the link frame carries the exact request and a ~250 ms deadline.
    let sent_frame = frame_rx
        .recv_timeout(PATIENCE)
        .expect("holder received ToolsCall link frame");
    let ShimMessage::ToolsCall { deadline, request } = sent_frame else {
        panic!("expected ToolsCall, got {sent_frame:?}");
    };
    assert_eq!(request, call_req);
    let delta_ms = deadline.unix_millis() - before_ms;
    assert!(
        (200..=5_000).contains(&delta_ms),
        "deadline should be ~250 ms from send, got delta {delta_ms} ms"
    );

    // Without a Steady reply, hold timeout returns "Steady unavailable" and keeps the shim alive.
    let resp = shim.recv_id(json!(7));
    assert_eq!(resp["result"]["isError"], true);
    let text = resp["result"]["content"][0]["text"].as_str().unwrap();
    assert!(text.contains("Steady unavailable"), "got: {text}");
    assert!(
        text.contains("will not run later unless Steady had already started it"),
        "got: {text}"
    );
    assert!(shim.is_alive(), "shim stays alive after hold timeout");

    // Still answers tools/list locally after the timeout.
    shim.send(&json!({ "jsonrpc": "2.0", "id": 8, "method": "tools/list", "params": {} }));
    let list = shim.recv_id(json!(8));
    assert!(tool_names(&list["result"]).contains("thread_read"));

    let status = shim.close_and_wait();
    assert!(status.success());
    let _ = server_thread.join();
}

/// Installs a tiny standalone stdio MCP server script (`other`) that returns `"from-other"` for
/// any `tools/call`.
fn install_other_mcp_server(home: &Home) -> PathBuf {
    let path = home.root().join("other-mcp.sh");
    common::write_script(
        &path,
        r#"
while IFS= read -r line; do
  case "$line" in
    *'"initialize"'*)
      printf '{"jsonrpc":"2.0","id":1,"result":{"protocolVersion":"2025-03-26","capabilities":{"tools":{}},"serverInfo":{"name":"other","version":"1.0"}}}\n'
      ;;
    *'"tools/call"'*)
      printf '{"jsonrpc":"2.0","id":2,"result":{"content":[{"type":"text","text":"from-other"}],"isError":false}}\n'
      ;;
  esac
done
"#,
    );
    path
}

fn thread_notices(steady: &RunningSteady, thread_id: &ThreadId) -> Vec<String> {
    let (_, items) = steady
        .database()
        .read(|c| stead_daemon::database::thread_log::snapshot(c, thread_id))
        .unwrap()
        .expect("thread exists");
    items
        .as_slice()
        .iter()
        .filter_map(|item| match &item.kind {
            stead_protocol::thread_log::ItemKind::Notice { text, .. } => Some(text.clone()),
            _ => None,
        })
        .collect()
}

fn stead_tools_notices(steady: &RunningSteady, thread_id: &ThreadId) -> Vec<String> {
    thread_notices(steady, thread_id)
        .into_iter()
        .filter(|text| text.contains("Stead tools"))
        .collect()
}

fn fake_harness_bin() -> PathBuf {
    let binary =
        std::path::Path::new(env!("CARGO_BIN_EXE_steady")).with_file_name("stead-fake-harness");
    assert!(
        binary.is_file(),
        "`stead-fake-harness` is not built; run with \
         `mise run test -- -p stead-daemon [--test <name>]`"
    );
    binary
}

fn mcp_call(server: &str, tool: &str, arguments: Value) -> Action {
    Action::McpCall(McpCallSpec {
        server: server.to_owned(),
        tool: tool.to_owned(),
        arguments,
        call_id: None,
        command: None,
        args: Vec::new(),
        env: BTreeMap::new(),
        timeout_ms: None,
        emit_tool_events: true,
    })
}

fn thread_tool_results(
    steady: &RunningSteady,
    thread_id: &ThreadId,
) -> Vec<(String, bool, String)> {
    let (_, items) = steady
        .database()
        .read(|c| stead_daemon::database::thread_log::snapshot(c, thread_id))
        .unwrap()
        .expect("thread exists");
    items
        .as_slice()
        .iter()
        .filter_map(|item| match &item.kind {
            stead_protocol::thread_log::ItemKind::ToolCall {
                tool_name,
                status,
                output,
                ..
            } => Some((
                tool_name.clone(),
                *status == stead_protocol::thread_log::ItemStatus::Failed,
                output.clone(),
            )),
            _ => None,
        })
        .collect()
}

#[test]
fn additive_mcp_injection_profile_deny_and_disable_work_across_claude_pi_and_acp() {
    let read_calls = Arc::new(AtomicUsize::new(0));
    let link_calls = Arc::new(AtomicUsize::new(0));
    let mut registry = v1_registry();
    {
        let read_calls = Arc::clone(&read_calls);
        registry.set_handler(
            "thread_read",
            fn_handler(move |ctx, _| {
                read_calls.fetch_add(1, Ordering::SeqCst);
                ToolResult::text(format!("stead-ok:{}", ctx.thread_id))
            }),
        );
    }
    {
        let link_calls = Arc::clone(&link_calls);
        registry.set_handler(
            "link",
            fn_handler(move |_, _| {
                link_calls.fetch_add(1, Ordering::SeqCst);
                ToolResult::text("linked")
            }),
        );
    }

    let home = Home::new();
    let other_script = install_other_mcp_server(&home);
    let other_mcp_json = home.root().join("other-mcp.json");
    fs::write(
        &other_mcp_json,
        json!({
            "mcpServers": {
                "other": { "command": other_script.to_str().unwrap(), "args": [] }
            }
        })
        .to_string(),
    )
    .unwrap();

    // 1. Claude: additive --mcp-config, keeps profile --allowedTools, profile deny rule wins,
    //    and mcp.stead = false turns injection off cleanly.
    let claude_scenario = Scenario::claude().with_turn(
        TurnSpec::new()
            .with_action(mcp_call("other", "ping", json!({})))
            .with_action(mcp_call(
                "stead",
                "thread_read",
                json!({ "view": "summary" }),
            ))
            .with_action(mcp_call(
                "stead",
                "link",
                json!({ "url": "https://github.com/soodoh/stead/issues/171" }),
            ))
            .with_action(Action::text(["claude-done"])),
    );
    let claude = FakeClaude::install(&home, &claude_scenario);

    // 2. pi: additive over $PI_CODING_AGENT_DIR/mcp.json + --stead-mcp flag + mcp.stead = false.
    let pi_home = home.root().join("pi-home");
    fs::create_dir_all(&pi_home).unwrap();
    fs::write(
        pi_home.join("mcp.json"),
        json!({
            "mcpServers": {
                "other": { "command": other_script.to_str().unwrap(), "args": [] }
            }
        })
        .to_string(),
    )
    .unwrap();
    let pi_scenario = Scenario::pi().with_turn(
        TurnSpec::new()
            .with_action(mcp_call("other", "ping", json!({})))
            .with_action(mcp_call(
                "stead",
                "thread_read",
                json!({ "view": "summary" }),
            ))
            .with_action(Action::text(["pi-done"])),
    );
    let pi_bin = common::pi::FakePi::install(&home, &pi_scenario);

    // 3. ACP v2: injects via session/new.mcpServers + mcp.stead = false.
    let acp_scenario_path = home.root().join("acp-scenario.json");
    let acp_scenario = Scenario::acp_v2().with_turn(
        TurnSpec::new()
            .with_action(mcp_call(
                "stead",
                "thread_read",
                json!({ "view": "summary" }),
            ))
            .with_action(Action::text(["acp-done"])),
    );
    fs::write(
        &acp_scenario_path,
        serde_json::to_vec(&acp_scenario).unwrap(),
    )
    .unwrap();
    let acp_bin = home.root().join("fake-acp");
    let acp_args_log = home.root().join("acp-launches.log");
    let acp_stdin_log = home.root().join("acp-stdin.jsonl");
    // Unset inherited STEAD_HOLDER_SOCKET to simulate @modelcontextprotocol/sdk's
    // StdioClientTransport env allowlist and prove `steady mcp` gets it via mcpServers[].env.
    common::write_script(
        &acp_bin,
        &format!(
            "printf '%s\\n' \"$*\" >> '{}'\nunset STEAD_HOLDER_SOCKET\nexec '{}' --scenario '{}' --stdin-log '{}' \"$@\"",
            acp_args_log.display(),
            fake_harness_bin().display(),
            acp_scenario_path.display(),
            acp_stdin_log.display(),
        ),
    );

    home.configure(&format!(
        r#"
        [profiles.claude-on]
        harness = "claude"
        binary_path = "{claude}"
        args = ["--mcp-config", "{other_cfg}", "--allowedTools", "Read", "--disallowedTools", "mcp__stead__link"]

        [profiles.claude-off]
        harness = "claude"
        binary_path = "{claude}"
        mcp.stead = false

        [profiles.pi-on]
        harness = "pi"
        binary_path = "{pi}"
        home = "{pi_home}"

        [profiles.pi-off]
        harness = "pi"
        binary_path = "{pi}"
        home = "{pi_home}"
        mcp.stead = false

        [profiles.acp-on]
        harness = "acp"
        binary_path = "{acp}"

        [profiles.acp-off]
        harness = "acp"
        binary_path = "{acp}"
        mcp.stead = false
        "#,
        claude = home.claude().display(),
        other_cfg = other_mcp_json.display(),
        pi = home.root().join("pi").display(),
        pi_home = pi_home.display(),
        acp = acp_bin.display(),
    ));

    let steady = home.start(options(&home, Arc::new(McpServer::with_registry(registry))));

    // --- Claude enabled ---
    let claude_on = Follower::of_a_new_thread_with(
        home.connect().0,
        Some(ThreadOptions {
            profile: Some("claude-on".to_owned()),
            ..ThreadOptions::default()
        }),
    );
    claude_on.send("Go Claude");
    claude_on.wait_for_turns(1);
    let results = thread_tool_results(&steady, &claude_on.thread_id);
    assert!(
        results
            .iter()
            .any(|(name, failed, _)| name == "mcp__other__ping" && !*failed),
        "profile MCP server must still run: {results:?}"
    );
    assert!(
        results
            .iter()
            .any(|(name, failed, _)| name == "mcp__stead__thread_read" && !*failed),
        "Stead MCP server must run: {results:?}"
    );
    assert!(
        results
            .iter()
            .any(|(name, failed, _)| name == "mcp__stead__link" && *failed),
        "profile deny rule must beat Stead's allow rule: {results:?}"
    );
    assert_eq!(link_calls.load(Ordering::SeqCst), 0);
    assert!(thread_notices(&steady, &claude_on.thread_id).is_empty());
    assert_eq!(
        steady
            .database()
            .read(|c| harness_sessions::stead_mcp(c, &claude_on.thread_id))
            .unwrap(),
        harness_sessions::SteadMcpState::Available
    );
    let launches = claude.launches();
    assert!(!launches[0].1.contains("--strict-mcp-config"));
    assert!(launches[0].1.contains("--allowedTools Read"));
    assert!(launches[0].1.contains("mcp__stead__thread_read"));
    assert!(!launches[0].1.contains("mcp__stead__*"));
    let claude_socket = holder_socket(&steady, &claude_on.thread_id);
    assert!(
        launches[0].1.contains("STEAD_HOLDER_SOCKET")
            && launches[0].1.contains(claude_socket.to_str().unwrap()),
        "Claude --mcp-config must pass STEAD_HOLDER_SOCKET in env: {}",
        launches[0].1
    );

    // --- Claude disabled (mcp.stead = false) ---
    claude.script(&Scenario::claude().with_turn(says("No MCP")));
    let claude_off = Follower::of_a_new_thread_with(
        home.connect().0,
        Some(ThreadOptions {
            profile: Some("claude-off".to_owned()),
            ..ThreadOptions::default()
        }),
    );
    claude_off.send("Go off");
    claude_off.wait_for_turns(1);
    let launches = claude.launches();
    assert!(!launches[1].1.contains("--mcp-config"));
    assert!(!launches[1].1.contains("--allowedTools"));
    assert!(thread_notices(&steady, &claude_off.thread_id).is_empty());
    assert_eq!(
        steady
            .database()
            .read(|c| harness_sessions::stead_mcp(c, &claude_off.thread_id))
            .unwrap(),
        harness_sessions::SteadMcpState::Disabled
    );

    // --- pi enabled ---
    let pi_on = Follower::of_a_new_thread_with(
        home.connect().0,
        Some(ThreadOptions {
            profile: Some("pi-on".to_owned()),
            ..ThreadOptions::default()
        }),
    );
    pi_on.send("Go pi");
    pi_on.wait_for_turns(1);
    let pi_results = thread_tool_results(&steady, &pi_on.thread_id);
    assert!(
        pi_results
            .iter()
            .any(|(name, failed, _)| name == "mcp__other__ping" && !*failed),
        "pi profile mcp.json server must still run: {pi_results:?}"
    );
    assert!(
        pi_results
            .iter()
            .any(|(name, failed, _)| name == "mcp__stead__thread_read" && !*failed),
        "pi Stead MCP server must run: {pi_results:?}"
    );
    assert!(thread_notices(&steady, &pi_on.thread_id).is_empty());
    assert_eq!(
        steady
            .database()
            .read(|c| harness_sessions::stead_mcp(c, &pi_on.thread_id))
            .unwrap(),
        harness_sessions::SteadMcpState::Available
    );
    assert!(pi_bin.launches()[0].1.contains("--stead-mcp"));
    let pi_socket = holder_socket(&steady, &pi_on.thread_id);
    assert!(
        pi_bin.launches()[0].1.contains("STEAD_HOLDER_SOCKET")
            && pi_bin.launches()[0].1.contains(pi_socket.to_str().unwrap()),
        "pi --stead-mcp must pass STEAD_HOLDER_SOCKET in env: {}",
        pi_bin.launches()[0].1
    );

    // --- pi disabled (mcp.stead = false) ---
    pi_bin.script(&Scenario::pi().with_turn(TurnSpec::new().with_action(Action::text(["pi-off"]))));
    let pi_off = Follower::of_a_new_thread_with(
        home.connect().0,
        Some(ThreadOptions {
            profile: Some("pi-off".to_owned()),
            ..ThreadOptions::default()
        }),
    );
    pi_off.send("Go pi off");
    pi_off.wait_for_turns(1);
    assert!(!pi_bin.launches()[1].1.contains("--stead-mcp"));
    assert!(thread_notices(&steady, &pi_off.thread_id).is_empty());
    assert_eq!(
        steady
            .database()
            .read(|c| harness_sessions::stead_mcp(c, &pi_off.thread_id))
            .unwrap(),
        harness_sessions::SteadMcpState::Disabled
    );

    // --- ACP enabled ---
    let acp_on = Follower::of_a_new_thread_with(
        home.connect().0,
        Some(ThreadOptions {
            profile: Some("acp-on".to_owned()),
            ..ThreadOptions::default()
        }),
    );
    acp_on.send("Go ACP");
    acp_on.wait_for_turns(1);
    let acp_results = thread_tool_results(&steady, &acp_on.thread_id);
    assert!(
        acp_results
            .iter()
            .any(|(name, failed, _)| name == "thread_read" && !*failed),
        "ACP Stead MCP server must run: {acp_results:?}"
    );
    assert!(stead_tools_notices(&steady, &acp_on.thread_id).is_empty());
    assert_eq!(
        steady
            .database()
            .read(|c| harness_sessions::stead_mcp(c, &acp_on.thread_id))
            .unwrap(),
        harness_sessions::SteadMcpState::Available
    );
    let acp_socket = holder_socket(&steady, &acp_on.thread_id);
    assert_eq!(read_calls.load(Ordering::SeqCst), 3);

    // --- ACP disabled (mcp.stead = false) ---
    let acp_off_scenario =
        Scenario::acp_v2().with_turn(TurnSpec::new().with_action(Action::text(["acp-off"])));
    fs::write(
        &acp_scenario_path,
        serde_json::to_vec(&acp_off_scenario).unwrap(),
    )
    .unwrap();
    let acp_off = Follower::of_a_new_thread_with(
        home.connect().0,
        Some(ThreadOptions {
            profile: Some("acp-off".to_owned()),
            ..ThreadOptions::default()
        }),
    );
    acp_off.send("Go ACP off");
    acp_off.wait_for_turns(1);
    assert!(stead_tools_notices(&steady, &acp_off.thread_id).is_empty());
    assert_eq!(
        steady
            .database()
            .read(|c| harness_sessions::stead_mcp(c, &acp_off.thread_id))
            .unwrap(),
        harness_sessions::SteadMcpState::Disabled
    );

    // Verify on the ACP wire that `acp-on` sent `stead` with STEAD_HOLDER_SOCKET in
    // `session/new.mcpServers[].env`, while `acp-off` omitted `mcpServers` entirely.
    let acp_stdin = fs::read_to_string(&acp_stdin_log).unwrap();
    let session_news: Vec<Value> = acp_stdin
        .lines()
        .filter_map(|line| serde_json::from_str::<Value>(line).ok())
        .filter_map(|entry| entry.get("raw").cloned())
        .filter(|raw| raw.get("method").and_then(Value::as_str) == Some("session/new"))
        .collect();
    assert_eq!(
        session_news.len(),
        2,
        "expected 2 session/new calls: {session_news:?}"
    );
    let on_servers = session_news[0]["params"]["mcpServers"]
        .as_array()
        .expect("acp-on mcpServers array");
    assert_eq!(on_servers.len(), 1, "{on_servers:?}");
    assert_eq!(on_servers[0]["name"], "stead");
    let on_env = on_servers[0]["env"]
        .as_array()
        .expect("mcpServers[0].env array");
    assert!(
        on_env.iter().any(|var| {
            var["name"] == "STEAD_HOLDER_SOCKET" && var["value"] == acp_socket.to_str().unwrap()
        }),
        "ACP session/new must carry STEAD_HOLDER_SOCKET in mcpServers[].env: {on_env:?}"
    );
    let off_servers = session_news[1]["params"]
        .get("mcpServers")
        .and_then(Value::as_array);
    assert!(
        off_servers.is_none_or(Vec::is_empty),
        "acp-off (mcp.stead = false) must omit Stead from session/new.mcpServers: {:?}",
        session_news[1]["params"]
    );

    let _ = claude_on.stop_with(steady);
}

#[test]
fn no_stead_tools_notice_and_state_trigger_on_rejection_and_missing_tools_list() {
    let home = Home::new();

    // 1. Claude rejects stead in system/init.
    let mut claude_rejected = Scenario::claude()
        .with_turn(says("Turn 1"))
        .with_turn(says("Turn 2"));
    claude_rejected.claude_mcp_servers = Some(vec![json!({ "name": "stead", "status": "failed" })]);
    let claude = FakeClaude::install(&home, &claude_rejected);

    // 2. pi extension reports mcp_rejected.
    let mut pi_rejected =
        Scenario::pi().with_turn(TurnSpec::new().with_action(Action::text(["ok"])));
    pi_rejected.pi.mcp_rejected = Some("registerMcpServer unavailable".to_owned());
    let _pi = common::pi::FakePi::install(&home, &pi_rejected);

    // 3. ACP v2 rejects session/new with mcpServers, retries without them, and still runs.
    let acp_scenario_path = home.root().join("acp-reject.json");
    let mut acp_rejected =
        Scenario::acp_v2().with_turn(TurnSpec::new().with_action(Action::text(["acp-ok"])));
    acp_rejected.acp.reject_mcp_servers_error = Some("stdio MCP disabled by policy".to_owned());
    fs::write(
        &acp_scenario_path,
        serde_json::to_vec(&acp_rejected).unwrap(),
    )
    .unwrap();
    let acp_bin = home.root().join("fake-acp-reject");
    common::write_script(
        &acp_bin,
        &format!(
            "exec '{}' --scenario '{}' \"$@\"",
            fake_harness_bin().display(),
            acp_scenario_path.display()
        ),
    );

    home.configure(&format!(
        r#"
        [profiles.claude]
        harness = "claude"
        binary_path = "{}"

        [profiles.pi]
        harness = "pi"
        binary_path = "{}"

        [profiles.acp-reject]
        harness = "acp"
        binary_path = "{}"
        "#,
        home.claude().display(),
        home.root().join("pi").display(),
        acp_bin.display(),
    ));

    let steady = home.start(options(&home, Arc::new(McpServer::v1())));

    // (a) Claude explicit rejection: notice once across 2 Turns, Steady reads Unavailable.
    let t1 = Follower::of_a_new_thread(&home);
    t1.send("First");
    t1.wait_for_turns(1);
    t1.send("Second");
    t1.wait_for_turns(2);
    let notices = thread_notices(&steady, &t1.thread_id);
    assert_eq!(notices.len(), 1, "expected exactly one notice: {notices:?}");
    assert!(notices[0].contains("no Stead tools"), "{notices:?}");
    let state = steady
        .database()
        .read(|c| harness_sessions::stead_mcp(c, &t1.thread_id))
        .unwrap();
    assert!(
        state
            .rejected_reason()
            .is_some_and(|r| r.contains("failed")),
        "expected Rejected reason, got {state:?}"
    );

    // (b) pi rejection.
    let t2 = Follower::of_a_new_thread_with(
        home.connect().0,
        Some(ThreadOptions {
            profile: Some("pi".to_owned()),
            ..ThreadOptions::default()
        }),
    );
    t2.send("Hi pi");
    t2.wait_for_turns(1);
    let notices = thread_notices(&steady, &t2.thread_id);
    assert_eq!(notices.len(), 1, "expected one pi notice: {notices:?}");
    assert!(notices[0].contains("no Stead tools"), "{notices:?}");
    assert!(
        steady
            .database()
            .read(|c| harness_sessions::stead_mcp(c, &t2.thread_id))
            .unwrap()
            .rejected_reason()
            .is_some_and(|r| r.contains("registerMcpServer"))
    );

    // (c) ACP rejection + retry without mcpServers.
    let t3 = Follower::of_a_new_thread_with(
        home.connect().0,
        Some(ThreadOptions {
            profile: Some("acp-reject".to_owned()),
            ..ThreadOptions::default()
        }),
    );
    t3.send("Hi ACP");
    t3.wait_for_turns(1);
    let notices = stead_tools_notices(&steady, &t3.thread_id);
    assert_eq!(notices.len(), 1, "expected one ACP notice: {notices:?}");
    assert!(notices[0].contains("no Stead tools"), "{notices:?}");
    assert!(
        steady
            .database()
            .read(|c| harness_sessions::stead_mcp(c, &t3.thread_id))
            .unwrap()
            .rejected_reason()
            .is_some_and(|r| r.contains("stdio MCP disabled by policy"))
    );

    // (d) Harness accepts the server silently but ends Turn 1 without ever calling tools/list.
    //     Restarting/resuming the Harness process on the same session must preserve Unavailable
    //     and never emit a duplicate notice on later Turns.
    let mut silent = Scenario::claude()
        .with_turn(says("Silent 1"))
        .with_turn(says("Silent 2"));
    silent.skip_mcp_tools_list = true;
    claude.script(&silent);
    let t4 = Follower::of_a_new_thread(&home);
    t4.send("First silent");
    t4.wait_for_turns(1);
    t4.send("Second silent");
    t4.wait_for_turns(2);
    let notices = thread_notices(&steady, &t4.thread_id);
    assert_eq!(
        notices.len(),
        1,
        "expected exactly one Turn-1 notice (not repeated on Turn 2): {notices:?}"
    );
    assert!(notices[0].contains("no Stead tools"), "{notices:?}");
    let state = steady
        .database()
        .read(|c| harness_sessions::stead_mcp(c, &t4.thread_id))
        .unwrap();
    assert_eq!(state, harness_sessions::SteadMcpState::NeverListed);
    assert!(!state.is_available());
    assert!(state.rejected_reason().is_none());
    assert!(
        state
            .unavailable_reason()
            .is_some_and(|r| r.contains("tool list")),
        "expected missing-tools-list reason, got {state:?}"
    );

    // Kill the Harness process and resume the same session: NeverListed persists, no 2nd notice.
    let t4_socket = holder_socket(&steady, &t4.thread_id);
    let holder = HolderClient::connect(&t4_socket).unwrap();
    holder.signal(Signal::Kill).unwrap();
    wait_for("t4 process settled", || {
        steady
            .database()
            .read(|c| harness_sessions::current(c, &t4.thread_id))
            .ok()
            .and_then(|s| s.process.is_none().then_some(()))
    });
    let mut resumed_silent = Scenario::claude().with_turn(says("Silent 3"));
    resumed_silent.skip_mcp_tools_list = true;
    claude.script(&resumed_silent);
    t4.send("Third silent after restart");
    t4.wait_for_turns(3);
    assert_eq!(
        thread_notices(&steady, &t4.thread_id).len(),
        1,
        "resuming a NeverListed session must not emit a second notice"
    );
    assert_eq!(
        steady
            .database()
            .read(|c| harness_sessions::stead_mcp(c, &t4.thread_id))
            .unwrap(),
        harness_sessions::SteadMcpState::NeverListed
    );

    let _ = t1.stop_with(steady);
}

#[test]
fn link_and_unlink_tools_manage_context_links_and_guard_owned_or_branch_prs() {
    use stead_daemon::database::environment_index;
    use stead_daemon::database::links::{self, BranchNews, LinkedBy, News};
    use stead_daemon::forge::{Item, LinkKind, PullRequest, Reference};
    use stead_protocol::forge::{THREAD_LINKS_RECORD_KIND, ThreadLinksRecord};
    use stead_protocol::git_status::{GIT_STATUS_RECORD_KIND, GitStatusRecord, PullRequestState};

    let home = Home::new();
    let issue_url = "https://github.com/Soodoh/Stead/issues/42#issuecomment-1";
    let context_pr_url = "https://www.github.com/Soodoh/Stead/pull/57/files?w=1";
    let owned_pr_url = "https://github.com/soodoh/stead/pull/60";
    let branch_pr_url = "https://github.com/soodoh/stead/pull/61";
    let bad_url = "https://github.com/soodoh/stead/discussions/9";

    let scenario = Scenario::claude()
        .with_turn(
            TurnSpec::new()
                .with_action(mcp_call("stead", "link", json!({ "url": issue_url })))
                .with_action(mcp_call("stead", "link", json!({ "url": context_pr_url })))
                .with_action(mcp_call("stead", "link", json!({ "url": owned_pr_url })))
                .with_action(mcp_call("stead", "link", json!({ "url": bad_url })))
                .with_action(mcp_call(
                    "stead",
                    "link",
                    json!({ "url": "https://gitlab.com/soodoh/stead/issues/1" }),
                ))
                .with_action(mcp_call("stead", "unlink", json!({ "url": bad_url })))
                .with_action(Action::text(["linked"])),
        )
        .with_turn(
            TurnSpec::new()
                .with_action(mcp_call("stead", "unlink", json!({ "url": issue_url })))
                .with_action(mcp_call(
                    "stead",
                    "unlink",
                    json!({ "url": context_pr_url }),
                ))
                .with_action(mcp_call(
                    "stead",
                    "unlink",
                    json!({ "url": context_pr_url }),
                ))
                .with_action(mcp_call("stead", "unlink", json!({ "url": owned_pr_url })))
                .with_action(mcp_call("stead", "unlink", json!({ "url": branch_pr_url })))
                .with_action(Action::text(["unlinked"])),
        );
    let claude = FakeClaude::install(&home, &scenario);
    let repo = home.root().join("repo");
    fs::create_dir_all(&repo).unwrap();
    for args in [
        &["init", "-b", "feat/branch-pr"][..],
        &[
            "remote",
            "add",
            "origin",
            "https://github.com/soodoh/stead.git",
        ],
        &[
            "-c",
            "user.name=test",
            "-c",
            "user.email=test@example.com",
            "commit",
            "--allow-empty",
            "-m",
            "init",
        ],
    ] {
        let status = std::process::Command::new("git")
            .args(args)
            .current_dir(&repo)
            .status()
            .expect("run git");
        assert!(status.success(), "git {args:?} failed");
    }
    let steady = home.start(Options {
        github_api: "http://127.0.0.1:9".to_owned(),
        ..options(&home, Arc::new(McpServer::v1()))
    });
    let (client, _) = home.connect();
    let req = client.request(stead_protocol::request::RequestBody::ThreadCreate {
        cwd: repo.to_str().unwrap().to_owned(),
        title: None,
        options: Some(Box::new(ThreadOptions {
            access_level: Some(AccessLevel::Supervised),
            plan_mode: Some(true),
            ..ThreadOptions::default()
        })),
        workspace: None,
    });
    let thread_id = match common::outcome(&client, req) {
        stead_protocol::request::Outcome::Result(
            stead_protocol::request::ResponseBody::ThreadCreated { thread },
        ) => thread.id,
        other => panic!("not a new Thread: {other:?}"),
    };
    let thread = Follower::follow(client, thread_id);

    // Seed an owned PR (owner-linked) and a branch-detected PR (also explicitly linked) before
    // the agent calls `link` / `unlink`. Wait for `git_status` to observe the repo branch so the
    // background monitors never clear `is_on_branch`.
    let tid = thread.thread_id.clone();
    wait_for("git_status to observe feat/branch-pr", || {
        let raw = steady
            .database()
            .read(|c| environment_index::get(c, GIT_STATUS_RECORD_KIND, tid.as_str()))
            .ok()??;
        let status: GitStatusRecord = serde_json::from_value(raw).ok()?;
        (status.branch.as_deref() == Some("feat/branch-pr")).then_some(())
    });
    let owned_ref = Reference::parse(owned_pr_url).unwrap();
    let branch_ref = Reference::parse(branch_pr_url).unwrap();
    let now = Timestamp::from_unix_millis(1_700_000_000_000).unwrap();
    steady
        .database()
        .write({
            let (tid, owned_ref, branch_ref) = (tid.clone(), owned_ref.clone(), branch_ref.clone());
            move |tx| {
                links::link(tx, &tid, &owned_ref, LinkedBy::Owner, now)?;
                links::record(
                    tx,
                    &tid,
                    News {
                        branch: Some(BranchNews {
                            name: Some("feat/branch-pr".to_owned()),
                            pull_requests: vec![branch_ref.clone()],
                        }),
                        items: Vec::new(),
                    },
                    true,
                    now,
                )?;
                links::link(tx, &tid, &branch_ref, LinkedBy::Agent, now)
            }
        })
        .unwrap();

    // Turn 1: link issue, context PR, already-owned PR, and invalid URLs.
    thread.send("Link items");
    thread.wait_for_turns(1);
    let results = thread_tool_results(&steady, &thread.thread_id);
    assert_eq!(results.len(), 6, "{results:?}");
    assert!(!results[0].1, "issue link failed: {:?}", results[0]);
    assert!(!results[1].1, "context PR link failed: {:?}", results[1]);
    assert!(!results[2].1, "owned PR re-link failed: {:?}", results[2]);
    assert!(results[3].1, "discussions URL must fail: {:?}", results[3]);
    assert!(results[4].1, "gitlab URL must fail: {:?}", results[4]);
    assert!(
        results[5].1,
        "invalid unlink URL must fail: {:?}",
        results[5]
    );

    // Verify cards in Environment index: issue card, context-only PR card, owned PR stayed owned.
    let links_record: ThreadLinksRecord = steady
        .database()
        .read(|c| environment_index::get(c, THREAD_LINKS_RECORD_KIND, thread.thread_id.as_str()))
        .unwrap()
        .map(|value| serde_json::from_value(value).unwrap())
        .expect("thread_links record present");
    assert_eq!(links_record.issues.len(), 1);
    assert_eq!(links_record.issues[0].number, 42);
    assert_eq!(
        links_record.issues[0].url,
        "https://github.com/soodoh/stead/issues/42"
    );
    let context_card = links_record
        .pull_requests
        .iter()
        .find(|pr| pr.number == 57)
        .expect("context PR card");
    assert!(!context_card.owned, "agent-linked PR must be context only");
    assert_eq!(context_card.url, "https://github.com/soodoh/stead/pull/57");
    let owned_card = links_record
        .pull_requests
        .iter()
        .find(|pr| pr.number == 60)
        .expect("owned PR card");
    assert!(
        owned_card.owned,
        "agent re-linking an owned PR must keep it owned"
    );

    // Merging the context-only PR never marks the Thread for auto-archive and sets no PR badge.
    let context_ref = Reference::parse(context_pr_url).unwrap();
    let merged_at = Timestamp::from_unix_millis(1_700_000_010_000).unwrap();
    let merged_pr = Item::PullRequest(PullRequest {
        number: 57,
        url: context_ref.url(),
        title: "Context PR".to_owned(),
        state: PullRequestState::Merged,
        closed_at: Some(merged_at),
        head_branch: None,
        head_sha: None,
        readiness: None,
    });
    steady
        .database()
        .write({
            let (tid, context_ref) = (tid.clone(), context_ref.clone());
            move |tx| {
                links::record(
                    tx,
                    &tid,
                    News {
                        branch: None,
                        items: vec![(context_ref, merged_pr)],
                    },
                    true,
                    merged_at,
                )
            }
        })
        .unwrap();
    let closed_at = steady
        .database()
        .read(|c| links::pull_requests_closed_at(c, &tid))
        .unwrap();
    assert_eq!(closed_at, None, "context-only PR must not archive Thread");
    let git_status: Option<GitStatusRecord> = steady
        .database()
        .read(|c| environment_index::get(c, GIT_STATUS_RECORD_KIND, thread.thread_id.as_str()))
        .unwrap()
        .map(|value| serde_json::from_value(value).unwrap());
    assert_eq!(
        git_status.and_then(|s| s.pull_request),
        None,
        "context-only PR must not set git status PR badge"
    );

    // Turn 2: unlink issue & context PR (twice for idempotency); owned & branch PRs are refused.
    thread.send("Unlink items");
    thread.wait_for_turns(2);
    let results = thread_tool_results(&steady, &thread.thread_id);
    assert_eq!(results.len(), 11, "{results:?}");
    assert!(!results[6].1, "issue unlink failed: {:?}", results[6]);
    assert!(!results[7].1, "context PR unlink failed: {:?}", results[7]);
    assert!(
        !results[8].1,
        "repeated unlink must be idempotent: {:?}",
        results[8]
    );
    assert!(results[9].1, "owned PR unlink must fail: {:?}", results[9]);
    assert!(
        results[9].2.contains("owns"),
        "expected ownership reason: {:?}",
        results[9]
    );
    assert!(
        results[10].1,
        "branch PR unlink must fail: {:?}",
        results[10]
    );
    assert!(
        results[10].2.contains("current branch"),
        "expected current-branch reason: {:?}",
        results[10]
    );

    let remaining = steady
        .database()
        .read(|c| links::of_thread(c, &tid))
        .unwrap();
    assert!(remaining.iter().all(|l| l.reference != context_ref));
    assert!(
        remaining
            .iter()
            .all(|l| !(l.reference.kind == LinkKind::Issue && l.reference.number == 42))
    );
    let kept_owned = remaining
        .iter()
        .find(|l| l.reference == owned_ref)
        .expect("owned PR kept");
    assert!(kept_owned.owned_since.is_some());
    let kept_branch = remaining
        .iter()
        .find(|l| l.reference == branch_ref)
        .expect("branch PR kept");
    assert!(kept_branch.is_on_branch && kept_branch.is_linked);

    assert_eq!(claude.launches().len(), 1);
    let _ = thread.stop_with(steady);
}

#[test]
fn submit_output_validates_schemas_caps_mismatches_and_refuses_no_step_or_archived_caller() {
    use stead_daemon::database::workflows;

    let home = Home::new();
    let schema = json!({
        "type": "object",
        "properties": {
            "status": { "type": "string", "enum": ["ok", "fail"] },
            "items": {
                "type": "array",
                "items": {
                    "type": "object",
                    "properties": {
                        "id": { "type": "number" },
                        "label": { "type": "string" }
                    },
                    "required": ["id", "label"],
                    "additionalProperties": false
                }
            }
        },
        "required": ["status", "items"],
        "additionalProperties": false
    });
    let invalid_value = json!({
        "status": "maybe",
        "items": [{ "id": "wrong", "extra": true }]
    });
    let valid_value = json!({
        "status": "ok",
        "items": [{ "id": 1, "label": "done" }]
    });
    let many_bad_items: Vec<Value> = (0..250)
        .map(|i| json!({ "id": format!("bad-{i}") }))
        .collect();
    let huge_key = "k".repeat(MAX_RESULT_BYTES + 500);
    let unusable_schema = json!({
        "type": "object",
        "properties": { "count": { "type": "number", "minimum": 1 } }
    });
    let single_huge_schema = json!({
        "type": "object",
        "properties": {
            huge_key.clone(): { "type": "string" }
        },
        "required": [huge_key]
    });

    // Turn 1: no waiting step yet -> refused.
    // Turn 2: waiting step set -> missing value, mismatch, valid submission in the same Turn.
    // Turn 3: many mismatches (> 8 KB) -> capped with exact omitted count.
    // Turn 4: single huge mismatch (> 8 KB) -> capped cleanly without `offset=`.
    // Turn 5: unusable schema (`minimum`) -> schema error, not a value mismatch.
    // Afterward, archive the Thread and check submit_output, link, and unlink via the holder relay.
    let scenario = Scenario::claude()
        .with_turn(
            TurnSpec::new()
                .with_action(mcp_call("stead", "submit_output", json!({ "value": 1 })))
                .with_action(Action::text(["no-step"])),
        )
        .with_turn(
            TurnSpec::new()
                .with_action(mcp_call("stead", "submit_output", json!({})))
                .with_action(mcp_call(
                    "stead",
                    "submit_output",
                    json!({ "value": invalid_value }),
                ))
                .with_action(mcp_call(
                    "stead",
                    "submit_output",
                    json!({ "value": valid_value }),
                ))
                .with_action(Action::text(["submitted"])),
        )
        .with_turn(
            TurnSpec::new()
                .with_action(mcp_call(
                    "stead",
                    "submit_output",
                    json!({ "value": { "status": "ok", "items": many_bad_items } }),
                ))
                .with_action(Action::text(["many-mismatches"])),
        )
        .with_turn(
            TurnSpec::new()
                .with_action(mcp_call("stead", "submit_output", json!({ "value": {} })))
                .with_action(Action::text(["huge-mismatch"])),
        )
        .with_turn(
            TurnSpec::new()
                .with_action(mcp_call(
                    "stead",
                    "submit_output",
                    json!({ "value": { "count": 0 } }),
                ))
                .with_action(Action::text(["bad-schema"])),
        );
    let claude = FakeClaude::install(&home, &scenario);
    let steady = home.start(options(&home, Arc::new(McpServer::v1())));
    let wf_id = insert_thread(
        &steady,
        "t-submit-wf",
        AccessLevel::Supervised,
        true,
        Some(ThreadParent::Step {
            run_id: RunId::new("run-submit"),
            step: "review".to_owned(),
        }),
    );
    let wf = Follower::follow(home.connect().0, wf_id.clone());

    // Turn 1: no step waiting for output -> refused.
    wf.send("Try early submit");
    wf.wait_for_turns(1);
    let results = thread_tool_results(&steady, &wf_id);
    assert_eq!(results.len(), 1, "{results:?}");
    assert!(results[0].1);
    assert!(
        results[0].2.contains("no workflow step"),
        "unexpected refusal: {:?}",
        results[0]
    );

    // Turn 2: set waiting step; missing `value`, mismatch paths, then valid resubmit in same Turn.
    let engine_run_id = stead_engine::RunId::new("run-submit");
    steady
        .database()
        .write({
            let (wf_id, engine_run_id, schema) =
                (wf_id.clone(), engine_run_id.clone(), schema.clone());
            move |tx| {
                workflows::set_waiting_agent_output(tx, &wf_id, &engine_run_id, "review", &schema)
            }
        })
        .unwrap();
    wf.send("Submit output");
    wf.wait_for_turns(2);
    let results = thread_tool_results(&steady, &wf_id);
    assert_eq!(results.len(), 4, "{results:?}");
    assert!(results[1].1, "missing value must fail: {:?}", results[1]);
    assert!(results[2].1, "invalid value must fail: {:?}", results[2]);
    for expected in [
        "$.status",
        "$.items[0].id",
        "$.items[0].label",
        "$.items[0].extra",
    ] {
        assert!(
            results[2].2.contains(expected),
            "missing mismatch path `{expected}` in: {}",
            results[2].2
        );
    }
    assert!(
        !results[3].1,
        "valid resubmission must succeed: {:?}",
        results[3]
    );
    let recorded = steady
        .database()
        .read(|c| workflows::waiting_agent_output(c, &wf_id))
        .unwrap()
        .expect("waiting slot kept until Turn ends");
    assert_eq!(recorded.submitted_value, Some(valid_value));
    assert!(recorded.submitted_at.is_some());

    // Turn 3: many mismatches (> 8 KB) stay <= 8 KB and report exact omitted count.
    wf.send("Trigger many mismatches");
    wf.wait_for_turns(3);
    let results = thread_tool_results(&steady, &wf_id);
    assert_eq!(results.len(), 5, "{results:?}");
    assert!(results[4].1);
    let many_msg = &results[4].2;
    assert!(
        many_msg.len() <= MAX_RESULT_BYTES,
        "mismatch list exceeded 8 KB: {} bytes",
        many_msg.len()
    );
    let shown = many_msg
        .lines()
        .filter(|line| line.starts_with("- $.items["))
        .count();
    let total = 250 * 2; // wrong `id` type + missing `label` on each of the 250 items
    let omitted = total - shown;
    assert!(shown > 0 && omitted > 0, "shown={shown}, msg={many_msg}");
    assert!(
        many_msg.contains(&format!("and {omitted} more mismatches left out")),
        "expected exact omitted count {omitted} in:\n{many_msg}"
    );

    // Turn 4: single huge mismatch (> 8 KB) stays <= 8 KB without suggesting `offset=`.
    steady
        .database()
        .write({
            let (wf_id, engine_run_id) = (wf_id.clone(), engine_run_id.clone());
            move |tx| {
                workflows::set_waiting_agent_output(
                    tx,
                    &wf_id,
                    &engine_run_id,
                    "huge-key",
                    &single_huge_schema,
                )
            }
        })
        .unwrap();
    wf.send("Trigger huge mismatch");
    wf.wait_for_turns(4);
    let results = thread_tool_results(&steady, &wf_id);
    assert_eq!(results.len(), 6, "{results:?}");
    assert!(results[5].1);
    assert!(results[5].2.len() <= MAX_RESULT_BYTES);
    assert!(
        results[5].2.contains("truncated") && !results[5].2.contains("offset="),
        "single huge mismatch must say it was truncated without offset=: {}",
        results[5].2
    );

    // Turn 5: unusable schema (`minimum`) is reported as schema error, not a value mismatch.
    steady
        .database()
        .write({
            let (wf_id, engine_run_id) = (wf_id.clone(), engine_run_id.clone());
            move |tx| {
                workflows::set_waiting_agent_output(
                    tx,
                    &wf_id,
                    &engine_run_id,
                    "bad-schema",
                    &unusable_schema,
                )
            }
        })
        .unwrap();
    wf.send("Trigger schema error");
    wf.wait_for_turns(5);
    let results = thread_tool_results(&steady, &wf_id);
    assert_eq!(results.len(), 7, "{results:?}");
    assert!(results[6].1);
    assert!(
        results[6].2.contains("unusable JSON Schema") && results[6].2.contains("minimum"),
        "expected unusable-schema error, got: {}",
        results[6].2
    );
    assert!(
        !results[6].2.contains("does not match"),
        "must not report SchemaError as value mismatch: {}",
        results[6].2
    );

    // Archived caller refusal for submit_output, link, and unlink via the live holder relay
    // (sent directly so no new Turn unarchives the Thread).
    let mut shim = LinkClient::connect(holder_socket(&steady, &wf_id)).unwrap();
    let ServerMessage::ToolsCache { .. } = next_server_message(&mut shim) else {
        panic!("expected tools_cache");
    };
    let tid = wf_id.clone();
    steady
        .database()
        .write(move |tx| {
            threads::set_archived_at(tx, &tid, Some(Timestamp::from_unix_millis(5_000).unwrap()))
        })
        .unwrap();
    let future = Timestamp::from_unix_millis(2_000_000_000_000).unwrap();
    for (idx, (name, args)) in [
        ("submit_output", json!({ "value": { "count": 2 } })),
        (
            "link",
            json!({ "url": "https://github.com/soodoh/stead/issues/291" }),
        ),
        (
            "unlink",
            json!({ "url": "https://github.com/soodoh/stead/issues/291" }),
        ),
    ]
    .into_iter()
    .enumerate()
    {
        send_tools_call(
            &mut shim,
            future,
            json!({
                "jsonrpc": "2.0",
                "id": 100 + idx,
                "method": "tools/call",
                "params": { "name": name, "arguments": args }
            }),
        );
        let resp = next_call_response(&mut shim);
        assert_eq!(resp["result"]["isError"], true, "{name}: {resp}");
        assert!(
            resp["result"]["content"][0]["text"]
                .as_str()
                .unwrap()
                .contains("archived"),
            "{name}: {resp}"
        );
    }

    assert_eq!(claude.launches().len(), 1);
    let _ = wf.stop_with(steady);
}
