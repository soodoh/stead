//! The generic Agent Client Protocol adapter (ADR 0005), for every Harness without a native
//! one. ACP calls the Harness the agent, and so does this module.
//!
//! It offers ACP v2 and falls back to v1. The messages are the official crate's schema types,
//! but the JSON-RPC connection is the adapter's own, so that its unanswered requests are saved
//! with the rest of its state.
//!
//! # Turns
//!
//! In v1 a prompt is a Turn, which its answer ends. The Turn is reported with the first thing
//! the agent does about it, so a prompt that never reached the agent starts none. In v2 the
//! agent says when it starts and stops working, and a prompt can join a running Turn.
//!
//! # Anchors
//!
//! An `acp_message_id` anchor is the id of a message in v2. A user message that the agent keeps
//! has the same id when the session is resumed, and other messages should. The ids in v1 are
//! optional and promise nothing.
//!
//! # Access
//!
//! ACP has no launch setting for access. The adapter sets the level it was
//! [created with](AcpAdapter::with_access_level) once the session is open, if the agent has a
//! mode for it, and otherwise the agent asks as its own settings say.
//!
//! # Capabilities
//!
//! Some of what an agent offers is only known later, such as the points to rewind to. So the
//! session is reported as started again whenever that changes what it can do.
//!
//! # Model options
//!
//! The config options in the categories `speed` and `model_config` become
//! [model options](crate::model_option). Their changes are sent one at a time, after those of the
//! model and effort, and messages wait for the answers.
//!
//! A generic agent's messages also wait for the answer to a change of model, before it offered any
//! option too, since the new model can bring a speed that the agent remembered.
//!
//! An agent can remember a faster speed and turn it on by itself. A message waits while a speed
//! is other than standard that no command asked for, until Steady has asked for the one it wants.
//! One that the agent stays at when asked for standard holds nothing.
//!
//! # Tool calls
//!
//! ACP changes a tool call as it goes along, but a Harness event can't be amended. So a call is
//! reported once it runs or needs an answer, because the agent may still be writing the input
//! of one that is pending,
//! and its output as what each change adds.

mod cursors;
mod modes;
mod options;
mod plans;
mod requests;
mod rpc;
mod subagents;
mod transcript;
mod usage;
mod v1;
mod v2;
mod wire;

use std::borrow::Cow;
use std::collections::{BTreeSet, VecDeque};
use std::path::{Path, PathBuf};

use agent_client_protocol::v2::schema::{
    CLIENT_METHOD_NAMES, CancelRequestNotification, Error, ErrorCode, PROTOCOL_LEVEL_METHOD_NAMES,
    RequestId as RpcId,
};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::adapter::{Adapter, AdapterOutput, ClockTick, OutputStream, StateBlob, StateError};
use crate::capabilities::{
    AccessLevel, Capabilities, Capability, HarnessVersion, TestedVersionRange,
};
use crate::command::{Attachment, Command, CommandBody, CommandId, ContentBlock};
use crate::event::{
    Anchor, AnchorKind, BackgroundWork, BackgroundWorkId, BackgroundWorkKind, BackgroundWorkReport,
    Event, EventKind, HarnessCommand, NativeSessionId, NoticeLevel, SubagentScope, SwitchCause,
    ToolCallId, ToolKind, TurnCause, TurnOutcome, WithdrawalOutcome,
};
use crate::instructions;
use crate::launch::{
    HeadlessLaunchRequest, HeadlessSession, LaunchError, LaunchProfile, LaunchSpec, McpServerSpec,
    OutputError, ProbeKind, ProbeLaunchRequest, ProbeReport,
};
use crate::model_option::{DeclaredModelOptions, ReportedModelOption};
use crate::request::{AnswerError, ApprovalOptionKind, OptionId, QuestionAnswer, RequestId};

use cursors::{Cursors, Entity};
use modes::{Action, ConfigChange, SessionConfig, Setting};
use options::{ModelOptions, OptionChange};
use plans::Plans;
use requests::{FormFlavor, Pending, PendingKind};
use rpc::{Connection, Incoming};
use subagents::{Activity, SubagentPatch, Subagents};
use transcript::{AnchorMode, CallSummary, Transcript};
use usage::{Meter, TokenUsage};
use wire::{
    Agent, Background, Change, ConfigOptions, OpenInstructions, Opened, Outgoing, PromptAnswer,
    Protocol, Reopen, Setup, Subject, Update, Work,
};

/// Which Harness-specific rules [`AcpAdapter`] applies on top of generic ACP.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Flavor {
    #[default]
    Generic,
    /// Antigravity (`agy acp`), which speaks ACP v1 with second-prompt steering, `qN`/`qN_other`
    /// forms, step-index anchors, `_meta.antigravity.systemPrompt.append`, and promptless Turns
    /// that end at the next `usage_update` or when the user interrupts them.
    Agy,
}

/// Drives one process of a Harness that speaks ACP over stdio.
///
/// Create a new adapter for every process, including one that resumes or forks a session. It
/// opens with the `initialize` request, ready to be written.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AcpAdapter {
    #[serde(default)]
    flavor: Flavor,
    /// Whether this adapter started as `Flavor::Agy` and fell back to generic ACP, so live
    /// capabilities never widen past `AgyAdapter::static_capabilities()`.
    #[serde(default)]
    fell_back_from_agy: bool,
    cwd: PathBuf,
    /// The access level to start with, until it is set.
    #[serde(default)]
    first_access: Option<AccessLevel>,
    /// The session, once it is known. A new one gets its id from the agent.
    session_id: Option<NativeSessionId>,
    /// What the session is a Fork of, if it is one.
    #[serde(default)]
    fork: Option<Fork>,
    phase: Phase,
    connection: Connection<Request>,
    agent: Agent,
    protocol: Protocol,
    /// Commands from before the session was open, and the messages that a v1 agent can't take
    /// [yet](Self::holds_messages).
    waiting: VecDeque<Command>,
    /// Updates from before the session was open.
    early: Vec<Value>,
    /// Messages the agent has been sent but not taken yet, in order.
    in_flight: Vec<Prompt>,
    /// Prompts sent whose JSON-RPC response has not arrived yet. While there are any, a v1 agent
    /// may have to be [spared](Self::holds_messages) another message, and withdrawing one of them
    /// comes too late. On agy they also keep the Turn open, as it answers the first prompt with an
    /// early `end_turn` when it is steered.
    #[serde(default)]
    open_prompts: Vec<CommandId>,
    /// How agy's Turn ended while a prompt was still open, by an earlier prompt's `end_turn` or a
    /// Harness Turn's `usage_update`; used to close the Turn if the open prompt is refused.
    #[serde(default)]
    deferred_turn_outcome: Option<TurnOutcome>,
    /// Whether the active Turn was started by agy activity with no prompt open, so it ends at
    /// the next `usage_update`, or [at once](Self::end_interrupted_harness_turn) when the user
    /// interrupts it.
    #[serde(default)]
    harness_turn_active: bool,
    /// Whether the user has interrupted agy and sent it no message since. That ends all it does,
    /// even daemon commands, so whatever it still reports or asks is left over. It starts no Turn,
    /// which nothing would end, and the user isn't asked.
    #[serde(default)]
    is_cancelled: bool,
    /// The ids of user messages that have been reported.
    reported: BTreeSet<String>,
    /// User messages the agent reported while it still had prompts to answer, which will tell
    /// whether they are ours.
    unmatched: Vec<UserMessage>,
    turn_active: bool,
    /// Whether the agent has started a Turn of its own in this session. A Turn made up for an
    /// untaken message leaves this `false`.
    #[serde(default)]
    session_saved: bool,
    /// Whether the user interrupted what the agent is doing.
    interrupted: bool,
    /// The end of the Turn, held back until the agent has said which message started it.
    ending: Option<Ending>,
    transcript: Transcript,
    meter: Meter,
    context_used: Option<u64>,
    context_size: Option<u64>,
    /// What the agent asked the user and still waits for, oldest first.
    #[serde(default)]
    requests: Vec<Pending>,
    /// How many requests for the user there were, which numbers the next one.
    #[serde(default)]
    requests_opened: u64,
    /// What tells this process apart from others of the same session.
    #[serde(default)]
    process_id: Option<String>,
    #[serde(default)]
    config: SessionConfig,
    #[serde(default)]
    options: ModelOptions,
    #[serde(default)]
    cursors: Cursors,
    #[serde(default)]
    plans: Plans,
    #[serde(default)]
    subagents: Subagents,
    /// What goes on beside the agent's own work, or `None` when it doesn't say.
    #[serde(default)]
    background: Option<Background>,
    #[serde(default)]
    commands: Vec<HarnessCommand>,
    #[serde(default)]
    title: Option<String>,
    /// What the session was last reported to support.
    #[serde(default)]
    capabilities: Capabilities,
    /// Whether a Rewind failed on this process (either because a `session/rewind` RPC was refused
    /// or because no rewind cursor was known for the target anchor), so later prompts wait for
    /// Steady to replace the un-rewound process with a Handoff.
    #[serde(default)]
    rewind_failed: bool,
    /// Optional stdio MCP server passed on every session open and used for flavor-specific
    /// pre-approval.
    #[serde(default)]
    mcp_server: Option<McpServerSpec>,
    /// Whether `EventKind::McpServerRejected` has already been emitted for this process.
    #[serde(default)]
    mcp_rejected_reported: bool,
    /// Rejection reason captured before retrying session open without MCP servers, emitted once
    /// the session starts.
    #[serde(default)]
    pending_mcp_rejection: Option<(String, String)>,
    /// Stead's fixed instructions text for this process, if enabled.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    instructions: Option<String>,
    /// Delivery state for prompt-borne `<stead_instructions>` on agents without native
    /// `Capability::SystemPrompt`.
    #[serde(default, skip_serializing_if = "PromptInstructionsState::is_empty")]
    prompt_instructions: PromptInstructionsState,
    /// Compaction ids already reported for this session, so repeated `Completed` updates emit
    /// [`EventKind::Compacted`] once.
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    completed_compactions: BTreeSet<String>,
    outputs: VecDeque<AdapterOutput>,
}

/// Prompt-borne `<stead_instructions>` that the agent has already received in this session.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct DeliveredPromptInstructions {
    fingerprint: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    message_id: Option<String>,
}

/// Prompt-borne `<stead_instructions>` carried on a `session/prompt` request awaiting confirmation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct InFlightPromptInstructions {
    command_id: CommandId,
    fingerprint: String,
}

/// Tracks prompt-borne `<stead_instructions>` delivery on ACP agents without native
/// `Capability::SystemPrompt`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
struct PromptInstructionsState {
    #[serde(skip_serializing_if = "Option::is_none")]
    delivered: Option<DeliveredPromptInstructions>,
    #[serde(skip_serializing_if = "Option::is_none")]
    in_flight: Option<InFlightPromptInstructions>,
}

impl PromptInstructionsState {
    fn is_empty(&self) -> bool {
        self.delivered.is_none() && self.in_flight.is_none()
    }

    fn seed_delivered(&mut self, fingerprint: String, message_id: Option<String>) {
        self.delivered = Some(DeliveredPromptInstructions {
            fingerprint,
            message_id,
        });
    }

    fn delivered_message_id(&self) -> Option<&str> {
        self.delivered
            .as_ref()
            .and_then(|delivered| delivered.message_id.as_deref())
    }

    fn needs_delivery(&self, fingerprint: &str) -> bool {
        self.delivered
            .as_ref()
            .is_none_or(|delivered| delivered.fingerprint != fingerprint)
            && self
                .in_flight
                .as_ref()
                .is_none_or(|in_flight| in_flight.fingerprint != fingerprint)
    }

    fn mark_in_flight(&mut self, command_id: CommandId, fingerprint: String) {
        self.in_flight = Some(InFlightPromptInstructions {
            command_id,
            fingerprint,
        });
    }

    fn confirm(&mut self, command_id: &CommandId, message_id: Option<&str>) -> Option<String> {
        if self.in_flight.as_ref().map(|entry| &entry.command_id) != Some(command_id) {
            return None;
        }
        let in_flight = self.in_flight.take()?;
        self.delivered = Some(DeliveredPromptInstructions {
            fingerprint: in_flight.fingerprint.clone(),
            message_id: message_id.map(str::to_owned),
        });
        Some(in_flight.fingerprint)
    }

    fn rollback(&mut self, command_id: &CommandId) {
        if self.in_flight.as_ref().map(|entry| &entry.command_id) == Some(command_id) {
            self.in_flight = None;
        }
    }

    fn on_compacted(&mut self) {
        self.delivered = None;
        self.in_flight = None;
    }

    /// Updates delivered state after a Rewind. If the delivered message was inside the active
    /// cursor timeline before the rewind, it survives iff it is still in the timeline afterward.
    /// Otherwise (it either came from an earlier process or aged off the front of the bounded
    /// timeline), it survives iff the rewind target was a known cursor strictly newer than it.
    fn on_rewound(&mut self, was_in_timeline: bool, still_in_timeline: bool, known_cursor: bool) {
        if self.delivered.is_none() {
            return;
        }
        let kept = if was_in_timeline {
            still_in_timeline
        } else {
            known_cursor
        };
        if !kept {
            self.delivered = None;
        }
    }
}

/// The session that another one starts from.
#[derive(Debug, Clone, Serialize, Deserialize)]
struct Fork {
    parent: NativeSessionId,
    /// The last message to keep, or `None` for all of them.
    at: Option<Anchor>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum Phase {
    /// The agent hasn't said which version it speaks.
    Negotiating,
    /// The agent is replaying the session to fork, to say where it can be forked.
    FindingForkPoint,
    /// The agent is opening the session, and may be replaying it.
    Opening {
        replays: bool,
    },
    Ready,
    /// There is no session to be had, for the reason given.
    Failed {
        error: String,
    },
}

/// What a request was for.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum Request {
    Initialize,
    ReplayParent,
    OpenSession {
        #[serde(default)]
        with_mcp: bool,
        #[serde(default)]
        fork_cursor: Option<String>,
    },
    Prompt {
        command_id: CommandId,
    },
    Configure {
        change: ConfigChange,
    },
    SetOption {
        option: String,
    },
    Rename,
    Rewind,
}

/// A user message on its way to the agent.
#[derive(Debug, Clone, Serialize, Deserialize)]
struct Prompt {
    command_id: CommandId,
    content: Vec<ContentBlock>,
    /// Whether it was sent between Turns, so that the next one is most likely its own.
    starts_turn: bool,
}

/// A user message the agent reported.
#[derive(Debug, Clone, Serialize, Deserialize)]
struct UserMessage {
    id: String,
    content: Vec<ContentBlock>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct Ending {
    outcome: TurnOutcome,
    usage: Option<TokenUsage>,
    /// What goes on after the Turn, or `None` when the agent doesn't say.
    background: Option<Background>,
}

/// A session, as the Harness events tell it apart: a Subagent's scope, or `None` for the
/// session that the process is for.
type Scope = Option<SubagentScope>;

impl Ending {
    /// The end of a Turn whose agent doesn't say what goes on after it.
    fn unspecified(outcome: TurnOutcome, usage: Option<TokenUsage>) -> Self {
        Self {
            background: background_after(&outcome),
            outcome,
            usage,
        }
    }
}

/// What goes on after work that ended, where v1 never says. After work that was completed there
/// is no telling, and output can still come. Work that was cut short leaves nothing behind.
fn background_after(outcome: &TurnOutcome) -> Option<Background> {
    (*outcome != TurnOutcome::Completed).then(Background::default)
}

impl AcpAdapter {
    /// Creates the adapter for one process, which opens `session` in the absolute directory
    /// `cwd`.
    ///
    /// The Harness chooses the id of a new session, so the caller can't.
    pub fn new(cwd: impl Into<PathBuf>, session: HeadlessSession) -> Result<Self, LaunchError> {
        Self::with_flavor(Flavor::Generic, cwd, session)
    }

    /// Creates an ACP adapter configured with Antigravity's flavor rules.
    pub(crate) fn new_agy(
        cwd: impl Into<PathBuf>,
        session: HeadlessSession,
    ) -> Result<Self, LaunchError> {
        if let HeadlessSession::Fork { at: Some(_), .. } = &session {
            return Err(LaunchError::Unsupported(
                "forking an agy session at an earlier Turn; agy only supports session/fork at \
                 the latest Turn"
                    .to_owned(),
            ));
        }
        Self::with_flavor(Flavor::Agy, cwd, session)
    }

    fn with_flavor(
        flavor: Flavor,
        cwd: impl Into<PathBuf>,
        session: HeadlessSession,
    ) -> Result<Self, LaunchError> {
        let cwd = cwd.into();
        if !cwd.is_absolute() || cwd.to_str().is_none() {
            return Err(LaunchError::InvalidRequest(format!(
                "ACP needs an absolute UTF-8 working directory, but got {cwd:?}"
            )));
        }
        let (session_id, fork) = match session {
            HeadlessSession::New { session_id: None } => (None, None),
            HeadlessSession::New {
                session_id: Some(id),
            }
            | HeadlessSession::Fork {
                session_id: Some(id),
                ..
            } => {
                return Err(LaunchError::InvalidRequest(format!(
                    "an ACP Harness chooses the id of a new session, so it can't be {id}"
                )));
            }
            HeadlessSession::Resume { session_id } => (Some(session_id), None),
            HeadlessSession::Fork {
                parent_session_id: parent,
                at,
                session_id: None,
            } => {
                if let Some(anchor) = at.as_ref().filter(|at| at.kind != AnchorKind::AcpMessageId) {
                    let problem = format!("a Fork of an ACP session at a {:?}", anchor.kind);
                    return Err(LaunchError::Unsupported(problem));
                }
                (None, Some(Fork { parent, at }))
            }
        };
        let initial_protocol = match flavor {
            Flavor::Agy => Protocol::V1,
            Flavor::Generic => Protocol::V2,
        };
        let mut adapter = Self {
            flavor,
            fell_back_from_agy: false,
            cwd,
            first_access: None,
            meter: Meter::new(session_id.is_none() && fork.is_none()),
            session_id,
            fork,
            phase: Phase::Negotiating,
            connection: Connection::new(),
            agent: Agent::default(),
            protocol: initial_protocol,
            waiting: VecDeque::new(),
            early: Vec::new(),
            in_flight: Vec::new(),
            open_prompts: Vec::new(),
            deferred_turn_outcome: None,
            harness_turn_active: false,
            is_cancelled: false,
            reported: BTreeSet::new(),
            unmatched: Vec::new(),
            turn_active: false,
            session_saved: false,
            interrupted: false,
            ending: None,
            transcript: Transcript::default(),
            context_used: None,
            context_size: None,
            requests: Vec::new(),
            requests_opened: 0,
            process_id: None,
            config: SessionConfig::default(),
            options: ModelOptions::default(),
            cursors: Cursors::default(),
            plans: Plans::default(),
            subagents: Subagents::default(),
            background: None,
            commands: Vec::new(),
            title: None,
            capabilities: Capabilities::empty(),
            rewind_failed: false,
            mcp_server: None,
            mcp_rejected_reported: false,
            pending_mcp_rejection: None,
            instructions: None,
            prompt_instructions: PromptInstructionsState::default(),
            completed_compactions: BTreeSet::new(),
            outputs: VecDeque::new(),
        };
        let is_generic = flavor == Flavor::Generic;
        adapter.request(initial_protocol.initialize(is_generic), Request::Initialize);
        Ok(adapter)
    }

    pub(crate) fn session_id(&self) -> Option<&NativeSessionId> {
        self.session_id.as_ref()
    }

    /// Whether this live process currently knows a rewind cursor immediately after `anchor`.
    pub fn can_rewind_to(&self, anchor: &Anchor) -> bool {
        self.phase == Phase::Ready
            && anchor.kind == AnchorKind::AcpMessageId
            && self.cursors.rewind_after(&anchor.value).is_some()
    }

    /// Whether this live process currently knows a fork cursor immediately after `anchor`.
    pub fn can_fork_at(&self, anchor: &Anchor) -> bool {
        self.phase == Phase::Ready
            && anchor.kind == AnchorKind::AcpMessageId
            && self.cursors.fork_after(&anchor.value).is_some()
    }

    pub(crate) fn cwd(&self) -> &PathBuf {
        &self.cwd
    }

    pub(crate) fn fork_info(&self) -> Option<(&NativeSessionId, Option<&Anchor>)> {
        self.fork
            .as_ref()
            .map(|fork| (&fork.parent, fork.at.as_ref()))
    }

    pub(crate) fn agy_static_capabilities() -> Capabilities {
        let mut caps = generic_static_capabilities();
        caps.insert(Capability::Steer);
        caps.insert(Capability::StopEndsBackgroundWork);
        caps.remove(Capability::Rewind);
        caps
    }

    fn flavor_capabilities(&self) -> Capabilities {
        match self.flavor {
            Flavor::Generic => generic_static_capabilities(),
            Flavor::Agy => Self::agy_static_capabilities(),
        }
    }

    fn form_flavor(&self) -> FormFlavor {
        match self.flavor {
            Flavor::Generic => FormFlavor::Generic,
            Flavor::Agy => FormFlavor::Agy,
        }
    }

    fn anchor_mode(&self) -> AnchorMode {
        match (self.flavor, self.protocol) {
            (Flavor::Agy, _) => AnchorMode::AgyStepIndex,
            (Flavor::Generic, Protocol::V2) => AnchorMode::AcpMessageId,
            (Flavor::Generic, Protocol::V1) => AnchorMode::None,
        }
    }

    /// Sets the access level that the session starts with. Without one, the agent starts in the
    /// mode it chooses itself.
    #[must_use]
    pub fn with_access_level(mut self, level: AccessLevel) -> Self {
        self.first_access = Some(level);
        self
    }

    /// Names the process, with an id that no other process of the session has. It keeps the ids of
    /// requests for the user apart. Without one, the first command stands in for it.
    #[must_use]
    pub fn with_process_id(mut self, process_id: impl Into<String>) -> Self {
        self.process_id = Some(process_id.into());
        self
    }

    /// Configures a stdio MCP server to pass on every session open (`session/new`,
    /// `session/resume`, `session/load`, and `session/fork`) and, where the adapter's flavor can
    /// reliably recognize server and tool names, to pre-approve its named v1 tools.
    #[must_use]
    pub fn with_mcp_server(mut self, mcp_server: McpServerSpec) -> Self {
        self.mcp_server = Some(mcp_server);
        self
    }

    /// Configures Stead's fixed instructions text for this process.
    ///
    /// Sent natively on `session/new`, `session/load`, `session/resume`, and `session/fork` when
    /// the agent advertises support (`_meta.antigravity.systemPrompt.append` on agy, or
    /// `systemPrompt` on generic ACP), and otherwise appended as a `<stead_instructions>` prompt
    /// block on the first ordinary user message and after compactions, rewinds before it, or text
    /// changes.
    #[must_use]
    pub fn with_instructions(mut self, instructions: impl Into<String>) -> Self {
        let text = instructions.into();
        self.instructions = (!text.is_empty()).then_some(text);
        self
    }

    /// Seeds prompt-borne instructions already delivered in an earlier process of this Harness
    /// session so resuming does not send them again unless the text changed, compacted, or rewound.
    #[must_use]
    pub fn with_prompt_instructions_delivered(
        mut self,
        fingerprint: impl Into<String>,
        message_id: Option<String>,
    ) -> Self {
        self.prompt_instructions
            .seed_delivered(fingerprint.into(), message_id);
        self
    }

    /// The agent's name, to start a sentence with.
    fn name(&self) -> &str {
        self.agent.name.as_deref().unwrap_or("The Harness")
    }

    /// Sends a request of the adapter's own accord.
    fn request(&mut self, message: Outgoing, request: Request) {
        let bytes = self
            .connection
            .request(message.method, &message.params, request);
        self.outputs.push_back(AdapterOutput::write_protocol(bytes));
    }

    /// Sends a request that a command asks for.
    fn request_for(&mut self, command_id: CommandId, message: Outgoing, request: Request) {
        let bytes = self
            .connection
            .request(message.method, &message.params, request);
        self.outputs
            .push_back(AdapterOutput::write_for_command(command_id, bytes));
    }

    /// Answers a request of the agent's without asking the user.
    fn answer(&mut self, id: RpcId, answer: Result<Value, Error>) {
        let bytes = rpc::response(id, answer);
        self.outputs.push_back(AdapterOutput::write_protocol(bytes));
    }

    fn emit(&mut self, event: Event) {
        self.outputs.push_back(AdapterOutput::event(event));
    }

    fn notice(&mut self, level: NoticeLevel, text: String) {
        self.emit(Event::new(EventKind::Notice { level, text }));
    }

    fn unrecognized(&mut self, wire_type: Option<String>, raw: Value) {
        self.emit(Event::new(EventKind::Unrecognized { wire_type, raw }));
    }

    fn emit_in(&mut self, scope: &Scope, kind: EventKind) {
        self.emit(Event {
            scope: scope.clone(),
            anchor: None,
            kind,
        });
    }

    /// Lets the session's transcript report something.
    fn transcribe(&mut self, report: impl FnOnce(&mut Transcript, &mut Vec<Event>)) {
        self.transcribe_in(&None, report);
    }

    /// Lets the transcript of the session or a Subagent report something.
    fn transcribe_in(
        &mut self,
        scope: &Scope,
        report: impl FnOnce(&mut Transcript, &mut Vec<Event>),
    ) {
        let transcript = match scope {
            None => Some(&mut self.transcript),
            Some(subagent) => self.subagents.transcript(subagent),
        };
        let mut events = Vec::new();
        if let Some(transcript) = transcript {
            report(transcript, &mut events);
        }
        for event in events {
            self.emit(Event {
                scope: scope.clone(),
                ..event
            });
        }
    }

    /// Lets the Subagents report something.
    fn with_subagents<T>(
        &mut self,
        report: impl FnOnce(&mut Subagents, &mut Vec<Event>) -> T,
    ) -> T {
        let mut events = Vec::new();
        let result = report(&mut self.subagents, &mut events);
        self.outputs
            .extend(events.into_iter().map(AdapterOutput::event));
        result
    }

    /// The scope of a session, or `None` for one that the agent never announced.
    fn scope_of(&self, session_id: &NativeSessionId) -> Option<Scope> {
        if self.session_id.as_ref() == Some(session_id) {
            return Some(None);
        }
        let subagent = SubagentScope::new(session_id.as_str());
        self.subagents.contains(&subagent).then_some(Some(subagent))
    }

    /// Whether a session has nothing to do with this one. Until this one has an id, there is no
    /// telling.
    fn is_foreign(&self, session_id: &NativeSessionId) -> bool {
        self.session_id.is_some() && self.scope_of(session_id).is_none()
    }

    fn handle_message(&mut self, message: Incoming<Request>) {
        match message {
            Incoming::Response {
                request,
                result,
                raw,
            } => self.handle_response(request, result, raw),
            Incoming::Request {
                id,
                method,
                params,
                raw,
            } => {
                if method == CLIENT_METHOD_NAMES.session_request_permission {
                    self.ask_permission(id, &params, raw);
                } else if method == CLIENT_METHOD_NAMES.elicitation_create {
                    self.ask_questions(id, &params);
                } else {
                    // An agent that asks for something Stead doesn't offer would wait for an
                    // answer forever.
                    self.answer(id, Err(Error::method_not_found()));
                    self.unrecognized(Some(method), raw);
                }
            }
            Incoming::Notification {
                method,
                params,
                raw,
            } => {
                if method == CLIENT_METHOD_NAMES.session_update {
                    self.handle_session_update(params);
                } else if method == PROTOCOL_LEVEL_METHOD_NAMES.cancel_request {
                    match CancelRequestNotification::deserialize(params) {
                        Ok(cancelled) => {
                            self.withdraw(|_, request| request.rpc_id == cancelled.request_id);
                        }
                        Err(_) => self.unrecognized(Some(method), raw),
                    }
                } else if ![
                    CLIENT_METHOD_NAMES.auth_status_update,
                    CLIENT_METHOD_NAMES.elicitation_complete,
                    // claude-agent-acp sends this extension notification alongside auth/status_update.
                    "_auth/status_update",
                ]
                .contains(&method.as_str())
                {
                    self.unrecognized(Some(method), raw);
                }
            }
            Incoming::Unrecognized(raw) => self.unrecognized(None, raw),
        }
    }

    fn ask_permission(&mut self, id: RpcId, params: &Value, raw: Value) {
        let cancelled = || Ok(requests::permission_answer(None));
        let Ok(permission) = self.protocol.permission(params) else {
            self.answer(id, cancelled());
            let method = CLIENT_METHOD_NAMES.session_request_permission;
            return self.unrecognized(Some(method.to_owned()), raw);
        };
        if self.is_foreign(&permission.session_id) {
            return self.answer(id, Err(Error::invalid_params()));
        }
        if self.phase != Phase::Ready {
            self.answer(id, cancelled());
            let text = format!(
                "{} asked for permission before its session was open, so it was refused.",
                self.name()
            );
            return self.notice(NoticeLevel::Warning, text);
        }
        let Some(scope) = self.scope_of(&permission.session_id) else {
            return self.answer(id, Err(Error::invalid_params()));
        };
        if self.is_cancelled {
            return self.answer(id, cancelled());
        }
        self.begin_work(&scope);
        let mut call_title = None;
        let mut call_name = None;
        let (call_id, terminal_id, input) = match permission.subject {
            Subject::Call(patch) => {
                let call_id = patch.id.clone();
                let patch_name = patch.name.clone();
                let told = (patch.title.clone(), patch.input.clone());
                self.transcribe_in(&scope, |transcript, events| {
                    transcript.tool_call(patch, events);
                    transcript.start_waiting(&call_id, events);
                });
                // One that is over isn't known any more.
                let known = self.describe_call(&scope, &call_id);
                let (name, title, input) = known
                    .map_or((patch_name.clone(), told.0, told.1), |call| {
                        (call.name.or(patch_name), Some(call.title), Some(call.input))
                    });
                call_name = name;
                call_title = title;
                (Some(call_id), None, input.unwrap_or_default())
            }
            Subject::Command {
                call_id,
                terminal_id,
                input,
            } => {
                self.start_waiting(&scope, call_id.as_ref());
                (call_id, terminal_id, input)
            }
            Subject::Other(input) => (None, None, input),
        };
        if self.should_auto_approve_mcp(call_name.as_deref(), &input)
            && let Some(option) = permission
                .options
                .iter()
                .find(|option| option.kind == ApprovalOptionKind::AllowOnce)
        {
            let answer = requests::permission_answer(Some(&option.id));
            self.answer(id, Ok(answer));
            return;
        }
        let title = permission.title.or(call_title);
        let request_id = self.next_request_id();
        let asked = EventKind::ApprovalRequested {
            request_id: request_id.clone(),
            call_id,
            title: title.unwrap_or_else(|| "Go on?".to_owned()),
            reason: permission.reason,
            input,
            options: permission.options,
        };
        self.open_request(
            request_id,
            id,
            scope,
            asked,
            PendingKind::Permission { terminal_id },
        );
    }

    fn ask_questions(&mut self, id: RpcId, params: &Value) {
        // It isn't this Thread's to decline.
        let session_id = params["sessionId"].as_str().map(NativeSessionId::new);
        if session_id.as_ref().is_some_and(|id| self.is_foreign(id)) {
            return self.answer(id, Err(Error::invalid_params()));
        }
        let form = if self.phase == Phase::Ready {
            requests::form(params, self.form_flavor())
                .map_err(|problem| format!("a form with {problem}"))
        } else {
            Err("a form before its session was open".to_owned())
        };
        let form = match form {
            Ok(form) => form,
            Err(form) => {
                self.answer(id, Ok(requests::form_declined()));
                // One from before the session has an id belongs to this Thread as a whole.
                let scope = session_id.and_then(|id| self.scope_of(&id));
                let scope = scope.unwrap_or_default();
                let text = format!("{} sent {form}, so Stead declined it.", self.name());
                let level = NoticeLevel::Warning;
                return self.emit_in(&scope, EventKind::Notice { level, text });
            }
        };
        let scope = match &form.session_id {
            None => None,
            Some(session_id) => match self.scope_of(session_id) {
                Some(scope) => scope,
                None => return self.answer(id, Err(Error::invalid_params())),
            },
        };
        if self.is_cancelled {
            let form = PendingKind::Form {
                fields: form.fields,
            };
            return self.answer(id, Ok(form.cancelled()));
        }
        self.begin_work(&scope);
        self.start_waiting(&scope, form.call_id.as_ref());
        let request_id = self.next_request_id();
        let asked = EventKind::QuestionAsked {
            request_id: request_id.clone(),
            call_id: form.call_id,
            questions: form.questions,
            blocking: true,
        };
        let fields = form.fields;
        self.open_request(request_id, id, scope, asked, PendingKind::Form { fields });
    }

    /// The id of a new request for the user. The agent numbers its own again in each process.
    fn next_request_id(&mut self) -> RequestId {
        self.requests_opened += 1;
        let process = self.process_id.as_deref().unwrap_or("acp");
        RequestId::new(format!("{process}-{}", self.requests_opened))
    }

    fn open_request(
        &mut self,
        id: RequestId,
        rpc_id: RpcId,
        scope: Scope,
        asked: EventKind,
        kind: PendingKind,
    ) {
        let asked = Event {
            scope,
            anchor: None,
            kind: asked,
        };
        self.requests.push(Pending {
            id,
            rpc_id,
            asked: asked.clone(),
            kind,
        });
        self.emit(asked);
    }

    /// Reports a call that waits for the user's answer, so that the request can refer to it.
    fn start_waiting(&mut self, scope: &Scope, call_id: Option<&ToolCallId>) {
        if let Some(call_id) = call_id {
            self.transcribe_in(scope, |transcript, events| {
                transcript.start_waiting(call_id, events);
            });
        }
    }

    fn describe_call(&mut self, scope: &Scope, call_id: &ToolCallId) -> Option<CallSummary> {
        let transcript = match scope {
            None => &self.transcript,
            Some(subagent) => self.subagents.transcript(subagent)?,
        };
        transcript.describe_call(call_id)
    }

    /// Cancels the open requests that `is_over` is true for.
    fn withdraw(&mut self, is_over: impl Fn(&Self, &Pending) -> bool) {
        for request in std::mem::take(&mut self.requests) {
            if is_over(self, &request) {
                self.answer(request.rpc_id, Ok(request.kind.cancelled()));
                let request_id = request.id;
                self.emit_in(
                    &request.asked.scope,
                    EventKind::RequestWithdrawn { request_id },
                );
            } else {
                self.requests.push(request);
            }
        }
    }

    /// Whether a request is about work that goes on beside that of the session that asks, which
    /// stopping the session leaves alone.
    fn is_for_background(&self, request: &Pending) -> bool {
        let (EventKind::ApprovalRequested { call_id, .. }
        | EventKind::QuestionAsked { call_id, .. }) = &request.asked.kind
        else {
            return false;
        };
        let call_id = call_id.as_ref();
        let terminal_id = match &request.kind {
            PendingKind::Permission { terminal_id } => terminal_id.as_deref(),
            PendingKind::Form { .. } => None,
        };
        match &request.asked.scope {
            None => {
                let background = self.background.as_ref();
                self.transcript
                    .is_in_background(call_id, terminal_id, background)
            }
            Some(subagent) => self
                .subagents
                .is_in_background(subagent, call_id, terminal_id),
        }
    }

    /// Cancels what a session that was stopped has asked the user.
    fn withdraw_from(&mut self, scope: &Scope) {
        self.withdraw(|adapter, request| {
            request.asked.scope == *scope && !adapter.is_for_background(request)
        });
    }

    /// Takes the open request that a command answers, if `is_expected` is true for it.
    fn take_request(
        &mut self,
        request_id: &RequestId,
        is_expected: impl Fn(&Pending) -> bool,
    ) -> Option<Pending> {
        let index = self
            .requests
            .iter()
            .position(|request| request.id == *request_id && is_expected(request));
        if index.is_none() {
            let text = format!("{} no longer waits for that answer.", self.name());
            self.notice(NoticeLevel::Info, text);
        }
        index.map(|index| self.requests.remove(index))
    }

    fn write_answer(&mut self, command_id: CommandId, id: RpcId, answer: Value) {
        let bytes = rpc::response(id, Ok(answer));
        self.outputs
            .push_back(AdapterOutput::write_for_command(command_id, bytes));
    }

    fn answer_approval(
        &mut self,
        command_id: CommandId,
        request_id: &RequestId,
        option_id: &OptionId,
    ) {
        let mut requests = self.requests.iter();
        let request = requests.find(|request| request.id == *request_id);
        if let Some(EventKind::ApprovalRequested { options, .. }) = request.map(|it| &it.asked.kind)
            && !options.iter().any(|option| option.id == *option_id)
        {
            let text = format!(
                "{} doesn't offer the answer \"{option_id}\" and still waits for one.",
                self.name()
            );
            return self.notice(NoticeLevel::Warning, text);
        }
        let is_permission =
            |request: &Pending| matches!(request.kind, PendingKind::Permission { .. });
        if let Some(request) = self.take_request(request_id, is_permission) {
            let answer = requests::permission_answer(Some(option_id));
            self.write_answer(command_id, request.rpc_id, answer);
        }
    }

    fn answer_questions(
        &mut self,
        command_id: CommandId,
        request_id: &RequestId,
        answers: &[QuestionAnswer],
    ) {
        match self.check_answers(request_id, answers) {
            Ok(()) | Err(AnswerError::NotOpen) => {}
            Err(error) => {
                let text = format!("{} still waits for an answer: {error}.", self.name());
                return self.notice(NoticeLevel::Warning, text);
            }
        }
        let Some(request) = self.take_request(request_id, is_form) else {
            return;
        };
        if let PendingKind::Form { fields } = &request.kind {
            let contents = requests::contents(fields, answers).unwrap_or_default();
            let answer = requests::form_accepted(contents);
            self.write_answer(command_id, request.rpc_id, answer);
        }
    }

    fn handle_response(&mut self, request: Request, result: Result<Value, Error>, raw: Value) {
        match request {
            Request::Initialize => {
                let agent = result
                    .map_err(|error| wire::error_text(&error))
                    .and_then(|answer| wire::agent(&answer));
                match agent {
                    Ok((protocol, agent)) => {
                        self.protocol = protocol;
                        self.agent = agent;
                        if self.flavor == Flavor::Agy && protocol != Protocol::V1 {
                            self.flavor = Flavor::Generic;
                            self.fell_back_from_agy = true;
                            let text = format!(
                                "{} negotiated ACP {protocol:?} instead of v1; falling back to \
                                 generic ACP behavior.",
                                self.name()
                            );
                            self.notice(NoticeLevel::Warning, text);
                        }
                        self.open_session();
                    }
                    // An older agent may answer an offer it doesn't understand with anything.
                    Err(_) if self.protocol == Protocol::V2 => {
                        self.protocol = Protocol::V1;
                        let is_generic = self.flavor == Flavor::Generic;
                        self.request(Protocol::V1.initialize(is_generic), Request::Initialize);
                    }
                    Err(error) => self.fail(format!("can't be driven: {error}")),
                }
            }
            Request::ReplayParent => match result {
                Ok(_) => self.fork_at_cursor(),
                Err(error) => {
                    self.fail(format!(
                        "can't read the session to fork: {}",
                        wire::error_text(&error)
                    ));
                }
            },
            Request::OpenSession {
                with_mcp,
                fork_cursor,
            } => match result {
                Ok(answer) => self.start_session(&answer, raw),
                Err(error) if with_mcp && self.mcp_server.is_some() => {
                    let server = self.mcp_server.take().expect("checked above").name;
                    let reason = format!(
                        "{} rejected MCP server \"{server}\": {}",
                        self.name(),
                        wire::error_text(&error)
                    );
                    self.pending_mcp_rejection = Some((server, reason));
                    if self.fork.is_some() {
                        self.open_fork_with(fork_cursor.as_deref(), None);
                    } else {
                        self.open_regular(None);
                    }
                }
                Err(error) => {
                    self.pending_mcp_rejection = None;
                    self.fail(format!(
                        "can't open the session: {}",
                        wire::error_text(&error)
                    ));
                }
            },
            Request::Prompt { command_id } => self.handle_prompt_answer(&command_id, result, raw),
            Request::Configure { change } => self.handle_config_answer(change, result, raw),
            Request::SetOption { option } => self.handle_option_answer(option, result, raw),
            Request::Rename => match result.map(|answer| wire::renamed(&answer)) {
                Ok(Ok(title)) => self.report_title(Some(title)),
                Ok(Err(_)) => self.unrecognized(None, raw),
                Err(error) => self.refused("rename the session", &error),
            },
            Request::Rewind => {
                if let Err(error) = result {
                    self.rewind_failed = true;
                    self.refused("rewind the session", &error);
                }
            }
        }
    }

    /// Reports that the agent refused to do something for a command.
    fn refused(&mut self, what: &str, error: &Error) {
        let error = wire::error_text(error);
        let text = format!("{} didn't {what}: {error}", self.name());
        self.notice(NoticeLevel::Error, text);
    }

    fn handle_config_answer(
        &mut self,
        change: ConfigChange,
        result: Result<Value, Error>,
        raw: Value,
    ) {
        let is_option = change.option_id.is_some();
        let setting = change.setting;
        self.config.answered(change, result.is_ok());
        if setting != Setting::Mode {
            self.options.model_answered(setting);
        }
        match result {
            Ok(answer) if is_option => match self.protocol.options(&answer) {
                Ok(options) => self.take_config(options, false),
                Err(_) => self.unrecognized(None, raw),
            },
            Ok(_) => {}
            Err(error) => self.refused(&format!("change its {}", setting.name()), &error),
        }
        self.report_config();
    }

    fn handle_option_answer(&mut self, option: String, result: Result<Value, Error>, raw: Value) {
        let is_refused = result.is_err();
        match result {
            Ok(answer) => match self.protocol.options(&answer) {
                Ok(options) => self.take_config(options, false),
                Err(_) => self.unrecognized(None, raw),
            },
            Err(error) => {
                self.refused(&format!("change the option `{option}`"), &error);
                let option = option.clone();
                self.emit(Event::new(EventKind::ModelOptionRefused { option }));
            }
        }
        self.options.answered(is_refused);
        let report = self.options.answer_report(&option);
        self.emit_options(report);
        self.report_config();
    }

    /// Takes a full list of config options, which replaces the last.
    fn take_config(&mut self, options: ConfigOptions, is_initial_new: bool) {
        self.config.take_options(options.settings, is_initial_new);
        self.options.take(options.model_options);
        for raw in self.options.newly_hidden(options.hidden) {
            self.unrecognized(Some("session/config_option".to_owned()), raw);
        }
    }

    fn emit_options(&mut self, options: Vec<ReportedModelOption>) {
        // Steady judges what it can set back by what the session supports, so that is said first.
        self.report_capabilities();
        self.emit(Event::new(EventKind::ModelOptionsChanged { options }));
    }

    /// Sends the change of a model option whose turn it is. One for an option that the model
    /// doesn't offer is answered here.
    fn send_next_option(&mut self) {
        let Some(session_id) = self.session_id.clone() else {
            return;
        };
        let mut answered_here = false;
        while self.phase == Phase::Ready
            && let Some((change, value)) = self.options.next_change()
        {
            let OptionChange {
                command_id, option, ..
            } = change;
            match value {
                Some(value) => {
                    let message = self.protocol.set_option(&session_id, &option, &value);
                    self.request_for(command_id, message, Request::SetOption { option });
                }
                None => {
                    let report = self.options.answer_report(&option);
                    self.emit_options(report);
                    answered_here = true;
                }
            }
        }
        // What waited for the change can be told now.
        if answered_here {
            self.report_config();
        }
    }

    /// Whether the agent is driven by the rules of generic ACP alone, and was from the start.
    fn is_generic(&self) -> bool {
        self.flavor == Flavor::Generic && !self.fell_back_from_agy
    }

    /// Whether a message has to wait for the model or its options to be settled.
    fn holds_for_settings(&self) -> bool {
        self.options.holds_messages(self.is_generic())
    }

    /// Whether this adapter emits `EventKind::ModelsChanged` from live sessions.
    ///
    /// Generic ACP agents supply their model list only through open sessions; `agy` uses
    /// `agy models` (`ProbeKind::Models`) instead.
    fn reports_models(&self) -> bool {
        self.is_generic()
    }

    /// Reports what is set now, if that changed, or if a command is owed an answer. If plan mode
    /// is over, this also sets the access level that was chosen meanwhile, and it sends the change
    /// of a model option whose turn it is.
    fn report_config(&mut self) {
        let overdue = self.config.overdue_access();
        let reports_options = self.options.is_reporting();
        let answered = self.options.take_answered();
        // While a command is unanswered, its answer says what is set.
        let holds_model = reports_options
            && (!answered.is_empty()
                || self.options.awaits_model_or_effort()
                || self.options.awaits_option());
        let before = self.config.reported_model().map(str::to_owned);
        for change in self.config.changes(self.reports_models(), holds_model) {
            self.emit(Event::new(change));
        }
        if reports_options {
            let is_switch = before.is_some() && self.config.reported_model() != before.as_deref();
            if is_switch {
                self.options.model_switched();
            }
            for setting in answered {
                let before = self.config.reported_model().map(str::to_owned);
                let change = self.config.model_changed();
                self.emit(Event::new(change));
                // Steady forgets which speeds it gave up on once it is told of another model, and
                // asks again with the next report. No report follows an effort that changes no
                // option, so nothing would have it ask.
                if self.config.reported_model() != before.as_deref()
                    && (setting == Setting::Model || self.options.has_unreported_change())
                {
                    self.options.model_switched();
                }
                if setting == Setting::Model {
                    let report = self.options.report();
                    self.emit_options(report);
                }
            }
            if is_switch || !self.options.has_reported() {
                let report = self.options.report();
                self.emit_options(report);
            } else if let Some(report) = self.options.unsolicited_report() {
                self.emit_options(report);
            }
        }
        if let Some(model) = self.config.model() {
            self.meter.model = Some(model.to_owned());
        }
        if let Some((change, session_id)) = overdue.zip(self.session_id.clone()) {
            let message = self.protocol.configure(&session_id, &change);
            self.request(message, Request::Configure { change });
        }
        self.report_capabilities();
        self.send_next_option();
    }

    fn report_title(&mut self, title: Option<String>) {
        if self.title != title {
            self.title.clone_from(&title);
            if let Some(title) = title.filter(|title| !title.is_empty()) {
                self.emit(Event::new(EventKind::TitleChanged { title }));
            }
        }
    }

    fn report_commands(&mut self, commands: Vec<HarnessCommand>) {
        if self.commands != commands {
            self.commands.clone_from(&commands);
            self.emit(Event::new(EventKind::CommandsChanged { commands }));
        }
    }

    /// Reports what goes on beside the agent's own work, if that changed.
    fn report_background(&mut self, background: Option<Background>) {
        if self.background == background {
            return;
        }
        self.background = background;
        let report = match &self.background {
            None => BackgroundWorkReport::NotReported,
            Some(Background(work)) => BackgroundWorkReport::Reported {
                entries: (0..work.len())
                    .map(|index| self.describe_work(work, index))
                    .collect(),
            },
        };
        self.emit(Event::new(EventKind::BackgroundWorkChanged { report }));
    }

    fn describe_work(&self, all: &[Work], index: usize) -> BackgroundWork {
        let (id, kind, description) = match &all[index] {
            Work::Call { id } => {
                let call = self.transcript.describe_call(id);
                let kind = match &call {
                    Some(call) if call.kind == ToolKind::Command => BackgroundWorkKind::Command,
                    _ => BackgroundWorkKind::Other,
                };
                let title = call.map_or_else(|| "Tool call".to_owned(), |call| call.title);
                (id.to_string(), kind, title)
            }
            Work::Terminal { id } => {
                let title = self.transcript.describe_terminal(id);
                let title = title.unwrap_or_else(|| "Terminal".to_owned());
                (id.clone(), BackgroundWorkKind::Command, title)
            }
            Work::Subagent { id } => {
                let description = self.subagents.describe(id);
                (id.to_string(), BackgroundWorkKind::Subagent, description)
            }
            // Nothing says what identifies it, so it is counted among its like.
            Work::Other { wire_type } => {
                let like = all[..index].iter().filter(|work| **work == all[index]);
                let id = format!("{wire_type}-{}", like.count() + 1);
                (id, BackgroundWorkKind::Other, wire_type.clone())
            }
        };
        BackgroundWork {
            id: BackgroundWorkId::new(id),
            kind,
            description,
            started_at: None,
        }
    }

    /// Whether this permission request is for one of Stead's pre-approved MCP tools, on a flavor
    /// that can reliably identify both server and tool name (`Flavor::Agy`).
    fn should_auto_approve_mcp(&self, call_name: Option<&str>, input: &Value) -> bool {
        if self.flavor != Flavor::Agy
            || self.mcp_rejected_reported
            || self.pending_mcp_rejection.is_some()
        {
            return false;
        }
        let Some(mcp) = &self.mcp_server else {
            return false;
        };
        let Some(call_name) = call_name else {
            return false;
        };
        let tool_name = if call_name == "call_mcp_tool" {
            let server = input.get("ServerName").and_then(Value::as_str);
            if server != Some(mcp.name.as_str()) {
                return false;
            }
            input.get("ToolName").and_then(Value::as_str)
        } else {
            let prefix = format!("mcp_{}_", mcp.name);
            call_name.strip_prefix(&prefix)
        };
        let Some(tool_name) = tool_name else {
            return false;
        };
        mcp.pre_approved_tools
            .iter()
            .any(|allowed| allowed == tool_name)
    }

    /// Selects the stdio MCP server to include on session open, recording a rejection notice if
    /// the agent did not advertise stdio MCP support (ACP v2).
    fn mcp_for_open(&mut self) -> Option<McpServerSpec> {
        let spec = self.mcp_server.as_ref()?;
        if !self.agent.supports_stdio_mcp {
            let server = self.mcp_server.take().expect("checked above").name;
            let reason = format!(
                "{} does not advertise stdio MCP server support",
                self.name()
            );
            self.pending_mcp_rejection = Some((server, reason));
            return None;
        }
        Some(spec.clone())
    }

    /// Native system-prompt append instructions to include on session open, when enabled and
    /// advertised by the agent.
    fn open_instructions(&self) -> Option<OpenInstructions<'_>> {
        let text = self
            .instructions
            .as_deref()
            .filter(|text| !text.is_empty())?;
        match self.flavor {
            Flavor::Agy if self.agent.takes_agy_instructions => Some(OpenInstructions::Agy(text)),
            Flavor::Generic if self.agent.takes_instructions => Some(OpenInstructions::Acp(text)),
            _ => None,
        }
    }

    fn open_session(&mut self) {
        if let Some(fork) = &self.fork {
            if !self.agent.forks {
                return self.fail("can't fork a session".to_owned());
            }
            if fork.at.is_none() {
                return self.open_fork(None);
            }
            // In v1 the ids of messages change whenever a session is loaded.
            if self.protocol == Protocol::V1 {
                return self.fail("can only fork a session as a whole".to_owned());
            }
            let replay = self
                .protocol
                .open(&self.cwd, &Setup::Replayed(&fork.parent), None, None);
            self.phase = Phase::FindingForkPoint;
            self.cursors = Cursors::of_a_replay();
            return self.request(replay, Request::ReplayParent);
        }
        let mcp = self.mcp_for_open();
        self.open_regular(mcp.as_ref());
    }

    fn open_regular(&mut self, mcp: Option<&McpServerSpec>) {
        let setup = match (&self.session_id, self.agent.reopens) {
            (None, _) => Setup::New,
            (Some(id), Some(reopen)) => Setup::Existing(id, reopen),
            (Some(_), None) => return self.fail("can't resume a session".to_owned()),
        };
        let replays = matches!(setup, Setup::Existing(_, Reopen::Load));
        let open = self
            .protocol
            .open(&self.cwd, &setup, mcp, self.open_instructions());
        self.phase = Phase::Opening { replays };
        self.request(
            open,
            Request::OpenSession {
                with_mcp: mcp.is_some(),
                fork_cursor: None,
            },
        );
    }

    fn fork_at_cursor(&mut self) {
        let at = self.fork.as_ref().and_then(|fork| fork.at.as_ref());
        let cursor = at.and_then(|at| self.cursors.fork_after(&at.value));
        match cursor.map(str::to_owned) {
            Some(cursor) => self.open_fork(Some(&cursor)),
            None => self.fail("can't fork the session after that message".to_owned()),
        }
    }

    fn open_fork(&mut self, cursor: Option<&str>) {
        let mcp = self.mcp_for_open();
        self.open_fork_with(cursor, mcp.as_ref());
    }

    fn open_fork_with(&mut self, cursor: Option<&str>, mcp: Option<&McpServerSpec>) {
        if let Some(fork) = &self.fork {
            let setup = Setup::Fork(&fork.parent, cursor);
            let open = self
                .protocol
                .open(&self.cwd, &setup, mcp, self.open_instructions());
            // The new session has cursors of its own.
            self.cursors = Cursors::default();
            self.phase = Phase::Opening { replays: false };
            self.request(
                open,
                Request::OpenSession {
                    with_mcp: mcp.is_some(),
                    fork_cursor: cursor.map(str::to_owned),
                },
            );
        }
    }

    fn start_session(&mut self, answer: &Value, raw: Value) {
        let opened = match self.protocol.opened(answer) {
            Ok(opened) => opened,
            Err(error) => {
                self.unrecognized(None, raw);
                return self.fail(format!("can't open the session: {error}"));
            }
        };
        let is_new_session = self.session_id.is_none() && self.fork.is_none();
        let new_id = opened.session_id.as_deref().map(NativeSessionId::new);
        let Some(session_id) = self.session_id.clone().or(new_id) else {
            self.unrecognized(None, raw);
            return self.fail("didn't name the session it opened".to_owned());
        };
        self.session_id = Some(session_id.clone());
        for params in std::mem::take(&mut self.early) {
            self.take_early(params, &opened, is_new_session);
        }
        if !opened.options.is_empty() {
            self.take_config(opened.options, is_new_session);
        }
        if let Some((mode, modes)) = opened.modes {
            self.config.take_modes(mode, modes);
        }
        if let Some((model, available)) = opened.models {
            self.config.take_models(model, available, is_new_session);
        }
        self.phase = Phase::Ready;
        self.report_capabilities();
        if let Some((server, reason)) = self.pending_mcp_rejection.take()
            && !self.mcp_rejected_reported
        {
            self.mcp_rejected_reported = true;
            self.emit(Event::new(EventKind::McpServerRejected { server, reason }));
        }
        if let Some(fork) = &self.fork {
            let from = fork.parent.clone();
            // It holds the parent's Turns already.
            self.session_saved = true;
            self.emit(Event::new(EventKind::SessionSwitched {
                from,
                to: session_id,
                cause: SwitchCause::Fork,
            }));
        }
        self.report_config();
        self.report_commands(opened.commands);
        for params in std::mem::take(&mut self.early) {
            self.handle_session_update(params);
        }
        if let Some(level) = self.first_access.take() {
            self.start_with_access(level);
        }
        for command in std::mem::take(&mut self.waiting) {
            self.take_in_turn(command);
        }
    }

    /// Takes an update from before the answer that opened the session. What the answer says is
    /// newer, so such an update only counts for what the answer leaves out. Any that isn't about
    /// how the session is set up is kept for when that is done.
    fn take_early(&mut self, params: Value, opened: &Opened, is_new_session: bool) {
        let update = self.protocol.session_update(&params).ok();
        let own = update.filter(|update| self.session_id.as_ref() == Some(&update.session_id));
        match own.map(|own| own.update) {
            Some(Update::Options(options)) => self.take_config(options, is_new_session),
            Some(Update::Mode(_)) => {}
            Some(Update::Commands(_)) if !opened.commands.is_empty() => {}
            _ => self.early.push(params),
        }
    }

    /// Sets the access level the session is to start with. An agent without a mode for full
    /// access just asks more than it has to, but one that can't be held to a stricter level may
    /// do more than the user allowed.
    fn start_with_access(&mut self, level: AccessLevel) {
        match self.config.start_with(level) {
            Action::Send(change) => {
                if let Some(session_id) = &self.session_id {
                    let message = self.protocol.configure(session_id, &change);
                    self.request(message, Request::Configure { change });
                }
            }
            Action::Unsupported if level != AccessLevel::FullAccess => {
                let text = format!(
                    "{} has no mode for this Thread's access level, so it asks for approvals \
                     as its own settings say.",
                    self.name()
                );
                self.notice(NoticeLevel::Warning, text);
            }
            Action::Done | Action::Unsupported => {}
        }
    }

    /// Reports the session with what it supports, unless nothing changed since the last time.
    fn report_capabilities(&mut self) {
        let capabilities = self.live_capabilities();
        let Some(session_id) = self.session_id.clone() else {
            return;
        };
        if self.phase == Phase::Ready && self.capabilities != capabilities {
            self.capabilities = capabilities.clone();
            self.emit(Event::new(EventKind::SessionStarted {
                session_id,
                harness_version: self.agent.version.clone(),
                capabilities,
            }));
        }
    }

    fn live_capabilities(&self) -> Capabilities {
        let mut live = self.flavor_capabilities();
        if self.fell_back_from_agy {
            live = Self::agy_static_capabilities().narrow(&live);
        }
        let takes = self.agent.takes;
        let config = &self.config;
        let takes_instructions = match self.flavor {
            Flavor::Generic => self.agent.takes_instructions,
            Flavor::Agy => self.agent.takes_agy_instructions,
        };
        let optional = [
            (Capability::Resume, self.agent.reopens.is_some()),
            (
                Capability::NativeAttachments,
                takes.image || takes.audio || takes.embedded_context,
            ),
            (Capability::Fork, self.agent.forks),
            (Capability::Rename, self.agent.renames),
            (Capability::SystemPrompt, takes_instructions),
            (Capability::Rewind, self.cursors.can_rewind()),
            (Capability::StopSubagent, self.subagents.can_cancel_any()),
            (Capability::PlanMode, config.has_plan_mode()),
            (Capability::SetModel, config.has_model()),
            (Capability::SetEffort, config.has_effort()),
            (Capability::SetModelOption, self.options.is_offered()),
        ];
        let access = AccessLevel::ALL.map(|level| (level.capability(), config.has_access(level)));
        for (capability, is_offered) in optional.into_iter().chain(access) {
            if !is_offered {
                live.remove(capability);
            }
        }
        live
    }

    /// Gives the process up, because `error` keeps it from having a session.
    fn fail(&mut self, error: String) {
        let error = format!("{} {error}", self.name());
        self.notice(NoticeLevel::Error, error.clone());
        let is_unopened_fork = self.fork.is_some() && self.phase != Phase::Ready;
        self.phase = Phase::Failed {
            error: error.clone(),
        };
        // A native Fork that couldn't open leaves waiting prompts held so Steady can retry them
        // on a Handoff session rather than settling them as failed Turns.
        if !is_unopened_fork {
            for command in std::mem::take(&mut self.waiting) {
                self.handle_command(command);
            }
        }
        self.outputs
            .push_back(AdapterOutput::request_exit(error, false));
    }

    /// Whether a message has to wait until a v1 agent has answered the prompt it has, or until an
    /// in-flight `session/rewind` settles.
    ///
    /// Some agents, such as Gemini CLI, drop that prompt when another comes. agy takes the other
    /// into the running Turn, but not once the user has interrupted that Turn: it could answer both
    /// as cancelled.
    fn holds_messages(&self) -> bool {
        let rewinding = self.rewind_failed
            || self
                .connection
                .is_waiting_for(|request| matches!(request, Request::Rewind));
        let can_add = self.flavor == Flavor::Agy && !self.interrupted;
        rewinding
            || (self.protocol == Protocol::V1 && self.owes_answer() && !can_add)
            || self.holds_for_settings()
    }

    /// Whether the agent has a prompt that it hasn't answered. A Turn that agy started by itself
    /// has none.
    fn owes_answer(&self) -> bool {
        !self.open_prompts.is_empty() || !self.in_flight.is_empty()
    }

    /// Sends the messages that waited, as far as the agent can take them now.
    fn release_waiting(&mut self) {
        while self.phase == Phase::Ready
            && !self.holds_messages()
            && let Some(command) = self.waiting.pop_front()
        {
            self.take_command(command);
        }
    }

    /// Takes a command that has had no turn yet. A message goes behind those that wait.
    fn take_in_turn(&mut self, command: Command) {
        if is_message(&command) && self.waiting.iter().any(is_message) {
            return self.waiting.push_back(command);
        }
        self.take_command(command);
    }

    /// Gives up the messages that wait for the model or its options, which the agent never had,
    /// because the user stopped what they were to start.
    fn drop_messages_held_for_settings(&mut self) {
        if !self.holds_for_settings() || self.turn_active || self.owes_answer() {
            return;
        }
        for command in std::mem::take(&mut self.waiting) {
            match command.body {
                CommandBody::Prompt { content } | CommandBody::Steer { content } => {
                    let prompt = Prompt {
                        command_id: command.id,
                        content,
                        starts_turn: true,
                    };
                    self.settle_untaken(prompt, TurnOutcome::Interrupted);
                }
                body => self.waiting.push_back(Command::new(command.id, body)),
            }
        }
    }

    /// Carries out a command, or keeps it until it can.
    fn take_command(&mut self, command: Command) {
        // Before the session opens too, or the message would go out ahead of its withdrawal.
        if let CommandBody::WithdrawSteer { steer } = &command.body
            && self.withdraw_held(steer)
        {
            return;
        }
        let session_id = match (&self.phase, self.session_id.clone()) {
            (Phase::Ready, Some(session_id)) => session_id,
            (Phase::Failed { error }, _) => {
                // The user knows already that there is no session.
                if let CommandBody::Prompt { content } = command.body {
                    let error = error.clone();
                    let prompt = Prompt {
                        command_id: command.id,
                        content,
                        starts_turn: true,
                    };
                    self.settle_untaken(prompt, TurnOutcome::Failed { error });
                }
                return;
            }
            _ => return self.waiting.push_back(command),
        };
        if is_message(&command) && self.holds_messages() {
            return self.waiting.push_back(command);
        }
        let command_id = command.id;
        match command.body {
            CommandBody::Prompt { content } => self.prompt(command_id, content),
            CommandBody::Steer { content } if self.flavor == Flavor::Agy => {
                self.prompt(command_id, content);
            }
            // It leaves the messages that still wait: the agent has never had them, so they are no
            // part of what is interrupted. Those held for the model or its options are the
            // exception, as they would go out once these are set.
            CommandBody::Interrupt => {
                self.drop_messages_held_for_settings();
                self.interrupted = self.turn_active || !self.in_flight.is_empty();
                self.cancel(command_id, &session_id);
                self.withdraw_from(&None);
                self.is_cancelled |= self.flavor == Flavor::Agy && self.interrupted;
                self.end_interrupted_harness_turn();
            }
            CommandBody::AnswerApproval {
                request_id,
                option_id,
                ..
            } => self.answer_approval(command_id, &request_id, &option_id),
            CommandBody::AnswerQuestion {
                request_id,
                answers,
            } => self.answer_questions(command_id, &request_id, &answers),
            CommandBody::DismissQuestion { request_id } => {
                if let Some(request) = self.take_request(&request_id, is_form) {
                    self.write_answer(command_id, request.rpc_id, requests::form_declined());
                }
            }
            CommandBody::SetAccessLevel { level } => {
                let action = self.config.set_access(level);
                self.configure(command_id, &session_id, action, "that access level");
            }
            CommandBody::SetPlanMode { enabled } => {
                let action = self.config.set_plan_mode(enabled);
                self.configure(command_id, &session_id, action, "a plan mode");
            }
            CommandBody::SetModel { model } => {
                let value = (Setting::Model, model);
                self.set_model_or_effort(command_id, &session_id, value, "a choice of models");
            }
            CommandBody::SetEffort { effort } => {
                let value = (Setting::Effort, effort);
                self.set_model_or_effort(command_id, &session_id, value, "a choice of effort");
            }
            CommandBody::SetModelOption { option, value } => {
                self.options.queue(OptionChange {
                    command_id,
                    option,
                    value,
                });
                self.send_next_option();
            }
            CommandBody::Rename { title } if self.agent.renames => {
                let message = wire::rename(&session_id, &title);
                self.request_for(command_id, message, Request::Rename);
            }
            CommandBody::RewindTo { anchor } => {
                let is_ours = anchor.kind == AnchorKind::AcpMessageId;
                let cursor = self.cursors.rewind_after(&anchor.value).filter(|_| is_ours);
                match cursor.map(|cursor| wire::rewind(&session_id, cursor)) {
                    Some(message) => self.request_for(command_id, message, Request::Rewind),
                    None => {
                        self.rewind_failed = true;
                        self.unsupported("a way to rewind to that point");
                    }
                }
            }
            CommandBody::StopSubagent { subagent } => {
                if !self.subagents.is_running(&subagent) {
                    let text = "That Subagent isn't running.".to_owned();
                    self.notice(NoticeLevel::Info, text);
                } else if self.subagents.can_cancel(&subagent) {
                    self.cancel(command_id, &NativeSessionId::new(subagent.as_str()));
                    self.withdraw_from(&Some(subagent));
                } else {
                    self.unsupported("a way to stop that Subagent");
                }
            }
            CommandBody::Rename { .. } => self.unsupported("a way to rename a session"),
            CommandBody::Steer { .. }
            | CommandBody::WithdrawSteer { .. }
            | CommandBody::Compact { .. }
            | CommandBody::FreshSession
            | CommandBody::BackgroundSubagent { .. }
            | CommandBody::StopBackgroundWork { .. }
            | CommandBody::SteerSubagent { .. } => {
                let text = format!("Stead can't do that with {} yet.", self.name());
                self.notice(NoticeLevel::Warning, text);
            }
        }
    }

    /// Ends the Turn that agy started by itself if the user has interrupted it and no prompt is
    /// open whose answer would end it. agy doesn't always report that end.
    fn end_interrupted_harness_turn(&mut self) {
        if self.harness_turn_active && self.interrupted && !self.owes_answer() {
            self.finish_turn(Ending::unspecified(TurnOutcome::Interrupted, None));
        }
    }

    /// Answers the withdrawal of a message that the adapter still holds, which it can give back
    /// although the agent can't, or of one that it has sent meanwhile. Returns whether the message
    /// is either.
    fn withdraw_held(&mut self, steer: &CommandId) -> bool {
        let held = self.waiting.iter().position(|command| command.id == *steer);
        let outcome = match held {
            Some(index) => {
                self.waiting.remove(index);
                WithdrawalOutcome::Withdrawn
            }
            None if self.open_prompts.contains(steer) => WithdrawalOutcome::AlreadyRead,
            None => return false,
        };
        let steer = steer.clone();
        self.emit(Event::new(EventKind::SteerWithdrawalFinished {
            steer,
            outcome,
        }));
        true
    }

    /// Stops the work of the session or of a Subagent's.
    fn cancel(&mut self, command_id: CommandId, session_id: &NativeSessionId) {
        let cancel = self.protocol.cancel(session_id);
        let bytes = rpc::notification(cancel.method, &cancel.params);
        self.outputs
            .push_back(AdapterOutput::write_for_command(command_id, bytes));
    }

    /// Carries out a command that changes a setting, which the agent may not have.
    fn configure(
        &mut self,
        command_id: CommandId,
        session_id: &NativeSessionId,
        action: Action,
        setting: &str,
    ) {
        match action {
            Action::Send(change) => {
                let message = self.protocol.configure(session_id, &change);
                self.request_for(command_id, message, Request::Configure { change });
            }
            Action::Done => self.report_config(),
            Action::Unsupported => {
                self.unsupported(setting);
                self.report_config();
            }
        }
    }

    /// Carries out a change of the model or effort, which is answered here if the agent offers
    /// none.
    fn set_model_or_effort(
        &mut self,
        command_id: CommandId,
        session_id: &NativeSessionId,
        (setting, value): (Setting, String),
        what: &str,
    ) {
        let action = self.config.set(setting, value);
        if matches!(action, Action::Unsupported) {
            self.options.model_answered(setting);
        }
        self.configure(command_id, session_id, action, what);
    }

    fn unsupported(&mut self, what: &str) {
        let text = format!("{} doesn't offer {what}.", self.name());
        self.notice(NoticeLevel::Warning, text);
    }

    /// Appends `<stead_instructions>…</stead_instructions>` as a separate trailing block when this
    /// ACP agent lacks native system-prompt support, the instructions are enabled and not yet
    /// delivered with the same fingerprint, and the prompt does not start with a slash command.
    fn prepare_prompt_content<'a>(
        &self,
        content: &'a [ContentBlock],
    ) -> (Cow<'a, [ContentBlock]>, Option<String>) {
        if self.open_instructions().is_some() {
            return (Cow::Borrowed(content), None);
        }
        let Some(text) = self.instructions.as_deref().filter(|text| !text.is_empty()) else {
            return (Cow::Borrowed(content), None);
        };
        if instructions::is_slash_command(content) {
            return (Cow::Borrowed(content), None);
        }
        let fingerprint = instructions::fingerprint(Some(text));
        if !self.prompt_instructions.needs_delivery(&fingerprint) {
            return (Cow::Borrowed(content), None);
        }
        let mut wire = Vec::with_capacity(content.len() + 1);
        wire.extend_from_slice(content);
        wire.push(ContentBlock::text(instructions::wrap_prompt_block(text)));
        (Cow::Owned(wire), Some(fingerprint))
    }

    fn confirm_prompt_instructions(&mut self, command_id: &CommandId, message_id: Option<&str>) {
        let Some(fingerprint) = self.prompt_instructions.confirm(command_id, message_id) else {
            return;
        };
        let mut event = Event::new(EventKind::PromptInstructionsDelivered {
            command_id: command_id.clone(),
            fingerprint,
        });
        if let Some(id) = message_id {
            event = event.with_anchor(Anchor::acp_message_id(id));
        }
        self.emit(event);
    }

    fn rollback_prompt_instructions(&mut self, command_id: &CommandId) {
        self.prompt_instructions.rollback(command_id);
    }

    fn settle_unreported_prompt(&mut self, prompt: Prompt, outcome: &TurnOutcome) {
        if *outcome == TurnOutcome::Completed {
            self.confirm_prompt_instructions(&prompt.command_id, None);
        } else {
            self.rollback_prompt_instructions(&prompt.command_id);
        }
        self.report_prompt(prompt, None);
    }

    /// Sends a user message.
    fn prompt(&mut self, command_id: CommandId, content: Vec<ContentBlock>) {
        let Some(session_id) = &self.session_id else {
            return;
        };
        let allowed = self.agent.takes;
        let (wire_content, pending_fp) = self.prepare_prompt_content(&content);
        let message = self
            .protocol
            .prompt(session_id, &command_id, &wire_content, allowed);
        let prompt = Prompt {
            command_id: command_id.clone(),
            content,
            starts_turn: !self.turn_active,
        };
        match message {
            Ok(message) => {
                self.is_cancelled = false;
                if !self.turn_active {
                    self.meter.sent(self.options.speed());
                }
                if let Some(fingerprint) = pending_fp {
                    self.prompt_instructions
                        .mark_in_flight(command_id.clone(), fingerprint);
                }
                self.in_flight.push(prompt);
                self.open_prompts.push(command_id.clone());
                let request = Request::Prompt {
                    command_id: command_id.clone(),
                };
                self.request_for(command_id, message, request);
            }
            Err(error) => {
                let error = format!("The message wasn't sent: {error}");
                self.settle_untaken(prompt, TurnOutcome::Failed { error });
            }
        }
    }

    /// Settles a message the agent didn't take. It is reported nonetheless, so that Steady
    /// doesn't wait for it, and gets a Turn of its own unless one is running.
    ///
    /// The agent knows nothing of that Turn, so it has no usage and leaves what goes on in the
    /// background alone.
    fn settle_untaken(&mut self, prompt: Prompt, outcome: TurnOutcome) {
        if self.turn_active {
            self.report_prompt(prompt, None);
            if let TurnOutcome::Failed { error } = outcome {
                self.notice(NoticeLevel::Error, error);
            }
            return;
        }
        self.meter.sent(None);
        self.transcribe(Transcript::close_text);
        self.emit(Event::new(EventKind::TurnStarted {
            cause: TurnCause::Message,
        }));
        self.report_prompt(prompt, None);
        self.emit(Event::new(EventKind::TurnFinished { outcome }));
        // An interrupt still counts for the other prompts it was meant for.
        self.interrupted &= !self.in_flight.is_empty();
    }

    /// Reports a message Steady sent, with its id in the Harness session if it has one.
    fn report_prompt(&mut self, prompt: Prompt, message_id: Option<&str>) {
        self.emit(Event {
            scope: None,
            anchor: message_id.map(Anchor::acp_message_id),
            kind: EventKind::UserMessage {
                command_id: Some(prompt.command_id),
                content: prompt.content,
            },
        });
    }

    fn handle_prompt_answer(
        &mut self,
        command_id: &CommandId,
        result: Result<Value, Error>,
        raw: Value,
    ) {
        // In v1 the Turn's first activity may have reported it already.
        let unreported = self
            .in_flight
            .iter()
            .position(|prompt| prompt.command_id == *command_id)
            .map(|index| self.in_flight.remove(index));
        if let Some(index) = self.open_prompts.iter().position(|id| id == command_id) {
            self.open_prompts.remove(index);
        }
        let answer = match result {
            Ok(answer) => self
                .protocol
                .prompt_answer(&answer)
                .unwrap_or_else(|error| {
                    self.unrecognized(None, raw);
                    PromptAnswer::Refused(TurnOutcome::Failed {
                        error: format!("The Harness's answer makes no sense: {error}"),
                    })
                }),
            Err(error) => PromptAnswer::Refused(self.refusal(&error)),
        };
        let keep_turn_open = self.flavor == Flavor::Agy && !self.open_prompts.is_empty();
        match (answer, self.protocol) {
            (PromptAnswer::Accepted { message_id }, _) => {
                self.unmatched.retain(|message| message.id != message_id);
                self.cursors
                    .name_prompt(command_id.as_str(), Some(message_id.clone()));
                self.report_capabilities();
                self.confirm_prompt_instructions(command_id, Some(&message_id));
                if let Some(prompt) = unreported {
                    self.report_prompt(prompt, Some(&message_id));
                }
                self.reported.insert(message_id);
            }
            (PromptAnswer::TurnFinished { outcome, usage }, _) => {
                if keep_turn_open {
                    // On agy, sending a steer makes agy answer the first `session/prompt` with
                    // `end_turn` immediately while its running command continues.
                    if !self.turn_active {
                        self.start_turn();
                    }
                    if let Some(prompt) = unreported {
                        self.settle_unreported_prompt(prompt, &outcome);
                    }
                    if let Some(usage) = usage {
                        self.meter.report(usage);
                    }
                    if self.deferred_turn_outcome.is_none() || outcome == TurnOutcome::Interrupted {
                        self.deferred_turn_outcome = Some(outcome);
                    }
                } else if self.flavor == Flavor::Agy {
                    if !self.turn_active {
                        self.start_turn();
                    }
                    // Sum with any earlier prompt's usage when a steer kept the Turn open.
                    if let Some(usage) = usage {
                        self.meter.report(usage);
                    }
                    let outcome = if self.interrupted {
                        TurnOutcome::Interrupted
                    } else {
                        outcome
                    };
                    self.finish_prompt(unreported, outcome, None);
                } else {
                    self.finish_prompt(unreported, outcome, usage);
                }
            }
            (PromptAnswer::Refused(outcome), protocol) => {
                self.cursors.name_prompt(command_id.as_str(), None);
                self.rollback_prompt_instructions(command_id);
                let refused_interrupted = self.interrupted || outcome == TurnOutcome::Interrupted;
                match unreported {
                    // The agent did nothing about it, so a running Turn is another prompt's.
                    Some(prompt) => {
                        self.settle_untaken(prompt, outcome);
                        if !keep_turn_open && let Some(deferred) = self.deferred_turn_outcome.take()
                        {
                            let final_outcome = if refused_interrupted {
                                TurnOutcome::Interrupted
                            } else {
                                deferred
                            };
                            self.finish_prompt(None, final_outcome, None);
                        }
                    }
                    None if protocol == Protocol::V1 && !keep_turn_open => {
                        let deferred = self.deferred_turn_outcome.take();
                        let final_outcome =
                            if refused_interrupted || deferred == Some(TurnOutcome::Interrupted) {
                                TurnOutcome::Interrupted
                            } else {
                                deferred.unwrap_or(outcome)
                            };
                        self.finish_prompt(None, final_outcome, None);
                    }
                    None if protocol == Protocol::V1
                        && keep_turn_open
                        && (self.deferred_turn_outcome.is_none()
                            || outcome == TurnOutcome::Interrupted) =>
                    {
                        self.deferred_turn_outcome = Some(outcome);
                    }
                    None => {}
                }
            }
        }
        self.report_unmatched();
        if self.unmatched.is_empty()
            && let Some(ending) = self.ending.take()
        {
            self.finish_turn(ending);
        }
        self.end_interrupted_harness_turn();
    }

    /// Ends the v1 Turn that a prompt was.
    fn finish_prompt(
        &mut self,
        unreported: Option<Prompt>,
        outcome: TurnOutcome,
        usage: Option<TokenUsage>,
    ) {
        if !self.turn_active {
            self.start_turn();
        }
        if let Some(prompt) = unreported {
            self.settle_unreported_prompt(prompt, &outcome);
        }
        self.finish_turn(Ending::unspecified(outcome, usage));
    }

    /// How a prompt ended that the agent answered with an error.
    ///
    /// A v1 agent can fail to tell an interruption from an error. In v2 an interrupt doesn't
    /// cover later prompts, and those it covers get an error code of their own.
    fn refusal(&self, error: &Error) -> TurnOutcome {
        let is_interruption = self.interrupted && self.protocol == Protocol::V1;
        if is_interruption || error.code == ErrorCode::RequestCancelled {
            return TurnOutcome::Interrupted;
        }
        TurnOutcome::Failed {
            error: wire::error_text(error),
        }
    }

    fn start_turn(&mut self) {
        self.start_turn_with(TurnCause::Message);
    }

    fn start_turn_with(&mut self, cause: TurnCause) {
        self.transcribe(Transcript::close_text);
        self.meter.start_turn(self.options.speed());
        self.turn_active = true;
        self.session_saved = true;
        self.emit(Event::new(EventKind::TurnStarted { cause }));
    }

    fn finish_turn(&mut self, ending: Ending) {
        self.transcribe(Transcript::close_text);
        self.abandon_calls(ending.background.as_ref());
        if let Some(usage) = self.meter.finish_turn(ending.usage) {
            self.emit(Event::new(usage));
        }
        self.turn_active = false;
        self.harness_turn_active = false;
        self.deferred_turn_outcome = None;
        self.open_prompts.clear();
        self.interrupted = false;
        self.emit(Event::new(EventKind::TurnFinished {
            outcome: ending.outcome,
        }));
    }

    /// Fails the calls that don't go on in the `background`. When the agent doesn't say what
    /// does, any of them may.
    fn abandon_calls(&mut self, background: Option<&Background>) {
        if let Some(background) = background {
            self.transcribe(|transcript, events| transcript.abandon_calls(background, events));
        }
    }

    fn handle_session_update(&mut self, params: Value) {
        if matches!(self.phase, Phase::Failed { .. }) {
            return;
        }
        // Until the agent answers `initialize`, there is no telling how to read them.
        if self.phase == Phase::Negotiating || self.phase == (Phase::Opening { replays: false }) {
            return self.early.push(params);
        }
        let update = match self.protocol.session_update(&params) {
            Ok(update) => update,
            Err(_) => {
                let wire_type = update_type(&wire::update_name(&params));
                return self.unrecognized(Some(wire_type), params);
            }
        };
        match self.phase {
            Phase::Ready => {
                if let Some(scope) = self.scope_of(&update.session_id) {
                    self.handle_update(&scope, update.update, params);
                }
            }
            Phase::FindingForkPoint => {
                let parent = self.fork.as_ref().map(|fork| &fork.parent);
                if parent == Some(&update.session_id) {
                    self.place(&update.update);
                    if let Update::Cursor(cursor) = update.update {
                        self.cursors.update(cursor);
                    }
                }
            }
            _ => self.handle_replayed(&update.session_id, update.update, params),
        }
    }

    /// Takes an update from the replay of a session that v1 loads. Steady has the conversation
    /// already, but not how the session is set up now.
    fn handle_replayed(&mut self, session_id: &NativeSessionId, update: Update, params: Value) {
        match update {
            Update::Options(_) | Update::Commands(_) | Update::Title(_) => {
                self.early.push(params);
            }
            // The agent may give it work again, and then says again whether it can be stopped.
            Update::Subagent(mut patch) => {
                patch.can_cancel = None;
                if let Some(parent) = self.scope_of(session_id) {
                    self.subagents.update(parent.as_ref(), patch);
                }
            }
            _ => {}
        }
    }

    /// Takes note of the place that an update's subject has in the conversation.
    fn place(&mut self, update: &Update) {
        if self.protocol == Protocol::V2
            && let Some(entity) = update.entity()
            && self.cursors.saw(entity)
        {
            // A cursor can be announced before what it is next to, and be forgotten with it.
            self.report_capabilities();
        }
    }

    /// Reports that the agent works on something that the session or a Subagent is to do.
    fn begin_work(&mut self, scope: &Scope) {
        match scope {
            None => self.begin_activity(),
            Some(subagent) if self.subagents.infers_start(subagent) => {
                // Nothing but the prompt could have made it start.
                self.begin_activity();
                self.with_subagents(|subagents, events| subagents.start(subagent, events));
            }
            Some(_) => {}
        }
    }

    /// Takes an update about what a session does. `params` are those of the notification, to
    /// report what isn't recognized.
    fn handle_update(&mut self, scope: &Scope, update: Update, params: Value) {
        if scope.is_none() {
            // A user message can still grow while the agent reports something about the session,
            // but it is whole once the agent works on it.
            if let Update::Text { .. }
            | Update::ToolCall(_)
            | Update::Working { .. }
            | Update::Idle { .. } = update
            {
                self.report_unmatched();
            }
            self.place(&update);
        }
        match update {
            Update::Text {
                kind,
                message_id,
                change,
                rest,
            } => {
                self.begin_work(scope);
                let anchor_mode = self.anchor_mode();
                // Nothing else would finish a whole message that comes between Turns.
                let is_done =
                    matches!(change, Change::Replace(_)) && scope.is_none() && !self.turn_active;
                self.transcribe_in(scope, |transcript, events| {
                    transcript.text(kind, message_id, change, anchor_mode, events);
                    if is_done {
                        transcript.close_text(events);
                    }
                });
                for raw in rest {
                    let update = wire::update_name(&params);
                    let block_type = raw["type"].as_str().unwrap_or_default();
                    let wire_type = Some(update_type(&format!("{update}/{block_type}")));
                    self.emit_in(scope, EventKind::Unrecognized { wire_type, raw });
                }
            }
            Update::ToolCall(patch) => {
                self.begin_work(scope);
                self.transcribe_in(scope, |transcript, events| {
                    transcript.tool_call(patch, events);
                });
            }
            Update::Terminal { id, output } => {
                self.transcribe_in(scope, |transcript, events| {
                    transcript.terminal(&id, output, events);
                });
            }
            Update::Plan { id, plan } => {
                self.begin_work(scope);
                if let Some(plans) = self.plans_of(scope) {
                    let changed = plans.update(id, plan);
                    self.emit_in(scope, changed);
                }
            }
            Update::PlanRemoved { id } => {
                let changed = self.plans_of(scope).and_then(|plans| plans.remove(&id));
                if let Some(changed) = changed {
                    self.emit_in(scope, changed);
                }
            }
            Update::Subagent(patch) => self.handle_subagent(scope, patch),
            Update::Notice { level, text } => {
                self.emit_in(scope, EventKind::Notice { level, text });
            }
            Update::Unknown(wire_type) => {
                let wire_type = Some(update_type(&wire_type));
                let raw = params;
                self.emit_in(scope, EventKind::Unrecognized { wire_type, raw });
            }
            update => match scope {
                None => self.handle_own_update(update),
                Some(subagent) => {
                    let activity = match update {
                        Update::Working { background } => Activity {
                            outcome: None,
                            background,
                        },
                        Update::Idle {
                            outcome,
                            background,
                            ..
                        } => Activity {
                            outcome: Some(outcome),
                            background,
                        },
                        // How a Subagent is set up and what it uses has no Harness event.
                        _ => return,
                    };
                    self.handle_activity(subagent, activity);
                }
            },
        }
    }

    fn plans_of(&mut self, scope: &Scope) -> Option<&mut Plans> {
        match scope {
            None => Some(&mut self.plans),
            Some(subagent) => self.subagents.plans(subagent),
        }
    }

    fn handle_subagent(&mut self, parent: &Scope, mut patch: SubagentPatch) {
        let subagent = patch.subagent.clone();
        let activity = patch.activity.take();
        self.subagents.update(parent.as_ref(), patch);
        if let Some(activity) = activity {
            if activity.outcome.is_none() && !self.subagents.is_running(&subagent) {
                self.begin_work(parent);
            }
            self.handle_activity(&subagent, activity);
        }
        self.report_capabilities();
    }

    fn handle_activity(&mut self, subagent: &SubagentScope, mut activity: Activity) {
        if self.protocol == Protocol::V1 {
            activity.background = activity.outcome.as_ref().and_then(background_after);
        }
        if activity.outcome.is_none() && !self.subagents.is_running(subagent) {
            self.begin_activity();
        }
        let is_stopped = self.with_subagents(|subagents, events| {
            subagents.take_activity(subagent, activity, events)
        });
        if is_stopped {
            self.withdraw_from(&Some(subagent.clone()));
        }
    }

    /// Takes an update that only matters for the session itself.
    fn handle_own_update(&mut self, update: Update) {
        match update {
            Update::UserMessage { message_id, change } => {
                // A v1 agent that repeats the prompt adds nothing: the prompt is reported with
                // the first thing the agent does about it.
                if self.protocol == Protocol::V2
                    && let Some(id) = message_id
                {
                    self.take_user_message(id, change);
                }
            }
            Update::Working { background } => {
                if let Some(ending) = self.ending.take() {
                    self.finish_turn(ending);
                }
                self.report_background(background);
                if !self.turn_active {
                    self.start_turn();
                    // Any later one waits for a Turn of its own, or is added to this one.
                    if let Some(prompt) = self.in_flight.iter().find(|prompt| prompt.starts_turn) {
                        let command_id = prompt.command_id.to_string();
                        self.cursors.saw(Entity::Prompt(command_id));
                    }
                }
            }
            Update::OutOfSight { background } => self.report_background(background),
            Update::Idle {
                outcome,
                usage,
                background,
            } => {
                self.transcribe(Transcript::close_text);
                self.abandon_calls(background.as_ref());
                self.report_background(background.clone());
                let ending = Ending {
                    outcome,
                    usage,
                    background,
                };
                if !self.turn_active || self.ending.is_some() {
                    // The agent repeats its state when it is resumed, or when what goes on in
                    // the background changes.
                    return;
                }
                // The answer to a prompt can come after the Turn that the prompt started.
                if self.unmatched.is_empty()
                    && !self.in_flight.iter().any(|prompt| prompt.starts_turn)
                {
                    self.finish_turn(ending);
                } else {
                    self.ending = Some(ending);
                }
            }
            Update::Usage { used, size, cost } => {
                self.start_prompted_turn();
                self.context_size = size.unwrap_or(self.context_size);
                if let Some(cost) = cost {
                    self.meter.set_cost(cost);
                }
                self.context_used = used.unwrap_or(self.context_used);
                if let Some(used_tokens) = self.context_used {
                    self.emit(Event::new(EventKind::ContextUsage {
                        used_tokens,
                        window_tokens: self.context_size,
                    }));
                }
                if self.flavor == Flavor::Agy
                    && self.harness_turn_active
                    && self.requests.is_empty()
                {
                    let outcome = if self.interrupted {
                        TurnOutcome::Interrupted
                    } else {
                        TurnOutcome::Completed
                    };
                    if self.owes_answer() {
                        // The answer to the open prompt ends the Turn. If agy refuses that
                        // prompt, no other `usage_update` may come.
                        self.deferred_turn_outcome.get_or_insert(outcome);
                    } else {
                        self.finish_turn(Ending::unspecified(outcome, None));
                    }
                }
            }
            Update::TokenUsage(usage) => {
                self.start_prompted_turn();
                self.meter.report(usage);
            }
            Update::Options(options) => {
                self.take_config(options, false);
                self.report_config();
            }
            Update::Mode(mode) => {
                self.config.take_mode(mode);
                self.report_config();
            }
            Update::Commands(commands) => self.report_commands(commands),
            Update::Title(title) => self.report_title(title),
            Update::Cursor(cursor) => {
                self.cursors.update(cursor);
                self.report_capabilities();
            }
            Update::Rewound { cursor_id } => {
                self.transcribe(Transcript::close_text);
                let was_in_timeline = self
                    .prompt_instructions
                    .delivered_message_id()
                    .is_some_and(|id| self.cursors.contains_user_message(id));
                let known_cursor = self.cursors.rewound_to(&cursor_id);
                let still_in_timeline = self
                    .prompt_instructions
                    .delivered_message_id()
                    .is_some_and(|id| self.cursors.contains_user_message(id));
                self.prompt_instructions.on_rewound(
                    was_in_timeline,
                    still_in_timeline,
                    known_cursor,
                );
                let is_ours = |request: &Request| matches!(request, Request::Rewind);
                if !self.connection.is_waiting_for(is_ours) {
                    let text = format!(
                        "{} went back to an earlier point of the conversation by itself. What \
                         came after it is still shown here.",
                        self.name()
                    );
                    self.notice(NoticeLevel::Warning, text);
                }
                self.report_capabilities();
            }
            Update::Compacted { id } => {
                if self.completed_compactions.insert(id) {
                    self.prompt_instructions.on_compacted();
                    self.start_prompted_turn();
                    self.emit(Event::new(EventKind::Compacted));
                }
            }
            // The others are the same for every session.
            _ => {}
        }
    }

    /// Starts the v1 Turn of the oldest prompt, now that the agent does something about it.
    fn start_prompted_turn(&mut self) {
        if self.protocol == Protocol::V1 && !self.turn_active && !self.in_flight.is_empty() {
            self.start_turn();
            let prompt = self.in_flight.remove(0);
            self.confirm_prompt_instructions(&prompt.command_id, None);
            self.report_prompt(prompt, None);
        }
    }

    /// Starts a v1 Turn for agent activity. On agy, activity with no prompt open starts a
    /// Harness-cause Turn that ends at the next `usage_update`, unless it is left over from what
    /// the user interrupted.
    fn begin_activity(&mut self) {
        if self.protocol != Protocol::V1 || self.turn_active {
            return;
        }
        if !self.in_flight.is_empty() {
            self.start_prompted_turn();
        } else if self.flavor == Flavor::Agy && self.open_prompts.is_empty() && !self.is_cancelled {
            self.harness_turn_active = true;
            self.start_turn_with(TurnCause::Harness);
        }
    }

    /// Takes a user message the agent reports in v2, which is ours if the answer to a prompt
    /// names it.
    fn take_user_message(&mut self, id: String, change: Change<Vec<ContentBlock>>) {
        if self.reported.contains(&id) {
            return;
        }
        let known = self.unmatched.iter().position(|message| message.id == id);
        let index = known.unwrap_or_else(|| {
            self.unmatched.push(UserMessage {
                id,
                content: Vec::new(),
            });
            self.unmatched.len() - 1
        });
        let content = &mut self.unmatched[index].content;
        match change {
            Change::Append(blocks) => content.extend(blocks),
            Change::Replace(blocks) => *content = blocks,
        }
    }

    /// Reports the user messages that turned out not to be ours, now that no prompt is in
    /// flight whose answer could still claim them.
    fn report_unmatched(&mut self) {
        if !self.in_flight.is_empty() {
            return;
        }
        for mut message in std::mem::take(&mut self.unmatched) {
            instructions::strip_prompt_block(&mut message.content);
            self.emit(Event {
                scope: None,
                anchor: Some(Anchor::acp_message_id(&message.id)),
                kind: EventKind::UserMessage {
                    command_id: None,
                    content: message.content,
                },
            });
            self.reported.insert(message.id);
        }
    }
}

/// Whether a command is a message of the user's.
fn is_message(command: &Command) -> bool {
    matches!(
        command.body,
        CommandBody::Prompt { .. } | CommandBody::Steer { .. }
    )
}

fn is_form(request: &Pending) -> bool {
    matches!(request.kind, PendingKind::Form { .. })
}

/// The `wire_type` of a session update.
fn update_type(update: &str) -> String {
    format!("{}/{update}", CLIENT_METHOD_NAMES.session_update)
}

fn generic_static_capabilities() -> Capabilities {
    Capabilities::from_iter([
        Capability::Streaming,
        Capability::Reasoning,
        Capability::Interrupt,
        Capability::Resume,
        Capability::PathAttachments,
        Capability::NativeAttachments,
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
        Capability::Rename,
        Capability::StopSubagent,
        Capability::Rewind,
        Capability::Fork,
        Capability::SystemPrompt,
    ])
}

/// What the profile says to run. Nothing here says which agent it is.
fn launch_spec(profile: &LaunchProfile, cwd: &Path) -> Result<LaunchSpec, LaunchError> {
    if profile.home_dir.is_some() {
        return Err(LaunchError::Unsupported(
            "a home directory for an ACP Harness, which has to be set in its environment"
                .to_owned(),
        ));
    }
    let binary = profile.binary.clone().ok_or(LaunchError::MissingBinary)?;
    let mut spec = LaunchSpec::new(binary, cwd);
    spec.args.clone_from(&profile.extra_args);
    spec.env.clone_from(&profile.env);
    Ok(spec)
}

impl Adapter for AcpAdapter {
    const ID: &'static str = "acp";
    const STATE_VERSION: u32 = 1;

    fn static_capabilities(&self) -> Capabilities {
        self.flavor_capabilities()
    }

    fn tested_versions(&self) -> TestedVersionRange {
        TestedVersionRange::Untested
    }

    /// Launches what the profile says. The request must be for the session and directory this
    /// adapter was created for. Nothing in it sets the access level, which the adapter does
    /// [by itself](AcpAdapter::with_access_level).
    fn headless_launch_spec(
        &self,
        request: &HeadlessLaunchRequest,
    ) -> Result<LaunchSpec, LaunchError> {
        let session = match (&self.fork, &self.session_id) {
            (Some(fork), _) => HeadlessSession::Fork {
                parent_session_id: fork.parent.clone(),
                at: fork.at.clone(),
                session_id: None,
            },
            (None, None) => HeadlessSession::New { session_id: None },
            (None, Some(session_id)) => HeadlessSession::Resume {
                session_id: session_id.clone(),
            },
        };
        if request.session != session || request.cwd != self.cwd {
            return Err(LaunchError::InvalidRequest(format!(
                "the adapter drives {session:?} in {:?}, not {:?} in {:?}",
                self.cwd, request.session, request.cwd
            )));
        }
        request.check_access_level(&self.static_capabilities())?;
        request.check_settings(self.launch_settings())?;
        launch_spec(&request.profile, &request.cwd)
    }

    /// Adds `--version` to what the profile says, which most agents answer. An agent has to be
    /// asked without the arguments that start its ACP mode, so the caller leaves those out.
    fn probe_launch_spec(&self, request: &ProbeLaunchRequest) -> Result<LaunchSpec, LaunchError> {
        if request.probe != ProbeKind::Version {
            return Err(LaunchError::Unsupported(format!(
                "{:?} probe",
                request.probe
            )));
        }
        let mut spec = launch_spec(&request.profile, &request.cwd)?;
        spec.args.push("--version".to_owned());
        Ok(spec)
    }

    /// Takes a version that isn't a semantic one too, because nothing compares it: Cursor's
    /// `2026.09.23-045d656` is a date.
    fn parse_probe(&self, probe: ProbeKind, stdout: &[u8]) -> Result<ProbeReport, OutputError> {
        if probe != ProbeKind::Version {
            return Err(OutputError::Unsupported(format!("{probe:?} probe")));
        }
        let output = String::from_utf8_lossy(stdout);
        let dated = || {
            output.split_whitespace().find(|word| {
                word.starts_with(|c: char| c.is_ascii_digit()) && word.matches('.').count() >= 2
            })
        };
        let version = HarnessVersion::find_in(&output)
            .map(|version| version.to_string())
            .or_else(|| dated().map(str::to_owned));
        version
            .map(|version| ProbeReport::Version { version })
            .ok_or_else(|| OutputError::Malformed("it has no version".to_owned()))
    }

    /// Only a session says what options a generic agent has. Stead knows of none for agy.
    fn model_options(&self) -> DeclaredModelOptions {
        match self.flavor {
            Flavor::Generic => DeclaredModelOptions::Unknown,
            Flavor::Agy => DeclaredModelOptions::default(),
        }
    }

    /// Encodes images and audio for an agent that takes them, which is known once it has answered
    /// `initialize`.
    fn native_attachment(&self, media_type: &str, contents: &[u8]) -> Option<Attachment> {
        wire::native_attachment(media_type, contents, self.agent.takes)
    }

    fn knows_native_attachments(&self) -> bool {
        !matches!(self.phase, Phase::Negotiating)
    }

    fn open_requests(&self) -> Vec<Event> {
        let requests = self.requests.iter();
        requests.map(|request| request.asked.clone()).collect()
    }

    /// Checks the rules that a form has for its fields, such as the range of a number.
    fn check_own_rules(
        &self,
        request_id: &RequestId,
        answers: &[QuestionAnswer],
    ) -> Result<(), AnswerError> {
        let mut requests = self.requests.iter();
        let request = requests.find(|request| request.id == *request_id);
        match request.map(|request| &request.kind) {
            Some(PendingKind::Form { fields }) => requests::contents(fields, answers).map(|_| ()),
            _ => Ok(()),
        }
    }

    /// Feeds stdout, the wire. An agent's stderr holds only diagnostics and is ignored.
    fn feed_output(&mut self, stream: OutputStream, bytes: &[u8]) {
        if stream == OutputStream::Stdout {
            for message in self.connection.receive(bytes) {
                self.handle_message(message);
            }
            self.release_waiting();
        }
    }

    /// Takes a command. One that comes before the session is open waits for it.
    fn handle_command(&mut self, command: Command) {
        self.process_id
            .get_or_insert_with(|| command.id.to_string());
        // From now on the answers are told of in the order of the commands.
        match command.body {
            CommandBody::SetModel { .. } => self.options.model_asked(Setting::Model),
            CommandBody::SetEffort { .. } => self.options.model_asked(Setting::Effort),
            CommandBody::SetModelOption { .. } => self.options.expect_report(),
            _ => {}
        }
        self.take_in_turn(command);
        self.release_waiting();
    }

    /// The commands that wait for the session to open or for the answer to another prompt or
    /// setting.
    fn held_commands(&self) -> Vec<CommandId> {
        let waiting = self.waiting.iter().map(|command| &command.id);
        waiting.chain(self.options.queued()).cloned().collect()
    }

    fn has_saved_session(&self) -> bool {
        self.session_saved
    }

    fn exit_requested(&self) -> bool {
        matches!(self.phase, Phase::Failed { .. })
    }

    fn tick(&mut self, _now: ClockTick) {}

    /// Settles everything still open once stdout ends: the process is gone, so nothing else
    /// will.
    fn finish_output(&mut self, stream: OutputStream) {
        if stream != OutputStream::Stdout {
            return;
        }
        if let Some(message) = self.connection.finish() {
            self.handle_message(message);
        }
        // With prompts in flight, Steady knows better what became of them.
        self.report_unmatched();
        for request in std::mem::take(&mut self.requests) {
            let request_id = request.id;
            self.emit_in(
                &request.asked.scope,
                EventKind::RequestWithdrawn { request_id },
            );
        }
        self.with_subagents(Subagents::finish_all);
        if self.turn_active {
            let ending = self.ending.take().unwrap_or_else(|| {
                let error = "The Harness's output ended before the Turn finished".to_owned();
                Ending::unspecified(TurnOutcome::Failed { error }, None)
            });
            self.finish_turn(ending);
        }
        self.transcribe(Transcript::close_text);
        // What went on in the background is over too.
        self.abandon_calls(Some(&Background::default()));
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
