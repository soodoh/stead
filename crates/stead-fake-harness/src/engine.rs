//! Deterministic execution engine for `stead-fake-harness` scenarios.

use std::borrow::Cow;
use std::collections::{BTreeMap, VecDeque};
use std::fmt;
use std::io::{self, BufRead, BufReader, Read, Write};
use std::path::Path;
use std::sync::mpsc::{self, Receiver, RecvTimeoutError};
use std::thread;
use std::time::{Duration, Instant};

use serde_json::{Value, json};

use crate::cli::CliOptions;
use crate::log::{StdinFrameKind, StdinLogEntry, StdinLogger};
use crate::scenario::{Action, HoldSpec, Scenario, TurnOutcomeSpec, TurnResultSpec, TurnSpec};

/// Default timeout in milliseconds for [`Action::WaitForInterrupt`] when unspecified.
const DEFAULT_WAIT_FOR_INTERRUPT_MS: u64 = 30_000;

/// The longest a [`HoldSpec`] holds a burst.
const HOLD_TIMEOUT: Duration = Duration::from_secs(30);

/// Error returned while running a fake harness session.
#[derive(Debug)]
pub enum RunError {
    /// Reading from stdin or writing to stdout/stderr/log failed.
    Io(io::Error),
    /// Serializing an outgoing JSON wire frame failed.
    Json(serde_json::Error),
    /// Received user prompt text did not match the Turn's `expect_prompt_contains`.
    PromptMismatch {
        /// Zero-based turn index.
        turn_index: usize,
        /// Expected substring.
        expected: String,
        /// Actual received prompt text.
        actual: String,
    },
    /// Received a user prompt after all scripted Turns were already consumed.
    UnexpectedTurn {
        /// Number of scripted Turns in the scenario.
        scripted_turns: usize,
        /// Received prompt text.
        prompt: String,
    },
}

impl fmt::Display for RunError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(err) => write!(f, "I/O error: {err}"),
            Self::Json(err) => write!(f, "JSON serialization error: {err}"),
            Self::PromptMismatch {
                turn_index,
                expected,
                actual,
            } => write!(
                f,
                "turn {turn_index} expected prompt containing {expected:?}, got {actual:?}"
            ),
            Self::UnexpectedTurn {
                scripted_turns,
                prompt,
            } => write!(
                f,
                "received user prompt {prompt:?} after all {scripted_turns} scripted turns completed"
            ),
        }
    }
}

impl std::error::Error for RunError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io(err) => Some(err),
            Self::Json(err) => Some(err),
            Self::PromptMismatch { .. } | Self::UnexpectedTurn { .. } => None,
        }
    }
}

impl From<io::Error> for RunError {
    fn from(err: io::Error) -> Self {
        Self::Io(err)
    }
}

impl From<serde_json::Error> for RunError {
    fn from(err: serde_json::Error) -> Self {
        Self::Json(err)
    }
}

enum InboundEvent {
    Entry(StdinLogEntry),
    Eof,
    IoError(io::Error),
}

enum ActiveBlockKind {
    Text {
        accumulated: String,
    },
    Thinking {
        accumulated: String,
        signature: String,
    },
    /// An in-flight `tool_use` block whose input JSON is still streaming. If interrupted
    /// mid-stream, Claude closes the block without emitting a completed `assistant` `tool_use`.
    ToolUse,
}

struct ActiveBlock {
    index: usize,
    uuid: Option<String>,
    kind: ActiveBlockKind,
}

struct OpenAssistantMessage {
    message_id: String,
    next_block_index: usize,
    active_block: Option<ActiveBlock>,
}

#[derive(Debug, Clone)]
struct InterruptRequest {
    request_id: String,
    cancel_queued: bool,
}

enum ControlOutcome {
    Handled,
    Interrupt(InterruptRequest),
}

enum StepFlow {
    Continue,
    Interrupted(InterruptRequest),
    Exited(i32),
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum WaitKind {
    /// Timed delay: continues sleeping remaining wall-clock duration even after stdin EOF.
    Delay,
    /// Interrupt barrier: returns immediately once stdin reaches EOF because no interrupt can arrive.
    InterruptBarrier,
}

struct EngineContext<'a, W, E> {
    scenario: &'a Scenario,
    session_id: String,
    resumed: bool,
    include_partials: bool,
    replay_users: bool,
    stdout: W,
    stderr: E,
    rx: Receiver<InboundEvent>,
    queued_users: VecDeque<StdinLogEntry>,
    stdin_eof: bool,
    uuid_seq: u64,
    msg_seq: u64,
    last_text: Option<String>,
    /// The model and effort that `apply_flag_settings` last set.
    model: Option<String>,
    effort: Option<String>,
}

impl<'a, W: Write, E: Write> EngineContext<'a, W, E> {
    fn next_uuid(&mut self) -> String {
        self.uuid_seq += 1;
        format!("00000000-0000-4000-8000-{:012x}", self.uuid_seq)
    }

    fn next_message_id(&mut self) -> String {
        self.msg_seq += 1;
        format!("msg_{:04}", self.msg_seq)
    }

    fn write_stdout_json(&mut self, value: &Value) -> Result<(), RunError> {
        serde_json::to_writer(&mut self.stdout, value)?;
        self.stdout.write_all(b"\n")?;
        self.stdout.flush()?;
        Ok(())
    }

    fn write_stream_event(&mut self, message_id: &str, event: Value) -> Result<(), RunError> {
        if !self.include_partials {
            return Ok(());
        }
        let stream_uuid = self.next_uuid();
        self.write_stdout_json(&json!({
            "type": "stream_event",
            "event": event,
            "session_id": self.session_id,
            "parent_tool_use_id": null,
            "uuid": stream_uuid,
            "api_message_id": message_id,
        }))
    }

    fn write_assistant_snapshot(
        &mut self,
        message_id: &str,
        uuid: String,
        content: Value,
        aborted: bool,
        wire_tool_inputs: Option<Value>,
    ) -> Result<(), RunError> {
        let mut frame = json!({
            "type": "assistant",
            "message": {
                "id": message_id,
                "type": "message",
                "role": "assistant",
                "model": self.scenario.model,
                "content": content,
                "stop_reason": null,
                "stop_sequence": null,
                "usage": { "input_tokens": 10, "output_tokens": 10 }
            },
            "parent_tool_use_id": null,
            "session_id": self.session_id,
            "uuid": uuid,
        });
        if aborted {
            frame["aborted"] = Value::Bool(true);
        }
        if let Some(inputs) = wire_tool_inputs {
            frame["wire_tool_inputs"] = inputs;
        }
        self.write_stdout_json(&frame)
    }

    fn handle_initialize(&mut self, request_id: &str) -> Result<(), RunError> {
        if self.scenario.initialize.delay_ms > 0 {
            thread::sleep(Duration::from_millis(self.scenario.initialize.delay_ms));
        }
        let frame =
            build_initialize_response(self.scenario, request_id, &self.session_id, self.resumed);
        self.write_stdout_json(&frame)
    }

    fn send_interrupt_ack(&mut self, interrupt: &InterruptRequest) -> Result<(), RunError> {
        let mut response_body = json!({ "still_queued": [] });
        if interrupt.cancel_queued {
            let cancelled: Vec<String> = self
                .queued_users
                .drain(..)
                .map(|entry| queued_entry_id(&entry))
                .collect();
            response_body["cancelled"] = json!(cancelled);
        } else {
            let still_queued: Vec<String> = self.queued_users.iter().map(queued_entry_id).collect();
            response_body["still_queued"] = json!(still_queued);
        }
        self.write_stdout_json(&json!({
            "type": "control_response",
            "response": {
                "subtype": "success",
                "request_id": interrupt.request_id,
                "response": response_body,
            }
        }))
    }

    fn handle_control_request(
        &mut self,
        entry: &StdinLogEntry,
    ) -> Result<ControlOutcome, RunError> {
        let req_id = entry.request_id.as_deref().unwrap_or_default();
        match entry.control_subtype.as_deref() {
            Some("initialize") => {
                self.handle_initialize(req_id)?;
                Ok(ControlOutcome::Handled)
            }
            Some("interrupt") => {
                let cancel_queued = entry
                    .raw
                    .get("request")
                    .and_then(|r| r.get("cancel_queued"))
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                Ok(ControlOutcome::Interrupt(InterruptRequest {
                    request_id: req_id.to_owned(),
                    cancel_queued,
                }))
            }
            // What Stead's Claude adapter opens every session with, and changes its settings with.
            Some(
                subtype @ ("apply_flag_settings"
                | "get_settings"
                | "get_usage"
                | "set_permission_mode"),
            ) => {
                let request = &entry.raw["request"];
                let response = match subtype {
                    "get_usage" => json!({"session": {"total_cost_usd": 0}}),
                    "get_settings" => {
                        let model = self.model.as_ref().unwrap_or(&self.scenario.model);
                        json!({"applied": {"model": model, "effort": self.effort}})
                    }
                    "set_permission_mode" => json!({"mode": request["mode"]}),
                    _ => {
                        let set = |setting: &str| request["settings"][setting].as_str();
                        if let Some(model) = set("model") {
                            self.model = Some(model.to_owned());
                        }
                        if let Some(effort) = set("effortLevel") {
                            self.effort = Some(effort.to_owned());
                        }
                        json!({})
                    }
                };
                self.write_stdout_json(&json!({
                    "type": "control_response",
                    "response": {
                        "subtype": "success",
                        "request_id": req_id,
                        "response": response,
                    }
                }))?;
                Ok(ControlOutcome::Handled)
            }
            Some(other) => {
                self.write_stdout_json(&json!({
                    "type": "control_response",
                    "response": {
                        "subtype": "error",
                        "request_id": req_id,
                        "error": format!("unsupported control request subtype: {other}"),
                    }
                }))?;
                Ok(ControlOutcome::Handled)
            }
            None => Ok(ControlOutcome::Handled),
        }
    }

    fn wait_or_poll_mid_turn(
        &mut self,
        duration: Duration,
        kind: WaitKind,
    ) -> Result<StepFlow, RunError> {
        loop {
            match self.rx.try_recv() {
                Ok(InboundEvent::Entry(entry)) => {
                    if let Some(interrupt) = self.process_mid_turn_entry(entry)? {
                        return Ok(StepFlow::Interrupted(interrupt));
                    }
                }
                Ok(InboundEvent::Eof) | Err(mpsc::TryRecvError::Disconnected) => {
                    self.stdin_eof = true;
                    break;
                }
                Ok(InboundEvent::IoError(err)) => return Err(RunError::Io(err)),
                Err(mpsc::TryRecvError::Empty) => break,
            }
        }

        if duration.is_zero() {
            return Ok(StepFlow::Continue);
        }

        if self.stdin_eof {
            if kind == WaitKind::Delay {
                thread::sleep(duration);
            }
            return Ok(StepFlow::Continue);
        }

        let deadline = Instant::now() + duration;
        loop {
            let now = Instant::now();
            let Some(remaining) = deadline.checked_duration_since(now) else {
                return Ok(StepFlow::Continue);
            };
            if remaining.is_zero() {
                return Ok(StepFlow::Continue);
            }
            if self.stdin_eof {
                if kind == WaitKind::Delay {
                    thread::sleep(remaining);
                }
                return Ok(StepFlow::Continue);
            }
            match self.rx.recv_timeout(remaining) {
                Ok(InboundEvent::Entry(entry)) => {
                    if let Some(interrupt) = self.process_mid_turn_entry(entry)? {
                        return Ok(StepFlow::Interrupted(interrupt));
                    }
                }
                Ok(InboundEvent::Eof) | Err(RecvTimeoutError::Disconnected) => {
                    self.stdin_eof = true;
                    if kind == WaitKind::InterruptBarrier {
                        return Ok(StepFlow::Continue);
                    }
                }
                Ok(InboundEvent::IoError(err)) => return Err(RunError::Io(err)),
                Err(RecvTimeoutError::Timeout) => return Ok(StepFlow::Continue),
            }
        }
    }

    /// Returns once `path` exists, or after [`HOLD_TIMEOUT`].
    fn wait_for_file(&mut self, path: &Path) -> Result<StepFlow, RunError> {
        let deadline = Instant::now() + HOLD_TIMEOUT;
        while !path.exists() && Instant::now() < deadline {
            if let StepFlow::Interrupted(req) =
                self.wait_or_poll_mid_turn(Duration::from_millis(5), WaitKind::Delay)?
            {
                return Ok(StepFlow::Interrupted(req));
            }
        }
        Ok(StepFlow::Continue)
    }

    fn process_mid_turn_entry(
        &mut self,
        entry: StdinLogEntry,
    ) -> Result<Option<InterruptRequest>, RunError> {
        match entry.kind {
            StdinFrameKind::ControlRequest => match self.handle_control_request(&entry)? {
                ControlOutcome::Handled => Ok(None),
                ControlOutcome::Interrupt(req) => Ok(Some(req)),
            },
            StdinFrameKind::User => {
                self.queued_users.push_back(entry);
                Ok(None)
            }
            StdinFrameKind::KeepAlive
            | StdinFrameKind::ControlCancelRequest
            | StdinFrameKind::Other
            | StdinFrameKind::Malformed => Ok(None),
        }
    }

    fn ensure_message_open(
        &mut self,
        open: &mut Option<OpenAssistantMessage>,
        requested_id: Option<&str>,
    ) -> Result<(String, usize), RunError> {
        if let Some(current) = open {
            if requested_id.is_none() || requested_id == Some(current.message_id.as_str()) {
                let idx = current.next_block_index;
                current.next_block_index += 1;
                return Ok((current.message_id.clone(), idx));
            }
            let prev = open.take().unwrap();
            self.close_assistant_message(&prev.message_id, Some("end_turn"))?;
        }

        let message_id = requested_id
            .map(str::to_owned)
            .unwrap_or_else(|| self.next_message_id());
        self.write_stream_event(
            &message_id,
            json!({
                "type": "message_start",
                "message": {
                    "id": message_id,
                    "type": "message",
                    "role": "assistant",
                    "model": self.scenario.model,
                    "content": [],
                    "stop_reason": null,
                    "stop_sequence": null,
                    "usage": { "input_tokens": 10, "output_tokens": 1 }
                }
            }),
        )?;
        *open = Some(OpenAssistantMessage {
            message_id: message_id.clone(),
            next_block_index: 1,
            active_block: None,
        });
        Ok((message_id, 0))
    }

    fn close_assistant_message(
        &mut self,
        message_id: &str,
        stop_reason: Option<&str>,
    ) -> Result<(), RunError> {
        self.write_stream_event(
            message_id,
            json!({
                "type": "message_delta",
                "delta": { "stop_reason": stop_reason, "stop_sequence": null },
                "usage": { "output_tokens": 10 }
            }),
        )?;
        self.write_stream_event(message_id, json!({ "type": "message_stop" }))
    }

    fn abort_open_assistant_message(
        &mut self,
        open: &mut Option<OpenAssistantMessage>,
    ) -> Result<(), RunError> {
        let Some(mut msg) = open.take() else {
            return Ok(());
        };
        if let Some(block) = msg.active_block.take() {
            let partial_content = match block.kind {
                ActiveBlockKind::Text { accumulated } if !accumulated.is_empty() => {
                    Some(json!([{ "type": "text", "text": accumulated }]))
                }
                ActiveBlockKind::Thinking {
                    accumulated,
                    signature,
                } if !accumulated.is_empty() => Some(json!([{
                    "type": "thinking",
                    "thinking": accumulated,
                    "signature": signature,
                }])),
                ActiveBlockKind::Text { .. }
                | ActiveBlockKind::Thinking { .. }
                | ActiveBlockKind::ToolUse => None,
            };
            if let Some(content) = partial_content {
                let block_uuid = block.uuid.unwrap_or_else(|| self.next_uuid());
                self.write_assistant_snapshot(&msg.message_id, block_uuid, content, true, None)?;
            }
            self.write_stream_event(
                &msg.message_id,
                json!({
                    "type": "content_block_stop",
                    "index": block.index,
                }),
            )?;
        }
        self.close_assistant_message(&msg.message_id, None)
    }

    fn stream_text_block<'c, I>(
        &mut self,
        open_message: &mut Option<OpenAssistantMessage>,
        message_id: Option<&str>,
        uuid: Option<&str>,
        chunks: I,
        chunk_delay_ms: u64,
        hold: Option<&HoldSpec>,
    ) -> Result<StepFlow, RunError>
    where
        I: IntoIterator<Item = Cow<'c, str>>,
    {
        let (msg_id, block_idx) = self.ensure_message_open(open_message, message_id)?;
        self.write_stream_event(
            &msg_id,
            json!({
                "type": "content_block_start",
                "index": block_idx,
                "content_block": { "type": "text", "text": "" }
            }),
        )?;

        if let Some(open) = open_message.as_mut() {
            open.active_block = Some(ActiveBlock {
                index: block_idx,
                uuid: uuid.map(str::to_owned),
                kind: ActiveBlockKind::Text {
                    accumulated: String::new(),
                },
            });
        }

        for (chunk_idx, chunk) in chunks.into_iter().enumerate() {
            if let Some(hold) = hold.filter(|hold| hold.before_chunk == chunk_idx)
                && let StepFlow::Interrupted(req) = self.wait_for_file(&hold.until_exists)?
            {
                return Ok(StepFlow::Interrupted(req));
            }
            if let StepFlow::Interrupted(req) =
                self.wait_or_poll_mid_turn(Duration::from_millis(chunk_delay_ms), WaitKind::Delay)?
            {
                return Ok(StepFlow::Interrupted(req));
            }
            if let Some(open) = open_message.as_mut()
                && let Some(ActiveBlock {
                    kind: ActiveBlockKind::Text { accumulated },
                    ..
                }) = open.active_block.as_mut()
            {
                accumulated.push_str(&chunk);
            }
            self.write_stream_event(
                &msg_id,
                json!({
                    "type": "content_block_delta",
                    "index": block_idx,
                    "delta": { "type": "text_delta", "text": chunk.as_ref() }
                }),
            )?;
        }

        let accumulated = open_message
            .as_mut()
            .and_then(|o| o.active_block.take())
            .and_then(|b| match b.kind {
                ActiveBlockKind::Text { accumulated } => Some(accumulated),
                _ => None,
            })
            .unwrap_or_default();

        let block_uuid = uuid.map(str::to_owned).unwrap_or_else(|| self.next_uuid());
        self.write_assistant_snapshot(
            &msg_id,
            block_uuid,
            json!([{ "type": "text", "text": accumulated }]),
            false,
            None,
        )?;
        self.last_text = Some(accumulated);
        self.write_stream_event(
            &msg_id,
            json!({
                "type": "content_block_stop",
                "index": block_idx,
            }),
        )?;
        Ok(StepFlow::Continue)
    }

    fn execute_actions(
        &mut self,
        actions: &[Action],
        open_message: &mut Option<OpenAssistantMessage>,
        emitted_result: &mut bool,
    ) -> Result<StepFlow, RunError> {
        for action in actions {
            if let StepFlow::Interrupted(req) =
                self.wait_or_poll_mid_turn(Duration::ZERO, WaitKind::Delay)?
            {
                return Ok(StepFlow::Interrupted(req));
            }
            match action {
                Action::Delay { ms } => {
                    if let StepFlow::Interrupted(req) =
                        self.wait_or_poll_mid_turn(Duration::from_millis(*ms), WaitKind::Delay)?
                    {
                        return Ok(StepFlow::Interrupted(req));
                    }
                }
                Action::WaitForInterrupt { timeout_ms } => {
                    let wait = timeout_ms.unwrap_or(DEFAULT_WAIT_FOR_INTERRUPT_MS);
                    if let StepFlow::Interrupted(req) = self.wait_or_poll_mid_turn(
                        Duration::from_millis(wait),
                        WaitKind::InterruptBarrier,
                    )? {
                        return Ok(StepFlow::Interrupted(req));
                    }
                }
                Action::Text {
                    message_id,
                    uuid,
                    chunks,
                    chunk_delay_ms,
                } => {
                    if let StepFlow::Interrupted(req) = self.stream_text_block(
                        open_message,
                        message_id.as_deref(),
                        uuid.as_deref(),
                        chunks.iter().map(|s| Cow::Borrowed(s.as_str())),
                        *chunk_delay_ms,
                        None,
                    )? {
                        return Ok(StepFlow::Interrupted(req));
                    }
                }
                Action::TextBurst {
                    message_id,
                    uuid,
                    burst,
                } => {
                    if let StepFlow::Interrupted(req) = self.stream_text_block(
                        open_message,
                        message_id.as_deref(),
                        uuid.as_deref(),
                        burst.chunks(),
                        burst.chunk_delay_ms,
                        burst.hold.as_ref(),
                    )? {
                        return Ok(StepFlow::Interrupted(req));
                    }
                }
                Action::Thinking {
                    message_id,
                    uuid,
                    chunks,
                    signature,
                    chunk_delay_ms,
                } => {
                    let (msg_id, block_idx) =
                        self.ensure_message_open(open_message, message_id.as_deref())?;
                    let sig = signature.as_deref().unwrap_or("sig_fake");
                    self.write_stream_event(
                        &msg_id,
                        json!({
                            "type": "content_block_start",
                            "index": block_idx,
                            "content_block": { "type": "thinking", "thinking": "", "signature": "" }
                        }),
                    )?;
                    if let Some(open) = open_message.as_mut() {
                        open.active_block = Some(ActiveBlock {
                            index: block_idx,
                            uuid: uuid.clone(),
                            kind: ActiveBlockKind::Thinking {
                                accumulated: String::new(),
                                signature: sig.to_owned(),
                            },
                        });
                    }

                    for chunk in chunks {
                        if let StepFlow::Interrupted(req) = self.wait_or_poll_mid_turn(
                            Duration::from_millis(*chunk_delay_ms),
                            WaitKind::Delay,
                        )? {
                            return Ok(StepFlow::Interrupted(req));
                        }
                        if let Some(open) = open_message.as_mut()
                            && let Some(ActiveBlock {
                                kind: ActiveBlockKind::Thinking { accumulated, .. },
                                ..
                            }) = open.active_block.as_mut()
                        {
                            accumulated.push_str(chunk);
                        }
                        self.write_stream_event(
                            &msg_id,
                            json!({
                                "type": "content_block_delta",
                                "index": block_idx,
                                "delta": { "type": "thinking_delta", "thinking": chunk }
                            }),
                        )?;
                    }

                    let accumulated = open_message
                        .as_mut()
                        .and_then(|o| o.active_block.take())
                        .and_then(|b| match b.kind {
                            ActiveBlockKind::Thinking { accumulated, .. } => Some(accumulated),
                            _ => None,
                        })
                        .unwrap_or_default();

                    self.write_stream_event(
                        &msg_id,
                        json!({
                            "type": "content_block_delta",
                            "index": block_idx,
                            "delta": { "type": "signature_delta", "signature": sig }
                        }),
                    )?;

                    let block_uuid = uuid.clone().unwrap_or_else(|| self.next_uuid());
                    self.write_assistant_snapshot(
                        &msg_id,
                        block_uuid,
                        json!([{
                            "type": "thinking",
                            "thinking": accumulated,
                            "signature": sig,
                        }]),
                        false,
                        None,
                    )?;
                    self.write_stream_event(
                        &msg_id,
                        json!({
                            "type": "content_block_stop",
                            "index": block_idx,
                        }),
                    )?;
                }
                Action::ToolUse {
                    message_id,
                    uuid,
                    tool_use_id,
                    name,
                    input,
                    input_chunks,
                    chunk_delay_ms,
                } => {
                    let (msg_id, block_idx) =
                        self.ensure_message_open(open_message, message_id.as_deref())?;
                    self.write_stream_event(
                        &msg_id,
                        json!({
                            "type": "content_block_start",
                            "index": block_idx,
                            "content_block": {
                                "type": "tool_use",
                                "id": tool_use_id,
                                "name": name,
                                "input": {}
                            }
                        }),
                    )?;
                    if let Some(open) = open_message.as_mut() {
                        open.active_block = Some(ActiveBlock {
                            index: block_idx,
                            uuid: uuid.clone(),
                            kind: ActiveBlockKind::ToolUse,
                        });
                    }

                    let serialized_input;
                    let fragments: Vec<&str> = match input_chunks {
                        Some(chunks) => chunks.iter().map(String::as_str).collect(),
                        None => {
                            serialized_input = serde_json::to_string(input)?;
                            vec![serialized_input.as_str()]
                        }
                    };

                    for fragment in fragments {
                        if let StepFlow::Interrupted(req) = self.wait_or_poll_mid_turn(
                            Duration::from_millis(*chunk_delay_ms),
                            WaitKind::Delay,
                        )? {
                            return Ok(StepFlow::Interrupted(req));
                        }
                        self.write_stream_event(
                            &msg_id,
                            json!({
                                "type": "content_block_delta",
                                "index": block_idx,
                                "delta": {
                                    "type": "input_json_delta",
                                    "partial_json": fragment,
                                }
                            }),
                        )?;
                    }

                    if let Some(open) = open_message.as_mut() {
                        open.active_block = None;
                    }

                    let block_uuid = uuid.clone().unwrap_or_else(|| self.next_uuid());
                    self.write_assistant_snapshot(
                        &msg_id,
                        block_uuid,
                        json!([{
                            "type": "tool_use",
                            "id": tool_use_id,
                            "name": name,
                            "input": input,
                        }]),
                        false,
                        Some(json!({ tool_use_id: input })),
                    )?;
                    self.write_stream_event(
                        &msg_id,
                        json!({
                            "type": "content_block_stop",
                            "index": block_idx,
                        }),
                    )?;
                }
                Action::ToolResult {
                    uuid,
                    tool_use_id,
                    content,
                    is_error,
                    stdout,
                    stderr,
                } => {
                    if let Some(open) = open_message.take() {
                        self.close_assistant_message(&open.message_id, Some("tool_use"))?;
                    }
                    let result_uuid = uuid.clone().unwrap_or_else(|| self.next_uuid());
                    let default_stdout = content.as_str().unwrap_or_default();
                    self.write_stdout_json(&json!({
                        "type": "user",
                        "message": {
                            "role": "user",
                            "content": [{
                                "type": "tool_result",
                                "tool_use_id": tool_use_id,
                                "content": content,
                                "is_error": is_error,
                            }]
                        },
                        "parent_tool_use_id": null,
                        "session_id": self.session_id,
                        "uuid": result_uuid,
                        "tool_use_result": {
                            "stdout": stdout.as_deref().unwrap_or(default_stdout),
                            "stderr": stderr.as_deref().unwrap_or(""),
                            "interrupted": false,
                            "isImage": false,
                            "noOutputExpected": false,
                        }
                    }))?;
                }
                Action::RawJson { value } => {
                    self.write_stdout_json(value)?;
                }
                Action::Stderr { text } => {
                    self.stderr.write_all(text.as_bytes())?;
                    self.stderr.flush()?;
                }
                Action::Result(spec) => {
                    if let Some(open) = open_message.take() {
                        self.close_assistant_message(&open.message_id, Some("end_turn"))?;
                    }
                    self.emit_result(spec)?;
                    *emitted_result = true;
                }
                Action::Exit { code } => {
                    self.stdout.flush()?;
                    self.stderr.flush()?;
                    return Ok(StepFlow::Exited(*code));
                }
            }
        }
        Ok(StepFlow::Continue)
    }

    fn run_action_sequence_allowing_interrupts(
        &mut self,
        actions: &[Action],
        open_message: &mut Option<OpenAssistantMessage>,
        emitted_result: &mut bool,
    ) -> Result<Option<i32>, RunError> {
        let mut remaining = actions;
        while !remaining.is_empty() {
            match self.execute_actions(remaining, open_message, emitted_result)? {
                StepFlow::Exited(code) => return Ok(Some(code)),
                StepFlow::Continue => break,
                StepFlow::Interrupted(req) => {
                    self.send_interrupt_ack(&req)?;
                    self.abort_open_assistant_message(open_message)?;
                    remaining = &[];
                }
            }
        }
        if let Some(open) = open_message.take() {
            self.close_assistant_message(&open.message_id, None)?;
        }
        Ok(None)
    }

    fn run_next_turn(
        &mut self,
        turns: &mut VecDeque<(usize, &'a TurnSpec)>,
        user_entry: &StdinLogEntry,
    ) -> Result<Option<i32>, RunError> {
        let Some((turn_idx, turn_spec)) = turns.pop_front() else {
            return Err(RunError::UnexpectedTurn {
                scripted_turns: self.scenario.turns.len(),
                prompt: user_entry.prompt_text.clone().unwrap_or_default(),
            });
        };
        if let Some(code) = self.execute_turn(turn_idx, turn_spec, user_entry)? {
            return Ok(Some(code));
        }
        if self.scenario.exit_after_turns && turns.is_empty() {
            return Ok(Some(self.scenario.exit_code));
        }
        Ok(None)
    }

    fn execute_turn(
        &mut self,
        turn_index: usize,
        turn: &TurnSpec,
        user_entry: &StdinLogEntry,
    ) -> Result<Option<i32>, RunError> {
        let prompt = user_entry.prompt_text.as_deref().unwrap_or_default();
        if let Some(expected) = &turn.expect_prompt_contains
            && !prompt.contains(expected.as_str())
        {
            return Err(RunError::PromptMismatch {
                turn_index,
                expected: expected.clone(),
                actual: prompt.to_owned(),
            });
        }

        self.last_text = None;

        if self.scenario.emit_system_init {
            let init_uuid = self.next_uuid();
            self.write_stdout_json(&json!({
                "type": "system",
                "subtype": "init",
                "cwd": ".",
                "session_id": self.session_id,
                "tools": ["Bash", "Edit", "Read"],
                "mcp_servers": [],
                "model": self.scenario.model,
                "permissionMode": self.scenario.initialize.current_permission_mode,
                "slash_commands": ["compact", "clear"],
                "claude_code_version": self.scenario.claude_code_version,
                "capabilities": self.scenario.initialize.capabilities,
                "uuid": init_uuid,
            }))?;
        }

        if self.replay_users {
            let user_uuid = turn
                .user_uuid
                .clone()
                .or_else(|| {
                    user_entry
                        .raw
                        .get("uuid")
                        .and_then(Value::as_str)
                        .map(str::to_owned)
                })
                .unwrap_or_else(|| self.next_uuid());
            let message_obj = user_entry
                .raw
                .get("message")
                .cloned()
                .unwrap_or_else(|| json!({ "role": "user", "content": prompt }));
            self.write_stdout_json(&json!({
                "type": "user",
                "message": message_obj,
                "session_id": self.session_id,
                "parent_tool_use_id": null,
                "uuid": user_uuid,
                "isReplay": true,
            }))?;
        }

        let mut open_message: Option<OpenAssistantMessage> = None;
        let mut emitted_result = false;

        match self.execute_actions(&turn.actions, &mut open_message, &mut emitted_result)? {
            StepFlow::Exited(code) => return Ok(Some(code)),
            StepFlow::Continue => {
                if let Some(open) = open_message.take() {
                    self.close_assistant_message(&open.message_id, Some("end_turn"))?;
                }
                if !emitted_result {
                    let default_result = TurnResultSpec::default();
                    let result_spec = turn.result.as_ref().unwrap_or(&default_result);
                    self.emit_result(result_spec)?;
                }
            }
            StepFlow::Interrupted(req) => {
                self.send_interrupt_ack(&req)?;
                self.abort_open_assistant_message(&mut open_message)?;
                if !turn.on_interrupt.is_empty()
                    && let Some(code) = self.run_action_sequence_allowing_interrupts(
                        &turn.on_interrupt,
                        &mut open_message,
                        &mut emitted_result,
                    )?
                {
                    return Ok(Some(code));
                }
                if !emitted_result {
                    let interrupted_spec = TurnResultSpec {
                        outcome: TurnOutcomeSpec::Interrupted,
                        uuid: turn.result.as_ref().and_then(|r| r.uuid.clone()),
                        result: None,
                        error: turn.result.as_ref().and_then(|r| r.error.clone()),
                    };
                    self.emit_result(&interrupted_spec)?;
                }
            }
        }

        Ok(None)
    }

    fn emit_result(&mut self, spec: &TurnResultSpec) -> Result<(), RunError> {
        let result_uuid = spec.uuid.clone().unwrap_or_else(|| self.next_uuid());
        let frame = match spec.outcome {
            TurnOutcomeSpec::Completed => {
                let text = spec
                    .result
                    .clone()
                    .or_else(|| self.last_text.clone())
                    .unwrap_or_default();
                json!({
                    "type": "result",
                    "subtype": "success",
                    "is_error": false,
                    "terminal_reason": "completed",
                    "stop_reason": "end_turn",
                    "result": text,
                    "session_id": self.session_id,
                    "uuid": result_uuid,
                    "duration_ms": 10,
                    "duration_api_ms": 5,
                    "num_turns": 1,
                    "total_cost_usd": 0.0,
                    "usage": {
                        "input_tokens": 10,
                        "cache_creation_input_tokens": 0,
                        "cache_read_input_tokens": 0,
                        "output_tokens": 10,
                    },
                })
            }
            TurnOutcomeSpec::Failed => {
                let err = spec
                    .error
                    .clone()
                    .unwrap_or_else(|| "simulated execution failure".to_owned());
                json!({
                    "type": "result",
                    "subtype": "error_during_execution",
                    "is_error": true,
                    "terminal_reason": "api_error",
                    "stop_reason": null,
                    "errors": [err],
                    "result": err,
                    "session_id": self.session_id,
                    "uuid": result_uuid,
                    "duration_ms": 10,
                    "duration_api_ms": 0,
                    "num_turns": 1,
                    "total_cost_usd": 0.0,
                    "usage": {
                        "input_tokens": 0,
                        "cache_creation_input_tokens": 0,
                        "cache_read_input_tokens": 0,
                        "output_tokens": 0,
                    },
                })
            }
            TurnOutcomeSpec::Interrupted => {
                let err = spec
                    .error
                    .clone()
                    .unwrap_or_else(|| "[Request interrupted by user]".to_owned());
                json!({
                    "type": "result",
                    "subtype": "error_during_execution",
                    "is_error": true,
                    "terminal_reason": "aborted_streaming",
                    "stop_reason": null,
                    "errors": [err],
                    "session_id": self.session_id,
                    "uuid": result_uuid,
                    "duration_ms": 10,
                    "duration_api_ms": 0,
                    "num_turns": 1,
                    "total_cost_usd": 0.0,
                    "usage": {
                        "input_tokens": 0,
                        "cache_creation_input_tokens": 0,
                        "cache_read_input_tokens": 0,
                        "output_tokens": 0,
                    },
                })
            }
        };
        self.write_stdout_json(&frame)
    }
}

/// Runs `scenario` with `cli` and `env` over the supplied byte streams, returning the exit code.
pub fn run<R, W, E>(
    cli: &CliOptions,
    scenario: &Scenario,
    env: &BTreeMap<String, String>,
    stdin: R,
    stdout: W,
    stderr: E,
) -> Result<i32, RunError>
where
    R: Read + Send + 'static,
    W: Write,
    E: Write,
{
    let resolved_session = cli.resolve_session(scenario);
    let include_partials = scenario
        .include_partial_messages
        .unwrap_or(!cli.print_mode || cli.include_partial_messages);
    let replay_users = scenario
        .replay_user_messages
        .unwrap_or(!cli.print_mode || cli.replay_user_messages);

    let mut logger = match cli.resolve_stdin_log(scenario, env) {
        Some(path) => Some(StdinLogger::open(&path)?),
        None => None,
    };

    let (tx, rx) = mpsc::channel::<InboundEvent>();
    thread::spawn(move || {
        let reader = BufReader::new(stdin);
        let mut local_seq = 0_u64;
        for line_res in reader.lines() {
            match line_res {
                Ok(line) => {
                    if line.trim().is_empty() {
                        continue;
                    }
                    let entry = match &mut logger {
                        Some(log) => match log.record_line(&line) {
                            Ok(entry) => entry,
                            Err(err) => {
                                let _ = tx.send(InboundEvent::IoError(err));
                                return;
                            }
                        },
                        None => {
                            let e = StdinLogEntry::from_line(local_seq, &line);
                            local_seq += 1;
                            e
                        }
                    };
                    if tx.send(InboundEvent::Entry(entry)).is_err() {
                        return;
                    }
                }
                Err(err) => {
                    let _ = tx.send(InboundEvent::IoError(err));
                    return;
                }
            }
        }
        let _ = tx.send(InboundEvent::Eof);
    });

    let mut ctx = EngineContext {
        scenario,
        session_id: resolved_session.id,
        resumed: resolved_session.resumed,
        include_partials,
        replay_users,
        stdout,
        stderr,
        rx,
        queued_users: VecDeque::new(),
        stdin_eof: false,
        uuid_seq: 0,
        msg_seq: 0,
        last_text: None,
        model: None,
        effort: None,
    };

    if !scenario.on_start.is_empty() {
        let mut open_message = None;
        let mut emitted_result = false;
        if let Some(code) = ctx.run_action_sequence_allowing_interrupts(
            &scenario.on_start,
            &mut open_message,
            &mut emitted_result,
        )? {
            return Ok(code);
        }
    }

    let mut turns: VecDeque<(usize, &TurnSpec)> = scenario.turns.iter().enumerate().collect();

    loop {
        if let Some(user_entry) = ctx.queued_users.pop_front() {
            if let Some(code) = ctx.run_next_turn(&mut turns, &user_entry)? {
                return Ok(code);
            }
            continue;
        }

        if ctx.stdin_eof {
            break;
        }

        let Ok(event) = ctx.rx.recv() else {
            break;
        };

        match event {
            InboundEvent::Eof => break,
            InboundEvent::IoError(err) => return Err(RunError::Io(err)),
            InboundEvent::Entry(entry) => match entry.kind {
                StdinFrameKind::ControlRequest => {
                    if let ControlOutcome::Interrupt(req) = ctx.handle_control_request(&entry)? {
                        ctx.send_interrupt_ack(&req)?;
                    }
                }
                StdinFrameKind::User => {
                    if let Some(code) = ctx.run_next_turn(&mut turns, &entry)? {
                        return Ok(code);
                    }
                }
                StdinFrameKind::KeepAlive
                | StdinFrameKind::ControlCancelRequest
                | StdinFrameKind::Other
                | StdinFrameKind::Malformed => {}
            },
        }
    }

    Ok(scenario.exit_code)
}

fn queued_entry_id(entry: &StdinLogEntry) -> String {
    entry
        .raw
        .get("uuid")
        .and_then(Value::as_str)
        .map(str::to_owned)
        .unwrap_or_else(|| format!("queued_{}", entry.seq))
}

fn build_initialize_response(
    scenario: &Scenario,
    request_id: &str,
    session_id: &str,
    resumed: bool,
) -> Value {
    if let Some(error) = &scenario.initialize.error {
        return json!({
            "type": "control_response",
            "response": {
                "subtype": "error",
                "request_id": request_id,
                "error": error,
            }
        });
    }
    json!({
        "type": "control_response",
        "response": {
            "subtype": "success",
            "request_id": request_id,
            "response": {
                "claude_code_version": scenario.claude_code_version,
                "session_id": session_id,
                "resumed": resumed,
                "current_permission_mode": scenario.initialize.current_permission_mode,
                "commands": scenario.initialize.commands,
                "models": scenario.initialize.models,
                "agents": ["claude"],
                "account": {},
                "output_style": "default",
                "available_output_styles": ["default"],
                "fast_mode_state": "off",
                "capabilities": scenario.initialize.capabilities,
            },
            "pending_permission_requests": [],
            "pending_user_dialog_requests": [],
        }
    })
}
