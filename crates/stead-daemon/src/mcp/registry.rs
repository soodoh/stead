//! MCP tool registry: tool definitions, annotations, `_meta` always-load marks, group tagging,
//! Thread-origin filtering and description/list size limits (ADR 0012).

use std::fmt;
use std::sync::Arc;

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};

use super::CallContext;
use super::policy::{ThreadOrigin, ToolKind, ToolVisibility, WriteIntent};
use super::result::ToolResult;
use super::tools::ProfileSummary;

/// Serialized JSON byte budget for a Thread's `tools/list` result (8 KB, ADR 0012).
pub const MAX_TOOLS_LIST_BYTES: usize = 8 * 1024;

/// Maximum character count of any single tool's description (where Claude truncates, ADR 0012).
pub const MAX_DESCRIPTION_CHARS: usize = 4_096;

/// Logical group a tool belongs to, so profiles can later toggle groups off (ADR 0012).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ToolGroup {
    /// The v1 core Stead tools.
    Core,
    /// Future forge tools (GitHub/GitLab).
    Forge,
    /// Future browser tools.
    Browser,
    /// Future device tools.
    Device,
}

/// Explicit MCP tool annotations. Every field is always serialized because harnesses such as
/// Codex treat an omitted hint as destructive.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ToolAnnotations {
    /// Whether the tool is annotated read-only for the Harness.
    pub read_only_hint: bool,
    /// Whether the tool may perform destructive updates.
    pub destructive_hint: bool,
    /// Whether repeated calls with the same arguments have no additional effect.
    pub idempotent_hint: bool,
    /// Whether the tool interacts with entities outside Steady.
    pub open_world_hint: bool,
}

/// Computes a tool's description from the currently available Harness profiles within a JSON
/// string byte budget (counting the enclosing quotes and JSON escapes).
pub type DescriptionBuilder = Arc<dyn Fn(&[ProfileSummary], usize) -> String + Send + Sync>;

/// Static or profile-dependent description for a tool.
#[derive(Clone)]
pub enum DescriptionSource {
    /// Fixed description text.
    Static(String),
    /// Description computed from the currently available Harness profiles (e.g. `delegate_task`).
    Dynamic(DescriptionBuilder),
}

impl fmt::Debug for DescriptionSource {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Static(text) => f.debug_tuple("Static").field(text).finish(),
            Self::Dynamic(_) => f.write_str("Dynamic(..)"),
        }
    }
}

/// Extracts policy [`WriteIntent`] from a `write` tool's raw JSON arguments.
pub type WriteIntentExtractor = Arc<dyn Fn(&Map<String, Value>) -> WriteIntent + Send + Sync>;

/// Executes one MCP tool call. Must be `Send + Sync` so read-only tools can run in parallel.
pub trait ToolHandler: Send + Sync {
    /// Runs the tool with caller-bound `ctx` and raw JSON `arguments` (an object; unknown fields
    /// must be ignored).
    fn call(&self, ctx: &CallContext, arguments: Value) -> ToolResult;
}

struct FnHandler<F>(F);

impl<F> ToolHandler for FnHandler<F>
where
    F: Fn(&CallContext, Value) -> ToolResult + Send + Sync,
{
    fn call(&self, ctx: &CallContext, arguments: Value) -> ToolResult {
        (self.0)(ctx, arguments)
    }
}

/// Wraps a closure as a [`ToolHandler`].
pub fn fn_handler<F>(f: F) -> Arc<dyn ToolHandler>
where
    F: Fn(&CallContext, Value) -> ToolResult + Send + Sync + 'static,
{
    Arc::new(FnHandler(f))
}

/// Complete registration entry for one MCP tool on the `stead` server.
#[derive(Clone)]
pub struct ToolDefinition {
    /// Unprefixed MCP tool name.
    pub name: String,
    /// Authority kind enforced by Steady's call policy.
    pub kind: ToolKind,
    /// Which Thread origins see and may call this tool.
    pub visibility: ToolVisibility,
    /// Group this tool belongs to (v1 tools are [`ToolGroup::Core`]).
    pub group: ToolGroup,
    /// Whether the tool is loaded upfront with `anthropic/alwaysLoad` and `antigravity/alwaysLoad`
    /// `_meta` marks.
    pub always_load: bool,
    /// Whether Stead pre-approves this tool by name on Harnesses (true for v1 tools, false for
    /// future write tools).
    pub pre_approved: bool,
    /// MCP tool annotations sent to the Harness.
    pub annotations: ToolAnnotations,
    /// JSON Schema for the tool's `arguments` object.
    pub input_schema: Value,
    /// Guidance description (static or dynamically rendered from available Harness profiles).
    pub description: DescriptionSource,
    /// Optional extractor producing [`WriteIntent`] for [`ToolKind::Write`] tools.
    pub write_intent: Option<WriteIntentExtractor>,
    /// Concurrent-safe handler implementing the tool.
    pub handler: Arc<dyn ToolHandler>,
}

impl ToolDefinition {
    /// Renders this tool's description for the given available `profiles` without a narrower
    /// list-wide JSON byte budget.
    pub fn render_description(&self, profiles: &[ProfileSummary]) -> String {
        self.render_description_within(profiles, usize::MAX)
    }

    /// Renders this tool's description for `profiles`, keeping its JSON-encoded representation
    /// within `max_json_bytes` when the description is dynamic.
    pub fn render_description_within(
        &self,
        profiles: &[ProfileSummary],
        max_json_bytes: usize,
    ) -> String {
        match &self.description {
            DescriptionSource::Static(text) => text.clone(),
            DescriptionSource::Dynamic(build) => build(profiles, max_json_bytes),
        }
    }

    /// Whether a Thread of `origin` should see this tool in `tools/list`.
    pub fn is_visible_to(&self, origin: ThreadOrigin) -> bool {
        self.visibility.allows(origin)
    }

    /// Serializes this definition into an MCP `Tool` JSON object.
    pub fn to_mcp_tool(&self, profiles: &[ProfileSummary]) -> Value {
        self.to_mcp_tool_with_description(self.render_description(profiles))
    }

    fn to_mcp_tool_with_description(&self, description: String) -> Value {
        let mut tool = Map::new();
        tool.insert("name".to_owned(), Value::String(self.name.clone()));
        tool.insert("description".to_owned(), Value::String(description));
        tool.insert("inputSchema".to_owned(), self.input_schema.clone());
        tool.insert(
            "annotations".to_owned(),
            serde_json::to_value(self.annotations).expect("ToolAnnotations serialize"),
        );
        if self.always_load {
            tool.insert(
                "_meta".to_owned(),
                json!({
                    "anthropic/alwaysLoad": true,
                    "antigravity/alwaysLoad": true,
                }),
            );
        }
        Value::Object(tool)
    }

    /// Extracts [`WriteIntent`] for policy evaluation of a [`ToolKind::Write`] call.
    pub fn extract_write_intent(&self, args: &Map<String, Value>) -> WriteIntent {
        match &self.write_intent {
            Some(extract) => extract(args),
            None => WriteIntent::default(),
        }
    }
}

/// Ordered registry of MCP tools exposed by Steady.
#[derive(Clone, Default)]
pub struct ToolRegistry {
    tools: Vec<ToolDefinition>,
}

impl ToolRegistry {
    /// Creates an empty tool registry.
    pub fn new() -> Self {
        Self::default()
    }

    /// Registers a tool definition, replacing any existing entry with the same name in place.
    pub fn register(&mut self, definition: ToolDefinition) {
        if let Some(existing) = self.tools.iter_mut().find(|t| t.name == definition.name) {
            *existing = definition;
        } else {
            self.tools.push(definition);
        }
    }

    /// Replaces the handler of an already-registered tool. Returns `false` if no tool with `name`
    /// is registered.
    pub fn set_handler(&mut self, name: &str, handler: Arc<dyn ToolHandler>) -> bool {
        if let Some(existing) = self.tools.iter_mut().find(|t| t.name == name) {
            existing.handler = handler;
            true
        } else {
            false
        }
    }

    /// Looks up a registered tool by name.
    pub fn get(&self, name: &str) -> Option<&ToolDefinition> {
        self.tools.iter().find(|t| t.name == name)
    }

    /// All registered tool definitions in registration order.
    pub fn all(&self) -> &[ToolDefinition] {
        &self.tools
    }

    /// Names of tools that Stead approves in advance by name (never as a wildcard).
    pub fn pre_approved_tool_names(&self) -> Vec<&str> {
        self.tools
            .iter()
            .filter(|t| t.pre_approved)
            .map(|t| t.name.as_str())
            .collect()
    }

    /// Builds the MCP `Tool` entries visible to a Thread of `origin` for the given `profiles`,
    /// budgeting dynamic descriptions of upfront (`always_load`) tools so the serialized upfront
    /// subset stays within [`MAX_TOOLS_LIST_BYTES`]. Deferred tools (`always_load == false`) are
    /// excluded from the upfront 8 KB budget and remain bounded only by [`MAX_DESCRIPTION_CHARS`].
    pub fn tools_for(&self, origin: ThreadOrigin, profiles: &[ProfileSummary]) -> Vec<Value> {
        let visible: Vec<&ToolDefinition> = self
            .tools
            .iter()
            .filter(|tool| tool.is_visible_to(origin))
            .collect();
        let upfront_dynamic_count = visible
            .iter()
            .filter(|tool| {
                tool.always_load && matches!(tool.description, DescriptionSource::Dynamic(_))
            })
            .count();
        if upfront_dynamic_count == 0 {
            return visible
                .into_iter()
                .map(|tool| tool.to_mcp_tool(profiles))
                .collect();
        }

        // Measure the exact serialized overhead of upfront tools with empty placeholders for
        // their dynamic descriptions so deferred group tools never starve upfront tools.
        let upfront_skeleton: Vec<Value> = visible
            .iter()
            .filter(|tool| tool.always_load)
            .map(|tool| match &tool.description {
                DescriptionSource::Static(text) => tool.to_mcp_tool_with_description(text.clone()),
                DescriptionSource::Dynamic(_) => tool.to_mcp_tool_with_description(String::new()),
            })
            .collect();
        let skeleton_bytes = serde_json::to_vec(&json!({ "tools": upfront_skeleton }))
            .expect("tools/list serializes")
            .len();
        // Each dynamic placeholder occupies `""` (2 bytes) in `skeleton_bytes`.
        let extra_budget = MAX_TOOLS_LIST_BYTES.saturating_sub(skeleton_bytes);
        let per_dynamic_json_bytes = 2 + (extra_budget / upfront_dynamic_count);

        visible
            .into_iter()
            .map(|tool| {
                let max_json_bytes = if tool.always_load {
                    per_dynamic_json_bytes
                } else {
                    usize::MAX
                };
                let description = tool.render_description_within(profiles, max_json_bytes);
                tool.to_mcp_tool_with_description(description)
            })
            .collect()
    }

    /// Builds the MCP `tools/list` `result` object (`{"tools": [...]}`) for a Thread of `origin`.
    pub fn tools_list_result(&self, origin: ThreadOrigin, profiles: &[ProfileSummary]) -> Value {
        json!({
            "tools": self.tools_for(origin, profiles),
        })
    }

    /// Checks that every registered tool's description is at most [`MAX_DESCRIPTION_CHARS`]
    /// characters. Returns `Err` listing each `(tool_name, char_count)` that exceeds the limit.
    pub fn validate_descriptions(
        &self,
        profiles: &[ProfileSummary],
    ) -> Result<(), Vec<(String, usize)>> {
        let violations: Vec<_> = self
            .tools
            .iter()
            .filter_map(|tool| {
                let len = tool.render_description(profiles).chars().count();
                (len > MAX_DESCRIPTION_CHARS).then(|| (tool.name.clone(), len))
            })
            .collect();
        if violations.is_empty() {
            Ok(())
        } else {
            Err(violations)
        }
    }
}
