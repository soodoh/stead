//! The parts of pi's RPC wire that the adapter reads and writes.
//!
//! [`WireEvent`] names every record type this adapter knows, including the ones it has no
//! Harness event for. Anything else fails to deserialize and becomes an `unrecognized` event,
//! as does a known record whose shape changed. New fields on a known record are ignored.

use base64::prelude::{BASE64_STANDARD, Engine as _};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::command::{Attachment, ContentBlock};
use crate::event::ToolCallId;
use crate::request::{Question, QuestionAnswer};

/// The status key the Stead pi extension reports under.
pub(super) const REPORT_KEY: &str = "stead";
/// The model option id for Anthropic fast mode.
pub(super) const FAST_ID: &str = "fast";
/// The extension's Rewind command.
const REWIND_COMMAND: &str = "stead-rewind";
/// The title of the `input` dialog in which the extension's question tool asks everything at once.
pub(super) const QUESTIONS_DIALOG: &str = "stead:questions";

/// One line pi writes to stdout.
#[derive(Deserialize)]
#[serde(
    tag = "type",
    rename_all = "snake_case",
    rename_all_fields = "camelCase"
)]
pub(super) enum WireEvent {
    Response(Response),
    AgentStart,
    /// pi won't go on by itself: no retry, compaction or queued message is left.
    AgentSettled {
        #[serde(default)]
        aborted: bool,
    },
    MessageStart {
        message: Message,
    },
    MessageUpdate {
        assistant_message_event: MessageUpdate,
    },
    MessageEnd {
        message: Message,
    },
    ToolExecutionStart {
        tool_call_id: String,
        tool_name: String,
        args: Value,
    },
    ToolExecutionUpdate {
        tool_call_id: String,
        partial_result: Value,
    },
    ToolExecutionEnd {
        tool_call_id: String,
        result: Value,
        #[serde(default)]
        is_error: bool,
    },
    QueueUpdate {
        steering: Vec<String>,
        follow_up: Vec<String>,
    },
    SessionInfoChanged {
        name: Option<String>,
    },
    CompactionStart {
        reason: String,
    },
    CompactionEnd {
        reason: String,
        result: Option<Value>,
        error_message: Option<String>,
    },
    ExtensionError {
        extension_path: String,
        #[serde(default)]
        event: Option<String>,
        error: String,
    },
    /// A [`Dialog`] or a [`UiRequest`].
    ExtensionUiRequest {
        id: String,
    },
    /// pi asks the model again after a delay.
    AutoRetryStart {
        attempt: Option<u32>,
        max_attempts: Option<u32>,
        delay_ms: Option<u64>,
        error_message: Option<String>,
    },
    // The end of the agent's loop or a model response inside a Turn. More can follow either.
    AgentEnd,
    TurnStart,
    TurnEnd,
    // Known, with no Harness event.
    AutoRetryEnd,
    BashExecutionUpdate,
    EntryAppended,
    SummarizationRetryAttemptStart,
    SummarizationRetryFinished,
    SummarizationRetryScheduled,
    ThinkingLevelChanged,
}

#[derive(Deserialize)]
pub(super) struct Response {
    pub(super) id: Option<String>,
    pub(super) success: bool,
    #[serde(default)]
    pub(super) data: Value,
    pub(super) error: Option<String>,
}

#[derive(Deserialize)]
#[serde(tag = "role", rename_all = "camelCase")]
pub(super) enum Message {
    User(UserMessage),
    Assistant(AssistantMessage),
    ToolResult { usage: Option<Value> },
    // Known, with no Harness event.
    BashExecution,
    BranchSummary,
    CompactionSummary,
    Custom,
    System,
}

#[derive(Deserialize)]
pub(super) struct UserMessage {
    /// A string or an array of blocks.
    pub(super) content: Value,
    pub(super) timestamp: i64,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct AssistantMessage {
    pub(super) content: Vec<Value>,
    pub(super) provider: String,
    pub(super) model: String,
    pub(super) usage: Option<Value>,
    pub(super) stop_reason: Option<StopReason>,
    pub(super) error_message: Option<String>,
    pub(super) timestamp: i64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) enum StopReason {
    Error,
    Aborted,
    #[serde(other)]
    Other,
}

#[derive(Deserialize)]
#[serde(
    tag = "type",
    rename_all = "snake_case",
    rename_all_fields = "camelCase"
)]
pub(super) enum MessageUpdate {
    TextDelta {
        content_index: usize,
        delta: String,
    },
    ThinkingDelta {
        content_index: usize,
        delta: String,
    },
    // A block's start says nothing its first delta doesn't, and a block is finished with its
    // message, which has the anchor. Tool calls are reported once they run.
    Done,
    Error,
    Start,
    TextEnd,
    TextStart,
    ThinkingEnd,
    ThinkingStart,
    #[serde(rename = "toolcall_delta")]
    ToolCallDelta,
    #[serde(rename = "toolcall_end")]
    ToolCallEnd,
    #[serde(rename = "toolcall_start")]
    ToolCallStart,
}

/// What a model response or a tool cost.
#[derive(Default, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub(super) struct Usage {
    pub(super) input: u64,
    pub(super) output: u64,
    pub(super) cache_read: u64,
    pub(super) cache_write: u64,
    pub(super) cost: UsageCost,
}

#[derive(Default, Deserialize)]
#[serde(default)]
pub(super) struct UsageCost {
    /// In US dollars.
    pub(super) total: f64,
}

/// Something an extension shows, which pi doesn't wait for.
#[derive(Deserialize)]
#[serde(
    tag = "method",
    rename_all = "camelCase",
    rename_all_fields = "camelCase"
)]
pub(super) enum UiRequest {
    Notify {
        message: String,
        notify_type: Option<NotifyType>,
    },
    SetStatus {
        status_key: String,
        status_text: Option<String>,
    },
    // Only pi's own TUI has a place for these.
    SetTitle,
    SetWidget,
    #[serde(rename = "set_editor_text")]
    SetEditorText,
}

#[derive(Clone, Copy, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum NotifyType {
    Info,
    Warning,
    Error,
}

/// A question that pi waits for the answer to. pi never sends it again.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "method", rename_all = "snake_case")]
pub(super) enum Dialog {
    Select {
        title: String,
        options: Vec<String>,
        /// Milliseconds after which pi stops waiting, without saying so.
        timeout: Option<u64>,
    },
    Confirm {
        title: String,
        message: Option<String>,
        timeout: Option<u64>,
    },
    Input {
        title: String,
        placeholder: Option<String>,
        timeout: Option<u64>,
    },
    Editor {
        title: String,
        prefill: Option<String>,
    },
}

/// What a call of the Stead pi extension's question tool asks. `pi-extension/stead.ts` writes it.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub(super) struct ToolQuestions {
    pub(super) call_id: ToolCallId,
    pub(super) questions: Vec<Question>,
}

/// What the question tool is told, which `pi-extension/stead.ts` reads. A cancelled dialog tells
/// it that the Turn is stopped.
#[derive(Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub(super) enum ToolReply<'a> {
    Answered { answers: &'a [QuestionAnswer] },
    Dismissed,
}

/// A real speed reported by Anthropic in `usage.speed`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum Speed {
    Standard,
    Fast,
}

/// What the Stead pi extension reports. `pi-extension/stead.ts` writes it.
#[derive(Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub(super) enum Report {
    /// pi started in a session or moved to it.
    Session { id: String, version: String },
    /// Whether the current model supports fast mode and whether Stead launched with it on.
    FastMode { available: bool, enabled: bool },
    /// The real speed Anthropic reported in `usage.speed` for the reply that is ending.
    Speed { speed: Speed },
    /// The message with this role and timestamp became an entry of the session.
    Entry {
        id: String,
        role: String,
        timestamp: i64,
    },
    /// Stead's MCP server could not be registered via `registerMcpServer`.
    McpRejected { server: String, reason: String },
}

/// What the adapter reads from the answer to `get_state`.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct State {
    pub(super) session_id: String,
    /// Absent for a session pi doesn't save.
    pub(super) session_file: Option<String>,
    pub(super) model: Option<Model>,
}

#[derive(Deserialize)]
pub(super) struct Model {
    #[serde(default)]
    pub(super) reasoning: Option<bool>,
    #[serde(default)]
    pub(super) input: Option<Vec<String>>,
}

/// Names a record for the log by its `type` and, where it has one, its subtype.
pub(super) fn wire_type(record: &Value) -> Option<String> {
    let kind = record.get("type")?.as_str()?;
    let detail = match kind {
        "extension_ui_request" => record.get("method"),
        "message_end" | "message_start" => record.pointer("/message/role"),
        "message_update" => record.pointer("/assistantMessageEvent/type"),
        "response" => record.get("command"),
        _ => None,
    };
    Some(match detail.and_then(Value::as_str) {
        Some(detail) => format!("{kind}/{detail}"),
        None => kind.to_owned(),
    })
}

/// A prompt, which starts a Turn if none is running. If one is, `steer` decides whether the
/// message goes into it before the next model response or once the agent is done.
pub(super) fn prompt(id: &str, content: &[ContentBlock], steer: bool) -> Value {
    let images: Vec<Value> = content
        .iter()
        .filter_map(|block| match block {
            ContentBlock::Attachment {
                attachment: Attachment::Native { block, .. },
            } if is_image(block) => Some(block.clone()),
            _ => None,
        })
        .collect();
    let mut prompt = json!({
        "id": id,
        "type": "prompt",
        "message": prompt_text(content),
        "streamingBehavior": if steer { "steer" } else { "followUp" },
    });
    if !images.is_empty() {
        prompt["images"] = Value::Array(images);
    }
    prompt
}

/// The text of a prompt.
pub(super) fn prompt_text(content: &[ContentBlock]) -> String {
    let texts: Vec<String> = content
        .iter()
        .filter_map(|block| match block {
            ContentBlock::Text { text } => Some(text.clone()),
            // What pi's own editor puts in a prompt for a file. The agent reads it.
            ContentBlock::Attachment {
                attachment: Attachment::Path { path, .. },
            } => Some(format!("@\"{}\"", path.display())),
            ContentBlock::Attachment { .. } => None,
        })
        .collect();
    texts.join("\n")
}

/// Encodes an image as pi takes it, if its media type is one that every provider knows.
pub(super) fn native_image(media_type: &str, contents: &[u8]) -> Option<Attachment> {
    if !matches!(
        media_type,
        "image/gif" | "image/jpeg" | "image/png" | "image/webp"
    ) {
        return None;
    }
    let block = json!({
        "type": "image",
        "data": BASE64_STANDARD.encode(contents),
        "mimeType": media_type,
    });
    Some(Attachment::native_with_media_type(media_type, block))
}

/// Whether a native attachment is an image, the only kind pi takes.
pub(super) fn is_image(block: &Value) -> bool {
    block["type"] == "image"
}

/// The reason of a compaction that wasn't pi's own idea. pi refuses prompts during one of these, but
/// queues them during its own.
pub(super) const REQUESTED_COMPACTION: &str = "manual";

/// Whether pi refused a prompt only because of what it does right now: it compacts the context, or
/// summarizes a branch, for which it gives the same reason.
pub(super) fn refuses_for_now(error: &str) -> bool {
    error.contains("compaction is in progress")
}

pub(super) fn clear_queue(id: &str) -> Value {
    json!({"id": id, "type": "clear_queue"})
}

pub(super) fn rewind(id: &str, entry_id: &str) -> Value {
    json!({"id": id, "type": "prompt", "message": format!("/{REWIND_COMMAND} {entry_id}")})
}

/// Whether an extension error is about the extension's Rewind command.
pub(super) fn is_rewind_error(extension_path: &str) -> bool {
    extension_path.strip_prefix("command:") == Some(REWIND_COMMAND)
}

/// Answers the dialog of the question tool.
pub(super) fn reply_to_tool(id: &str, reply: &ToolReply<'_>) -> Value {
    let mut value = json!(reply);
    // As `jsonl::line` does for the line around it.
    value.sort_all_objects();
    json!({"type": "extension_ui_response", "id": id, "value": value.to_string()})
}

pub(super) fn cancel_dialog(id: &str) -> Value {
    json!({"type": "extension_ui_response", "id": id, "cancelled": true})
}

/// The text of a user message, as pi has it in its queue.
pub(super) fn queued_text(content: &Value) -> String {
    match content {
        Value::Array(blocks) => blocks.iter().filter_map(|b| b["text"].as_str()).collect(),
        content => content.as_str().unwrap_or_default().to_owned(),
    }
}

/// Reads a user message back into the blocks a prompt is made of.
pub(super) fn user_content(content: Value) -> Vec<ContentBlock> {
    match content {
        Value::String(text) => vec![ContentBlock::Text { text }],
        Value::Array(blocks) => blocks.into_iter().map(user_block).collect(),
        other => vec![ContentBlock::attachment(Attachment::native(other))],
    }
}

fn user_block(block: Value) -> ContentBlock {
    if block["type"] == "text"
        && let Some(text) = block["text"].as_str()
    {
        return ContentBlock::text(text);
    }
    let media_type = block["mimeType"].as_str().map(str::to_owned);
    ContentBlock::attachment(Attachment::Native { media_type, block })
}
