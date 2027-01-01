//! Deterministic execution engine for `stead-fake-harness` scenarios.

use std::borrow::Cow;
use std::collections::{BTreeMap, VecDeque};
use std::fmt;
use std::io::{self, BufRead, BufReader, Read, Write};
use std::path::Path;
use std::sync::mpsc::{self, Receiver, RecvTimeoutError};
use std::thread;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::cli::CliOptions;
use crate::log::{StdinFrameKind, StdinLogEntry, StdinLogger, record_launch};
use crate::mcp;
use crate::scenario::{
    Action, ApprovalSpec, HoldSpec, McpCallSpec, ModelOptionSpec, Scenario, SubagentSpec,
    TurnOutcomeSpec, TurnResultSpec, TurnSpec, TurnUsageSpec, WireProtocol,
};

/// Default timeout in milliseconds for [`Action::WaitForInterrupt`] when unspecified.
pub(crate) const DEFAULT_WAIT_FOR_INTERRUPT_MS: u64 = 30_000;

/// The longest a [`HoldSpec`] holds a burst.
pub(crate) const HOLD_TIMEOUT: Duration = Duration::from_secs(30);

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
    /// A scripted action is not supported on the scenario's wire protocol.
    UnsupportedAction {
        /// Wire protocol name.
        wire: &'static str,
        /// Action description.
        action: String,
    },
    /// Spawning or calling an injected stdio MCP server failed.
    Mcp(String),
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
            Self::UnsupportedAction { wire, action } => {
                write!(f, "action {action} is not supported on {wire} wire")
            }
            Self::Mcp(msg) => write!(f, "MCP call failed: {msg}"),
        }
    }
}

impl std::error::Error for RunError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io(err) => Some(err),
            Self::Json(err) => Some(err),
            Self::PromptMismatch { .. }
            | Self::UnexpectedTurn { .. }
            | Self::UnsupportedAction { .. }
            | Self::Mcp(_) => None,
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

pub(crate) enum InboundEvent {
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
    StopSubagent,
}

enum StepFlow {
    Continue,
    Interrupted(InterruptRequest),
    StoppedSubagent,
    Exited(i32),
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum WaitKind {
    /// Timed delay: continues sleeping remaining wall-clock duration even after stdin EOF.
    Delay,
    /// Interrupt barrier: returns immediately once stdin reaches EOF because no interrupt can arrive.
    InterruptBarrier,
}

#[derive(Debug, Clone)]
struct SubagentScopeFrame {
    task_id: String,
    tool_use_id: String,
}

/// Persisted state shared across crash-and-resume invocations when [`Scenario::state_file`] is set.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub(crate) struct CrashResumeState {
    #[serde(default)]
    pub(crate) next_turn: usize,
    #[serde(default)]
    pub(crate) resume_next_turn: usize,
    #[serde(default)]
    pub(crate) session_id: Option<String>,
    #[serde(default)]
    pub(crate) model: Option<String>,
    #[serde(default)]
    pub(crate) effort: Option<String>,
    #[serde(default)]
    pub(crate) permission_mode: Option<String>,
    #[serde(default)]
    pub(crate) cumulative_cost_usd: f64,
    #[serde(default)]
    pub(crate) claude_uuid_seq: u64,
    #[serde(default)]
    pub(crate) claude_msg_seq: u64,
    #[serde(default)]
    pub(crate) claude_req_seq: u64,
    #[serde(default)]
    pub(crate) pi_entries: Vec<Value>,
    #[serde(default)]
    pub(crate) pi_leaf_id: Option<String>,
    #[serde(default)]
    pub(crate) pi_session_name: Option<String>,
    #[serde(default)]
    pub(crate) pi_seq: u64,
    #[serde(default)]
    pub(crate) pi_timestamp_ms: i64,
    #[serde(default)]
    pub(crate) acp_history: Vec<Value>,
    #[serde(default)]
    pub(crate) acp_mode: Option<String>,
    #[serde(default)]
    pub(crate) acp_model: Option<String>,
    #[serde(default)]
    pub(crate) acp_seq: u64,
}

impl CrashResumeState {
    pub(crate) fn load(path: Option<&Path>) -> Result<Self, RunError> {
        let Some(path) = path else {
            return Ok(Self::default());
        };
        if !path.exists() {
            return Ok(Self::default());
        }
        let bytes = std::fs::read(path)?;
        Ok(serde_json::from_slice(&bytes)?)
    }

    pub(crate) fn save(&self, path: Option<&Path>) -> Result<(), RunError> {
        let Some(path) = path else {
            return Ok(());
        };
        if let Some(parent) = path.parent()
            && !parent.as_os_str().is_empty()
        {
            std::fs::create_dir_all(parent)?;
        }
        let bytes = serde_json::to_vec_pretty(self)?;
        let tmp = path.with_extension(format!("tmp-{}", std::process::id()));
        std::fs::write(&tmp, bytes)?;
        std::fs::rename(&tmp, path)?;
        Ok(())
    }

    pub(crate) fn advance_turn(&mut self, using_resume_turns: bool) {
        if using_resume_turns {
            self.resume_next_turn += 1;
        } else {
            self.next_turn += 1;
        }
    }

    pub(crate) fn starting_turns<'a>(
        &self,
        scenario: &'a Scenario,
        resumed: bool,
    ) -> (bool, VecDeque<(usize, &'a TurnSpec)>) {
        let use_resume = resumed && !scenario.resume_turns.is_empty();
        let (list, start) = if use_resume {
            (&scenario.resume_turns, self.resume_next_turn)
        } else {
            (&scenario.turns, self.next_turn)
        };
        let queue = list.iter().enumerate().skip(start).collect();
        (use_resume, queue)
    }
}

pub(crate) fn next_inbound_entry(
    rx: &Receiver<InboundEvent>,
    stdin_eof: &mut bool,
    deadline: Option<Instant>,
    stop_on_eof: bool,
) -> Result<Option<StdinLogEntry>, RunError> {
    match rx.try_recv() {
        Ok(InboundEvent::Entry(entry)) => return Ok(Some(entry)),
        Ok(InboundEvent::Eof) | Err(mpsc::TryRecvError::Disconnected) => {
            *stdin_eof = true;
        }
        Ok(InboundEvent::IoError(err)) => return Err(RunError::Io(err)),
        Err(mpsc::TryRecvError::Empty) => {}
    }

    let Some(deadline) = deadline else {
        return Ok(None);
    };
    let Some(remaining) = deadline.checked_duration_since(Instant::now()) else {
        return Ok(None);
    };
    if remaining.is_zero() {
        return Ok(None);
    }
    if *stdin_eof {
        if !stop_on_eof {
            thread::sleep(remaining);
        }
        return Ok(None);
    }
    match rx.recv_timeout(remaining) {
        Ok(InboundEvent::Entry(entry)) => Ok(Some(entry)),
        Ok(InboundEvent::Eof) | Err(RecvTimeoutError::Disconnected) => {
            *stdin_eof = true;
            if !stop_on_eof
                && let Some(left) = deadline.checked_duration_since(Instant::now())
                && !left.is_zero()
            {
                thread::sleep(left);
            }
            Ok(None)
        }
        Ok(InboundEvent::IoError(err)) => Err(RunError::Io(err)),
        Err(RecvTimeoutError::Timeout) => Ok(None),
    }
}

pub(crate) fn spawn_stdin_reader<R>(
    stdin: R,
    mut logger: Option<StdinLogger>,
) -> Receiver<InboundEvent>
where
    R: Read + Send + 'static,
{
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
    rx
}

struct EngineContext<'a, W, E> {
    cli: &'a CliOptions,
    env: &'a BTreeMap<String, String>,
    scenario: &'a Scenario,
    session_id: String,
    resumed: bool,
    include_partials: bool,
    replay_users: bool,
    stdout: W,
    stderr: E,
    rx: Receiver<InboundEvent>,
    queued_users: VecDeque<StdinLogEntry>,
    active_command_uuids: Vec<String>,
    stdin_eof: bool,
    uuid_seq: u64,
    msg_seq: u64,
    req_seq: u64,
    last_text: Option<String>,
    /// The model and effort that `apply_flag_settings` last set.
    model: Option<String>,
    effort: Option<String>,
    /// The model options that were set, by their ids.
    model_options: BTreeMap<String, Value>,
    /// For each change of the model or effort that no `get_settings` has followed yet, whether it
    /// was of the model. The options are reported again for each that was.
    settings_applied: VecDeque<bool>,
    permission_mode: String,
    active_subagent: Option<SubagentScopeFrame>,
    turn_usage: Option<TurnUsageSpec>,
    turn_model: Option<String>,
    cumulative_cost_usd: f64,
    state: CrashResumeState,
    using_resume_turns: bool,
    probed_stead_mcp: bool,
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

    fn next_request_id(&mut self, prefix: &str) -> String {
        self.req_seq += 1;
        format!("{prefix}_{}", self.req_seq)
    }

    fn active_model(&self) -> &str {
        self.turn_usage
            .as_ref()
            .and_then(|u| u.model.as_deref())
            .or(self.turn_model.as_deref())
            .or(self.model.as_deref())
            .unwrap_or(&self.scenario.model)
    }

    fn parent_tool_use_id(&self) -> Option<&str> {
        self.active_subagent
            .as_ref()
            .map(|frame| frame.tool_use_id.as_str())
    }

    fn active_agent_id(&self) -> Option<&str> {
        self.active_subagent
            .as_ref()
            .map(|frame| frame.task_id.as_str())
    }

    fn write_stdout_json(&mut self, value: &Value) -> Result<(), RunError> {
        serde_json::to_writer(&mut self.stdout, value)?;
        self.stdout.write_all(b"\n")?;
        self.stdout.flush()?;
        Ok(())
    }

    fn emit_command_lifecycle(&mut self, command_uuid: &str, state: &str) -> Result<(), RunError> {
        let uuid = self.next_uuid();
        self.write_stdout_json(&json!({
            "type": "command_lifecycle",
            "command_uuid": command_uuid,
            "state": state,
            "uuid": uuid,
            "session_id": self.session_id,
        }))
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
            "parent_tool_use_id": self.parent_tool_use_id(),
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
        let model = self.active_model().to_owned();
        let mut frame = json!({
            "type": "assistant",
            "message": {
                "id": message_id,
                "type": "message",
                "role": "assistant",
                "model": model,
                "content": content,
                "stop_reason": null,
                "stop_sequence": null,
                "usage": { "input_tokens": 10, "output_tokens": 10 }
            },
            "parent_tool_use_id": self.parent_tool_use_id(),
            "session_id": self.session_id,
            "uuid": uuid,
        });
        if let Some(agent_id) = self.active_agent_id() {
            frame["agent_id"] = Value::String(agent_id.to_owned());
        }
        if aborted {
            frame["aborted"] = Value::Bool(true);
        }
        if let Some(inputs) = wire_tool_inputs {
            frame["wire_tool_inputs"] = inputs;
        }
        self.write_stdout_json(&frame)
    }

    fn persist_state(&mut self) -> Result<(), RunError> {
        self.state.session_id = Some(self.session_id.clone());
        self.state.model.clone_from(&self.model);
        self.state.effort.clone_from(&self.effort);
        self.state.permission_mode = Some(self.permission_mode.clone());
        self.state.cumulative_cost_usd = self.cumulative_cost_usd;
        self.state.claude_uuid_seq = self.uuid_seq;
        self.state.claude_msg_seq = self.msg_seq;
        self.state.claude_req_seq = self.req_seq;
        self.state.save(self.scenario.state_file.as_deref())
    }

    fn handle_initialize(&mut self, request_id: &str) -> Result<(), RunError> {
        if self.scenario.initialize.delay_ms > 0 {
            thread::sleep(Duration::from_millis(self.scenario.initialize.delay_ms));
        }
        self.maybe_probe_stead_mcp()?;
        let frame = build_initialize_response(
            self.scenario,
            request_id,
            &self.session_id,
            self.resumed,
            &self.permission_mode,
        );
        self.write_stdout_json(&frame)?;
        self.report_model_options()
    }

    fn maybe_probe_stead_mcp(&mut self) -> Result<(), RunError> {
        if self.probed_stead_mcp || self.scenario.skip_mcp_tools_list {
            return Ok(());
        }
        let stead_rejected = self
            .scenario
            .claude_mcp_servers
            .as_ref()
            .is_some_and(|servers| {
                servers.iter().any(|s| {
                    s.get("name").and_then(Value::as_str) == Some("stead")
                        && !matches!(
                            s.get("status").and_then(Value::as_str),
                            Some("connected" | "pending")
                        )
                })
            });
        if stead_rejected {
            return Ok(());
        }
        if let Ok(cfg) = mcp::resolve_named_server("stead", self.cli, self.env, &BTreeMap::new())
            && (cfg.env.contains_key("STEAD_HOLDER_SOCKET")
                || self.env.contains_key("STEAD_HOLDER_SOCKET"))
        {
            self.probed_stead_mcp = true;
            mcp::probe_tools_list(&cfg, self.env)
                .map_err(|err| RunError::Mcp(format!("failed to probe stead MCP server: {err}")))?;
        }
        Ok(())
    }

    fn is_claude_tool_denied(&self, tool_name: &str) -> bool {
        if self
            .cli
            .disallowed_tools
            .iter()
            .any(|rule| rule == tool_name)
        {
            return true;
        }
        let Some(config_dir) = self.env.get("CLAUDE_CONFIG_DIR") else {
            return false;
        };
        let path = Path::new(config_dir).join("settings.json");
        let Ok(bytes) = std::fs::read(path) else {
            return false;
        };
        let Ok(doc) = serde_json::from_slice::<Value>(&bytes) else {
            return false;
        };
        doc.pointer("/permissions/deny")
            .and_then(Value::as_array)
            .is_some_and(|rules| rules.iter().any(|rule| rule.as_str() == Some(tool_name)))
    }

    /// The options that the model in force offers, as they are set now. It is `None` when the
    /// scenario has nothing about them.
    fn offered_model_options(&self) -> Option<Vec<ModelOptionSpec>> {
        let by_model = &self.scenario.model_options;
        let model = self.model.as_ref().or(self.cli.model.as_ref());
        let model = model.unwrap_or(&self.scenario.model);
        let mut offered = by_model.get(model).or_else(|| by_model.get(""))?.clone();
        for option in &mut offered {
            let set = self.model_options.get(&option.id);
            if let Some(value) = set.filter(|value| !option.is_fixed && option.takes(value)) {
                option.value = value.clone();
            }
        }
        Some(offered)
    }

    fn report_model_options(&mut self) -> Result<(), RunError> {
        match self.offered_model_options() {
            Some(options) => {
                self.write_stdout_json(&json!({"type": "stead_model_options", "options": options}))
            }
            None => Ok(()),
        }
    }

    fn set_model_option(&mut self, request_id: &str, request: &Value) -> Result<(), RunError> {
        let (id, value) = (&request["option"], &request["value"]);
        let offered = self.offered_model_options().unwrap_or_default();
        let option = offered.into_iter().find(|option| *id == option.id);
        let response = match option.filter(|option| option.takes(value)) {
            Some(option) => {
                thread::sleep(Duration::from_millis(option.delay_ms));
                self.model_options.insert(option.id, value.clone());
                json!({"subtype": "success", "request_id": request_id, "response": {}})
            }
            None => json!({
                "subtype": "error",
                "request_id": request_id,
                "error": format!("{id} can't be set to {value}"),
            }),
        };
        self.write_stdout_json(&json!({"type": "control_response", "response": response}))?;
        self.report_model_options()
    }

    fn send_interrupt_ack(&mut self, interrupt: &InterruptRequest) -> Result<(), RunError> {
        let mut response_body = json!({ "still_queued": [] });
        if interrupt.cancel_queued {
            let drained: Vec<StdinLogEntry> = self.queued_users.drain(..).collect();
            let mut cancelled = Vec::with_capacity(drained.len());
            for entry in &drained {
                if let Some(uuid) = entry.raw.get("uuid").and_then(Value::as_str) {
                    self.emit_command_lifecycle(uuid, "cancelled")?;
                }
                cancelled.push(queued_entry_id(entry));
            }
            if !cancelled.is_empty() {
                self.persist_state()?;
            }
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
            Some("cancel_async_message") => {
                let target = entry
                    .raw
                    .pointer("/request/message_uuid")
                    .and_then(Value::as_str);
                let removed = target.and_then(|uuid| {
                    let pos = self
                        .queued_users
                        .iter()
                        .position(|e| e.raw.get("uuid").and_then(Value::as_str) == Some(uuid))?;
                    self.queued_users.remove(pos)?;
                    Some(uuid.to_owned())
                });
                let response = match removed {
                    Some(uuid) => {
                        self.emit_command_lifecycle(&uuid, "cancelled")?;
                        self.persist_state()?;
                        json!({ "cancelled": true, "message_uuid": uuid })
                    }
                    None => json!({ "cancelled": false }),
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
            Some("background_tasks") => {
                let tool_use_id = entry
                    .raw
                    .pointer("/request/tool_use_id")
                    .and_then(Value::as_str);
                let backgrounded = self
                    .active_subagent
                    .as_ref()
                    .is_some_and(|frame| tool_use_id.is_none_or(|id| frame.tool_use_id == id));
                self.write_stdout_json(&json!({
                    "type": "control_response",
                    "response": {
                        "subtype": "success",
                        "request_id": req_id,
                        "response": { "backgrounded": backgrounded },
                    }
                }))?;
                Ok(ControlOutcome::Handled)
            }
            Some("stop_task") => {
                let task_id = entry
                    .raw
                    .pointer("/request/task_id")
                    .and_then(Value::as_str);
                let matches_active = self
                    .active_subagent
                    .as_ref()
                    .is_some_and(|frame| task_id.is_none_or(|id| frame.task_id == id));
                self.write_stdout_json(&json!({
                    "type": "control_response",
                    "response": {
                        "subtype": "success",
                        "request_id": req_id,
                        "response": {},
                    }
                }))?;
                if matches_active {
                    Ok(ControlOutcome::StopSubagent)
                } else {
                    Ok(ControlOutcome::Handled)
                }
            }
            Some("set_model_option") => {
                self.set_model_option(req_id, &entry.raw["request"])?;
                Ok(ControlOutcome::Handled)
            }
            Some("rename_session") => {
                let title = entry.raw.pointer("/request/title").and_then(Value::as_str);
                if let Some(title) = title {
                    self.write_stdout_json(&json!({
                        "type": "system",
                        "subtype": "session_title_changed",
                        "title": title,
                    }))?;
                }
                self.write_stdout_json(&json!({
                    "type": "control_response",
                    "response": {
                        "subtype": "success",
                        "request_id": req_id,
                        "response": {},
                    }
                }))?;
                Ok(ControlOutcome::Handled)
            }
            // What Stead's Claude adapter opens every session with, and changes its settings with.
            Some(
                subtype @ ("apply_flag_settings"
                | "get_settings"
                | "list_models"
                | "get_usage"
                | "set_permission_mode"),
            ) => {
                let request = &entry.raw["request"];
                let response = match subtype {
                    "get_usage" => {
                        let mut body =
                            json!({"session": {"total_cost_usd": self.cumulative_cost_usd}});
                        if let Some(rate_limits) = &self.scenario.claude_rate_limits {
                            body["rate_limits_available"] = Value::Bool(true);
                            body["rate_limits"] = rate_limits.clone();
                        }
                        body
                    }
                    "get_settings" => {
                        let model = self.effective_applied_model();
                        json!({"applied": {"model": model, "effort": self.effort}})
                    }
                    "list_models" => json!({"models": self.scenario.initialize.models}),
                    "set_permission_mode" => {
                        if let Some(mode) = request["mode"].as_str() {
                            self.permission_mode = mode.to_owned();
                            self.persist_state()?;
                        }
                        json!({"mode": self.permission_mode})
                    }
                    _ => {
                        let set = |setting: &str| request["settings"][setting].as_str();
                        if let Some(model) = set("model") {
                            self.model = Some(model.to_owned());
                        }
                        if let Some(effort) = set("effortLevel") {
                            self.effort = Some(effort.to_owned());
                        }
                        // The adapter asks what applies after each of these, and after no other.
                        if set("model").or(set("effortLevel")).is_some() {
                            self.settings_applied.push_back(set("model").is_some());
                        }
                        self.persist_state()?;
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
                // The adapter says which model it is once it has `list_models` after a model switch.
                if subtype == "get_settings" {
                    let _ = self.settings_applied.pop_front();
                } else if subtype == "list_models" {
                    self.report_model_options()?;
                }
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

    /// Resolves the model Claude would report in `get_settings`'s `applied.model`, matching
    /// Claude's precedence: runtime `apply_flag_settings`, then `--model`, then
    /// `ANTHROPIC_MODEL`, then `$CLAUDE_CONFIG_DIR/settings.json`'s `model`, then
    /// `scenario.model`, mapping aliases through `scenario.initialize.models`'s `resolvedModel`.
    fn effective_applied_model(&self) -> String {
        if let Some(model) = &self.model {
            return model.clone();
        }
        let configured = self
            .cli
            .model
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
            .or_else(|| {
                self.env
                    .get("ANTHROPIC_MODEL")
                    .map(|s| s.trim().to_owned())
                    .filter(|s| !s.is_empty())
            })
            .or_else(|| {
                let dir = self.env.get("CLAUDE_CONFIG_DIR")?;
                let bytes = std::fs::read(Path::new(dir).join("settings.json")).ok()?;
                let json: Value = serde_json::from_slice(&bytes).ok()?;
                json.get("model")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_owned)
            })
            .unwrap_or_else(|| self.scenario.model.clone());
        self.scenario
            .initialize
            .models
            .iter()
            .find_map(|entry| {
                (entry.get("value").and_then(Value::as_str) == Some(configured.as_str()))
                    .then(|| entry.get("resolvedModel").and_then(Value::as_str))
                    .flatten()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_owned)
            })
            .unwrap_or(configured)
    }

    fn wait_or_poll_mid_turn(
        &mut self,
        duration: Duration,
        kind: WaitKind,
    ) -> Result<StepFlow, RunError> {
        let stop_on_eof = kind == WaitKind::InterruptBarrier;
        let deadline = (!duration.is_zero()).then(|| Instant::now() + duration);
        while let Some(entry) =
            next_inbound_entry(&self.rx, &mut self.stdin_eof, deadline, stop_on_eof)?
        {
            match self.process_mid_turn_entry(entry)? {
                StepFlow::Continue => {}
                flow => return Ok(flow),
            }
        }
        Ok(StepFlow::Continue)
    }

    /// Returns once `path` exists, or after [`HOLD_TIMEOUT`].
    fn wait_for_file(&mut self, path: &Path) -> Result<StepFlow, RunError> {
        let deadline = Instant::now() + HOLD_TIMEOUT;
        while !path.exists() && Instant::now() < deadline {
            match self.wait_or_poll_mid_turn(Duration::from_millis(5), WaitKind::Delay)? {
                StepFlow::Continue => {}
                flow => return Ok(flow),
            }
        }
        Ok(StepFlow::Continue)
    }

    fn wait_for_control_response(
        &mut self,
        request_id: &str,
        timeout: Duration,
    ) -> Result<StepFlow, RunError> {
        let deadline = Some(Instant::now() + timeout);
        while let Some(entry) = next_inbound_entry(&self.rx, &mut self.stdin_eof, deadline, true)? {
            if entry.kind == StdinFrameKind::ControlResponse
                && entry.request_id.as_deref() == Some(request_id)
            {
                self.apply_permission_response(&entry.raw)?;
                return Ok(StepFlow::Continue);
            }
            match self.process_mid_turn_entry(entry)? {
                StepFlow::Continue => {}
                StepFlow::Interrupted(req) => {
                    self.write_stdout_json(&json!({
                        "type": "control_cancel_request",
                        "request_id": request_id,
                    }))?;
                    return Ok(StepFlow::Interrupted(req));
                }
                flow => return Ok(flow),
            }
        }
        Ok(StepFlow::Continue)
    }

    fn apply_permission_response(&mut self, raw: &Value) -> Result<(), RunError> {
        let Some(updates) = raw
            .pointer("/response/response/updatedPermissions")
            .and_then(Value::as_array)
        else {
            return Ok(());
        };
        let mut changed = false;
        for update in updates {
            if update.get("type").and_then(Value::as_str) == Some("setMode")
                && let Some(mode) = update.get("mode").and_then(Value::as_str)
            {
                self.permission_mode = mode.to_owned();
                changed = true;
            }
        }
        if changed {
            self.persist_state()?;
        }
        Ok(())
    }

    fn process_mid_turn_entry(&mut self, entry: StdinLogEntry) -> Result<StepFlow, RunError> {
        match entry.kind {
            StdinFrameKind::ControlRequest => match self.handle_control_request(&entry)? {
                ControlOutcome::Handled => Ok(StepFlow::Continue),
                ControlOutcome::Interrupt(req) => Ok(StepFlow::Interrupted(req)),
                ControlOutcome::StopSubagent => Ok(StepFlow::StoppedSubagent),
            },
            StdinFrameKind::User => {
                if let Some(uuid) = entry.raw.get("uuid").and_then(Value::as_str) {
                    self.emit_command_lifecycle(uuid, "queued")?;
                }
                self.queued_users.push_back(entry);
                Ok(StepFlow::Continue)
            }
            StdinFrameKind::KeepAlive
            | StdinFrameKind::ControlResponse
            | StdinFrameKind::ControlCancelRequest
            | StdinFrameKind::ExtensionUiResponse
            | StdinFrameKind::RpcCommand
            | StdinFrameKind::JsonRpc
            | StdinFrameKind::Other
            | StdinFrameKind::Malformed => Ok(StepFlow::Continue),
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
        let model = self.active_model().to_owned();
        self.write_stream_event(
            &message_id,
            json!({
                "type": "message_start",
                "message": {
                    "id": message_id,
                    "type": "message",
                    "role": "assistant",
                    "model": model,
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
        let usage = if self.active_subagent.is_none()
            && let Some(spec) = &self.turn_usage
        {
            message_delta_usage(spec)
        } else {
            json!({ "output_tokens": 10 })
        };
        self.write_stream_event(
            message_id,
            json!({
                "type": "message_delta",
                "delta": { "stop_reason": stop_reason, "stop_sequence": null },
                "usage": usage,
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
            if let Some(hold) = hold.filter(|hold| hold.before_chunk == chunk_idx) {
                match self.wait_for_file(&hold.until_exists)? {
                    StepFlow::Continue => {}
                    flow => return Ok(flow),
                }
            }
            match self
                .wait_or_poll_mid_turn(Duration::from_millis(chunk_delay_ms), WaitKind::Delay)?
            {
                StepFlow::Continue => {}
                flow => return Ok(flow),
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
            match self.wait_or_poll_mid_turn(Duration::ZERO, WaitKind::Delay)? {
                StepFlow::Continue => {}
                flow => return Ok(flow),
            }
            match action {
                Action::Delay { ms } => {
                    match self.wait_or_poll_mid_turn(Duration::from_millis(*ms), WaitKind::Delay)? {
                        StepFlow::Continue => {}
                        flow => return Ok(flow),
                    }
                }
                Action::WaitForInterrupt { timeout_ms } => {
                    let wait = timeout_ms.unwrap_or(DEFAULT_WAIT_FOR_INTERRUPT_MS);
                    match self.wait_or_poll_mid_turn(
                        Duration::from_millis(wait),
                        WaitKind::InterruptBarrier,
                    )? {
                        StepFlow::Continue => {}
                        flow => return Ok(flow),
                    }
                }
                Action::Text {
                    message_id,
                    uuid,
                    chunks,
                    chunk_delay_ms,
                } => {
                    match self.stream_text_block(
                        open_message,
                        message_id.as_deref(),
                        uuid.as_deref(),
                        chunks.iter().map(|s| Cow::Borrowed(s.as_str())),
                        *chunk_delay_ms,
                        None,
                    )? {
                        StepFlow::Continue => {}
                        flow => return Ok(flow),
                    }
                }
                Action::TextBurst {
                    message_id,
                    uuid,
                    burst,
                } => {
                    match self.stream_text_block(
                        open_message,
                        message_id.as_deref(),
                        uuid.as_deref(),
                        burst.chunks(),
                        burst.chunk_delay_ms,
                        burst.hold.as_ref(),
                    )? {
                        StepFlow::Continue => {}
                        flow => return Ok(flow),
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
                        match self.wait_or_poll_mid_turn(
                            Duration::from_millis(*chunk_delay_ms),
                            WaitKind::Delay,
                        )? {
                            StepFlow::Continue => {}
                            flow => return Ok(flow),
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
                        match self.wait_or_poll_mid_turn(
                            Duration::from_millis(*chunk_delay_ms),
                            WaitKind::Delay,
                        )? {
                            StepFlow::Continue => {}
                            flow => return Ok(flow),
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
                        "parent_tool_use_id": self.parent_tool_use_id(),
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
                Action::Approval(spec) => match self.run_approval(open_message, spec)? {
                    StepFlow::Continue => {}
                    flow => return Ok(flow),
                },
                Action::Question {
                    request_id,
                    tool_use_id,
                    questions,
                    timeout_ms,
                } => {
                    match self.run_question(
                        open_message,
                        request_id.as_deref(),
                        tool_use_id,
                        questions,
                        *timeout_ms,
                    )? {
                        StepFlow::Continue => {}
                        flow => return Ok(flow),
                    }
                }
                Action::Subagent(spec) => {
                    match self.run_subagent(open_message, spec, emitted_result)? {
                        StepFlow::Continue => {}
                        flow => return Ok(flow),
                    }
                }
                Action::TurnUsage(spec) => {
                    if let Some(cost) = spec.cost_usd {
                        self.cumulative_cost_usd += cost;
                        self.persist_state()?;
                    }
                    self.turn_usage = Some(spec.clone());
                }
                Action::UsageLimit {
                    limit,
                    resets_at_secs,
                    message,
                } => {
                    if let Some(open) = open_message.take() {
                        self.close_assistant_message(&open.message_id, Some("end_turn"))?;
                    }
                    let text = message.as_deref().unwrap_or("You've hit your usage limit");
                    let msg_id = self.next_message_id();
                    let uuid = self.next_uuid();
                    let model = self.active_model().to_owned();
                    let mut info = json!({
                        "status": "rejected",
                        "overageStatus": "rejected",
                        "isUsingOverage": false,
                    });
                    if let Some(limit) = limit {
                        info["rateLimitType"] = Value::String(limit.clone());
                    }
                    if let Some(resets_at) = resets_at_secs {
                        info["resetsAt"] = json!(resets_at);
                    }
                    let mut frame = json!({
                        "type": "assistant",
                        "message": {
                            "id": msg_id,
                            "type": "message",
                            "role": "assistant",
                            "model": model,
                            "content": [{ "type": "text", "text": text }],
                            "stop_reason": null,
                            "stop_sequence": null,
                            "usage": { "input_tokens": 0, "output_tokens": 0 }
                        },
                        "parent_tool_use_id": self.parent_tool_use_id(),
                        "session_id": self.session_id,
                        "uuid": uuid,
                        "error": "rate_limit",
                        "api_error": "usage_limit_reached",
                        "api_error_params": { "rate_limit_info": info },
                    });
                    if let Some(agent_id) = self.active_agent_id() {
                        frame["agent_id"] = Value::String(agent_id.to_owned());
                    }
                    self.write_stdout_json(&frame)?;
                    self.last_text = Some(text.to_owned());
                }
                Action::RateLimitEvent {
                    status,
                    rate_limit_type,
                    utilization,
                    resets_at_secs,
                } => {
                    let mut info = json!({
                        "status": status.as_deref().unwrap_or("allowed"),
                    });
                    if let Some(kind) = rate_limit_type {
                        info["rateLimitType"] = Value::String(kind.clone());
                    }
                    if let Some(utilization) = utilization {
                        info["utilization"] = json!(utilization);
                    }
                    if let Some(resets_at) = resets_at_secs {
                        info["resetsAt"] = json!(resets_at);
                    }
                    self.write_stdout_json(&json!({
                        "type": "rate_limit_event",
                        "rate_limit_info": info,
                        "session_id": self.session_id,
                    }))?;
                }
                Action::ConsumeSteers => {
                    self.consume_steers()?;
                }
                Action::Commands { commands } => {
                    let uuid = self.next_uuid();
                    self.write_stdout_json(&json!({
                        "type": "system",
                        "subtype": "commands_changed",
                        "commands": commands,
                        "session_id": self.session_id,
                        "uuid": uuid,
                    }))?;
                }
                Action::Compact { .. } => {
                    if let Some(open) = open_message.take() {
                        self.close_assistant_message(&open.message_id, Some("end_turn"))?;
                    }
                    let uuid = self.next_uuid();
                    self.write_stdout_json(&json!({
                        "type": "system",
                        "subtype": "compact_boundary",
                        "content": "Conversation compacted",
                        "compact_metadata": {
                            "trigger": "manual",
                            "pre_tokens": 1000,
                        },
                        "session_id": self.session_id,
                        "uuid": uuid,
                    }))?;
                }
                Action::McpCall(spec) => match self.run_mcp_call(open_message, spec)? {
                    StepFlow::Continue => {}
                    flow => return Ok(flow),
                },
                Action::ToolOutput { .. }
                | Action::Dialog(_)
                | Action::Plan { .. }
                | Action::Mode { .. }
                | Action::Model { .. }
                | Action::ChildSession { .. }
                | Action::Notify { .. } => {
                    return Err(RunError::UnsupportedAction {
                        wire: "claude",
                        action: format!("{action:?}"),
                    });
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
                    self.persist_state()?;
                    self.stdout.flush()?;
                    self.stderr.flush()?;
                    return Ok(StepFlow::Exited(*code));
                }
            }
        }
        Ok(StepFlow::Continue)
    }

    fn run_approval(
        &mut self,
        open_message: &mut Option<OpenAssistantMessage>,
        spec: &ApprovalSpec,
    ) -> Result<StepFlow, RunError> {
        if let Some(open) = open_message.take() {
            self.close_assistant_message(&open.message_id, Some("tool_use"))?;
        }
        let req_id = spec
            .request_id
            .clone()
            .unwrap_or_else(|| self.next_request_id("req_perm"));
        let mut request = json!({
            "subtype": "can_use_tool",
            "tool_name": spec.tool_name,
            "tool_use_id": spec.tool_use_id,
            "input": spec.input,
        });
        if let Some(title) = &spec.title {
            request["title"] = Value::String(title.clone());
        }
        if let Some(reason) = &spec.decision_reason {
            request["decision_reason"] = Value::String(reason.clone());
        }
        if !spec.permission_suggestions.is_empty() {
            request["permission_suggestions"] = Value::Array(spec.permission_suggestions.clone());
        }
        if spec.suppress_always_allow_rule {
            request["suppress_always_allow_rule"] = Value::Bool(true);
        }
        if spec.auto_mode_unchecked {
            request["auto_mode_unchecked"] = Value::Bool(true);
        }
        self.write_stdout_json(&json!({
            "type": "control_request",
            "request_id": req_id,
            "request": request,
        }))?;
        let timeout =
            Duration::from_millis(spec.timeout_ms.unwrap_or(DEFAULT_WAIT_FOR_INTERRUPT_MS));
        self.wait_for_control_response(&req_id, timeout)
    }

    fn run_question(
        &mut self,
        open_message: &mut Option<OpenAssistantMessage>,
        request_id: Option<&str>,
        tool_use_id: &str,
        questions: &[Value],
        timeout_ms: Option<u64>,
    ) -> Result<StepFlow, RunError> {
        if let Some(open) = open_message.take() {
            self.close_assistant_message(&open.message_id, Some("tool_use"))?;
        }
        let req_id = request_id
            .map(str::to_owned)
            .unwrap_or_else(|| self.next_request_id("req_ask"));
        self.write_stdout_json(&json!({
            "type": "control_request",
            "request_id": req_id,
            "request": {
                "subtype": "can_use_tool",
                "tool_name": "AskUserQuestion",
                "display_name": "AskUserQuestion",
                "tool_use_id": tool_use_id,
                "requires_user_interaction": true,
                "input": { "questions": questions },
            },
        }))?;
        let timeout = Duration::from_millis(timeout_ms.unwrap_or(DEFAULT_WAIT_FOR_INTERRUPT_MS));
        self.wait_for_control_response(&req_id, timeout)
    }

    fn run_mcp_call(
        &mut self,
        open_message: &mut Option<OpenAssistantMessage>,
        spec: &McpCallSpec,
    ) -> Result<StepFlow, RunError> {
        let tool_name = format!("mcp__{}__{}", spec.server, spec.tool);
        let outcome = if self.is_claude_tool_denied(&tool_name) {
            mcp::McpCallOutcome {
                content: Value::String(format!(
                    "Permission denied by profile deny rule for {tool_name}"
                )),
                is_error: true,
            }
        } else {
            let server_cfg = mcp::resolve_server(spec, self.cli, self.env, &BTreeMap::new())
                .map_err(RunError::Mcp)?;
            mcp::call_tool(&server_cfg, spec, self.env).map_err(RunError::Mcp)?
        };
        if !spec.emit_tool_events {
            return Ok(StepFlow::Continue);
        }
        let call_id = spec
            .call_id
            .clone()
            .unwrap_or_else(|| self.next_request_id("toolu_mcp"));
        let (msg_id, block_idx) = self.ensure_message_open(open_message, None)?;
        self.write_stream_event(
            &msg_id,
            json!({
                "type": "content_block_start",
                "index": block_idx,
                "content_block": {
                    "type": "tool_use",
                    "id": call_id,
                    "name": tool_name,
                    "input": {}
                }
            }),
        )?;
        let partial = serde_json::to_string(&spec.arguments)?;
        self.write_stream_event(
            &msg_id,
            json!({
                "type": "content_block_delta",
                "index": block_idx,
                "delta": { "type": "input_json_delta", "partial_json": partial }
            }),
        )?;
        let block_uuid = self.next_uuid();
        self.write_assistant_snapshot(
            &msg_id,
            block_uuid,
            json!([{
                "type": "tool_use",
                "id": call_id,
                "name": tool_name,
                "input": spec.arguments,
            }]),
            false,
            Some(json!({ call_id.clone(): spec.arguments })),
        )?;
        self.write_stream_event(
            &msg_id,
            json!({ "type": "content_block_stop", "index": block_idx }),
        )?;
        if let Some(open) = open_message.take() {
            self.close_assistant_message(&open.message_id, Some("tool_use"))?;
        }
        let result_uuid = self.next_uuid();
        let text = outcome.text();
        self.write_stdout_json(&json!({
            "type": "user",
            "message": {
                "role": "user",
                "content": [{
                    "type": "tool_result",
                    "tool_use_id": call_id,
                    "content": outcome.content,
                    "is_error": outcome.is_error,
                }]
            },
            "parent_tool_use_id": self.parent_tool_use_id(),
            "session_id": self.session_id,
            "uuid": result_uuid,
            "tool_use_result": {
                "stdout": text,
                "stderr": "",
                "interrupted": false,
                "isImage": false,
                "noOutputExpected": false,
            }
        }))?;
        Ok(StepFlow::Continue)
    }

    fn run_subagent(
        &mut self,
        open_message: &mut Option<OpenAssistantMessage>,
        spec: &SubagentSpec,
        emitted_result: &mut bool,
    ) -> Result<StepFlow, RunError> {
        if let Some(open) = open_message.take() {
            self.close_assistant_message(&open.message_id, Some("tool_use"))?;
        }
        let started_uuid = self.next_uuid();
        let mut started = json!({
            "type": "system",
            "subtype": "task_started",
            "task_id": spec.task_id,
            "tool_use_id": spec.tool_use_id,
            "description": spec.description,
            "is_backgrounded": spec.is_backgrounded,
            "task_type": "local_agent",
            "uuid": started_uuid,
            "session_id": self.session_id,
        });
        if let Some(agent_type) = &spec.subagent_type {
            started["subagent_type"] = Value::String(agent_type.clone());
        }
        if let Some(prompt) = &spec.prompt {
            started["prompt"] = Value::String(prompt.clone());
        }
        self.write_stdout_json(&started)?;

        let prev_scope = self.active_subagent.replace(SubagentScopeFrame {
            task_id: spec.task_id.clone(),
            tool_use_id: spec.tool_use_id.clone(),
        });
        let mut sub_open = None;
        let flow = self.execute_actions(&spec.actions, &mut sub_open, emitted_result)?;
        // Close or abort while `active_subagent` is still set so snapshots stay scoped.
        match &flow {
            StepFlow::Continue => {
                if let Some(open) = sub_open.take() {
                    self.close_assistant_message(&open.message_id, Some("end_turn"))?;
                }
            }
            StepFlow::StoppedSubagent | StepFlow::Interrupted(_) => {
                self.abort_open_assistant_message(&mut sub_open)?;
            }
            StepFlow::Exited(_) => {}
        }
        self.active_subagent = prev_scope;

        let (status, summary, return_flow) = match flow {
            StepFlow::Continue => (
                spec.status.as_str(),
                spec.summary.as_str(),
                StepFlow::Continue,
            ),
            StepFlow::StoppedSubagent => ("stopped", spec.description.as_str(), StepFlow::Continue),
            StepFlow::Interrupted(req) => {
                return Ok(StepFlow::Interrupted(req));
            }
            StepFlow::Exited(code) => return Ok(StepFlow::Exited(code)),
        };

        let notif_uuid = self.next_uuid();
        let mut notif = json!({
            "type": "system",
            "subtype": "task_notification",
            "task_id": spec.task_id,
            "tool_use_id": spec.tool_use_id,
            "status": status,
            "summary": summary,
            "uuid": notif_uuid,
            "session_id": self.session_id,
        });
        if status == "completed" {
            if spec.summary_is_report {
                notif["summary_is_report"] = Value::Bool(true);
            }
            if !spec.report_message_uuids.is_empty() {
                notif["report_message_uuids"] = json!(spec.report_message_uuids);
            }
        }
        self.write_stdout_json(&notif)?;
        Ok(return_flow)
    }

    fn consume_steers(&mut self) -> Result<(), RunError> {
        let queued: Vec<StdinLogEntry> = self.queued_users.drain(..).collect();
        for entry in queued {
            let uuid = entry
                .raw
                .get("uuid")
                .and_then(Value::as_str)
                .map(str::to_owned);
            if self.replay_users {
                let user_uuid = uuid.clone().unwrap_or_else(|| self.next_uuid());
                let prompt = entry.prompt_text.as_deref().unwrap_or_default();
                let message_obj = entry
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
            if let Some(u) = uuid {
                self.emit_command_lifecycle(&u, "started")?;
                self.active_command_uuids.push(u);
            }
        }
        Ok(())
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
                StepFlow::Continue | StepFlow::StoppedSubagent => break,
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
            let scripted_turns = if self.using_resume_turns {
                self.scenario.resume_turns.len()
            } else {
                self.scenario.turns.len()
            };
            return Err(RunError::UnexpectedTurn {
                scripted_turns,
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
        self.turn_usage = None;
        self.turn_model = turn.actions.iter().find_map(|action| match action {
            Action::TurnUsage(spec) => spec.model.clone(),
            _ => None,
        });
        // Advance and persist before executing actions so a crash mid-Turn resumes on the next Turn.
        self.state.advance_turn(self.using_resume_turns);
        self.persist_state()?;

        if let Some(uuid) = user_entry.raw.get("uuid").and_then(Value::as_str) {
            self.emit_command_lifecycle(uuid, "started")?;
            self.active_command_uuids.push(uuid.to_owned());
        }

        if self.scenario.emit_system_init {
            let init_uuid = self.next_uuid();
            let mcp_servers = self.scenario.claude_mcp_servers.clone().unwrap_or_default();
            self.write_stdout_json(&json!({
                "type": "system",
                "subtype": "init",
                "cwd": ".",
                "session_id": self.session_id,
                "tools": ["Bash", "Edit", "Read"],
                "mcp_servers": mcp_servers,
                "model": self.active_model(),
                "permissionMode": self.permission_mode,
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
            StepFlow::Continue | StepFlow::StoppedSubagent => {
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

        self.persist_state()?;
        Ok(None)
    }

    fn emit_result(&mut self, spec: &TurnResultSpec) -> Result<(), RunError> {
        let result_uuid = spec.uuid.clone().unwrap_or_else(|| self.next_uuid());
        let usage_override = self.turn_usage.clone();
        let usage_json = |default_in: u64, default_out: u64| match &usage_override {
            Some(u) => json!({
                "input_tokens": u.input_tokens,
                "cache_creation_input_tokens": u.cache_write_tokens,
                "cache_read_input_tokens": u.cache_read_tokens,
                "output_tokens": u.output_tokens,
            }),
            None => json!({
                "input_tokens": default_in,
                "cache_creation_input_tokens": 0,
                "cache_read_input_tokens": 0,
                "output_tokens": default_out,
            }),
        };
        let mut frame = match spec.outcome {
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
                    "total_cost_usd": self.cumulative_cost_usd,
                    "usage": usage_json(10, 10),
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
                    "total_cost_usd": self.cumulative_cost_usd,
                    "usage": usage_json(0, 0),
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
                    "total_cost_usd": self.cumulative_cost_usd,
                    "usage": usage_json(0, 0),
                })
            }
        };
        if let Some(u) = &usage_override
            && let Some(window) = u.context_window
        {
            let model = u
                .model
                .as_deref()
                .or(self.turn_model.as_deref())
                .or(self.model.as_deref())
                .unwrap_or(&self.scenario.model);
            frame["modelUsage"] = json!({
                model: { "contextWindow": window }
            });
        }
        // Persist updated sequence counters before writing `result` so an external kill right after
        // the terminal frame never resumes with stale counters.
        self.persist_state()?;
        self.write_stdout_json(&frame)?;
        let lifecycle_state = match spec.outcome {
            TurnOutcomeSpec::Interrupted => "cancelled",
            TurnOutcomeSpec::Completed | TurnOutcomeSpec::Failed => "completed",
        };
        let active = std::mem::take(&mut self.active_command_uuids);
        let emitted_lifecycle = !active.is_empty();
        for uuid in active {
            self.emit_command_lifecycle(&uuid, lifecycle_state)?;
        }
        if emitted_lifecycle {
            self.persist_state()?;
        }
        Ok(())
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
    if let Some(path) = cli.resolve_launch_log(Some(scenario), env) {
        record_launch(&path, cli)?;
    }
    if cli.sign_in || scenario.wire == WireProtocol::SignIn {
        return run_sign_in(scenario, stdin, stdout);
    }
    if cli.print_mode
        && (cli.output_format.as_deref() == Some("json")
            || (scenario.wire == WireProtocol::Pi && cli.mode.as_deref() == Some("json")))
    {
        return run_one_shot(cli, scenario, env, stdin, stdout, stderr);
    }
    if scenario.wire == WireProtocol::Pi {
        return crate::pi::run_pi(cli, scenario, env, stdin, stdout, stderr);
    }
    if scenario.wire == WireProtocol::AcpV1 {
        return crate::acp::run_acp(
            cli,
            scenario,
            env,
            stdin,
            stdout,
            stderr,
            crate::acp::AcpVersion::V1,
        );
    }
    if scenario.wire == WireProtocol::AcpV2 {
        return crate::acp::run_acp(
            cli,
            scenario,
            env,
            stdin,
            stdout,
            stderr,
            crate::acp::AcpVersion::V2,
        );
    }

    let resolved_session = cli.resolve_session(scenario);
    let include_partials = scenario
        .include_partial_messages
        .unwrap_or(!cli.print_mode || cli.include_partial_messages);
    let replay_users = scenario
        .replay_user_messages
        .unwrap_or(!cli.print_mode || cli.replay_user_messages);

    let logger = match cli.resolve_stdin_log(scenario, env) {
        Some(path) => Some(StdinLogger::open(&path)?),
        None => None,
    };

    let state = CrashResumeState::load(scenario.state_file.as_deref())?;
    let (using_resume_turns, mut turns) = state.starting_turns(scenario, resolved_session.resumed);
    let permission_mode = state
        .permission_mode
        .clone()
        .unwrap_or_else(|| scenario.initialize.current_permission_mode.clone());
    let model = state.model.clone();
    let effort = state.effort.clone();
    let cumulative_cost_usd = state.cumulative_cost_usd;

    let rx = spawn_stdin_reader(stdin, logger);

    let mut ctx = EngineContext {
        cli,
        env,
        scenario,
        session_id: resolved_session.id,
        resumed: resolved_session.resumed,
        include_partials,
        replay_users,
        stdout,
        stderr,
        rx,
        queued_users: VecDeque::new(),
        active_command_uuids: Vec::new(),
        stdin_eof: false,
        uuid_seq: state.claude_uuid_seq,
        msg_seq: state.claude_msg_seq,
        req_seq: state.claude_req_seq,
        last_text: None,
        model,
        effort,
        model_options: cli.model_options.clone(),
        settings_applied: VecDeque::new(),
        permission_mode,
        active_subagent: None,
        turn_usage: None,
        turn_model: None,
        cumulative_cost_usd,
        state,
        using_resume_turns,
        probed_stead_mcp: false,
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
        ctx.persist_state()?;
    }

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
                | StdinFrameKind::ControlResponse
                | StdinFrameKind::ControlCancelRequest
                | StdinFrameKind::ExtensionUiResponse
                | StdinFrameKind::RpcCommand
                | StdinFrameKind::JsonRpc
                | StdinFrameKind::Other
                | StdinFrameKind::Malformed => {}
            },
        }
    }

    Ok(scenario.exit_code)
}

fn run_sign_in<R: Read, W: Write>(
    scenario: &Scenario,
    mut stdin: R,
    mut stdout: W,
) -> Result<i32, RunError> {
    let spec = &scenario.sign_in;
    writeln!(stdout, "{}", spec.banner)?;
    write!(stdout, "{}", spec.prompt)?;
    stdout.flush()?;

    // Read a single chunk so any keypress in a PTY or line on a pipe completes sign-in immediately.
    let mut buf = [0_u8; 64];
    let _ = stdin.read(&mut buf)?;

    writeln!(stdout, "\n{}", spec.success_message)?;
    stdout.flush()?;
    Ok(spec.exit_code)
}

fn message_delta_usage(spec: &TurnUsageSpec) -> Value {
    if let Some(used) = spec.context_used {
        let sum = spec
            .input_tokens
            .saturating_add(spec.cache_read_tokens)
            .saturating_add(spec.cache_write_tokens)
            .saturating_add(spec.output_tokens);
        if sum == used {
            return json!({
                "input_tokens": spec.input_tokens,
                "cache_creation_input_tokens": spec.cache_write_tokens,
                "cache_read_input_tokens": spec.cache_read_tokens,
                "output_tokens": spec.output_tokens,
            });
        }
        let output = spec.output_tokens.min(used);
        let rem = used - output;
        let cache_write = spec.cache_write_tokens.min(rem);
        let rem = rem - cache_write;
        let cache_read = spec.cache_read_tokens.min(rem);
        let input = rem - cache_read;
        return json!({
            "input_tokens": input,
            "cache_creation_input_tokens": cache_write,
            "cache_read_input_tokens": cache_read,
            "output_tokens": output,
        });
    }
    json!({
        "input_tokens": spec.input_tokens,
        "cache_creation_input_tokens": spec.cache_write_tokens,
        "cache_read_input_tokens": spec.cache_read_tokens,
        "output_tokens": spec.output_tokens,
    })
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
    permission_mode: &str,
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
                "current_permission_mode": permission_mode,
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

fn run_one_shot<R: Read, W: Write, E: Write>(
    cli: &CliOptions,
    scenario: &Scenario,
    env: &BTreeMap<String, String>,
    mut stdin: R,
    mut stdout: W,
    mut stderr: E,
) -> Result<i32, RunError> {
    // Drain stdin to EOF before handling the invocation so tests catch callers that leave piped
    // stdin open (real `pi --print` blocks until EOF, and real `claude -p` stalls for 3 s).
    io::copy(&mut stdin, &mut io::sink())?;
    let prompt = cli.prompt.clone().unwrap_or_default();
    let model = cli.model.clone().unwrap_or_default();
    let log_path = cli.resolve_stdin_log(scenario, env);
    if let Some(path) = &log_path {
        let mut logger = StdinLogger::open(path)?;
        let line = json!({
            "type": "one_shot",
            "model": model,
            "prompt": prompt,
        });
        let _ = logger.record_line(&line.to_string())?;
    }
    let index = match &log_path {
        Some(path) => {
            let mut counter_path = path.clone().into_os_string();
            counter_path.push(".one-shots");
            let counter_path = std::path::PathBuf::from(counter_path);
            let current = std::fs::read_to_string(&counter_path)
                .ok()
                .and_then(|text| text.trim().parse::<usize>().ok())
                .unwrap_or(0);
            std::fs::write(&counter_path, format!("{}\n", current + 1))?;
            current
        }
        None => 0,
    };
    let Some(spec) = scenario.one_shots.get(index) else {
        writeln!(
            stderr,
            "unexpected one-shot invocation {index} (configured {})",
            scenario.one_shots.len()
        )?;
        stderr.flush()?;
        return Ok(1);
    };
    if let Some(expected) = &spec.expect_prompt_contains
        && !prompt.contains(expected)
    {
        writeln!(
            stderr,
            "one-shot {index} expected prompt containing {expected:?}, got {prompt:?}"
        )?;
        stderr.flush()?;
        return Ok(1);
    }
    if let Some(expected) = &spec.expect_model
        && model != *expected
    {
        writeln!(
            stderr,
            "one-shot {index} expected model {expected:?}, got {model:?}"
        )?;
        stderr.flush()?;
        return Ok(1);
    }
    if spec.delay_ms > 0 {
        thread::sleep(Duration::from_millis(spec.delay_ms));
    }
    if spec.malformed {
        writeln!(stdout, "not valid json")?;
        stdout.flush()?;
        return Ok(spec.exit_code);
    }
    if scenario.wire == WireProtocol::Pi {
        let (stop_reason, content, error_message) = if let Some(error) = &spec.error {
            ("error", json!([]), Some(error.as_str()))
        } else {
            let text = spec.result.as_deref().unwrap_or_default();
            ("stop", json!([{"type": "text", "text": text}]), None)
        };
        let mut message = json!({
            "role": "assistant",
            "content": content,
            "provider": scenario.pi.provider,
            "model": model,
            "stopReason": stop_reason,
            "timestamp": 1,
        });
        if let Some(error) = error_message {
            message["errorMessage"] = json!(error);
        }
        let line = json!({ "type": "message_end", "message": message });
        writeln!(stdout, "{line}")?;
    } else if let Some(error) = &spec.error {
        let line = json!({
            "type": "result",
            "subtype": "success",
            "is_error": true,
            "result": error,
        });
        writeln!(stdout, "{line}")?;
    } else {
        let text = spec.result.as_deref().unwrap_or_default();
        let line = json!({
            "type": "result",
            "subtype": "success",
            "is_error": false,
            "result": text,
        });
        writeln!(stdout, "{line}")?;
    }
    stdout.flush()?;
    Ok(spec.exit_code)
}
