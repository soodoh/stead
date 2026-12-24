//! ACP v2: `state_update` starts and ends a Turn, and the answer to `session/prompt` only says
//! that the agent took the message.

use std::path::Path;

use agent_client_protocol::schema::{MaybeUndefined, ProtocolVersion};
use agent_client_protocol::v2::schema as acp;
use serde::Deserialize;
use serde_json::Value;

use super::usage::TokenUsage;
use super::wire::{
    self, Agent, Background, Change, Opened, Outgoing, Patch, PromptAnswer, PromptContent, Reopen,
    SessionUpdate, Setup, ToolCallKind, ToolCallPatch, ToolCallProgress, Update,
};
use crate::blocks::BlockKind;
use crate::command::{CommandId, ContentBlock};
use crate::event::{NativeSessionId, NoticeLevel, ToolCallId, TurnOutcome};

const METHODS: acp::AgentMethodNames = acp::AGENT_METHOD_NAMES;

pub(super) fn initialize() -> Outgoing {
    let info = acp::Implementation::new("stead", env!("CARGO_PKG_VERSION")).title("Stead");
    let request = acp::InitializeRequest::new(ProtocolVersion::V2, info);
    Outgoing::new(METHODS.initialize, request)
}

/// Returns `None` for an agent without sessions.
pub(super) fn agent(answer: &Value) -> serde_json::Result<Option<Agent>> {
    let answer = acp::InitializeResponse::deserialize(answer)?;
    let Some(session) = answer.capabilities.session else {
        return Ok(None);
    };
    let prompts = session.prompt.unwrap_or_default();
    Ok(Some(Agent {
        name: Some(answer.info.title.unwrap_or(answer.info.name)),
        version: Some(answer.info.version),
        // Every agent with sessions has to support it.
        reopens: Some(Reopen::Resume),
        takes: PromptContent {
            image: prompts.image.is_some(),
            audio: prompts.audio.is_some(),
            embedded_context: prompts.embedded_context.is_some(),
        },
    }))
}

pub(super) fn open(cwd: &Path, setup: &Setup<'_>) -> Outgoing {
    match setup {
        Setup::New => Outgoing::new(METHODS.session_new, acp::NewSessionRequest::new(cwd)),
        // Without `replayFrom` the agent doesn't replay the conversation.
        Setup::Existing(id, _) => Outgoing::new(
            METHODS.session_resume,
            acp::ResumeSessionRequest::new(id.to_string(), cwd),
        ),
    }
}

pub(super) fn opened(answer: &Value) -> serde_json::Result<Opened> {
    /// What the answers to `session/new` and `session/resume` share.
    #[derive(Default, Deserialize)]
    #[serde(rename_all = "camelCase", default)]
    struct Answer {
        session_id: Option<acp::SessionId>,
        config_options: Vec<acp::SessionConfigOption>,
    }
    let answer = Option::<Answer>::deserialize(answer)?.unwrap_or_default();
    Ok(Opened {
        session_id: answer.session_id.map(|id| id.to_string()),
        model: model(&answer.config_options),
    })
}

fn model(options: &[acp::SessionConfigOption]) -> Option<String> {
    options.iter().find_map(|option| {
        let Some(acp::SessionConfigOptionCategory::Model) = option.category else {
            return None;
        };
        match &option.kind {
            acp::SessionConfigKind::Select(select) => Some(select.current_value.to_string()),
            _ => None,
        }
    })
}

pub(super) fn prompt(
    session_id: &NativeSessionId,
    command_id: &CommandId,
    content: &[ContentBlock],
    allowed: PromptContent,
) -> Result<Outgoing, String> {
    let blocks: Vec<acp::ContentBlock> = wire::prompt_blocks(content, allowed)?;
    let request = acp::PromptRequest::new(session_id.to_string(), blocks)
        // Only an id that is empty or absurdly long is no key.
        .idempotency_key(acp::IdempotencyKey::new(command_id.as_str()).ok());
    Ok(Outgoing::new(METHODS.session_prompt, request))
}

pub(super) fn cancel(session_id: &NativeSessionId) -> Outgoing {
    Outgoing::new(
        METHODS.session_cancel,
        acp::CancelSessionNotification::new(session_id.to_string()),
    )
}

pub(super) fn prompt_answer(answer: &Value) -> serde_json::Result<PromptAnswer> {
    let message_id = acp::PromptResponse::deserialize(answer)?.message_id;
    Ok(PromptAnswer::Accepted {
        message_id: message_id.to_string(),
    })
}

pub(super) fn session_update(params: &Value) -> serde_json::Result<SessionUpdate> {
    let notification = acp::UpdateSessionNotification::deserialize(params)?;
    Ok(SessionUpdate {
        session_id: NativeSessionId::new(notification.session_id.to_string()),
        update: update(notification.update, params)?,
    })
}

/// `params` hold the same update as it was on the wire.
fn update(update: acp::SessionUpdate, params: &Value) -> serde_json::Result<Update> {
    let raw = &params["update"];
    Ok(match update {
        acp::SessionUpdate::UserMessageChunk(chunk) => {
            let block = wire::reported_block(serde_json::to_value(chunk.content)?);
            Update::UserMessage {
                message_id: Some(chunk.message_id.to_string()),
                change: Change::Append(vec![block]),
            }
        }
        acp::SessionUpdate::UserMessage(message) => {
            let Some(blocks) = blocks(message.content)? else {
                return Ok(Update::Ignored);
            };
            Update::UserMessage {
                message_id: Some(message.message_id.to_string()),
                change: Change::Replace(blocks.into_iter().map(wire::reported_block).collect()),
            }
        }
        acp::SessionUpdate::AgentMessageChunk(chunk) => text_chunk(BlockKind::Text, chunk)?,
        acp::SessionUpdate::AgentThoughtChunk(chunk) => text_chunk(BlockKind::Thinking, chunk)?,
        acp::SessionUpdate::AgentMessage(message) => {
            whole_text(BlockKind::Text, &message.message_id, message.content)?
        }
        acp::SessionUpdate::AgentThought(thought) => {
            whole_text(BlockKind::Thinking, &thought.message_id, thought.content)?
        }
        acp::SessionUpdate::ToolCallUpdate(call) => {
            let content = match call.content {
                MaybeUndefined::Undefined => None,
                MaybeUndefined::Null => Some(Vec::new()),
                MaybeUndefined::Value(content) => Some(wire::tool_contents(content)?),
            };
            Update::ToolCall(ToolCallPatch {
                id: ToolCallId::new(call.tool_call_id.to_string()),
                name: call.name.take(),
                title: call.title.take(),
                kind: call.kind.take().map(ToolCallKind::read).transpose()?,
                input: call.raw_input.take(),
                output: call.raw_output.take(),
                status: call.status.take().map(|status| progress(&status)),
                content: content.map(Change::Replace),
            })
        }
        acp::SessionUpdate::ToolCallContentChunk(chunk) => Update::ToolCall(ToolCallPatch {
            id: ToolCallId::new(chunk.tool_call_id.to_string()),
            name: None,
            title: None,
            kind: None,
            input: None,
            output: None,
            status: None,
            content: Some(Change::Append(wire::tool_contents(vec![chunk.content])?)),
        }),
        acp::SessionUpdate::TerminalUpdate(terminal) => {
            let output = match terminal.output {
                MaybeUndefined::Undefined => return Ok(Update::Ignored),
                MaybeUndefined::Null => Vec::new(),
                MaybeUndefined::Value(output) => wire::decode_base64(&output.data)?,
            };
            Update::Terminal {
                id: terminal.terminal_id.to_string(),
                output: Change::Replace(output),
            }
        }
        acp::SessionUpdate::TerminalOutputChunk(chunk) => Update::Terminal {
            id: chunk.terminal_id.to_string(),
            output: Change::Append(wire::decode_base64(&chunk.data)?),
        },
        acp::SessionUpdate::StateUpdate(state) => state_update(state, raw),
        acp::SessionUpdate::ConfigOptionUpdate(options) => {
            model(&options.config_options).map_or(Update::Ignored, Update::Model)
        }
        acp::SessionUpdate::UsageUpdate(usage) => Update::Usage {
            used: patch(usage.used),
            size: patch(usage.size),
            cost: patch(usage.cost)
                .map(|cost| cost.and_then(|cost| wire::cost(cost.amount, &cost.currency))),
        },
        acp::SessionUpdate::Notice(notice) => Update::Notice {
            level: match notice.severity {
                acp::NoticeSeverity::Error => NoticeLevel::Error,
                acp::NoticeSeverity::Warning => NoticeLevel::Warning,
                _ => NoticeLevel::Info,
            },
            text: match notice.description {
                Some(description) => format!("{}: {description}", notice.title),
                None => notice.title,
            },
        },
        acp::SessionUpdate::Other(other) => match other.session_update.as_str() {
            // The stable types don't have it yet.
            "token_usage" => TokenUsage::read(raw)
                .map_or(Update::Unknown(other.session_update), Update::TokenUsage),
            _ => Update::Unknown(other.session_update),
        },
        // Steady never asks for a replay.
        acp::SessionUpdate::ReplayComplete(_)
        // Not supported yet.
        | acp::SessionUpdate::PlanUpdate(_)
        | acp::SessionUpdate::PlanRemoved(_)
        | acp::SessionUpdate::AvailableCommandsUpdate(_)
        | acp::SessionUpdate::SessionInfoUpdate(_)
        | acp::SessionUpdate::CompactionUpdate(_)
        | acp::SessionUpdate::CompactionSummaryChunk(_)
        | acp::SessionUpdate::SubagentUpdate(_)
        | acp::SessionUpdate::SessionMessage(_)
        | acp::SessionUpdate::SessionMessageChunk(_) => Update::Ignored,
        _ => Update::Unknown(wire::update_name(params)),
    })
}

fn text_chunk(kind: BlockKind, chunk: acp::ContentChunk) -> serde_json::Result<Update> {
    let (text, rest) = wire::split_text(vec![serde_json::to_value(chunk.content)?]);
    Ok(Update::Text {
        kind,
        message_id: Some(chunk.message_id.to_string()),
        change: Change::Append(text),
        rest,
    })
}

fn whole_text(
    kind: BlockKind,
    message_id: &acp::MessageId,
    content: MaybeUndefined<Vec<acp::ContentBlock>>,
) -> serde_json::Result<Update> {
    let Some(blocks) = blocks(content)? else {
        return Ok(Update::Ignored);
    };
    let (text, rest) = wire::split_text(blocks);
    Ok(Update::Text {
        kind,
        message_id: Some(message_id.to_string()),
        change: Change::Replace(text),
        rest,
    })
}

/// The content that replaces a message's, or `None` when the update leaves it alone.
fn blocks(
    content: MaybeUndefined<Vec<acp::ContentBlock>>,
) -> serde_json::Result<Option<Vec<Value>>> {
    let blocks = match content {
        MaybeUndefined::Undefined => return Ok(None),
        MaybeUndefined::Null => Vec::new(),
        MaybeUndefined::Value(blocks) => blocks,
    };
    let blocks: serde_json::Result<_> = blocks.into_iter().map(serde_json::to_value).collect();
    blocks.map(Some)
}

fn patch<T>(value: MaybeUndefined<T>) -> Patch<T> {
    match value {
        MaybeUndefined::Undefined => None,
        MaybeUndefined::Null => Some(None),
        MaybeUndefined::Value(value) => Some(Some(value)),
    }
}

fn progress(status: &acp::ToolCallStatus) -> ToolCallProgress {
    match status {
        acp::ToolCallStatus::Pending => ToolCallProgress::Pending,
        acp::ToolCallStatus::Completed => ToolCallProgress::Completed,
        acp::ToolCallStatus::Failed | acp::ToolCallStatus::Cancelled => ToolCallProgress::Failed,
        // A status that isn't known counts as still in progress.
        _ => ToolCallProgress::Running,
    }
}

fn state_update(state: acp::StateUpdate, raw: &Value) -> Update {
    match state {
        acp::StateUpdate::Running(_) | acp::StateUpdate::RequiresAction(_) => Update::Working,
        acp::StateUpdate::Idle(idle) => Update::Idle {
            outcome: outcome(idle.stop_reason),
            usage: TokenUsage::read(raw),
            background: idle.background.map(background),
        },
        // The agent lost sight of its work, which says nothing about how that goes.
        acp::StateUpdate::Unknown(_) => Update::Ignored,
        acp::StateUpdate::Other(other) => Update::Unknown(format!("state_update/{}", other.state)),
        _ => Update::Unknown("state_update".to_owned()),
    }
}

fn background(work: Vec<acp::BackgroundWork>) -> Background {
    let mut background = Background::default();
    for work in work {
        match work {
            acp::BackgroundWork::ToolCall(call) => {
                let id = ToolCallId::new(call.tool_call_id.to_string());
                background.calls.push(id);
            }
            acp::BackgroundWork::Terminal(terminal) => {
                background.terminals.push(terminal.terminal_id.to_string());
            }
            // Child sessions, and work of a kind that has nothing to do with a tool call.
            _ => {}
        }
    }
    background
}

fn outcome(reason: Option<acp::StopReason>) -> TurnOutcome {
    match reason {
        // An agent need not give a reason.
        None | Some(acp::StopReason::EndTurn) => TurnOutcome::Completed,
        Some(acp::StopReason::Cancelled) => TurnOutcome::Interrupted,
        Some(acp::StopReason::MaxTokens) => wire::stopped("max_tokens"),
        Some(acp::StopReason::MaxTurnRequests) => wire::stopped("max_turn_requests"),
        Some(acp::StopReason::Refusal) => wire::stopped("refusal"),
        Some(acp::StopReason::Error(reason)) => TurnOutcome::Failed {
            error: reason.error.map_or_else(
                || "The Harness stopped with an error".to_owned(),
                |error| wire::error_text(&error),
            ),
        },
        Some(acp::StopReason::Other(reason)) => wire::stopped(&reason.stop_reason),
        Some(_) => wire::stopped("unknown"),
    }
}
