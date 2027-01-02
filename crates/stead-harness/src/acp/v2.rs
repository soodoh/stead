//! ACP v2: `state_update` starts and ends a Turn, and the answer to `session/prompt` only says
//! that the agent took the message.

use std::path::Path;

use agent_client_protocol::schema::{MaybeUndefined, ProtocolVersion};
use agent_client_protocol::v2::schema as acp;
use serde::Deserialize;
use serde_json::{Value, json};

use super::cursors::{CursorPatch, Entity, Place, Uses};
use super::modes::ConfigChange;
use super::subagents::{Activity, SubagentPatch};
use super::usage::TokenUsage;
use super::v1;
use super::wire::{
    self, Agent, Background, Change, ConfigOptions, OpenInstructions, Opened, Outgoing, Patch,
    Permission, PromptAnswer, PromptContent, Reopen, SessionUpdate, Setup, Subject, ToolCallKind,
    ToolCallPatch, ToolCallProgress, Update, Work,
};
use crate::blocks::BlockKind;
use crate::command::{CommandId, ContentBlock};
use crate::event::{
    NativeSessionId, NoticeLevel, PlanContent, SubagentScope, TodoItem, TodoStatus, ToolCallId,
    TurnOutcome,
};
use crate::launch::McpServerSpec;
use crate::model_option::ModelOptionValue;

const METHODS: acp::AgentMethodNames = acp::AGENT_METHOD_NAMES;

/// The offer of v2, which only a generic agent gets. It also holds what a v1 agent reads, since
/// one may accept the offer by answering with v1 and is then not sent `initialize` again.
pub(super) fn initialize() -> Outgoing {
    let info = acp::Implementation::new("stead", env!("CARGO_PKG_VERSION")).title("Stead");
    let forms = acp::ElicitationFormCapabilities::new();
    let rewinds = acp::SessionRewindCapabilities::new();
    let capabilities = acp::ClientCapabilities::new()
        .elicitation(acp::ElicitationCapabilities::new().form(forms))
        .session(acp::ClientSessionCapabilities::new().rewind(rewinds));
    let request = acp::InitializeRequest::new(ProtocolVersion::V2, info).capabilities(capabilities);
    let mut offer = Outgoing::new(METHODS.initialize, request);
    let mut v1_params = v1::initialize(true).params;
    for field in ["clientCapabilities", "clientInfo"] {
        offer.params[field] = v1_params[field].take();
    }
    offer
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
        forks: session.fork.is_some(),
        renames: session.title.is_some(),
        takes_instructions: session.system_prompt.is_some(),
        takes_agy_instructions: false,
        supports_stdio_mcp: session
            .mcp
            .as_ref()
            .and_then(|mcp| mcp.stdio.as_ref())
            .is_some(),
    }))
}

fn to_mcp_server(spec: &McpServerSpec) -> acp::McpServer {
    let env = spec
        .env
        .iter()
        .map(|(name, value)| acp::EnvVariable::new(name.clone(), value.clone()))
        .collect();
    acp::McpServer::Stdio(
        acp::McpServerStdio::new(
            spec.name.clone(),
            acp::AbsolutePath::new(spec.command.clone()),
        )
        .args(spec.args.clone())
        .env(env),
    )
}

pub(super) fn open(
    cwd: &Path,
    setup: &Setup<'_>,
    mcp_server: Option<&McpServerSpec>,
    instructions: Option<OpenInstructions<'_>>,
) -> Outgoing {
    let mcp_servers: Vec<acp::McpServer> = mcp_server.map(to_mcp_server).into_iter().collect();
    let system_prompt = match instructions {
        Some(OpenInstructions::Acp(text)) => {
            Some(acp::SystemPrompt::new(vec![acp::ContentBlock::from(
                text.to_owned(),
            )]))
        }
        _ => None,
    };
    match setup {
        Setup::New => Outgoing::new(
            METHODS.session_new,
            acp::NewSessionRequest::new(cwd)
                .mcp_servers(mcp_servers)
                .system_prompt(system_prompt),
        ),
        // Without `replayFrom` the agent doesn't replay the conversation.
        Setup::Existing(id, _) => Outgoing::new(
            METHODS.session_resume,
            acp::ResumeSessionRequest::new(id.to_string(), cwd)
                .mcp_servers(mcp_servers)
                .system_prompt(system_prompt),
        ),
        Setup::Replayed(id) => Outgoing::new(
            METHODS.session_resume,
            acp::ResumeSessionRequest::new(id.to_string(), cwd)
                .replay_from(acp::ReplayFrom::Start(acp::ReplayFromStart::new())),
        ),
        Setup::Fork(id, cursor_id) => Outgoing::new(
            METHODS.session_fork,
            acp::ForkSessionRequest::new(id.to_string(), cwd)
                .cursor_id(cursor_id.map(acp::CursorId::new))
                .mcp_servers(mcp_servers)
                .system_prompt(system_prompt),
        ),
    }
}

pub(super) fn opened(answer: &Value) -> serde_json::Result<Opened> {
    // What the answers to `session/new`, `session/resume` and `session/fork` share.
    let commands = wire::known_items::<acp::AvailableCommand>(&answer["availableCommands"]);
    Ok(Opened {
        session_id: Option::deserialize(&answer["sessionId"])?,
        options: options(&answer["configOptions"]),
        commands: wire::commands(commands)?,
        ..Opened::default()
    })
}

pub(super) fn configure(session_id: &NativeSessionId, change: &ConfigChange) -> Outgoing {
    // Everything that can be set is a config option in v2.
    let option_id = change.option_id.clone().unwrap_or_default();
    let value = acp::SessionConfigOptionValue::id(change.value.clone());
    Outgoing::new(
        METHODS.session_set_config_option,
        acp::SetSessionConfigOptionRequest::new(session_id.to_string(), option_id, value),
    )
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
        ModelOptionValue::Choice(value) => acp::SessionConfigOptionValue::id(value.clone()),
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
    let subject = match request.subject {
        Some(acp::RequestPermissionSubject::ToolCall(subject)) => {
            Subject::Call(tool_call(subject.tool_call)?)
        }
        Some(acp::RequestPermissionSubject::Command(subject)) => Subject::Command {
            input: json!({"command": subject.command, "cwd": subject.cwd}),
            call_id: subject
                .tool_call_id
                .map(|id| ToolCallId::new(id.to_string())),
            terminal_id: subject.terminal_id.map(|id| id.to_string()),
        },
        Some(subject) => Subject::Other(serde_json::to_value(subject)?),
        None => Subject::Other(Value::Null),
    };
    Ok(Permission {
        session_id: NativeSessionId::new(request.session_id.to_string()),
        title: Some(request.title).filter(|title| !title.is_empty()),
        reason: request.description.filter(|reason| !reason.is_empty()),
        subject,
        options: wire::approval_options(request.options)?,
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
        acp::SessionUpdate::ToolCallUpdate(call) => Update::ToolCall(tool_call(call)?),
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
        acp::SessionUpdate::ConfigOptionUpdate(_) => {
            Update::Options(options(&raw["configOptions"]))
        }
        acp::SessionUpdate::PlanUpdate(update) => plan(update),
        acp::SessionUpdate::PlanRemoved(plan) => Update::PlanRemoved {
            id: plan.plan_id.to_string(),
        },
        acp::SessionUpdate::AvailableCommandsUpdate(commands) => {
            Update::Commands(wire::commands(commands.available_commands)?)
        }
        acp::SessionUpdate::SessionInfoUpdate(info) => {
            patch(info.title).map_or(Update::Ignored, Update::Title)
        }
        acp::SessionUpdate::CursorUpdate(update) => cursor(update),
        acp::SessionUpdate::SessionRewound(rewound) => Update::Rewound {
            cursor_id: rewound.cursor_id.to_string(),
        },
        acp::SessionUpdate::SubagentUpdate(update) => subagent(update),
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
        acp::SessionUpdate::CompactionUpdate(update) => {
            if update.status == MaybeUndefined::Value(acp::CompactionStatus::Completed) {
                Update::Compacted {
                    id: update.compaction_id.to_string(),
                }
            } else {
                Update::Ignored
            }
        }
        // The answer to the request for the replay says the same.
        acp::SessionUpdate::ReplayComplete(_)
        // These have no Harness event: compaction summary chunks, and messages between an agent
        // and its Subagents.
        | acp::SessionUpdate::CompactionSummaryChunk(_)
        | acp::SessionUpdate::SessionMessage(_)
        | acp::SessionUpdate::SessionMessageChunk(_) => Update::Ignored,
        _ => Update::Unknown(wire::update_name(params)),
    })
}

fn tool_call(call: acp::ToolCallUpdate) -> serde_json::Result<ToolCallPatch> {
    let content = match call.content {
        MaybeUndefined::Undefined => None,
        MaybeUndefined::Null => Some(Vec::new()),
        MaybeUndefined::Value(content) => Some(wire::tool_contents(content)?),
    };
    Ok(ToolCallPatch {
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

pub(super) fn plan(update: acp::PlanUpdate) -> Update {
    let (id, plan) = match update.plan {
        acp::PlanUpdateContent::Items(plan) => (plan.plan_id, steps(plan.entries)),
        acp::PlanUpdateContent::Markdown(plan) => {
            (plan.plan_id, PlanContent::Markdown { text: plan.content })
        }
        acp::PlanUpdateContent::Other(plan) => {
            return Update::Unknown(format!("plan_update/{}", plan.type_));
        }
        _ => return Update::Unknown("plan_update".to_owned()),
    };
    Update::Plan {
        id: id.to_string(),
        plan,
    }
}

/// A plan made of steps, without those that were dropped.
pub(super) fn steps(entries: Vec<acp::PlanEntry>) -> PlanContent {
    let steps = entries.into_iter().filter_map(|entry| {
        let status = match entry.status {
            acp::PlanEntryStatus::InProgress => TodoStatus::InProgress,
            acp::PlanEntryStatus::Completed => TodoStatus::Completed,
            acp::PlanEntryStatus::Cancelled => return None,
            _ => TodoStatus::Pending,
        };
        Some(TodoItem::new(entry.content, status))
    });
    PlanContent::Steps {
        steps: steps.collect(),
    }
}

fn cursor(update: acp::CursorUpdate) -> Update {
    let message =
        |anchor: acp::CursorMessageAnchor| (anchor.message_id.to_string(), anchor.position);
    let place = match update.anchor {
        Some(acp::CursorAnchor::UserMessage(anchor)) => {
            let (id, position) = message(anchor);
            Some((Entity::UserMessage(id), position))
        }
        Some(acp::CursorAnchor::AgentMessage(anchor)) => {
            let (id, position) = message(anchor);
            Some((Entity::AgentMessage(id), position))
        }
        Some(acp::CursorAnchor::AgentThought(anchor)) => {
            let (id, position) = message(anchor);
            Some((Entity::AgentThought(id), position))
        }
        Some(acp::CursorAnchor::ToolCall(anchor)) => Some((
            Entity::ToolCall(anchor.tool_call_id.to_string()),
            anchor.position,
        )),
        _ => None,
    };
    let place = place.and_then(|(entity, position)| {
        let is_after = match position {
            acp::CursorAnchorPosition::Before => false,
            acp::CursorAnchorPosition::After => true,
            _ => return None,
        };
        Some(Place { entity, is_after })
    });
    let uses = |uses: acp::CursorCapabilities| Uses {
        fork: uses.fork.is_some(),
        rewind: uses.rewind.is_some(),
    };
    Update::Cursor(CursorPatch {
        id: update.cursor_id.to_string(),
        place,
        uses: patch(update.capabilities).map(|it| it.map(uses)),
    })
}

pub(super) fn subagent(update: acp::SubagentUpdate) -> Update {
    let activity = match update.state.take() {
        Some(acp::StateUpdate::Running(state)) => Some(Activity {
            outcome: None,
            background: state.background.map(background),
        }),
        Some(acp::StateUpdate::RequiresAction(state)) => Some(Activity {
            outcome: None,
            background: state.background.map(background),
        }),
        Some(acp::StateUpdate::Idle(idle)) => Some(Activity {
            outcome: Some(outcome(idle.stop_reason)),
            background: idle.background.map(background),
        }),
        // Not known, which is no reason to say that it started or stopped.
        _ => None,
    };
    Update::Subagent(SubagentPatch {
        subagent: SubagentScope::new(update.session_id.to_string()),
        title: patch(update.title),
        description: patch(update.description),
        can_cancel: patch(update.capabilities).map(|it| it.map(|it| it.cancel.is_some())),
        activity,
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
        acp::StateUpdate::Running(state) => Update::Working {
            background: state.background.map(background),
        },
        acp::StateUpdate::RequiresAction(state) => Update::Working {
            background: state.background.map(background),
        },
        acp::StateUpdate::Idle(idle) => Update::Idle {
            outcome: outcome(idle.stop_reason),
            usage: TokenUsage::read(raw),
            background: idle.background.map(background),
        },
        acp::StateUpdate::Unknown(state) => Update::OutOfSight {
            background: state.background.map(background),
        },
        acp::StateUpdate::Other(other) => Update::Unknown(format!("state_update/{}", other.state)),
        _ => Update::Unknown("state_update".to_owned()),
    }
}

fn background(work: Vec<acp::BackgroundWork>) -> Background {
    let work = work.into_iter().map(|work| match work {
        acp::BackgroundWork::ToolCall(call) => Work::Call {
            id: ToolCallId::new(call.tool_call_id.to_string()),
        },
        acp::BackgroundWork::Terminal(terminal) => Work::Terminal {
            id: terminal.terminal_id.to_string(),
        },
        acp::BackgroundWork::Subagent(subagent) => Work::Subagent {
            id: SubagentScope::new(subagent.session_id.to_string()),
        },
        acp::BackgroundWork::Other(other) => Work::Other {
            wire_type: other.kind,
        },
        _ => Work::Other {
            wire_type: "unknown".to_owned(),
        },
    });
    Background(work.collect())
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
