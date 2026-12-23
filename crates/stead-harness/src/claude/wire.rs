//! The parts of Claude's stream-json wire that the adapter reads and writes.
//!
//! [`Message`] names every message type this adapter knows, including the ones it has no
//! Harness event for. Anything else fails to deserialize and becomes an `unrecognized` event,
//! as does a known message whose shape changed. New fields on a known message are ignored.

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
    },
    // Known, with no M1 event. `conversation_reset` is left out on purpose: following Claude
    // to another session is M2, and until then the log has to show that it happened.
    ActiveGoal,
    AuthStatus,
    CommandLifecycle,
    ControlCancelRequest,
    KeepAlive,
    PromptSuggestion,
    RateLimitEvent,
    ToolProgress,
    ToolUseSummary,
}

#[derive(Deserialize)]
#[serde(tag = "subtype", rename_all = "snake_case")]
pub(super) enum System {
    /// Starts every Turn, unlike the control protocol's `initialize`.
    Init {
        claude_code_version: Option<String>,
    },
    // Known, with no M1 event.
    ApiRetry,
    BackgroundTasksChanged,
    CommandsChanged,
    CompactBoundary,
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
    Notification,
    PermissionDenied,
    PluginInstall,
    SessionStateChanged,
    SessionWritesLost,
    Status,
    TaskNotification,
    TaskProgress,
    TaskStarted,
    TaskUpdated,
    ThinkingTokens,
    UiInvalidate,
    WorkerShuttingDown,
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
}

impl User {
    /// Whether this is the echo of a message the user sent, rather than something Claude
    /// added to the conversation, such as a notification about a background task.
    pub(super) fn is_echo(&self) -> bool {
        let from_user = self
            .origin
            .as_ref()
            .is_none_or(|origin| origin.kind == "human");
        self.is_replay && !self.is_synthetic && from_user
    }
}

#[derive(Deserialize)]
struct Origin {
    kind: String,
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
}

#[derive(Deserialize)]
pub(super) struct AssistantContent {
    pub(super) id: String,
    /// Kept raw so that one unknown block doesn't hide the others. Each is an
    /// [`AssistantBlock`].
    pub(super) content: Vec<Value>,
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
    MessageDelta,
    MessageStop,
    Ping,
}

#[derive(Deserialize)]
pub(super) struct MessageStart {
    pub(super) id: String,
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
    pub(super) terminal_reason: Option<String>,
    pub(super) result: Option<String>,
    #[serde(default)]
    pub(super) errors: Vec<String>,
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
    },
}

/// What the adapter reads from the answer to `initialize`.
#[derive(Default, Deserialize)]
#[serde(default)]
pub(super) struct InitializeResponse {
    pub(super) claude_code_version: Option<String>,
    pub(super) models: Vec<Model>,
}

#[derive(Deserialize)]
pub(super) struct Model {
    #[serde(rename = "supportsAdaptiveThinking")]
    pub(super) supports_thinking: Option<bool>,
}

/// Parses one line, or returns `None` if it isn't JSON.
pub(super) fn parse(line: &[u8]) -> Option<Value> {
    serde_json::from_slice(line)
        .or_else(|_| serde_json::from_slice(&replace_lone_surrogates(line)))
        .ok()
}

/// Replaces escaped UTF-16 surrogates that have no partner with U+FFFD.
///
/// JavaScript writes one when text was cut in the middle of a pair, as when a long tool
/// output is truncated inside an emoji, and `serde_json` refuses the whole line for it.
fn replace_lone_surrogates(line: &[u8]) -> Vec<u8> {
    let escaped_unit = |at: usize| {
        let digits = line.get(at..at + 6)?.strip_prefix(b"\\u")?;
        u16::from_str_radix(std::str::from_utf8(digits).ok()?, 16).ok()
    };
    let mut fixed = Vec::with_capacity(line.len());
    let mut at = 0;
    while at < line.len() {
        let length = match escaped_unit(at) {
            Some(0xD800..=0xDBFF) if matches!(escaped_unit(at + 6), Some(0xDC00..=0xDFFF)) => 12,
            Some(0xD800..=0xDFFF) => {
                fixed.extend_from_slice(b"\\ufffd");
                at += 6;
                continue;
            }
            // Any other escape, taken whole so that an escaped backslash can't look like the start of one.
            _ if line[at] == b'\\' => 2,
            _ => 1,
        };
        let end = line.len().min(at + length);
        fixed.extend_from_slice(&line[at..end]);
        at = end;
    }
    fixed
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

/// One JSON line for Claude's stdin. Its keys are sorted, as in the recorded transcripts,
/// which `serde_json` does by itself only without its `preserve_order` feature. The ACP crate
/// turns that on.
pub(super) fn line(mut message: Value) -> Vec<u8> {
    message.sort_all_objects();
    format!("{message}\n").into_bytes()
}

pub(super) fn control_request(request_id: &str, subtype: &str) -> Value {
    json!({
        "type": "control_request",
        "request_id": request_id,
        "request": {"subtype": subtype},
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

pub(super) fn prompt(uuid: &str, content: &[ContentBlock]) -> Value {
    let content: Vec<Value> = content.iter().map(prompt_block).collect();
    json!({
        "type": "user",
        "uuid": uuid,
        "parent_tool_use_id": null,
        "message": {"role": "user", "content": content},
    })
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
