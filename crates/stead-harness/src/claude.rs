//! The native Claude Code adapter (ADR 0005): `claude -p` over stream-json and the control
//! protocol.
//!
//! This is the M1 slice, at full access: text, visible reasoning, tool calls, prompts and
//! interrupts.
//!
//! # Anchors
//!
//! A `claude_uuid` anchor names a line of the Harness session. A streamed block starts before
//! its line exists, and streaming events carry throwaway uuids, so for streamed text and
//! reasoning only the `*_finished` event has an anchor. Tool calls are reported once their
//! input is complete, with their anchor from the start.

mod launch;
mod lines;
mod reader;
mod tools;
mod wire;

use std::collections::{BTreeMap, VecDeque};

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::adapter::{Adapter, AdapterOutput, ClockTick, OutputStream, StateBlob, StateError};
use crate::capabilities::{Capabilities, Capability, HarnessVersion, TestedVersionRange};
use crate::command::{Command, CommandBody, CommandId};
use crate::event::{
    Anchor, Event, EventKind, MessageId, NativeSessionId, NoticeLevel, ReasoningId, SubagentScope,
    ToolCallId, ToolCallStatus, TurnOutcome,
};
use crate::launch::{HeadlessLaunchRequest, LaunchError, LaunchSpec};

use lines::LineBuffer;
pub use reader::ClaudeReader;

/// Drives one Claude Code process.
///
/// Create a new adapter for every process, including one that resumes a session. It opens
/// with the control protocol's `initialize` request, ready to be written.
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
}

/// A control request the adapter sent.
#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum ControlRequest {
    Initialize,
    Interrupt,
}

impl ControlRequest {
    fn subtype(self) -> &'static str {
        match self {
            Self::Initialize => "initialize",
            Self::Interrupt => "interrupt",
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
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum BlockKind {
    Text,
    Thinking,
}

impl BlockKind {
    fn started(self, id: &str) -> EventKind {
        match self {
            Self::Text => EventKind::AssistantMessageStarted {
                message_id: MessageId::new(id),
            },
            Self::Thinking => EventKind::ReasoningStarted {
                reasoning_id: ReasoningId::new(id),
            },
        }
    }

    fn delta(self, id: &str, delta: String) -> EventKind {
        match self {
            Self::Text => EventKind::AssistantTextDelta {
                message_id: MessageId::new(id),
                delta,
            },
            Self::Thinking => EventKind::ReasoningDelta {
                reasoning_id: ReasoningId::new(id),
                delta,
            },
        }
    }

    fn finished(self, id: &str) -> EventKind {
        match self {
            Self::Text => EventKind::AssistantMessageFinished {
                message_id: MessageId::new(id),
            },
            Self::Thinking => EventKind::ReasoningFinished {
                reasoning_id: ReasoningId::new(id),
            },
        }
    }
}

impl ClaudeAdapter {
    /// Creates the adapter for one Claude process, which starts or resumes `session_id`.
    ///
    /// The caller chooses a new session's id, which must be a UUID.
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
        };
        let initialize = adapter.control_request(ControlRequest::Initialize);
        adapter
            .outputs
            .push_back(AdapterOutput::write_protocol(initialize));
        adapter
    }

    /// Registers a control request and returns its bytes.
    fn control_request(&mut self, request: ControlRequest) -> Vec<u8> {
        self.requests_sent += 1;
        let request_id = format!("stead-{}", self.requests_sent);
        let bytes = wire::line(&wire::control_request(&request_id, request.subtype()));
        self.pending_requests.insert(request_id, request);
        bytes
    }

    fn emit(&mut self, scope: Option<&SubagentScope>, anchor: Option<&Anchor>, kind: EventKind) {
        self.outputs.push_back(AdapterOutput::event(Event {
            scope: scope.cloned(),
            anchor: anchor.cloned(),
            kind,
        }));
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
        let Some(raw) = wire::parse(line) else {
            let text = String::from_utf8_lossy(line).into_owned();
            return self.emit_unrecognized(None, Value::String(text));
        };
        let Ok(message) = wire::Message::deserialize(&raw) else {
            return self.emit_unrecognized(wire::wire_type(&raw), raw);
        };
        match message {
            wire::Message::System(wire::System::Init {
                claude_code_version,
            }) => self.start_session(claude_code_version, &[]),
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
            wire::Message::ControlRequest { request_id } => {
                // At full access Claude has nothing to ask. If it does anyway, it would wait
                // for an answer forever.
                let refusal = wire::line(&wire::control_refusal(&request_id));
                self.outputs
                    .push_back(AdapterOutput::write_protocol(refusal));
                self.emit_unrecognized(wire::wire_type(&raw), raw);
            }
            wire::Message::System(_)
            | wire::Message::ActiveGoal
            | wire::Message::AuthStatus
            | wire::Message::CommandLifecycle
            | wire::Message::ControlCancelRequest
            | wire::Message::KeepAlive
            | wire::Message::PromptSuggestion
            | wire::Message::RateLimitEvent
            | wire::Message::ToolProgress
            | wire::Message::ToolUseSummary => {}
        }
    }

    fn handle_control_response(&mut self, response: wire::ControlResponse, raw: Value) {
        let (request_id, answer) = match response {
            wire::ControlResponse::Success {
                request_id,
                response,
            } => (request_id, Some(response.unwrap_or_default())),
            wire::ControlResponse::Error { request_id } => (request_id, None),
        };
        match (self.pending_requests.remove(&request_id), answer) {
            (Some(ControlRequest::Interrupt), Some(_)) => return,
            (Some(ControlRequest::Initialize), Some(answer)) => {
                if let Ok(answer) = wire::InitializeResponse::deserialize(answer) {
                    return self.start_session(answer.claude_code_version, &answer.models);
                }
            }
            // An answer nobody waits for, or a refusal.
            (None, _) | (_, None) => {}
        }
        self.emit_unrecognized(wire::wire_type(&raw), raw);
    }

    /// Reports the session once: from the answer to `initialize`, or from the first Turn's
    /// `init` if there was no usable answer.
    fn start_session(&mut self, harness_version: Option<String>, models: &[wire::Model]) {
        if self.session_started {
            return;
        }
        self.session_started = true;
        // Thinking is the only capability in the static set that Claude reports on.
        let mut capabilities = self.static_capabilities();
        let denies_thinking = |model: &wire::Model| model.supports_thinking == Some(false);
        if !models.is_empty() && models.iter().all(denies_thinking) {
            capabilities.remove(Capability::Reasoning);
        }
        let started = EventKind::SessionStarted {
            session_id: self.session_id.clone(),
            harness_version,
            capabilities,
        };
        self.emit(None, None, started);
    }

    /// Starts a Turn unless one is running. Claude doesn't announce Turns, so the first
    /// activity outside a Subagent starts one. A Subagent in the background can outlive its
    /// Turn, so its activity doesn't.
    fn ensure_turn(&mut self, scope: Option<&SubagentScope>) {
        if scope.is_none() && !self.turn_active {
            self.turn_active = true;
            self.emit(None, None, EventKind::TurnStarted);
        }
    }

    fn finish_turn(&mut self, result: wire::TurnResult) {
        self.ensure_turn(None);
        self.close_stream(None);
        // A Subagent in the background can still be waiting for its own calls.
        self.fail_open_calls(|call| call.scope.is_none());
        self.turn_active = false;
        let outcome = turn_outcome(result);
        self.emit(None, None, EventKind::TurnFinished { outcome });
    }

    fn handle_user(&mut self, user: wire::User) {
        let is_echo = user.is_echo();
        let scope = user.parent_tool_use_id.map(SubagentScope::new);
        let scope = scope.as_ref();
        let anchor = user.uuid.as_ref().map(Anchor::claude_uuid);
        let anchor = anchor.as_ref();
        if is_echo {
            self.ensure_turn(scope);
            let command_id = user
                .uuid
                .and_then(|uuid| self.pending_prompts.remove(&uuid));
            let echo = EventKind::UserMessage {
                command_id,
                content: wire::echoed_content(user.message.content),
            };
            return self.emit(scope, anchor, echo);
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
                    self.finish_call(call_id, status, content, scope, anchor);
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
        result: Option<Value>,
        scope: Option<&SubagentScope>,
        anchor: Option<&Anchor>,
    ) {
        self.open_calls.retain(|call| call.call_id != call_id);
        // Claude reports a tool's output only once the tool is done.
        let delta = result.as_ref().map(tools::output_text).unwrap_or_default();
        if !delta.is_empty() {
            let call_id = call_id.clone();
            self.emit(scope, anchor, EventKind::ToolOutputDelta { call_id, delta });
        }
        let finished = EventKind::ToolCallFinished {
            call_id,
            status,
            result,
        };
        self.emit(scope, anchor, finished);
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
            wire::StreamEvent::ContentBlockStop
            | wire::StreamEvent::MessageDelta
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
        let scope = assistant.parent_tool_use_id.map(SubagentScope::new);
        let scope = scope.as_ref();
        let anchor = assistant.uuid.as_ref().map(Anchor::claude_uuid);
        let anchor = anchor.as_ref();
        self.ensure_turn(scope);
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
        });
        let started = EventKind::ToolCallStarted {
            call_id,
            tool_kind: tools::kind(&tool_name),
            title: tools::title(&tool_name, &input),
            tool_name,
            input,
        };
        self.emit(scope, anchor, started);
    }
}

fn turn_outcome(result: wire::TurnResult) -> TurnOutcome {
    if let Some("aborted_streaming" | "aborted_tools") = result.terminal_reason.as_deref() {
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

    fn static_capabilities(&self) -> Capabilities {
        Capabilities::from_iter([
            Capability::Streaming,
            Capability::Reasoning,
            Capability::Interrupt,
            Capability::Resume,
        ])
    }

    fn tested_versions(&self) -> TestedVersionRange {
        const TESTED: HarnessVersion = HarnessVersion::new(2, 1, 348);
        TestedVersionRange::Range {
            min: TESTED,
            max: Some(TESTED),
        }
    }

    /// Launches `claude -p` at full access.
    ///
    /// The request must name the session this adapter was created for, or, for a new session,
    /// leave its id out. A profile home directory becomes `CLAUDE_CONFIG_DIR`.
    fn headless_launch_spec(
        &self,
        request: &HeadlessLaunchRequest,
    ) -> Result<LaunchSpec, LaunchError> {
        launch::headless(&self.session_id, request)
    }

    /// Feeds stdout, the wire. Claude's stderr holds only diagnostics and is ignored.
    fn feed_output(&mut self, stream: OutputStream, bytes: &[u8]) {
        if stream == OutputStream::Stdout {
            for line in self.lines.push(bytes) {
                self.handle_line(&line);
            }
        }
    }

    fn handle_command(&mut self, command: Command) {
        let bytes = match command.body {
            CommandBody::Prompt { content } => {
                let uuid = wire::prompt_uuid(&command.id);
                let bytes = wire::line(&wire::prompt(&uuid, &content));
                self.pending_prompts.insert(uuid, command.id.clone());
                bytes
            }
            CommandBody::Interrupt => self.control_request(ControlRequest::Interrupt),
            CommandBody::Steer { .. }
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
            | CommandBody::SteerSubagent { .. }
            | CommandBody::RewindTo { .. } => {
                let notice = EventKind::Notice {
                    level: NoticeLevel::Warning,
                    text: "Stead can't do that with Claude yet.".to_owned(),
                };
                return self.emit(None, None, notice);
            }
        };
        self.outputs
            .push_back(AdapterOutput::write_for_command(command.id, bytes));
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
        self.fail_open_calls(|_| true);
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
