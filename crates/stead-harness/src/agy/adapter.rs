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
use crate::reader::{FlagReason, ReaderError, SessionEvent, SessionReader};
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
    /// Tool calls that live output has started but not finished yet, and that can start, message
    /// or stop Subagents.
    #[serde(default)]
    pending_calls: BTreeMap<ToolCallId, PendingCall>,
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
    /// What live output reported about the parent's Subagents that the parent transcript hasn't
    /// been read up to yet, in order.
    ///
    /// agy reports every call of a [`SUBAGENT_TOOLS`] tool live, in transcript order and with the
    /// same arguments. A poll reads a call's result from the transcript only once it is here, so
    /// the transcript never gets ahead of live output.
    #[serde(default)]
    unread_live: VecDeque<LiveStep>,
    /// The highest parent step that live output has shown text or reasoning of. Live output has
    /// finished every call before it.
    #[serde(default)]
    live_step: Option<u64>,
    /// Direct Subagents that are stopped as far as the parent transcript has been read, whose
    /// reports are stale until `send_message` resumes them.
    #[serde(default)]
    stopped_subagents: BTreeSet<NativeSessionId>,
    /// Open [`SUBAGENT_TOOLS`] calls seen in the parent transcript whose result step has not been
    /// polled yet, keyed by the reader's `call_id` so multi-poll splits still match.
    #[serde(default)]
    parent_transcript_calls: BTreeMap<ToolCallId, SubagentCall>,
    /// Open `send_message` tool calls seen in child transcripts whose result step has not been
    /// polled yet, keyed by the reader's globally unique `call_id` -> `(sender, recipient)`.
    #[serde(default)]
    child_transcript_send_calls: BTreeMap<ToolCallId, (NativeSessionId, NativeSessionId)>,
}

/// The tools with which agy starts, messages and stops Subagents.
const SUBAGENT_TOOLS: [&str; 3] = ["invoke_subagent", "send_message", "manage_subagents"];

/// A call of one of [`SUBAGENT_TOOLS`]. Live output and the transcript give it different ids, so
/// its arguments identify it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
struct SubagentCall {
    tool_name: String,
    input: Value,
}

impl SubagentCall {
    fn new(tool_name: &str, input: &Value) -> Option<Self> {
        SUBAGENT_TOOLS.contains(&tool_name).then(|| Self {
            tool_name: tool_name.to_owned(),
            input: input.clone(),
        })
    }

    /// The conversation that a `send_message` call messages.
    fn recipient(&self) -> Option<&str> {
        (self.tool_name == "send_message")
            .then(|| self.input["Recipient"].as_str())
            .flatten()
    }

    /// The Subagents that a `manage_subagents` call stops.
    fn stops(&self) -> Option<StopTarget<'_>> {
        if self.tool_name != "manage_subagents" {
            return None;
        }
        match self.input["Action"].as_str()? {
            "kill_all" => Some(StopTarget::All),
            "kill" => {
                let ids = self.input["ConversationIds"].as_array();
                let ids = ids.into_iter().flatten().filter_map(Value::as_str);
                Some(StopTarget::Ids(ids.collect()))
            }
            _ => None,
        }
    }
}

/// Which Subagents a stop is for, beside the ones they started.
#[derive(Debug)]
enum StopTarget<'a> {
    All,
    Ids(Vec<&'a str>),
}

impl StopTarget<'_> {
    fn names(&self, id: &NativeSessionId) -> bool {
        match self {
            Self::All => true,
            Self::Ids(ids) => ids.contains(&id.as_str()),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct PendingCall {
    call: SubagentCall,
    output: String,
}

/// One entry of [`ChildPollState::unread_live`].
#[derive(Debug, Clone, Serialize, Deserialize)]
struct LiveStep {
    /// The finished call, or `None` for an interrupted Turn, which stops every Subagent.
    call: Option<LiveCall>,
    /// The direct Subagents that this step stopped, which Steady has been told.
    stopped: BTreeSet<NativeSessionId>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct LiveCall {
    call_id: ToolCallId,
    call: SubagentCall,
    succeeded: bool,
    /// The Subagent it started, if live output named it. agy 1.5.31 and 1.6.4 don't, so that the
    /// start is emitted when the transcript names it.
    started: Option<NativeSessionId>,
}

impl LiveStep {
    fn stops(&self, id: &NativeSessionId) -> bool {
        self.call.as_ref().is_none_or(|live| {
            live.succeeded && live.call.stops().is_some_and(|target| target.names(id))
        })
    }

    /// The Subagent that this step messaged.
    fn resumed(&self) -> Option<&str> {
        let live = self.call.as_ref().filter(|live| live.succeeded)?;
        live.call.recipient()
    }

    fn resumes(&self, id: &NativeSessionId) -> bool {
        self.resumed() == Some(id.as_str())
    }

    fn is_unnamed_start(&self) -> bool {
        self.call.as_ref().is_some_and(|live| {
            live.succeeded && live.started.is_none() && live.call.tool_name == "invoke_subagent"
        })
    }

    /// Changes which Subagents are stopped the way this step does.
    fn apply_to(&self, stopped: &mut BTreeSet<NativeSessionId>) {
        stopped.extend(self.stopped.iter().cloned());
        if let Some(id) = self.resumed() {
            stopped.remove(&NativeSessionId::new(id));
        }
    }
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

    /// Stops the running Subagents that `target` names, and every one they started. Returns the
    /// direct ones.
    fn stop_live_subagents(
        &mut self,
        target: &StopTarget<'_>,
        out: &mut Vec<AdapterOutput>,
    ) -> BTreeSet<NativeSessionId> {
        let parents = &self.subagent_parents;
        let is_target = |id: &NativeSessionId| {
            target.names(id) || has_ancestor(id, parents, |ancestor| target.names(ancestor))
        };
        let direct: BTreeSet<NativeSessionId> = self
            .running_subagents
            .extract_if(.., |id| is_target(id))
            .collect();
        let nested: Vec<NativeSessionId> = self
            .running_nested
            .extract_if(.., |id| is_target(id))
            .collect();
        self.suppress_nested_completed
            .extend(nested.iter().cloned());
        let mut killed: Vec<NativeSessionId> = nested;
        killed.extend(direct.iter().cloned());
        sort_deepest_first(&mut killed, &self.subagent_parents);
        out.extend(killed.iter().map(stopped));
        direct
    }

    /// Records that live output interrupted the Turn, which stops every Subagent.
    fn interrupt_live(&mut self, out: &mut Vec<AdapterOutput>) {
        let stopped = self.stop_live_subagents(&StopTarget::All, out);
        // It also stops Subagents that the transcript hasn't named yet.
        if !stopped.is_empty() || self.unread_live.iter().any(LiveStep::is_unnamed_start) {
            self.unread_live.push_back(LiveStep {
                call: None,
                stopped,
            });
        }
    }

    /// Records a call that live output finished.
    fn finish_live_call(&mut self, live: LiveCall, out: &mut Vec<AdapterOutput>) {
        let mut stopped = BTreeSet::new();
        if live.succeeded {
            if let Some(target) = live.call.stops() {
                stopped = self.stop_live_subagents(&target, out);
            }
            if let Some(id) = live.call.recipient().map(NativeSessionId::new)
                && self.active_subagents.contains(&id)
            {
                self.running_subagents.insert(id);
            }
        }
        self.unread_live.push_back(LiveStep {
            call: Some(live),
            stopped,
        });
    }

    /// Whether live output has already reported every Subagent call whose result one parent
    /// `step` holds.
    fn live_reported(&self, step: &[SessionEvent]) -> bool {
        let number = step
            .first()
            .and_then(|event| agy_step_number(event.event.anchor.as_ref()?));
        if number.is_some_and(|number| self.live_step.is_some_and(|live| number <= live)) {
            return true;
        }
        let mut unread = self.unread_live.iter();
        step.iter()
            .filter_map(|event| match &event.event.kind {
                EventKind::ToolCallFinished { call_id, .. } => {
                    self.parent_transcript_calls.get(call_id)
                }
                _ => None,
            })
            .all(|call| {
                unread.any(|live| live.call.as_ref().is_some_and(|live| live.call == *call))
            })
    }

    /// Moves past the live report of a call whose result the parent transcript holds, and
    /// returns it. There is none for a call from before this process, or if the process ended
    /// first.
    fn pass_live_call(&mut self, call: &SubagentCall) -> Option<LiveCall> {
        let position = self
            .unread_live
            .iter()
            .position(|live| live.call.as_ref().is_some_and(|live| live.call == *call))?;
        let mut passed = None;
        for step in self.unread_live.drain(..=position) {
            step.apply_to(&mut self.stopped_subagents);
            passed = step.call;
        }
        passed
    }

    /// Marks the Subagent `id`, whose start only the transcript names, as started. Returns
    /// whether live output already stopped it, without knowing what to report as stopped.
    fn start_unnamed(&mut self, id: &NativeSessionId) -> bool {
        let mut running = true;
        let mut was_stopped = false;
        for step in &mut self.unread_live {
            if running && step.stops(id) {
                step.stopped.insert(id.clone());
                running = false;
                was_stopped = true;
            } else if step.resumes(id) {
                running = true;
            }
        }
        if running {
            self.running_subagents.insert(id.clone());
        }
        was_stopped
    }

    /// The direct Subagents that are stopped as far as live output says.
    fn stopped_live(&self) -> BTreeSet<NativeSessionId> {
        let mut stopped = self.stopped_subagents.clone();
        for step in &self.unread_live {
            step.apply_to(&mut stopped);
        }
        stopped
    }

    /// Clears the anchor of a parent `event` whose step Steady is already past, so that it never
    /// moves the session's last anchor back.
    fn claim_parent_anchor(&mut self, event: &mut Event) {
        let Some(step) = event.anchor.as_ref().and_then(agy_step_number) else {
            return;
        };
        if self
            .highest_parent_step
            .is_some_and(|highest| step <= highest)
        {
            event.anchor = None;
        } else {
            self.highest_parent_step = Some(step);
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
            pending_calls: BTreeMap::new(),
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

    /// Whether there are Subagents to poll, or live output started one that only its transcript
    /// names.
    pub fn has_child_work(&self) -> bool {
        !self.child_poll.active_subagents.is_empty()
            || self
                .child_poll
                .unread_live
                .iter()
                .any(LiveStep::is_unnamed_start)
    }

    /// Reads new Subagent-scoped events from child conversations linked to the active session
    /// via `parent_conversation_id` (or started via `invoke_subagent`), plus new
    /// `SubagentStarted` and `SubagentFinished` records from the parent transcript, advancing
    /// one step anchor per conversation.
    ///
    /// Nothing is read while the parent transcript is ahead of live output: what it says about
    /// Subagents, and what they did after it, must wait for the live report of the same calls.
    /// The next poll then reads everything.
    ///
    /// Cursor and tracked-subagent updates are staged locally and committed only when returning
    /// `Ok(events)`, so a read error on one conversation never advances another conversation's
    /// cursor while discarding its events.
    pub fn poll_child_work(&mut self, reader: &AgyReader) -> Result<Vec<Event>, ReaderError> {
        self.poll(reader, false)
    }

    /// The last [`poll_child_work`](Self::poll_child_work), after the process ended and all its
    /// output was fed. Live output can't catch up anymore, so this waits for nothing.
    pub fn finish_child_work(&mut self, reader: &AgyReader) -> Result<Vec<Event>, ReaderError> {
        self.poll(reader, true)
    }

    fn poll(&mut self, reader: &AgyReader, live_ended: bool) -> Result<Vec<Event>, ReaderError> {
        let Some(parent) = self.inner.session_id().cloned() else {
            return Ok(Vec::new());
        };
        let parent_end = || reader.last_step_anchor(&parent).ok().flatten();
        let end_before = parent_end();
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
        // Subagents stopped by now, whose newly discovered unpolled descendants must immediately
        // emit `SubagentFinished(Stopped)` and whose pre-kill `send_message` steps must not
        // resurrect killed descendants.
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
                        for step in read.chunk_by(|a, b| a.event.anchor == b.event.anchor) {
                            if !live_ended && !next.live_reported(step) {
                                return Ok(Vec::new());
                            }
                            let mut live_call = None;
                            for SessionEvent { event, .. } in step {
                                if let Some(anchor) = event.anchor.clone() {
                                    next.parent_cursor = Some(anchor);
                                }
                                match &event.kind {
                                    EventKind::ToolCallStarted {
                                        call_id,
                                        tool_name,
                                        input,
                                        ..
                                    } => {
                                        if let Some(call) = SubagentCall::new(tool_name, input) {
                                            next.parent_transcript_calls
                                                .insert(call_id.clone(), call);
                                        }
                                    }
                                    EventKind::ToolCallFinished {
                                        call_id, status, ..
                                    } => {
                                        if let Some(call) =
                                            next.parent_transcript_calls.remove(call_id)
                                        {
                                            live_call = next.pass_live_call(&call);
                                            if live_call.is_none()
                                                && *status == ToolCallStatus::Completed
                                                && let Some(recipient) = call.recipient()
                                            {
                                                next.stopped_subagents
                                                    .remove(&NativeSessionId::new(recipient));
                                            }
                                        }
                                    }
                                    EventKind::SubagentStarted { subagent, .. } => {
                                        let id = NativeSessionId::new(subagent.as_str());
                                        next.register_child(
                                            id.clone(),
                                            &parent,
                                            &mut visited,
                                            &mut queue,
                                        );
                                        // Without a live report, the start is from before this
                                        // process.
                                        let Some(live) = live_call.take() else {
                                            continue;
                                        };
                                        if live.started.is_some() {
                                            continue;
                                        }
                                        let mut event = event.clone();
                                        if let EventKind::SubagentStarted { call_id, .. } =
                                            &mut event.kind
                                        {
                                            *call_id = Some(live.call_id);
                                        }
                                        next.claim_parent_anchor(&mut event);
                                        events.push(event);
                                        if next.start_unnamed(&id) {
                                            killed_descendants.push(id);
                                        }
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
                                        let stopped_later = next
                                            .unread_live
                                            .iter()
                                            .any(|live| live.stopped.contains(&id));
                                        let resumed_later =
                                            next.unread_live.iter().any(|live| live.resumes(&id));
                                        if *outcome == SubagentOutcome::Stopped {
                                            next.stopped_subagents.insert(id.clone());
                                            // Live output emitted the stop of anything it knew to
                                            // be running, so this is left only for a stop it
                                            // didn't report, such as when the process ended.
                                            if !stopped_later
                                                && !resumed_later
                                                && next.running_subagents.remove(&id)
                                            {
                                                let parents = &next.subagent_parents;
                                                let nested: Vec<NativeSessionId> = next
                                                    .running_nested
                                                    .extract_if(.., |nested| {
                                                        has_ancestor(nested, parents, |ancestor| {
                                                            ancestor == &id
                                                        })
                                                    })
                                                    .collect();
                                                next.suppress_nested_completed
                                                    .extend(nested.iter().cloned());
                                                killed_descendants.extend(nested);
                                                killed_descendants.push(id);
                                            }
                                            continue;
                                        }
                                        // A report from before a stop that Steady already knows
                                        // of must not replace it.
                                        if stopped_later || next.stopped_subagents.contains(&id) {
                                            continue;
                                        }
                                        if !resumed_later {
                                            next.running_subagents.remove(&id);
                                        }
                                        let mut event = event.clone();
                                        next.claim_parent_anchor(&mut event);
                                        parent_finished.push(event);
                                    }
                                    _ => {}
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
                // Their unpolled descendants were stopped with them.
                stopped_in_poll.extend(next.stopped_live());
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
        // What the children did can come after parent steps that this poll hasn't seen.
        if !live_ended && parent_end() != end_before {
            return Ok(Vec::new());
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
                self.child_poll.live_step = self.child_poll.live_step.max(Some(step));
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
                    self.child_poll.interrupt_live(&mut before);
                }
                EventKind::ToolCallStarted {
                    call_id,
                    tool_name,
                    input,
                    ..
                } => {
                    if let Some(call) = SubagentCall::new(tool_name, input) {
                        let output = String::new();
                        self.pending_calls
                            .insert(call_id.clone(), PendingCall { call, output });
                    }
                }
                EventKind::ToolOutputDelta { call_id, delta } => {
                    if let Some(pending) = self.pending_calls.get_mut(call_id) {
                        pending.output.push_str(delta);
                    }
                }
                EventKind::ToolCallFinished {
                    call_id,
                    status,
                    result,
                } => {
                    if let Some(pending) = self.pending_calls.remove(call_id) {
                        let succeeded = *status == ToolCallStatus::Completed;
                        let started = succeeded
                            .then(|| started_subagent(call_id, &pending, result.as_ref()))
                            .flatten();
                        let started = started.map(|(id, event)| {
                            self.start_live_subagent(id.clone());
                            follow_up.push(AdapterOutput::event(event));
                            id
                        });
                        let live = LiveCall {
                            call_id: call_id.clone(),
                            call: pending.call,
                            succeeded,
                            started,
                        };
                        self.child_poll.finish_live_call(live, &mut follow_up);
                    }
                }
                _ => {}
            }
        }
        self.buffered.extend(before);
        self.buffered.push_back(output);
        self.buffered.extend(follow_up);
    }

    /// Tracks a Subagent whose start live output named.
    fn start_live_subagent(&mut self, id: NativeSessionId) {
        self.child_poll.active_subagents.insert(id.clone());
        if let Some(parent) = self.inner.session_id()
            && id != *parent
        {
            self.child_poll
                .subagent_parents
                .insert(id.clone(), parent.clone());
        }
        self.child_poll.running_subagents.insert(id);
    }
}

/// The Subagent that a finished live `invoke_subagent` call started, if its output names it.
fn started_subagent(
    call_id: &ToolCallId,
    pending: &PendingCall,
    result: Option<&Value>,
) -> Option<(NativeSessionId, Event)> {
    if pending.call.tool_name != "invoke_subagent" {
        return None;
    }
    let started = [result_text(result), Some(pending.output.as_str())]
        .into_iter()
        .flatten()
        .find_map(|text| {
            events::parse_started_subagent(Some(call_id.clone()), &pending.call.input, text)
        })?;
    let EventKind::SubagentStarted { subagent, .. } = &started else {
        return None;
    };
    let id = NativeSessionId::new(subagent.as_str());
    Some((id, Event::new(started)))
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
