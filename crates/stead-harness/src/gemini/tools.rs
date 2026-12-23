//! How Gemini CLI's tools show up in Harness events.

use serde_json::Value;

use crate::event::ToolKind;

/// The coarse category of a tool.
pub(super) fn kind(name: &str) -> ToolKind {
    match name {
        "run_shell_command" => ToolKind::Command,
        "replace" | "write_file" => ToolKind::Edit,
        "get_internal_docs" | "list_directory" | "list_mcp_resources" | "read_file"
        | "read_many_files" | "read_mcp_resource" | "web_fetch" => ToolKind::Read,
        "glob" | "google_web_search" | "grep_search" | "search_file_content" => ToolKind::Search,
        _ if name.starts_with("mcp_") => ToolKind::Mcp,
        _ => ToolKind::Other,
    }
}

/// A one-line title: what the call's arguments say it is about, or else the tool's name.
pub(super) fn title(name: &str, args: &Value) -> String {
    /// Arguments of Gemini CLI's built-in tools, the most descriptive first.
    const FIELDS: &[&str] = &[
        "description",
        "title",
        "file_path",
        "dir_path",
        "pattern",
        "query",
        "url",
        "command",
        "agent_name",
    ];
    // An MCP tool can use the same names for anything, such as a whole document.
    if kind(name) == ToolKind::Mcp {
        return name.to_owned();
    }
    FIELDS
        .iter()
        .filter_map(|field| args.get(field)?.as_str()?.trim().lines().next())
        .find(|title| !title.is_empty())
        .unwrap_or(name)
        .to_owned()
}
