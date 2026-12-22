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

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}
