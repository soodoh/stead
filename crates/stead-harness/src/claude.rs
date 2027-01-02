//! The native Claude Code adapter (ADR 0005): `claude -p` over stream-json and the control
//! protocol.
//!
//! It covers text, visible reasoning and tool calls, prompts, steering and interrupts, and how
//! the user stays in control: approvals, questions, access levels, plan mode, the model and its
//! effort, and the commands and skills Claude offers. It also reports Subagents, Background work,
//! todos, usage and limits, the session's title, Fresh sessions, native Rewind and native Fork,
//! and launches one-shots.
//!
//! # Anchors
//!
//! A `claude_uuid` anchor names a line of the Harness session. A streamed block starts before
//! its line exists, and streaming events carry throwaway uuids, so for streamed text and
//! reasoning only the `*_finished` event has an anchor. Tool calls are reported once their
//! input is complete, with their anchor from the start.
//!
//! # Sent messages
//!
//! Claude queues a message that is sent while it works, and names it by its uuid from then on. Its
//! `command_lifecycle` says when it takes the message, and its echo, which has the anchor and
//! becomes the `user_message` event, comes right before or after that. Those two decide how a
//! withdrawal ends rather than Claude's answer to it: a message that it says it couldn't cancel
//! can still be dropped unread.
//!
//! The `user_message` has the content that Steady sent. Claude joins messages that start a Turn
//! together, so the echo of the last one can hold the text of them all.

mod attachments;
mod background;
mod launch;
mod modes;
mod reader;
mod requests;
mod session;
mod subagents;
mod todos;
mod tools;
mod usage;
mod wire;

use std::collections::{BTreeMap, BTreeSet, VecDeque};

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::adapter::{
    Adapter, AdapterOutput, ClockTick, LaunchSettings, OutputStream, StateBlob, StateError,
};
use crate::blocks::BlockKind;
use crate::capabilities::{Capabilities, Capability, HarnessVersion, TestedVersionRange};
use crate::command::{Attachment, Command, CommandBody, CommandId, ContentBlock};
use crate::event::{
    Anchor, BackgroundWorkId, Event, EventKind, HarnessCommand, HarnessCommandKind,
    NativeSessionId, NoticeLevel, SubagentScope, SwitchCause, ToolCallId, ToolCallStatus,
    TurnOutcome, WithdrawalOutcome,
};
use crate::jsonl::{self, LineBuffer};
use crate::launch::{
    HeadlessLaunchRequest, LaunchError, LaunchSpec, OneShotLaunchRequest, OutputError, ProbeKind,
    ProbeLaunchRequest, ProbeReport, SignInLaunchRequest,
};
use crate::model_option::{
    DeclaredModelOptions, ModelOption, ModelOptionValue, ReportedModelOption, SPEED_CATEGORY,
};
use crate::request::{OptionId, RequestId};
use crate::retry::Retry;
use crate::tool_output::{output_text, take_images};
use crate::version_notice::SessionVersionNotice;

use background::Background;
use modes::Modes;
use requests::{Ask, Choice, OpenRequest};
use session::Identity;
use subagents::Subagents;
use todos::{Tasks, TodoCall};
use usage::Usage;

pub use launch::effective_append_system_prompt;
pub use reader::ClaudeReader;

/// Drives one Claude Code process.
///
/// Create a new adapter for every process, including one that resumes a session. It opens
/// with `initialize`, `apply_flag_settings` (turning off `autoContinueAtUsageLimit`), `get_usage`,
/// and `get_settings`, ready to be written.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ClaudeAdapter {
    session_id: NativeSessionId,
    session_started: bool,
    turn_active: bool,
    lines: LineBuffer,
    /// How many control requests were sent, which numbers the next one.
    requests_sent: u64,
    /// Control requests Claude hasn't answered, by request id.
    pending_requests: BTreeMap<String, ControlRequest>,
    /// Prompts Claude hasn't echoed, by the uuid they were sent with.
    pending_prompts: BTreeMap<String, CommandId>,
    /// Messages being streamed, at most one per scope.
    streams: Vec<StreamingMessage>,
    /// Tool calls without a result yet.
    open_calls: Vec<OpenCall>,
    outputs: VecDeque<AdapterOutput>,
    // The fields below came later. A process can outlive the Steady that started it, so a state
    // saved without them still has to load.
    /// Claude's requests that wait for the user, oldest first.
    #[serde(default)]
    open_requests: Vec<OpenRequest>,
    /// Claude's requests whose answer it hasn't echoed.
    #[serde(default)]
    unechoed_answers: BTreeSet<String>,
    #[serde(default)]
    modes: Modes,
    /// Whether Claude takes a note on why a question has no answer.
    #[serde(default)]
    marks_unanswered: bool,
    /// The commands Claude last advertised, until a Turn starts and tells which are skills.
    #[serde(default)]
    unsorted_commands: Option<Vec<HarnessCommand>>,
    /// The names of the skills, as of the last Turn.
    #[serde(default)]
    skills: BTreeSet<String>,
    #[serde(default)]
    subagents: Subagents,
    #[serde(default)]
    tasks: Tasks,
    #[serde(default)]
    usage: Usage,
    #[serde(default)]
    identity: Identity,
    #[serde(default)]
    version_notice: SessionVersionNotice,
    /// What else is known about the `pending_prompts`, by the same uuids.
    #[serde(default)]
    sent_messages: BTreeMap<String, SentMessage>,
    /// Whether Claude has emitted `system/init` for a Turn whose `result` has not arrived yet.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    turn_initialized: bool,
    /// Which sent user messages belong to the Turn currently starting or running, cleared when
    /// the Turn's `result` arrives.
    #[serde(default, skip_serializing_if = "TurnPrompts::is_unknown")]
    turn_prompts: TurnPrompts,
    /// Messages Claude marked `started` and then `cancelled` without echoing yet, kept only so a
    /// late `user` replay still maps to its command id and original content without keeping
    /// `turn_in_progress()` wedged.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    cancelled_read_messages: BTreeMap<String, CancelledReadMessage>,
    #[serde(default)]
    background: Background,
    /// Commands held back after a Rewind restart was staged, so Steady gives them to the next
    /// process once this one exits.
    #[serde(default)]
    held_commands: Vec<CommandId>,
    /// Subset of `held_commands` that sent a user message (`Prompt` or `Steer`), so
    /// `WithdrawSteer` can cancel them before exit without removing other held commands.
    #[serde(default)]
    held_messages: BTreeSet<CommandId>,
    /// Whether Claude has started a real Turn in this process (and therefore saved the session
    /// file on disk). Defaults to `true` for blobs saved before this field existed.
    #[serde(default = "saved_by_default")]
    session_saved: bool,
    /// State for launch gating, `get_settings` correlation, and Claude's `ultracode` option.
    #[serde(default)]
    settings: Settings,
    /// Commands waiting for launch handshake or an in-flight settings round trip.
    #[serde(default)]
    deferred_commands: VecDeque<Command>,
    /// Name of the injected MCP server whose status `system/init` is checked for, if any.
    #[serde(default)]
    mcp_server_name: Option<String>,
    /// Whether `EventKind::McpServerRejected` has already been emitted for this process.
    #[serde(default)]
    mcp_rejected_reported: bool,
    /// Whether a Resume or Fork launch passes `--system-prompt-snapshot off` so Claude uses this
    /// launch's `--append-system-prompt` instead of the session's recorded snapshot.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    disable_system_prompt_snapshot: bool,
}

const ULTRACODE_ID: &str = "ultracode";
const ULTRACODE_DESCRIPTION: &str =
    "Claude may run larger workflows on its own. Uses more tokens and time per task.";
const FAST_ID: &str = "fast";
const FAST_DESCRIPTION: &str = "Faster replies that cost more per token. On a Claude subscription \
     it's paid from usage credits, not from your plan. Turning it on during a Thread also pays \
     again for the conversation so far.";
const FAST_COOLDOWN_REASON: &str = "Rate limited. Replies run at standard speed until it resets.";
const FAST_OUT_OF_CREDITS_REASON: &str = "Out of usage credits.";
const FAST_OVERAGE_NOTIFICATION_KEY: &str = "fast-mode-overage-rejected";

fn fast_disabled_reason_message(reason: Option<&str>) -> Option<&'static str> {
    match reason? {
        "" | "sdk_opt_in_required" | "pending" => None,
        "free" => Some("Fast mode isn't available on a free plan."),
        "preference" => Some(
            "Claude reports fast mode as turned off by the organisation; a gateway can cause this \
             too.",
        ),
        "extra_usage_disabled" => Some("Extra usage is turned off for this account."),
        "network_error" => Some("Claude couldn't check whether fast mode is available."),
        "not_first_party" => Some("Fast mode is only available through Anthropic directly."),
        "disabled_by_env" => Some("Fast mode is turned off by an environment variable."),
        "model_not_allowed" => Some("Fast mode isn't available for this model."),
        _ => Some("Fast mode isn't available."),
    }
}

fn ultracode_option() -> ModelOption {
    ModelOption {
        id: ULTRACODE_ID.to_owned(),
        name: "Ultracode".to_owned(),
        description: ULTRACODE_DESCRIPTION.to_owned(),
        category: None,
        choices: Vec::new(),
    }
}

fn fast_option() -> ModelOption {
    ModelOption {
        id: FAST_ID.to_owned(),
        name: "Fast mode".to_owned(),
        description: FAST_DESCRIPTION.to_owned(),
        category: Some(SPEED_CATEGORY.to_owned()),
        choices: Vec::new(),
    }
}

/// Anthropic removed Opus 4.8 fast mode on 2026-11-30 and refuses requests even though Claude
/// 2.1.348–2.1.358 still list it with `supportsFastMode: true`.
fn is_opus_4_8(model: &str) -> bool {
    let lower = model.to_ascii_lowercase();
    let mut rest = lower.as_str();
    while let Some(index) = rest.find("opus-4-8") {
        let after = &rest[index + "opus-4-8".len()..];
        if !after.as_bytes().first().is_some_and(u8::is_ascii_digit) {
            return true;
        }
        rest = after;
    }
    false
}

/// What Claude says about fast mode on `initialize`, `system/init`, and `result`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum FastModeState {
    #[default]
    Off,
    Cooldown,
    On,
}

impl FastModeState {
    fn parse(raw: &str) -> Option<Self> {
        match raw {
            "off" => Some(Self::Off),
            "cooldown" => Some(Self::Cooldown),
            "on" => Some(Self::On),
            _ => None,
        }
    }
}

/// One entry from Claude's model list (`initialize.models` / `list_models.models`) that can offer
/// fast mode.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct FastModel {
    value: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    resolved_model: Option<String>,
}

impl FastModel {
    fn from_wire(models: &[wire::Model]) -> Vec<Self> {
        models
            .iter()
            .filter(|model| model.supports_fast_mode)
            .map(|model| Self {
                value: model.value.clone(),
                resolved_model: model.resolved_model.clone(),
            })
            .collect()
    }

    fn matches(&self, model: &str) -> bool {
        !is_opus_4_8(model)
            && !is_opus_4_8(&self.value)
            && !self.resolved_model.as_deref().is_some_and(is_opus_4_8)
            && (self.value == model || self.resolved_model.as_deref() == Some(model))
    }
}

/// Why an `apply_flag_settings` or `get_settings` request was sent.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum SettingsReason {
    Startup,
    Model,
    Effort,
    Option,
    Observed,
    Clear,
}

/// The model and effort reported by `get_settings` while a model switch finishes `list_models`
/// and any fast-mode follow-up.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct ModelSwitchTarget {
    model: String,
    effort: Option<String>,
    should_clear_ultracode: bool,
}

/// An in-flight model or fast-mode change spanning multiple control requests.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
enum PendingSwitch {
    /// `SetModel` while fast mode is active: sent `fastMode: false` and waits to send `model`.
    ModelClearingFast { model: String },
    /// `SetModel` sent `model` and waits through `get_settings`.
    ModelApplying { restore_fast: bool },
    /// `SetModel` answered `get_settings` and waits for `list_models`.
    ModelListing {
        #[serde(flatten)]
        target: ModelSwitchTarget,
        restore_fast: bool,
    },
    /// `SetModel` finished `list_models` and sent `fastMode: true` to restore fast mode on the
    /// new model.
    ModelRestoringFast {
        #[serde(flatten)]
        target: ModelSwitchTarget,
    },
    /// `SetModel` finished `list_models` (and optional `fastMode: true`) between Turns and waits
    /// for `initialize` to read `fast_mode_state` before emitting `ModelChanged` +
    /// `ModelOptionsChanged`.
    ModelRefreshingFast {
        #[serde(flatten)]
        target: ModelSwitchTarget,
    },
    /// Observed `/model` switched to another model name and waits for `list_models`.
    ObservedListing {
        #[serde(flatten)]
        target: ModelSwitchTarget,
        emit_options_even_if_same: bool,
    },
    /// `SetModelOption("fast", true)` sent `fastMode: false` and waits to send `fastMode: true`.
    FastResetting,
    /// `SetModelOption("fast", ...)` sent the final `fastMode` setting and waits to send
    /// `initialize`.
    FastApplying,
    /// `SetModelOption("fast", ...)` sent `initialize` and waits to emit `ModelOptionsChanged`.
    FastRefreshing,
    /// A Turn started during the change, so `next`, and the `fastMode: true` or `initialize`
    /// that enters it, waits for the Turn to end.
    HeldForTurnEnd { next: Box<PendingSwitch> },
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
struct Settings {
    /// Whether this process gates option and prompt commands until `initialize` and the launch
    /// `get_settings` are answered. `false` for blobs saved before launch gating existed.
    gating_startup: bool,
    init_answered: bool,
    startup_settings_answered: bool,
    startup_done: bool,
    startup_clear_needed: bool,
    reasons: BTreeMap<String, SettingsReason>,
    last_model: Option<(String, Option<String>)>,
    /// Whether this process has emitted `EventKind::ModelChanged`, so `stead-daemon` has a
    /// reported model to compare against on later `Observed` switches.
    model_reported: bool,
    ultracode: bool,
    /// Whether the current model offers `ultracode`, once `get_settings` has reported it. `None`
    /// for older `v1` blobs saved before this field existed, in which case availability is
    /// inferred from `reported_options` / `ultracode`.
    ultracode_available: Option<bool>,
    /// Models from `initialize` / `list_models` that reported `supportsFastMode: true`.
    fast_models: Vec<FastModel>,
    fast_state: FastModeState,
    fast_disabled_reason: Option<String>,
    fast_out_of_credits: bool,
    out_of_credits_this_turn: bool,
    pending_switch: Option<PendingSwitch>,
    /// The options most recently emitted to Steady in a `ModelOptionsChanged` event.
    reported_options: Option<Vec<ReportedModelOption>>,
    /// The options most recently observed in Claude's `get_settings` reply, which can be newer
    /// than `reported_options` while a side-effect report is held back for a deferred command.
    latest_options: Option<Vec<ReportedModelOption>>,
}

impl Settings {
    fn is_waiting_for_startup(&self) -> bool {
        self.gating_startup && !self.startup_done
    }

    fn is_switch_held(&self) -> bool {
        matches!(
            self.pending_switch,
            Some(PendingSwitch::HeldForTurnEnd { .. })
        )
    }

    /// Takes the step that waits for the Turn to end, if there is one.
    fn take_held_switch(&mut self) -> Option<PendingSwitch> {
        match self.pending_switch.take() {
            Some(PendingSwitch::HeldForTurnEnd { next }) => Some(*next),
            other => {
                self.pending_switch = other;
                None
            }
        }
    }

    fn current_model(&self) -> Option<&str> {
        self.last_model.as_ref().map(|(model, _)| model.as_str())
    }

    fn is_ultracode_available(&self) -> bool {
        self.ultracode_available.unwrap_or_else(|| {
            self.ultracode
                || self
                    .reported_options
                    .as_deref()
                    .is_some_and(|options| options.iter().any(|opt| opt.option.id == ULTRACODE_ID))
        })
    }

    fn fast_available(&self) -> bool {
        let Some(model) = self.current_model() else {
            return false;
        };
        self.fast_models.iter().any(|entry| entry.matches(model))
    }

    /// Whether fast mode is active (or temporarily held back by cooldown / missing credits) on
    /// the current model, so a `SetModel` must wait for Turn end and reset/restore `fastMode`.
    fn should_preserve_fast(&self) -> bool {
        self.fast_available() && (self.fast_state != FastModeState::Off || self.fast_out_of_credits)
    }

    fn record_initialize_fast(&mut self, answer: &wire::InitializeResponse) {
        self.fast_models = FastModel::from_wire(&answer.models);
        self.record_fast_from_initialize(answer);
    }

    fn record_refresh_fast(&mut self, answer: &wire::InitializeResponse) {
        if !answer.models.is_empty() {
            self.fast_models = FastModel::from_wire(&answer.models);
        }
        self.record_fast_from_initialize(answer);
    }

    fn record_fast_from_initialize(&mut self, answer: &wire::InitializeResponse) {
        self.fast_state = answer
            .fast_mode_state
            .as_deref()
            .and_then(FastModeState::parse)
            .unwrap_or(FastModeState::Off);
        self.fast_disabled_reason = if self.fast_state == FastModeState::On {
            None
        } else {
            answer.fast_mode_disabled_reason.clone()
        };
    }

    fn record_turn_fast(&mut self, state: Option<&str>, reason: Option<String>) -> bool {
        if let Some(parsed) = state.and_then(FastModeState::parse) {
            self.fast_state = parsed;
            self.fast_disabled_reason = if parsed == FastModeState::On {
                None
            } else {
                reason
            };
            return true;
        }
        if let Some(reason) = reason {
            if self.fast_state != FastModeState::On {
                self.fast_disabled_reason = Some(reason);
            }
            return true;
        }
        false
    }

    fn latest_or_reported_options(&self) -> Vec<ReportedModelOption> {
        self.latest_options
            .clone()
            .or_else(|| self.reported_options.clone())
            .unwrap_or_default()
    }

    fn current_options(&self) -> Vec<ReportedModelOption> {
        let mut options = Vec::new();
        if self.is_ultracode_available() {
            options.push(ReportedModelOption {
                option: ultracode_option(),
                value: ModelOptionValue::Switch(self.ultracode),
                held_back: None,
            });
        }
        if self.fast_available() {
            let (on, held_back) = match self.fast_state {
                FastModeState::Cooldown => (false, Some(FAST_COOLDOWN_REASON)),
                _ if self.fast_out_of_credits => (false, Some(FAST_OUT_OF_CREDITS_REASON)),
                FastModeState::On => (true, None),
                FastModeState::Off => (
                    false,
                    fast_disabled_reason_message(self.fast_disabled_reason.as_deref()),
                ),
            };
            options.push(ReportedModelOption {
                option: fast_option(),
                value: ModelOptionValue::Switch(on),
                held_back: held_back.map(str::to_owned),
            });
        }
        options
    }
}

fn saved_by_default() -> bool {
    true
}

/// A message Claude hasn't echoed.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct SentMessage {
    /// `None` when a Steady that didn't keep it sent the message.
    content: Option<Vec<ContentBlock>>,
    /// Whether Claude has taken it, which is too late for a withdrawal.
    is_read: bool,
    /// Whether a withdrawal waits for its outcome.
    is_withdrawing: bool,
}

/// Echo metadata kept briefly for a message that reached `cancelled` after `started` without an
/// echo yet, so a late `user` replay can still report its command id and original content.
#[derive(Debug, Clone, Serialize, Deserialize)]
struct CancelledReadMessage {
    command_id: CommandId,
    content: Option<Vec<ContentBlock>>,
}

/// Which sent user messages belong to the Turn currently starting or running.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
enum TurnPrompts {
    /// No `system/init`, wake-up, or user echo has identified this Turn's messages yet.
    #[default]
    Unknown,
    /// Claude explicitly started a Turn with no user messages (such as a scheduled wake-up or
    /// Background work), so an error `result` must never clear unread queued user messages.
    NoMessages,
    /// Messages identified for this Turn (from `init.user_message_uuids`, echoed `user` lines,
    /// `result.user_message_uuid(s)`, or `started` messages cancelled/completed before `result`).
    Messages { uuids: BTreeSet<String> },
}

impl TurnPrompts {
    fn is_unknown(&self) -> bool {
        matches!(self, Self::Unknown)
    }

    fn record_message(&mut self, uuid: String) {
        match self {
            Self::Messages { uuids } => {
                uuids.insert(uuid);
            }
            Self::Unknown | Self::NoMessages => {
                let mut uuids = BTreeSet::new();
                uuids.insert(uuid);
                *self = Self::Messages { uuids };
            }
        }
    }

    fn record_messages(&mut self, incoming: impl IntoIterator<Item = String>) {
        let mut iter = incoming.into_iter().peekable();
        if iter.peek().is_none() {
            return;
        }
        match self {
            Self::Messages { uuids } => uuids.extend(iter),
            Self::Unknown | Self::NoMessages => {
                *self = Self::Messages {
                    uuids: iter.collect(),
                };
            }
        }
    }
}

/// A control request the adapter sent.
#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum ControlRequest {
    Initialize,
    RefreshFastMode,
    Interrupt,
    SetPermissionMode,
    ApplyFlagSettings,
    ApplyFastMode,
    GetSettings,
    ListModels,
    /// The settings Stead always sets, which change nothing that is reported.
    ApplyFixedSettings,
    /// Turns `ultracode` off when the current model lacks it and `ultracodeRequested` is `true`.
    ClearUltracode,
    GetUsage,
    StopTask,
    BackgroundTasks,
    RenameSession,
    CancelAsyncMessage,
}

impl ControlRequest {
    fn subtype(self) -> &'static str {
        match self {
            Self::Initialize | Self::RefreshFastMode => "initialize",
            Self::Interrupt => "interrupt",
            Self::SetPermissionMode => "set_permission_mode",
            Self::ApplyFlagSettings
            | Self::ApplyFastMode
            | Self::ApplyFixedSettings
            | Self::ClearUltracode => "apply_flag_settings",
            Self::GetSettings => "get_settings",
            Self::ListModels => "list_models",
            Self::GetUsage => "get_usage",
            Self::StopTask => "stop_task",
            Self::BackgroundTasks => "background_tasks",
            Self::RenameSession => "rename_session",
            Self::CancelAsyncMessage => "cancel_async_message",
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct StreamingMessage {
    scope: Option<SubagentScope>,
    message_id: String,
    has_text: bool,
    block: Option<StreamingBlock>,
}

/// A text or thinking block being streamed.
#[derive(Debug, Clone, Serialize, Deserialize)]
struct StreamingBlock {
    kind: BlockKind,
    id: String,
    /// Whether its `*_started` event went out, which waits for the first text: Claude streams
    /// thinking it doesn't show as a block with no text.
    started: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct OpenCall {
    scope: Option<SubagentScope>,
    call_id: ToolCallId,
    /// What it does to a todo list, if it is about one.
    #[serde(default)]
    todo: Option<TodoCall>,
    /// Whether it starts a monitor.
    #[serde(default)]
    is_monitor: bool,
}

impl ClaudeAdapter {
    /// Creates the adapter for one Claude process, which starts or resumes `session_id`.
    ///
    /// The caller chooses a new session's id, which must be a UUID. Besides `initialize`, the
    /// adapter opens with what has to apply before the first prompt: Claude may not continue by
    /// itself after a usage limit, says what the session has cost so far, and reports the
    /// settings in force.
    pub fn new(session_id: NativeSessionId) -> Self {
        let mut adapter = Self {
            session_id,
            session_started: false,
            turn_active: false,
            lines: LineBuffer::default(),
            requests_sent: 0,
            pending_requests: BTreeMap::new(),
            pending_prompts: BTreeMap::new(),
            streams: Vec::new(),
            open_calls: Vec::new(),
            outputs: VecDeque::new(),
            open_requests: Vec::new(),
            unechoed_answers: BTreeSet::new(),
            modes: Modes::default(),
            marks_unanswered: false,
            unsorted_commands: None,
            skills: BTreeSet::new(),
            subagents: Subagents::default(),
            tasks: Tasks::default(),
            usage: Usage::default(),
            identity: Identity::default(),
            version_notice: SessionVersionNotice::default(),
            sent_messages: BTreeMap::new(),
            turn_initialized: false,
            turn_prompts: TurnPrompts::Unknown,
            cancelled_read_messages: BTreeMap::new(),
            background: Background::spared_by_interrupts(),
            held_commands: Vec::new(),
            held_messages: BTreeSet::new(),
            session_saved: false,
            settings: Settings {
                gating_startup: true,
                ..Settings::default()
            },
            deferred_commands: VecDeque::new(),
            mcp_server_name: None,
            mcp_rejected_reported: false,
            disable_system_prompt_snapshot: false,
        };
        // Without this, an interrupt would end the background Subagents along with the Turn.
        let initialize = json!({"perTaskStopAffordance": true});
        let initialize = adapter.control_request(ControlRequest::Initialize, initialize);
        adapter.write_protocol(initialize);
        let settings = json!({"settings": {"autoContinueAtUsageLimit": false}});
        let settings = adapter.control_request(ControlRequest::ApplyFixedSettings, settings);
        adapter.write_protocol(settings);
        let usage = adapter.control_request(ControlRequest::GetUsage, json!({}));
        adapter.write_protocol(usage);
        adapter.request_settings_for(SettingsReason::Startup);
        adapter
    }

    /// Records the parent session that this process forks from, so the adapter emits
    /// [`EventKind::SessionSwitched`] with [`SwitchCause::Fork`] when the forked session starts
    /// and validates that [`headless_launch_spec`](Adapter::headless_launch_spec) forks that
    /// session.
    #[must_use]
    pub fn with_fork_origin(mut self, parent_session_id: NativeSessionId) -> Self {
        self.identity.set_fork_origin(parent_session_id);
        self
    }

    /// Arms a pending native Rewind cut at `anchor` for a resumed Claude process.
    ///
    /// [`headless_launch_spec`](Adapter::headless_launch_spec) includes `--resume-session-at`
    /// with `anchor`, and [`pending_rewind`](Self::pending_rewind) keeps returning `anchor` in
    /// serialized state until a Turn persists a new record to Claude's transcript (or the
    /// conversation moves to a Fresh session).
    #[must_use]
    pub fn with_pending_rewind(mut self, anchor: Anchor) -> Self {
        self.identity.set_pending_rewind(anchor);
        self
    }

    /// The `claude_uuid` cut point of any pending native Rewind that has not yet been persisted
    /// to Claude's transcript.
    pub fn pending_rewind(&self) -> Option<&Anchor> {
        self.identity.pending_rewind()
    }

    /// Records the name of Stead's injected MCP server so the adapter emits
    /// [`EventKind::McpServerRejected`] if Claude reports it as failed or disabled on `init`.
    #[must_use]
    pub fn with_mcp_server(mut self, server_name: impl Into<String>) -> Self {
        self.mcp_server_name = Some(server_name.into());
        self
    }

    /// Passes `--system-prompt-snapshot off` when launching a resumed or forked session, so Claude
    /// uses the current launch's `--append-system-prompt` instead of its stored snapshot.
    #[must_use]
    pub fn without_system_prompt_snapshot(mut self) -> Self {
        self.disable_system_prompt_snapshot = true;
        self
    }

    /// Registers a control request with these `fields` and returns its id and bytes.
    fn control_request_with_id(
        &mut self,
        kind: ControlRequest,
        fields: Value,
    ) -> (String, Vec<u8>) {
        let mut request = fields;
        request["subtype"] = kind.subtype().into();
        self.requests_sent += 1;
        let request_id = format!("stead-{}", self.requests_sent);
        let bytes = jsonl::line(&wire::control_request(&request_id, &request));
        self.pending_requests.insert(request_id.clone(), kind);
        (request_id, bytes)
    }

    /// Registers a control request with these `fields` and returns its bytes.
    fn control_request(&mut self, kind: ControlRequest, fields: Value) -> Vec<u8> {
        self.control_request_with_id(kind, fields).1
    }

    fn permission_mode_request(&mut self, mode: &str) -> Vec<u8> {
        self.control_request(ControlRequest::SetPermissionMode, json!({"mode": mode}))
    }

    /// Asks which model, effort, and model options are in force. Claude doesn't say so when they
    /// change.
    fn request_settings_for(&mut self, reason: SettingsReason) {
        let (request_id, request) =
            self.control_request_with_id(ControlRequest::GetSettings, json!({}));
        self.settings.reasons.insert(request_id, reason);
        self.write_protocol(request);
    }

    fn request_list_models(&mut self) {
        let request = self.control_request(ControlRequest::ListModels, json!({}));
        self.write_protocol(request);
    }

    fn request_refresh_fast(&mut self) {
        let request = self.control_request(
            ControlRequest::RefreshFastMode,
            json!({"perTaskStopAffordance": true}),
        );
        self.write_protocol(request);
    }

    fn apply_fast_mode(&mut self, on: bool) -> Vec<u8> {
        self.control_request(
            ControlRequest::ApplyFastMode,
            json!({"settings": {"fastMode": on}}),
        )
    }

    fn has_settings_command_in_flight(&self) -> bool {
        self.settings.pending_switch.is_some()
            || self.pending_requests.values().any(|kind| {
                matches!(
                    kind,
                    ControlRequest::ApplyFlagSettings
                        | ControlRequest::ApplyFastMode
                        | ControlRequest::ClearUltracode
                        | ControlRequest::ListModels
                        | ControlRequest::RefreshFastMode
                )
            })
            || self
                .settings
                .reasons
                .values()
                .any(|reason| !matches!(reason, SettingsReason::Observed | SettingsReason::Startup))
    }

    fn has_deferred_model_or_effort(&self) -> bool {
        self.deferred_commands.iter().any(|command| {
            matches!(
                command.body,
                CommandBody::SetModel { .. } | CommandBody::SetEffort { .. }
            )
        })
    }

    /// Whether a Turn is running, initialized (`system/init` seen before `result`), or a sent
    /// message is waiting for Claude to echo it and start one.
    pub(super) fn turn_in_progress(&self) -> bool {
        self.turn_active || self.turn_initialized || !self.pending_prompts.is_empty()
    }

    fn waits_for_turn_end(&self, body: &CommandBody) -> bool {
        if !self.turn_in_progress() {
            return false;
        }
        match body {
            CommandBody::SetModelOption { option, .. } => option == FAST_ID,
            CommandBody::SetModel { .. } => self.settings.should_preserve_fast(),
            _ => false,
        }
    }

    fn should_defer(&self, body: &CommandBody) -> bool {
        if matches!(body, CommandBody::Interrupt) {
            return !self.turn_in_progress()
                && self.deferred_commands.iter().any(|command| {
                    matches!(
                        command.body,
                        CommandBody::Prompt { .. } | CommandBody::Steer { .. }
                    )
                });
        }
        if matches!(body, CommandBody::Steer { .. })
            && self.turn_in_progress()
            && !self.settings.is_waiting_for_startup()
            && (!self.has_settings_command_in_flight() || self.settings.is_switch_held())
            && !self.deferred_commands.iter().any(|command| {
                matches!(
                    command.body,
                    CommandBody::Steer { .. }
                        | CommandBody::Prompt { .. }
                        | CommandBody::Compact { .. }
                        | CommandBody::FreshSession
                )
            })
        {
            return false;
        }
        let waitable = matches!(
            body,
            CommandBody::Prompt { .. }
                | CommandBody::Steer { .. }
                | CommandBody::Compact { .. }
                | CommandBody::FreshSession
                | CommandBody::SetModel { .. }
                | CommandBody::SetEffort { .. }
                | CommandBody::SetModelOption { .. }
        );
        if !waitable {
            return false;
        }
        self.settings.is_waiting_for_startup()
            || self.has_settings_command_in_flight()
            || !self.deferred_commands.is_empty()
            || self.waits_for_turn_end(body)
    }

    fn clear_ultracode(&mut self) {
        let request = self.control_request(
            ControlRequest::ClearUltracode,
            json!({"settings": {ULTRACODE_ID: false}}),
        );
        self.write_protocol(request);
    }

    fn maybe_finish_startup(&mut self) {
        if !self.settings.gating_startup
            || self.settings.startup_done
            || !self.settings.init_answered
            || !self.settings.startup_settings_answered
        {
            return;
        }
        self.settings.startup_done = true;
        let options = self.settings.current_options();
        self.settings.reported_options = Some(options.clone());
        self.settings.latest_options = Some(options.clone());
        self.emit(None, None, EventKind::ModelOptionsChanged { options });
        if std::mem::take(&mut self.settings.startup_clear_needed) {
            self.clear_ultracode();
        } else {
            self.flush_deferred();
        }
    }

    /// Index of the first deferred `Steer` or `Interrupt` queued behind Turn-end settings changes
    /// (ahead of any deferred `Prompt`, `Compact`, or `FreshSession`), so a running or starting
    /// Turn can still be steered or interrupted.
    fn next_turn_command_index(&self) -> Option<usize> {
        if !self.turn_in_progress() {
            return None;
        }
        for (index, command) in self.deferred_commands.iter().enumerate() {
            match command.body {
                CommandBody::Steer { .. } | CommandBody::Interrupt => return Some(index),
                CommandBody::Prompt { .. }
                | CommandBody::Compact { .. }
                | CommandBody::FreshSession => return None,
                _ => {}
            }
        }
        None
    }

    fn flush_deferred(&mut self) {
        if self.identity.needs_rewind_restart() {
            return;
        }
        self.resume_held_switch();
        // A held step has no request out, and only a `Steer` or `Interrupt` can go past it.
        while !self.settings.is_waiting_for_startup()
            && (!self.has_settings_command_in_flight() || self.settings.is_switch_held())
        {
            let next_index = match self.deferred_commands.front() {
                None => break,
                Some(command)
                    if !self.settings.is_switch_held()
                        && !self.waits_for_turn_end(&command.body) =>
                {
                    0
                }
                Some(_) => {
                    let Some(index) = self.next_turn_command_index() else {
                        break;
                    };
                    index
                }
            };
            let Some(command) = self.deferred_commands.remove(next_index) else {
                break;
            };
            match self.carry_out(&command.id, command.body) {
                Ok(Some(bytes)) => self
                    .outputs
                    .push_back(AdapterOutput::write_for_command(command.id, bytes)),
                Ok(None) => {}
                Err(problem) => self.emit_notice(NoticeLevel::Warning, problem),
            }
        }
    }

    fn defers_unsolicited_options(&self, next: &[ReportedModelOption]) -> bool {
        if self.settings.is_waiting_for_startup() || self.has_settings_command_in_flight() {
            return true;
        }
        let reported = self
            .settings
            .reported_options
            .as_deref()
            .unwrap_or_default();
        self.deferred_commands
            .iter()
            .any(|command| match &command.body {
                CommandBody::SetModel { .. } => true,
                CommandBody::SetModelOption { option, .. } => {
                    let before = reported.iter().find(|item| item.option.id == *option);
                    let after = next.iter().find(|item| item.option.id == *option);
                    before != after
                }
                _ => false,
            })
    }

    fn sync_unsolicited_options(&mut self) {
        let options = self.settings.current_options();
        self.sync_unsolicited_options_with(options);
    }

    fn sync_unsolicited_options_with(&mut self, options: Vec<ReportedModelOption>) {
        if self.settings.is_waiting_for_startup() {
            return;
        }
        let options_changed = self.settings.reported_options.as_deref() != Some(options.as_slice());
        self.settings.latest_options = Some(options.clone());
        if options_changed && !self.defers_unsolicited_options(&options) {
            self.settings.reported_options = Some(options.clone());
            self.emit(None, None, EventKind::ModelOptionsChanged { options });
        }
    }

    fn emit_last_options(&mut self) {
        let options = self.settings.reported_options.clone().unwrap_or_default();
        self.settings.reported_options = Some(options.clone());
        self.emit(None, None, EventKind::ModelOptionsChanged { options });
    }

    /// Emits a `ModelOptionsChanged` answering a `SetModelOption` for `answered_option`.
    ///
    /// Per `EventKind::ModelOptionsChanged`'s contract, an option answer must never change only
    /// other options while leaving `answered_option` as it was (Steady would classify that as
    /// unsolicited and leave the command pending). When another option changed in the meantime
    /// and `answered_option` was refused or a no-op, repeat the previous report first to answer
    /// the command, then emit the other option's update separately unless deferred.
    fn emit_option_answer(&mut self, answered_option: &str, options: Vec<ReportedModelOption>) {
        let before = self
            .settings
            .reported_options
            .as_deref()
            .unwrap_or_default();
        let before_entry = before.iter().find(|item| item.option.id == answered_option);
        let after_entry = options
            .iter()
            .find(|item| item.option.id == answered_option);
        if before_entry == after_entry && before != options.as_slice() {
            self.emit_last_options();
            self.sync_unsolicited_options_with(options);
            return;
        }
        self.settings.latest_options = Some(options.clone());
        self.settings.reported_options = Some(options.clone());
        self.emit(None, None, EventKind::ModelOptionsChanged { options });
    }

    fn write_protocol(&mut self, bytes: Vec<u8>) {
        self.outputs.push_back(AdapterOutput::write_protocol(bytes));
    }

    fn emit(&mut self, scope: Option<&SubagentScope>, anchor: Option<&Anchor>, kind: EventKind) {
        self.outputs.push_back(AdapterOutput::event(Event {
            scope: scope.cloned(),
            anchor: anchor.cloned(),
            kind,
        }));
    }

    fn emit_notice(&mut self, level: NoticeLevel, text: String) {
        self.emit(None, None, EventKind::Notice { level, text });
    }

    fn handle_api_retry(&mut self, retry: wire::ApiRetry) {
        // When the first request of a Turn is retried, `api_retry` arrives before the `user`
        // replay, so start the Turn now so the notice belongs to it and folds with its work.
        self.ensure_turn(None);
        let reason = match (retry.error.as_deref(), retry.error_status) {
            (Some("overloaded"), _) | (_, Some(529)) => "Claude is overloaded".to_owned(),
            (Some("rate_limit"), _) | (_, Some(429)) => "Claude hit a rate limit".to_owned(),
            (_, Some(status)) => format!("Claude's API returned {status}"),
            (Some("server_error"), None) => "Claude's API returned a server error".to_owned(),
            (_, None) => "Claude couldn't reach the API".to_owned(),
        };
        let text = Retry {
            delay_ms: retry.retry_delay_ms,
            attempt: retry.attempt,
            most: retry.max_retries,
        }
        .notice(&reason);
        self.emit_notice(NoticeLevel::Warning, text);
    }

    fn emit_unrecognized(&mut self, wire_type: Option<String>, raw: Value) {
        self.emit(None, None, EventKind::Unrecognized { wire_type, raw });
    }

    /// Reports a content block of a `message_type` message.
    fn emit_unrecognized_block(&mut self, message_type: &str, raw: Value) {
        let block_type = wire::wire_type(&raw).unwrap_or_default();
        self.emit_unrecognized(Some(format!("{message_type}/{block_type}")), raw);
    }

    fn handle_line(&mut self, line: &[u8]) {
        let line = line.trim_ascii();
        if line.is_empty() {
            return;
        }
        let Some(raw) = jsonl::parse(line) else {
            let text = String::from_utf8_lossy(line).into_owned();
            return self.emit_unrecognized(None, Value::String(text));
        };
        let Ok(message) = wire::Message::deserialize(&raw) else {
            return self.emit_unrecognized(wire::wire_type(&raw), raw);
        };
        match message {
            wire::Message::System(wire::System::Init(init)) => self.handle_init(init),
            wire::Message::System(wire::System::CommandsChanged { commands }) => {
                self.publish_commands(commands);
            }
            wire::Message::System(wire::System::Status {
                status,
                permission_mode,
            }) => {
                if status.as_deref() == Some("requesting") {
                    let mut pending = self.pending_requests.values();
                    let is_switching =
                        pending.any(|kind| matches!(kind, ControlRequest::GetSettings));
                    self.usage.send_request(is_switching);
                }
                if let Some(mode) = permission_mode {
                    self.observe_mode(&mode);
                }
            }
            wire::Message::System(wire::System::SessionTitleChanged { title }) => {
                self.report_title(title);
            }
            wire::Message::System(wire::System::TaskStarted(task)) => {
                self.recognize_monitor(&task);
                self.start_subagent(task);
            }
            wire::Message::System(wire::System::TaskNotification(task)) => {
                let is_interrupting = self
                    .pending_requests
                    .values()
                    .any(|request| matches!(request, ControlRequest::Interrupt));
                self.background.end_task(&task, is_interrupting);
                self.finish_subagent(task);
            }
            wire::Message::System(wire::System::BackgroundTasksChanged { tasks }) => {
                self.replace_background(tasks);
            }
            wire::Message::System(wire::System::CompactBoundary { compact_metadata }) => {
                if let Some(tokens) = compact_metadata.and_then(|metadata| metadata.post_tokens) {
                    self.report_context(tokens);
                }
                self.emit(None, None, EventKind::Compacted);
            }
            wire::Message::System(wire::System::ApiRetry(retry)) => self.handle_api_retry(retry),
            wire::Message::System(wire::System::Notification(notification)) => {
                if notification.key.as_deref() == Some(FAST_OVERAGE_NOTIFICATION_KEY)
                    && self.settings.fast_available()
                {
                    self.settings.fast_out_of_credits = true;
                    self.settings.out_of_credits_this_turn = true;
                    self.sync_unsolicited_options();
                }
            }
            wire::Message::ConversationReset { user_message_uuid } => {
                self.reset_conversation(user_message_uuid.as_deref());
            }
            wire::Message::User(user) => self.handle_user(user),
            wire::Message::Assistant(assistant) => self.handle_assistant(assistant),
            wire::Message::StreamEvent {
                event,
                parent_tool_use_id,
            } => self.handle_stream_event(event, parent_tool_use_id.map(SubagentScope::new)),
            wire::Message::Result(result) => self.finish_turn(result),
            wire::Message::ControlResponse { response } => {
                self.handle_control_response(response, raw);
            }
            wire::Message::ControlRequest {
                request_id,
                request,
            } => match wire::HostRequest::deserialize(&request) {
                Ok(wire::HostRequest::CanUseTool(request)) => {
                    self.open_request(RequestId::new(request_id), request);
                }
                Err(_) => {
                    // Unanswered, Claude would wait forever.
                    let refusal = jsonl::line(&wire::control_refusal(&request_id));
                    self.unechoed_answers.insert(request_id);
                    self.write_protocol(refusal);
                    self.emit_unrecognized(wire::wire_type(&raw), raw);
                }
            },
            wire::Message::ControlCancelRequest { request_id } => {
                self.withdraw_request(&RequestId::new(request_id));
            }
            wire::Message::CommandLifecycle {
                command_uuid,
                state,
                wakeup_source,
            } => match state {
                // One that joins a running Turn starts none.
                wire::LifecycleState::Started if wakeup_source.is_some() => {
                    if !self.turn_active {
                        self.background.announce_wake_up(command_uuid);
                        if !self.turn_initialized && self.turn_prompts.is_unknown() {
                            self.turn_prompts = TurnPrompts::NoMessages;
                        }
                    }
                }
                wire::LifecycleState::Started => self.mark_read(&command_uuid),
                wire::LifecycleState::Completed => {
                    self.end_wake_up(&command_uuid);
                    self.complete_message(&command_uuid);
                }
                // Claude doesn't have to repeat the `wakeup_source`.
                wire::LifecycleState::Cancelled => {
                    self.end_wake_up(&command_uuid);
                    self.drop_message(&command_uuid);
                }
                wire::LifecycleState::Other => {}
            },
            wire::Message::RateLimitEvent { rate_limit_info } => {
                if let Some(info) = rate_limit_info {
                    self.report_rate_limit_event(&info);
                }
            }
            wire::Message::PromptSuggestion {
                suggestion,
                parent_tool_use_id,
                agent_id,
            } => {
                if parent_tool_use_id.is_none()
                    && agent_id.is_none()
                    && !suggestion.trim().is_empty()
                {
                    self.emit(None, None, EventKind::SuggestedReply { text: suggestion });
                }
            }
            wire::Message::System(_)
            | wire::Message::ActiveGoal
            | wire::Message::AuthStatus
            | wire::Message::KeepAlive
            | wire::Message::ToolProgress
            | wire::Message::ToolUseSummary => {}
        }
    }

    fn handle_control_response(&mut self, response: wire::ControlResponse, raw: Value) {
        let (request_id, answer) = match response {
            wire::ControlResponse::Success {
                request_id,
                response,
            } => (request_id, Ok(response.unwrap_or_default())),
            wire::ControlResponse::Error { request_id, error } => {
                (request_id, Err(error.unwrap_or_default()))
            }
        };
        match (self.pending_requests.remove(&request_id), answer) {
            (Some(ControlRequest::Interrupt), Ok(_)) => return self.background.note_interrupt(),
            (
                Some(
                    ControlRequest::ApplyFixedSettings
                    | ControlRequest::StopTask
                    | ControlRequest::RenameSession,
                ),
                Ok(_),
            ) => return,
            (Some(ControlRequest::GetUsage), answer) => {
                // Without it only the first Turn's cost is unknown.
                if let Ok(answer) = answer {
                    self.record_usage_answer(&answer);
                }
                return;
            }
            (Some(ControlRequest::BackgroundTasks), Ok(answer)) => {
                if answer["backgrounded"] == false {
                    let problem = "Claude couldn't move that Subagent to the background";
                    self.emit_notice(NoticeLevel::Warning, problem.to_owned());
                }
                return;
            }
            (Some(ControlRequest::SetPermissionMode), Ok(answer)) => {
                // Claude can settle for another mode than the one it was asked for. The `status`
                // that usually follows repeats it.
                if let Some(mode) = answer["mode"].as_str() {
                    self.observe_mode(mode);
                }
                return;
            }
            (Some(ControlRequest::Initialize), answer) => {
                self.settings.init_answered = true;
                match answer {
                    Ok(answer) => match wire::InitializeResponse::deserialize(answer) {
                        Ok(answer) => {
                            self.settings.record_initialize_fast(&answer);
                            self.start_session(answer);
                        }
                        Err(_) => self.emit_unrecognized(wire::wire_type(&raw), raw),
                    },
                    Err(_) => self.emit_unrecognized(wire::wire_type(&raw), raw),
                }
                self.maybe_finish_startup();
                return;
            }
            (Some(ControlRequest::RefreshFastMode), answer) => {
                self.handle_refresh_fast(answer);
                return;
            }
            (Some(ControlRequest::ApplyFlagSettings), answer) => {
                let reason = self
                    .settings
                    .reasons
                    .remove(&request_id)
                    .unwrap_or(SettingsReason::Model);
                if let Err(error) = answer {
                    self.emit_notice(NoticeLevel::Error, format!("Claude refused: {error}"));
                }
                self.request_settings_for(reason);
                return;
            }
            (Some(ControlRequest::ApplyFastMode), answer) => {
                self.handle_apply_fast_mode(answer);
                return;
            }
            (Some(ControlRequest::ClearUltracode), answer) => {
                match answer {
                    Ok(_) => self.request_settings_for(SettingsReason::Clear),
                    Err(error) => {
                        self.emit_notice(NoticeLevel::Error, format!("Claude refused: {error}"));
                        // Before the flush, so a deferred command can still hold the report back.
                        self.sync_unsolicited_options();
                        self.flush_deferred();
                    }
                }
                return;
            }
            (Some(ControlRequest::CancelAsyncMessage), Ok(answer)) => {
                if let Ok(answer) = wire::CancelResponse::deserialize(answer) {
                    if let Some(uuid) = answer.message_uuid.filter(|_| answer.cancelled) {
                        self.drop_message(&uuid);
                    }
                    // If it wasn't cancelled, its lifecycle says what becomes of it.
                    return;
                }
            }
            (Some(ControlRequest::GetSettings), answer) => {
                let reason = self
                    .settings
                    .reasons
                    .remove(&request_id)
                    .unwrap_or(SettingsReason::Model);
                self.report_settings(reason, answer.ok());
                return;
            }
            (Some(ControlRequest::ListModels), answer) => {
                self.handle_list_models(answer.ok());
                return;
            }
            (
                Some(
                    request @ (ControlRequest::SetPermissionMode
                    | ControlRequest::ApplyFixedSettings
                    | ControlRequest::StopTask
                    | ControlRequest::BackgroundTasks
                    | ControlRequest::RenameSession
                    | ControlRequest::CancelAsyncMessage),
                ),
                Err(error),
            ) => {
                self.emit_notice(NoticeLevel::Error, format!("Claude refused: {error}"));
                if matches!(request, ControlRequest::SetPermissionMode) && self.modes_are_settled()
                {
                    let next = self.modes.refused();
                    let plan_mode = self.modes.reported_plan_mode();
                    self.modes.report_again();
                    self.report_mode(plan_mode);
                    self.request_mode(next);
                }
                return;
            }
            (None, _) if self.unechoed_answers.remove(&request_id) => return,
            // An answer nobody waits for, or a refusal.
            (None, _) | (Some(ControlRequest::Interrupt), Err(_)) => {}
        }
        self.emit_unrecognized(wire::wire_type(&raw), raw);
    }

    fn handle_apply_fast_mode(&mut self, answer: Result<Value, String>) {
        let failed = if let Err(error) = answer {
            self.emit_notice(NoticeLevel::Error, format!("Claude refused: {error}"));
            true
        } else {
            false
        };
        match self.settings.pending_switch.take() {
            Some(PendingSwitch::ModelClearingFast { model }) => {
                self.settings.pending_switch =
                    Some(PendingSwitch::ModelApplying { restore_fast: true });
                let bytes = self.apply_settings(SettingsReason::Model, &json!({"model": model}));
                self.write_protocol(bytes);
            }
            Some(PendingSwitch::ModelRestoringFast { target }) => {
                self.advance_fast_switch(PendingSwitch::ModelRefreshingFast { target });
            }
            Some(PendingSwitch::FastResetting) if !failed => {
                self.advance_fast_switch(PendingSwitch::FastApplying);
            }
            Some(PendingSwitch::FastResetting | PendingSwitch::FastApplying) => {
                self.advance_fast_switch(PendingSwitch::FastRefreshing);
            }
            _ => self.flush_deferred(),
        }
    }

    /// Enters `next`, a later step of a fast-mode change, by sending `fastMode: true` or the
    /// `initialize` that reads fast mode. Claude changes speed only between Turns, so while one is
    /// in progress the step is held for its end.
    fn advance_fast_switch(&mut self, next: PendingSwitch) {
        if self.turn_in_progress() {
            let next = Box::new(next);
            self.settings.pending_switch = Some(PendingSwitch::HeldForTurnEnd { next });
            // A `Steer` or `Interrupt` may have waited behind the request just answered.
            self.flush_deferred();
            return;
        }
        let turns_fast_on = matches!(
            next,
            PendingSwitch::FastApplying | PendingSwitch::ModelRestoringFast { .. }
        );
        self.settings.pending_switch = Some(next);
        if turns_fast_on {
            let bytes = self.apply_fast_mode(true);
            self.write_protocol(bytes);
        } else {
            self.request_refresh_fast();
        }
    }

    fn resume_held_switch(&mut self) {
        if self.turn_in_progress() {
            return;
        }
        if let Some(next) = self.settings.take_held_switch() {
            self.advance_fast_switch(next);
        }
    }

    /// Answers a held change with what Claude last said, for when a Rewind is about to end the
    /// process that would finish it.
    fn answer_held_switch(&mut self) {
        match self.settings.take_held_switch() {
            Some(
                PendingSwitch::ModelRestoringFast { target }
                | PendingSwitch::ModelRefreshingFast { target },
            ) => self.finish_model_switch(target, true),
            Some(_) => {
                let options = self.settings.current_options();
                self.emit_option_answer(FAST_ID, options);
            }
            None => {}
        }
    }

    fn handle_refresh_fast(&mut self, answer: Result<Value, String>) {
        match answer.ok().map(wire::InitializeResponse::deserialize) {
            Some(Ok(answer)) => self.settings.record_refresh_fast(&answer),
            _ => self.emit_notice(
                NoticeLevel::Warning,
                "Claude didn't say whether fast mode is on".to_owned(),
            ),
        }
        let Some(switch) = self.settings.pending_switch.take() else {
            self.flush_deferred();
            return;
        };
        match switch {
            PendingSwitch::FastRefreshing => {
                let options = self.settings.current_options();
                self.emit_option_answer(FAST_ID, options);
                self.flush_deferred();
            }
            PendingSwitch::ModelRefreshingFast { target } => {
                self.finish_model_switch(target, true);
            }
            _ => self.flush_deferred(),
        }
    }

    fn finish_model_switch(&mut self, target: ModelSwitchTarget, force_emit_options: bool) {
        let options = self.settings.current_options();
        let options_changed = self.settings.reported_options.as_deref() != Some(options.as_slice());
        self.settings.latest_options = Some(options.clone());
        self.settings.model_reported = true;
        self.emit(
            None,
            None,
            EventKind::ModelChanged {
                model: target.model,
                effort: target.effort,
            },
        );
        if force_emit_options || (options_changed && !self.defers_unsolicited_options(&options)) {
            self.settings.reported_options = Some(options.clone());
            self.emit(None, None, EventKind::ModelOptionsChanged { options });
        }
        if target.should_clear_ultracode {
            self.clear_ultracode();
        } else {
            self.flush_deferred();
        }
    }

    /// Reports the model, effort, and model options in force. An answer that can't be read isn't
    /// passed on, because the rest of it is the user's settings, secrets included.
    fn report_settings(&mut self, reason: SettingsReason, answer: Option<Value>) {
        match answer.map(wire::SettingsResponse::deserialize) {
            Some(Ok(wire::SettingsResponse { applied })) => {
                self.usage.select(applied.model.clone());
                let model = applied.model;
                let effort = applied.effort;
                let should_clear = reason != SettingsReason::Clear
                    && !applied.ultracode_available
                    && applied.ultracode_requested;
                let model_pair = (model.clone(), effort.clone());
                let model_changed = self.settings.last_model.as_ref() != Some(&model_pair);
                let model_name_changed = self
                    .settings
                    .last_model
                    .as_ref()
                    .is_none_or(|(old, _)| old != &model);
                if reason == SettingsReason::Observed
                    && (self.settings.is_waiting_for_startup()
                        || self.has_settings_command_in_flight()
                        || self.has_deferred_model_or_effort())
                {
                    return;
                }
                if reason == SettingsReason::Startup {
                    self.settings.last_model = Some(model_pair);
                    self.settings.ultracode = applied.ultracode;
                    self.settings.ultracode_available = Some(applied.ultracode_available);
                    self.settings.startup_settings_answered = true;
                    self.settings.startup_clear_needed = should_clear;
                    self.maybe_finish_startup();
                    return;
                }
                self.settings.last_model = Some(model_pair);
                self.settings.ultracode = applied.ultracode;
                self.settings.ultracode_available = Some(applied.ultracode_available);
                if reason == SettingsReason::Model {
                    let restore_fast = matches!(
                        self.settings.pending_switch.take(),
                        Some(PendingSwitch::ModelApplying { restore_fast: true })
                    );
                    self.settings.pending_switch = Some(PendingSwitch::ModelListing {
                        target: ModelSwitchTarget {
                            model,
                            effort,
                            should_clear_ultracode: should_clear,
                        },
                        restore_fast,
                    });
                    self.request_list_models();
                    return;
                }
                if reason == SettingsReason::Observed && model_name_changed {
                    self.settings.pending_switch = Some(PendingSwitch::ObservedListing {
                        target: ModelSwitchTarget {
                            model,
                            effort,
                            should_clear_ultracode: should_clear,
                        },
                        emit_options_even_if_same: self.settings.model_reported,
                    });
                    self.request_list_models();
                    return;
                }
                let options = self.settings.current_options();
                let emit_model = matches!(reason, SettingsReason::Effort)
                    || (reason == SettingsReason::Observed && model_changed);
                if emit_model {
                    self.settings.model_reported = true;
                    self.emit(None, None, EventKind::ModelChanged { model, effort });
                }
                if reason == SettingsReason::Option {
                    self.emit_option_answer(ULTRACODE_ID, options);
                } else {
                    self.sync_unsolicited_options_with(options);
                }
                if should_clear {
                    self.clear_ultracode();
                } else if reason != SettingsReason::Observed {
                    self.flush_deferred();
                }
            }
            _ => {
                self.emit_notice(
                    NoticeLevel::Warning,
                    "Claude didn't say which model and effort it uses now".to_owned(),
                );
                let (model, effort) = self
                    .settings
                    .last_model
                    .clone()
                    .unwrap_or_else(|| (self.usage.selected_model().unwrap_or_default(), None));
                let options = self.settings.latest_or_reported_options();
                if reason == SettingsReason::Startup {
                    self.settings.reported_options = Some(options.clone());
                    self.settings.latest_options = Some(options);
                    self.settings.startup_settings_answered = true;
                    self.maybe_finish_startup();
                    return;
                }
                if reason == SettingsReason::Model
                    && matches!(
                        self.settings.pending_switch.take(),
                        Some(PendingSwitch::ModelApplying { restore_fast: true })
                    )
                {
                    self.settings.pending_switch = Some(PendingSwitch::ModelListing {
                        target: ModelSwitchTarget {
                            model,
                            effort,
                            should_clear_ultracode: false,
                        },
                        restore_fast: true,
                    });
                    self.request_list_models();
                    return;
                }
                if matches!(reason, SettingsReason::Model | SettingsReason::Effort) {
                    self.settings.model_reported = true;
                    self.emit(None, None, EventKind::ModelChanged { model, effort });
                }
                if reason == SettingsReason::Model {
                    self.settings.reported_options = Some(options.clone());
                    self.emit(None, None, EventKind::ModelOptionsChanged { options });
                } else if reason == SettingsReason::Option {
                    self.emit_option_answer(ULTRACODE_ID, options);
                } else {
                    // Reports a change held back while the request was in flight.
                    self.sync_unsolicited_options();
                }
                if reason != SettingsReason::Observed {
                    self.flush_deferred();
                }
            }
        }
    }

    fn handle_list_models(&mut self, answer: Option<Value>) {
        match answer.map(wire::ListModelsResponse::deserialize) {
            Some(Ok(response)) => {
                self.settings.fast_models = FastModel::from_wire(&response.models);
            }
            _ => {
                self.emit_notice(
                    NoticeLevel::Warning,
                    "Claude didn't list its models".to_owned(),
                );
            }
        }
        let Some(switch) = self.settings.pending_switch.take() else {
            return;
        };
        let fast_available = self.settings.fast_available();
        if !fast_available {
            self.settings.fast_out_of_credits = false;
        } else if self.settings.fast_disabled_reason.as_deref() == Some("model_not_allowed") {
            self.settings.fast_disabled_reason = None;
        }
        match switch {
            PendingSwitch::ModelListing {
                target,
                restore_fast,
            } => {
                if restore_fast && fast_available {
                    self.advance_fast_switch(PendingSwitch::ModelRestoringFast { target });
                    return;
                }
                if restore_fast && !fast_available {
                    // We already sent `fastMode: false` before the switch and the new model lacks
                    // fast mode, so clear `fast_state` even if the follow-up `initialize` fails.
                    self.settings.fast_state = FastModeState::Off;
                    self.settings.fast_disabled_reason = None;
                }
                if !self.turn_in_progress() && (fast_available || restore_fast) {
                    self.settings.pending_switch =
                        Some(PendingSwitch::ModelRefreshingFast { target });
                    self.request_refresh_fast();
                    return;
                }
                self.finish_model_switch(target, true);
            }
            PendingSwitch::ObservedListing {
                target,
                emit_options_even_if_same,
            } => {
                if self.has_deferred_model_or_effort() {
                    self.flush_deferred();
                    return;
                }
                self.finish_model_switch(target, emit_options_even_if_same);
            }
            _ => self.flush_deferred(),
        }
    }

    /// Reports the session once: from the answer to `initialize`, or from the first Turn's
    /// `init` if there was no usable answer.
    fn start_session(&mut self, answer: wire::InitializeResponse) {
        if self.session_started {
            return;
        }
        self.session_started = true;
        let mut capabilities = self.static_capabilities();
        let models = &answer.models;
        if !models.is_empty() {
            let denies_thinking = |model: &wire::Model| model.supports_thinking == Some(false);
            if models.iter().all(denies_thinking) {
                capabilities.remove(Capability::Reasoning);
            }
            if !models.iter().any(|model| model.supports_effort) {
                capabilities.remove(Capability::SetEffort);
            }
            if !models.iter().any(|model| model.supports_auto_mode) {
                capabilities.remove(Capability::AutoAccess);
            }
        }
        let version = answer.claude_code_version;
        let tested = self.tested_versions();
        let notice = self
            .version_notice
            .check("Claude Code", &tested, version.as_deref());
        let started = EventKind::SessionStarted {
            session_id: self.session_id.clone(),
            harness_version: version,
            capabilities,
        };
        self.emit(None, None, started);
        if let Some(from) = self.identity.take_fork_origin() {
            let switched = EventKind::SessionSwitched {
                from,
                to: self.session_id.clone(),
                cause: SwitchCause::Fork,
            };
            self.emit(None, None, switched);
        }
        if let Some(notice) = notice {
            self.outputs.push_back(AdapterOutput::event(notice));
        }
        self.report_initial_background();
        if let Some(mode) = answer.current_permission_mode {
            self.observe_mode(&mode);
        }
        if !answer.commands.is_empty() {
            self.publish_commands(answer.commands);
        }
    }

    fn handle_init(&mut self, init: wire::Init) {
        self.session_saved = true;
        self.turn_initialized = true;
        let flush_due = self.follow_session(init.session_id);
        let takes_messages = !init.user_message_uuids.is_empty();
        if !self.turn_active {
            self.background.begin_turn(takes_messages);
            self.turn_prompts = if takes_messages {
                TurnPrompts::Messages {
                    uuids: init.user_message_uuids.into_iter().collect(),
                }
            } else if self.background.has_wake_ups() || !self.has_read_pending_prompt() {
                TurnPrompts::NoMessages
            } else {
                TurnPrompts::Unknown
            };
        } else if takes_messages {
            self.turn_prompts.record_messages(init.user_message_uuids);
        } else if self.turn_prompts.is_unknown()
            && (self.background.has_wake_ups() || !self.has_read_pending_prompt())
        {
            self.turn_prompts = TurnPrompts::NoMessages;
        }
        if let Some(model) = init.model {
            self.usage.start_turn(model);
        }
        self.start_session(wire::InitializeResponse {
            claude_code_version: init.claude_code_version,
            ..Default::default()
        });
        self.marks_unanswered = init
            .capabilities
            .iter()
            .any(|capability| capability == "ask_user_question_unanswered_v1");
        if let Some(mode) = init.permission_mode {
            self.observe_mode(&mode);
        }
        if self.settings.record_turn_fast(
            init.fast_mode_state.as_deref(),
            init.fast_mode_disabled_reason,
        ) {
            self.sync_unsolicited_options();
        }
        self.skills = init.skills.into_iter().collect();
        if let Some(unsorted) = self.unsorted_commands.take() {
            let marked = self.mark_skills(unsorted.clone());
            if marked != unsorted {
                self.emit(None, None, EventKind::CommandsChanged { commands: marked });
            }
        }
        if !self.mcp_rejected_reported
            && let Some(expected) = self.mcp_server_name.clone()
            && let Some(server) = init.mcp_servers.iter().find(|s| s.name == expected)
            && !server.status.is_empty()
            && !matches!(server.status.as_str(), "connected" | "pending")
        {
            self.mcp_rejected_reported = true;
            let reason = format!(
                "Claude reported MCP server \"{expected}\" as {}",
                server.status
            );
            self.emit(
                None,
                None,
                EventKind::McpServerRejected {
                    server: expected,
                    reason,
                },
            );
        }
        // Last, because what may go mid-Turn depends on the fast mode this `init` reports.
        if flush_due {
            self.flush_deferred();
        }
    }

    /// Reports the commands and skills Claude advertises. It names the skills among them only
    /// when a Turn starts, so one it has just added passes for a command until then.
    fn publish_commands(&mut self, commands: Vec<wire::SlashCommand>) {
        let non_empty = |text: String| (!text.is_empty()).then_some(text);
        let commands = commands.into_iter().map(|command| HarnessCommand {
            name: command.name,
            kind: HarnessCommandKind::Command,
            description: non_empty(command.description),
            argument_hint: non_empty(command.argument_hint),
        });
        let commands = self.mark_skills(commands.collect());
        self.unsorted_commands = Some(commands.clone());
        self.emit(None, None, EventKind::CommandsChanged { commands });
    }

    /// Tells the skills from the commands.
    fn mark_skills(&self, mut commands: Vec<HarnessCommand>) -> Vec<HarnessCommand> {
        for command in &mut commands {
            command.kind = if self.skills.contains(&command.name) {
                HarnessCommandKind::Skill
            } else {
                HarnessCommandKind::Command
            };
        }
        commands
    }

    /// Whether Claude has answered every request for a permission mode.
    fn modes_are_settled(&self) -> bool {
        let mut pending = self.pending_requests.values();
        !pending.any(|request| matches!(request, ControlRequest::SetPermissionMode))
    }

    fn observe_mode(&mut self, mode: &str) {
        let next = self.modes.observe(mode, self.modes_are_settled());
        self.report_mode(mode == modes::PLAN);
        self.request_mode(next);
    }

    fn request_mode(&mut self, mode: Option<&str>) {
        if let Some(mode) = mode {
            let request = self.permission_mode_request(mode);
            self.write_protocol(request);
        }
    }

    fn report_mode(&mut self, plan_mode: bool) {
        if let Some(changed) = self.modes.report(plan_mode) {
            self.emit(None, None, changed);
        }
    }

    fn open_request(&mut self, request_id: RequestId, request: wire::CanUseTool) {
        // Re-sending `initialize` can cause Claude to repeat an already-open permission request.
        if self.open_requests.iter().any(|open| open.id == request_id) {
            return;
        }
        // Look up the call first, then fall back to the Subagent's task id if the request arrived
        // before the call did.
        let scope = self
            .open_calls
            .iter()
            .find(|call| call.call_id.as_str() == request.tool_use_id)
            .and_then(|call| call.scope.clone())
            .or_else(|| {
                request
                    .agent_id
                    .as_deref()
                    .and_then(|id| self.subagent_scope(id))
            });
        let (ask, kind) = Ask::new(request_id.clone(), request, self.modes.is_planning());
        let asked = Event {
            scope,
            anchor: None,
            kind,
        };
        self.outputs.push_back(AdapterOutput::event(asked.clone()));
        self.close_request(&request_id);
        self.open_requests.push(OpenRequest {
            id: request_id,
            asked,
            ask,
        });
    }

    /// Stops waiting for the answer to a request, if it is open.
    fn close_request(&mut self, request_id: &RequestId) -> Option<OpenRequest> {
        let mut open = self.open_requests.iter();
        let index = open.position(|open| open.id == *request_id)?;
        Some(self.open_requests.remove(index))
    }

    fn withdraw_request(&mut self, request_id: &RequestId) {
        if let Some(open) = self.close_request(request_id) {
            let request_id = open.id;
            let withdrawn = EventKind::RequestWithdrawn { request_id };
            self.emit(open.asked.scope.as_ref(), None, withdrawn);
        }
    }

    /// The bytes that settle an open request with the permission result `answer`.
    fn settle_request(&mut self, request_id: &RequestId, answer: &Value) -> Vec<u8> {
        self.close_request(request_id);
        self.unechoed_answers.insert(request_id.to_string());
        jsonl::line(&wire::control_answer(request_id.as_str(), answer))
    }

    fn answer_approval(
        &mut self,
        request_id: &RequestId,
        option_id: &OptionId,
        message: Option<&str>,
    ) -> Result<Vec<u8>, String> {
        let choice = self.ask(request_id)?.choice(option_id).cloned();
        let mut choice =
            choice.ok_or_else(|| format!("That request has no option \"{option_id}\""))?;
        // Plan mode may have been turned on since the option was offered.
        if self.modes.is_planning() {
            let changed_mode = choice.remove_mode_change();
            if changed_mode {
                self.emit_notice(
                    NoticeLevel::Info,
                    "The action is allowed, but a choice made in plan mode can't change what \
                     Claude asks about"
                        .to_owned(),
                );
            }
        }
        let after_plan = match choice {
            Choice::ApprovePlan => self.modes.approve_plan(),
            _ => None,
        };
        Ok(self.settle_request(request_id, &choice.result(message, after_plan)))
    }

    /// What an open request asks.
    fn ask(&self, request_id: &RequestId) -> Result<&Ask, String> {
        self.open_requests
            .iter()
            .find(|open| open.id == *request_id)
            .map(|open| &open.ask)
            .ok_or_else(|| "Claude no longer waits for that answer".to_owned())
    }

    /// The bytes that send a message, whose echo will name the command.
    fn message(
        &mut self,
        command_id: &CommandId,
        content: Vec<ContentBlock>,
        priority: Option<&str>,
    ) -> Vec<u8> {
        let uuid = wire::prompt_uuid(command_id);
        let bytes = jsonl::line(&wire::prompt(&uuid, &content, priority));
        let message = SentMessage {
            content: Some(content),
            ..SentMessage::default()
        };
        self.sent_messages.insert(uuid.clone(), message);
        self.pending_prompts.insert(uuid, command_id.clone());
        bytes
    }

    /// The bytes that send a slash command, which waits for the running Turn to end.
    fn text_prompt(&mut self, command_id: &CommandId, text: String) -> Vec<u8> {
        self.message(command_id, vec![ContentBlock::Text { text }], Some("later"))
    }

    /// Stops waiting for the echo of a message, if it is one that Steady sent.
    fn take_message(&mut self, uuid: &str) -> Option<(CommandId, SentMessage)> {
        let command_id = self.pending_prompts.remove(uuid)?;
        let message = self.sent_messages.remove(uuid).unwrap_or_default();
        Some((command_id, message))
    }

    /// Claims a sent message for an arriving `user` echo, including one that reached `cancelled`
    /// after `started` before its echo arrived.
    fn take_echo_message(&mut self, uuid: &str) -> Option<(CommandId, SentMessage)> {
        self.take_message(uuid).or_else(|| {
            let cancelled = self.cancelled_read_messages.remove(uuid)?;
            Some((
                cancelled.command_id,
                SentMessage {
                    content: cancelled.content,
                    is_read: true,
                    is_withdrawing: false,
                },
            ))
        })
    }

    /// Requests any staged Rewind exit once idle, otherwise flushes deferred commands.
    fn flush_idle(&mut self) {
        if self.identity.needs_rewind_restart() && !self.turn_in_progress() {
            self.answer_held_switch();
        }
        self.maybe_request_rewind_exit();
        if !self.identity.exit_requested() {
            self.flush_deferred();
        }
    }

    /// The bytes that ask Claude to drop a message, unless it has read it.
    fn withdraw(&mut self, steer: CommandId) -> Option<Vec<u8>> {
        if self.held_messages.remove(&steer) {
            self.held_commands.retain(|id| id != &steer);
            self.finish_withdrawal(steer, WithdrawalOutcome::Withdrawn);
            return None;
        }
        if let Some(index) = self.deferred_commands.iter().position(|command| {
            command.id == steer
                && matches!(
                    command.body,
                    CommandBody::Prompt { .. } | CommandBody::Steer { .. }
                )
        }) {
            self.deferred_commands.remove(index);
            self.finish_withdrawal(steer, WithdrawalOutcome::Withdrawn);
            self.flush_idle();
            return None;
        }
        let uuid = wire::prompt_uuid(&steer);
        if self.pending_prompts.contains_key(&uuid) {
            let message = self.sent_messages.entry(uuid.clone()).or_default();
            if !message.is_read {
                message.is_withdrawing = true;
                let fields = json!({"message_uuid": uuid});
                return Some(self.control_request(ControlRequest::CancelAsyncMessage, fields));
            }
        }
        self.finish_withdrawal(steer, WithdrawalOutcome::AlreadyRead);
        None
    }

    fn finish_withdrawal(&mut self, steer: CommandId, outcome: WithdrawalOutcome) {
        let finished = EventKind::SteerWithdrawalFinished { steer, outcome };
        self.emit(None, None, finished);
    }

    /// Notes that Claude has taken a message, whose echo may be still to come.
    fn mark_read(&mut self, uuid: &str) {
        let Some(command_id) = self.pending_prompts.get(uuid).cloned() else {
            return;
        };
        let message = self.sent_messages.entry(uuid.to_owned()).or_default();
        message.is_read = true;
        if std::mem::take(&mut message.is_withdrawing) {
            self.finish_withdrawal(command_id, WithdrawalOutcome::AlreadyRead);
        }
    }

    /// Stops waiting for a prompt that Claude already took and ended without echoing it.
    pub(super) fn settle_read_message(&mut self, uuid: &str) -> bool {
        let Some((command_id, message)) = self.take_message(uuid) else {
            return false;
        };
        self.forget_fresh_session(uuid);
        if message.is_withdrawing {
            self.finish_withdrawal(command_id, WithdrawalOutcome::AlreadyRead);
        }
        true
    }

    /// Whether any prompt still in `pending_prompts` has already been marked `started` by Claude.
    fn has_read_pending_prompt(&self) -> bool {
        self.pending_prompts.keys().any(|uuid| {
            self.sent_messages
                .get(uuid)
                .is_some_and(|message| message.is_read)
        })
    }

    /// Ends an announced scheduled wake-up if `uuid` names one, clearing `TurnPrompts::NoMessages`
    /// only when no Turn is active or initialized and no other wake-up remains pending.
    fn end_wake_up(&mut self, uuid: &str) {
        if self.background.end_wake_up(uuid)
            && !self.turn_active
            && !self.turn_initialized
            && !self.background.has_wake_ups()
            && matches!(self.turn_prompts, TurnPrompts::NoMessages)
        {
            self.turn_prompts = TurnPrompts::Unknown;
        }
    }

    /// Stops waiting for a prompt that Claude marked `completed` without echoing it.
    fn complete_message(&mut self, uuid: &str) {
        if self.settle_read_message(uuid) {
            if self.turn_active || self.turn_initialized {
                self.turn_prompts.record_message(uuid.to_owned());
            }
            self.flush_idle();
        }
    }

    /// Removes an unread message that Claude dropped or can no longer read, without flushing
    /// deferred commands (for example when stdout has already ended).
    fn drop_unread_message(&mut self, uuid: &str) -> bool {
        let message = self.sent_messages.get(uuid);
        if message.is_some_and(|message| message.is_read) {
            return false;
        }
        let Some((command_id, _)) = self.take_message(uuid) else {
            return false;
        };
        self.forget_fresh_session(uuid);
        self.finish_withdrawal(command_id, WithdrawalOutcome::Withdrawn);
        true
    }

    /// Gives up on a message that Claude dropped. Unread messages are reported as withdrawn; one
    /// Claude already took (`started`) no longer keeps a Turn in progress, while keeping its
    /// command id and content until the next Turn ends in case a late `user` replay arrives.
    fn drop_message(&mut self, uuid: &str) {
        if self.drop_unread_message(uuid) {
            self.flush_idle();
            return;
        }
        let Some((command_id, message)) = self.take_message(uuid) else {
            return;
        };
        self.forget_fresh_session(uuid);
        if message.is_withdrawing {
            self.finish_withdrawal(command_id.clone(), WithdrawalOutcome::AlreadyRead);
        }
        self.cancelled_read_messages.insert(
            uuid.to_owned(),
            CancelledReadMessage {
                command_id,
                content: message.content,
            },
        );
        if self.turn_active || self.turn_initialized {
            self.turn_prompts.record_message(uuid.to_owned());
        }
        self.flush_idle();
    }

    /// Settles every pending prompt Claude already marked `started`, returning whether any existed.
    fn settle_read_pending_prompts(&mut self) -> bool {
        let read_uuids: Vec<String> = self
            .pending_prompts
            .keys()
            .filter(|uuid| {
                self.sent_messages
                    .get(*uuid)
                    .is_some_and(|message| message.is_read)
            })
            .cloned()
            .collect();
        if read_uuids.is_empty() {
            return false;
        }
        for uuid in read_uuids {
            self.settle_read_message(&uuid);
        }
        true
    }

    /// Clears prompts that failed before Claude started a Turn, so they don't keep Turn-end
    /// commands or Rewind exit blocked forever. When Claude already marked some pending prompts
    /// as `started`, only those belonged to the failing Turn and unread queued steers stay pending.
    fn clear_unstarted_prompts(&mut self) {
        if self.settle_read_pending_prompts() {
            return;
        }
        for uuid in self.pending_prompts.keys().cloned().collect::<Vec<_>>() {
            if let Some((command_id, message)) = self.take_message(&uuid) {
                self.forget_fresh_session(&uuid);
                if message.is_withdrawing {
                    self.finish_withdrawal(command_id, WithdrawalOutcome::Withdrawn);
                }
            }
        }
    }

    fn apply_settings(&mut self, reason: SettingsReason, settings: &Value) -> Vec<u8> {
        let (request_id, bytes) = self.control_request_with_id(
            ControlRequest::ApplyFlagSettings,
            json!({"settings": settings}),
        );
        self.settings.reasons.insert(request_id, reason);
        bytes
    }

    /// Whether a command must wait for the rewound process rather than run on this one.
    fn holds_for_rewind(&self, body: &CommandBody) -> bool {
        self.identity.needs_rewind_restart()
            && matches!(
                body,
                CommandBody::Prompt { .. }
                    | CommandBody::Steer { .. }
                    | CommandBody::Compact { .. }
                    | CommandBody::Rename { .. }
                    | CommandBody::FreshSession
                    | CommandBody::SetAccessLevel { .. }
                    | CommandBody::SetPlanMode { .. }
                    | CommandBody::SetModel { .. }
                    | CommandBody::SetEffort { .. }
                    | CommandBody::SetModelOption { .. }
            )
    }

    /// Carries out a command. Returns the bytes to write for it, if it takes any, or why it
    /// can't be done.
    fn carry_out(
        &mut self,
        command_id: &CommandId,
        body: CommandBody,
    ) -> Result<Option<Vec<u8>>, String> {
        if self.holds_for_rewind(&body) {
            if matches!(body, CommandBody::Prompt { .. } | CommandBody::Steer { .. }) {
                self.held_messages.insert(command_id.clone());
            }
            self.held_commands.push(command_id.clone());
            return Ok(None);
        }
        Ok(Some(match body {
            CommandBody::Prompt { content } => self.message(command_id, content, None),
            // `now` would end the Turn, unless the message had a human `origin`, and `later`
            // would wait for the next one.
            CommandBody::Steer { content } => self.message(command_id, content, Some("next")),
            CommandBody::WithdrawSteer { steer } => return Ok(self.withdraw(steer)),
            CommandBody::Interrupt => self.control_request(ControlRequest::Interrupt, json!({})),
            CommandBody::AnswerApproval {
                request_id,
                option_id,
                message,
            } => self.answer_approval(&request_id, &option_id, message.as_deref())?,
            CommandBody::AnswerQuestion {
                request_id,
                answers,
            } => {
                let ask = self.ask(&request_id)?;
                self.check_answers(&request_id, &answers)
                    .map_err(|error| format!("Claude didn't get that answer: {error}"))?;
                let answer = ask
                    .answered(&answers, self.marks_unanswered)
                    .ok_or("That doesn't answer what Claude asked")?;
                self.settle_request(&request_id, &answer)
            }
            CommandBody::DismissQuestion { request_id } => {
                let answer = self
                    .ask(&request_id)?
                    .dismissed(self.marks_unanswered)
                    .ok_or("That request isn't a question")?;
                self.settle_request(&request_id, &answer)
            }
            CommandBody::SetAccessLevel { level } => match self.modes.set_access_level(level) {
                Some(mode) => self.permission_mode_request(mode),
                None => {
                    if self.modes.reported_plan_mode() {
                        self.report_mode(true);
                    }
                    return Ok(None);
                }
            },
            CommandBody::SetPlanMode { enabled } => match self.modes.set_plan_mode(enabled) {
                Some(mode) => self.permission_mode_request(mode),
                None => return Ok(None),
            },
            CommandBody::SetModel { model } => {
                if self.settings.should_preserve_fast() {
                    self.settings.pending_switch = Some(PendingSwitch::ModelClearingFast { model });
                    self.apply_fast_mode(false)
                } else {
                    self.apply_settings(SettingsReason::Model, &json!({"model": model}))
                }
            }
            CommandBody::SetEffort { effort } => {
                // Claude drops ultracode when effortLevel is sent alone.
                let settings = if self.settings.ultracode {
                    json!({"effortLevel": effort, ULTRACODE_ID: true})
                } else {
                    json!({"effortLevel": effort})
                };
                self.apply_settings(SettingsReason::Effort, &settings)
            }
            CommandBody::SetModelOption { option, value } => match option.as_str() {
                ULTRACODE_ID => {
                    let Some(ModelOptionValue::Switch(on)) = ultracode_option().accept(&value)
                    else {
                        self.emit_notice(
                            NoticeLevel::Warning,
                            "Claude's `ultracode` option is true or false.".to_owned(),
                        );
                        let latest = self.settings.latest_or_reported_options();
                        self.emit_option_answer(ULTRACODE_ID, latest);
                        return Ok(None);
                    };
                    self.apply_settings(SettingsReason::Option, &json!({ULTRACODE_ID: on}))
                }
                FAST_ID => {
                    let Some(ModelOptionValue::Switch(on)) = fast_option().accept(&value) else {
                        self.emit_notice(
                            NoticeLevel::Warning,
                            "Claude's `fast` option is true or false.".to_owned(),
                        );
                        let latest = self.settings.latest_or_reported_options();
                        self.emit_option_answer(FAST_ID, latest);
                        return Ok(None);
                    };
                    if on && !self.settings.fast_available() {
                        let latest = self.settings.latest_or_reported_options();
                        self.emit_option_answer(FAST_ID, latest);
                        return Ok(None);
                    }
                    if !on {
                        self.settings.fast_out_of_credits = false;
                    }
                    self.settings.pending_switch = Some(if on {
                        PendingSwitch::FastResetting
                    } else {
                        PendingSwitch::FastApplying
                    });
                    // Turning on sends `false` then `true` (Claude ignores repeated `true` on
                    // Fable 5.2). Turning off sends `false`, never `null`.
                    self.apply_fast_mode(false)
                }
                _ => {
                    self.emit_notice(
                        NoticeLevel::Warning,
                        format!("Claude doesn't offer the model option `{option}`."),
                    );
                    self.emit_last_options();
                    return Ok(None);
                }
            },
            CommandBody::Compact { instructions } => {
                let compact = match instructions.filter(|text| !text.is_empty()) {
                    Some(instructions) => format!("/compact {instructions}"),
                    None => "/compact".to_owned(),
                };
                self.text_prompt(command_id, compact)
            }
            CommandBody::Rename { title } => {
                self.control_request(ControlRequest::RenameSession, json!({"title": title}))
            }
            CommandBody::FreshSession => self.fresh_session(command_id),
            CommandBody::StopSubagent { subagent } => self.stop_subagent(&subagent)?,
            CommandBody::BackgroundSubagent { subagent } => self.background_subagent(&subagent)?,
            CommandBody::StopBackgroundWork { work } => self.stop_background_work(&work)?,
            CommandBody::RewindTo { anchor } => {
                self.rewind_to(anchor)?;
                return Ok(None);
            }
            CommandBody::SteerSubagent { .. } => {
                return Err("Stead can't do that with Claude yet.".to_owned());
            }
        }))
    }

    /// Starts a Turn unless one is running. Claude doesn't announce Turns, so the first
    /// activity outside a Subagent starts one. A Subagent in the background can outlive its
    /// Turn, so its activity doesn't.
    fn ensure_turn(&mut self, scope: Option<&SubagentScope>) {
        if scope.is_none() && !self.turn_active {
            self.turn_active = true;
            let cause = self.background.turn_cause();
            self.emit(None, None, EventKind::TurnStarted { cause });
        }
    }

    fn finish_turn(&mut self, result: wire::TurnResult) {
        if self.ends_clearing() {
            if let TurnOutcome::Failed { error } = turn_outcome(result) {
                let text = format!("Claude couldn't start the Fresh session cleanly: {error}");
                self.emit_notice(NoticeLevel::Error, text);
            }
            self.usage.clear_turn_speed();
            self.settings.out_of_credits_this_turn = false;
            self.background.discard_empty_turn();
            self.turn_initialized = false;
            self.turn_prompts = TurnPrompts::Unknown;
            self.cancelled_read_messages.clear();
            self.flush_idle();
            return;
        }
        let is_unstarted_error = result.is_unstarted_error();
        let from_task = result.is_from_task();
        if !self.turn_active {
            if result.is_empty_task_result() {
                self.usage.clear_turn_speed();
                self.settings.out_of_credits_this_turn = false;
                self.background.discard_empty_turn();
                self.turn_initialized = false;
                self.turn_prompts = TurnPrompts::Unknown;
                self.flush_idle();
                return;
            }
            self.background.refine_from_result(&result);
            if !is_unstarted_error {
                self.session_saved = true;
            }
        }
        self.ensure_turn(None);
        self.close_stream(None);
        // A Subagent in the background can still be waiting for its own calls.
        self.fail_open_calls(|call| call.scope.is_none());
        let turn_speed = self.report_turn_usage(&result);
        let out_of_credits_this_turn = std::mem::take(&mut self.settings.out_of_credits_this_turn);
        let mut fast_updated = false;
        if !out_of_credits_this_turn
            && self.settings.fast_out_of_credits
            && turn_speed.is_some_and(usage::TurnSpeed::includes_fast)
        {
            self.settings.fast_out_of_credits = false;
            fast_updated = true;
        }
        fast_updated |= self.settings.record_turn_fast(
            result.fast_mode_state.as_deref(),
            result.fast_mode_disabled_reason.clone(),
        );
        if fast_updated {
            self.sync_unsolicited_options();
        }
        let mut turn_prompts = std::mem::take(&mut self.turn_prompts);
        let result_uuids: Vec<String> = result.user_message_uuids().map(str::to_owned).collect();
        if !result_uuids.is_empty() {
            turn_prompts.record_messages(result_uuids);
        }
        self.turn_active = false;
        self.turn_initialized = false;
        let outcome = turn_outcome(result);
        self.emit(None, None, EventKind::TurnFinished { outcome });
        match turn_prompts {
            TurnPrompts::Messages { uuids } => {
                for uuid in uuids {
                    self.settle_read_message(&uuid);
                }
                if is_unstarted_error && !from_task {
                    self.settle_read_pending_prompts();
                }
            }
            TurnPrompts::NoMessages => {}
            TurnPrompts::Unknown => {
                if is_unstarted_error && !from_task {
                    self.clear_unstarted_prompts();
                }
            }
        }
        self.cancelled_read_messages.clear();
        self.flush_idle();
    }

    fn handle_user(&mut self, user: wire::User) {
        self.session_saved = true;
        if let Some(run_id) = user.ended_run() {
            self.background.forget_ended(run_id);
        }
        let is_echo = user.is_echo();
        let changes_settings = matches!(user.slash_command(), Some("effort" | "model"));
        let scope = self.scope_of(user.agent_id.as_deref(), user.parent_tool_use_id);
        let scope = scope.as_ref();
        let anchor = user.uuid.as_ref().map(Anchor::claude_uuid);
        let anchor = anchor.as_ref();
        if is_echo && scope.is_none() && self.is_clearing_echo(user.uuid.as_deref()) {
            // Steady sent it for a Fresh session, so it is no message of the user's.
            if let Some(uuid) = &user.uuid {
                self.settle_read_message(uuid);
            }
            return;
        }
        if is_echo {
            if scope.is_none() {
                self.identity.settle_rewind();
                if !self.turn_active {
                    self.background.begin_turn(true);
                }
                if let Some(uuid) = &user.uuid {
                    self.turn_prompts.record_message(uuid.clone());
                }
            }
            self.ensure_turn(scope);
            let sent = user.uuid.and_then(|uuid| self.take_echo_message(&uuid));
            let (command_id, sent) = sent.unzip();
            let SentMessage {
                content,
                is_withdrawing,
                ..
            } = sent.unwrap_or_default();
            let echo = EventKind::UserMessage {
                command_id: command_id.clone(),
                content: content.unwrap_or_else(|| wire::echoed_content(user.message.content)),
            };
            self.emit(scope, anchor, echo);
            if let Some(command_id) = command_id.filter(|_| is_withdrawing) {
                self.finish_withdrawal(command_id, WithdrawalOutcome::AlreadyRead);
            }
            if changes_settings
                && !self.settings.is_waiting_for_startup()
                && !self.has_settings_command_in_flight()
                && !self.has_deferred_model_or_effort()
            {
                self.request_settings_for(SettingsReason::Observed);
            }
            return;
        }
        let Value::Array(blocks) = user.message.content else {
            return;
        };
        for raw in blocks {
            match wire::UserBlock::deserialize(&raw) {
                Ok(wire::UserBlock::ToolResult {
                    tool_use_id,
                    content,
                    is_error,
                }) => {
                    let status = if is_error {
                        ToolCallStatus::Failed
                    } else {
                        ToolCallStatus::Completed
                    };
                    let call_id = ToolCallId::new(tool_use_id);
                    let (todo, output) = self.finish_call(call_id, status, content, scope, anchor);
                    match todo {
                        Some(todo) if is_error => self.note_failed_todo(&todo, &output),
                        Some(todo) => {
                            let result = user.tool_use_result.as_ref();
                            self.report_todos(todo, &output, result, scope, anchor);
                        }
                        None => {}
                    }
                }
                Ok(wire::UserBlock::Document | wire::UserBlock::Image | wire::UserBlock::Text) => {}
                Err(_) => self.emit_unrecognized_block("user", raw),
            }
        }
    }

    fn finish_call(
        &mut self,
        call_id: ToolCallId,
        status: ToolCallStatus,
        mut result: Option<Value>,
        scope: Option<&SubagentScope>,
        anchor: Option<&Anchor>,
    ) -> (Option<TodoCall>, String) {
        let mut todo = None;
        self.open_calls.retain(|call| {
            if call.call_id == call_id {
                todo = todo.take().or_else(|| call.todo.clone());
                false
            } else {
                true
            }
        });
        // Claude reports a tool's output only once the tool is done.
        let delta = result.as_ref().map(output_text).unwrap_or_default();
        if !delta.is_empty() {
            let call_id = call_id.clone();
            let delta = delta.clone();
            self.emit(scope, anchor, EventKind::ToolOutputDelta { call_id, delta });
        }
        let images = result.as_mut().map(take_images).unwrap_or_default();
        let finished = EventKind::ToolCallFinished {
            call_id,
            status,
            result,
            images,
        };
        self.emit(scope, anchor, finished);
        (todo, delta)
    }

    /// Fails the open calls that `ended` selects, which will never get a result.
    fn fail_open_calls(&mut self, ended: impl Fn(&OpenCall) -> bool) {
        let calls = self.open_calls.clone();
        for call in calls.into_iter().filter(ended) {
            let scope = call.scope.as_ref();
            self.finish_call(call.call_id, ToolCallStatus::Failed, None, scope, None);
        }
    }

    fn handle_stream_event(&mut self, event: wire::StreamEvent, scope: Option<SubagentScope>) {
        match event {
            wire::StreamEvent::MessageStart { message } => {
                self.session_saved = true;
                if scope.is_none() {
                    if let Some(model) = message.model {
                        self.usage.answered_by(model);
                    }
                    self.usage.record_speed(message.usage.as_ref());
                }
                self.ensure_turn(scope.as_ref());
                self.close_stream(scope.as_ref());
                self.streams.push(StreamingMessage {
                    scope,
                    message_id: message.id,
                    has_text: false,
                    block: None,
                });
            }
            wire::StreamEvent::ContentBlockStart {
                index,
                content_block,
            } => self.open_block(scope.as_ref(), index, &content_block.block_type),
            wire::StreamEvent::ContentBlockDelta { delta } => {
                let (kind, text) = match delta {
                    wire::Delta::Text { text } => (BlockKind::Text, text),
                    wire::Delta::Thinking { thinking } => (BlockKind::Thinking, thinking),
                    wire::Delta::Ignored => return,
                };
                self.append_to_block(scope.as_ref(), kind, text);
            }
            wire::StreamEvent::MessageDelta { usage } => {
                if scope.is_none() {
                    self.count_response(usage);
                }
            }
            wire::StreamEvent::ContentBlockStop
            | wire::StreamEvent::MessageStop
            | wire::StreamEvent::Ping => {}
        }
    }

    fn stream_mut(&mut self, scope: Option<&SubagentScope>) -> Option<&mut StreamingMessage> {
        self.streams
            .iter_mut()
            .find(|stream| stream.scope.as_ref() == scope)
    }

    fn open_block(&mut self, scope: Option<&SubagentScope>, index: u32, block_type: &str) {
        self.close_block(scope, None);
        let Some(stream) = self.stream_mut(scope) else {
            return;
        };
        let kind = match block_type {
            "text" => BlockKind::Text,
            "thinking" => BlockKind::Thinking,
            // Other blocks are reported from their `assistant` message.
            _ => return,
        };
        // Each block is a line of its own in the Harness session, so each is reported on its own. The
        // first text block keeps the message's id.
        let id = if kind == BlockKind::Text && !stream.has_text {
            stream.has_text = true;
            stream.message_id.clone()
        } else {
            format!("{}:{index}", stream.message_id)
        };
        stream.block = Some(StreamingBlock {
            kind,
            id,
            started: false,
        });
    }

    fn append_to_block(&mut self, scope: Option<&SubagentScope>, kind: BlockKind, text: String) {
        if text.is_empty() {
            return;
        }
        let Some(block) = self
            .stream_mut(scope)
            .and_then(|stream| stream.block.as_mut())
            .filter(|block| block.kind == kind)
        else {
            return;
        };
        let id = block.id.clone();
        if !std::mem::replace(&mut block.started, true) {
            self.emit(scope, None, kind.started(&id));
        }
        self.emit(scope, None, kind.delta(&id, text));
    }

    /// Finishes the block being streamed in `scope`, if any.
    fn close_block(&mut self, scope: Option<&SubagentScope>, anchor: Option<&Anchor>) {
        let block = self
            .stream_mut(scope)
            .and_then(|stream| stream.block.take());
        if let Some(block) = block
            && block.started
        {
            self.emit(scope, anchor, block.kind.finished(&block.id));
        }
    }

    fn close_stream(&mut self, scope: Option<&SubagentScope>) {
        self.close_block(scope, None);
        self.streams.retain(|stream| stream.scope.as_ref() != scope);
    }

    fn handle_assistant(&mut self, assistant: wire::Assistant) {
        self.session_saved = true;
        let scope = self.scope_of(assistant.agent_id.as_deref(), assistant.parent_tool_use_id);
        let scope = scope.as_ref();
        if scope.is_none() {
            self.identity.settle_rewind();
            self.usage.record_speed(assistant.message.usage.as_ref());
        }
        let anchor = assistant.uuid.as_ref().map(Anchor::claude_uuid);
        let anchor = anchor.as_ref();
        self.ensure_turn(scope);
        if let Some(error) = &assistant.api_error_params {
            self.report_usage_limit(error, scope, anchor);
        }
        for (index, raw) in assistant.message.content.into_iter().enumerate() {
            let (kind, text) = match wire::AssistantBlock::deserialize(&raw) {
                Ok(wire::AssistantBlock::Text { text }) => (BlockKind::Text, text),
                Ok(wire::AssistantBlock::Thinking { thinking }) => (BlockKind::Thinking, thinking),
                Ok(wire::AssistantBlock::ToolUse { id, name, input }) => {
                    self.start_call(ToolCallId::new(id), name, input, scope, anchor);
                    continue;
                }
                Ok(wire::AssistantBlock::RedactedThinking) => continue,
                Err(_) => {
                    self.emit_unrecognized_block("assistant", raw);
                    continue;
                }
            };
            let streamed = self.stream_mut(scope).is_some_and(|stream| {
                stream.message_id == assistant.message.id
                    && matches!(&stream.block, Some(block) if block.kind == kind && block.started)
            });
            if streamed {
                self.close_block(scope, anchor);
            } else if !text.is_empty() {
                // Lines that aren't streamed can share a message id, so each uses its own.
                let line_id = assistant.uuid.as_ref().unwrap_or(&assistant.message.id);
                let id = match index {
                    0 => line_id.clone(),
                    _ => format!("{line_id}:{index}"),
                };
                self.emit(scope, anchor, kind.started(&id));
                self.emit(scope, anchor, kind.delta(&id, text));
                self.emit(scope, anchor, kind.finished(&id));
            }
        }
    }

    fn start_call(
        &mut self,
        call_id: ToolCallId,
        tool_name: String,
        input: Value,
        scope: Option<&SubagentScope>,
        anchor: Option<&Anchor>,
    ) {
        self.open_calls.push(OpenCall {
            scope: scope.cloned(),
            call_id: call_id.clone(),
            todo: TodoCall::of(&tool_name, &input),
            is_monitor: tool_name == background::MONITOR_TOOL,
        });
        let plan = tools::plan(&tool_name, &input);
        let started = EventKind::ToolCallStarted {
            call_id,
            tool_kind: tools::kind(&tool_name),
            title: tools::title(&tool_name, &input),
            tool_name,
            input,
        };
        self.emit(scope, anchor, started);
        if let Some(plan) = plan {
            self.emit(scope, anchor, EventKind::PlanUpdated { plan });
        }
    }
}

fn turn_outcome(result: wire::TurnResult) -> TurnOutcome {
    if result.is_interrupted() {
        return TurnOutcome::Interrupted;
    }
    if result.subtype == "success" && !result.is_error {
        return TurnOutcome::Completed;
    }
    let error = [result.result.unwrap_or_default(), result.errors.join("\n")]
        .into_iter()
        .find(|text| !text.is_empty())
        .unwrap_or(result.subtype);
    TurnOutcome::Failed { error }
}

impl Adapter for ClaudeAdapter {
    const ID: &'static str = "claude";
    const STATE_VERSION: u32 = 1;

    fn work_of_subagent(&self, subagent: &SubagentScope) -> BackgroundWorkId {
        self.subagent_work(subagent)
    }

    fn static_capabilities(&self) -> Capabilities {
        Capabilities::from_iter([
            Capability::Streaming,
            Capability::Reasoning,
            Capability::Interrupt,
            Capability::Resume,
            Capability::PathAttachments,
            Capability::NativeAttachments,
            Capability::Steer,
            Capability::WithdrawSteer,
            Capability::ReportsSteerRead,
            Capability::Approvals,
            Capability::Questions,
            Capability::SupervisedAccess,
            Capability::AutoAcceptEditsAccess,
            Capability::AutoAccess,
            Capability::FullAccess,
            Capability::PlanMode,
            Capability::SetModel,
            Capability::SetEffort,
            Capability::SetModelOption,
            Capability::Compact,
            Capability::Rename,
            Capability::FreshSession,
            Capability::StopSubagent,
            Capability::BackgroundSubagent,
            Capability::StopBackgroundWork,
            Capability::Rewind,
            Capability::Fork,
            Capability::SuggestedReplies,
        ])
    }

    fn launch_settings(&self) -> LaunchSettings {
        LaunchSettings {
            model: true,
            effort: true,
            model_options: false,
        }
    }

    fn model_options(&self) -> DeclaredModelOptions {
        DeclaredModelOptions::Known(vec![ultracode_option(), fast_option()])
    }

    fn tested_versions(&self) -> TestedVersionRange {
        const TESTED: HarnessVersion = HarnessVersion::new(2, 1, 348);
        TestedVersionRange::Range {
            min: TESTED,
            max: Some(TESTED),
        }
    }

    /// Launches `claude -p` at the requested access level.
    ///
    /// - For a new or resumed session, the request must name the session this adapter was created
    ///   for (or leave the id out for a new session). If the adapter has a
    ///   [pending Rewind](Self::pending_rewind), resuming includes `--resume-session-at`.
    /// - For a native Fork, construct the adapter with [`with_fork_origin`](Self::with_fork_origin)
    ///   matching the request's parent session id; the launch uses `--resume`, `--fork-session`,
    ///   optional `--resume-session-at`, and `--session-id`.
    /// - A profile home directory becomes `CLAUDE_CONFIG_DIR`.
    fn headless_launch_spec(
        &self,
        request: &HeadlessLaunchRequest,
    ) -> Result<LaunchSpec, LaunchError> {
        request.check_access_level(&self.static_capabilities())?;
        request.check_settings(self.launch_settings())?;
        launch::headless(
            &self.session_id,
            self.identity.fork_origin(),
            self.identity.pending_rewind(),
            self.disable_system_prompt_snapshot,
            request,
        )
    }

    fn sign_in_launch_spec(
        &self,
        request: &SignInLaunchRequest,
    ) -> Result<LaunchSpec, LaunchError> {
        launch::sign_in(request)
    }

    fn one_shot_launch_spec(
        &self,
        request: &OneShotLaunchRequest,
    ) -> Result<LaunchSpec, LaunchError> {
        launch::one_shot(request)
    }

    fn parse_one_shot(&self, stdout: &[u8]) -> Result<String, OutputError> {
        launch::parse_one_shot(stdout)
    }

    fn probe_launch_spec(&self, request: &ProbeLaunchRequest) -> Result<LaunchSpec, LaunchError> {
        launch::probe(request)
    }

    fn probe_stdin(&self, probe: ProbeKind) -> Vec<u8> {
        launch::probe_stdin(probe)
    }

    fn parse_probe(&self, probe: ProbeKind, stdout: &[u8]) -> Result<ProbeReport, OutputError> {
        launch::parse_probe(probe, stdout)
    }

    fn open_requests(&self) -> Vec<Event> {
        let open = self.open_requests.iter();
        open.map(|open| open.asked.clone()).collect()
    }

    /// Feeds stdout, the wire. Claude's stderr holds only diagnostics and is ignored.
    fn feed_output(&mut self, stream: OutputStream, bytes: &[u8]) {
        if stream == OutputStream::Stdout {
            for line in self.lines.push(bytes) {
                self.handle_line(&line);
            }
        }
    }

    /// Encodes the images and PDFs that Claude sees as such.
    fn native_attachment(&self, media_type: &str, contents: &[u8]) -> Option<Attachment> {
        attachments::native(media_type, contents)
    }

    fn handle_command(&mut self, command: Command) {
        if !self.holds_for_rewind(&command.body) && self.should_defer(&command.body) {
            self.deferred_commands.push_back(command);
            return;
        }
        match self.carry_out(&command.id, command.body) {
            Ok(Some(bytes)) => self
                .outputs
                .push_back(AdapterOutput::write_for_command(command.id, bytes)),
            Ok(None) => {}
            Err(problem) => self.emit_notice(NoticeLevel::Warning, problem),
        }
    }

    fn held_commands(&self) -> Vec<CommandId> {
        let deferred = self
            .deferred_commands
            .iter()
            .map(|command| command.id.clone());
        deferred.chain(self.held_commands.iter().cloned()).collect()
    }

    fn has_saved_session(&self) -> bool {
        self.session_saved
    }

    fn exit_requested(&self) -> bool {
        self.identity.exit_requested()
    }

    fn tick(&mut self, _now: ClockTick) {}

    /// Settles everything still open once stdout ends: the process is gone, so nothing else
    /// will.
    fn finish_output(&mut self, stream: OutputStream) {
        if stream != OutputStream::Stdout {
            return;
        }
        let unfinished = self.lines.take();
        self.handle_line(&unfinished);
        while let Some(stream) = self.streams.first() {
            let scope = stream.scope.clone();
            self.close_stream(scope.as_ref());
        }
        while let Some(open) = self.open_requests.first() {
            let request_id = open.id.clone();
            self.withdraw_request(&request_id);
        }
        // Nothing can read these any more.
        for uuid in self.pending_prompts.keys().cloned().collect::<Vec<_>>() {
            let message = self.sent_messages.get(&uuid);
            if message.is_some_and(|message| message.is_withdrawing) {
                self.drop_unread_message(&uuid);
            }
        }
        self.fail_open_calls(|_| true);
        self.fail_subagents();
        self.turn_initialized = false;
        if std::mem::take(&mut self.turn_active) {
            let outcome = TurnOutcome::Failed {
                error: "Claude's output ended before the Turn finished".to_owned(),
            };
            self.emit(None, None, EventKind::TurnFinished { outcome });
        }
    }

    fn poll_output(&mut self) -> Option<AdapterOutput> {
        self.outputs.pop_front()
    }

    fn save_state(&self) -> Result<StateBlob, StateError> {
        StateBlob::encode(Self::ID, Self::STATE_VERSION, self)
    }

    fn restore_state(blob: &StateBlob) -> Result<Self, StateError> {
        blob.decode(Self::ID, Self::STATE_VERSION)
    }
}
