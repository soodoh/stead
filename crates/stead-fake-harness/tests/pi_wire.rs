//! Integration tests for `stead-fake-harness`'s scripted pi `--mode rpc` wire.

mod support;

use std::io::{BufReader, Write};
use std::process::{ChildStdin, ChildStdout, Command, Stdio};

use serde_json::{Value, json};
use support::{TempDir, bin, read_ndjson_frames, read_until};

fn spawn_pi(
    args: &[&str],
    scenario_json: &str,
) -> (std::process::Child, ChildStdin, BufReader<ChildStdout>) {
    let mut cmd = Command::new(bin());
    cmd.args(["--mode", "rpc"])
        .args(args)
        .args(["--scenario-json", scenario_json])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = cmd.spawn().expect("spawn fake pi");
    let stdin = child.stdin.take().unwrap();
    let stdout = BufReader::new(child.stdout.take().unwrap());
    (child, stdin, stdout)
}

fn stead_reports(frames: &[Value]) -> Vec<Value> {
    frames
        .iter()
        .filter(|f| {
            f["type"] == "extension_ui_request"
                && f["method"] == "setStatus"
                && f["statusKey"] == "stead"
        })
        .map(|f| serde_json::from_str(f["statusText"].as_str().unwrap()).unwrap())
        .collect()
}

#[test]
fn pi_get_state_streaming_tools_and_turn_usage_follow_stead_extension_contract() {
    let scenario = json!({
        "wire": "pi",
        "session_id": "00000000-0000-4000-8000-00000000a001",
        "pi": {
            "version": "1.10.0",
            "provider": "scripted",
            "model": "small"
        },
        "turns": [
            {
                "expect_prompt_contains": "run tools",
                "actions": [
                    { "type": "thinking", "chunks": ["Plan ", "step"] },
                    { "type": "text", "chunks": ["Running ", "bash."] },
                    {
                        "type": "tool_use",
                        "tool_use_id": "call_1",
                        "name": "bash",
                        "input": { "command": "echo hi" }
                    },
                    { "type": "tool_output", "tool_use_id": "call_1", "delta": "hi\n" },
                    { "type": "tool_output", "tool_use_id": "call_1", "delta": "done\n" },
                    {
                        "type": "tool_result",
                        "tool_use_id": "call_1",
                        "content": "hi\n",
                        "is_error": false
                    },
                    {
                        "type": "turn_usage",
                        "model": "small",
                        "input_tokens": 400,
                        "cache_read_tokens": 600,
                        "cache_write_tokens": 50,
                        "output_tokens": 20,
                        "cost_usd": 0.0025
                    },
                    { "type": "text", "chunks": ["Done."] }
                ]
            }
        ]
    });

    let (mut child, mut stdin, mut stdout) = spawn_pi(
        &["--extension", "/state/pi/stead.ts"],
        &scenario.to_string(),
    );

    writeln!(stdin, "{}", json!({ "id": "stead-1", "type": "get_state" })).unwrap();
    stdin.flush().unwrap();
    let state_frames = read_until(&mut stdout, |f| f["id"] == "stead-1");
    let reports = stead_reports(&state_frames);
    assert_eq!(
        reports[0],
        json!({
            "type": "session",
            "id": "00000000-0000-4000-8000-00000000a001",
            "version": "1.10.0"
        })
    );
    let state_resp = state_frames.last().unwrap();
    assert_eq!(state_resp["command"], "get_state");
    assert_eq!(state_resp["success"], true);
    assert_eq!(
        state_resp["data"]["sessionId"],
        "00000000-0000-4000-8000-00000000a001"
    );
    assert_eq!(state_resp["data"]["steeringMode"], "one-at-a-time");

    writeln!(
        stdin,
        "{}",
        json!({
            "id": "cmd-1",
            "type": "prompt",
            "message": "run tools",
            "streamingBehavior": "followUp"
        })
    )
    .unwrap();
    drop(stdin);
    let frames = read_ndjson_frames(stdout);
    assert!(child.wait().unwrap().success());

    assert!(frames.iter().any(|f| {
        f["id"] == "cmd-1"
            && f["command"] == "prompt"
            && f["success"] == true
            && f["data"]["disposition"] == "started"
    }));
    assert!(frames.iter().any(|f| f["type"] == "agent_start"));
    assert!(frames.iter().any(|f| f["type"] == "turn_start"));
    assert!(frames.iter().any(|f| {
        f["type"] == "message_update"
            && f["assistantMessageEvent"]["type"] == "thinking_delta"
            && f["assistantMessageEvent"]["delta"] == "Plan "
    }));
    assert!(frames.iter().any(|f| {
        f["type"] == "message_update"
            && f["assistantMessageEvent"]["type"] == "text_delta"
            && f["assistantMessageEvent"]["delta"] == "Running "
    }));
    assert!(frames.iter().any(|f| {
        f["type"] == "tool_execution_start"
            && f["toolCallId"] == "call_1"
            && f["toolName"] == "bash"
    }));
    let tool_updates: Vec<&str> = frames
        .iter()
        .filter(|f| f["type"] == "tool_execution_update" && f["toolCallId"] == "call_1")
        .map(|f| f["partialResult"]["content"][0]["text"].as_str().unwrap())
        .collect();
    assert_eq!(tool_updates, ["hi\n", "hi\ndone\n"]);
    assert!(frames.iter().any(|f| {
        f["type"] == "tool_execution_end" && f["toolCallId"] == "call_1" && f["isError"] == false
    }));
    let assistant_usages: Vec<&Value> = frames
        .iter()
        .filter(|f| f["type"] == "message_end" && f["message"]["role"] == "assistant")
        .map(|f| &f["message"]["usage"])
        .collect();
    assert_eq!(assistant_usages.len(), 2);
    let sum = |key: &str| -> u64 {
        assistant_usages
            .iter()
            .map(|u| u[key].as_u64().unwrap())
            .sum()
    };
    assert_eq!(sum("input"), 400);
    assert_eq!(sum("cacheRead"), 600);
    assert_eq!(sum("cacheWrite"), 50);
    assert_eq!(sum("output"), 20);
    let total_cost: f64 = assistant_usages
        .iter()
        .map(|u| u["cost"]["total"].as_f64().unwrap())
        .sum();
    assert!((total_cost - 0.0025).abs() < 1e-9, "got {total_cost}");
    let turn_reports = stead_reports(&frames);
    for role in ["user", "assistant", "toolResult"] {
        assert!(
            turn_reports
                .iter()
                .any(|r| r["type"] == "entry" && r["role"] == role),
            "missing entry report for role {role}: {turn_reports:?}"
        );
    }
    assert!(frames.iter().any(|f| f["type"] == "turn_end"));
    assert!(frames.iter().any(|f| f["type"] == "agent_end"));
    assert!(
        frames
            .iter()
            .any(|f| f["type"] == "agent_settled" && f["aborted"] == false)
    );
}

#[test]
fn pi_dialogs_wait_for_extension_ui_response_and_support_abort() {
    let scenario = json!({
        "wire": "pi",
        "turns": [
            {
                "actions": [
                    {
                        "type": "dialog",
                        "method": "select",
                        "id": "dlg-1",
                        "title": "Pick one",
                        "options": ["red", "blue"]
                    },
                    {
                        "type": "dialog",
                        "method": "confirm",
                        "id": "dlg-2",
                        "title": "Sure?",
                        "message": "Really sure"
                    },
                    {
                        "type": "dialog",
                        "method": "input",
                        "id": "dlg-3",
                        "title": "Name",
                        "placeholder": "e.g. Bob"
                    },
                    {
                        "type": "dialog",
                        "method": "editor",
                        "id": "dlg-4",
                        "title": "Edit",
                        "prefill": "line 1"
                    },
                    {
                        "type": "notify",
                        "message": "asked",
                        "level": "warning"
                    },
                    { "type": "text", "chunks": ["answered"] }
                ]
            },
            {
                "actions": [
                    {
                        "type": "dialog",
                        "method": "select",
                        "id": "dlg-abort",
                        "title": "Abort me",
                        "options": ["a", "b"]
                    }
                ]
            }
        ]
    });

    let (mut child, mut stdin, mut stdout) = spawn_pi(&[], &scenario.to_string());
    writeln!(
        stdin,
        "{}",
        json!({ "id": "p1", "type": "prompt", "message": "ask" })
    )
    .unwrap();
    stdin.flush().unwrap();

    for (dlg_id, method, reply) in [
        (
            "dlg-1",
            "select",
            json!({ "type": "extension_ui_response", "id": "dlg-1", "value": "blue" }),
        ),
        (
            "dlg-2",
            "confirm",
            json!({ "type": "extension_ui_response", "id": "dlg-2", "confirmed": true }),
        ),
        (
            "dlg-3",
            "input",
            json!({ "type": "extension_ui_response", "id": "dlg-3", "value": "Bob" }),
        ),
        (
            "dlg-4",
            "editor",
            json!({ "type": "extension_ui_response", "id": "dlg-4", "cancelled": true }),
        ),
    ] {
        let frames = read_until(&mut stdout, |f| {
            f["type"] == "extension_ui_request" && f["id"] == dlg_id
        });
        assert_eq!(frames.last().unwrap()["method"], method);
        writeln!(stdin, "{reply}").unwrap();
        stdin.flush().unwrap();
    }

    let t1 = read_until(&mut stdout, |f| f["type"] == "agent_settled");
    assert!(t1.iter().any(|f| {
        f["type"] == "extension_ui_request"
            && f["method"] == "notify"
            && f["message"] == "asked"
            && f["notifyType"] == "warning"
    }));
    assert_eq!(t1.last().unwrap()["aborted"], false);

    // Turn 2: cancelled dialog paired with abort in one write (as PiAdapter::interrupt sends).
    writeln!(
        stdin,
        "{}",
        json!({ "id": "p2", "type": "prompt", "message": "ask again" })
    )
    .unwrap();
    stdin.flush().unwrap();
    read_until(&mut stdout, |f| f["id"] == "dlg-abort");
    let paired = format!(
        "{}\n{}\n",
        json!({ "type": "extension_ui_response", "id": "dlg-abort", "cancelled": true }),
        json!({ "id": "a1", "type": "abort" })
    );
    stdin.write_all(paired.as_bytes()).unwrap();
    stdin.flush().unwrap();
    let t2 = read_until(&mut stdout, |f| f["id"] == "a1" && f["command"] == "abort");
    assert!(
        t2.iter()
            .any(|f| f["type"] == "agent_settled" && f["aborted"] == true)
    );

    drop(stdin);
    assert!(child.wait().unwrap().success());
}

#[test]
fn pi_steering_modes_clear_queue_and_abort_sequence() {
    let dir = TempDir::new("pi-steer");
    let release = dir.path().join("release");
    let scenario = json!({
        "wire": "pi",
        "pi": { "steering_mode": "all" },
        "turns": [
            {
                "actions": [
                    {
                        "type": "text_burst",
                        "chunk_count": 2,
                        "chunk_text": "wait-",
                        "indexed": true,
                        "hold": { "before_chunk": 1, "until_exists": release }
                    }
                ]
            },
            { "actions": [{ "type": "text", "chunks": ["steers-done"] }] }
        ]
    });

    let (mut child, mut stdin, mut stdout) = spawn_pi(&[], &scenario.to_string());
    writeln!(
        stdin,
        "{}",
        json!({ "id": "p1", "type": "prompt", "message": "start" })
    )
    .unwrap();
    stdin.flush().unwrap();
    read_until(&mut stdout, |f| {
        f["type"] == "message_update" && f["assistantMessageEvent"]["delta"] == "wait-0"
    });

    for (id, msg) in [("s1", "heron"), ("s2", "kumquat"), ("s3", "maple")] {
        writeln!(
            stdin,
            "{}",
            json!({
                "id": id,
                "type": "prompt",
                "message": msg,
                "streamingBehavior": "steer"
            })
        )
        .unwrap();
    }
    stdin.flush().unwrap();
    let queued = read_until(&mut stdout, |f| f["id"] == "s3");
    assert!(queued.iter().any(|f| {
        f["type"] == "queue_update" && f["steering"] == json!(["heron", "kumquat", "maple"])
    }));
    assert_eq!(queued.last().unwrap()["data"]["disposition"], "queued");

    // Mid-Turn withdrawal via clear_queue.
    writeln!(stdin, "{}", json!({ "id": "cq1", "type": "clear_queue" })).unwrap();
    stdin.flush().unwrap();
    let cleared = read_until(&mut stdout, |f| f["id"] == "cq1");
    assert!(cleared.iter().any(|f| {
        f["type"] == "queue_update" && f["steering"] == json!([]) && f["followUp"] == json!([])
    }));
    assert_eq!(
        cleared.last().unwrap()["data"]["steering"],
        json!(["heron", "kumquat", "maple"])
    );

    // Re-queue two steers and release hold so steeringMode "all" takes both at once.
    writeln!(
        stdin,
        "{}",
        json!({ "id": "s4", "type": "prompt", "message": "alpha", "streamingBehavior": "steer" })
    )
    .unwrap();
    writeln!(
        stdin,
        "{}",
        json!({ "id": "s5", "type": "prompt", "message": "beta", "streamingBehavior": "steer" })
    )
    .unwrap();
    stdin.flush().unwrap();
    read_until(&mut stdout, |f| f["id"] == "s5");
    std::fs::write(&release, "").unwrap();

    let settled = read_until(&mut stdout, |f| f["type"] == "agent_settled");
    let user_texts: Vec<&str> = settled
        .iter()
        .filter(|f| f["type"] == "message_end" && f["message"]["role"] == "user")
        .map(|f| f["message"]["content"][0]["text"].as_str().unwrap())
        .collect();
    assert_eq!(user_texts, ["alpha", "beta"]);
    assert!(
        settled
            .iter()
            .any(|f| { f["type"] == "queue_update" && f["steering"] == json!([]) })
    );
    assert_eq!(settled.last().unwrap()["aborted"], false);

    drop(stdin);
    assert!(child.wait().unwrap().success());
}

#[test]
fn pi_compact_new_session_rewind_fork_get_entries_and_crash_resume() {
    let dir = TempDir::new("pi-lifecycle");
    let state_file = dir.path().join("pi-state.json");
    let scenario = json!({
        "wire": "pi",
        "session_id": "00000000-0000-4000-8000-00000000b001",
        "state_file": state_file,
        "turns": [
            { "actions": [{ "type": "text", "chunks": ["one"] }] },
            { "actions": [{ "type": "text", "chunks": ["two"] }] },
            { "actions": [{ "type": "text", "chunks": ["three"] }, { "type": "exit", "code": 55 }] },
            { "actions": [{ "type": "text", "chunks": ["four-after-resume"] }] }
        ]
    });

    let (mut child, mut stdin, mut stdout) = spawn_pi(&[], &scenario.to_string());
    writeln!(stdin, "{}", json!({ "id": "gs", "type": "get_state" })).unwrap();
    stdin.flush().unwrap();
    read_until(&mut stdout, |f| f["id"] == "gs");

    // Turn 1 and Turn 2.
    writeln!(
        stdin,
        "{}",
        json!({ "id": "p1", "type": "prompt", "message": "One" })
    )
    .unwrap();
    stdin.flush().unwrap();
    let t1 = read_until(&mut stdout, |f| f["type"] == "agent_settled");
    let t1_assistant_entry = stead_reports(&t1)
        .into_iter()
        .find(|r| r["type"] == "entry" && r["role"] == "assistant")
        .unwrap()["id"]
        .as_str()
        .unwrap()
        .to_owned();

    writeln!(
        stdin,
        "{}",
        json!({ "id": "p2", "type": "prompt", "message": "Two" })
    )
    .unwrap();
    stdin.flush().unwrap();
    read_until(&mut stdout, |f| f["type"] == "agent_settled");

    // get_entries all & since anchor.
    writeln!(stdin, "{}", json!({ "id": "ge1", "type": "get_entries" })).unwrap();
    stdin.flush().unwrap();
    let ge1 = read_until(&mut stdout, |f| f["id"] == "ge1").pop().unwrap();
    assert_eq!(ge1["command"], "get_entries");
    assert_eq!(ge1["data"]["entries"].as_array().unwrap().len(), 4);

    writeln!(
        stdin,
        "{}",
        json!({ "id": "ge2", "type": "get_entries", "since": t1_assistant_entry })
    )
    .unwrap();
    stdin.flush().unwrap();
    let ge2 = read_until(&mut stdout, |f| f["id"] == "ge2").pop().unwrap();
    assert_eq!(ge2["data"]["entries"].as_array().unwrap().len(), 2);

    // Rename & compact.
    writeln!(
        stdin,
        "{}",
        json!({ "id": "rn", "type": "set_session_name", "name": "Demo" })
    )
    .unwrap();
    stdin.flush().unwrap();
    let rn = read_until(&mut stdout, |f| f["id"] == "rn");
    assert!(
        rn.iter()
            .any(|f| f["type"] == "session_info_changed" && f["name"] == "Demo")
    );

    writeln!(stdin, "{}", json!({ "id": "cp", "type": "compact" })).unwrap();
    stdin.flush().unwrap();
    let cp = read_until(&mut stdout, |f| f["id"] == "cp");
    assert!(cp.iter().any(|f| f["type"] == "compaction_start"));
    assert!(
        cp.iter()
            .any(|f| f["type"] == "compaction_end" && f["reason"] == "manual")
    );

    // Valid rewind & failing rewind.
    writeln!(
        stdin,
        "{}",
        json!({
            "id": "rw-ok",
            "type": "prompt",
            "message": format!("/stead-rewind {t1_assistant_entry}")
        })
    )
    .unwrap();
    stdin.flush().unwrap();
    let rw_ok = read_until(&mut stdout, |f| f["id"] == "rw-ok");
    assert_eq!(rw_ok.last().unwrap()["data"]["disposition"], "handled");

    writeln!(
        stdin,
        "{}",
        json!({ "id": "rw-bad", "type": "prompt", "message": "/stead-rewind nonexistent" })
    )
    .unwrap();
    stdin.flush().unwrap();
    let rw_bad = read_until(&mut stdout, |f| f["id"] == "rw-bad");
    assert!(rw_bad.iter().any(|f| {
        f["type"] == "extension_error" && f["extensionPath"] == "command:stead-rewind"
    }));
    assert_eq!(rw_bad.last().unwrap()["data"]["disposition"], "handled");

    // Turn 3 crashes with exit code 55 before assistant message_end.
    writeln!(
        stdin,
        "{}",
        json!({ "id": "p3", "type": "prompt", "message": "Three" })
    )
    .unwrap();
    drop(stdin);
    let pre_crash_frames = read_ndjson_frames(stdout);
    assert_eq!(child.wait().unwrap().code(), Some(55));
    let mut seen_ids = ge3_ids_from_frames(&ge1, &pre_crash_frames);
    let max_pre_ts = pre_crash_frames
        .iter()
        .filter_map(|f| f["message"]["timestamp"].as_i64())
        .max()
        .unwrap();

    // Resume via --session and verify entries persisted + unique ids + monotonic timestamps + Turn 4 runs + new_session rotates id.
    let (mut child2, mut stdin2, mut stdout2) = spawn_pi(
        &["--session", "00000000-0000-4000-8000-00000000b001"],
        &scenario.to_string(),
    );
    writeln!(stdin2, "{}", json!({ "id": "gs2", "type": "get_state" })).unwrap();
    stdin2.flush().unwrap();
    read_until(&mut stdout2, |f| f["id"] == "gs2");

    writeln!(stdin2, "{}", json!({ "id": "ge3", "type": "get_entries" })).unwrap();
    stdin2.flush().unwrap();
    let ge3 = read_until(&mut stdout2, |f| f["id"] == "ge3")
        .pop()
        .unwrap();
    let persisted_entries = ge3["data"]["entries"].as_array().unwrap();
    assert!(persisted_entries.len() >= 5);
    for entry in persisted_entries {
        seen_ids.insert(entry["id"].as_str().unwrap().to_owned());
    }

    writeln!(
        stdin2,
        "{}",
        json!({ "id": "p4", "type": "prompt", "message": "Four" })
    )
    .unwrap();
    stdin2.flush().unwrap();
    let t4 = read_until(&mut stdout2, |f| f["type"] == "agent_settled");
    assert!(t4.iter().any(|f| {
        f["type"] == "message_end"
            && f["message"]["role"] == "assistant"
            && f["message"]["content"][0]["text"] == "four-after-resume"
    }));
    let mut resumed_entry_count = 0usize;
    for report in stead_reports(&t4) {
        if report["type"] == "entry" {
            resumed_entry_count += 1;
            let id = report["id"].as_str().unwrap();
            assert!(
                seen_ids.insert(id.to_owned()),
                "duplicate entry id {id} after resume"
            );
            let ts = report["timestamp"].as_i64().unwrap();
            assert!(
                ts > max_pre_ts,
                "timestamp regressed after resume: {ts} <= {max_pre_ts}"
            );
        }
    }
    assert!(
        resumed_entry_count >= 2,
        "expected user and assistant entry reports after resume, got {resumed_entry_count}"
    );

    writeln!(stdin2, "{}", json!({ "id": "ns", "type": "new_session" })).unwrap();
    stdin2.flush().unwrap();
    let ns = read_until(&mut stdout2, |f| f["id"] == "ns");
    let ns_reports = stead_reports(&ns);
    assert_eq!(ns_reports[0]["type"], "session");
    assert_ne!(ns_reports[0]["id"], "00000000-0000-4000-8000-00000000b001");
    assert_eq!(ns.last().unwrap()["command"], "new_session");
    assert_eq!(ns.last().unwrap()["data"]["cancelled"], false);

    drop(stdin2);
    assert!(child2.wait().unwrap().success());
}

#[cfg(unix)]
#[test]
fn pi_fork_and_mcp_call_work_over_rpc_wire() {
    let dir = TempDir::new("pi-fork-mcp");
    let mcp_log = dir.path().join("mcp.jsonl");
    let server_bin = support::write_fake_mcp_server(dir.path(), &mcp_log);

    let scenario = json!({
        "wire": "pi",
        "pi": {
            "initial_entries": [
                {
                    "type": "message",
                    "id": "seed-1",
                    "parentId": null,
                    "timestamp": "2026-12-24T00:00:00.000Z",
                    "message": { "role": "user", "content": [{ "type": "text", "text": "seeded" }], "timestamp": 1 }
                }
            ]
        },
        "turns": [
            {
                "actions": [
                    {
                        "type": "mcp_call",
                        "server": "stead",
                        "tool": "submit_output",
                        "call_id": "call_mcp_pi",
                        "command": server_bin,
                        "arguments": { "value": 1 }
                    },
                    { "type": "text", "chunks": ["forked ok"] }
                ]
            }
        ]
    });

    let (mut child, mut stdin, mut stdout) = spawn_pi(
        &[
            "--fork",
            "00000000-0000-4000-8000-00000000c001",
            "--session-id",
            "00000000-0000-4000-8000-00000000c002",
        ],
        &scenario.to_string(),
    );
    writeln!(stdin, "{}", json!({ "id": "gs", "type": "get_state" })).unwrap();
    stdin.flush().unwrap();
    read_until(&mut stdout, |f| f["id"] == "gs");

    writeln!(
        stdin,
        "{}",
        json!({ "id": "rw", "type": "prompt", "message": "/stead-rewind seed-1" })
    )
    .unwrap();
    stdin.flush().unwrap();
    let rw = read_until(&mut stdout, |f| f["id"] == "rw");
    assert_eq!(rw.last().unwrap()["data"]["disposition"], "handled");

    writeln!(
        stdin,
        "{}",
        json!({ "id": "p1", "type": "prompt", "message": "go" })
    )
    .unwrap();
    drop(stdin);
    let frames = read_ndjson_frames(stdout);
    assert!(child.wait().unwrap().success());
    assert!(frames.iter().any(|f| {
        f["type"] == "tool_execution_end"
            && f["toolCallId"] == "call_mcp_pi"
            && f["toolName"] == "mcp__stead__submit_output"
            && f["isError"] == false
    }));
    let mcp_lines = read_ndjson_frames(std::fs::File::open(&mcp_log).unwrap());
    assert!(mcp_lines.iter().any(|l| l["method"] == "tools/call"));
}

#[test]
fn pi_questions_consume_steers_follow_up_and_steer_command_echo() {
    let dir = TempDir::new("pi-extra-coverage");
    let release = dir.path().join("release");
    let scenario = json!({
        "wire": "pi",
        "turns": [
            {
                "actions": [
                    {
                        "type": "question",
                        "request_id": "q-1",
                        "tool_use_id": "call_q1",
                        "questions": [{ "id": "1", "text": "Color?", "options": [] }]
                    },
                    {
                        "type": "dialog",
                        "method": "questions",
                        "id": "q-2",
                        "call_id": "call_q2",
                        "questions": [{ "id": "1", "text": "Size?", "options": [] }]
                    },
                    {
                        "type": "text_burst",
                        "chunk_count": 2,
                        "chunk_text": "b-",
                        "indexed": true,
                        "hold": { "before_chunk": 1, "until_exists": release }
                    },
                    { "type": "consume_steers" },
                    { "type": "text", "chunks": ["after"] }
                ]
            }
        ]
    });

    let (mut child, mut stdin, mut stdout) = spawn_pi(&[], &scenario.to_string());
    writeln!(
        stdin,
        "{}",
        json!({ "id": "p1", "type": "prompt", "message": "go" })
    )
    .unwrap();
    stdin.flush().unwrap();

    for qid in ["q-1", "q-2"] {
        let q = read_until(&mut stdout, |f| f["id"] == qid).pop().unwrap();
        assert_eq!(q["method"], "input");
        assert_eq!(q["title"], "stead:questions");
        writeln!(
            stdin,
            "{}",
            json!({ "type": "extension_ui_response", "id": qid, "value": "{\"type\":\"dismissed\"}" })
        )
        .unwrap();
        stdin.flush().unwrap();
    }

    read_until(&mut stdout, |f| {
        f["type"] == "message_update" && f["assistantMessageEvent"]["delta"] == "b-0"
    });
    writeln!(
        stdin,
        "{}",
        json!({ "id": "st1", "type": "steer", "message": "mid-steer" })
    )
    .unwrap();
    writeln!(
        stdin,
        "{}",
        json!({ "id": "fu1", "type": "follow_up", "message": "after-turn" })
    )
    .unwrap();
    stdin.flush().unwrap();

    let st_ack = read_until(&mut stdout, |f| f["id"] == "st1").pop().unwrap();
    assert_eq!(st_ack["command"], "steer");
    let fu_ack = read_until(&mut stdout, |f| f["id"] == "fu1").pop().unwrap();
    assert_eq!(fu_ack["command"], "follow_up");

    std::fs::write(&release, "").unwrap();
    let settled = read_until(&mut stdout, |f| f["type"] == "agent_settled");
    let assistant_end_pos = settled
        .iter()
        .position(|f| f["type"] == "message_end" && f["message"]["role"] == "assistant")
        .expect("assistant message_end before steer");
    let turn_end_pos = settled
        .iter()
        .position(|f| f["type"] == "turn_end")
        .expect("turn_end before steer");
    let steer_start_pos = settled
        .iter()
        .position(|f| {
            f["type"] == "message_start"
                && f["message"]["role"] == "user"
                && f["message"]["content"][0]["text"] == "mid-steer"
        })
        .expect("steered user message_start");
    assert!(
        assistant_end_pos < turn_end_pos && turn_end_pos < steer_start_pos,
        "ConsumeSteers must close open assistant message and turn before steered user message"
    );
    let user_texts: Vec<&str> = settled
        .iter()
        .filter(|f| f["type"] == "message_end" && f["message"]["role"] == "user")
        .map(|f| f["message"]["content"][0]["text"].as_str().unwrap())
        .collect();
    assert_eq!(user_texts, ["mid-steer", "after-turn"]);
    drop(stdin);
    assert!(child.wait().unwrap().success());
}

#[cfg(unix)]
#[test]
fn pi_mcp_call_resolves_server_from_pi_coding_agent_dir_mcp_json() {
    let dir = TempDir::new("pi-mcp-home");
    let mcp_log = dir.path().join("mcp.jsonl");
    let server_bin = support::write_fake_mcp_server(dir.path(), &mcp_log);
    std::fs::write(
        dir.path().join("mcp.json"),
        serde_json::to_vec(&json!({
            "mcpServers": {
                "stead": { "command": server_bin, "args": [] }
            }
        }))
        .unwrap(),
    )
    .unwrap();

    let scenario = json!({
        "wire": "pi",
        "turns": [{
            "actions": [{
                "type": "mcp_call",
                "server": "stead",
                "tool": "submit_output",
                "call_id": "call_home_mcp",
                "arguments": {}
            }]
        }]
    });

    let mut child = Command::new(bin())
        .args(["--mode", "rpc", "--scenario-json", &scenario.to_string()])
        .env("PI_CODING_AGENT_DIR", dir.path())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    {
        let mut stdin = child.stdin.take().unwrap();
        writeln!(
            stdin,
            "{}",
            json!({ "id": "p1", "type": "prompt", "message": "call" })
        )
        .unwrap();
    }
    let frames = read_ndjson_frames(child.stdout.take().unwrap());
    assert!(child.wait().unwrap().success());
    assert!(frames.iter().any(|f| {
        f["type"] == "tool_execution_end"
            && f["toolCallId"] == "call_home_mcp"
            && f["toolName"] == "mcp__stead__submit_output"
            && f["isError"] == false
    }));
}

fn ge3_ids_from_frames(ge1: &Value, extra: &[Value]) -> std::collections::BTreeSet<String> {
    let mut ids: std::collections::BTreeSet<String> = ge1["data"]["entries"]
        .as_array()
        .unwrap()
        .iter()
        .map(|e| e["id"].as_str().unwrap().to_owned())
        .collect();
    for report in stead_reports(extra) {
        if report["type"] == "entry" {
            ids.insert(report["id"].as_str().unwrap().to_owned());
        }
    }
    ids
}

#[test]
fn pi_idle_steer_echoes_command_and_delay_after_eof_sleeps() {
    let scenario = json!({
        "wire": "pi",
        "turns": [{ "actions": [{ "type": "delay", "ms": 120 }, { "type": "text", "chunks": ["ok"] }] }]
    });
    let (mut child, mut stdin, stdout) = spawn_pi(&[], &scenario.to_string());
    writeln!(
        stdin,
        "{}",
        json!({ "id": "idle-st", "type": "steer", "message": "start via steer" })
    )
    .unwrap();
    drop(stdin);
    let started = std::time::Instant::now();
    let frames = read_ndjson_frames(stdout);
    let elapsed = started.elapsed();
    assert!(child.wait().unwrap().success());
    assert!(
        elapsed >= std::time::Duration::from_millis(100),
        "delay finished too early ({elapsed:?})"
    );
    assert!(frames.iter().any(|f| {
        f["id"] == "idle-st" && f["command"] == "steer" && f["data"]["disposition"] == "started"
    }));
}

#[test]
fn pi_clean_turn_resume_preserves_unique_ids_and_monotonic_timestamps() {
    let dir = TempDir::new("pi-clean-resume");
    let state_file = dir.path().join("state.json");
    let scenario = json!({
        "wire": "pi",
        "session_id": "00000000-0000-4000-8000-00000000d001",
        "state_file": state_file,
        "turns": [
            { "actions": [{ "type": "notify", "message": "t0" }, { "type": "text", "chunks": ["clean-0"] }] },
            { "actions": [{ "type": "notify", "message": "t1" }, { "type": "text", "chunks": ["clean-1"] }] }
        ]
    });

    let (mut c1, mut in1, mut out1) = spawn_pi(&[], &scenario.to_string());
    writeln!(
        in1,
        "{}",
        json!({ "id": "p1", "type": "prompt", "message": "first" })
    )
    .unwrap();
    in1.flush().unwrap();
    let mut f1 = read_until(&mut out1, |f| f["type"] == "agent_settled");
    drop(in1);
    f1.extend(read_ndjson_frames(out1));
    assert!(c1.wait().unwrap().success());

    let ids1: std::collections::BTreeSet<String> = stead_reports(&f1)
        .into_iter()
        .filter(|r| r["type"] == "entry")
        .map(|r| r["id"].as_str().unwrap().to_owned())
        .collect();
    let max_ts1 = f1
        .iter()
        .filter_map(|f| f["message"]["timestamp"].as_i64())
        .max()
        .unwrap();
    assert!(ids1.len() >= 2);

    let (mut c2, mut in2, mut out2) = spawn_pi(
        &["--session", "00000000-0000-4000-8000-00000000d001"],
        &scenario.to_string(),
    );
    writeln!(
        in2,
        "{}",
        json!({ "id": "p2", "type": "prompt", "message": "second" })
    )
    .unwrap();
    in2.flush().unwrap();
    let mut f2 = read_until(&mut out2, |f| f["type"] == "agent_settled");
    drop(in2);
    f2.extend(read_ndjson_frames(out2));
    assert!(c2.wait().unwrap().success());

    let mut ids2 = std::collections::BTreeSet::new();
    for report in stead_reports(&f2) {
        if report["type"] == "entry" {
            ids2.insert(report["id"].as_str().unwrap().to_owned());
            let ts = report["timestamp"].as_i64().unwrap();
            assert!(ts > max_ts1, "timestamp regressed: {ts} <= {max_ts1}");
        }
    }
    assert!(ids2.len() >= 2);
    assert!(
        ids1.is_disjoint(&ids2),
        "clean pi resume entry ids collided: {ids1:?} vs {ids2:?}"
    );
}

#[test]
fn pi_get_available_models_returns_scripted_models_empty_or_error_and_version_uses_scenario() {
    let scenario = json!({
        "wire": "pi",
        "pi": {
            "version": "1.11.0",
            "provider": "anthropic",
            "model": "claude-opus-5-5",
            "thinking_level": "xhigh",
            "available_models": [
                {
                    "id": "claude-opus-5-5",
                    "name": "Claude Opus 5.5",
                    "provider": "anthropic",
                    "reasoning": true,
                    "thinkingLevelMap": {"off": null, "xhigh": "xhigh", "max": "max"}
                },
                {
                    "id": "gpt-4.1",
                    "name": "GPT-4.1",
                    "provider": "openai",
                    "reasoning": false
                }
            ]
        }
    });
    let (mut child, mut stdin, stdout) = spawn_pi(&["--no-session"], &scenario.to_string());
    writeln!(
        stdin,
        "{}",
        json!({"id": "m-1", "type": "get_available_models"})
    )
    .unwrap();
    writeln!(stdin, "{}", json!({"id": "s-1", "type": "get_state"})).unwrap();
    drop(stdin);
    let frames = read_ndjson_frames(stdout);
    assert!(child.wait().unwrap().success());
    let models_resp = frames.iter().find(|f| f["id"] == "m-1").unwrap();
    assert_eq!(models_resp["command"], "get_available_models");
    assert_eq!(models_resp["success"], true);
    assert_eq!(models_resp["data"]["models"].as_array().unwrap().len(), 2);
    let state_resp = frames.iter().find(|f| f["id"] == "s-1").unwrap();
    assert_eq!(state_resp["data"]["model"]["id"], "claude-opus-5-5");

    // Version flag reads the scenario version when provided.
    let version = Command::new(bin())
        .args(["--scenario-json", &scenario.to_string(), "--version"])
        .output()
        .unwrap();
    assert!(version.status.success());
    assert_eq!(String::from_utf8_lossy(&version.stdout).trim(), "1.11.0");

    // Empty available_models also returns null model in get_state.
    let empty_scenario = json!({
        "wire": "pi",
        "pi": {
            "available_models": []
        }
    });
    let (mut child, mut stdin, stdout) = spawn_pi(&["--no-session"], &empty_scenario.to_string());
    writeln!(
        stdin,
        "{}",
        json!({"id": "m-1", "type": "get_available_models"})
    )
    .unwrap();
    writeln!(stdin, "{}", json!({"id": "s-1", "type": "get_state"})).unwrap();
    drop(stdin);
    let frames = read_ndjson_frames(stdout);
    assert!(child.wait().unwrap().success());
    let models_resp = frames.iter().find(|f| f["id"] == "m-1").unwrap();
    assert_eq!(models_resp["data"]["models"], json!([]));
    let state_resp = frames.iter().find(|f| f["id"] == "s-1").unwrap();
    assert!(state_resp["data"]["model"].is_null());

    // Error scenario returns success: false.
    let error_scenario = json!({
        "wire": "pi",
        "pi": {
            "models_error": "not configured"
        }
    });
    let (mut child, mut stdin, stdout) = spawn_pi(&["--no-session"], &error_scenario.to_string());
    writeln!(
        stdin,
        "{}",
        json!({"id": "m-1", "type": "get_available_models"})
    )
    .unwrap();
    drop(stdin);
    let frames = read_ndjson_frames(stdout);
    assert!(child.wait().unwrap().success());
    let models_resp = frames.iter().find(|f| f["id"] == "m-1").unwrap();
    assert_eq!(models_resp["success"], false);
    assert_eq!(models_resp["error"], "not configured");
}
