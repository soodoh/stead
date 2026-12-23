//! How Codex's tools show up in Harness events.

use serde_json::Value;

use crate::event::ToolKind;

/// The tool's name, with its server for an MCP tool, whose namespace is `mcp__<server>`.
pub(super) fn name(name: &Value, namespace: &Value) -> String {
    let name = name.as_str().unwrap_or_default();
    match namespace.as_str() {
        Some(server) if server.starts_with("mcp__") => {
            format!("{}__{name}", server.trim_end_matches('_'))
        }
        _ => name.to_owned(),
    }
}

/// The coarse category of a tool.
pub(super) fn kind(name: &str) -> ToolKind {
    match name {
        "exec" | "exec_command" | "local_shell" | "shell" | "shell_command" | "write_stdin" => {
            ToolKind::Command
        }
        "apply_patch" => ToolKind::Edit,
        "list_mcp_resource_templates"
        | "list_mcp_resources"
        | "read_mcp_resource"
        | "view_image" => ToolKind::Read,
        "tool_search" | "web_search" => ToolKind::Search,
        _ if name.starts_with("mcp__") => ToolKind::Mcp,
        _ => ToolKind::Other,
    }
}

/// A one-line title: what the call's input says it is about, or else the tool's name.
pub(super) fn title(name: &str, input: &Value) -> String {
    /// Fields of Codex's built-in tools, the most descriptive first.
    const FIELDS: &[&str] = &["cmd", "command", "path", "query", "url"];
    // An MCP tool can use the same field names for anything, such as a whole document.
    if kind(name) == ToolKind::Mcp {
        return name.to_owned();
    }
    FIELDS
        .iter()
        .filter_map(|field| match input.get(field)? {
            Value::String(text) => Some(text.clone()),
            // A shell command as its arguments.
            Value::Array(words) => {
                let words: Vec<&str> = words.iter().filter_map(Value::as_str).collect();
                Some(words.join(" "))
            }
            _ => None,
        })
        .filter_map(|text| text.trim().lines().next().map(str::to_owned))
        .find(|title| !title.is_empty())
        .unwrap_or_else(|| name.to_owned())
}

/// Whether a command's output says it exited with an error. A recent Codex writes a header
/// before the output, and an older one a JSON object with the exit code.
pub(super) fn exited_with_an_error(output: &str) -> bool {
    if let Some((header, _)) = output.split_once("\nOutput:\n") {
        return header
            .lines()
            .find_map(|line| line.strip_prefix("Process exited with code "))
            .is_some_and(|code| code.trim() != "0");
    }
    serde_json::from_str::<Value>(output).is_ok_and(|output| {
        output["metadata"]["exit_code"]
            .as_i64()
            .is_some_and(|code| code != 0)
    })
}
