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
    /// Staged subagent-tracking and transcript-polling state, cloned and committed atomically
    /// by [`poll_child_work`](Self::poll_child_work). Flattened to preserve wire `StateBlob`
    /// field layout.
    #[serde(flatten)]
    child_poll: ChildPollState,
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

/// Subagent-tracking and per-conversation cursor state staged across `poll_child_work`.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct ChildPollState {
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
    /// say. Interrupting the Turn or killing their ancestor stops them too, which no transcript
    /// notes at the time.
    #[serde(default)]
    running_nested: BTreeSet<NativeSessionId>,
    /// Persistent `child -> parent` conversation links discovered from live `invoke_subagent`,
    /// `AgyReader::children_of`, transcripts, or resume seeding. Kept after a child finishes so
    /// multi-poll BFS ordering, descendant kills, and nested `send_message` resumes stay exact.
    #[serde(default)]
    subagent_parents: BTreeMap<NativeSessionId, NativeSessionId>,
    /// Nested subagents already stopped live by a parent `manage_subagents` kill, an interrupted
    /// Turn, or a child's `manage_subagents` kill whose stale pre-kill `SubagentFinished` in a
    /// child transcript must be ignored until their parent resumes or restarts them.
    #[serde(default)]
    suppress_nested_completed: BTreeSet<NativeSessionId>,
    /// Per-subagent synchronization between live ACP `send_message`/stop events and disk-polled
    /// parent-transcript `send_message`/`SubagentFinished` events.
    #[serde(default)]
    subagent_sends: BTreeMap<NativeSessionId, SubagentSendState>,
    /// Direct Subagents whose start was scanned in the parent transcript before live ACP
    /// delivered their `invoke_subagent`, and which disk hasn't finished or stopped since.
    #[serde(default)]
    disk_ahead_starts: BTreeSet<NativeSessionId>,
    /// Open `send_message` tool calls seen in the parent transcript whose result step has not
    /// been polled yet, keyed by the reader's `call_id` so multi-poll splits still match.
    #[serde(default)]
    parent_transcript_send_calls: BTreeMap<ToolCallId, NativeSessionId>,
    /// Open `send_message` tool calls seen in child transcripts whose result step has not been
    /// polled yet, keyed by the reader's globally unique `call_id` -> `(sender, recipient)`.
    #[serde(default)]
    child_transcript_send_calls: BTreeMap<ToolCallId, (NativeSessionId, NativeSessionId)>,
}

impl ChildPollState {
    fn register_child(
        &mut self,
        child: NativeSessionId,
        parent: &NativeSessionId,
        visited: &mut BTreeSet<NativeSessionId>,
        queue: &mut VecDeque<NativeSessionId>,
    ) {
        self.active_subagents.insert(child.clone());
        if child != *parent {
            self.subagent_parents.insert(child.clone(), parent.clone());
        }
        if visited.insert(child.clone()) {
            queue.push_back(child);
        }
    }

    fn is_stopped_or_under(
        &self,
        id: &NativeSessionId,
        stopped: &BTreeSet<NativeSessionId>,
    ) -> bool {
        stopped.contains(id)
            || has_ancestor(id, &self.subagent_parents, |ancestor| {
                stopped.contains(ancestor)
            })
    }

    fn stop_live_subagents(&mut self, target_ids: Option<&[&str]>, out: &mut Vec<AdapterOutput>) {
        let parents = &self.subagent_parents;
        let matches_target = |id: &NativeSessionId| match target_ids {
            None => true,
            Some(ids) => {
                ids.contains(&id.as_str())
                    || has_ancestor(id, parents, |ancestor| ids.contains(&ancestor.as_str()))
            }
        };
        let killed_direct: Vec<NativeSessionId> = self
            .running_subagents
            .extract_if(.., |id| matches_target(id))
            .collect();
        // An idle Subagent gets no `Stopped` step on disk, so waiting for one would leave a stop
        // that pairs with a later, unrelated one.
        let mut direct_targets: BTreeSet<NativeSessionId> = self
            .subagent_sends
            .iter()
            .filter(|(id, state)| matches_target(id) && state.can_stop_live())
            .map(|(id, _)| id.clone())
            .collect();
        direct_targets.extend(killed_direct.iter().cloned());
        self.disk_ahead_starts.retain(|id| !matches_target(id));

        let mut consumed_disk_stops: BTreeSet<NativeSessionId> = BTreeSet::new();
        for id in direct_targets {
            let state = self.subagent_sends.entry(id.clone()).or_default();
            if state.on_live_stopped() == StopPairing::Paired {
                consumed_disk_stops.insert(id.clone());
            }
            if state.is_empty() {
                self.subagent_sends.remove(&id);
            }
        }

        let parents = &self.subagent_parents;
        let should_stop_nested = |id: &NativeSessionId| -> bool {
            let mut current = id;
            for _ in 0..=parents.len() {
                if consumed_disk_stops.contains(current) {
                    return false;
                }
                if let Some(ids) = target_ids
                    && ids.contains(&current.as_str())
                {
                    return true;
                }
                let Some(parent) = parents.get(current) else {
                    return target_ids.is_none();
                };
                current = parent;
            }
            target_ids.is_none()
        };
        let killed_nested: Vec<NativeSessionId> = self
            .running_nested
            .extract_if(.., |id| should_stop_nested(id))
            .collect();
        self.suppress_nested_completed
            .extend(killed_nested.iter().cloned());
        let mut killed: Vec<NativeSessionId> =
            killed_nested.into_iter().chain(killed_direct).collect();
        sort_deepest_first(&mut killed, &self.subagent_parents);
        out.extend(killed.iter().map(stopped));
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct PendingSubagentCall {
    input: Value,
    output: String,
}

/// Synchronization state between live ACP `send_message`/stop events and disk-polled
/// parent-transcript `send_message`/`SubagentFinished` events for one direct Subagent.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
struct SubagentSendState {
    /// Live `send_message` `ToolCallFinished` events not yet scanned in the parent transcript.
    #[serde(default, skip_serializing_if = "VecDeque::is_empty")]
    unpolled_live_sends: VecDeque<LiveSend>,
    /// Parent-transcript `send_message` `ToolCallFinished` events scanned on disk before live ACP
    /// delivered their `ToolCallFinished`.
    #[serde(default, skip_serializing_if = "VecDeque::is_empty")]
    disk_ahead_sends: VecDeque<DiskAheadSend>,
    /// Live `Stopped` events (`manage_subagents` kill/kill_all or interrupted Turn) not yet
    /// paired with a parent-transcript `SubagentFinished(Stopped)` step.
    #[serde(default, skip_serializing_if = "is_zero")]
    unpolled_live_stops: usize,
    /// Parent-transcript `SubagentFinished(Stopped)` steps scanned on disk before live ACP
    /// delivered their stop event.
    #[serde(default, skip_serializing_if = "is_zero")]
    disk_ahead_stops: usize,
    /// Whether a live or disk `Stopped` (`manage_subagents` or interrupted Turn) settled this
    /// Subagent and disk has not yet crossed a post-stop `send_message` resume.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    suppress_stale_completed: bool,
}

fn is_zero(value: &usize) -> bool {
    *value == 0
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
struct LiveSend {
    resumed: bool,
    stopped: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
struct DiskAheadSend {
    completed: bool,
    stopped: bool,
}

/// Whether a stop is the second report of one that the other source, live ACP or the parent
/// transcript, already gave.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum StopPairing {
    Paired,
    Unpaired,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DiskCompletedEffect {
    Suppress,
    EmitKeepRunning,
    EmitClearRunning,
}

impl SubagentSendState {
    fn is_empty(&self) -> bool {
        self.unpolled_live_sends.is_empty()
            && self.disk_ahead_sends.is_empty()
            && self.unpolled_live_stops == 0
            && self.disk_ahead_stops == 0
            && !self.suppress_stale_completed
    }

    fn has_active_unpolled_live_send(&self) -> bool {
        self.unpolled_live_sends
            .iter()
            .any(|send| send.resumed && !send.stopped)
    }

    fn has_running_disk_ahead_send(&self) -> bool {
        self.disk_ahead_sends
            .iter()
            .any(|send| !send.completed && !send.stopped)
    }

    /// Whether a live stop can concern this Subagent although live ACP doesn't have it running.
    fn can_stop_live(&self) -> bool {
        self.disk_ahead_stops > 0
            || self.has_active_unpolled_live_send()
            || self.has_running_disk_ahead_send()
    }

    fn on_live_send_finished(&mut self, resumed: bool) -> bool {
        if let Some(ahead) = self.disk_ahead_sends.pop_front() {
            resumed && !ahead.completed && !ahead.stopped
        } else {
            self.unpolled_live_sends.push_back(LiveSend {
                resumed,
                stopped: false,
            });
            resumed
        }
    }

    /// Records a live stop (`manage_subagents` kill/kill_all or interrupted Turn). When it pairs
    /// with an already-scanned disk-ahead `Stopped`, any post-stop `disk_ahead_sends` and
    /// `suppress_stale_completed` stay intact.
    fn on_live_stopped(&mut self) -> StopPairing {
        if self.disk_ahead_stops > 0 {
            self.disk_ahead_stops -= 1;
            return StopPairing::Paired;
        }
        for send in &mut self.unpolled_live_sends {
            send.stopped = true;
        }
        for send in &mut self.disk_ahead_sends {
            send.stopped = true;
        }
        self.suppress_stale_completed = true;
        self.unpolled_live_stops += 1;
        StopPairing::Unpaired
    }

    /// Records a parent-transcript `SubagentFinished(Stopped)` step.
    ///
    /// `running_in_process` says whether this process knows of a start or resume that the stop
    /// can end. Without one, or when live ACP already delivered a `send_message` that comes later
    /// on disk, live ACP won't deliver the stop anymore: agy notes only at the next prompt that a
    /// previous process or Turn was stopped. Such a stop must not wait for a live one.
    fn on_disk_stopped(&mut self, running_in_process: bool) -> StopPairing {
        if self.unpolled_live_stops > 0 {
            self.unpolled_live_stops -= 1;
            return StopPairing::Paired;
        }
        if self.unpolled_live_sends.is_empty()
            && (running_in_process || self.has_running_disk_ahead_send())
        {
            self.disk_ahead_stops += 1;
        }
        for send in &mut self.disk_ahead_sends {
            send.stopped = true;
        }
        self.suppress_stale_completed = true;
        StopPairing::Unpaired
    }

    /// Records a parent-transcript `send_message` completion. Returns `true` when this step
    /// resumed the Subagent without having already been cancelled by a later live stop.
    fn on_disk_send_finished(&mut self, resumed: bool) -> bool {
        if let Some(live) = self.unpolled_live_sends.pop_front() {
            if live.resumed && resumed && !live.stopped {
                self.suppress_stale_completed = false;
                self.unpolled_live_stops = 0;
                true
            } else {
                false
            }
        } else if resumed {
            self.disk_ahead_sends.push_back(DiskAheadSend {
                completed: false,
                stopped: false,
            });
            self.suppress_stale_completed = false;
            self.unpolled_live_stops = 0;
            true
        } else {
            self.disk_ahead_sends.push_back(DiskAheadSend {
                completed: false,
                stopped: true,
            });
            false
        }
    }

    fn on_disk_completed(&mut self) -> DiskCompletedEffect {
        if self.suppress_stale_completed {
            return DiskCompletedEffect::Suppress;
        }
        if !self.disk_ahead_sends.is_empty() {
            for send in &mut self.disk_ahead_sends {
                send.completed = true;
            }
            return DiskCompletedEffect::EmitClearRunning;
        }
        if self.has_active_unpolled_live_send() {
            DiskCompletedEffect::EmitKeepRunning
        } else {
            DiskCompletedEffect::EmitClearRunning
        }
    }
}

impl AgyAdapter {
    /// Creates an adapter for one `agy acp` process opening `session` in `cwd`.
    ///
    /// Native Fork is accepted only at the latest Turn (`at: None`).
    pub fn new(cwd: impl Into<PathBuf>, session: HeadlessSession) -> Result<Self, LaunchError> {
        Ok(Self {
            inner: AcpAdapter::new_agy(cwd, session)?,
            version_notice: SessionVersionNotice::default(),
            child_poll: ChildPollState::default(),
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
            self.child_poll.highest_parent_step = Some(
                self.child_poll
                    .highest_parent_step
                    .map_or(step, |cur| cur.max(step)),
            );
        }
        self.child_poll.parent_cursor = parent_cursor;
        for (subagent, cursor) in subagent_cursors {
            self.child_poll.active_subagents.insert(subagent.clone());
            self.child_poll.subagent_cursors.insert(subagent, cursor);
        }
        self
    }

    /// Registers previously known Subagent conversations (including unanchored Subagents on
    /// resume) so live `send_message` calls recognize them before the first discovery poll runs.
    #[must_use]
    pub fn with_tracked_subagents(
        mut self,
        subagents: impl IntoIterator<Item = NativeSessionId>,
    ) -> Self {
        self.child_poll.active_subagents.extend(subagents);
        self
    }

    /// Registers known `(child, parent)` Subagent links on resume so BFS ordering, descendant
    /// kills, and nested `send_message` resumes stay accurate even if `agy`'s index lags.
    #[must_use]
    pub fn with_subagent_parents(
        mut self,
        parents: impl IntoIterator<Item = (NativeSessionId, NativeSessionId)>,
    ) -> Self {
        for (child, parent) in parents {
            if child != parent {
                self.child_poll.active_subagents.insert(child.clone());
                self.child_poll.subagent_parents.insert(child, parent);
            }
        }
        self
    }

    /// The active native session id, once known.
    pub fn session_id(&self) -> Option<&NativeSessionId> {
        self.inner.session_id()
    }

    /// The last step anchor read for a child Subagent conversation.
    pub fn subagent_cursor(&self, subagent: &NativeSessionId) -> Option<&Anchor> {
        self.child_poll.subagent_cursors.get(subagent)
    }

    /// Child conversations currently tracked for polling through [`AgyReader`].
    pub fn tracked_subagents(&self) -> Vec<NativeSessionId> {
        self.child_poll.active_subagents.iter().cloned().collect()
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
        let mut next = self.child_poll.clone();
        let mut queue: VecDeque<NativeSessionId> = VecDeque::new();
        let mut visited: BTreeSet<NativeSessionId> = BTreeSet::new();
        queue.push_back(parent.clone());
        visited.insert(parent.clone());
        let mut events = Vec::new();
        // `SubagentFinished` events are emitted after all child conversations' transcript events
        // so the mapper sees a child's real AssistantMessage before finishing it, and reversed
        // across BFS order so nested subagents finish before their parents.
        let mut deferred_finished: Vec<Vec<Event>> = Vec::new();
        // Ancestors stopped live before this poll or on disk during this poll, whose newly
        // discovered unpolled descendants must immediately emit `SubagentFinished(Stopped)` and
        // whose pre-kill `send_message` steps must not resurrect killed descendants.
        let mut stopped_in_poll: BTreeSet<NativeSessionId> = next.suppress_nested_completed.clone();
        let mut killed_descendants: Vec<NativeSessionId> = Vec::new();
        let mut first_error: Option<ReaderError> = None;
        loop {
            if queue.is_empty() {
                let remaining: BTreeSet<NativeSessionId> = next
                    .active_subagents
                    .iter()
                    .filter(|id| !visited.contains(*id))
                    .cloned()
                    .collect();
                if remaining.is_empty() {
                    break;
                }
                let next_roots: Vec<NativeSessionId> = remaining
                    .iter()
                    .filter(|id| {
                        next.subagent_parents
                            .get(*id)
                            .is_none_or(|p| !remaining.contains(p))
                    })
                    .cloned()
                    .collect();
                if next_roots.is_empty() {
                    if let Some(first) = remaining.into_iter().next()
                        && visited.insert(first.clone())
                    {
                        queue.push_back(first);
                    }
                } else {
                    for root in next_roots {
                        if visited.insert(root.clone()) {
                            queue.push_back(root);
                        }
                    }
                }
            }
            let Some(conversation) = queue.pop_front() else {
                break;
            };
            match reader.children_of(&conversation) {
                Ok(children) => {
                    for child in children {
                        next.register_child(child, &conversation, &mut visited, &mut queue);
                    }
                }
                Err(err) => {
                    first_error.get_or_insert(err);
                }
            }
            let known_children: Vec<NativeSessionId> = next
                .subagent_parents
                .iter()
                .filter(|(_, par)| **par == conversation)
                .map(|(child, _)| child.clone())
                .collect();
            for child in known_children {
                next.register_child(child, &conversation, &mut visited, &mut queue);
            }
            if conversation == parent {
                let mut parent_finished = Vec::new();
                match reader.read(&parent, next.parent_cursor.as_ref()) {
                    Ok(read) => {
                        for session_event in read {
                            if let Some(anchor) = session_event.event.anchor.clone() {
                                next.parent_cursor = Some(anchor);
                            }
                            match &session_event.event.kind {
                                EventKind::ToolCallStarted {
                                    call_id,
                                    tool_name,
                                    input,
                                    ..
                                } if tool_name == "send_message" => {
                                    if let Some(recipient) = input["Recipient"].as_str() {
                                        next.parent_transcript_send_calls.insert(
                                            call_id.clone(),
                                            NativeSessionId::new(recipient),
                                        );
                                    }
                                }
                                EventKind::ToolCallFinished {
                                    call_id, status, ..
                                } => {
                                    if let Some(recipient) =
                                        next.parent_transcript_send_calls.remove(call_id)
                                        && next.active_subagents.contains(&recipient)
                                    {
                                        let resumed = *status == ToolCallStatus::Completed;
                                        let state = next
                                            .subagent_sends
                                            .entry(recipient.clone())
                                            .or_default();
                                        let resumed = state.on_disk_send_finished(resumed);
                                        if state.is_empty() {
                                            next.subagent_sends.remove(&recipient);
                                        }
                                        if resumed {
                                            stopped_in_poll.remove(&recipient);
                                        }
                                    }
                                }
                                EventKind::SubagentStarted { subagent, .. } => {
                                    let id = NativeSessionId::new(subagent.as_str());
                                    if !next.running_subagents.contains(&id)
                                        && !next.subagent_sends.contains_key(&id)
                                    {
                                        next.disk_ahead_starts.insert(id.clone());
                                    }
                                    next.register_child(id, &parent, &mut visited, &mut queue);
                                }
                                EventKind::SubagentFinished {
                                    subagent, outcome, ..
                                } => {
                                    let id = NativeSessionId::new(subagent.as_str());
                                    next.register_child(
                                        id.clone(),
                                        &parent,
                                        &mut visited,
                                        &mut queue,
                                    );
                                    let started_ahead = next.disk_ahead_starts.remove(&id);
                                    // All parent `Stopped` outcomes (`manage_subagents` kill /
                                    // kill_all and interrupted Turns) are emitted live, or settled
                                    // when their process ended, but disk may scan `Stopped` ahead
                                    // of live `send_message` or before child transcripts flush
                                    // pre-kill descendants.
                                    if *outcome == SubagentOutcome::Stopped {
                                        let running_in_process =
                                            started_ahead || next.running_subagents.contains(&id);
                                        let state =
                                            next.subagent_sends.entry(id.clone()).or_default();
                                        let pairing = state.on_disk_stopped(running_in_process);
                                        let has_live_resume = state.has_active_unpolled_live_send();
                                        if pairing == StopPairing::Unpaired && !has_live_resume {
                                            // Settle nested descendants already known from prior
                                            // polls even if a post-kill `send_message` appears
                                            // later in this same parent poll.
                                            let parents = &next.subagent_parents;
                                            let prior_descendants: Vec<NativeSessionId> = next
                                                .running_nested
                                                .extract_if(.., |desc| {
                                                    has_ancestor(desc, parents, |ancestor| {
                                                        ancestor == &id
                                                    })
                                                })
                                                .collect();
                                            for desc in prior_descendants {
                                                next.suppress_nested_completed.insert(desc.clone());
                                                stopped_in_poll.insert(desc.clone());
                                                killed_descendants.push(desc);
                                            }
                                        }
                                        if !has_live_resume {
                                            stopped_in_poll.insert(id);
                                        }
                                        continue;
                                    }
                                    let effect = match next.subagent_sends.get_mut(&id) {
                                        Some(state) => {
                                            let effect = state.on_disk_completed();
                                            if state.is_empty() {
                                                next.subagent_sends.remove(&id);
                                            }
                                            effect
                                        }
                                        None => DiskCompletedEffect::EmitClearRunning,
                                    };
                                    match effect {
                                        DiskCompletedEffect::Suppress => continue,
                                        DiskCompletedEffect::EmitKeepRunning => {}
                                        DiskCompletedEffect::EmitClearRunning => {
                                            next.running_subagents.remove(&id);
                                        }
                                    }
                                    let mut event = session_event.event;
                                    if let Some(step) =
                                        event.anchor.as_ref().and_then(agy_step_number)
                                    {
                                        if next
                                            .highest_parent_step
                                            .is_some_and(|highest| step <= highest)
                                        {
                                            event.anchor = None;
                                        } else {
                                            next.highest_parent_step = Some(step);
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
                // Include direct subagents already settled by a live or disk-ahead kill/interrupt
                // that have not been resumed yet, even when the parent transcript has no new
                // `Stopped` step in this poll.
                for (id, state) in &next.subagent_sends {
                    if state.suppress_stale_completed
                        && !state.has_active_unpolled_live_send()
                        && (!next.running_subagents.contains(id) || state.disk_ahead_stops > 0)
                    {
                        stopped_in_poll.insert(id.clone());
                    }
                }
                if !parent_finished.is_empty() {
                    deferred_finished.push(parent_finished);
                }
                continue;
            }
            next.active_subagents.insert(conversation.clone());
            let after = next.subagent_cursors.get(&conversation);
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
                    next.subagent_cursors.insert(conversation.clone(), anchor);
                }
                match &session_event.event.kind {
                    EventKind::ToolCallStarted {
                        call_id,
                        tool_name,
                        input,
                        ..
                    } if tool_name == "send_message" => {
                        if let Some(recipient) = input["Recipient"].as_str() {
                            next.child_transcript_send_calls.insert(
                                call_id.clone(),
                                (conversation.clone(), NativeSessionId::new(recipient)),
                            );
                        }
                    }
                    EventKind::ToolCallFinished {
                        call_id, status, ..
                    } => {
                        if let Some((sender, recipient)) =
                            next.child_transcript_send_calls.remove(call_id)
                            && *status == ToolCallStatus::Completed
                            && next.subagent_parents.get(&recipient) == Some(&sender)
                            && !next.is_stopped_or_under(&sender, &stopped_in_poll)
                        {
                            next.suppress_nested_completed.remove(&recipient);
                            stopped_in_poll.remove(&recipient);
                            next.running_nested.insert(recipient);
                        }
                    }
                    EventKind::SubagentStarted { subagent, .. } => {
                        let id = NativeSessionId::new(subagent.as_str());
                        next.register_child(id.clone(), &conversation, &mut visited, &mut queue);
                        next.suppress_nested_completed.remove(&id);
                        stopped_in_poll.remove(&id);
                        next.running_nested.insert(id);
                    }
                    EventKind::SubagentFinished {
                        subagent, outcome, ..
                    } => {
                        let id = NativeSessionId::new(subagent.as_str());
                        next.register_child(id.clone(), &conversation, &mut visited, &mut queue);
                        next.running_nested.remove(&id);
                        if next.suppress_nested_completed.contains(&id) {
                            continue;
                        }
                        if *outcome == SubagentOutcome::Stopped {
                            next.suppress_nested_completed.insert(id.clone());
                            stopped_in_poll.insert(id);
                        }
                    }
                    _ => {}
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
        if !stopped_in_poll.is_empty() {
            let parents = &next.subagent_parents;
            let more_descendants: Vec<NativeSessionId> = next
                .running_nested
                .extract_if(.., |id| {
                    has_ancestor(id, parents, |ancestor| stopped_in_poll.contains(ancestor))
                })
                .collect();
            for desc in more_descendants {
                next.suppress_nested_completed.insert(desc.clone());
                killed_descendants.push(desc);
            }
        }
        if !killed_descendants.is_empty() {
            sort_deepest_first(&mut killed_descendants, &next.subagent_parents);
            deferred_finished.push(killed_descendants.iter().map(stopped_event).collect());
        }
        for finished in deferred_finished.into_iter().rev() {
            events.extend(finished);
        }
        if events.is_empty()
            && let Some(err) = first_error
        {
            return Err(err);
        }
        self.child_poll = next;
        Ok(events)
    }

    fn observe(&mut self, mut output: AdapterOutput) {
        let mut before = Vec::new();
        let mut follow_up = Vec::new();
        if let AdapterOutput::Event { ref mut event } = output
            && event.scope.is_none()
        {
            if let Some(step) = event.anchor.as_ref().and_then(agy_step_number) {
                if self
                    .child_poll
                    .highest_parent_step
                    .is_some_and(|highest| step < highest)
                    && matches!(
                        event.kind,
                        EventKind::AssistantTextDelta { .. }
                            | EventKind::AssistantMessageFinished { .. }
                            | EventKind::ReasoningDelta { .. }
                            | EventKind::ReasoningFinished { .. }
                    )
                {
                    event.anchor = None;
                } else {
                    self.child_poll.highest_parent_step = Some(
                        self.child_poll
                            .highest_parent_step
                            .map_or(step, |cur| cur.max(step)),
                    );
                }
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
                    self.child_poll.stop_live_subagents(None, &mut before);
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
                                self.child_poll.active_subagents.insert(id.clone());
                                self.child_poll.disk_ahead_starts.remove(&id);
                                if let Some(parent) = self.inner.session_id().cloned()
                                    && id != parent
                                {
                                    self.child_poll.subagent_parents.insert(id.clone(), parent);
                                }
                                self.child_poll.running_subagents.insert(id);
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
                        if self.child_poll.active_subagents.contains(&id) {
                            let resumed = *status == ToolCallStatus::Completed;
                            let state = self
                                .child_poll
                                .subagent_sends
                                .entry(id.clone())
                                .or_default();
                            let should_run = state.on_live_send_finished(resumed);
                            if state.is_empty() {
                                self.child_poll.subagent_sends.remove(&id);
                            }
                            if should_run {
                                self.child_poll.running_subagents.insert(id);
                            }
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
        match args["Action"].as_str() {
            Some("kill_all") => self.child_poll.stop_live_subagents(None, follow_up),
            Some("kill") => {
                let ids: Vec<&str> = args["ConversationIds"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(Value::as_str)
                    .collect();
                self.child_poll.stop_live_subagents(Some(&ids), follow_up);
            }
            _ => {}
        }
    }
}

fn stopped_event(subagent: &NativeSessionId) -> Event {
    Event::new(EventKind::SubagentFinished {
        subagent: SubagentScope::new(subagent.as_str()),
        outcome: SubagentOutcome::Stopped,
        result: None,
    })
}

fn stopped(subagent: &NativeSessionId) -> AdapterOutput {
    AdapterOutput::event(stopped_event(subagent))
}

fn has_ancestor(
    id: &NativeSessionId,
    parents: &BTreeMap<NativeSessionId, NativeSessionId>,
    is_target: impl Fn(&NativeSessionId) -> bool,
) -> bool {
    let mut current = id;
    for _ in 0..=parents.len() {
        let Some(parent) = parents.get(current) else {
            return false;
        };
        if is_target(parent) {
            return true;
        }
        current = parent;
    }
    false
}

fn ancestor_depth(
    id: &NativeSessionId,
    parents: &BTreeMap<NativeSessionId, NativeSessionId>,
) -> usize {
    let mut depth = 0;
    let mut current = id;
    for _ in 0..parents.len() {
        let Some(parent) = parents.get(current) else {
            break;
        };
        depth += 1;
        current = parent;
    }
    depth
}

fn sort_deepest_first(
    ids: &mut [NativeSessionId],
    parents: &BTreeMap<NativeSessionId, NativeSessionId>,
) {
    ids.sort_by(|a, b| {
        ancestor_depth(b, parents)
            .cmp(&ancestor_depth(a, parents))
            .then_with(|| a.cmp(b))
    });
}

fn agy_step_number(anchor: &Anchor) -> Option<u64> {
    (anchor.kind == AnchorKind::AgyStepIndex)
        .then(|| anchor.value.parse::<u64>().ok())
        .flatten()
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
