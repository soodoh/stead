//! The parts of Claude's stream-json wire that the adapter reads and writes.
//!
//! [`Message`] names every message type this adapter knows, including the ones it has no
//! Harness event for. Anything else fails to deserialize and becomes an `unrecognized` event,
//! as does a known message whose shape changed. New fields on a known message are ignored.

use std::collections::BTreeMap;

use serde::Deserialize;
use serde_json::{Value, json};
use uuid::Uuid;

use crate::command::{Attachment, CommandId, ContentBlock};

/// One line Claude writes to stdout.
#[derive(Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub(super) enum Message {
    System(System),
    User(User),
    Assistant(Assistant),
    StreamEvent {
        event: StreamEvent,
        parent_tool_use_id: Option<String>,
    },
    Result(TurnResult),
    ControlResponse {
        response: ControlResponse,
    },
    ControlRequest {
        request_id: String,
        /// Kept raw so that one the adapter can't read is still refused.
        #[serde(default)]
        request: Value,
    },
    /// Takes a control request back.
    ControlCancelRequest {
        request_id: String,
    },
    /// Claude discarded the conversation and goes on in a new session.
    ConversationReset {
        /// The user message that asked for it, such as `/clear`.
        user_message_uuid: Option<String>,
    },
    /// Says what became of a message that was sent with this uuid.
    CommandLifecycle {
        command_uuid: String,
        state: LifecycleState,
        /// Set on a scheduled prompt of Claude's own, such as `loop_wakeup`.
        wakeup_source: Option<String>,
    },
    /// Rate-limit window state update for the account.
    RateLimitEvent {
        rate_limit_info: Option<RateLimitInfo>,
    },
    /// A predicted next user prompt, emitted after a Turn when `--prompt-suggestions` is enabled.
    PromptSuggestion {
        suggestion: String,
        /// Set if emitted for a Subagent, which Stead drops.
        #[serde(default)]
        parent_tool_use_id: Option<String>,
        /// Set if emitted for a Subagent, which Stead drops.
        #[serde(default)]
        agent_id: Option<String>,
    },
    // Known, with no event yet.
    ActiveGoal,
    AuthStatus,
    KeepAlive,
    ToolProgress,
    ToolUseSummary,
}

/// Rate-limit status carried on Claude's `rate_limit_event` lines.
///
/// `utilization` is a `0.0..=1.0` fraction (unlike `get_usage.rate_limits`, which is `0..=100`),
/// and `resetsAt` is Unix seconds.
#[derive(Deserialize)]
pub(super) struct RateLimitInfo {
    pub(super) status: Option<String>,
    #[serde(rename = "rateLimitType")]
    pub(super) rate_limit_type: Option<String>,
    pub(super) utilization: Option<f64>,
    #[serde(rename = "resetsAt")]
    pub(super) resets_at: Option<f64>,
}

#[derive(Deserialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum LifecycleState {
    /// Claude took it out of its queue for the model's next request.
    Started,
    /// Claude is done with it. For one that never started, it dropped it unread.
    #[serde(alias = "discarded", alias = "refused")]
    Cancelled,
    /// Claude is done with it, after the `result` of the Turn that took it.
    Completed,
    /// Such as `queued`.
    #[serde(other)]
    Other,
}

#[derive(Deserialize)]
#[serde(tag = "subtype", rename_all = "snake_case")]
pub(super) enum System {
    /// Starts every Turn, unlike the control protocol's `initialize`.
    Init(Init),
    CommandsChanged {
        commands: Vec<SlashCommand>,
    },
    Status {
        /// `requesting` before every request to the model outside a Subagent.
        status: Option<String>,
        /// Set when the permission mode changed.
        #[serde(rename = "permissionMode")]
        permission_mode: Option<String>,
    },
    SessionTitleChanged {
        title: String,
    },
    TaskStarted(TaskStarted),
    TaskNotification(TaskNotification),
    /// All the work that runs in the background.
    BackgroundTasksChanged {
        tasks: Vec<BackgroundTask>,
    },
    CompactBoundary {
        compact_metadata: Option<CompactMetadata>,
    },
    /// Claude will retry a failed API request after a delay.
    ApiRetry(ApiRetry),
    /// A notification from Claude, such as fast mode running out of usage credits.
    Notification(Notification),
    // Known, with no event yet.
    ControlRequestProgress,
    ElicitationComplete,
    FilesPersisted,
    HookProgress,
    HookResponse,
    HookStarted,
    Informational,
    LocalCommandOutput,
    MemoryRecall,
    MirrorError,
    ModelRefusalFallback,
    ModelRefusalNoFallback,
    PermissionDenied,
    PluginInstall,
    SessionStateChanged,
    SessionWritesLost,
    TaskProgress,
    TaskUpdated,
    ThinkingTokens,
    UiInvalidate,
    WorkerShuttingDown,
}

/// Claude started a task, such as a Subagent or a background command.
#[derive(Deserialize)]
pub(super) struct TaskStarted {
    pub(super) task_id: String,
    pub(super) tool_use_id: Option<String>,
    pub(super) task_type: Option<String>,
    /// Set on a task that Claude Code runs for itself.
    #[serde(default)]
    pub(super) ambient: bool,
    #[serde(default)]
    pub(super) description: String,
    pub(super) subagent_type: Option<String>,
    pub(super) prompt: Option<String>,
}

/// A task that runs in the background.
#[derive(Deserialize)]
pub(super) struct BackgroundTask {
    pub(super) task_id: String,
    #[serde(default)]
    pub(super) task_type: String,
    #[serde(default)]
    pub(super) description: String,
    /// Set on a task that Claude Code runs for itself.
    #[serde(default)]
    pub(super) ambient: bool,
    /// In milliseconds since the Unix epoch. The SDK's types don't name it.
    pub(super) start_time: Option<i64>,
}

/// A task ended.
#[derive(Deserialize)]
pub(super) struct TaskNotification {
    pub(super) task_id: String,
    /// Names this run of the task, which can be started again.
    pub(super) run_id: Option<String>,
    /// Whether a Subagent started it, which then gets its notification.
    #[serde(default)]
    pub(super) owned_by_subagent: bool,
    /// `completed`, `failed` or `stopped`.
    pub(super) status: String,
    #[serde(default)]
    pub(super) summary: String,
    #[serde(default)]
    pub(super) summary_is_report: bool,
    /// The messages that hold its report.
    #[serde(default)]
    pub(super) report_message_uuids: Vec<String>,
}

#[derive(Deserialize)]
pub(super) struct CompactMetadata {
    /// The tokens in the context once it was compacted.
    pub(super) post_tokens: Option<u64>,
}

/// A retryable API failure that Claude will retry after a delay.
#[derive(Default, Deserialize)]
#[serde(default)]
pub(super) struct ApiRetry {
    pub(super) attempt: Option<u32>,
    pub(super) max_retries: Option<u32>,
    pub(super) retry_delay_ms: Option<u64>,
    pub(super) error_status: Option<u16>,
    pub(super) error: Option<String>,
}

/// A notification from Claude (`system/notification`).
#[derive(Default, Deserialize)]
#[serde(default)]
pub(super) struct Notification {
    pub(super) key: Option<String>,
}

#[derive(Default, Deserialize)]
#[serde(default)]
pub(super) struct Init {
    pub(super) session_id: Option<String>,
    pub(super) model: Option<String>,
    pub(super) claude_code_version: Option<String>,
    #[serde(rename = "permissionMode")]
    pub(super) permission_mode: Option<String>,
    /// The messages that the Turn takes. It is empty when Claude starts the Turn by itself.
    pub(super) user_message_uuids: Vec<String>,
    /// The names of the commands that are skills.
    pub(super) skills: Vec<String>,
    /// The optional parts of the protocol that this Claude has.
    pub(super) capabilities: Vec<String>,
    /// MCP server connection statuses reported by Claude on Turn init.
    pub(super) mcp_servers: Vec<McpServerStatus>,
    pub(super) fast_mode_state: Option<String>,
    pub(super) fast_mode_disabled_reason: Option<String>,
}

/// One MCP server entry in Claude's `system/init` `mcp_servers` array.
#[derive(Deserialize)]
pub(super) struct McpServerStatus {
    pub(super) name: String,
    #[serde(default)]
    pub(super) status: String,
}

/// A command or skill Claude advertises.
#[derive(Deserialize)]
pub(super) struct SlashCommand {
    pub(super) name: String,
    #[serde(default)]
    pub(super) description: String,
    #[serde(default, rename = "argumentHint")]
    pub(super) argument_hint: String,
}

/// What Claude asks the adapter.
#[derive(Deserialize)]
#[serde(tag = "subtype", rename_all = "snake_case")]
pub(super) enum HostRequest {
    CanUseTool(CanUseTool),
}

/// Asks whether a tool may be used.
#[derive(Deserialize)]
pub(super) struct CanUseTool {
    pub(super) tool_name: String,
    pub(super) tool_use_id: String,
    /// The task id of the Subagent asking, if one is.
    pub(super) agent_id: Option<String>,
    pub(super) input: Value,
    pub(super) title: Option<String>,
    pub(super) decision_reason: Option<String>,
    /// Changes to the permissions that would make Claude stop asking.
    #[serde(default)]
    pub(super) permission_suggestions: Vec<Value>,
    #[serde(default)]
    pub(super) suppress_always_allow_rule: bool,
    /// Whether auto mode couldn't check the call. An answer then covers this call only.
    #[serde(default)]
    pub(super) auto_mode_unchecked: bool,
}

/// A question in the input of Claude's ask tool.
#[derive(Deserialize)]
pub(super) struct Question {
    pub(super) question: String,
    pub(super) header: Option<String>,
    #[serde(default)]
    pub(super) options: Vec<QuestionOption>,
    #[serde(default, rename = "multiSelect")]
    pub(super) multi_select: bool,
}

#[derive(Deserialize)]
pub(super) struct QuestionOption {
    pub(super) label: String,
    pub(super) description: Option<String>,
    /// Markdown, as the launch asks for.
    pub(super) preview: Option<String>,
}

#[derive(Deserialize)]
pub(super) struct User {
    pub(super) message: UserContent,
    pub(super) parent_tool_use_id: Option<String>,
    pub(super) uuid: Option<String>,
    /// Set on the echo of a message sent over stdin (`--replay-user-messages`).
    #[serde(default, rename = "isReplay")]
    is_replay: bool,
    /// Set on messages Claude Code composed itself.
    #[serde(default, rename = "isSynthetic")]
    is_synthetic: bool,
    /// Who wrote the message, when Claude says so.
    origin: Option<Origin>,
    /// Set on what a slash command printed.
    local_command_run: Option<Value>,
    /// The task of the Subagent whose message this is.
    pub(super) agent_id: Option<String>,
    /// A tool's whole result, which the block in `message` sums up in text. A foreground
    /// Subagent's tool results omit it.
    pub(super) tool_use_result: Option<Value>,
}

impl User {
    /// Whether this is the echo of a message the user sent, rather than something Claude
    /// added to the conversation, such as a notification about a background task.
    pub(super) fn is_echo(&self) -> bool {
        let from_user = self
            .origin
            .as_ref()
            .is_none_or(|origin| origin.kind == "human");
        self.is_replay && !self.is_synthetic && from_user && self.local_command_run.is_none()
    }

    /// The run of Background work whose end this tells the model.
    pub(super) fn ended_run(&self) -> Option<&str> {
        let origin = self.origin.as_ref()?;
        origin.run_id.as_deref().filter(|_| origin.is_task())
    }

    /// The slash command this is the echo of, if Claude ran it itself.
    pub(super) fn slash_command(&self) -> Option<&str> {
        let text = self.message.content.as_str()?;
        let (name, _) = text
            .strip_prefix("<command-name>/")?
            .split_once("</command-name>")?;
        Some(name)
    }
}

/// Where a message came from, or what started the Turn that a `result` ends.
#[derive(Deserialize)]
pub(super) struct Origin {
    kind: String,
    /// The run of the Background work it is about.
    #[serde(rename = "runId")]
    run_id: Option<String>,
}

impl Origin {
    /// Whether it is Background work.
    fn is_task(&self) -> bool {
        self.kind == "task-notification"
    }
}

#[derive(Deserialize)]
pub(super) struct UserContent {
    /// A string or an array of Messages API content blocks.
    pub(super) content: Value,
}

/// A finished content block, or a whole message that Claude didn't stream.
#[derive(Deserialize)]
pub(super) struct Assistant {
    pub(super) message: AssistantContent,
    pub(super) parent_tool_use_id: Option<String>,
    pub(super) uuid: Option<String>,
    /// The task of the Subagent whose message this is.
    pub(super) agent_id: Option<String>,
    /// What an API error that Claude reports as this message says, such as a usage limit.
    pub(super) api_error_params: Option<Value>,
}

#[derive(Deserialize)]
pub(super) struct AssistantContent {
    pub(super) id: String,
    /// Kept raw so that one unknown block doesn't hide the others. Each is an
    /// [`AssistantBlock`].
    pub(super) content: Vec<Value>,
    /// Token counts and `speed` (`"standard"` or `"fast"`), when Claude includes them.
    #[serde(default)]
    pub(super) usage: Option<Value>,
}

#[derive(Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub(super) enum AssistantBlock {
    Text {
        text: String,
    },
    Thinking {
        thinking: String,
    },
    RedactedThinking,
    ToolUse {
        id: String,
        name: String,
        input: Value,
    },
}

/// A block of a message Claude adds to the conversation itself.
#[derive(Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub(super) enum UserBlock {
    ToolResult {
        tool_use_id: String,
        content: Option<Value>,
        #[serde(default)]
        is_error: bool,
    },
    // Known, and nothing the user sent: a Subagent's prompt, or a note about an interrupt.
    Document,
    Image,
    Text,
}

/// A Messages API streaming event.
#[derive(Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub(super) enum StreamEvent {
    MessageStart {
        message: MessageStart,
    },
    ContentBlockStart {
        index: u32,
        content_block: BlockStart,
    },
    ContentBlockDelta {
        delta: Delta,
    },
    // The block's `assistant` message, which carries its anchor, comes before the stop.
    ContentBlockStop,
    MessageDelta {
        /// The response's final count of tokens.
        usage: Option<Value>,
    },
    MessageStop,
    Ping,
}

#[derive(Deserialize)]
pub(super) struct MessageStart {
    pub(super) id: String,
    pub(super) model: Option<String>,
    #[serde(default)]
    pub(super) usage: Option<Value>,
}

#[derive(Deserialize)]
pub(super) struct BlockStart {
    #[serde(rename = "type")]
    pub(super) block_type: String,
}

#[derive(Deserialize)]
#[serde(tag = "type")]
pub(super) enum Delta {
    #[serde(rename = "text_delta")]
    Text { text: String },
    #[serde(rename = "thinking_delta")]
    Thinking { thinking: String },
    /// Known, and reported from the block's `assistant` message instead.
    #[serde(
        rename = "input_json_delta",
        alias = "citations_delta",
        alias = "signature_delta"
    )]
    Ignored,
}

/// The message that ends every Turn.
#[derive(Deserialize)]
pub(super) struct TurnResult {
    pub(super) subtype: String,
    /// Can be set even when `subtype` is `success`, as for API errors.
    #[serde(default)]
    pub(super) is_error: bool,
    terminal_reason: Option<String>,
    pub(super) result: Option<String>,
    #[serde(default)]
    pub(super) errors: Vec<String>,
    /// The Turn's tokens, a [`TokenUsage`].
    pub(super) usage: Option<Value>,
    /// What the whole session has cost.
    pub(super) total_cost_usd: Option<f64>,
    #[serde(default, rename = "modelUsage")]
    pub(super) model_usage: BTreeMap<String, ModelUsage>,
    /// How many times the model answered.
    num_turns: Option<u64>,
    origin: Option<Origin>,
    /// The sent user message uuid(s) this Turn covered, when Claude reports them.
    #[serde(default)]
    pub(super) user_message_uuid: Option<String>,
    #[serde(default)]
    pub(super) user_message_uuids: Vec<String>,
    #[serde(default)]
    pub(super) fast_mode_state: Option<String>,
    #[serde(default)]
    pub(super) fast_mode_disabled_reason: Option<String>,
}

impl TurnResult {
    /// Every sent user message uuid named on this `result`.
    pub(super) fn user_message_uuids(&self) -> impl Iterator<Item = &str> {
        self.user_message_uuid
            .as_deref()
            .into_iter()
            .chain(self.user_message_uuids.iter().map(String::as_str))
    }

    pub(super) fn is_interrupted(&self) -> bool {
        matches!(
            self.terminal_reason.as_deref(),
            Some("aborted_streaming" | "aborted_tools")
        )
    }

    /// Whether Claude says Background work started this Turn.
    pub(super) fn is_from_task(&self) -> bool {
        self.origin.as_ref().is_some_and(Origin::is_task)
    }

    /// Whether this only says that Claude tells the model about finished Background work together
    /// with another one's, so that there was no Turn. One that failed or was interrupted before
    /// the model answered still was.
    pub(super) fn is_empty_task_result(&self) -> bool {
        self.num_turns == Some(0)
            && self.is_from_task()
            && self.subtype == "success"
            && !self.is_error
            && !self.is_interrupted()
    }

    /// Whether Claude failed before starting any Turn (for example because `--resume-session-at`
    /// named an anchor the session does not hold).
    pub(super) fn is_unstarted_error(&self) -> bool {
        self.is_error && self.num_turns == Some(0)
    }
}

/// Token counts as the Messages API gives them.
#[derive(Default, Deserialize)]
pub(super) struct TokenUsage {
    pub(super) input_tokens: Option<u64>,
    pub(super) cache_read_input_tokens: Option<u64>,
    pub(super) cache_creation_input_tokens: Option<u64>,
    pub(super) output_tokens: Option<u64>,
    #[serde(default)]
    pub(super) speed: Option<String>,
}

impl TokenUsage {
    /// Input, cache read, cache write and output tokens, with 0 for a count left out.
    pub(super) fn counts(&self) -> [u64; 4] {
        [
            self.input_tokens,
            self.cache_read_input_tokens,
            self.cache_creation_input_tokens,
            self.output_tokens,
        ]
        .map(Option::unwrap_or_default)
    }
}

#[derive(Deserialize)]
pub(super) struct ModelUsage {
    #[serde(rename = "contextWindow")]
    pub(super) context_window: Option<u64>,
}

#[derive(Deserialize)]
#[serde(tag = "subtype", rename_all = "snake_case")]
pub(super) enum ControlResponse {
    Success {
        request_id: String,
        response: Option<Value>,
    },
    Error {
        request_id: String,
        error: Option<String>,
    },
}

/// What the adapter reads from the answer to `initialize`.
#[derive(Default, Deserialize)]
#[serde(default)]
pub(super) struct InitializeResponse {
    pub(super) claude_code_version: Option<String>,
    pub(super) current_permission_mode: Option<String>,
    pub(super) commands: Vec<SlashCommand>,
    pub(super) models: Vec<Model>,
    pub(super) fast_mode_state: Option<String>,
    pub(super) fast_mode_disabled_reason: Option<String>,
}

#[derive(Deserialize)]
pub(super) struct Model {
    #[serde(default)]
    pub(super) value: String,
    #[serde(default, rename = "resolvedModel")]
    pub(super) resolved_model: Option<String>,
    #[serde(rename = "supportsAdaptiveThinking")]
    pub(super) supports_thinking: Option<bool>,
    /// Left out when the model has no effort levels, as is the next one without auto mode.
    #[serde(default, rename = "supportsEffort")]
    pub(super) supports_effort: bool,
    #[serde(default, rename = "supportsAutoMode")]
    pub(super) supports_auto_mode: bool,
    #[serde(default, rename = "supportsFastMode")]
    pub(super) supports_fast_mode: bool,
}

/// What the adapter reads from the answer to `list_models`.
#[derive(Default, Deserialize)]
#[serde(default)]
pub(super) struct ListModelsResponse {
    pub(super) models: Vec<Model>,
}

/// The answer to `cancel_async_message`.
#[derive(Deserialize)]
pub(super) struct CancelResponse {
    pub(super) cancelled: bool,
    /// Left out when nothing was cancelled.
    pub(super) message_uuid: Option<String>,
}

/// What the adapter reads from the answer to `get_settings`. The rest is the user's settings.
#[derive(Deserialize)]
pub(super) struct SettingsResponse {
    pub(super) applied: AppliedSettings,
}

/// The settings in force after everything that can override them.
#[derive(Deserialize)]
pub(super) struct AppliedSettings {
    pub(super) model: String,
    /// `null` for a model without effort levels.
    pub(super) effort: Option<String>,
    #[serde(default)]
    pub(super) ultracode: bool,
    #[serde(default, rename = "ultracodeRequested")]
    pub(super) ultracode_requested: bool,
    #[serde(default, rename = "ultracodeAvailable")]
    pub(super) ultracode_available: bool,
}

/// Names a message for the log by its `type` and, where it has one, its subtype.
pub(super) fn wire_type(message: &Value) -> Option<String> {
    let kind = message.get("type")?.as_str()?;
    let detail = match kind {
        "system" => message.get("subtype"),
        "stream_event" => message.get("event").and_then(|event| event.get("type")),
        _ => None,
    };
    Some(match detail.and_then(Value::as_str) {
        Some(detail) => format!("{kind}/{detail}"),
        None => kind.to_owned(),
    })
}

pub(super) fn control_request(request_id: &str, request: &Value) -> Value {
    json!({
        "type": "control_request",
        "request_id": request_id,
        "request": request,
    })
}

pub(super) fn control_answer(request_id: &str, answer: &Value) -> Value {
    json!({
        "type": "control_response",
        "response": {
            "subtype": "success",
            "request_id": request_id,
            "response": answer,
        },
    })
}

pub(super) fn control_refusal(request_id: &str) -> Value {
    json!({
        "type": "control_response",
        "response": {
            "subtype": "error",
            "request_id": request_id,
            "error": "Stead does not support this request",
        },
    })
}

/// A user message. `priority` is when Claude takes it if a Turn is running.
pub(super) fn prompt(uuid: &str, content: &[ContentBlock], priority: Option<&str>) -> Value {
    let content: Vec<Value> = content.iter().map(prompt_block).collect();
    let mut message = json!({
        "type": "user",
        "uuid": uuid,
        "parent_tool_use_id": null,
        "message": {"role": "user", "content": content},
    });
    if let Some(priority) = priority {
        message["priority"] = priority.into();
    }
    message
}

fn prompt_block(block: &ContentBlock) -> Value {
    match block {
        ContentBlock::Text { text } => json!({"type": "text", "text": text}),
        ContentBlock::Attachment { attachment } => match attachment {
            Attachment::Native { block, .. } => block.clone(),
            // Claude reads a file mentioned this way into the prompt itself.
            Attachment::Path { path, .. } => {
                json!({"type": "text", "text": format!("@\"{}\"", path.display())})
            }
        },
    }
}

/// The uuid a prompt is sent with. Claude keeps it as the message's uuid and repeats it on
/// the echo, which ties the echo to its command. Claude's uuids are UUIDs but command ids are
/// opaque, so it is derived from the command id.
pub(super) fn prompt_uuid(command_id: &CommandId) -> String {
    const NAMESPACE: Uuid = Uuid::from_u128(0x2f0f3b8e_6b0c_4f0e_9d3a_5c1f1b7f4a52);
    Uuid::new_v5(&NAMESPACE, command_id.as_str().as_bytes()).to_string()
}

/// Reads echoed content back into the blocks a prompt is made of.
pub(super) fn echoed_content(content: Value) -> Vec<ContentBlock> {
    match content {
        Value::String(text) => vec![ContentBlock::Text { text }],
        Value::Array(blocks) => blocks.into_iter().map(echoed_block).collect(),
        other => vec![ContentBlock::attachment(Attachment::native(other))],
    }
}

fn echoed_block(block: Value) -> ContentBlock {
    if block["type"] == "text"
        && let Some(text) = block["text"].as_str()
    {
        return ContentBlock::text(text);
    }
    let media_type = block["source"]["media_type"].as_str().map(str::to_owned);
    ContentBlock::attachment(Attachment::Native { media_type, block })
}
