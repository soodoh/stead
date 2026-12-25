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
    Anchor, AnchorKind, Event, EventKind, NativeSessionId, SubagentOutcome, SubagentScope,
    ToolCallId, ToolCallStatus, TurnOutcome,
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
    /// Highest parent `agy_step_index` anchor already emitted to Steady (via live ACP, seeded
    /// cursors, or parent-polled `SubagentFinished`), separate from `parent_cursor` so polling
    /// never skips earlier parent steps and never regresses `harness_sessions.last_anchor`.
    #[serde(default)]
    highest_parent_step: Option<u64>,
    /// Child conversations seen from live `invoke_subagent` calls or `parent_conversation_id`.
    /// Entries stay tracked after their first `SubagentFinished` because `send_message` resumes
    /// them without emitting another start event.
    #[serde(default)]
    active_subagents: BTreeSet<NativeSessionId>,
    /// Subagents currently running (started live or resumed via `send_message` and not yet
    /// finished or stopped), used to emit live `Stopped` events on `manage_subagents` and
    /// interrupted Turns.
    #[serde(default)]
    running_subagents: BTreeSet<NativeSessionId>,
    /// Subagents that other Subagents started and that haven't finished, as their transcripts
    /// say. Interrupting the Turn stops them too, which no transcript notes at the time.
    #[serde(default)]
    running_nested: BTreeSet<NativeSessionId>,
    /// Live `send_message` resumes per subagent that have not yet been scanned in the parent
    /// transcript (positive when live is ahead of disk, negative only when disk scanned an
    /// in-flight live `send_message` before its ACP `ToolCallFinished` arrived). Keeps an
    /// earlier delayed `SubagentFinished(Completed)` from clearing `running_subagents`.
    #[serde(default)]
    pending_send_resumes: BTreeMap<NativeSessionId, i64>,
    /// Open `send_message` tool calls seen in the parent transcript whose result step has not
    /// been polled yet, keyed by the reader's `call_id` so multi-poll splits still match.
    #[serde(default)]
    parent_transcript_send_calls: BTreeMap<ToolCallId, NativeSessionId>,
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
            highest_parent_step: None,
            active_subagents: BTreeSet::new(),
            running_subagents: BTreeSet::new(),
            running_nested: BTreeSet::new(),
            pending_send_resumes: BTreeMap::new(),
            parent_transcript_send_calls: BTreeMap::new(),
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
        if let Some(step) = parent_cursor.as_ref().and_then(agy_step_number) {
            self.highest_parent_step =
                Some(self.highest_parent_step.map_or(step, |cur| cur.max(step)));
        }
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
        let mut next_nested = self.running_nested.clone();
        let mut next_cursors = self.subagent_cursors.clone();
        let mut next_parent_cursor = self.parent_cursor.clone();
        let mut next_highest_parent_step = self.highest_parent_step;
        let mut next_pending_send_resumes = self.pending_send_resumes.clone();
        let mut next_parent_send_calls = self.parent_transcript_send_calls.clone();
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
        // `SubagentFinished` events are emitted after all child conversations' transcript events
        // so the mapper sees a child's real AssistantMessage before finishing it, and reversed
        // across BFS order so nested subagents finish before their parents.
        let mut deferred_finished: Vec<Vec<Event>> = Vec::new();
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
                let mut parent_finished = Vec::new();
                match reader.read(&parent, next_parent_cursor.as_ref()) {
                    Ok(read) => {
                        for session_event in read {
                            if let Some(anchor) = session_event.event.anchor.clone() {
                                next_parent_cursor = Some(anchor);
                            }
                            match &session_event.event.kind {
                                EventKind::ToolCallStarted {
                                    call_id,
                                    tool_name,
                                    input,
                                    ..
                                } if tool_name == "send_message" => {
                                    if let Some(recipient) = input["Recipient"].as_str() {
                                        next_parent_send_calls.insert(
                                            call_id.clone(),
                                            NativeSessionId::new(recipient),
                                        );
                                    }
                                }
                                EventKind::ToolCallFinished {
                                    call_id, status, ..
                                } => {
                                    if let Some(recipient) = next_parent_send_calls.remove(call_id)
                                        && *status == ToolCallStatus::Completed
                                    {
                                        let in_flight_live =
                                            i64::try_from(self.in_flight_send_count(&recipient))
                                                .unwrap_or(i64::MAX);
                                        let cur = next_pending_send_resumes
                                            .get(&recipient)
                                            .copied()
                                            .unwrap_or(0);
                                        if cur > -in_flight_live {
                                            adjust_pending_send_resume(
                                                &mut next_pending_send_resumes,
                                                &recipient,
                                                -1,
                                            );
                                        }
                                    }
                                }
                                EventKind::SubagentStarted { subagent, .. } => {
                                    let id = NativeSessionId::new(subagent.as_str());
                                    next_active.insert(id.clone());
                                    if visited.insert(id.clone()) {
                                        queue.push_back(id);
                                    }
                                }
                                EventKind::SubagentFinished {
                                    subagent, outcome, ..
                                } => {
                                    let id = NativeSessionId::new(subagent.as_str());
                                    next_active.insert(id.clone());
                                    if visited.insert(id.clone()) {
                                        queue.push_back(id.clone());
                                    }
                                    // All parent `Stopped` outcomes (`manage_subagents` kill /
                                    // kill_all and interrupted Turns) are emitted live.
                                    if *outcome == SubagentOutcome::Stopped {
                                        continue;
                                    }
                                    let has_pending_send =
                                        next_pending_send_resumes.get(&id).copied().unwrap_or(0)
                                            > 0;
                                    if !has_pending_send {
                                        next_running.remove(&id);
                                    } else if !next_running.contains(&id) {
                                        // Live `send_message` followed by a live `Stopped`
                                        // already settled the newer run; skip this earlier
                                        // completion so it does not overwrite `Stopped`.
                                        continue;
                                    }
                                    let mut event = session_event.event;
                                    if let Some(step) =
                                        event.anchor.as_ref().and_then(agy_step_number)
                                    {
                                        if next_highest_parent_step
                                            .is_some_and(|highest| step <= highest)
                                        {
                                            event.anchor = None;
                                        } else {
                                            next_highest_parent_step = Some(step);
                                        }
                                    }
                                    parent_finished.push(event);
                                }
                                _ => {}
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
                if !parent_finished.is_empty() {
                    deferred_finished.push(parent_finished);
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
            let mut child_finished = Vec::new();
            for session_event in read {
                if let Some(anchor) = session_event.event.anchor.clone() {
                    next_cursors.insert(conversation.clone(), anchor);
                }
                if let EventKind::SubagentStarted { ref subagent, .. }
                | EventKind::SubagentFinished { ref subagent, .. } = session_event.event.kind
                {
                    let id = NativeSessionId::new(subagent.as_str());
                    next_active.insert(id.clone());
                    if matches!(session_event.event.kind, EventKind::SubagentStarted { .. }) {
                        next_nested.insert(id.clone());
                    } else {
                        next_nested.remove(&id);
                    }
                    if visited.insert(id.clone()) {
                        queue.push_back(id);
                    }
                }
                if matches!(session_event.event.kind, EventKind::SubagentFinished { .. }) {
                    child_finished.push(session_event.event);
                } else {
                    events.push(session_event.event);
                }
            }
            if !child_finished.is_empty() {
                deferred_finished.push(child_finished);
            }
        }
        for finished in deferred_finished.into_iter().rev() {
            events.extend(finished);
        }
        if events.is_empty()
            && let Some(err) = first_error
        {
            return Err(err);
        }
        self.active_subagents = next_active;
        self.running_subagents = next_running;
        self.running_nested = next_nested;
        self.subagent_cursors = next_cursors;
        self.parent_cursor = next_parent_cursor;
        self.highest_parent_step = next_highest_parent_step;
        self.pending_send_resumes = next_pending_send_resumes;
        self.parent_transcript_send_calls = next_parent_send_calls;
        Ok(events)
    }

    fn in_flight_send_count(&self, recipient: &NativeSessionId) -> usize {
        self.pending_send_calls
            .values()
            .filter(|args| args["Recipient"].as_str() == Some(recipient.as_str()))
            .count()
    }

    fn observe(&mut self, output: AdapterOutput) {
        let mut before = Vec::new();
        let mut follow_up = Vec::new();
        if let AdapterOutput::Event { ref event } = output
            && event.scope.is_none()
        {
            if let Some(step) = event.anchor.as_ref().and_then(agy_step_number) {
                self.highest_parent_step =
                    Some(self.highest_parent_step.map_or(step, |cur| cur.max(step)));
            }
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
                EventKind::TurnFinished {
                    outcome: TurnOutcome::Interrupted,
                } => {
                    let nested = std::mem::take(&mut self.running_nested);
                    let direct = std::mem::take(&mut self.running_subagents);
                    before.extend(nested.iter().chain(&direct).map(stopped));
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
                        && let Some(recipient) = args["Recipient"].as_str()
                    {
                        let id = NativeSessionId::new(recipient);
                        if *status == ToolCallStatus::Completed {
                            if self.active_subagents.contains(&id) {
                                self.running_subagents.insert(id.clone());
                                adjust_pending_send_resume(&mut self.pending_send_resumes, &id, 1);
                            }
                        } else if self.pending_send_resumes.get(&id).copied().unwrap_or(0) < 0 {
                            adjust_pending_send_resume(&mut self.pending_send_resumes, &id, 1);
                        }
                    }
                }
                _ => {}
            }
        }
        self.buffered.extend(before);
        self.buffered.push_back(output);
        self.buffered.extend(follow_up);
    }

    fn finish_managed_subagents(&mut self, args: &Value, follow_up: &mut Vec<AdapterOutput>) {
        let killed: Vec<NativeSessionId> = match args["Action"].as_str() {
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
        follow_up.extend(killed.iter().map(stopped));
    }
}

fn stopped(subagent: &NativeSessionId) -> AdapterOutput {
    AdapterOutput::event(Event::new(EventKind::SubagentFinished {
        subagent: SubagentScope::new(subagent.as_str()),
        outcome: SubagentOutcome::Stopped,
        result: None,
    }))
}

fn agy_step_number(anchor: &Anchor) -> Option<u64> {
    (anchor.kind == AnchorKind::AgyStepIndex)
        .then(|| anchor.value.parse::<u64>().ok())
        .flatten()
}

fn adjust_pending_send_resume(
    pending: &mut BTreeMap<NativeSessionId, i64>,
    id: &NativeSessionId,
    delta: i64,
) {
    let next = pending.get(id).copied().unwrap_or(0) + delta;
    if next == 0 {
        pending.remove(id);
    } else {
        pending.insert(id.clone(), next);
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
