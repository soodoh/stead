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
//! ACP has no launch setting for access, so the agent asks as its own settings say. Its requests
//! for permission are refused, because the adapter can't pass them on yet.
//!
//! # Tool calls
//!
//! ACP changes a tool call as it goes along, but a Harness event can't be amended. So a call is
//! reported once it runs, because the agent may still be writing the input of a pending one,
//! and its output as what each change adds.

mod rpc;
mod transcript;
mod usage;
mod v1;
mod v2;
mod wire;

use std::collections::{BTreeSet, VecDeque};
use std::path::PathBuf;

use agent_client_protocol::v2::schema::{CLIENT_METHOD_NAMES, Error, ErrorCode};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::adapter::{Adapter, AdapterOutput, ClockTick, OutputStream, StateBlob, StateError};
use crate::capabilities::{Capabilities, Capability, TestedVersionRange};
use crate::command::{Attachment, Command, CommandBody, CommandId, ContentBlock};
use crate::event::{
    Anchor, Event, EventKind, NativeSessionId, NoticeLevel, TurnCause, TurnOutcome,
};
use crate::launch::{HeadlessLaunchRequest, HeadlessSession, LaunchError, LaunchSpec};

use rpc::{Connection, Incoming};
use transcript::Transcript;
use usage::{Meter, TokenUsage};
use wire::{Agent, Background, Change, Outgoing, PromptAnswer, Protocol, Reopen, Setup, Update};

/// Drives one process of a Harness that speaks ACP over stdio.
///
/// Create a new adapter for every process, including one that resumes a session. It opens
/// with the `initialize` request, ready to be written.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AcpAdapter {
    cwd: PathBuf,
    /// The session, once it is known. A new one gets its id from the agent.
    session_id: Option<NativeSessionId>,
    phase: Phase,
    connection: Connection<Request>,
    agent: Agent,
    protocol: Protocol,
    /// Commands from before the session was open.
    waiting: VecDeque<Command>,
    /// Updates from before the session was open.
    early: Vec<Value>,
    /// Messages the agent has been sent but not taken yet, in order.
    in_flight: Vec<Prompt>,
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
    outputs: VecDeque<AdapterOutput>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum Phase {
    /// The agent hasn't said which version it speaks.
    Negotiating,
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
    OpenSession,
    Prompt { command_id: CommandId },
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

impl Ending {
    /// The end of a Turn that leaves nothing behind.
    fn complete(outcome: TurnOutcome, usage: Option<TokenUsage>) -> Self {
        Self {
            outcome,
            usage,
            background: Some(Background::default()),
        }
    }
}

impl AcpAdapter {
    /// Creates the adapter for one process, which opens `session` in the absolute directory
    /// `cwd`.
    ///
    /// The Harness chooses the id of a new session, so the caller can't.
    pub fn new(cwd: impl Into<PathBuf>, session: HeadlessSession) -> Result<Self, LaunchError> {
        let cwd = cwd.into();
        if !cwd.is_absolute() || cwd.to_str().is_none() {
            return Err(LaunchError::InvalidRequest(format!(
                "ACP needs an absolute UTF-8 working directory, but got {cwd:?}"
            )));
        }
        let session_id = match session {
            HeadlessSession::New { session_id: None } => None,
            HeadlessSession::New {
                session_id: Some(id),
            } => {
                return Err(LaunchError::InvalidRequest(format!(
                    "an ACP Harness chooses the id of a new session, so it can't be {id}"
                )));
            }
            HeadlessSession::Resume { session_id } => Some(session_id),
            HeadlessSession::Fork { .. } => {
                return Err(LaunchError::Unsupported("native Fork".to_owned()));
            }
        };
        let mut adapter = Self {
            cwd,
            meter: Meter::new(session_id.is_none()),
            session_id,
            phase: Phase::Negotiating,
            connection: Connection::new(),
            agent: Agent::default(),
            protocol: Protocol::V2,
            waiting: VecDeque::new(),
            early: Vec::new(),
            in_flight: Vec::new(),
            reported: BTreeSet::new(),
            unmatched: Vec::new(),
            turn_active: false,
            session_saved: false,
            interrupted: false,
            ending: None,
            transcript: Transcript::default(),
            context_used: None,
            context_size: None,
            outputs: VecDeque::new(),
        };
        adapter.request(Protocol::V2.initialize(), Request::Initialize);
        Ok(adapter)
    }

    /// Sends a request of the adapter's own accord.
    fn request(&mut self, message: Outgoing, request: Request) {
        let bytes = self
            .connection
            .request(message.method, &message.params, request);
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

    /// Lets the transcript report something.
    fn transcribe(&mut self, report: impl FnOnce(&mut Transcript, &mut Vec<Event>)) {
        let mut events = Vec::new();
        report(&mut self.transcript, &mut events);
        self.outputs
            .extend(events.into_iter().map(AdapterOutput::event));
    }

    fn handle_message(&mut self, message: Incoming<Request>) {
        match message {
            Incoming::Response {
                request,
                result,
                raw,
            } => self.handle_response(request, result, raw),
            Incoming::Request { id, method, raw } => {
                // Stead offers agents nothing to ask for yet. One that asks anyway would wait
                // for an answer forever.
                let refusal = rpc::method_not_found(id);
                self.outputs
                    .push_back(AdapterOutput::write_protocol(refusal));
                self.unrecognized(Some(method), raw);
            }
            Incoming::Notification {
                method,
                params,
                raw,
            } => {
                if method == CLIENT_METHOD_NAMES.session_update {
                    self.handle_session_update(params);
                } else if ![
                    // Every request of the agent's is answered at once.
                    "$/cancel_request",
                    CLIENT_METHOD_NAMES.auth_status_update,
                    CLIENT_METHOD_NAMES.elicitation_complete,
                ]
                .contains(&method.as_str())
                {
                    self.unrecognized(Some(method), raw);
                }
            }
            Incoming::Unrecognized(raw) => self.unrecognized(None, raw),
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
                        self.open_session();
                    }
                    // An older agent may answer an offer it doesn't understand with anything.
                    Err(_) if self.protocol == Protocol::V2 => {
                        self.protocol = Protocol::V1;
                        self.request(Protocol::V1.initialize(), Request::Initialize);
                    }
                    Err(error) => self.fail(format!("can't be driven: {error}")),
                }
            }
            Request::OpenSession => match result {
                Ok(answer) => self.start_session(&answer, raw),
                Err(error) => {
                    self.fail(format!(
                        "can't open the session: {}",
                        wire::error_text(&error)
                    ));
                }
            },
            Request::Prompt { command_id } => self.handle_prompt_answer(&command_id, result, raw),
        }
    }

    fn open_session(&mut self) {
        let setup = match (&self.session_id, self.agent.reopens) {
            (None, _) => Setup::New,
            (Some(id), Some(reopen)) => Setup::Existing(id, reopen),
            (Some(_), None) => return self.fail("can't resume a session".to_owned()),
        };
        let replays = matches!(setup, Setup::Existing(_, Reopen::Load));
        let open = self.protocol.open(&self.cwd, &setup);
        self.phase = Phase::Opening { replays };
        self.request(open, Request::OpenSession);
    }

    fn start_session(&mut self, answer: &Value, raw: Value) {
        let opened = match self.protocol.opened(answer) {
            Ok(opened) => opened,
            Err(error) => {
                self.unrecognized(None, raw);
                return self.fail(format!("can't open the session: {error}"));
            }
        };
        let new_id = opened.session_id.map(NativeSessionId::new);
        let Some(session_id) = self.session_id.clone().or(new_id) else {
            self.unrecognized(None, raw);
            return self.fail("didn't name the session it opened".to_owned());
        };
        self.session_id = Some(session_id.clone());
        self.meter.model = opened.model;
        self.phase = Phase::Ready;
        self.emit(Event::new(EventKind::SessionStarted {
            session_id,
            harness_version: self.agent.version.clone(),
            capabilities: self.live_capabilities(),
        }));
        for params in std::mem::take(&mut self.early) {
            self.handle_session_update(params);
        }
        for command in std::mem::take(&mut self.waiting) {
            self.handle_command(command);
        }
    }

    fn live_capabilities(&self) -> Capabilities {
        let mut live = self.static_capabilities();
        if self.agent.reopens.is_none() {
            live.remove(Capability::Resume);
        }
        let takes = self.agent.takes;
        if !(takes.image || takes.audio || takes.embedded_context) {
            live.remove(Capability::NativeAttachments);
        }
        live
    }

    /// Gives the process up, because `error` keeps it from having a session.
    fn fail(&mut self, error: String) {
        let name = self.agent.name.as_deref().unwrap_or("The Harness");
        let error = format!("{name} {error}");
        self.notice(NoticeLevel::Error, error.clone());
        self.phase = Phase::Failed {
            error: error.clone(),
        };
        for command in std::mem::take(&mut self.waiting) {
            self.handle_command(command);
        }
        self.outputs
            .push_back(AdapterOutput::request_exit(error, false));
    }

    /// Sends a user message.
    fn prompt(&mut self, command_id: CommandId, content: Vec<ContentBlock>) {
        let Some(session_id) = &self.session_id else {
            return;
        };
        let allowed = self.agent.takes;
        let prompt = Prompt {
            command_id: command_id.clone(),
            content,
            starts_turn: !self.turn_active,
        };
        let message = self
            .protocol
            .prompt(session_id, &command_id, &prompt.content, allowed);
        match message {
            Ok(message) => {
                self.in_flight.push(prompt);
                let request = Request::Prompt {
                    command_id: command_id.clone(),
                };
                let bytes = self
                    .connection
                    .request(message.method, &message.params, request);
                self.outputs
                    .push_back(AdapterOutput::write_for_command(command_id, bytes));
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
        match (answer, self.protocol) {
            (PromptAnswer::Accepted { message_id }, _) => {
                self.unmatched.retain(|message| message.id != message_id);
                if let Some(prompt) = unreported {
                    self.report_prompt(prompt, Some(&message_id));
                }
                self.reported.insert(message_id);
            }
            (PromptAnswer::TurnFinished { outcome, usage }, _) => {
                self.finish_prompt(unreported, outcome, usage);
            }
            (PromptAnswer::Refused(outcome), protocol) => match unreported {
                // The agent did nothing about it, so a running Turn is another prompt's.
                Some(prompt) => self.settle_untaken(prompt, outcome),
                None if protocol == Protocol::V1 => self.finish_prompt(None, outcome, None),
                None => {}
            },
        }
        self.report_unmatched();
        if self.unmatched.is_empty()
            && let Some(ending) = self.ending.take()
        {
            self.finish_turn(ending);
        }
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
            self.report_prompt(prompt, None);
        }
        self.finish_turn(Ending::complete(outcome, usage));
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
        self.transcribe(Transcript::close_text);
        self.meter.start_turn();
        self.turn_active = true;
        self.session_saved = true;
        self.emit(Event::new(EventKind::TurnStarted {
            cause: TurnCause::Message,
        }));
    }

    fn finish_turn(&mut self, ending: Ending) {
        self.transcribe(Transcript::close_text);
        self.abandon_calls(ending.background.as_ref());
        if let Some(usage) = self.meter.finish_turn(ending.usage) {
            self.emit(Event::new(usage));
        }
        self.turn_active = false;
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
        match self.phase {
            // Steady has the conversation already.
            Phase::Opening { replays: true } | Phase::Failed { .. } => return,
            Phase::Negotiating | Phase::Opening { replays: false } => {
                return self.early.push(params);
            }
            Phase::Ready => {}
        }
        let update = match self.protocol.session_update(&params) {
            Ok(update) => update,
            Err(_) => {
                let wire_type = update_type(&wire::update_name(&params));
                return self.unrecognized(Some(wire_type), params);
            }
        };
        // Child sessions aren't supported yet, and must not be taken for the parent.
        if self.session_id.as_ref() != Some(&update.session_id) {
            return;
        }
        self.handle_update(update.update, params);
    }

    /// `params` are those of the notification, to report what isn't recognized.
    fn handle_update(&mut self, update: Update, params: Value) {
        // A user message can still grow while the agent reports something about the session, but
        // it is whole once the agent works on it.
        if let Update::Text { .. } | Update::ToolCall(_) | Update::Working | Update::Idle { .. } =
            update
        {
            self.report_unmatched();
        }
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
            Update::Text {
                kind,
                message_id,
                change,
                rest,
            } => {
                self.start_prompted_turn();
                let is_anchor = self.protocol == Protocol::V2;
                // Nothing else would finish a whole message that comes between Turns.
                let is_done = matches!(change, Change::Replace(_)) && !self.turn_active;
                self.transcribe(|transcript, events| {
                    transcript.text(kind, message_id, change, is_anchor, events);
                    if is_done {
                        transcript.close_text(events);
                    }
                });
                for block in rest {
                    let update = wire::update_name(&params);
                    let block_type = block["type"].as_str().unwrap_or_default();
                    let wire_type = update_type(&format!("{update}/{block_type}"));
                    self.unrecognized(Some(wire_type), block);
                }
            }
            Update::ToolCall(patch) => {
                self.start_prompted_turn();
                self.transcribe(|transcript, events| transcript.tool_call(patch, events));
            }
            Update::Terminal { id, output } => {
                self.transcribe(|transcript, events| transcript.terminal(&id, output, events));
            }
            Update::Working => {
                if let Some(ending) = self.ending.take() {
                    self.finish_turn(ending);
                }
                if !self.turn_active {
                    self.start_turn();
                }
            }
            Update::Idle {
                outcome,
                usage,
                background,
            } => {
                self.transcribe(Transcript::close_text);
                let ending = Ending {
                    outcome,
                    usage,
                    background,
                };
                if !self.turn_active || self.ending.is_some() {
                    // The agent repeats its state when it is resumed, or when what goes on in
                    // the background changes.
                    return self.abandon_calls(ending.background.as_ref());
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
            }
            Update::TokenUsage(usage) => {
                self.start_prompted_turn();
                self.meter.report(usage);
            }
            Update::Model(model) => self.meter.model = Some(model),
            Update::Notice { level, text } => self.notice(level, text),
            Update::Unknown(wire_type) => self.unrecognized(Some(update_type(&wire_type)), params),
            Update::Ignored => {}
        }
    }

    /// Starts the v1 Turn of the oldest prompt, now that the agent does something about it.
    fn start_prompted_turn(&mut self) {
        if self.protocol == Protocol::V1 && !self.turn_active && !self.in_flight.is_empty() {
            self.start_turn();
            let prompt = self.in_flight.remove(0);
            self.report_prompt(prompt, None);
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
        for message in std::mem::take(&mut self.unmatched) {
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

/// The `wire_type` of a session update.
fn update_type(update: &str) -> String {
    format!("{}/{update}", CLIENT_METHOD_NAMES.session_update)
}

impl Adapter for AcpAdapter {
    const ID: &'static str = "acp";
    const STATE_VERSION: u32 = 1;

    fn static_capabilities(&self) -> Capabilities {
        Capabilities::from_iter([
            Capability::Streaming,
            Capability::Reasoning,
            Capability::Interrupt,
            Capability::Resume,
            Capability::PathAttachments,
            Capability::NativeAttachments,
            Capability::FullAccess,
        ])
    }

    fn tested_versions(&self) -> TestedVersionRange {
        TestedVersionRange::Untested
    }

    /// Launches what the profile says. The request must be for the session and directory this
    /// adapter was created for.
    fn headless_launch_spec(
        &self,
        request: &HeadlessLaunchRequest,
    ) -> Result<LaunchSpec, LaunchError> {
        let session = match &self.session_id {
            None => HeadlessSession::New { session_id: None },
            Some(session_id) => HeadlessSession::Resume {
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
        let profile = &request.profile;
        if profile.home_dir.is_some() {
            return Err(LaunchError::Unsupported(
                "a home directory for an ACP Harness, which has to be set in its environment"
                    .to_owned(),
            ));
        }
        let binary = profile.binary.clone().ok_or(LaunchError::MissingBinary)?;
        let mut spec = LaunchSpec::new(binary, request.cwd.clone());
        spec.args.clone_from(&profile.extra_args);
        spec.env.clone_from(&profile.env);
        Ok(spec)
    }

    /// Encodes images and audio for an agent that takes them, which is known once it has answered
    /// `initialize`.
    fn native_attachment(&self, media_type: &str, contents: &[u8]) -> Option<Attachment> {
        wire::native_attachment(media_type, contents, self.agent.takes)
    }

    /// Always empty: the agent's requests are refused at once.
    fn open_requests(&self) -> Vec<Event> {
        Vec::new()
    }

    /// Feeds stdout, the wire. An agent's stderr holds only diagnostics and is ignored.
    fn feed_output(&mut self, stream: OutputStream, bytes: &[u8]) {
        if stream == OutputStream::Stdout {
            for message in self.connection.receive(bytes) {
                self.handle_message(message);
            }
        }
    }

    /// Takes a command. One that comes before the session is open waits for it.
    fn handle_command(&mut self, command: Command) {
        match command.body {
            CommandBody::Prompt { content } => match &self.phase {
                Phase::Negotiating | Phase::Opening { .. } => {
                    self.waiting.push_back(Command::prompt(command.id, content));
                }
                Phase::Ready => self.prompt(command.id, content),
                Phase::Failed { error } => {
                    let error = error.clone();
                    let prompt = Prompt {
                        command_id: command.id,
                        content,
                        starts_turn: true,
                    };
                    self.settle_untaken(prompt, TurnOutcome::Failed { error });
                }
            },
            CommandBody::Interrupt => match (&self.phase, &self.session_id) {
                (Phase::Ready, Some(session_id)) => {
                    let cancel = self.protocol.cancel(session_id);
                    let bytes = rpc::notification(cancel.method, &cancel.params);
                    self.interrupted = self.turn_active || !self.in_flight.is_empty();
                    self.outputs
                        .push_back(AdapterOutput::write_for_command(command.id, bytes));
                }
                (Phase::Failed { .. }, _) => {}
                _ => self.waiting.push_back(command),
            },
            CommandBody::Steer { .. }
            | CommandBody::WithdrawSteer { .. }
            | CommandBody::AnswerApproval { .. }
            | CommandBody::AnswerQuestion { .. }
            | CommandBody::DismissQuestion { .. }
            | CommandBody::SetAccessLevel { .. }
            | CommandBody::SetPlanMode { .. }
            | CommandBody::SetModel { .. }
            | CommandBody::SetEffort { .. }
            | CommandBody::Compact { .. }
            | CommandBody::Rename { .. }
            | CommandBody::FreshSession
            | CommandBody::StopSubagent { .. }
            | CommandBody::BackgroundSubagent { .. }
            | CommandBody::StopBackgroundWork { .. }
            | CommandBody::SteerSubagent { .. }
            | CommandBody::RewindTo { .. } => {
                let name = self.agent.name.as_deref().unwrap_or("this Harness");
                let text = format!("Stead can't do that with {name} yet.");
                self.notice(NoticeLevel::Warning, text);
            }
        }
    }

    /// The commands that came before the session was open.
    fn held_commands(&self) -> Vec<CommandId> {
        let waiting = self.waiting.iter();
        waiting.map(|command| command.id.clone()).collect()
    }

    fn has_saved_session(&self) -> bool {
        self.session_saved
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
        if self.turn_active {
            let ending = self.ending.take().unwrap_or_else(|| {
                let error = "The Harness's output ended before the Turn finished".to_owned();
                Ending::complete(TurnOutcome::Failed { error }, None)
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
