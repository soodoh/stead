//! How Copilot's tools show up in Harness events.

use serde_json::Value;

use crate::event::ToolKind;

/// The coarse category of a tool of Copilot's own. An MCP tool is told apart by its event.
pub(super) fn kind(name: &str) -> ToolKind {
    match name {
        "bash" | "powershell" | "read_bash" | "read_powershell" | "stop_bash"
        | "stop_powershell" | "write_bash" | "write_powershell" => ToolKind::Command,
        "apply_patch" | "create" | "edit" | "str_replace_editor" => ToolKind::Edit,
        "view" | "web_fetch" => ToolKind::Read,
        "glob" | "grep" | "lexical_code_search" | "rg" | "semantic_code_search" | "web_search" => {
            ToolKind::Search
        }
        _ => ToolKind::Other,
    }
}

/// A one-line title: what the call's input says it is about, or else the tool's name.
pub(super) fn title(name: &str, input: &Value) -> String {
    /// Fields of Copilot's own tools, the most descriptive first.
    const FIELDS: &[&str] = &[
        "description",
        "path",
        "pattern",
        "query",
        "url",
        "command",
        "skill",
    ];
    FIELDS
        .iter()
        .filter_map(|field| input.get(field)?.as_str()?.trim().lines().next())
        .find(|title| !title.is_empty())
        .unwrap_or(name)
        .to_owned()
}
