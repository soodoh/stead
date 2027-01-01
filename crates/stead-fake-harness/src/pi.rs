//! Scripted pi `--mode rpc` wire execution engine for `stead-fake-harness`.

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
use crate::log::{StdinFrameKind, StdinLogEntry, StdinLogger};
use crate::mcp;
use crate::scenario::{
    Action, DialogSpec, HoldSpec, McpCallSpec, Scenario, TurnOutcomeSpec, TurnSpec, TurnUsageSpec,
};

struct PiAbort {
    request_id: Option<String>,
}

enum PiFlow {
    Continue,
    Aborted(PiAbort),
    Exited(i32),
}

struct QueuedItem {
    text: String,
}

#[derive(Default)]
struct TurnState {
    assistant_ts: Option<i64>,
    assistant_content: Vec<Value>,
    tool_results: Vec<Value>,
    pending_tool_names: BTreeMap<String, String>,
    tool_outputs: BTreeMap<String, String>,
}

struct PiContext<'a, W, E> {
    cli: &'a CliOptions,
    env: &'a BTreeMap<String, String>,
    scenario: &'a Scenario,
    session_id: String,
    session_name: Option<String>,
    model: String,
    stdout: W,
    stderr: E,
    rx: Receiver<InboundEvent>,
    stdin_eof: bool,
    steering_queue: VecDeque<QueuedItem>,
    follow_up_queue: VecDeque<QueuedItem>,
    entries: Vec<Value>,
    leaf_id: Option<String>,
    state: CrashResumeState,
    using_resume_turns: bool,
    seq: u64,
    timestamp_ms: i64,
    turn_usage: Option<TurnUsageSpec>,
    active_messages: Vec<Value>,
    streaming: bool,
    compacting: bool,
    pending_aborts: Vec<String>,
    probed_stead_mcp: bool,
}

impl<'a, W: Write, E: Write> PiContext<'a, W, E> {
    fn next_id(&mut self, prefix: &str) -> String {
        self.seq += 1;
        format!("{prefix}-{:04}", self.seq)
    }

    fn next_entry_id(&mut self) -> String {
        self.seq += 1;
        format!("e{:07x}", self.seq)
    }

    fn next_timestamp(&mut self) -> i64 {
        self.timestamp_ms += 1;
        self.timestamp_ms
    }

    fn write_json(&mut self, value: &Value) -> Result<(), RunError> {
        serde_json::to_writer(&mut self.stdout, value)?;
        self.stdout.write_all(b"\n")?;
        self.stdout.flush()?;
        Ok(())
    }

    fn persist_state(&mut self) -> Result<(), RunError> {
        self.state.session_id = Some(self.session_id.clone());
        self.state.model = Some(self.model.clone());
        self.state.pi_entries.clone_from(&self.entries);
        self.state.pi_leaf_id.clone_from(&self.leaf_id);
        self.state.pi_session_name.clone_from(&self.session_name);
        self.state.pi_seq = self.seq;
        self.state.pi_timestamp_ms = self.timestamp_ms;
        self.state.save(self.scenario.state_file.as_deref())
    }

    fn emit_stead_status(&mut self, payload: Value) -> Result<(), RunError> {
        let id = self.next_id("00000000-0000-4000-8000");
        self.persist_state()?;
        let text = serde_json::to_string(&payload)?;
        self.write_json(&json!({
            "type": "extension_ui_request",
            "id": id,
            "method": "setStatus",
            "statusKey": "stead",
            "statusText": text,
        }))
    }

    fn emit_session_report(&mut self) -> Result<(), RunError> {
        if let Some(reason) = self.scenario.pi.mcp_rejected.clone() {
            self.emit_stead_status(json!({
                "type": "mcp_rejected",
                "server": "stead",
                "reason": reason,
            }))?;
        }
        self.emit_stead_status(json!({
            "type": "session",
            "id": self.session_id,
            "version": self.scenario.pi.version,
        }))?;
        // Steady waits for the first ModelOptionsChanged before sending a Turn's first prompt.
        self.emit_stead_status(json!({
            "type": "fast_mode",
            "available": false,
            "enabled": false,
        }))
    }

    fn maybe_probe_stead_mcp(&mut self) -> Result<(), RunError> {
        if self.probed_stead_mcp
            || self.scenario.skip_mcp_tools_list
            || self.scenario.pi.mcp_rejected.is_some()
        {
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

    fn record_message_entry(
        &mut self,
        role: &str,
        message: &Value,
        ts: i64,
    ) -> Result<(), RunError> {
        let entry_id = self.next_entry_id();
        let entry = json!({
            "type": "message",
            "id": entry_id,
            "parentId": self.leaf_id,
            "timestamp": format_ts(ts),
            "message": message,
        });
        self.entries.push(entry);
        self.leaf_id = Some(entry_id.clone());
        self.persist_state()?;
        self.emit_stead_status(json!({
            "type": "entry",
            "id": entry_id,
            "role": role,
            "timestamp": ts,
        }))
    }

    fn usage_json(&self) -> Value {
        let (input, cache_read, cache_write, output, cost_total) = match &self.turn_usage {
            Some(u) => (
                u.input_tokens,
                u.cache_read_tokens,
                u.cache_write_tokens,
                u.output_tokens,
                u.cost_usd.unwrap_or(0.0),
            ),
            None => (10, 0, 0, 10, 0.0),
        };
        json!({
            "input": input,
            "output": output,
            "cacheRead": cache_read,
            "cacheWrite": cache_write,
            "totalTokens": input + output + cache_read + cache_write,
            "cost": {
                "input": 0.0,
                "output": 0.0,
                "cacheRead": 0.0,
                "cacheWrite": 0.0,
                "total": cost_total,
            }
        })
    }

    fn zero_usage_json() -> Value {
        json!({
            "input": 0,
            "output": 0,
            "cacheRead": 0,
            "cacheWrite": 0,
            "totalTokens": 0,
            "cost": {
                "input": 0,
                "output": 0,
                "cacheRead": 0,
                "cacheWrite": 0,
                "total": 0
            }
        })
    }

    fn emit_queue_update(&mut self) -> Result<(), RunError> {
        let steering: Vec<&str> = self
            .steering_queue
            .iter()
            .map(|i| i.text.as_str())
            .collect();
        let follow_up: Vec<&str> = self
            .follow_up_queue
            .iter()
            .map(|i| i.text.as_str())
            .collect();
        self.write_json(&json!({
            "type": "queue_update",
            "steering": steering,
            "followUp": follow_up,
        }))
    }

    fn respond_ok(&mut self, id: &str, command: &str, data: Option<Value>) -> Result<(), RunError> {
        let mut frame = json!({
            "id": id,
            "type": "response",
            "command": command,
            "success": true,
        });
        if let Some(data) = data {
            frame["data"] = data;
        }
        self.write_json(&frame)
    }

    fn respond_err(
        &mut self,
        id: &str,
        command: &str,
        error: impl Into<String>,
    ) -> Result<(), RunError> {
        self.write_json(&json!({
            "id": id,
            "type": "response",
            "command": command,
            "success": false,
            "error": error.into(),
        }))
    }

    fn handle_get_available_models(&mut self, id: &str) -> Result<(), RunError> {
        if self.scenario.pi.models_delay_ms > 0 {
            thread::sleep(Duration::from_millis(self.scenario.pi.models_delay_ms));
        }
        if let Some(err) = self.scenario.pi.models_error.clone() {
            return self.respond_err(id, "get_available_models", err);
        }
        let models = self
            .scenario
            .pi
            .available_models
            .clone()
            .unwrap_or_else(|| {
                vec![json!({
                    "id": self.model,
                    "name": self.model,
                    "provider": self.scenario.pi.provider,
                    "reasoning": self.scenario.pi.reasoning,
                })]
            });
        self.respond_ok(
            id,
            "get_available_models",
            Some(json!({ "models": models })),
        )
    }

    fn handle_get_state(&mut self, id: &str) -> Result<(), RunError> {
        self.maybe_probe_stead_mcp()?;
        // The Stead pi extension reports the session and version before get_state returns.
        self.emit_session_report()?;
        let pending = self.steering_queue.len() + self.follow_up_queue.len();
        let no_models = self
            .scenario
            .pi
            .available_models
            .as_ref()
            .is_some_and(Vec::is_empty);
        let model = if no_models {
            Value::Null
        } else {
            json!({
                "id": self.model,
                "name": self.model,
                "api": "openai-completions",
                "provider": self.scenario.pi.provider,
                "reasoning": self.scenario.pi.reasoning,
                "input": self.scenario.pi.input_modalities,
                "cost": { "input": 1, "output": 5, "cacheRead": 0.1, "cacheWrite": 1.25 },
                "contextWindow": self.scenario.pi.context_window,
                "maxTokens": 8000,
            })
        };
        let mut data = json!({
            "model": model,
            "thinkingLevel": self.scenario.pi.thinking_level,
            "isStreaming": self.streaming,
            "isCompacting": self.compacting,
            "steeringMode": self.scenario.pi.steering_mode,
            "followUpMode": self.scenario.pi.follow_up_mode,
            "sessionId": self.session_id,
            "autoCompactionEnabled": true,
            "messageCount": self.entries.len(),
            "pendingMessageCount": pending,
        });
        if let Some(file) = &self.scenario.pi.session_file {
            data["sessionFile"] = Value::String(file.clone());
        }
        self.respond_ok(id, "get_state", Some(data))
    }

    fn handle_clear_queue(&mut self, id: &str) -> Result<(), RunError> {
        let steering: Vec<String> = self.steering_queue.drain(..).map(|i| i.text).collect();
        let follow_up: Vec<String> = self.follow_up_queue.drain(..).map(|i| i.text).collect();
        self.emit_queue_update()?;
        self.respond_ok(
            id,
            "clear_queue",
            Some(json!({ "steering": steering, "followUp": follow_up })),
        )
    }

    fn handle_compact(&mut self, id: &str) -> Result<(), RunError> {
        self.compacting = true;
        self.write_json(&json!({ "type": "compaction_start", "reason": "manual" }))?;
        if let Some(err) = self.scenario.pi.compact_error.clone() {
            self.write_json(&json!({
                "type": "compaction_end",
                "reason": "manual",
                "errorMessage": err,
                "aborted": false,
                "willRetry": false,
            }))?;
            self.compacting = false;
            return self.respond_err(id, "compact", err);
        }
        let first_kept = self.leaf_id.clone().unwrap_or_default();
        let result = json!({
            "summary": self.scenario.pi.compact_summary,
            "firstKeptEntryId": first_kept,
            "tokensBefore": 1000,
            "estimatedTokensAfter": 250,
            "usage": Self::zero_usage_json(),
        });
        let entry_id = self.next_entry_id();
        let ts = self.next_timestamp();
        self.entries.push(json!({
            "type": "compaction",
            "id": entry_id,
            "parentId": self.leaf_id,
            "timestamp": format_ts(ts),
            "summary": self.scenario.pi.compact_summary,
            "firstKeptEntryId": first_kept,
        }));
        self.leaf_id = Some(entry_id);
        self.persist_state()?;
        self.write_json(&json!({
            "type": "compaction_end",
            "reason": "manual",
            "result": result,
            "aborted": false,
            "willRetry": false,
        }))?;
        self.compacting = false;
        self.respond_ok(id, "compact", Some(result))
    }

    /// Compacts for an extension until `until_exists` does, and refuses the prompt that came first and
    /// any later one.
    fn compact_for_extension(
        &mut self,
        prompt_id: &str,
        until_exists: &Path,
    ) -> Result<(), RunError> {
        self.compacting = true;
        self.write_json(&json!({ "type": "compaction_start", "reason": "manual" }))?;
        self.refuse_prompt(prompt_id)?;
        let flow = self.wait_for_file(until_exists)?;
        self.compacting = false;
        self.write_json(&json!({
            "type": "compaction_end",
            "reason": "manual",
            "aborted": matches!(flow, PiFlow::Aborted(_)),
            "willRetry": false,
        }))?;
        if let PiFlow::Aborted(PiAbort {
            request_id: Some(id),
        }) = flow
        {
            self.respond_ok(&id, "abort", None)?;
        }
        Ok(())
    }

    fn refuse_prompt(&mut self, id: &str) -> Result<(), RunError> {
        let error = "Cannot submit a prompt while compaction is in progress. Wait for compaction \
                     to finish and retry.";
        self.respond_err(id, "prompt", error)
    }

    fn handle_new_session(&mut self, id: &str) -> Result<(), RunError> {
        self.seq += 1;
        self.session_id = format!("00000000-0000-4000-8000-f{:011x}", self.seq);
        self.entries.clear();
        self.leaf_id = None;
        self.session_name = None;
        self.persist_state()?;
        // Emit stead session report before replying to new_session.
        self.emit_session_report()?;
        self.respond_ok(id, "new_session", Some(json!({ "cancelled": false })))
    }

    fn handle_set_session_name(&mut self, id: &str, name: &str) -> Result<(), RunError> {
        self.session_name = Some(name.to_owned());
        self.persist_state()?;
        self.write_json(&json!({
            "type": "session_info_changed",
            "name": name,
        }))?;
        self.respond_ok(id, "set_session_name", None)
    }

    fn handle_get_entries(&mut self, id: &str, since: Option<&str>) -> Result<(), RunError> {
        let slice = match since {
            None => &self.entries[..],
            Some(anchor) => match self
                .entries
                .iter()
                .position(|e| e.get("id").and_then(Value::as_str) == Some(anchor))
            {
                Some(idx) => &self.entries[idx + 1..],
                None => return self.respond_err(id, "get_entries", format!("no entry {anchor}")),
            },
        };
        self.respond_ok(
            id,
            "get_entries",
            Some(json!({ "entries": slice, "leafId": self.leaf_id })),
        )
    }

    fn handle_rewind(&mut self, id: &str, target: &str) -> Result<(), RunError> {
        if self.scenario.pi.rewind_delay_ms > 0 {
            thread::sleep(Duration::from_millis(self.scenario.pi.rewind_delay_ms));
        }
        let configured_error = self.scenario.pi.rewind_error.clone();
        if let Some(error) = configured_error {
            self.write_json(&json!({
                "type": "extension_error",
                "extensionPath": "command:stead-rewind",
                "event": "command",
                "error": error,
            }))?;
            return self.respond_ok(id, "prompt", Some(json!({ "disposition": "handled" })));
        }
        let Some(last) = self.last_to_keep(target) else {
            self.write_json(&json!({
                "type": "extension_error",
                "extensionPath": "command:stead-rewind",
                "event": "command",
                "error": format!("this session has no entry {target}"),
            }))?;
            return self.respond_ok(id, "prompt", Some(json!({ "disposition": "handled" })));
        };
        let marker_id = self.next_entry_id();
        let ts = self.next_timestamp();
        self.entries.push(json!({
            "type": "custom",
            "id": marker_id,
            "parentId": last,
            "timestamp": format_ts(ts),
            "customType": "stead",
            "data": { "rewoundTo": last },
        }));
        self.leaf_id = Some(marker_id);
        self.persist_state()?;
        self.respond_ok(id, "prompt", Some(json!({ "disposition": "handled" })))
    }

    fn last_to_keep(&self, target: &str) -> Option<String> {
        if !self
            .entries
            .iter()
            .any(|e| e.get("id").and_then(Value::as_str) == Some(target))
        {
            return None;
        }
        let mut last = target.to_owned();
        let mut at = target.to_owned();
        for entry in &self.entries {
            if entry.get("parentId").and_then(Value::as_str) != Some(at.as_str()) {
                continue;
            }
            let role = entry.pointer("/message/role").and_then(Value::as_str);
            if let Some(role) = role
                && role != "toolResult"
            {
                break;
            }
            if let Some(id) = entry.get("id").and_then(Value::as_str) {
                at = id.to_owned();
                if role.is_some() {
                    last = id.to_owned();
                }
            }
        }
        Some(last)
    }

    fn handle_mid_turn_entry(&mut self, entry: StdinLogEntry) -> Result<PiFlow, RunError> {
        if entry.kind != StdinFrameKind::RpcCommand {
            return Ok(PiFlow::Continue);
        }
        let id = entry.request_id.as_deref().unwrap_or_default().to_owned();
        match entry.control_subtype.as_deref() {
            Some("get_state") => {
                self.handle_get_state(&id)?;
                Ok(PiFlow::Continue)
            }
            Some("clear_queue") => {
                self.handle_clear_queue(&id)?;
                Ok(PiFlow::Continue)
            }
            Some("abort") => Ok(PiFlow::Aborted(PiAbort {
                request_id: (!id.is_empty()).then_some(id),
            })),
            Some("set_session_name") => {
                let name = entry.raw["name"].as_str().unwrap_or_default().to_owned();
                self.handle_set_session_name(&id, &name)?;
                Ok(PiFlow::Continue)
            }
            Some("get_entries") => {
                let since = entry.raw.get("since").and_then(Value::as_str);
                self.handle_get_entries(&id, since)?;
                Ok(PiFlow::Continue)
            }
            Some(cmd @ ("prompt" | "steer" | "follow_up")) => {
                let text = entry.prompt_text.unwrap_or_default();
                let is_steer = match cmd {
                    "steer" => true,
                    "follow_up" => false,
                    _ => entry.raw["streamingBehavior"].as_str() == Some("steer"),
                };
                if let Some(target) = text.strip_prefix("/stead-rewind ") {
                    self.handle_rewind(&id, target.trim())?;
                    return Ok(PiFlow::Continue);
                }
                if self.compacting {
                    self.refuse_prompt(&id)?;
                    return Ok(PiFlow::Continue);
                }
                if is_steer {
                    self.steering_queue.push_back(QueuedItem { text });
                } else {
                    self.follow_up_queue.push_back(QueuedItem { text });
                }
                self.emit_queue_update()?;
                self.respond_ok(&id, cmd, Some(json!({ "disposition": "queued" })))?;
                Ok(PiFlow::Continue)
            }
            Some(other) => {
                self.respond_err(&id, other, format!("cannot run {other} while streaming"))?;
                Ok(PiFlow::Continue)
            }
            None => Ok(PiFlow::Continue),
        }
    }

    fn wait_or_poll(&mut self, duration: Duration, stop_on_eof: bool) -> Result<PiFlow, RunError> {
        let deadline = (!duration.is_zero()).then(|| Instant::now() + duration);
        while let Some(entry) =
            next_inbound_entry(&self.rx, &mut self.stdin_eof, deadline, stop_on_eof)?
        {
            match self.handle_mid_turn_entry(entry)? {
                PiFlow::Continue => {}
                flow => return Ok(flow),
            }
        }
        Ok(PiFlow::Continue)
    }

    fn wait_for_file(&mut self, path: &Path) -> Result<PiFlow, RunError> {
        let deadline = Instant::now() + HOLD_TIMEOUT;
        while !path.exists() && Instant::now() < deadline {
            match self.wait_or_poll(Duration::from_millis(5), false)? {
                PiFlow::Continue => {}
                flow => return Ok(flow),
            }
        }
        Ok(PiFlow::Continue)
    }

    fn wait_for_dialog_response(
        &mut self,
        dialog_id: &str,
        timeout_ms: Option<u64>,
    ) -> Result<PiFlow, RunError> {
        let timeout = Duration::from_millis(timeout_ms.unwrap_or(DEFAULT_WAIT_FOR_INTERRUPT_MS));
        let deadline = Some(Instant::now() + timeout);
        while let Some(entry) = next_inbound_entry(&self.rx, &mut self.stdin_eof, deadline, true)? {
            if entry.kind == StdinFrameKind::ExtensionUiResponse
                && entry.request_id.as_deref() == Some(dialog_id)
            {
                // PiAdapter::interrupt writes cancelled:true (and optional clear_queue) + abort in one write.
                let cancelled = entry.raw.get("cancelled").and_then(Value::as_bool) == Some(true);
                let grace = if cancelled {
                    Duration::from_millis(50)
                } else {
                    Duration::ZERO
                };
                return self.wait_or_poll(grace, true);
            }
            match self.handle_mid_turn_entry(entry)? {
                PiFlow::Continue => {}
                flow => return Ok(flow),
            }
        }
        Ok(PiFlow::Continue)
    }

    fn emit_user_message(&mut self, text: &str) -> Result<Value, RunError> {
        let ts = self.next_timestamp();
        let message = json!({
            "role": "user",
            "content": [{ "type": "text", "text": text }],
            "timestamp": ts,
        });
        self.write_json(&json!({ "type": "message_start", "message": message }))?;
        self.write_json(&json!({ "type": "message_end", "message": message }))?;
        self.record_message_entry("user", &message, ts)?;
        self.active_messages.push(message.clone());
        Ok(message)
    }

    fn start_assistant_message(&mut self) -> Result<i64, RunError> {
        let ts = self.next_timestamp();
        self.write_json(&json!({
            "type": "message_start",
            "message": {
                "role": "assistant",
                "content": [],
                "api": "openai-completions",
                "provider": self.scenario.pi.provider,
                "model": self.model,
                "usage": Self::zero_usage_json(),
                "stopReason": "pending",
                "timestamp": ts,
            }
        }))?;
        Ok(ts)
    }

    fn end_assistant_message(
        &mut self,
        ts: i64,
        content: Vec<Value>,
        stop_reason: &str,
        error_message: Option<&str>,
        usage: Value,
    ) -> Result<Value, RunError> {
        let mut msg = json!({
            "role": "assistant",
            "content": content,
            "api": "openai-completions",
            "provider": self.scenario.pi.provider,
            "model": self.model,
            "usage": usage,
            "stopReason": stop_reason,
            "timestamp": ts,
        });
        if let Some(err) = error_message {
            msg["errorMessage"] = Value::String(err.to_owned());
        }
        self.write_json(&json!({ "type": "message_end", "message": msg }))?;
        self.record_message_entry("assistant", &msg, ts)?;
        self.active_messages.push(msg.clone());
        Ok(msg)
    }

    fn stream_text_block<'c, I>(
        &mut self,
        ts: &mut Option<i64>,
        content: &mut Vec<Value>,
        chunks: I,
        chunk_delay_ms: u64,
        hold: Option<&HoldSpec>,
    ) -> Result<PiFlow, RunError>
    where
        I: IntoIterator<Item = Cow<'c, str>>,
    {
        if ts.is_none() {
            *ts = Some(self.start_assistant_message()?);
        }
        let content_index = content.len();
        self.write_json(&json!({
            "type": "message_update",
            "assistantMessageEvent": { "type": "text_start", "contentIndex": content_index }
        }))?;
        let mut full = String::new();
        for (idx, chunk) in chunks.into_iter().enumerate() {
            if let Some(hold) = hold.filter(|h| h.before_chunk == idx) {
                match self.wait_for_file(&hold.until_exists)? {
                    PiFlow::Continue => {}
                    flow => {
                        if !full.is_empty() {
                            content.push(json!({ "type": "text", "text": full }));
                        }
                        return Ok(flow);
                    }
                }
            }
            match self.wait_or_poll(Duration::from_millis(chunk_delay_ms), false)? {
                PiFlow::Continue => {}
                flow => {
                    if !full.is_empty() {
                        content.push(json!({ "type": "text", "text": full }));
                    }
                    return Ok(flow);
                }
            }
            full.push_str(&chunk);
            self.write_json(&json!({
                "type": "message_update",
                "assistantMessageEvent": {
                    "type": "text_delta",
                    "contentIndex": content_index,
                    "delta": chunk.as_ref(),
                }
            }))?;
        }
        self.write_json(&json!({
            "type": "message_update",
            "assistantMessageEvent": {
                "type": "text_end",
                "contentIndex": content_index,
                "content": full,
            }
        }))?;
        content.push(json!({ "type": "text", "text": full }));
        Ok(PiFlow::Continue)
    }

    fn run_actions(
        &mut self,
        actions: &[Action],
        turn: &mut TurnState,
    ) -> Result<PiFlow, RunError> {
        for action in actions {
            match self.wait_or_poll(Duration::ZERO, false)? {
                PiFlow::Continue => {}
                flow => return Ok(flow),
            }
            match action {
                Action::Delay { ms } => {
                    match self.wait_or_poll(Duration::from_millis(*ms), false)? {
                        PiFlow::Continue => {}
                        flow => return Ok(flow),
                    }
                }
                Action::WaitForInterrupt { timeout_ms } => {
                    let ms = timeout_ms.unwrap_or(DEFAULT_WAIT_FOR_INTERRUPT_MS);
                    match self.wait_or_poll(Duration::from_millis(ms), true)? {
                        PiFlow::Continue => {}
                        flow => return Ok(flow),
                    }
                }
                Action::Text {
                    chunks,
                    chunk_delay_ms,
                    ..
                } => {
                    match self.stream_text_block(
                        &mut turn.assistant_ts,
                        &mut turn.assistant_content,
                        chunks.iter().map(|s| Cow::Borrowed(s.as_str())),
                        *chunk_delay_ms,
                        None,
                    )? {
                        PiFlow::Continue => {}
                        flow => return Ok(flow),
                    }
                }
                Action::TextBurst { burst, .. } => {
                    match self.stream_text_block(
                        &mut turn.assistant_ts,
                        &mut turn.assistant_content,
                        burst.chunks(),
                        burst.chunk_delay_ms,
                        burst.hold.as_ref(),
                    )? {
                        PiFlow::Continue => {}
                        flow => return Ok(flow),
                    }
                }
                Action::Thinking {
                    chunks,
                    chunk_delay_ms,
                    ..
                } => {
                    if turn.assistant_ts.is_none() {
                        turn.assistant_ts = Some(self.start_assistant_message()?);
                    }
                    let idx = turn.assistant_content.len();
                    self.write_json(&json!({
                        "type": "message_update",
                        "assistantMessageEvent": { "type": "thinking_start", "contentIndex": idx }
                    }))?;
                    let mut full = String::new();
                    for chunk in chunks {
                        match self.wait_or_poll(Duration::from_millis(*chunk_delay_ms), false)? {
                            PiFlow::Continue => {}
                            flow => return Ok(flow),
                        }
                        full.push_str(chunk);
                        self.write_json(&json!({
                            "type": "message_update",
                            "assistantMessageEvent": {
                                "type": "thinking_delta",
                                "contentIndex": idx,
                                "delta": chunk,
                            }
                        }))?;
                    }
                    self.write_json(&json!({
                        "type": "message_update",
                        "assistantMessageEvent": {
                            "type": "thinking_end",
                            "contentIndex": idx,
                            "content": full,
                        }
                    }))?;
                    turn.assistant_content
                        .push(json!({ "type": "thinking", "thinking": full }));
                }
                Action::ToolUse {
                    tool_use_id,
                    name,
                    input,
                    ..
                } => {
                    if turn.assistant_ts.is_none() {
                        turn.assistant_ts = Some(self.start_assistant_message()?);
                    }
                    let idx = turn.assistant_content.len();
                    self.write_json(&json!({
                        "type": "message_update",
                        "assistantMessageEvent": {
                            "type": "toolcall_start",
                            "contentIndex": idx,
                            "id": tool_use_id,
                            "toolName": name,
                        }
                    }))?;
                    let partial = serde_json::to_string(input)?;
                    self.write_json(&json!({
                        "type": "message_update",
                        "assistantMessageEvent": {
                            "type": "toolcall_delta",
                            "contentIndex": idx,
                            "delta": partial,
                        }
                    }))?;
                    let call = json!({
                        "type": "toolCall",
                        "id": tool_use_id,
                        "name": name,
                        "arguments": input,
                    });
                    self.write_json(&json!({
                        "type": "message_update",
                        "assistantMessageEvent": {
                            "type": "toolcall_end",
                            "contentIndex": idx,
                            "toolCall": call,
                        }
                    }))?;
                    turn.assistant_content.push(call);
                    let msg_ts = turn.assistant_ts.take().unwrap();
                    let content = std::mem::take(&mut turn.assistant_content);
                    // Intermediate assistant messages carry zero usage so PiAdapter sums Turn usage once.
                    self.end_assistant_message(
                        msg_ts,
                        content,
                        "toolUse",
                        None,
                        Self::zero_usage_json(),
                    )?;
                    turn.pending_tool_names
                        .insert(tool_use_id.clone(), name.clone());
                    turn.tool_outputs.insert(tool_use_id.clone(), String::new());
                    self.write_json(&json!({
                        "type": "tool_execution_start",
                        "toolCallId": tool_use_id,
                        "toolName": name,
                        "args": input,
                    }))?;
                }
                Action::ToolOutput { tool_use_id, delta } => {
                    let tool_name = turn
                        .pending_tool_names
                        .get(tool_use_id)
                        .map(String::as_str)
                        .unwrap_or("tool");
                    // pi emits cumulative tool output in `partialResult`, not just the latest delta.
                    let cumulative = turn.tool_outputs.entry(tool_use_id.clone()).or_default();
                    cumulative.push_str(delta);
                    self.write_json(&json!({
                        "type": "tool_execution_update",
                        "toolCallId": tool_use_id,
                        "toolName": tool_name,
                        "partialResult": { "content": [{ "type": "text", "text": cumulative }] },
                    }))?;
                }
                Action::ToolResult {
                    tool_use_id,
                    content,
                    is_error,
                    ..
                } => {
                    let tool_name = turn
                        .pending_tool_names
                        .remove(tool_use_id)
                        .unwrap_or_else(|| "tool".to_owned());
                    turn.tool_outputs.remove(tool_use_id);
                    let text = if let Some(s) = content.as_str() {
                        s.to_owned()
                    } else {
                        serde_json::to_string(content)?
                    };
                    let blocks = if content.is_array() {
                        content.clone()
                    } else {
                        json!([{ "type": "text", "text": text }])
                    };
                    self.write_json(&json!({
                        "type": "tool_execution_end",
                        "toolCallId": tool_use_id,
                        "toolName": tool_name,
                        "result": { "content": blocks },
                        "isError": is_error,
                    }))?;
                    let ts = self.next_timestamp();
                    let msg = json!({
                        "role": "toolResult",
                        "toolCallId": tool_use_id,
                        "toolName": tool_name,
                        "content": blocks,
                        "isError": is_error,
                        "timestamp": ts,
                    });
                    self.write_json(&json!({ "type": "message_start", "message": msg }))?;
                    self.write_json(&json!({ "type": "message_end", "message": msg }))?;
                    self.record_message_entry("toolResult", &msg, ts)?;
                    self.active_messages.push(msg.clone());
                    turn.tool_results.push(msg);
                    // Close the step that executed the tool and open the next one.
                    self.write_json(
                        &json!({ "type": "turn_end", "toolResults": std::mem::take(&mut turn.tool_results) }),
                    )?;
                    self.write_json(&json!({ "type": "turn_start" }))?;
                }
                Action::Dialog(dialog) => match self.run_dialog(dialog)? {
                    PiFlow::Continue => {}
                    flow => return Ok(flow),
                },
                Action::Question {
                    request_id,
                    tool_use_id,
                    questions,
                    timeout_ms,
                } => {
                    match self.run_questions_dialog(
                        request_id.as_deref(),
                        tool_use_id,
                        questions,
                        *timeout_ms,
                    )? {
                        PiFlow::Continue => {}
                        flow => return Ok(flow),
                    }
                }
                Action::Notify { message, level } => {
                    let id = self.next_id("00000000-0000-4000-8000");
                    self.write_json(&json!({
                        "type": "extension_ui_request",
                        "id": id,
                        "method": "notify",
                        "message": message,
                        "notifyType": level.as_deref().unwrap_or("info"),
                    }))?;
                }
                Action::TurnUsage(spec) => {
                    if let Some(model) = &spec.model {
                        self.model = model.clone();
                    }
                    self.turn_usage = Some(spec.clone());
                }
                Action::ConsumeSteers => {
                    self.consume_steers(turn)?;
                }
                Action::McpCall(spec) => {
                    self.run_mcp_call(spec, turn)?;
                }
                Action::Compact { .. } => {
                    self.write_json(&json!({ "type": "compaction_start", "reason": "manual" }))?;
                    self.write_json(&json!({
                        "type": "compaction_end",
                        "reason": "manual",
                        "aborted": false,
                        "willRetry": false,
                    }))?;
                }
                Action::RawJson { value } => self.write_json(value)?,
                Action::Stderr { text } => {
                    self.stderr.write_all(text.as_bytes())?;
                    self.stderr.flush()?;
                }
                Action::Exit { code } => {
                    self.persist_state()?;
                    self.stdout.flush()?;
                    self.stderr.flush()?;
                    return Ok(PiFlow::Exited(*code));
                }
                Action::Result(_)
                | Action::UsageLimit { .. }
                | Action::RateLimitEvent { .. }
                | Action::Approval(_)
                | Action::Subagent(_)
                | Action::Plan { .. }
                | Action::Mode { .. }
                | Action::Model { .. }
                | Action::Commands { .. }
                | Action::ChildSession { .. } => {
                    return Err(RunError::UnsupportedAction {
                        wire: "pi",
                        action: format!("{action:?}"),
                    });
                }
            }
        }
        Ok(PiFlow::Continue)
    }

    fn run_questions_dialog(
        &mut self,
        request_id: Option<&str>,
        call_id: &str,
        questions: &[Value],
        timeout_ms: Option<u64>,
    ) -> Result<PiFlow, RunError> {
        let id = request_id
            .map(str::to_owned)
            .unwrap_or_else(|| self.next_id("dlg"));
        let placeholder = serde_json::to_string(&json!({
            "call_id": call_id,
            "questions": questions,
        }))?;
        let mut frame = json!({
            "type": "extension_ui_request",
            "id": id,
            "method": "input",
            "title": "stead:questions",
            "placeholder": placeholder,
        });
        if let Some(ms) = timeout_ms {
            frame["timeout"] = Value::Number(ms.into());
        }
        self.write_json(&frame)?;
        self.wait_for_dialog_response(&id, timeout_ms)
    }

    fn run_dialog(&mut self, spec: &DialogSpec) -> Result<PiFlow, RunError> {
        if let DialogSpec::Questions {
            id,
            call_id,
            questions,
        } = spec
        {
            return self.run_questions_dialog(id.as_deref(), call_id, questions, None);
        }
        let (id, mut frame, timeout_ms) = match spec {
            DialogSpec::Select {
                id,
                title,
                options,
                timeout_ms,
            } => {
                let id = id.clone().unwrap_or_else(|| self.next_id("dlg"));
                (
                    id.clone(),
                    json!({
                        "type": "extension_ui_request",
                        "id": id,
                        "method": "select",
                        "title": title,
                        "options": options,
                    }),
                    *timeout_ms,
                )
            }
            DialogSpec::Confirm {
                id,
                title,
                message,
                timeout_ms,
            } => {
                let id = id.clone().unwrap_or_else(|| self.next_id("dlg"));
                let mut f = json!({
                    "type": "extension_ui_request",
                    "id": id,
                    "method": "confirm",
                    "title": title,
                });
                if let Some(m) = message {
                    f["message"] = Value::String(m.clone());
                }
                (id, f, *timeout_ms)
            }
            DialogSpec::Input {
                id,
                title,
                placeholder,
                timeout_ms,
            } => {
                let id = id.clone().unwrap_or_else(|| self.next_id("dlg"));
                let mut f = json!({
                    "type": "extension_ui_request",
                    "id": id,
                    "method": "input",
                    "title": title,
                });
                if let Some(p) = placeholder {
                    f["placeholder"] = Value::String(p.clone());
                }
                (id, f, *timeout_ms)
            }
            DialogSpec::Editor { id, title, prefill } => {
                let id = id.clone().unwrap_or_else(|| self.next_id("dlg"));
                let mut f = json!({
                    "type": "extension_ui_request",
                    "id": id,
                    "method": "editor",
                    "title": title,
                });
                if let Some(p) = prefill {
                    f["prefill"] = Value::String(p.clone());
                }
                (id, f, None)
            }
            DialogSpec::Questions { .. } => unreachable!("handled above"),
        };
        if let Some(ms) = timeout_ms {
            frame["timeout"] = Value::Number(ms.into());
        }
        self.write_json(&frame)?;
        self.wait_for_dialog_response(&id, timeout_ms)
    }

    fn run_mcp_call(&mut self, spec: &McpCallSpec, turn: &mut TurnState) -> Result<(), RunError> {
        let cfg = mcp::resolve_server(spec, self.cli, self.env, &BTreeMap::new())
            .map_err(RunError::Mcp)?;
        let outcome = mcp::call_tool(&cfg, spec, self.env).map_err(RunError::Mcp)?;
        if !spec.emit_tool_events {
            return Ok(());
        }
        let call_id = spec
            .call_id
            .clone()
            .unwrap_or_else(|| self.next_id("call_mcp"));
        if turn.assistant_ts.is_none() {
            turn.assistant_ts = Some(self.start_assistant_message()?);
        }
        let tool_name = format!("mcp__{}__{}", spec.server, spec.tool);
        let call = json!({
            "type": "toolCall",
            "id": call_id,
            "name": tool_name,
            "arguments": spec.arguments,
        });
        turn.assistant_content.push(call);
        let msg_ts = turn.assistant_ts.take().unwrap();
        let content = std::mem::take(&mut turn.assistant_content);
        self.end_assistant_message(msg_ts, content, "toolUse", None, Self::zero_usage_json())?;
        self.write_json(&json!({
            "type": "tool_execution_start",
            "toolCallId": call_id,
            "toolName": tool_name,
            "args": spec.arguments,
        }))?;
        let blocks = if outcome.content.is_array() {
            outcome.content.clone()
        } else {
            json!([{ "type": "text", "text": outcome.text() }])
        };
        self.write_json(&json!({
            "type": "tool_execution_end",
            "toolCallId": call_id,
            "toolName": tool_name,
            "result": { "content": blocks },
            "isError": outcome.is_error,
        }))?;
        let ts = self.next_timestamp();
        let msg = json!({
            "role": "toolResult",
            "toolCallId": call_id,
            "toolName": tool_name,
            "content": blocks,
            "isError": outcome.is_error,
            "timestamp": ts,
        });
        self.write_json(&json!({ "type": "message_start", "message": msg }))?;
        self.write_json(&json!({ "type": "message_end", "message": msg }))?;
        self.record_message_entry("toolResult", &msg, ts)?;
        self.active_messages.push(msg.clone());
        turn.tool_results.push(msg);
        self.write_json(
            &json!({ "type": "turn_end", "toolResults": std::mem::take(&mut turn.tool_results) }),
        )?;
        self.write_json(&json!({ "type": "turn_start" }))
    }

    fn consume_steers(&mut self, turn: &mut TurnState) -> Result<usize, RunError> {
        let count = if self.steering_queue.is_empty() {
            0
        } else if self.scenario.pi.steering_mode == "all" {
            self.steering_queue.len()
        } else {
            1
        };
        if count == 0 {
            return Ok(0);
        }
        // Close any open assistant message and step before emitting steered user messages.
        if let Some(ts) = turn.assistant_ts.take() {
            let content = std::mem::take(&mut turn.assistant_content);
            let msg =
                self.end_assistant_message(ts, content, "stop", None, Self::zero_usage_json())?;
            self.write_json(&json!({
                "type": "turn_end",
                "message": msg,
                "toolResults": std::mem::take(&mut turn.tool_results),
            }))?;
            self.write_json(&json!({ "type": "turn_start" }))?;
        }
        let mut taken = Vec::with_capacity(count);
        for _ in 0..count {
            if let Some(item) = self.steering_queue.pop_front() {
                self.emit_queue_update()?;
                taken.push(item);
            }
        }
        for item in &taken {
            self.emit_user_message(&item.text)?;
        }
        Ok(taken.len())
    }

    fn run_turn(
        &mut self,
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
        self.state.advance_turn(self.using_resume_turns);
        self.persist_state()?;

        self.streaming = true;
        self.turn_usage = turn.actions.iter().find_map(|action| match action {
            Action::TurnUsage(spec) => Some(spec.clone()),
            _ => None,
        });
        self.active_messages.clear();

        self.write_json(&json!({ "type": "agent_start" }))?;
        self.write_json(&json!({ "type": "turn_start" }))?;
        self.emit_user_message(prompt)?;

        let mut turn_state = TurnState::default();
        let mut flow = self.run_actions(&turn.actions, &mut turn_state)?;
        if matches!(flow, PiFlow::Continue) {
            flow = self.wait_or_poll(Duration::ZERO, false)?;
        }

        let aborted = match flow {
            PiFlow::Exited(code) => {
                self.streaming = false;
                return Ok(Some(code));
            }
            PiFlow::Continue => {
                let stop_reason = match turn.result.as_ref().map(|r| r.outcome) {
                    Some(TurnOutcomeSpec::Failed) => "error",
                    Some(TurnOutcomeSpec::Interrupted) => "aborted",
                    _ => "stop",
                };
                let error_msg = turn.result.as_ref().and_then(|r| r.error.as_deref());
                let ts = match turn_state.assistant_ts.take() {
                    Some(ts) => ts,
                    None => self.start_assistant_message()?,
                };
                let content = std::mem::take(&mut turn_state.assistant_content);
                let usage = if stop_reason == "aborted" {
                    Self::zero_usage_json()
                } else {
                    self.usage_json()
                };
                let msg = self.end_assistant_message(ts, content, stop_reason, error_msg, usage)?;
                self.write_json(&json!({
                    "type": "turn_end",
                    "message": msg,
                    "toolResults": std::mem::take(&mut turn_state.tool_results),
                }))?;
                // Drain queued steers and follow-ups before settling the agent loop.
                self.drain_queues_after_turn()?;
                stop_reason == "aborted"
            }
            PiFlow::Aborted(abort) => {
                if let Some(id) = abort.request_id {
                    self.pending_aborts.push(id);
                }
                let ts = match turn_state.assistant_ts.take() {
                    Some(ts) => ts,
                    None => self.start_assistant_message()?,
                };
                let content = std::mem::take(&mut turn_state.assistant_content);
                let msg = self.end_assistant_message(
                    ts,
                    content,
                    "aborted",
                    Some("This operation was aborted"),
                    Self::zero_usage_json(),
                )?;
                self.write_json(&json!({
                    "type": "turn_end",
                    "message": msg,
                    "toolResults": std::mem::take(&mut turn_state.tool_results),
                }))?;
                true
            }
        };

        self.write_json(&json!({
            "type": "agent_end",
            "messages": self.active_messages,
            "willRetry": false,
        }))?;
        self.streaming = false;
        self.write_json(&json!({ "type": "agent_settled", "aborted": aborted }))?;
        for abort_id in std::mem::take(&mut self.pending_aborts) {
            self.respond_ok(&abort_id, "abort", None)?;
        }
        Ok(None)
    }

    fn drain_queues_after_turn(&mut self) -> Result<(), RunError> {
        let mut drained = TurnState::default();
        loop {
            if !self.steering_queue.is_empty() {
                self.write_json(&json!({ "type": "turn_start" }))?;
                let _ = self.consume_steers(&mut drained)?;
                let ts = self.start_assistant_message()?;
                let msg = self.end_assistant_message(
                    ts,
                    vec![json!({ "type": "text", "text": "ok" })],
                    "stop",
                    None,
                    Self::zero_usage_json(),
                )?;
                self.write_json(&json!({ "type": "turn_end", "message": msg, "toolResults": [] }))?;
                continue;
            }
            if let Some(item) = self.follow_up_queue.pop_front() {
                self.write_json(&json!({ "type": "turn_start" }))?;
                self.emit_queue_update()?;
                self.emit_user_message(&item.text)?;
                let ts = self.start_assistant_message()?;
                let msg = self.end_assistant_message(
                    ts,
                    vec![json!({ "type": "text", "text": "ok" })],
                    "stop",
                    None,
                    Self::zero_usage_json(),
                )?;
                self.write_json(&json!({ "type": "turn_end", "message": msg, "toolResults": [] }))?;
                continue;
            }
            break;
        }
        Ok(())
    }
}

pub(crate) fn run_pi<R, W, E>(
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
    let resolved = cli.resolve_session(scenario);
    let state = CrashResumeState::load(scenario.state_file.as_deref())?;
    let (using_resume_turns, mut turns) = state.starting_turns(scenario, resolved.resumed);
    let entries = if !state.pi_entries.is_empty() {
        state.pi_entries.clone()
    } else {
        scenario.pi.initial_entries.clone()
    };
    let leaf_id = state.pi_leaf_id.clone().or_else(|| {
        entries
            .last()
            .and_then(|e| e.get("id").and_then(Value::as_str))
            .map(str::to_owned)
    });
    let session_id = if resolved.resumed || cli.session_flag != crate::cli::SessionFlag::Unspecified
    {
        resolved.id
    } else {
        state.session_id.clone().unwrap_or(resolved.id)
    };
    let model = state
        .model
        .clone()
        .unwrap_or_else(|| scenario.pi.model.clone());
    let logger = match cli.resolve_stdin_log(scenario, env) {
        Some(path) => Some(StdinLogger::open(&path)?),
        None => None,
    };
    let rx = spawn_stdin_reader(stdin, logger);

    let initial_seq = state.pi_seq.max(entries.len() as u64);
    let initial_ts = if state.pi_timestamp_ms > 0 {
        state.pi_timestamp_ms
    } else {
        1_798_000_000_000
    };
    let mut ctx = PiContext {
        cli,
        env,
        scenario,
        session_id,
        session_name: state.pi_session_name.clone(),
        model,
        stdout,
        stderr,
        rx,
        stdin_eof: false,
        steering_queue: VecDeque::new(),
        follow_up_queue: VecDeque::new(),
        entries,
        leaf_id,
        state,
        using_resume_turns,
        seq: initial_seq,
        timestamp_ms: initial_ts,
        turn_usage: None,
        active_messages: Vec::new(),
        streaming: false,
        compacting: false,
        pending_aborts: Vec::new(),
        probed_stead_mcp: false,
    };

    let scripted = turns.len();
    let mut extension_compaction = scenario.pi.extension_compaction.as_ref();
    while let Ok(event) = ctx.rx.recv() {
        match event {
            InboundEvent::Eof => break,
            InboundEvent::IoError(err) => return Err(RunError::Io(err)),
            InboundEvent::Entry(entry) => {
                if entry.kind != StdinFrameKind::RpcCommand {
                    continue;
                }
                let id = entry.request_id.as_deref().unwrap_or_default().to_owned();
                match entry.control_subtype.as_deref() {
                    Some("get_available_models") => ctx.handle_get_available_models(&id)?,
                    Some("get_state") => ctx.handle_get_state(&id)?,
                    Some("clear_queue") => ctx.handle_clear_queue(&id)?,
                    Some("abort") => ctx.respond_ok(&id, "abort", None)?,
                    Some("compact") => ctx.handle_compact(&id)?,
                    Some("new_session") => ctx.handle_new_session(&id)?,
                    Some("set_session_name") => {
                        let name = entry.raw["name"].as_str().unwrap_or_default().to_owned();
                        ctx.handle_set_session_name(&id, &name)?;
                    }
                    Some("get_entries") => {
                        let since = entry.raw.get("since").and_then(Value::as_str);
                        ctx.handle_get_entries(&id, since)?;
                    }
                    Some(cmd @ ("prompt" | "steer" | "follow_up")) => {
                        let prompt = entry.prompt_text.unwrap_or_default();
                        if let Some(target) = prompt.strip_prefix("/stead-rewind ") {
                            ctx.handle_rewind(&id, target.trim())?;
                            continue;
                        }
                        if ctx.scenario.pi.prompt_ack_delay_ms > 0 {
                            thread::sleep(Duration::from_millis(
                                ctx.scenario.pi.prompt_ack_delay_ms,
                            ));
                        }
                        if let Some(spec) = extension_compaction
                            .take_if(|spec| spec.after_turns == scripted - turns.len())
                        {
                            ctx.compact_for_extension(&id, &spec.until_exists)?;
                            continue;
                        }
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
                        ctx.respond_ok(&id, cmd, Some(json!({ "disposition": "started" })))?;
                        if let Some(code) = ctx.run_turn(turn_idx, turn_spec, &prompt)? {
                            return Ok(code);
                        }
                        if ctx.scenario.exit_after_turns && turns.is_empty() {
                            return Ok(ctx.scenario.exit_code);
                        }
                    }
                    Some(other) => {
                        ctx.respond_err(&id, other, format!("unsupported command: {other}"))?;
                    }
                    None => {}
                }
            }
        }
    }

    Ok(scenario.exit_code)
}

fn format_ts(ts_ms: i64) -> String {
    format!(
        "2026-12-24T00:00:{:02}.{:03}Z",
        (ts_ms / 1000) % 60,
        ts_ms % 1000
    )
}
