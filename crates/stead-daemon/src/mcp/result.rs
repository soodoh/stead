//! Shared 8 KB UTF-8 result cap and offset paging for MCP tools (ADR 0012).
//!
//! Every MCP tool result is capped at [`MAX_RESULT_BYTES`] (8 KB) of UTF-8. Tools that return
//! large bodies (`thread_read`, `task_status`, etc.) can call [`slice_utf8`] directly with the
//! caller's `offset`, and [`enforce_limit`] guarantees the cap on every tool response even when
//! a handler returns an uncapped string.

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

/// Maximum UTF-8 byte length of any MCP tool result (8 KB, ADR 0012).
pub const MAX_RESULT_BYTES: usize = 8 * 1024;

/// A slice of a larger UTF-8 string bounded to a byte limit.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SlicedText {
    /// Final text ready to return: the body slice plus a truncation notice when cut.
    pub text: String,
    /// Byte length of the uncut body prefix inside [`text`](Self::text).
    body_len: usize,
    /// Whether the text was cut short.
    pub truncated: bool,
    /// Byte offset into the original text to pass on the next call, or `None` when the end was
    /// reached.
    pub next_offset: Option<usize>,
    /// Total UTF-8 byte length of the original text.
    pub total_bytes: usize,
}

impl SlicedText {
    /// The slice of the original text before any appended truncation notice.
    pub fn body(&self) -> &str {
        &self.text[..self.body_len]
    }
}

/// Slices `full` starting at byte `offset` so the returned [`SlicedText::text`] is at most
/// `max_bytes` bytes of valid UTF-8.
///
/// - Always cuts on a UTF-8 character boundary.
/// - Snaps a mid-character `offset` safely down to a character boundary.
/// - When cut, appends a notice stating that the output was truncated and naming the exact
///   `offset` to read on from.
pub fn slice_utf8(full: &str, offset: usize, max_bytes: usize) -> SlicedText {
    let total_bytes = full.len();
    let start = full.floor_char_boundary(offset.min(total_bytes));
    let remaining = &full[start..];

    if remaining.len() <= max_bytes {
        return SlicedText {
            body_len: remaining.len(),
            text: remaining.to_owned(),
            truncated: false,
            next_offset: None,
            total_bytes,
        };
    }

    let mut cut = remaining.floor_char_boundary(max_bytes);
    loop {
        let next_offset = start + cut;
        let notice = cut_notice(next_offset, total_bytes);
        if cut + notice.len() <= max_bytes {
            let mut text = String::with_capacity(cut + notice.len());
            text.push_str(&remaining[..cut]);
            text.push_str(&notice);
            return SlicedText {
                text,
                body_len: cut,
                truncated: true,
                next_offset: Some(next_offset),
                total_bytes,
            };
        }
        if cut == 0 {
            let end = notice.floor_char_boundary(max_bytes);
            return SlicedText {
                text: notice[..end].to_owned(),
                body_len: 0,
                truncated: true,
                next_offset: Some(start),
                total_bytes,
            };
        }
        let target = max_bytes.saturating_sub(notice.len()).min(cut - 1);
        cut = remaining.floor_char_boundary(target);
    }
}

fn cut_notice(next_offset: usize, total_bytes: usize) -> String {
    format!(
        "\n[truncated at {next_offset} of {total_bytes} bytes; pass offset={next_offset} to read more]"
    )
}

/// One content block inside an MCP [`ToolResult`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ToolContent {
    /// Plain UTF-8 text returned to the model.
    Text {
        /// The text content.
        text: String,
    },
}

/// Result returned by an MCP tool handler.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ToolResult {
    /// Content blocks returned by the tool.
    pub content: Vec<ToolContent>,
    /// Whether the tool call failed or was refused.
    pub is_error: bool,
}

impl ToolResult {
    /// A successful single-text tool result.
    pub fn text(text: impl Into<String>) -> Self {
        Self {
            content: vec![ToolContent::Text { text: text.into() }],
            is_error: false,
        }
    }

    /// A tool error result carrying a refusal or failure reason.
    pub fn error(reason: impl Into<String>) -> Self {
        Self {
            content: vec![ToolContent::Text {
                text: reason.into(),
            }],
            is_error: true,
        }
    }

    /// Serializes this result into the MCP `tools/call` `result` JSON object.
    pub fn to_json(&self) -> Value {
        json!({
            "content": self.content,
            "isError": self.is_error,
        })
    }
}

/// Enforces that the total UTF-8 byte length of `result`'s text content is at most `max_bytes`.
pub fn enforce_limit(mut result: ToolResult, max_bytes: usize) -> ToolResult {
    let total: usize = result
        .content
        .iter()
        .map(|ToolContent::Text { text }| text.len())
        .sum();
    if total <= max_bytes {
        return result;
    }

    let combined = if result.content.len() == 1 {
        let ToolContent::Text { text } = result.content.remove(0);
        text
    } else {
        result
            .content
            .into_iter()
            .map(|ToolContent::Text { text }| text)
            .collect::<Vec<_>>()
            .join("\n")
    };

    let sliced = slice_utf8(&combined, 0, max_bytes);
    ToolResult {
        content: vec![ToolContent::Text { text: sliced.text }],
        is_error: result.is_error,
    }
}
