//! How pi's tools show up in Harness events.

use serde_json::Value;

use crate::event::{EventKind, ToolCallId, ToolKind};

/// The event that a call started.
pub(super) fn started(call_id: &str, tool_name: String, input: Value) -> EventKind {
    EventKind::ToolCallStarted {
        call_id: ToolCallId::new(call_id),
        tool_kind: kind(&tool_name),
        title: title(&tool_name, &input),
        tool_name,
        input,
    }
}

/// The coarse category of a tool.
pub(super) fn kind(name: &str) -> ToolKind {
    match name {
        "bash" | "powershell" => ToolKind::Command,
        "edit" | "write" => ToolKind::Edit,
        "ls" | "read" => ToolKind::Read,
        "find" | "grep" => ToolKind::Search,
        _ if name.starts_with("mcp__") => ToolKind::Mcp,
        _ => ToolKind::Other,
    }
}

/// A one-line title: what a built-in tool is called with, or else the tool's name. Another tool
/// can use the same argument names for anything, such as a whole document.
pub(super) fn title(name: &str, args: &Value) -> String {
    let argument = match kind(name) {
        ToolKind::Command => "command",
        ToolKind::Edit | ToolKind::Read => "path",
        ToolKind::Search => "pattern",
        ToolKind::Mcp | ToolKind::Other => return name.to_owned(),
    };
    args.get(argument)
        .and_then(Value::as_str)
        .and_then(|value| value.trim().lines().next())
        .filter(|title| !title.is_empty())
        .unwrap_or(name)
        .to_owned()
}

/// The text of a tool result, partial or not.
pub(super) fn output_text(result: &Value) -> String {
    let blocks = result.get("content").and_then(Value::as_array);
    let texts: Vec<&str> = blocks
        .into_iter()
        .flatten()
        .filter_map(|block| block.get("text")?.as_str())
        .collect();
    texts.join("\n")
}

/// What `current` adds to `previous`, both being a tool's output so far. `None` means that
/// `current` isn't a continuation.
///
/// A shell tool's output is cut off at the start once it gets long, so there `current` can also
/// go on from the end of `previous`, or from after it.
pub(super) fn added<'a>(name: &str, previous: &str, current: &'a str) -> Option<&'a str> {
    if let Some(added) = current.strip_prefix(previous) {
        return Some(added);
    }
    (kind(name) == ToolKind::Command).then(|| &current[overlap(previous, current)..])
}

/// The length of the longest start of `next` that `text` ends with.
fn overlap(text: &str, next: &str) -> usize {
    let next = next.as_bytes();
    // How long the longest start of `next` is that `next[..=at]` ends with, itself aside.
    let mut borders = vec![0; next.len()];
    let extend = |borders: &[usize], mut length: usize, byte: u8| {
        while length > 0 && next.get(length) != Some(&byte) {
            length = borders[length - 1];
        }
        length + usize::from(next.get(length) == Some(&byte))
    };
    for at in 1..next.len() {
        borders[at] = extend(&borders, borders[at - 1], next[at]);
    }
    text.bytes()
        .fold(0, |length, byte| extend(&borders, length, byte))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn output_goes_on_from_what_was_there_before() {
        assert_eq!(added("read", "one\n", "one\ntwo\n"), Some("two\n"));
        assert_eq!(added("read", "", "one"), Some("one"));
        assert_eq!(added("read", "1 of 3", "2 of 3"), None);
    }

    #[test]
    fn shell_output_that_lost_its_start_goes_on_from_the_overlap() {
        assert_eq!(added("bash", "a\nb\nc\n", "b\nc\nd\n"), Some("d\n"));
        assert_eq!(added("bash", "aab", "abaab"), Some("aab"));
        assert_eq!(added("bash", "é\nü\n", "ü\nß\n"), Some("ß\n"));
        assert_eq!(added("bash", "old", "new"), Some("new"));
        assert_eq!(added("bash", "a\nb\n", "b\n"), Some(""));
        assert_eq!(added("bash", "a\nb\n", ""), Some(""));
    }
}
