//! Integration tests for `stead-fake-harness`'s scripted Claude M1 stream-json wire.

mod support;

use std::collections::BTreeMap;
use std::io::{BufRead, BufReader, Cursor, Write};
use std::process::{Command, Stdio};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

use serde_json::{Value, json};
use stead_fake_harness::{
    Action, CliOptions, ModelOptionSpec, Scenario, TurnSpec, read_stdin_log, run,
};
use support::{TempDir, bin, read_ndjson_frames, read_until, spawn_claude_m1, spawn_piped};

#[test]
fn initialize_handshake_honors_scenario_file_and_session_id_flag() {
    let dir = TempDir::new("init-new");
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
        frame["response"]["response"]["session_id"],
        "11111111-1111-4111-8111-111111111111"
    );
    assert_eq!(frame["response"]["response"]["resumed"], false);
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
    assert!(child.wait().unwrap().success());
}

#[test]
fn a_changed_setting_is_the_one_in_force() {
    let dir = TempDir::new("settings");
    let scenario_path = dir.path().join("scenario.json");
    Scenario::claude().write_to_file(&scenario_path).unwrap();
    let mut child = Command::new(bin())
        .args(["-p", "--scenario"])
        .arg(&scenario_path)
        .env_remove("ANTHROPIC_MODEL")
        .env_remove("CLAUDE_CONFIG_DIR")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .expect("spawn stead-fake-harness");
    let mut stdin = child.stdin.take().unwrap();
    let mut stdout = BufReader::new(child.stdout.take().unwrap());
    let mut answer = |request: Value| {
        let request = json!({"type": "control_request", "request_id": "r", "request": request});
        writeln!(stdin, "{request}").unwrap();
        let mut line = String::new();
        stdout.read_line(&mut line).unwrap();
        let mut frame: Value = serde_json::from_str(&line).unwrap();
        assert_eq!(frame["response"]["subtype"], "success");
        frame["response"]["response"].take()
    };
    let applied =
        |model: &str, effort: Value| json!({"applied": {"model": model, "effort": effort}});
    let get = || json!({"subtype": "get_settings"});
    assert_eq!(answer(get()), applied("claude-sonnet-4-6", Value::Null));
    for settings in [json!({"model": "opus"}), json!({"effortLevel": "high"})] {
        answer(json!({"subtype": "apply_flag_settings", "settings": settings}));
    }
    assert_eq!(answer(get()), applied("opus", json!("high")));
    let plan = json!({"subtype": "set_permission_mode", "mode": "plan"});
    assert_eq!(answer(plan), json!({"mode": "plan"}));

    drop(stdin);
    assert!(child.wait().unwrap().success());
}

#[test]
fn each_change_of_model_has_its_own_report_of_the_options() {
    let dir = TempDir::new("model-reports");
    let scenario_path = dir.path().join("scenario.json");
    let scenario = Scenario::claude().with_model_options("", vec![ModelOptionSpec::switch("deep")]);
    scenario.write_to_file(&scenario_path).unwrap();
    let mut child = Command::new(bin())
        .args(["-p", "--scenario"])
        .arg(&scenario_path)
        .env_remove("ANTHROPIC_MODEL")
        .env_remove("CLAUDE_CONFIG_DIR")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .expect("spawn stead-fake-harness");
    let mut stdin = child.stdin.take().unwrap();
    // All changes come before anything asks which settings apply.
    let changes = [
        json!({"autoContinueAtUsageLimit": false}),
        json!({"effortLevel": "high"}),
        json!({"model": "small"}),
        json!({"model": "tiny"}),
    ];
    let apply =
        changes.map(|settings| json!({"subtype": "apply_flag_settings", "settings": settings}));
    let queries = [
        json!({"subtype": "get_settings"}),
        json!({"subtype": "get_settings"}),
        json!({"subtype": "list_models"}),
        json!({"subtype": "get_settings"}),
        json!({"subtype": "list_models"}),
        json!({"subtype": "get_settings"}),
    ];
    for request in apply.into_iter().chain(queries) {
        let request = json!({"type": "control_request", "request_id": "r", "request": request});
        writeln!(stdin, "{request}").unwrap();
    }
    drop(stdin);
    let lines = BufReader::new(child.stdout.take().unwrap()).lines();
    let told = lines.filter_map(|line| {
        let message: Value = serde_json::from_str(&line.unwrap()).unwrap();
        let is_answer = message.pointer("/response/response/applied").is_some();
        let is_models = message.pointer("/response/response/models").is_some();
        let is_report = message["type"] == "stead_model_options";
        is_answer
            .then_some("settings")
            .or(is_models.then_some("models"))
            .or(is_report.then_some("options"))
    });
    let told: Vec<_> = told.collect();
    assert_eq!(
        told,
        [
            "settings", "settings", "models", "options", "settings", "models", "options",
            "settings"
        ]
    );
    assert!(child.wait().unwrap().success());
}

#[test]
fn initialize_handshake_honors_resume_flag_and_env_scenario_config() {
    let dir = TempDir::new("init-resume");
    let scenario_path = dir.path().join("scenario.json");
    Scenario::claude().write_to_file(&scenario_path).unwrap();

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

    let mut stdin = resumed.stdin.take().unwrap();
    let mut stdout = BufReader::new(resumed.stdout.take().unwrap());

    writeln!(
        stdin,
        "{}",
        json!({
            "type": "control_request",
            "request_id": "req_init_resume",
            "request": { "subtype": "initialize" }
        })
    )
    .unwrap();
    stdin.flush().unwrap();

    let mut line = String::new();
    stdout.read_line(&mut line).unwrap();
    let frame: Value = serde_json::from_str(&line).expect("valid JSON line on stdout");
    assert_eq!(frame["type"], "control_response");
    assert_eq!(frame["response"]["request_id"], "req_init_resume");
    assert_eq!(
        frame["response"]["response"]["session_id"],
        "22222222-2222-4222-8222-222222222222"
    );
    assert_eq!(frame["response"]["response"]["resumed"], true);

    drop(stdin);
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
    let mut child = spawn_claude_m1(session_id, &["--scenario-json", &scenario_json]);

    {
        let mut stdin = child.stdin.take().unwrap();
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
    }

    let frames = read_ndjson_frames(child.stdout.take().unwrap());
    assert!(child.wait().unwrap().success());

    assert_eq!(frames[0]["type"], "control_response");
    assert_eq!(frames[0]["response"]["request_id"], "req_1");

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

    let logged = read_stdin_log(&stdin_log).expect("read stdin log");
    assert_eq!(logged.len(), 3);
    assert_eq!(logged[0].control_subtype.as_deref(), Some("initialize"));
    assert_eq!(logged[1].prompt_text.as_deref(), Some("Say hello steady"));
    assert_eq!(logged[2].prompt_text.as_deref(), Some("Trigger failure"));
}

#[test]
fn streams_thinking_tool_use_tool_result_raw_json_and_stderr_in_one_turn() {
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
    let mut child = spawn_claude_m1(session_id, &["--scenario-json", &scenario_json]);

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

    let frames = read_ndjson_frames(Cursor::new(output.stdout));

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

    let msg1_delta_pos = frames
        .iter()
        .position(|f| {
            f["type"] == "stream_event"
                && f["api_message_id"] == "msg_step_1"
                && f["event"]["type"] == "message_delta"
                && f["event"]["delta"]["stop_reason"] == "tool_use"
        })
        .expect("msg_step_1 closed with stop_reason tool_use");

    let tool_result_pos = frames
        .iter()
        .position(|f| f["type"] == "user" && f["uuid"] == "00000000-0000-4000-8000-000000000305")
        .expect("tool_result user frame");
    assert!(msg1_delta_pos < tool_result_pos);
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

    assert!(frames.iter().any(|f| {
        f["type"] == "system" && f["subtype"] == "future_vendor_event" && f["detail"] == 42
    }));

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

    let scenario_json = serde_json::to_string(&json!({
        "turns": [
            {
                "actions": [
                    {
                        "type": "delay",
                        "ms": 60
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
    let mut child = spawn_claude_m1(session_id, &["--scenario-json", &scenario_json]);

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

    let frames = read_ndjson_frames(child.stdout.take().unwrap());
    let elapsed = start.elapsed();
    assert!(child.wait().unwrap().success());
    assert!(
        elapsed >= Duration::from_millis(50),
        "expected >=50ms for 60ms scripted delay, got {elapsed:?}"
    );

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
fn a_held_burst_waits_inside_its_block_until_the_file_exists_even_after_stdin_closes() {
    let dir = TempDir::new("held-burst");
    let release = dir.path().join("release");
    let scenario_json = serde_json::to_string(&json!({
        "turns": [{
            "actions": [{
                "type": "text_burst",
                "chunk_count": 4,
                "chunk_text": "chunk-",
                "indexed": true,
                "hold": { "before_chunk": 2, "until_exists": release }
            }]
        }]
    }))
    .unwrap();

    let session_id = "66666666-6666-4666-8666-666666666666";
    let mut child = spawn_claude_m1(session_id, &["--scenario-json", &scenario_json]);
    let mut stdin = child.stdin.take().unwrap();
    let stdout = BufReader::new(child.stdout.take().unwrap());
    let (sender, frames) = mpsc::channel();
    thread::spawn(move || {
        for line in stdout.lines() {
            let frame: Value = serde_json::from_str(&line.unwrap()).unwrap();
            if sender.send(frame).is_err() {
                return;
            }
        }
    });

    writeln!(
        stdin,
        "{}",
        json!({ "type": "user", "message": { "role": "user", "content": "Count" } })
    )
    .unwrap();
    drop(stdin);

    let mut before = Vec::new();
    while before.iter().filter_map(text_delta).count() < 2 {
        before.push(frames.recv_timeout(Duration::from_secs(25)).unwrap());
    }
    assert_eq!(
        frames.recv_timeout(Duration::from_millis(200)),
        Err(mpsc::RecvTimeoutError::Timeout)
    );

    std::fs::write(&release, "").unwrap();
    let all: Vec<Value> = before.into_iter().chain(frames.iter()).collect();
    assert!(child.wait().unwrap().success());

    let deltas: Vec<&str> = all.iter().filter_map(text_delta).collect();
    assert_eq!(deltas, ["chunk-0", "chunk-1", "chunk-2", "chunk-3"]);
    let blocks = all
        .iter()
        .filter(|frame| frame["event"]["type"] == "content_block_start")
        .count();
    assert_eq!(blocks, 1);
    assert_eq!(all.last().unwrap()["subtype"], "success");
}

/// The text of a `text_delta` stream event.
fn text_delta(frame: &Value) -> Option<&str> {
    (frame["event"]["delta"]["type"] == "text_delta")
        .then(|| frame["event"]["delta"]["text"].as_str())
        .flatten()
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
    let mut child = spawn_claude_m1(session_id, &["--scenario-json", &scenario_json]);

    let mut stdin = child.stdin.take().unwrap();
    let mut stdout = BufReader::new(child.stdout.take().unwrap());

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
            .any(|f| f["api_message_id"] == "msg_never_reached")
    );

    let turn1_result = turn1_frames.last().unwrap();
    assert_eq!(turn1_result["type"], "result");
    assert_eq!(turn1_result["subtype"], "error_during_execution");
    assert_eq!(turn1_result["is_error"], true);
    assert_eq!(turn1_result["terminal_reason"], "aborted_streaming");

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

    let turn2_frames = read_ndjson_frames(stdout);
    assert!(child.wait().unwrap().success());

    let turn2_result = turn2_frames
        .iter()
        .find(|f| f["type"] == "result")
        .expect("turn 2 result");
    assert_eq!(turn2_result["subtype"], "success");
    assert_eq!(turn2_result["result"], "Recovered cleanly");
}

#[test]
fn interrupting_tool_use_mid_stream_omits_incomplete_assistant_tool_use_and_reports_queued_prompts()
{
    let scenario_json = serde_json::to_string(&json!({
        "turns": [
            {
                "actions": [
                    {
                        "type": "tool_use",
                        "message_id": "msg_partial_tool",
                        "tool_use_id": "toolu_partial",
                        "name": "Bash",
                        "input": { "command": "echo complete" },
                        "input_chunks": ["{\"command\":", "\"echo complete\"}"],
                        "chunk_delay_ms": 200
                    }
                ]
            },
            {
                "actions": [
                    {
                        "type": "text",
                        "chunks": ["queued turn ran"]
                    }
                ]
            }
        ]
    }))
    .unwrap();

    let session_id = "56565656-5656-4565-8565-565656565656";
    let mut child = spawn_claude_m1(session_id, &["--scenario-json", &scenario_json]);
    let mut stdin = child.stdin.take().unwrap();
    let mut stdout = BufReader::new(child.stdout.take().unwrap());

    writeln!(
        stdin,
        "{}",
        json!({
            "type": "user",
            "message": { "role": "user", "content": "Start tool stream" },
            "session_id": session_id
        })
    )
    .unwrap();
    stdin.flush().unwrap();

    // Wait for `content_block_start` of the `tool_use` block (before its delayed fragments complete).
    loop {
        let mut line = String::new();
        assert!(stdout.read_line(&mut line).unwrap() > 0);
        let frame: Value = serde_json::from_str(&line).unwrap();
        if frame["type"] == "stream_event" && frame["event"]["type"] == "content_block_start" {
            break;
        }
    }

    // Queue a second user prompt with an explicit uuid, then interrupt with cancel_queued=false.
    writeln!(
        stdin,
        "{}",
        json!({
            "type": "user",
            "uuid": "queued-uuid-1",
            "message": { "role": "user", "content": "Queued next turn" },
            "session_id": session_id
        })
    )
    .unwrap();
    writeln!(
        stdin,
        "{}",
        json!({
            "type": "control_request",
            "request_id": "req_int_tool",
            "request": { "subtype": "interrupt", "cancel_queued": false }
        })
    )
    .unwrap();
    drop(stdin);

    let frames = read_ndjson_frames(stdout);
    assert!(child.wait().unwrap().success());

    assert!(
        !frames
            .iter()
            .any(|f| f["type"] == "assistant" && f["message"]["id"] == "msg_partial_tool"),
        "incomplete tool_use must not emit a completed assistant tool_use snapshot on interrupt"
    );
    assert!(frames.iter().any(|f| {
        f["type"] == "control_response"
            && f["response"]["request_id"] == "req_int_tool"
            && f["response"]["response"]["still_queued"] == json!(["queued-uuid-1"])
    }));
    assert!(
        frames
            .iter()
            .any(|f| f["type"] == "result" && f["result"] == "queued turn ran")
    );
}

#[test]
fn mid_turn_exit_action_terminates_immediately_with_controlled_code_before_result() {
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

    let mut child = spawn_piped(&["--scenario-json", &crash_json]);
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

    let frames = read_ndjson_frames(child.stdout.take().unwrap());
    let status = child.wait().unwrap();
    drop(stdin);

    assert_eq!(status.code(), Some(42));
    assert!(!frames.iter().any(|f| f["type"] == "result"));
}

#[test]
fn wait_for_interrupt_triggers_on_interrupt_exit_and_does_not_hang_on_stdin_eof() {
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
                        "timeout_ms": 10_000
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

    // 1. Receiving `interrupt` runs `on_interrupt` and exits 130.
    let mut int_child = spawn_piped(&["--scenario-json", &int_exit_json]);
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

    // 2. Closing stdin without sending `interrupt` unblocks `wait_for_interrupt` immediately.
    let eof_start = Instant::now();
    let mut eof_child = spawn_piped(&["--scenario-json", &int_exit_json]);
    {
        let mut eof_stdin = eof_child.stdin.take().unwrap();
        writeln!(
            eof_stdin,
            "{}",
            json!({
                "type": "user",
                "message": { "role": "user", "content": "Close stdin immediately" }
            })
        )
        .unwrap();
    }
    assert!(eof_child.wait().unwrap().success());
    assert!(
        eof_start.elapsed() < Duration::from_secs(2),
        "wait_for_interrupt must return immediately once stdin hits EOF"
    );
}

#[test]
fn exit_after_turns_exits_with_configured_code_without_waiting_for_stdin_eof() {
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

    let mut child = spawn_piped(&["--scenario-json", &after_turns_json]);
    let mut stdin = child.stdin.take().unwrap();
    writeln!(
        stdin,
        "{}",
        json!({
            "type": "user",
            "message": { "role": "user", "content": "Finish" }
        })
    )
    .unwrap();
    stdin.flush().unwrap();

    assert_eq!(child.wait().unwrap().code(), Some(7));
    drop(stdin);
}

#[test]
fn runs_as_drop_in_claude_binary_with_stead_home_config_and_rejects_conflicting_session_flags() {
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
    let frames = read_ndjson_frames(Cursor::new(out.stdout));
    assert!(
        !frames
            .iter()
            .any(|f| f["type"] == "user" && f["isReplay"] == true)
    );
    assert!(
        frames
            .iter()
            .any(|f| f["type"] == "result" && f["result"] == "from STEAD_HOME config")
    );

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
fn in_process_runner_supports_non_partial_mode_via_library_builders() {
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

    let frames = read_ndjson_frames(Cursor::new(stdout));
    assert!(!frames.iter().any(|f| f["type"] == "stream_event"));
    assert!(
        frames
            .iter()
            .any(|f| f["type"] == "assistant" && f["message"]["content"][0]["text"] == "pong")
    );
}

#[test]
fn prompt_expectation_mismatch_exits_nonzero_with_diagnostic() {
    let dir = TempDir::new("prompt-mismatch");
    let path = dir.path().join("built.json");
    Scenario::claude()
        .with_turn(TurnSpec::new().expecting_prompt("expected phrase"))
        .write_to_file(&path)
        .unwrap();

    let mut child = Command::new(bin())
        .arg("--scenario")
        .arg(&path)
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
                "message": { "role": "user", "content": "wrong message" }
            })
        )
        .unwrap();
    }
    let out = child.wait_with_output().unwrap();
    assert_eq!(out.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&out.stderr).contains("expected prompt containing"));
}

#[test]
fn on_start_actions_can_fail_startup_with_controlled_exit_code() {
    let dir = TempDir::new("on-start");
    let boot_path = dir.path().join("boot.json");
    let mut boot_fail = Scenario::claude();
    boot_fail.on_start = vec![
        Action::Stderr {
            text: "boot failure\n".to_owned(),
        },
        Action::exit(19),
    ];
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

#[test]
fn claude_approval_and_question_actions_wait_for_control_response_and_handle_interrupt() {
    let dir = TempDir::new("claude-approvals");
    let stdin_log = dir.path().join("stdin.jsonl");
    let scenario_json = serde_json::to_string(&json!({
        "stdin_log": stdin_log,
        "turns": [
            {
                "actions": [
                    {
                        "type": "approval",
                        "request_id": "req_perm_1",
                        "tool_use_id": "toolu_perm_1",
                        "tool_name": "Bash",
                        "title": "Run touch",
                        "decision_reason": "Needs confirmation",
                        "input": { "command": "touch one.txt" },
                        "permission_suggestions": [
                            { "type": "setMode", "mode": "acceptEdits", "destination": "session" }
                        ]
                    },
                    {
                        "type": "question",
                        "request_id": "req_ask_1",
                        "tool_use_id": "toolu_ask_1",
                        "questions": [
                            {
                                "question": "Which color?",
                                "header": "Color",
                                "multiSelect": false,
                                "options": [
                                    { "label": "Red", "description": "Warm" },
                                    { "label": "Blue", "description": "Cool" }
                                ]
                            }
                        ]
                    },
                    {
                        "type": "text",
                        "chunks": ["approved and answered"]
                    }
                ]
            },
            {
                "actions": [
                    {
                        "type": "approval",
                        "request_id": "req_perm_cancel",
                        "tool_use_id": "toolu_perm_2",
                        "tool_name": "Bash",
                        "input": { "command": "rm -rf tmp" }
                    }
                ]
            }
        ]
    }))
    .unwrap();

    let session_id = "77777777-7777-4777-8777-777777777777";
    let mut child = spawn_claude_m1(session_id, &["--scenario-json", &scenario_json]);
    let mut stdin = child.stdin.take().unwrap();
    let mut stdout = BufReader::new(child.stdout.take().unwrap());

    let read_one = |stdout: &mut BufReader<_>, pred: &dyn Fn(&Value) -> bool| -> Value {
        read_until(stdout, pred).pop().unwrap()
    };

    writeln!(
        stdin,
        "{}",
        json!({
            "type": "user",
            "message": { "role": "user", "content": "Do guarded work" }
        })
    )
    .unwrap();
    stdin.flush().unwrap();

    let perm = read_one(&mut stdout, &|f| {
        f["type"] == "control_request" && f["request"]["subtype"] == "can_use_tool"
    });
    assert_eq!(perm["request_id"], "req_perm_1");
    assert_eq!(perm["request"]["tool_name"], "Bash");
    assert_eq!(perm["request"]["tool_use_id"], "toolu_perm_1");
    assert_eq!(perm["request"]["title"], "Run touch");

    // Allow with setMode updatedPermissions -> updates effective permission mode in next init.
    writeln!(
        stdin,
        "{}",
        json!({
            "type": "control_response",
            "response": {
                "subtype": "success",
                "request_id": "req_perm_1",
                "response": {
                    "behavior": "allow",
                    "updatedPermissions": [
                        { "type": "setMode", "mode": "acceptEdits", "destination": "session" }
                    ]
                }
            }
        })
    )
    .unwrap();
    stdin.flush().unwrap();

    let ask = read_one(&mut stdout, &|f| {
        f["type"] == "control_request" && f["request"]["tool_name"] == "AskUserQuestion"
    });
    assert_eq!(ask["request_id"], "req_ask_1");
    assert_eq!(ask["request"]["requires_user_interaction"], true);
    assert_eq!(ask["request"]["input"]["questions"][0]["header"], "Color");

    writeln!(
        stdin,
        "{}",
        json!({
            "type": "control_response",
            "response": {
                "subtype": "success",
                "request_id": "req_ask_1",
                "response": {
                    "behavior": "allow",
                    "updatedInput": { "answers": { "Which color?": "Blue" } }
                }
            }
        })
    )
    .unwrap();
    stdin.flush().unwrap();

    let result1 = read_one(&mut stdout, &|f| f["type"] == "result");
    assert_eq!(result1["result"], "approved and answered");

    // Turn 2: interrupt while approval is open -> emits control_cancel_request and interrupted result.
    writeln!(
        stdin,
        "{}",
        json!({
            "type": "user",
            "message": { "role": "user", "content": "Second turn" }
        })
    )
    .unwrap();
    stdin.flush().unwrap();

    let init2 = read_one(&mut stdout, &|f| {
        f["type"] == "system" && f["subtype"] == "init"
    });
    assert_eq!(init2["permissionMode"], "acceptEdits");

    let _perm2 = read_one(&mut stdout, &|f| f["request_id"] == "req_perm_cancel");
    writeln!(
        stdin,
        "{}",
        json!({
            "type": "control_request",
            "request_id": "req_int_perm",
            "request": { "subtype": "interrupt" }
        })
    )
    .unwrap();
    stdin.flush().unwrap();

    let cancel = read_one(&mut stdout, &|f| f["type"] == "control_cancel_request");
    assert_eq!(cancel["request_id"], "req_perm_cancel");
    let result2 = read_one(&mut stdout, &|f| f["type"] == "result");
    assert_eq!(result2["terminal_reason"], "aborted_streaming");

    drop(stdin);
    assert!(child.wait().unwrap().success());
    let logged = read_stdin_log(&stdin_log).unwrap();
    assert!(
        logged
            .iter()
            .any(|e| e.request_id.as_deref() == Some("req_perm_1"))
    );
}

#[test]
fn claude_steering_emits_command_lifecycle_handles_cancel_async_message_and_consumes_steers() {
    let dir = TempDir::new("claude-steering");
    let release = dir.path().join("release");
    let scenario_json = serde_json::to_string(&json!({
        "turns": [
            {
                "actions": [
                    {
                        "type": "text_burst",
                        "chunk_count": 2,
                        "chunk_text": "part-",
                        "indexed": true,
                        "hold": { "before_chunk": 1, "until_exists": release }
                    },
                    { "type": "consume_steers" },
                    { "type": "text", "chunks": ["done"] }
                ]
            }
        ]
    }))
    .unwrap();

    let session_id = "88888888-8888-4888-8888-888888888888";
    let mut child = spawn_claude_m1(session_id, &["--scenario-json", &scenario_json]);
    let mut stdin = child.stdin.take().unwrap();
    let mut stdout = BufReader::new(child.stdout.take().unwrap());

    writeln!(
        stdin,
        "{}",
        json!({
            "type": "user",
            "uuid": "u-main",
            "message": { "role": "user", "content": "Start" }
        })
    )
    .unwrap();
    stdin.flush().unwrap();

    // Wait until chunk-0 is streamed so we are mid-Turn inside the held burst.
    let mut frames = Vec::new();
    loop {
        let mut line = String::new();
        assert!(stdout.read_line(&mut line).unwrap() > 0);
        let frame: Value = serde_json::from_str(&line).unwrap();
        let hit = text_delta(&frame) == Some("part-0");
        frames.push(frame);
        if hit {
            break;
        }
    }

    // Queue two steers, cancel the second via cancel_async_message, also test cancelling unknown.
    for (uuid, text) in [("u-keep", "keep me"), ("u-drop", "drop me")] {
        writeln!(
            stdin,
            "{}",
            json!({
                "type": "user",
                "uuid": uuid,
                "priority": "next",
                "message": { "role": "user", "content": text }
            })
        )
        .unwrap();
    }
    writeln!(
        stdin,
        "{}",
        json!({
            "type": "control_request",
            "request_id": "req_cancel_drop",
            "request": { "subtype": "cancel_async_message", "message_uuid": "u-drop" }
        })
    )
    .unwrap();
    writeln!(
        stdin,
        "{}",
        json!({
            "type": "control_request",
            "request_id": "req_cancel_missing",
            "request": { "subtype": "cancel_async_message", "message_uuid": "u-unknown" }
        })
    )
    .unwrap();
    stdin.flush().unwrap();

    loop {
        let mut line = String::new();
        assert!(stdout.read_line(&mut line).unwrap() > 0);
        let frame: Value = serde_json::from_str(&line).unwrap();
        let done = frame["type"] == "control_response"
            && frame["response"]["request_id"] == "req_cancel_missing";
        frames.push(frame);
        if done {
            break;
        }
    }

    // Release hold so consume_steers runs mid-Turn.
    std::fs::write(&release, "").unwrap();
    drop(stdin);
    frames.extend(read_ndjson_frames(stdout));
    assert!(child.wait().unwrap().success());

    let lifecycle = |uuid: &str| -> Vec<&str> {
        frames
            .iter()
            .filter(|f| f["type"] == "command_lifecycle" && f["command_uuid"] == uuid)
            .map(|f| f["state"].as_str().unwrap())
            .collect()
    };
    assert_eq!(lifecycle("u-main"), ["started", "completed"]);
    assert_eq!(lifecycle("u-keep"), ["queued", "started", "completed"]);
    assert_eq!(lifecycle("u-drop"), ["queued", "cancelled"]);

    let cancelled_pos = frames
        .iter()
        .position(|f| {
            f["type"] == "command_lifecycle"
                && f["command_uuid"] == "u-drop"
                && f["state"] == "cancelled"
        })
        .expect("cancelled frame");
    let cancel_resp_pos = frames
        .iter()
        .position(|f| {
            f["type"] == "control_response" && f["response"]["request_id"] == "req_cancel_drop"
        })
        .expect("cancel response");
    assert!(cancelled_pos < cancel_resp_pos);
    assert_eq!(
        frames[cancel_resp_pos]["response"]["response"],
        json!({ "cancelled": true, "message_uuid": "u-drop" })
    );
    assert!(frames.iter().any(|f| {
        f["type"] == "control_response"
            && f["response"]["request_id"] == "req_cancel_missing"
            && f["response"]["response"] == json!({ "cancelled": false })
    }));
    assert!(
        frames
            .iter()
            .any(|f| f["type"] == "user" && f["uuid"] == "u-keep" && f["isReplay"] == true)
    );
    assert!(
        !frames
            .iter()
            .any(|f| f["type"] == "user" && f["uuid"] == "u-drop")
    );
}

#[test]
fn claude_subagent_and_turn_usage_actions_emit_scoped_frames_and_accumulate_cost() {
    let scenario_json = serde_json::to_string(&json!({
        "turns": [
            {
                "actions": [
                    {
                        "type": "tool_use",
                        "tool_use_id": "toolu_agent_1",
                        "name": "Agent",
                        "input": { "description": "Count", "prompt": "Count items" }
                    },
                    {
                        "type": "subagent",
                        "task_id": "task_agent_1",
                        "tool_use_id": "toolu_agent_1",
                        "description": "Count",
                        "subagent_type": "general-purpose",
                        "prompt": "Count items",
                        "is_backgrounded": false,
                        "status": "completed",
                        "summary": "49",
                        "summary_is_report": true,
                        "report_message_uuids": ["00000000-0000-4000-8000-000000009001"],
                        "actions": [
                            {
                                "type": "text",
                                "message_id": "msg_sub_1",
                                "uuid": "00000000-0000-4000-8000-000000009001",
                                "chunks": ["49"]
                            }
                        ]
                    },
                    {
                        "type": "turn_usage",
                        "model": "claude-sonnet-4-6",
                        "input_tokens": 120,
                        "cache_read_tokens": 300,
                        "cache_write_tokens": 40,
                        "output_tokens": 55,
                        "cost_usd": 0.125,
                        "context_window": 200000,
                        "context_used": 460
                    },
                    { "type": "text", "chunks": ["Result is 49"] }
                ]
            }
        ]
    }))
    .unwrap();

    let session_id = "99999999-9999-4999-8999-999999999999";
    let mut child = spawn_claude_m1(session_id, &["--scenario-json", &scenario_json]);
    let mut stdin = child.stdin.take().unwrap();
    let mut stdout = BufReader::new(child.stdout.take().unwrap());

    writeln!(
        stdin,
        "{}",
        json!({
            "type": "user",
            "message": { "role": "user", "content": "Delegate" }
        })
    )
    .unwrap();
    stdin.flush().unwrap();

    let mut frames = Vec::new();
    loop {
        let mut line = String::new();
        assert!(stdout.read_line(&mut line).unwrap() > 0);
        let frame: Value = serde_json::from_str(&line).unwrap();
        let is_result = frame["type"] == "result";
        frames.push(frame);
        if is_result {
            break;
        }
    }

    writeln!(
        stdin,
        "{}",
        json!({
            "type": "control_request",
            "request_id": "req_usage",
            "request": { "subtype": "get_usage" }
        })
    )
    .unwrap();
    drop(stdin);
    frames.extend(read_ndjson_frames(stdout));
    assert!(child.wait().unwrap().success());

    assert!(frames.iter().any(|f| {
        f["type"] == "system"
            && f["subtype"] == "task_started"
            && f["task_id"] == "task_agent_1"
            && f["tool_use_id"] == "toolu_agent_1"
            && f["task_type"] == "local_agent"
    }));
    assert!(frames.iter().any(|f| {
        f["type"] == "assistant"
            && f["parent_tool_use_id"] == "toolu_agent_1"
            && f["agent_id"] == "task_agent_1"
            && f["message"]["content"][0]["text"] == "49"
    }));
    assert!(frames.iter().any(|f| {
        f["type"] == "system"
            && f["subtype"] == "task_notification"
            && f["task_id"] == "task_agent_1"
            && f["status"] == "completed"
            && f["summary"] == "49"
            && f["summary_is_report"] == true
    }));

    let result = frames.iter().find(|f| f["type"] == "result").unwrap();
    assert_eq!(result["usage"]["input_tokens"], 120);
    assert_eq!(result["usage"]["cache_read_input_tokens"], 300);
    assert_eq!(result["usage"]["cache_creation_input_tokens"], 40);
    assert_eq!(result["usage"]["output_tokens"], 55);
    assert_eq!(result["total_cost_usd"], 0.125);
    assert_eq!(
        result["modelUsage"]["claude-sonnet-4-6"]["contextWindow"],
        200_000
    );

    let msg_delta = frames
        .iter()
        .rfind(|f| {
            f["type"] == "stream_event"
                && f["parent_tool_use_id"].is_null()
                && f["event"]["type"] == "message_delta"
        })
        .expect("top-level message_delta");
    let delta_usage = &msg_delta["event"]["usage"];
    let delta_sum = delta_usage["input_tokens"].as_u64().unwrap()
        + delta_usage["cache_read_input_tokens"].as_u64().unwrap()
        + delta_usage["cache_creation_input_tokens"].as_u64().unwrap()
        + delta_usage["output_tokens"].as_u64().unwrap();
    assert_eq!(delta_sum, 460);

    let usage_resp = frames
        .iter()
        .find(|f| f["type"] == "control_response" && f["response"]["request_id"] == "req_usage")
        .unwrap();
    assert_eq!(
        usage_resp["response"]["response"]["session"]["total_cost_usd"],
        0.125
    );
}

#[test]
fn claude_subagent_supports_stop_task_and_background_tasks_control_requests() {
    let dir = TempDir::new("claude-subagent-ctrl");
    let release = dir.path().join("release");
    let scenario_json = serde_json::to_string(&json!({
        "turns": [
            {
                "actions": [
                    {
                        "type": "subagent",
                        "task_id": "task_bg_1",
                        "tool_use_id": "toolu_bg_1",
                        "description": "Long agent",
                        "is_backgrounded": false,
                        "actions": [
                            {
                                "type": "text_burst",
                                "chunk_count": 2,
                                "chunk_text": "sub-",
                                "indexed": true,
                                "hold": { "before_chunk": 1, "until_exists": release }
                            }
                        ]
                    }
                ]
            }
        ]
    }))
    .unwrap();

    let session_id = "12121212-1212-4121-8121-121212121212";
    let mut child = spawn_claude_m1(session_id, &["--scenario-json", &scenario_json]);
    let mut stdin = child.stdin.take().unwrap();
    let mut stdout = BufReader::new(child.stdout.take().unwrap());

    writeln!(
        stdin,
        "{}",
        json!({ "type": "user", "message": { "role": "user", "content": "Go" } })
    )
    .unwrap();
    stdin.flush().unwrap();

    let mut frames = Vec::new();
    loop {
        let mut line = String::new();
        assert!(stdout.read_line(&mut line).unwrap() > 0);
        let frame: Value = serde_json::from_str(&line).unwrap();
        let hit = text_delta(&frame) == Some("sub-0");
        frames.push(frame);
        if hit {
            break;
        }
    }

    writeln!(
        stdin,
        "{}",
        json!({
            "type": "control_request",
            "request_id": "req_bg",
            "request": { "subtype": "background_tasks", "tool_use_id": "toolu_bg_1" }
        })
    )
    .unwrap();
    writeln!(
        stdin,
        "{}",
        json!({
            "type": "control_request",
            "request_id": "req_stop",
            "request": { "subtype": "stop_task", "task_id": "task_bg_1" }
        })
    )
    .unwrap();
    drop(stdin);
    frames.extend(read_ndjson_frames(stdout));
    assert!(child.wait().unwrap().success());

    assert!(frames.iter().any(|f| {
        f["type"] == "control_response"
            && f["response"]["request_id"] == "req_bg"
            && f["response"]["response"]["backgrounded"] == true
    }));
    assert!(
        frames.iter().any(|f| {
            f["type"] == "control_response" && f["response"]["request_id"] == "req_stop"
        })
    );
    assert!(frames.iter().any(|f| {
        f["type"] == "assistant"
            && f["parent_tool_use_id"] == "toolu_bg_1"
            && f["agent_id"] == "task_bg_1"
            && f["aborted"] == true
    }));
    assert!(frames.iter().any(|f| {
        f["type"] == "stream_event"
            && f["parent_tool_use_id"] == "toolu_bg_1"
            && f["event"]["type"] == "content_block_stop"
    }));
    assert!(!frames.iter().any(|f| {
        f["type"] == "stream_event"
            && f["parent_tool_use_id"] == "toolu_bg_1"
            && f["event"]["delta"]["stop_reason"] == "end_turn"
    }));
    assert!(frames.iter().any(|f| {
        f["type"] == "system"
            && f["subtype"] == "task_notification"
            && f["task_id"] == "task_bg_1"
            && f["status"] == "stopped"
    }));
}

#[test]
fn claude_subagent_exit_emits_no_trailing_close_frames() {
    let scenario_json = serde_json::to_string(&json!({
        "turns": [{
            "actions": [{
                "type": "subagent",
                "task_id": "task_exit_1",
                "tool_use_id": "toolu_exit_1",
                "description": "Crash agent",
                "actions": [
                    { "type": "text", "chunks": ["partial"] },
                    { "type": "exit", "code": 77 }
                ]
            }]
        }]
    }))
    .unwrap();
    let session_id = "12121212-1212-4121-8121-121212121213";
    let mut child = spawn_claude_m1(session_id, &["--scenario-json", &scenario_json]);
    {
        let mut stdin = child.stdin.take().unwrap();
        writeln!(
            stdin,
            "{}",
            json!({ "type": "user", "message": { "role": "user", "content": "Go" } })
        )
        .unwrap();
    }
    let frames = read_ndjson_frames(child.stdout.take().unwrap());
    assert_eq!(child.wait().unwrap().code(), Some(77));
    assert!(!frames.iter().any(|f| {
        f["type"] == "stream_event"
            && f["parent_tool_use_id"] == "toolu_exit_1"
            && matches!(
                f["event"]["type"].as_str(),
                Some("message_delta" | "message_stop")
            )
    }));
}

#[test]
fn sign_in_screen_needs_no_session_and_exits_on_input() {
    // 1. Via --sign-in with no scenario at all.
    let mut child = spawn_piped(&["--sign-in"]);
    let mut stdin = child.stdin.take().unwrap();
    let mut stdout = child.stdout.take().unwrap();
    let mut buf = [0_u8; 256];
    let n = std::io::Read::read(&mut stdout, &mut buf).unwrap();
    let initial = String::from_utf8_lossy(&buf[..n]).into_owned();
    assert!(initial.contains("Sign-In"), "got {initial:?}");
    stdin.write_all(b"\n").unwrap();
    stdin.flush().unwrap();
    drop(stdin);
    let mut rest = String::new();
    std::io::Read::read_to_string(&mut stdout, &mut rest).unwrap();
    assert!(child.wait().unwrap().success());
    assert!(rest.contains("Signed in."));

    // 2. Via WireProtocol::SignIn scenario with custom text and exit code.
    let scenario_json = serde_json::to_string(&json!({
        "wire": "sign_in",
        "sign_in": {
            "banner": "Log in to Demo",
            "prompt": "Press any key: ",
            "success_message": "All set!",
            "exit_code": 3
        }
    }))
    .unwrap();
    let mut child2 = spawn_piped(&["--scenario-json", &scenario_json]);
    let mut stdin2 = child2.stdin.take().unwrap();
    stdin2.write_all(b"x").unwrap();
    stdin2.flush().unwrap();
    drop(stdin2);
    let out = child2.wait_with_output().unwrap();
    assert_eq!(out.status.code(), Some(3));
    let text = String::from_utf8(out.stdout).unwrap();
    assert!(text.contains("Log in to Demo"));
    assert!(text.contains("Press any key: "));
    assert!(text.contains("All set!"));
}

#[test]
fn claude_crash_and_resume_advances_turn_cursor_and_preserves_cost_and_settings() {
    let dir = TempDir::new("claude-crash-resume");
    let state_file = dir.path().join("state.json");
    let scenario_json = serde_json::to_string(&json!({
        "state_file": state_file,
        "turns": [
            {
                "actions": [
                    {
                        "type": "turn_usage",
                        "model": "claude-sonnet-4-6",
                        "input_tokens": 50,
                        "output_tokens": 25,
                        "cost_usd": 0.25
                    },
                    { "type": "text", "chunks": ["before crash"] },
                    { "type": "exit", "code": 70 }
                ]
            },
            {
                "actions": [
                    { "type": "text", "chunks": ["after resume"] }
                ]
            }
        ]
    }))
    .unwrap();

    let session_id = "13131313-1313-4131-8131-131313131313";
    // First invocation sets model/mode, starts Turn 0, records cost, and crashes with exit code 70.
    let mut first = spawn_claude_m1(session_id, &["--scenario-json", &scenario_json]);
    {
        let mut stdin = first.stdin.take().unwrap();
        writeln!(
            stdin,
            "{}",
            json!({
                "type": "control_request",
                "request_id": "r_mode",
                "request": { "subtype": "set_permission_mode", "mode": "plan" }
            })
        )
        .unwrap();
        writeln!(
            stdin,
            "{}",
            json!({
                "type": "user",
                "message": { "role": "user", "content": "First attempt" }
            })
        )
        .unwrap();
    }
    let first_out = first.wait_with_output().unwrap();
    assert_eq!(first_out.status.code(), Some(70));
    let first_frames = read_ndjson_frames(Cursor::new(first_out.stdout));
    assert!(!first_frames.iter().any(|f| f["type"] == "result"));
    let first_uuids: std::collections::BTreeSet<String> = first_frames
        .iter()
        .filter_map(|f| f["uuid"].as_str().map(str::to_owned))
        .collect();
    let first_msg_ids: std::collections::BTreeSet<String> = first_frames
        .iter()
        .filter_map(|f| f["api_message_id"].as_str().map(str::to_owned))
        .collect();

    // Second invocation resumes with --resume and gets Turn 1 plus persisted mode/cost.
    let mut second = Command::new(bin())
        .args([
            "-p",
            "--output-format",
            "stream-json",
            "--input-format",
            "stream-json",
            "--include-partial-messages",
            "--replay-user-messages",
            "--resume",
            session_id,
            "--scenario-json",
            &scenario_json,
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    {
        let mut stdin = second.stdin.take().unwrap();
        writeln!(
            stdin,
            "{}",
            json!({
                "type": "control_request",
                "request_id": "r_init",
                "request": { "subtype": "initialize" }
            })
        )
        .unwrap();
        writeln!(
            stdin,
            "{}",
            json!({
                "type": "control_request",
                "request_id": "r_usage",
                "request": { "subtype": "get_usage" }
            })
        )
        .unwrap();
        writeln!(
            stdin,
            "{}",
            json!({
                "type": "user",
                "message": { "role": "user", "content": "Continue" }
            })
        )
        .unwrap();
    }
    let second_out = second.wait_with_output().unwrap();
    assert!(second_out.status.success());
    let second_frames = read_ndjson_frames(Cursor::new(second_out.stdout));
    assert!(second_frames.iter().any(|f| {
        f["type"] == "control_response"
            && f["response"]["request_id"] == "r_init"
            && f["response"]["response"]["current_permission_mode"] == "plan"
            && f["response"]["response"]["resumed"] == true
    }));
    assert!(second_frames.iter().any(|f| {
        f["type"] == "control_response"
            && f["response"]["request_id"] == "r_usage"
            && f["response"]["response"]["session"]["total_cost_usd"] == 0.25
    }));
    assert!(
        second_frames
            .iter()
            .any(|f| f["type"] == "result" && f["result"] == "after resume")
    );
    let second_uuids: std::collections::BTreeSet<String> = second_frames
        .iter()
        .filter_map(|f| f["uuid"].as_str().map(str::to_owned))
        .collect();
    let second_msg_ids: std::collections::BTreeSet<String> = second_frames
        .iter()
        .filter_map(|f| f["api_message_id"].as_str().map(str::to_owned))
        .collect();
    let first_assistant_msg_ids: std::collections::BTreeSet<String> = first_frames
        .iter()
        .filter(|f| f["type"] == "assistant")
        .filter_map(|f| f["message"]["id"].as_str().map(str::to_owned))
        .collect();
    let second_assistant_msg_ids: std::collections::BTreeSet<String> = second_frames
        .iter()
        .filter(|f| f["type"] == "assistant")
        .filter_map(|f| f["message"]["id"].as_str().map(str::to_owned))
        .collect();
    assert!(!first_uuids.is_empty() && !second_uuids.is_empty());
    assert!(!first_msg_ids.is_empty() && !second_msg_ids.is_empty());
    assert!(!first_assistant_msg_ids.is_empty() && !second_assistant_msg_ids.is_empty());
    assert!(
        first_uuids.is_disjoint(&second_uuids),
        "resumed uuids collided: {first_uuids:?} vs {second_uuids:?}"
    );
    assert!(
        first_msg_ids.is_disjoint(&second_msg_ids),
        "resumed api_message_ids collided: {first_msg_ids:?} vs {second_msg_ids:?}"
    );
    assert!(
        first_assistant_msg_ids.is_disjoint(&second_assistant_msg_ids),
        "resumed assistant message ids collided: {first_assistant_msg_ids:?} vs {second_assistant_msg_ids:?}"
    );

    // Also verify `resume_turns` works without a `state_file`.
    let resume_only_json = serde_json::to_string(&json!({
        "turns": [{ "actions": [{ "type": "exit", "code": 99 }] }],
        "resume_turns": [{ "actions": [{ "type": "text", "chunks": ["from resume_turns"] }] }]
    }))
    .unwrap();
    let mut third = Command::new(bin())
        .args([
            "-p",
            "--output-format",
            "stream-json",
            "--input-format",
            "stream-json",
            "--resume",
            session_id,
            "--scenario-json",
            &resume_only_json,
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    {
        let mut stdin = third.stdin.take().unwrap();
        writeln!(
            stdin,
            "{}",
            json!({ "type": "user", "message": { "role": "user", "content": "Resume" } })
        )
        .unwrap();
    }
    let third_frames = read_ndjson_frames(third.stdout.take().unwrap());
    assert!(third.wait().unwrap().success());
    assert!(
        third_frames
            .iter()
            .any(|f| f["type"] == "result" && f["result"] == "from resume_turns")
    );
}

#[cfg(unix)]
#[test]
fn claude_mcp_call_spawns_injected_stdio_server_and_emits_tool_frames_for_ok_and_error() {
    let dir = TempDir::new("claude-mcp");
    let mcp_log = dir.path().join("mcp.jsonl");
    let server_bin = support::write_fake_mcp_server(dir.path(), &mcp_log);
    let mcp_config_path = dir.path().join("mcp.json");
    std::fs::write(
        &mcp_config_path,
        serde_json::to_vec(&json!({
            "mcpServers": {
                "stead": {
                    "type": "stdio",
                    "command": server_bin,
                    "args": [],
                    "env": { "FAKE_MCP_TAG": "from-config" }
                }
            }
        }))
        .unwrap(),
    )
    .unwrap();

    let scenario_json = serde_json::to_string(&json!({
        "turns": [
            {
                "actions": [
                    {
                        "type": "mcp_call",
                        "server": "stead",
                        "tool": "submit_output",
                        "call_id": "toolu_mcp_ok",
                        "arguments": { "value": { "outcome": "implemented" } }
                    },
                    {
                        "type": "mcp_call",
                        "server": "stead",
                        "tool": "fail_tool",
                        "call_id": "toolu_mcp_err",
                        "arguments": {}
                    },
                    { "type": "text", "chunks": ["mcp finished"] }
                ]
            }
        ]
    }))
    .unwrap();

    let session_id = "14141414-1414-4141-8141-141414141414";
    let mut child = spawn_claude_m1(
        session_id,
        &[
            "--mcp-config",
            mcp_config_path.to_str().unwrap(),
            "--scenario-json",
            &scenario_json,
        ],
    );
    {
        let mut stdin = child.stdin.take().unwrap();
        writeln!(
            stdin,
            "{}",
            json!({ "type": "user", "message": { "role": "user", "content": "Call MCP" } })
        )
        .unwrap();
    }

    let frames = read_ndjson_frames(child.stdout.take().unwrap());
    assert!(child.wait().unwrap().success());

    let ok_use = frames
        .iter()
        .find(|f| f["type"] == "assistant" && f["message"]["content"][0]["id"] == "toolu_mcp_ok")
        .expect("mcp ok tool_use");
    assert_eq!(
        ok_use["message"]["content"][0]["name"],
        "mcp__stead__submit_output"
    );

    let ok_res = frames
        .iter()
        .find(|f| {
            f["type"] == "user" && f["message"]["content"][0]["tool_use_id"] == "toolu_mcp_ok"
        })
        .expect("mcp ok tool_result");
    assert_eq!(ok_res["message"]["content"][0]["is_error"], false);
    assert_eq!(
        ok_res["message"]["content"][0]["content"][0]["text"],
        "ok from mcp"
    );

    let err_res = frames
        .iter()
        .find(|f| {
            f["type"] == "user" && f["message"]["content"][0]["tool_use_id"] == "toolu_mcp_err"
        })
        .expect("mcp error tool_result");
    assert_eq!(err_res["message"]["content"][0]["is_error"], true);
    assert_eq!(
        err_res["message"]["content"][0]["content"][0]["text"],
        "refused by policy"
    );

    let mcp_lines = read_ndjson_frames(std::fs::File::open(&mcp_log).unwrap());
    assert!(mcp_lines.iter().any(|l| l["method"] == "initialize"));
    assert!(
        mcp_lines
            .iter()
            .any(|l| l["method"] == "notifications/initialized")
    );
    assert!(mcp_lines.iter().any(|l| {
        l["method"] == "tools/call"
            && l["params"]["name"] == "submit_output"
            && l["params"]["arguments"]["value"]["outcome"] == "implemented"
    }));
}

#[test]
fn claude_commands_action_emits_commands_changed_and_turn_usage_model_applies_to_init() {
    let scenario_json = serde_json::to_string(&json!({
        "turns": [{
            "actions": [
                {
                    "type": "commands",
                    "commands": [{ "name": "review", "description": "Review", "argumentHint": "" }]
                },
                { "type": "text", "chunks": ["hi"] },
                {
                    "type": "turn_usage",
                    "model": "claude-opus-4-6",
                    "input_tokens": 10,
                    "output_tokens": 5,
                    "context_window": 200000
                }
            ]
        }]
    }))
    .unwrap();
    let session_id = "15151515-1515-4151-8151-151515151515";
    let mut child = spawn_claude_m1(session_id, &["--scenario-json", &scenario_json]);
    {
        let mut stdin = child.stdin.take().unwrap();
        writeln!(
            stdin,
            "{}",
            json!({ "type": "user", "message": { "role": "user", "content": "Go" } })
        )
        .unwrap();
    }
    let frames = read_ndjson_frames(child.stdout.take().unwrap());
    assert!(child.wait().unwrap().success());

    let init = frames
        .iter()
        .find(|f| f["type"] == "system" && f["subtype"] == "init")
        .unwrap();
    assert_eq!(init["model"], "claude-opus-4-6");
    let msg_delta = frames
        .iter()
        .find(|f| f["type"] == "stream_event" && f["event"]["type"] == "message_delta")
        .expect("message_delta");
    assert_eq!(msg_delta["event"]["usage"]["input_tokens"], 10);
    assert_eq!(msg_delta["event"]["usage"]["output_tokens"], 5);
    assert!(frames.iter().any(|f| {
        f["type"] == "system"
            && f["subtype"] == "commands_changed"
            && f["commands"][0]["name"] == "review"
    }));
}

#[test]
fn claude_clean_turn_resume_preserves_disjoint_uuids_message_and_request_ids() {
    let dir = TempDir::new("claude-clean-resume");
    let state_file = dir.path().join("state.json");
    let scenario_json = serde_json::to_string(&json!({
        "state_file": state_file,
        "turns": [
            {
                "actions": [
                    {
                        "type": "approval",
                        "tool_use_id": "toolu_clean_1",
                        "tool_name": "Bash",
                        "input": { "command": "echo 1" }
                    },
                    { "type": "text", "chunks": ["clean turn 0"] }
                ]
            },
            {
                "actions": [
                    {
                        "type": "approval",
                        "tool_use_id": "toolu_clean_2",
                        "tool_name": "Bash",
                        "input": { "command": "echo 2" }
                    },
                    { "type": "text", "chunks": ["clean turn 1"] }
                ]
            }
        ]
    }))
    .unwrap();

    let session_id = "16161616-1616-4161-8161-161616161616";
    let run_one_turn = |resumed: bool, prompt: &str| -> Vec<Value> {
        let session_flag = if resumed { "--resume" } else { "--session-id" };
        let mut child = Command::new(bin())
            .args([
                "-p",
                "--output-format",
                "stream-json",
                "--input-format",
                "stream-json",
                "--include-partial-messages",
                "--replay-user-messages",
                session_flag,
                session_id,
                "--scenario-json",
                &scenario_json,
            ])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let mut stdin = child.stdin.take().unwrap();
        let mut stdout = BufReader::new(child.stdout.take().unwrap());

        writeln!(
            stdin,
            "{}",
            json!({ "type": "user", "message": { "role": "user", "content": prompt } })
        )
        .unwrap();
        stdin.flush().unwrap();

        let mut frames = read_until(&mut stdout, |f| {
            f["type"] == "control_request" && f["request"]["subtype"] == "can_use_tool"
        });
        let req_id = frames.last().unwrap()["request_id"]
            .as_str()
            .unwrap()
            .to_owned();
        writeln!(
            stdin,
            "{}",
            json!({
                "type": "control_response",
                "response": {
                    "subtype": "success",
                    "request_id": req_id,
                    "response": { "behavior": "allow", "updatedInput": {} }
                }
            })
        )
        .unwrap();
        stdin.flush().unwrap();
        frames.extend(read_until(&mut stdout, |f| f["type"] == "result"));
        drop(stdin);
        frames.extend(read_ndjson_frames(stdout));
        assert!(child.wait().unwrap().success());
        frames
    };

    let first_frames = run_one_turn(false, "Turn 0");
    let second_frames = run_one_turn(true, "Turn 1");
    assert!(
        first_frames
            .iter()
            .any(|f| f["type"] == "result" && f["result"] == "clean turn 0")
    );
    assert!(
        second_frames
            .iter()
            .any(|f| f["type"] == "result" && f["result"] == "clean turn 1")
    );

    let collect_ids = |frames: &[Value]| {
        let uuids: std::collections::BTreeSet<String> = frames
            .iter()
            .filter_map(|f| f["uuid"].as_str().map(str::to_owned))
            .collect();
        let api_msg_ids: std::collections::BTreeSet<String> = frames
            .iter()
            .filter_map(|f| f["api_message_id"].as_str().map(str::to_owned))
            .collect();
        let assistant_msg_ids: std::collections::BTreeSet<String> = frames
            .iter()
            .filter(|f| f["type"] == "assistant")
            .filter_map(|f| f["message"]["id"].as_str().map(str::to_owned))
            .collect();
        let req_ids: std::collections::BTreeSet<String> = frames
            .iter()
            .filter(|f| f["type"] == "control_request")
            .filter_map(|f| f["request_id"].as_str().map(str::to_owned))
            .collect();
        (uuids, api_msg_ids, assistant_msg_ids, req_ids)
    };

    let (u1, m1, am1, r1) = collect_ids(&first_frames);
    let (u2, m2, am2, r2) = collect_ids(&second_frames);
    assert!(!u1.is_empty() && !u2.is_empty());
    assert!(!m1.is_empty() && !m2.is_empty());
    assert!(!am1.is_empty() && !am2.is_empty());
    assert!(!r1.is_empty() && !r2.is_empty());
    assert!(
        u1.is_disjoint(&u2),
        "clean resume uuids collided: {u1:?} vs {u2:?}"
    );
    assert!(
        m1.is_disjoint(&m2),
        "clean resume api_message_ids collided: {m1:?} vs {m2:?}"
    );
    assert!(
        am1.is_disjoint(&am2),
        "clean resume assistant message ids collided: {am1:?} vs {am2:?}"
    );
    assert!(
        r1.is_disjoint(&r2),
        "clean resume request_ids collided: {r1:?} vs {r2:?}"
    );
}

#[test]
fn emits_usage_limit_refusal_rate_limit_event_and_get_usage_rate_limits() {
    let mut scenario = Scenario::claude().with_turn(
        TurnSpec::new()
            .with_action(Action::rate_limit_event(
                "five_hour",
                0.65,
                Some(1_798_099_200),
            ))
            .with_action(Action::usage_limit(Some("five_hour"), Some(1_798_099_200))),
    );
    scenario.claude_rate_limits = Some(json!({
        "five_hour": { "utilization": 65.0, "resets_at": "2026-12-24T08:00:00Z" }
    }));
    let scenario_json = serde_json::to_string(&scenario).unwrap();
    let session_id = "77777777-7777-4777-8777-777777777777";
    let mut child = spawn_claude_m1(session_id, &["--scenario-json", &scenario_json]);
    {
        let mut stdin = child.stdin.take().unwrap();
        writeln!(
            stdin,
            "{}",
            json!({
                "type": "control_request",
                "request_id": "req_usage",
                "request": { "subtype": "get_usage" }
            })
        )
        .unwrap();
        writeln!(
            stdin,
            "{}",
            json!({
                "type": "user",
                "message": { "role": "user", "content": "Try" },
                "session_id": session_id
            })
        )
        .unwrap();
    }
    let frames = read_ndjson_frames(child.stdout.take().unwrap());
    assert!(child.wait().unwrap().success());

    let usage_resp = frames
        .iter()
        .find(|f| f["type"] == "control_response" && f["response"]["request_id"] == "req_usage")
        .expect("get_usage response");
    assert_eq!(
        usage_resp["response"]["response"]["rate_limits_available"],
        true
    );
    assert_eq!(
        usage_resp["response"]["response"]["rate_limits"]["five_hour"]["utilization"],
        65.0
    );

    let rate_event = frames
        .iter()
        .find(|f| f["type"] == "rate_limit_event")
        .expect("rate_limit_event frame");
    assert_eq!(rate_event["rate_limit_info"]["rateLimitType"], "five_hour");
    assert_eq!(rate_event["rate_limit_info"]["utilization"], 0.65);
    assert_eq!(rate_event["rate_limit_info"]["resetsAt"], 1_798_099_200);

    let refusal = frames
        .iter()
        .find(|f| f["type"] == "assistant" && f["api_error"] == "usage_limit_reached")
        .expect("usage_limit refusal assistant frame");
    assert_eq!(
        refusal["api_error_params"]["rate_limit_info"]["status"],
        "rejected"
    );
    assert_eq!(
        refusal["api_error_params"]["rate_limit_info"]["rateLimitType"],
        "five_hour"
    );
    assert_eq!(
        refusal["api_error_params"]["rate_limit_info"]["resetsAt"],
        1_798_099_200
    );
}

#[cfg(unix)]
#[test]
fn claude_fails_when_stead_mcp_tools_list_probe_fails() {
    use std::os::unix::fs::PermissionsExt;

    let dir = TempDir::new("claude-mcp-probe-fail");
    let server_bin = dir.path().join("broken-stead-mcp");
    std::fs::write(&server_bin, "#!/bin/sh\necho 'holder gone' >&2\nexit 1\n").unwrap();
    let mut perms = std::fs::metadata(&server_bin).unwrap().permissions();
    perms.set_mode(0o755);
    std::fs::set_permissions(&server_bin, perms).unwrap();

    let mcp_config_path = dir.path().join("mcp.json");
    std::fs::write(
        &mcp_config_path,
        serde_json::to_vec(&json!({
            "mcpServers": {
                "stead": {
                    "type": "stdio",
                    "command": server_bin,
                    "args": [],
                    "env": { "STEAD_HOLDER_SOCKET": dir.path().join("holder.sock") }
                }
            }
        }))
        .unwrap(),
    )
    .unwrap();

    let mut child = spawn_claude_m1(
        "15151515-1515-4151-8151-151515151515",
        &[
            "--mcp-config",
            mcp_config_path.to_str().unwrap(),
            "--scenario-json",
            "{}",
        ],
    );
    {
        let mut stdin = child.stdin.take().unwrap();
        writeln!(
            stdin,
            "{}",
            json!({
                "type": "control_request",
                "request_id": "req_init",
                "request": { "subtype": "initialize" }
            })
        )
        .unwrap();
    }
    let output = child.wait_with_output().unwrap();
    assert!(!output.status.success(), "expected probe failure to fail");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("holder gone"), "stderr was: {stderr:?}");
}

#[cfg(unix)]
#[test]
fn claude_fails_when_stead_mcp_tools_list_returns_jsonrpc_error() {
    use std::os::unix::fs::PermissionsExt;

    let dir = TempDir::new("claude-mcp-list-err");
    let server_bin = dir.path().join("erroring-stead-mcp");
    std::fs::write(
        &server_bin,
        r#"#!/bin/sh
echo 'list boom' >&2
while IFS= read -r line; do
    case "$line" in
        *'"method":"initialize"'*)
            printf '{"jsonrpc":"2.0","id":1,"result":{"protocolVersion":"2025-03-26","capabilities":{},"serverInfo":{"name":"stead","version":"0.0.0"}}}\n'
            ;;
        *'"method":"tools/list"'*)
            printf '{"jsonrpc":"2.0","id":2,"error":{"code":-32000,"message":"list refused"}}\n'
            ;;
    esac
done
"#,
    )
    .unwrap();
    let mut perms = std::fs::metadata(&server_bin).unwrap().permissions();
    perms.set_mode(0o755);
    std::fs::set_permissions(&server_bin, perms).unwrap();

    let mcp_config_path = dir.path().join("mcp.json");
    std::fs::write(
        &mcp_config_path,
        serde_json::to_vec(&json!({
            "mcpServers": {
                "stead": {
                    "type": "stdio",
                    "command": server_bin,
                    "args": [],
                    "env": { "STEAD_HOLDER_SOCKET": dir.path().join("holder.sock") }
                }
            }
        }))
        .unwrap(),
    )
    .unwrap();

    let mut child = spawn_claude_m1(
        "16161616-1616-4161-8161-161616161616",
        &[
            "--mcp-config",
            mcp_config_path.to_str().unwrap(),
            "--scenario-json",
            "{}",
        ],
    );
    {
        let mut stdin = child.stdin.take().unwrap();
        writeln!(
            stdin,
            "{}",
            json!({
                "type": "control_request",
                "request_id": "req_init",
                "request": { "subtype": "initialize" }
            })
        )
        .unwrap();
    }
    let output = child.wait_with_output().unwrap();
    assert!(
        !output.status.success(),
        "expected tools/list JSON-RPC error to fail the probe"
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("MCP tools/list error") && stderr.contains("list refused"),
        "stderr was: {stderr:?}"
    );
    assert!(stderr.contains("list boom"), "stderr was: {stderr:?}");
}

#[cfg(unix)]
#[test]
fn claude_mcp_call_drains_large_stderr_without_sigpipe() {
    use std::os::unix::fs::PermissionsExt;

    let dir = TempDir::new("claude-mcp-large-stderr");
    let server_bin = dir.path().join("noisy-mcp");
    let script = r#"#!/bin/sh
while IFS= read -r line; do
    case "$line" in
        *'"method":"initialize"'*)
            printf '{"jsonrpc":"2.0","id":1,"result":{"protocolVersion":"2025-03-26","capabilities":{},"serverInfo":{"name":"noisy","version":"0.0.0"}}}\n'
            ;;
        *'"method":"tools/call"'*)
            # Write 128 KiB to stderr (far above the 4 KiB cap and pipe buffer) before replying.
            i=0
            while [ "$i" -lt 128 ]; do
                printf '%01023d\n' "$i" >&2 || exit 99
                i=$((i + 1))
            done
            printf '{"jsonrpc":"2.0","id":2,"result":{"content":[{"type":"text","text":"survived-noise"}],"isError":false}}\n'
            ;;
    esac
done
"#;
    std::fs::write(&server_bin, script).unwrap();
    let mut perms = std::fs::metadata(&server_bin).unwrap().permissions();
    perms.set_mode(0o755);
    std::fs::set_permissions(&server_bin, perms).unwrap();

    let mcp_config_path = dir.path().join("mcp.json");
    std::fs::write(
        &mcp_config_path,
        serde_json::to_vec(&json!({
            "mcpServers": {
                "noisy": {
                    "type": "stdio",
                    "command": server_bin,
                    "args": []
                }
            }
        }))
        .unwrap(),
    )
    .unwrap();

    let scenario_json = serde_json::to_string(&json!({
        "turns": [
            {
                "actions": [
                    {
                        "type": "mcp_call",
                        "server": "noisy",
                        "tool": "ping",
                        "call_id": "toolu_noisy",
                        "arguments": {}
                    },
                    { "type": "text", "chunks": ["done"] }
                ]
            }
        ]
    }))
    .unwrap();

    let mut child = spawn_claude_m1(
        "17171717-1717-4171-8171-171717171717",
        &[
            "--mcp-config",
            mcp_config_path.to_str().unwrap(),
            "--scenario-json",
            &scenario_json,
        ],
    );
    {
        let mut stdin = child.stdin.take().unwrap();
        writeln!(
            stdin,
            "{}",
            json!({ "type": "user", "message": { "role": "user", "content": "Run noisy MCP" } })
        )
        .unwrap();
    }
    let output = child.wait_with_output().unwrap();
    assert!(
        output.status.success(),
        "noisy MCP call failed: stderr={}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        stdout.contains("survived-noise"),
        "expected tool result in stdout: {stdout}"
    );
}

#[cfg(unix)]
#[test]
fn claude_probe_keeps_partial_stderr_when_grandchild_holds_stderr_open() {
    use std::os::unix::fs::PermissionsExt;

    let dir = TempDir::new("claude-mcp-grandchild-stderr");
    let pid_file = dir.path().join("grandchild.pid");
    let server_bin = dir.path().join("grandchild-stderr-mcp");
    let script = format!(
        r#"#!/bin/sh
echo 'partial diag' >&2
sleep 30 </dev/null >/dev/null &
echo $! > '{}'
exit 1
"#,
        pid_file.display()
    );
    std::fs::write(&server_bin, script).unwrap();
    let mut perms = std::fs::metadata(&server_bin).unwrap().permissions();
    perms.set_mode(0o755);
    std::fs::set_permissions(&server_bin, perms).unwrap();

    let mcp_config_path = dir.path().join("mcp.json");
    std::fs::write(
        &mcp_config_path,
        serde_json::to_vec(&json!({
            "mcpServers": {
                "stead": {
                    "type": "stdio",
                    "command": server_bin,
                    "args": [],
                    "env": { "STEAD_HOLDER_SOCKET": dir.path().join("holder.sock") }
                }
            }
        }))
        .unwrap(),
    )
    .unwrap();

    let mut child = spawn_claude_m1(
        "18181818-1818-4181-8181-181818181818",
        &[
            "--mcp-config",
            mcp_config_path.to_str().unwrap(),
            "--scenario-json",
            "{}",
        ],
    );
    {
        let mut stdin = child.stdin.take().unwrap();
        writeln!(
            stdin,
            "{}",
            json!({
                "type": "control_request",
                "request_id": "req_init",
                "request": { "subtype": "initialize" }
            })
        )
        .unwrap();
    }
    let output = child.wait_with_output().unwrap();
    if let Ok(raw_pid) = std::fs::read_to_string(&pid_file) {
        let _ = std::process::Command::new("kill")
            .arg("-9")
            .arg(raw_pid.trim())
            .status();
    }
    assert!(!output.status.success(), "expected probe failure to fail");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("partial diag"), "stderr was: {stderr:?}");
}
