//! The ten v1 MCP tools on the `stead` server (ADR 0012).
//!
//! All ten are loaded upfront, annotated `readOnlyHint: true`, `destructiveHint: false`,
//! `openWorldHint: false` with an explicit `idempotentHint`, and pre-approved by name. Steady
//! enforces each tool's declared [`ToolKind`](super::policy::ToolKind) and visibility via the
//! pure [`policy`](super::policy) module.
//!
//! Concrete tool handlers for `submit_output` (#291), `link` (#291), and `unlink` (#291) are
//! wired into [`v1_registry`]; the remaining handlers are implemented by follow-on tickets (#292,
//! #293, #473, #477, #505).

use std::sync::Arc;

use serde_json::{Value, json};
use stead_protocol::Timestamp;
use stead_protocol::thread_log::ThreadId;

use super::CallContext;
use super::policy::{WriteIntent, v1_tool_policy};
use super::registry::{
    DescriptionSource, MAX_DESCRIPTION_CHARS, ToolAnnotations, ToolDefinition, ToolGroup,
    ToolHandler, ToolRegistry, fn_handler,
};
use super::result::{MAX_RESULT_BYTES, ToolResult};
use crate::database::WriteTx;
use crate::database::links::{self, LinkedBy, UnlinkOutcome};
use crate::database::threads as db_threads;
use crate::database::workflows;
use crate::forge::{LinkKind, Reference};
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

    registry.register(v1_tool_with_handler(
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
        fn_handler(handle_submit_output),
    ));

    registry.register(v1_tool_with_handler(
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
        fn_handler(handle_link),
    ));

    registry.register(v1_tool_with_handler(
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
        fn_handler(handle_unlink),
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
    v1_tool_with_handler(
        name,
        idempotent_hint,
        description,
        input_schema,
        write_intent,
        fn_handler(move |_, _| ToolResult::error(format!("`{name}` is not implemented yet"))),
    )
}

fn v1_tool_with_handler(
    name: &'static str,
    idempotent_hint: bool,
    description: DescriptionSource,
    input_schema: Value,
    write_intent: Option<super::registry::WriteIntentExtractor>,
    handler: Arc<dyn ToolHandler>,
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
        handler,
    }
}

enum CallerWrite<T> {
    Missing,
    Archived,
    Done(T),
}

fn write_for_live_caller<T: Send + 'static>(
    ctx: &CallContext,
    tool_name: &str,
    operation: impl FnOnce(&mut WriteTx<'_>, &ThreadId, Timestamp) -> rusqlite::Result<T>
    + Send
    + 'static,
) -> Result<T, ToolResult> {
    let Some(services) = ctx.services.as_ref() else {
        return Err(ToolResult::error(format!(
            "Steady services are unavailable for `{tool_name}`"
        )));
    };
    let thread_id = ctx.thread_id.clone();
    let now = (services.clock)();
    let outcome = services.database.write(move |tx| {
        if db_threads::state(tx, &thread_id)?.is_none() {
            return Ok(CallerWrite::Missing);
        }
        if db_threads::is_archived(tx, &thread_id)? {
            return Ok(CallerWrite::Archived);
        }
        operation(tx, &thread_id, now).map(CallerWrite::Done)
    });
    match outcome {
        Ok(CallerWrite::Done(value)) => Ok(value),
        Ok(CallerWrite::Missing) => Err(ToolResult::error("calling Thread no longer exists")),
        Ok(CallerWrite::Archived) => {
            Err(ToolResult::error("archived Threads cannot call MCP tools"))
        }
        Err(err) => Err(ToolResult::error(format!(
            "failed to run `{tool_name}`: {err}"
        ))),
    }
}

fn handle_submit_output(ctx: &CallContext, arguments: Value) -> ToolResult {
    let Some(value) = arguments.get("value") else {
        return ToolResult::error("missing required argument `value`");
    };
    let value = value.clone();
    let outcome = match write_for_live_caller(ctx, "submit_output", move |tx, thread_id, now| {
        let Some(waiting) = workflows::waiting_agent_output(tx, thread_id)? else {
            return Ok(SubmitOutcome::NoWaitingStep);
        };
        let mismatches = match stead_engine::validate(&waiting.output_schema, &value) {
            Ok(mismatches) => mismatches,
            Err(err) => return Ok(SubmitOutcome::UnusableSchema(err)),
        };
        if !mismatches.is_empty() {
            return Ok(SubmitOutcome::Mismatches(mismatches));
        }
        workflows::record_agent_output(tx, thread_id, &value, now)?;
        Ok(SubmitOutcome::Accepted)
    }) {
        Ok(outcome) => outcome,
        Err(err) => return err,
    };
    match outcome {
        SubmitOutcome::Accepted => {
            ToolResult::text("Output accepted; it will be used when this Turn ends.")
        }
        SubmitOutcome::NoWaitingStep => {
            ToolResult::error("no workflow step is waiting for output on this Thread")
        }
        SubmitOutcome::UnusableSchema(err) => ToolResult::error(format!(
            "cannot validate output because the step has an {err}; do not retry—explain this \
             error in your reply"
        )),
        SubmitOutcome::Mismatches(mismatches) => {
            ToolResult::error(format_mismatches(&mismatches, MAX_RESULT_BYTES))
        }
    }
}

enum SubmitOutcome {
    Accepted,
    NoWaitingStep,
    UnusableSchema(stead_engine::SchemaError),
    Mismatches(Vec<stead_engine::Mismatch>),
}

fn omitted_footer(omitted: usize) -> String {
    let word = if omitted == 1 {
        "mismatch"
    } else {
        "mismatches"
    };
    format!("\n... and {omitted} more {word} left out")
}

/// Formats schema mismatches into a UTF-8 string of at most `max_bytes` bytes, keeping complete
/// mismatch lines when possible and stating how many mismatches were left out.
fn format_mismatches(mismatches: &[stead_engine::Mismatch], max_bytes: usize) -> String {
    let total = mismatches.len();
    let header = if total == 1 {
        "Output does not match the step's schema (1 mismatch):".to_owned()
    } else {
        format!("Output does not match the step's schema ({total} mismatches):")
    };

    let mut out = header;
    let mut included = 0usize;
    for (idx, mismatch) in mismatches.iter().enumerate() {
        let line = format!("\n- {mismatch}");
        let remaining = total - (idx + 1);
        let footer_len = if remaining > 0 {
            omitted_footer(remaining).len()
        } else {
            0
        };
        if out.len() + line.len() + footer_len <= max_bytes {
            out.push_str(&line);
            included += 1;
        } else {
            break;
        }
    }

    if included == 0 {
        let footer = if total > 1 {
            omitted_footer(total - 1)
        } else {
            "\n... (truncated to stay within the 8 KB limit)".to_owned()
        };
        let prefix = "\n- ";
        let ellipsis = "…";
        if out.len() + prefix.len() + ellipsis.len() + footer.len() <= max_bytes {
            let budget = max_bytes - out.len() - prefix.len() - ellipsis.len() - footer.len();
            let first = mismatches[0].to_string();
            let end = first.floor_char_boundary(budget);
            out.push_str(prefix);
            out.push_str(&first[..end]);
            out.push_str(ellipsis);
            out.push_str(&footer);
        } else {
            out.push_str(&omitted_footer(total));
            let end = out.floor_char_boundary(max_bytes);
            out.truncate(end);
        }
    } else if included < total {
        out.push_str(&omitted_footer(total - included));
    }

    out
}

fn parse_link_reference(arguments: &Value) -> Result<Reference, ToolResult> {
    let Some(url) = arguments.get("url").and_then(Value::as_str) else {
        return Err(ToolResult::error("missing required string argument `url`"));
    };
    Reference::parse(url).ok_or_else(|| {
        ToolResult::error("the url isn't the page of a pull request or an issue on GitHub")
    })
}

fn link_kind_label(kind: LinkKind) -> &'static str {
    match kind {
        LinkKind::PullRequest => "pull request",
        LinkKind::Issue => "issue",
    }
}

fn handle_link(ctx: &CallContext, arguments: Value) -> ToolResult {
    let reference = match parse_link_reference(&arguments) {
        Ok(reference) => reference,
        Err(err) => return err,
    };
    let write_ref = reference.clone();
    match write_for_live_caller(ctx, "link", move |tx, thread_id, now| {
        links::link(tx, thread_id, &write_ref, LinkedBy::Agent, now)
    }) {
        Ok(()) => ToolResult::text(format!(
            "Linked {} {}",
            link_kind_label(reference.kind),
            reference.url()
        )),
        Err(err) => err,
    }
}

fn handle_unlink(ctx: &CallContext, arguments: Value) -> ToolResult {
    let reference = match parse_link_reference(&arguments) {
        Ok(reference) => reference,
        Err(err) => return err,
    };
    let write_ref = reference.clone();
    let outcome = match write_for_live_caller(ctx, "unlink", move |tx, thread_id, now| {
        links::unlink(tx, thread_id, &write_ref, now)
    }) {
        Ok(outcome) => outcome,
        Err(err) => return err,
    };
    match outcome {
        UnlinkOutcome::Unlinked => ToolResult::text(format!(
            "Unlinked {} {}",
            link_kind_label(reference.kind),
            reference.url()
        )),
        UnlinkOutcome::NotLinked => ToolResult::text(format!(
            "No link to {} {} on this Thread",
            link_kind_label(reference.kind),
            reference.url()
        )),
        UnlinkOutcome::OnBranch => ToolResult::error(format!(
            "cannot unlink {}: it comes from this Thread's current branch and would be found again",
            reference.url()
        )),
        UnlinkOutcome::Owned => ToolResult::error(format!(
            "cannot unlink {}: this Thread owns this pull request",
            reference.url()
        )),
    }
}
