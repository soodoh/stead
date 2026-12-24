//! ACP v1: one `session/prompt` request is one Turn, and its answer ends it.

use std::path::Path;

use agent_client_protocol::schema::ProtocolVersion;
use agent_client_protocol::v1::schema as acp;
use serde::Deserialize;
use serde_json::Value;

use super::usage::TokenUsage;
use super::wire::{
    self, Agent, Change, Opened, Outgoing, PromptAnswer, PromptContent, Reopen, SessionUpdate,
    Setup, ToolCallKind, ToolCallPatch, ToolCallProgress, Update,
};
use crate::blocks::BlockKind;
use crate::command::ContentBlock;
use crate::event::{NativeSessionId, ToolCallId, TurnOutcome};

const METHODS: acp::AgentMethodNames = acp::AGENT_METHOD_NAMES;

pub(super) fn initialize() -> Outgoing {
    let info = acp::Implementation::new("stead", env!("CARGO_PKG_VERSION")).title("Stead");
    // The default capabilities have neither `fs` nor `terminal`, so that agents use their own
    // tools.
    let request = acp::InitializeRequest::new(ProtocolVersion::V1).client_info(info);
    Outgoing::new(METHODS.initialize, request)
}

pub(super) fn agent(answer: &Value) -> serde_json::Result<Agent> {
    let answer = acp::InitializeResponse::deserialize(answer)?;
    let capabilities = answer.agent_capabilities;
    let reopens = if capabilities.session_capabilities.resume.is_some() {
        Some(Reopen::Resume)
    } else {
        capabilities.load_session.then_some(Reopen::Load)
    };
    let prompts = capabilities.prompt_capabilities;
    let (name, version) = answer.agent_info.map_or((None, None), |info| {
        (Some(info.title.unwrap_or(info.name)), Some(info.version))
    });
    Ok(Agent {
        name,
        version,
        reopens,
        takes: PromptContent {
            image: prompts.image,
            audio: prompts.audio,
            embedded_context: prompts.embedded_context,
        },
    })
}

pub(super) fn open(cwd: &Path, setup: &Setup<'_>) -> Outgoing {
    match setup {
        Setup::New => Outgoing::new(METHODS.session_new, acp::NewSessionRequest::new(cwd)),
        Setup::Existing(id, Reopen::Resume) => Outgoing::new(
            METHODS.session_resume,
            acp::ResumeSessionRequest::new(id.to_string(), cwd),
        ),
        Setup::Existing(id, Reopen::Load) => Outgoing::new(
            METHODS.session_load,
            acp::LoadSessionRequest::new(id.to_string(), cwd),
        ),
    }
}

pub(super) fn opened(answer: &Value) -> serde_json::Result<Opened> {
    /// What the answers to `session/new`, `session/resume` and `session/load` share.
    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct Answer {
        session_id: Option<acp::SessionId>,
        config_options: Option<Vec<acp::SessionConfigOption>>,
    }
    let answer = Option::<Answer>::deserialize(answer)?;
    Ok(answer.map_or(
        Opened {
            session_id: None,
            model: None,
        },
        |answer| Opened {
            session_id: answer.session_id.map(|id| id.to_string()),
            model: model(&answer.config_options.unwrap_or_default()),
        },
    ))
}

fn model(options: &[acp::SessionConfigOption]) -> Option<String> {
    options
        .iter()
        .find_map(|option| match (&option.category, &option.kind) {
            (
                Some(acp::SessionConfigOptionCategory::Model),
                acp::SessionConfigKind::Select(select),
            ) => Some(select.current_value.to_string()),
            _ => None,
        })
}

pub(super) fn prompt(
    session_id: &NativeSessionId,
    content: &[ContentBlock],
    allowed: PromptContent,
) -> Result<Outgoing, String> {
    let blocks: Vec<acp::ContentBlock> = wire::prompt_blocks(content, allowed)?;
    let request = acp::PromptRequest::new(session_id.to_string(), blocks);
    Ok(Outgoing::new(METHODS.session_prompt, request))
}

pub(super) fn cancel(session_id: &NativeSessionId) -> Outgoing {
    Outgoing::new(
        METHODS.session_cancel,
        acp::CancelNotification::new(session_id.to_string()),
    )
}

pub(super) fn prompt_answer(answer: &Value) -> serde_json::Result<PromptAnswer> {
    let outcome = match acp::PromptResponse::deserialize(answer)?.stop_reason {
        acp::StopReason::EndTurn => TurnOutcome::Completed,
        acp::StopReason::Cancelled => TurnOutcome::Interrupted,
        _ => wire::stopped(answer["stopReason"].as_str().unwrap_or_default()),
    };
    Ok(PromptAnswer::TurnFinished {
        outcome,
        usage: TokenUsage::read(answer),
    })
}

pub(super) fn session_update(params: &Value) -> serde_json::Result<SessionUpdate> {
    let notification = acp::SessionNotification::deserialize(params)?;
    let update = match notification.update {
        acp::SessionUpdate::UserMessageChunk(chunk) => {
            let block = wire::reported_block(serde_json::to_value(chunk.content)?);
            Update::UserMessage {
                message_id: chunk.message_id.map(|id| id.to_string()),
                change: Change::Append(vec![block]),
            }
        }
        acp::SessionUpdate::AgentMessageChunk(chunk) => text_chunk(BlockKind::Text, chunk)?,
        acp::SessionUpdate::AgentThoughtChunk(chunk) => text_chunk(BlockKind::Thinking, chunk)?,
        acp::SessionUpdate::ToolCall(call) => Update::ToolCall(ToolCallPatch {
            id: ToolCallId::new(call.tool_call_id.to_string()),
            name: call.name,
            title: Some(call.title),
            kind: Some(ToolCallKind::read(call.kind)?),
            input: call.raw_input,
            output: call.raw_output,
            status: Some(progress(call.status)),
            content: Some(Change::Replace(wire::tool_contents(call.content)?)),
        }),
        acp::SessionUpdate::ToolCallUpdate(call) => {
            let fields = call.fields;
            let content = fields.content.map(wire::tool_contents).transpose()?;
            Update::ToolCall(ToolCallPatch {
                id: ToolCallId::new(call.tool_call_id.to_string()),
                name: fields.name,
                title: fields.title,
                kind: fields.kind.map(ToolCallKind::read).transpose()?,
                input: fields.raw_input,
                output: fields.raw_output,
                status: fields.status.map(progress),
                content: content.map(Change::Replace),
            })
        }
        acp::SessionUpdate::ConfigOptionUpdate(options) => {
            model(&options.config_options).map_or(Update::Ignored, Update::Model)
        }
        acp::SessionUpdate::UsageUpdate(usage) => Update::Usage {
            used: Some(Some(usage.used)),
            size: Some(Some(usage.size)),
            cost: usage
                .cost
                .map(|cost| wire::cost(cost.amount, &cost.currency)),
        },
        // Not supported yet.
        acp::SessionUpdate::Plan(_)
        | acp::SessionUpdate::PlanUpdate(_)
        | acp::SessionUpdate::PlanRemoved(_)
        | acp::SessionUpdate::AvailableCommandsUpdate(_)
        | acp::SessionUpdate::CurrentModeUpdate(_)
        | acp::SessionUpdate::SessionInfoUpdate(_)
        | acp::SessionUpdate::SubagentUpdate(_)
        | acp::SessionUpdate::SessionMessage(_)
        | acp::SessionUpdate::SessionMessageChunk(_)
        // Only for clients that ask for it, which Stead doesn't.
        | acp::SessionUpdate::Notice(_)
        | acp::SessionUpdate::CompactionUpdate(_)
        | acp::SessionUpdate::CompactionSummaryChunk(_) => Update::Ignored,
        _ => Update::Unknown(wire::update_name(params)),
    };
    Ok(SessionUpdate {
        session_id: NativeSessionId::new(notification.session_id.to_string()),
        update,
    })
}

fn text_chunk(kind: BlockKind, chunk: acp::ContentChunk) -> serde_json::Result<Update> {
    let (text, rest) = wire::split_text(vec![serde_json::to_value(chunk.content)?]);
    Ok(Update::Text {
        kind,
        message_id: chunk.message_id.map(|id| id.to_string()),
        change: Change::Append(text),
        rest,
    })
}

fn progress(status: acp::ToolCallStatus) -> ToolCallProgress {
    match status {
        acp::ToolCallStatus::Pending => ToolCallProgress::Pending,
        acp::ToolCallStatus::Completed => ToolCallProgress::Completed,
        acp::ToolCallStatus::Failed => ToolCallProgress::Failed,
        _ => ToolCallProgress::Running,
    }
}
