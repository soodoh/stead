//! What the adapter exchanges with an agent, in terms that both protocol versions share.
//! [`v1`](super::v1) and [`v2`](super::v2) translate it from and to the official schema types.

use std::path::Path;

use base64::Engine as _;
use base64::prelude::BASE64_STANDARD;
use serde::de::{self, DeserializeOwned};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::usage::TokenUsage;
use super::{v1, v2};
use crate::blocks::BlockKind;
use crate::command::{Attachment, CommandId, ContentBlock};
use crate::event::{Cost, NativeSessionId, NoticeLevel, ToolCallId, ToolKind, TurnOutcome};

/// The version of ACP a process is driven with.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum Protocol {
    V1,
    V2,
}

/// A request or notification for the agent.
pub(super) struct Outgoing {
    pub(super) method: &'static str,
    pub(super) params: Value,
}

impl Outgoing {
    pub(super) fn new(method: &'static str, params: impl Serialize) -> Self {
        Self {
            method,
            params: serde_json::to_value(params).expect("ACP parameters serialize"),
        }
    }
}

/// What the agent says about itself in its answer to `initialize`.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub(super) struct Agent {
    /// The name to show for it.
    pub(super) name: Option<String>,
    pub(super) version: Option<String>,
    /// How it opens an existing session, if it can.
    pub(super) reopens: Option<Reopen>,
    pub(super) takes: PromptContent,
}

/// How an agent opens an existing session.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum Reopen {
    /// With `session/resume`, which doesn't replay the conversation.
    Resume,
    /// With v1's `session/load`, which does.
    Load,
}

/// What a prompt may hold besides text and links to files, which every agent takes.
#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize)]
pub(super) struct PromptContent {
    pub(super) image: bool,
    pub(super) audio: bool,
    pub(super) embedded_context: bool,
}

/// Which session a process opens.
pub(super) enum Setup<'a> {
    New,
    Existing(&'a NativeSessionId, Reopen),
}

/// The answer to the request that opened the session.
pub(super) struct Opened {
    /// The id of a new session. An existing one keeps its own.
    pub(super) session_id: Option<String>,
    pub(super) model: Option<String>,
}

/// The answer to a prompt.
pub(super) enum PromptAnswer {
    /// The Turn it started is over.
    TurnFinished {
        outcome: TurnOutcome,
        usage: Option<TokenUsage>,
    },
    /// The agent took the message, and reports the Turn on its own.
    Accepted { message_id: String },
    /// The agent didn't do what it was asked, which ends the prompt with this outcome.
    Refused(TurnOutcome),
}

/// One `session/update`.
pub(super) struct SessionUpdate {
    pub(super) session_id: NativeSessionId,
    pub(super) update: Update,
}

pub(super) enum Update {
    /// A user message, or a part of one.
    UserMessage {
        message_id: Option<String>,
        change: Change<Vec<ContentBlock>>,
    },
    /// An assistant message or visible reasoning, or a part of either.
    Text {
        kind: BlockKind,
        message_id: Option<String>,
        change: Change<String>,
        /// Content that isn't text.
        rest: Vec<Value>,
    },
    ToolCall(ToolCallPatch),
    Terminal {
        id: String,
        output: Change<Vec<u8>>,
    },
    /// The agent works, or waits for the user in the middle of its work.
    Working,
    /// The agent's work is over.
    Idle {
        outcome: TurnOutcome,
        usage: Option<TokenUsage>,
        /// What goes on without it, or `None` when it doesn't say.
        background: Option<Background>,
    },
    Usage {
        used: Patch<u64>,
        size: Patch<u64>,
        cost: Patch<Cost>,
    },
    /// The tokens of one or more model calls.
    TokenUsage(TokenUsage),
    Model(String),
    Notice {
        level: NoticeLevel,
        text: String,
    },
    /// Known, but this adapter has no Harness event for it.
    Ignored,
    /// Known only by its name.
    Unknown(String),
}

/// Work that goes on while the agent is idle.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub(super) struct Background {
    pub(super) calls: Vec<ToolCallId>,
    pub(super) terminals: Vec<String>,
}

/// How an update changes a value that can grow.
pub(super) enum Change<T> {
    Append(T),
    Replace(T),
}

/// How an update changes a value: `None` leaves it, `Some(None)` clears it.
pub(super) type Patch<T> = Option<Option<T>>;

/// What an update says about a tool call. The first one for an id creates the call.
pub(super) struct ToolCallPatch {
    pub(super) id: ToolCallId,
    pub(super) name: Option<String>,
    pub(super) title: Option<String>,
    pub(super) kind: Option<ToolCallKind>,
    pub(super) input: Option<Value>,
    pub(super) output: Option<Value>,
    pub(super) status: Option<ToolCallProgress>,
    pub(super) content: Option<Change<Vec<ToolContent>>>,
}

/// A tool's category, with ACP's own name for it.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub(super) struct ToolCallKind {
    pub(super) name: String,
    pub(super) kind: ToolKind,
}

impl Default for ToolCallKind {
    fn default() -> Self {
        Self::named("other".to_owned())
    }
}

impl ToolCallKind {
    /// Reads the kind of either version, which are the same on the wire.
    pub(super) fn read(kind: impl Serialize) -> serde_json::Result<Self> {
        let name = String::deserialize(serde_json::to_value(kind)?)?;
        Ok(Self::named(name))
    }

    fn named(name: String) -> Self {
        let kind = match name.as_str() {
            "execute" => ToolKind::Command,
            "edit" | "delete" | "move" => ToolKind::Edit,
            "read" | "fetch" => ToolKind::Read,
            "search" => ToolKind::Search,
            _ => ToolKind::Other,
        };
        Self { name, kind }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum ToolCallProgress {
    Pending,
    Running,
    Completed,
    Failed,
}

/// One item of what a tool call produced.
pub(super) enum ToolContent {
    Text(String),
    /// A terminal, whose output comes in updates of its own. It is also in the call's result.
    Terminal {
        id: String,
        raw: Value,
    },
    /// Anything else, such as a diff.
    Other(Value),
}

/// Reads the answer to `initialize`, or says why the agent can't be driven.
pub(super) fn agent(answer: &Value) -> Result<(Protocol, Agent), String> {
    let malformed = |err: serde_json::Error| format!("it answered `initialize` with {err}");
    match answer.get("protocolVersion").and_then(Value::as_u64) {
        Some(1) => Ok((Protocol::V1, v1::agent(answer).map_err(malformed)?)),
        Some(2) => {
            let agent = v2::agent(answer).map_err(malformed)?;
            let agent = agent.ok_or_else(|| "it has no sessions".to_owned())?;
            Ok((Protocol::V2, agent))
        }
        Some(version) => Err(format!("it speaks ACP version {version}")),
        None => Err("it didn't say which version of ACP it speaks".to_owned()),
    }
}

impl Protocol {
    pub(super) fn initialize(self) -> Outgoing {
        match self {
            Self::V1 => v1::initialize(),
            Self::V2 => v2::initialize(),
        }
    }

    pub(super) fn open(self, cwd: &Path, setup: &Setup<'_>) -> Outgoing {
        match self {
            Self::V1 => v1::open(cwd, setup),
            Self::V2 => v2::open(cwd, setup),
        }
    }

    pub(super) fn opened(self, answer: &Value) -> serde_json::Result<Opened> {
        match self {
            Self::V1 => v1::opened(answer),
            Self::V2 => v2::opened(answer),
        }
    }

    /// The request that sends a user message, or why the agent can't take it.
    pub(super) fn prompt(
        self,
        session_id: &NativeSessionId,
        command_id: &CommandId,
        content: &[ContentBlock],
        allowed: PromptContent,
    ) -> Result<Outgoing, String> {
        match self {
            Self::V1 => v1::prompt(session_id, content, allowed),
            Self::V2 => v2::prompt(session_id, command_id, content, allowed),
        }
    }

    pub(super) fn cancel(self, session_id: &NativeSessionId) -> Outgoing {
        match self {
            Self::V1 => v1::cancel(session_id),
            Self::V2 => v2::cancel(session_id),
        }
    }

    pub(super) fn prompt_answer(self, answer: &Value) -> serde_json::Result<PromptAnswer> {
        match self {
            Self::V1 => v1::prompt_answer(answer),
            Self::V2 => v2::prompt_answer(answer),
        }
    }

    pub(super) fn session_update(self, params: &Value) -> serde_json::Result<SessionUpdate> {
        match self {
            Self::V1 => v1::session_update(params),
            Self::V2 => v2::session_update(params),
        }
    }
}

/// The blocks of a prompt, or why the agent can't take one of them.
///
/// A file is linked, not embedded: the agent runs beside it, and an adapter can't read it.
pub(super) fn prompt_blocks<B: DeserializeOwned>(
    content: &[ContentBlock],
    allowed: PromptContent,
) -> Result<Vec<B>, String> {
    let block = |block: &ContentBlock| {
        let block = match block {
            ContentBlock::Text { text } => json!({"type": "text", "text": text}),
            ContentBlock::Attachment {
                attachment: Attachment::Path { path, media_type },
            } => json!({
                "type": "resource_link",
                "name": file_name(path),
                "uri": file_uri(path),
                "mimeType": media_type,
            }),
            ContentBlock::Attachment {
                attachment: Attachment::Native { block, .. },
            } => block.clone(),
        };
        let refused = match block["type"].as_str().unwrap_or_default() {
            "text" | "resource_link" => None,
            "image" => (!allowed.image).then_some("images"),
            "audio" => (!allowed.audio).then_some("audio"),
            "resource" => (!allowed.embedded_context).then_some("embedded files"),
            other => return Err(format!("{other:?} isn't a kind of ACP content")),
        };
        if let Some(refused) = refused {
            return Err(format!("the Harness doesn't take {refused}"));
        }
        B::deserialize(block).map_err(|err| format!("an attachment isn't ACP content: {err}"))
    };
    content.iter().map(block).collect()
}

/// The type of the session update in a notification's `params`.
pub(super) fn update_name(params: &Value) -> String {
    let name = params["update"]["sessionUpdate"].as_str();
    name.unwrap_or_default().to_owned()
}

/// The text of a message's block, if it is a text block.
fn text_of(block: &Value) -> Option<&str> {
    (block["type"] == "text").then(|| block["text"].as_str())?
}

/// Splits a message's content into its text and everything else. Adjacent text blocks are one
/// continuous text.
pub(super) fn split_text(blocks: Vec<Value>) -> (String, Vec<Value>) {
    let mut text = String::new();
    let mut rest = Vec::new();
    for block in blocks {
        match text_of(&block) {
            Some(part) => text.push_str(part),
            None => rest.push(block),
        }
    }
    (text, rest)
}

/// A block of a user message the agent reports.
pub(super) fn reported_block(block: Value) -> ContentBlock {
    match text_of(&block) {
        Some(text) => ContentBlock::text(text),
        None => ContentBlock::attachment(Attachment::native(block)),
    }
}

/// Encodes a file as a content block of a prompt, if the agent takes its kind there.
pub(super) fn native_attachment(
    media_type: &str,
    contents: &[u8],
    allowed: PromptContent,
) -> Option<Attachment> {
    let block_type = match media_type.split_once('/')?.0 {
        "image" if allowed.image => "image",
        "audio" if allowed.audio => "audio",
        _ => return None,
    };
    let block = json!({
        "type": block_type,
        "data": BASE64_STANDARD.encode(contents),
        "mimeType": media_type,
    });
    Some(Attachment::native_with_media_type(media_type, block))
}

/// Reads the content of a tool call.
pub(super) fn tool_contents<T: Serialize>(items: Vec<T>) -> serde_json::Result<Vec<ToolContent>> {
    let items = items.into_iter().map(serde_json::to_value);
    items.map(|item| item.map(tool_content)).collect()
}

fn tool_content(item: Value) -> ToolContent {
    if item["type"] == "content"
        && let Some(text) = text_of(&item["content"])
    {
        return ToolContent::Text(text.to_owned());
    }
    if item["type"] == "terminal"
        && let Some(id) = item["terminalId"].as_str()
    {
        return ToolContent::Terminal {
            id: id.to_owned(),
            raw: item,
        };
    }
    ToolContent::Other(item)
}

/// The `file:` URI of an absolute path, with every byte escaped that isn't plain in one.
fn file_uri(path: &Path) -> String {
    use std::fmt::Write as _;
    let mut uri = "file://".to_owned();
    for &byte in path.as_os_str().as_encoded_bytes() {
        if byte.is_ascii_alphanumeric() || b"/-._~".contains(&byte) {
            uri.push(byte.into());
        } else {
            write!(uri, "%{byte:02X}").expect("writing to a string");
        }
    }
    uri
}

/// The name to show for a linked file.
fn file_name(path: &Path) -> String {
    let name = path.file_name().unwrap_or(path.as_os_str());
    name.to_string_lossy().into_owned()
}

pub(super) fn decode_base64(data: &str) -> serde_json::Result<Vec<u8>> {
    BASE64_STANDARD.decode(data).map_err(de::Error::custom)
}

/// How a Turn ended that the agent stopped short, for a reason it names.
pub(super) fn stopped(reason: &str) -> TurnOutcome {
    let error = match reason {
        "max_tokens" => "The Harness reached its token limit".to_owned(),
        "max_turn_requests" => "The Harness reached its limit of model requests".to_owned(),
        "refusal" => "The Harness refused to continue".to_owned(),
        other => format!("The Harness stopped: {other}"),
    };
    TurnOutcome::Failed { error }
}

/// A cost in money. ACP also allows other units, such as credits.
pub(super) fn cost(amount: f64, currency: &str) -> Option<Cost> {
    let is_money = currency.len() == 3 && currency.bytes().all(|b| b.is_ascii_uppercase());
    is_money.then(|| Cost::from_amount(amount, currency))?
}

/// The text of an error: its message, and what the agent adds to it.
pub(super) fn error_text(error: &agent_client_protocol::v2::schema::Error) -> String {
    let detail = error.data.as_ref().and_then(|data| {
        let fields = ["details", "message"].map(|field| data.get(field));
        let texts = fields.into_iter().flatten().chain([data]);
        texts.filter_map(Value::as_str).next()
    });
    match detail {
        Some(detail) if detail != error.message => format!("{}: {detail}", error.message),
        _ => error.message.clone(),
    }
}
