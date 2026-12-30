//! Integration tests for `stead-fake-harness` one-shot stdin EOF handling.

use std::io::{self, Read, Write};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::thread;
use std::time::{Duration, Instant};

use serde_json::{Value, json};
use stead_fake_harness::{OneShotSpec, Scenario};

const HOLD_DURATION: Duration = Duration::from_millis(200);
const EXIT_TIMEOUT: Duration = Duration::from_secs(10);

struct RunningChild {
    child: Child,
}

impl RunningChild {
    fn wait_with_timeout(&mut self, timeout: Duration) -> ExitStatus {
        let deadline = Instant::now() + timeout;
        loop {
            if let Some(status) = self.child.try_wait().expect("poll fake harness") {
                return status;
            }
            if Instant::now() >= deadline {
                let _ = self.child.kill();
                let _ = self.child.wait();
                panic!("fake harness did not exit within {timeout:?}");
            }
            thread::sleep(Duration::from_millis(10));
        }
    }
}

impl Drop for RunningChild {
    fn drop(&mut self) {
        if let Ok(None) = self.child.try_wait() {
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
    }
}

fn spawn_stream_reader<R: Read + Send + 'static>(
    mut stream: R,
    name: &'static str,
    tx: mpsc::Sender<(&'static str, Vec<u8>)>,
) -> thread::JoinHandle<Vec<u8>> {
    thread::spawn(move || {
        let mut collected = Vec::new();
        let mut buf = [0_u8; 4096];
        loop {
            match stream.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => {
                    let chunk = buf[..n].to_vec();
                    collected.extend_from_slice(&chunk);
                    let _ = tx.send((name, chunk));
                }
                Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
                Err(err) => panic!("read {name}: {err}"),
            }
        }
        collected
    })
}

fn spawn_one_shot(args: &[&str], scenario: &Scenario, stdin: Stdio) -> RunningChild {
    let scenario_json = serde_json::to_string(scenario).expect("serialize scenario");
    let child = Command::new(env!("CARGO_BIN_EXE_stead-fake-harness"))
        .args(args)
        .args(["--scenario-json", &scenario_json, "--", "Summarize this"])
        .stdin(stdin)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn stead-fake-harness");
    RunningChild { child }
}

fn parse_single_json_line(bytes: Vec<u8>) -> Value {
    let text = String::from_utf8(bytes).expect("valid utf-8 stdout");
    let lines: Vec<&str> = text.lines().collect();
    assert_eq!(lines.len(), 1, "expected one JSON line, got {text:?}");
    serde_json::from_str(lines[0]).expect("valid JSON stdout")
}

fn assert_completes_on_null_stdin(args: &[&str], scenario: &Scenario, expected: &Value) {
    let mut running = spawn_one_shot(args, scenario, Stdio::null());
    let (tx, _rx) = mpsc::channel();
    let stdout = spawn_stream_reader(running.child.stdout.take().unwrap(), "stdout", tx.clone());
    let stderr = spawn_stream_reader(running.child.stderr.take().unwrap(), "stderr", tx);

    let status = running.wait_with_timeout(EXIT_TIMEOUT);
    let stdout = stdout.join().expect("join stdout reader");
    let stderr = stderr.join().expect("join stderr reader");

    assert!(
        status.success(),
        "expected success, got {status}, stderr={}",
        String::from_utf8_lossy(&stderr)
    );
    assert!(
        stderr.is_empty(),
        "expected empty stderr, got {}",
        String::from_utf8_lossy(&stderr)
    );
    assert_eq!(parse_single_json_line(stdout), *expected);
}

fn assert_waits_for_stdin_eof(args: &[&str], scenario: &Scenario, expected: &Value) {
    let mut running = spawn_one_shot(args, scenario, Stdio::piped());
    let mut stdin = running.child.stdin.take().unwrap();
    let (tx, rx) = mpsc::channel();
    let stdout = spawn_stream_reader(running.child.stdout.take().unwrap(), "stdout", tx.clone());
    let stderr = spawn_stream_reader(running.child.stderr.take().unwrap(), "stderr", tx);

    // Write data without closing stdin so a single read() instead of draining to EOF also fails.
    if let Err(err) = stdin
        .write_all(b"not eof yet\n")
        .and_then(|()| stdin.flush())
    {
        assert_eq!(err.kind(), io::ErrorKind::BrokenPipe, "write stdin: {err}");
    }

    match rx.recv_timeout(HOLD_DURATION) {
        Ok((stream, chunk)) => panic!(
            "expected no {stream} output while stdin remained open, got {:?}",
            String::from_utf8_lossy(&chunk)
        ),
        Err(RecvTimeoutError::Disconnected) => {
            panic!("stdout and stderr closed while stdin remained open");
        }
        Err(RecvTimeoutError::Timeout) => {}
    }
    assert!(
        running
            .child
            .try_wait()
            .expect("poll fake harness")
            .is_none(),
        "expected fake harness to stay running while stdin remained open"
    );

    drop(stdin);

    let status = running.wait_with_timeout(EXIT_TIMEOUT);
    let stdout = stdout.join().expect("join stdout reader");
    let stderr = stderr.join().expect("join stderr reader");

    assert!(
        status.success(),
        "expected success after stdin EOF, got {status}, stderr={}",
        String::from_utf8_lossy(&stderr)
    );
    assert!(
        stderr.is_empty(),
        "expected empty stderr, got {}",
        String::from_utf8_lossy(&stderr)
    );
    assert_eq!(parse_single_json_line(stdout), *expected);
}

fn claude_one_shot_scenario() -> (Scenario, Value) {
    let scenario = Scenario::claude().with_one_shot(
        OneShotSpec::ok("Fix login redirect")
            .expecting_model("haiku")
            .expecting_prompt("Summarize this"),
    );
    let expected = json!({
        "type": "result",
        "subtype": "success",
        "is_error": false,
        "result": "Fix login redirect",
    });
    (scenario, expected)
}

#[test]
fn claude_one_shot_completes_on_null_stdin() {
    let (scenario, expected) = claude_one_shot_scenario();
    assert_completes_on_null_stdin(
        &["-p", "--output-format", "json", "--model", "haiku"],
        &scenario,
        &expected,
    );
}

#[test]
fn claude_one_shot_waits_for_stdin_eof() {
    let (scenario, expected) = claude_one_shot_scenario();
    assert_waits_for_stdin_eof(
        &["-p", "--output-format", "json", "--model", "haiku"],
        &scenario,
        &expected,
    );
}

fn pi_one_shot_scenario() -> (Scenario, Value) {
    let scenario = Scenario::pi().with_one_shot(
        OneShotSpec::ok("Fix login redirect")
            .expecting_model("small")
            .expecting_prompt("Summarize this"),
    );
    let expected = json!({
        "type": "message_end",
        "message": {
            "role": "assistant",
            "content": [{"type": "text", "text": "Fix login redirect"}],
            "provider": "scripted",
            "model": "small",
            "stopReason": "stop",
            "timestamp": 1,
        }
    });
    (scenario, expected)
}

#[test]
fn pi_one_shot_completes_on_null_stdin() {
    let (scenario, expected) = pi_one_shot_scenario();
    assert_completes_on_null_stdin(
        &["--print", "--mode", "json", "--model", "small"],
        &scenario,
        &expected,
    );
}

#[test]
fn pi_one_shot_waits_for_stdin_eof() {
    let (scenario, expected) = pi_one_shot_scenario();
    assert_waits_for_stdin_eof(
        &["--print", "--mode", "json", "--model", "small"],
        &scenario,
        &expected,
    );
}
