//! How Claude's tools show up in Harness events.

use serde_json::Value;

use crate::event::{PlanContent, ToolKind};

use super::requests::PLAN_TOOL;

/// The coarse category of a tool.
pub(super) fn kind(name: &str) -> ToolKind {
    match name {
        "Bash" | "Monitor" | "PowerShell" => ToolKind::Command,
        "Edit" | "MultiEdit" | "NotebookEdit" | "Write" => ToolKind::Edit,
        "ListMcpResourcesTool"
        | "Read"
        | "ReadMcpResourceDirTool"
        | "ReadMcpResourceTool"
        | "WebFetch" => ToolKind::Read,
        "Glob" | "Grep" | "LSP" | "ToolSearch" | "WebSearch" => ToolKind::Search,
        _ if name.starts_with("mcp__") => ToolKind::Mcp,
        _ => ToolKind::Other,
    }
}

/// The plan that a call hands over, if it is one that ends plan mode.
pub(super) fn plan(name: &str, input: &Value) -> Option<PlanContent> {
    let text = input["plan"].as_str().filter(|_| name == PLAN_TOOL)?;
    Some(PlanContent::Markdown {
        text: text.to_owned(),
    })
}

/// A one-line title: what the call's input says it is about, or else the tool's name.
pub(super) fn title(name: &str, input: &Value) -> String {
    /// Fields of Claude's built-in tools, the most descriptive first.
    const FIELDS: &[&str] = &[
        "description",
        "file_path",
        "notebook_path",
        "pattern",
        "query",
        "url",
        "command",
        "skill",
    ];
    // An MCP tool can use the same field names for anything, such as a whole document.
    if kind(name) == ToolKind::Mcp {
        return name.to_owned();
    }
    FIELDS
        .iter()
        .filter_map(|field| input.get(field)?.as_str()?.trim().lines().next())
        .find(|title| !title.is_empty())
        .unwrap_or(name)
        .to_owned()
}

/// The text of a `tool_result`'s content, which is a string or an array of blocks.
pub(super) fn output_text(content: &Value) -> String {
    match content {
        Value::String(text) => text.clone(),
        Value::Array(blocks) => {
            let texts: Vec<&str> = blocks
                .iter()
                .filter_map(|block| block.get("text")?.as_str())
                .collect();
            texts.join("\n")
        }
        _ => String::new(),
    }
}
