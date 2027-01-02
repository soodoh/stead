//! Scripted ACP v1 and ACP v2 JSON-RPC 2.0 wire engine for `stead-fake-harness`.

use std::borrow::Cow;
use std::collections::{BTreeMap, VecDeque};
use std::io::{Read, Write};
use std::path::Path;
use std::sync::mpsc::Receiver;
use std::thread;
use std::time::{Duration, Instant};

use serde_json::{Value, json};

use crate::cli::CliOptions;
use crate::engine::{
    CrashResumeState, DEFAULT_WAIT_FOR_INTERRUPT_MS, HOLD_TIMEOUT, InboundEvent, RunError,
    next_inbound_entry, spawn_stdin_reader,
};
use crate::log::{StdinFrameKind, StdinLogEntry, StdinLogger, extract_acp_prompt_text};
use crate::mcp::{self, McpServerConfig};
use crate::scenario::{
    Action, ApprovalSpec, HoldSpec, McpCallSpec, ModelOptionSpec, Scenario, TurnOutcomeSpec,
    TurnSpec, TurnUsageSpec,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum AcpVersion {
    V1,
    V2,
}

#[derive(Clone, Copy)]
enum StreamKind {
    AgentMessage { record_history: bool },
    AgentThought,
}

impl StreamKind {
    fn names(self) -> (&'static str, &'static str) {
        match self {
            Self::AgentMessage { .. } => ("agent_message_chunk", "agent_message"),
            Self::AgentThought => ("agent_thought_chunk", "agent_thought"),
        }
    }

    fn record_history(self) -> bool {
        matches!(
            self,
            Self::AgentMessage {
                record_history: true
            }
        )
    }
}

enum AcpFlow {
    Continue,
    Cancelled,
    Exited(i32),
}

struct AcpContext<'a, W, E> {
    version: AcpVersion,
    cli: &'a CliOptions,
    env: &'a BTreeMap<String, String>,
    scenario: &'a Scenario,
    session_id: String,
    active_session_id: String,
    current_mode: String,
    current_model: String,
    mcp_servers: BTreeMap<String, McpServerConfig>,
    history: Vec<Value>,
    v1_tool_outputs: BTreeMap<String, String>,
    cumulative_cost_usd: f64,
    state: CrashResumeState,
    using_resume_turns: bool,
    stdout: W,
    stderr: E,
    rx: Receiver<InboundEvent>,
    stdin_eof: bool,
    seq: u64,
    turn_usage: Option<TurnUsageSpec>,
    queued_prompts: VecDeque<(Value, String)>,
    probed_stead_mcp: bool,
    /// The values that model options were set to, by their ids.
    option_values: BTreeMap<String, Value>,
}

impl<'a, W: Write, E: Write> AcpContext<'a, W, E> {
    fn next_id(&mut self, prefix: &str) -> String {
        self.seq += 1;
        format!("{prefix}-{:04}", self.seq)
    }

    fn write_json(&mut self, value: &Value) -> Result<(), RunError> {
        serde_json::to_writer(&mut self.stdout, value)?;
        self.stdout.write_all(b"\n")?;
        self.stdout.flush()?;
        Ok(())
    }

    fn respond_result(&mut self, id: &Value, result: Value) -> Result<(), RunError> {
        self.write_json(&json!({
            "jsonrpc": "2.0",
            "id": id,
            "result": result,
        }))
    }

    fn respond_error(
        &mut self,
        id: &Value,
        code: i32,
        message: impl Into<String>,
    ) -> Result<(), RunError> {
        self.write_json(&json!({
            "jsonrpc": "2.0",
            "id": id,
            "error": { "code": code, "message": message.into() },
        }))
    }

    fn emit_update(&mut self, update: Value) -> Result<(), RunError> {
        self.write_json(&json!({
            "jsonrpc": "2.0",
            "method": "session/update",
            "params": {
                "sessionId": self.active_session_id,
                "update": update,
            },
        }))
    }

    fn persist_state(&mut self) -> Result<(), RunError> {
        self.state.session_id = Some(self.session_id.clone());
        self.state.acp_history.clone_from(&self.history);
        self.state.acp_mode = Some(self.current_mode.clone());
        self.state.acp_model = Some(self.current_model.clone());
        self.state.acp_seq = self.seq;
        self.state.cumulative_cost_usd = self.cumulative_cost_usd;
        self.state.save(self.scenario.state_file.as_deref())
    }

    fn config_options(&self) -> Value {
        let id_key = match self.version {
            AcpVersion::V1 => "id",
            AcpVersion::V2 => "configId",
        };
        let mut options = json!([
            {
                id_key: "mode",
                "name": "Mode",
                "category": "mode",
                "type": "select",
                "currentValue": self.current_mode,
                "options": self.scenario.acp.modes,
            },
            {
                id_key: "model",
                "name": "Model",
                "category": "model",
                "type": "select",
                "currentValue": self.current_model,
                "options": self.scenario.acp.models,
            }
        ]);
        let list = options.as_array_mut().expect("a list");
        list.extend(self.offered_model_options().into_iter().map(|option| {
            let mut entry = json!({
                id_key: option.id,
                "name": option.name,
                "type": if option.choices.is_empty() { "boolean" } else { "select" },
                "currentValue": option.value,
            });
            if let Some(category) = option.category {
                entry["category"] = json!(category);
            }
            if !option.choices.is_empty() {
                entry["options"] = json!(option.choices);
            }
            entry
        }));
        options
    }

    /// The model options that the model in force offers, as they are set now.
    fn offered_model_options(&self) -> Vec<ModelOptionSpec> {
        let by_model = &self.scenario.model_options;
        let offered = by_model
            .get(&self.current_model)
            .or_else(|| by_model.get(""));
        let mut offered = offered.cloned().unwrap_or_default();
        for option in &mut offered {
            let set = self.option_values.get(&option.id);
            if let Some(value) = set.filter(|value| !option.is_fixed && option.takes(value)) {
                option.value = value.clone();
            }
        }
        offered
    }

    fn handle_initialize(&mut self, id: &Value, params: &Value) -> Result<(), RunError> {
        if self.scenario.initialize.delay_ms > 0 {
            thread::sleep(Duration::from_millis(self.scenario.initialize.delay_ms));
        }
        if let Some(error) = &self.scenario.initialize.error {
            return self.respond_error(id, -32000, error.clone());
        }
        let offered = params.get("protocolVersion").and_then(Value::as_u64);
        match self.version {
            AcpVersion::V1 => {
                if offered != Some(1) {
                    return self.respond_error(id, -32602, "Invalid params");
                }
                let mut session_caps = json!({});
                if self.scenario.acp.supports_resume {
                    session_caps["resume"] = json!({});
                }
                if self.scenario.acp.supports_fork {
                    session_caps["fork"] = json!({});
                }
                if self.scenario.acp.supports_system_prompt {
                    session_caps["systemPrompt"] = json!({});
                }
                let mut agent_caps = json!({
                    "loadSession": self.scenario.acp.supports_load,
                    "promptCapabilities": {
                        "image": self.scenario.acp.supports_image,
                        "audio": self.scenario.acp.supports_audio,
                        "embeddedContext": self.scenario.acp.supports_embedded_context,
                    },
                    "sessionCapabilities": session_caps,
                });
                if self.scenario.acp.supports_agy_system_prompt {
                    agent_caps["_meta"] = json!({
                        "antigravity": {
                            "systemPrompt": {
                                "append": true,
                            }
                        }
                    });
                }
                self.respond_result(
                    id,
                    json!({
                        "protocolVersion": 1,
                        "agentCapabilities": agent_caps,
                        "agentInfo": {
                            "name": self.scenario.acp.name,
                            "title": self.scenario.acp.title,
                            "version": self.scenario.acp.version,
                        },
                        "authMethods": self.scenario.acp.auth_methods,
                    }),
                )
            }
            AcpVersion::V2 => {
                if offered != Some(2) {
                    return self.respond_error(id, -32602, "Invalid params");
                }
                let mut prompt_caps = json!({});
                if self.scenario.acp.supports_image {
                    prompt_caps["image"] = json!({});
                }
                if self.scenario.acp.supports_audio {
                    prompt_caps["audio"] = json!({});
                }
                if self.scenario.acp.supports_embedded_context {
                    prompt_caps["embeddedContext"] = json!({});
                }
                let mut session_caps = json!({
                    "prompt": prompt_caps,
                });
                if self.scenario.acp.supports_stdio_mcp {
                    session_caps["mcp"] = json!({ "stdio": {} });
                }
                if self.scenario.acp.supports_fork {
                    session_caps["fork"] = json!({});
                }
                if self.scenario.acp.supports_system_prompt {
                    session_caps["systemPrompt"] = json!({});
                }
                if self.scenario.acp.emit_rewind_cursors {
                    session_caps["rewind"] = json!({});
                }
                self.respond_result(
                    id,
                    json!({
                        "protocolVersion": 2,
                        "info": {
                            "name": self.scenario.acp.name,
                            "title": self.scenario.acp.title,
                            "version": self.scenario.acp.version,
                        },
                        "capabilities": {
                            "session": session_caps
                        },
                    }),
                )
            }
        }
    }

    fn capture_mcp_servers(&mut self, params: &Value) {
        let parsed = mcp::parse_acp_servers(params);
        if !parsed.is_empty() {
            self.mcp_servers.extend(parsed);
        }
    }

    fn maybe_reject_mcp_servers(&mut self, id: &Value, params: &Value) -> Result<bool, RunError> {
        let has_servers = params
            .get("mcpServers")
            .and_then(Value::as_array)
            .is_some_and(|servers| !servers.is_empty());
        if has_servers && let Some(err) = self.scenario.acp.reject_mcp_servers_error.clone() {
            self.respond_error(id, -32602, err)?;
            return Ok(true);
        }
        Ok(false)
    }

    fn maybe_probe_stead_mcp(&mut self) -> Result<(), RunError> {
        if self.probed_stead_mcp || self.scenario.skip_mcp_tools_list {
            return Ok(());
        }
        if let Some(cfg) = self.mcp_servers.get("stead").cloned()
            && (cfg.env.contains_key("STEAD_HOLDER_SOCKET")
                || self.env.contains_key("STEAD_HOLDER_SOCKET"))
        {
            self.probed_stead_mcp = true;
            mcp::probe_tools_list(&cfg, self.env)
                .map_err(|err| RunError::Mcp(format!("failed to probe stead MCP server: {err}")))?;
        }
        Ok(())
    }

    fn open_existing_session(
        &mut self,
        params: &Value,
        turns: &mut VecDeque<(usize, &'a TurnSpec)>,
        replay_if_v1: bool,
    ) -> Result<(), RunError> {
        self.capture_mcp_servers(params);
        if let Some(sid) = params.get("sessionId").and_then(Value::as_str) {
            self.session_id = sid.to_owned();
            self.active_session_id = sid.to_owned();
        }
        if !self.using_resume_turns
            && self.state.next_turn == 0
            && !self.scenario.resume_turns.is_empty()
        {
            let (use_resume, next_turns) = self.state.starting_turns(self.scenario, true);
            self.using_resume_turns = use_resume;
            *turns = next_turns;
        }
        if replay_if_v1 && self.version == AcpVersion::V1 {
            self.replay_history()?;
        }
        Ok(())
    }

    fn emit_initial_commands(&mut self) -> Result<(), RunError> {
        if !self.scenario.acp.commands.is_empty() {
            self.emit_update(json!({
                "sessionUpdate": "available_commands_update",
                "availableCommands": self.scenario.acp.commands,
            }))?;
        }
        Ok(())
    }

    fn replay_history(&mut self) -> Result<(), RunError> {
        let items = self.history.clone();
        for item in items {
            let role = item.get("role").and_then(Value::as_str).unwrap_or("user");
            let text = item.get("text").and_then(Value::as_str).unwrap_or_default();
            let update_name = if role == "assistant" {
                "agent_message_chunk"
            } else {
                "user_message_chunk"
            };
            let mut update = json!({
                "sessionUpdate": update_name,
                "content": { "type": "text", "text": text },
            });
            if let Some(mid) = item.get("messageId") {
                update["messageId"] = mid.clone();
            }
            self.emit_update(update)?;
        }
        Ok(())
    }

    fn handle_session_fork(&mut self, id: &Value, params: &Value) -> Result<(), RunError> {
        if self.maybe_reject_mcp_servers(id, params)? {
            return Ok(());
        }
        self.capture_mcp_servers(params);
        self.maybe_probe_stead_mcp()?;
        let new_id = self.next_id("sess-fork");
        if let Some(target) = params.get("cursorId").and_then(Value::as_str)
            && let Some(pos) = self
                .history
                .iter()
                .position(|h| h.get("messageId").and_then(Value::as_str) == Some(target))
        {
            self.history.truncate(pos + 1);
        }
        self.session_id.clone_from(&new_id);
        self.active_session_id = new_id.clone();
        self.persist_state()?;
        self.respond_result(
            id,
            json!({
                "sessionId": new_id,
                "configOptions": self.config_options(),
            }),
        )
    }

    fn handle_session_rewind(&mut self, id: &Value, params: &Value) -> Result<(), RunError> {
        let Some(target) = params.get("cursorId").and_then(Value::as_str) else {
            return self.respond_error(id, -32602, "missing cursorId");
        };
        let (msg_id, keep_target) = match target.strip_prefix("before-") {
            Some(msg_id) => (msg_id, false),
            None => (target, true),
        };
        let Some(pos) = self
            .history
            .iter()
            .position(|h| h.get("messageId").and_then(Value::as_str) == Some(msg_id))
        else {
            return self.respond_error(id, -32602, format!("unknown cursorId {target}"));
        };
        self.history.truncate(pos + usize::from(keep_target));
        self.persist_state()?;
        if self.version == AcpVersion::V2 {
            self.emit_update(json!({
                "sessionUpdate": "session_rewound",
                "cursorId": target,
            }))?;
        }
        self.respond_result(id, json!({}))
    }

    fn usage_payload(&self, spec: &TurnUsageSpec) -> Value {
        json!({
            "totalTokens": spec.total(),
            "inputTokens": spec.input_tokens,
            "outputTokens": spec.output_tokens,
            "thoughtTokens": spec.thought_tokens,
            "cachedReadTokens": spec.cache_read_tokens,
            "cachedWriteTokens": spec.cache_write_tokens,
        })
    }

    fn emit_usage_updates(&mut self, spec: &TurnUsageSpec) -> Result<(), RunError> {
        let total = spec.total();
        let model = spec.model.as_deref().unwrap_or(&self.current_model);
        if self.version == AcpVersion::V2 {
            self.emit_update(json!({
                "sessionUpdate": "token_usage",
                "model": model,
                "usage": self.usage_payload(spec),
            }))?;
        }
        let used = spec.context_used.unwrap_or(total);
        let size = spec
            .context_window
            .unwrap_or(self.scenario.acp.context_size);
        let mut usage_update = json!({
            "sessionUpdate": "usage_update",
            "used": used,
            "size": size,
        });
        if spec.cost_usd.is_some() {
            usage_update["cost"] = json!({
                "amount": self.cumulative_cost_usd,
                "currency": "USD",
            });
        }
        self.emit_update(usage_update)
    }

    fn handle_mid_turn_entry(&mut self, entry: StdinLogEntry) -> Result<AcpFlow, RunError> {
        if entry.kind != StdinFrameKind::JsonRpc {
            return Ok(AcpFlow::Continue);
        }
        match entry.control_subtype.as_deref() {
            Some("session/cancel") => Ok(AcpFlow::Cancelled),
            Some("session/prompt") => {
                let req_id = entry.raw.get("id").cloned().unwrap_or(Value::Null);
                let text = extract_acp_prompt_text(&entry.raw);
                if self.version == AcpVersion::V2 {
                    let msg_id = self.next_id("user");
                    self.history.push(json!({
                        "role": "user",
                        "messageId": msg_id,
                        "text": text,
                    }));
                    self.persist_state()?;
                    self.emit_update(json!({
                        "sessionUpdate": "user_message",
                        "messageId": msg_id,
                        "content": [{ "type": "text", "text": text }],
                    }))?;
                    self.respond_result(&req_id, json!({ "messageId": msg_id }))?;
                    Ok(AcpFlow::Continue)
                } else {
                    // Gemini CLI drops the prompt it has when another comes.
                    self.queued_prompts.push_back((req_id, text));
                    Ok(AcpFlow::Cancelled)
                }
            }
            Some(
                method @ ("session/set_mode" | "session/set_model" | "session/set_config_option"),
            ) => {
                let req_id = entry.raw.get("id").cloned().unwrap_or(Value::Null);
                self.handle_session_setting(method, &req_id, &entry.raw["params"])?;
                Ok(AcpFlow::Continue)
            }
            _ => Ok(AcpFlow::Continue),
        }
    }

    fn handle_session_setting(
        &mut self,
        method: &str,
        id: &Value,
        params: &Value,
    ) -> Result<(), RunError> {
        match method {
            "session/set_mode" => {
                if let Some(mode) = params.get("modeId").and_then(Value::as_str) {
                    self.apply_mode(mode)?;
                }
                self.respond_result(id, json!({}))
            }
            "session/set_model" => {
                if let Some(model) = params.get("modelId").and_then(Value::as_str) {
                    self.apply_model(model)?;
                }
                self.respond_result(id, json!({}))
            }
            "session/set_config_option" => {
                let config_id = params.get("configId").and_then(Value::as_str);
                let mut offered = self.offered_model_options().into_iter();
                if let Some(option) = offered.find(|option| Some(option.id.as_str()) == config_id) {
                    thread::sleep(Duration::from_millis(option.delay_ms));
                    if let Some(error) = option.refusal {
                        return self.respond_error(id, -32602, error);
                    }
                    self.option_values
                        .insert(option.id, params["value"].clone());
                }
                self.apply_config_option(params)?;
                self.respond_result(id, json!({ "configOptions": self.config_options() }))
            }
            _ => Ok(()),
        }
    }

    fn apply_mode(&mut self, mode_id: &str) -> Result<(), RunError> {
        self.current_mode = mode_id.to_owned();
        self.persist_state()?;
        match self.version {
            AcpVersion::V1 => self.emit_update(json!({
                "sessionUpdate": "current_mode_update",
                "currentModeId": mode_id,
            })),
            AcpVersion::V2 => self.emit_update(json!({
                "sessionUpdate": "config_option_update",
                "configOptions": self.config_options(),
            })),
        }
    }

    fn apply_model(&mut self, model_id: &str) -> Result<(), RunError> {
        self.current_model = model_id.to_owned();
        self.persist_state()?;
        self.emit_update(json!({
            "sessionUpdate": "config_option_update",
            "configOptions": self.config_options(),
        }))
    }

    fn apply_config_option(&mut self, params: &Value) -> Result<(), RunError> {
        let config_id = params.get("configId").and_then(Value::as_str);
        let value = params.get("value").and_then(Value::as_str);
        match (config_id, value) {
            (Some("mode"), Some(mode)) => self.apply_mode(mode),
            (Some("model"), Some(model)) => self.apply_model(model),
            _ => Ok(()),
        }
    }

    fn wait_or_poll(&mut self, duration: Duration, stop_on_eof: bool) -> Result<AcpFlow, RunError> {
        let deadline = (!duration.is_zero()).then(|| Instant::now() + duration);
        while let Some(entry) =
            next_inbound_entry(&self.rx, &mut self.stdin_eof, deadline, stop_on_eof)?
        {
            match self.handle_mid_turn_entry(entry)? {
                AcpFlow::Continue => {}
                flow => return Ok(flow),
            }
        }
        Ok(AcpFlow::Continue)
    }

    fn wait_for_file(&mut self, path: &Path) -> Result<AcpFlow, RunError> {
        let deadline = Instant::now() + HOLD_TIMEOUT;
        while !path.exists() && Instant::now() < deadline {
            match self.wait_or_poll(Duration::from_millis(5), false)? {
                AcpFlow::Continue => {}
                flow => return Ok(flow),
            }
        }
        Ok(AcpFlow::Continue)
    }

    fn run_permission_request(&mut self, spec: &ApprovalSpec) -> Result<AcpFlow, RunError> {
        let req_id = spec
            .request_id
            .clone()
            .unwrap_or_else(|| self.next_id("perm"));
        let options = if spec.options.is_empty() {
            json!([
                { "optionId": "allow_once", "name": "Allow once", "kind": "allow_once" },
                { "optionId": "reject_once", "name": "Reject", "kind": "reject_once" }
            ])
        } else {
            Value::Array(spec.options.clone())
        };
        let title = spec.title.as_deref().unwrap_or(&spec.tool_name);
        let params = match self.version {
            AcpVersion::V1 => {
                let mut tool_call = json!({
                    "toolCallId": spec.tool_use_id,
                    "name": spec.tool_name,
                    "title": title,
                    "rawInput": spec.input,
                });
                if let Some(reason) = &spec.decision_reason {
                    tool_call["description"] = Value::String(reason.clone());
                }
                json!({
                    "sessionId": self.active_session_id,
                    "toolCall": tool_call,
                    "options": options,
                })
            }
            AcpVersion::V2 => {
                let mut p = json!({
                    "sessionId": self.active_session_id,
                    "title": title,
                    "subject": {
                        "type": "tool_call",
                        "toolCall": {
                            "toolCallId": spec.tool_use_id,
                            "name": spec.tool_name,
                            "title": title,
                            "rawInput": spec.input,
                        }
                    },
                    "options": options,
                });
                if let Some(reason) = &spec.decision_reason {
                    p["description"] = Value::String(reason.clone());
                }
                p
            }
        };
        self.write_json(&json!({
            "jsonrpc": "2.0",
            "id": req_id,
            "method": "session/request_permission",
            "params": params,
        }))?;
        let timeout =
            Duration::from_millis(spec.timeout_ms.unwrap_or(DEFAULT_WAIT_FOR_INTERRUPT_MS));
        let deadline = Some(Instant::now() + timeout);
        while let Some(entry) = next_inbound_entry(&self.rx, &mut self.stdin_eof, deadline, true)? {
            if entry.kind == StdinFrameKind::JsonRpc
                && entry.request_id.as_deref() == Some(req_id.as_str())
                && entry.control_subtype.is_none()
            {
                return Ok(AcpFlow::Continue);
            }
            match self.handle_mid_turn_entry(entry)? {
                AcpFlow::Continue => {}
                flow => return Ok(flow),
            }
        }
        Ok(AcpFlow::Continue)
    }

    fn stream_text<'c, I>(
        &mut self,
        kind: StreamKind,
        message_id: Option<&str>,
        chunks: I,
        chunk_delay_ms: u64,
        hold: Option<&HoldSpec>,
    ) -> Result<AcpFlow, RunError>
    where
        I: IntoIterator<Item = Cow<'c, str>>,
    {
        let (chunk_name, whole_name) = kind.names();
        let msg_id = message_id
            .map(str::to_owned)
            .unwrap_or_else(|| self.next_id("msg"));
        let mut full = String::new();
        for (idx, chunk) in chunks.into_iter().enumerate() {
            if let Some(hold) = hold.filter(|h| h.before_chunk == idx) {
                match self.wait_for_file(&hold.until_exists)? {
                    AcpFlow::Continue => {}
                    flow => return Ok(flow),
                }
            }
            match self.wait_or_poll(Duration::from_millis(chunk_delay_ms), false)? {
                AcpFlow::Continue => {}
                flow => return Ok(flow),
            }
            full.push_str(&chunk);
            self.emit_update(json!({
                "sessionUpdate": chunk_name,
                "messageId": msg_id,
                "content": { "type": "text", "text": chunk.as_ref() },
            }))?;
        }
        if self.version == AcpVersion::V2 {
            self.emit_update(json!({
                "sessionUpdate": whole_name,
                "messageId": msg_id,
                "content": [{ "type": "text", "text": full }],
            }))?;
            if kind.record_history() && self.scenario.acp.emit_rewind_cursors {
                self.emit_update(json!({
                    "sessionUpdate": "cursor_update",
                    "cursorId": msg_id,
                    "anchor": {
                        "type": "agent_message",
                        "messageId": msg_id,
                        "position": "after",
                    },
                    "capabilities": {
                        "rewind": {},
                        "fork": {},
                    },
                }))?;
            }
        }
        if kind.record_history() {
            self.history.push(json!({
                "role": "assistant",
                "messageId": msg_id,
                "text": full,
            }));
            self.persist_state()?;
        }
        Ok(AcpFlow::Continue)
    }

    fn run_mcp_call(&mut self, spec: &McpCallSpec) -> Result<(), RunError> {
        let cfg = mcp::resolve_server(spec, self.cli, self.env, &self.mcp_servers)
            .map_err(RunError::Mcp)?;
        let outcome = mcp::call_tool(&cfg, spec, self.env).map_err(RunError::Mcp)?;
        if !spec.emit_tool_events {
            return Ok(());
        }
        let call_id = spec
            .call_id
            .clone()
            .unwrap_or_else(|| self.next_id("call-mcp"));
        let start_update = match self.version {
            AcpVersion::V1 => "tool_call",
            AcpVersion::V2 => "tool_call_update",
        };
        self.emit_update(json!({
            "sessionUpdate": start_update,
            "toolCallId": call_id,
            "name": spec.tool,
            "title": spec.tool,
            "kind": "other",
            "status": "in_progress",
            "rawInput": spec.arguments,
        }))?;
        let status = if outcome.is_error {
            "failed"
        } else {
            "completed"
        };
        self.emit_update(json!({
            "sessionUpdate": "tool_call_update",
            "toolCallId": call_id,
            "status": status,
            "rawOutput": outcome.content,
            "content": [{ "type": "content", "content": { "type": "text", "text": outcome.text() } }],
        }))
    }

    fn run_actions(&mut self, actions: &[Action], in_child: bool) -> Result<AcpFlow, RunError> {
        for action in actions {
            match self.wait_or_poll(Duration::ZERO, false)? {
                AcpFlow::Continue => {}
                flow => return Ok(flow),
            }
            match action {
                Action::Delay { ms } => {
                    match self.wait_or_poll(Duration::from_millis(*ms), false)? {
                        AcpFlow::Continue => {}
                        flow => return Ok(flow),
                    }
                }
                Action::WaitForInterrupt { timeout_ms } => {
                    let ms = timeout_ms.unwrap_or(DEFAULT_WAIT_FOR_INTERRUPT_MS);
                    match self.wait_or_poll(Duration::from_millis(ms), true)? {
                        AcpFlow::Continue => {}
                        flow => return Ok(flow),
                    }
                }
                Action::Text {
                    message_id,
                    chunks,
                    chunk_delay_ms,
                    ..
                } => {
                    match self.stream_text(
                        StreamKind::AgentMessage {
                            record_history: !in_child,
                        },
                        message_id.as_deref(),
                        chunks.iter().map(|s| Cow::Borrowed(s.as_str())),
                        *chunk_delay_ms,
                        None,
                    )? {
                        AcpFlow::Continue => {}
                        flow => return Ok(flow),
                    }
                }
                Action::TextBurst {
                    message_id, burst, ..
                } => {
                    match self.stream_text(
                        StreamKind::AgentMessage {
                            record_history: !in_child,
                        },
                        message_id.as_deref(),
                        burst.chunks(),
                        burst.chunk_delay_ms,
                        burst.hold.as_ref(),
                    )? {
                        AcpFlow::Continue => {}
                        flow => return Ok(flow),
                    }
                }
                Action::Thinking {
                    message_id,
                    chunks,
                    chunk_delay_ms,
                    ..
                } => {
                    match self.stream_text(
                        StreamKind::AgentThought,
                        message_id.as_deref(),
                        chunks.iter().map(|s| Cow::Borrowed(s.as_str())),
                        *chunk_delay_ms,
                        None,
                    )? {
                        AcpFlow::Continue => {}
                        flow => return Ok(flow),
                    }
                }
                Action::ToolUse {
                    tool_use_id,
                    name,
                    input,
                    ..
                } => {
                    self.v1_tool_outputs.remove(tool_use_id);
                    let update_name = match self.version {
                        AcpVersion::V1 => "tool_call",
                        AcpVersion::V2 => "tool_call_update",
                    };
                    self.emit_update(json!({
                        "sessionUpdate": update_name,
                        "toolCallId": tool_use_id,
                        "name": name,
                        "title": name,
                        "kind": "execute",
                        "status": "in_progress",
                        "rawInput": input,
                    }))?;
                }
                Action::ToolOutput { tool_use_id, delta } => match self.version {
                    AcpVersion::V1 => {
                        // AcpAdapter treats v1 tool_call_update.content as a replacement snapshot.
                        let cumulative = self
                            .v1_tool_outputs
                            .entry(tool_use_id.clone())
                            .or_default();
                        cumulative.push_str(delta);
                        let text = cumulative.clone();
                        self.emit_update(json!({
                            "sessionUpdate": "tool_call_update",
                            "toolCallId": tool_use_id,
                            "content": [{ "type": "content", "content": { "type": "text", "text": text } }],
                        }))?
                    }
                    AcpVersion::V2 => self.emit_update(json!({
                        "sessionUpdate": "tool_call_content_chunk",
                        "toolCallId": tool_use_id,
                        "content": { "type": "content", "content": { "type": "text", "text": delta } },
                    }))?,
                },
                Action::ToolResult {
                    tool_use_id,
                    content,
                    is_error,
                    ..
                } => {
                    self.v1_tool_outputs.remove(tool_use_id);
                    let status = if *is_error { "failed" } else { "completed" };
                    self.emit_update(json!({
                        "sessionUpdate": "tool_call_update",
                        "toolCallId": tool_use_id,
                        "status": status,
                        "rawOutput": content,
                    }))?;
                }
                Action::Approval(spec) => match self.run_permission_request(spec)? {
                    AcpFlow::Continue => {}
                    flow => return Ok(flow),
                },
                Action::Plan { entries } => match self.version {
                    AcpVersion::V1 => self.emit_update(json!({
                        "sessionUpdate": "plan",
                        "entries": entries,
                    }))?,
                    AcpVersion::V2 => self.emit_update(json!({
                        "sessionUpdate": "plan_update",
                        "plan": {
                            "type": "items",
                            "planId": "plan-1",
                            "entries": entries,
                        },
                    }))?,
                },
                Action::Mode { mode_id } => self.apply_mode(mode_id)?,
                Action::Model { model_id } => self.apply_model(model_id)?,
                Action::Commands { commands } => self.emit_update(json!({
                    "sessionUpdate": "available_commands_update",
                    "availableCommands": commands,
                }))?,
                Action::ChildSession {
                    session_id,
                    actions,
                } => {
                    self.emit_update(json!({
                        "sessionUpdate": "subagent_update",
                        "sessionId": session_id,
                        "capabilities": { "cancel": {} },
                        "state": { "state": "running" },
                    }))?;
                    let prev = std::mem::replace(&mut self.active_session_id, session_id.clone());
                    let flow = self.run_actions(actions, true)?;
                    self.active_session_id = prev;
                    if !matches!(flow, AcpFlow::Exited(_)) {
                        let stop_reason = match flow {
                            AcpFlow::Cancelled => "cancelled",
                            _ => "end_turn",
                        };
                        let mut state = json!({
                            "state": "idle",
                            "stopReason": stop_reason,
                        });
                        if self.version == AcpVersion::V2 {
                            state["background"] = json!([]);
                        }
                        self.emit_update(json!({
                            "sessionUpdate": "subagent_update",
                            "sessionId": session_id,
                            "state": state,
                        }))?;
                    }
                    match flow {
                        AcpFlow::Continue => {}
                        other => return Ok(other),
                    }
                }
                Action::TurnUsage(spec) => {
                    if let Some(model) = &spec.model {
                        self.current_model = model.clone();
                    }
                    if let Some(cost) = spec.cost_usd {
                        self.cumulative_cost_usd += cost;
                        self.persist_state()?;
                    }
                    self.emit_usage_updates(spec)?;
                    self.turn_usage = Some(spec.clone());
                }
                Action::Notify { message, level } => {
                    let severity = level.as_deref().unwrap_or("info");
                    self.emit_update(json!({
                        "sessionUpdate": "notice",
                        "severity": severity,
                        "title": message,
                    }))?;
                }
                Action::McpCall(spec) => self.run_mcp_call(spec)?,
                Action::Compact { compaction_id } => {
                    let cid = compaction_id
                        .clone()
                        .unwrap_or_else(|| self.next_id("cmp"));
                    self.emit_update(json!({
                        "sessionUpdate": "compaction_update",
                        "compactionId": cid,
                        "status": "completed",
                    }))?;
                }
                Action::ConsumeSteers => {}
                Action::RawJson { value } => self.write_json(value)?,
                Action::Stderr { text } => {
                    self.stderr.write_all(text.as_bytes())?;
                    self.stderr.flush()?;
                }
                Action::Exit { code } => {
                    self.persist_state()?;
                    self.stdout.flush()?;
                    self.stderr.flush()?;
                    return Ok(AcpFlow::Exited(*code));
                }
                Action::Result(_)
                | Action::UsageLimit { .. }
                | Action::RateLimitEvent { .. }
                | Action::Question { .. }
                | Action::Dialog(_)
                | Action::Subagent(_) => {
                    return Err(RunError::UnsupportedAction {
                        wire: match self.version {
                            AcpVersion::V1 => "acp_v1",
                            AcpVersion::V2 => "acp_v2",
                        },
                        action: format!("{action:?}"),
                    });
                }
            }
        }
        Ok(AcpFlow::Continue)
    }

    fn run_turn(
        &mut self,
        req_id: &Value,
        turn_index: usize,
        turn: &TurnSpec,
        prompt: &str,
    ) -> Result<Option<i32>, RunError> {
        if let Some(expected) = &turn.expect_prompt_contains
            && !prompt.contains(expected.as_str())
        {
            return Err(RunError::PromptMismatch {
                turn_index,
                expected: expected.clone(),
                actual: prompt.to_owned(),
            });
        }
        self.v1_tool_outputs.clear();
        self.state.advance_turn(self.using_resume_turns);
        let msg_id = self.next_id("user");
        self.history.push(json!({
            "role": "user",
            "messageId": msg_id,
            "text": prompt,
        }));
        self.persist_state()?;
        self.turn_usage = None;

        if self.version == AcpVersion::V2 {
            self.emit_update(json!({
                "sessionUpdate": "state_update",
                "state": "running",
            }))?;
            self.emit_update(json!({
                "sessionUpdate": "user_message",
                "messageId": msg_id,
                "content": [{ "type": "text", "text": prompt }],
            }))?;
            if self.scenario.acp.emit_rewind_cursors {
                self.emit_update(json!({
                    "sessionUpdate": "cursor_update",
                    "cursorId": format!("before-{msg_id}"),
                    "anchor": {
                        "type": "user_message",
                        "messageId": msg_id,
                        "position": "before",
                    },
                    "capabilities": {
                        "rewind": {},
                        "fork": {},
                    },
                }))?;
            }
            self.respond_result(req_id, json!({ "messageId": msg_id }))?;
        }

        let flow = self.run_actions(&turn.actions, false)?;
        let stop_reason = match flow {
            AcpFlow::Exited(code) => return Ok(Some(code)),
            AcpFlow::Cancelled => "cancelled",
            AcpFlow::Continue => match turn.result.as_ref().map(|r| r.outcome) {
                Some(TurnOutcomeSpec::Interrupted) => "cancelled",
                Some(TurnOutcomeSpec::Failed) => "error",
                _ => "end_turn",
            },
        };

        // Persist updated sequence counters and turn state before writing the terminal frame so
        // clean EOF exit or an external kill right after Turn end never resumes with stale IDs.
        self.persist_state()?;
        let usage_opt = self.turn_usage.clone().map(|u| self.usage_payload(&u));
        match self.version {
            AcpVersion::V1 => {
                if stop_reason == "error" {
                    let msg = turn
                        .result
                        .as_ref()
                        .and_then(|r| r.error.as_deref())
                        .unwrap_or("simulated ACP error");
                    self.respond_error(req_id, -32603, msg)?;
                } else {
                    let mut result = json!({ "stopReason": stop_reason });
                    if let Some(usage) = usage_opt {
                        result["usage"] = usage;
                    }
                    self.respond_result(req_id, result)?;
                }
            }
            AcpVersion::V2 => {
                let mut idle = json!({
                    "sessionUpdate": "state_update",
                    "state": "idle",
                    "stopReason": stop_reason,
                    "background": [],
                });
                if stop_reason == "error" {
                    let msg = turn
                        .result
                        .as_ref()
                        .and_then(|r| r.error.as_deref())
                        .unwrap_or("simulated ACP error");
                    idle["error"] = json!({ "code": -32603, "message": msg });
                }
                if let Some(usage) = usage_opt {
                    idle["usage"] = usage;
                }
                self.emit_update(idle)?;
            }
        }
        Ok(None)
    }
    fn handle_idle_entry(
        &mut self,
        entry: StdinLogEntry,
        turns: &mut VecDeque<(usize, &'a TurnSpec)>,
    ) -> Result<(), RunError> {
        if entry.kind != StdinFrameKind::JsonRpc {
            return Ok(());
        }
        let id = entry.raw.get("id").cloned().unwrap_or(Value::Null);
        let params = &entry.raw["params"];
        match entry.control_subtype.as_deref() {
            Some("initialize") => self.handle_initialize(&id, params)?,
            Some("session/new") => {
                if self.maybe_reject_mcp_servers(&id, params)? {
                    return Ok(());
                }
                self.capture_mcp_servers(params);
                self.maybe_probe_stead_mcp()?;
                self.emit_initial_commands()?;
                self.respond_result(
                    &id,
                    json!({
                        "sessionId": self.session_id,
                        "configOptions": self.config_options(),
                    }),
                )?;
            }
            Some("session/load" | "session/resume") => {
                if self.maybe_reject_mcp_servers(&id, params)? {
                    return Ok(());
                }
                let is_load = entry.control_subtype.as_deref() == Some("session/load");
                self.open_existing_session(params, turns, is_load)?;
                self.maybe_probe_stead_mcp()?;
                self.respond_result(
                    &id,
                    json!({
                        "sessionId": self.session_id,
                        "configOptions": self.config_options(),
                    }),
                )?;
            }
            Some("session/fork") => self.handle_session_fork(&id, params)?,
            Some("session/rewind") => self.handle_session_rewind(&id, params)?,
            Some(
                method @ ("session/set_mode" | "session/set_model" | "session/set_config_option"),
            ) => {
                self.handle_session_setting(method, &id, params)?;
            }
            Some("session/prompt") => {
                let prompt = extract_acp_prompt_text(&entry.raw);
                self.queued_prompts.push_back((id, prompt));
            }
            Some("session/cancel") => {
                if self.version == AcpVersion::V2 {
                    for (req_id, _) in std::mem::take(&mut self.queued_prompts) {
                        self.respond_error(&req_id, -32800, "cancelled")?;
                    }
                }
            }
            Some(other) if !id.is_null() => {
                self.respond_error(&id, -32601, format!("method not found: {other}"))?;
            }
            _ => {}
        }
        Ok(())
    }
}

pub(crate) fn run_acp<R, W, E>(
    cli: &CliOptions,
    scenario: &Scenario,
    env: &BTreeMap<String, String>,
    stdin: R,
    stdout: W,
    stderr: E,
    version: AcpVersion,
) -> Result<i32, RunError>
where
    R: Read + Send + 'static,
    W: Write,
    E: Write,
{
    let resolved = cli.resolve_session(scenario);
    let state = CrashResumeState::load(scenario.state_file.as_deref())?;
    let is_resumed = resolved.resumed || state.next_turn > 0 || !state.acp_history.is_empty();
    let (using_resume_turns, mut turns) = state.starting_turns(scenario, is_resumed);
    let session_id = state.session_id.clone().unwrap_or(resolved.id);
    let history = if !state.acp_history.is_empty() {
        state.acp_history.clone()
    } else {
        scenario.acp.replay_messages.clone()
    };
    let current_mode = state
        .acp_mode
        .clone()
        .unwrap_or_else(|| scenario.acp.current_mode.clone());
    let current_model = state
        .acp_model
        .clone()
        .unwrap_or_else(|| scenario.acp.current_model.clone());
    let initial_seq = state.acp_seq.max(history.len() as u64);
    let cumulative_cost_usd = state.cumulative_cost_usd;
    let logger = match cli.resolve_stdin_log(scenario, env) {
        Some(path) => Some(StdinLogger::open(&path)?),
        None => None,
    };
    let rx = spawn_stdin_reader(stdin, logger);

    let mut ctx = AcpContext {
        version,
        cli,
        env,
        scenario,
        active_session_id: session_id.clone(),
        session_id,
        current_mode,
        current_model,
        mcp_servers: BTreeMap::new(),
        history,
        v1_tool_outputs: BTreeMap::new(),
        cumulative_cost_usd,
        state,
        using_resume_turns,
        stdout,
        stderr,
        rx,
        stdin_eof: false,
        seq: initial_seq,
        turn_usage: None,
        queued_prompts: VecDeque::new(),
        probed_stead_mcp: false,
        option_values: BTreeMap::new(),
    };

    loop {
        if !ctx.queued_prompts.is_empty()
            && ctx.version == AcpVersion::V2
            && ctx.scenario.acp.prompt_ack_delay_ms > 0
        {
            // Give a paired `session/cancel` a deterministic window to cancel queued v2 prompts with -32800.
            let deadline =
                Some(Instant::now() + Duration::from_millis(ctx.scenario.acp.prompt_ack_delay_ms));
            while !ctx.queued_prompts.is_empty()
                && let Some(entry) =
                    next_inbound_entry(&ctx.rx, &mut ctx.stdin_eof, deadline, true)?
            {
                ctx.handle_idle_entry(entry, &mut turns)?;
            }
        }

        if let Some((req_id, prompt)) = ctx.queued_prompts.pop_front() {
            let Some((turn_idx, turn_spec)) = turns.pop_front() else {
                let scripted_turns = if ctx.using_resume_turns {
                    ctx.scenario.resume_turns.len()
                } else {
                    ctx.scenario.turns.len()
                };
                return Err(RunError::UnexpectedTurn {
                    scripted_turns,
                    prompt,
                });
            };
            if let Some(code) = ctx.run_turn(&req_id, turn_idx, turn_spec, &prompt)? {
                return Ok(code);
            }
            if ctx.scenario.exit_after_turns && turns.is_empty() {
                return Ok(ctx.scenario.exit_code);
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
            InboundEvent::Entry(entry) => ctx.handle_idle_entry(entry, &mut turns)?,
        }
    }

    Ok(scenario.exit_code)
}
