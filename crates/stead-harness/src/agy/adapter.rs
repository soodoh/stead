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
//!   ended at the next `usage_update`, or at once when the user interrupts it. What `agy` still
//!   reports after an interrupt starts no Turn.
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
use std::iter;
use std::path::PathBuf;

use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::AgyReader;
use super::events;
use super::launch;
use crate::acp::AcpAdapter;
use crate::adapter::{Adapter, AdapterOutput, ClockTick, OutputStream, StateBlob, StateError};
use crate::capabilities::{AccessLevel, Capabilities, HarnessVersion, TestedVersionRange};
use crate::command::{Attachment, Command, CommandId, ContentBlock};
use crate::event::{
    Anchor, AnchorKind, Event, EventKind, NativeSessionId, SubagentOutcome, SubagentScope,
    ToolCallId, ToolCallStatus, TurnOutcome,
};
use crate::launch::{
    HeadlessLaunchRequest, HeadlessSession, LaunchError, LaunchSpec, OneShotLaunchRequest,
    OutputError, ProbeKind, ProbeLaunchRequest, ProbeReport, SignInLaunchRequest,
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
    /// Subagents whose start Steady knows, from before this process or from an emitted event. The
    /// index of conversations can list one of [`active_subagents`](Self::active_subagents) before.
    #[serde(default)]
    started_subagents: BTreeSet<NativeSessionId>,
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
    /// child transcript must be ignored until their parent resumes or restarts them, or the
    /// session's own agent resumes them.
    #[serde(default)]
    suppress_nested_completed: BTreeSet<NativeSessionId>,
    /// Nested Subagents that the session's own agent messaged, and that no stop has ended since.
    /// One can work while the Subagent that started it is still stopped, so that stop says
    /// nothing about it or what it starts. It stays here once it finishes, as what it started can
    /// go on.
    #[serde(default)]
    resumed_nested: BTreeSet<NativeSessionId>,
    /// What live output reported about the parent's Subagents that the parent transcript hasn't
    /// been read up to yet, in order, among the prompts sent to agy.
    ///
    /// agy reports every call of a [`SubagentTool`] live, in transcript order and with the
    /// same arguments. A poll reads a call's result from the transcript only once it is here, so
    /// the transcript never gets ahead of live output.
    #[serde(default)]
    unread_live: VecDeque<LiveStep>,
    /// The highest parent step that live output has shown text or reasoning of. Live output has
    /// finished every call before it.
    #[serde(default)]
    live_step: Option<u64>,
    /// Subagents that the parent started or messaged and that are stopped as far as the parent
    /// transcript has been read. Until `send_message` resumes them, from the parent or from the
    /// Subagent that started them, their reports are stale, except those of
    /// [`interrupted_subagents`](Self::interrupted_subagents).
    #[serde(default)]
    stopped_subagents: BTreeSet<NativeSessionId>,
    /// Subagents that the parent started or messaged and that are in a run, as far as the
    /// transcripts have been read. A stop that Steady hasn't been told of ends such a run only
    /// when the parent transcript reaches its [`LiveStep`], or when live output has ended, as the
    /// run can report before then. Steady is told at once of a live stop of what is in
    /// [`running_subagents`](Self::running_subagents).
    #[serde(default)]
    transcript_running: BTreeSet<NativeSessionId>,
    /// Subagents whose answer was emitted after Steady was told of a live stop that the parent
    /// transcript has only after that answer. Steady shows the answer now, so if the stop also
    /// ends a later run, it must be told again.
    #[serde(default)]
    answered_since_told: BTreeSet<NativeSessionId>,
    /// Subagents that an interrupt stopped, until the parent transcript reaches a prompt or call
    /// that live output reported after it. No step says when the interrupt stopped them, and a
    /// stopped Subagent sends nothing, so an answer read until then is from before the stop.
    #[serde(default)]
    interrupted_subagents: BTreeSet<NativeSessionId>,
    /// Open `send_message` tool calls seen in child transcripts whose result step has not been
    /// polled yet, keyed by the reader's globally unique `call_id` -> `(sender, recipient)`.
    #[serde(default)]
    child_transcript_send_calls: BTreeMap<ToolCallId, (NativeSessionId, NativeSessionId)>,
    /// Single-poll scratch state, cleared before committing `self.child_poll = next`.
    #[serde(skip)]
    scratch: PollScratch,
}

/// Per-poll scratch state kept on [`ChildPollState`] during [`AgyAdapter::poll`] and cleared in
/// one place before committing.
#[derive(Debug, Clone, Default)]
struct PollScratch {
    /// Subagents already running before this poll started (either in `running_nested` or in
    /// `transcript_running`), used to seed `initial_running` when a nested Subagent is first
    /// messaged by the parent after an earlier in-poll stop cleared those sets.
    pre_poll_running: BTreeSet<NativeSessionId>,
    /// The nested Subagents that the parent messaged in this poll, or whose start this poll reads
    /// alongside a parent message, from another Subagent's transcript.
    messaged_nested_runs: BTreeMap<NativeSessionId, NestedRunHistory>,
    /// The Subagents whose start this poll reads from another Subagent's transcript alongside a
    /// message from the parent.
    started_with_message: BTreeSet<NativeSessionId>,
    /// In-poll parent stops of a nested Subagent reached before the parent messaged it in this
    /// poll. Consumed when [`PollScratch::record_nested_parent_message`] seeds its
    /// [`NestedRunHistory`].
    stopped_before_message: BTreeMap<NativeSessionId, Vec<ParentStop>>,
    /// The Subagents that a `kill` of the parent named and that it hasn't messaged since, as far
    /// as the current poll has read. Agy lets no message resume those, so a message to one, or to
    /// one that it started, is from before the kill.
    killed_by_name: BTreeSet<NativeSessionId>,
    /// Subagents started or resumed after the latest whole-session stop (`kill_all` or an
    /// interrupted Turn) in this poll, when such a stop occurred.
    resumed_after_stop_all: Option<BTreeSet<NativeSessionId>>,
}

impl PollScratch {
    fn seed_pre_poll_running(
        &mut self,
        running_nested: &BTreeSet<NativeSessionId>,
        transcript_running: &BTreeSet<NativeSessionId>,
        unread_live: &VecDeque<LiveStep>,
    ) {
        self.pre_poll_running.clear();
        self.pre_poll_running.extend(running_nested.iter().cloned());
        self.pre_poll_running
            .extend(transcript_running.iter().cloned());
        for step in unread_live {
            self.pre_poll_running
                .extend(step.stopped_nested.iter().cloned());
        }
    }

    fn note_stop_all(&mut self) {
        self.resumed_after_stop_all = Some(BTreeSet::new());
    }

    /// Records the Subagents that a successful `call` of the parent stops.
    fn note_call_stop(&mut self, call: &SubagentCall) {
        match call.stops() {
            Some(StopTarget::All) => self.note_stop_all(),
            Some(StopTarget::Ids(ids)) => {
                self.killed_by_name
                    .extend(ids.into_iter().map(NativeSessionId::new));
            }
            None => {}
        }
    }

    fn note_resumed(&mut self, id: &NativeSessionId) {
        self.killed_by_name.remove(id);
        if let Some(resumed) = &mut self.resumed_after_stop_all {
            resumed.insert(id.clone());
        }
    }

    fn note_started_by_child(&mut self, parent: &NativeSessionId, child: &NativeSessionId) {
        if let Some(resumed) = &mut self.resumed_after_stop_all
            && resumed.contains(parent)
        {
            resumed.insert(child.clone());
        }
    }

    fn note_unread_live_step(&mut self, step: &LiveStep) {
        if let Some(live) = step.call.as_ref().filter(|live| live.succeeded) {
            self.note_call_stop(&live.call);
            if let Some(id) = &live.started {
                self.note_resumed(id);
            }
            if let Some(id) = live.call.recipient() {
                self.note_resumed(&NativeSessionId::new(id));
            }
        } else if step.is_interrupt() {
            self.note_stop_all();
        }
    }

    fn is_unresumed_after_stop_all(&self, id: &NativeSessionId) -> bool {
        self.resumed_after_stop_all
            .as_ref()
            .is_some_and(|resumed| !resumed.contains(id))
    }

    fn register_started_with_message(&mut self, id: NativeSessionId) {
        self.started_with_message.insert(id.clone());
        self.messaged_nested_runs
            .insert(id, NestedRunHistory::new(false));
    }

    fn is_started_with_message(&self, id: &NativeSessionId) -> bool {
        self.started_with_message.contains(id)
    }

    fn is_messaged_nested(&self, id: &NativeSessionId) -> bool {
        self.messaged_nested_runs.contains_key(id)
    }

    fn record_nested_parent_message(&mut self, id: NativeSessionId) {
        let initial_running = self.pre_poll_running.contains(&id);
        let stops = self.stopped_before_message.remove(&id);
        self.messaged_nested_runs
            .entry(id)
            .or_insert_with(|| {
                let mut history = NestedRunHistory::new(initial_running);
                if let Some(stops) = stops {
                    for stop in stops {
                        history.push_recorded_stop(stop);
                    }
                }
                history
            })
            .record_parent_message();
    }

    fn record_nested_parent_stop(
        &mut self,
        id: NativeSessionId,
        deferred: DeferredStop,
        unresumable: bool,
    ) {
        let stop = ParentStop {
            deferred,
            unresumable,
            ancestor_resumed_after: false,
        };
        if let Some(history) = self.messaged_nested_runs.get_mut(&id) {
            history.push_recorded_stop(stop);
        } else {
            self.stopped_before_message
                .entry(id)
                .or_default()
                .push(stop);
        }
    }

    fn note_ancestor_resumed(
        &mut self,
        ancestor: &NativeSessionId,
        parents: &BTreeMap<NativeSessionId, NativeSessionId>,
    ) {
        for (nested_id, history) in &mut self.messaged_nested_runs {
            if has_ancestor(nested_id, parents, |anc| anc == ancestor) {
                history.note_ancestor_resumed();
            }
        }
        for (nested_id, stops) in &mut self.stopped_before_message {
            if has_ancestor(nested_id, parents, |anc| anc == ancestor)
                && let Some(stop) = stops.last_mut()
                && !stop.unresumable
            {
                stop.ancestor_resumed_after = true;
            }
        }
    }

    fn record_nested_child_op(&mut self, id: &NativeSessionId, op: ChildOp) {
        if let Some(history) = self.messaged_nested_runs.get_mut(id) {
            history.record_child_op(op);
        }
    }
}

/// How an in-poll parent stop affecting a nested Subagent was reported or queued during the parent
/// pass of a poll.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DeferredStop {
    /// Steady was already told of this stop live (at this step or a later live step).
    ToldLive,
    /// Steady has not been told of this stop and no deferred `Stopped` event was queued for it
    /// (for example, an in-poll stop reached while the Subagent was not in `transcript_running`).
    Untold,
    /// Epoch boundary only (for a parent-transcript stop whose emission was suppressed by
    /// `stopped_later`, `resumed_later`, or an absent `running_subagents` entry); must not emit a
    /// new `Stopped` event on its own.
    EpochOnly,
    /// Queued in `parent_finished` (index 0 of `deferred_finished`).
    ParentFinished,
    /// Queued in `killed_descendants` before poll-end finalization.
    KilledDescendants,
}

/// One in-poll parent stop affecting a nested Subagent.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct ParentStop {
    deferred: DeferredStop,
    /// Whether this stop was a direct `kill` naming the Subagent itself or a nested ancestor,
    /// which resuming a direct child cannot undo.
    unresumable: bool,
    /// Whether an ancestor of this Subagent started or was resumed in the parent pass after this
    /// stop (so the starter's transcript can hold post-stop operations in the following epoch).
    ancestor_resumed_after: bool,
}

/// One epoch between in-poll parent stops for a nested Subagent.
#[derive(Debug, Clone, Copy, Default)]
struct ParentEpoch {
    parent_messages: usize,
    stop: Option<ParentStop>,
}

/// One event for a nested Subagent recorded in its starter's transcript during the current poll.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ChildOp {
    Start,
    Message,
    Answer,
}

/// Single-epoch evaluation result for one contiguous slice of `child_ops`.
#[derive(Debug, Clone, Copy)]
struct EpochEval {
    /// Penalty of `1` when a post-stop epoch with `ancestor_resumed_after` and
    /// `parent_messages > 0` takes an empty child slice (needed only when the parent messaged a
    /// stopped nested Subagent whose starter did not resume it in that epoch).
    cost: usize,
    begun: usize,
    unanswered: usize,
}

/// Poll-end evaluation result for one messaged nested Subagent.
#[derive(Debug, Clone)]
struct RunEvaluation {
    /// Whether every optimal feasible placement leaves zero unanswered runs in the final epoch.
    is_over: bool,
    /// Whether to keep each `DeferredStop::ParentFinished` entry in chronological order.
    keep_parent_finished: Vec<bool>,
    /// Whether to keep each `DeferredStop::KilledDescendants` entry in chronological order.
    keep_killed_descendants: Vec<bool>,
    /// Whether every optimal feasible placement stops at least one unanswered run at an un-told
    /// or dropped deferred stop, requiring one `Stopped` event to be retained or emitted.
    emit_untold_stop: bool,
}

/// Parent-pass epochs and starter-transcript operations read in one poll for a messaged nested
/// Subagent. The two transcripts have no shared step order, so poll-end evaluation checks every
/// feasible placement of `child_ops` across `epochs` to decide whether the final run is still
/// active and which deferred parent stops are spurious.
#[derive(Debug, Clone)]
struct NestedRunHistory {
    initial_running: bool,
    epochs: Vec<ParentEpoch>,
    child_ops: Vec<ChildOp>,
}

impl NestedRunHistory {
    fn new(initial_running: bool) -> Self {
        Self {
            initial_running,
            epochs: vec![ParentEpoch::default()],
            child_ops: Vec::new(),
        }
    }

    fn record_parent_message(&mut self) {
        if let Some(epoch) = self.epochs.last_mut() {
            epoch.parent_messages += 1;
        }
    }

    fn push_recorded_stop(&mut self, stop: ParentStop) {
        if let Some(epoch) = self.epochs.last_mut() {
            epoch.stop = Some(stop);
        }
        self.epochs.push(ParentEpoch::default());
    }

    fn note_ancestor_resumed(&mut self) {
        let Some(prev) = self.epochs.len().checked_sub(2) else {
            return;
        };
        if let Some(stop) = &mut self.epochs[prev].stop
            && !stop.unresumable
        {
            stop.ancestor_resumed_after = true;
        }
    }

    fn record_child_op(&mut self, op: ChildOp) {
        self.child_ops.push(op);
    }

    fn partition_deferred_stops(
        &self,
        mut keep_epoch: impl FnMut(usize) -> bool,
    ) -> (Vec<bool>, Vec<bool>) {
        let mut keep_parent_finished = Vec::new();
        let mut keep_killed_descendants = Vec::new();
        for (e, ep) in self.epochs[..self.epochs.len().saturating_sub(1)]
            .iter()
            .enumerate()
        {
            match ep.stop.map(|stop| stop.deferred) {
                Some(DeferredStop::ParentFinished) => keep_parent_finished.push(keep_epoch(e)),
                Some(DeferredStop::KilledDescendants) => {
                    keep_killed_descendants.push(keep_epoch(e));
                }
                Some(DeferredStop::ToldLive | DeferredStop::Untold | DeferredStop::EpochOnly)
                | None => {}
            }
        }
        (keep_parent_finished, keep_killed_descendants)
    }

    fn for_each_epoch_slice(
        &self,
        epoch: usize,
        l: usize,
        earlier_pm_zero: bool,
        mut visit: impl FnMut(usize, EpochEval),
    ) {
        let prev_stop = epoch.checked_sub(1).and_then(|prev| self.epochs[prev].stop);
        let ancestor_resumed = prev_stop.is_some_and(|stop| stop.ancestor_resumed_after);
        let pm = self.epochs[epoch].parent_messages;
        let running_at_start = epoch == 0 && self.initial_running;
        let mut begun = usize::from(running_at_start) + pm;
        let mut is_awaited = running_at_start;
        let mut answered = 0usize;

        let empty_cost = usize::from(epoch > 0 && ancestor_resumed && pm > 0);
        visit(
            l,
            EpochEval {
                cost: empty_cost,
                begun,
                unanswered: begun,
            },
        );

        if epoch > 0 && !ancestor_resumed {
            return;
        }

        for (offset, &op) in self.child_ops[l..].iter().enumerate() {
            if epoch > 0 {
                if offset == 0 {
                    let valid_start = match op {
                        ChildOp::Message => true,
                        ChildOp::Start => l == 0 && !self.initial_running && earlier_pm_zero,
                        ChildOp::Answer => false,
                    };
                    if !valid_start {
                        break;
                    }
                } else if op == ChildOp::Start {
                    break;
                }
            }
            match op {
                ChildOp::Start | ChildOp::Message => {
                    if !is_awaited {
                        begun += 1;
                    }
                    is_awaited = true;
                }
                ChildOp::Answer => {
                    answered += 1;
                    if answered > begun {
                        break;
                    }
                    is_awaited = false;
                }
            }
            visit(
                l + offset + 1,
                EpochEval {
                    cost: 0,
                    begun,
                    unanswered: begun - answered,
                },
            );
        }
    }

    fn evaluate(&self, is_started_with_message: bool) -> RunEvaluation {
        let m = self.epochs.len();
        let n = self.child_ops.len();
        let mut earlier_pm_zero = vec![true; m];
        for e in 1..m {
            earlier_pm_zero[e] = earlier_pm_zero[e - 1] && self.epochs[e - 1].parent_messages == 0;
        }

        let mut fwd = vec![vec![None; n + 1]; m + 1];
        fwd[0][0] = Some(0usize);
        for e in 0..m {
            for l in 0..=n {
                let Some(prev_cost) = fwd[e][l] else {
                    continue;
                };
                self.for_each_epoch_slice(e, l, earlier_pm_zero[e], |r, eval| {
                    let candidate = prev_cost + eval.cost;
                    let slot = &mut fwd[e + 1][r];
                    if slot.is_none_or(|cur| candidate < cur) {
                        *slot = Some(candidate);
                    }
                });
            }
        }

        let Some(best_cost) = fwd[m][n] else {
            let is_over = self.epochs.last().is_none_or(|ep| ep.parent_messages == 0)
                && !matches!(
                    self.child_ops.last(),
                    Some(ChildOp::Start | ChildOp::Message)
                );
            let (keep_parent_finished, keep_killed_descendants) =
                self.partition_deferred_stops(|_| true);
            return RunEvaluation {
                is_over,
                keep_parent_finished,
                keep_killed_descendants,
                emit_untold_stop: false,
            };
        };

        let mut bwd = vec![vec![None; n + 1]; m + 1];
        bwd[m][n] = Some(0usize);
        for e in (1..m).rev() {
            for l in 0..=n {
                self.for_each_epoch_slice(e, l, earlier_pm_zero[e], |r, eval| {
                    if let Some(next_cost) = bwd[e + 1][r] {
                        let candidate = eval.cost + next_cost;
                        let slot = &mut bwd[e][l];
                        if slot.is_none_or(|cur| candidate < cur) {
                            *slot = Some(candidate);
                        }
                    }
                });
            }
        }

        let mut later_pm_zero = vec![true; m];
        for e in (0..m.saturating_sub(1)).rev() {
            later_pm_zero[e] = later_pm_zero[e + 1] && self.epochs[e + 1].parent_messages == 0;
        }

        let mut any_final_unanswered = false;
        let mut last_run_completed = false;
        let mut stop_can_be_idle = vec![false; m.saturating_sub(1)];

        for e in 0..m {
            for (l, &prev_cost) in fwd[e].iter().enumerate() {
                let Some(prev_cost) = prev_cost else {
                    continue;
                };
                self.for_each_epoch_slice(e, l, earlier_pm_zero[e], |r, eval| {
                    let Some(next_cost) = bwd[e + 1][r] else {
                        return;
                    };
                    if prev_cost + eval.cost + next_cost != best_cost {
                        return;
                    }
                    if e == m - 1 && eval.unanswered > 0 {
                        any_final_unanswered = true;
                    }
                    if e < m - 1 && eval.unanswered == 0 {
                        stop_can_be_idle[e] = true;
                    }
                    if r == n && later_pm_zero[e] && eval.begun > 0 && eval.unanswered == 0 {
                        last_run_completed = true;
                    }
                });
            }
        }

        let is_over = !any_final_unanswered;
        let drop_all_stops = is_started_with_message && is_over && last_run_completed;
        let (keep_parent_finished, keep_killed_descendants) =
            self.partition_deferred_stops(|e| !drop_all_stops && !stop_can_be_idle[e]);

        // Check whether a single optimal placement simultaneously makes every un-told stop and
        // every proposed-to-drop deferred stop idle (preventing two mutually incompatible cuts
        // from dropping all stops independently).
        let emit_untold_stop = if drop_all_stops {
            false
        } else {
            let mut idle_reach = vec![vec![false; n + 1]; m + 1];
            idle_reach[0][0] = true;
            for e in 0..m {
                let stop_must_be_idle = e < m - 1
                    && self.epochs[e].stop.is_some_and(|stop| match stop.deferred {
                        DeferredStop::Untold => true,
                        DeferredStop::ParentFinished | DeferredStop::KilledDescendants => {
                            stop_can_be_idle[e]
                        }
                        DeferredStop::ToldLive | DeferredStop::EpochOnly => false,
                    });
                for l in 0..=n {
                    if !idle_reach[e][l] {
                        continue;
                    }
                    let Some(prev_cost) = fwd[e][l] else {
                        continue;
                    };
                    self.for_each_epoch_slice(e, l, earlier_pm_zero[e], |r, eval| {
                        let Some(next_cost) = bwd[e + 1][r] else {
                            return;
                        };
                        if prev_cost + eval.cost + next_cost != best_cost {
                            return;
                        }
                        if stop_must_be_idle && eval.unanswered > 0 {
                            return;
                        }
                        idle_reach[e + 1][r] = true;
                    });
                }
            }
            !idle_reach[m][n]
        };

        RunEvaluation {
            is_over,
            keep_parent_finished,
            keep_killed_descendants,
            emit_untold_stop,
        }
    }
}

/// The tools with which agy starts, messages and stops Subagents.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum SubagentTool {
    InvokeSubagent,
    SendMessage,
    ManageSubagents,
}

/// A call of a [`SubagentTool`]. Live output and the transcript give it different ids, so its
/// arguments identify it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
struct SubagentCall {
    tool: SubagentTool,
    input: Value,
}

impl SubagentCall {
    fn new(tool_name: &str, input: &Value) -> Option<Self> {
        let tool = match tool_name {
            "invoke_subagent" => SubagentTool::InvokeSubagent,
            "send_message" => SubagentTool::SendMessage,
            "manage_subagents" => SubagentTool::ManageSubagents,
            _ => return None,
        };
        let input = input.clone();
        Some(Self { tool, input })
    }

    /// The conversation that a `send_message` call messages.
    fn recipient(&self) -> Option<&str> {
        (self.tool == SubagentTool::SendMessage)
            .then(|| self.input["Recipient"].as_str())
            .flatten()
    }

    /// The Subagents that a `manage_subagents` call stops.
    fn stops(&self) -> Option<StopTarget<'_>> {
        if self.tool != SubagentTool::ManageSubagents {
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
    /// The finished call. A step with neither this nor a `prompt` is an interrupted Turn, which
    /// stops every Subagent.
    call: Option<LiveCall>,
    /// The text of a prompt or steer sent to agy. It tells which interrupts came before it.
    #[serde(default)]
    prompt: Option<String>,
    /// The Subagents that this step stopped, which Steady has been told.
    stopped: BTreeSet<NativeSessionId>,
    /// Nested Subagents extracted from [`ChildPollState::running_nested`] by this live stop. They
    /// are kept apart from `stopped` because their own parent can resume them without a parent
    /// step, and because poll-end evaluation uses this set to recover pre-poll running state.
    #[serde(default)]
    stopped_nested: BTreeSet<NativeSessionId>,
}

/// The Subagents that a live stop ended, as in [`LiveStep`].
#[derive(Debug, Default)]
struct LiveStopped {
    direct: BTreeSet<NativeSessionId>,
    nested: BTreeSet<NativeSessionId>,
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

impl LiveCall {
    /// Whether this is the live report of `call`, which ended with `status` in the transcript. The
    /// transcript can lack the result of a call that succeeded, but a failed one never succeeds
    /// there.
    fn reports(&self, call: &SubagentCall, status: ToolCallStatus) -> bool {
        self.call == *call && (self.succeeded || status != ToolCallStatus::Completed)
    }
}

impl LiveStep {
    fn is_interrupt(&self) -> bool {
        self.call.is_none() && self.prompt.is_none()
    }

    fn reports(&self, call: &SubagentCall, status: ToolCallStatus) -> bool {
        self.call
            .as_ref()
            .is_some_and(|live| live.reports(call, status))
    }

    /// Whether this step names `id` as one it stops.
    fn stops(&self, id: &NativeSessionId) -> bool {
        match &self.call {
            Some(live) => {
                live.succeeded && live.call.stops().is_some_and(|target| target.names(id))
            }
            None => self.is_interrupt(),
        }
    }

    /// Whether Steady was told at this step that `id` stopped.
    fn is_told(&self, id: &NativeSessionId) -> bool {
        self.stopped.contains(id) || self.stopped_nested.contains(id)
    }

    /// Whether this step ends a run of `id`: it stops it or one that it descends from, or Steady
    /// was told at this step that it stopped.
    fn ends(
        &self,
        id: &NativeSessionId,
        parents: &BTreeMap<NativeSessionId, NativeSessionId>,
    ) -> bool {
        self.is_told(id)
            || self.stops(id)
            || has_ancestor(id, parents, |ancestor| self.stops(ancestor))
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
            live.succeeded
                && live.started.is_none()
                && live.call.tool == SubagentTool::InvokeSubagent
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
        stopped.contains(id) || self.is_under_stopped(id, stopped)
    }

    /// Whether `id` was stopped along with one of `stopped` that it descends from.
    fn is_under_stopped(&self, id: &NativeSessionId, stopped: &BTreeSet<NativeSessionId>) -> bool {
        let parents = &self.subagent_parents;
        iter::successors(Some(id), |id| parents.get(*id))
            .take(parents.len() + 1)
            .take_while(|id| !self.resumed_nested.contains(*id))
            .skip(1)
            .any(|ancestor| stopped.contains(ancestor))
    }

    /// Stops the running Subagents that `target` names, and every one they started.
    fn stop_live_subagents(
        &mut self,
        target: &StopTarget<'_>,
        out: &mut Vec<AdapterOutput>,
    ) -> LiveStopped {
        let parents = &self.subagent_parents;
        let is_target = |id: &NativeSessionId| {
            target.names(id) || has_ancestor(id, parents, |ancestor| target.names(ancestor))
        };
        let direct: BTreeSet<NativeSessionId> = self
            .running_subagents
            .extract_if(.., |id| is_target(id))
            .collect();
        let nested: BTreeSet<NativeSessionId> = self
            .running_nested
            .extract_if(.., |id| is_target(id))
            .collect();
        self.resumed_nested.retain(|id| !is_target(id));
        self.suppress_nested_completed
            .extend(nested.iter().cloned());
        let mut killed: Vec<NativeSessionId> = direct.union(&nested).cloned().collect();
        sort_deepest_first(&mut killed, &self.subagent_parents);
        self.answered_since_told.retain(|id| !killed.contains(id));
        out.extend(killed.iter().map(stopped));
        LiveStopped { direct, nested }
    }

    /// Records that live output interrupted the Turn, which stops every Subagent.
    fn interrupt_live(&mut self, out: &mut Vec<AdapterOutput>) {
        let stopped = self.stop_live_subagents(&StopTarget::All, out);
        // Queued even if it stopped none, as it also stops those that the transcript hasn't named
        // yet.
        self.unread_live.push_back(LiveStep {
            call: None,
            prompt: None,
            stopped: stopped.direct,
            stopped_nested: stopped.nested,
        });
    }

    /// Records a call that live output finished.
    fn finish_live_call(&mut self, live: LiveCall, out: &mut Vec<AdapterOutput>) {
        let mut stopped = LiveStopped::default();
        if live.succeeded {
            if let Some(target) = live.call.stops() {
                stopped = self.stop_live_subagents(&target, out);
            }
            if let Some(id) = live.call.recipient().map(NativeSessionId::new)
                && self.started_subagents.contains(&id)
            {
                self.running_subagents.insert(id);
            }
        }
        self.unread_live.push_back(LiveStep {
            call: Some(live),
            prompt: None,
            stopped: stopped.direct,
            stopped_nested: stopped.nested,
        });
    }

    /// Whether live output has already reported every Subagent call whose result one parent
    /// `step` holds. `open_calls` are the calls from the steps before it.
    fn live_reported(
        &self,
        step: &[SessionEvent],
        open_calls: &BTreeMap<ToolCallId, SubagentCall>,
    ) -> bool {
        let number = step
            .first()
            .and_then(|event| agy_step_number(event.event.anchor.as_ref()?));
        let mut own_calls = BTreeMap::new();
        let mut unread = self.unread_live.iter();
        for event in step {
            match &event.event.kind {
                EventKind::ToolCallStarted {
                    call_id,
                    tool_name,
                    input,
                    ..
                } => {
                    if let Some(call) = SubagentCall::new(tool_name, input) {
                        own_calls.insert(call_id, call);
                    }
                }
                EventKind::ToolCallFinished {
                    call_id, status, ..
                } => {
                    // Text of this step comes after the calls of earlier steps, but before the
                    // step's own calls, which a canceled response holds together with their end.
                    let (call, is_own) = match own_calls.get(call_id) {
                        Some(call) => (call, true),
                        None => match open_calls.get(call_id) {
                            Some(call) => (call, false),
                            None => continue,
                        },
                    };
                    let is_past = number.zip(self.live_step).is_some_and(|(number, live)| {
                        if is_own {
                            number < live
                        } else {
                            number <= live
                        }
                    });
                    if !is_past && !unread.any(|live| live.reports(call, *status)) {
                        return false;
                    }
                }
                _ => {}
            }
        }
        true
    }

    fn is_nested(&self, id: &NativeSessionId) -> bool {
        self.subagent_parents
            .get(id)
            .is_some_and(|by| self.subagent_parents.contains_key(by))
    }

    /// Whether `step` is a direct `kill` naming `id` itself or a nested ancestor of `id`, which
    /// resuming a direct child of the parent cannot undo.
    fn is_unresumable_stop(&self, step: &LiveStep, id: &NativeSessionId) -> bool {
        step.call.as_ref().is_some_and(|live| {
            live.succeeded
                && matches!(
                    live.call.stops(),
                    Some(StopTarget::Ids(ids))
                        if ids.contains(&id.as_str())
                            || has_ancestor(id, &self.subagent_parents, |anc| {
                                self.is_nested(anc) && ids.contains(&anc.as_str())
                            })
                )
        })
    }

    /// Records that the parent transcript reached a run of the Subagent `id`.
    fn begin_run(&mut self, id: NativeSessionId) {
        let is_nested = self.is_nested(&id);
        // If a stop that live output already reported comes after this run, a later live stop
        // isn't for it.
        if !self
            .unread_live
            .iter()
            .any(|step| step.ends(&id, &self.subagent_parents))
        {
            // An earlier stop isn't for this run either.
            self.suppress_nested_completed.remove(&id);
            if is_nested {
                self.resumed_nested.insert(id.clone());
            }
            self.running_subagents.insert(id.clone());
        }
        self.scratch.note_resumed(&id);
        if !is_nested {
            self.scratch
                .note_ancestor_resumed(&id, &self.subagent_parents);
        }
        if is_nested || self.scratch.is_messaged_nested(&id) {
            self.scratch.record_nested_parent_message(id.clone());
        }
        self.transcript_running.insert(id);
    }

    /// Whether a `kill` of the parent named `id` or one that it descends from.
    fn is_killed_or_under(&self, id: &NativeSessionId) -> bool {
        let is_killed = |id: &NativeSessionId| self.scratch.killed_by_name.contains(id);
        is_killed(id) || has_ancestor(id, &self.subagent_parents, is_killed)
    }

    /// Applies parent stops and resumes still in [`unread_live`](Self::unread_live) to the
    /// per-poll scratch state so child transcripts never treat pre-stop messages as resumes.
    fn note_unread_live_stops(&mut self) {
        for step in &self.unread_live {
            self.scratch.note_unread_live_step(step);
        }
    }

    /// Records as started every Subagent that the parent messaged, according to live output or
    /// `parent_read`, and whose start is still unread in another Subagent's transcript. The poll
    /// reads that transcript after the parent's, but a message begins a run only of a Subagent
    /// that has started.
    ///
    /// Returns what it read of each transcript. The poll must use that instead of reading again,
    /// so that it emits every start recorded here.
    fn register_messaged_starts(
        &mut self,
        reader: &AgyReader,
        parent: &NativeSessionId,
        parent_read: &[SessionEvent],
    ) -> BTreeMap<NativeSessionId, Vec<SessionEvent>> {
        let mut own = BTreeSet::new();
        let resumed = self.unread_live.iter().filter_map(LiveStep::resumed);
        let mut messaged: BTreeSet<NativeSessionId> = resumed.map(NativeSessionId::new).collect();
        for SessionEvent { event, .. } in parent_read {
            match &event.kind {
                EventKind::SubagentStarted { subagent, .. } => {
                    own.insert(NativeSessionId::new(subagent.as_str()));
                }
                EventKind::ToolCallStarted {
                    tool_name, input, ..
                } => {
                    let call = SubagentCall::new(tool_name, input);
                    let recipient = call.as_ref().and_then(SubagentCall::recipient);
                    messaged.extend(recipient.map(NativeSessionId::new));
                }
                _ => {}
            }
        }
        messaged.retain(|id| !own.contains(id) && !self.started_subagents.contains(id));
        let mut reads = BTreeMap::new();
        if messaged.is_empty() {
            return reads;
        }
        // The poll can skip one that the parent started until it has read that start.
        let is_readable = |id: &&NativeSessionId| {
            self.subagent_parents.get(*id) != Some(parent) || self.started_subagents.contains(*id)
        };
        let known = self.active_subagents.iter().filter(is_readable);
        let mut queue: VecDeque<NativeSessionId> = known.chain(&own).cloned().collect();
        while let Some(conversation) = queue.pop_front() {
            if conversation == *parent || reads.contains_key(&conversation) {
                continue;
            }
            // The poll reads it again and handles the error.
            let after = self.subagent_cursors.get(&conversation);
            let Ok(read) = reader.read(&conversation, after) else {
                continue;
            };
            for SessionEvent { event, .. } in &read {
                if let EventKind::SubagentStarted { subagent, .. } = &event.kind {
                    let id = NativeSessionId::new(subagent.as_str());
                    self.subagent_parents
                        .insert(id.clone(), conversation.clone());
                    if messaged.contains(&id) {
                        self.started_subagents.insert(id.clone());
                        self.scratch.register_started_with_message(id.clone());
                    }
                    queue.push_back(id);
                }
            }
            reads.insert(conversation, read);
        }
        reads
    }

    /// Whether Steady was told that `id` stopped, at a step that the transcript hasn't reached.
    fn is_told_later(&self, id: &NativeSessionId) -> bool {
        self.unread_live.iter().any(|later| later.is_told(id))
    }

    /// Whether a message to `id` is waiting in [`unread_live`](Self::unread_live) ahead of the
    /// parent transcript.
    fn is_resumed_later(&self, id: &NativeSessionId) -> bool {
        self.unread_live.iter().any(|live| live.resumes(id))
    }

    /// Records an in-poll parent stop for every nested descendant of `ancestor` not in `skip`,
    /// choosing each descendant's [`DeferredStop`] via `deferred`.
    fn record_nested_descendant_stops(
        &mut self,
        ancestor: &NativeSessionId,
        skip: &BTreeSet<NativeSessionId>,
        deferred: impl Fn(&Self, &NativeSessionId) -> DeferredStop,
    ) {
        let descendants: Vec<(NativeSessionId, DeferredStop)> = self
            .subagent_parents
            .keys()
            .filter(|nested_id| {
                self.is_nested(nested_id)
                    && !skip.contains(*nested_id)
                    && has_ancestor(nested_id, &self.subagent_parents, |anc| anc == ancestor)
            })
            .map(|nested_id| (nested_id.clone(), deferred(self, nested_id)))
            .collect();
        for (nested_id, kind) in descendants {
            self.scratch
                .record_nested_parent_stop(nested_id, kind, false);
        }
    }

    /// Does what `step`, just taken from [`unread_live`](Self::unread_live), did to the runs that
    /// the transcript has reached. Adds the stops that Steady doesn't know of, or no longer shows,
    /// to `finished`.
    fn reach_live_step(
        &mut self,
        mut step: LiveStep,
        finished: &mut Vec<Event>,
    ) -> Option<LiveCall> {
        let parents = &self.subagent_parents;
        let mut ended: Vec<NativeSessionId> = self
            .transcript_running
            .extract_if(.., |id| step.ends(id, parents))
            .collect();
        sort_deepest_first(&mut ended, parents);
        let mut stopped_in_step = BTreeMap::new();
        for id in ended {
            // Steady may know of this stop, or of one that live output reported for a later run.
            let is_told = step.is_told(&id) || self.is_told_later(&id);
            // An answer emitted since then replaced what Steady was told.
            let queued_stop = self.answered_since_told.remove(&id) || !is_told;
            if queued_stop {
                step.stopped.insert(id.clone());
                finished.push(stopped_event(&id));
            }
            let deferred = if queued_stop {
                DeferredStop::ParentFinished
            } else {
                DeferredStop::ToldLive
            };
            stopped_in_step.insert(id, deferred);
        }
        for id in &step.stopped_nested {
            stopped_in_step
                .entry(id.clone())
                .or_insert(DeferredStop::ToldLive);
        }
        for id in self.subagent_parents.keys() {
            if self.is_nested(id) && step.ends(id, &self.subagent_parents) {
                let deferred = if step.is_told(id) || self.is_told_later(id) {
                    DeferredStop::ToldLive
                } else {
                    DeferredStop::Untold
                };
                stopped_in_step.entry(id.clone()).or_insert(deferred);
            }
        }
        for (id, deferred) in stopped_in_step {
            if self.is_nested(&id) || self.scratch.is_messaged_nested(&id) {
                let unresumable = self.is_unresumable_stop(&step, &id);
                self.scratch
                    .record_nested_parent_stop(id, deferred, unresumable);
            }
        }
        step.apply_to(&mut self.stopped_subagents);
        if let Some(live) = step.call.as_ref().filter(|live| live.succeeded) {
            self.scratch.note_call_stop(&live.call);
            if let Some(id) = &live.started {
                self.scratch.note_resumed(id);
                if !self.is_nested(id) {
                    self.scratch
                        .note_ancestor_resumed(id, &self.subagent_parents);
                }
            }
        }
        if step.is_interrupt() {
            self.scratch.note_stop_all();
            self.interrupted_subagents
                .extend(step.stopped.iter().cloned());
        }
        if let Some(id) = step.resumed().map(NativeSessionId::new)
            && self.started_subagents.contains(&id)
        {
            self.begin_run(id);
        }
        step.call
    }

    /// Reaches the live steps up to the one at `position`, and returns that one's call.
    fn reach_through(&mut self, position: usize, finished: &mut Vec<Event>) -> Option<LiveCall> {
        let mut call = None;
        for _ in 0..=position {
            let step = self.unread_live.pop_front()?;
            call = self.reach_live_step(step, finished);
        }
        call
    }

    /// Moves past the live report of a call that ended with `status` in the parent transcript, and
    /// returns it. There is none for a call that live output left out, or if the process ended
    /// first.
    fn pass_live_call(
        &mut self,
        call: &SubagentCall,
        status: ToolCallStatus,
        finished: &mut Vec<Event>,
    ) -> Option<LiveCall> {
        let position = self
            .unread_live
            .iter()
            .position(|live| live.reports(call, status))?;
        let live = self.reach_through(position, finished);
        self.interrupted_subagents.clear();
        live
    }

    /// Moves past the live step of a prompt that the parent transcript holds, which reaches the
    /// interrupts of the Turns before the prompt's. Returns whether any live interrupt was
    /// reached. A prompt that matches no step before the next unread call reaches none. If agy
    /// records a steer only after a later call, passing that call has already removed the steer's
    /// step, so a steer with the same text as the next Turn's prompt matches that prompt's step
    /// and reaches the interrupt too early.
    fn pass_prompt(&mut self, text: &str, finished: &mut Vec<Event>) -> bool {
        let position = self
            .unread_live
            .iter()
            .take_while(|step| step.call.is_none())
            .position(|step| step.prompt.as_deref() == Some(text));
        if let Some(position) = position {
            let reached_interrupt = self
                .unread_live
                .iter()
                .take(position)
                .any(LiveStep::is_interrupt);
            self.reach_through(position, finished);
            self.interrupted_subagents.clear();
            return reached_interrupt;
        }
        false
    }

    /// Reaches the interrupts that no unread call comes before, at the end of a read of the parent
    /// transcript. No step in it is their counterpart. The prompts before them then have nothing
    /// left to tell.
    fn reach_interrupts(&mut self, finished: &mut Vec<Event>) {
        while let Some(position) = self
            .unread_live
            .iter()
            .position(|step| step.prompt.is_none())
            && self.unread_live[position].is_interrupt()
        {
            self.reach_through(position, finished);
        }
    }

    /// Records that a transcript shows a new stop of `id`, which also ends the runs that a message
    /// from the session's own agent began below it.
    fn end_resumed_under(&mut self, id: &NativeSessionId) {
        let parents = &self.subagent_parents;
        let ended = self
            .resumed_nested
            .extract_if(.., |nested| has_ancestor(nested, parents, |by| by == id));
        // One that had finished before that message is not in `running_nested` yet.
        self.running_nested
            .extend(ended.filter(|nested| self.transcript_running.contains(nested)));
    }

    /// Records nested Subagents that a transcript shows to be stopped. One that the parent
    /// messaged counts as its own too, so no later stop is for it either.
    fn drop_stopped_nested(&mut self, nested: &[NativeSessionId]) {
        for id in nested {
            self.running_subagents.remove(id);
            self.transcript_running.remove(id);
            self.resumed_nested.remove(id);
        }
        self.suppress_nested_completed
            .extend(nested.iter().cloned());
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
            self.child_poll.started_subagents.insert(subagent.clone());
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
        for subagent in subagents {
            self.child_poll.active_subagents.insert(subagent.clone());
            self.child_poll.started_subagents.insert(subagent);
        }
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
                self.child_poll.started_subagents.insert(child.clone());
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

    /// Whether there are Subagents to poll, or live output started one that only the parent
    /// transcript names.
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
    /// The same goes while the transcript holds a Subagent call without its result, as the
    /// Subagents can already act on it. The next poll then reads everything.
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
        next.scratch.seed_pre_poll_running(
            &next.running_nested,
            &next.transcript_running,
            &next.unread_live,
        );
        let mut queue: VecDeque<NativeSessionId> = VecDeque::new();
        let mut visited: BTreeSet<NativeSessionId> = BTreeSet::new();
        queue.push_back(parent.clone());
        visited.insert(parent.clone());
        let mut events = Vec::new();
        // `SubagentFinished` events are emitted after all child conversations' transcript events
        // so the mapper sees a child's real AssistantMessage before finishing it, and reversed
        // across BFS order so nested subagents finish before their parents. If one poll reads that
        // the parent resumed a nested Subagent after a stop, and that Subagent's new answer to the
        // one that started it, the answer is therefore emitted before the older stop.
        let mut deferred_finished: Vec<Vec<Event>> = Vec::new();
        let mut has_parent_finished = false;
        // Subagents stopped by now, whose newly discovered unpolled descendants must immediately
        // emit `SubagentFinished(Stopped)` and whose pre-kill `send_message` steps must not
        // resurrect killed descendants. Filled once the parent transcript, which can resume one, is
        // read.
        let mut stopped_in_poll: BTreeSet<NativeSessionId> = BTreeSet::new();
        // Those whose stop the parent transcript told of in this poll, unless it also resumed them
        // after. What their own parents' transcripts say about the same run must not report it
        // again.
        let mut stopped_by_parent: BTreeSet<NativeSessionId> = BTreeSet::new();
        // Those whose stop another Subagent's transcript told of in this poll.
        let mut stopped_by_child: BTreeSet<NativeSessionId> = BTreeSet::new();
        let mut killed_descendants: Vec<NativeSessionId> = Vec::new();
        let mut first_error: Option<ReaderError> = None;
        let mut is_start_pending = false;
        let mut early_reads = BTreeMap::new();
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
            // Its start must be emitted before anything it did.
            if is_start_pending
                && next.subagent_parents.get(&conversation) == Some(&parent)
                && !next.started_subagents.contains(&conversation)
            {
                continue;
            }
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
                let mut open_calls = BTreeMap::new();
                match reader.read(&parent, next.parent_cursor.as_ref()) {
                    Ok(read) => {
                        early_reads = next.register_messaged_starts(reader, &parent, &read);
                        let steps: Vec<&[SessionEvent]> = read
                            .chunk_by(|a, b| a.event.anchor == b.event.anchor)
                            .collect();
                        let mut reached_live_interrupt = false;
                        for (step_idx, &step) in steps.iter().enumerate() {
                            if !live_ended && !next.live_reported(step, &open_calls) {
                                return Ok(Vec::new());
                            }
                            let mut live_call = None;
                            let mut step_is_tool_stop = false;
                            let mut step_matched_live_stop = false;
                            let mut step_has_prompt = false;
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
                                            open_calls.insert(call_id.clone(), call);
                                        }
                                    }
                                    EventKind::ToolCallFinished {
                                        call_id, status, ..
                                    } => {
                                        if let Some(call) = open_calls.remove(call_id) {
                                            live_call = next.pass_live_call(
                                                &call,
                                                *status,
                                                &mut parent_finished,
                                            );
                                            if call.stops().is_some() {
                                                step_is_tool_stop = true;
                                                step_matched_live_stop = live_call.is_some();
                                            }
                                            if live_call.is_none()
                                                && *status == ToolCallStatus::Completed
                                            {
                                                next.scratch.note_call_stop(&call);
                                                if let Some(recipient) = call.recipient() {
                                                    let id = NativeSessionId::new(recipient);
                                                    next.stopped_subagents.remove(&id);
                                                    if next.started_subagents.contains(&id) {
                                                        next.begin_run(id);
                                                    }
                                                }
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
                                        let live = live_call.take();
                                        let is_known = match &live {
                                            Some(live) => live.started.is_some(),
                                            None => next.started_subagents.contains(&id),
                                        };
                                        if is_known {
                                            if live.is_some() {
                                                next.begin_run(id);
                                            }
                                            continue;
                                        }
                                        let mut event = event.clone();
                                        if let EventKind::SubagentStarted { call_id, .. } =
                                            &mut event.kind
                                        {
                                            *call_id = live.map(|live| live.call_id);
                                        }
                                        next.claim_parent_anchor(&mut event);
                                        events.push(event);
                                        next.started_subagents.insert(id.clone());
                                        next.begin_run(id);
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
                                        let resumed_later = next.is_resumed_later(&id);
                                        if *outcome == SubagentOutcome::Stopped {
                                            let stopped_later = next
                                                .unread_live
                                                .iter()
                                                .any(|live| live.stopped.contains(&id));
                                            next.stopped_subagents.insert(id.clone());
                                            next.interrupted_subagents.remove(&id);
                                            next.end_resumed_under(&id);
                                            let mut recorded = BTreeSet::new();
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
                                                next.drop_stopped_nested(&nested);
                                                // This poll still has to emit the start and the
                                                // earlier answers of some, and then their stop.
                                                let (mut unread, read): (Vec<_>, Vec<_>) =
                                                    nested.into_iter().partition(|id| {
                                                        next.scratch.is_started_with_message(id)
                                                    });
                                                sort_deepest_first(
                                                    &mut unread,
                                                    &next.subagent_parents,
                                                );
                                                for nested_id in &unread {
                                                    next.scratch.record_nested_parent_stop(
                                                        nested_id.clone(),
                                                        DeferredStop::ParentFinished,
                                                        false,
                                                    );
                                                }
                                                for nested_id in &read {
                                                    next.scratch.record_nested_parent_stop(
                                                        nested_id.clone(),
                                                        DeferredStop::KilledDescendants,
                                                        false,
                                                    );
                                                }
                                                recorded
                                                    .extend(unread.iter().chain(&read).cloned());
                                                next.record_nested_descendant_stops(
                                                    &id,
                                                    &recorded,
                                                    |state, nested_id| {
                                                        if state.is_told_later(nested_id) {
                                                            DeferredStop::ToldLive
                                                        } else {
                                                            DeferredStop::Untold
                                                        }
                                                    },
                                                );
                                                parent_finished
                                                    .extend(unread.iter().map(stopped_event));
                                                killed_descendants.extend(read);
                                                next.transcript_running.remove(&id);
                                                parent_finished.push(stopped_event(&id));
                                            } else {
                                                // Decouple epoch-boundary recording from Stopped
                                                // emission when no matching live stop was reached
                                                // or is about to be reached for this step.
                                                let has_matching_live_stop = if step_is_tool_stop {
                                                    step_matched_live_stop
                                                } else if reached_live_interrupt {
                                                    true
                                                } else {
                                                    let has_pending_interrupt = next
                                                        .unread_live
                                                        .iter()
                                                        .take_while(|live| live.call.is_none())
                                                        .any(LiveStep::is_interrupt);
                                                    let interrupt_has_prompt = next
                                                        .unread_live
                                                        .iter()
                                                        .take_while(|live| live.call.is_none())
                                                        .skip_while(|live| !live.is_interrupt())
                                                        .any(|live| live.prompt.is_some());
                                                    let has_later_parent_calls =
                                                        steps[step_idx + 1..].iter().any(|later| {
                                                            later.iter().any(
                                                                |SessionEvent { event, .. }| {
                                                                    matches!(
                                                                        event.kind,
                                                                        EventKind::ToolCallFinished {
                                                                            ..
                                                                        } | EventKind::SubagentStarted {
                                                                            ..
                                                                        }
                                                                    )
                                                                },
                                                            )
                                                        });
                                                    has_pending_interrupt
                                                        && (interrupt_has_prompt
                                                            || !has_later_parent_calls)
                                                };
                                                if !has_matching_live_stop {
                                                    next.record_nested_descendant_stops(
                                                        &id,
                                                        &recorded,
                                                        |_, _| DeferredStop::EpochOnly,
                                                    );
                                                }
                                            }
                                            continue;
                                        }
                                        // A report from after a stop must not replace it, but
                                        // one from before a stop that Steady was told of does.
                                        if next.stopped_subagents.contains(&id)
                                            && !next.interrupted_subagents.contains(&id)
                                        {
                                            continue;
                                        }
                                        if next.is_told_later(&id) {
                                            next.answered_since_told.insert(id.clone());
                                        }
                                        next.transcript_running.remove(&id);
                                        if !resumed_later {
                                            next.running_subagents.remove(&id);
                                        }
                                        let mut event = event.clone();
                                        next.claim_parent_anchor(&mut event);
                                        parent_finished.push(event);
                                    }
                                    EventKind::UserMessage { content, .. } => {
                                        step_has_prompt = true;
                                        let blocks =
                                            content.iter().filter_map(|block| match block {
                                                ContentBlock::Text { text } => Some(text.as_str()),
                                                _ => None,
                                            });
                                        reached_live_interrupt = next.pass_prompt(
                                            &prompt_text(blocks),
                                            &mut parent_finished,
                                        );
                                    }
                                    _ => {}
                                }
                            }
                            if !step_has_prompt {
                                reached_live_interrupt = false;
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
                if !live_ended && !open_calls.is_empty() {
                    return Ok(Vec::new());
                }
                if live_ended && let Some(last) = next.unread_live.len().checked_sub(1) {
                    // No transcript step is left to wait for.
                    next.reach_through(last, &mut parent_finished);
                }
                next.reach_interrupts(&mut parent_finished);
                next.note_unread_live_stops();
                // Their unpolled descendants were stopped with them.
                stopped_in_poll.extend(next.suppress_nested_completed.iter().cloned());
                stopped_in_poll.extend(next.stopped_live());
                stopped_by_parent.extend(parent_finished.iter().filter_map(stopped_subagent));
                stopped_by_parent.retain(|id| !next.transcript_running.contains(id));
                if !parent_finished.is_empty() {
                    has_parent_finished = true;
                    deferred_finished.push(parent_finished);
                }
                is_start_pending = self
                    .pending_calls
                    .values()
                    .any(|pending| pending.call.tool == SubagentTool::InvokeSubagent)
                    || next.unread_live.iter().any(LiveStep::is_unnamed_start);
                continue;
            }
            next.active_subagents.insert(conversation.clone());
            let after = next.subagent_cursors.get(&conversation);
            let read = early_reads
                .remove(&conversation)
                .map_or_else(|| reader.read(&conversation, after), Ok);
            let read = match read {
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
            let mut restore_suppressed = Vec::new();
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
                    } => {
                        let call = SubagentCall::new(tool_name, input);
                        if let Some(recipient) = call.as_ref().and_then(SubagentCall::recipient) {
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
                        {
                            let is_sender_stopped =
                                next.is_stopped_or_under(&sender, &stopped_in_poll);
                            let is_pre_stop = is_sender_stopped
                                || next.is_killed_or_under(&recipient)
                                || next.scratch.is_unresumed_after_stop_all(&sender);
                            next.scratch
                                .record_nested_child_op(&recipient, ChildOp::Message);
                            if !is_sender_stopped {
                                let was_suppressed =
                                    next.suppress_nested_completed.remove(&recipient);
                                if was_suppressed && is_pre_stop {
                                    // The poll can still read pre-stop answers from this
                                    // transcript, then restore suppression so later polls still
                                    // see the stop.
                                    restore_suppressed.push(recipient.clone());
                                }
                            }
                            if !is_pre_stop {
                                // A stop still in `unread_live` applies again once it is reached.
                                next.stopped_subagents.remove(&recipient);
                                stopped_in_poll.remove(&recipient);
                                stopped_by_parent.remove(&recipient);
                                stopped_by_child.remove(&recipient);
                                next.scratch.note_resumed(&recipient);
                                next.running_nested.insert(recipient);
                            }
                        }
                    }
                    EventKind::SubagentStarted { subagent, .. } => {
                        let id = NativeSessionId::new(subagent.as_str());
                        next.register_child(id.clone(), &conversation, &mut visited, &mut queue);
                        next.suppress_nested_completed.remove(&id);
                        next.scratch.record_nested_child_op(&id, ChildOp::Start);
                        // The parent can only have stopped it after this.
                        if !stopped_by_parent.contains(&id) {
                            stopped_in_poll.remove(&id);
                        }
                        next.scratch.note_started_by_child(&conversation, &id);
                        next.started_subagents.insert(id.clone());
                        next.running_nested.insert(id);
                    }
                    EventKind::SubagentFinished {
                        subagent, outcome, ..
                    } => {
                        let id = NativeSessionId::new(subagent.as_str());
                        next.register_child(id.clone(), &conversation, &mut visited, &mut queue);
                        next.running_nested.remove(&id);
                        // For those in it, the count tells at the end of the poll.
                        if !next.scratch.is_messaged_nested(&id) {
                            next.transcript_running.remove(&id);
                        }
                        if next.suppress_nested_completed.contains(&id) {
                            continue;
                        }
                        if *outcome == SubagentOutcome::Stopped {
                            next.end_resumed_under(&id);
                            next.drop_stopped_nested(std::slice::from_ref(&id));
                            stopped_in_poll.insert(id.clone());
                            stopped_by_child.insert(id.clone());
                            // For messaged nested Subagents, defer parent-stop deduplication until
                            // poll-end evaluation decides whether any parent `Stopped` is retained.
                            if stopped_by_parent.contains(&id)
                                && !next.scratch.is_messaged_nested(&id)
                            {
                                continue;
                            }
                        } else if next.scratch.is_messaged_nested(&id) {
                            next.scratch.record_nested_child_op(&id, ChildOp::Answer);
                        } else if !next.is_resumed_later(&id) {
                            next.running_subagents.remove(&id);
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
            next.suppress_nested_completed.extend(restore_suppressed);
            if !child_finished.is_empty() {
                deferred_finished.push(child_finished);
            }
        }
        // What the children did can come after parent steps that this poll hasn't seen.
        if !live_ended && parent_end() != end_before {
            return Ok(Vec::new());
        }
        let scratch = std::mem::take(&mut next.scratch);
        let mut under_stopped = Vec::new();
        let mut untold_stops = Vec::new();
        for (id, history) in scratch.messaged_nested_runs {
            let mut outcome = history.evaluate(scratch.started_with_message.contains(&id));
            if outcome.emit_untold_stop && !stopped_by_child.contains(&id) {
                if let Some(keep) = outcome
                    .keep_parent_finished
                    .iter_mut()
                    .rev()
                    .find(|keep| !**keep)
                {
                    *keep = true;
                } else if !outcome.keep_parent_finished.iter().any(|&keep| keep) {
                    untold_stops.push(id.clone());
                }
            }
            if has_parent_finished && !outcome.keep_parent_finished.is_empty() {
                let mut keep = outcome.keep_parent_finished.into_iter();
                deferred_finished[0].retain(|event| {
                    if stopped_subagent(event).as_ref() != Some(&id) {
                        return true;
                    }
                    keep.next().unwrap_or(true)
                });
            }
            if !outcome.keep_killed_descendants.is_empty() {
                let mut keep = outcome.keep_killed_descendants.into_iter();
                killed_descendants.retain(|killed| {
                    if *killed != id {
                        return true;
                    }
                    keep.next().unwrap_or(true)
                });
            }
            if stopped_by_parent.contains(&id) {
                let parent_kept_stop = (has_parent_finished
                    && deferred_finished[0]
                        .iter()
                        .any(|event| stopped_subagent(event).as_ref() == Some(&id)))
                    || killed_descendants.contains(&id);
                if parent_kept_stop {
                    let child_start = usize::from(has_parent_finished);
                    for finished in &mut deferred_finished[child_start..] {
                        finished.retain(|event| stopped_subagent(event).as_ref() != Some(&id));
                    }
                } else {
                    stopped_by_parent.remove(&id);
                }
            }
            if outcome.is_over {
                if !next.is_resumed_later(&id) {
                    next.running_subagents.remove(&id);
                }
                next.transcript_running.remove(&id);
            } else if !stopped_by_child.contains(&id) {
                next.transcript_running.insert(id.clone());
                if next.is_under_stopped(&id, &stopped_by_child) {
                    under_stopped.push(id);
                }
            }
        }
        if !untold_stops.is_empty() {
            sort_deepest_first(&mut untold_stops, &next.subagent_parents);
            if has_parent_finished {
                for id in untold_stops {
                    let parents = &next.subagent_parents;
                    let position = deferred_finished[0]
                        .iter()
                        .position(|event| {
                            stopped_subagent(event).is_some_and(|stopped| {
                                has_ancestor(&id, parents, |by| *by == stopped)
                            })
                        })
                        .unwrap_or(deferred_finished[0].len());
                    deferred_finished[0].insert(position, stopped_event(&id));
                }
            } else {
                deferred_finished.insert(0, untold_stops.iter().map(stopped_event).collect());
            }
        }
        for id in &under_stopped {
            next.running_nested.remove(id);
        }
        next.drop_stopped_nested(&under_stopped);
        sort_deepest_first(&mut under_stopped, &next.subagent_parents);
        for id in under_stopped {
            // After its own answers, which are in a deeper transcript than the stop above it.
            let stop = deferred_finished.iter_mut().rev().find_map(|finished| {
                let parents = &next.subagent_parents;
                let position = finished.iter().position(|event| {
                    stopped_subagent(event)
                        .is_some_and(|stopped| has_ancestor(&id, parents, |by| *by == stopped))
                })?;
                Some((finished, position))
            });
            match stop {
                Some((finished, position)) => finished.insert(position, stopped_event(&id)),
                None => deferred_finished.insert(0, vec![stopped_event(&id)]),
            }
        }
        let told: Vec<NativeSessionId> = next
            .running_nested
            .extract_if(.., |id| stopped_by_parent.contains(id))
            .collect();
        next.suppress_nested_completed.extend(told);
        if !stopped_in_poll.is_empty() {
            let mut more_descendants: Vec<NativeSessionId> =
                next.running_nested.iter().cloned().collect();
            more_descendants.retain(|id| next.is_under_stopped(id, &stopped_in_poll));
            next.running_nested
                .retain(|id| !more_descendants.contains(id));
            next.drop_stopped_nested(&more_descendants);
            killed_descendants.extend(more_descendants);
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
        if let AdapterOutput::WriteBytes(write) = &output
            && let Some(text) = sent_prompt(&write.bytes)
        {
            self.child_poll.unread_live.push_back(LiveStep {
                call: None,
                prompt: Some(text),
                stopped: BTreeSet::new(),
                stopped_nested: BTreeSet::new(),
            });
        }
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
        self.child_poll.started_subagents.insert(id.clone());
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
    if pending.call.tool != SubagentTool::InvokeSubagent {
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

/// The text of the prompt that `bytes` send to agy, if they send one.
fn sent_prompt(bytes: &[u8]) -> Option<String> {
    let message: Value = serde_json::from_slice(bytes).ok()?;
    if message["method"] != "session/prompt" {
        return None;
    }
    let blocks = message["params"]["prompt"].as_array()?;
    let blocks = blocks.iter().filter_map(|block| block["text"].as_str());
    Some(prompt_text(blocks))
}

/// A prompt's text blocks as one, to compare what was sent with what the transcript holds.
fn prompt_text<'a>(blocks: impl Iterator<Item = &'a str>) -> String {
    blocks.collect::<Vec<_>>().join("\n").trim().to_owned()
}

fn stopped_event(subagent: &NativeSessionId) -> Event {
    Event::new(EventKind::SubagentFinished {
        subagent: SubagentScope::new(subagent.as_str()),
        outcome: SubagentOutcome::Stopped,
        result: None,
    })
}

/// The Subagent that `event` reports as stopped.
fn stopped_subagent(event: &Event) -> Option<NativeSessionId> {
    match &event.kind {
        EventKind::SubagentFinished {
            subagent,
            outcome: SubagentOutcome::Stopped,
            ..
        } => Some(NativeSessionId::new(subagent.as_str())),
        _ => None,
    }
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

    fn sign_in_launch_spec(
        &self,
        request: &SignInLaunchRequest,
    ) -> Result<LaunchSpec, LaunchError> {
        launch::sign_in(request)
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

#[cfg(test)]
mod tests {
    use super::{ChildOp, DeferredStop, NestedRunHistory, ParentStop};

    #[test]
    fn evaluate_separates_killed_descendants_and_parent_finished_stops() {
        // Stop 0 legitimately stopped an unanswered initial run (KilledDescendants);
        // Stop 1 fired after epoch 1's child + parent runs both answered (ParentFinished).
        let mut history = NestedRunHistory::new(true);
        history.push_recorded_stop(ParentStop {
            deferred: DeferredStop::KilledDescendants,
            unresumable: false,
            ancestor_resumed_after: true,
        });
        history.record_parent_message();
        history.push_recorded_stop(ParentStop {
            deferred: DeferredStop::ParentFinished,
            unresumable: false,
            ancestor_resumed_after: true,
        });
        for op in [
            ChildOp::Message,
            ChildOp::Answer,
            ChildOp::Answer,
            ChildOp::Message,
            ChildOp::Answer,
        ] {
            history.record_child_op(op);
        }

        let eval = history.evaluate(false);
        assert!(eval.is_over);
        assert_eq!(eval.keep_killed_descendants, vec![true]);
        assert_eq!(eval.keep_parent_finished, vec![false]);
        assert!(!eval.emit_untold_stop);
    }

    #[test]
    fn evaluate_rejects_answers_before_child_message_within_an_epoch() {
        // Two answers before a child message with only one parent message cannot fit in one epoch
        // (prefix feasibility fails on the second Answer), so the trailing Message stays active.
        let mut history = NestedRunHistory::new(false);
        history.record_parent_message();
        for op in [ChildOp::Answer, ChildOp::Answer, ChildOp::Message] {
            history.record_child_op(op);
        }

        let eval = history.evaluate(false);
        assert!(!eval.is_over);
    }

    #[test]
    fn evaluate_handles_multiple_stops_with_no_resume_between_first_two() {
        // Stop 0 has no ancestor resume between it and Stop 1, while Stop 1 does; epoch 1 stays
        // empty (`c_0 == c_1`) and epoch 2 receives the post-Stop-1 child resume + answer.
        let mut history = NestedRunHistory::new(false);
        history.record_parent_message();
        history.push_recorded_stop(ParentStop {
            deferred: DeferredStop::ParentFinished,
            unresumable: false,
            ancestor_resumed_after: false,
        });
        history.push_recorded_stop(ParentStop {
            deferred: DeferredStop::ParentFinished,
            unresumable: false,
            ancestor_resumed_after: true,
        });
        history.record_parent_message();
        for op in [ChildOp::Message, ChildOp::Answer, ChildOp::Answer] {
            history.record_child_op(op);
        }

        let eval = history.evaluate(false);
        assert!(eval.is_over);
        assert_eq!(eval.keep_parent_finished, vec![true, false]);
        assert!(!eval.emit_untold_stop);
    }

    #[test]
    fn evaluate_flags_untold_stop_when_no_single_placement_makes_all_stops_idle() {
        // Optimal cut ([Start, Answer, Answer] | [Message] | []) makes Stop 0 idle while leaving
        // Stop 1 (Untold) unanswered; optimal cut ([Start, Answer, Answer, Message] | [] | [])
        // makes Stop 1 idle while leaving Stop 0 unanswered. No single optimal placement makes
        // both stops idle, so `emit_untold_stop` must be true.
        let mut history = NestedRunHistory::new(false);
        history.record_parent_message();
        history.push_recorded_stop(ParentStop {
            deferred: DeferredStop::ParentFinished,
            unresumable: false,
            ancestor_resumed_after: true,
        });
        history.push_recorded_stop(ParentStop {
            deferred: DeferredStop::Untold,
            unresumable: false,
            ancestor_resumed_after: false,
        });
        for op in [
            ChildOp::Start,
            ChildOp::Answer,
            ChildOp::Answer,
            ChildOp::Message,
        ] {
            history.record_child_op(op);
        }

        let eval = history.evaluate(true);
        assert!(eval.is_over);
        assert_eq!(eval.keep_parent_finished, vec![false]);
        assert!(eval.emit_untold_stop);
    }

    #[test]
    fn evaluate_ignores_told_live_and_epoch_only_stops_for_untold_stop_emission() {
        // Epoch 0 is already told live (or EpochOnly), while Epoch 1 is idle at Untold Stop 1.
        for deferred in [DeferredStop::ToldLive, DeferredStop::EpochOnly] {
            let mut history = NestedRunHistory::new(false);
            history.record_parent_message();
            history.push_recorded_stop(ParentStop {
                deferred,
                unresumable: false,
                ancestor_resumed_after: true,
            });
            history.push_recorded_stop(ParentStop {
                deferred: DeferredStop::Untold,
                unresumable: false,
                ancestor_resumed_after: false,
            });
            for op in [ChildOp::Message, ChildOp::Answer] {
                history.record_child_op(op);
            }

            let eval = history.evaluate(false);
            assert!(eval.is_over, "{deferred:?}");
            assert!(!eval.emit_untold_stop, "{deferred:?}");
        }
    }
}
