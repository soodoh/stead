//! Integration tests for `stead-fake-harness`'s scripted Claude M1 stream-json wire.

mod support;

use std::io::{BufRead, BufReader, Write};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use serde_json::{Value, json};
use support::TempDir;

fn bin() -> &'static str {
    env!("CARGO_BIN_EXE_stead-fake-harness")
}

#[test]
fn initialize_handshake_honors_scenario_file_and_session_id_and_resume_flags() {
    let dir = TempDir::new("init");
    let scenario_path = dir.path().join("scenario.json");
    std::fs::write(
        &scenario_path,
        serde_json::to_vec(&json!({
            "claude_code_version": "2.1.348-fake",
            "initialize": {
                "current_permission_mode": "bypassPermissions",
                "capabilities": ["interrupt_receipt_v1", "interrupt_cancel_queued_v1"]
            }
        }))
        .unwrap(),
    )
    .unwrap();

    // 1. New session with `--session-id` and `--scenario <path>`.
    let mut child = Command::new(bin())
        .args([
            "-p",
            "--output-format",
            "stream-json",
            "--input-format",
            "stream-json",
            "--session-id",
            "11111111-1111-4111-8111-111111111111",
            "--scenario",
        ])
        .arg(&scenario_path)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn stead-fake-harness");

    let mut stdin = child.stdin.take().unwrap();
    let mut stdout = BufReader::new(child.stdout.take().unwrap());

    writeln!(
        stdin,
        "{}",
        json!({
            "type": "control_request",
            "request_id": "req_init_1",
            "request": { "subtype": "initialize" }
        })
    )
    .unwrap();
    stdin.flush().unwrap();

    let mut line = String::new();
    stdout.read_line(&mut line).unwrap();
    let frame: Value = serde_json::from_str(&line).expect("valid JSON line on stdout");
    assert_eq!(frame["type"], "control_response");
    assert_eq!(frame["response"]["subtype"], "success");
    assert_eq!(frame["response"]["request_id"], "req_init_1");
    assert_eq!(
        frame["response"]["response"]["claude_code_version"],
        "2.1.348-fake"
    );
    assert_eq!(
        frame["response"]["response"]["current_permission_mode"],
        "bypassPermissions"
    );
    assert_eq!(
        frame["response"]["response"]["capabilities"],
        json!(["interrupt_receipt_v1", "interrupt_cancel_queued_v1"])
    );
    assert_eq!(frame["response"]["pending_permission_requests"], json!([]));
    assert_eq!(frame["response"]["pending_user_dialog_requests"], json!([]));

    drop(stdin);
    let status = child.wait().unwrap();
    assert!(status.success());

    // 2. Resumed session with `--resume` and `STEAD_FAKE_HARNESS_SCENARIO` env config.
    let mut resumed = Command::new(bin())
        .args([
            "-p",
            "--output-format=stream-json",
            "--input-format=stream-json",
            "--resume",
            "22222222-2222-4222-8222-222222222222",
        ])
        .env("STEAD_FAKE_HARNESS_SCENARIO", &scenario_path)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn resumed stead-fake-harness");

    let mut r_stdin = resumed.stdin.take().unwrap();
    let mut r_stdout = BufReader::new(resumed.stdout.take().unwrap());

    writeln!(
        r_stdin,
        "{}",
        json!({
            "type": "control_request",
            "request_id": "req_init_resume",
            "request": { "subtype": "initialize" }
        })
    )
    .unwrap();
    r_stdin.flush().unwrap();

    let mut r_line = String::new();
    r_stdout.read_line(&mut r_line).unwrap();
    let r_frame: Value = serde_json::from_str(&r_line).expect("valid JSON line on stdout");
    assert_eq!(r_frame["type"], "control_response");
    assert_eq!(r_frame["response"]["request_id"], "req_init_resume");
    assert_eq!(
        r_frame["response"]["response"]["session_id"],
        "22222222-2222-4222-8222-222222222222"
    );
    assert_eq!(r_frame["response"]["response"]["resumed"], true);

    drop(r_stdin);
    assert!(resumed.wait().unwrap().success());
}

#[test]
fn streams_user_replay_assistant_text_deltas_and_result_with_claude_uuid_anchors_and_logs_stdin() {
    let dir = TempDir::new("text-turn");
    let stdin_log = dir.path().join("stdin.jsonl");
    let scenario_json = serde_json::to_string(&json!({
        "stdin_log": stdin_log,
        "turns": [
            {
                "expect_prompt_contains": "hello steady",
                "user_uuid": "00000000-0000-4000-8000-000000000101",
                "actions": [
                    {
                        "type": "text",
                        "message_id": "msg_hello",
                        "uuid": "00000000-0000-4000-8000-000000000102",
                        "chunks": ["Hello", ", ", "Steady!"]
                    }
                ],
                "result": {
                    "outcome": "completed",
                    "uuid": "00000000-0000-4000-8000-000000000103",
                    "result": "Hello, Steady!"
                }
            },
            {
                "user_uuid": "00000000-0000-4000-8000-000000000201",
                "actions": [],
                "result": {
                    "outcome": "failed",
                    "error": "API Error: 500 upstream overloaded",
                    "uuid": "00000000-0000-4000-8000-000000000202"
                }
            }
        ]
    }))
    .unwrap();

    let session_id = "aaaaaaaa-bbbb-4ccc-8ddd-eeeeeeeeeeee";
    let mut child = Command::new(bin())
        .args([
            "-p",
            "--output-format",
            "stream-json",
            "--input-format",
            "stream-json",
            "--verbose",
            "--include-partial-messages",
            "--replay-user-messages",
            "--dangerously-skip-permissions",
            "--session-id",
            session_id,
            "--scenario-json",
            &scenario_json,
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn stead-fake-harness");

    let mut stdin = child.stdin.take().unwrap();
    let stdout = BufReader::new(child.stdout.take().unwrap());

    // Pipeline initialize + Turn 1 prompt + Turn 2 prompt, then close stdin.
    writeln!(
        stdin,
        "{}",
        json!({
            "type": "control_request",
            "request_id": "req_1",
            "request": { "subtype": "initialize" }
        })
    )
    .unwrap();
    writeln!(
        stdin,
        "{}",
        json!({
            "type": "user",
            "message": {
                "role": "user",
                "content": [{ "type": "text", "text": "Say hello steady" }]
            },
            "session_id": session_id,
            "parent_tool_use_id": null
        })
    )
    .unwrap();
    writeln!(
        stdin,
        "{}",
        json!({
            "type": "user",
            "message": {
                "role": "user",
                "content": "Trigger failure"
            },
            "session_id": session_id
        })
    )
    .unwrap();
    drop(stdin);

    let frames: Vec<Value> = stdout
        .lines()
        .map(|line| serde_json::from_str(&line.unwrap()).unwrap())
        .collect();
    assert!(child.wait().unwrap().success());

    // Frame 0: initialize control_response
    assert_eq!(frames[0]["type"], "control_response");
    assert_eq!(frames[0]["response"]["request_id"], "req_1");

    // Turn 1: system/init -> user replay -> stream_event deltas -> assistant -> result
    let turn1_user = frames
        .iter()
        .find(|f| f["type"] == "user" && f["uuid"] == "00000000-0000-4000-8000-000000000101")
        .expect("replayed user message for turn 1");
    assert_eq!(turn1_user["isReplay"], true);
    assert_eq!(turn1_user["session_id"], session_id);
    assert_eq!(
        turn1_user["message"]["content"],
        json!([{ "type": "text", "text": "Say hello steady" }])
    );

    let text_deltas: Vec<&str> = frames
        .iter()
        .filter(|f| {
            f["type"] == "stream_event"
                && f["api_message_id"] == "msg_hello"
                && f["event"]["type"] == "content_block_delta"
                && f["event"]["delta"]["type"] == "text_delta"
        })
        .map(|f| f["event"]["delta"]["text"].as_str().unwrap())
        .collect();
    assert_eq!(text_deltas, ["Hello", ", ", "Steady!"]);

    let assistant = frames
        .iter()
        .find(|f| f["type"] == "assistant" && f["uuid"] == "00000000-0000-4000-8000-000000000102")
        .expect("assistant block snapshot");
    assert_eq!(assistant["message"]["id"], "msg_hello");
    assert_eq!(assistant["session_id"], session_id);
    assert_eq!(
        assistant["message"]["content"],
        json!([{ "type": "text", "text": "Hello, Steady!" }])
    );

    let result1 = frames
        .iter()
        .find(|f| f["type"] == "result" && f["uuid"] == "00000000-0000-4000-8000-000000000103")
        .expect("turn 1 result");
    assert_eq!(result1["subtype"], "success");
    assert_eq!(result1["is_error"], false);
    assert_eq!(result1["terminal_reason"], "completed");
    assert_eq!(result1["result"], "Hello, Steady!");
    assert_eq!(result1["session_id"], session_id);

    // Turn 2: failed result
    let result2 = frames
        .iter()
        .find(|f| f["type"] == "result" && f["uuid"] == "00000000-0000-4000-8000-000000000202")
        .expect("turn 2 failed result");
    assert_eq!(result2["subtype"], "error_during_execution");
    assert_eq!(result2["is_error"], true);
    assert_eq!(
        result2["errors"],
        json!(["API Error: 500 upstream overloaded"])
    );

    // Verify durable stdin log recorded initialize and both user prompts in exact order.
    let logged = stead_fake_harness::read_stdin_log(&stdin_log).expect("read stdin log");
    assert_eq!(logged.len(), 3);
    assert_eq!(logged[0].control_subtype.as_deref(), Some("initialize"));
    assert_eq!(logged[1].prompt_text.as_deref(), Some("Say hello steady"));
    assert_eq!(logged[2].prompt_text.as_deref(), Some("Trigger failure"));
}

#[test]
fn streams_thinking_tool_use_tool_progress_tool_result_raw_json_and_stderr_in_one_turn() {
    let scenario_json = serde_json::to_string(&json!({
        "turns": [
            {
                "user_uuid": "00000000-0000-4000-8000-000000000301",
                "actions": [
                    {
                        "type": "thinking",
                        "message_id": "msg_step_1",
                        "uuid": "00000000-0000-4000-8000-000000000302",
                        "chunks": ["Checking ", "workspace..."],
                        "signature": "sig_abc"
                    },
                    {
                        "type": "text",
                        "message_id": "msg_step_1",
                        "uuid": "00000000-0000-4000-8000-000000000303",
                        "chunks": ["I will run ls."]
                    },
                    {
                        "type": "tool_use",
                        "message_id": "msg_step_1",
                        "uuid": "00000000-0000-4000-8000-000000000304",
                        "tool_use_id": "toolu_ls_1",
                        "name": "Bash",
                        "input": { "command": "ls -1" },
                        "input_chunks": ["{\"command\":", "\"ls -1\"}"]
                    },
                    {
                        "type": "tool_progress",
                        "tool_use_id": "toolu_ls_1",
                        "tool_name": "Bash",
                        "chunks": ["Cargo.toml\n", "crates\n"]
                    },
                    {
                        "type": "stderr",
                        "text": "tool debug note\n"
                    },
                    {
                        "type": "tool_result",
                        "uuid": "00000000-0000-4000-8000-000000000305",
                        "tool_use_id": "toolu_ls_1",
                        "content": "Cargo.toml\ncrates",
                        "is_error": false,
                        "stdout": "Cargo.toml\ncrates",
                        "stderr": ""
                    },
                    {
                        "type": "raw_json",
                        "value": {
                            "type": "system",
                            "subtype": "future_vendor_event",
                            "detail": 42
                        }
                    },
                    {
                        "type": "text",
                        "message_id": "msg_step_2",
                        "uuid": "00000000-0000-4000-8000-000000000306",
                        "chunks": ["Found Cargo.toml and crates."]
                    }
                ],
                "result": {
                    "outcome": "completed",
                    "uuid": "00000000-0000-4000-8000-000000000307"
                }
            }
        ]
    }))
    .unwrap();

    let session_id = "33333333-3333-4333-8333-333333333333";
    let mut child = Command::new(bin())
        .args([
            "-p",
            "--output-format",
            "stream-json",
            "--input-format",
            "stream-json",
            "--include-partial-messages",
            "--replay-user-messages",
            "--session-id",
            session_id,
            "--scenario-json",
            &scenario_json,
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn stead-fake-harness");

    {
        let mut stdin = child.stdin.take().unwrap();
        writeln!(
            stdin,
            "{}",
            json!({
                "type": "user",
                "message": { "role": "user", "content": "Inspect files" },
                "session_id": session_id
            })
        )
        .unwrap();
    }

    let output = child.wait_with_output().unwrap();
    assert!(output.status.success());
    assert_eq!(
        String::from_utf8(output.stderr).unwrap(),
        "tool debug note\n"
    );

    let frames: Vec<Value> = String::from_utf8(output.stdout)
        .unwrap()
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();

    // Verify thinking deltas and assistant thinking snapshot at index 0 of msg_step_1
    let thinking_deltas: Vec<&str> = frames
        .iter()
        .filter(|f| {
            f["type"] == "stream_event"
                && f["api_message_id"] == "msg_step_1"
                && f["event"]["type"] == "content_block_delta"
                && f["event"]["index"] == 0
                && f["event"]["delta"]["type"] == "thinking_delta"
        })
        .map(|f| f["event"]["delta"]["thinking"].as_str().unwrap())
        .collect();
    assert_eq!(thinking_deltas, ["Checking ", "workspace..."]);

    let thinking_assistant = frames
        .iter()
        .find(|f| f["type"] == "assistant" && f["uuid"] == "00000000-0000-4000-8000-000000000302")
        .expect("thinking assistant snapshot");
    assert_eq!(
        thinking_assistant["message"]["content"],
        json!([{
            "type": "thinking",
            "thinking": "Checking workspace...",
            "signature": "sig_abc"
        }])
    );

    // Verify tool_use at index 2 of msg_step_1 with input_json_delta fragments and assistant snapshot
    let input_json_deltas: Vec<&str> = frames
        .iter()
        .filter(|f| {
            f["type"] == "stream_event"
                && f["api_message_id"] == "msg_step_1"
                && f["event"]["type"] == "content_block_delta"
                && f["event"]["index"] == 2
                && f["event"]["delta"]["type"] == "input_json_delta"
        })
        .map(|f| f["event"]["delta"]["partial_json"].as_str().unwrap())
        .collect();
    assert_eq!(input_json_deltas, ["{\"command\":", "\"ls -1\"}"]);

    let tool_use_assistant = frames
        .iter()
        .find(|f| f["type"] == "assistant" && f["uuid"] == "00000000-0000-4000-8000-000000000304")
        .expect("tool_use assistant snapshot");
    assert_eq!(
        tool_use_assistant["message"]["content"],
        json!([{
            "type": "tool_use",
            "id": "toolu_ls_1",
            "name": "Bash",
            "input": { "command": "ls -1" }
        }])
    );

    // msg_step_1 must close with stop_reason == "tool_use" before tool_progress / tool_result
    let msg1_delta_pos = frames
        .iter()
        .position(|f| {
            f["type"] == "stream_event"
                && f["api_message_id"] == "msg_step_1"
                && f["event"]["type"] == "message_delta"
                && f["event"]["delta"]["stop_reason"] == "tool_use"
        })
        .expect("msg_step_1 closed with stop_reason tool_use");

    let progress_positions: Vec<usize> = frames
        .iter()
        .enumerate()
        .filter(|(_, f)| f["type"] == "tool_progress" && f["tool_use_id"] == "toolu_ls_1")
        .map(|(idx, _)| idx)
        .collect();
    assert_eq!(progress_positions.len(), 2);
    assert!(msg1_delta_pos < progress_positions[0]);
    assert_eq!(frames[progress_positions[0]]["output"], "Cargo.toml\n");
    assert_eq!(frames[progress_positions[1]]["output"], "crates\n");

    // Verify tool_result user frame with claude_uuid anchor
    let tool_result_pos = frames
        .iter()
        .position(|f| f["type"] == "user" && f["uuid"] == "00000000-0000-4000-8000-000000000305")
        .expect("tool_result user frame");
    assert!(progress_positions[1] < tool_result_pos);
    let tool_result = &frames[tool_result_pos];
    assert_eq!(
        tool_result["message"]["content"],
        json!([{
            "type": "tool_result",
            "tool_use_id": "toolu_ls_1",
            "content": "Cargo.toml\ncrates",
            "is_error": false
        }])
    );
    assert_eq!(
        tool_result["tool_use_result"]["stdout"],
        "Cargo.toml\ncrates"
    );

    // Verify injected raw_json frame
    assert!(frames.iter().any(|f| f["type"] == "system"
        && f["subtype"] == "future_vendor_event"
        && f["detail"] == 42));

    // Verify final result auto-fills from the last assistant text block
    let final_result = frames
        .iter()
        .find(|f| f["type"] == "result" && f["uuid"] == "00000000-0000-4000-8000-000000000307")
        .expect("final result");
    assert_eq!(final_result["result"], "Found Cargo.toml and crates.");
}

#[test]
fn executes_timed_delays_and_high_volume_multi_chunk_bursts_without_loss_or_reordering() {
    let chunk_payload = "x".repeat(512);
    let text_chunk_count = 300_usize; // > 150 KiB payload (>2x 64 KiB Linux pipe buffer)
    let tool_chunk_count = 64_usize;

    let scenario_json = serde_json::to_string(&json!({
        "turns": [
            {
                "actions": [
                    {
                        "type": "delay",
                        "ms": 60
                    },
                    {
                        "type": "tool_use",
                        "message_id": "msg_burst_tool",
                        "tool_use_id": "toolu_burst",
                        "name": "Bash",
                        "input": { "command": "seq 64" }
                    },
                    {
                        "type": "tool_output_burst",
                        "tool_use_id": "toolu_burst",
                        "tool_name": "Bash",
                        "chunk_count": tool_chunk_count,
                        "chunk_text": "line-",
                        "indexed": true,
                        "chunk_delay_ms": 0
                    },
                    {
                        "type": "tool_result",
                        "tool_use_id": "toolu_burst",
                        "content": "done",
                        "is_error": false
                    },
                    {
                        "type": "text_burst",
                        "message_id": "msg_burst_text",
                        "uuid": "00000000-0000-4000-8000-000000000410",
                        "chunk_count": text_chunk_count,
                        "chunk_text": format!("{chunk_payload}:"),
                        "indexed": true,
                        "chunk_delay_ms": 0
                    }
                ]
            }
        ]
    }))
    .unwrap();

    let session_id = "44444444-4444-4444-8444-444444444444";
    let mut child = Command::new(bin())
        .args([
            "-p",
            "--output-format",
            "stream-json",
            "--input-format",
            "stream-json",
            "--include-partial-messages",
            "--replay-user-messages",
            "--session-id",
            session_id,
            "--scenario-json",
            &scenario_json,
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn stead-fake-harness");

    let start = Instant::now();
    {
        let mut stdin = child.stdin.take().unwrap();
        writeln!(
            stdin,
            "{}",
            json!({
                "type": "user",
                "message": { "role": "user", "content": "Stream burst" },
                "session_id": session_id
            })
        )
        .unwrap();
    }

    // Drain stdout continuously on the reader side (mirroring `steady hold` draining pipes
    // while Steady is disconnected) so >150 KiB bursts never stall on OS pipe backpressure.
    let stdout = BufReader::new(child.stdout.take().unwrap());
    let frames: Vec<Value> = stdout
        .lines()
        .map(|l| serde_json::from_str(&l.unwrap()).unwrap())
        .collect();
    let elapsed = start.elapsed();
    assert!(child.wait().unwrap().success());
    assert!(
        elapsed >= Duration::from_millis(50),
        "expected >=50ms for 60ms scripted delay, got {elapsed:?}"
    );

    // Verify all 64 indexed tool_progress burst chunks arrived in exact order
    let tool_outputs: Vec<&str> = frames
        .iter()
        .filter(|f| f["type"] == "tool_progress" && f["tool_use_id"] == "toolu_burst")
        .map(|f| f["output"].as_str().unwrap())
        .collect();
    assert_eq!(tool_outputs.len(), tool_chunk_count);
    for (idx, actual) in tool_outputs.iter().enumerate() {
        assert_eq!(*actual, format!("line-{idx}"));
    }

    // Verify all 300 indexed text_delta burst chunks arrived in exact order and folded cleanly
    let text_deltas: Vec<&str> = frames
        .iter()
        .filter(|f| {
            f["type"] == "stream_event"
                && f["api_message_id"] == "msg_burst_text"
                && f["event"]["type"] == "content_block_delta"
                && f["event"]["delta"]["type"] == "text_delta"
        })
        .map(|f| f["event"]["delta"]["text"].as_str().unwrap())
        .collect();
    assert_eq!(text_deltas.len(), text_chunk_count);
    let mut expected_full = String::new();
    for (idx, actual) in text_deltas.iter().enumerate() {
        let expected_chunk = format!("{chunk_payload}:{idx}");
        assert_eq!(*actual, expected_chunk);
        expected_full.push_str(&expected_chunk);
    }

    let burst_assistant = frames
        .iter()
        .find(|f| f["type"] == "assistant" && f["uuid"] == "00000000-0000-4000-8000-000000000410")
        .expect("assistant burst snapshot");
    assert_eq!(
        burst_assistant["message"]["content"][0]["text"],
        expected_full
    );
}

#[test]
fn mid_turn_interrupt_aborts_active_stream_immediately_and_allows_subsequent_turn() {
    let scenario_json = serde_json::to_string(&json!({
        "turns": [
            {
                "actions": [
                    {
                        "type": "text_burst",
                        "message_id": "msg_interrupted",
                        "uuid": "00000000-0000-4000-8000-000000000501",
                        "chunk_count": 200,
                        "chunk_text": "chunk-",
                        "indexed": true,
                        "chunk_delay_ms": 30
                    },
                    {
                        "type": "text",
                        "message_id": "msg_never_reached",
                        "chunks": ["should never run"]
                    }
                ]
            },
            {
                "actions": [
                    {
                        "type": "text",
                        "message_id": "msg_followup",
                        "chunks": ["Recovered cleanly"]
                    }
                ]
            }
        ]
    }))
    .unwrap();

    let session_id = "55555555-5555-4555-8555-555555555555";
    let mut child = Command::new(bin())
        .args([
            "-p",
            "--output-format",
            "stream-json",
            "--input-format",
            "stream-json",
            "--include-partial-messages",
            "--replay-user-messages",
            "--session-id",
            session_id,
            "--scenario-json",
            &scenario_json,
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn stead-fake-harness");

    let mut stdin = child.stdin.take().unwrap();
    let mut stdout = BufReader::new(child.stdout.take().unwrap());

    // Start Turn 1 (which would take 200 * 30ms = 6s without an interrupt).
    let turn1_start = Instant::now();
    writeln!(
        stdin,
        "{}",
        json!({
            "type": "user",
            "message": { "role": "user", "content": "Start long stream" },
            "session_id": session_id
        })
    )
    .unwrap();
    stdin.flush().unwrap();

    // Read until at least 2 text_delta chunks arrive, proving the burst is mid-stream.
    let mut turn1_frames = Vec::new();
    let mut seen_deltas = 0;
    loop {
        let mut line = String::new();
        assert!(stdout.read_line(&mut line).unwrap() > 0);
        let frame: Value = serde_json::from_str(&line).unwrap();
        if frame["type"] == "stream_event"
            && frame["event"]["type"] == "content_block_delta"
            && frame["event"]["delta"]["type"] == "text_delta"
        {
            seen_deltas += 1;
        }
        turn1_frames.push(frame);
        if seen_deltas >= 2 {
            break;
        }
    }

    // Send mid-Turn interrupt while the burst is sleeping between chunks.
    writeln!(
        stdin,
        "{}",
        json!({
            "type": "control_request",
            "request_id": "req_int_mid",
            "request": { "subtype": "interrupt" }
        })
    )
    .unwrap();
    stdin.flush().unwrap();

    // Drain until Turn 1's interrupted `result` arrives.
    loop {
        let mut line = String::new();
        assert!(stdout.read_line(&mut line).unwrap() > 0);
        let frame: Value = serde_json::from_str(&line).unwrap();
        let is_result = frame["type"] == "result";
        turn1_frames.push(frame);
        if is_result {
            break;
        }
    }
    let turn1_elapsed = turn1_start.elapsed();
    assert!(
        turn1_elapsed < Duration::from_secs(2),
        "mid-Turn interrupt must abort immediately without waiting 6s, took {turn1_elapsed:?}"
    );

    // Assert interrupt control_response, aborted assistant snapshot, and aborted_streaming result
    assert!(turn1_frames.iter().any(|f| {
        f["type"] == "control_response"
            && f["response"]["subtype"] == "success"
            && f["response"]["request_id"] == "req_int_mid"
            && f["response"]["response"]["still_queued"] == json!([])
    }));

    let aborted_assistant = turn1_frames
        .iter()
        .find(|f| f["type"] == "assistant" && f["message"]["id"] == "msg_interrupted")
        .expect("aborted assistant snapshot");
    assert_eq!(aborted_assistant["aborted"], true);
    assert_eq!(
        aborted_assistant["uuid"],
        "00000000-0000-4000-8000-000000000501"
    );

    assert!(
        !turn1_frames
            .iter()
            .any(|f| f["api_message_id"] == "msg_never_reached"),
        "actions after mid-Turn interrupt must not execute"
    );

    let turn1_result = turn1_frames.last().unwrap();
    assert_eq!(turn1_result["type"], "result");
    assert_eq!(turn1_result["subtype"], "error_during_execution");
    assert_eq!(turn1_result["is_error"], true);
    assert_eq!(turn1_result["terminal_reason"], "aborted_streaming");

    // Send an idle interrupt between Turns and verify immediate control_response.
    writeln!(
        stdin,
        "{}",
        json!({
            "type": "control_request",
            "request_id": "req_int_idle",
            "request": { "subtype": "interrupt" }
        })
    )
    .unwrap();
    stdin.flush().unwrap();

    let mut idle_line = String::new();
    stdout.read_line(&mut idle_line).unwrap();
    let idle_resp: Value = serde_json::from_str(&idle_line).unwrap();
    assert_eq!(idle_resp["type"], "control_response");
    assert_eq!(idle_resp["response"]["request_id"], "req_int_idle");

    // Send Turn 2 on the same live process and verify clean completion.
    writeln!(
        stdin,
        "{}",
        json!({
            "type": "user",
            "message": { "role": "user", "content": "Continue work" },
            "session_id": session_id
        })
    )
    .unwrap();
    drop(stdin);

    let turn2_frames: Vec<Value> = stdout
        .lines()
        .map(|l| serde_json::from_str(&l.unwrap()).unwrap())
        .collect();
    assert!(child.wait().unwrap().success());

    let turn2_result = turn2_frames
        .iter()
        .find(|f| f["type"] == "result")
        .expect("turn 2 result");
    assert_eq!(turn2_result["subtype"], "success");
    assert_eq!(turn2_result["is_error"], false);
    assert_eq!(turn2_result["result"], "Recovered cleanly");
}

#[test]
fn supports_controlled_exit_codes_mid_turn_on_interrupt_and_exit_after_turns() {
    // 1. Mid-Turn controlled exit status before `result` while stdin stays open.
    let crash_json = serde_json::to_string(&json!({
        "turns": [
            {
                "actions": [
                    {
                        "type": "text",
                        "message_id": "msg_partial",
                        "chunks": ["before crash"]
                    },
                    {
                        "type": "stderr",
                        "text": "simulated crash\n"
                    },
                    {
                        "type": "exit",
                        "code": 42
                    },
                    {
                        "type": "text",
                        "message_id": "msg_after",
                        "chunks": ["unreachable"]
                    }
                ]
            }
        ]
    }))
    .unwrap();

    let mut child = Command::new(bin())
        .args(["--scenario-json", &crash_json])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();

    let mut stdin = child.stdin.take().unwrap();
    writeln!(
        stdin,
        "{}",
        json!({
            "type": "user",
            "message": { "role": "user", "content": "Crash mid-turn" }
        })
    )
    .unwrap();
    stdin.flush().unwrap();

    // Note: keep `stdin` open to prove `Action::Exit` terminates without waiting for stdin EOF.
    let stdout = BufReader::new(child.stdout.take().unwrap());
    let frames: Vec<Value> = stdout
        .lines()
        .map(|l| serde_json::from_str(&l.unwrap()).unwrap())
        .collect();
    let status = child.wait().unwrap();
    drop(stdin);

    assert_eq!(status.code(), Some(42));
    assert!(
        !frames.iter().any(|f| f["type"] == "result"),
        "mid-Turn exit before result must not emit a result frame"
    );

    // 2. `wait_for_interrupt` + `on_interrupt` controlled exit code (130).
    let int_exit_json = serde_json::to_string(&json!({
        "turns": [
            {
                "actions": [
                    {
                        "type": "text",
                        "message_id": "msg_ready",
                        "chunks": ["ready"]
                    },
                    {
                        "type": "wait_for_interrupt",
                        "timeout_ms": 5000
                    }
                ],
                "on_interrupt": [
                    {
                        "type": "exit",
                        "code": 130
                    }
                ]
            }
        ]
    }))
    .unwrap();

    let mut int_child = Command::new(bin())
        .args(["--scenario-json", &int_exit_json])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();

    let mut int_stdin = int_child.stdin.take().unwrap();
    let mut int_stdout = BufReader::new(int_child.stdout.take().unwrap());

    writeln!(
        int_stdin,
        "{}",
        json!({
            "type": "user",
            "message": { "role": "user", "content": "Wait for interrupt" }
        })
    )
    .unwrap();
    int_stdin.flush().unwrap();

    // Wait until the assistant block finishes so we know `wait_for_interrupt` is armed.
    loop {
        let mut line = String::new();
        assert!(int_stdout.read_line(&mut line).unwrap() > 0);
        let frame: Value = serde_json::from_str(&line).unwrap();
        if frame["type"] == "assistant" {
            break;
        }
    }

    writeln!(
        int_stdin,
        "{}",
        json!({
            "type": "control_request",
            "request_id": "req_int_exit",
            "request": { "subtype": "interrupt" }
        })
    )
    .unwrap();
    int_stdin.flush().unwrap();

    assert_eq!(int_child.wait().unwrap().code(), Some(130));
    drop(int_stdin);

    // 3. `exit_after_turns: true` with `exit_code: 7` exits after the final Turn without stdin EOF.
    let after_turns_json = serde_json::to_string(&json!({
        "exit_after_turns": true,
        "exit_code": 7,
        "turns": [
            {
                "actions": [
                    {
                        "type": "text",
                        "chunks": ["one and done"]
                    }
                ]
            }
        ]
    }))
    .unwrap();

    let mut done_child = Command::new(bin())
        .args(["--scenario-json", &after_turns_json])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();

    let mut done_stdin = done_child.stdin.take().unwrap();
    writeln!(
        done_stdin,
        "{}",
        json!({
            "type": "user",
            "message": { "role": "user", "content": "Finish" }
        })
    )
    .unwrap();
    done_stdin.flush().unwrap();

    assert_eq!(done_child.wait().unwrap().code(), Some(7));
    drop(done_stdin);
}

#[test]
fn runs_as_drop_in_claude_binary_with_stead_home_config_and_validates_cli_flags() {
    let dir = TempDir::new("drop-in-claude");
    let stead_home = dir.path().join("stead-home");
    std::fs::create_dir_all(&stead_home).unwrap();
    std::fs::write(
        stead_home.join("fake-harness.json"),
        serde_json::to_vec(&json!({
            "turns": [
                {
                    "actions": [
                        {
                            "type": "text",
                            "chunks": ["from STEAD_HOME config"]
                        }
                    ]
                }
            ]
        }))
        .unwrap(),
    )
    .unwrap();

    let session_id = "66666666-6666-4666-8666-666666666666";

    // Run with full real `claude -p` headless flags (without `--replay-user-messages`)
    // and verify user replay is omitted when `--replay-user-messages` is absent in `-p` mode.
    let mut child = Command::new(bin())
        .args([
            "-p",
            "--output-format",
            "stream-json",
            "--input-format",
            "stream-json",
            "--verbose",
            "--include-partial-messages",
            "--dangerously-skip-permissions",
            "--allow-dangerously-skip-permissions",
            "--permission-mode",
            "bypassPermissions",
            "--bare",
            "--no-session-persistence",
            "--strict-mcp-config",
            "--model",
            "claude-sonnet-4-6",
            "--effort",
            "high",
            "--session-id",
            session_id,
        ])
        .env("STEAD_HOME", &stead_home)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();

    {
        let mut stdin = child.stdin.take().unwrap();
        writeln!(
            stdin,
            "{}",
            json!({
                "type": "user",
                "message": { "role": "user", "content": "Hello drop-in" },
                "session_id": session_id
            })
        )
        .unwrap();
    }

    let out = child.wait_with_output().unwrap();
    assert!(out.status.success());
    let frames: Vec<Value> = String::from_utf8(out.stdout)
        .unwrap()
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    assert!(
        !frames
            .iter()
            .any(|f| f["type"] == "user" && f["isReplay"] == true),
        "user replay must not be emitted in `-p` mode when `--replay-user-messages` is omitted"
    );
    assert!(
        frames
            .iter()
            .any(|f| f["type"] == "result" && f["result"] == "from STEAD_HOME config")
    );

    // Conflicting `--session-id` and `--resume` without `--fork-session` exits with code 2.
    let bad = Command::new(bin())
        .args([
            "--session-id",
            "11111111-1111-4111-8111-111111111111",
            "--resume",
            "22222222-2222-4222-8222-222222222222",
        ])
        .output()
        .unwrap();
    assert_eq!(bad.status.code(), Some(2));
}

#[test]
fn library_builders_round_trip_and_cover_on_start_non_partial_and_prompt_mismatch() {
    use std::collections::BTreeMap;
    use std::io::Cursor;
    use stead_fake_harness::{Action, CliOptions, Scenario, TurnSpec, run};

    // 1. In-process `run` with `include_partial_messages = Some(false)` omits `stream_event`
    // while keeping `assistant` snapshots and `claude_uuid` anchors.
    let mut scenario = Scenario::claude().with_turn(
        TurnSpec::new()
            .expecting_prompt("ping")
            .with_user_uuid("00000000-0000-4000-8000-000000000701")
            .with_action(Action::text(["pong"])),
    );
    scenario.include_partial_messages = Some(false);

    let input = format!(
        "{}\n",
        json!({
            "type": "user",
            "message": { "role": "user", "content": "ping now" }
        })
    );
    let mut stdout = Vec::new();
    let mut stderr = Vec::new();
    let code = run(
        &CliOptions::default(),
        &scenario,
        &BTreeMap::new(),
        Cursor::new(input.into_bytes()),
        &mut stdout,
        &mut stderr,
    )
    .unwrap();
    assert_eq!(code, 0);

    let frames: Vec<Value> = String::from_utf8(stdout)
        .unwrap()
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    assert!(!frames.iter().any(|f| f["type"] == "stream_event"));
    assert!(
        frames
            .iter()
            .any(|f| f["type"] == "assistant" && f["message"]["content"][0]["text"] == "pong")
    );

    // 2. Prompt mismatch returns `RunError::PromptMismatch` (and exits 1 from the binary).
    let dir = TempDir::new("builder-file");
    let path = dir.path().join("built.json");
    scenario.write_to_file(&path).unwrap();

    let mut mismatch_child = Command::new(bin())
        .arg("--scenario")
        .arg(&path)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    {
        let mut s = mismatch_child.stdin.take().unwrap();
        writeln!(
            s,
            "{}",
            json!({
                "type": "user",
                "message": { "role": "user", "content": "wrong message" }
            })
        )
        .unwrap();
    }
    let mismatch_out = mismatch_child.wait_with_output().unwrap();
    assert_eq!(mismatch_out.status.code(), Some(1));
    assert!(
        String::from_utf8_lossy(&mismatch_out.stderr).contains("expected prompt containing"),
        "stderr should report prompt mismatch: {}",
        String::from_utf8_lossy(&mismatch_out.stderr)
    );

    // 3. `on_start` controlled startup failure exits immediately without stdin input.
    let mut boot_fail = Scenario::claude();
    boot_fail.on_start = vec![
        Action::Stderr {
            text: "boot failure\n".to_owned(),
        },
        Action::Exit { code: 19 },
    ];
    let boot_path = dir.path().join("boot.json");
    boot_fail.write_to_file(&boot_path).unwrap();

    let boot_out = Command::new(bin())
        .arg("--scenario")
        .arg(&boot_path)
        .output()
        .unwrap();
    assert_eq!(boot_out.status.code(), Some(19));
    assert_eq!(
        String::from_utf8(boot_out.stderr).unwrap(),
        "boot failure\n"
    );
}
