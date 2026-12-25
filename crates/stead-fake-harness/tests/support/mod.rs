//! Shared scratch directory and subprocess helpers for `stead-fake-harness` integration tests.

use std::io::{BufRead, BufReader, Read};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicU32, Ordering};

use serde_json::Value;

/// Path to the compiled `stead-fake-harness` binary under test.
pub fn bin() -> &'static str {
    env!("CARGO_BIN_EXE_stead-fake-harness")
}

/// Spawns `stead-fake-harness` with piped stdio and the standard M1 Claude `stream-json` flags
/// plus `extra_args`.
#[allow(dead_code)]
pub fn spawn_claude_m1(session_id: &str, extra_args: &[&str]) -> Child {
    let mut cmd = Command::new(bin());
    cmd.args([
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
    ])
    .args(extra_args)
    .stdin(Stdio::piped())
    .stdout(Stdio::piped())
    .stderr(Stdio::piped());
    cmd.spawn().expect("spawn stead-fake-harness")
}

/// Spawns `stead-fake-harness` with piped stdio and only the given arguments.
#[allow(dead_code)]
pub fn spawn_piped(args: &[&str]) -> Child {
    Command::new(bin())
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn stead-fake-harness")
}

/// Parses every NDJSON line from `reader` until EOF.
pub fn read_ndjson_frames<R: Read>(reader: R) -> Vec<Value> {
    BufReader::new(reader)
        .lines()
        .map(|line| serde_json::from_str(&line.expect("read stdout line")).expect("valid JSON"))
        .collect()
}

/// Reads NDJSON frames from `reader` until `pred` matches a frame, returning all frames read.
#[allow(dead_code)]
pub fn read_until<R: BufRead>(reader: &mut R, pred: impl Fn(&Value) -> bool) -> Vec<Value> {
    let mut out = Vec::new();
    loop {
        let mut line = String::new();
        assert!(reader.read_line(&mut line).unwrap() > 0, "unexpected EOF");
        let frame: Value = serde_json::from_str(&line).expect("valid JSON");
        let done = pred(&frame);
        out.push(frame);
        if done {
            return out;
        }
    }
}

/// A fresh directory under the system temp dir, removed on drop.
pub struct TempDir(PathBuf);

impl TempDir {
    pub fn new(name: &str) -> Self {
        static NEXT: AtomicU32 = AtomicU32::new(0);
        let n = NEXT.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!(
            "stead-fake-harness-{name}-{}-{n}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&path);
        std::fs::create_dir_all(&path).expect("create temp dir");
        Self(path)
    }

    pub fn path(&self) -> &Path {
        &self.0
    }
}

/// Writes an executable POSIX shell script behaving as a minimal stdio MCP server.
///
/// Records every received JSON-RPC line to `log_path`, answers `initialize`, ignores
/// `notifications/initialized`, and answers `tools/call` for `submit_output` with success or
/// `isError: true` when the tool name is `"fail_tool"`.
#[cfg(unix)]
pub fn write_fake_mcp_server(dir: &Path, log_path: &Path) -> PathBuf {
    use std::os::unix::fs::PermissionsExt;
    let script_path = dir.join("fake-mcp.sh");
    let script = format!(
        r#"#!/bin/sh
LOG='{}'
while IFS= read -r line; do
  printf '%s\n' "$line" >> "$LOG"
  case "$line" in
    *'"method":"initialize"'*|*'"method": "initialize"'*)
      printf '%s\n' '{{"jsonrpc":"2.0","id":1,"result":{{"protocolVersion":"2025-03-26","capabilities":{{"tools":{{}}}},"serverInfo":{{"name":"fake-mcp","version":"0.1.0"}}}}}}'
      ;;
    *'"notifications/initialized"'*)
      ;;
    *'"fail_tool"'*)
      printf '%s\n' '{{"jsonrpc":"2.0","id":2,"result":{{"content":[{{"type":"text","text":"refused by policy"}}],"isError":true}}}}'
      ;;
    *'"method":"tools/call"'*|*'"method": "tools/call"'*)
      printf '%s\n' '{{"jsonrpc":"2.0","id":2,"result":{{"content":[{{"type":"text","text":"ok from mcp"}}],"isError":false}}}}'
      ;;
  esac
done
"#,
        log_path.display()
    );
    std::fs::write(&script_path, script).expect("write fake mcp server");
    let mut perms = std::fs::metadata(&script_path).unwrap().permissions();
    perms.set_mode(0o755);
    std::fs::set_permissions(&script_path, perms).unwrap();
    script_path
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}
