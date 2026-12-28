//! The ten v1 MCP tools on the `stead` server (ADR 0012).
//!
//! All ten are loaded upfront, annotated `readOnlyHint: true`, `destructiveHint: false`,
//! `openWorldHint: false` with an explicit `idempotentHint`, and pre-approved by name. Steady
//! enforces each tool's declared [`ToolKind`](super::policy::ToolKind) and visibility via the
//! pure [`policy`](super::policy) module.
//!
//! Concrete tool handlers are implemented by follow-on tickets (#291, #292, #293, #473, #477,
//! #505) and plugged into [`v1_registry`].

use std::sync::Arc;

use serde_json::{Value, json};

use super::policy::{WriteIntent, v1_tool_policy};
use super::registry::{
    DescriptionSource, MAX_DESCRIPTION_CHARS, ToolAnnotations, ToolDefinition, ToolGroup,
    ToolRegistry, fn_handler,
};
use super::result::ToolResult;
use crate::model_options::EFFORT;
use crate::profile::Profiles;
use crate::settings::sections::OptionValue;

/// CLI command named at the end of `delegate_task`'s description when the full Harness profile
/// list does not fit within [`MAX_DESCRIPTION_CHARS`].
pub const PROFILES_CLI_COMMAND: &str = "stead config get profiles";

const DELEGATE_TASK_GUIDANCE: &str = "Start an isolated Delegated thread with only `task` (no \
parent history), or pass `taskId` to send a follow-up to your direct child. Do not poll: you are \
woken when children finish, fail, or ask a question. Omit `profile` to use yours; \
`isolation: \"worktree\"` needs a branch and is refused in plan mode.";

/// Summary of one available Harness profile rendered in `delegate_task`'s description.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProfileSummary {
    /// Profile slug passed as `delegate_task`'s `profile` argument.
    pub slug: String,
    /// Harness id (for example `claude`, `pi`, `agy`, `codex`).
    pub harness: String,
    /// Default model configured for this profile, if known.
    pub default_model: Option<String>,
    /// Default effort configured for this profile, if known.
    pub default_effort: Option<String>,
}

impl ProfileSummary {
    /// Collects the currently available Harness profiles from `profiles` (those that are enabled
    /// and runnable), applying global `threads.default_model`.
    pub fn from_profiles(profiles: &Profiles) -> Vec<Self> {
        Self::from_profiles_for(profiles, None)
    }

    /// Collects the currently available Harness profiles from `profiles`, applying any
    /// `threads.default_model` override for `project_path`.
    pub fn from_profiles_for(profiles: &Profiles, project_path: Option<&str>) -> Vec<Self> {
        let default_model = profiles.threads_for(project_path).default_model.as_ref();
        profiles
            .all_offered()
            .into_iter()
            .map(|profile| {
                let matching_default = default_model.filter(|d| d.profile == profile.slug);
                let model = matching_default.and_then(|d| d.model.clone());
                let effort = matching_default.and_then(|d| match d.options.get(EFFORT) {
                    Some(OptionValue::Choice(effort)) => Some(effort.clone()),
                    _ => None,
                });
                Self {
                    slug: profile.slug,
                    harness: profile.harness.id.to_owned(),
                    default_model: model,
                    default_effort: effort,
                }
            })
            .collect()
    }

    fn format_line(&self) -> String {
        let mut details = vec![self.harness.clone()];
        if let Some(model) = &self.default_model {
            details.push(model.clone());
        }
        if let Some(effort) = &self.default_effort {
            details.push(format!("effort: {effort}"));
        }
        format!("- {} ({})", self.slug, details.join(", "))
    }
}

/// Renders `delegate_task`'s description with guidance first and the available Harness profiles
/// after it, capping the result to [`MAX_DESCRIPTION_CHARS`] characters and ending with
/// [`PROFILES_CLI_COMMAND`] when the full profile list does not fit.
pub fn format_delegate_task_description(profiles: &[ProfileSummary]) -> String {
    format_delegate_task_description_within(profiles, usize::MAX)
}

/// Renders `delegate_task`'s description within both [`MAX_DESCRIPTION_CHARS`] characters and
/// `max_json_bytes` of JSON-encoded string length (including enclosing quotes and escapes).
pub fn format_delegate_task_description_within(
    profiles: &[ProfileSummary],
    max_json_bytes: usize,
) -> String {
    let fits = |text: &str| {
        text.chars().count() <= MAX_DESCRIPTION_CHARS
            && serde_json::to_string(text)
                .expect("string serializes")
                .len()
                <= max_json_bytes
    };

    if profiles.is_empty() {
        let empty = format!("{DELEGATE_TASK_GUIDANCE}\n\nAvailable profiles: none.");
        return if fits(&empty) {
            empty
        } else {
            clamp_to_json_budget(&empty, max_json_bytes)
        };
    }

    let header = format!("{DELEGATE_TASK_GUIDANCE}\n\nAvailable profiles:");
    let lines: Vec<String> = profiles.iter().map(ProfileSummary::format_line).collect();

    let mut full = header.clone();
    for line in &lines {
        full.push('\n');
        full.push_str(line);
    }
    if fits(&full) {
        return full;
    }

    let footer = format!("\nMore profiles: run `{PROFILES_CLI_COMMAND}`.");
    let mut truncated = header;
    for line in &lines {
        let mut candidate = truncated.clone();
        candidate.push('\n');
        candidate.push_str(line);
        candidate.push_str(&footer);
        if !fits(&candidate) {
            break;
        }
        truncated.push('\n');
        truncated.push_str(line);
    }
    truncated.push_str(&footer);
    if fits(&truncated) {
        return truncated;
    }

    let compact = format!("More profiles: run `{PROFILES_CLI_COMMAND}`.");
    if fits(&compact) {
        return compact;
    }
    clamp_to_json_budget(&compact, max_json_bytes)
}

/// Keeps the longest valid UTF-8 prefix of `text` whose character count is at most
/// [`MAX_DESCRIPTION_CHARS`] and whose JSON-encoded length (including enclosing quotes and
/// escapes) is at most `max_json_bytes`.
fn clamp_to_json_budget(text: &str, max_json_bytes: usize) -> String {
    let mut out = String::new();
    for ch in text.chars().take(MAX_DESCRIPTION_CHARS) {
        out.push(ch);
        if serde_json::to_string(&out)
            .expect("string serializes")
            .len()
            > max_json_bytes
        {
            out.pop();
            break;
        }
    }
    out
}

/// Builds a [`ToolRegistry`] containing all ten v1 Stead MCP tools.
pub fn v1_registry() -> ToolRegistry {
    let mut registry = ToolRegistry::new();

    registry.register(v1_tool(
        "submit_output",
        false,
        DescriptionSource::Static(
            "Submit the workflow step's structured result, validated against the schema in your \
             brief. Call once when done; resubmit if validation reports mismatches."
                .to_owned(),
        ),
        json!({
            "type": "object",
            "properties": {
                "value": {}
            },
            "required": ["value"]
        }),
        None,
    ));

    registry.register(v1_tool(
        "link",
        true,
        DescriptionSource::Static(
            "Link every issue and PR you work on or file to this Thread. Takes an issue or PR \
             URL."
                .to_owned(),
        ),
        json!({
            "type": "object",
            "properties": {
                "url": { "type": "string" }
            },
            "required": ["url"]
        }),
        None,
    ));

    registry.register(v1_tool(
        "unlink",
        true,
        DescriptionSource::Static("Remove an issue or PR link from this Thread by URL.".to_owned()),
        json!({
            "type": "object",
            "properties": {
                "url": { "type": "string" }
            },
            "required": ["url"]
        }),
        None,
    ));

    registry.register(v1_tool(
        "send_to_user",
        false,
        DescriptionSource::Static(
            "Show the user a Markdown message (max 32 KB) verbatim before your turn ends—for a \
             draft, a code block, or context a question refers to. Do not repeat it in your \
             final reply."
                .to_owned(),
        ),
        json!({
            "type": "object",
            "properties": {
                "message": { "type": "string" }
            },
            "required": ["message"]
        }),
        None,
    ));

    registry.register(v1_tool(
        "request_secret",
        false,
        DescriptionSource::Static(
            "Ask the user for a password, token, or secret instead of asking in chat; returns \
             private file paths (or pending with an id to recheck). Never print a secret file's \
             contents, and delete it when done."
                .to_owned(),
        ),
        json!({
            "type": "object",
            "properties": {
                "id": { "type": "string" },
                "reason": { "type": "string" },
                "fields": {
                    "type": "array",
                    "items": {
                        "type": "object",
                        "properties": {
                            "name": { "type": "string" },
                            "label": { "type": "string" },
                            "visible": { "type": "boolean" },
                            "optional": { "type": "boolean" }
                        },
                        "required": ["name", "label"]
                    }
                },
                "url": { "type": "string" }
            }
        }),
        None,
    ));

    registry.register(v1_tool(
        "thread_read",
        true,
        DescriptionSource::Static(
            "Read any Thread's summary, folded items page, or full item (defaults to this \
             Thread). Pass offset to continue a truncated item."
                .to_owned(),
        ),
        json!({
            "type": "object",
            "properties": {
                "thread": { "type": "string" },
                "view": { "type": "string", "enum": ["summary", "items", "item"] },
                "item": { "type": "string" },
                "before": { "type": "string" },
                "limit": { "type": "integer" },
                "offset": { "type": "integer" }
            },
            "required": ["view"]
        }),
        None,
    ));

    registry.register(v1_tool(
        "delegate_task",
        false,
        DescriptionSource::Dynamic(Arc::new(format_delegate_task_description_within)),
        json!({
            "type": "object",
            "properties": {
                "task": { "type": "string" },
                "title": { "type": "string" },
                "taskId": { "type": "string" },
                "profile": { "type": "string" },
                "model": { "type": "string" },
                "effort": { "type": "string" },
                "isolation": { "type": "string", "enum": ["worktree"] }
            },
            "required": ["task"]
        }),
        Some(Arc::new(|args| {
            let is_follow_up = args
                .get("taskId")
                .and_then(Value::as_str)
                .is_some_and(|id| !id.trim().is_empty());
            let creates_worktree =
                args.get("isolation").and_then(Value::as_str) == Some("worktree");
            WriteIntent {
                delegates: !is_follow_up,
                creates_worktree,
                allowed_in_plan_mode: true,
                requested_access_level: None,
                requested_plan_mode: None,
            }
        })),
    ));

    registry.register(v1_tool(
        "task_status",
        true,
        DescriptionSource::Static(
            "Check a direct child Delegated thread's state, open question, or final reply. Do not \
             poll: you are woken automatically. `wait` blocks at most 45 s; pass `offset` to \
             continue a truncated reply."
                .to_owned(),
        ),
        json!({
            "type": "object",
            "properties": {
                "taskId": { "type": "string" },
                "wait": { "type": "boolean" },
                "offset": { "type": "integer" }
            },
            "required": ["taskId"]
        }),
        None,
    ));

    registry.register(v1_tool(
        "task_answer",
        false,
        DescriptionSource::Static(
            "Answer an open question on your direct child Delegated thread. Never answers \
             approvals or secret requests."
                .to_owned(),
        ),
        json!({
            "type": "object",
            "properties": {
                "taskId": { "type": "string" },
                "questionId": { "type": "string" },
                "answers": {
                    "type": "array",
                    "items": {
                        "type": "object",
                        "properties": {
                            "promptId": { "type": "string" },
                            "choices": { "type": "array", "items": { "type": "string" } },
                            "other": { "type": "string" }
                        },
                        "required": ["promptId"]
                    }
                }
            },
            "required": ["taskId", "questionId", "answers"]
        }),
        None,
    ));

    registry.register(v1_tool(
        "task_cancel",
        true,
        DescriptionSource::Static(
            "Stop a direct child Delegated thread, its Background work, and every Delegated \
             thread below it."
                .to_owned(),
        ),
        json!({
            "type": "object",
            "properties": {
                "taskId": { "type": "string" }
            },
            "required": ["taskId"]
        }),
        None,
    ));

    registry
}

fn v1_tool(
    name: &'static str,
    idempotent_hint: bool,
    description: DescriptionSource,
    input_schema: Value,
    write_intent: Option<super::registry::WriteIntentExtractor>,
) -> ToolDefinition {
    let policy = v1_tool_policy(name).expect("v1 tool must exist in V1_TOOL_POLICIES");
    ToolDefinition {
        name: name.to_owned(),
        kind: policy.kind,
        visibility: policy.visibility,
        group: ToolGroup::Core,
        always_load: true,
        pre_approved: true,
        annotations: ToolAnnotations {
            read_only_hint: true,
            destructive_hint: false,
            idempotent_hint,
            open_world_hint: false,
        },
        input_schema,
        description,
        write_intent,
        handler: fn_handler(move |_, _| {
            ToolResult::error(format!("`{name}` is not implemented yet"))
        }),
    }
}
