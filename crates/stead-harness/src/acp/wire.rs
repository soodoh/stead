//! What the adapter exchanges with an agent, in terms that both protocol versions share.
//! [`v1`](super::v1) and [`v2`](super::v2) translate it from and to the official schema types.

use std::path::Path;

use agent_client_protocol::v2::schema as acp;
use base64::Engine as _;
use base64::prelude::BASE64_STANDARD;
use serde::de::{self, DeserializeOwned};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::cursors::{CursorPatch, Entity};
use super::modes::{ConfigChange, Setting};
use super::subagents::SubagentPatch;
use super::usage::TokenUsage;
use super::{v1, v2};
use crate::blocks::BlockKind;
use crate::command::{Attachment, CommandId, ContentBlock};
use crate::event::{
    Cost, HarnessCommand, HarnessCommandKind, NativeSessionId, NoticeLevel, PlanContent,
    SubagentScope, ToolCallId, ToolKind, TurnOutcome,
};
use crate::launch::McpServerSpec;
use crate::model_option::{
    ModelOption, ModelOptionChoice, ModelOptionValue, ReportedModelOption, SPEED_CATEGORY,
};
use crate::request::{ApprovalOption, ApprovalOptionKind, OptionId};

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
#[derive(Debug, Clone, Serialize, Deserialize)]
pub(super) struct Agent {
    /// The name to show for it.
    pub(super) name: Option<String>,
    pub(super) version: Option<String>,
    /// How it opens an existing session, if it can.
    pub(super) reopens: Option<Reopen>,
    pub(super) takes: PromptContent,
    /// Whether it can fork a session.
    #[serde(default)]
    pub(super) forks: bool,
    /// Whether a session can be given a title.
    #[serde(default)]
    pub(super) renames: bool,
    /// Whether a session can be given instructions of the client's.
    #[serde(default)]
    pub(super) takes_instructions: bool,
    /// Whether an Antigravity session advertises `_meta.antigravity.systemPrompt.append`.
    #[serde(default)]
    pub(super) takes_agy_instructions: bool,
    /// Whether the agent accepts stdio MCP servers on session open (implied in v1, explicit via
    /// `capabilities.session.mcp.stdio` in v2).
    #[serde(default = "default_true")]
    pub(super) supports_stdio_mcp: bool,
}

fn default_true() -> bool {
    true
}

impl Default for Agent {
    fn default() -> Self {
        Self {
            name: None,
            version: None,
            reopens: None,
            takes: PromptContent::default(),
            forks: false,
            renames: false,
            takes_instructions: false,
            takes_agy_instructions: false,
            supports_stdio_mcp: true,
        }
    }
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
    /// An existing session with everything in it reported again, which only v2 can ask for.
    Replayed(&'a NativeSessionId),
    /// A copy of a session, up to a cursor or else as far as the agent can copy it.
    Fork(&'a NativeSessionId, Option<&'a str>),
}

/// Native system-prompt append instructions to include on a session open request.
#[derive(Clone, Copy)]
pub(super) enum OpenInstructions<'a> {
    /// Standard ACP `systemPrompt` (`mode: "append"`).
    Acp(&'a str),
    /// Antigravity `_meta.antigravity.systemPrompt.append`.
    Agy(&'a str),
}

/// The answer to the request that opened the session.
#[derive(Default)]
pub(super) struct Opened {
    /// The id of a new session. An existing one keeps its own.
    pub(super) session_id: Option<String>,
    pub(super) options: ConfigOptions,
    /// The mode and all there are, where v1 has them apart from the options.
    pub(super) modes: Option<(String, Vec<String>)>,
    /// The current model and every available model, where a v1 agent has them apart from the
    /// options.
    pub(super) models: Option<(String, Vec<ConfigOptionValue>)>,
    pub(super) commands: Vec<HarnessCommand>,
}

/// One selectable value of a [`ConfigOption`] or legacy v1 model list.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct ConfigOptionValue {
    pub(super) value: String,
    pub(super) name: Option<String>,
    pub(super) description: Option<String>,
}

/// A config option for one of the settings that Stead knows.
#[derive(Debug)]
pub(super) struct ConfigOption {
    pub(super) id: String,
    pub(super) setting: Setting,
    pub(super) current: String,
    pub(super) values: Vec<ConfigOptionValue>,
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
    Working {
        /// What goes on beside it, or `None` when it doesn't say.
        background: Option<Background>,
    },
    /// The agent's work is over.
    Idle {
        outcome: TurnOutcome,
        usage: Option<TokenUsage>,
        /// What goes on without it, or `None` when it doesn't say.
        background: Option<Background>,
    },
    /// The agent lost sight of its work, which says nothing about how that goes.
    OutOfSight {
        background: Option<Background>,
    },
    Usage {
        used: Patch<u64>,
        size: Patch<u64>,
        cost: Patch<Cost>,
    },
    /// The tokens of one or more model calls.
    TokenUsage(TokenUsage),
    /// All the config options.
    Options(ConfigOptions),
    /// The mode, which v1 has apart from the options.
    Mode(String),
    Plan {
        /// Empty for the one plan that v1 gives no id.
        id: String,
        plan: PlanContent,
    },
    PlanRemoved {
        id: String,
    },
    /// All the commands.
    Commands(Vec<HarnessCommand>),
    Title(Option<String>),
    Cursor(CursorPatch),
    /// The session went back to a cursor.
    Rewound {
        cursor_id: String,
    },
    /// A compaction completed on the session.
    Compacted {
        id: String,
    },
    Subagent(SubagentPatch),
    Notice {
        level: NoticeLevel,
        text: String,
    },
    /// Known, but this adapter has no Harness event for it.
    Ignored,
    /// Known only by its name.
    Unknown(String),
}

impl Update {
    /// What it is about, if that has a place in the conversation.
    pub(super) fn entity(&self) -> Option<Entity> {
        match self {
            Self::UserMessage { message_id, .. } => message_id.clone().map(Entity::UserMessage),
            Self::Text {
                kind, message_id, ..
            } => message_id.clone().map(match kind {
                BlockKind::Text => Entity::AgentMessage,
                BlockKind::Thinking => Entity::AgentThought,
            }),
            Self::ToolCall(patch) => Some(Entity::ToolCall(patch.id.to_string())),
            _ => None,
        }
    }
}

/// All the work that goes on beside the agent's own.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(from = "SavedBackground")]
pub(super) struct Background(pub(super) Vec<Work>);

/// What a [`Background`] looks like in a saved state.
#[derive(Deserialize)]
#[serde(untagged)]
enum SavedBackground {
    Work(Vec<Work>),
    /// From before it held more than calls and terminals. A process that was running when Steady
    /// was upgraded can still have it.
    CallsAndTerminals {
        calls: Vec<ToolCallId>,
        terminals: Vec<String>,
    },
}

impl From<SavedBackground> for Background {
    fn from(saved: SavedBackground) -> Self {
        match saved {
            SavedBackground::Work(work) => Self(work),
            SavedBackground::CallsAndTerminals { calls, terminals } => {
                let calls = calls.into_iter().map(|id| Work::Call { id });
                let terminals = terminals.into_iter().map(|id| Work::Terminal { id });
                Self(calls.chain(terminals).collect())
            }
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub(super) enum Work {
    Call {
        id: ToolCallId,
    },
    Terminal {
        id: String,
    },
    Subagent {
        id: SubagentScope,
    },
    /// Work of a type that isn't known. It goes on all the same.
    Other {
        wire_type: String,
    },
}

impl Background {
    pub(super) fn has_call(&self, call_id: &ToolCallId) -> bool {
        let mut work = self.0.iter();
        work.any(|work| matches!(work, Work::Call { id } if id == call_id))
    }

    pub(super) fn has_terminal(&self, terminal_id: &str) -> bool {
        let mut work = self.0.iter();
        work.any(|work| matches!(work, Work::Terminal { id } if id == terminal_id))
    }
}

/// A request for the user's permission.
pub(super) struct Permission {
    pub(super) session_id: NativeSessionId,
    /// What it is for, or `None` when only the tool call tells.
    pub(super) title: Option<String>,
    pub(super) reason: Option<String>,
    pub(super) subject: Subject,
    pub(super) options: Vec<ApprovalOption>,
}

/// What needs a permission.
pub(super) enum Subject {
    Call(ToolCallPatch),
    Command {
        call_id: Option<ToolCallId>,
        terminal_id: Option<String>,
        input: Value,
    },
    /// Something else, described as far as it is.
    Other(Value),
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
    pub(super) fn initialize(self, is_generic: bool) -> Outgoing {
        match self {
            Self::V1 => v1::initialize(is_generic),
            Self::V2 => v2::initialize(),
        }
    }

    pub(super) fn open(
        self,
        cwd: &Path,
        setup: &Setup<'_>,
        mcp_server: Option<&McpServerSpec>,
        instructions: Option<OpenInstructions<'_>>,
    ) -> Outgoing {
        match self {
            Self::V1 => v1::open(cwd, setup, mcp_server, instructions),
            Self::V2 => v2::open(cwd, setup, mcp_server, instructions),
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

    /// The request that changes a setting.
    pub(super) fn configure(self, session_id: &NativeSessionId, change: &ConfigChange) -> Outgoing {
        match self {
            Self::V1 => v1::configure(session_id, change),
            Self::V2 => v2::configure(session_id, change),
        }
    }

    /// Reads the answer to a change of a config option.
    pub(super) fn options(self, answer: &Value) -> serde_json::Result<ConfigOptions> {
        if !answer["configOptions"].is_array() {
            return Err(de::Error::custom("an answer without config options"));
        }
        Ok(self.option_list(&answer["configOptions"]))
    }

    /// Reads a list of config options.
    pub(super) fn option_list(self, list: &Value) -> ConfigOptions {
        match self {
            Self::V1 => v1::options(list),
            Self::V2 => v2::options(list),
        }
    }

    /// The request that sets a model option.
    pub(super) fn set_option(
        self,
        session_id: &NativeSessionId,
        option_id: &str,
        value: &ModelOptionValue,
    ) -> Outgoing {
        match self {
            Self::V1 => v1::set_option(session_id, option_id, value),
            Self::V2 => v2::set_option(session_id, option_id, value),
        }
    }

    pub(super) fn permission(self, params: &Value) -> serde_json::Result<Permission> {
        match self {
            Self::V1 => v1::permission(params),
            Self::V2 => v2::permission(params),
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

/// Reads the items of a list that make sense. One that an agent got wrong, or that a later
/// version of ACP added, is no reason to give up the rest.
pub(super) fn known_items<T: DeserializeOwned>(list: &Value) -> Vec<T> {
    let items = list.as_array().into_iter().flatten();
    items.filter_map(|item| T::deserialize(item).ok()).collect()
}

/// All the config options of a session, as far as Stead can use them.
#[derive(Debug, Default)]
pub(super) struct ConfigOptions {
    /// The ones for a setting of Stead's own.
    pub(super) settings: Vec<ConfigOption>,
    /// The ones that the model offers besides, in the agent's order.
    pub(super) model_options: Vec<ReportedModelOption>,
    /// The ones that stay hidden, as they were on the wire.
    pub(super) hidden: Vec<Value>,
}

impl ConfigOptions {
    pub(super) fn is_empty(&self) -> bool {
        self.settings.is_empty() && self.model_options.is_empty() && self.hidden.is_empty()
    }
}

/// Reads the config options of either version, whose type for one is `T`.
pub(super) fn config_options<T: Serialize + DeserializeOwned>(list: &Value) -> ConfigOptions {
    let mut known = ConfigOptions::default();
    for item in list.as_array().into_iter().flatten() {
        let option = T::deserialize(item).and_then(serde_json::to_value);
        if !option.is_ok_and(|option| take_option(&option, &mut known)) {
            known.hidden.push(item.clone());
        }
    }
    known
}

/// Adds one option to `known`, unless it has to stay hidden.
fn take_option(option: &Value, known: &mut ConfigOptions) -> bool {
    let text = |field: &str| option[field].as_str().map(str::to_owned);
    let Some(id) = text("configId").or_else(|| text("id")) else {
        return false;
    };
    let category = option["category"].as_str().unwrap_or_default();
    if let Some(setting) = Setting::of_category(category) {
        // Other types, such as a switch, take values of another kind.
        let Some(current) = text("currentValue").filter(|_| option["type"] == "select") else {
            return false;
        };
        known.settings.push(ConfigOption {
            id,
            setting,
            current,
            values: values(option),
        });
        return true;
    }
    match model_option(id, category, option) {
        Some(reported) => {
            let mut options = known.model_options.iter();
            if !options.any(|it| it.option.id == reported.option.id) {
                known.model_options.push(reported);
            }
            true
        }
        None => false,
    }
}

/// The values of a `select`, which can come in groups.
fn values(option: &Value) -> Vec<ConfigOptionValue> {
    let trimmed = |value: &Value| {
        let text = value.as_str().map(str::trim);
        text.filter(|text| !text.is_empty()).map(str::to_owned)
    };
    let values = option["options"].as_array().into_iter().flatten();
    let values = values.flat_map(|value| match value["options"].as_array() {
        Some(group) => group.iter().collect(),
        None => vec![value],
    });
    let values = values.filter_map(|value| {
        Some(ConfigOptionValue {
            value: value["value"].as_str()?.to_owned(),
            name: trimmed(&value["name"]),
            description: trimmed(&value["description"]),
        })
    });
    values.collect()
}

/// What the description of every speed ends with.
const SPEED_COSTS: &str = "Faster speeds can cost more.";

/// The model option that a config option is, if it is one: a `select` or a `boolean` of a category
/// for the model.
fn model_option(id: String, category: &str, option: &Value) -> Option<ReportedModelOption> {
    // `effort` is a setting of its own, so nothing else can have that name.
    let is_ours = matches!(category, SPEED_CATEGORY | "model_config") && id != "effort";
    if !is_ours {
        return None;
    }
    let (choices, value) = match option["type"].as_str()? {
        "boolean" => {
            let on = option["currentValue"].as_bool()?;
            (Vec::new(), ModelOptionValue::Switch(on))
        }
        "select" => {
            let choices = values(option).into_iter().map(|value| ModelOptionChoice {
                name: value.name.unwrap_or_else(|| value.value.clone()),
                value: value.value,
            });
            let choices: Vec<_> = choices.collect();
            // Without choices it would pass for a switch.
            if choices.is_empty() {
                return None;
            }
            let current = option["currentValue"].as_str()?.to_owned();
            (choices, ModelOptionValue::Choice(current))
        }
        _ => return None,
    };
    let mut description = option["description"]
        .as_str()
        .unwrap_or_default()
        .trim()
        .to_owned();
    if category == SPEED_CATEGORY && !description.ends_with(SPEED_COSTS) {
        if !description.is_empty() {
            if !description.ends_with(['.', '!', '?']) {
                description.push('.');
            }
            description.push(' ');
        }
        description.push_str(SPEED_COSTS);
    }
    let name = option["name"].as_str().unwrap_or(&id).to_owned();
    Some(ReportedModelOption {
        option: ModelOption {
            id,
            name,
            description,
            category: Some(category.to_owned()),
            choices,
        },
        value,
        held_back: None,
    })
}

/// Reads the commands of either version.
pub(super) fn commands<T: Serialize>(commands: Vec<T>) -> serde_json::Result<Vec<HarnessCommand>> {
    let mut known = Vec::new();
    for command in commands {
        let command = serde_json::to_value(command)?;
        // Stead doesn't ask for the types that v2 has besides.
        if command.get("type").is_some_and(|kind| kind != "command") {
            continue;
        }
        let text = |text: &Value| {
            let text = text.as_str().filter(|text| !text.is_empty());
            text.map(str::to_owned)
        };
        if let Some(name) = text(&command["name"]) {
            known.push(HarnessCommand {
                name: name.strip_prefix('/').unwrap_or(&name).to_owned(),
                kind: HarnessCommandKind::Command,
                description: text(&command["description"]),
                argument_hint: text(&command["input"]["hint"]),
            });
        }
    }
    Ok(known)
}

/// Reads the options of a permission request of either version. One of a kind that isn't known
/// is left out, because nothing says whether it allows or denies.
pub(super) fn approval_options<T: Serialize>(
    options: Vec<T>,
) -> serde_json::Result<Vec<ApprovalOption>> {
    let mut known = Vec::new();
    for option in options {
        let option = serde_json::to_value(option)?;
        let kind = match option["kind"].as_str().unwrap_or_default() {
            "allow_once" => ApprovalOptionKind::AllowOnce,
            "allow_always" => ApprovalOptionKind::AllowAlways,
            "reject_once" => ApprovalOptionKind::DenyOnce,
            "reject_always" => ApprovalOptionKind::DenyAlways,
            _ => continue,
        };
        known.push(ApprovalOption {
            id: OptionId::new(option["optionId"].as_str().unwrap_or_default()),
            kind,
            label: option["name"].as_str().unwrap_or_default().to_owned(),
        });
    }
    if known.is_empty() {
        return Err(de::Error::custom("a permission request without options"));
    }
    Ok(known)
}

/// The request that gives a session a title, which is the same in both versions.
pub(super) fn rename(session_id: &NativeSessionId, title: &str) -> Outgoing {
    let request = acp::SetSessionTitleRequest::new(session_id.to_string(), title);
    Outgoing::new(acp::AGENT_METHOD_NAMES.session_set_title, request)
}

/// The title that the agent gave the session, which can differ from the one it was asked for.
pub(super) fn renamed(answer: &Value) -> serde_json::Result<String> {
    Ok(acp::SetSessionTitleResponse::deserialize(answer)?.title)
}

/// The request that goes back to a cursor, which only v2 has.
pub(super) fn rewind(session_id: &NativeSessionId, cursor_id: &str) -> Outgoing {
    let request = acp::RewindSessionRequest::new(session_id.to_string(), cursor_id);
    Outgoing::new(acp::AGENT_METHOD_NAMES.session_rewind, request)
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
pub(super) fn error_text(error: &acp::Error) -> String {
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
