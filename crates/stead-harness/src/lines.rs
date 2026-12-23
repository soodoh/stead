//! Splits a Harness's output into lines, keeping the unfinished one across reads and restarts.

use serde::{Deserialize, Serialize};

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
