//! JSON lines, which Harnesses speak over their stdio: splitting output into lines, keeping
//! the unfinished one across reads and restarts, and parsing and writing them.

use serde::{Deserialize, Serialize};
use serde_json::Value;

/// The bytes of the line the Harness has not finished writing yet.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(from = "SavedLine", into = "SavedLine")]
pub(crate) struct LineBuffer {
    partial: Vec<u8>,
}

impl LineBuffer {
    /// Adds `bytes` and returns every line they complete, without its newline.
    pub(crate) fn push(&mut self, bytes: &[u8]) -> Vec<Vec<u8>> {
        let mut lines = Vec::new();
        let mut rest = bytes;
        while let Some(newline) = rest.iter().position(|&byte| byte == b'\n') {
            self.partial.extend_from_slice(&rest[..newline]);
            lines.push(self.take());
            rest = &rest[newline + 1..];
        }
        self.partial.extend_from_slice(rest);
        lines
    }

    /// Empties the buffer and returns the unfinished line.
    pub(crate) fn take(&mut self) -> Vec<u8> {
        std::mem::take(&mut self.partial)
    }
}

/// How a [`LineBuffer`] is saved. A line can be megabytes long (a tool result, for example)
/// and JSON spends several bytes per number, so only bytes that aren't text, such as a
/// character cut in half by a read, are saved as numbers.
#[derive(Serialize, Deserialize)]
struct SavedLine {
    text: String,
    rest: Vec<u8>,
}

impl From<LineBuffer> for SavedLine {
    fn from(buffer: LineBuffer) -> Self {
        let mut partial = buffer.partial;
        let text_len = match std::str::from_utf8(&partial) {
            Ok(text) => text.len(),
            Err(err) => err.valid_up_to(),
        };
        let rest = partial.split_off(text_len);
        Self {
            text: String::from_utf8_lossy(&partial).into_owned(),
            rest,
        }
    }
}

impl From<SavedLine> for LineBuffer {
    fn from(saved: SavedLine) -> Self {
        let mut partial = saved.text.into_bytes();
        partial.extend(saved.rest);
        Self { partial }
    }
}

/// Parses one line, or returns `None` if it isn't JSON.
pub(crate) fn parse(line: &[u8]) -> Option<Value> {
    serde_json::from_slice(line)
        .or_else(|_| serde_json::from_slice(&replace_lone_surrogates(line)))
        .ok()
}

/// Replaces escaped UTF-16 surrogates that have no partner with U+FFFD.
///
/// JavaScript writes one when text was cut in the middle of a pair, as when a long tool
/// output is truncated inside an emoji, and `serde_json` refuses the whole line for it.
fn replace_lone_surrogates(line: &[u8]) -> Vec<u8> {
    let escaped_unit = |at: usize| {
        let digits = line.get(at..at + 6)?.strip_prefix(b"\\u")?;
        u16::from_str_radix(std::str::from_utf8(digits).ok()?, 16).ok()
    };
    let mut fixed = Vec::with_capacity(line.len());
    let mut at = 0;
    while at < line.len() {
        let length = match escaped_unit(at) {
            Some(0xD800..=0xDBFF) if matches!(escaped_unit(at + 6), Some(0xDC00..=0xDFFF)) => 12,
            Some(0xD800..=0xDFFF) => {
                fixed.extend_from_slice(b"\\ufffd");
                at += 6;
                continue;
            }
            // Any other escape, taken whole so that an escaped backslash can't look like the start of one.
            _ if line[at] == b'\\' => 2,
            _ => 1,
        };
        let end = line.len().min(at + length);
        fixed.extend_from_slice(&line[at..end]);
        at = end;
    }
    fixed
}

/// One JSON line for a Harness's stdin. Its keys are sorted, as in the recorded transcripts,
/// which `serde_json` does by itself only without its `preserve_order` feature. The ACP crate
/// turns that on.
pub(crate) fn line(message: &Value) -> Vec<u8> {
    let mut message = message.clone();
    message.sort_all_objects();
    format!("{message}\n").into_bytes()
}
