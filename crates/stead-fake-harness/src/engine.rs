//! Deterministic execution engine for `stead-fake-harness` scenarios.

use std::borrow::Cow;
use std::collections::{BTreeMap, VecDeque};
use std::fmt;
use std::io::{self, BufRead, BufReader, Read, Write};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError};
use std::thread;
use std::time::{Duration, Instant};

use serde_json::{Value, json};

use crate::cli::CliOptions;
use crate::log::{StdinFrameKind, StdinLogEntry, StdinLogger};
use crate::scenario::{Action, Scenario, TurnOutcomeSpec, TurnResultSpec, TurnSpec};

/// Default timeout in milliseconds for [`Action::WaitForInterrupt`] when unspecified.
const DEFAULT_WAIT_FOR_INTERRUPT_MS: u64 = 30_000;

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
    ToolUse {
        tool_use_id: String,
        name: String,
        input: Value,
    },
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

enum StepFlow {
    Continue,
    Interrupted(String),
    Exited(i32),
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

    fn handle_initialize(&mut self, request_id: &str) -> Result<(), RunError> {
        if self.scenario.initialize.delay_ms > 0 {
            thread::sleep(Duration::from_millis(self.scenario.initialize.delay_ms));
        }
        let frame =
            build_initialize_response(self.scenario, request_id, &self.session_id, self.resumed);
        self.write_stdout_json(&frame)
    }

    fn send_interrupt_ack(
        &mut self,
        request_id: &str,
        cancel_queued: bool,
    ) -> Result<(), RunError> {
        if cancel_queued {
            self.queued_users.clear();
        }
        self.write_stdout_json(&json!({
            "type": "control_response",
            "response": {
                "subtype": "success",
                "request_id": request_id,
                "response": {
                    "still_queued": [],
                }
            }
        }))
    }

    fn handle_non_turn_control(
        &mut self,
        entry: &StdinLogEntry,
    ) -> Result<Option<String>, RunError> {
        let req_id = entry.request_id.as_deref().unwrap_or_default();
        match entry.control_subtype.as_deref() {
            Some("initialize") => {
                self.handle_initialize(req_id)?;
                Ok(None)
            }
            Some("interrupt") => {
                let cancel_queued = entry
                    .raw
                    .get("request")
                    .and_then(|r| r.get("cancel_queued"))
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                if cancel_queued {
                    self.queued_users.clear();
                }
                Ok(Some(req_id.to_owned()))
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
                Ok(None)
            }
            None => Ok(None),
        }
    }

    /// Polls stdin for up to `duration` during an active Turn, handling non-interrupt traffic
    /// and returning `StepFlow::Interrupted(request_id)` immediately if an `interrupt` arrives.
    fn wait_or_poll_mid_turn(&mut self, duration: Duration) -> Result<StepFlow, RunError> {
        // Always drain any already-arrived events first so 0ms bursts still honor interrupts.
        loop {
            match self.rx.try_recv() {
                Ok(InboundEvent::Entry(entry)) => {
                    if let Some(req_id) = self.process_mid_turn_entry(entry)? {
                        return Ok(StepFlow::Interrupted(req_id));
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
            thread::sleep(duration);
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
                thread::sleep(remaining);
                return Ok(StepFlow::Continue);
            }
            match self.rx.recv_timeout(remaining) {
                Ok(InboundEvent::Entry(entry)) => {
                    if let Some(req_id) = self.process_mid_turn_entry(entry)? {
                        return Ok(StepFlow::Interrupted(req_id));
                    }
                }
                Ok(InboundEvent::Eof) | Err(RecvTimeoutError::Disconnected) => {
                    self.stdin_eof = true;
                }
                Ok(InboundEvent::IoError(err)) => return Err(RunError::Io(err)),
                Err(RecvTimeoutError::Timeout) => return Ok(StepFlow::Continue),
            }
        }
    }

    fn process_mid_turn_entry(&mut self, entry: StdinLogEntry) -> Result<Option<String>, RunError> {
        match entry.kind {
            StdinFrameKind::ControlRequest => self.handle_non_turn_control(&entry),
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
        if self.include_partials {
            let stream_uuid = self.next_uuid();
            let frame = json!({
                "type": "stream_event",
                "event": {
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
                },
                "session_id": self.session_id,
                "parent_tool_use_id": null,
                "uuid": stream_uuid,
                "api_message_id": message_id,
            });
            self.write_stdout_json(&frame)?;
        }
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
        if self.include_partials {
            let delta_uuid = self.next_uuid();
            self.write_stdout_json(&json!({
                "type": "stream_event",
                "event": {
                    "type": "message_delta",
                    "delta": { "stop_reason": stop_reason, "stop_sequence": null },
                    "usage": { "output_tokens": 10 }
                },
                "session_id": self.session_id,
                "parent_tool_use_id": null,
                "uuid": delta_uuid,
                "api_message_id": message_id,
            }))?;
            let stop_uuid = self.next_uuid();
            self.write_stdout_json(&json!({
                "type": "stream_event",
                "event": { "type": "message_stop" },
                "session_id": self.session_id,
                "parent_tool_use_id": null,
                "uuid": stop_uuid,
                "api_message_id": message_id,
            }))?;
        }
        Ok(())
    }

    fn abort_open_assistant_message(
        &mut self,
        open: &mut Option<OpenAssistantMessage>,
    ) -> Result<(), RunError> {
        let Some(mut msg) = open.take() else {
            return Ok(());
        };
        if let Some(block) = msg.active_block.take() {
            let block_uuid = block.uuid.unwrap_or_else(|| self.next_uuid());
            let content = match block.kind {
                ActiveBlockKind::Text { accumulated } => {
                    json!([{ "type": "text", "text": accumulated }])
                }
                ActiveBlockKind::Thinking {
                    accumulated,
                    signature,
                } => {
                    json!([{
                        "type": "thinking",
                        "thinking": accumulated,
                        "signature": signature,
                    }])
                }
                ActiveBlockKind::ToolUse {
                    tool_use_id,
                    name,
                    input,
                } => {
                    json!([{
                        "type": "tool_use",
                        "id": tool_use_id,
                        "name": name,
                        "input": input,
                    }])
                }
            };
            self.write_stdout_json(&json!({
                "type": "assistant",
                "message": {
                    "id": msg.message_id,
                    "type": "message",
                    "role": "assistant",
                    "model": self.scenario.model,
                    "content": content,
                    "stop_reason": null,
                    "stop_sequence": null,
                    "usage": { "input_tokens": 10, "output_tokens": 1 }
                },
                "parent_tool_use_id": null,
                "session_id": self.session_id,
                "uuid": block_uuid,
                "aborted": true,
            }))?;
            if self.include_partials {
                let stop_uuid = self.next_uuid();
                self.write_stdout_json(&json!({
                    "type": "stream_event",
                    "event": {
                        "type": "content_block_stop",
                        "index": block.index,
                    },
                    "session_id": self.session_id,
                    "parent_tool_use_id": null,
                    "uuid": stop_uuid,
                    "api_message_id": msg.message_id,
                }))?;
            }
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
    ) -> Result<StepFlow, RunError>
    where
        I: IntoIterator<Item = Cow<'c, str>>,
    {
        let (msg_id, block_idx) = self.ensure_message_open(open_message, message_id)?;
        if self.include_partials {
            let start_uuid = self.next_uuid();
            self.write_stdout_json(&json!({
                "type": "stream_event",
                "event": {
                    "type": "content_block_start",
                    "index": block_idx,
                    "content_block": { "type": "text", "text": "" }
                },
                "session_id": self.session_id,
                "parent_tool_use_id": null,
                "uuid": start_uuid,
                "api_message_id": msg_id,
            }))?;
        }

        if let Some(open) = open_message.as_mut() {
            open.active_block = Some(ActiveBlock {
                index: block_idx,
                uuid: uuid.map(str::to_owned),
                kind: ActiveBlockKind::Text {
                    accumulated: String::new(),
                },
            });
        }

        for chunk in chunks {
            if let StepFlow::Interrupted(req_id) =
                self.wait_or_poll_mid_turn(Duration::from_millis(chunk_delay_ms))?
            {
                return Ok(StepFlow::Interrupted(req_id));
            }
            if let Some(open) = open_message.as_mut()
                && let Some(ActiveBlock {
                    kind: ActiveBlockKind::Text { accumulated },
                    ..
                }) = open.active_block.as_mut()
            {
                accumulated.push_str(&chunk);
            }
            if self.include_partials {
                let delta_uuid = self.next_uuid();
                self.write_stdout_json(&json!({
                    "type": "stream_event",
                    "event": {
                        "type": "content_block_delta",
                        "index": block_idx,
                        "delta": { "type": "text_delta", "text": chunk.as_ref() }
                    },
                    "session_id": self.session_id,
                    "parent_tool_use_id": null,
                    "uuid": delta_uuid,
                    "api_message_id": msg_id,
                }))?;
            }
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
        self.write_stdout_json(&json!({
            "type": "assistant",
            "message": {
                "id": msg_id,
                "type": "message",
                "role": "assistant",
                "model": self.scenario.model,
                "content": [{ "type": "text", "text": accumulated }],
                "stop_reason": null,
                "stop_sequence": null,
                "usage": { "input_tokens": 10, "output_tokens": 10 }
            },
            "parent_tool_use_id": null,
            "session_id": self.session_id,
            "uuid": block_uuid,
        }))?;
        self.last_text = Some(accumulated);

        if self.include_partials {
            let stop_uuid = self.next_uuid();
            self.write_stdout_json(&json!({
                "type": "stream_event",
                "event": {
                    "type": "content_block_stop",
                    "index": block_idx,
                },
                "session_id": self.session_id,
                "parent_tool_use_id": null,
                "uuid": stop_uuid,
                "api_message_id": msg_id,
            }))?;
        }
        Ok(StepFlow::Continue)
    }

    #[allow(clippy::too_many_arguments)]
    fn stream_tool_progress<'c, I>(
        &mut self,
        open_message: &mut Option<OpenAssistantMessage>,
        single_uuid: Option<&str>,
        tool_use_id: &str,
        tool_name: &str,
        chunks: I,
        is_single: bool,
        chunk_delay_ms: u64,
    ) -> Result<StepFlow, RunError>
    where
        I: IntoIterator<Item = Cow<'c, str>>,
    {
        if let Some(open) = open_message.take() {
            self.close_assistant_message(&open.message_id, Some("tool_use"))?;
        }
        for (idx, chunk) in chunks.into_iter().enumerate() {
            if let StepFlow::Interrupted(req_id) =
                self.wait_or_poll_mid_turn(Duration::from_millis(chunk_delay_ms))?
            {
                return Ok(StepFlow::Interrupted(req_id));
            }
            let progress_uuid = if idx == 0 && is_single {
                single_uuid
                    .map(str::to_owned)
                    .unwrap_or_else(|| self.next_uuid())
            } else {
                self.next_uuid()
            };
            self.write_stdout_json(&json!({
                "type": "tool_progress",
                "tool_use_id": tool_use_id,
                "tool_name": tool_name,
                "parent_tool_use_id": null,
                "elapsed_time_seconds": idx + 1,
                "output": chunk.as_ref(),
                "content": chunk.as_ref(),
                "session_id": self.session_id,
                "uuid": progress_uuid,
            }))?;
        }
        Ok(StepFlow::Continue)
    }

    fn execute_actions(
        &mut self,
        actions: &[Action],
        open_message: &mut Option<OpenAssistantMessage>,
        emitted_result: &mut bool,
    ) -> Result<StepFlow, RunError> {
        for action in actions {
            if let StepFlow::Interrupted(req_id) = self.wait_or_poll_mid_turn(Duration::ZERO)? {
                return Ok(StepFlow::Interrupted(req_id));
            }
            match action {
                Action::Delay { ms } => {
                    if let StepFlow::Interrupted(req_id) =
                        self.wait_or_poll_mid_turn(Duration::from_millis(*ms))?
                    {
                        return Ok(StepFlow::Interrupted(req_id));
                    }
                }
                Action::WaitForInterrupt { timeout_ms } => {
                    let wait = timeout_ms.unwrap_or(DEFAULT_WAIT_FOR_INTERRUPT_MS);
                    if let StepFlow::Interrupted(req_id) =
                        self.wait_or_poll_mid_turn(Duration::from_millis(wait))?
                    {
                        return Ok(StepFlow::Interrupted(req_id));
                    }
                }
                Action::Text {
                    message_id,
                    uuid,
                    chunks,
                    chunk_delay_ms,
                } => {
                    if let StepFlow::Interrupted(req_id) = self.stream_text_block(
                        open_message,
                        message_id.as_deref(),
                        uuid.as_deref(),
                        chunks.iter().map(|s| Cow::Borrowed(s.as_str())),
                        *chunk_delay_ms,
                    )? {
                        return Ok(StepFlow::Interrupted(req_id));
                    }
                }
                Action::TextBurst {
                    message_id,
                    uuid,
                    chunk_count,
                    chunk_text,
                    indexed,
                    chunk_delay_ms,
                } => {
                    let iter = (0..*chunk_count).map(|idx| {
                        if *indexed {
                            Cow::Owned(format!("{chunk_text}{idx}"))
                        } else {
                            Cow::Borrowed(chunk_text.as_str())
                        }
                    });
                    if let StepFlow::Interrupted(req_id) = self.stream_text_block(
                        open_message,
                        message_id.as_deref(),
                        uuid.as_deref(),
                        iter,
                        *chunk_delay_ms,
                    )? {
                        return Ok(StepFlow::Interrupted(req_id));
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
                    if self.include_partials {
                        let start_uuid = self.next_uuid();
                        self.write_stdout_json(&json!({
                            "type": "stream_event",
                            "event": {
                                "type": "content_block_start",
                                "index": block_idx,
                                "content_block": { "type": "thinking", "thinking": "", "signature": "" }
                            },
                            "session_id": self.session_id,
                            "parent_tool_use_id": null,
                            "uuid": start_uuid,
                            "api_message_id": msg_id,
                        }))?;
                    }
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
                        if let StepFlow::Interrupted(req_id) =
                            self.wait_or_poll_mid_turn(Duration::from_millis(*chunk_delay_ms))?
                        {
                            return Ok(StepFlow::Interrupted(req_id));
                        }
                        if let Some(open) = open_message.as_mut()
                            && let Some(ActiveBlock {
                                kind: ActiveBlockKind::Thinking { accumulated, .. },
                                ..
                            }) = open.active_block.as_mut()
                        {
                            accumulated.push_str(chunk);
                        }
                        if self.include_partials {
                            let delta_uuid = self.next_uuid();
                            self.write_stdout_json(&json!({
                                "type": "stream_event",
                                "event": {
                                    "type": "content_block_delta",
                                    "index": block_idx,
                                    "delta": { "type": "thinking_delta", "thinking": chunk }
                                },
                                "session_id": self.session_id,
                                "parent_tool_use_id": null,
                                "uuid": delta_uuid,
                                "api_message_id": msg_id,
                            }))?;
                        }
                    }

                    let accumulated = open_message
                        .as_mut()
                        .and_then(|o| o.active_block.take())
                        .and_then(|b| match b.kind {
                            ActiveBlockKind::Thinking { accumulated, .. } => Some(accumulated),
                            _ => None,
                        })
                        .unwrap_or_default();

                    if self.include_partials {
                        let sig_uuid = self.next_uuid();
                        self.write_stdout_json(&json!({
                            "type": "stream_event",
                            "event": {
                                "type": "content_block_delta",
                                "index": block_idx,
                                "delta": { "type": "signature_delta", "signature": sig }
                            },
                            "session_id": self.session_id,
                            "parent_tool_use_id": null,
                            "uuid": sig_uuid,
                            "api_message_id": msg_id,
                        }))?;
                    }

                    let block_uuid = uuid.clone().unwrap_or_else(|| self.next_uuid());
                    self.write_stdout_json(&json!({
                        "type": "assistant",
                        "message": {
                            "id": msg_id,
                            "type": "message",
                            "role": "assistant",
                            "model": self.scenario.model,
                            "content": [{
                                "type": "thinking",
                                "thinking": accumulated,
                                "signature": sig,
                            }],
                            "stop_reason": null,
                            "stop_sequence": null,
                            "usage": { "input_tokens": 10, "output_tokens": 10 }
                        },
                        "parent_tool_use_id": null,
                        "session_id": self.session_id,
                        "uuid": block_uuid,
                    }))?;

                    if self.include_partials {
                        let stop_uuid = self.next_uuid();
                        self.write_stdout_json(&json!({
                            "type": "stream_event",
                            "event": {
                                "type": "content_block_stop",
                                "index": block_idx,
                            },
                            "session_id": self.session_id,
                            "parent_tool_use_id": null,
                            "uuid": stop_uuid,
                            "api_message_id": msg_id,
                        }))?;
                    }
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
                    if self.include_partials {
                        let start_uuid = self.next_uuid();
                        self.write_stdout_json(&json!({
                            "type": "stream_event",
                            "event": {
                                "type": "content_block_start",
                                "index": block_idx,
                                "content_block": {
                                    "type": "tool_use",
                                    "id": tool_use_id,
                                    "name": name,
                                    "input": {}
                                }
                            },
                            "session_id": self.session_id,
                            "parent_tool_use_id": null,
                            "uuid": start_uuid,
                            "api_message_id": msg_id,
                        }))?;
                    }
                    if let Some(open) = open_message.as_mut() {
                        open.active_block = Some(ActiveBlock {
                            index: block_idx,
                            uuid: uuid.clone(),
                            kind: ActiveBlockKind::ToolUse {
                                tool_use_id: tool_use_id.clone(),
                                name: name.clone(),
                                input: input.clone(),
                            },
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
                        if let StepFlow::Interrupted(req_id) =
                            self.wait_or_poll_mid_turn(Duration::from_millis(*chunk_delay_ms))?
                        {
                            return Ok(StepFlow::Interrupted(req_id));
                        }
                        if self.include_partials {
                            let delta_uuid = self.next_uuid();
                            self.write_stdout_json(&json!({
                                "type": "stream_event",
                                "event": {
                                    "type": "content_block_delta",
                                    "index": block_idx,
                                    "delta": {
                                        "type": "input_json_delta",
                                        "partial_json": fragment,
                                    }
                                },
                                "session_id": self.session_id,
                                "parent_tool_use_id": null,
                                "uuid": delta_uuid,
                                "api_message_id": msg_id,
                            }))?;
                        }
                    }

                    if let Some(open) = open_message.as_mut() {
                        open.active_block = None;
                    }

                    let block_uuid = uuid.clone().unwrap_or_else(|| self.next_uuid());
                    self.write_stdout_json(&json!({
                        "type": "assistant",
                        "message": {
                            "id": msg_id,
                            "type": "message",
                            "role": "assistant",
                            "model": self.scenario.model,
                            "content": [{
                                "type": "tool_use",
                                "id": tool_use_id,
                                "name": name,
                                "input": input,
                            }],
                            "stop_reason": null,
                            "stop_sequence": null,
                            "usage": { "input_tokens": 10, "output_tokens": 10 }
                        },
                        "parent_tool_use_id": null,
                        "session_id": self.session_id,
                        "uuid": block_uuid,
                        "wire_tool_inputs": { tool_use_id: input },
                    }))?;

                    if self.include_partials {
                        let stop_uuid = self.next_uuid();
                        self.write_stdout_json(&json!({
                            "type": "stream_event",
                            "event": {
                                "type": "content_block_stop",
                                "index": block_idx,
                            },
                            "session_id": self.session_id,
                            "parent_tool_use_id": null,
                            "uuid": stop_uuid,
                            "api_message_id": msg_id,
                        }))?;
                    }
                }
                Action::ToolProgress {
                    uuid,
                    tool_use_id,
                    tool_name,
                    chunks,
                    chunk_delay_ms,
                } => {
                    if let StepFlow::Interrupted(req_id) = self.stream_tool_progress(
                        open_message,
                        uuid.as_deref(),
                        tool_use_id,
                        tool_name,
                        chunks.iter().map(|s| Cow::Borrowed(s.as_str())),
                        chunks.len() == 1,
                        *chunk_delay_ms,
                    )? {
                        return Ok(StepFlow::Interrupted(req_id));
                    }
                }
                Action::ToolOutputBurst {
                    tool_use_id,
                    tool_name,
                    chunk_count,
                    chunk_text,
                    indexed,
                    chunk_delay_ms,
                } => {
                    let iter = (0..*chunk_count).map(|idx| {
                        if *indexed {
                            Cow::Owned(format!("{chunk_text}{idx}"))
                        } else {
                            Cow::Borrowed(chunk_text.as_str())
                        }
                    });
                    if let StepFlow::Interrupted(req_id) = self.stream_tool_progress(
                        open_message,
                        None,
                        tool_use_id,
                        tool_name,
                        iter,
                        false,
                        *chunk_delay_ms,
                    )? {
                        return Ok(StepFlow::Interrupted(req_id));
                    }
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
            StepFlow::Interrupted(req_id) => {
                self.send_interrupt_ack(&req_id, false)?;
                self.abort_open_assistant_message(&mut open_message)?;
                if !turn.on_interrupt.is_empty() {
                    if let StepFlow::Exited(code) = self.execute_actions(
                        &turn.on_interrupt,
                        &mut open_message,
                        &mut emitted_result,
                    )? {
                        return Ok(Some(code));
                    }
                    if let Some(open) = open_message.take() {
                        self.close_assistant_message(&open.message_id, None)?;
                    }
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
    let (session_id, resumed) = cli.effective_session(scenario);
    let include_partials = scenario
        .include_partial_messages
        .unwrap_or(!cli.print_mode || cli.include_partial_messages);
    let replay_users = scenario
        .replay_user_messages
        .unwrap_or(!cli.print_mode || cli.replay_user_messages);

    let mut logger = match cli.effective_stdin_log(scenario, env) {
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
        session_id,
        resumed,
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
    };

    if !scenario.on_start.is_empty() {
        let mut open_message = None;
        let mut emitted_result = false;
        match ctx.execute_actions(&scenario.on_start, &mut open_message, &mut emitted_result)? {
            StepFlow::Exited(code) => return Ok(code),
            StepFlow::Interrupted(req_id) => {
                ctx.send_interrupt_ack(&req_id, false)?;
                ctx.abort_open_assistant_message(&mut open_message)?;
            }
            StepFlow::Continue => {
                if let Some(open) = open_message.take() {
                    ctx.close_assistant_message(&open.message_id, Some("end_turn"))?;
                }
            }
        }
    }

    let mut turns: VecDeque<(usize, &TurnSpec)> = scenario.turns.iter().enumerate().collect();

    loop {
        if let Some(user_entry) = ctx.queued_users.pop_front() {
            let Some((turn_idx, turn_spec)) = turns.pop_front() else {
                return Err(RunError::UnexpectedTurn {
                    scripted_turns: scenario.turns.len(),
                    prompt: user_entry.prompt_text.unwrap_or_default(),
                });
            };
            if let Some(code) = ctx.execute_turn(turn_idx, turn_spec, &user_entry)? {
                return Ok(code);
            }
            if scenario.exit_after_turns && turns.is_empty() {
                return Ok(scenario.exit_code);
            }
            continue;
        }

        if ctx.stdin_eof {
            break;
        }

        let event = match ctx.rx.recv() {
            Ok(ev) => ev,
            Err(_) => break,
        };

        match event {
            InboundEvent::Eof => break,
            InboundEvent::IoError(err) => return Err(RunError::Io(err)),
            InboundEvent::Entry(entry) => match entry.kind {
                StdinFrameKind::ControlRequest => {
                    if let Some(req_id) = ctx.handle_non_turn_control(&entry)? {
                        ctx.send_interrupt_ack(&req_id, false)?;
                    }
                }
                StdinFrameKind::User => {
                    let Some((turn_idx, turn_spec)) = turns.pop_front() else {
                        return Err(RunError::UnexpectedTurn {
                            scripted_turns: scenario.turns.len(),
                            prompt: entry.prompt_text.unwrap_or_default(),
                        });
                    };
                    if let Some(code) = ctx.execute_turn(turn_idx, turn_spec, &entry)? {
                        return Ok(code);
                    }
                    if scenario.exit_after_turns && turns.is_empty() {
                        return Ok(scenario.exit_code);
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
