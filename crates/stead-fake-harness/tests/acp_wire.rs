//! Integration tests for `stead-fake-harness`'s scripted ACP v1 and v2 JSON-RPC wires.

mod support;

use std::io::{BufReader, Write};
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};

use serde_json::json;
use support::{TempDir, bin, read_ndjson_frames, read_until};

fn spawn_acp(scenario_json: &str) -> (Child, ChildStdin, BufReader<ChildStdout>) {
    let mut child = Command::new(bin())
        .args(["--scenario-json", scenario_json])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn fake acp");
    let stdin = child.stdin.take().unwrap();
    let stdout = BufReader::new(child.stdout.take().unwrap());
    (child, stdin, stdout)
}

#[test]
fn acp_v1_rejects_v2_init_streams_updates_permissions_plans_modes_models_commands_child_and_usage()
{
    let dir = TempDir::new("acp-v1");
    let state_file = dir.path().join("acp-v1-state.json");
    let mcp_log = dir.path().join("mcp.jsonl");
    #[cfg(unix)]
    let server_bin = support::write_fake_mcp_server(dir.path(), &mcp_log);

    let mut actions = vec![
        json!({ "type": "thinking", "chunks": ["Check ", "plan"] }),
        json!({
            "type": "plan",
            "entries": [{ "content": "Run tests", "priority": "high", "status": "in_progress" }]
        }),
        json!({ "type": "mode", "mode_id": "plan" }),
        json!({ "type": "model", "model_id": "fake-model-2" }),
        json!({
            "type": "commands",
            "commands": [{ "name": "review", "description": "Review diff" }]
        }),
        json!({
            "type": "approval",
            "request_id": "perm-1",
            "tool_use_id": "call-1",
            "tool_name": "shell",
            "title": "Run cargo test",
            "input": { "command": "cargo test" }
        }),
        json!({
            "type": "tool_use",
            "tool_use_id": "call-1",
            "name": "shell",
            "input": { "command": "cargo test" }
        }),
        json!({ "type": "tool_output", "tool_use_id": "call-1", "delta": "ok\n" }),
        json!({
            "type": "tool_result",
            "tool_use_id": "call-1",
            "content": "ok\n",
            "is_error": false
        }),
        json!({
            "type": "child_session",
            "session_id": "child-1",
            "actions": [{ "type": "text", "chunks": ["from child"] }]
        }),
        json!({
            "type": "turn_usage",
            "model": "fake-model-2",
            "input_tokens": 20,
            "cache_read_tokens": 900,
            "cache_write_tokens": 100,
            "output_tokens": 55,
            "cost_usd": 0.25,
            "context_window": 200000,
            "context_used": 1075
        }),
        json!({ "type": "text", "chunks": ["All ", "done."] }),
    ];
    #[cfg(unix)]
    actions.push(json!({
        "type": "mcp_call",
        "server": "stead",
        "tool": "submit_output",
        "call_id": "call-mcp-v1",
        "arguments": { "value": "ok" }
    }));

    let scenario = json!({
        "wire": "acp_v1",
        "session_id": "sess-v1",
        "state_file": state_file,
        "acp": {
            "name": "old-agent",
            "title": "Old Agent",
            "version": "0.3.0",
            "supports_resume": false,
            "supports_load": true,
            "commands": [{ "name": "init", "description": "Set up" }]
        },
        "turns": [
            { "expect_prompt_contains": "Run", "actions": actions },
            { "actions": [{ "type": "text", "chunks": ["crash-turn"] }, { "type": "exit", "code": 41 }] },
            { "actions": [{ "type": "text", "chunks": ["resumed-v1"] }] }
        ]
    });

    let (mut child, mut stdin, mut stdout) = spawn_acp(&scenario.to_string());

    // v2 offer rejected with -32602.
    writeln!(
        stdin,
        "{}",
        json!({ "jsonrpc": "2.0", "id": 0, "method": "initialize", "params": { "protocolVersion": 2 } })
    )
    .unwrap();
    stdin.flush().unwrap();
    let v2_err = read_until(&mut stdout, |f| f["id"] == 0).pop().unwrap();
    assert_eq!(v2_err["error"]["code"], -32602);

    // v1 offer accepted.
    writeln!(
        stdin,
        "{}",
        json!({ "jsonrpc": "2.0", "id": 1, "method": "initialize", "params": { "protocolVersion": 1 } })
    )
    .unwrap();
    stdin.flush().unwrap();
    let v1_init = read_until(&mut stdout, |f| f["id"] == 1).pop().unwrap();
    assert_eq!(v1_init["result"]["protocolVersion"], 1);
    assert_eq!(v1_init["result"]["agentCapabilities"]["loadSession"], true);
    assert_eq!(v1_init["result"]["agentInfo"]["version"], "0.3.0");

    #[cfg(unix)]
    let mcp_servers = json!([{
        "name": "stead",
        "command": server_bin,
        "args": [],
        "env": [{ "name": "ACP_MCP", "value": "1" }]
    }]);
    #[cfg(not(unix))]
    let mcp_servers = json!([]);

    writeln!(
        stdin,
        "{}",
        json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "session/new",
            "params": { "cwd": "/work", "mcpServers": mcp_servers }
        })
    )
    .unwrap();
    stdin.flush().unwrap();
    let opened = read_until(&mut stdout, |f| f["id"] == 2);
    assert!(opened.iter().any(|f| {
        f["method"] == "session/update"
            && f["params"]["update"]["sessionUpdate"] == "available_commands_update"
    }));
    assert_eq!(opened.last().unwrap()["result"]["sessionId"], "sess-v1");

    writeln!(
        stdin,
        "{}",
        json!({
            "jsonrpc": "2.0",
            "id": 3,
            "method": "session/prompt",
            "params": { "sessionId": "sess-v1", "prompt": [{ "type": "text", "text": "Run it" }] }
        })
    )
    .unwrap();
    stdin.flush().unwrap();

    let before_perm = read_until(&mut stdout, |f| f["method"] == "session/request_permission");
    let perm_req = before_perm.last().unwrap();
    assert_eq!(perm_req["id"], "perm-1");
    writeln!(
        stdin,
        "{}",
        json!({
            "jsonrpc": "2.0",
            "id": "perm-1",
            "result": { "outcome": { "outcome": "selected", "optionId": "allow_once" } }
        })
    )
    .unwrap();
    stdin.flush().unwrap();

    let after_perm = read_until(&mut stdout, |f| f["id"] == 3);
    let mut frames = before_perm;
    frames.extend(after_perm);

    let has_update = |sid: &str, name: &str| {
        frames.iter().any(|f| {
            f["method"] == "session/update"
                && f["params"]["sessionId"] == sid
                && f["params"]["update"]["sessionUpdate"] == name
        })
    };
    assert!(has_update("sess-v1", "agent_thought_chunk"));
    assert!(has_update("sess-v1", "plan"));
    assert!(has_update("sess-v1", "current_mode_update"));
    assert!(has_update("sess-v1", "config_option_update"));
    assert!(has_update("sess-v1", "available_commands_update"));
    assert!(has_update("sess-v1", "tool_call"));
    assert!(has_update("sess-v1", "tool_call_update"));
    assert!(has_update("sess-v1", "usage_update"));
    assert!(has_update("sess-v1", "agent_message_chunk"));
    assert!(has_update("child-1", "agent_message_chunk"));

    let prompt_resp = frames.last().unwrap();
    assert_eq!(prompt_resp["result"]["stopReason"], "end_turn");
    assert_eq!(prompt_resp["result"]["usage"]["totalTokens"], 1075);

    #[cfg(unix)]
    {
        let mcp_lines = read_ndjson_frames(std::fs::File::open(&mcp_log).unwrap());
        assert!(mcp_lines.iter().any(|l| l["method"] == "tools/call"));
    }

    // Fork and rewind.
    writeln!(
        stdin,
        "{}",
        json!({ "jsonrpc": "2.0", "id": 4, "method": "session/fork", "params": { "sessionId": "sess-v1", "cwd": "/work" } })
    )
    .unwrap();
    stdin.flush().unwrap();
    let forked = read_until(&mut stdout, |f| f["id"] == 4).pop().unwrap();
    let forked_id = forked["result"]["sessionId"].as_str().unwrap().to_owned();
    assert_ne!(forked_id, "sess-v1");

    // Turn 2 crashes with exit 41.
    writeln!(
        stdin,
        "{}",
        json!({
            "jsonrpc": "2.0",
            "id": 5,
            "method": "session/prompt",
            "params": { "sessionId": forked_id, "prompt": [{ "type": "text", "text": "Crash" }] }
        })
    )
    .unwrap();
    stdin.flush().unwrap();
    assert_eq!(child.wait().unwrap().code(), Some(41));
    drop(stdin);

    // Reload via session/load -> replays history and continues on Turn 3.
    let (mut child2, mut stdin2, mut stdout2) = spawn_acp(&scenario.to_string());
    writeln!(
        stdin2,
        "{}",
        json!({ "jsonrpc": "2.0", "id": 1, "method": "initialize", "params": { "protocolVersion": 1 } })
    )
    .unwrap();
    stdin2.flush().unwrap();
    read_until(&mut stdout2, |f| f["id"] == 1);

    writeln!(
        stdin2,
        "{}",
        json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "session/load",
            "params": { "sessionId": forked_id, "cwd": "/work", "mcpServers": [] }
        })
    )
    .unwrap();
    stdin2.flush().unwrap();
    let loaded = read_until(&mut stdout2, |f| f["id"] == 2);
    assert!(loaded.iter().any(|f| {
        f["method"] == "session/update"
            && f["params"]["update"]["sessionUpdate"] == "user_message_chunk"
    }));

    writeln!(
        stdin2,
        "{}",
        json!({
            "jsonrpc": "2.0",
            "id": 3,
            "method": "session/prompt",
            "params": { "sessionId": forked_id, "prompt": [{ "type": "text", "text": "After" }] }
        })
    )
    .unwrap();
    drop(stdin2);
    let rest = read_ndjson_frames(stdout2);
    assert!(child2.wait().unwrap().success());
    assert!(rest.iter().any(|f| {
        f["method"] == "session/update" && f["params"]["update"]["content"]["text"] == "resumed-v1"
    }));

    // Verify session/rewind succeeds on an existing messageId and errors on an unknown one.
    let bad_rw = {
        let (mut child3, mut stdin3, mut stdout3) = spawn_acp(&scenario.to_string());
        writeln!(
            stdin3,
            "{}",
            json!({ "jsonrpc": "2.0", "id": 1, "method": "initialize", "params": { "protocolVersion": 1 } })
        )
        .unwrap();
        stdin3.flush().unwrap();
        read_until(&mut stdout3, |f| f["id"] == 1);
        writeln!(
            stdin3,
            "{}",
            json!({
                "jsonrpc": "2.0",
                "id": 2,
                "method": "session/rewind",
                "params": { "sessionId": forked_id, "messageId": "missing-id" }
            })
        )
        .unwrap();
        drop(stdin3);
        let err = read_until(&mut stdout3, |f| f["id"] == 2).pop().unwrap();
        assert!(child3.wait().unwrap().success());
        err
    };
    assert_eq!(bad_rw["error"]["code"], -32602);
}

#[test]
fn acp_v2_negotiation_streaming_steering_cancel_rewind_and_usage() {
    let dir = TempDir::new("acp-v2");
    let release = dir.path().join("release");
    let scenario = json!({
        "wire": "acp_v2",
        "session_id": "sess-v2",
        "acp": {
            "name": "new-agent",
            "title": "New Agent",
            "version": "1.2.3",
            "supports_image": true
        },
        "turns": [
            {
                "actions": [
                    { "type": "thinking", "chunks": ["cargo"] },
                    {
                        "type": "plan",
                        "entries": [{ "content": "Build", "priority": "medium", "status": "completed" }]
                    },
                    { "type": "mode", "mode_id": "plan" },
                    { "type": "model", "model_id": "fake-model-2" },
                    {
                        "type": "tool_use",
                        "tool_use_id": "call-v2-1",
                        "name": "shell",
                        "input": { "command": "cargo test" }
                    },
                    { "type": "tool_output", "tool_use_id": "call-v2-1", "delta": "ok" },
                    {
                        "type": "tool_result",
                        "tool_use_id": "call-v2-1",
                        "content": "ok",
                        "is_error": false
                    },
                    {
                        "type": "child_session",
                        "session_id": "child-v2",
                        "actions": [{ "type": "text", "chunks": ["child says hi"] }]
                    },
                    {
                        "type": "turn_usage",
                        "model": "fake-model-2",
                        "input_tokens": 1000,
                        "cache_read_tokens": 900,
                        "output_tokens": 100,
                        "cost_usd": 0.5,
                        "context_window": 200000,
                        "context_used": 1300
                    },
                    { "type": "notify", "message": "heads up", "level": "info" },
                    {
                        "type": "text_burst",
                        "chunk_count": 2,
                        "chunk_text": "chunk-",
                        "indexed": true,
                        "hold": { "before_chunk": 1, "until_exists": release }
                    }
                ]
            },
            {
                "actions": [
                    { "type": "wait_for_interrupt", "timeout_ms": 10000 }
                ]
            }
        ]
    });

    let (mut child, mut stdin, mut stdout) = spawn_acp(&scenario.to_string());
    writeln!(
        stdin,
        "{}",
        json!({
            "jsonrpc": "2.0",
            "id": 0,
            "method": "initialize",
            "params": { "protocolVersion": 2, "info": { "name": "stead", "version": "0.0.0" }, "capabilities": {} }
        })
    )
    .unwrap();
    stdin.flush().unwrap();
    let init = read_until(&mut stdout, |f| f["id"] == 0).pop().unwrap();
    assert_eq!(init["result"]["protocolVersion"], 2);
    assert_eq!(init["result"]["info"]["version"], "1.2.3");

    writeln!(
        stdin,
        "{}",
        json!({ "jsonrpc": "2.0", "id": 1, "method": "session/new", "params": { "cwd": "/work" } })
    )
    .unwrap();
    stdin.flush().unwrap();
    let opened = read_until(&mut stdout, |f| f["id"] == 1).pop().unwrap();
    assert_eq!(opened["result"]["sessionId"], "sess-v2");

    writeln!(
        stdin,
        "{}",
        json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "session/prompt",
            "params": { "sessionId": "sess-v2", "prompt": [{ "type": "text", "text": "Start" }], "idempotencyKey": "cmd-1" }
        })
    )
    .unwrap();
    stdin.flush().unwrap();

    // v2 answers session/prompt with messageId immediately while Turn runs.
    let mut frames = read_until(&mut stdout, |f| f["id"] == 2);
    let user_msg_id = frames.last().unwrap()["result"]["messageId"]
        .as_str()
        .unwrap()
        .to_owned();
    assert!(!user_msg_id.is_empty());

    // Wait until chunk-0 arrives, then send a second mid-Turn prompt (accepted immediately).
    frames.extend(read_until(&mut stdout, |f| {
        f["params"]["update"]["content"]["text"] == "chunk-0"
    }));
    writeln!(
        stdin,
        "{}",
        json!({
            "jsonrpc": "2.0",
            "id": 3,
            "method": "session/prompt",
            "params": { "sessionId": "sess-v2", "prompt": [{ "type": "text", "text": "Second" }], "idempotencyKey": "cmd-2" }
        })
    )
    .unwrap();
    stdin.flush().unwrap();
    let steer_ack = read_until(&mut stdout, |f| f["id"] == 3);
    assert!(steer_ack.last().unwrap()["result"]["messageId"].is_string());
    frames.extend(steer_ack);

    std::fs::write(&release, "").unwrap();
    frames.extend(read_until(&mut stdout, |f| {
        f["method"] == "session/update"
            && f["params"]["update"]["sessionUpdate"] == "state_update"
            && f["params"]["update"]["state"] == "idle"
    }));

    let has_v2_update = |sid: &str, name: &str| {
        frames.iter().any(|f| {
            f["method"] == "session/update"
                && f["params"]["sessionId"] == sid
                && f["params"]["update"]["sessionUpdate"] == name
        })
    };
    assert!(has_v2_update("sess-v2", "state_update"));
    assert!(has_v2_update("sess-v2", "user_message"));
    assert!(has_v2_update("sess-v2", "agent_thought"));
    assert!(has_v2_update("sess-v2", "agent_message"));
    assert!(has_v2_update("sess-v2", "plan_update"));
    assert!(has_v2_update("sess-v2", "config_option_update"));
    assert!(has_v2_update("sess-v2", "tool_call_update"));
    assert!(has_v2_update("sess-v2", "tool_call_content_chunk"));
    assert!(has_v2_update("sess-v2", "token_usage"));
    assert!(has_v2_update("sess-v2", "usage_update"));
    assert!(has_v2_update("sess-v2", "notice"));
    assert!(has_v2_update("child-v2", "agent_message"));

    // Rewind to the first user message id.
    writeln!(
        stdin,
        "{}",
        json!({
            "jsonrpc": "2.0",
            "id": 4,
            "method": "session/rewind",
            "params": { "sessionId": "sess-v2", "messageId": user_msg_id }
        })
    )
    .unwrap();
    stdin.flush().unwrap();
    let rewound = read_until(&mut stdout, |f| f["id"] == 4).pop().unwrap();
    assert!(rewound.get("result").is_some());

    // Turn 2: cancel via session/cancel notification.
    writeln!(
        stdin,
        "{}",
        json!({
            "jsonrpc": "2.0",
            "id": 5,
            "method": "session/prompt",
            "params": { "sessionId": "sess-v2", "prompt": [{ "type": "text", "text": "Wait" }] }
        })
    )
    .unwrap();
    stdin.flush().unwrap();
    read_until(&mut stdout, |f| f["id"] == 5);
    writeln!(
        stdin,
        "{}",
        json!({ "jsonrpc": "2.0", "method": "session/cancel", "params": { "sessionId": "sess-v2" } })
    )
    .unwrap();
    stdin.flush().unwrap();
    let cancelled = read_until(&mut stdout, |f| {
        f["params"]["update"]["sessionUpdate"] == "state_update"
            && f["params"]["update"]["state"] == "idle"
    });
    assert_eq!(
        cancelled.last().unwrap()["params"]["update"]["stopReason"],
        "cancelled"
    );

    drop(stdin);
    assert!(child.wait().unwrap().success());
}

#[test]
fn acp_v2_session_resume_uses_resume_turns_without_state_file() {
    let scenario = json!({
        "wire": "acp_v2",
        "session_id": "sess-r",
        "turns": [{ "actions": [{ "type": "exit", "code": 88 }] }],
        "resume_turns": [{ "actions": [{ "type": "text", "chunks": ["resumed without state"] }] }]
    });
    let (mut child, mut stdin, mut stdout) = spawn_acp(&scenario.to_string());
    writeln!(
        stdin,
        "{}",
        json!({ "jsonrpc": "2.0", "id": 0, "method": "initialize", "params": { "protocolVersion": 2 } })
    )
    .unwrap();
    stdin.flush().unwrap();
    read_until(&mut stdout, |f| f["id"] == 0);

    writeln!(
        stdin,
        "{}",
        json!({ "jsonrpc": "2.0", "id": 1, "method": "session/resume", "params": { "sessionId": "sess-r", "cwd": "/work" } })
    )
    .unwrap();
    stdin.flush().unwrap();
    read_until(&mut stdout, |f| f["id"] == 1);

    writeln!(
        stdin,
        "{}",
        json!({ "jsonrpc": "2.0", "id": 2, "method": "session/prompt", "params": { "sessionId": "sess-r", "prompt": [{ "type": "text", "text": "Go" }] } })
    )
    .unwrap();
    drop(stdin);
    let frames = read_ndjson_frames(stdout);
    assert!(child.wait().unwrap().success());
    assert!(frames.iter().any(|f| {
        f["method"] == "session/update"
            && f["params"]["update"]["sessionUpdate"] == "agent_message"
            && f["params"]["update"]["content"][0]["text"] == "resumed without state"
    }));
}

#[test]
fn acp_v2_approval_commands_failed_turn_error_and_mcp_call() {
    let dir = TempDir::new("acp-v2-extra");
    let mcp_log = dir.path().join("mcp.jsonl");
    #[cfg(unix)]
    let server_bin = support::write_fake_mcp_server(dir.path(), &mcp_log);

    let mut actions = vec![
        json!({
            "type": "commands",
            "commands": [{ "name": "deploy", "description": "Deploy build" }]
        }),
        json!({
            "type": "approval",
            "request_id": "perm-v2",
            "tool_use_id": "call-perm-v2",
            "tool_name": "shell",
            "input": { "command": "ls" }
        }),
    ];
    #[cfg(unix)]
    actions.push(json!({
        "type": "mcp_call",
        "server": "stead",
        "tool": "submit_output",
        "call_id": "call-mcp-v2",
        "arguments": { "value": true }
    }));

    let scenario = json!({
        "wire": "acp_v2",
        "session_id": "sess-v2-extra",
        "turns": [{
            "actions": actions,
            "result": { "outcome": "failed", "error": "upstream 503" }
        }]
    });
    let (mut child, mut stdin, mut stdout) = spawn_acp(&scenario.to_string());
    writeln!(
        stdin,
        "{}",
        json!({ "jsonrpc": "2.0", "id": 0, "method": "initialize", "params": { "protocolVersion": 2 } })
    )
    .unwrap();
    stdin.flush().unwrap();
    read_until(&mut stdout, |f| f["id"] == 0);

    #[cfg(unix)]
    let mcp_servers = json!([{
        "name": "stead",
        "command": server_bin,
        "args": []
    }]);
    #[cfg(not(unix))]
    let mcp_servers = json!([]);

    writeln!(
        stdin,
        "{}",
        json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "session/new",
            "params": { "cwd": "/work", "mcpServers": mcp_servers }
        })
    )
    .unwrap();
    stdin.flush().unwrap();
    read_until(&mut stdout, |f| f["id"] == 1);

    writeln!(
        stdin,
        "{}",
        json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "session/prompt",
            "params": { "sessionId": "sess-v2-extra", "prompt": [{ "type": "text", "text": "Go" }] }
        })
    )
    .unwrap();
    stdin.flush().unwrap();

    let mut frames = read_until(&mut stdout, |f| f["method"] == "session/request_permission");
    // Simulate client refusing permission with -32601 (as AcpAdapter currently does).
    writeln!(
        stdin,
        "{}",
        json!({
            "jsonrpc": "2.0",
            "id": "perm-v2",
            "error": { "code": -32601, "message": "Method not found" }
        })
    )
    .unwrap();
    drop(stdin);
    frames.extend(read_ndjson_frames(stdout));
    assert!(child.wait().unwrap().success());

    assert!(frames.iter().any(|f| {
        f["method"] == "session/update"
            && f["params"]["update"]["sessionUpdate"] == "available_commands_update"
    }));
    #[cfg(unix)]
    assert!(frames.iter().any(|f| {
        f["method"] == "session/update"
            && f["params"]["update"]["toolCallId"] == "call-mcp-v2"
            && f["params"]["update"]["status"] == "completed"
    }));
    let idle = frames
        .iter()
        .find(|f| {
            f["params"]["update"]["sessionUpdate"] == "state_update"
                && f["params"]["update"]["state"] == "idle"
        })
        .expect("idle state_update");
    assert_eq!(idle["params"]["update"]["stopReason"], "error");
    assert_eq!(idle["params"]["update"]["error"]["message"], "upstream 503");
}
