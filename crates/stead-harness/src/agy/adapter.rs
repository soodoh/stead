//! The Antigravity (`agy`) flavor adapter, layered on top of [`AcpAdapter`] and [`AgyReader`].
//!
//! `agy` speaks ACP v1 with several differences that this adapter handles:
//!
//! - Steering sends a second `session/prompt`, and the first prompt's `end_turn` does not close
//!   the Turn while a steer prompt is still open. `agy` neither supports withdrawing a steer nor
//!   reports when one was read.
//! - Question forms pair each `q<N>` with its `q<N>_other` text field as one question with free
//!   text, sorted numerically by `N`.
//! - Activity with no prompt open starts a Turn with [`TurnCause::Harness`](crate::event::TurnCause::Harness),
//!   ended at the next `usage_update`.
//! - Live `agent_message_chunk` and `agent_thought_chunk` `messageId` values (`step-<N>`) produce
//!   [`AnchorKind::AgyStepIndex`](crate::event::AnchorKind::AgyStepIndex) anchors.
//! - Background work is not reported for daemon tasks, non-daemon work keeps `session/prompt`
//!   open, and stopping a Turn also ends Background work ([`Capability::StopEndsBackgroundWork`](crate::capabilities::Capability::StopEndsBackgroundWork)).
//! - Live capabilities report [`Capability::SystemPrompt`](crate::capabilities::Capability::SystemPrompt)
//!   when `initialize` advertises `_meta.antigravity.systemPrompt.append`.
//! - Native Fork is restricted to ACP `session/fork` at the latest Turn only.
//! - Child work tagged with `parent_conversation_id` is surfaced through [`AgyReader`] as
//!   Subagent-scoped events with one anchor per child conversation.

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::path::PathBuf;

use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::AgyReader;
use super::events;
use super::launch;
use crate::acp::AcpAdapter;
use crate::adapter::{Adapter, AdapterOutput, ClockTick, OutputStream, StateBlob, StateError};
use crate::capabilities::{AccessLevel, Capabilities, HarnessVersion, TestedVersionRange};
use crate::command::{Attachment, Command, CommandId};
use crate::event::{
    Anchor, Event, EventKind, NativeSessionId, SubagentOutcome, SubagentScope, ToolCallId,
    ToolCallStatus,
};
use crate::launch::{
    HeadlessLaunchRequest, HeadlessSession, LaunchError, LaunchSpec, OneShotLaunchRequest,
    OutputError, ProbeKind, ProbeLaunchRequest, ProbeReport,
};
use crate::reader::{FlagReason, ReaderError, SessionReader};
use crate::request::{AnswerError, QuestionAnswer, RequestId};
use crate::version_notice::SessionVersionNotice;

/// Lowest `agy` version tested against this adapter.
const MIN_TESTED_VERSION: HarnessVersion = HarnessVersion::new(1, 5, 31);
/// Highest `agy` version tested against this adapter.
const MAX_TESTED_VERSION: HarnessVersion = HarnessVersion::new(1, 6, 4);

/// Drives one process of Antigravity (`agy acp --process-per-session`).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AgyAdapter {
    inner: AcpAdapter,
    #[serde(default)]
    version_notice: SessionVersionNotice,
    /// Per-child last emitted step anchor. Every agy conversation numbers its steps from 0.
    #[serde(default)]
    subagent_cursors: BTreeMap<NativeSessionId, Anchor>,
    /// Last step anchor read from the parent session transcript for `SubagentFinished` polling.
    #[serde(default)]
    parent_cursor: Option<Anchor>,
    /// Child conversations seen from live `invoke_subagent` calls or `parent_conversation_id`.
    /// Entries stay tracked after their first `SubagentFinished` because `send_message` resumes
    /// them without emitting another start event.
    #[serde(default)]
    active_subagents: BTreeSet<NativeSessionId>,
    /// Subagents currently running (started live or resumed via `send_message` and not yet
    /// finished or stopped), used to emit live `Stopped` events on `manage_subagents`.
    #[serde(default)]
    running_subagents: BTreeSet<NativeSessionId>,
    /// In-flight `invoke_subagent` calls awaiting their result to extract `conversationId`.
    #[serde(default)]
    pending_subagent_calls: BTreeMap<ToolCallId, PendingSubagentCall>,
    /// In-flight `manage_subagents` calls awaiting completion.
    #[serde(default)]
    pending_manage_calls: BTreeMap<ToolCallId, Value>,
    /// In-flight `send_message` calls awaiting completion so resumed subagents re-enter
    /// `running_subagents`.
    #[serde(default)]
    pending_send_calls: BTreeMap<ToolCallId, Value>,
    /// Outputs intercepted or synthesized by this layer, drained ahead of `inner`.
    #[serde(default)]
    buffered: VecDeque<AdapterOutput>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct PendingSubagentCall {
    input: Value,
    output: String,
}

impl AgyAdapter {
    /// Creates an adapter for one `agy acp` process opening `session` in `cwd`.
    ///
    /// Native Fork is accepted only at the latest Turn (`at: None`).
    pub fn new(cwd: impl Into<PathBuf>, session: HeadlessSession) -> Result<Self, LaunchError> {
        Ok(Self {
            inner: AcpAdapter::new_agy(cwd, session)?,
            version_notice: SessionVersionNotice::default(),
            subagent_cursors: BTreeMap::new(),
            parent_cursor: None,
            active_subagents: BTreeSet::new(),
            running_subagents: BTreeSet::new(),
            pending_subagent_calls: BTreeMap::new(),
            pending_manage_calls: BTreeMap::new(),
            pending_send_calls: BTreeMap::new(),
            buffered: VecDeque::new(),
        })
    }

    /// Sets the access level that the session starts with.
    #[must_use]
    pub fn with_access_level(mut self, level: AccessLevel) -> Self {
        self.inner = self.inner.with_access_level(level);
        self
    }

    /// Names the process so request ids stay distinct across processes of the same session.
    #[must_use]
    pub fn with_process_id(mut self, process_id: impl Into<String>) -> Self {
        self.inner = self.inner.with_process_id(process_id);
        self
    }

    /// Seeds per-conversation step anchors when resuming a session in a new process so
    /// [`poll_child_work`](Self::poll_child_work) only reads events newer than what Steady
    /// already recorded.
    #[must_use]
    pub fn with_cursors(
        mut self,
        parent_cursor: Option<Anchor>,
        subagent_cursors: BTreeMap<NativeSessionId, Anchor>,
    ) -> Self {
        self.parent_cursor = parent_cursor;
        for (subagent, cursor) in subagent_cursors {
            self.active_subagents.insert(subagent.clone());
            self.subagent_cursors.insert(subagent, cursor);
        }
        self
    }

    /// The active native session id, once known.
    pub fn session_id(&self) -> Option<&NativeSessionId> {
        self.inner.session_id()
    }

    /// The last step anchor read for a child Subagent conversation.
    pub fn subagent_cursor(&self, subagent: &NativeSessionId) -> Option<&Anchor> {
        self.subagent_cursors.get(subagent)
    }

    /// Child conversations currently tracked for polling through [`AgyReader`].
    pub fn tracked_subagents(&self) -> Vec<NativeSessionId> {
        self.active_subagents.iter().cloned().collect()
    }

    /// Reads new Subagent-scoped events from child conversations linked to the active session
    /// via `parent_conversation_id` (or started live via `invoke_subagent`), plus new
    /// `SubagentFinished` records from the parent transcript, advancing one step anchor per
    /// conversation.
    ///
    /// Cursor and tracked-subagent updates are staged locally and committed only when returning
    /// `Ok(events)`, so a read error on one conversation never advances another conversation's
    /// cursor while discarding its events.
    pub fn poll_child_work(&mut self, reader: &AgyReader) -> Result<Vec<Event>, ReaderError> {
        let Some(parent) = self.inner.session_id().cloned() else {
            return Ok(Vec::new());
        };
        let mut next_active = self.active_subagents.clone();
        let mut next_running = self.running_subagents.clone();
        let mut next_cursors = self.subagent_cursors.clone();
        let mut next_parent_cursor = self.parent_cursor.clone();
        let mut queue: VecDeque<NativeSessionId> = VecDeque::new();
        let mut visited: BTreeSet<NativeSessionId> = BTreeSet::new();
        queue.push_back(parent.clone());
        visited.insert(parent.clone());
        for known in self.active_subagents.iter().cloned() {
            if visited.insert(known.clone()) {
                queue.push_back(known);
            }
        }
        let mut events = Vec::new();
        let mut first_error: Option<ReaderError> = None;
        while let Some(conversation) = queue.pop_front() {
            match reader.children_of(&conversation) {
                Ok(children) => {
                    for child in children {
                        next_active.insert(child.clone());
                        if visited.insert(child.clone()) {
                            queue.push_back(child);
                        }
                    }
                }
                Err(err) => {
                    first_error.get_or_insert(err);
                }
            }
            if conversation == parent {
                match reader.read(&parent, next_parent_cursor.as_ref()) {
                    Ok(read) => {
                        for session_event in read {
                            if let Some(anchor) = session_event.event.anchor.clone() {
                                next_parent_cursor = Some(anchor);
                            }
                            if let EventKind::SubagentFinished {
                                ref subagent,
                                ref outcome,
                                ..
                            } = session_event.event.kind
                            {
                                let id = NativeSessionId::new(subagent.as_str());
                                let was_running = next_running.remove(&id);
                                next_active.insert(id);
                                // `Stopped` may already have been emitted live via
                                // `manage_subagents`; only emit it while running so live kills
                                // do not duplicate and resumed processes do not replay old kills.
                                if *outcome != SubagentOutcome::Stopped || was_running {
                                    events.push(session_event.event);
                                }
                            }
                        }
                    }
                    Err(
                        ReaderError::Flagged(FlagReason::MissingTranscript)
                        | ReaderError::SessionNotFound(_)
                        | ReaderError::AnchorNotFound(_),
                    ) => {}
                    Err(err) => {
                        first_error.get_or_insert(err);
                    }
                }
                continue;
            }
            next_active.insert(conversation.clone());
            let after = next_cursors.get(&conversation);
            let read = match reader.read(&conversation, after) {
                Ok(read) => read,
                Err(
                    ReaderError::Flagged(FlagReason::MissingTranscript)
                    | ReaderError::SessionNotFound(_),
                ) => continue,
                Err(err) => {
                    first_error.get_or_insert(err);
                    continue;
                }
            };
            for session_event in read {
                if let Some(anchor) = session_event.event.anchor.clone() {
                    next_cursors.insert(conversation.clone(), anchor);
                }
                events.push(session_event.event);
            }
        }
        if events.is_empty()
            && let Some(err) = first_error
        {
            return Err(err);
        }
        self.active_subagents = next_active;
        self.running_subagents = next_running;
        self.subagent_cursors = next_cursors;
        self.parent_cursor = next_parent_cursor;
        Ok(events)
    }

    fn observe(&mut self, output: AdapterOutput) {
        let mut follow_up = Vec::new();
        if let AdapterOutput::Event { ref event } = output
            && event.scope.is_none()
        {
            match &event.kind {
                EventKind::SessionStarted {
                    harness_version, ..
                } => {
                    let tested = self.tested_versions();
                    if let Some(notice) = self.version_notice.check(
                        "Antigravity",
                        &tested,
                        harness_version.as_deref(),
                    ) {
                        follow_up.push(AdapterOutput::event(notice));
                    }
                }
                EventKind::ToolCallStarted {
                    call_id,
                    tool_name,
                    input,
                    ..
                } if tool_name == "invoke_subagent" => {
                    self.pending_subagent_calls.insert(
                        call_id.clone(),
                        PendingSubagentCall {
                            input: input.clone(),
                            output: String::new(),
                        },
                    );
                }
                EventKind::ToolCallStarted {
                    call_id,
                    tool_name,
                    input,
                    ..
                } if tool_name == "manage_subagents" => {
                    self.pending_manage_calls
                        .insert(call_id.clone(), input.clone());
                }
                EventKind::ToolCallStarted {
                    call_id,
                    tool_name,
                    input,
                    ..
                } if tool_name == "send_message" => {
                    self.pending_send_calls
                        .insert(call_id.clone(), input.clone());
                }
                EventKind::ToolOutputDelta { call_id, delta } => {
                    if let Some(pending) = self.pending_subagent_calls.get_mut(call_id) {
                        pending.output.push_str(delta);
                    }
                }
                EventKind::ToolCallFinished {
                    call_id,
                    status,
                    result,
                } => {
                    if let Some(pending) = self.pending_subagent_calls.remove(call_id)
                        && *status == ToolCallStatus::Completed
                    {
                        let started = result_text(result.as_ref())
                            .and_then(|text| {
                                events::parse_started_subagent(
                                    Some(call_id.clone()),
                                    &pending.input,
                                    text,
                                )
                            })
                            .or_else(|| {
                                (!pending.output.is_empty()).then(|| {
                                    events::parse_started_subagent(
                                        Some(call_id.clone()),
                                        &pending.input,
                                        &pending.output,
                                    )
                                })?
                            });
                        if let Some(started) = started {
                            if let EventKind::SubagentStarted { ref subagent, .. } = started {
                                let id = NativeSessionId::new(subagent.as_str());
                                self.active_subagents.insert(id.clone());
                                self.running_subagents.insert(id);
                            }
                            follow_up.push(AdapterOutput::event(Event::new(started)));
                        }
                    }
                    if let Some(args) = self.pending_manage_calls.remove(call_id)
                        && *status == ToolCallStatus::Completed
                    {
                        self.finish_managed_subagents(&args, &mut follow_up);
                    }
                    if let Some(args) = self.pending_send_calls.remove(call_id)
                        && *status == ToolCallStatus::Completed
                        && let Some(recipient) = args["Recipient"].as_str()
                    {
                        let id = NativeSessionId::new(recipient);
                        if self.active_subagents.contains(&id) {
                            self.running_subagents.insert(id);
                        }
                    }
                }
                _ => {}
            }
        }
        self.buffered.push_back(output);
        self.buffered.extend(follow_up);
    }

    fn finish_managed_subagents(&mut self, args: &Value, follow_up: &mut Vec<AdapterOutput>) {
        let stopped: Vec<NativeSessionId> = match args["Action"].as_str() {
            Some("kill_all") => std::mem::take(&mut self.running_subagents)
                .into_iter()
                .collect(),
            Some("kill") => {
                let ids: Vec<&str> = args["ConversationIds"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(Value::as_str)
                    .collect();
                self.running_subagents
                    .extract_if(.., |id| ids.contains(&id.as_str()))
                    .collect()
            }
            _ => Vec::new(),
        };
        for id in stopped {
            follow_up.push(AdapterOutput::event(Event::new(
                EventKind::SubagentFinished {
                    subagent: SubagentScope::new(id.as_str()),
                    outcome: SubagentOutcome::Stopped,
                    result: None,
                },
            )));
        }
    }
}

fn result_text(result: Option<&Value>) -> Option<&str> {
    match result {
        Some(Value::String(text)) => Some(text),
        Some(value) => value.get("output").and_then(Value::as_str),
        None => None,
    }
}

impl Adapter for AgyAdapter {
    const ID: &'static str = "agy";
    const STATE_VERSION: u32 = 1;

    fn static_capabilities(&self) -> Capabilities {
        AcpAdapter::agy_static_capabilities()
    }

    fn tested_versions(&self) -> TestedVersionRange {
        TestedVersionRange::Range {
            min: MIN_TESTED_VERSION,
            max: Some(MAX_TESTED_VERSION),
        }
    }

    fn headless_launch_spec(
        &self,
        request: &HeadlessLaunchRequest,
    ) -> Result<LaunchSpec, LaunchError> {
        launch::headless(
            self.inner.cwd(),
            self.inner.session_id(),
            self.inner.fork_info(),
            &self.static_capabilities(),
            request,
        )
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

    fn parse_probe(&self, probe: ProbeKind, stdout: &[u8]) -> Result<ProbeReport, OutputError> {
        match probe {
            ProbeKind::Version => HarnessVersion::find_in(&String::from_utf8_lossy(stdout))
                .map(|version| ProbeReport::Version {
                    version: version.to_string(),
                })
                .ok_or_else(|| OutputError::Malformed("it has no version".to_owned())),
            ProbeKind::Usage => launch::parse_usage(stdout),
        }
    }

    fn native_attachment(&self, media_type: &str, contents: &[u8]) -> Option<Attachment> {
        self.inner.native_attachment(media_type, contents)
    }

    fn open_requests(&self) -> Vec<Event> {
        self.inner.open_requests()
    }

    fn check_own_rules(
        &self,
        request_id: &RequestId,
        answers: &[QuestionAnswer],
    ) -> Result<(), AnswerError> {
        self.inner.check_own_rules(request_id, answers)
    }

    fn feed_output(&mut self, stream: OutputStream, bytes: &[u8]) {
        self.inner.feed_output(stream, bytes);
    }

    fn handle_command(&mut self, command: Command) {
        self.inner.handle_command(command);
    }

    fn held_commands(&self) -> Vec<CommandId> {
        self.inner.held_commands()
    }

    fn has_saved_session(&self) -> bool {
        self.inner.has_saved_session()
    }

    fn tick(&mut self, now: ClockTick) {
        self.inner.tick(now);
    }

    fn next_tick(&self) -> Option<ClockTick> {
        self.inner.next_tick()
    }

    fn finish_output(&mut self, stream: OutputStream) {
        self.inner.finish_output(stream);
    }

    fn poll_output(&mut self) -> Option<AdapterOutput> {
        if let Some(output) = self.buffered.pop_front() {
            return Some(output);
        }
        while let Some(output) = self.inner.poll_output() {
            self.observe(output);
            if let Some(ready) = self.buffered.pop_front() {
                return Some(ready);
            }
        }
        None
    }

    fn save_state(&self) -> Result<StateBlob, StateError> {
        StateBlob::encode(Self::ID, Self::STATE_VERSION, self)
    }

    fn restore_state(blob: &StateBlob) -> Result<Self, StateError> {
        blob.decode(Self::ID, Self::STATE_VERSION)
    }
}
