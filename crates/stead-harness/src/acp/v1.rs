//! ACP v1: one `session/prompt` request is one Turn, and its answer ends it.

use std::path::Path;

use agent_client_protocol::schema::{MaybeUndefined, ProtocolVersion};
use agent_client_protocol::v1::schema as acp;
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::modes::{ConfigChange, Setting};
use super::usage::TokenUsage;
use super::v2;
use super::wire::{
    self, Agent, Change, ConfigOptionValue, ConfigOptions, OpenInstructions, Opened, Outgoing,
    Permission, PromptAnswer, PromptContent, Reopen, SessionUpdate, Setup, Subject, ToolCallKind,
    ToolCallPatch, ToolCallProgress, Update,
};
use crate::blocks::BlockKind;
use crate::command::ContentBlock;
use crate::event::{NativeSessionId, ToolCallId, TurnOutcome};
use crate::launch::McpServerSpec;
use crate::model_option::ModelOptionValue;

const METHODS: acp::AgentMethodNames = acp::AGENT_METHOD_NAMES;

/// `is_generic` leaves out what only a generic agent is asked for: agy has neither compaction
/// updates nor switches among its config options.
pub(super) fn initialize(is_generic: bool) -> Outgoing {
    let info = acp::Implementation::new("stead", env!("CARGO_PKG_VERSION")).title("Stead");
    // The default capabilities have neither `fs` nor `terminal`, so that agents use their own
    // tools. Cursors are of no use here: a rewind needs v2, and a fork at one needs message ids
    // that stay the same. Generic ACP v1 advertises `session.compaction` so prompt-borne
    // instructions can be re-sent after a compaction; agy uses `_meta` natively and does not
    // implement ACP compaction updates. An agent offers a switch as a `boolean` option only to a
    // client that says it takes them.
    let forms = acp::ElicitationFormCapabilities::new();
    let mut capabilities = acp::ClientCapabilities::new()
        .elicitation(acp::ElicitationCapabilities::new().form(forms))
        .plan(acp::PlanCapabilities::new())
        .subagents(acp::SubagentCapabilities::new());
    if is_generic {
        let booleans = acp::SessionConfigOptionsCapabilities::new()
            .boolean(acp::BooleanConfigOptionCapabilities::new());
        let session = acp::ClientSessionCapabilities::new()
            .compaction(acp::CompactionCapabilities::new())
            .config_options(booleans);
        capabilities = capabilities.session(session);
    }
    let request = acp::InitializeRequest::new(ProtocolVersion::V1)
        .client_info(info)
        .client_capabilities(capabilities);
    Outgoing::new(METHODS.initialize, request)
}

pub(super) fn agent(answer: &Value) -> serde_json::Result<Agent> {
    let answer = acp::InitializeResponse::deserialize(answer)?;
    let capabilities = answer.agent_capabilities;
    let session = capabilities.session_capabilities;
    let reopens = if session.resume.is_some() {
        Some(Reopen::Resume)
    } else {
        capabilities.load_session.then_some(Reopen::Load)
    };
    let prompts = capabilities.prompt_capabilities;
    let (name, version) = answer.agent_info.map_or((None, None), |info| {
        (Some(info.title.unwrap_or(info.name)), Some(info.version))
    });
    let takes_agy_instructions = capabilities
        .meta
        .as_ref()
        .and_then(|meta| meta.get("antigravity"))
        .and_then(|agy| agy.get("systemPrompt"))
        .and_then(|sp| sp.get("append"))
        .and_then(Value::as_bool)
        == Some(true);
    Ok(Agent {
        name,
        version,
        reopens,
        takes: PromptContent {
            image: prompts.image,
            audio: prompts.audio,
            embedded_context: prompts.embedded_context,
        },
        forks: session.fork.is_some(),
        renames: session.title.is_some(),
        takes_instructions: session.system_prompt.is_some(),
        takes_agy_instructions,
        supports_stdio_mcp: true,
    })
}

fn to_mcp_server(spec: &McpServerSpec) -> acp::McpServer {
    let env = spec
        .env
        .iter()
        .map(|(name, value)| acp::EnvVariable::new(name.clone(), value.clone()))
        .collect();
    acp::McpServer::Stdio(
        acp::McpServerStdio::new(spec.name.clone(), spec.command.clone())
            .args(spec.args.clone())
            .env(env),
    )
}

fn open_system_prompt(instructions: Option<OpenInstructions<'_>>) -> Option<acp::SystemPrompt> {
    match instructions {
        Some(OpenInstructions::Acp(text)) => {
            Some(acp::SystemPrompt::new(vec![acp::ContentBlock::from(
                text.to_owned(),
            )]))
        }
        _ => None,
    }
}

fn open_agy_meta(instructions: Option<OpenInstructions<'_>>) -> Option<acp::Meta> {
    match instructions {
        Some(OpenInstructions::Agy(text)) => {
            let mut meta = acp::Meta::new();
            meta.insert(
                "antigravity".to_owned(),
                json!({ "systemPrompt": { "append": text } }),
            );
            Some(meta)
        }
        _ => None,
    }
}

pub(super) fn open(
    cwd: &Path,
    setup: &Setup<'_>,
    mcp_server: Option<&McpServerSpec>,
    instructions: Option<OpenInstructions<'_>>,
) -> Outgoing {
    let mcp_servers: Vec<acp::McpServer> = mcp_server.map(to_mcp_server).into_iter().collect();
    let system_prompt = open_system_prompt(instructions);
    let meta = open_agy_meta(instructions);
    match setup {
        Setup::New => Outgoing::new(
            METHODS.session_new,
            acp::NewSessionRequest::new(cwd)
                .mcp_servers(mcp_servers)
                .system_prompt(system_prompt)
                .meta(meta),
        ),
        Setup::Existing(id, Reopen::Resume) => Outgoing::new(
            METHODS.session_resume,
            acp::ResumeSessionRequest::new(id.to_string(), cwd)
                .mcp_servers(mcp_servers)
                .system_prompt(system_prompt)
                .meta(meta),
        ),
        // Loading always replays the session.
        Setup::Existing(id, Reopen::Load) => Outgoing::new(
            METHODS.session_load,
            acp::LoadSessionRequest::new(id.to_string(), cwd)
                .mcp_servers(mcp_servers)
                .system_prompt(system_prompt)
                .meta(meta),
        ),
        Setup::Replayed(id) => Outgoing::new(
            METHODS.session_load,
            acp::LoadSessionRequest::new(id.to_string(), cwd),
        ),
        Setup::Fork(id, cursor_id) => Outgoing::new(
            METHODS.session_fork,
            acp::ForkSessionRequest::new(id.to_string(), cwd)
                .cursor_id(cursor_id.map(|id| acp::CursorId::new(id.to_owned())))
                .mcp_servers(mcp_servers)
                .system_prompt(system_prompt)
                .meta(meta),
        ),
    }
}

pub(super) fn opened(answer: &Value) -> serde_json::Result<Opened> {
    /// What the answers to `session/new`, `session/resume`, `session/load` and `session/fork`
    /// share.
    #[derive(Default, Deserialize)]
    #[serde(rename_all = "camelCase", default)]
    struct Answer {
        session_id: Option<acp::SessionId>,
        config_options: Value,
        modes: Option<acp::SessionModeState>,
        models: Option<Models>,
    }
    /// From before models were config options. The schema doesn't have it any more, but agents
    /// still do.
    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct Models {
        current_model_id: String,
        #[serde(default)]
        available_models: Vec<ModelEntry>,
    }
    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct ModelEntry {
        model_id: String,
        #[serde(default)]
        name: Option<String>,
        #[serde(default)]
        description: Option<String>,
    }
    let answer = Option::<Answer>::deserialize(answer)?.unwrap_or_default();
    let modes = answer.modes.map(|modes| {
        let ids = modes.available_modes.iter().map(|mode| mode.id.to_string());
        (modes.current_mode_id.to_string(), ids.collect())
    });
    let models = answer.models.map(|models| {
        let available = models
            .available_models
            .into_iter()
            .filter_map(|model| {
                let id = model.model_id.trim().to_owned();
                if id.is_empty() {
                    return None;
                }
                let name = model
                    .name
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_owned);
                let description = model
                    .description
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_owned);
                Some(ConfigOptionValue {
                    value: id,
                    name,
                    description,
                })
            })
            .collect();
        (models.current_model_id, available)
    });
    Ok(Opened {
        session_id: answer.session_id.map(|id| id.to_string()),
        options: options(&answer.config_options),
        modes,
        models,
        commands: Vec::new(),
    })
}

pub(super) fn configure(session_id: &NativeSessionId, change: &ConfigChange) -> Outgoing {
    let session_id = session_id.to_string();
    let value = change.value.clone();
    match (&change.option_id, change.setting) {
        (None, Setting::Mode) => Outgoing::new(
            METHODS.session_set_mode,
            acp::SetSessionModeRequest::new(session_id, value),
        ),
        // Like the models, this is no longer in the schema.
        (None, Setting::Model | Setting::Effort) => Outgoing::new(
            "session/set_model",
            json!({"sessionId": session_id, "modelId": value}),
        ),
        (Some(option_id), _) => Outgoing::new(
            METHODS.session_set_config_option,
            acp::SetSessionConfigOptionRequest::new(
                session_id,
                option_id.clone(),
                acp::SessionConfigOptionValue::value_id(value),
            ),
        ),
    }
}

pub(super) fn options(list: &Value) -> ConfigOptions {
    wire::config_options::<acp::SessionConfigOption>(list)
}

pub(super) fn set_option(
    session_id: &NativeSessionId,
    option_id: &str,
    value: &ModelOptionValue,
) -> Outgoing {
    let value = match value {
        ModelOptionValue::Switch(on) => acp::SessionConfigOptionValue::boolean(*on),
        ModelOptionValue::Choice(value) => acp::SessionConfigOptionValue::value_id(value.clone()),
    };
    Outgoing::new(
        METHODS.session_set_config_option,
        acp::SetSessionConfigOptionRequest::new(
            session_id.to_string(),
            option_id.to_owned(),
            value,
        ),
    )
}

pub(super) fn permission(params: &Value) -> serde_json::Result<Permission> {
    let request = acp::RequestPermissionRequest::deserialize(params)?;
    Ok(Permission {
        session_id: NativeSessionId::new(request.session_id.to_string()),
        title: None,
        reason: None,
        subject: Subject::Call(tool_call(request.tool_call)?),
        options: wire::approval_options(request.options)?,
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
        acp::SessionUpdate::ToolCallUpdate(call) => Update::ToolCall(tool_call(call)?),
        acp::SessionUpdate::Plan(plan) => Update::Plan {
            id: String::new(),
            plan: v2::steps(as_v2(plan.entries)?),
        },
        acp::SessionUpdate::PlanUpdate(update) => v2::plan(as_v2(update)?),
        acp::SessionUpdate::SubagentUpdate(mut update) => {
            // They aren't used, and v2 is stricter about them.
            update.cwd = MaybeUndefined::Undefined;
            update.additional_directories = MaybeUndefined::Undefined;
            v2::subagent(as_v2(update)?)
        }
        acp::SessionUpdate::PlanRemoved(plan) => Update::PlanRemoved {
            id: plan.plan_id.to_string(),
        },
        acp::SessionUpdate::AvailableCommandsUpdate(commands) => {
            Update::Commands(wire::commands(commands.available_commands)?)
        }
        acp::SessionUpdate::CurrentModeUpdate(mode) => {
            Update::Mode(mode.current_mode_id.to_string())
        }
        acp::SessionUpdate::ConfigOptionUpdate(_) => {
            Update::Options(options(&params["update"]["configOptions"]))
        }
        acp::SessionUpdate::SessionInfoUpdate(info) => match info.title {
            MaybeUndefined::Undefined => Update::Ignored,
            MaybeUndefined::Null => Update::Title(None),
            MaybeUndefined::Value(title) => Update::Title(Some(title)),
        },
        acp::SessionUpdate::UsageUpdate(usage) => Update::Usage {
            used: Some(Some(usage.used)),
            size: Some(Some(usage.size)),
            cost: usage
                .cost
                .map(|cost| wire::cost(cost.amount, &cost.currency)),
        },
        acp::SessionUpdate::CompactionUpdate(update) => {
            if update.status == acp::CompactionStatus::Completed {
                Update::Compacted {
                    id: update.compaction_id.to_string(),
                }
            } else {
                Update::Ignored
            }
        }
        // Messages between an agent and its Subagents, which have no Harness event.
        acp::SessionUpdate::SessionMessage(_)
        | acp::SessionUpdate::SessionMessageChunk(_)
        // Only for clients that ask for it, which Stead doesn't.
        | acp::SessionUpdate::Notice(_)
        | acp::SessionUpdate::CompactionSummaryChunk(_)
        | acp::SessionUpdate::CursorUpdate(_)
        | acp::SessionUpdate::SessionRewound(_) => Update::Ignored,
        _ => Update::Unknown(wire::update_name(params)),
    };
    Ok(SessionUpdate {
        session_id: NativeSessionId::new(notification.session_id.to_string()),
        update,
    })
}

/// Turns a v1 type into the v2 type that has the same wire format.
fn as_v2<T: DeserializeOwned>(value: impl Serialize) -> serde_json::Result<T> {
    serde_json::from_value(serde_json::to_value(value)?)
}

fn tool_call(call: acp::ToolCallUpdate) -> serde_json::Result<ToolCallPatch> {
    let fields = call.fields;
    let content = fields.content.map(wire::tool_contents).transpose()?;
    Ok(ToolCallPatch {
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
