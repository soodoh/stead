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
        "container.exec" | "exec" | "exec_command" | "local_shell" | "shell" | "shell_command"
        | "write_stdin" => ToolKind::Command,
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

/// The tool name given to a command that the user ran with `!`.
pub(super) const USER_SHELL: &str = "user_shell";

/// Whether the output of a call to the tool `name` says that it failed. Rollouts often say it
/// nowhere else.
///
/// Before what a command or a patch printed, Codex writes a header with the exit code. An older
/// one writes a JSON object with the code instead. A call that never ran, or that was stopped,
/// gets a fixed text. Any other output counts as a success. What an MCP tool or the user's own
/// command printed is never searched, since those words can be about anything there.
pub(super) fn says_it_failed(name: &str, output: &str) -> bool {
    /// How the output of any of Codex's tools starts if the call failed.
    const FAILED: &[&str] = &[
        "Script failed\n",
        "aborted by user after ",
        "failed to parse function arguments: ",
        "unsupported call: ",
        "Command blocked by PreToolUse hook: ",
        "Tool call blocked by PreToolUse hook: ",
    ];
    /// The same for a command or a patch.
    const NOT_RUN: &[&str] = &[
        "exec command rejected by user",
        "exec_command failed",
        "execution error: ",
        "write_stdin failed: ",
        "write_stdin rejected: ",
        "write_stdin approval failed: ",
        "patch rejected",
        "apply_patch verification failed: ",
        "approval policy is ",
        "Network access to ",
    ];
    let kind = kind(name);
    if kind == ToolKind::Mcp || name == USER_SHELL {
        return false;
    }
    let starts_with = |texts: &[&str]| texts.iter().any(|text| output.starts_with(text));
    if starts_with(FAILED) {
        return true;
    }
    matches!(kind, ToolKind::Command | ToolKind::Edit)
        && (starts_with(NOT_RUN)
            || forbidden_by_policy(output)
            || aborted_command(output)
            || nonzero_exit(output))
}

/// Whether `output` is "`<command>` rejected: <reason>".
fn forbidden_by_policy(output: &str) -> bool {
    output.starts_with('`') && output.contains("` rejected: ")
}

/// Whether `output` is what a shell tool returns for a command that the user stopped.
fn aborted_command(output: &str) -> bool {
    output
        .strip_prefix("Wall time: ")
        .and_then(|rest| rest.split_once('\n'))
        .is_some_and(|(_, rest)| rest == "aborted by user")
}

/// Whether `output` holds an exit code other than 0, outside of what the command printed.
fn nonzero_exit(output: &str) -> bool {
    if let Some((header, _)) = output.split_once("\nOutput:\n") {
        return header
            .lines()
            .find_map(|line| {
                line.strip_prefix("Exit code: ")
                    .or_else(|| line.strip_prefix("Process exited with code "))
            })
            .is_some_and(|code| code.trim() != "0");
    }
    serde_json::from_str::<Value>(output).is_ok_and(|output| {
        output["metadata"]["exit_code"]
            .as_i64()
            .is_some_and(|code| code != 0)
    })
}
