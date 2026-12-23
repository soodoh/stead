//! How agy's tools show up in Harness events.

use serde_json::Value;

use crate::event::ToolKind;

/// The coarse category of a tool.
pub(super) fn kind(name: &str) -> ToolKind {
    match name {
        "bash" | "run_command" => ToolKind::Command,
        "edit_file" | "write_file" => ToolKind::Edit,
        "read_file" => ToolKind::Read,
        "search_web" | "tool_search" => ToolKind::Search,
        "call_mcp_tool" => ToolKind::Mcp,
        _ if name.starts_with("mcp_") => ToolKind::Mcp,
        _ => ToolKind::Other,
    }
}

/// A one-line title: what the call's arguments say it is about, or else the tool's name.
pub(super) fn title(name: &str, args: &Value) -> String {
    /// Arguments of agy's own tools, the most descriptive first.
    const FIELDS: &[&str] = &[
        "toolSummary",
        "Path",
        "CommandLine",
        "query",
        "ToolName",
        "Role",
    ];
    // An MCP server's own arguments can hold anything, but agy adds the summary itself.
    let fields = if name.starts_with("mcp_") {
        &FIELDS[..1]
    } else {
        FIELDS
    };
    fields
        .iter()
        .filter_map(|field| args.get(field)?.as_str()?.trim().lines().next())
        .find(|title| !title.is_empty())
        .unwrap_or(name)
        .to_owned()
}
