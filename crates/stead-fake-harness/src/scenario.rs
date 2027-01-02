//! Declarative scenario script schema driving `stead-fake-harness`.

use std::borrow::Cow;
use std::collections::BTreeMap;
use std::io;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

/// Default simulated Claude Code version reported by `initialize` and `system/init`.
pub const DEFAULT_CLAUDE_VERSION: &str = "2.1.348";

/// Default simulated Claude model identifier reported on wire frames.
pub const DEFAULT_CLAUDE_MODEL: &str = "claude-sonnet-4-6";

/// Default simulated pi version reported by the Stead pi extension session report.
pub const DEFAULT_PI_VERSION: &str = "1.10.0";

/// Default simulated pi model identifier reported by `get_state` and assistant frames.
pub const DEFAULT_PI_MODEL: &str = "small";

/// Default simulated pi provider identifier reported by `get_state` and assistant frames.
pub const DEFAULT_PI_PROVIDER: &str = "scripted";

/// Default simulated ACP agent version reported by `initialize`.
pub const DEFAULT_ACP_VERSION: &str = "1.0.0";

/// Which Harness wire protocol a [`Scenario`] speaks.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum WireProtocol {
    /// Claude Code `stream-json` plus bidirectional `control_request`/`control_response`.
    #[default]
    Claude,
    /// pi `--mode rpc` NDJSON protocol plus Stead pi extension reports.
    Pi,
    /// Agent Client Protocol v1 over JSON-RPC 2.0 stdio (rejects v2 `initialize` offers).
    AcpV1,
    /// Agent Client Protocol v2 over JSON-RPC 2.0 stdio.
    AcpV2,
    /// Small interactive sign-in screen with no session that exits on input.
    SignIn,
}

/// Scripted behavior for the Claude `initialize` control handshake.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InitializeSpec {
    /// Optional delay in milliseconds before replying to `initialize`.
    #[serde(default)]
    pub delay_ms: u64,
    /// When set, replies with `subtype: "error"` and this message instead of `"success"`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    /// Reported `current_permission_mode` in the `initialize` response.
    #[serde(default = "default_permission_mode")]
    pub current_permission_mode: String,
    /// Reported live capabilities list in the `initialize` response.
    #[serde(default = "default_capabilities")]
    pub capabilities: Vec<String>,
    /// Reported slash commands array in the `initialize` response.
    #[serde(default = "default_commands")]
    pub commands: Vec<Value>,
    /// Reported models array in the `initialize` response.
    #[serde(default = "default_models")]
    pub models: Vec<Value>,
}

impl Default for InitializeSpec {
    fn default() -> Self {
        Self {
            delay_ms: 0,
            error: None,
            current_permission_mode: default_permission_mode(),
            capabilities: default_capabilities(),
            commands: default_commands(),
            models: default_models(),
        }
    }
}

/// A model option that a [`Scenario`] offers, on the wire of the fake Harnesses in
/// `stead-harness`'s `fake` module.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModelOptionSpec {
    /// Its id.
    pub id: String,
    /// Its name.
    pub name: String,
    /// What it does.
    pub description: String,
    /// What sort of option it is, such as `speed`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub category: Option<String>,
    /// The `value` and `name` of each value of a choice. A switch has none.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub choices: Vec<Value>,
    /// The value in force until another is set: text for a choice, and a boolean for a switch.
    pub value: Value,
    /// Why it is held back, if it is.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub held_back: Option<String>,
    /// Whether it stays as it is, whatever it is set to.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub is_fixed: bool,
    /// How long the Harness takes to set it.
    #[serde(default)]
    pub delay_ms: u64,
    /// The error that an ACP Harness answers a change of it with, if it refuses.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub refusal: Option<String>,
}

impl ModelOptionSpec {
    /// Creates a switch that is off.
    pub fn switch(id: impl Into<String>) -> Self {
        let id = id.into();
        Self {
            name: id.clone(),
            description: String::new(),
            category: None,
            choices: Vec::new(),
            value: Value::Bool(false),
            held_back: None,
            is_fixed: false,
            delay_ms: 0,
            refusal: None,
            id,
        }
    }

    /// Creates a choice of these values, set to the first.
    pub fn choice(id: impl Into<String>, values: &[&str]) -> Self {
        let choice = |value: &&str| json!({"value": value, "name": value});
        Self {
            choices: values.iter().map(choice).collect(),
            value: json!(values.first()),
            ..Self::switch(id)
        }
    }

    /// Sets the category.
    #[must_use]
    pub fn in_category(mut self, category: impl Into<String>) -> Self {
        self.category = Some(category.into());
        self
    }

    /// Sets the value that is in force until another is set.
    #[must_use]
    pub fn at(mut self, value: impl Into<Value>) -> Self {
        self.value = value.into();
        self
    }

    /// Has it stay as it is, whatever it is set to, for this `reason` if there is one.
    #[must_use]
    pub fn fixed(mut self, reason: Option<&str>) -> Self {
        self.is_fixed = true;
        self.held_back = reason.map(str::to_owned);
        self
    }

    /// Has the Harness take this long to set it.
    #[must_use]
    pub fn after_ms(mut self, delay_ms: u64) -> Self {
        self.delay_ms = delay_ms;
        self
    }

    /// Has an ACP Harness refuse to set it, with this error.
    #[must_use]
    pub fn refused(mut self, error: impl Into<String>) -> Self {
        self.refusal = Some(error.into());
        self
    }

    /// Whether it can be set to `value`.
    pub(crate) fn takes(&self, value: &Value) -> bool {
        if self.choices.is_empty() {
            return value.is_boolean();
        }
        self.choices.iter().any(|choice| choice["value"] == *value)
    }
}

/// Scripted outcome of a Turn's terminal `result` frame.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TurnOutcomeSpec {
    /// Normal completion (`subtype: "success"`, `is_error: false`, `terminal_reason: "completed"`).
    #[default]
    Completed,
    /// Execution failure (`subtype: "error_during_execution"`, `is_error: true`).
    Failed,
    /// Aborted mid-Turn (`subtype: "error_during_execution"`, `is_error: true`, `terminal_reason: "aborted_streaming"`).
    Interrupted,
}

/// Scripted `result` frame emitted at the end of a Turn.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct TurnResultSpec {
    /// How the Turn finishes.
    #[serde(default)]
    pub outcome: TurnOutcomeSpec,
    /// Explicit `claude_uuid` anchor for the `result` frame (deterministic default if omitted).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub uuid: Option<String>,
    /// Final result summary text for completed Turns.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub result: Option<String>,
    /// Error message when `outcome` is [`TurnOutcomeSpec::Failed`] or [`TurnOutcomeSpec::Interrupted`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

impl TurnResultSpec {
    /// Creates a completed Turn result with optional explicit summary text.
    pub fn completed(result: Option<impl Into<String>>) -> Self {
        Self {
            outcome: TurnOutcomeSpec::Completed,
            uuid: None,
            result: result.map(Into::into),
            error: None,
        }
    }

    /// Creates a failed Turn result with the given error string.
    pub fn failed(error: impl Into<String>) -> Self {
        Self {
            outcome: TurnOutcomeSpec::Failed,
            uuid: None,
            result: None,
            error: Some(error.into()),
        }
    }

    /// Creates an interrupted Turn result.
    pub fn interrupted() -> Self {
        Self {
            outcome: TurnOutcomeSpec::Interrupted,
            uuid: None,
            result: None,
            error: None,
        }
    }
}

/// Parameters defining a multi-chunk output burst.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BurstSpec {
    /// Number of chunks to emit.
    pub chunk_count: usize,
    /// Base text payload of each chunk.
    pub chunk_text: String,
    /// When `true`, appends the 0-based chunk index (`"{chunk_text}{i}"`) to each chunk.
    #[serde(default)]
    pub indexed: bool,
    /// Optional delay in milliseconds before each chunk.
    #[serde(default)]
    pub chunk_delay_ms: u64,
    /// Optional barrier partway through the burst.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hold: Option<HoldSpec>,
}

/// Holds a burst inside its content block until a file exists, so that a test decides when
/// the rest of it streams. Control requests are still answered while it holds. The burst goes
/// on after 30 s without the file.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HoldSpec {
    /// 0-based index of the first chunk held back.
    pub before_chunk: usize,
    /// The file whose existence releases the burst.
    pub until_exists: PathBuf,
}

impl BurstSpec {
    pub(crate) fn chunks(&self) -> impl Iterator<Item = Cow<'_, str>> {
        (0..self.chunk_count).map(move |idx| {
            if self.indexed {
                Cow::Owned(format!("{}{idx}", self.chunk_text))
            } else {
                Cow::Borrowed(self.chunk_text.as_str())
            }
        })
    }
}

/// Scripted approval request (`can_use_tool` on Claude, `session/request_permission` on ACP).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ApprovalSpec {
    /// Request id (deterministic default when omitted).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub request_id: Option<String>,
    /// Tool call identifier associated with this approval request.
    pub tool_use_id: String,
    /// Tool name (such as `"Bash"` or `"Edit"`).
    pub tool_name: String,
    /// Optional human-readable approval title.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    /// Optional decision reason explaining why approval is requested.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub decision_reason: Option<String>,
    /// Tool call input payload.
    #[serde(default = "empty_json_object")]
    pub input: Value,
    /// Optional Claude `permission_suggestions` array.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub permission_suggestions: Vec<Value>,
    /// Claude `suppress_always_allow_rule` flag.
    #[serde(default)]
    pub suppress_always_allow_rule: bool,
    /// Claude `auto_mode_unchecked` flag.
    #[serde(default)]
    pub auto_mode_unchecked: bool,
    /// Optional ACP permission options array (`optionId`, `name`, `kind`).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub options: Vec<Value>,
    /// Maximum time in milliseconds to wait for a response (defaults to `30_000`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timeout_ms: Option<u64>,
}

/// Scripted pi `extension_ui_request` dialog.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "method", rename_all = "snake_case")]
pub enum DialogSpec {
    /// Blocking single-choice `select` dialog.
    Select {
        /// Optional dialog id (deterministic default when omitted).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        id: Option<String>,
        /// Dialog title.
        title: String,
        /// Plain-string choices presented to the user.
        options: Vec<String>,
        /// Optional timeout in milliseconds.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        timeout_ms: Option<u64>,
    },
    /// Blocking yes/no `confirm` dialog.
    Confirm {
        /// Optional dialog id (deterministic default when omitted).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        id: Option<String>,
        /// Dialog title.
        title: String,
        /// Optional confirmation detail text.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        message: Option<String>,
        /// Optional timeout in milliseconds.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        timeout_ms: Option<u64>,
    },
    /// Blocking single-line `input` dialog.
    Input {
        /// Optional dialog id (deterministic default when omitted).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        id: Option<String>,
        /// Dialog title.
        title: String,
        /// Optional placeholder text.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        placeholder: Option<String>,
        /// Optional timeout in milliseconds.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        timeout_ms: Option<u64>,
    },
    /// Blocking multi-line `editor` dialog.
    Editor {
        /// Optional dialog id (deterministic default when omitted).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        id: Option<String>,
        /// Dialog title.
        title: String,
        /// Optional prefill contents.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        prefill: Option<String>,
    },
    /// Stead pi extension's `stead:questions` `input` dialog carrying structured questions.
    Questions {
        /// Optional dialog id (deterministic default when omitted).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        id: Option<String>,
        /// Tool call id that asked the questions.
        call_id: String,
        /// Structured questions payload serialized into `placeholder`.
        questions: Vec<Value>,
    },
}

/// Scripted Claude Subagent (`task_started` -> scoped actions -> `task_notification`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SubagentSpec {
    /// Subagent task id (e.g. `"agent_task_1"`).
    pub task_id: String,
    /// Parent tool call id (e.g. `"toolu_agent_1"`).
    pub tool_use_id: String,
    /// Short task description shown for the Subagent.
    #[serde(default)]
    pub description: String,
    /// Optional Subagent type label (e.g. `"general-purpose"`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub subagent_type: Option<String>,
    /// Optional prompt passed to the Subagent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prompt: Option<String>,
    /// Whether the Subagent starts backgrounded.
    #[serde(default)]
    pub is_backgrounded: bool,
    /// Nested actions emitted with `parent_tool_use_id` and `agent_id` set.
    #[serde(default)]
    pub actions: Vec<Action>,
    /// Terminal status in `task_notification` (`"completed"`, `"failed"`, or `"stopped"`).
    #[serde(default = "default_completed_status")]
    pub status: String,
    /// Summary/report text in `task_notification`.
    #[serde(default)]
    pub summary: String,
    /// Sets `summary_is_report: true` on `task_notification`.
    #[serde(default)]
    pub summary_is_report: bool,
    /// Optional message uuids listed in `report_message_uuids`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub report_message_uuids: Vec<String>,
}

/// Per-Turn token and cost usage override across Claude, pi, and ACP wires.
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
pub struct TurnUsageSpec {
    /// Optional model name reported with this usage.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    /// Non-cached input tokens.
    #[serde(default)]
    pub input_tokens: u64,
    /// Prompt cache read tokens.
    #[serde(default)]
    pub cache_read_tokens: u64,
    /// Prompt cache write/creation tokens.
    #[serde(default)]
    pub cache_write_tokens: u64,
    /// Output tokens.
    #[serde(default)]
    pub output_tokens: u64,
    /// Reasoning/thought tokens (used on ACP).
    #[serde(default)]
    pub thought_tokens: u64,
    /// Explicit total tokens override (computed from components when omitted).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub total_tokens: Option<u64>,
    /// Cost in US dollars added by this Turn.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cost_usd: Option<f64>,
    /// Optional context window size in tokens.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context_window: Option<u64>,
    /// Optional context tokens used (defaults to token sum when omitted).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context_used: Option<u64>,
}

impl TurnUsageSpec {
    /// Effective total token count (`total_tokens`, or sum of all token components).
    pub(crate) fn total(&self) -> u64 {
        self.total_tokens.unwrap_or(
            self.input_tokens
                + self.cache_read_tokens
                + self.cache_write_tokens
                + self.output_tokens
                + self.thought_tokens,
        )
    }
}

/// One entry in an ACP `plan` / `plan_update` notification.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlanEntrySpec {
    /// Human-readable plan item text.
    pub content: String,
    /// Priority label (e.g. `"high"`, `"medium"`, `"low"`).
    #[serde(default = "default_plan_priority")]
    pub priority: String,
    /// Status label (e.g. `"pending"`, `"in_progress"`, `"completed"`).
    #[serde(default = "default_plan_status")]
    pub status: String,
}

/// Scripted call to a tool on an injected stdio MCP server.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct McpCallSpec {
    /// Server key in `--mcp-config`, ACP `mcpServers`, or `$PI_CODING_AGENT_DIR/mcp.json`.
    pub server: String,
    /// MCP tool name passed to `tools/call`.
    pub tool: String,
    /// JSON arguments object passed to `tools/call`.
    #[serde(default = "empty_json_object")]
    pub arguments: Value,
    /// Optional tool call id emitted on the Harness wire.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub call_id: Option<String>,
    /// Optional explicit executable overriding injected MCP configuration.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub command: Option<String>,
    /// Optional explicit arguments used with `command`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub args: Vec<String>,
    /// Optional explicit environment variables used with `command`.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub env: BTreeMap<String, String>,
    /// Timeout in milliseconds for initialize and `tools/call` (defaults to `10_000`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timeout_ms: Option<u64>,
    /// Whether to emit wire tool-call and tool-result frames around the MCP call.
    #[serde(default = "default_true")]
    pub emit_tool_events: bool,
}

/// Configuration for the interactive sign-in screen (`WireProtocol::SignIn` / `--sign-in`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SignInSpec {
    /// Banner printed when the screen opens.
    #[serde(default = "default_sign_in_banner")]
    pub banner: String,
    /// Prompt printed before waiting for input.
    #[serde(default = "default_sign_in_prompt")]
    pub prompt: String,
    /// Confirmation printed after input is received.
    #[serde(default = "default_sign_in_success")]
    pub success_message: String,
    /// Exit code returned after input (or EOF).
    #[serde(default)]
    pub exit_code: i32,
}

impl Default for SignInSpec {
    fn default() -> Self {
        Self {
            banner: default_sign_in_banner(),
            prompt: default_sign_in_prompt(),
            success_message: default_sign_in_success(),
            exit_code: 0,
        }
    }
}

/// A compaction that an extension asks an idle pi for. pi refuses prompts while it lasts, and the one
/// that starts it crosses with its start.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PiExtensionCompaction {
    /// How many scripted Turns the process has run before the prompt that it starts with.
    pub after_turns: usize,
    /// The file whose existence ends it. An `abort` ends it too.
    pub until_exists: PathBuf,
}

/// Protocol-specific defaults for [`WireProtocol::Pi`] scenarios.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PiConfigSpec {
    /// pi version reported by the Stead pi extension session status report.
    #[serde(default = "default_pi_version")]
    pub version: String,
    /// Provider name reported in `get_state` and assistant messages.
    #[serde(default = "default_pi_provider")]
    pub provider: String,
    /// Model id reported in `get_state` and assistant messages.
    #[serde(default = "default_pi_model")]
    pub model: String,
    /// Thinking level reported in `get_state`.
    #[serde(default = "default_pi_thinking_level")]
    pub thinking_level: String,
    /// `steeringMode` reported in `get_state` (`"one-at-a-time"` or `"all"`).
    #[serde(default = "default_pi_queue_mode")]
    pub steering_mode: String,
    /// `followUpMode` reported in `get_state`.
    #[serde(default = "default_pi_queue_mode")]
    pub follow_up_mode: String,
    /// Optional `sessionFile` reported in `get_state` (`None` disables Resume/Fork in adapter).
    #[serde(default = "default_pi_session_file")]
    pub session_file: Option<String>,
    /// Whether the model reports reasoning support in `get_state`.
    #[serde(default = "default_true")]
    pub reasoning: bool,
    /// Input modalities reported in `get_state`.
    #[serde(default = "default_pi_inputs")]
    pub input_modalities: Vec<String>,
    /// Model context window reported in `get_state`.
    #[serde(default = "default_context_window")]
    pub context_window: u64,
    /// Pre-seeded session entries returned by `get_entries` and searchable by `/stead-rewind`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub initial_entries: Vec<Value>,
    /// When set, `/stead-rewind` emits `extension_error` with this message before `handled`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rewind_error: Option<String>,
    /// Optional delay in milliseconds before answering `/stead-rewind`.
    #[serde(default)]
    pub rewind_delay_ms: u64,
    /// Summary returned by manual `compact` commands.
    #[serde(default = "default_compact_summary")]
    pub compact_summary: String,
    /// When set, `compact` fails with this error message.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub compact_error: Option<String>,
    /// A compaction that an extension asks for, once per process.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub extension_compaction: Option<PiExtensionCompaction>,
    /// Optional delay in milliseconds before acknowledging an incoming `prompt`.
    #[serde(default)]
    pub prompt_ack_delay_ms: u64,
    /// Optional models list returned by `get_available_models`. When `None`, returns a single
    /// entry for the scenario's configured `provider`/`model`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub available_models: Option<Vec<Value>>,
    /// Optional delay in milliseconds before answering `get_available_models`.
    #[serde(default)]
    pub models_delay_ms: u64,
    /// When set, `get_available_models` fails with this error message.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub models_error: Option<String>,
    /// When set, emits a Stead extension `mcp_rejected` report for `"stead"` with this reason.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mcp_rejected: Option<String>,
}

impl Default for PiConfigSpec {
    fn default() -> Self {
        Self {
            version: default_pi_version(),
            provider: default_pi_provider(),
            model: default_pi_model(),
            thinking_level: default_pi_thinking_level(),
            steering_mode: default_pi_queue_mode(),
            follow_up_mode: default_pi_queue_mode(),
            session_file: default_pi_session_file(),
            reasoning: true,
            input_modalities: default_pi_inputs(),
            context_window: default_context_window(),
            initial_entries: Vec::new(),
            rewind_error: None,
            rewind_delay_ms: 0,
            compact_summary: default_compact_summary(),
            compact_error: None,
            extension_compaction: None,
            prompt_ack_delay_ms: 0,
            available_models: None,
            models_delay_ms: 0,
            models_error: None,
            mcp_rejected: None,
        }
    }
}

/// Protocol-specific defaults for [`WireProtocol::AcpV1`] and [`WireProtocol::AcpV2`] scenarios.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AcpConfigSpec {
    /// Agent implementation `name` reported in `initialize`.
    #[serde(default = "default_acp_name")]
    pub name: String,
    /// Agent display `title` reported in `initialize`.
    #[serde(default = "default_acp_title")]
    pub title: String,
    /// Agent `version` reported in `initialize`.
    #[serde(default = "default_acp_version")]
    pub version: String,
    /// Advertise `resume` session capability.
    #[serde(default = "default_true")]
    pub supports_resume: bool,
    /// Advertise v1 `loadSession` capability.
    #[serde(default = "default_true")]
    pub supports_load: bool,
    /// Advertise `fork` session capability.
    #[serde(default = "default_true")]
    pub supports_fork: bool,
    /// Advertise image prompt capability.
    #[serde(default = "default_true")]
    pub supports_image: bool,
    /// Advertise audio prompt capability.
    #[serde(default)]
    pub supports_audio: bool,
    /// Advertise embedded resource prompt capability.
    #[serde(default)]
    pub supports_embedded_context: bool,
    /// Available mode identifiers/objects exposed via `configOptions`.
    #[serde(default = "default_acp_modes")]
    pub modes: Vec<Value>,
    /// Current mode identifier.
    #[serde(default = "default_acp_current_mode")]
    pub current_mode: String,
    /// Available model identifiers/objects exposed via `configOptions`.
    #[serde(default = "default_acp_models")]
    pub models: Vec<Value>,
    /// Current model identifier.
    #[serde(default = "default_acp_current_model")]
    pub current_model: String,
    /// Available commands emitted in `available_commands_update`.
    #[serde(default)]
    pub commands: Vec<Value>,
    /// Reported context window size for `usage_update`.
    #[serde(default = "default_context_window")]
    pub context_size: u64,
    /// Prior messages replayed during v1 `session/load` (`{role, text, messageId}`).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub replay_messages: Vec<Value>,
    /// Auth methods returned in v1 `initialize`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub auth_methods: Vec<Value>,
    /// Optional delay in milliseconds before accepting an idle v2 `session/prompt` (allows
    /// `session/cancel` to cancel unaccepted prompts with `-32800`).
    #[serde(default)]
    pub prompt_ack_delay_ms: u64,
    /// Advertise v2 `capabilities.session.mcp.stdio` (defaults to `true`).
    #[serde(default = "default_true")]
    pub supports_stdio_mcp: bool,
    /// When set, rejects any session open that carries non-empty `mcpServers` with `-32602` and
    /// this error message.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reject_mcp_servers_error: Option<String>,
    /// Advertise ACP `systemPrompt` capability (`sessionCapabilities.systemPrompt` in v1 or
    /// `capabilities.session.systemPrompt` in v2).
    #[serde(default)]
    pub supports_system_prompt: bool,
    /// Advertise agy `_meta.antigravity.systemPrompt.append: true` in v1 `agentCapabilities`.
    #[serde(default)]
    pub supports_agy_system_prompt: bool,
    /// Emit ACP v2 `cursor_update` notifications on user and agent messages and advertise
    /// `capabilities.session.rewind` so native ACP v2 Rewind works.
    #[serde(default)]
    pub emit_rewind_cursors: bool,
}

impl Default for AcpConfigSpec {
    fn default() -> Self {
        Self {
            name: default_acp_name(),
            title: default_acp_title(),
            version: default_acp_version(),
            supports_resume: true,
            supports_load: true,
            supports_fork: true,
            supports_image: true,
            supports_audio: false,
            supports_embedded_context: false,
            modes: default_acp_modes(),
            current_mode: default_acp_current_mode(),
            models: default_acp_models(),
            current_model: default_acp_current_model(),
            commands: Vec::new(),
            context_size: default_context_window(),
            replay_messages: Vec::new(),
            auth_methods: Vec::new(),
            prompt_ack_delay_ms: 0,
            supports_stdio_mcp: true,
            reject_mcp_servers_error: None,
            supports_system_prompt: false,
            supports_agy_system_prompt: false,
            emit_rewind_cursors: false,
        }
    }
}

/// One scripted action executed during a Turn.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
#[non_exhaustive]
pub enum Action {
    /// Pauses for `ms` milliseconds while keeping stdin active for control requests.
    Delay {
        /// Delay duration in milliseconds.
        ms: u64,
    },
    /// Holds the Turn open until an `interrupt` `control_request` arrives (or stdin closes /
    /// `timeout_ms` elapses).
    WaitForInterrupt {
        /// Maximum time in milliseconds to wait before continuing (defaults to `30_000`).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        timeout_ms: Option<u64>,
    },
    /// Streams an assistant text content block across `chunks`.
    Text {
        /// Optional assistant message id (reuses open message or assigns deterministic id).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        message_id: Option<String>,
        /// Explicit `claude_uuid` anchor on the `assistant` block snapshot.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        uuid: Option<String>,
        /// Ordered text chunks emitted as `text_delta` stream events.
        chunks: Vec<String>,
        /// Optional delay in milliseconds before each chunk.
        #[serde(default)]
        chunk_delay_ms: u64,
    },
    /// Emits a multi-chunk burst of assistant `text_delta` frames (for disconnected spool tests).
    TextBurst {
        /// Optional assistant message id (reuses open message or assigns deterministic id).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        message_id: Option<String>,
        /// Explicit `claude_uuid` anchor on the `assistant` block snapshot.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        uuid: Option<String>,
        /// Chunk count, payload, indexing, and inter-chunk timing.
        #[serde(flatten)]
        burst: BurstSpec,
    },
    /// Streams a visible reasoning (`thinking`) content block across `chunks`.
    Thinking {
        /// Optional assistant message id (reuses open message or assigns deterministic id).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        message_id: Option<String>,
        /// Explicit `claude_uuid` anchor on the `assistant` block snapshot.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        uuid: Option<String>,
        /// Ordered reasoning chunks emitted as `thinking_delta` stream events.
        chunks: Vec<String>,
        /// Optional signature string emitted at the end of the thinking block.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        signature: Option<String>,
        /// Optional delay in milliseconds before each chunk.
        #[serde(default)]
        chunk_delay_ms: u64,
    },
    /// Streams an assistant `tool_use` content block.
    ToolUse {
        /// Optional assistant message id (reuses open message or assigns deterministic id).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        message_id: Option<String>,
        /// Explicit `claude_uuid` anchor on the `assistant` block snapshot.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        uuid: Option<String>,
        /// Harness tool call identifier (such as `"toolu_01"`).
        tool_use_id: String,
        /// Tool name (such as `"Bash"`, `"Read"`, or `"Edit"`).
        name: String,
        /// Parsed JSON input object for the tool call.
        #[serde(default = "empty_json_object")]
        input: Value,
        /// Optional explicit partial JSON fragments emitted via `input_json_delta`.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        input_chunks: Option<Vec<String>>,
        /// Optional delay in milliseconds before each input chunk.
        #[serde(default)]
        chunk_delay_ms: u64,
    },
    /// Emits a `user` `tool_result` completion frame for a tool call.
    ToolResult {
        /// Explicit `claude_uuid` anchor on the `user` `tool_result` frame.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        uuid: Option<String>,
        /// Tool call identifier matching [`Action::ToolUse::tool_use_id`].
        tool_use_id: String,
        /// Tool result content (string or structured JSON blocks).
        content: Value,
        /// Whether the tool call failed (`is_error: true`).
        #[serde(default)]
        is_error: bool,
        /// Optional `tool_use_result.stdout` field.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        stdout: Option<String>,
        /// Optional `tool_use_result.stderr` field.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        stderr: Option<String>,
    },
    /// Streams incremental tool output (`tool_execution_update` on pi, `tool_call_content_chunk` /
    /// `tool_call_update` on ACP).
    ToolOutput {
        /// Tool call identifier matching an open tool call.
        tool_use_id: String,
        /// Incremental output text emitted for the tool call.
        delta: String,
    },
    /// Sends an approval request (`can_use_tool` on Claude, `session/request_permission` on ACP)
    /// and waits for the client's response (or interrupt/cancel).
    Approval(ApprovalSpec),
    /// Sends a structured user question (`AskUserQuestion` on Claude, `stead:questions` dialog on
    /// pi) and waits for the client's response (or interrupt/abort).
    Question {
        /// Optional request/dialog id (deterministic default when omitted).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        request_id: Option<String>,
        /// Tool call id asking the questions.
        tool_use_id: String,
        /// Question definitions in the wire's schema.
        questions: Vec<Value>,
        /// Maximum time in milliseconds to wait for an answer (defaults to `30_000`).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        timeout_ms: Option<u64>,
    },
    /// Sends a blocking pi `extension_ui_request` dialog and waits for `extension_ui_response`.
    Dialog(DialogSpec),
    /// Runs a scoped Claude Subagent (`task_started`, nested actions, `task_notification`).
    Subagent(SubagentSpec),
    /// Sets per-Turn token/cost usage reported for the current Turn.
    TurnUsage(TurnUsageSpec),
    /// Emits a Claude `assistant` refusal message carrying `api_error: "usage_limit_reached"`
    /// and `api_error_params.rate_limit_info`.
    UsageLimit {
        /// Limit name (such as `"five_hour"`).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        limit: Option<String>,
        /// Reset time in Unix seconds, if reported.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        resets_at_secs: Option<i64>,
        /// Refusal text shown in the assistant block.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        message: Option<String>,
    },
    /// Emits a Claude `rate_limit_event` frame carrying `rate_limit_info`.
    RateLimitEvent {
        /// Rate-limit status (defaults to `"allowed"`).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        status: Option<String>,
        /// Limit window type (such as `"five_hour"` or `"seven_day"`).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        rate_limit_type: Option<String>,
        /// Utilization fraction in `0.0..=1.0`.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        utilization: Option<f64>,
        /// Reset time in Unix seconds, if reported.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        resets_at_secs: Option<i64>,
    },
    /// Consumes queued mid-Turn steering messages at this point in the Turn.
    ConsumeSteers,
    /// Emits an ACP `plan` (v1) or `plan_update` (v2) notification.
    Plan {
        /// Ordered plan entries.
        entries: Vec<PlanEntrySpec>,
    },
    /// Emits an ACP mode update (`current_mode_update` on v1, `config_option_update` on v2).
    Mode {
        /// New active mode identifier.
        mode_id: String,
    },
    /// Emits a model change (`config_option_update` on ACP).
    Model {
        /// New active model identifier.
        model_id: String,
    },
    /// Emits updated command listings (`system/commands_changed` on Claude,
    /// `available_commands_update` on ACP).
    Commands {
        /// Command entries formatted for the active wire protocol.
        commands: Vec<Value>,
    },
    /// Emits ACP `session/update` notifications scoped to a child session id.
    ChildSession {
        /// Child session id carried on emitted `session/update` notifications.
        session_id: String,
        /// Nested actions emitted under `session_id`.
        actions: Vec<Action>,
    },
    /// Emits a notification (`extension_ui_request` `notify` on pi, `notice` on ACP v2).
    Notify {
        /// Notification message text.
        message: String,
        /// Optional severity level (`"info"`, `"warning"`, or `"error"`).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        level: Option<String>,
    },
    /// Emits a compaction boundary (`system/compact_boundary` on Claude, completed
    /// `compaction_update` on ACP).
    Compact {
        /// Optional ACP compaction id (deterministic default when omitted).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        compaction_id: Option<String>,
    },
    /// Spawns and invokes a tool on the injected stdio MCP server.
    McpCall(McpCallSpec),
    /// Writes an arbitrary JSON object verbatim as one NDJSON line on stdout.
    RawJson {
        /// Exact JSON payload to emit.
        value: Value,
    },
    /// Writes text to standard error and flushes immediately.
    Stderr {
        /// Diagnostic text written to stderr.
        text: String,
    },
    /// Explicitly emits the Turn's terminal `result` frame at this point in the action list.
    Result(TurnResultSpec),
    /// Flushes output streams and terminates the fake harness immediately with `code`.
    Exit {
        /// Process exit status code.
        code: i32,
    },
}

impl Action {
    /// Creates a [`Action::Delay`] action for `ms` milliseconds.
    pub fn delay(ms: u64) -> Self {
        Self::Delay { ms }
    }

    /// Creates a [`Action::WaitForInterrupt`] barrier with the default timeout.
    pub fn wait_for_interrupt() -> Self {
        Self::WaitForInterrupt { timeout_ms: None }
    }

    /// Creates a [`Action::Text`] action streaming `chunks` without inter-chunk delay.
    pub fn text<I, S>(chunks: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        Self::Text {
            message_id: None,
            uuid: None,
            chunks: chunks.into_iter().map(Into::into).collect(),
            chunk_delay_ms: 0,
        }
    }

    /// Creates a [`Action::TextBurst`] action.
    pub fn text_burst(
        chunk_count: usize,
        chunk_text: impl Into<String>,
        indexed: bool,
        chunk_delay_ms: u64,
    ) -> Self {
        Self::TextBurst {
            message_id: None,
            uuid: None,
            burst: BurstSpec {
                chunk_count,
                chunk_text: chunk_text.into(),
                indexed,
                chunk_delay_ms,
                hold: None,
            },
        }
    }

    /// Creates a [`Action::TextBurst`] action that stops at `hold`.
    pub fn held_text_burst(
        chunk_count: usize,
        chunk_text: impl Into<String>,
        indexed: bool,
        chunk_delay_ms: u64,
        hold: HoldSpec,
    ) -> Self {
        Self::TextBurst {
            message_id: None,
            uuid: None,
            burst: BurstSpec {
                chunk_count,
                chunk_text: chunk_text.into(),
                indexed,
                chunk_delay_ms,
                hold: Some(hold),
            },
        }
    }

    /// Creates a [`Action::Thinking`] action streaming `chunks`.
    pub fn thinking<I, S>(chunks: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        Self::Thinking {
            message_id: None,
            uuid: None,
            chunks: chunks.into_iter().map(Into::into).collect(),
            signature: None,
            chunk_delay_ms: 0,
        }
    }

    /// Creates a [`Action::ToolUse`] action.
    pub fn tool_use(tool_use_id: impl Into<String>, name: impl Into<String>, input: Value) -> Self {
        Self::ToolUse {
            message_id: None,
            uuid: None,
            tool_use_id: tool_use_id.into(),
            name: name.into(),
            input,
            input_chunks: None,
            chunk_delay_ms: 0,
        }
    }

    /// Creates a [`Action::ToolResult`] action.
    pub fn tool_result(tool_use_id: impl Into<String>, content: Value, is_error: bool) -> Self {
        Self::ToolResult {
            uuid: None,
            tool_use_id: tool_use_id.into(),
            content,
            is_error,
            stdout: None,
            stderr: None,
        }
    }

    /// Creates a [`Action::Exit`] action with controlled exit status `code`.
    pub fn exit(code: i32) -> Self {
        Self::Exit { code }
    }

    /// Creates a [`Action::Compact`] action emitting a completed compaction boundary.
    pub fn compact() -> Self {
        Self::Compact {
            compaction_id: None,
        }
    }

    /// Creates a [`Action::UsageLimit`] action emitting a Claude usage-limit refusal.
    pub fn usage_limit(limit: Option<impl Into<String>>, resets_at_secs: Option<i64>) -> Self {
        Self::UsageLimit {
            limit: limit.map(Into::into),
            resets_at_secs,
            message: None,
        }
    }

    /// Creates a [`Action::RateLimitEvent`] action emitting a Claude rate-limit window update.
    pub fn rate_limit_event(
        rate_limit_type: impl Into<String>,
        utilization: f64,
        resets_at_secs: Option<i64>,
    ) -> Self {
        Self::RateLimitEvent {
            status: Some("allowed".to_owned()),
            rate_limit_type: Some(rate_limit_type.into()),
            utilization: Some(utilization),
            resets_at_secs,
        }
    }
}

/// Scripted response sequence for one user-initiated Turn.
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
pub struct TurnSpec {
    /// Optional substring the incoming user prompt must contain.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expect_prompt_contains: Option<String>,
    /// Explicit `claude_uuid` anchor for the replayed `user` message.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub user_uuid: Option<String>,
    /// Sequential actions executed during this Turn.
    #[serde(default)]
    pub actions: Vec<Action>,
    /// Optional actions executed after a mid-Turn `interrupt` aborts `actions`, before the
    /// interrupted `result` frame is emitted.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub on_interrupt: Vec<Action>,
    /// Terminal `result` frame for this Turn (defaults to a completed `result` when omitted).
    #[serde(default)]
    pub result: Option<TurnResultSpec>,
}

impl TurnSpec {
    /// Creates an empty scripted Turn.
    pub fn new() -> Self {
        Self::default()
    }

    /// Requires the incoming user prompt text to contain `substring`.
    #[must_use]
    pub fn expecting_prompt(mut self, substring: impl Into<String>) -> Self {
        self.expect_prompt_contains = Some(substring.into());
        self
    }

    /// Sets the `claude_uuid` anchor emitted on the replayed `user` message.
    #[must_use]
    pub fn with_user_uuid(mut self, uuid: impl Into<String>) -> Self {
        self.user_uuid = Some(uuid.into());
        self
    }

    /// Appends one scripted [`Action`] to this Turn.
    #[must_use]
    pub fn with_action(mut self, action: Action) -> Self {
        self.actions.push(action);
        self
    }

    /// Sets the terminal [`TurnResultSpec`] for this Turn.
    #[must_use]
    pub fn with_result(mut self, result: TurnResultSpec) -> Self {
        self.result = Some(result);
        self
    }
}

/// One scripted response for a one-shot text-generation invocation (`-p --output-format json` on
/// Claude or `--print --mode json` on pi).
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct OneShotSpec {
    /// Optional substring the received prompt must contain.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expect_prompt_contains: Option<String>,
    /// Optional model string expected from `--model`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expect_model: Option<String>,
    /// Text returned on success.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub result: Option<String>,
    /// Error text returned as an API/generation error (`is_error: true` on Claude, `stopReason: "error"` on pi).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    /// Exit status code (defaults to `0`).
    #[serde(default)]
    pub exit_code: i32,
    /// Optional delay in milliseconds before printing the result.
    #[serde(default)]
    pub delay_ms: u64,
    /// When `true`, prints malformed non-JSON stdout to exercise failure fallback.
    #[serde(default)]
    pub malformed: bool,
}

impl OneShotSpec {
    /// Creates a successful one-shot response returning `text`.
    pub fn ok(text: impl Into<String>) -> Self {
        Self {
            result: Some(text.into()),
            ..Self::default()
        }
    }

    /// Creates a failing one-shot response reporting `error`.
    pub fn err(error: impl Into<String>) -> Self {
        Self {
            error: Some(error.into()),
            ..Self::default()
        }
    }

    /// Creates a one-shot response printing malformed non-JSON stdout.
    pub fn malformed() -> Self {
        Self {
            malformed: true,
            ..Self::default()
        }
    }

    /// Requires the received prompt to contain `substring`.
    #[must_use]
    pub fn expecting_prompt(mut self, substring: impl Into<String>) -> Self {
        self.expect_prompt_contains = Some(substring.into());
        self
    }

    /// Requires `--model` to equal `model`.
    #[must_use]
    pub fn expecting_model(mut self, model: impl Into<String>) -> Self {
        self.expect_model = Some(model.into());
        self
    }

    /// Delays printing the result by `delay_ms` milliseconds.
    #[must_use]
    pub fn after_ms(mut self, delay_ms: u64) -> Self {
        self.delay_ms = delay_ms;
        self
    }
}

/// Top-level scenario script driving deterministic `stead-fake-harness` responses over stdio.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Scenario {
    /// Wire protocol spoken by this scenario (defaults to [`WireProtocol::Claude`]).
    #[serde(default)]
    pub wire: WireProtocol,
    /// Fallback session id when neither `--session-id` nor `--resume` is passed on the CLI.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
    /// Simulated Claude Code version string.
    #[serde(default = "default_claude_version")]
    pub claude_code_version: String,
    /// Simulated model name carried on `system/init` and `assistant` frames.
    #[serde(default = "default_claude_model")]
    pub model: String,
    /// Configuration for the `initialize` control handshake.
    #[serde(default)]
    pub initialize: InitializeSpec,
    /// The model options that each model offers, by the model's name. A model that isn't here offers
    /// the ones of `""`. Without any, the fake harness never mentions options, as Claude does.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub model_options: BTreeMap<String, Vec<ModelOptionSpec>>,
    /// Optional `rate_limits` object returned by Claude's `get_usage` control response.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub claude_rate_limits: Option<Value>,
    /// Optional `mcp_servers` array emitted in Claude's `system/init` frame.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub claude_mcp_servers: Option<Vec<Value>>,
    /// When `true`, skips probing Stead's injected MCP server (`tools/list`) on startup so tests
    /// can exercise the "no Stead tools" Turn-1 notice.
    #[serde(default)]
    pub skip_mcp_tools_list: bool,
    /// Whether to emit Claude's `system` `subtype: "init"` frame at Turn start.
    #[serde(default = "default_true")]
    pub emit_system_init: bool,
    /// Override for emitting `stream_event` partial messages (`None` follows CLI flags).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub include_partial_messages: Option<bool>,
    /// Override for re-emitting stdin user messages with `isReplay: true` (`None` follows CLI flags).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub replay_user_messages: Option<bool>,
    /// Optional actions executed immediately at process start before reading stdin.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub on_start: Vec<Action>,
    /// Ordered Turns executed as user messages arrive on stdin.
    #[serde(default)]
    pub turns: Vec<TurnSpec>,
    /// Optional Turns executed instead of [`Scenario::turns`] when launched as a resume
    /// (`--resume`, `--session`, or ACP `session/resume`/`session/load`).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub resume_turns: Vec<TurnSpec>,
    /// Ordered scripted responses for one-shot text-generation invocations.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub one_shots: Vec<OneShotSpec>,
    /// Optional JSON file persisting Turn cursor, session entries/history, and settings across
    /// crash-and-resume invocations.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub state_file: Option<PathBuf>,
    /// Protocol-specific configuration for [`WireProtocol::Pi`].
    #[serde(default)]
    pub pi: PiConfigSpec,
    /// Protocol-specific configuration for [`WireProtocol::AcpV1`] and [`WireProtocol::AcpV2`].
    #[serde(default)]
    pub acp: AcpConfigSpec,
    /// Configuration for [`WireProtocol::SignIn`] (or `--sign-in`).
    #[serde(default)]
    pub sign_in: SignInSpec,
    /// Optional path where received stdin lines are appended as NDJSON records.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stdin_log: Option<PathBuf>,
    /// Optional path where each process launch's parsed arguments are appended as NDJSON records.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub launch_log: Option<PathBuf>,
    /// When `true`, exits immediately with [`Scenario::exit_code`] after the final scripted Turn.
    #[serde(default)]
    pub exit_after_turns: bool,
    /// Exit status code returned when stdin reaches EOF normally or `exit_after_turns` triggers.
    #[serde(default)]
    pub exit_code: i32,
}

impl Default for Scenario {
    fn default() -> Self {
        Self {
            wire: WireProtocol::Claude,
            session_id: None,
            claude_code_version: default_claude_version(),
            model: default_claude_model(),
            initialize: InitializeSpec::default(),
            model_options: BTreeMap::new(),
            claude_rate_limits: None,
            claude_mcp_servers: None,
            skip_mcp_tools_list: false,
            emit_system_init: true,
            include_partial_messages: None,
            replay_user_messages: None,
            on_start: Vec::new(),
            turns: Vec::new(),
            resume_turns: Vec::new(),
            one_shots: Vec::new(),
            state_file: None,
            pi: PiConfigSpec::default(),
            acp: AcpConfigSpec::default(),
            sign_in: SignInSpec::default(),
            stdin_log: None,
            launch_log: None,
            exit_after_turns: false,
            exit_code: 0,
        }
    }
}

impl Scenario {
    /// Creates a new default Claude `stream-json` scenario.
    pub fn claude() -> Self {
        Self::default()
    }

    /// Creates a new default pi `--mode rpc` scenario.
    pub fn pi() -> Self {
        Self {
            wire: WireProtocol::Pi,
            ..Self::default()
        }
    }

    /// Creates a new default ACP v1-only JSON-RPC scenario.
    pub fn acp_v1() -> Self {
        Self {
            wire: WireProtocol::AcpV1,
            ..Self::default()
        }
    }

    /// Creates a new default ACP v2 JSON-RPC scenario.
    pub fn acp_v2() -> Self {
        Self {
            wire: WireProtocol::AcpV2,
            ..Self::default()
        }
    }

    /// Creates a new default interactive sign-in screen scenario.
    pub fn sign_in() -> Self {
        Self {
            wire: WireProtocol::SignIn,
            ..Self::default()
        }
    }

    /// Appends a scripted [`TurnSpec`] to this scenario.
    #[must_use]
    pub fn with_turn(mut self, turn: TurnSpec) -> Self {
        self.turns.push(turn);
        self
    }

    /// Appends a scripted [`OneShotSpec`] to this scenario.
    #[must_use]
    pub fn with_one_shot(mut self, one_shot: OneShotSpec) -> Self {
        self.one_shots.push(one_shot);
        self
    }

    /// Has `model` offer these model options. The model `""` stands for any other.
    #[must_use]
    pub fn with_model_options(
        mut self,
        model: impl Into<String>,
        options: Vec<ModelOptionSpec>,
    ) -> Self {
        self.model_options.insert(model.into(), options);
        self
    }

    /// Configures the on-disk NDJSON stdin log file path.
    #[must_use]
    pub fn with_stdin_log(mut self, path: impl Into<PathBuf>) -> Self {
        self.stdin_log = Some(path.into());
        self
    }

    /// Configures the on-disk NDJSON launch log file path.
    #[must_use]
    pub fn with_launch_log(mut self, path: impl Into<PathBuf>) -> Self {
        self.launch_log = Some(path.into());
        self
    }

    /// Sets the controlled exit code used on normal completion.
    #[must_use]
    pub fn with_exit_code(mut self, exit_code: i32) -> Self {
        self.exit_code = exit_code;
        self
    }

    /// Serializes this scenario as JSON and writes it to `path`.
    pub fn write_to_file(&self, path: &Path) -> io::Result<()> {
        let bytes = serde_json::to_vec_pretty(self).map_err(io::Error::other)?;
        std::fs::write(path, bytes)
    }
}

fn default_true() -> bool {
    true
}

fn empty_json_object() -> Value {
    json!({})
}

fn default_claude_version() -> String {
    DEFAULT_CLAUDE_VERSION.to_owned()
}

fn default_claude_model() -> String {
    DEFAULT_CLAUDE_MODEL.to_owned()
}

fn default_permission_mode() -> String {
    "bypassPermissions".to_owned()
}

fn default_capabilities() -> Vec<String> {
    vec![
        "interrupt_receipt_v1".to_owned(),
        "interrupt_cancel_queued_v1".to_owned(),
    ]
}

fn default_commands() -> Vec<Value> {
    vec![
        json!({
            "name": "compact",
            "description": "Free up context by summarizing the conversation so far",
            "argumentHint": "",
            "builtin": true
        }),
        json!({
            "name": "clear",
            "description": "Start a new session with empty context",
            "argumentHint": "",
            "builtin": true
        }),
    ]
}

fn default_models() -> Vec<Value> {
    vec![json!({
        "value": "default",
        "displayName": "Default",
        "description": "Default model"
    })]
}

fn default_completed_status() -> String {
    "completed".to_owned()
}

fn default_plan_priority() -> String {
    "medium".to_owned()
}

fn default_plan_status() -> String {
    "pending".to_owned()
}

fn default_sign_in_banner() -> String {
    "Fake Harness Sign-In".to_owned()
}

fn default_sign_in_prompt() -> String {
    "Press Enter to complete sign-in: ".to_owned()
}

fn default_sign_in_success() -> String {
    "Signed in.".to_owned()
}

fn default_pi_version() -> String {
    DEFAULT_PI_VERSION.to_owned()
}

fn default_pi_provider() -> String {
    DEFAULT_PI_PROVIDER.to_owned()
}

fn default_pi_model() -> String {
    DEFAULT_PI_MODEL.to_owned()
}

fn default_pi_thinking_level() -> String {
    "medium".to_owned()
}

fn default_pi_queue_mode() -> String {
    "one-at-a-time".to_owned()
}

fn default_pi_session_file() -> Option<String> {
    Some("/fake/pi/session.jsonl".to_owned())
}

fn default_pi_inputs() -> Vec<String> {
    vec!["text".to_owned(), "image".to_owned()]
}

fn default_context_window() -> u64 {
    200_000
}

fn default_compact_summary() -> String {
    "Compacted context summary.".to_owned()
}

fn default_acp_name() -> String {
    "fake-acp-agent".to_owned()
}

fn default_acp_title() -> String {
    "Fake ACP Agent".to_owned()
}

fn default_acp_version() -> String {
    DEFAULT_ACP_VERSION.to_owned()
}

fn default_acp_modes() -> Vec<Value> {
    vec![
        json!({ "value": "default", "name": "Default" }),
        json!({ "value": "plan", "name": "Plan" }),
    ]
}

fn default_acp_current_mode() -> String {
    "default".to_owned()
}

fn default_acp_models() -> Vec<Value> {
    vec![
        json!({ "value": "fake-model-1", "name": "Fake Model 1" }),
        json!({ "value": "fake-model-2", "name": "Fake Model 2" }),
    ]
}

fn default_acp_current_model() -> String {
    "fake-model-1".to_owned()
}
