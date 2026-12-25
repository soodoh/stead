//! pi homes for the tests, built in a temporary directory.

use std::fs::{self, File, FileTimes};
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::{Duration, SystemTime};

use serde_json::{Value, json};
use stead_harness::pi::PiReader;
use stead_harness::reader::SessionEvent;
use stead_harness::{Anchor, ContentBlock, EventKind, NativeSessionId, TurnOutcome};

/// An hour and a bit, after which nothing counts as being written.
pub const LONG_AGO: Duration = Duration::from_secs(2 * 60 * 60);

/// The directory that holds the pinned sessions, and those [`Home::write`] writes.
pub const DIR: &str = "sessions/--work--";

pub fn fixtures() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("fixtures/pi/1.10.0/reader")
}

pub fn id(session: &str) -> NativeSessionId {
    NativeSessionId::new(session)
}

pub fn anchor(entry: &str) -> Anchor {
    Anchor::pi_entry_id(entry)
}

/// The value of each event's anchor.
pub fn anchors(events: &[SessionEvent]) -> Vec<Option<&str>> {
    events
        .iter()
        .map(|event| Some(event.event.anchor.as_ref()?.value.as_str()))
        .collect()
}

pub fn kinds(events: &[SessionEvent]) -> Vec<EventKind> {
    events
        .iter()
        .map(|event| event.event.kind.clone())
        .collect()
}

/// The text of each user message and assistant delta.
pub fn said(events: &[SessionEvent]) -> Vec<String> {
    events
        .iter()
        .filter_map(|event| match &event.event.kind {
            EventKind::UserMessage { content, .. } => match content.as_slice() {
                [ContentBlock::Text { text }] => Some(text.clone()),
                other => panic!("not one text: {other:?}"),
            },
            EventKind::AssistantTextDelta { delta, .. } => Some(delta.clone()),
            _ => None,
        })
        .collect()
}

/// `None` for each Turn that starts, and the outcome of each that ends.
pub fn turns(events: &[SessionEvent]) -> Vec<Option<TurnOutcome>> {
    events
        .iter()
        .filter_map(|event| match &event.event.kind {
            EventKind::TurnStarted { .. } => Some(None),
            EventKind::TurnFinished { outcome } => Some(Some(outcome.clone())),
            _ => None,
        })
        .collect()
}

/// A pi agent directory that is deleted when dropped.
pub struct Home(PathBuf);

impl Home {
    pub fn empty() -> Self {
        static COUNT: AtomicU32 = AtomicU32::new(0);
        let name = format!(
            "stead-pi-{}-{}",
            std::process::id(),
            COUNT.fetch_add(1, Ordering::Relaxed)
        );
        let path = std::env::temp_dir().join(name);
        let _ = fs::remove_dir_all(&path);
        fs::create_dir_all(&path).unwrap();
        Self(path)
    }

    /// The pinned home, last written [`LONG_AGO`].
    pub fn pinned() -> Self {
        let home = Self::empty();
        copy(&fixtures().join("home"), &home.0);
        // pi names a Fork's parent by its path, which was recorded in another home.
        let fork = home.file("pi-fork");
        let text = fs::read_to_string(&fork).unwrap();
        let moved = text.replace("/home/user/.pi/agent", home.0.to_str().unwrap());
        assert_ne!(moved, text);
        fs::write(fork, moved).unwrap();
        home.age(LONG_AGO);
        home
    }

    pub fn path(&self) -> &Path {
        &self.0
    }

    pub fn reader(&self) -> PiReader {
        PiReader::new(&self.0).with_user_home(&self.0)
    }

    /// The file of a session under [`DIR`].
    pub fn file(&self, session: &str) -> PathBuf {
        let dir = self.0.join(DIR);
        let suffix = format!("_{session}.jsonl");
        fs::read_dir(&dir)
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .find(|path| path.to_str().unwrap().ends_with(&suffix))
            .unwrap_or_else(|| panic!("no session {session}"))
    }

    /// Writes a session under [`DIR`] with a header and these entries, last written
    /// [`LONG_AGO`].
    pub fn write(&self, session: &str, entries: &[Value]) -> PathBuf {
        let header = json!({
            "type": "session",
            "version": 3,
            "id": session,
            "timestamp": "2026-12-20T18:00:00.000Z",
            "cwd": "/work",
        });
        let mut lines = vec![header];
        lines.extend_from_slice(entries);
        self.write_lines(
            &format!("{DIR}/2026-12-20T18-00-00-000Z_{session}.jsonl"),
            &lines,
        )
    }

    /// Writes a file of one record per line, last written [`LONG_AGO`].
    pub fn write_lines(&self, path: &str, lines: &[Value]) -> PathBuf {
        let path = self.0.join(path);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        let text: String = lines.iter().map(|line| format!("{line}\n")).collect();
        fs::write(&path, text).unwrap();
        set_age(&path, LONG_AGO);
        path
    }

    /// Adds text to a file as it is, which makes it newly written.
    pub fn append(path: &Path, text: &str) {
        let mut file = File::options().append(true).open(path).unwrap();
        file.write_all(text.as_bytes()).unwrap();
    }

    /// Makes every file look last written `age` ago.
    pub fn age(&self, age: Duration) {
        let mut dirs = vec![self.0.clone()];
        while let Some(dir) = dirs.pop() {
            for entry in fs::read_dir(dir).unwrap() {
                let path = entry.unwrap().path();
                if path.is_dir() {
                    dirs.push(path);
                } else {
                    set_age(&path, age);
                }
            }
        }
    }
}

pub fn set_age(path: &Path, age: Duration) {
    let file = File::options().write(true).open(path).unwrap();
    let times = FileTimes::new().set_modified(SystemTime::now() - age);
    file.set_times(times).unwrap();
}

impl Drop for Home {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn copy(from: &Path, to: &Path) {
    fs::create_dir_all(to).unwrap();
    for entry in fs::read_dir(from).unwrap() {
        let path = entry.unwrap().path();
        let to = to.join(path.file_name().unwrap());
        if path.is_dir() {
            copy(&path, &to);
        } else {
            // Not `fs::copy`, which would keep a read-only checkout's permissions.
            fs::write(to, fs::read(path).unwrap()).unwrap();
        }
    }
}

/// A `message` entry.
pub fn message(id: &str, parent: Option<&str>, message: Value) -> Value {
    json!({
        "type": "message",
        "id": id,
        "parentId": parent,
        "timestamp": "2026-12-20T18:05:08.000Z",
        "message": message,
    })
}

pub fn user(id: &str, parent: Option<&str>, text: &str) -> Value {
    message(
        id,
        parent,
        json!({"role": "user", "content": text, "timestamp": 1}),
    )
}

pub fn assistant(id: &str, parent: &str, stop: &str, content: Value) -> Value {
    let body = json!({
        "role": "assistant",
        "content": content,
        "provider": "scripted",
        "model": "small",
        "stopReason": stop,
        "timestamp": 2,
    });
    message(id, Some(parent), body)
}

pub fn answer(id: &str, parent: &str, text: &str) -> Value {
    assistant(id, parent, "stop", json!([{"type": "text", "text": text}]))
}

/// An assistant message that calls `bash`.
pub fn call(id: &str, parent: &str, call: &str) -> Value {
    let block = json!({
        "type": "toolCall",
        "id": call,
        "name": "bash",
        "arguments": {"command": "ls"},
    });
    assistant(id, parent, "toolUse", json!([block]))
}

pub fn tool_result(id: &str, parent: &str, call: &str, text: &str) -> Value {
    let body = json!({
        "role": "toolResult",
        "toolCallId": call,
        "toolName": "bash",
        "content": [{"type": "text", "text": text}],
        "isError": false,
        "timestamp": 3,
    });
    message(id, Some(parent), body)
}
