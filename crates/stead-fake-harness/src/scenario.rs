//! Declarative scenario script schema driving `stead-fake-harness`.

use std::io;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

/// Default simulated Claude Code version reported by `initialize` and `system/init`.
pub const DEFAULT_CLAUDE_VERSION: &str = "2.1.348";

/// Default simulated Claude model identifier reported on wire frames.
pub const DEFAULT_CLAUDE_MODEL: &str = "claude-sonnet-4-6";

/// Which Harness wire protocol a [`Scenario`] speaks.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum WireProtocol {
    /// Claude Code `stream-json` plus bidirectional `control_request`/`control_response`.
    #[default]
    Claude,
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
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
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

impl Default for TurnResultSpec {
    fn default() -> Self {
        Self {
            outcome: TurnOutcomeSpec::Completed,
            uuid: None,
            result: None,
            error: None,
        }
    }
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
    /// Holds the Turn open until an `interrupt` `control_request` arrives (or `timeout_ms` elapses).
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
        /// Number of chunks to emit.
        chunk_count: usize,
        /// Base text of each chunk.
        chunk_text: String,
        /// When `true`, appends the 0-based chunk index (`"{chunk_text}{i}"`) to each chunk.
        #[serde(default)]
        indexed: bool,
        /// Optional delay in milliseconds before each chunk.
        #[serde(default)]
        chunk_delay_ms: u64,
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
    /// Emits incremental `tool_progress` output frames for an active tool call.
    ToolProgress {
        /// Optional explicit `claude_uuid` anchor (when single-chunk) or prefix.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        uuid: Option<String>,
        /// Tool call identifier matching [`Action::ToolUse::tool_use_id`].
        tool_use_id: String,
        /// Tool name reported on each `tool_progress` frame.
        tool_name: String,
        /// Ordered incremental output chunks.
        chunks: Vec<String>,
        /// Optional delay in milliseconds before each chunk.
        #[serde(default)]
        chunk_delay_ms: u64,
    },
    /// Emits a multi-chunk burst of `tool_progress` frames (for disconnected spool tests).
    ToolOutputBurst {
        /// Tool call identifier matching [`Action::ToolUse::tool_use_id`].
        tool_use_id: String,
        /// Tool name reported on each `tool_progress` frame.
        tool_name: String,
        /// Number of `tool_progress` frames to emit.
        chunk_count: usize,
        /// Base text of each chunk.
        chunk_text: String,
        /// When `true`, appends the 0-based chunk index (`"{chunk_text}{i}"`) to each chunk.
        #[serde(default)]
        indexed: bool,
        /// Optional delay in milliseconds before each chunk.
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
            chunk_count,
            chunk_text: chunk_text.into(),
            indexed,
            chunk_delay_ms,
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

    /// Creates a [`Action::ToolProgress`] action.
    pub fn tool_progress<I, S>(
        tool_use_id: impl Into<String>,
        tool_name: impl Into<String>,
        chunks: I,
    ) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        Self::ToolProgress {
            uuid: None,
            tool_use_id: tool_use_id.into(),
            tool_name: tool_name.into(),
            chunks: chunks.into_iter().map(Into::into).collect(),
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
    /// Optional path where received stdin lines are appended as NDJSON records.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stdin_log: Option<PathBuf>,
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
            emit_system_init: true,
            include_partial_messages: None,
            replay_user_messages: None,
            on_start: Vec::new(),
            turns: Vec::new(),
            stdin_log: None,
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

    /// Appends a scripted [`TurnSpec`] to this scenario.
    #[must_use]
    pub fn with_turn(mut self, turn: TurnSpec) -> Self {
        self.turns.push(turn);
        self
    }

    /// Configures the on-disk NDJSON stdin log file path.
    #[must_use]
    pub fn with_stdin_log(mut self, path: impl Into<PathBuf>) -> Self {
        self.stdin_log = Some(path.into());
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
