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

use super::AdapterRead;
use super::AgyReader;
use super::events;
use super::launch;
use crate::acp::AcpAdapter;
use crate::adapter::{Adapter, AdapterOutput, ClockTick, OutputStream, StateBlob, StateError};
use crate::capabilities::{AccessLevel, Capabilities, HarnessVersion, TestedVersionRange};
use crate::command::{Attachment, Command, CommandId, ContentBlock};
use crate::event::{
    Anchor, AnchorKind, Event, EventKind, NativeSessionId, NoticeLevel, SubagentOutcome,
    SubagentScope, ToolCallId, ToolCallStatus, TurnOutcome,
};
use crate::launch::{
    HeadlessLaunchRequest, HeadlessSession, LaunchError, LaunchSpec, McpServerSpec,
    OneShotLaunchRequest, OutputError, ProbeKind, ProbeLaunchRequest, ProbeReport,
    SignInLaunchRequest,
};
use crate::reader::{FlagReason, ReaderError, SessionEvent};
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
    /// Nested subagents already stopped by a parent `manage_subagents` kill, an interrupted
    /// Turn, or a child's `manage_subagents` kill. Kept until their parent resumes or restarts
    /// them, or the session's own agent resumes them, so their unpolled descendants and duplicate
    /// stop reports stay suppressed.
    #[serde(default, rename = "suppress_nested_completed")]
    stopped_nested: BTreeSet<NativeSessionId>,
    /// Nested Subagents explicitly stopped by their own starter's transcript (`manage_subagents`
    /// kill/kill_all or a stop notice there), where line order proves any later `Completed` report
    /// in that same transcript came after the stop.
    #[serde(default)]
    stopped_by_starter: BTreeSet<NativeSessionId>,
    /// Pre-stop run accounting for stopped nested Subagents (those in
    /// [`stopped_nested`](Self::stopped_nested)), tracking how many runs remain unanswered so an
    /// earlier run's answer never replaces a later run's `Stopped`.
    #[serde(default)]
    stopped_nested_runs: BTreeMap<NativeSessionId, StoppedNestedRun>,
    /// Nested Subagents that a stop (kill of an ancestor, `kill_all`, Turn interrupt, or
    /// transcript stop) has cut off as far as the transcripts have been read, even if already
    /// idle. Until their own parent messages or restarts them, `send_message` from the session's
    /// own agent reports success in `agy` without starting them.
    #[serde(default)]
    cut_off_nested: BTreeSet<NativeSessionId>,
    /// Nested Subagents newly cut off by an interrupt that
    /// [`reach_interrupts`](Self::reach_interrupts) popped before the parent transcript reached
    /// the interrupt's stop notice or next prompt. A left-out `send_message` read from the parent
    /// transcript until then is from before the interrupt.
    #[serde(default)]
    interrupted_nested: BTreeSet<NativeSessionId>,
    /// Live Turn interrupts that [`reach_interrupts`](Self::reach_interrupts) already popped from
    /// [`unread_live`](Self::unread_live) before the parent transcript reached them, each paired
    /// with the prompt texts popped ahead of it. Kept so their later transcript stop events settle
    /// only [`interrupted_nested`](Self::interrupted_nested) rather than re-cutting off
    /// post-interrupt Subagents, without letting an earlier Turn's transcript-only interrupt
    /// consume a later Turn's popped interrupt.
    #[serde(default)]
    popped_interrupts: VecDeque<PoppedInterrupt>,
    /// Whether [`handle_transcript_interrupt`](Self::handle_transcript_interrupt) has already
    /// consumed a live Turn interrupt (from [`popped_interrupts`](Self::popped_interrupts)
    /// or by popping an unread live interrupt) and the parent transcript has not yet crossed the
    /// post-interrupt boundary (`pass_prompt` or `pass_live_call`). Keeps suppressing descendant
    /// re-cut-off on trailing `SubagentFinished(_, Stopped)` and duplicate
    /// `TurnFinished(Interrupted)` events from the same interrupted Turn (e.g. a `CANCELED`
    /// record followed by `USER_INPUT` + `STOPPED_NOTICE`).
    #[serde(default)]
    popped_interrupt_awaiting_boundary: bool,
    /// Nested Subagents whose own starter already cleared their cut-off state in a child
    /// transcript while no ancestor was running or completed in the parent transcript during that
    /// poll (a left-out ancestor resume, or a lagged child transcript), or while a `send_message`
    /// to an ancestor was in flight in `pending_calls`, even if an ancestor was running. Keeps
    /// `cut_off_nested` intact until the ancestor resume finishes live, is reached in the parent
    /// transcript, or is superseded by a direct nested send or subsequent stop with no outstanding
    /// ancestor resume, while allowing new post-clear live sends to proceed.
    #[serde(default)]
    pending_cleared_cut_off_nested: BTreeSet<NativeSessionId>,
    /// For each clear in
    /// [`pending_cleared_cut_off_nested`](Self::pending_cleared_cut_off_nested) that was read
    /// while [`unread_live`](Self::unread_live) held prompts, how many of those prompts the parent
    /// transcript hasn't passed yet. The run that such a clear is for can belong to the Turn of
    /// one of them, so an interrupt ahead of that prompt doesn't end it. An entry at 0 stays until
    /// the transcript moves on from the last of them, as its stop notice can come in a later poll.
    #[serde(default)]
    pending_clear_unread_prompts: BTreeMap<NativeSessionId, usize>,
    /// In-flight ancestor `send_message` calls (keyed by their `ToolCallId` in `pending_calls`)
    /// that already cleared nested cut-off entries in a child transcript before finishing live,
    /// so only those specific calls transfer the entries onto their `LiveStep` when they finish.
    #[serde(default)]
    in_flight_cleared_cut_off: BTreeMap<ToolCallId, BTreeSet<NativeSessionId>>,
    /// Nested Subagents killed by a child transcript (without a later live stop in `unread_live`
    /// and without emitting `Stopped` during that poll) while still awaiting a left-out ancestor
    /// resume in [`pending_cleared_cut_off_nested`](Self::pending_cleared_cut_off_nested). Keeps
    /// `is_cut_off_live` returning `true` for post-kill sends and settles any pre-kill run once
    /// the left-out ancestor resume and pre-kill sends flush.
    #[serde(default)]
    pending_clear_child_killed: BTreeSet<NativeSessionId>,
    /// Nested Subagents currently in [`cut_off_nested`](Self::cut_off_nested) that have not yet
    /// seen a parent-transcript resume of any ancestor since being cut off, so a starter clear
    /// read while the ancestor is idle still defers until the left-out ancestor resume flushes.
    #[serde(default)]
    cut_off_awaiting_ancestor_resume: BTreeSet<NativeSessionId>,
    /// Nested Subagents that the session's own agent messaged, and that no stop has ended since.
    /// Kept until a stop ends them so transcript-only ancestor or starter kills can end their
    /// parent-messaged run.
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
    /// [`interrupted_subagents`](Self::interrupted_subagents) and
    /// [`stopped_by_interrupt_record`](Self::stopped_by_interrupt_record).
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
    /// transcript has only after that answer, or nested Subagents tracked under an unread live
    /// stop that Steady has not been told stopped yet.
    #[serde(default)]
    answered_since_told: BTreeSet<NativeSessionId>,
    /// Subagents that an interrupt stopped, until the parent transcript reaches a prompt or call
    /// that live output reported after it. No step says when the interrupt stopped them, and a
    /// stopped Subagent sends nothing, so an answer read until then is from before the stop.
    #[serde(default)]
    interrupted_subagents: BTreeSet<NativeSessionId>,
    /// Direct Subagents that a record of an interrupt in the parent transcript stopped, until it
    /// reaches a prompt, a stop notice or a post-interrupt boundary. Agy can write an answer from
    /// before the interrupt after its `CANCELED` record, so such an answer isn't stale. Unlike
    /// [`interrupted_subagents`](Self::interrupted_subagents), it says nothing about what live
    /// output told.
    #[serde(default)]
    stopped_by_interrupt_record: BTreeSet<NativeSessionId>,
    /// Open `send_message` tool calls seen in child transcripts whose result step has not been
    /// polled yet, keyed by the reader's globally unique `call_id` -> `(sender, recipient)`.
    #[serde(default)]
    child_transcript_send_calls: BTreeMap<ToolCallId, (NativeSessionId, NativeSessionId)>,
    /// Open `manage_subagents` stop calls seen in child transcripts whose result step has not been
    /// polled yet, keyed by the reader's globally unique `call_id` -> `(sender, call)`.
    #[serde(default)]
    child_transcript_stop_calls: BTreeMap<ToolCallId, (NativeSessionId, SubagentCall)>,
    /// Started Subagents that a stop reached while Stead saw them as idle, or cut-off nested
    /// Subagents whose completion is read after the stop that already covers them (so Steady was
    /// not told `Stopped`), until they are started/resumed again or an unread pre-stop report from
    /// one of their own Subagents wakes them and emits `Stopped` once.
    #[serde(default)]
    stopped_while_idle: BTreeSet<NativeSessionId>,
    /// Unawaited `SubagentFinished(Completed)` answers read from the parent transcript for direct
    /// Subagents while they were not in `transcript_running`. Persisted across polls even before
    /// any stop arrives so each unit cancels one subsequent unread wake from that Subagent's own
    /// children, and cleared on post-stop resumes.
    #[serde(default)]
    unawaited_direct_answers: BTreeMap<NativeSessionId, usize>,
    /// Unawaited `SubagentFinished(Completed)` answers read from a child transcript for nested
    /// Subagents while neither `running_nested` nor `transcript_running` awaited them. Persisted
    /// across polls even before any stop arrives, consumed by a subsequent wake or unread parent
    /// `send_message`, folded into `stopped_nested_runs` on stop, and cleared on post-stop clears.
    #[serde(default)]
    unawaited_nested_answers: BTreeMap<NativeSessionId, usize>,
    /// Child Subagents that were already cut off or stopped before their starter was resumed for
    /// a newer Turn and have not been started or resumed since. Lagged `Completed` reports from
    /// these children predate their starter's newer Turn and must not wake or stop their starter.
    #[serde(default)]
    stale_for_starter_wake: BTreeSet<NativeSessionId>,
    /// Subagents woken by one of their own Subagents' reports (or resumed from the root session
    /// without a `send_message` in their starter's transcript), so their next new `sender=system`
    /// idle report bypasses `Mapper::completed_by_message` deduplication.
    #[serde(default)]
    woken_for_idle_report: BTreeSet<NativeSessionId>,
    /// Whether the most recently read parent `UserMessage` already handled an interrupt (either
    /// via a same-poll stop notice/interrupt event or by crossing a live/popped interrupt in
    /// `pass_prompt`), persisted across polls so a trailing `STOPPED_NOTICE` arriving in a later
    /// poll skips already-handled prompts without dropping split-poll transcript-only interrupts.
    #[serde(default)]
    last_prompt_handled_interrupt: bool,
    /// Causal root-delivery watermark state for ordering late-read transcript-only interrupts
    /// against post-interrupt child and nested Subagent work. Flattened to preserve wire
    /// `StateBlob` field layout.
    #[serde(flatten)]
    watermarks: WatermarkState,
    /// Single-poll scratch state, cleared before committing `self.child_poll = next`.
    #[serde(skip)]
    scratch: PollScratch,
}

/// Non-zero causal root-delivery watermark (`required parent_sent_messages[top]`) on one
/// starter-to-child delivery (`0` for `invoke_subagent`, `1..` for `send_message`s).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
struct DeliveryWatermark {
    delivery: usize,
    required_sends: usize,
}

/// Unresolved causal dependency on `ancestor` having received its `delivery`-th `send_message`
/// from its own starter before that starter's transcript was read that far.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct StarterDep {
    ancestor: NativeSessionId,
    delivery: usize,
    /// Delivery index on the dependent child itself (`0` for start, `1..` for starter
    /// `send_message`, `None` when `ancestor == id` is the child's own incoming send) so
    /// [`ChildPollState::resolve_unresolved_deps`] can backfill `delivery_watermarks[id]`.
    #[serde(default)]
    child_delivery: Option<usize>,
}

/// A nested `SubagentFinished(Completed)` step anchor held in an earlier poll while awaiting
/// `Parent` to settle a possible pre-interrupt run, paired with its causal watermark once known.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct HeldAnswer {
    anchor: Anchor,
    watermark: Option<usize>,
}

/// Causal root-delivery watermark state for ordering late-read transcript-only interrupts against
/// post-interrupt child and nested Subagent work.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct WatermarkState {
    /// Number of succeeded `send_message` calls from the root session to each direct Subagent
    /// already read in the parent transcript.
    #[serde(default)]
    parent_sent_messages: BTreeMap<NativeSessionId, usize>,
    /// Non-zero causal root-delivery watermarks recorded on starter-to-child deliveries, keyed by
    /// child conversation.
    #[serde(default)]
    delivery_watermarks: BTreeMap<NativeSessionId, Vec<DeliveryWatermark>>,
    /// Causal watermark (`required parent_sent_messages[top]`) at which a nested Subagent was
    /// started, kept while `parent_sent_messages[top] < watermark` so a late-read transcript-only
    /// interrupt neither stops nor cuts it off.
    #[serde(default)]
    start_watermarks: BTreeMap<NativeSessionId, usize>,
    /// Causal watermark (`required parent_sent_messages[top]`) of a nested Subagent's latest
    /// starter start or `send_message`, kept while `parent_sent_messages[top] < watermark` so a
    /// late-read transcript-only interrupt neither stops its post-interrupt run nor leaves it cut
    /// off once `Parent` reaches `watermark`.
    #[serde(default)]
    clear_watermarks: BTreeMap<NativeSessionId, usize>,
    /// All pending causal root-send clear watermarks (`> parent_sent_messages[top]`) recorded for
    /// each nested Subagent, so advancing `Parent` through an earlier epoch still clears cut-off
    /// even after a later epoch raised `clear_watermarks[id]`.
    #[serde(default)]
    clear_watermark_epochs: BTreeMap<NativeSessionId, BTreeSet<usize>>,
    /// For a nested Subagent that already had an active run before a newer post-watermark
    /// `send_message` from its starter (`clear_watermarks[id] > parent_sent_messages[top]`), the
    /// watermark of that earlier run so an intervening transcript-only interrupt still reports it
    /// `Stopped` once.
    #[serde(default)]
    pre_run_watermarks: BTreeMap<NativeSessionId, usize>,
    /// For a direct Subagent that was idle before `parent_sent_messages[child]` reached `w` and
    /// was woken by an answer from a post-watermark child, records `w` so an earlier
    /// transcript-only interrupt at `sends < w` does not falsely emit `Stopped`.
    #[serde(default)]
    direct_wake_watermarks: BTreeMap<NativeSessionId, usize>,
    /// Nested `SubagentFinished(Completed)` answers held in an earlier poll while awaiting
    /// `Parent` to settle a possible pre-interrupt run, so a subsequent same-poll
    /// `Message(Parent, id)` at or after the held answer's watermark is not cleared when the
    /// held answer is released.
    #[serde(default)]
    held_answers_before_parent_send: BTreeMap<NativeSessionId, HeldAnswer>,
    /// Number of succeeded `send_message` calls from each nested Subagent's starter to that
    /// Subagent already read from the starter's transcript.
    #[serde(default)]
    starter_sent_messages: BTreeMap<NativeSessionId, usize>,
    /// Unresolved causal start dependency for a nested Subagent started after an ancestor
    /// received a `send_message` from its starter before that starter's transcript was read that
    /// far.
    #[serde(default)]
    unresolved_start_deps: BTreeMap<NativeSessionId, StarterDep>,
    /// Unresolved causal clear dependency for a nested Subagent started or messaged after an
    /// ancestor received a `send_message` from its starter before that starter's transcript was
    /// read that far.
    #[serde(default)]
    unresolved_clear_deps: BTreeMap<NativeSessionId, StarterDep>,
    /// Root-send watermarks (`parent_sent_messages[top]`) at which a parent-level stop
    /// (`Interrupt`, `KillAll(Parent)`, or `Kill(Parent, top)`) ended direct Subagent `top` and
    /// its descendants. Used when walking `top` or a descendant transcript to separate pre-stop
    /// work (`w <= s`) from post-stop work (`w > s`) even after `Parent` resumes `top`.
    #[serde(default)]
    stop_watermarks: BTreeMap<NativeSessionId, BTreeSet<usize>>,
    /// Causal root-send watermark at which a starter transcript started or messaged a nested
    /// Subagent that is still in `running_nested`. Only entries with `w <= s` are finalized when
    /// the starter crosses confirmed stop watermark `s`.
    #[serde(default)]
    running_nested_watermarks: BTreeMap<NativeSessionId, usize>,
}

/// Tracks incoming starter-to-child message counts while stepping through a child transcript's
/// anchor-grouped steps.
struct StarterReceiptTracker {
    starter: Option<NativeSessionId>,
    received: usize,
}

impl StarterReceiptTracker {
    fn new(starter: Option<NativeSessionId>, notes: &events::AdapterNotes) -> Self {
        let received = starter
            .as_ref()
            .and_then(|s| notes.prior_received_messages.get(s))
            .copied()
            .unwrap_or(0);
        Self { starter, received }
    }

    /// Advances `received` if `step`'s anchor is a new incoming message from `starter`, returning
    /// whether `received` increased.
    fn advance(&mut self, step: &[SessionEvent], notes: &events::AdapterNotes) -> bool {
        if let Some(anchor) = step.first().and_then(|se| se.event.anchor.as_ref())
            && let Some(sender) = notes.incoming_message_senders.get(anchor)
            && self.starter.as_ref() == Some(sender)
        {
            self.received += 1;
            return true;
        }
        false
    }

    fn starter_sends_needed(&self) -> usize {
        self.received.saturating_sub(1)
    }
}

/// Per-poll scratch state kept on [`ChildPollState`] during [`AgyAdapter::poll`] and cleared in
/// one place before committing.
#[derive(Debug, Clone, Default)]
struct PollScratch {
    /// The Subagents that the parent messaged and whose start the same poll reads, from another
    /// Subagent's transcript.
    messaged_with_start: BTreeMap<NativeSessionId, RunCount>,
    /// The Subagents that a `kill` of the parent named and that it hasn't messaged since, as far
    /// as the current poll has read. Agy lets no message resume those, so a message to one, or to
    /// one that it started, is from before the kill.
    killed_by_name: BTreeSet<NativeSessionId>,
    /// Subagents started or resumed after the latest whole-session stop (`kill_all` or an
    /// interrupted Turn) in this poll, when such a stop occurred.
    resumed_after_stop_all: Option<BTreeSet<NativeSessionId>>,
    /// Subagents whose start `register_messaged_starts` registered ahead of the child transcript
    /// walk, until that walk processes their `SubagentStarted` event.
    unread_child_starts: BTreeSet<NativeSessionId>,
    /// Remaining `send_message` calls per recipient still ahead in the parent transcript slice
    /// being walked in this poll.
    pending_parent_sends: BTreeMap<NativeSessionId, usize>,
    /// Remaining `UserMessage` prompt texts still ahead in the parent transcript slice being
    /// walked in this poll.
    pending_parent_prompts: BTreeMap<String, usize>,
    /// Recipients of in-flight `send_message` calls currently in `AgyAdapter::pending_calls` at
    /// the start of this poll, mapped to their live `ToolCallId`s.
    in_flight_sends: BTreeMap<NativeSessionId, Vec<ToolCallId>>,
    /// Direct Subagents whose `transcript_running` run completed in the parent transcript during
    /// this poll.
    completed_in_poll: BTreeSet<NativeSessionId>,
    /// Subagents that emitted `SubagentFinished(Completed)` during this poll (in `parent` or a
    /// child transcript).
    answered_in_poll: BTreeSet<NativeSessionId>,
    /// Count of unawaited stopped answers read in this poll per Subagent, allowing an
    /// accompanying same-poll wake from that Subagent's own child to reconcile the pre-stop run
    /// balance (or unawaited-answer debt) instead of returning early on `answered_in_poll`.
    unawaited_stopped_answers: BTreeMap<NativeSessionId, usize>,
    /// Count of parent-resumed (`transcript_running`, not `running_nested`) nested answers read in
    /// a child transcript during this poll before any stop reached the Subagent. Net balance is 0,
    /// but if a same-poll child-transcript stop hits the now-idle Subagent, this carries bypass
    /// credit into `unawaited_stopped_answers` so a same-poll wake from the Subagent's own child
    /// still bumps `0 -> 1` and emits `Stopped`.
    parent_run_nested_answers: BTreeMap<NativeSessionId, usize>,
    /// Per-nested-Subagent run accounting around its starter's last `SubagentFinished(Completed)`
    /// in `parent` during this poll.
    starter_answer_runs: BTreeMap<NativeSessionId, StarterAnswerRuns>,
    /// Subagents woken or parent-resumed during this poll pass, used to re-read transcripts whose
    /// earlier pass suppressed a new `sender=system` idle report via `completed_by_message`.
    woken_in_poll: BTreeSet<NativeSessionId>,
    /// Nested Subagents for which `Parent` began a run (`begin_run`) during this poll at or after
    /// the causal watermark of a held answer.
    parent_resumed_after_held_watermark: BTreeSet<NativeSessionId>,
    /// Nested Subagents whose `clear_watermarks` entry was inserted or raised ahead of this poll's
    /// walk of their starter's transcript (by the `register_messaged_starts` pre-scan, or by
    /// `resolve_unresolved_deps` for a message that only its recipient has shown), mapped to the
    /// prior-poll `clear_watermarks` value (`0` if absent).
    prescanned_clear_watermarks: BTreeMap<NativeSessionId, usize>,
    /// Whether the current [`AgyAdapter::poll`] call is `finish_child_work` (`live_ended == true`).
    live_ended: bool,
    /// Nested Subagents whose pre-interrupt run was stopped by a late-read transcript-only
    /// interrupt while their post-interrupt run stayed alive, kept separate from
    /// `killed_descendants` so a same-poll post-interrupt answer under a later `kill_all` never
    /// cancels this earlier interrupt's `Stopped`.
    pre_interrupt_stopped: Vec<NativeSessionId>,
}

/// A live Turn interrupt popped from [`ChildPollState::unread_live`] by
/// [`ChildPollState::reach_interrupts`] before the parent transcript reached it, paired with the
/// prompt texts popped ahead of it.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
struct PoppedInterrupt {
    /// Prompt texts popped ahead of this interrupt, in order.
    /// [`ChildPollState::handle_transcript_interrupt`] may consume this popped interrupt once the
    /// parent transcript has passed them, or once the rest of the read holds none of them and the
    /// interrupt's own step has a later live prompt.
    #[serde(default)]
    preceding_prompts: VecDeque<String>,
    /// Nested Subagents whose cut-off was re-applied by this interrupt after they had been
    /// deferred in [`ChildPollState::pending_cleared_cut_off_nested`], so an earlier left-out
    /// ancestor resume can still apply its clear ahead of this interrupt.
    #[serde(default)]
    re_cut_off_pending_clear: BTreeSet<NativeSessionId>,
    /// Nested Subagents whose [`ChildPollState::clear_watermarks`] protection was overridden by
    /// this live interrupt, so reaching their earlier ancestor send still keeps them cut off.
    #[serde(default)]
    re_cut_off_watermark: BTreeSet<NativeSessionId>,
    /// Whether live output had already advanced `live_step` before this interrupt arrived (so a
    /// left-out parent call may still be unread ahead of this popped interrupt).
    #[serde(default)]
    had_live_step: bool,
    /// Nested Subagents stopped live by this interrupt, so consuming this popped interrupt at
    /// `Parent`'s transcript position stamps their `StoppedNestedRun::stop_watermark`.
    #[serde(default)]
    stopped_nested: BTreeSet<NativeSessionId>,
}

impl PollScratch {
    fn note_stop_all(&mut self) {
        self.resumed_after_stop_all = Some(BTreeSet::new());
    }

    /// Records the Subagents that a successful `call` of the parent stops.
    fn note_parent_stop(&mut self, call: &SubagentCall) {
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

    fn note_unread_live_step(
        &mut self,
        step: &LiveStep,
        parents: &BTreeMap<NativeSessionId, NativeSessionId>,
        cut_off: &BTreeSet<NativeSessionId>,
    ) {
        if let Some(live) = step.call.as_ref().filter(|live| live.succeeded) {
            self.note_parent_stop(&live.call);
            if let Some(id) = &live.started {
                self.note_resumed(id);
            }
            if let Some(id) = step.resumed().map(NativeSessionId::new)
                && !is_cut_off_recipient(&id, parents, cut_off)
            {
                self.note_resumed(&id);
            }
        } else if step.is_interrupt() {
            self.note_stop_all();
        }
        for id in &step.cleared_cut_off_nested {
            self.note_resumed(id);
        }
    }

    fn is_unresumed_after_stop_all(&self, id: &NativeSessionId) -> bool {
        self.resumed_after_stop_all
            .as_ref()
            .is_some_and(|resumed| !resumed.contains(id))
    }

    fn note_unawaited_stopped_answer(&mut self, id: &NativeSessionId) {
        self.add_unawaited_stopped_answers(id, 1);
    }

    fn add_unawaited_stopped_answers(&mut self, id: &NativeSessionId, count: usize) {
        if count > 0 {
            *self
                .unawaited_stopped_answers
                .entry(id.clone())
                .or_default() += count;
        }
    }

    fn take_unawaited_stopped_answer(&mut self, id: &NativeSessionId) -> bool {
        take_count(&mut self.unawaited_stopped_answers, id)
    }

    fn note_parent_run_nested_answer(&mut self, id: &NativeSessionId) {
        *self
            .parent_run_nested_answers
            .entry(id.clone())
            .or_default() += 1;
    }

    fn take_parent_run_nested_answers(&mut self, id: &NativeSessionId) -> usize {
        self.parent_run_nested_answers.remove(id).unwrap_or(0)
    }
}

/// How many runs of a Subagent one poll reads of, and how many answers. The parent's messages to it
/// are in another transcript than its answers, with only times in whole seconds to order them by,
/// so counting tells whether the last run has ended.
#[derive(Debug, Clone, Default)]
struct RunCount {
    begun: usize,
    answered: usize,
    /// Whether the transcript that holds the answers has a start or message after the last one. A
    /// further message there begins no other run.
    is_awaited: bool,
    /// `Parent`'s `parent_sent_messages[top]` watermark for each `begin_from_parent` run in this
    /// poll, so crossing a confirmed stop watermark settles only pre-stop parent runs.
    parent_begun_watermarks: Vec<usize>,
    /// Causal root-send watermark of the awaited start or message, when known.
    awaited_watermark: Option<usize>,
}

impl RunCount {
    /// Counts a message from the parent, whose order with the answers is unknown.
    fn begin_from_parent(&mut self, watermark: usize) {
        self.begun += 1;
        self.parent_begun_watermarks.push(watermark);
    }

    /// Counts a start or message in the transcript that holds the answers.
    fn begin_in_order(&mut self, watermark: Option<usize>) {
        if !self.is_awaited {
            self.begun += 1;
        }
        self.is_awaited = true;
        self.awaited_watermark = watermark;
    }

    /// Counts a message there that came after a stop, which ended every run before it.
    fn begin_after_stop(&mut self) {
        self.begun = self.answered + 1;
        self.is_awaited = true;
        self.parent_begun_watermarks.clear();
    }

    /// Whether this `RunCount` still has at least one unanswered run belonging to epoch
    /// `<= max_crossed_stop`.
    fn has_unanswered_through_stop(&self, max_crossed_stop: usize) -> bool {
        let later_parent_runs = self
            .parent_begun_watermarks
            .iter()
            .filter(|&&w| w > max_crossed_stop)
            .count();
        self.begun.saturating_sub(later_parent_runs) > self.answered
    }

    /// Settles all open runs in this `RunCount` belonging to epoch `<= max_crossed_stop`.
    fn settle_through_stop(&mut self, max_crossed_stop: usize) {
        self.parent_begun_watermarks
            .retain(|&w| w > max_crossed_stop);
        self.is_awaited = false;
        self.answered = self.answered.max(
            self.begun
                .saturating_sub(self.parent_begun_watermarks.len()),
        );
    }

    fn answer(&mut self) {
        self.answered += 1;
        self.is_awaited = false;
    }

    fn is_over(&self) -> bool {
        self.answered >= self.begun
    }
}

/// Tracks runs of a nested Subagent around its starter's last `SubagentFinished(Completed)` in
/// `parent` during one poll, so a same-poll report from the nested Subagent wakes its starter
/// only when it could only have come from a root `send_message` strictly after that answer.
#[derive(Debug, Clone, Default)]
struct StarterAnswerRuns {
    /// Runs that could have finished before the starter's last answer in `parent`.
    before_answer: usize,
    /// Root `send_message` calls in `parent` strictly after the starter's last answer.
    after_answer: usize,
    /// Whether the starter's transcript currently awaits a report from this Subagent, so a
    /// further `send_message` from the starter begins no additional run.
    is_awaited: bool,
}

impl StarterAnswerRuns {
    fn new(was_running: bool) -> Self {
        Self {
            before_answer: usize::from(was_running),
            after_answer: 0,
            is_awaited: was_running,
        }
    }

    fn begin_from_parent(&mut self, starter_answered: bool) {
        if starter_answered {
            self.after_answer += 1;
        } else {
            self.before_answer += 1;
        }
    }

    fn starter_answered(&mut self) {
        self.before_answer += self.after_answer;
        self.after_answer = 0;
    }

    fn begin_in_starter(&mut self) {
        if !self.is_awaited {
            self.before_answer += 1;
            self.is_awaited = true;
        }
    }

    /// Consumes one report from the nested Subagent, returning whether it could only have come
    /// from a root `send_message` strictly after the starter's last answer in `parent`.
    fn answer(&mut self) -> bool {
        self.is_awaited = false;
        if self.before_answer > 0 {
            self.before_answer -= 1;
            false
        } else if self.after_answer > 0 {
            self.after_answer -= 1;
            true
        } else {
            false
        }
    }
}

/// Flags describing a nested Subagent's completion when waking its starter.
#[derive(Debug, Clone, Copy)]
struct AnswerWake {
    child_was_stopped: bool,
    child_is_post_clear: bool,
    child_is_stale: bool,
    from_idle_starter_send: bool,
    proven_after_starter_answer: bool,
    child_watermark: usize,
    /// Resolved causal watermark of the woken starter (`None` if an incoming starter send is still
    /// unresolved).
    starter_watermark: Option<usize>,
}

/// Flags describing a transcript-only stop of a direct Subagent.
#[derive(Debug, Clone, Copy)]
struct DirectStop {
    resumed_later: bool,
    record_while_idle: bool,
    already_told: bool,
    preserve_woken_for_idle_report: bool,
}

/// A `SubagentFinished` event queued in `deferred_finished` for end-of-poll emission.
struct DeferredEvent {
    event: Event,
    /// Whether this `Stopped` event finalized an earlier causal stop epoch and must not be pruned
    /// by a later epoch's `Completed` answer.
    finalized: bool,
    /// `Parent`'s causal `parent_sent_messages` watermark at the moment this `Stopped` event was
    /// emitted during `Parent`'s transcript pass (`None` for non-`Parent` or finalized events).
    stop_watermark: Option<usize>,
}

impl DeferredEvent {
    fn new(event: Event) -> Self {
        Self {
            event,
            finalized: false,
            stop_watermark: None,
        }
    }

    fn at_watermark(event: Event, stop_watermark: Option<usize>) -> Self {
        Self {
            event,
            finalized: false,
            stop_watermark,
        }
    }

    fn finalized(event: Event) -> Self {
        Self {
            event,
            finalized: true,
            stop_watermark: None,
        }
    }
}

/// Context passed to [`ChildPollState::note_child_start_cut_off`] for a `SubagentStarted` read
/// from a child transcript.
struct ChildStartCutOff<'a> {
    stopped_in_poll: &'a BTreeSet<NativeSessionId>,
    stopped_by_child: &'a BTreeSet<NativeSessionId>,
    behind_stop_watermark: Option<usize>,
    behind_popped_interrupt: bool,
    starter_sends_needed: usize,
    current_watermark: usize,
    unread_stops_at_or_after: &'a [usize],
}

/// Mutable poll buffers passed to [`ChildPollState::cross_stop_watermark_for_children`].
struct StopCrossingOut<'a> {
    child_finished: &'a mut Vec<DeferredEvent>,
    deferred_finished: &'a mut [Vec<DeferredEvent>],
    killed_descendants: &'a mut Vec<NativeSessionId>,
    killed_descendant_watermarks: &'a mut BTreeMap<NativeSessionId, usize>,
    stopped_by_parent: &'a mut BTreeSet<NativeSessionId>,
    stopped_in_poll: &'a mut BTreeSet<NativeSessionId>,
}

/// Pre-stop run accounting persisted across polls for a nested Subagent stopped by an ancestor.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
struct StoppedNestedRun {
    /// Net pre-stop runs begun minus answers read (`begun - answered`). May go negative if an
    /// answer from the starter's transcript is read before the parent transcript reaches the
    /// `send_message` that began its run.
    balance: i64,
    /// Whether the starter's transcript currently awaits an answer from this Subagent.
    is_awaited: bool,
    /// Whether the starter's transcript executed a pre-stop `send_message` for this Subagent
    /// while the starter was already in `stopped_while_idle` (lagged from before the starter's
    /// own completion, or from a later post-interrupt Turn whose ancestor resume is still unread
    /// in `parent`). An answer to that run must not trigger `stopped_while_idle` on the starter.
    #[serde(default)]
    from_idle_starter_send: bool,
    /// Whether this entry tracks runs after a `cleared_cut_off_nested` boundary that is still
    /// ahead in `unread_live`, so reaching that clear step must preserve this entry instead of
    /// wiping it as stale pre-clear Turn state.
    #[serde(default)]
    post_clear: bool,
    /// Confirmed `Parent`-transcript `parent_sent_messages[top]` watermark of the stop that
    /// produced this entry, when known. Prevents an earlier stop watermark crossing from
    /// disturbing a later epoch's entry, and distinguishes an earlier epoch's idle stop from
    /// the current epoch's stop when a starter sends a pre-stop message.
    #[serde(default)]
    stop_watermark: Option<usize>,
    /// Causal root-send watermark of the starter `send_message` that began this run, when known.
    /// Tells a run of an earlier epoch from one that a later pre-stop `send_message` begins while
    /// the stop between them has not been reached (`stop_watermark` is still `None`).
    #[serde(default)]
    run_watermark: Option<usize>,
}

impl StoppedNestedRun {
    fn running_in_starter() -> Self {
        Self {
            balance: 1,
            is_awaited: true,
            from_idle_starter_send: false,
            post_clear: false,
            stop_watermark: None,
            run_watermark: None,
        }
    }

    fn running_from_parent() -> Self {
        Self {
            balance: 1,
            is_awaited: false,
            from_idle_starter_send: false,
            post_clear: false,
            stop_watermark: None,
            run_watermark: None,
        }
    }

    fn idle() -> Self {
        Self {
            balance: 0,
            is_awaited: false,
            from_idle_starter_send: false,
            post_clear: false,
            stop_watermark: None,
            run_watermark: None,
        }
    }

    fn idle_post_clear() -> Self {
        Self {
            post_clear: true,
            ..Self::idle()
        }
    }

    fn from_run_count(count: &RunCount) -> Self {
        Self {
            balance: count.begun as i64 - count.answered as i64,
            is_awaited: count.is_awaited,
            from_idle_starter_send: false,
            post_clear: false,
            stop_watermark: None,
            run_watermark: None,
        }
    }

    fn begin_from_parent(&mut self) {
        self.balance += 1;
    }

    fn begin_in_starter(&mut self) {
        if !self.is_awaited {
            self.balance += 1;
            self.is_awaited = true;
        }
    }

    /// Accounts for a wake of this nested Subagent from one of its own Subagents' answers.
    /// No-op when the starter is already awaiting a positive-balance run (so a report arriving
    /// during an already-running starter run does not double-count), while still incrementing
    /// when `balance <= 0` so an unread wake accounts for an already-read starter answer even if
    /// a subsequent starter `send_message` already set `is_awaited = true`.
    fn begin_from_wake(&mut self) {
        if !self.is_awaited || self.balance <= 0 {
            self.balance += 1;
            if self.balance > 0 {
                self.is_awaited = true;
            }
        }
    }

    fn answer(&mut self) {
        self.balance -= 1;
        self.is_awaited = false;
        self.from_idle_starter_send = false;
    }

    /// Applies a starter-transcript stop, returning whether an unanswered run was still active.
    /// Keeps any negative balance (answers already read ahead of an unread parent `send_message`).
    fn stop_by_starter(&mut self) -> bool {
        let has_unanswered = self.balance > 0;
        if self.is_awaited {
            self.balance -= 1;
            self.is_awaited = false;
        }
        self.balance = self.balance.min(0);
        self.from_idle_starter_send = false;
        has_unanswered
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
    /// Those that Steady was told of too, but only as nested ones. They are kept apart because
    /// their own parent can resume them, which no step here says.
    #[serde(default)]
    stopped_nested: BTreeSet<NativeSessionId>,
    /// Nested Subagents already started when this live stop happened (or discovered as pre-stop
    /// before this step is reached, or cut off by a child-transcript kill at this frontier), even
    /// if already idle. Preserved in chronological order rather than erased on later resumes.
    #[serde(default)]
    cut_off_nested: BTreeSet<NativeSessionId>,
    /// Nested Subagents whose cut-off state was cleared by their own starter's transcript at or
    /// after this step while an earlier stop remained in [`ChildPollState::unread_live`].
    #[serde(default)]
    cleared_cut_off_nested: BTreeSet<NativeSessionId>,
    /// Nested Subagents whose cut-off was re-applied by this stop after they had been deferred in
    /// [`ChildPollState::pending_cleared_cut_off_nested`], decoupling `is_cut_off_live` from
    /// earlier left-out ancestor resumes.
    #[serde(default)]
    re_cut_off_pending_clear: BTreeSet<NativeSessionId>,
    /// Nested Subagents whose [`ChildPollState::clear_watermarks`] protection was overridden by
    /// this live stop.
    #[serde(default)]
    re_cut_off_watermark: BTreeSet<NativeSessionId>,
    /// Whether this step was already present in [`ChildPollState::unread_live`] at the end of a
    /// committed poll with no read errors, so later starter resumes know they happened after this
    /// step rather than before an earlier stop.
    #[serde(default)]
    seen_by_poll: bool,
    /// For a live Turn interrupt, whether live output had already advanced `live_step` when the
    /// interrupt arrived.
    #[serde(default)]
    had_live_step: bool,
}

/// The Subagents that a live stop ended, as in [`LiveStep`].
#[derive(Debug, Default)]
struct LiveStopped {
    direct: BTreeSet<NativeSessionId>,
    nested: BTreeSet<NativeSessionId>,
    cut_off: BTreeSet<NativeSessionId>,
    re_cut_off: BTreeSet<NativeSessionId>,
    re_cut_off_watermark: BTreeSet<NativeSessionId>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct LiveCall {
    call_id: ToolCallId,
    call: SubagentCall,
    succeeded: bool,
    /// The Subagent it started, if live output named it. agy 1.5.31 and 1.6.4 don't, so that the
    /// start is emitted when the transcript names it.
    started: Option<NativeSessionId>,
    /// Whether this live `send_message` had its live run already ended (and reported if running)
    /// by a child-transcript kill before the parent transcript flushed this step, so reaching it
    /// must not start a run again.
    #[serde(default)]
    settled_by_child: bool,
    /// Whether a committed poll observed this live `send_message` while its nested recipient was
    /// still cut off at this point in [`ChildPollState::unread_live`] (with every started ancestor
    /// below the root read without error), so a later starter resume attached to an earlier
    /// ancestor-resume step must not resurrect it.
    #[serde(default)]
    ignored_cut_off: bool,
}

impl LiveCall {
    /// Whether this is the live report of `call`, which ended with `status` in the transcript. The
    /// transcript can lack the result of a call that succeeded, but a failed one never succeeds
    /// there.
    fn reports(&self, call: &SubagentCall, status: ToolCallStatus) -> bool {
        self.call == *call && (self.succeeded || status != ToolCallStatus::Completed)
    }

    /// Whether this call is an active live `send_message` (succeeded, and neither ended by a
    /// child-transcript kill nor observed as cut off at a prior poll frontier).
    fn is_active_send(&self) -> bool {
        self.succeeded && !self.settled_by_child && !self.ignored_cut_off
    }
}

impl LiveStep {
    fn is_interrupt(&self) -> bool {
        self.call.is_none() && self.prompt.is_none()
    }

    /// Whether this step is a live stop (a Turn interrupt or a successful `manage_subagents`
    /// `kill`/`kill_all` call).
    fn is_stop(&self) -> bool {
        self.is_interrupt()
            || self
                .call
                .as_ref()
                .is_some_and(|live| live.succeeded && live.call.stops().is_some())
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

    /// The Subagent that this step messaged, excluding calls whose live run was already ended by a
    /// child-transcript kill or already observed as cut off in a prior poll before the parent
    /// transcript reached this step.
    fn resumed(&self) -> Option<&str> {
        let live = self.call.as_ref().filter(|live| live.is_active_send())?;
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

    /// Applies this step's `cleared_cut_off_nested` and `cut_off_nested` updates to `cut_off`.
    fn apply_cut_off(&self, cut_off: &mut BTreeSet<NativeSessionId>) {
        for id in &self.cleared_cut_off_nested {
            cut_off.remove(id);
        }
        cut_off.extend(self.cut_off_nested.iter().cloned());
    }

    /// Changes which Subagents are stopped the way this step does.
    fn apply_to(
        &self,
        stopped: &mut BTreeSet<NativeSessionId>,
        cut_off: &mut BTreeSet<NativeSessionId>,
        parents: &BTreeMap<NativeSessionId, NativeSessionId>,
    ) {
        stopped.extend(self.stopped.iter().cloned());
        self.apply_cut_off(cut_off);
        if let Some(id) = self.resumed().map(NativeSessionId::new)
            && !is_cut_off_recipient(&id, parents, cut_off)
        {
            stopped.remove(&id);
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
            .take_while(|id| {
                !self.resumed_nested.contains(*id) && !self.is_protected_by_clear_watermark(id)
            })
            .skip(1)
            .any(|ancestor| stopped.contains(ancestor))
    }

    /// Number of succeeded `send_message` calls from `Parent` to `id`'s top-level ancestor (or
    /// `id` itself when `id` is a direct Subagent) already read in `Parent`'s transcript.
    fn parent_sends_for(&self, id: &NativeSessionId) -> usize {
        let top = top_level_ancestor(id, &self.subagent_parents).unwrap_or(id);
        self.watermarks
            .parent_sent_messages
            .get(top)
            .copied()
            .unwrap_or(0)
    }

    /// Whether `watermark` is strictly ahead of the `send_message` calls `Parent`'s transcript
    /// has read for `id`'s top-level ancestor.
    fn is_ahead_of_parent(&self, id: &NativeSessionId, watermark: usize) -> bool {
        watermark > 0 && self.parent_sends_for(id) < watermark
    }

    /// Latest known causal watermark recorded for `id` (`clear_watermarks` falling back to
    /// `start_watermarks`, or `0`).
    fn current_watermark_for(&self, id: &NativeSessionId) -> usize {
        self.watermarks
            .clear_watermarks
            .get(id)
            .or_else(|| self.watermarks.start_watermarks.get(id))
            .copied()
            .unwrap_or(0)
    }

    /// Whether `id`'s top-level ancestor is still awaiting its initial `invoke_subagent` start in
    /// `unread_live`, so `id` was necessarily started after `Parent`'s current transcript step.
    fn is_top_started_in_unread_live(&self, id: &NativeSessionId) -> bool {
        let Some(top) = top_level_ancestor(id, &self.subagent_parents) else {
            return false;
        };
        self.unread_live
            .iter()
            .any(|step| step.call.as_ref().and_then(|live| live.started.as_ref()) == Some(top))
    }

    /// Whether `id` was started strictly after `Parent`'s currently read `send_message` calls to
    /// its top-level ancestor (or under a direct child whose live start is still unread in
    /// `Parent`).
    fn started_after_parent_sends(&self, id: &NativeSessionId) -> bool {
        self.watermarks
            .start_watermarks
            .get(id)
            .is_some_and(|&w| self.is_ahead_of_parent(id, w))
            || self.is_top_started_in_unread_live(id)
    }

    /// Whether `id` was started or resumed by its starter strictly after `Parent`'s currently read
    /// `send_message` calls to its top-level ancestor.
    fn cleared_after_parent_sends(&self, id: &NativeSessionId) -> bool {
        self.watermarks
            .clear_watermarks
            .get(id)
            .is_some_and(|&w| self.is_ahead_of_parent(id, w))
    }

    /// Whether what is tracked for `id` is already from after a start or message that is strictly
    /// ahead of `Parent`'s currently read `send_message` count: an earlier poll walked its starter's
    /// transcript past it (rather than this poll only pre-scanning it), or the tracked run in
    /// `running_nested` began there.
    fn cleared_after_parent_sends_from_prior_poll(&self, id: &NativeSessionId) -> bool {
        let cur_w = self
            .watermarks
            .clear_watermarks
            .get(id)
            .copied()
            .unwrap_or(0);
        let prior_w = match self.scratch.prescanned_clear_watermarks.get(id) {
            Some(&prev) => prev.min(cur_w),
            None => cur_w,
        };
        if prior_w > 0 && self.is_ahead_of_parent(id, prior_w) {
            return true;
        }
        // The run that is tracked for `id` can already be one from after that message.
        cur_w > 0
            && self.running_nested.contains(id)
            && self
                .watermarks
                .running_nested_watermarks
                .get(id)
                .is_some_and(|&w| self.is_ahead_of_parent(id, w))
    }

    /// Whether `id`'s clear at root-send epoch `epoch` came from this poll's
    /// `register_messaged_starts` pre-scan rather than a prior poll.
    fn is_prescanned_clear_epoch(&self, id: &NativeSessionId, epoch: usize) -> bool {
        self.scratch
            .prescanned_clear_watermarks
            .get(id)
            .is_some_and(|&prev| epoch > prev)
    }

    /// Whether `id` has an active pre-interrupt run whose watermark is at or before `Parent`'s
    /// currently read `send_message` calls to its top-level ancestor.
    fn has_pre_interrupt_run(&self, id: &NativeSessionId) -> bool {
        self.watermarks
            .pre_run_watermarks
            .get(id)
            .is_some_and(|&pre_w| !self.is_ahead_of_parent(id, pre_w))
    }

    /// Whether a subsequent live stop or popped live interrupt has overridden `id`'s
    /// `clear_watermarks` entry.
    fn is_watermark_re_cut_off(&self, id: &NativeSessionId) -> bool {
        self.popped_interrupts
            .iter()
            .any(|popped| popped.re_cut_off_watermark.contains(id))
            || self
                .unread_live
                .iter()
                .any(|step| step.re_cut_off_watermark.contains(id))
    }

    /// Whether `id`'s starter resume/start watermark currently protects `id` from a pre-watermark
    /// stop of its top-level ancestor.
    fn is_protected_by_clear_watermark(&self, id: &NativeSessionId) -> bool {
        self.cleared_after_parent_sends(id) && !self.is_watermark_re_cut_off(id)
    }

    /// Current causal root-delivery watermark of `conversation` after `received_from_starter`
    /// incoming messages from its starter (`0` for the initial task, `1..` for `send_message`s).
    fn conversation_watermark(
        &self,
        conversation: &NativeSessionId,
        root: &NativeSessionId,
        received_from_starter: usize,
    ) -> usize {
        if self.subagent_parents.get(conversation) == Some(root) {
            received_from_starter.saturating_sub(1)
        } else {
            self.watermarks
                .delivery_watermarks
                .get(conversation)
                .map_or(0, |entries| {
                    entries
                        .iter()
                        .filter(|entry| {
                            entry.delivery == 0 || entry.delivery < received_from_starter
                        })
                        .map(|entry| entry.required_sends)
                        .max()
                        .unwrap_or(0)
                })
        }
    }

    /// Records a causal watermark on delivery `delivery` (`0` = start, `1..` = `send_message`s)
    /// from `child`'s starter to `child`. Kept across `advance_parent_sends` so nested
    /// transcripts continue to know their exact root-send epoch when crossing `stop_watermarks`.
    fn record_delivery_watermark(
        &mut self,
        child: &NativeSessionId,
        delivery: usize,
        required_sends: usize,
    ) {
        if required_sends == 0 {
            return;
        }
        let entries = self
            .watermarks
            .delivery_watermarks
            .entry(child.clone())
            .or_default();
        if let Some(existing) = entries.iter_mut().find(|entry| entry.delivery == delivery) {
            existing.required_sends = existing.required_sends.max(required_sends);
        } else {
            entries.push(DeliveryWatermark {
                delivery,
                required_sends,
            });
        }
    }

    /// Records `clear_watermarks[id] = watermark` (taking max) and `clear_watermark_epochs[id]`,
    /// strips stale `re_cut_off_watermark` markers on earlier live/popped steps, and stamps
    /// `re_cut_off_watermark` on any unread live stops at or after the effective watermark.
    fn note_clear_watermark(&mut self, id: &NativeSessionId, watermark: usize) {
        if watermark == 0 {
            return;
        }
        let prev = self.watermarks.clear_watermarks.get(id).copied();
        let effective_w = prev.map_or(watermark, |p| p.max(watermark));
        self.watermarks
            .clear_watermarks
            .insert(id.clone(), effective_w);
        let epochs = self
            .watermarks
            .clear_watermark_epochs
            .entry(id.clone())
            .or_default();
        if let Some(prev) = prev {
            epochs.insert(prev);
        }
        epochs.insert(watermark);
        if prev.is_none_or(|p| watermark > p) {
            for popped in &mut self.popped_interrupts {
                popped.re_cut_off_watermark.remove(id);
            }
            for step in &mut self.unread_live {
                step.re_cut_off_watermark.remove(id);
            }
        }
        self.stamp_unread_live_re_cut_off_watermark(id, effective_w);
    }

    /// Whether `starter`'s active clear watermark is known (once `starter`'s incoming receipt
    /// count is resolved) to belong to a strictly later root-send epoch than `current_watermark`.
    fn starter_clear_is_from_later_epoch(
        &self,
        starter: &NativeSessionId,
        starter_sends_needed: usize,
        current_watermark: usize,
    ) -> bool {
        !self.has_unresolved_starter_send(starter, starter_sends_needed)
            && self
                .watermarks
                .clear_watermarks
                .get(starter)
                .is_some_and(|&clear_w| clear_w > current_watermark)
    }

    /// Returns [`unread_live_stops_at_or_after`](Self::unread_live_stops_at_or_after) for
    /// `target` at `current_watermark` when `conversation`'s causal watermark is resolved, or an
    /// empty list while an incoming starter send is still unresolved.
    fn unread_live_stops_after_resolved_event(
        &self,
        conversation: &NativeSessionId,
        target: &NativeSessionId,
        starter_sends_needed: usize,
        current_watermark: usize,
    ) -> Vec<usize> {
        if self.has_unresolved_starter_send(conversation, starter_sends_needed) {
            Vec::new()
        } else {
            self.unread_live_stops_at_or_after(target, current_watermark)
        }
    }

    /// Stamps `id` into `re_cut_off_pending_clear` on every unread live stop at `stop_indices`.
    fn stamp_re_cut_off_pending_clear(&mut self, id: &NativeSessionId, stop_indices: &[usize]) {
        for &stop_idx in stop_indices {
            self.unread_live[stop_idx]
                .re_cut_off_pending_clear
                .insert(id.clone());
        }
    }

    /// Indices in [`unread_live`](Self::unread_live) (in ascending order) of unread live stops
    /// ending `id` at or after causal root-send epoch `current_watermark`, counting backward from
    /// the live frontier so earlier `LeaveOut` root sends do not undercount later stops while
    /// stops from strictly earlier epochs are excluded.
    fn unread_live_stops_at_or_after(
        &self,
        id: &NativeSessionId,
        current_watermark: usize,
    ) -> Vec<usize> {
        let parents = &self.subagent_parents;
        let top = top_level_ancestor(id, parents);
        let total_live_resumes = top.map_or(0, |top| {
            self.unread_live
                .iter()
                .filter(|step| step.resumes(top))
                .count()
        });
        let mut sends = (self.parent_sends_for(id) + total_live_resumes).max(current_watermark);
        let mut indices = Vec::new();
        for (idx, step) in self.unread_live.iter().enumerate().rev() {
            if sends >= current_watermark && step.ends(id, parents) {
                indices.push(idx);
            }
            if top.is_some_and(|top| step.resumes(top)) {
                sends = sends.saturating_sub(1);
            }
        }
        indices.reverse();
        indices
    }

    /// Stamps `re_cut_off_watermark` on unread live stops ending `recipient` at or after causal
    /// root-send epoch `current_watermark`.
    fn stamp_unread_live_re_cut_off_watermark(
        &mut self,
        recipient: &NativeSessionId,
        current_watermark: usize,
    ) {
        for idx in self.unread_live_stops_at_or_after(recipient, current_watermark) {
            self.unread_live[idx]
                .re_cut_off_watermark
                .insert(recipient.clone());
        }
    }

    /// Removes `clear_watermarks` / `clear_watermark_epochs` / `start_watermarks` /
    /// `pre_run_watermarks` entries for `id` at or below `max_epoch`, returning whether the
    /// latest `clear_watermarks[id]` entry itself was removed.
    fn clear_watermarks_through(&mut self, id: &NativeSessionId, max_epoch: usize) -> bool {
        if let Some(epochs) = self.watermarks.clear_watermark_epochs.get_mut(id) {
            epochs.retain(|&w| w > max_epoch);
            if epochs.is_empty() {
                self.watermarks.clear_watermark_epochs.remove(id);
            }
        }
        if self
            .watermarks
            .start_watermarks
            .get(id)
            .is_some_and(|&w| w <= max_epoch)
        {
            self.watermarks.start_watermarks.remove(id);
        }
        if self
            .watermarks
            .pre_run_watermarks
            .get(id)
            .is_some_and(|&w| w <= max_epoch)
        {
            self.watermarks.pre_run_watermarks.remove(id);
        }
        if self
            .watermarks
            .clear_watermarks
            .get(id)
            .is_some_and(|&w| w <= max_epoch)
        {
            self.watermarks.clear_watermarks.remove(id);
            return true;
        }
        false
    }

    /// Marks `id` as cut off by a confirmed stop at root-send watermark `stop_w`, adding it to
    /// `cut_off_awaiting_ancestor_resume` only when `Parent` has not yet read a root resume past
    /// `stop_w` (`parent_sends_for(id) <= stop_w`).
    fn cut_off_for_stop_watermark(&mut self, id: NativeSessionId, stop_w: usize) {
        if self.parent_sends_for(&id) > stop_w {
            self.cut_off_nested.insert(id);
        } else {
            self.insert_cut_off_nested(id);
        }
    }

    /// Captures `id`'s current watermark in `pre_run_watermarks` when `id` already has an active
    /// run whose watermark precedes `new_watermark` (or unconditionally when `new_watermark` is
    /// still unresolved).
    fn note_pre_run_watermark_if_active(
        &mut self,
        id: &NativeSessionId,
        new_watermark: Option<usize>,
    ) {
        let running_w = self
            .running_nested
            .contains(id)
            .then(|| self.watermarks.running_nested_watermarks.get(id))
            .flatten();
        let prev_w = if let Some(&running_w) = running_w {
            running_w
        } else if self.running_nested.contains(id) || self.transcript_running.contains(id) {
            let prescanned_from = self.scratch.prescanned_clear_watermarks.get(id).copied();
            prescanned_from.unwrap_or_else(|| self.current_watermark_for(id))
        } else if let Some(stopped_w) = self.untold_stopped_run_watermark(id) {
            self.forget_replaced_stops(id);
            stopped_w
        } else if let Some(counted_w) = self.counted_run_watermark(id) {
            counted_w
        } else {
            return;
        };
        // A stop between the two that `Parent` already reached settles the earlier run by itself.
        let is_settled_by_reached_stop = |w: usize| {
            self.confirmed_stop_watermarks(id)
                .range(prev_w..w)
                .next()
                .is_some()
        };
        if new_watermark.is_none_or(|w| prev_w < w && !is_settled_by_reached_stop(w)) {
            self.watermarks
                .pre_run_watermarks
                .entry(id.clone())
                .or_insert(prev_w);
        }
    }

    /// Whether `id`'s tracked stopped run ended before its starter's pre-stop `send_message` at
    /// `watermark`, so that the message begins another run. Without a reached or known stop between
    /// the two, they can be one run: then only a run that Steady wasn't told of is set aside (see
    /// [`untold_stopped_run_watermark`](Self::untold_stopped_run_watermark)).
    fn is_stopped_run_from_earlier_epoch(&self, id: &NativeSessionId, watermark: usize) -> bool {
        let Some(run) = self.stopped_nested_runs.get(id) else {
            return false;
        };
        if let Some(stop_w) = run.stop_watermark {
            return stop_w < watermark;
        }
        let is_untold = self.answered_since_told.contains(id);
        // A run that only the session's own agent began is from what `Parent` has read, or from a
        // live message whose run Steady was told is stopped.
        let run_watermark = run.run_watermark.or_else(|| {
            (!run.is_awaited && !run.post_clear && (run.balance > 0 || !is_untold))
                .then(|| self.parent_sends_for(id))
        });
        run_watermark.is_some_and(|run_w| {
            run_w < watermark && (is_untold || self.has_known_stop_between(id, run_w, watermark))
        })
    }

    /// Whether a stop of `id` is known at a root-send epoch in `from..to`, which a message to `id`
    /// at epoch `to` has passed.
    fn has_known_stop_between(&self, id: &NativeSessionId, from: usize, to: usize) -> bool {
        if self
            .confirmed_stop_watermarks(id)
            .range(from..to)
            .next()
            .is_some()
        {
            return true;
        }
        let after = self.unread_live_stops_at_or_after(id, from).len();
        if after > self.unread_live_stops_at_or_after(id, to).len() {
            return true;
        }
        let live_resumes = self.unread_live_resumes_above(id);
        let total = to.max(self.parent_sends_for(id) + live_resumes);
        !self.popped_interrupts.is_empty() && (from..to).contains(&(total - live_resumes))
    }

    /// How many unread live steps message `id`'s top-level ancestor.
    fn unread_live_resumes_above(&self, id: &NativeSessionId) -> usize {
        top_level_ancestor(id, &self.subagent_parents).map_or(0, |top| {
            self.unread_live
                .iter()
                .filter(|step| step.resumes(top))
                .count()
        })
    }

    /// Removes the run of `id` in `running_nested` if a stop that `Parent` already reached ended it
    /// before its starter's message at `watermark`, returning whether there was one. The starter's
    /// transcript can have shown its own resume before `Parent` reached that stop, and then
    /// [`cross_stop_watermark_for_children`](Self::cross_stop_watermark_for_children) missed it.
    fn take_running_before_reached_stop(&mut self, id: &NativeSessionId, watermark: usize) -> bool {
        let is_stopped = self.running_nested.contains(id)
            && self
                .watermarks
                .running_nested_watermarks
                .get(id)
                .is_some_and(|&run_w| {
                    run_w < watermark
                        && self
                            .confirmed_stop_watermarks(id)
                            .range(run_w..watermark)
                            .next()
                            .is_some()
                });
        if is_stopped {
            self.remove_running_nested(id);
            self.watermarks.pre_run_watermarks.remove(id);
        }
        is_stopped
    }

    /// Causal watermark of the awaited run in `id`'s [`RunCount`], when this poll counts `id`'s runs.
    fn counted_run_watermark(&self, id: &NativeSessionId) -> Option<usize> {
        let count = self.scratch.messaged_with_start.get(id)?;
        count.is_awaited.then_some(count.awaited_watermark)?
    }

    /// Whether a known stop that `Parent` hasn't reached ended the awaited run in `id`'s
    /// [`RunCount`] before its starter's message at `watermark`. That count has no epochs, so the
    /// run must be told of before the message is counted.
    fn take_counted_run_before_known_stop(
        &mut self,
        id: &NativeSessionId,
        watermark: usize,
    ) -> bool {
        let Some(run_w) = self.counted_run_watermark(id) else {
            return false;
        };
        let is_stopped = self.is_ahead_of_parent(id, watermark)
            && run_w < watermark
            && self.has_known_stop_between(id, run_w, watermark);
        if is_stopped {
            self.remove_running_nested(id);
            self.watermarks.pre_run_watermarks.remove(id);
            self.note_told_of_run(id, run_w);
        }
        is_stopped
    }

    /// Takes over telling Steady that `id`'s unanswered run stopped, if `Parent` reached its stop
    /// before its starter's message at `watermark` and nothing told Steady yet, returning whether
    /// it did.
    fn take_untold_reached_stop(&mut self, id: &NativeSessionId, watermark: usize) -> bool {
        let is_untold = self.answered_since_told.contains(id)
            && self.stopped_nested_runs.get(id).is_some_and(|run| {
                run.balance > 0 && run.stop_watermark.is_some_and(|stop_w| stop_w < watermark)
            });
        if is_untold {
            self.answered_since_told.remove(id);
            self.forget_replaced_stops(id);
        }
        is_untold
    }

    /// Causal watermark of `id`'s unanswered pre-stop run whose stop Steady has not been told of and
    /// that `Parent` has not reached yet, when known.
    fn untold_stopped_run_watermark(&self, id: &NativeSessionId) -> Option<usize> {
        let run = self.stopped_nested_runs.get(id)?;
        (self.stopped_nested.contains(id)
            && self.answered_since_told.contains(id)
            && run.balance > 0
            && run.stop_watermark.is_none())
        .then_some(run.run_watermark)
        .flatten()
    }

    /// Whether nested `conversation` has received `starter_sends_needed` `send_message`s from its
    /// starter ahead of what has been read from that starter's transcript.
    fn has_unresolved_starter_send(
        &self,
        conversation: &NativeSessionId,
        starter_sends_needed: usize,
    ) -> bool {
        is_nested(conversation, &self.subagent_parents)
            && starter_sends_needed
                > self
                    .watermarks
                    .starter_sent_messages
                    .get(conversation)
                    .copied()
                    .unwrap_or(0)
    }

    /// Whether a start or message of `id`, which `conversation` made or got after
    /// `starter_sends_needed` messages from its starter, depends on one that the starter's
    /// transcript has not shown yet. A `pre_stop` one matters only while the stop is unread: it can
    /// still come after an earlier stop.
    fn should_note_unresolved_dep(
        &self,
        conversation: &NativeSessionId,
        id: &NativeSessionId,
        starter_sends_needed: usize,
        is_pre_stop: bool,
    ) -> bool {
        self.has_unresolved_starter_send(conversation, starter_sends_needed)
            && (!is_pre_stop || self.has_pending_live_stop(id))
    }

    /// Records an unresolved clear dependency when a nested conversation reads an incoming
    /// `send_message` from its starter before that starter's transcript has flushed it.
    fn note_incoming_starter_message(
        &mut self,
        conversation: &NativeSessionId,
        starter_sends_needed: usize,
        is_pre_stop: bool,
    ) {
        if !self.should_note_unresolved_dep(
            conversation,
            conversation,
            starter_sends_needed,
            is_pre_stop,
        ) {
            return;
        }
        self.note_pre_run_watermark_if_active(conversation, None);
        self.watermarks.unresolved_clear_deps.insert(
            conversation.clone(),
            StarterDep {
                ancestor: conversation.clone(),
                delivery: starter_sends_needed,
                child_delivery: None,
            },
        );
    }

    /// Records the clear watermark of `id` for a start or `send_message` that its starter made at
    /// `watermark`, keeping any active earlier run in `pre_run_watermarks`. When the call is
    /// `pre_stop` and no unread live stop covers it, the latest popped interrupt does.
    fn note_clear_watermark_from_starter(
        &mut self,
        id: &NativeSessionId,
        watermark: usize,
        is_pre_stop: bool,
    ) {
        if watermark == 0 || !self.is_ahead_of_parent(id, watermark) {
            return;
        }
        self.note_pre_run_watermark_if_active(id, Some(watermark));
        self.note_clear_watermark(id, watermark);
        if !is_pre_stop || !self.unread_live_stops_at_or_after(id, watermark).is_empty() {
            return;
        }
        if self.parent_sends_for(id) + self.unread_live_resumes_above(id) < watermark
            && let Some(popped) = self.popped_interrupts.back_mut()
        {
            popped.re_cut_off_watermark.insert(id.clone());
        }
    }

    /// Records watermark and unresolved-dependency accounting for a completed `send_message` from
    /// `sender` to its direct child `recipient`.
    fn note_starter_send_watermark(
        &mut self,
        sender: &NativeSessionId,
        recipient: &NativeSessionId,
        delivery_idx: usize,
        current_watermark: usize,
        starter_sends_needed: usize,
        is_pre_stop: bool,
    ) {
        self.watermarks
            .starter_sent_messages
            .entry(recipient.clone())
            .and_modify(|c| *c = (*c).max(delivery_idx))
            .or_insert(delivery_idx);
        self.record_delivery_watermark(recipient, delivery_idx, current_watermark);
        self.note_clear_watermark_from_starter(recipient, current_watermark, is_pre_stop);
        if self.should_note_unresolved_dep(sender, recipient, starter_sends_needed, is_pre_stop) {
            self.note_pre_run_watermark_if_active(recipient, None);
            self.watermarks.unresolved_clear_deps.insert(
                recipient.clone(),
                StarterDep {
                    ancestor: sender.clone(),
                    delivery: starter_sends_needed,
                    child_delivery: Some(delivery_idx),
                },
            );
        }
    }

    /// Records watermark and unresolved-dependency accounting for a `SubagentStarted` event of
    /// `id` read from `conversation`'s transcript.
    fn note_child_start_watermark(
        &mut self,
        conversation: &NativeSessionId,
        id: &NativeSessionId,
        current_watermark: usize,
        starter_sends_needed: usize,
        is_pre_stop: bool,
    ) {
        self.record_delivery_watermark(id, 0, current_watermark);
        if current_watermark > 0 && self.is_ahead_of_parent(id, current_watermark) {
            self.watermarks
                .start_watermarks
                .insert(id.clone(), current_watermark);
        }
        self.note_clear_watermark_from_starter(id, current_watermark, is_pre_stop);
        if self.should_note_unresolved_dep(conversation, id, starter_sends_needed, is_pre_stop) {
            let dep = StarterDep {
                ancestor: conversation.clone(),
                delivery: starter_sends_needed,
                child_delivery: Some(0),
            };
            self.watermarks
                .unresolved_start_deps
                .insert(id.clone(), dep.clone());
            self.watermarks
                .unresolved_clear_deps
                .insert(id.clone(), dep);
        }
    }

    /// Records a completed `send_message` from `Parent` to `recipient` and settles any watermarks
    /// reached when `recipient` is a direct Subagent.
    fn note_parent_send_completed(&mut self, recipient: &NativeSessionId) {
        let new_sends = {
            let count = self
                .watermarks
                .parent_sent_messages
                .entry(recipient.clone())
                .or_default();
            *count += 1;
            *count
        };
        if !is_nested(recipient, &self.subagent_parents) {
            self.advance_parent_sends(recipient, new_sends);
        }
    }

    /// Records a post-watermark wake of idle direct Subagent `conversation` from a child answer.
    fn note_direct_wake_watermark(
        &mut self,
        conversation: &NativeSessionId,
        child_watermark: usize,
    ) {
        if child_watermark > 0 && self.is_ahead_of_parent(conversation, child_watermark) {
            self.watermarks
                .direct_wake_watermarks
                .entry(conversation.clone())
                .and_modify(|w| *w = (*w).max(child_watermark))
                .or_insert(child_watermark);
        }
    }

    /// Records a held post-watermark nested `Completed` answer at `anchor`, pairing it with `id`'s
    /// causal watermark if already resolved.
    fn hold_post_watermark_answer(&mut self, id: NativeSessionId, anchor: Anchor) {
        let watermark = self
            .watermarks
            .clear_watermarks
            .get(&id)
            .copied()
            .filter(|&w| self.is_ahead_of_parent(&id, w));
        self.watermarks
            .held_answers_before_parent_send
            .insert(id, HeldAnswer { anchor, watermark });
    }

    /// Consumes a held-answer record matching `(id, anchor)` and returns whether a same-poll
    /// `Message(Parent, id)` at or after that held answer's watermark should stay in
    /// `transcript_running`.
    fn take_held_answer_preserves_parent_run(
        &mut self,
        id: &NativeSessionId,
        anchor: Option<&Anchor>,
    ) -> bool {
        let matched = anchor.is_some_and(|anchor| {
            self.watermarks
                .held_answers_before_parent_send
                .get(id)
                .is_some_and(|held| held.anchor == *anchor)
        });
        if matched {
            self.watermarks.held_answers_before_parent_send.remove(id);
        }
        matched
            && self
                .scratch
                .parent_resumed_after_held_watermark
                .contains(id)
    }

    /// Removes `id` from `running_nested` along with its cached causal watermark.
    fn remove_running_nested(&mut self, id: &NativeSessionId) -> bool {
        self.watermarks.running_nested_watermarks.remove(id);
        self.running_nested.remove(id)
    }

    /// Records the causal watermark of `id` when `conversation` starts or messages it, clearing
    /// any stale watermark when `conversation` has an unresolved starter send ahead of its caller.
    fn record_running_nested_watermark(
        &mut self,
        id: &NativeSessionId,
        conversation: &NativeSessionId,
        starter_sends_needed: usize,
        watermark: usize,
    ) {
        if self.has_unresolved_starter_send(conversation, starter_sends_needed) {
            self.watermarks.running_nested_watermarks.remove(id);
        } else {
            self.watermarks
                .running_nested_watermarks
                .insert(id.clone(), watermark);
        }
    }

    /// Clears per-Subagent watermark, held-answer, and unresolved-dependency state for `id` (used
    /// when `id`'s own starter kills it). `delivery_watermarks` entries are kept so nested
    /// transcripts retain their root-send epoch when resolving descendant dependencies or crossing
    /// `stop_watermarks`.
    fn drop_watermarks(&mut self, id: &NativeSessionId) {
        self.watermarks.start_watermarks.remove(id);
        self.watermarks.clear_watermarks.remove(id);
        self.watermarks.clear_watermark_epochs.remove(id);
        self.watermarks.pre_run_watermarks.remove(id);
        self.watermarks.held_answers_before_parent_send.remove(id);
        self.watermarks.unresolved_start_deps.remove(id);
        self.watermarks.unresolved_clear_deps.remove(id);
        self.watermarks.running_nested_watermarks.remove(id);
        for popped in &mut self.popped_interrupts {
            popped.re_cut_off_watermark.remove(id);
        }
        for step in &mut self.unread_live {
            step.re_cut_off_watermark.remove(id);
        }
    }

    /// Records a pre-interrupt stop for `id` (whose post-interrupt run stays protected by
    /// `clear_watermarks`), keeping it in `scratch.pre_interrupt_stopped` so a same-poll later
    /// `kill_all` answer never cancels this earlier interrupt's `Stopped`.
    fn queue_pre_interrupt_stopped(&mut self, id: NativeSessionId) {
        if !self.has_unread_live_resume(&id) {
            self.running_subagents.remove(&id);
        }
        if !self.scratch.pre_interrupt_stopped.contains(&id) {
            self.scratch.pre_interrupt_stopped.push(id);
        }
    }

    /// Whether an unread live stop told Steady that `id` stopped and is from before the message to
    /// `id` at `watermark`.
    fn is_told_before_epoch(&self, id: &NativeSessionId, watermark: usize) -> bool {
        let later = self.unread_live_stops_at_or_after(id, watermark);
        self.unread_live
            .iter()
            .enumerate()
            .any(|(idx, step)| step.is_told(id) && !later.contains(&idx))
    }

    /// Protects a watermarked descendant during a transcript-only stop, queuing its earlier
    /// pre-interrupt run into `scratch.pre_interrupt_stopped` if one exists.
    fn preserve_watermarked_descendant(&mut self, id: &NativeSessionId) {
        self.scratch.note_resumed(id);
        if self.has_pre_interrupt_run(id) {
            let clear_w = self.current_watermark_for(id);
            if !self.answered_since_told.contains(id) && self.is_told_before_epoch(id, clear_w) {
                self.watermarks.pre_run_watermarks.remove(id);
                return;
            }
            let is_earlier = self.is_stopped_run_from_earlier_epoch(id, clear_w);
            let sends = self.parent_sends_for(id);
            if let Some(run) = self.stopped_nested_runs.get_mut(id).filter(|_| is_earlier) {
                run.balance = 0;
                run.is_awaited = false;
                run.stop_watermark = Some(sends);
                self.answered_since_told.remove(id);
            }
            self.transcript_running.remove(id);
            self.resumed_nested.remove(id);
            self.watermarks.pre_run_watermarks.remove(id);
            self.queue_pre_interrupt_stopped(id.clone());
        }
    }

    /// Handles a `cleared_after_parent_sends` descendant extracted from `resumed_nested` when an
    /// earlier transcript-only stop hits its ancestor.
    fn stop_watermarked_resumed_nested(&mut self, desc: NativeSessionId, respect_live_stop: bool) {
        if self.transcript_running.remove(&desc) {
            self.watermarks.pre_run_watermarks.remove(&desc);
            if !respect_live_stop || !self.has_pending_live_stop_before_clear(&desc) {
                self.queue_pre_interrupt_stopped(desc.clone());
            }
        }
        if !self.has_unread_live_resume(&desc) {
            self.running_subagents.remove(&desc);
        }
    }

    /// Peeks starter transcripts for any unresolved deeper-nested causal dependencies so their
    /// root watermarks are known before `Parent` walks an interrupt in the same poll.
    fn resolve_unresolved_deps(
        &mut self,
        reader: &AgyReader,
        parent: &NativeSessionId,
        early_reads: &mut BTreeMap<NativeSessionId, AdapterRead>,
        suppressed_idle: &mut BTreeSet<NativeSessionId>,
    ) {
        if self.watermarks.unresolved_start_deps.is_empty()
            && self.watermarks.unresolved_clear_deps.is_empty()
        {
            return;
        }
        let parents = &self.subagent_parents;
        let mut starters: Vec<NativeSessionId> = self
            .watermarks
            .unresolved_start_deps
            .values()
            .chain(self.watermarks.unresolved_clear_deps.values())
            .flat_map(|dep| {
                iter::successors(parents.get(&dep.ancestor), |cur| parents.get(*cur))
                    .take(parents.len())
                    .take_while(|cur| *cur != parent)
                    .cloned()
            })
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect();
        starters.sort_by_key(|id| ancestor_depth(id, &self.subagent_parents));
        let mut reached_sends = self.watermarks.starter_sent_messages.clone();
        for starter in starters {
            if !early_reads.contains_key(&starter) {
                let after = self.subagent_cursors.get(&starter);
                let Ok(child_read) =
                    reader.read_for_adapter(&starter, after, &self.woken_for_idle_report)
                else {
                    continue;
                };
                suppressed_idle.extend(child_read.notes.suppressed_idle.iter().cloned());
                early_reads.insert(starter.clone(), child_read);
            }
            let Some(child_read) = early_reads.get(&starter) else {
                continue;
            };
            let starter_parent = self.subagent_parents.get(&starter).cloned();
            let mut receipts = StarterReceiptTracker::new(starter_parent, &child_read.notes);
            let mut sent_counts = child_read.notes.prior_sent_messages.clone();
            let mut open_sends: BTreeMap<ToolCallId, NativeSessionId> = BTreeMap::new();
            let mut deliveries: Vec<(NativeSessionId, DeliveryWatermark)> = Vec::new();
            for step in child_read
                .events
                .chunk_by(|a, b| a.event.anchor == b.event.anchor)
            {
                receipts.advance(step, &child_read.notes);
                let watermark = self.conversation_watermark(&starter, parent, receipts.received);
                for SessionEvent { event, .. } in step {
                    match &event.kind {
                        EventKind::ToolCallStarted {
                            call_id,
                            tool_name,
                            input,
                            ..
                        } => {
                            if let Some(call) = SubagentCall::new(tool_name, input)
                                && let Some(recipient) = call.recipient()
                            {
                                open_sends.insert(call_id.clone(), NativeSessionId::new(recipient));
                            }
                        }
                        EventKind::ToolCallFinished {
                            call_id,
                            status: ToolCallStatus::Completed,
                            ..
                        } => {
                            let recipient = open_sends.remove(call_id).or_else(|| {
                                self.child_transcript_send_calls
                                    .get(call_id)
                                    .filter(|(s, _)| s == &starter)
                                    .map(|(_, r)| r.clone())
                            });
                            if let Some(recipient) = recipient
                                && self.subagent_parents.get(&recipient) == Some(&starter)
                            {
                                let delivery = {
                                    let count = sent_counts.entry(recipient.clone()).or_default();
                                    *count += 1;
                                    *count
                                };
                                deliveries.push((
                                    recipient,
                                    DeliveryWatermark {
                                        delivery,
                                        required_sends: watermark,
                                    },
                                ));
                            }
                        }
                        _ => {}
                    }
                }
            }
            for (recipient, count) in sent_counts {
                reached_sends
                    .entry(recipient)
                    .and_modify(|existing| *existing = (*existing).max(count))
                    .or_insert(count);
            }
            for (recipient, entry) in deliveries {
                self.record_delivery_watermark(&recipient, entry.delivery, entry.required_sends);
            }
        }
        let lookup = |this: &Self, dep: &StarterDep| {
            this.watermarks
                .delivery_watermarks
                .get(&dep.ancestor)
                .and_then(|entries| {
                    entries
                        .iter()
                        .find(|entry| entry.delivery == dep.delivery)
                        .map(|entry| entry.required_sends)
                })
                .unwrap_or(0)
        };
        let resolved_starts: Vec<(NativeSessionId, usize)> = self
            .watermarks
            .unresolved_start_deps
            .iter()
            .filter(|(_, dep)| {
                reached_sends.get(&dep.ancestor).copied().unwrap_or(0) >= dep.delivery
            })
            .map(|(id, dep)| (id.clone(), lookup(self, dep)))
            .collect();
        let mut resolved_non_future_starts = Vec::new();
        for (id, w) in resolved_starts {
            self.watermarks.unresolved_start_deps.remove(&id);
            self.record_delivery_watermark(&id, 0, w);
            if self.running_nested.contains(&id) {
                self.watermarks
                    .running_nested_watermarks
                    .entry(id.clone())
                    .or_insert(w);
            }
            if w > 0 && self.is_ahead_of_parent(&id, w) {
                self.watermarks.start_watermarks.insert(id.clone(), w);
                self.note_clear_watermark(&id, w);
            } else {
                resolved_non_future_starts.push((id, w));
            }
        }
        let resolved_clears: Vec<(NativeSessionId, Option<usize>, usize)> = self
            .watermarks
            .unresolved_clear_deps
            .iter()
            .filter(|(_, dep)| {
                reached_sends.get(&dep.ancestor).copied().unwrap_or(0) >= dep.delivery
            })
            .map(|(id, dep)| (id.clone(), dep.child_delivery, lookup(self, dep)))
            .collect();
        for (id, child_delivery, w) in resolved_clears {
            self.watermarks.unresolved_clear_deps.remove(&id);
            if let Some(delivery) = child_delivery {
                self.record_delivery_watermark(&id, delivery, w);
            } else {
                // Only `id` itself has shown this message. Its starter's transcript is walked later
                // in this poll, so what is tracked for `id` is still from before it.
                let prev = self
                    .watermarks
                    .clear_watermarks
                    .get(&id)
                    .copied()
                    .unwrap_or(0);
                self.scratch
                    .prescanned_clear_watermarks
                    .entry(id.clone())
                    .or_insert(prev);
            }
            let running_w = self.running_nested.contains(&id).then(|| {
                self.watermarks
                    .running_nested_watermarks
                    .entry(id.clone())
                    .or_insert(w)
            });
            if let Some(running_w) = running_w
                && *running_w < w
                && child_delivery.is_some()
            {
                let earlier_w = std::mem::replace(running_w, w);
                if self.is_ahead_of_parent(&id, w) {
                    self.watermarks
                        .pre_run_watermarks
                        .entry(id.clone())
                        .or_insert(earlier_w);
                }
            }
            if let Some(held) = self.watermarks.held_answers_before_parent_send.get_mut(&id) {
                held.watermark = Some(w);
            }
            if w > 0 && self.is_ahead_of_parent(&id, w) {
                self.note_clear_watermark(&id, w);
            } else if !self.cleared_after_parent_sends(&id) {
                self.watermarks.pre_run_watermarks.remove(&id);
            }
        }
        for (id, w) in resolved_non_future_starts {
            if !self.is_cleared_later(&id)
                && !self.cleared_after_parent_sends(&id)
                && !self.watermarks.unresolved_clear_deps.contains_key(&id)
                && let Some(&stop_w) = self.confirmed_stop_watermarks(&id).range(w..).next()
                && !self
                    .watermarks
                    .delivery_watermarks
                    .get(&id)
                    .is_some_and(|entries| {
                        entries
                            .iter()
                            .any(|entry| entry.delivery > 0 && entry.required_sends > stop_w)
                    })
            {
                self.running_subagents.remove(&id);
                self.cut_off_for_stop_watermark(id, stop_w);
            }
        }
    }

    /// Drops `clear_watermarks` entries overridden by a popped live interrupt once the parent
    /// transcript reaches or crosses that interrupt.
    fn clear_re_cut_off_watermark<'a>(
        &mut self,
        ids: impl IntoIterator<Item = &'a NativeSessionId>,
    ) {
        let live_ended = self.scratch.live_ended;
        for id in ids {
            let max_epoch = if live_ended {
                usize::MAX
            } else {
                self.parent_sends_for(id)
            };
            if self.clear_watermarks_through(id, max_epoch) {
                self.insert_cut_off_nested(id.clone());
                self.fold_unawaited_nested_into_stop(id, self.has_active_stopped_nested_run(id));
                if !self.has_active_stopped_nested_run(id)
                    && !self.is_told_later_before_clear(id)
                    && !self.is_cleared_later(id)
                {
                    self.stopped_while_idle.insert(id.clone());
                }
            }
        }
    }

    /// Records that a confirmed parent-transcript stop ended direct Subagent `top` and its
    /// descendants at `Parent`'s current `parent_sent_messages[top]` watermark.
    fn record_stop_watermark(&mut self, top: &NativeSessionId) {
        if is_nested(top, &self.subagent_parents) {
            return;
        }
        let sends = self.parent_sends_for(top);
        self.watermarks
            .stop_watermarks
            .entry(top.clone())
            .or_default()
            .insert(sends);
    }

    /// Stamps `StoppedNestedRun::stop_watermark` with `Parent`'s current `parent_sent_messages`
    /// watermark for each nested Subagent stopped by the stop just reached in `Parent`.
    fn stamp_stop_watermark<'a>(&mut self, ids: impl IntoIterator<Item = &'a NativeSessionId>) {
        let parents = &self.subagent_parents;
        for id in ids {
            if !is_nested(id, parents)
                || self.is_cleared_later(id)
                || self.cleared_after_parent_sends_from_prior_poll(id)
            {
                continue;
            }
            let sends = self.parent_sends_for(id);
            if let Some(run) = self.stopped_nested_runs.get_mut(id)
                && run.stop_watermark.is_none()
                && !run.post_clear
            {
                run.stop_watermark = Some(sends);
            }
        }
    }

    /// Stamps `StoppedNestedRun::stop_watermark` for any unstamped pre-clear entry under `top`
    /// whose stop is not owned by a later live stop or post-stop clear.
    fn stamp_unstamped_stopped_nested_under(&mut self, top: &NativeSessionId) {
        let sends = self.parent_sends_for(top);
        let parents = &self.subagent_parents;
        let to_stamp: Vec<NativeSessionId> = self
            .stopped_nested_runs
            .iter()
            .filter(|(id, run)| {
                run.stop_watermark.is_none()
                    && !run.post_clear
                    && top_level_ancestor(id, parents) == Some(top)
                    && !self.is_told_later(id)
                    && !self.is_cleared_later(id)
                    && !self.cleared_after_parent_sends_from_prior_poll(id)
            })
            .map(|(id, _)| id.clone())
            .collect();
        for id in to_stamp {
            if let Some(run) = self.stopped_nested_runs.get_mut(&id) {
                run.stop_watermark = Some(sends);
            }
        }
    }

    /// Stamps `StoppedNestedRun::stop_watermark` when a transcript-only stop ends a pre-stop
    /// parent-resumed run of an already-`stopped_nested` descendant.
    fn stamp_parent_stop_for_stopped_nested(&mut self, id: &NativeSessionId, sends: usize) {
        if !self.stopped_nested.contains(id) || !self.transcript_running.remove(id) {
            return;
        }
        self.watermarks.pre_run_watermarks.remove(id);
        if let Some(run) = self.stopped_nested_runs.get_mut(id)
            && run.stop_watermark.is_none()
        {
            run.stop_watermark = Some(sends);
        }
    }

    /// Consumes a [`PoppedInterrupt`] once `Parent`'s transcript reaches or crosses it, clearing
    /// its deferred re-cut-off markers and stamping any nested stop watermarks it owns.
    fn consume_popped_interrupt(&mut self, popped: PoppedInterrupt) {
        self.clear_re_cut_off_pending_clear(&popped.re_cut_off_pending_clear);
        self.clear_re_cut_off_watermark(&popped.re_cut_off_watermark);
        self.stamp_stop_watermark(&popped.stopped_nested);
    }

    /// Records a confirmed parent-transcript stop watermark for every started direct Subagent and
    /// stamps any unstamped pre-clear `stopped_nested_runs` entries under them.
    fn record_stop_watermark_for_all_direct(&mut self) {
        let direct: Vec<NativeSessionId> = self
            .started_subagents
            .iter()
            .filter(|id| {
                !is_nested(id, &self.subagent_parents)
                    && !self.scratch.unread_child_starts.contains(*id)
            })
            .cloned()
            .collect();
        for id in direct {
            self.record_stop_watermark(&id);
            self.stamp_unstamped_stopped_nested_under(&id);
        }
    }

    /// Confirmed `Parent`-transcript stop watermarks for `conversation`'s top-level ancestor.
    fn confirmed_stop_watermarks(&self, conversation: &NativeSessionId) -> BTreeSet<usize> {
        let top = top_level_ancestor(conversation, &self.subagent_parents).unwrap_or(conversation);
        self.watermarks
            .stop_watermarks
            .get(top)
            .cloned()
            .unwrap_or_default()
    }

    /// Watermark of the stop that ends the run of `id` in `running_nested` when `Parent` reaches a
    /// stop: an already confirmed one that the run's starter has yet to cross, if its watermark
    /// shows that it began before that, or else the stop just reached.
    fn stop_watermark_of_running(&self, id: &NativeSessionId) -> usize {
        let sends = self.parent_sends_for(id);
        self.watermarks
            .running_nested_watermarks
            .get(id)
            .and_then(|&run_w| {
                self.confirmed_stop_watermarks(id)
                    .range(run_w..)
                    .next()
                    .copied()
            })
            .map_or(sends, |stop_w| stop_w.min(sends))
    }

    /// Returns the earliest confirmed `Parent`-transcript stop watermark at or after
    /// `current_watermark` when `conversation`'s causal watermark is resolved (no unresolved
    /// incoming starter send ahead of its starter's transcript).
    fn stop_watermark_covering(
        &self,
        conversation: &NativeSessionId,
        starter_sends_needed: usize,
        current_watermark: usize,
        stop_watermarks: &BTreeSet<usize>,
    ) -> Option<usize> {
        if self.has_unresolved_starter_send(conversation, starter_sends_needed) {
            return None;
        }
        stop_watermarks.range(current_watermark..).next().copied()
    }

    /// Whether an event in `conversation` for nested child `target` at resolved causal watermark
    /// `current_watermark` precedes an already-popped live Turn interrupt (`popped_interrupts`),
    /// so it must not clear cut-off or attach `cleared_cut_off_nested` onto a post-interrupt
    /// `unread_live` ancestor resume.
    fn is_behind_popped_interrupt(
        &self,
        conversation: &NativeSessionId,
        target: &NativeSessionId,
        starter_sends_needed: usize,
        current_watermark: usize,
    ) -> bool {
        !self.popped_interrupts.is_empty()
            && !self.has_unresolved_starter_send(conversation, starter_sends_needed)
            && !self.is_ahead_of_parent(target, current_watermark)
            && top_level_ancestor(target, &self.subagent_parents).is_some_and(|top| {
                self.started_subagents.contains(top)
                    && !self.scratch.unread_child_starts.contains(top)
            })
            && !self.is_top_started_in_unread_live(target)
    }

    /// Settles started descendants of `conversation` whose pre-stop run, `stopped_nested` entry,
    /// unfinalized `Parent` `Stopped` event, or idle state belongs to an epoch `<= max_crossed_stop`
    /// when `conversation`'s causal watermark advances across confirmed parent stop(s)
    /// (`prev_watermark <= max_crossed_stop < current_watermark`).
    fn cross_stop_watermark_for_children(
        &mut self,
        conversation: &NativeSessionId,
        max_crossed_stop: usize,
        out: &mut StopCrossingOut<'_>,
    ) {
        let parents = &self.subagent_parents;
        let mut descendants: Vec<NativeSessionId> = self
            .started_subagents
            .iter()
            .filter(|id| {
                has_ancestor(id, parents, |by| by == conversation)
                    && !self.scratch.unread_child_starts.contains(*id)
            })
            .cloned()
            .collect();
        sort_deepest_first(&mut descendants, &self.subagent_parents);
        for desc in descendants {
            if self.scratch.pre_interrupt_stopped.contains(&desc) {
                continue;
            }
            let started_in_later_epoch = self
                .watermarks
                .start_watermarks
                .get(&desc)
                .is_some_and(|&w| w > max_crossed_stop)
                || self.watermarks.unresolved_start_deps.contains_key(&desc)
                || self
                    .watermarks
                    .delivery_watermarks
                    .get(&desc)
                    .is_some_and(|entries| {
                        entries.iter().any(|entry| {
                            entry.delivery == 0 && entry.required_sends > max_crossed_stop
                        })
                    });
            if started_in_later_epoch {
                continue;
            }
            let run_from_later_epoch = self
                .watermarks
                .running_nested_watermarks
                .get(&desc)
                .is_some_and(|&w| w > max_crossed_stop)
                || self.watermarks.unresolved_clear_deps.contains_key(&desc);
            let run_from_crossed_epoch = !run_from_later_epoch
                && self.running_nested.contains(&desc)
                && self
                    .watermarks
                    .running_nested_watermarks
                    .get(&desc)
                    .is_some_and(|&w| w <= max_crossed_stop);
            let stopped_from_crossed_epoch = self.stopped_nested.contains(&desc)
                && self
                    .stopped_nested_runs
                    .get(&desc)
                    .and_then(|run| run.stop_watermark)
                    .is_some_and(|w| w <= max_crossed_stop);
            let messaged_from_crossed_epoch = self
                .scratch
                .messaged_with_start
                .get(&desc)
                .is_some_and(|count| {
                    count
                        .parent_begun_watermarks
                        .iter()
                        .any(|&w| w <= max_crossed_stop)
                });
            let has_unfinalized_parent_stop =
                has_stopped_event_at_or_before(out.deferred_finished, &desc, max_crossed_stop)
                    || has_killed_descendant_at_or_before(
                        out.killed_descendants,
                        out.killed_descendant_watermarks,
                        &desc,
                        max_crossed_stop,
                    );
            let protected_by_later_resume = self.is_cleared_later(&desc)
                || self.cleared_after_parent_sends(&desc)
                || self.resumed_nested.contains(&desc)
                || self.watermarks.unresolved_clear_deps.contains_key(&desc)
                || self
                    .watermarks
                    .delivery_watermarks
                    .get(&desc)
                    .is_some_and(|entries| {
                        entries.iter().any(|entry| {
                            entry.delivery > 0 && entry.required_sends > max_crossed_stop
                        })
                    });
            if !run_from_crossed_epoch
                && !stopped_from_crossed_epoch
                && !messaged_from_crossed_epoch
                && !has_unfinalized_parent_stop
            {
                // An idle descendant from epoch `<= max_crossed_stop` was still cut off by the
                // crossed stop unless a strictly later resume already unblocked it.
                if !protected_by_later_resume && !self.running_nested.contains(&desc) {
                    out.stopped_in_poll.insert(desc.clone());
                    if let Some(resumed) = self.scratch.resumed_after_stop_all.as_mut() {
                        resumed.remove(&desc);
                    }
                    self.running_subagents.remove(&desc);
                    self.transcript_running.remove(&desc);
                    if !self.stopped_nested.contains(&desc) {
                        self.stopped_while_idle.insert(desc.clone());
                    }
                    self.cut_off_for_stop_watermark(desc, max_crossed_stop);
                }
                continue;
            }
            // Its own starter's transcript orders the stop of a deeper descendant with its answers, so
            // leave that stop to the crossing there.
            if self.subagent_parents.get(&desc) != Some(conversation) {
                if stopped_from_crossed_epoch && !protected_by_later_resume {
                    self.transcript_running.remove(&desc);
                    self.resumed_nested.remove(&desc);
                }
                continue;
            }
            let has_epoch_parent_stop =
                has_stopped_event_at_or_before(out.deferred_finished, &desc, max_crossed_stop);
            let took_queued = take_queued_stop_at_or_before(
                out.killed_descendants,
                out.killed_descendant_watermarks,
                out.deferred_finished,
                &desc,
                max_crossed_stop,
            );
            if stopped_from_crossed_epoch && self.answered_since_told.contains(&desc) {
                self.forget_replaced_stops(&desc);
            }
            let messaged_unanswered = self
                .scratch
                .messaged_with_start
                .get(&desc)
                .map(|count| count.has_unanswered_through_stop(max_crossed_stop));
            let emitted_stop = if let Some(unanswered) = messaged_unanswered {
                if run_from_crossed_epoch {
                    self.remove_running_nested(&desc);
                    self.watermarks.pre_run_watermarks.remove(&desc);
                }
                unanswered
            } else if run_from_crossed_epoch {
                self.remove_running_nested(&desc);
                self.watermarks.pre_run_watermarks.remove(&desc);
                true
            } else {
                let has_unanswered = self
                    .stopped_nested_runs
                    .get(&desc)
                    .is_some_and(|run| run.balance > 0);
                took_queued
                    || (self.answered_since_told.remove(&desc)
                        && has_unanswered
                        && !has_epoch_parent_stop)
            };
            if emitted_stop {
                out.child_finished
                    .push(DeferredEvent::finalized(stopped_event(&desc)));
            }
            if let Some(count) = self.scratch.messaged_with_start.get_mut(&desc)
                && (emitted_stop || messaged_from_crossed_epoch)
            {
                count.settle_through_stop(max_crossed_stop);
            }
            if !has_stopped_event(out.deferred_finished, &desc) {
                out.stopped_by_parent.remove(&desc);
            }
            // Only replace or clear `stopped_nested` when it wasn't produced by a later stop
            // (`> max_crossed_stop`).
            if !self.stopped_nested.contains(&desc) || stopped_from_crossed_epoch {
                if protected_by_later_resume {
                    if stopped_from_crossed_epoch {
                        self.clear_stopped_nested_tracking(&desc);
                        self.stopped_while_idle.remove(&desc);
                    }
                    out.stopped_in_poll.remove(&desc);
                } else {
                    self.stopped_nested.insert(desc.clone());
                    self.stopped_nested_runs.insert(
                        desc.clone(),
                        StoppedNestedRun {
                            stop_watermark: Some(max_crossed_stop),
                            ..StoppedNestedRun::idle()
                        },
                    );
                    self.answered_since_told.remove(&desc);
                    self.stopped_by_starter.remove(&desc);
                    self.stopped_while_idle.remove(&desc);
                    self.stale_for_starter_wake.remove(&desc);
                    // `desc` stays stopped after `conversation` crosses `max_crossed_stop` until
                    // its starter explicitly resumes it, so unread descendants walked next in this
                    // poll still see `desc` as stopped.
                    out.stopped_in_poll.insert(desc.clone());
                    if let Some(resumed) = self.scratch.resumed_after_stop_all.as_mut() {
                        resumed.remove(&desc);
                    }
                    self.running_subagents.remove(&desc);
                    self.transcript_running.remove(&desc);
                    self.cut_off_for_stop_watermark(desc, max_crossed_stop);
                }
            }
        }
    }

    /// Advances `Parent`'s read `send_message` count for direct Subagent `top` to `new_sends`,
    /// settling any watermarked nested clears and direct wakes whose watermark has been reached.
    fn advance_parent_sends(&mut self, top: &NativeSessionId, new_sends: usize) {
        if self
            .watermarks
            .direct_wake_watermarks
            .get(top)
            .is_some_and(|&w| w <= new_sends)
        {
            self.watermarks.direct_wake_watermarks.remove(top);
        }
        let parents = &self.subagent_parents;
        self.watermarks
            .start_watermarks
            .retain(|id, w| top_level_ancestor(id, parents) != Some(top) || *w > new_sends);
        let reached_clears: Vec<(NativeSessionId, bool)> = self
            .watermarks
            .clear_watermarks
            .iter()
            .filter_map(|(id, &max_w)| {
                if top_level_ancestor(id, parents) != Some(top) {
                    return None;
                }
                let reached_latest = max_w <= new_sends;
                let reached_earlier = !reached_latest
                    && self
                        .watermarks
                        .clear_watermark_epochs
                        .get(id)
                        .is_some_and(|epochs| epochs.iter().any(|&w| w <= new_sends));
                (reached_latest || reached_earlier).then(|| (id.clone(), reached_latest))
            })
            .collect();
        for (id, reached_latest) in reached_clears {
            if let Some(epochs) = self.watermarks.clear_watermark_epochs.get_mut(&id) {
                epochs.retain(|&w| w > new_sends);
                if epochs.is_empty() {
                    self.watermarks.clear_watermark_epochs.remove(&id);
                }
            }
            let has_unresolved_clear = self.watermarks.unresolved_clear_deps.contains_key(&id);
            if reached_latest {
                self.watermarks.clear_watermarks.remove(&id);
                self.watermarks.pre_run_watermarks.remove(&id);
                if !has_unresolved_clear {
                    self.remove_pending_cleared_cut_off(&id);
                    for step in &mut self.unread_live {
                        step.cleared_cut_off_nested.remove(&id);
                    }
                }
            }
            self.stale_for_starter_wake.remove(&id);
            let re_interrupted = self
                .popped_interrupts
                .iter()
                .any(|popped| popped.re_cut_off_watermark.contains(&id))
                || (!self.popped_interrupts.is_empty() && !has_unresolved_clear);
            let was_cut_off = self.cut_off_nested.remove(&id) | self.interrupted_nested.remove(&id);
            self.cut_off_awaiting_ancestor_resume.remove(&id);
            if re_interrupted {
                self.insert_cut_off_nested(id.clone());
                self.interrupted_nested.insert(id.clone());
                if reached_latest
                    && !self.running_nested.contains(&id)
                    && !self.has_active_stopped_nested_run(&id)
                    && !self.is_told_later_before_clear(&id)
                {
                    self.stopped_while_idle.insert(id.clone());
                }
            } else if was_cut_off {
                let should_reset = !self.has_pending_live_stop(&id)
                    && !self.is_told_later(&id)
                    && !self.is_prescanned_clear_epoch(&id, new_sends);
                self.finish_cleared_cut_off(&id, should_reset);
            }
            if reached_latest && !re_interrupted && self.running_nested.contains(&id) {
                // The stops before this resume found it idle, but it works again by now.
                self.stopped_while_idle.remove(&id);
            }
            self.scratch.note_resumed(&id);
        }
    }

    /// Whether an answer of `id` read in `conversation` at `watermark` comes before every pending
    /// later message to `id`, so that it ends the earlier run rather than one of theirs.
    fn is_answer_before_pending_clears(
        &self,
        conversation: &NativeSessionId,
        id: &NativeSessionId,
        starter_sends_needed: usize,
        watermark: usize,
    ) -> bool {
        let first_clear = self
            .watermarks
            .clear_watermark_epochs
            .get(id)
            .and_then(BTreeSet::first);
        if let Some(&first_clear) = first_clear {
            return watermark < first_clear
                && !self.has_unresolved_starter_send(conversation, starter_sends_needed);
        }
        // `id` got a message that `conversation`, which sends it, hasn't shown yet: the answer comes
        // first there.
        self.watermarks
            .unresolved_clear_deps
            .get(id)
            .is_some_and(|dep| {
                dep.child_delivery.is_none() && self.has_unresolved_starter_send(id, dep.delivery)
            })
    }

    /// Whether a nested `Completed` answer for `id` must wait for `Parent` to settle a possible
    /// pre-interrupt run before being emitted.
    fn should_hold_post_watermark_answer(&self, id: &NativeSessionId) -> bool {
        let has_pending_clear = self.cleared_after_parent_sends(id)
            || self.watermarks.unresolved_clear_deps.contains_key(id);
        if !has_pending_clear {
            return false;
        }
        if self.watermarks.pre_run_watermarks.contains_key(id) {
            return true;
        }
        if self.started_after_parent_sends(id)
            || self.watermarks.unresolved_start_deps.contains_key(id)
        {
            return false;
        }
        let clear_idx = self.last_cleared_cut_off(id);
        let pre_clear_end = clear_idx.unwrap_or_else(|| {
            self.unread_live
                .iter()
                .position(|step| step.prompt.is_some())
                .unwrap_or(self.unread_live.len())
        });
        let mut has_unsettled_pre_clear_live_resume = false;
        let mut pre_clear_told_stop = false;
        for step in self.unread_live.iter().take(pre_clear_end) {
            if step.resumes(id) {
                has_unsettled_pre_clear_live_resume = true;
                pre_clear_told_stop = false;
            }
            if step.is_told(id) {
                has_unsettled_pre_clear_live_resume = false;
                pre_clear_told_stop = true;
            }
        }
        if has_unsettled_pre_clear_live_resume {
            return true;
        }
        let pre_clear_covers_clear = !self.watermarks.unresolved_clear_deps.contains_key(id)
            && clear_idx.is_some_and(|idx| {
                self.watermarks
                    .clear_watermarks
                    .get(id)
                    .is_some_and(|&clear_w| {
                        let top = top_level_ancestor(id, &self.subagent_parents);
                        let pre_clear_live_resumes = top.map_or(0, |top| {
                            self.unread_live
                                .iter()
                                .take(idx + 1)
                                .filter(|step| step.resumes(top))
                                .count()
                        });
                        self.parent_sends_for(id) + pre_clear_live_resumes >= clear_w
                    })
            });
        if pre_clear_told_stop && pre_clear_covers_clear {
            return false;
        }
        let parent_has_unpolled_live_step = self.live_step.is_some_and(|live| {
            self.parent_cursor
                .as_ref()
                .and_then(agy_step_number)
                .is_none_or(|cur| live > cur)
        });
        let top_not_stopped = top_level_ancestor(id, &self.subagent_parents).is_some_and(|top| {
            !self.stopped_subagents.contains(top)
                || self
                    .popped_interrupts
                    .iter()
                    .any(|popped| popped.had_live_step)
        });
        top_not_stopped && parent_has_unpolled_live_step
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
        let cut_off: BTreeSet<NativeSessionId> = self
            .started_subagents
            .iter()
            .filter(|id| is_nested(id, parents) && is_target(id))
            .cloned()
            .collect();
        let direct: BTreeSet<NativeSessionId> = self
            .running_subagents
            .extract_if(.., |id| is_target(id))
            .collect();
        let mut nested: BTreeSet<NativeSessionId> = self
            .running_nested
            .extract_if(.., |id| is_target(id))
            .collect();
        let run_watermarks: BTreeMap<NativeSessionId, usize> = nested
            .iter()
            .filter_map(|id| {
                let run_w = self.watermarks.running_nested_watermarks.remove(id)?;
                Some((id.clone(), run_w))
            })
            .collect();
        let stopped_direct_nested: Vec<NativeSessionId> = direct
            .iter()
            .filter(|id| is_nested(id, parents))
            .cloned()
            .collect();
        self.resumed_nested.retain(|id| !is_target(id));
        let re_cut_off: BTreeSet<NativeSessionId> = cut_off
            .intersection(&self.pending_cleared_cut_off_nested)
            .cloned()
            .collect();
        let re_cut_off_watermark: BTreeSet<NativeSessionId> = cut_off
            .iter()
            .filter(|id| self.cleared_after_parent_sends(id))
            .cloned()
            .collect();
        self.pending_clear_child_killed
            .retain(|id| !re_cut_off.contains(id));
        for id in &nested {
            if !self.cleared_after_parent_sends(id) {
                self.watermarks.pre_run_watermarks.remove(id);
            }
            // Even if an earlier poll also read a parent `send_message`, it arrived while this
            // `running_nested` run was still active and counts as one run.
            let mut run = StoppedNestedRun::running_in_starter();
            run.post_clear = self.is_cleared_later(id);
            run.run_watermark = run_watermarks.get(id).copied();
            self.stopped_nested_runs.insert(id.clone(), run);
            self.fold_unawaited_nested_into_stop(id, true);
        }
        for id in &stopped_direct_nested {
            if !self.cleared_after_parent_sends(id) {
                self.watermarks.pre_run_watermarks.remove(id);
            }
            if !nested.contains(id) {
                if self.is_cleared_later(id) {
                    let _ = self.post_clear_stopped_nested_run_mut(id);
                } else {
                    let fallback = if self.stopped_nested.contains(id) {
                        StoppedNestedRun::running_in_starter()
                    } else {
                        StoppedNestedRun {
                            balance: i64::from(self.transcript_running.contains(id)),
                            is_awaited: false,
                            from_idle_starter_send: false,
                            post_clear: false,
                            stop_watermark: None,
                            run_watermark: None,
                        }
                    };
                    let run = self
                        .stopped_nested_runs
                        .entry(id.clone())
                        .or_insert(fallback);
                    run.stop_watermark = None;
                }
                self.fold_unawaited_nested_into_stop(id, true);
            }
        }
        for id in &cut_off {
            if !nested.contains(id) && !stopped_direct_nested.contains(id) {
                self.fold_unawaited_nested_into_stop(id, false);
            }
        }
        self.stopped_nested
            .extend(nested.iter().cloned().chain(stopped_direct_nested));
        // A message from the parent puts a nested one in both sets.
        nested.retain(|id| !direct.contains(id));
        let mut killed: Vec<NativeSessionId> = direct.union(&nested).cloned().collect();
        sort_deepest_first(&mut killed, &self.subagent_parents);
        self.answered_since_told.retain(|id| !killed.contains(id));
        out.extend(killed.iter().map(stopped));
        LiveStopped {
            direct,
            nested,
            cut_off,
            re_cut_off,
            re_cut_off_watermark,
        }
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
            cut_off_nested: stopped.cut_off,
            cleared_cut_off_nested: BTreeSet::new(),
            re_cut_off_pending_clear: stopped.re_cut_off,
            re_cut_off_watermark: stopped.re_cut_off_watermark,
            seen_by_poll: false,
            had_live_step: self.live_step.is_some(),
        });
    }

    /// Records a call that live output finished.
    fn finish_live_call(&mut self, mut live: LiveCall, out: &mut Vec<AdapterOutput>) {
        let mut stopped = LiveStopped::default();
        let mut cleared_cut_off_nested = BTreeSet::new();
        let in_flight_cleared = self.in_flight_cleared_cut_off.remove(&live.call_id);
        if live.succeeded {
            if let Some(target) = live.call.stops() {
                stopped = self.stop_live_subagents(&target, out);
            }
            let recipient = live.call.recipient().map(NativeSessionId::new);
            let recipient_active = recipient
                .as_ref()
                .is_some_and(|id| self.started_subagents.contains(id) && !self.is_cut_off_live(id));
            if let Some(id) = recipient.as_ref() {
                if recipient_active {
                    self.running_subagents.insert(id.clone());
                    if is_nested(id, &self.subagent_parents) {
                        self.woken_for_idle_report.insert(id.clone());
                        if self.pending_cleared_cut_off_nested.contains(id)
                            && !self.cut_off_awaiting_ancestor_resume.contains(id)
                            && !self.has_popped_interrupt()
                            && !self
                                .in_flight_cleared_cut_off
                                .values()
                                .any(|ids| ids.contains(id))
                            && !self.unread_live.iter().any(|step| {
                                step.resumes(id)
                                    || step_resumes_ancestor_of(
                                        step,
                                        id,
                                        &self.subagent_parents,
                                        None,
                                    )
                                    || (step.seen_by_poll
                                        && !step.re_cut_off_pending_clear.contains(id)
                                        && (step.cut_off_nested.contains(id)
                                            || step.ends(id, &self.subagent_parents)))
                            })
                        {
                            self.remove_pending_cleared_cut_off(id);
                            cleared_cut_off_nested.insert(id.clone());
                        }
                    }
                } else if self.pending_clear_child_killed.contains(id) {
                    live.ignored_cut_off = true;
                }
            }
            if let Some(ids) = in_flight_cleared {
                for id in ids {
                    if self.remove_pending_cleared_cut_off(&id) {
                        cleared_cut_off_nested.insert(id);
                    }
                }
            }
        }
        self.unread_live.push_back(LiveStep {
            call: Some(live),
            prompt: None,
            stopped: stopped.direct,
            stopped_nested: stopped.nested,
            cut_off_nested: stopped.cut_off,
            cleared_cut_off_nested,
            re_cut_off_pending_clear: stopped.re_cut_off,
            re_cut_off_watermark: stopped.re_cut_off_watermark,
            seen_by_poll: false,
            had_live_step: false,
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

    /// Records that the parent transcript reached a run of the Subagent `id`.
    fn begin_run(&mut self, id: NativeSessionId) {
        // If a stop that live output already reported comes after this run (before any later
        // clear boundary for `id`), a later live stop isn't for it. A pre-interrupt left-out call
        // admitted via `interrupted_nested` belongs to before all of `unread_live` and is settled
        // immediately at the interrupt boundary. When a post-clear starter resume for `id` is
        // already ahead in `unread_live` (or `pending_cleared_cut_off_nested`), a pre-clear send
        // under a popped or pending pre-clear stop is already superseded and must not mutate state.
        let nested = is_nested(&id, &self.subagent_parents);
        let superseded_by_later_clear = nested
            && (self.last_cleared_cut_off(&id).is_some()
                || (self.pending_cleared_cut_off_nested.contains(&id)
                    && self.cut_off_nested.contains(&id)));
        // An earlier poll already read a later epoch's start or message of `id` from its starter,
        // so everything tracked for `id` belongs to that epoch. Only the stop of this one can
        // settle this run, and only while Steady hasn't been told how the later run ended: a late
        // `Stopped` must not replace its answer.
        if nested && self.cleared_after_parent_sends_from_prior_poll(&id) {
            if self.is_ignored_after_reached_stop(&id) {
                return;
            }
            if self.has_unreported_run(&id) {
                let parent_sends = self.parent_sends_for(&id);
                self.watermarks
                    .pre_run_watermarks
                    .entry(id)
                    .and_modify(|w| *w = (*w).min(parent_sends))
                    .or_insert(parent_sends);
                return;
            }
            if !superseded_by_later_clear {
                return;
            }
        }
        if superseded_by_later_clear
            && (!self.interrupted_nested.contains(&id)
                || self.has_pending_live_stop_before_clear(&id)
                || self.running_nested.contains(&id)
                || self.has_post_clear_nested_run(&id)
                || self.has_later_clear_and_stop(&id))
        {
            return;
        }
        if nested && let Some(starter) = self.subagent_parents.get(&id) {
            let was_running =
                self.running_nested.contains(&id) || self.transcript_running.contains(&id);
            let starter_answered = self.scratch.answered_in_poll.contains(starter);
            self.scratch
                .starter_answer_runs
                .entry(id.clone())
                .or_insert_with(|| StarterAnswerRuns::new(was_running))
                .begin_from_parent(starter_answered);
        }
        let resumed_from_idle = !superseded_by_later_clear && self.stopped_while_idle.remove(&id);
        if nested {
            self.woken_for_idle_report.insert(id.clone());
            self.scratch.woken_in_poll.insert(id.clone());
            if !superseded_by_later_clear {
                self.stale_for_starter_wake.remove(&id);
                self.clear_cut_off_awaiting_under(&id);
            }
        } else {
            self.stopped_by_interrupt_record.remove(&id);
            self.woken_for_idle_report.remove(&id);
            self.watermarks.direct_wake_watermarks.remove(&id);
            let marked_stale = self.mark_stopped_children_stale_for_wake(&id, false);
            if resumed_from_idle || marked_stale {
                self.clear_direct_unawaited_debt(&id);
            }
            self.clear_cut_off_awaiting_under(&id);
        }
        let pre_popped_interrupt = self.interrupted_nested.contains(&id)
            || (nested
                && !self.popped_interrupts.is_empty()
                && !self.popped_interrupt_awaiting_boundary
                && !superseded_by_later_clear
                && !self.cleared_after_parent_sends_from_prior_poll(&id));
        if pre_popped_interrupt && nested {
            self.interrupted_nested.insert(id.clone());
            self.insert_cut_off_nested(id.clone());
        }
        let mut keep_running = true;
        if !nested && self.has_popped_interrupt() && self.interrupted_subagents.contains(&id) {
            // Preserve `answered_since_told` for a direct Subagent whose pre-interrupt answer
            // replaced a popped live interrupt's `Stopped` ahead of a later left-out run in the
            // same interrupted Turn (including while `popped_interrupt_awaiting_boundary` is set
            // or a later Turn already queued a live stop).
            let has_later_live_stop = self.has_pending_live_stop(&id);
            if !has_later_live_stop && !superseded_by_later_clear {
                self.running_subagents.insert(id.clone());
            }
        } else if pre_popped_interrupt
            && nested
            && self.stopped_nested.contains(&id)
            && !self.scratch.messaged_with_start.contains_key(&id)
            && !self.has_post_clear_nested_run(&id)
        {
            let unawaited = self.take_all_unawaited_nested_answers(&id);
            let run = self.stopped_nested_run_mut(&id);
            run.balance -= unawaited as i64;
            run.begin_from_parent();
            keep_running = run.balance > 0;
        } else if pre_popped_interrupt || !self.has_pending_live_stop_before_clear(&id) {
            let has_later_live_stop = self.has_pending_live_stop(&id);
            if pre_popped_interrupt || has_later_live_stop {
                if !self.has_later_clear_and_stop(&id) {
                    self.answered_since_told.remove(&id);
                }
            } else {
                let preserve_unwalked_prior_epoch = nested
                    && self.is_prescanned_clear_epoch(&id, self.parent_sends_for(&id))
                    && self
                        .stopped_nested_runs
                        .get(&id)
                        .and_then(|run| run.stop_watermark)
                        .is_some_and(|w| w < self.parent_sends_for(&id));
                if !preserve_unwalked_prior_epoch {
                    self.clear_stopped_nested_tracking(&id);
                }
            }
            let answered_ahead = nested
                && !pre_popped_interrupt
                && !self.scratch.messaged_with_start.contains_key(&id)
                && self.take_unawaited_nested_answer(&id);
            if answered_ahead {
                keep_running = false;
                if !self.has_unread_live_resume(&id) {
                    self.running_subagents.remove(&id);
                }
            } else {
                if nested {
                    self.resumed_nested.insert(id.clone());
                }
                if !has_later_live_stop && !superseded_by_later_clear {
                    self.running_subagents.insert(id.clone());
                }
            }
        } else if nested
            && !self.scratch.messaged_with_start.contains_key(&id)
            && !self.has_post_clear_nested_run(&id)
        {
            let existing_from_earlier_epoch = self
                .stopped_nested_runs
                .get(&id)
                .and_then(|run| run.stop_watermark)
                .is_some_and(|w| w < self.parent_sends_for(&id));
            let was_stopped = !existing_from_earlier_epoch && self.stopped_nested.contains(&id);
            let was_running_nested = self.remove_running_nested(&id);
            let unawaited = self.take_all_unawaited_nested_answers(&id);
            let fallback = if was_stopped || was_running_nested {
                StoppedNestedRun::running_in_starter()
            } else {
                StoppedNestedRun {
                    balance: i64::from(self.transcript_running.contains(&id)),
                    is_awaited: false,
                    from_idle_starter_send: false,
                    post_clear: false,
                    stop_watermark: None,
                    run_watermark: None,
                }
            };
            if !was_stopped && !self.is_told_later_before_clear(&id) {
                self.answered_since_told.insert(id.clone());
            }
            self.stopped_nested.insert(id.clone());
            if existing_from_earlier_epoch {
                self.stopped_nested_runs.remove(&id);
            }
            let run = self
                .stopped_nested_runs
                .entry(id.clone())
                .or_insert(fallback);
            run.balance -= unawaited as i64;
            run.begin_from_parent();
            // An earlier poll already read this run's answer from the starter's transcript.
            keep_running = run.balance > 0;
        }
        self.scratch.note_resumed(&id);
        let parent_sends = self.parent_sends_for(&id);
        if let Some(count) = self.scratch.messaged_with_start.get_mut(&id) {
            count.begin_from_parent(parent_sends);
        }
        if keep_running {
            if nested
                && self
                    .watermarks
                    .held_answers_before_parent_send
                    .get(&id)
                    .and_then(|held| held.watermark)
                    .is_some_and(|w| self.parent_sends_for(&id) >= w)
            {
                self.scratch
                    .parent_resumed_after_held_watermark
                    .insert(id.clone());
            }
            self.transcript_running.insert(id);
        }
    }

    /// Whether a root message that `Parent` sends nested `id` at its current epoch does nothing: a
    /// reached stop cut `id` off, and its starter hasn't messaged it since, up to this epoch.
    fn is_ignored_after_reached_stop(&self, id: &NativeSessionId) -> bool {
        let sends = self.parent_sends_for(id);
        let Some(&stop_w) = self
            .confirmed_stop_watermarks(id)
            .range(..=sends)
            .next_back()
        else {
            return false;
        };
        !self
            .watermarks
            .delivery_watermarks
            .get(id)
            .is_some_and(|entries| {
                entries
                    .iter()
                    .any(|entry| (stop_w + 1..=sends).contains(&entry.required_sends))
            })
    }

    /// Whether the run that is tracked for nested `id` still works, was stopped without an answer,
    /// or has an answer that is held back.
    fn has_unreported_run(&self, id: &NativeSessionId) -> bool {
        self.running_nested.contains(id)
            || self
                .watermarks
                .held_answers_before_parent_send
                .contains_key(id)
            || self
                .stopped_nested_runs
                .get(id)
                .is_some_and(|run| run.balance > 0)
    }

    /// Whether a `kill` of the parent named `id` or one that it descends from.
    fn is_killed_or_under(&self, id: &NativeSessionId) -> bool {
        let is_killed = |id: &NativeSessionId| self.scratch.killed_by_name.contains(id);
        is_killed(id) || has_ancestor(id, &self.subagent_parents, is_killed)
    }

    /// Applies parent stops and resumes still in [`unread_live`](Self::unread_live) to the
    /// per-poll scratch state so child transcripts never treat pre-stop messages as resumes.
    fn note_unread_live_stops(&mut self) {
        let mut cut_off = self.cut_off_nested.clone();
        for id in &self.pending_cleared_cut_off_nested {
            let re_cut_off = self.pending_clear_child_killed.contains(id)
                || self
                    .popped_interrupts
                    .iter()
                    .any(|popped| popped.re_cut_off_pending_clear.contains(id));
            if !re_cut_off {
                cut_off.remove(id);
            }
        }
        let watermark_cleared: Vec<NativeSessionId> = self
            .watermarks
            .clear_watermarks
            .keys()
            .filter(|id| self.cleared_after_parent_sends(id))
            .cloned()
            .collect();
        for id in &watermark_cleared {
            let re_cut_off = self
                .popped_interrupts
                .iter()
                .any(|popped| popped.re_cut_off_watermark.contains(id));
            if !re_cut_off {
                cut_off.remove(id);
            }
        }
        for idx in 0..self.unread_live.len() {
            let step = &self.unread_live[idx];
            step.apply_cut_off(&mut cut_off);
            for id in &self.pending_cleared_cut_off_nested {
                if step.cut_off_nested.contains(id)
                    && !step.re_cut_off_pending_clear.contains(id)
                    && !self.pending_clear_child_killed.contains(id)
                {
                    cut_off.remove(id);
                }
            }
            for id in &watermark_cleared {
                if step.cut_off_nested.contains(id) && !step.re_cut_off_watermark.contains(id) {
                    cut_off.remove(id);
                }
            }
            let rest = self.unread_live.iter().skip(idx + 1);
            cut_off.extend(self.unread_child_starts_cut_off_by(step, rest));
            self.scratch
                .note_unread_live_step(step, &self.subagent_parents, &cut_off);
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
        suppressed_idle: &mut BTreeSet<NativeSessionId>,
    ) -> BTreeMap<NativeSessionId, AdapterRead> {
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
        let all_messaged: BTreeSet<NativeSessionId> = messaged
            .iter()
            .filter(|id| !own.contains(*id))
            .cloned()
            .collect();
        messaged.retain(|id| !own.contains(id) && !self.started_subagents.contains(id));
        let mut reads = BTreeMap::new();
        let has_nested_messaged = all_messaged
            .iter()
            .any(|id| is_nested(id, &self.subagent_parents));
        if messaged.is_empty() && !has_nested_messaged {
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
            let Ok(child_read) =
                reader.read_for_adapter(&conversation, after, &self.woken_for_idle_report)
            else {
                continue;
            };
            suppressed_idle.extend(child_read.notes.suppressed_idle.iter().cloned());
            let starter = self.subagent_parents.get(&conversation).cloned();
            let mut receipts = StarterReceiptTracker::new(starter, &child_read.notes);
            let mut sent_counts = child_read.notes.prior_sent_messages.clone();
            let mut open_sends: BTreeMap<ToolCallId, NativeSessionId> = BTreeMap::new();
            let mut open_stops: BTreeMap<ToolCallId, SubagentCall> = BTreeMap::new();
            let mut cleared_at: BTreeMap<NativeSessionId, BTreeSet<usize>> = BTreeMap::new();
            for step in child_read
                .events
                .chunk_by(|a, b| a.event.anchor == b.event.anchor)
            {
                receipts.advance(step, &child_read.notes);
                let watermark =
                    self.conversation_watermark(&conversation, parent, receipts.received);
                for SessionEvent { event, .. } in step {
                    match &event.kind {
                        EventKind::ToolCallStarted {
                            call_id,
                            tool_name,
                            input,
                            ..
                        } => {
                            if let Some(call) = SubagentCall::new(tool_name, input) {
                                if let Some(recipient) = call.recipient() {
                                    open_sends
                                        .insert(call_id.clone(), NativeSessionId::new(recipient));
                                } else if call.stops().is_some() {
                                    open_stops.insert(call_id.clone(), call);
                                }
                            }
                        }
                        EventKind::ToolCallFinished {
                            call_id,
                            status: ToolCallStatus::Completed,
                            ..
                        } => {
                            let recipient = open_sends.remove(call_id).or_else(|| {
                                self.child_transcript_send_calls
                                    .get(call_id)
                                    .filter(|(s, _)| s == &conversation)
                                    .map(|(_, r)| r.clone())
                            });
                            if let Some(recipient) = recipient
                                && self.subagent_parents.get(&recipient) == Some(&conversation)
                            {
                                let delivery = {
                                    let count = sent_counts.entry(recipient.clone()).or_default();
                                    *count += 1;
                                    *count
                                };
                                self.record_delivery_watermark(&recipient, delivery, watermark);
                                if all_messaged.contains(&recipient)
                                    && watermark > 0
                                    && self.is_ahead_of_parent(&recipient, watermark)
                                {
                                    cleared_at.entry(recipient).or_default().insert(watermark);
                                }
                            } else if let Some(call) = open_stops.remove(call_id).or_else(|| {
                                self.child_transcript_stop_calls
                                    .get(call_id)
                                    .filter(|(s, _)| s == &conversation)
                                    .map(|(_, c)| c.clone())
                            }) && let Some(target) = call.stops()
                            {
                                cleared_at.retain(|id, _| {
                                    self.subagent_parents.get(id) != Some(&conversation)
                                        || !target.names(id)
                                });
                            }
                        }
                        EventKind::SubagentStarted { subagent, .. } => {
                            let id = NativeSessionId::new(subagent.as_str());
                            self.subagent_parents
                                .insert(id.clone(), conversation.clone());
                            if watermark > 0 {
                                self.record_delivery_watermark(&id, 0, watermark);
                                if self.is_ahead_of_parent(&id, watermark) {
                                    self.watermarks
                                        .start_watermarks
                                        .insert(id.clone(), watermark);
                                    self.note_clear_watermark(&id, watermark);
                                }
                            }
                            if messaged.contains(&id) {
                                self.started_subagents.insert(id.clone());
                                self.scratch
                                    .messaged_with_start
                                    .insert(id.clone(), RunCount::default());
                                self.scratch.unread_child_starts.insert(id.clone());
                                self.woken_for_idle_report.insert(id.clone());
                                self.scratch.woken_in_poll.insert(id.clone());
                                let stop_watermarks = self.confirmed_stop_watermarks(&conversation);
                                let behind_stop = self.stop_watermark_covering(
                                    &conversation,
                                    receipts.starter_sends_needed(),
                                    watermark,
                                    &stop_watermarks,
                                );
                                if let Some(stop_w) = behind_stop {
                                    self.cut_off_for_stop_watermark(id.clone(), stop_w);
                                } else if !self.is_ahead_of_parent(&id, watermark)
                                    && has_ancestor(&id, &self.subagent_parents, |a| {
                                        self.stopped_subagents.contains(a)
                                            || self.cut_off_nested.contains(a)
                                            || self.stopped_while_idle.contains(a)
                                    })
                                {
                                    self.insert_cut_off_nested(id.clone());
                                }
                            }
                            queue.push_back(id);
                        }
                        _ => {}
                    }
                }
            }
            for (recipient, watermarks) in cleared_at {
                let prev = self
                    .watermarks
                    .clear_watermarks
                    .get(&recipient)
                    .copied()
                    .unwrap_or(0);
                self.scratch
                    .prescanned_clear_watermarks
                    .entry(recipient.clone())
                    .or_insert(prev);
                for w in watermarks {
                    self.note_clear_watermark(&recipient, w);
                }
            }
            reads.insert(conversation, child_read);
        }
        reads
    }

    /// Whether Steady was told that `id` stopped, at a step that the transcript hasn't reached.
    fn is_told_later(&self, id: &NativeSessionId) -> bool {
        self.unread_live.iter().any(|later| later.is_told(id))
    }

    /// Settles pre-interrupt runs tracked in `pre_run_watermarks` when a popped live interrupt is
    /// consumed, queuing `pre_interrupt_stopped` for any descendant not already told or overridden
    /// by `popped`.
    fn settle_pre_run_watermarks_for_popped(&mut self, popped: &PoppedInterrupt) {
        self.settle_pre_run_watermarks(
            |_, id| !popped.re_cut_off_watermark.contains(id),
            |id| popped.stopped_nested.contains(id),
        );
    }

    /// Settles pre-interrupt runs tracked in `pre_run_watermarks` when an unpopped live stop
    /// `step` is reached in `Parent`'s transcript (`!popping_interrupt`).
    fn settle_pre_run_watermarks_for_live_stop(&mut self, step: &LiveStep) {
        self.settle_pre_run_watermarks(
            |this, id| {
                step.ends(id, &this.subagent_parents) && !step.re_cut_off_watermark.contains(id)
            },
            |id| step.is_told(id),
        );
    }

    /// Settles the pre-interrupt runs in `pre_run_watermarks` that `is_ended` accepts, queuing a
    /// `Stopped` in `pre_interrupt_stopped` for each one that Steady wasn't told of.
    fn settle_pre_run_watermarks(
        &mut self,
        is_ended: impl Fn(&Self, &NativeSessionId) -> bool,
        is_told: impl Fn(&NativeSessionId) -> bool,
    ) {
        let targets: Vec<NativeSessionId> = self
            .watermarks
            .pre_run_watermarks
            .keys()
            .filter(|id| {
                is_ended(self, id)
                    && self.has_pre_interrupt_run(id)
                    && self.cleared_after_parent_sends_from_prior_poll(id)
            })
            .cloned()
            .collect();
        for id in targets {
            if is_told(&id) {
                self.watermarks.pre_run_watermarks.remove(&id);
            } else {
                self.preserve_watermarked_descendant(&id);
            }
        }
    }

    /// Does what `step`, just taken from [`unread_live`](Self::unread_live), did to the runs that
    /// the transcript has reached. Adds the stops that Steady doesn't know of, or no longer shows,
    /// to `finished`. When `popping_interrupt` is `false` (the parent transcript has reached or
    /// crossed `step`, rather than [`reach_interrupts`](Self::reach_interrupts) popping an unread
    /// interrupt ahead of the transcript), drops any stale `pending_cleared_cut_off_nested`
    /// entries recorded in `step.re_cut_off_pending_clear` before running stop accounting.
    fn reach_live_step(
        &mut self,
        mut step: LiveStep,
        finished: &mut Vec<Event>,
        killed_descendants: Option<&mut Vec<NativeSessionId>>,
        popping_interrupt: bool,
    ) -> Option<LiveCall> {
        if !popping_interrupt {
            let live_ended = self.scratch.live_ended;
            for id in &step.re_cut_off_pending_clear {
                self.drop_pending_cleared_cut_off(id);
            }
            for id in &step.re_cut_off_watermark {
                let max_epoch = if live_ended {
                    usize::MAX
                } else {
                    self.parent_sends_for(id)
                };
                self.clear_watermarks_through(id, max_epoch);
            }
        }
        if step.prompt.is_some() {
            for unread_prompts in self.pending_clear_unread_prompts.values_mut() {
                *unread_prompts = unread_prompts.saturating_sub(1);
            }
        }
        let parents = &self.subagent_parents;
        let mut ended: Vec<NativeSessionId> = self
            .transcript_running
            .extract_if(.., |id| step.ends(id, parents))
            .collect();
        sort_deepest_first(&mut ended, parents);
        for id in ended {
            self.resumed_nested.remove(&id);
            // Steady may know of this stop, or of one that live output reported for a later run,
            // or of a nested stop already emitted in this epoch while this step stayed in
            // `unread_live`.
            let stopped_in_current_epoch = self.stopped_nested.contains(&id)
                && self
                    .stopped_nested_runs
                    .get(&id)
                    .and_then(|run| run.stop_watermark)
                    .is_none_or(|w| w >= self.parent_sends_for(&id));
            let is_told = step.is_told(&id) || self.is_told_later(&id) || stopped_in_current_epoch;
            // An answer emitted since then replaced what Steady was told (or Steady was never
            // told).
            if self.answered_since_told.remove(&id) || !is_told {
                step.stopped.insert(id.clone());
                finished.push(stopped_event(&id));
            }
        }
        if step.is_stop() {
            if !popping_interrupt {
                if let Some(killed_descendants) = killed_descendants {
                    self.settle_running_nested_matching(
                        |this, id| step.ends(id, &this.subagent_parents) && !step.is_told(id),
                        true,
                        finished,
                        killed_descendants,
                    );
                }
                self.settle_pre_run_watermarks_for_live_stop(&step);
                self.stamp_stop_watermark(step.stopped.iter().chain(&step.stopped_nested));
            }
            let parents = &self.subagent_parents;
            let targets: Vec<NativeSessionId> = self
                .started_subagents
                .iter()
                .filter(|id| {
                    !self.scratch.unread_child_starts.contains(*id) && step.ends(id, parents)
                })
                .cloned()
                .collect();
            for id in targets {
                let nested = is_nested(&id, &self.subagent_parents);
                if !popping_interrupt && !nested {
                    self.record_stop_watermark(&id);
                    self.stamp_unstamped_stopped_nested_under(&id);
                }
                if !step.is_interrupt() && !nested {
                    self.stopped_by_interrupt_record.remove(&id);
                    self.woken_for_idle_report.remove(&id);
                }
                let answered_since = self.answered_since_told.contains(&id);
                if nested {
                    self.fold_unawaited_nested_into_stop(&id, step.is_told(&id) && !answered_since);
                }
                let nested_stopped_with_run = self.has_active_stopped_nested_run(&id);
                if step.is_told(&id) && !answered_since {
                    self.stopped_while_idle.remove(&id);
                } else if (!self.stopped_subagents.contains(&id)
                    || ((nested || step.is_told(&id)) && answered_since))
                    && !nested_stopped_with_run
                    && !self.is_told_later_before_clear(&id)
                    && !self.is_cleared_later(&id)
                {
                    self.stopped_while_idle.insert(id.clone());
                }
            }
        }
        for id in &step.cleared_cut_off_nested {
            let was_cut_off = self.cut_off_nested.remove(id)
                | self.interrupted_nested.remove(id)
                | self.remove_pending_cleared_cut_off(id);
            self.cut_off_awaiting_ancestor_resume.remove(id);
            self.finish_cleared_cut_off(id, was_cut_off && !step.cut_off_nested.contains(id));
        }
        let mut newly_cut_off: BTreeSet<NativeSessionId> = step.cut_off_nested.clone();
        newly_cut_off.extend(self.unread_child_starts_cut_off_by(&step, self.unread_live.iter()));
        if step.is_interrupt() {
            for id in &newly_cut_off {
                if !self.cut_off_nested.contains(id) {
                    self.interrupted_nested.insert(id.clone());
                }
            }
        }
        for id in &newly_cut_off {
            if !self.unread_live.iter().any(|later| later.resumes(id)) {
                self.running_subagents.remove(id);
            }
        }
        let resumed_direct_was_stopped = step.resumed().map(NativeSessionId::new).filter(|id| {
            !is_nested(id, &self.subagent_parents)
                && (self.stopped_subagents.contains(id)
                    || step
                        .cleared_cut_off_nested
                        .iter()
                        .any(|nested| has_ancestor(nested, &self.subagent_parents, |by| by == id)))
        });
        step.apply_to(
            &mut self.stopped_subagents,
            &mut self.cut_off_nested,
            &self.subagent_parents,
        );
        if let Some(id) = resumed_direct_was_stopped {
            self.clear_direct_unawaited_debt(&id);
        }
        for id in newly_cut_off {
            self.insert_cut_off_nested(id);
        }
        if let Some(live) = step.call.as_ref().filter(|live| live.succeeded) {
            self.scratch.note_parent_stop(&live.call);
            if let Some(id) = &live.started {
                self.scratch.note_resumed(id);
            }
        }
        if step.is_interrupt() {
            self.scratch.note_stop_all();
            self.interrupted_subagents
                .extend(step.stopped.iter().cloned());
        }
        for id in &step.cleared_cut_off_nested {
            self.scratch.note_resumed(id);
        }
        if let Some(id) = step.resumed().map(NativeSessionId::new)
            && self.started_subagents.contains(&id)
        {
            self.maybe_flush_pending_clear_for_send(&id);
            if !self.is_cut_off_in_transcript(&id) {
                self.begin_run(id);
            }
        }
        step.call
    }

    /// Reaches the live steps up to the one at `position`, and returns that one's call.
    fn reach_through(
        &mut self,
        position: usize,
        finished: &mut Vec<Event>,
        mut killed_descendants: Option<&mut Vec<NativeSessionId>>,
        popping_interrupt: bool,
    ) -> Option<LiveCall> {
        let mut call = None;
        for _ in 0..=position {
            let step = self.unread_live.pop_front()?;
            call = self.reach_live_step(
                step,
                finished,
                killed_descendants.as_deref_mut(),
                popping_interrupt,
            );
        }
        call
    }

    /// Settles pre-interrupt runs under the first `count` popped live interrupts, consumes those
    /// popped interrupts (stamping `stop_watermark` and recording confirmed parent stop
    /// watermarks), and clears `interrupted_subagents` (and `popped_interrupt_awaiting_boundary`
    /// when `clear_awaiting_boundary` is `true`).
    fn drain_popped_interrupts(
        &mut self,
        count: usize,
        clear_awaiting_boundary: bool,
        finished: &mut Vec<Event>,
        killed_descendants: &mut Vec<NativeSessionId>,
    ) {
        self.settle_popped_interrupt(true, finished, killed_descendants);
        self.settle_interrupted_nested(finished, killed_descendants);
        let drain_count = count.min(self.popped_interrupts.len());
        if drain_count > 0 {
            let drained: Vec<PoppedInterrupt> =
                self.popped_interrupts.drain(..drain_count).collect();
            for popped in drained {
                self.settle_pre_run_watermarks_for_popped(&popped);
                self.consume_popped_interrupt(popped);
            }
            self.record_stop_watermark_for_all_direct();
        }
        if clear_awaiting_boundary {
            self.popped_interrupt_awaiting_boundary = false;
        }
        self.clear_interrupted_subagents();
    }

    /// Crosses a post-interrupt boundary at `position` in [`unread_live`](Self::unread_live):
    /// settles pre-interrupt left-out nested runs, clears any popped interrupt state and stale
    /// `re_cut_off_pending_clear` deferrals before reaching `position`, reaches `position`
    /// (dropping any unpopped interrupt's `re_cut_off_pending_clear` in chronological order), and
    /// clears any newly reached interrupt state and settles remaining `interrupted_nested` runs
    /// afterward.
    fn reach_boundary_through(
        &mut self,
        position: usize,
        finished: &mut Vec<Event>,
        killed_descendants: &mut Vec<NativeSessionId>,
    ) -> Option<LiveCall> {
        self.drain_popped_interrupts(
            self.popped_interrupts.len(),
            true,
            finished,
            killed_descendants,
        );
        let live = self.reach_through(position, finished, Some(killed_descendants), false);
        self.clear_interrupted_subagents();
        self.settle_interrupted_nested(finished, killed_descendants);
        live
    }

    /// Moves past the live report of a call that ended with `status` in the parent transcript, and
    /// returns it. There is none for a call that live output left out, or if the process ended
    /// first.
    fn pass_live_call(
        &mut self,
        call: &SubagentCall,
        status: ToolCallStatus,
        finished: &mut Vec<Event>,
        killed_descendants: &mut Vec<NativeSessionId>,
    ) -> Option<LiveCall> {
        let position = self
            .unread_live
            .iter()
            .position(|live| live.reports(call, status))?;
        self.reach_boundary_through(position, finished, killed_descendants)
    }

    /// Moves past the live step of a prompt that the parent transcript holds, reaching any
    /// interrupts of earlier Turns before that prompt and returning whether passing it crossed an
    /// interrupt boundary. First matches prompts recorded in `popped_interrupts[*].preceding_prompts`
    /// without crossing later interrupts. Otherwise matches `unread_live` before the next unread
    /// call only when no unpassed `preceding_prompts` entry remains ahead in
    /// `pending_parent_prompts`, and only while `repeats_ahead` (see
    /// [`count_repeats_ahead`](Self::count_repeats_ahead)) is less than the number of live prompts
    /// of the same text before that call. So a delayed prompt or steer does not steal the only
    /// live step of a later one, while repeated prompts match in order, even across interrupts
    /// that the transcript has no record of. `just_handled_interrupt` is `true` when this prompt's
    /// own step just consumed the interrupt via `handle_transcript_interrupt`.
    fn pass_prompt(
        &mut self,
        text: &str,
        repeats_ahead: usize,
        just_handled_interrupt: bool,
        finished: &mut Vec<Event>,
        killed_descendants: &mut Vec<NativeSessionId>,
    ) -> bool {
        let matched_popped =
            self.popped_interrupts
                .iter()
                .enumerate()
                .find_map(|(idx, interrupt)| {
                    interrupt
                        .preceding_prompts
                        .iter()
                        .position(|prompt| prompt == text)
                        .map(|pos| (idx, pos))
                });
        let mut crossed_interrupt = false;
        if let Some((idx, pos)) = matched_popped {
            if idx > 0 {
                self.drain_popped_interrupts(idx, false, finished, killed_descendants);
                crossed_interrupt = true;
            }
            if let Some(front) = self.popped_interrupts.front_mut() {
                front.preceding_prompts.drain(..=pos);
            }
        } else {
            let has_unpassed_popped_prompt = self.popped_interrupts.iter().any(|interrupt| {
                interrupt
                    .preceding_prompts
                    .iter()
                    .any(|prompt| self.scratch.pending_parent_prompts.contains_key(prompt))
            });
            if !has_unpassed_popped_prompt
                && let Some(position) = self
                    .unread_live
                    .iter()
                    .take_while(|step| step.call.is_none())
                    .position(|step| step.prompt.as_deref() == Some(text))
            {
                let crosses_interrupt = !self.popped_interrupts.is_empty()
                    || self
                        .unread_live
                        .iter()
                        .take(position)
                        .any(LiveStep::is_interrupt)
                    || (self.popped_interrupt_awaiting_boundary && !just_handled_interrupt);
                let leading_live_matches = self
                    .unread_live
                    .iter()
                    .take_while(|step| step.call.is_none())
                    .filter(|step| step.prompt.as_deref() == Some(text))
                    .count();
                if repeats_ahead < leading_live_matches {
                    self.reach_boundary_through(position, finished, killed_descendants);
                    return crosses_interrupt;
                }
            }
        }
        if self.popped_interrupt_awaiting_boundary {
            crossed_interrupt = true;
            self.popped_interrupt_awaiting_boundary = false;
            self.clear_interrupted_subagents();
            if self.popped_interrupts.is_empty() {
                self.settle_interrupted_nested(finished, killed_descendants);
            }
        }
        crossed_interrupt
    }

    /// How many prompts with the text `text` the parent transcript holds in `later`, the steps
    /// after the current one, before the result of the next unread live call. `open_calls` are the
    /// calls from the steps up to the current one.
    fn count_repeats_ahead(
        &self,
        text: &str,
        later: &[&[SessionEvent]],
        open_calls: &BTreeMap<ToolCallId, SubagentCall>,
    ) -> usize {
        let next_live_call = self.unread_live.iter().find(|step| step.call.is_some());
        let mut later_calls = BTreeMap::new();
        let mut repeats = 0;
        for event in later.iter().copied().flatten() {
            match &event.event.kind {
                EventKind::UserMessage { content, .. } if user_message_prompt(content) == text => {
                    repeats += 1;
                }
                EventKind::ToolCallStarted {
                    call_id,
                    tool_name,
                    input,
                    ..
                } => {
                    if let Some(call) = SubagentCall::new(tool_name, input) {
                        later_calls.insert(call_id, call);
                    }
                }
                EventKind::ToolCallFinished {
                    call_id, status, ..
                } => {
                    if let Some(call) = later_calls.get(call_id).or_else(|| open_calls.get(call_id))
                        && next_live_call.is_some_and(|live| live.reports(call, *status))
                    {
                        break;
                    }
                }
                _ => {}
            }
        }
        repeats
    }

    /// Reaches the interrupts that no unread call comes before, at the end of a read of the parent
    /// transcript. No step in it is their counterpart. The prompts before them are recorded with
    /// each popped interrupt so an earlier Turn's transcript-only interrupt cannot consume a later
    /// Turn's popped interrupt before its prompt is passed.
    fn reach_interrupts(&mut self, finished: &mut Vec<Event>) {
        while let Some(position) = self
            .unread_live
            .iter()
            .position(|step| step.prompt.is_none())
            && self.unread_live[position].is_interrupt()
        {
            let preceding_prompts: VecDeque<String> = self
                .unread_live
                .iter()
                .take(position)
                .filter_map(|step| step.prompt.clone())
                .collect();
            let re_cut_off_pending_clear =
                self.unread_live[position].re_cut_off_pending_clear.clone();
            let re_cut_off_watermark = self.unread_live[position].re_cut_off_watermark.clone();
            let had_live_step = self.unread_live[position].had_live_step;
            let mut stopped_nested: BTreeSet<NativeSessionId> = self.unread_live[position]
                .stopped
                .iter()
                .chain(&self.unread_live[position].stopped_nested)
                .filter(|id| is_nested(id, &self.subagent_parents))
                .cloned()
                .collect();
            let finished_before = finished.len();
            self.reach_through(position, finished, None, true);
            for event in &finished[finished_before..] {
                if let Some(id) = stopped_subagent(event)
                    && is_nested(&id, &self.subagent_parents)
                {
                    stopped_nested.insert(id);
                }
            }
            self.popped_interrupts.push_back(PoppedInterrupt {
                preceding_prompts,
                re_cut_off_pending_clear,
                re_cut_off_watermark,
                had_live_step,
                stopped_nested,
            });
        }
    }

    /// Whether the next popped live interrupt has no remaining preceding prompts to pass first.
    fn has_ready_popped_interrupt(&self) -> bool {
        self.popped_interrupts
            .front()
            .is_some_and(|interrupt| interrupt.preceding_prompts.is_empty())
    }

    /// Whether the parent transcript is currently inside an already-popped (or consumed) live
    /// interrupt whose post-interrupt boundary has not been crossed yet.
    fn in_popped_interrupt(&self) -> bool {
        self.popped_interrupt_awaiting_boundary || self.has_ready_popped_interrupt()
    }

    /// Whether any live Turn interrupt popped before the parent transcript reached it is still
    /// pending (including one with preceding prompts yet to pass, or awaiting its post-interrupt
    /// boundary).
    fn has_popped_interrupt(&self) -> bool {
        !self.popped_interrupts.is_empty() || self.popped_interrupt_awaiting_boundary
    }

    /// Whether `id` was stopped by an interrupt whose pre-interrupt answers may still flush in
    /// the parent transcript before the post-interrupt boundary.
    fn allows_pre_interrupt_answer(&self, id: &NativeSessionId) -> bool {
        self.interrupted_subagents.contains(id) || self.stopped_by_interrupt_record.contains(id)
    }

    /// Clears `stopped_by_interrupt_record` and drops any direct-Subagent idle-report exemption
    /// preserved across a transcript interrupt record.
    fn clear_stopped_by_interrupt_record(&mut self) {
        for id in std::mem::take(&mut self.stopped_by_interrupt_record) {
            if !is_nested(&id, &self.subagent_parents) {
                self.woken_for_idle_report.remove(&id);
            }
        }
    }

    /// Clears `interrupted_subagents` and `stopped_by_interrupt_record` at a post-interrupt
    /// boundary and drops any direct-Subagent idle-report exemption (and `answered_since_told`
    /// when no later unread live stop tells Steady about `id`) that belonged to the ended
    /// pre-interrupt window.
    fn clear_interrupted_subagents(&mut self) {
        self.clear_stopped_by_interrupt_record();
        for id in std::mem::take(&mut self.interrupted_subagents) {
            if !is_nested(&id, &self.subagent_parents) {
                self.woken_for_idle_report.remove(&id);
                if !self.is_told_later(&id) {
                    self.answered_since_told.remove(&id);
                }
            }
        }
    }

    /// Ends parent-resumed runs under `id` when a transcript shows a new stop of `id`, cleaning
    /// up any entries already superseded by a later clear boundary and returning the starter-idle
    /// descendants whose parent-resumed run is still active (`is_awaited: false`).
    fn end_resumed_under(&mut self, id: &NativeSessionId) -> Vec<NativeSessionId> {
        let extracted: Vec<NativeSessionId> = self
            .resumed_nested
            .iter()
            .filter(|nested| {
                has_ancestor(nested, &self.subagent_parents, |by| by == id)
                    && !self.started_after_parent_sends(nested)
            })
            .cloned()
            .collect();
        for nested in &extracted {
            self.resumed_nested.remove(nested);
        }
        let mut active = Vec::new();
        for nested in extracted {
            if self.is_cleared_later(&nested) {
                self.transcript_running.remove(&nested);
                if !self.has_unread_live_resume(&nested) {
                    self.running_subagents.remove(&nested);
                }
                continue;
            }
            if self.cleared_after_parent_sends_from_prior_poll(&nested) {
                if self.transcript_running.contains(&nested) {
                    active.push(nested);
                }
                continue;
            }
            if self.transcript_running.contains(&nested) && !self.running_nested.contains(&nested) {
                active.push(nested);
            }
        }
        active
    }

    /// Records that a child transcript stopped `id`, settling any already-known running or
    /// parent-resumed descendants below `id` (skipping `messaged_with_start`, which post-loop
    /// `under_stopped` handles) and marking `id` stopped for the remainder of the poll.
    fn record_child_stop(
        &mut self,
        id: &NativeSessionId,
        target_was_running: bool,
        stopped_in_poll: &mut BTreeSet<NativeSessionId>,
        stopped_by_child: &mut BTreeSet<NativeSessionId>,
        stopped_by_parent: &BTreeSet<NativeSessionId>,
        killed_descendants: &mut Vec<NativeSessionId>,
    ) {
        let ended_resumed: Vec<NativeSessionId> = self
            .end_resumed_under(id)
            .into_iter()
            .filter(|nested| !self.scratch.messaged_with_start.contains_key(nested))
            .collect();
        let parents = &self.subagent_parents;
        let starter_running: Vec<NativeSessionId> = self
            .running_nested
            .extract_if(.., |nested| {
                !self.scratch.messaged_with_start.contains_key(nested)
                    && has_ancestor(nested, parents, |ancestor| ancestor == id)
            })
            .collect();
        for desc in &starter_running {
            self.watermarks.running_nested_watermarks.remove(desc);
        }
        let live_running: Vec<NativeSessionId> = self
            .running_subagents
            .iter()
            .filter(|nested| {
                !self.scratch.messaged_with_start.contains_key(*nested)
                    && !starter_running.contains(*nested)
                    && !ended_resumed.contains(*nested)
                    && self.has_unread_live_resume(nested)
                    && has_ancestor(nested, parents, |ancestor| ancestor == id)
            })
            .cloned()
            .collect();
        for desc in &starter_running {
            self.stopped_nested_runs
                .insert(desc.clone(), StoppedNestedRun::running_in_starter());
        }
        for desc in ended_resumed.iter().chain(&live_running) {
            self.stopped_nested_runs
                .insert(desc.clone(), StoppedNestedRun::running_from_parent());
        }
        let mut descendants = starter_running;
        descendants.extend(ended_resumed);
        descendants.extend(live_running);
        self.drop_stopped_nested(&descendants);
        let started_descs = self.started_descendants(id);
        for desc in &started_descs {
            if self.scratch.unread_child_starts.contains(desc)
                || self.has_later_clear_and_stop(desc)
            {
                continue;
            }
            let desc_was_running = descendants.contains(desc);
            self.fold_unawaited_nested_into_stop(
                desc,
                desc_was_running || stopped_by_parent.contains(desc),
            );
            self.mark_nested_stopped_while_idle(desc.clone(), stopped_by_parent.contains(desc));
        }
        self.record_child_cut_off(id.clone(), target_was_running);
        for desc in started_descs {
            let desc_was_running = descendants.contains(&desc);
            self.record_child_cut_off(desc, desc_was_running);
        }
        for desc in descendants {
            stopped_in_poll.insert(desc.clone());
            if !stopped_by_parent.contains(&desc) && !killed_descendants.contains(&desc) {
                killed_descendants.push(desc);
            }
        }
        stopped_in_poll.insert(id.clone());
        stopped_by_child.insert(id.clone());
    }

    /// Drops `nested` from active tracking and queues their `Stopped` events into
    /// `parent_finished` (for `messaged_with_start` entries whose start is still unread in this
    /// poll) or `killed_descendants` (for already-started descendants), skipping any already
    /// recorded in `parent_finished`.
    fn queue_stopped_parent_descendants(
        &mut self,
        nested: Vec<NativeSessionId>,
        parent_finished: &mut Vec<Event>,
        killed_descendants: &mut Vec<NativeSessionId>,
    ) {
        if nested.is_empty() {
            return;
        }
        self.drop_stopped_nested(&nested);
        // This poll still has to emit the start and the earlier answers of some, and then
        // their stop. Skip any descendant that an earlier live step in this poll already
        // recorded as stopped in `parent_finished`.
        let (mut unread, read): (Vec<_>, Vec<_>) = nested
            .into_iter()
            .filter(|nested| {
                !parent_finished
                    .iter()
                    .any(|event| stopped_subagent(event).as_ref() == Some(nested))
            })
            .partition(|id| self.scratch.messaged_with_start.contains_key(id));
        sort_deepest_first(&mut unread, &self.subagent_parents);
        parent_finished.extend(unread.iter().map(stopped_event));
        for desc in read {
            if !killed_descendants.contains(&desc) {
                killed_descendants.push(desc);
            }
        }
    }

    /// Whether `id` is currently in `stopped_nested` with an unanswered stopped run (either
    /// Steady was told and no answer replaced it yet, or its remaining pre-stop run balance is
    /// still positive).
    fn has_active_stopped_nested_run(&self, id: &NativeSessionId) -> bool {
        self.stopped_nested.contains(id)
            && (!self.answered_since_told.contains(id)
                || self
                    .stopped_nested_runs
                    .get(id)
                    .is_some_and(|run| run.balance > 0))
    }

    /// Toggles `stopped_while_idle` for a nested Subagent reached by a stop: removes it when
    /// `already_stopped` or already tracked with an active stopped nested run, otherwise inserts
    /// it.
    fn mark_nested_stopped_while_idle(&mut self, id: NativeSessionId, already_stopped: bool) {
        if already_stopped || self.has_active_stopped_nested_run(&id) {
            self.stopped_while_idle.remove(&id);
        } else {
            self.stopped_while_idle.insert(id);
        }
    }

    /// Whether a live stop in `unread_live` already reported `id` as stopped before any unread
    /// live `send_message` resumed `id`.
    fn is_stopped_before_resume(&self, id: &NativeSessionId) -> bool {
        self.unread_live
            .iter()
            .take_while(|live| !live.resumes(id))
            .any(|live| live.stopped.contains(id))
    }

    /// Applies a transcript-only stop to direct Subagent `id` when no unread live stop before a
    /// later resume already reported it. Stops `transcript_running` (preserving `running_subagents`
    /// when `stop.resumed_later` is true), or records `stopped_while_idle` when
    /// `stop.record_while_idle` is true. Keeps `woken_for_idle_report` when
    /// `stop.preserve_woken_for_idle_report` is true (for a transcript interrupt record).
    fn stop_direct_subagent(
        &mut self,
        id: NativeSessionId,
        stop: DirectStop,
        parent_finished: &mut Vec<Event>,
    ) {
        self.stopped_subagents.insert(id.clone());
        if !stop.preserve_woken_for_idle_report {
            self.woken_for_idle_report.remove(&id);
        }
        if self.transcript_running.remove(&id) {
            self.stopped_while_idle.remove(&id);
            if !stop.resumed_later {
                self.running_subagents.remove(&id);
            }
            if !stop.already_told {
                parent_finished.push(stopped_event(&id));
            }
        } else if !stop.resumed_later && self.running_subagents.remove(&id) {
            self.stopped_while_idle.remove(&id);
            if !stop.already_told {
                parent_finished.push(stopped_event(&id));
            }
        } else if stop.record_while_idle {
            self.stopped_while_idle.insert(id.clone());
        }
    }

    /// Ends the exemption of `ancestor`'s descendants in `interrupted_nested` when a transcript stop
    /// of `ancestor` is reached. A root message that only reached a run whose stop Steady was
    /// already told of leaves nothing running.
    fn drop_interrupted_under(&mut self, ancestor: &NativeSessionId) {
        let parents = &self.subagent_parents;
        let dropped: Vec<NativeSessionId> = self
            .interrupted_nested
            .extract_if(.., |nested| {
                has_ancestor(nested, parents, |by| by == ancestor)
            })
            .collect();
        for id in dropped {
            if self.stopped_nested.contains(&id) && !self.answered_since_told.contains(&id) {
                self.transcript_running.remove(&id);
            }
        }
    }

    /// Records that the parent transcript stopped `id` (or that a stop call left out by live
    /// output targeted it), ending any running or parent-resumed Subagents below it. `is_kill` is
    /// `true` when this stop comes from a `manage_subagents` `kill`/`kill_all` step rather than a
    /// Turn interrupt notice, so a later unread Turn interrupt does not hijack it.
    fn stop_parent_subagent(
        &mut self,
        id: NativeSessionId,
        is_kill: bool,
        parent_finished: &mut Vec<Event>,
        killed_descendants: &mut Vec<NativeSessionId>,
    ) {
        let resumed_later = self.unread_live.iter().any(|live| live.resumes(&id));
        let stopped_before_resume = self.is_stopped_before_resume(&id);
        let has_unread_stop_before_resume = !is_kill && self.has_unread_stop_before_resume(&id);
        let was_already_stopped = self.stopped_subagents.contains(&id);
        self.record_stop_watermark(&id);
        self.stopped_subagents.insert(id.clone());
        self.stopped_by_interrupt_record.remove(&id);
        self.woken_for_idle_report.remove(&id);
        let ended_resumed = self.end_resumed_under(&id);
        // Live output emitted the stop of anything it knew to be running, so this is left only
        // for a stop it didn't report, such as when the process ended or live output skipped it.
        if !stopped_before_resume && !has_unread_stop_before_resume {
            let was_interrupted = self.interrupted_subagents.remove(&id);
            let in_popped_interrupt = self.in_popped_interrupt();
            if !in_popped_interrupt {
                self.cut_off_descendants(&id);
            } else {
                self.drop_interrupted_under(&id);
            }
            if !in_popped_interrupt {
                for desc in self.started_descendants(&id) {
                    if self.started_after_parent_sends(&desc) {
                        self.scratch.note_resumed(&desc);
                    } else if self.cleared_after_parent_sends_from_prior_poll(&desc) {
                        self.preserve_watermarked_descendant(&desc);
                    }
                }
            }
            let starter_running: Vec<NativeSessionId> = self
                .running_nested
                .iter()
                .filter(|nested| {
                    has_ancestor(nested, &self.subagent_parents, |ancestor| ancestor == &id)
                        && !self.is_cleared_later(nested)
                        && !self.started_after_parent_sends(nested)
                        && !self.cleared_after_parent_sends_from_prior_poll(nested)
                })
                .cloned()
                .collect();
            for desc in &starter_running {
                let stop_watermark = self.stop_watermark_of_running(desc);
                self.remove_running_nested(desc);
                self.watermarks.pre_run_watermarks.remove(desc);
                if !self.scratch.messaged_with_start.contains_key(desc) {
                    let mut run = StoppedNestedRun::running_in_starter();
                    run.stop_watermark = Some(stop_watermark);
                    self.stopped_nested_runs.insert(desc.clone(), run);
                    self.fold_unawaited_nested_into_stop(desc, true);
                }
            }
            let mut settled_resumed = Vec::new();
            for desc in ended_resumed {
                if self.cleared_after_parent_sends_from_prior_poll(&desc) {
                    self.stop_watermarked_resumed_nested(desc, false);
                    continue;
                }
                if self.is_cleared_later(&desc) {
                    self.transcript_running.remove(&desc);
                    if !self.has_unread_live_resume(&desc) {
                        self.running_subagents.remove(&desc);
                    }
                    continue;
                }
                self.watermarks.pre_run_watermarks.remove(&desc);
                if !self.scratch.messaged_with_start.contains_key(&desc)
                    && !self.has_later_clear_and_stop(&desc)
                {
                    let mut run = StoppedNestedRun::running_from_parent();
                    run.stop_watermark = Some(self.parent_sends_for(&id));
                    self.stopped_nested_runs.insert(desc.clone(), run);
                    self.fold_unawaited_nested_into_stop(&desc, true);
                }
                settled_resumed.push(desc);
            }
            let mut nested = starter_running;
            nested.extend(settled_resumed);
            self.queue_stopped_parent_descendants(nested, parent_finished, killed_descendants);
            if !in_popped_interrupt {
                for desc in self.started_descendants(&id) {
                    if self.scratch.unread_child_starts.contains(&desc)
                        || self.is_cleared_later(&desc)
                        || self.started_after_parent_sends(&desc)
                        || self.cleared_after_parent_sends_from_prior_poll(&desc)
                    {
                        continue;
                    }
                    let sends = self.parent_sends_for(&id);
                    self.stamp_parent_stop_for_stopped_nested(&desc, sends);
                    self.fold_unawaited_nested_into_stop(&desc, false);
                    self.mark_nested_stopped_while_idle(desc, false);
                }
            }
            let woken_after_sends = self
                .watermarks
                .direct_wake_watermarks
                .get(&id)
                .is_some_and(|&w| self.is_ahead_of_parent(&id, w));
            if woken_after_sends && !in_popped_interrupt {
                self.transcript_running.remove(&id);
                if !was_already_stopped {
                    self.stopped_while_idle.insert(id);
                }
                return;
            }
            let already_told = self.has_popped_interrupt()
                && was_interrupted
                && !self.answered_since_told.remove(&id);
            self.stop_direct_subagent(
                id,
                DirectStop {
                    resumed_later,
                    record_while_idle: !was_already_stopped && !in_popped_interrupt,
                    already_told,
                    preserve_woken_for_idle_report: false,
                },
                parent_finished,
            );
        } else {
            self.drop_interrupted_under(&id);
            if !stopped_before_resume
                && !was_already_stopped
                && !self.in_popped_interrupt()
                && !self.transcript_running.contains(&id)
                && (resumed_later || !self.running_subagents.contains(&id))
            {
                self.stopped_while_idle.insert(id.clone());
            }
            let mut settled = Vec::new();
            for desc in ended_resumed {
                if self.cleared_after_parent_sends_from_prior_poll(&desc) {
                    self.stop_watermarked_resumed_nested(desc, true);
                    continue;
                }
                if self.is_cleared_later(&desc) {
                    self.transcript_running.remove(&desc);
                    if !self.has_unread_live_resume(&desc) {
                        self.running_subagents.remove(&desc);
                    }
                    continue;
                }
                if self.settle_or_defer_nested_stop(
                    desc.clone(),
                    StoppedNestedRun::running_from_parent(),
                    &mut settled,
                ) {
                    if !self.is_cleared_later(&desc) {
                        self.running_subagents.remove(&desc);
                    }
                    self.insert_cut_off_nested(desc);
                }
            }
            self.queue_stopped_parent_descendants(settled, parent_finished, killed_descendants);
        }
    }

    /// Defers a stopped nested run to a pending unread live stop preceding any clear boundary for
    /// `id` if one exists, or records its pre-stop run count (without overwriting a post-clear
    /// live stop's accounting) and queues it in `settled` to emit `Stopped` now. Returns `true`
    /// when queued into `settled`.
    fn settle_or_defer_nested_stop(
        &mut self,
        id: NativeSessionId,
        mut run: StoppedNestedRun,
        settled: &mut Vec<NativeSessionId>,
    ) -> bool {
        if self
            .watermarks
            .held_answers_before_parent_send
            .contains_key(&id)
            && let Some(tracked) = self.stopped_nested_runs.get(&id)
        {
            // The held answer still has to end the run that it belongs to.
            run.balance = run.balance.max(tracked.balance);
        }
        if self.has_pending_live_stop_before_clear(&id) {
            if !self.scratch.messaged_with_start.contains_key(&id)
                && !self.has_post_clear_nested_run(&id)
                && !self.has_later_clear_and_stop(&id)
            {
                let told_steady = self.is_told_later_before_clear(&id);
                self.record_stopped_nested(id, run, told_steady);
            }
            false
        } else {
            if !self.scratch.messaged_with_start.contains_key(&id)
                && !self.has_later_clear_and_stop(&id)
            {
                self.stopped_nested_runs.insert(id.clone(), run);
            }
            settled.push(id);
            true
        }
    }

    /// Settles pre-interrupt left-out `send_message` runs from `interrupted`, deferring to a
    /// pending live stop ahead of any clear boundary. When `keep_cleared` is `true`, entries that
    /// have a later clear without a post-clear run are skipped without removing them from
    /// `transcript_running`.
    fn settle_interrupted_nested_entries(
        &mut self,
        interrupted: impl IntoIterator<Item = NativeSessionId>,
        keep_cleared: bool,
        parent_finished: &mut Vec<Event>,
        killed_descendants: &mut Vec<NativeSessionId>,
    ) {
        let mut settled = Vec::new();
        for id in interrupted {
            if !self.transcript_running.contains(&id) {
                if !self.is_cleared_later(&id)
                    && !self.cleared_after_parent_sends_from_prior_poll(&id)
                {
                    self.resumed_nested.remove(&id);
                }
                continue;
            }
            if self.running_nested.contains(&id) {
                continue;
            }
            if self.is_cleared_later(&id) {
                if self.has_post_clear_nested_run(&id) || self.has_later_clear_and_stop(&id) {
                    self.transcript_running.remove(&id);
                    self.resumed_nested.remove(&id);
                } else if !keep_cleared {
                    self.settle_or_defer_nested_stop(
                        id,
                        StoppedNestedRun::running_from_parent(),
                        &mut settled,
                    );
                }
                continue;
            }
            if self.stopped_nested.contains(&id) && !self.answered_since_told.remove(&id) {
                self.transcript_running.remove(&id);
                self.resumed_nested.remove(&id);
                continue;
            }
            self.settle_or_defer_nested_stop(
                id,
                StoppedNestedRun::running_from_parent(),
                &mut settled,
            );
        }
        self.queue_stopped_parent_descendants(settled, parent_finished, killed_descendants);
    }

    /// Settles any pre-interrupt left-out `send_message` runs tracked in
    /// [`interrupted_nested`](Self::interrupted_nested) when the parent transcript crosses the
    /// interrupt boundary (`TurnFinished(Interrupted)`, `pass_prompt`, or `pass_live_call`),
    /// deferring only to a pending live stop that precedes any `cleared_cut_off_nested` boundary.
    fn settle_interrupted_nested(
        &mut self,
        parent_finished: &mut Vec<Event>,
        killed_descendants: &mut Vec<NativeSessionId>,
    ) {
        let interrupted = std::mem::take(&mut self.interrupted_nested);
        self.settle_interrupted_nested_entries(
            interrupted,
            false,
            parent_finished,
            killed_descendants,
        );
    }

    /// Records idle direct Subagents under a popped live interrupt in `stopped_while_idle`, so
    /// unread pre-interrupt nested work under them is still treated as pre-stop (including across
    /// split polls where a pre-interrupt resume+answer ran before
    /// `PoppedInterrupt::preceding_prompts` was passed).
    fn record_idle_direct_under_popped_interrupt(&mut self) {
        let candidates: Vec<NativeSessionId> = self
            .started_subagents
            .iter()
            .filter(|id| {
                !is_nested(id, &self.subagent_parents)
                    && !self.transcript_running.contains(*id)
                    && !self.stopped_subagents.contains(*id)
                    && !self.scratch.unread_child_starts.contains(*id)
                    && !self.is_told_later_before_clear(id)
                    && !self.unread_live.iter().any(|step| {
                        step.call.as_ref().and_then(|live| live.started.as_ref()) == Some(*id)
                    })
            })
            .cloned()
            .collect();
        for id in candidates {
            self.stopped_while_idle.insert(id);
        }
    }

    /// Settles pre-stop `running_nested` entries matching `matches` (not protected by a later clear
    /// or post-watermark/unresolved start or clear) when a popped or unpopped live stop is reached
    /// or crossed. When `stamp_watermark` is `true` (at or crossing the stop's parent transcript
    /// boundary), stamps `stop_watermark` with `parent_sends_for(top)`; when `false` (settling
    /// ahead of an unconsumed `popped_interrupts[0]`), leaves `stop_watermark` unstamped and adds
    /// the descendant to `popped_interrupts[0].stopped_nested` so `consume_popped_interrupt`
    /// stamps the true watermark once `Parent` reaches the interrupt.
    fn settle_running_nested_matching(
        &mut self,
        matches: impl Fn(&Self, &NativeSessionId) -> bool,
        stamp_watermark: bool,
        parent_finished: &mut Vec<Event>,
        killed_descendants: &mut Vec<NativeSessionId>,
    ) {
        let starter_running: Vec<NativeSessionId> = self
            .running_nested
            .iter()
            .filter(|id| {
                matches(self, id)
                    && !self.is_cleared_later(id)
                    && !self.started_after_parent_sends(id)
                    && !self.cleared_after_parent_sends_from_prior_poll(id)
                    && !self.watermarks.unresolved_start_deps.contains_key(*id)
                    && match self.watermarks.running_nested_watermarks.get(*id) {
                        // An unresolved message can only begin a later run than this one.
                        Some(&w) => !self.is_ahead_of_parent(id, w),
                        None => !self.watermarks.unresolved_clear_deps.contains_key(*id),
                    }
            })
            .cloned()
            .collect();
        if starter_running.is_empty() {
            return;
        }
        let mut settled = Vec::new();
        for desc in starter_running {
            let stop_watermark = self.stop_watermark_of_running(&desc);
            self.remove_running_nested(&desc);
            self.watermarks.pre_run_watermarks.remove(&desc);
            let mut run = StoppedNestedRun::running_in_starter();
            if stamp_watermark {
                run.stop_watermark = Some(stop_watermark);
            } else if let Some(popped) = self.popped_interrupts.front_mut() {
                popped.stopped_nested.insert(desc.clone());
            }
            let emitted = self.settle_or_defer_nested_stop(desc.clone(), run, &mut settled);
            self.fold_unawaited_nested_into_stop(&desc, emitted);
            self.insert_cut_off_nested(desc);
        }
        self.queue_stopped_parent_descendants(settled, parent_finished, killed_descendants);
    }

    /// Settles any pre-interrupt `running_nested` entries (not protected by a later clear or
    /// post-watermark/unresolved start or clear) when a popped live interrupt is active, crossed,
    /// or consumed.
    fn settle_interrupted_running_nested(
        &mut self,
        stamp_watermark: bool,
        parent_finished: &mut Vec<Event>,
        killed_descendants: &mut Vec<NativeSessionId>,
    ) {
        self.settle_running_nested_matching(
            |_, _| true,
            stamp_watermark,
            parent_finished,
            killed_descendants,
        );
    }

    /// Settles all pre-interrupt runs and idle direct Subagents at a popped-interrupt transcript
    /// boundary.
    fn settle_popped_interrupt_boundary(
        &mut self,
        parent_finished: &mut Vec<Event>,
        killed_descendants: &mut Vec<NativeSessionId>,
    ) {
        self.settle_interrupted_running_nested(true, parent_finished, killed_descendants);
        self.settle_interrupted_nested(parent_finished, killed_descendants);
        self.settle_interrupted_direct(parent_finished);
        self.record_idle_direct_under_popped_interrupt();
    }

    /// Settles pre-interrupt left-out runs read while a popped live interrupt has not yet been
    /// crossed by a later Turn's prompt or live call, keeping `interrupted_nested` and
    /// `popped_interrupts` intact until the transcript actually reaches the interrupt boundary.
    /// When `crossed_boundary` is `true` (crossing a prompt/call boundary or `live_ended`),
    /// settles even if `had_live_step` was `false`.
    fn settle_popped_interrupt(
        &mut self,
        crossed_boundary: bool,
        parent_finished: &mut Vec<Event>,
        killed_descendants: &mut Vec<NativeSessionId>,
    ) {
        let active = if crossed_boundary {
            !self.popped_interrupts.is_empty()
        } else {
            self.popped_interrupts
                .front()
                .is_some_and(|p| p.preceding_prompts.is_empty() && p.had_live_step)
        };
        if !active || self.popped_interrupt_awaiting_boundary {
            return;
        }
        self.settle_interrupted_running_nested(
            crossed_boundary,
            parent_finished,
            killed_descendants,
        );
        let settled_direct = self.settle_interrupted_direct(parent_finished);
        self.interrupted_subagents.extend(settled_direct);
        self.record_idle_direct_under_popped_interrupt();
        let interrupted: Vec<NativeSessionId> = self.interrupted_nested.iter().cloned().collect();
        self.settle_interrupted_nested_entries(
            interrupted,
            true,
            parent_finished,
            killed_descendants,
        );
    }

    /// Settles any pre-interrupt left-out direct-Subagent runs still in `transcript_running` when
    /// the transcript reaches a popped live interrupt's boundary (a `CANCELED` record or stop
    /// notice), emitting `Stopped` only when live output did not already report it (or a later
    /// answer replaced that live stop). Skips a Subagent that a report woke and that an unread live
    /// stop still ends, as that stop settles it. Returns the settled direct Subagent IDs.
    fn settle_interrupted_direct(
        &mut self,
        parent_finished: &mut Vec<Event>,
    ) -> Vec<NativeSessionId> {
        let direct: Vec<NativeSessionId> = self
            .transcript_running
            .iter()
            .filter(|id| {
                !is_nested(id, &self.subagent_parents)
                    && !(self.woken_for_idle_report.contains(*id)
                        && self.has_unread_stop_before_resume(id))
            })
            .cloned()
            .collect();
        for id in &direct {
            self.transcript_running.remove(id);
            self.stopped_while_idle.remove(id);
            if !self.unread_live.iter().any(|live| live.resumes(id)) {
                self.running_subagents.remove(id);
            }
            let already_told =
                self.interrupted_subagents.contains(id) || self.is_stopped_before_resume(id);
            self.stopped_by_interrupt_record.insert(id.clone());
            self.stopped_subagents.insert(id.clone());
            if self.answered_since_told.remove(id) || !already_told {
                parent_finished.push(stopped_event(id));
            }
        }
        direct
    }

    /// Handles a transcript-recorded Turn interrupt in the parent transcript. Consumes an
    /// already-popped live interrupt whose preceding prompts have all been passed, or are absent
    /// from the rest of the read while `step_prompt` is a later live prompt (settling only
    /// `interrupted_nested` and left-out direct runs, without re-cutting off post-interrupt
    /// Subagents), pops a matching leading unread live interrupt in place without skipping past an
    /// upcoming Turn's prompt, ignores trailing `TurnFinished(Interrupted)` events before the
    /// post-interrupt boundary, or, for a genuinely transcript-only interrupt, stops active and
    /// idle Subagents and cuts off the nested ones.
    fn handle_transcript_interrupt(
        &mut self,
        step_prompt: Option<&str>,
        parent_finished: &mut Vec<Event>,
        killed_descendants: &mut Vec<NativeSessionId>,
    ) {
        if self.popped_interrupt_awaiting_boundary {
            self.settle_popped_interrupt_boundary(parent_finished, killed_descendants);
            return;
        }
        // That agy can leave a prompt out of the transcript is a defensive assumption: no
        // recording shows it, and how the transcript holds a steer is unknown.
        let popped_interrupt_ready = self.has_ready_popped_interrupt()
            || (self.popped_interrupts.len() == 1
                && self.popped_interrupts.front().is_some_and(|interrupt| {
                    !interrupt
                        .preceding_prompts
                        .iter()
                        .any(|prompt| self.scratch.pending_parent_prompts.contains_key(prompt))
                        && step_prompt.is_some_and(|prompt| {
                            self.scratch
                                .pending_parent_prompts
                                .get(prompt)
                                .copied()
                                .unwrap_or(0)
                                <= 1
                                && !interrupt.preceding_prompts.iter().any(|p| p == prompt)
                                && self
                                    .unread_live
                                    .iter()
                                    .take_while(|step| step.call.is_none())
                                    .any(|step| step.prompt.as_deref() == Some(prompt))
                        })
                }));
        if popped_interrupt_ready {
            let popped = self.popped_interrupts.pop_front();
            self.popped_interrupt_awaiting_boundary = true;
            self.settle_popped_interrupt_boundary(parent_finished, killed_descendants);
            if let Some(popped) = popped {
                self.settle_pre_run_watermarks_for_popped(&popped);
                self.consume_popped_interrupt(popped);
            }
            self.record_stop_watermark_for_all_direct();
            return;
        }
        let leading_non_prompt = self
            .unread_live
            .iter()
            .take_while(|step| {
                step.prompt.as_deref().is_none_or(|prompt| {
                    step_prompt != Some(prompt)
                        && !self.scratch.pending_parent_prompts.contains_key(prompt)
                })
            })
            .position(|step| step.prompt.is_none());
        let leading_prompts_precede_transcript = |position: usize| {
            position == 0
                || self.unread_live.iter().skip(position + 1).any(|step| {
                    step.prompt.as_deref().is_some_and(|prompt| {
                        step_prompt == Some(prompt)
                            || self.scratch.pending_parent_prompts.contains_key(prompt)
                    })
                })
        };
        if let Some(position) = leading_non_prompt
            && self.unread_live[position].is_interrupt()
            && leading_prompts_precede_transcript(position)
        {
            self.settle_interrupted_nested(parent_finished, killed_descendants);
            self.reach_through(position, parent_finished, Some(killed_descendants), false);
            self.popped_interrupt_awaiting_boundary = true;
            self.settle_interrupted_nested(parent_finished, killed_descendants);
            return;
        }
        self.apply_transcript_only_interrupt(step_prompt, parent_finished, killed_descendants);
    }

    /// Applies a genuinely transcript-only Turn interrupt (without consuming or popping any live
    /// interrupt from `popped_interrupts` or `unread_live`), stopping active and idle Subagents and
    /// cutting off the nested ones.
    fn apply_transcript_only_interrupt(
        &mut self,
        step_prompt: Option<&str>,
        parent_finished: &mut Vec<Event>,
        killed_descendants: &mut Vec<NativeSessionId>,
    ) {
        self.scratch.note_stop_all();
        let parents = &self.subagent_parents;
        let started_after: Vec<NativeSessionId> = self
            .started_subagents
            .iter()
            .filter(|id| is_nested(id, parents) && self.started_after_parent_sends(id))
            .cloned()
            .collect();
        for id in &started_after {
            self.scratch.note_resumed(id);
        }
        let to_cut_off: Vec<NativeSessionId> = self
            .started_subagents
            .iter()
            .filter(|id| {
                if !is_nested(id, parents) || self.started_after_parent_sends(id) {
                    return false;
                }
                if !self.scratch.unread_child_starts.contains(*id) {
                    return true;
                }
                let Some(top) = top_level_ancestor(id, parents) else {
                    return false;
                };
                self.started_subagents.contains(top)
                    && !self.scratch.unread_child_starts.contains(top)
            })
            .cloned()
            .collect();
        for id in &to_cut_off {
            if self.pending_cleared_cut_off_nested.contains(id)
                && !self.has_pending_ancestor_clear(id)
                && !self.is_pending_clear_of_later_turn(id, step_prompt)
            {
                self.drop_pending_cleared_cut_off(id);
            }
        }
        for id in &to_cut_off {
            if self.cleared_after_parent_sends_from_prior_poll(id) {
                self.preserve_watermarked_descendant(id);
            }
        }
        let starter_running: Vec<NativeSessionId> = self
            .running_nested
            .iter()
            .filter(|id| {
                !self.is_cleared_later(id)
                    && !self.started_after_parent_sends(id)
                    && !self.cleared_after_parent_sends_from_prior_poll(id)
            })
            .cloned()
            .collect();
        let stop_watermarks: Vec<usize> = starter_running
            .iter()
            .map(|id| self.stop_watermark_of_running(id))
            .collect();
        for id in &starter_running {
            self.remove_running_nested(id);
            self.watermarks.pre_run_watermarks.remove(id);
        }
        let all_resumed: Vec<NativeSessionId> = std::mem::take(&mut self.resumed_nested)
            .into_iter()
            .collect();
        let mut ended_resumed = Vec::new();
        for desc in all_resumed {
            if self.started_after_parent_sends(&desc) {
                self.resumed_nested.insert(desc);
                continue;
            }
            if self.cleared_after_parent_sends_from_prior_poll(&desc) {
                self.stop_watermarked_resumed_nested(desc, false);
                continue;
            }
            if self.is_cleared_later(&desc) {
                self.transcript_running.remove(&desc);
                if !self.has_unread_live_resume(&desc) {
                    self.running_subagents.remove(&desc);
                }
                continue;
            }
            if self.transcript_running.contains(&desc)
                && !starter_running.contains(&desc)
                && !self.running_nested.contains(&desc)
            {
                ended_resumed.push(desc);
            }
        }
        let mut settled = Vec::new();
        for (desc, stop_watermark) in starter_running.into_iter().zip(stop_watermarks) {
            let mut run = StoppedNestedRun::running_in_starter();
            run.stop_watermark = Some(stop_watermark);
            let emitted = self.settle_or_defer_nested_stop(desc.clone(), run, &mut settled);
            self.fold_unawaited_nested_into_stop(&desc, emitted);
        }
        for desc in ended_resumed {
            self.watermarks.pre_run_watermarks.remove(&desc);
            let mut run = StoppedNestedRun::running_from_parent();
            run.stop_watermark = top_level_ancestor(&desc, &self.subagent_parents)
                .map(|top| self.parent_sends_for(top));
            let emitted = self.settle_or_defer_nested_stop(desc.clone(), run, &mut settled);
            self.fold_unawaited_nested_into_stop(&desc, emitted);
        }
        let direct_targets: Vec<NativeSessionId> = self
            .started_subagents
            .iter()
            .filter(|id| {
                !is_nested(id, &self.subagent_parents)
                    && !self.scratch.unread_child_starts.contains(*id)
                    && !self.unread_live.iter().any(|step| {
                        step.call.as_ref().and_then(|live| live.started.as_ref()) == Some(*id)
                    })
            })
            .cloned()
            .collect();
        for id in direct_targets {
            self.record_stop_watermark(&id);
            let resumed_later = self.unread_live.iter().any(|live| live.resumes(&id));
            let has_same_turn_unread_interrupt = self
                .unread_live
                .iter()
                .take_while(|live| {
                    !live.resumes(&id)
                        && live.prompt.as_deref().is_none_or(|prompt| {
                            step_prompt != Some(prompt)
                                && !self.scratch.pending_parent_prompts.contains_key(prompt)
                        })
                })
                .any(|live| live.is_interrupt() && live.ends(&id, &self.subagent_parents));
            let woken_for_later_live_stop = self.has_popped_interrupt()
                && self.woken_for_idle_report.contains(&id)
                && self.has_unread_stop_before_resume(&id);
            if !self.is_stopped_before_resume(&id)
                && !has_same_turn_unread_interrupt
                && !woken_for_later_live_stop
            {
                let was_already_stopped = self.stopped_subagents.contains(&id);
                let woken_after_sends = self
                    .watermarks
                    .direct_wake_watermarks
                    .get(&id)
                    .is_some_and(|&w| self.is_ahead_of_parent(&id, w));
                if woken_after_sends {
                    self.stopped_subagents.insert(id.clone());
                    self.transcript_running.remove(&id);
                    if !was_already_stopped {
                        self.stopped_by_interrupt_record.insert(id.clone());
                        self.stopped_while_idle.insert(id.clone());
                    }
                    continue;
                }
                if !was_already_stopped {
                    self.stopped_by_interrupt_record.insert(id.clone());
                }
                self.stop_direct_subagent(
                    id.clone(),
                    DirectStop {
                        resumed_later,
                        record_while_idle: !was_already_stopped,
                        already_told: self.has_popped_interrupt()
                            && self.interrupted_subagents.contains(&id),
                        preserve_woken_for_idle_report: true,
                    },
                    parent_finished,
                );
            }
        }
        self.queue_stopped_parent_descendants(settled, parent_finished, killed_descendants);
        for id in to_cut_off {
            if !self.is_cleared_later(&id) && !self.cleared_after_parent_sends_from_prior_poll(&id)
            {
                let sends = self.parent_sends_for(&id);
                self.stamp_parent_stop_for_stopped_nested(&id, sends);
                self.running_subagents.remove(&id);
                if !self.scratch.unread_child_starts.contains(&id) {
                    self.fold_unawaited_nested_into_stop(&id, false);
                    self.mark_nested_stopped_while_idle(id.clone(), false);
                }
            }
            self.insert_cut_off_nested(id);
        }
        self.settle_interrupted_nested(parent_finished, killed_descendants);
    }

    /// Updates cut-off state when a child transcript reads `SubagentStarted` for `id` under
    /// `conversation`.
    fn note_child_start_cut_off(
        &mut self,
        conversation: &NativeSessionId,
        id: &NativeSessionId,
        ctx: ChildStartCutOff<'_>,
    ) {
        self.stale_for_starter_wake.remove(id);
        let parent_clear_idx = self.last_cleared_cut_off(conversation);
        let starter_clear_from_later_epoch = self.starter_clear_is_from_later_epoch(
            conversation,
            ctx.starter_sends_needed,
            ctx.current_watermark,
        );
        let parent_pending_clear = !starter_clear_from_later_epoch
            && self.has_pending_clear_through(conversation, ctx.unread_stops_at_or_after);
        let is_pre_stop = self.is_pre_stop(conversation, id, ctx.stopped_in_poll);
        let can_propagate_starter_clear = ctx.behind_stop_watermark.is_none()
            && !ctx.behind_popped_interrupt
            && !starter_clear_from_later_epoch;
        if is_pre_stop || ctx.behind_stop_watermark.is_some() || ctx.behind_popped_interrupt {
            if can_propagate_starter_clear && parent_pending_clear {
                self.propagate_pending_clear(conversation, id);
                if self.is_stopped_or_under(conversation, ctx.stopped_by_child) {
                    self.running_subagents.remove(id);
                    self.insert_cut_off_nested(id.clone());
                }
            } else if can_propagate_starter_clear && let Some(clear_idx) = parent_clear_idx {
                if !self.propagate_clear_index_to_child(clear_idx, id) {
                    self.running_subagents.remove(id);
                    self.insert_cut_off_nested(id.clone());
                }
            } else if let Some(stop_w) = ctx.behind_stop_watermark
                && self.parent_sends_for(id) > stop_w
                && !self.is_stopped_or_under(conversation, &self.stopped_subagents)
                && !self.is_stopped_or_under(conversation, ctx.stopped_by_child)
                && !self.is_stopped_or_under(conversation, &self.cut_off_nested)
                && !self.is_stopped_or_under(conversation, &self.stopped_while_idle)
            {
                if self.has_pending_live_stop(id) {
                    self.mark_pending_live_cut_off(id);
                }
                self.running_subagents.remove(id);
                self.cut_off_for_stop_watermark(id.clone(), stop_w);
            } else {
                let already_stopped_in_transcript = ctx.behind_stop_watermark.is_some()
                    || ctx.behind_popped_interrupt
                    || self.is_stopped_or_under(conversation, &self.stopped_subagents)
                    || self.is_stopped_or_under(conversation, ctx.stopped_by_child)
                    || self.is_stopped_or_under(conversation, &self.cut_off_nested)
                    || self.is_stopped_or_under(conversation, &self.stopped_while_idle);
                let cut_off_by_popped_interrupt = ctx.behind_stop_watermark.is_none()
                    && self.is_cut_off_by_popped_interrupt(
                        conversation,
                        id,
                        ctx.stopped_by_child,
                        ctx.behind_popped_interrupt,
                    );
                self.record_cut_off(id.clone(), already_stopped_in_transcript);
                if cut_off_by_popped_interrupt {
                    self.interrupted_nested.insert(id.clone());
                }
            }
        } else {
            for &stop_idx in ctx.unread_stops_at_or_after {
                self.unread_live[stop_idx].cut_off_nested.insert(id.clone());
            }
            self.clear_nested_stop(id, true, ctx.unread_stops_at_or_after);
            let max_attach_idx = ctx
                .unread_stops_at_or_after
                .first()
                .copied()
                .unwrap_or(self.unread_live.len());
            if !self.is_cleared_later(id) {
                if parent_pending_clear {
                    self.propagate_pending_clear(conversation, id);
                    self.stamp_re_cut_off_pending_clear(id, ctx.unread_stops_at_or_after);
                } else if !starter_clear_from_later_epoch
                    && let Some(clear_idx) = parent_clear_idx
                    && clear_idx < max_attach_idx
                {
                    self.unread_live[clear_idx]
                        .cleared_cut_off_nested
                        .insert(id.clone());
                }
            }
        }
    }

    /// Whether the latest popped live interrupt is what stopped the Subagent that started or
    /// messaged `id` in `conversation`, rather than a kill or a stop that is still unread.
    fn is_cut_off_by_popped_interrupt(
        &self,
        conversation: &NativeSessionId,
        id: &NativeSessionId,
        stopped_by_child: &BTreeSet<NativeSessionId>,
        is_behind_it: bool,
    ) -> bool {
        !self.popped_interrupts.is_empty()
            && !self.popped_interrupt_awaiting_boundary
            && !self.is_stopped_or_under(conversation, stopped_by_child)
            && (is_behind_it || (!self.is_killed_or_under(id) && !self.has_pending_live_stop(id)))
            && top_level_ancestor(id, &self.subagent_parents).is_some_and(|top| {
                self.interrupted_subagents.contains(top)
                    || (self.stopped_while_idle.contains(top)
                        && !self.stopped_subagents.contains(top))
            })
    }

    /// Whether a top-level child `top` is messaged in `rest` (remaining `unread_live` steps) or
    /// later in the current parent transcript slice.
    fn is_resumed_later<'a>(
        &self,
        top: &NativeSessionId,
        mut rest: impl Iterator<Item = &'a LiveStep>,
    ) -> bool {
        rest.any(|later| later.resumes(top))
            || self
                .scratch
                .pending_parent_sends
                .get(top)
                .copied()
                .unwrap_or(0)
                > 0
    }

    /// Newly discovered `unread_child_starts` nested Subagents that `step` cuts off.
    fn unread_child_starts_cut_off_by<'a>(
        &self,
        step: &LiveStep,
        rest: impl Iterator<Item = &'a LiveStep> + Clone,
    ) -> Vec<NativeSessionId> {
        if !step.is_stop() {
            return Vec::new();
        }
        let parents = &self.subagent_parents;
        self.scratch
            .unread_child_starts
            .iter()
            .filter(|id| {
                if !is_nested(id, parents) || !step.ends(id, parents) {
                    return false;
                }
                let Some(top) = top_level_ancestor(id, parents) else {
                    return false;
                };
                if !self.started_subagents.contains(top)
                    || self.scratch.unread_child_starts.contains(top)
                {
                    return false;
                }
                !(step.is_interrupt()
                    && (self.started_after_parent_sends(id)
                        || (self.is_resumed_later(top, rest.clone())
                            && self.watermarks.unresolved_start_deps.contains_key(id))))
            })
            .cloned()
            .collect()
    }

    /// Lifts an earlier, already reached cut-off of `recipient` for a pre-stop `send_message` from
    /// its running `sender` at `watermark`, when the stop after it is still in `unread_live`. That
    /// stop cuts `recipient` off again once `Parent` reaches it, but a root `send_message` between
    /// the two starts a run.
    fn clear_cut_off_before_unread_stop(
        &mut self,
        sender: &NativeSessionId,
        recipient: &NativeSessionId,
        watermark: usize,
    ) {
        if !self.cut_off_nested.contains(recipient)
            || !self.has_pending_live_stop(recipient)
            || self.is_ahead_of_parent(recipient, watermark)
            || self.is_stopped_or_under(sender, &self.stopped_subagents)
            || self.is_stopped_or_under(sender, &self.cut_off_nested)
        {
            return;
        }
        self.mark_pending_live_cut_off(recipient);
        self.cut_off_nested.remove(recipient);
        self.interrupted_nested.remove(recipient);
        self.cut_off_awaiting_ancestor_resume.remove(recipient);
    }

    /// Marks `id` as cut off in the transcripts and awaiting a parent-transcript ancestor resume.
    fn insert_cut_off_nested(&mut self, id: NativeSessionId) {
        self.cut_off_awaiting_ancestor_resume.insert(id.clone());
        self.cut_off_nested.insert(id);
    }

    /// Notes that `ancestor` was resumed or started in the parent transcript, clearing the
    /// awaiting-ancestor-resume marker for all of its cut-off nested descendants.
    fn clear_cut_off_awaiting_under(&mut self, ancestor: &NativeSessionId) {
        let parents = &self.subagent_parents;
        self.cut_off_awaiting_ancestor_resume
            .retain(|nested| !has_ancestor(nested, parents, |by| by == ancestor));
    }

    /// Notes that `ancestor` was woken by a child answer, clearing the awaiting-ancestor-resume
    /// marker for cut-off nested descendants that do not already hold an earlier deferred clear in
    /// `pending_cleared_cut_off_nested` (which still awaits an unflushed parent-transcript resume).
    fn clear_cut_off_awaiting_under_after_wake(&mut self, ancestor: &NativeSessionId) {
        let parents = &self.subagent_parents;
        self.cut_off_awaiting_ancestor_resume.retain(|nested| {
            self.pending_cleared_cut_off_nested.contains(nested)
                || !has_ancestor(nested, parents, |by| by == ancestor)
        });
    }

    /// Whether a deferred clear in `pending_cleared_cut_off_nested` for `id` still has an
    /// awaited or in-flight ancestor resume ahead (rather than belonging to a lagged child
    /// transcript whose ancestor resume already flushed in an earlier poll).
    fn has_pending_ancestor_clear(&self, id: &NativeSessionId) -> bool {
        self.cut_off_awaiting_ancestor_resume.contains(id)
            || self
                .in_flight_cleared_cut_off
                .values()
                .any(|ids| ids.contains(id))
    }

    /// Whether the running run that a deferred clear for `id` is for can belong to a Turn after
    /// the transcript-only interrupt being read: its prompt was already sent when the clear was
    /// read, and the parent messages an ancestor later in this read. `step_prompt` is the prompt
    /// that the interrupt was read with, which must be one of those sent by then.
    fn is_pending_clear_of_later_turn(
        &self,
        id: &NativeSessionId,
        step_prompt: Option<&str>,
    ) -> bool {
        let Some(&unread_prompts) = self.pending_clear_unread_prompts.get(id) else {
            return false;
        };
        let parents = &self.subagent_parents;
        self.running_nested.contains(id)
            && step_prompt.is_none_or(|text| {
                self.unread_live
                    .iter()
                    .filter_map(|step| step.prompt.as_deref())
                    .take(unread_prompts)
                    .any(|prompt| prompt == text)
            })
            && self
                .scratch
                .pending_parent_sends
                .iter()
                .any(|(recipient, count)| {
                    *count > 0 && has_ancestor(id, parents, |by| by == recipient)
                })
    }

    /// Removes stale `re_cut_off_pending_clear` markers for `id` from `popped_interrupts` and
    /// `unread_live[..live_count]` once a newer starter resume of `id` is attached to an unread,
    /// in-flight, or deferred left-out ancestor send.
    fn strip_stale_re_cut_off_markers(&mut self, id: &NativeSessionId, live_count: usize) {
        for popped in &mut self.popped_interrupts {
            popped.re_cut_off_pending_clear.remove(id);
        }
        for step in self.unread_live.iter_mut().take(live_count) {
            step.re_cut_off_pending_clear.remove(id);
        }
    }

    /// Drops deferred cut-off clears that a live interrupt re-cut off once the parent transcript
    /// reaches or crosses that interrupt without an earlier left-out ancestor resume.
    fn clear_re_cut_off_pending_clear<'a>(
        &mut self,
        ids: impl IntoIterator<Item = &'a NativeSessionId>,
    ) {
        for id in ids {
            if self.drop_pending_cleared_cut_off(id) {
                self.insert_cut_off_nested(id.clone());
                self.fold_unawaited_nested_into_stop(id, self.has_active_stopped_nested_run(id));
                if !self.has_active_stopped_nested_run(id)
                    && !self.is_told_later_before_clear(id)
                    && !self.is_cleared_later(id)
                {
                    self.stopped_while_idle.insert(id.clone());
                }
            }
        }
    }

    /// Removes `id` from `in_flight_cleared_cut_off` values and drops empty entries.
    fn prune_in_flight_cleared(&mut self, id: &NativeSessionId) {
        self.in_flight_cleared_cut_off.retain(|_, ids| {
            ids.remove(id);
            !ids.is_empty()
        });
    }

    /// Removes `id` from `pending_cleared_cut_off_nested` and any in-flight clear bindings,
    /// returning whether `id` was present in `pending_cleared_cut_off_nested`.
    fn remove_pending_cleared_cut_off(&mut self, id: &NativeSessionId) -> bool {
        self.prune_in_flight_cleared(id);
        self.pending_clear_unread_prompts.remove(id);
        self.pending_cleared_cut_off_nested.remove(id)
    }

    /// Whether `id` has a deferred cut-off clear that every unread live stop at `stop_indices` comes
    /// after.
    fn has_pending_clear_through(&self, id: &NativeSessionId, stop_indices: &[usize]) -> bool {
        self.pending_cleared_cut_off_nested.contains(id)
            && stop_indices
                .iter()
                .all(|&idx| self.unread_live[idx].re_cut_off_pending_clear.contains(id))
    }

    /// Drops a deferred cut-off clear for `id` on a stop (without transferring it to a live
    /// step), syncing `stopped_nested_runs[id].post_clear` to whether any later clear remains.
    fn drop_pending_cleared_cut_off(&mut self, id: &NativeSessionId) -> bool {
        let removed = self.remove_pending_cleared_cut_off(id);
        if removed {
            let is_cleared_later = self.is_cleared_later(id);
            if let Some(run) = self.stopped_nested_runs.get_mut(id) {
                run.post_clear &= is_cleared_later;
            }
        }
        removed
    }

    /// Propagates a deferred pending clear (plus any in-flight binding or post-clear re-cut-off
    /// marker) from `from` to its newly started or resumed child `to`.
    fn propagate_pending_clear(&mut self, from: &NativeSessionId, to: &NativeSessionId) {
        self.pending_cleared_cut_off_nested.insert(to.clone());
        if let Some(&unread_prompts) = self.pending_clear_unread_prompts.get(from) {
            self.pending_clear_unread_prompts
                .insert(to.clone(), unread_prompts);
        }
        for ids in self.in_flight_cleared_cut_off.values_mut() {
            if ids.contains(from) {
                ids.insert(to.clone());
            }
        }
        let parents = &self.subagent_parents;
        for step in &mut self.unread_live {
            if step.re_cut_off_pending_clear.contains(from) && step.ends(to, parents) {
                step.cut_off_nested.insert(to.clone());
                step.re_cut_off_pending_clear.insert(to.clone());
            }
        }
        for popped in &mut self.popped_interrupts {
            if popped.re_cut_off_pending_clear.contains(from) {
                popped.re_cut_off_pending_clear.insert(to.clone());
            }
        }
    }

    /// Stamps `child` onto `unread_live[clear_idx].cleared_cut_off_nested` and marks any
    /// subsequent unread live stop ending `child` as cutting it off. Returns `true` when at least
    /// one post-clear stop was marked.
    fn propagate_clear_index_to_child(
        &mut self,
        clear_idx: usize,
        child: &NativeSessionId,
    ) -> bool {
        self.unread_live[clear_idx]
            .cleared_cut_off_nested
            .insert(child.clone());
        let parents = &self.subagent_parents;
        let mut marked_post_clear_stop = false;
        for step in self.unread_live.iter_mut().skip(clear_idx + 1) {
            if step.ends(child, parents) {
                step.cut_off_nested.insert(child.clone());
                marked_post_clear_stop = true;
            }
        }
        marked_post_clear_stop
    }

    /// Propagates `starter`'s latest clear boundary (`pending_cleared_cut_off_nested` when
    /// present, else `last_cleared_cut_off`) to `child` when `child` is not already cleared later.
    fn propagate_starter_clear_to_child(
        &mut self,
        starter: &NativeSessionId,
        child: &NativeSessionId,
    ) {
        if self.is_cleared_later(child) {
            return;
        }
        if self.pending_cleared_cut_off_nested.contains(starter) {
            self.propagate_pending_clear(starter, child);
        } else if let Some(clear_idx) = self.last_cleared_cut_off(starter) {
            self.propagate_clear_index_to_child(clear_idx, child);
        }
    }

    /// Records `id` as cut off: on pending live stop(s) when one is still unread (also inserting
    /// into `cut_off_nested` immediately when `already_stopped_in_transcript` holds), or directly
    /// in `cut_off_nested` otherwise.
    fn record_cut_off(&mut self, id: NativeSessionId, already_stopped_in_transcript: bool) {
        if self.has_pending_live_stop(&id) {
            self.mark_pending_live_cut_off(&id);
            if already_stopped_in_transcript {
                self.running_subagents.remove(&id);
                self.insert_cut_off_nested(id);
            }
        } else {
            self.running_subagents.remove(&id);
            self.insert_cut_off_nested(id);
        }
    }

    /// Records that a child transcript cut off `id` (either the killed child itself or a started
    /// descendant). Never stamps earlier unread live stop steps that precede a starter-cleared
    /// resume of `id` in `unread_live`, and preserves a pending left-out ancestor clear only when
    /// no running run was already settled in this poll and an ancestor resume is still pending.
    fn record_child_cut_off(&mut self, id: NativeSessionId, already_settled_running: bool) {
        self.drop_watermarks(&id);
        let was_pending_clear = self.pending_cleared_cut_off_nested.contains(&id);
        let keep_pending_clear =
            was_pending_clear && !already_settled_running && self.has_pending_ancestor_clear(&id);
        if !keep_pending_clear {
            self.drop_pending_cleared_cut_off(&id);
        }
        let clear_idx = self.last_cleared_cut_off(&id);
        let start = clear_idx.map_or(0, |idx| idx + 1);
        let parents = &self.subagent_parents;
        let has_later_live_stop = self
            .unread_live
            .iter()
            .skip(start)
            .any(|step| step.ends(&id, parents));
        if has_later_live_stop {
            for step in self.unread_live.iter_mut().skip(start) {
                if step.ends(&id, parents) {
                    step.cut_off_nested.insert(id.clone());
                    if keep_pending_clear {
                        step.re_cut_off_pending_clear.insert(id.clone());
                    }
                }
            }
            return;
        }
        self.running_subagents.remove(&id);
        if keep_pending_clear {
            self.pending_clear_child_killed.insert(id);
            return;
        }
        for step in self.unread_live.iter_mut().skip(start) {
            if let Some(live) = step.call.as_mut()
                && live.succeeded
                && live.call.recipient() == Some(id.as_str())
            {
                live.settled_by_child = true;
            }
        }
        if let Some(idx) = clear_idx {
            for step in self.unread_live.iter_mut().take(idx + 1) {
                step.cleared_cut_off_nested.remove(&id);
            }
            let is_cleared_later = self.is_cleared_later(&id);
            if let Some(run) = self.stopped_nested_runs.get_mut(&id) {
                run.post_clear &= is_cleared_later;
            }
            if let Some(back) = self.unread_live.back_mut() {
                back.cut_off_nested.insert(id);
            } else {
                self.insert_cut_off_nested(id);
            }
        } else {
            self.insert_cut_off_nested(id);
        }
    }

    /// Seeds `cut_off_nested` on [`ChildPollState`] and [`LiveStep`] when restoring a legacy v1
    /// `StateBlob` saved before `cut_off_nested` existed.
    fn migrate_legacy_cut_off(&mut self, payload: &Value) {
        if payload.get("cut_off_nested").is_some() {
            return;
        }
        let parents = &self.subagent_parents;
        let started_nested: Vec<NativeSessionId> = self
            .started_subagents
            .iter()
            .filter(|id| is_nested(id, parents))
            .cloned()
            .collect();
        if let Some(raw_steps) = payload.get("unread_live").and_then(Value::as_array) {
            for idx in 0..self.unread_live.len().min(raw_steps.len()) {
                if raw_steps[idx].get("cut_off_nested").is_some() {
                    continue;
                }
                let mut seeded: BTreeSet<NativeSessionId> =
                    self.unread_live[idx].stopped_nested.clone();
                if self.unread_live[idx].is_stop() {
                    for id in &started_nested {
                        if self.unread_live[idx].ends(id, parents)
                            && !self.running_nested.contains(id)
                            && !self.running_subagents.contains(id)
                            && !self
                                .unread_live
                                .iter()
                                .skip(idx + 1)
                                .any(|later| step_resumes_ancestor_of(later, id, parents, None))
                        {
                            seeded.insert(id.clone());
                        }
                    }
                }
                self.unread_live[idx].cut_off_nested.extend(seeded);
            }
        }
        let by_starter: Vec<NativeSessionId> = self
            .stopped_by_starter
            .iter()
            .filter(|id| is_nested(id, parents))
            .cloned()
            .collect();
        for id in by_starter {
            if self.has_pending_live_stop(&id) {
                self.mark_pending_live_cut_off(&id);
            }
            self.cut_off_nested.insert(id);
        }
        let legacy_stopped: Vec<NativeSessionId> = self
            .stopped_nested
            .iter()
            .filter(|id| is_nested(id, &self.subagent_parents))
            .cloned()
            .collect();
        for id in legacy_stopped {
            if self.has_pending_live_stop(&id) {
                self.mark_pending_live_cut_off(&id);
            } else {
                self.cut_off_nested.insert(id);
            }
        }
        for id in &started_nested {
            if has_ancestor(id, &self.subagent_parents, |ancestor| {
                self.stopped_subagents.contains(ancestor)
            }) && !self.running_nested.contains(id)
                && !self.running_subagents.contains(id)
                && !self.resumed_nested.contains(id)
                && !self
                    .unread_live
                    .iter()
                    .any(|step| step_resumes_ancestor_of(step, id, &self.subagent_parents, None))
            {
                self.cut_off_nested.insert(id.clone());
            }
        }
    }

    /// Seeds `cut_off_awaiting_ancestor_resume` when restoring a legacy v1 `StateBlob` saved
    /// before that field existed, for cut-off nested Subagents whose stop has not yet been
    /// followed by a resumed ancestor in the parent transcript.
    fn migrate_legacy_cut_off_awaiting(&mut self, payload: &Value) {
        if payload.get("cut_off_awaiting_ancestor_resume").is_some() {
            return;
        }
        let parents = &self.subagent_parents;
        let has_popped = self.has_popped_interrupt();
        let awaiting: Vec<NativeSessionId> = self
            .cut_off_nested
            .iter()
            .filter(|id| {
                top_level_ancestor(id, parents).is_some_and(|top| {
                    has_popped
                        || self.stopped_subagents.contains(top)
                        || self.stopped_while_idle.contains(top)
                })
            })
            .cloned()
            .collect();
        self.cut_off_awaiting_ancestor_resume.extend(awaiting);
    }

    /// Seeds watermark and popped-interrupt fields added after legacy v1 `StateBlob` snapshots
    /// (`running_nested_watermarks`, `stop_watermarks`, `StoppedNestedRun::stop_watermark`, and
    /// `had_live_step` on `PoppedInterrupt` / `LiveStep`) so mid-session upgrades across in-flight
    /// stops and popped interrupts settle identically.
    fn migrate_legacy_watermarks_and_interrupts(&mut self, payload: &Value) {
        if payload.get("running_nested_watermarks").is_none() {
            let entries: Vec<(NativeSessionId, usize)> = self
                .running_nested
                .iter()
                .filter(|id| {
                    !self.watermarks.running_nested_watermarks.contains_key(*id)
                        && !self.watermarks.unresolved_start_deps.contains_key(*id)
                        && !self.watermarks.unresolved_clear_deps.contains_key(*id)
                })
                .map(|id| {
                    let delivery_max = self
                        .watermarks
                        .delivery_watermarks
                        .get(id)
                        .and_then(|entries| entries.iter().map(|entry| entry.required_sends).max())
                        .unwrap_or(0);
                    (id.clone(), self.current_watermark_for(id).max(delivery_max))
                })
                .collect();
            self.watermarks.running_nested_watermarks.extend(entries);
        }
        let had_live_step = self.live_step.is_some();
        if had_live_step {
            if let Some(raw_popped) = payload.get("popped_interrupts").and_then(Value::as_array) {
                for (popped, raw) in self.popped_interrupts.iter_mut().zip(raw_popped) {
                    if raw.get("had_live_step").is_none() {
                        popped.had_live_step = true;
                    }
                }
            }
            if let Some(raw_steps) = payload.get("unread_live").and_then(Value::as_array) {
                for (step, raw) in self.unread_live.iter_mut().zip(raw_steps) {
                    if step.is_interrupt() && raw.get("had_live_step").is_none() {
                        step.had_live_step = true;
                    }
                }
            }
        }
        if payload.get("stop_watermarks").is_none() && payload.get("parent_sent_messages").is_some()
        {
            let has_unconsumed_popped = !self.popped_interrupts.is_empty();
            let stopped_direct: Vec<NativeSessionId> = self
                .stopped_subagents
                .iter()
                .chain(&self.stopped_while_idle)
                .filter(|id| {
                    !is_nested(id, &self.subagent_parents)
                        && !(has_unconsumed_popped
                            && (self.interrupted_subagents.contains(*id)
                                || self.stopped_while_idle.contains(*id)))
                })
                .cloned()
                .collect();
            for id in stopped_direct {
                self.record_stop_watermark(&id);
                self.stamp_unstamped_stopped_nested_under(&id);
            }
        }
    }

    /// Seeds `stopped_while_idle` when restoring a legacy v1 `StateBlob` saved before that field
    /// existed, for started Subagents that were idle when an already-reached stop stopped one of
    /// their descendants (so an unread pre-stop report from that descendant still reports the
    /// woken ancestor as `Stopped`).
    fn migrate_legacy_stopped_while_idle(&mut self, payload: &Value) {
        if payload.get("stopped_while_idle").is_some() {
            return;
        }
        let parents = &self.subagent_parents;
        let candidates: Vec<NativeSessionId> = self
            .started_subagents
            .iter()
            .filter(|id| {
                if self.running_subagents.contains(*id)
                    || self.transcript_running.contains(*id)
                    || self.running_nested.contains(*id)
                    || self.has_pending_live_stop_before_clear(id)
                {
                    return false;
                }
                let has_running_descendant = self
                    .running_nested
                    .iter()
                    .chain(&self.transcript_running)
                    .chain(&self.running_subagents)
                    .any(|desc| has_ancestor(desc, parents, |ancestor| ancestor == *id));
                if has_running_descendant {
                    return false;
                }
                let has_stopped_descendant = self.stopped_nested.iter().any(|desc| {
                    has_ancestor(desc, parents, |ancestor| ancestor == *id)
                        && self
                            .stopped_nested_runs
                            .get(desc)
                            .is_none_or(|run| run.balance > 0)
                        && !iter::successors(Some(desc), |cur| parents.get(*cur))
                            .take(parents.len() + 1)
                            .take_while(|cur| *cur != *id)
                            .any(|cur| self.stopped_by_starter.contains(cur))
                });
                if !has_stopped_descendant {
                    return false;
                }
                let answered_since = self.answered_since_told.contains(*id);
                if is_nested(id, parents) {
                    self.cut_off_nested.contains(*id) && !self.has_active_stopped_nested_run(id)
                } else {
                    !self.stopped_subagents.contains(*id) || answered_since
                }
            })
            .cloned()
            .collect();
        self.stopped_while_idle.extend(candidates);
    }

    /// All started nested descendants of `ancestor`.
    fn started_descendants(&self, ancestor: &NativeSessionId) -> Vec<NativeSessionId> {
        let parents = &self.subagent_parents;
        self.started_subagents
            .iter()
            .filter(|nested| has_ancestor(nested, parents, |by| by == ancestor))
            .cloned()
            .collect()
    }

    /// Marks every started nested descendant of `ancestor` as cut off from root `send_message`,
    /// even if already idle, clears any pending pre-interrupt exemption on them, and drops any
    /// stale `pending_cleared_cut_off_nested` entry that no longer awaits an ancestor resume.
    fn cut_off_descendants(&mut self, ancestor: &NativeSessionId) {
        for desc in self.started_descendants(ancestor) {
            if self.started_after_parent_sends(&desc) {
                continue;
            }
            self.interrupted_nested.remove(&desc);
            if self.pending_cleared_cut_off_nested.contains(&desc)
                && !self.has_pending_ancestor_clear(&desc)
            {
                self.drop_pending_cleared_cut_off(&desc);
            }
            if !self.is_cleared_later(&desc) && !self.cleared_after_parent_sends(&desc) {
                self.running_subagents.remove(&desc);
            }
            self.insert_cut_off_nested(desc);
        }
    }

    /// Whether `id` is a nested Subagent cut off from root `send_message` as far as the
    /// transcripts have been read.
    fn is_cut_off_in_transcript(&self, id: &NativeSessionId) -> bool {
        is_cut_off_recipient(id, &self.subagent_parents, &self.cut_off_nested)
    }

    /// Whether `id` is cut off in transcripts with no later clear boundary or active causal
    /// watermark protecting it.
    fn is_active_cut_off_in_transcript(&self, id: &NativeSessionId) -> bool {
        self.cut_off_nested.contains(id)
            && !self.is_cleared_later(id)
            && !self.is_protected_by_clear_watermark(id)
    }

    /// Whether `id` is a nested Subagent cut off from root `send_message` at the live frontier,
    /// replaying `unread_live` in chronological order.
    fn is_cut_off_live(&self, id: &NativeSessionId) -> bool {
        if !is_nested(id, &self.subagent_parents) {
            return false;
        }
        if self.pending_clear_child_killed.contains(id) {
            return true;
        }
        let pending_clear = self.pending_cleared_cut_off_nested.contains(id);
        let watermark_clear = self.cleared_after_parent_sends(id);
        let re_cut_off_by_popped = self
            .popped_interrupts
            .iter()
            .any(|popped| popped.re_cut_off_pending_clear.contains(id));
        let watermark_re_cut_off_by_popped = self
            .popped_interrupts
            .iter()
            .any(|popped| popped.re_cut_off_watermark.contains(id));
        let cleared_initially = (pending_clear && !re_cut_off_by_popped)
            || (watermark_clear && !watermark_re_cut_off_by_popped);
        let mut cut_off = self.cut_off_nested.contains(id) && !cleared_initially;
        for step in &self.unread_live {
            if step.cleared_cut_off_nested.contains(id) {
                cut_off = false;
            }
            if step.cut_off_nested.contains(id)
                && (!pending_clear || step.re_cut_off_pending_clear.contains(id))
                && (!watermark_clear || step.re_cut_off_watermark.contains(id))
            {
                cut_off = true;
            }
        }
        cut_off
    }

    /// Index of the latest unread live step that recorded a starter-cleared cut-off for `id`.
    fn last_cleared_cut_off(&self, id: &NativeSessionId) -> Option<usize> {
        self.unread_live
            .iter()
            .rposition(|step| step.cleared_cut_off_nested.contains(id))
    }

    /// Whether `id` is already cleared at a later step in `unread_live` or via
    /// [`pending_cleared_cut_off_nested`](Self::pending_cleared_cut_off_nested), meaning its
    /// current live/starter-running state belongs to a post-clear Turn.
    fn is_cleared_later(&self, id: &NativeSessionId) -> bool {
        self.last_cleared_cut_off(id).is_some() || self.pending_cleared_cut_off_nested.contains(id)
    }

    /// Finds the first unread live stop ending `id` after its latest clear boundary (either
    /// `last_cleared_cut_off` or a `re_cut_off_pending_clear` step while `id` is in
    /// `pending_cleared_cut_off_nested`), together with whether any unread live step after that
    /// clear already told Steady that `id` stopped.
    fn post_clear_live_stop(&self, id: &NativeSessionId) -> Option<(usize, bool)> {
        if !is_nested(id, &self.subagent_parents) {
            return None;
        }
        let (start_idx, require_re_cut_off) = if self.pending_cleared_cut_off_nested.contains(id) {
            (0, true)
        } else {
            (self.last_cleared_cut_off(id)? + 1, false)
        };
        let mut stop_idx = None;
        let mut told = false;
        for (idx, step) in self.unread_live.iter().enumerate().skip(start_idx) {
            let post_clear = !require_re_cut_off || step.re_cut_off_pending_clear.contains(id);
            if post_clear && step.ends(id, &self.subagent_parents) {
                stop_idx.get_or_insert(idx);
                told |= step.is_told(id);
            }
        }
        stop_idx.map(|idx| (idx, told))
    }

    /// Whether `unread_live` has any clear boundary for `id` (either `cleared_cut_off_nested`
    /// starting from the first clear, or `pending_cleared_cut_off_nested` with a later
    /// `re_cut_off_pending_clear` stop) followed by a live stop ending `id`.
    fn has_later_clear_and_stop(&self, id: &NativeSessionId) -> bool {
        if !is_nested(id, &self.subagent_parents) {
            return false;
        }
        if let Some(first_clear) = self
            .unread_live
            .iter()
            .position(|step| step.cleared_cut_off_nested.contains(id))
        {
            return self
                .unread_live
                .iter()
                .skip(first_clear + 1)
                .any(|step| step.ends(id, &self.subagent_parents));
        }
        self.pending_cleared_cut_off_nested.contains(id)
            && self.unread_live.iter().any(|step| {
                step.re_cut_off_pending_clear.contains(id) && step.ends(id, &self.subagent_parents)
            })
    }

    /// Clears stopped-nested run tracking for `id` without touching `cut_off_nested`.
    fn clear_stopped_nested_tracking(&mut self, id: &NativeSessionId) {
        self.stopped_nested.remove(id);
        self.stopped_by_starter.remove(id);
        self.stopped_nested_runs.remove(id);
        self.answered_since_told.remove(id);
    }

    /// Whether `id` has a persisted `stopped_nested_runs` entry belonging to a post-clear Turn.
    fn has_post_clear_nested_run(&self, id: &NativeSessionId) -> bool {
        self.stopped_nested_runs
            .get(id)
            .is_some_and(|run| run.post_clear)
    }

    /// Whether `child` belongs to the post-clear Turn relative to `starter`'s clear boundary:
    /// true when `child` itself has a clear boundary ahead or a post-clear stopped-nested run, or
    /// when `starter` has a clear boundary ahead and `child` was neither cut off nor stopped
    /// before that boundary (e.g. a child still running across a non-interrupted Turn boundary or
    /// newly started after the clear).
    fn is_child_post_clear_for(&self, child: &NativeSessionId, starter: &NativeSessionId) -> bool {
        if self.is_cleared_later(child) || self.has_post_clear_nested_run(child) {
            return true;
        }
        if !self.is_cleared_later(starter) {
            return false;
        }
        let clear_idx = self.last_cleared_cut_off(starter).unwrap_or_else(|| {
            if self.pending_cleared_cut_off_nested.contains(starter) {
                self.unread_live
                    .iter()
                    .position(|step| step.re_cut_off_pending_clear.contains(starter))
                    .unwrap_or(self.unread_live.len())
            } else {
                self.unread_live.len()
            }
        });
        let cut_off_before_clear = self.cut_off_nested.contains(child)
            || self.stopped_by_starter.contains(child)
            || self.unread_live.iter().take(clear_idx).any(|step| {
                step.cut_off_nested.contains(child) || step.ends(child, &self.subagent_parents)
            });
        !cut_off_before_clear
    }

    /// Marks direct children of `starter` that are already cut off or stopped (and not currently
    /// active or cleared for a newer Turn) as stale for waking `starter`, so lagged reports from
    /// before `starter`'s resume cannot wake or stop `starter` in its newer Turn. Returns whether
    /// any child was newly inserted into `stale_for_starter_wake`.
    fn mark_stopped_children_stale_for_wake(
        &mut self,
        starter: &NativeSessionId,
        check_pending_stop_before_clear: bool,
    ) -> bool {
        let stale_children: Vec<NativeSessionId> = self
            .subagent_parents
            .iter()
            .filter(|(child, parent)| {
                *parent == starter
                    && !self.is_cleared_later(child)
                    && !self.cleared_after_parent_sends_from_prior_poll(child)
                    && !self.running_nested.contains(*child)
                    && !self.running_subagents.contains(*child)
                    && (self.cut_off_nested.contains(*child)
                        || self.stopped_by_starter.contains(*child)
                        || (check_pending_stop_before_clear
                            && (self.stopped_nested.contains(*child)
                                || self.stopped_while_idle.contains(*child)
                                || self.is_cut_off_live(child)
                                || self.has_pending_live_stop_before_clear(child))))
            })
            .map(|(child, _)| child.clone())
            .collect();
        let mut newly_marked = false;
        for child in stale_children {
            newly_marked |= self.stale_for_starter_wake.insert(child);
        }
        newly_marked
    }

    /// Resets stale pre-clear nested-stop accounting when a `cleared_cut_off_nested` (or deferred
    /// left-out ancestor-resume) boundary is reached. Preserves entries marked `post_clear` (which
    /// belong to the post-clear Turn) and, for pre-clear or legacy entries, keeps `stopped_nested`
    /// only when a later unread live stop already told Steady about `id` or covers a negative
    /// post-clear run balance.
    fn reset_cleared_nested_stop(&mut self, id: &NativeSessionId) {
        if !self.has_unread_live_resume(id) {
            self.running_subagents.remove(id);
        }
        if self.has_post_clear_nested_run(id) {
            self.transcript_running.remove(id);
            self.resumed_nested.remove(id);
            let is_cleared_later = self.is_cleared_later(id);
            if let Some(run) = self.stopped_nested_runs.get_mut(id) {
                run.post_clear = is_cleared_later;
            }
            return;
        }
        let has_negative_balance = self
            .stopped_nested_runs
            .get(id)
            .is_some_and(|run| run.balance < 0);
        if self.is_told_later(id) || (self.has_pending_live_stop(id) && has_negative_balance) {
            self.transcript_running.remove(id);
            self.resumed_nested.remove(id);
            if let Some(run) = self.stopped_nested_runs.get_mut(id) {
                if run.balance > 0 {
                    run.balance = 0;
                    run.is_awaited = false;
                    self.answered_since_told.remove(id);
                }
            } else {
                self.answered_since_told.remove(id);
            }
        } else {
            self.stopped_nested.remove(id);
            self.transcript_running.remove(id);
            self.resumed_nested.remove(id);
            self.stopped_nested_runs.remove(id);
            self.answered_since_told.remove(id);
        }
    }

    /// Completes reaching a `cleared_cut_off_nested` (or deferred `pending_cleared_cut_off_nested`)
    /// boundary for `id`, resetting pre-clear nested-stop state when `should_reset` holds and
    /// otherwise clearing any `post_clear` flag that no longer has a later clear boundary ahead.
    fn finish_cleared_cut_off(&mut self, id: &NativeSessionId, should_reset: bool) {
        if !self.has_unread_live_resume(id) {
            self.running_subagents.remove(id);
        }
        if should_reset && !self.stopped_by_starter.contains(id) {
            self.reset_cleared_nested_stop(id);
        } else if self.stopped_nested_runs.contains_key(id) {
            let is_cleared_later = self.is_cleared_later(id);
            if let Some(run) = self.stopped_nested_runs.get_mut(id) {
                run.post_clear &= is_cleared_later;
            }
        }
    }

    /// Applies and removes one deferred cut-off clear for `nested`, preserving any
    /// `re_cut_off_pending_clear` marker on an active popped interrupt.
    fn flush_one_pending_clear(&mut self, nested: &NativeSessionId) {
        self.remove_pending_cleared_cut_off(nested);
        let re_interrupted = self
            .popped_interrupts
            .iter()
            .any(|popped| popped.re_cut_off_pending_clear.contains(nested));
        let was_cut_off =
            self.cut_off_nested.remove(nested) | self.interrupted_nested.remove(nested);
        self.cut_off_awaiting_ancestor_resume.remove(nested);
        self.finish_cleared_cut_off(nested, was_cut_off && !re_interrupted);
        if re_interrupted {
            self.insert_cut_off_nested(nested.clone());
            self.interrupted_nested.insert(nested.clone());
            if !self.has_active_stopped_nested_run(nested)
                && !self.is_told_later_before_clear(nested)
            {
                self.stopped_while_idle.insert(nested.clone());
            }
        }
        self.scratch.note_resumed(nested);
    }

    /// Clears deferred cut-off entries in [`pending_cleared_cut_off_nested`](Self::pending_cleared_cut_off_nested)
    /// that descend from `ancestor` once a left-out ancestor resume is reached in the parent
    /// transcript (and no earlier popped interrupt or `seen_by_poll` stop for them remains ahead).
    fn apply_pending_cleared_under(&mut self, ancestor: &NativeSessionId) {
        if self.popped_interrupt_awaiting_boundary {
            return;
        }
        let parents = &self.subagent_parents;
        let cleared: Vec<NativeSessionId> = self
            .pending_cleared_cut_off_nested
            .iter()
            .filter(|nested| {
                has_ancestor(nested, parents, |by| by == ancestor)
                    && !self
                        .popped_interrupts
                        .iter()
                        .any(|popped| !popped.re_cut_off_pending_clear.contains(*nested))
                    && !self.unread_live.iter().any(|step| {
                        step.seen_by_poll
                            && !step.re_cut_off_pending_clear.contains(*nested)
                            && (step.cut_off_nested.contains(*nested) || step.ends(nested, parents))
                    })
            })
            .cloned()
            .collect();
        if !cleared.is_empty() && !is_nested(ancestor, &self.subagent_parents) {
            self.clear_direct_unawaited_debt(ancestor);
        }
        for nested in cleared {
            self.flush_one_pending_clear(&nested);
        }
    }

    /// Flushes a deferred cut-off clear for `id` right before a parent `send_message(id)` runs
    /// when its ancestor resume already flushed in an earlier poll (no child kill in
    /// `pending_clear_child_killed`, no in-flight clear in `in_flight_cleared_cut_off`, and no
    /// ancestor resume or blocking stop remaining ahead in `unread_live`, `pending_parent_sends`,
    /// `in_flight_sends`, `popped_interrupts`, or `cut_off_awaiting_ancestor_resume`).
    fn maybe_flush_pending_clear_for_send(&mut self, id: &NativeSessionId) {
        if !self.pending_cleared_cut_off_nested.contains(id)
            || self.pending_clear_child_killed.contains(id)
            || self.popped_interrupt_awaiting_boundary
            || self.cut_off_awaiting_ancestor_resume.contains(id)
            || self
                .in_flight_cleared_cut_off
                .values()
                .any(|ids| ids.contains(id))
            || self
                .popped_interrupts
                .iter()
                .any(|popped| !popped.re_cut_off_pending_clear.contains(id))
        {
            return;
        }
        let parents = &self.subagent_parents;
        let blocked_in_live = self.unread_live.iter().any(|step| {
            step_resumes_ancestor_of(step, id, parents, None)
                || (step.seen_by_poll
                    && !step.re_cut_off_pending_clear.contains(id)
                    && (step.cut_off_nested.contains(id) || step.ends(id, parents)))
        });
        let ancestor_pending_in_parent =
            self.scratch
                .pending_parent_sends
                .iter()
                .any(|(recipient, count)| {
                    *count > 0 && has_ancestor(id, parents, |by| by == recipient)
                });
        let ancestor_in_flight = self
            .scratch
            .in_flight_sends
            .keys()
            .any(|recipient| has_ancestor(id, parents, |by| by == recipient));
        if !blocked_in_live && !ancestor_pending_in_parent && !ancestor_in_flight {
            self.flush_one_pending_clear(id);
        }
    }

    /// Flushes remaining deferred cut-off clears once the live process ends and settles any
    /// starter-killed entries whose earlier left-out ancestor resume has now been passed.
    fn settle_pending_clears_after_parent_pass(
        &mut self,
        live_ended: bool,
        killed_descendants: &mut Vec<NativeSessionId>,
    ) {
        if live_ended {
            self.in_flight_cleared_cut_off.clear();
            self.pending_clear_unread_prompts.clear();
            for id in std::mem::take(&mut self.pending_cleared_cut_off_nested) {
                let was_cut_off =
                    self.cut_off_nested.remove(&id) | self.interrupted_nested.remove(&id);
                self.cut_off_awaiting_ancestor_resume.remove(&id);
                self.finish_cleared_cut_off(&id, was_cut_off);
            }
        }
        let settled_child_killed: Vec<NativeSessionId> = self
            .pending_clear_child_killed
            .iter()
            .filter(|id| {
                !self.pending_cleared_cut_off_nested.contains(*id)
                    && (live_ended || !self.unread_live.iter().any(|step| step.resumes(id)))
            })
            .cloned()
            .collect();
        for id in settled_child_killed {
            self.pending_clear_child_killed.remove(&id);
            if self.transcript_running.remove(&id) {
                self.resumed_nested.remove(&id);
                if !killed_descendants.contains(&id) {
                    killed_descendants.push(id.clone());
                }
            }
            self.running_subagents.remove(&id);
            self.insert_cut_off_nested(id);
        }
    }

    /// Whether `unread_live` holds an unflushed valid live `send_message(id)` after the latest
    /// stop ending `id`.
    fn has_unread_live_resume(&self, id: &NativeSessionId) -> bool {
        let mut resumed = false;
        for step in &self.unread_live {
            if step.ends(id, &self.subagent_parents) {
                resumed = false;
            }
            if step.resumes(id) {
                resumed = true;
            }
        }
        resumed
    }

    /// Records `id` as cut off on every unread live stop that ends `id`.
    fn mark_pending_live_cut_off(&mut self, id: &NativeSessionId) {
        let parents = &self.subagent_parents;
        for step in &mut self.unread_live {
            if step.ends(id, parents) {
                step.cut_off_nested.insert(id.clone());
            }
        }
    }

    /// Records nested Subagents that a transcript shows to be stopped. One that the parent
    /// messaged counts as its own too, so no later stop is for it either.
    fn drop_stopped_nested(&mut self, nested: &[NativeSessionId]) {
        for id in nested {
            self.running_subagents.remove(id);
            self.transcript_running.remove(id);
            self.resumed_nested.remove(id);
            self.answered_since_told.remove(id);
            self.stopped_while_idle.remove(id);
        }
        self.stopped_nested.extend(nested.iter().cloned());
    }

    /// Forgets that popped interrupts and unread live stops told Steady that `id` stopped, as an
    /// answer of the run that they ended replaced that. A stop from before that run told of an
    /// earlier one, which the answer doesn't replace.
    fn forget_replaced_stops(&mut self, id: &NativeSessionId) {
        let run_w = self
            .stopped_nested_runs
            .get(id)
            .and_then(|run| run.run_watermark)
            .unwrap_or(0);
        if !self.is_ahead_of_parent(id, run_w) {
            for popped in &mut self.popped_interrupts {
                popped.stopped_nested.remove(id);
            }
        }
        for stop_idx in self.unread_live_stops_at_or_after(id, run_w) {
            self.unread_live[stop_idx].stopped.remove(id);
            self.unread_live[stop_idx].stopped_nested.remove(id);
        }
    }

    /// Clears all nested-stop and cut-off tracking for `id` when its own parent starts or
    /// resumes it. When `id` is cut off on the timeline before an unread ancestor resume in
    /// `unread_live`, records the clear in chronological order on the first such ancestor-resume
    /// step after the latest `seen_by_poll` stop step that cuts off or ends `id`, rather than
    /// erasing earlier or later stop steps' `cut_off_nested`. When the ancestor resume is still in
    /// flight in `pending_calls` or no ancestor ran/completed in the parent transcript during this
    /// poll (so a left-out ancestor resume may still be ahead of an undelivered send in `parent`),
    /// records `id` in [`pending_cleared_cut_off_nested`](Self::pending_cleared_cut_off_nested).
    fn clear_nested_stop(
        &mut self,
        id: &NativeSessionId,
        is_new_start: bool,
        unread_stops_at_or_after: &[usize],
    ) {
        let was_stopped_or_cut_off = is_new_start
            || self.stopped_nested.contains(id)
            || self.stopped_by_starter.contains(id)
            || self.stopped_while_idle.contains(id)
            || self.cut_off_nested.contains(id)
            || self.is_cut_off_live(id);
        if was_stopped_or_cut_off {
            self.unawaited_nested_answers.remove(id);
        }
        if self.answered_since_told.contains(id) {
            self.forget_replaced_stops(id);
        }
        self.clear_stopped_nested_tracking(id);
        self.stopped_while_idle.remove(id);
        self.stale_for_starter_wake.remove(id);
        self.mark_stopped_children_stale_for_wake(id, true);
        let parents = &self.subagent_parents;
        if is_nested(id, parents) {
            let max_attach_idx = unread_stops_at_or_after
                .first()
                .copied()
                .unwrap_or(self.unread_live.len());
            let min_idx = self
                .unread_live
                .iter()
                .take(max_attach_idx)
                .rposition(|step| {
                    step.seen_by_poll
                        && (step.cut_off_nested.contains(id) || step.ends(id, parents))
                })
                .map_or(0, |idx| idx + 1);
            let ancestor_not_running = !has_ancestor(id, parents, |ancestor| {
                self.transcript_running.contains(ancestor)
                    || self.scratch.completed_in_poll.contains(ancestor)
            });
            let in_flight_ancestor_calls: Vec<ToolCallId> = self
                .scratch
                .in_flight_sends
                .iter()
                .filter(|(recipient, _)| {
                    has_ancestor(id, parents, |ancestor| ancestor == *recipient)
                })
                .flat_map(|(_, call_ids)| call_ids.iter().cloned())
                .collect();
            let ancestor_in_pending_calls = !in_flight_ancestor_calls.is_empty();
            let has_popped_interrupt = self.has_popped_interrupt();
            let has_unread_stop = self
                .unread_live
                .iter()
                .take(max_attach_idx)
                .skip(min_idx)
                .any(|step| step.ends(id, parents));
            let mut cut_off = self.cut_off_nested.clone();
            if is_new_start && !has_unread_stop && (has_popped_interrupt || ancestor_not_running) {
                cut_off.insert(id.clone());
            }
            let mut attached = None;
            let mut already_cleared = false;
            let mut saw_prompt = false;
            for (idx, step) in self.unread_live.iter().enumerate().take(max_attach_idx) {
                let clears_id = step.cleared_cut_off_nested.contains(id);
                step.apply_cut_off(&mut cut_off);
                if step.ends(id, parents) {
                    cut_off.insert(id.clone());
                }
                if idx >= min_idx {
                    if clears_id && !cut_off.contains(id) {
                        already_cleared = true;
                    } else if cut_off.contains(id)
                        || (!has_unread_stop && ancestor_not_running && saw_prompt)
                    {
                        already_cleared = false;
                        if step_resumes_ancestor_of(step, id, parents, Some(&cut_off)) {
                            attached = Some(idx);
                            break;
                        }
                    }
                    if step.prompt.is_some() {
                        saw_prompt = true;
                    }
                }
            }
            if let Some(idx) = attached {
                let step = &mut self.unread_live[idx];
                step.cut_off_nested.remove(id);
                step.cleared_cut_off_nested.insert(id.clone());
                self.strip_stale_re_cut_off_markers(id, idx);
                self.remove_pending_cleared_cut_off(id);
                self.pending_clear_child_killed.remove(id);
                return;
            }
            if already_cleared {
                return;
            }
            let should_defer = ancestor_in_pending_calls || ancestor_not_running;
            if should_defer && (cut_off.contains(id) || (is_new_start && has_popped_interrupt)) {
                self.strip_stale_re_cut_off_markers(id, max_attach_idx);
                self.pending_cleared_cut_off_nested.insert(id.clone());
                self.stamp_re_cut_off_pending_clear(id, unread_stops_at_or_after);
                let unread_prompts = self
                    .unread_live
                    .iter()
                    .filter(|step| step.prompt.is_some())
                    .count();
                if unread_prompts > 0 {
                    self.pending_clear_unread_prompts
                        .insert(id.clone(), unread_prompts);
                } else {
                    self.pending_clear_unread_prompts.remove(id);
                }
                self.pending_clear_child_killed.remove(id);
                for call_id in in_flight_ancestor_calls {
                    self.in_flight_cleared_cut_off
                        .entry(call_id)
                        .or_default()
                        .insert(id.clone());
                }
                return;
            }
        }
        self.cut_off_nested.remove(id);
        self.interrupted_nested.remove(id);
        self.cut_off_awaiting_ancestor_resume.remove(id);
        self.remove_pending_cleared_cut_off(id);
        self.pending_clear_child_killed.remove(id);
    }

    /// Records the poll frontier on [`unread_live`](Self::unread_live) after a clean poll: marks
    /// any unread `send_message` to a nested Subagent that is still cut off at that point in
    /// `unread_live` (with all started ancestors below `root` read without error, and not deferred
    /// in [`pending_cleared_cut_off_nested`](Self::pending_cleared_cut_off_nested)) as ignored,
    /// and marks every step `seen_by_poll`.
    fn mark_unread_live_poll_frontier(
        &mut self,
        root: &NativeSessionId,
        read_ok: &BTreeSet<NativeSessionId>,
    ) {
        let mut cut_off = self.cut_off_nested.clone();
        let mut pending_cleared = self.pending_cleared_cut_off_nested.clone();
        let mut watermark_cleared: BTreeSet<NativeSessionId> = self
            .watermarks
            .clear_watermarks
            .keys()
            .filter(|id| {
                self.cleared_after_parent_sends(id)
                    && !self
                        .popped_interrupts
                        .iter()
                        .any(|popped| popped.re_cut_off_watermark.contains(*id))
            })
            .cloned()
            .collect();
        for step in &mut self.unread_live {
            step.apply_cut_off(&mut cut_off);
            for id in &step.re_cut_off_pending_clear {
                pending_cleared.remove(id);
            }
            for id in &step.re_cut_off_watermark {
                watermark_cleared.remove(id);
            }
            if let Some(live) = step.call.as_mut().filter(|live| live.is_active_send())
                && let Some(recipient) = live.call.recipient()
            {
                let id = NativeSessionId::new(recipient);
                if is_cut_off_recipient(&id, &self.subagent_parents, &cut_off)
                    && !pending_cleared.contains(&id)
                    && !watermark_cleared.contains(&id)
                    && !self.watermarks.unresolved_clear_deps.contains_key(&id)
                    && all_ancestors_read(&id, root, &self.subagent_parents, read_ok)
                {
                    live.ignored_cut_off = true;
                }
            }
            step.seen_by_poll = true;
        }
    }

    /// Whether the run of `id` in `running_nested` is known to have begun after every unread live
    /// stop.
    fn is_running_past_live_stops(&self, id: &NativeSessionId) -> bool {
        self.running_nested.contains(id)
            && self
                .watermarks
                .running_nested_watermarks
                .get(id)
                .is_some_and(|&run_w| self.unread_live_stops_at_or_after(id, run_w).is_empty())
    }

    /// Whether an unread live step ends `id` (stops `id` or an ancestor, or told Steady it
    /// stopped).
    fn has_pending_live_stop(&self, id: &NativeSessionId) -> bool {
        self.unread_live
            .iter()
            .any(|step| step.ends(id, &self.subagent_parents))
    }

    /// Unread live steps preceding any `cleared_cut_off_nested` boundary for `id`.
    fn unread_live_before_clear(&self, id: &NativeSessionId) -> impl Iterator<Item = &LiveStep> {
        let nested = is_nested(id, &self.subagent_parents);
        let pending_clear = nested && self.pending_cleared_cut_off_nested.contains(id);
        self.unread_live.iter().take_while(move |step| {
            !(nested
                && step.cleared_cut_off_nested.contains(id)
                && !step.ends(id, &self.subagent_parents))
                && !(pending_clear && step.re_cut_off_pending_clear.contains(id))
        })
    }

    /// Whether an unread live stop ends `id` before any unread live resume of `id`.
    fn has_unread_stop_before_resume(&self, id: &NativeSessionId) -> bool {
        self.unread_live
            .iter()
            .take_while(|live| !live.resumes(id))
            .any(|live| live.ends(id, &self.subagent_parents))
    }

    /// Whether an unread live step ends `id` before any unread step carrying
    /// `cleared_cut_off_nested` for `id`, so a post-clear Turn's live stop is not mistaken for a
    /// stop of the current pre-clear run.
    fn has_pending_live_stop_before_clear(&self, id: &NativeSessionId) -> bool {
        self.unread_live_before_clear(id)
            .any(|step| step.ends(id, &self.subagent_parents))
    }

    /// Whether Steady was told that `id` stopped at a step preceding any `cleared_cut_off_nested`
    /// boundary for `id`.
    fn is_told_later_before_clear(&self, id: &NativeSessionId) -> bool {
        self.unread_live_before_clear(id)
            .any(|step| step.is_told(id))
    }

    /// Whether a transcript event in `starter` for `target` precedes a stop that already covers
    /// `starter` or `target` in this poll.
    fn is_pre_stop(
        &self,
        starter: &NativeSessionId,
        target: &NativeSessionId,
        stopped_in_poll: &BTreeSet<NativeSessionId>,
    ) -> bool {
        self.is_stopped_or_under(starter, stopped_in_poll)
            || self.is_killed_or_under(target)
            || self.scratch.is_unresumed_after_stop_all(starter)
    }

    /// Whether an unread live stop will report `id` once the parent transcript reaches it (either
    /// `id` is already in `transcript_running`, or an earlier unread live `send_message` will put
    /// it there before the stop).
    fn will_reach_live_stop(&self, id: &NativeSessionId) -> bool {
        let nested = is_nested(id, &self.subagent_parents);
        let mut cut_off = self.is_cut_off_in_transcript(id);
        let mut running = self.transcript_running.contains(id);
        for step in &self.unread_live {
            if running && step.ends(id, &self.subagent_parents) {
                return true;
            }
            if nested && step.cleared_cut_off_nested.contains(id) {
                if cut_off && !step.cut_off_nested.contains(id) {
                    running = false;
                }
                cut_off = false;
            }
            if nested && step.cut_off_nested.contains(id) {
                cut_off = true;
            }
            if step.resumes(id) && !(nested && cut_off) {
                running = true;
            }
        }
        false
    }

    /// Returns the persisted pre-stop run counter for a stopped nested Subagent, seeding with
    /// one active starter run when loaded from a v1 blob without `stopped_nested_runs`.
    fn stopped_nested_run_mut(&mut self, id: &NativeSessionId) -> &mut StoppedNestedRun {
        self.stopped_nested_runs
            .entry(id.clone())
            .or_insert_with(StoppedNestedRun::running_in_starter)
    }

    /// Returns the persisted post-clear run counter for a stopped nested Subagent, replacing any
    /// missing or stale pre-clear entry with an idle post-clear counter.
    fn post_clear_stopped_nested_run_mut(&mut self, id: &NativeSessionId) -> &mut StoppedNestedRun {
        let run = self
            .stopped_nested_runs
            .entry(id.clone())
            .or_insert_with(StoppedNestedRun::idle_post_clear);
        if !run.post_clear {
            *run = StoppedNestedRun::idle_post_clear();
        }
        run
    }

    /// Records a nested Subagent under an ancestor stop with `run` pre-stop runs remaining. When
    /// `told_steady` is true, Steady currently shows `id` as `Stopped`; when false, Steady has
    /// not been told `Stopped` yet (or an answer replaced `Stopped`).
    fn record_stopped_nested(
        &mut self,
        id: NativeSessionId,
        run: StoppedNestedRun,
        told_steady: bool,
    ) {
        self.stopped_nested_runs.insert(id.clone(), run);
        if told_steady {
            self.answered_since_told.remove(&id);
        } else {
            self.answered_since_told.insert(id.clone());
        }
        self.stopped_nested.insert(id);
    }

    /// Marks an already-cut-off nested Subagent `id` as stopped for the rest of the poll (adding it
    /// to `stopped_in_poll`, which affects later `is_pre_stop` checks) and as `stopped_while_idle`
    /// once its completion is read in its starter's transcript. When `was_awaited_run` is false,
    /// records this completion as unawaited-answer debt in `unawaited_nested_answers` (instead of
    /// folding it into `stopped_nested_runs`) so a later pre-stop starter `send_message` is not
    /// canceled by that debt.
    fn note_idle_cut_off_completion(
        &mut self,
        id: &NativeSessionId,
        was_awaited_run: bool,
        stopped_in_poll: &mut BTreeSet<NativeSessionId>,
    ) {
        stopped_in_poll.insert(id.clone());
        self.stopped_while_idle.insert(id.clone());
        if !was_awaited_run {
            self.note_unawaited_nested_answer(id);
        }
    }

    /// Settles stopped/idle accounting for a `messaged_with_start` nested Subagent whose runs in
    /// this poll all finished (`count.is_over()`).
    fn settle_completed_messaged_with_start(
        &mut self,
        id: NativeSessionId,
        count: &RunCount,
        has_pending_live_stop: bool,
        deferred_finished: &[Vec<DeferredEvent>],
    ) {
        if has_pending_live_stop || self.stopped_nested.contains(&id) {
            let told_steady = last_deferred_is_stopped(deferred_finished, &id);
            let mut run = StoppedNestedRun::from_run_count(count);
            if run.balance < 0 {
                *self.unawaited_nested_answers.entry(id.clone()).or_default() +=
                    (-run.balance) as usize;
                run.balance = 0;
            }
            run.post_clear = self.is_cleared_later(&id);
            if self.stopped_by_starter.contains(&id) {
                run.stop_by_starter();
            }
            if !has_pending_live_stop
                && !told_steady
                && run.balance <= 0
                && !run.post_clear
                && !self.is_protected_by_clear_watermark(&id)
            {
                self.stopped_while_idle.insert(id.clone());
            }
            self.record_stopped_nested(id, run, told_steady);
        } else if self.is_active_cut_off_in_transcript(&id) {
            self.stopped_while_idle.insert(id.clone());
            if count.answered > count.begun {
                *self.unawaited_nested_answers.entry(id).or_default() +=
                    count.answered - count.begun;
            }
        }
    }

    /// Records that `id`'s own starter stopped it in its transcript, returning whether it still
    /// had an unanswered pre-stop run. Keeps any negative balance (answers already read ahead of
    /// an unread parent `send_message`) so a later poll does not invent a stopped run.
    fn record_starter_stop(&mut self, id: &NativeSessionId) -> bool {
        self.stopped_by_starter.insert(id.clone());
        self.stopped_nested_runs
            .get_mut(id)
            .is_some_and(StoppedNestedRun::stop_by_starter)
    }

    /// Emits `Stopped` for any stopped child of `conversation` whose earlier answer replaced a
    /// live stop while a later pre-stop run remains unanswered and no live stop is waiting to
    /// report it.
    fn take_pending_nested_stops(
        &mut self,
        conversation: &NativeSessionId,
        killed_descendants: &[NativeSessionId],
        stopped_by_parent: &BTreeSet<NativeSessionId>,
    ) -> Vec<Event> {
        let pending: Vec<NativeSessionId> = self
            .stopped_nested_runs
            .iter()
            .filter(|(id, run)| {
                run.balance > 0
                    && self.subagent_parents.get(*id) == Some(conversation)
                    && !killed_descendants.contains(*id)
                    && !stopped_by_parent.contains(*id)
                    && !self.will_reach_live_stop(id)
                    && !self
                        .watermarks
                        .held_answers_before_parent_send
                        .contains_key(*id)
            })
            .map(|(id, _)| id.clone())
            .collect();
        let mut stops = Vec::new();
        for id in pending {
            if self.answered_since_told.remove(&id) {
                self.stopped_while_idle.remove(&id);
                self.note_told_by_poll(&id);
                stops.push(stopped_event(&id));
            }
        }
        stops
    }

    /// Marks the earliest popped interrupt or unread live stop that ended `id`'s tracked run as the
    /// one that Steady was told of, so that reaching it doesn't report the run again.
    fn note_told_by_poll(&mut self, id: &NativeSessionId) {
        if let Some(run) = self.stopped_nested_runs.get(id)
            && run.stop_watermark.is_none()
        {
            self.note_told_of_run(id, run.run_watermark.unwrap_or(0));
        }
    }

    /// Like [`note_told_by_poll`](Self::note_told_by_poll), for a run that began at `run_w`.
    fn note_told_of_run(&mut self, id: &NativeSessionId, run_w: usize) {
        if !self.is_ahead_of_parent(id, run_w)
            && let Some(popped) = self.popped_interrupts.front_mut()
        {
            popped.stopped_nested.insert(id.clone());
        } else if let Some(&idx) = self.unread_live_stops_at_or_after(id, run_w).first() {
            self.unread_live[idx].stopped_nested.insert(id.clone());
        }
    }

    /// Whether a child transcript's `send_message` from an idle-stopped `sender` to `recipient`
    /// belongs to a post-interrupt Turn whose live post-prompt `send_message` is still unread in
    /// `unread_live`, so it must clear `sender` from `stopped_in_poll` instead of being treated as
    /// pre-stop.
    fn should_defer_post_prompt_send(
        &self,
        sender: &NativeSessionId,
        recipient: &NativeSessionId,
        stopped_by_child: &BTreeSet<NativeSessionId>,
    ) -> bool {
        self.stopped_while_idle.contains(sender)
            && !self.is_stopped_or_under(sender, &self.stopped_subagents)
            && !self.is_stopped_or_under(sender, stopped_by_child)
            && !self.stopped_nested.contains(sender)
            && !self.is_killed_or_under(recipient)
            && !self.scratch.is_unresumed_after_stop_all(sender)
            && self.has_unended_post_prompt_send_under(recipient)
    }

    /// Whether a popped interrupt is active and `unread_live` holds an active post-prompt
    /// `send_message` targeting `recipient` or a descendant of `recipient` that no later step in
    /// `unread_live` ends.
    fn has_unended_post_prompt_send_under(&self, recipient: &NativeSessionId) -> bool {
        if !self.has_popped_interrupt() {
            return false;
        }
        let parents = &self.subagent_parents;
        let Some(prompt_idx) = self
            .unread_live
            .iter()
            .position(|step| step.prompt.is_some())
        else {
            return false;
        };
        for (offset, step) in self.unread_live.iter().skip(prompt_idx + 1).enumerate() {
            let Some(target) = step.resumed().map(NativeSessionId::new) else {
                continue;
            };
            let matches_recipient = &target == recipient
                || has_ancestor(&target, parents, |ancestor| ancestor == recipient);
            if !matches_recipient {
                continue;
            }
            if !self
                .unread_live
                .iter()
                .skip(prompt_idx + 1 + offset + 1)
                .any(|later| later.ends(&target, parents))
            {
                return true;
            }
        }
        false
    }

    /// The Subagents that are stopped as far as live output says (including started Subagents
    /// stopped while idle, unless an in-flight `send_message` is resuming them or an ancestor).
    fn stopped_live(&self) -> BTreeSet<NativeSessionId> {
        let mut stopped = self.stopped_subagents.clone();
        let parents = &self.subagent_parents;
        for id in &self.stopped_while_idle {
            let in_flight = self.scratch.in_flight_sends.contains_key(id)
                || has_ancestor(id, parents, |ancestor| {
                    self.scratch.in_flight_sends.contains_key(ancestor)
                });
            if !in_flight {
                stopped.insert(id.clone());
            }
        }
        let mut cut_off = self.cut_off_nested.clone();
        for (idx, step) in self.unread_live.iter().enumerate() {
            let rest = self.unread_live.iter().skip(idx + 1);
            cut_off.extend(self.unread_child_starts_cut_off_by(step, rest));
            step.apply_to(&mut stopped, &mut cut_off, &self.subagent_parents);
        }
        stopped
    }

    /// Records one unawaited answer for direct Subagent `id`, pairing it with a same-poll bypass
    /// credit in [`PollScratch::unawaited_stopped_answers`].
    fn note_unawaited_direct_answer(&mut self, id: &NativeSessionId) {
        *self.unawaited_direct_answers.entry(id.clone()).or_default() += 1;
        self.scratch.note_unawaited_stopped_answer(id);
    }

    /// Clears persisted and same-poll unawaited direct-answer debt for `id` on a post-stop resume.
    fn clear_direct_unawaited_debt(&mut self, id: &NativeSessionId) {
        self.unawaited_direct_answers.remove(id);
        self.scratch.unawaited_stopped_answers.remove(id);
    }

    /// Cancels one unit of persisted unawaited direct-answer debt for `id`, returning `true` when
    /// an entry was consumed.
    fn take_unawaited_direct_answer(&mut self, id: &NativeSessionId) -> bool {
        take_count(&mut self.unawaited_direct_answers, id)
    }

    /// Records one unawaited answer for nested Subagent `id`, pairing it with a same-poll bypass
    /// credit in [`PollScratch::unawaited_stopped_answers`].
    fn note_unawaited_nested_answer(&mut self, id: &NativeSessionId) {
        *self.unawaited_nested_answers.entry(id.clone()).or_default() += 1;
        self.scratch.note_unawaited_stopped_answer(id);
    }

    /// Cancels one unit of persisted unawaited nested-answer debt for `id`, returning `true` when
    /// an entry was consumed.
    fn take_unawaited_nested_answer(&mut self, id: &NativeSessionId) -> bool {
        take_count(&mut self.unawaited_nested_answers, id)
    }

    /// Removes and returns all persisted unawaited nested-answer debt for `id`.
    fn take_all_unawaited_nested_answers(&mut self, id: &NativeSessionId) -> usize {
        self.unawaited_nested_answers.remove(id).unwrap_or(0)
    }

    /// Folds any persisted pre-stop unawaited nested-answer debt for `id` into a positive
    /// `stopped_nested_runs` balance when a stop hits `id`, leaving any excess debt in
    /// `unawaited_nested_answers` so a later pre-stop starter `send_message` is not canceled.
    fn fold_unawaited_nested_into_stop(&mut self, id: &NativeSessionId, told_steady: bool) {
        let Some(run) = self.stopped_nested_runs.get_mut(id) else {
            return;
        };
        if run.balance <= 0 {
            return;
        }
        let Some(available) = self.unawaited_nested_answers.get(id).copied() else {
            return;
        };
        let consume = available.min(run.balance as usize);
        if consume == 0 {
            return;
        }
        if consume == available {
            self.unawaited_nested_answers.remove(id);
        } else if let Some(entry) = self.unawaited_nested_answers.get_mut(id) {
            *entry -= consume;
        }
        run.balance -= consume as i64;
        if !told_steady && run.balance <= 0 {
            self.answered_since_told.insert(id.clone());
        }
    }

    /// Marks `conversation` as running (or settles its stop if it was stopped while idle) when
    /// one of its own Subagents reports `Completed` in `conversation`'s transcript.
    fn wake_starter_from_answer(
        &mut self,
        conversation: &NativeSessionId,
        wake: AnswerWake,
        stopped_in_poll: &BTreeSet<NativeSessionId>,
        woken_stopped: &mut Vec<NativeSessionId>,
    ) {
        if !wake.from_idle_starter_send {
            self.scratch.woken_in_poll.insert(conversation.clone());
        }
        if wake.child_is_stale {
            return;
        }
        let nested = is_nested(conversation, &self.subagent_parents);
        let has_post_clear_run = nested && self.has_post_clear_nested_run(conversation);
        let is_post_clear_wake = nested
            && wake.child_is_post_clear
            && (has_post_clear_run || self.is_cleared_later(conversation));
        if nested
            && (self.is_cleared_later(conversation) || has_post_clear_run)
            && !is_post_clear_wake
        {
            return;
        }
        let has_popped_interrupt = self.has_popped_interrupt();
        if self.scratch.answered_in_poll.contains(conversation) && !wake.proven_after_starter_answer
        {
            let bypass = !wake.from_idle_starter_send
                && self.scratch.take_unawaited_stopped_answer(conversation);
            if !bypass {
                if !wake.from_idle_starter_send
                    && (nested
                        || !self.stopped_subagents.contains(conversation)
                        || self.allows_pre_interrupt_answer(conversation))
                {
                    self.woken_for_idle_report.insert(conversation.clone());
                }
                return;
            }
        }
        let pending_live_stop =
            self.has_pending_live_stop_before_clear(conversation) && !is_post_clear_wake;
        let was_stopped_while_idle = self.stopped_while_idle.contains(conversation);
        let already_running = if nested {
            self.running_nested.contains(conversation)
                || (!is_post_clear_wake && self.transcript_running.contains(conversation))
        } else {
            self.transcript_running.contains(conversation)
                || (!pending_live_stop
                    && !was_stopped_while_idle
                    && self.running_subagents.contains(conversation))
        };
        if already_running {
            if !wake.from_idle_starter_send {
                if !nested {
                    self.take_unawaited_direct_answer(conversation);
                }
                if (!nested && !self.transcript_running.contains(conversation))
                    || (nested && self.stopped_nested.contains(conversation))
                {
                    self.woken_for_idle_report.insert(conversation.clone());
                }
                if nested
                    && !self.take_unawaited_nested_answer(conversation)
                    && !self.running_nested.contains(conversation)
                    && self.stopped_nested.contains(conversation)
                    && !self.stopped_by_starter.contains(conversation)
                {
                    self.stopped_nested_run_mut(conversation).begin_from_wake();
                }
            }
            return;
        }
        let behind_stop_only = nested
            && !is_post_clear_wake
            && !wake.child_was_stopped
            && !was_stopped_while_idle
            && !self.is_stopped_or_under(conversation, &self.stopped_subagents)
            && !self.stopped_nested.contains(conversation)
            && !self.is_stopped_or_under(conversation, stopped_in_poll)
            && !self.is_killed_or_under(conversation)
            && !self.scratch.is_unresumed_after_stop_all(conversation)
            && wake.starter_watermark.is_some_and(|w| {
                self.confirmed_stop_watermarks(conversation)
                    .range(w..)
                    .next()
                    .is_some()
            });
        let already_stopped = if is_post_clear_wake {
            wake.child_was_stopped
                || was_stopped_while_idle
                || self.is_cut_off_live(conversation)
                || self.post_clear_live_stop(conversation).is_some()
                || self.stopped_by_starter.contains(conversation)
        } else {
            wake.child_was_stopped
                || was_stopped_while_idle
                || (nested && !behind_stop_only && self.is_cut_off_live(conversation))
                || self.is_stopped_or_under(conversation, &self.stopped_subagents)
                || self.stopped_nested.contains(conversation)
                || self.is_stopped_or_under(conversation, stopped_in_poll)
                || self.is_killed_or_under(conversation)
                || self.scratch.is_unresumed_after_stop_all(conversation)
        };
        if pending_live_stop && !was_stopped_while_idle {
            if !wake.from_idle_starter_send {
                let has_active_nested_stop =
                    nested && self.has_active_stopped_nested_run(conversation);
                let needs_pending_stop = (!self.is_told_later_before_clear(conversation)
                    && !self.stopped_subagents.contains(conversation)
                    && !self.stopped_nested.contains(conversation))
                    || ((nested || self.is_told_later_before_clear(conversation))
                        && self.answered_since_told.contains(conversation)
                        && !has_active_nested_stop);
                if needs_pending_stop {
                    if nested {
                        self.woken_for_idle_report.insert(conversation.clone());
                        if !self.take_unawaited_nested_answer(conversation) {
                            self.stopped_nested.insert(conversation.clone());
                            self.answered_since_told.insert(conversation.clone());
                            let run = self
                                .stopped_nested_runs
                                .entry(conversation.clone())
                                .or_insert_with(StoppedNestedRun::idle);
                            run.begin_from_wake();
                            if run.balance > 0 {
                                self.transcript_running.insert(conversation.clone());
                            }
                        }
                    } else if !self.take_unawaited_direct_answer(conversation) {
                        self.woken_for_idle_report.insert(conversation.clone());
                        self.transcript_running.insert(conversation.clone());
                    }
                } else {
                    self.woken_for_idle_report.insert(conversation.clone());
                    if !nested {
                        self.take_unawaited_direct_answer(conversation);
                    } else if !self.take_unawaited_nested_answer(conversation)
                        && self.stopped_nested.contains(conversation)
                        && !self.stopped_by_starter.contains(conversation)
                    {
                        self.stopped_nested_run_mut(conversation).begin_from_wake();
                    }
                }
            }
        } else if already_stopped {
            if wake.child_was_stopped && !wake.from_idle_starter_send {
                if self.stopped_while_idle.contains(conversation) {
                    if nested {
                        if !self.stopped_by_starter.contains(conversation) {
                            self.woken_for_idle_report.insert(conversation.clone());
                        }
                        if !is_post_clear_wake
                            && !self.stopped_by_starter.contains(conversation)
                            && self.take_unawaited_nested_answer(conversation)
                        {
                            return;
                        }
                        let post_clear_stop = is_post_clear_wake
                            .then(|| self.post_clear_live_stop(conversation))
                            .flatten();
                        let run = if post_clear_stop.is_some() {
                            self.post_clear_stopped_nested_run_mut(conversation)
                        } else {
                            self.stopped_nested_runs
                                .entry(conversation.clone())
                                .or_insert_with(StoppedNestedRun::idle)
                        };
                        run.begin_from_wake();
                        if run.balance > 0 {
                            self.stopped_while_idle.remove(conversation);
                            if let Some((stop_idx, _)) = post_clear_stop {
                                self.unread_live[stop_idx]
                                    .stopped_nested
                                    .insert(conversation.clone());
                            }
                            woken_stopped.push(conversation.clone());
                            self.answered_since_told.remove(conversation);
                            self.stopped_nested.insert(conversation.clone());
                        }
                    } else if wake
                        .starter_watermark
                        .is_some_and(|w| self.is_ahead_of_parent(conversation, w))
                    {
                        // An unread root message started it again after that stop, so this answer
                        // wakes no idle Subagent.
                        self.woken_for_idle_report.insert(conversation.clone());
                    } else if !self.take_unawaited_direct_answer(conversation) {
                        if has_popped_interrupt || self.allows_pre_interrupt_answer(conversation) {
                            self.woken_for_idle_report.insert(conversation.clone());
                        }
                        self.stopped_while_idle.remove(conversation);
                        woken_stopped.push(conversation.clone());
                        self.answered_since_told.remove(conversation);
                        let was_already_stopped = self.stopped_subagents.contains(conversation);
                        self.stopped_subagents.insert(conversation.clone());
                        if !was_already_stopped && has_popped_interrupt {
                            self.interrupted_subagents.insert(conversation.clone());
                        }
                    }
                } else {
                    if (nested
                        || has_popped_interrupt
                        || self.allows_pre_interrupt_answer(conversation))
                        && !self.stopped_by_starter.contains(conversation)
                    {
                        self.woken_for_idle_report.insert(conversation.clone());
                    }
                    if nested && !self.stopped_by_starter.contains(conversation) {
                        if let Some((stop_idx, told_after_clear)) = is_post_clear_wake
                            .then(|| self.post_clear_live_stop(conversation))
                            .flatten()
                        {
                            let run = self.post_clear_stopped_nested_run_mut(conversation);
                            run.begin_from_wake();
                            let balance_positive = run.balance > 0;
                            self.stopped_nested.insert(conversation.clone());
                            if balance_positive
                                && (!told_after_clear
                                    || self.answered_since_told.contains(conversation))
                            {
                                self.unread_live[stop_idx]
                                    .stopped_nested
                                    .insert(conversation.clone());
                                woken_stopped.push(conversation.clone());
                                self.answered_since_told.remove(conversation);
                            }
                        } else if is_post_clear_wake
                            && self.popped_interrupts.iter().any(|popped| {
                                popped.re_cut_off_pending_clear.contains(conversation)
                            })
                        {
                            let run = self.post_clear_stopped_nested_run_mut(conversation);
                            run.begin_from_wake();
                            let balance_positive = run.balance > 0;
                            let was_stopped = self.stopped_nested.contains(conversation);
                            self.stopped_nested.insert(conversation.clone());
                            if balance_positive
                                && (!was_stopped || self.answered_since_told.contains(conversation))
                            {
                                woken_stopped.push(conversation.clone());
                                self.answered_since_told.remove(conversation);
                            }
                        } else if self.stopped_nested.contains(conversation)
                            && (is_post_clear_wake
                                || !self.take_unawaited_nested_answer(conversation))
                        {
                            self.stopped_nested_run_mut(conversation).begin_from_wake();
                        }
                    }
                }
            } else if !wake.from_idle_starter_send
                && (nested
                    || has_popped_interrupt
                    || self.allows_pre_interrupt_answer(conversation))
                && !self.stopped_by_starter.contains(conversation)
            {
                self.woken_for_idle_report.insert(conversation.clone());
            }
        } else if nested {
            if !self.take_unawaited_nested_answer(conversation) {
                self.running_nested.insert(conversation.clone());
                if let Some(w) = wake.starter_watermark {
                    self.watermarks
                        .running_nested_watermarks
                        .insert(conversation.clone(), w);
                } else {
                    self.watermarks
                        .running_nested_watermarks
                        .remove(conversation);
                }
            }
            self.woken_for_idle_report.insert(conversation.clone());
            self.clear_cut_off_awaiting_under_after_wake(conversation);
        } else if !has_popped_interrupt {
            if !self.take_unawaited_direct_answer(conversation) {
                self.running_subagents.insert(conversation.clone());
                self.transcript_running.insert(conversation.clone());
                self.note_direct_wake_watermark(conversation, wake.child_watermark);
            }
            self.woken_for_idle_report.insert(conversation.clone());
            self.clear_cut_off_awaiting_under_after_wake(conversation);
        } else {
            self.woken_for_idle_report.insert(conversation.clone());
        }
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

    /// Configures Stead's stdio MCP server for `session/new` / `session/resume` / `session/load` /
    /// `session/fork` and pre-approval of its named v1 tools.
    #[must_use]
    pub fn with_mcp_server(mut self, mcp_server: McpServerSpec) -> Self {
        self.inner = self.inner.with_mcp_server(mcp_server);
        self
    }

    /// Configures Stead's fixed instructions text for this process (`_meta.antigravity.systemPrompt.append`
    /// when advertised, or prompt-borne fallback otherwise).
    #[must_use]
    pub fn with_instructions(mut self, instructions: impl Into<String>) -> Self {
        self.inner = self.inner.with_instructions(instructions);
        self
    }

    /// Seeds prompt-borne instructions already delivered in an earlier process of this session
    /// (used only when agy does not advertise `_meta.antigravity.systemPrompt.append`).
    #[must_use]
    pub fn with_prompt_instructions_delivered(
        mut self,
        fingerprint: impl Into<String>,
        message_id: Option<String>,
    ) -> Self {
        self.inner = self
            .inner
            .with_prompt_instructions_delivered(fingerprint, message_id);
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

    /// Advances the parent transcript polling cursor to at least `cursor` so a newly forked
    /// session does not re-poll historical parent steps that `agy` copied into the fork.
    pub fn advance_parent_cursor(&mut self, cursor: Anchor) {
        if cursor.kind != AnchorKind::AgyStepIndex {
            return;
        }
        let Some(step) = agy_step_number(&cursor) else {
            return;
        };
        let current_step = self
            .child_poll
            .parent_cursor
            .as_ref()
            .and_then(agy_step_number);
        if current_step.is_none_or(|cur| step > cur) {
            self.child_poll.parent_cursor = Some(cursor);
        }
        if self
            .child_poll
            .highest_parent_step
            .is_none_or(|highest| step > highest)
        {
            self.child_poll.highest_parent_step = Some(step);
        }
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
        let mut seed_woken: BTreeSet<NativeSessionId> = BTreeSet::new();
        loop {
            let mut next = self.child_poll.clone();
            next.scratch.live_ended = live_ended;
            next.woken_for_idle_report
                .extend(seed_woken.iter().cloned());
            for (call_id, pending) in &self.pending_calls {
                if let Some(recipient) = pending.call.recipient() {
                    next.scratch
                        .in_flight_sends
                        .entry(NativeSessionId::new(recipient))
                        .or_default()
                        .push(call_id.clone());
                }
            }
            let mut queue: VecDeque<NativeSessionId> = VecDeque::new();
            let mut visited: BTreeSet<NativeSessionId> = BTreeSet::new();
            queue.push_back(parent.clone());
            visited.insert(parent.clone());
            let mut events = Vec::new();
            // `SubagentFinished` events are emitted after all child conversations' transcript
            // events so the mapper sees a child's real AssistantMessage before finishing it, and
            // reversed across BFS order so nested subagents finish before their parents. If one
            // poll reads that the parent resumed a nested Subagent after a stop, and that
            // Subagent's new answer to the one that started it, the answer is therefore emitted
            // before the older stop.
            let mut deferred_finished: Vec<Vec<DeferredEvent>> = Vec::new();
            // Subagents stopped by now, whose newly discovered unpolled descendants must
            // immediately emit `SubagentFinished(Stopped)` and whose pre-kill `send_message` steps
            // must not resurrect killed descendants. Filled once the parent transcript, which can
            // resume one, is read.
            let mut stopped_in_poll: BTreeSet<NativeSessionId> = BTreeSet::new();
            // Those whose stop the parent transcript told of in this poll, unless it also resumed
            // them after. What their own parents' transcripts say about the same run must not
            // report it again.
            let mut stopped_by_parent: BTreeSet<NativeSessionId> = BTreeSet::new();
            // Those whose stop another Subagent's transcript told of in this poll.
            let mut stopped_by_child: BTreeSet<NativeSessionId> = BTreeSet::new();
            let mut killed_descendants: Vec<NativeSessionId> = Vec::new();
            let mut killed_descendant_watermarks: BTreeMap<NativeSessionId, usize> =
                BTreeMap::new();
            let mut woken_stopped: Vec<NativeSessionId> = Vec::new();
            let mut read_ok: BTreeSet<NativeSessionId> = BTreeSet::new();
            let mut suppressed_idle: BTreeSet<NativeSessionId> = BTreeSet::new();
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
                    let mut parent_deferred: Vec<DeferredEvent> = Vec::new();
                    let flush_parent_stops = |next: &ChildPollState,
                                              parent_finished: &mut Vec<Event>,
                                              parent_deferred: &mut Vec<DeferredEvent>,
                                              killed_descendants: &[NativeSessionId],
                                              killed_descendant_watermarks: &mut BTreeMap<
                        NativeSessionId,
                        usize,
                    >| {
                        for event in parent_finished.drain(..) {
                            let stop_watermark =
                                stopped_subagent(&event).map(|id| next.parent_sends_for(&id));
                            parent_deferred
                                .push(DeferredEvent::at_watermark(event, stop_watermark));
                        }
                        for id in killed_descendants {
                            killed_descendant_watermarks
                                .entry(id.clone())
                                .or_insert_with(|| {
                                    next.stopped_nested_runs
                                        .get(id)
                                        .and_then(|run| run.stop_watermark)
                                        .unwrap_or_else(|| next.parent_sends_for(id))
                                });
                        }
                    };
                    let mut open_calls = BTreeMap::new();
                    match reader.read_for_adapter(
                        &parent,
                        next.parent_cursor.as_ref(),
                        &next.woken_for_idle_report,
                    ) {
                        Ok(parent_read) => {
                            let read = parent_read.events;
                            let handled_prompt_stops = parent_read.notes.handled_prompt_stops;
                            next.watermarks.parent_sent_messages =
                                parent_read.notes.prior_sent_messages;
                            suppressed_idle.extend(parent_read.notes.suppressed_idle);
                            early_reads = next.register_messaged_starts(
                                reader,
                                &parent,
                                &read,
                                &mut suppressed_idle,
                            );
                            next.resolve_unresolved_deps(
                                reader,
                                &parent,
                                &mut early_reads,
                                &mut suppressed_idle,
                            );
                            for SessionEvent { event, .. } in &read {
                                match &event.kind {
                                    EventKind::ToolCallStarted {
                                        tool_name, input, ..
                                    } => {
                                        if let Some(call) = SubagentCall::new(tool_name, input)
                                            && let Some(recipient) = call.recipient()
                                        {
                                            *next
                                                .scratch
                                                .pending_parent_sends
                                                .entry(NativeSessionId::new(recipient))
                                                .or_default() += 1;
                                        }
                                    }
                                    EventKind::UserMessage { content, .. } => {
                                        *next
                                            .scratch
                                            .pending_parent_prompts
                                            .entry(user_message_prompt(content))
                                            .or_default() += 1;
                                    }
                                    _ => {}
                                }
                            }
                            let steps: Vec<&[SessionEvent]> = read
                                .chunk_by(|a, b| a.event.anchor == b.event.anchor)
                                .collect();
                            for (step_idx, &step) in steps.iter().enumerate() {
                                if !live_ended && !next.live_reported(step, &open_calls) {
                                    return Ok(Vec::new());
                                }
                                if !is_parent_system_message_step(step) {
                                    next.last_prompt_handled_interrupt = false;
                                    next.pending_clear_unread_prompts
                                        .retain(|_, unread_prompts| *unread_prompts > 0);
                                }
                                let mut live_call = None;
                                let mut step_had_kill = false;
                                let mut handled_interrupt_in_step = false;
                                let mapper_stopped_parent = mapper_stopped_in_step(step);
                                let step_prompt = step.iter().find_map(|se| match &se.event.kind {
                                    EventKind::UserMessage { content, .. } => {
                                        Some(user_message_prompt(content))
                                    }
                                    _ => None,
                                });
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
                                            if let Some(call) = SubagentCall::new(tool_name, input)
                                            {
                                                open_calls.insert(call_id.clone(), call);
                                            }
                                        }
                                        EventKind::ToolCallFinished {
                                            call_id, status, ..
                                        } => {
                                            if let Some(call) = open_calls.remove(call_id) {
                                                if let Some(recipient) = call.recipient() {
                                                    let id = NativeSessionId::new(recipient);
                                                    if let Some(count) = next
                                                        .scratch
                                                        .pending_parent_sends
                                                        .get_mut(&id)
                                                    {
                                                        *count = count.saturating_sub(1);
                                                    }
                                                }
                                                live_call = next.pass_live_call(
                                                    &call,
                                                    *status,
                                                    &mut parent_finished,
                                                    &mut killed_descendants,
                                                );
                                                flush_parent_stops(
                                                    &next,
                                                    &mut parent_finished,
                                                    &mut parent_deferred,
                                                    &killed_descendants,
                                                    &mut killed_descendant_watermarks,
                                                );
                                                if *status == ToolCallStatus::Completed
                                                    && let Some(recipient) = call.recipient()
                                                {
                                                    let id = NativeSessionId::new(recipient);
                                                    next.note_parent_send_completed(&id);
                                                }
                                                if live_call.is_none()
                                                    && *status == ToolCallStatus::Completed
                                                {
                                                    next.scratch.note_parent_stop(&call);
                                                    if let Some(target) = call.stops() {
                                                        step_had_kill = true;
                                                        let matched_direct: Vec<NativeSessionId> =
                                                            next.started_subagents
                                                                .iter()
                                                                .filter(|id| {
                                                                    next.subagent_parents
                                                                .get(*id)
                                                                .is_none_or(|p| p == &parent)
                                                                && target.names(id)
                                                                && !next.unread_live.iter().any(
                                                                    |step| {
                                                                        step.call.as_ref().and_then(
                                                                            |live| {
                                                                                live.started
                                                                                    .as_ref()
                                                                            },
                                                                        ) == Some(*id)
                                                                    },
                                                                )
                                                                })
                                                                .cloned()
                                                                .collect();
                                                        for id in matched_direct {
                                                            if !next.in_popped_interrupt()
                                                                || !next
                                                                    .unread_live
                                                                    .iter()
                                                                    .any(|live| live.resumes(&id))
                                                            {
                                                                next.cut_off_descendants(&id);
                                                            } else {
                                                                let parents =
                                                                    &next.subagent_parents;
                                                                next.interrupted_nested.retain(
                                                                    |nested| {
                                                                        !has_ancestor(
                                                                            nested,
                                                                            parents,
                                                                            |ancestor| {
                                                                                ancestor == &id
                                                                            },
                                                                        )
                                                                    },
                                                                );
                                                            }
                                                            if !mapper_stopped_parent.contains(&id)
                                                            {
                                                                next.stop_parent_subagent(
                                                                    id,
                                                                    true,
                                                                    &mut parent_finished,
                                                                    &mut killed_descendants,
                                                                );
                                                            }
                                                        }
                                                    }
                                                    if let Some(recipient) = call.recipient() {
                                                        let id = NativeSessionId::new(recipient);
                                                        next.maybe_flush_pending_clear_for_send(
                                                            &id,
                                                        );
                                                        let pre_interrupt = next
                                                            .interrupted_nested
                                                            .contains(&id)
                                                            && !(next.is_cleared_later(&id)
                                                                && !next
                                                                    .cleared_after_parent_sends_from_prior_poll(&id)
                                                                && (next
                                                                    .has_post_clear_nested_run(
                                                                        &id,
                                                                    )
                                                                    || next
                                                                        .has_later_clear_and_stop(
                                                                            &id,
                                                                        )));
                                                        if !next.is_cut_off_in_transcript(&id)
                                                            || pre_interrupt
                                                        {
                                                            next.stopped_by_interrupt_record
                                                                .remove(&id);
                                                            if next.stopped_subagents.remove(&id)
                                                                && !is_nested(
                                                                    &id,
                                                                    &next.subagent_parents,
                                                                )
                                                            {
                                                                next.clear_direct_unawaited_debt(
                                                                    &id,
                                                                );
                                                            }
                                                            if next.started_subagents.contains(&id)
                                                            {
                                                                next.begin_run(id.clone());
                                                            }
                                                            next.apply_pending_cleared_under(&id);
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
                                            let resumed_later = next
                                                .unread_live
                                                .iter()
                                                .any(|live| live.resumes(&id));
                                            if *outcome == SubagentOutcome::Stopped {
                                                next.stop_parent_subagent(
                                                    id,
                                                    step_had_kill,
                                                    &mut parent_finished,
                                                    &mut killed_descendants,
                                                );
                                                continue;
                                            }
                                            next.woken_for_idle_report.remove(&id);
                                            // A report from after a stop must not replace it,
                                            // unless it is from before an interrupt (live or
                                            // recorded in the parent transcript).
                                            if next.stopped_subagents.contains(&id)
                                                && !next.allows_pre_interrupt_answer(&id)
                                            {
                                                continue;
                                            }
                                            if next.is_told_later(&id)
                                                || next.interrupted_subagents.contains(&id)
                                            {
                                                next.answered_since_told.insert(id.clone());
                                            }
                                            if next.transcript_running.remove(&id) {
                                                next.scratch.completed_in_poll.insert(id.clone());
                                            } else if next.stopped_by_interrupt_record.contains(&id)
                                            {
                                                if next.stopped_while_idle.contains(&id) {
                                                    next.note_unawaited_direct_answer(&id);
                                                } else {
                                                    next.stopped_while_idle.insert(id.clone());
                                                }
                                            } else if !next.stopped_subagents.contains(&id) {
                                                next.note_unawaited_direct_answer(&id);
                                            }
                                            next.scratch.answered_in_poll.insert(id.clone());
                                            let parents = &next.subagent_parents;
                                            for (child, runs) in
                                                &mut next.scratch.starter_answer_runs
                                            {
                                                if parents.get(child) == Some(&id) {
                                                    runs.starter_answered();
                                                }
                                            }
                                            if !resumed_later {
                                                next.running_subagents.remove(&id);
                                            }
                                            let mut event = event.clone();
                                            next.claim_parent_anchor(&mut event);
                                            parent_finished.push(event);
                                        }
                                        EventKind::TurnFinished {
                                            outcome: TurnOutcome::Interrupted,
                                        } => {
                                            if !handled_interrupt_in_step {
                                                handled_interrupt_in_step = true;
                                                next.handle_transcript_interrupt(
                                                    step_prompt.as_deref(),
                                                    &mut parent_finished,
                                                    &mut killed_descendants,
                                                );
                                            }
                                        }
                                        EventKind::Notice { .. } if is_stop_notice_event(event) => {
                                            let handled_by_prompt =
                                                event.anchor.as_ref().is_some_and(|anchor| {
                                                    handled_prompt_stops.contains(anchor)
                                                });
                                            if !handled_interrupt_in_step {
                                                handled_interrupt_in_step = true;
                                                if handled_by_prompt {
                                                    if !next.last_prompt_handled_interrupt {
                                                        let turn_continues_after_notice = steps
                                                            [step_idx + 1..]
                                                            .iter()
                                                            .take_while(|later| {
                                                                !later.iter().any(|se| {
                                                                    matches!(
                                                                        se.event.kind,
                                                                        EventKind::UserMessage { .. }
                                                                    )
                                                                })
                                                            })
                                                            .any(|later| {
                                                                !is_parent_system_message_step(
                                                                    later,
                                                                )
                                                            });
                                                        if next.in_popped_interrupt()
                                                            || (!turn_continues_after_notice
                                                                && next
                                                                    .unread_live
                                                                    .front()
                                                                    .is_some_and(
                                                                        LiveStep::is_interrupt,
                                                                    ))
                                                        {
                                                            next.handle_transcript_interrupt(
                                                                None,
                                                                &mut parent_finished,
                                                                &mut killed_descendants,
                                                            );
                                                        } else {
                                                            next.apply_transcript_only_interrupt(
                                                                None,
                                                                &mut parent_finished,
                                                                &mut killed_descendants,
                                                            );
                                                        }
                                                        next.last_prompt_handled_interrupt = true;
                                                    }
                                                } else {
                                                    next.handle_transcript_interrupt(
                                                        None,
                                                        &mut parent_finished,
                                                        &mut killed_descendants,
                                                    );
                                                }
                                            }
                                        }
                                        EventKind::UserMessage { content, .. } => {
                                            if !handled_interrupt_in_step
                                                && steps[step_idx + 1..]
                                                    .iter()
                                                    .take_while(|later| {
                                                        is_parent_system_message_step(later)
                                                    })
                                                    .any(|later| {
                                                        later.iter().any(|se| {
                                                            is_stop_notice_event(&se.event)
                                                        })
                                                    })
                                            {
                                                handled_interrupt_in_step = true;
                                                next.handle_transcript_interrupt(
                                                    step_prompt.as_deref(),
                                                    &mut parent_finished,
                                                    &mut killed_descendants,
                                                );
                                            }
                                            let text = user_message_prompt(content);
                                            if let Some(count) =
                                                next.scratch.pending_parent_prompts.get_mut(&text)
                                            {
                                                *count = count.saturating_sub(1);
                                                if *count == 0 {
                                                    next.scratch
                                                        .pending_parent_prompts
                                                        .remove(&text);
                                                }
                                            }
                                            let repeats_ahead = next.count_repeats_ahead(
                                                &text,
                                                &steps[step_idx + 1..],
                                                &open_calls,
                                            );
                                            let crossed_interrupt = next.pass_prompt(
                                                &text,
                                                repeats_ahead,
                                                handled_interrupt_in_step,
                                                &mut parent_finished,
                                                &mut killed_descendants,
                                            );
                                            next.last_prompt_handled_interrupt =
                                                handled_interrupt_in_step || crossed_interrupt;
                                        }
                                        _ => {}
                                    }
                                }
                                if step_prompt.is_some()
                                    || step.iter().any(|se| is_stop_notice_event(&se.event))
                                {
                                    next.clear_stopped_by_interrupt_record();
                                }
                                flush_parent_stops(
                                    &next,
                                    &mut parent_finished,
                                    &mut parent_deferred,
                                    &killed_descendants,
                                    &mut killed_descendant_watermarks,
                                );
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
                    if live_ended {
                        next.drain_popped_interrupts(
                            next.popped_interrupts.len(),
                            true,
                            &mut parent_finished,
                            &mut killed_descendants,
                        );
                        next.watermarks.held_answers_before_parent_send.clear();
                        if let Some(last) = next.unread_live.len().checked_sub(1) {
                            // No transcript step is left to wait for.
                            next.reach_through(
                                last,
                                &mut parent_finished,
                                Some(&mut killed_descendants),
                                false,
                            );
                        }
                        next.settle_interrupted_nested(
                            &mut parent_finished,
                            &mut killed_descendants,
                        );
                    }
                    next.settle_pending_clears_after_parent_pass(
                        live_ended,
                        &mut killed_descendants,
                    );
                    next.settle_popped_interrupt(
                        false,
                        &mut parent_finished,
                        &mut killed_descendants,
                    );
                    next.reach_interrupts(&mut parent_finished);
                    flush_parent_stops(
                        &next,
                        &mut parent_finished,
                        &mut parent_deferred,
                        &killed_descendants,
                        &mut killed_descendant_watermarks,
                    );
                    next.note_unread_live_stops();
                    // Their unpolled descendants were stopped with them.
                    stopped_in_poll.extend(next.stopped_nested.iter().cloned());
                    stopped_in_poll.extend(next.stopped_live());
                    stopped_by_parent.extend(
                        parent_deferred
                            .iter()
                            .filter_map(|entry| stopped_subagent(&entry.event)),
                    );
                    stopped_by_parent.retain(|id| !next.transcript_running.contains(id));
                    if !parent_deferred.is_empty() {
                        deferred_finished.push(parent_deferred);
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
                let read = match early_reads.remove(&conversation) {
                    Some(child_read) => Ok(child_read),
                    None => reader
                        .read_for_adapter(&conversation, after, &next.woken_for_idle_report)
                        .inspect(|child_read| {
                            suppressed_idle
                                .extend(child_read.notes.suppressed_idle.iter().cloned());
                        }),
                };
                let child_read = match read {
                    Ok(child_read) => {
                        read_ok.insert(conversation.clone());
                        child_read
                    }
                    Err(
                        ReaderError::Flagged(FlagReason::MissingTranscript)
                        | ReaderError::SessionNotFound(_),
                    ) => {
                        read_ok.insert(conversation.clone());
                        continue;
                    }
                    Err(err) => {
                        first_error.get_or_insert(err);
                        continue;
                    }
                };
                let starter = next.subagent_parents.get(&conversation).cloned();
                let mut child_sent_messages = child_read.notes.prior_sent_messages.clone();
                let mut receipts = StarterReceiptTracker::new(starter.clone(), &child_read.notes);
                let stop_watermarks = next.confirmed_stop_watermarks(&conversation);
                let mut current_watermark =
                    next.conversation_watermark(&conversation, &parent, receipts.received);
                let mut child_finished: Vec<DeferredEvent> = Vec::new();
                for step in child_read
                    .events
                    .chunk_by(|a, b| a.event.anchor == b.event.anchor)
                {
                    let prev_watermark = current_watermark;
                    if receipts.advance(step, &child_read.notes)
                        && let Some(starter) = starter.as_ref()
                    {
                        next.note_incoming_starter_message(
                            &conversation,
                            receipts.starter_sends_needed(),
                            next.is_pre_stop(starter, &conversation, &stopped_in_poll),
                        );
                    }
                    current_watermark =
                        next.conversation_watermark(&conversation, &parent, receipts.received);
                    if current_watermark > prev_watermark
                        && let Some(&max_crossed_stop) = stop_watermarks
                            .range(prev_watermark..current_watermark)
                            .next_back()
                    {
                        next.cross_stop_watermark_for_children(
                            &conversation,
                            max_crossed_stop,
                            &mut StopCrossingOut {
                                child_finished: &mut child_finished,
                                deferred_finished: &mut deferred_finished,
                                killed_descendants: &mut killed_descendants,
                                killed_descendant_watermarks: &mut killed_descendant_watermarks,
                                stopped_by_parent: &mut stopped_by_parent,
                                stopped_in_poll: &mut stopped_in_poll,
                            },
                        );
                    }
                    if !live_ended
                        && let Some(held_id) = step.iter().find_map(|se| match &se.event.kind {
                            EventKind::SubagentFinished {
                                subagent,
                                outcome: SubagentOutcome::Completed,
                                ..
                            } => {
                                let id = NativeSessionId::new(subagent.as_str());
                                let answers_earlier_run = next.is_answer_before_pending_clears(
                                    &conversation,
                                    &id,
                                    receipts.starter_sends_needed(),
                                    current_watermark,
                                );
                                if answers_earlier_run {
                                    next.watermarks.pre_run_watermarks.remove(&id);
                                }
                                (!answers_earlier_run
                                    && next.should_hold_post_watermark_answer(&id))
                                .then_some(id)
                            }
                            _ => None,
                        })
                    {
                        if let Some(anchor) = step.first().and_then(|se| se.event.anchor.clone()) {
                            next.hold_post_watermark_answer(held_id, anchor);
                        }
                        read_ok.remove(&conversation);
                        break;
                    }
                    let mapper_stopped = mapper_stopped_in_step(step);
                    for session_event in step {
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
                                if let Some(call) = SubagentCall::new(tool_name, input) {
                                    if let Some(recipient) = call.recipient() {
                                        next.child_transcript_send_calls.insert(
                                            call_id.clone(),
                                            (conversation.clone(), NativeSessionId::new(recipient)),
                                        );
                                    } else if call.stops().is_some() {
                                        next.child_transcript_stop_calls
                                            .insert(call_id.clone(), (conversation.clone(), call));
                                    }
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
                                    let delivery_idx = {
                                        let count = child_sent_messages
                                            .entry(recipient.clone())
                                            .or_default();
                                        *count += 1;
                                        *count
                                    };
                                    let deferred_by_post_prompt_send = next
                                        .should_defer_post_prompt_send(
                                            &sender,
                                            &recipient,
                                            &stopped_by_child,
                                        );
                                    if deferred_by_post_prompt_send {
                                        stopped_in_poll.remove(&sender);
                                    }
                                    let behind_stop_watermark = next.stop_watermark_covering(
                                        &sender,
                                        receipts.starter_sends_needed(),
                                        current_watermark,
                                        &stop_watermarks,
                                    );
                                    let behind_popped_interrupt = next.is_behind_popped_interrupt(
                                        &sender,
                                        &recipient,
                                        receipts.starter_sends_needed(),
                                        current_watermark,
                                    );
                                    let is_pre_stop = !deferred_by_post_prompt_send
                                        && next.is_pre_stop(&sender, &recipient, &stopped_in_poll);
                                    let resolved_watermark = (!next.has_unresolved_starter_send(
                                        &sender,
                                        receipts.starter_sends_needed(),
                                    ))
                                    .then_some(current_watermark);
                                    let stopped_before_send = resolved_watermark.is_some_and(|w| {
                                        next.take_counted_run_before_known_stop(&recipient, w)
                                    });
                                    if stopped_before_send {
                                        child_finished.push(DeferredEvent::finalized(
                                            stopped_event(&recipient),
                                        ));
                                    }
                                    if let Some(runs) =
                                        next.scratch.starter_answer_runs.get_mut(&recipient)
                                    {
                                        runs.begin_in_starter();
                                    }
                                    next.stopped_by_starter.remove(&recipient);
                                    next.woken_for_idle_report.remove(&recipient);
                                    next.scratch.answered_in_poll.remove(&recipient);
                                    if !next.has_unresolved_starter_send(
                                        &sender,
                                        receipts.starter_sends_needed(),
                                    ) && !next
                                        .scratch
                                        .messaged_with_start
                                        .contains_key(&recipient)
                                        && (next.take_running_before_reached_stop(
                                            &recipient,
                                            current_watermark,
                                        ) || next.take_untold_reached_stop(
                                            &recipient,
                                            current_watermark,
                                        ))
                                    {
                                        child_finished.push(DeferredEvent::finalized(
                                            stopped_event(&recipient),
                                        ));
                                    }
                                    next.note_starter_send_watermark(
                                        &sender,
                                        &recipient,
                                        delivery_idx,
                                        current_watermark,
                                        receipts.starter_sends_needed(),
                                        is_pre_stop
                                            || behind_stop_watermark.is_some()
                                            || behind_popped_interrupt,
                                    );
                                    let is_after_stop =
                                        !is_pre_stop && stopped_by_parent.contains(&recipient);
                                    if let Some(count) =
                                        next.scratch.messaged_with_start.get_mut(&recipient)
                                    {
                                        if is_after_stop || stopped_before_send {
                                            count.begin_after_stop();
                                            count.awaited_watermark = resolved_watermark;
                                        } else {
                                            count.begin_in_order(resolved_watermark);
                                        }
                                    }
                                    if is_pre_stop
                                        && behind_stop_watermark.is_none()
                                        && next.is_cut_off_by_popped_interrupt(
                                            &sender,
                                            &recipient,
                                            &stopped_by_child,
                                            behind_popped_interrupt,
                                        )
                                        && next.cut_off_nested.contains(&recipient)
                                    {
                                        next.interrupted_nested.insert(recipient.clone());
                                    }
                                    if is_pre_stop {
                                        let from_idle = next.stopped_while_idle.contains(&sender);
                                        if !from_idle {
                                            next.stale_for_starter_wake.remove(&recipient);
                                            if behind_stop_watermark.is_none()
                                                && !behind_popped_interrupt
                                                && !next.starter_clear_is_from_later_epoch(
                                                    &sender,
                                                    receipts.starter_sends_needed(),
                                                    current_watermark,
                                                )
                                            {
                                                next.propagate_starter_clear_to_child(
                                                    &sender, &recipient,
                                                );
                                                if !next.has_unresolved_starter_send(
                                                    &sender,
                                                    receipts.starter_sends_needed(),
                                                ) {
                                                    next.clear_cut_off_before_unread_stop(
                                                        &sender,
                                                        &recipient,
                                                        current_watermark,
                                                    );
                                                }
                                            }
                                        }
                                        if !next
                                            .scratch
                                            .messaged_with_start
                                            .contains_key(&recipient)
                                        {
                                            if next.answered_since_told.contains(&recipient) {
                                                next.forget_replaced_stops(&recipient);
                                            }
                                            let post_clear = next.is_cleared_later(&recipient);
                                            let existing_from_earlier_epoch = next
                                                .is_stopped_run_from_earlier_epoch(
                                                    &recipient,
                                                    current_watermark,
                                                );
                                            if next.stopped_nested.contains(&recipient)
                                                && !existing_from_earlier_epoch
                                                && (!post_clear
                                                    || next.has_post_clear_nested_run(&recipient))
                                            {
                                                let is_unresolved = next
                                                    .has_unresolved_starter_send(
                                                        &sender,
                                                        receipts.starter_sends_needed(),
                                                    );
                                                let is_told =
                                                    !next.answered_since_told.contains(&recipient);
                                                let after_parent_run = next.is_ahead_of_parent(
                                                    &recipient,
                                                    current_watermark,
                                                );
                                                let run = next.stopped_nested_run_mut(&recipient);
                                                if run.balance > 0
                                                    && !run.is_awaited
                                                    && ((after_parent_run
                                                        && run.stop_watermark.is_none())
                                                        || (is_unresolved && is_told))
                                                {
                                                    // No answer came between the root message that
                                                    // began this run and this later one, so it
                                                    // begins no run that is still to be reported.
                                                    run.balance = 1;
                                                    run.is_awaited = true;
                                                    run.run_watermark = Some(current_watermark);
                                                }
                                                if !is_unresolved {
                                                    // Any run that this message reaches goes on in
                                                    // its epoch.
                                                    run.run_watermark = Some(current_watermark);
                                                    if run.balance <= 0 && !run.is_awaited {
                                                        run.stop_watermark = behind_stop_watermark;
                                                    }
                                                }
                                                run.begin_in_starter();
                                                run.from_idle_starter_send |= from_idle;
                                            } else {
                                                if existing_from_earlier_epoch
                                                    && let Some(earlier) =
                                                        current_watermark.checked_sub(1)
                                                    && take_queued_stop_at_or_before(
                                                        &mut killed_descendants,
                                                        &mut killed_descendant_watermarks,
                                                        &mut deferred_finished,
                                                        &recipient,
                                                        earlier,
                                                    )
                                                {
                                                    child_finished.push(DeferredEvent::finalized(
                                                        stopped_event(&recipient),
                                                    ));
                                                    if !has_stopped_event(
                                                        &deferred_finished,
                                                        &recipient,
                                                    ) {
                                                        stopped_by_parent.remove(&recipient);
                                                    }
                                                }
                                                next.remove_running_nested(&recipient);
                                                stopped_in_poll.insert(recipient.clone());
                                                let mut run =
                                                    StoppedNestedRun::running_in_starter();
                                                run.from_idle_starter_send = from_idle;
                                                run.post_clear = post_clear;
                                                run.run_watermark = (!next
                                                    .has_unresolved_starter_send(
                                                        &sender,
                                                        receipts.starter_sends_needed(),
                                                    ))
                                                .then_some(current_watermark);
                                                run.stop_watermark = stop_watermarks
                                                    .range(current_watermark..)
                                                    .next()
                                                    .copied();
                                                if run.stop_watermark.is_none()
                                                    && !next.has_pending_live_stop(&recipient)
                                                    && let Some(popped) =
                                                        next.popped_interrupts.front_mut()
                                                {
                                                    popped.stopped_nested.insert(recipient.clone());
                                                }
                                                // What Steady was told of an earlier run, or an
                                                // answer that replaced it, says nothing of this one.
                                                let told_steady = if existing_from_earlier_epoch {
                                                    !next.answered_since_told.contains(&recipient)
                                                        && next
                                                            .unread_live_stops_at_or_after(
                                                                &recipient,
                                                                current_watermark,
                                                            )
                                                            .iter()
                                                            .any(|&idx| {
                                                                next.unread_live[idx]
                                                                    .is_told(&recipient)
                                                            })
                                                } else {
                                                    next.is_told_later_before_clear(&recipient)
                                                };
                                                next.record_stopped_nested(
                                                    recipient,
                                                    run,
                                                    told_steady,
                                                );
                                            }
                                        }
                                    } else if let Some(stop_w) = behind_stop_watermark {
                                        // Pre-stop `send_message` read before the starter's
                                        // post-stop resume receipt has flushed: keep `recipient`
                                        // cut off so root messages stay ignored, and leave the
                                        // run in `running_nested` (or bump an active stopped run
                                        // from the same epoch) so an unread pre-stop answer can
                                        // still settle before crossing `stop_w` or `live_ended`.
                                        next.cut_off_for_stop_watermark(recipient.clone(), stop_w);
                                        next.stopped_while_idle.remove(&recipient);
                                        let existing_same_epoch_active = next
                                            .stopped_nested
                                            .contains(&recipient)
                                            && next
                                                .stopped_nested_runs
                                                .get(&recipient)
                                                .is_some_and(|run| {
                                                    run.stop_watermark.is_some_and(|w| {
                                                        // A later stop can have told of this run
                                                        // before the one that ended it was known.
                                                        w == stop_w
                                                            || (w > stop_w
                                                                && run.run_watermark.is_some_and(
                                                                    |run_w| {
                                                                        run_w <= current_watermark
                                                                    },
                                                                ))
                                                    }) && (run.balance > 0
                                                        || !next
                                                            .answered_since_told
                                                            .contains(&recipient))
                                                });
                                        if existing_same_epoch_active {
                                            next.stopped_nested_run_mut(&recipient)
                                                .begin_in_starter();
                                        } else {
                                            if next
                                                .stopped_nested_runs
                                                .get(&recipient)
                                                .and_then(|run| run.stop_watermark)
                                                .is_some_and(|w| w <= stop_w)
                                            {
                                                next.clear_stopped_nested_tracking(&recipient);
                                            }
                                            next.record_running_nested_watermark(
                                                &recipient,
                                                &conversation,
                                                receipts.starter_sends_needed(),
                                                current_watermark,
                                            );
                                            next.running_nested.insert(recipient);
                                        }
                                    } else if behind_popped_interrupt {
                                        // Pre-interrupt `send_message` at epoch
                                        // `<= parent_sends_for` under an unconsumed popped live
                                        // interrupt: keep `recipient` cut off instead of attaching
                                        // a clear onto a post-interrupt unread live ancestor send.
                                        next.record_cut_off(recipient.clone(), true);
                                        next.stopped_while_idle.remove(&recipient);
                                        let existing_same_epoch_active =
                                            next.stopped_nested.contains(&recipient)
                                                && next
                                                    .stopped_nested_runs
                                                    .get(&recipient)
                                                    .is_some_and(|run| {
                                                        run.stop_watermark.is_none()
                                                            && (run.balance > 0
                                                                || !next
                                                                    .answered_since_told
                                                                    .contains(&recipient))
                                                    });
                                        if existing_same_epoch_active {
                                            next.stopped_nested_run_mut(&recipient)
                                                .begin_in_starter();
                                        } else {
                                            if next.answered_since_told.contains(&recipient) {
                                                for popped in &mut next.popped_interrupts {
                                                    popped.stopped_nested.remove(&recipient);
                                                }
                                            }
                                            if next.stopped_nested_runs.get(&recipient).is_some_and(
                                                |run| {
                                                    run.stop_watermark
                                                        .is_none_or(|w| w <= current_watermark)
                                                },
                                            ) {
                                                next.clear_stopped_nested_tracking(&recipient);
                                            }
                                            next.record_running_nested_watermark(
                                                &recipient,
                                                &conversation,
                                                receipts.starter_sends_needed(),
                                                current_watermark,
                                            );
                                            next.running_nested.insert(recipient);
                                        }
                                    } else {
                                        // A stop still in `unread_live` applies again once it is reached.
                                        next.scratch.unawaited_stopped_answers.remove(&recipient);
                                        if next.stopped_while_idle.remove(&sender) {
                                            next.clear_direct_unawaited_debt(&sender);
                                        }
                                        let unread_stops_after_send = next
                                            .unread_live_stops_after_resolved_event(
                                                &sender,
                                                &recipient,
                                                receipts.starter_sends_needed(),
                                                current_watermark,
                                            );
                                        next.clear_nested_stop(
                                            &recipient,
                                            false,
                                            &unread_stops_after_send,
                                        );
                                        let max_attach_idx = unread_stops_after_send
                                            .first()
                                            .copied()
                                            .unwrap_or(next.unread_live.len());
                                        let starter_clear_from_later_epoch = next
                                            .starter_clear_is_from_later_epoch(
                                                &sender,
                                                receipts.starter_sends_needed(),
                                                current_watermark,
                                            );
                                        let sender_pending_clear_valid =
                                            !starter_clear_from_later_epoch
                                                && next.has_pending_clear_through(
                                                    &sender,
                                                    &unread_stops_after_send,
                                                );
                                        if sender_pending_clear_valid
                                            || (!starter_clear_from_later_epoch
                                                && next
                                                    .last_cleared_cut_off(&sender)
                                                    .is_some_and(|idx| idx < max_attach_idx))
                                        {
                                            next.propagate_starter_clear_to_child(
                                                &sender, &recipient,
                                            );
                                            if next
                                                .pending_cleared_cut_off_nested
                                                .contains(&recipient)
                                            {
                                                next.stamp_re_cut_off_pending_clear(
                                                    &recipient,
                                                    &unread_stops_after_send,
                                                );
                                            }
                                        }
                                        next.stopped_subagents.remove(&recipient);
                                        stopped_in_poll.remove(&recipient);
                                        stopped_by_parent.remove(&recipient);
                                        stopped_by_child.remove(&recipient);
                                        next.scratch.note_resumed(&recipient);
                                        next.record_running_nested_watermark(
                                            &recipient,
                                            &conversation,
                                            receipts.starter_sends_needed(),
                                            current_watermark,
                                        );
                                        next.running_nested.insert(recipient);
                                    }
                                } else if let Some((sender, call)) =
                                    next.child_transcript_stop_calls.remove(call_id)
                                    && *status == ToolCallStatus::Completed
                                    && let Some(target) = call.stops()
                                {
                                    let targets: Vec<NativeSessionId> = next
                                        .subagent_parents
                                        .iter()
                                        .filter(|(id, par)| {
                                            **par == sender
                                                && target.names(id)
                                                && next.started_subagents.contains(*id)
                                                && !next.scratch.unread_child_starts.contains(*id)
                                        })
                                        .map(|(id, _)| id.clone())
                                        .collect();
                                    for id in targets {
                                        let has_unanswered = next.record_starter_stop(&id);
                                        next.woken_for_idle_report.remove(&id);
                                        if next.stopped_nested.contains(&id) {
                                            let target_was_running =
                                                !mapper_stopped.contains(&id) && has_unanswered;
                                            next.record_child_stop(
                                                &id,
                                                target_was_running,
                                                &mut stopped_in_poll,
                                                &mut stopped_by_child,
                                                &stopped_by_parent,
                                                &mut killed_descendants,
                                            );
                                            next.fold_unawaited_nested_into_stop(
                                                &id,
                                                target_was_running
                                                    || stopped_by_parent.contains(&id),
                                            );
                                            if target_was_running {
                                                let was_answered =
                                                    next.answered_since_told.contains(&id);
                                                next.drop_stopped_nested(std::slice::from_ref(&id));
                                                if !stopped_by_parent.contains(&id) && was_answered
                                                {
                                                    child_finished.push(DeferredEvent::new(
                                                        stopped_event(&id),
                                                    ));
                                                }
                                            }
                                        } else if !mapper_stopped.contains(&id) {
                                            let has_unread_live_run =
                                                next.running_subagents.contains(&id)
                                                    && next.has_unread_live_resume(&id);
                                            let was_running = next.transcript_running.contains(&id)
                                                || has_unread_live_run
                                                || next.running_nested.contains(&id);
                                            next.remove_running_nested(&id);
                                            next.record_child_stop(
                                                &id,
                                                was_running,
                                                &mut stopped_in_poll,
                                                &mut stopped_by_child,
                                                &stopped_by_parent,
                                                &mut killed_descendants,
                                            );
                                            next.drop_stopped_nested(std::slice::from_ref(&id));
                                            let told_steady = stopped_by_parent.contains(&id) || {
                                                if was_running {
                                                    child_finished.push(DeferredEvent::new(
                                                        stopped_event(&id),
                                                    ));
                                                    true
                                                } else {
                                                    false
                                                }
                                            };
                                            let unawaited =
                                                next.take_all_unawaited_nested_answers(&id);
                                            let parent_run_answered =
                                                next.scratch.take_parent_run_nested_answers(&id);
                                            let mut run = StoppedNestedRun::idle();
                                            run.balance = -(unawaited as i64);
                                            if told_steady {
                                                next.stopped_while_idle.remove(&id);
                                            } else {
                                                next.stopped_while_idle.insert(id.clone());
                                                if parent_run_answered > 0 {
                                                    next.scratch.add_unawaited_stopped_answers(
                                                        &id,
                                                        parent_run_answered,
                                                    );
                                                }
                                            }
                                            next.record_stopped_nested(id, run, told_steady);
                                        }
                                    }
                                }
                            }
                            EventKind::SubagentStarted { subagent, .. } => {
                                let id = NativeSessionId::new(subagent.as_str());
                                next.register_child(
                                    id.clone(),
                                    &conversation,
                                    &mut visited,
                                    &mut queue,
                                );
                                let behind_stop_watermark = next.stop_watermark_covering(
                                    &conversation,
                                    receipts.starter_sends_needed(),
                                    current_watermark,
                                    &stop_watermarks,
                                );
                                let behind_popped_interrupt = next.is_behind_popped_interrupt(
                                    &conversation,
                                    &id,
                                    receipts.starter_sends_needed(),
                                    current_watermark,
                                );
                                let is_pre_stop =
                                    next.is_pre_stop(&conversation, &id, &stopped_in_poll)
                                        || behind_stop_watermark.is_some()
                                        || behind_popped_interrupt;
                                let unread_stops_after_start = next
                                    .unread_live_stops_after_resolved_event(
                                        &conversation,
                                        &id,
                                        receipts.starter_sends_needed(),
                                        current_watermark,
                                    );
                                next.note_child_start_cut_off(
                                    &conversation,
                                    &id,
                                    ChildStartCutOff {
                                        stopped_in_poll: &stopped_in_poll,
                                        stopped_by_child: &stopped_by_child,
                                        behind_stop_watermark,
                                        behind_popped_interrupt,
                                        starter_sends_needed: receipts.starter_sends_needed(),
                                        current_watermark,
                                        unread_stops_at_or_after: &unread_stops_after_start,
                                    },
                                );
                                next.note_child_start_watermark(
                                    &conversation,
                                    &id,
                                    current_watermark,
                                    receipts.starter_sends_needed(),
                                    is_pre_stop,
                                );
                                if !is_pre_stop && next.stopped_while_idle.remove(&conversation) {
                                    next.clear_direct_unawaited_debt(&conversation);
                                }
                                if let Some(runs) = next.scratch.starter_answer_runs.get_mut(&id) {
                                    runs.begin_in_starter();
                                }
                                let resolved_watermark = (!next.has_unresolved_starter_send(
                                    &conversation,
                                    receipts.starter_sends_needed(),
                                ))
                                .then_some(current_watermark);
                                if let Some(count) = next.scratch.messaged_with_start.get_mut(&id) {
                                    count.begin_in_order(resolved_watermark);
                                }
                                // The parent can only have stopped it after this.
                                if !stopped_by_parent.contains(&id) {
                                    stopped_in_poll.remove(&id);
                                }
                                next.scratch.note_started_by_child(&conversation, &id);
                                next.scratch.unread_child_starts.remove(&id);
                                if !next.scratch.messaged_with_start.contains_key(&id)
                                    && !next.unread_live.iter().any(|step| step.resumes(&id))
                                {
                                    next.woken_for_idle_report.remove(&id);
                                }
                                next.started_subagents.insert(id.clone());
                                next.record_running_nested_watermark(
                                    &id,
                                    &conversation,
                                    receipts.starter_sends_needed(),
                                    current_watermark,
                                );
                                next.running_nested.insert(id);
                            }
                            EventKind::SubagentFinished {
                                subagent, outcome, ..
                            } => {
                                let id = NativeSessionId::new(subagent.as_str());
                                next.register_child(
                                    id.clone(),
                                    &conversation,
                                    &mut visited,
                                    &mut queue,
                                );
                                let was_running_nested = next.remove_running_nested(&id);
                                if *outcome == SubagentOutcome::Stopped {
                                    next.woken_for_idle_report.remove(&id);
                                    if !next.scratch.messaged_with_start.contains_key(&id) {
                                        next.transcript_running.remove(&id);
                                    }
                                    let was_stopped = next.stopped_nested.contains(&id);
                                    let was_answered = next.answered_since_told.contains(&id);
                                    let was_killed_descendant =
                                        remove_from_vec(&mut killed_descendants, &id);
                                    if was_killed_descendant {
                                        killed_descendant_watermarks.remove(&id);
                                    }
                                    next.record_starter_stop(&id);
                                    next.unawaited_nested_answers.remove(&id);
                                    next.scratch.parent_run_nested_answers.remove(&id);
                                    next.stopped_while_idle.remove(&id);
                                    next.record_child_stop(
                                        &id,
                                        true,
                                        &mut stopped_in_poll,
                                        &mut stopped_by_child,
                                        &stopped_by_parent,
                                        &mut killed_descendants,
                                    );
                                    next.drop_stopped_nested(std::slice::from_ref(&id));
                                    next.stopped_nested_runs
                                        .entry(id.clone())
                                        .or_insert_with(StoppedNestedRun::idle);
                                    if stopped_by_parent.contains(&id)
                                        || (was_stopped && !was_killed_descendant && !was_answered)
                                    {
                                        continue;
                                    }
                                } else {
                                    let preserve_parent_run = next
                                        .take_held_answer_preserves_parent_run(
                                            &id,
                                            session_event.event.anchor.as_ref(),
                                        );
                                    if next.stopped_by_starter.contains(&id) {
                                        next.woken_for_idle_report.remove(&id);
                                        if !next.scratch.messaged_with_start.contains_key(&id) {
                                            next.transcript_running.remove(&id);
                                        }
                                        continue;
                                    }
                                    let child_was_stopped_nested =
                                        next.stopped_nested.contains(&id);
                                    let child_was_stopped = child_was_stopped_nested
                                        || next.stopped_while_idle.contains(&id);
                                    let child_is_post_clear =
                                        next.is_child_post_clear_for(&id, &conversation);
                                    let child_is_stale = next.stale_for_starter_wake.contains(&id);
                                    let from_idle_starter_send = next
                                        .stopped_nested_runs
                                        .get(&id)
                                        .is_some_and(|run| run.from_idle_starter_send);
                                    next.scratch.answered_in_poll.insert(id.clone());
                                    let proven_after_starter_answer = next
                                        .scratch
                                        .starter_answer_runs
                                        .get_mut(&id)
                                        .is_some_and(StarterAnswerRuns::answer);
                                    let mut keep_woken_for_idle =
                                        next.unread_live.iter().any(|step| step.resumes(&id));
                                    if let Some(count) =
                                        next.scratch.messaged_with_start.get_mut(&id)
                                    {
                                        count.answer();
                                        keep_woken_for_idle |= !count.is_over();
                                    } else if child_was_stopped_nested {
                                        let post_clear = next.is_cleared_later(&id);
                                        let run = next.stopped_nested_run_mut(&id);
                                        let run_stop_watermark = run.stop_watermark;
                                        let was_awaited = was_running_nested || run.is_awaited;
                                        run.answer();
                                        run.post_clear |= post_clear;
                                        let finished_runs = run.balance <= 0;
                                        if !was_awaited {
                                            next.scratch.note_unawaited_stopped_answer(&id);
                                        }
                                        keep_woken_for_idle |= !finished_runs;
                                        if remove_from_vec(&mut killed_descendants, &id) {
                                            killed_descendant_watermarks.remove(&id);
                                        }
                                        let has_later_parent_resume = next
                                            .resumed_nested
                                            .contains(&id)
                                            && next.is_prescanned_clear_epoch(
                                                &id,
                                                next.parent_sends_for(&id),
                                            )
                                            && run_stop_watermark
                                                .is_some_and(|w| w < next.parent_sends_for(&id));
                                        if finished_runs {
                                            if !has_later_parent_resume && !preserve_parent_run {
                                                next.transcript_running.remove(&id);
                                            }
                                            if stopped_by_parent.remove(&id) {
                                                prune_stopped_event(&mut deferred_finished, &id);
                                            } else if has_later_parent_resume
                                                && let Some(stop_w) = run_stop_watermark
                                            {
                                                take_first_stopped_event_at_or_before(
                                                    &mut deferred_finished,
                                                    &id,
                                                    stop_w,
                                                );
                                            }
                                        }
                                        if !stopped_by_parent.contains(&id) {
                                            next.answered_since_told.insert(id.clone());
                                            if finished_runs && !next.has_pending_live_stop(&id) {
                                                next.stopped_while_idle.insert(id.clone());
                                            }
                                        }
                                    } else {
                                        let was_transcript_running = if preserve_parent_run {
                                            false
                                        } else {
                                            next.transcript_running.remove(&id)
                                        };
                                        let was_awaited_run =
                                            was_running_nested || was_transcript_running;
                                        let is_pre_stop =
                                            next.is_pre_stop(&conversation, &id, &stopped_in_poll);
                                        let is_pre_stop_pending =
                                            next.has_pending_live_stop(&id) && is_pre_stop;
                                        let is_active_cut_off = is_pre_stop
                                            && next.is_active_cut_off_in_transcript(&id);
                                        if is_pre_stop_pending
                                            || next.popped_interrupts.iter().any(|popped| {
                                                popped.re_cut_off_pending_clear.contains(&id)
                                            })
                                            || (next.stopped_while_idle.contains(&id)
                                                && (!is_active_cut_off || was_awaited_run))
                                        {
                                            stopped_in_poll.insert(id.clone());
                                            let post_clear = next.is_cleared_later(&id);
                                            if !was_running_nested {
                                                next.scratch.note_unawaited_stopped_answer(&id);
                                            }
                                            next.record_stopped_nested(
                                                id.clone(),
                                                StoppedNestedRun {
                                                    balance: i64::from(was_awaited_run) - 1,
                                                    is_awaited: false,
                                                    from_idle_starter_send: false,
                                                    post_clear,
                                                    stop_watermark: None,
                                                    run_watermark: None,
                                                },
                                                false,
                                            );
                                        } else if is_active_cut_off {
                                            next.note_idle_cut_off_completion(
                                                &id,
                                                was_awaited_run,
                                                &mut stopped_in_poll,
                                            );
                                        } else if !was_awaited_run {
                                            next.note_unawaited_nested_answer(&id);
                                        } else if !was_running_nested {
                                            next.scratch.note_parent_run_nested_answer(&id);
                                        }
                                    }
                                    if !keep_woken_for_idle {
                                        next.woken_for_idle_report.remove(&id);
                                    }
                                    let child_watermark = next.current_watermark_for(&id);
                                    let starter_watermark = (!next.has_unresolved_starter_send(
                                        &conversation,
                                        receipts.starter_sends_needed(),
                                    ))
                                    .then_some(current_watermark);
                                    next.wake_starter_from_answer(
                                        &conversation,
                                        AnswerWake {
                                            child_was_stopped,
                                            child_is_post_clear,
                                            child_is_stale,
                                            from_idle_starter_send,
                                            proven_after_starter_answer,
                                            child_watermark,
                                            starter_watermark,
                                        },
                                        &stopped_in_poll,
                                        &mut woken_stopped,
                                    );
                                }
                            }
                            _ => {}
                        }
                        if matches!(session_event.event.kind, EventKind::SubagentFinished { .. }) {
                            child_finished.push(DeferredEvent::new(session_event.event.clone()));
                        } else {
                            events.push(session_event.event.clone());
                        }
                    }
                }
                child_finished.extend(
                    next.take_pending_nested_stops(
                        &conversation,
                        &killed_descendants,
                        &stopped_by_parent,
                    )
                    .into_iter()
                    .map(DeferredEvent::new),
                );
                if !child_finished.is_empty() {
                    deferred_finished.push(child_finished);
                }
            }
            // What the children did can come after parent steps that this poll hasn't seen.
            if !live_ended && parent_end() != end_before {
                return Ok(Vec::new());
            }
            let newly_seeded: Vec<NativeSessionId> = suppressed_idle
                .intersection(&next.scratch.woken_in_poll)
                .filter(|id| !seed_woken.contains(*id))
                .cloned()
                .collect();
            if !newly_seeded.is_empty() {
                seed_woken.extend(newly_seeded);
                continue;
            }
            let scratch = std::mem::take(&mut next.scratch);
            let mut under_stopped = Vec::new();
            let mut messaged_stopped_runs = BTreeMap::new();
            for (id, count) in scratch.messaged_with_start {
                let has_pending_live_stop = next.has_pending_live_stop(&id);
                if count.is_over() {
                    next.running_subagents.remove(&id);
                    next.transcript_running.remove(&id);
                    stopped_by_parent.remove(&id);
                    // A stopped Subagent sends nothing, so a stop came only after its last run.
                    prune_stopped_event(&mut deferred_finished, &id);
                    next.settle_completed_messaged_with_start(
                        id,
                        &count,
                        has_pending_live_stop,
                        &deferred_finished,
                    );
                } else if !next.stopped_by_starter.contains(&id) {
                    let mut run = StoppedNestedRun::from_run_count(&count);
                    run.post_clear = next.is_cleared_later(&id);
                    if count.answered == 0 && next.watermarks.pre_run_watermarks.contains_key(&id) {
                        // Everything before the later message is the one run that is set aside.
                        run.balance = run.balance.min(1);
                    }
                    if stopped_by_parent.contains(&id) {
                        next.remove_running_nested(&id);
                        next.record_stopped_nested(id, run, true);
                    } else if next.transcript_running.contains(&id)
                        && next.is_under_stopped(&id, &stopped_by_child)
                    {
                        messaged_stopped_runs.insert(id.clone(), run);
                        under_stopped.push(id);
                    } else if next.running_nested.contains(&id)
                        && next.is_under_stopped(&id, &stopped_in_poll)
                    {
                        messaged_stopped_runs.insert(id, run);
                    } else if count.is_awaited && next.is_under_stopped(&id, &stopped_in_poll) {
                        messaged_stopped_runs.insert(id.clone(), run);
                        under_stopped.push(id);
                    } else if has_pending_live_stop && !next.is_running_past_live_stops(&id) {
                        next.remove_running_nested(&id);
                        next.record_stopped_nested(id, run, false);
                    }
                }
            }
            for id in &under_stopped {
                next.remove_running_nested(id);
                if let Some(run) = messaged_stopped_runs.get(id) {
                    next.stopped_nested_runs.insert(id.clone(), *run);
                }
                next.note_told_by_poll(id);
                next.record_cut_off(id.clone(), false);
            }
            next.drop_stopped_nested(&under_stopped);
            sort_deepest_first(&mut under_stopped, &next.subagent_parents);
            for id in under_stopped {
                // After its own answers, which are in a deeper transcript than the stop above it.
                let stop = deferred_finished.iter_mut().rev().find_map(|finished| {
                    let parents = &next.subagent_parents;
                    let position = finished.iter().position(|entry| {
                        stopped_subagent(&entry.event)
                            .is_some_and(|stopped| has_ancestor(&id, parents, |by| *by == stopped))
                    })?;
                    Some((finished, position))
                });
                match stop {
                    Some((finished, position)) => {
                        finished.insert(position, DeferredEvent::new(stopped_event(&id)));
                    }
                    None => {
                        deferred_finished.insert(0, vec![DeferredEvent::new(stopped_event(&id))]);
                    }
                }
            }
            let stopped_run_for = |id: &NativeSessionId, post_clear: bool| {
                let mut run = messaged_stopped_runs
                    .get(id)
                    .copied()
                    .unwrap_or_else(StoppedNestedRun::running_in_starter);
                run.post_clear |= post_clear;
                run
            };
            let told: Vec<NativeSessionId> = next
                .running_nested
                .extract_if(.., |id| stopped_by_parent.contains(id))
                .collect();
            for id in told {
                next.watermarks.running_nested_watermarks.remove(&id);
                let run = stopped_run_for(&id, next.is_cleared_later(&id));
                next.record_stopped_nested(id, run, true);
            }
            if !stopped_in_poll.is_empty() {
                let mut more_descendants: Vec<NativeSessionId> =
                    next.running_nested.iter().cloned().collect();
                more_descendants.retain(|id| next.is_under_stopped(id, &stopped_in_poll));
                next.running_nested
                    .retain(|id| !more_descendants.contains(id));
                for id in &more_descendants {
                    next.watermarks.running_nested_watermarks.remove(id);
                    let run = stopped_run_for(id, next.is_cleared_later(id));
                    next.stopped_nested_runs.insert(id.clone(), run);
                    next.note_told_by_poll(id);
                    next.record_cut_off(id.clone(), false);
                }
                next.drop_stopped_nested(&more_descendants);
                killed_descendants.extend(more_descendants);
            }
            if live_ended {
                let behind_stop: Vec<(NativeSessionId, usize)> = next
                    .running_nested
                    .iter()
                    .filter_map(|id| {
                        if next.is_cleared_later(id) || next.cleared_after_parent_sends(id) {
                            return None;
                        }
                        let w = *next.watermarks.running_nested_watermarks.get(id)?;
                        let &stop_w = next.confirmed_stop_watermarks(id).range(w..).next()?;
                        Some((id.clone(), stop_w))
                    })
                    .collect();
                let behind_stop_ids: Vec<NativeSessionId> =
                    behind_stop.iter().map(|(id, _)| id.clone()).collect();
                next.running_nested
                    .retain(|id| !behind_stop_ids.contains(id));
                for (id, stop_w) in behind_stop {
                    next.watermarks.running_nested_watermarks.remove(&id);
                    let run = stopped_run_for(&id, next.is_cleared_later(&id));
                    next.stopped_nested_runs.insert(id.clone(), run);
                    if next.has_pending_live_stop(&id) {
                        next.mark_pending_live_cut_off(&id);
                    }
                    next.running_subagents.remove(&id);
                    next.cut_off_for_stop_watermark(id.clone(), stop_w);
                    if !killed_descendants.contains(&id) {
                        killed_descendants.push(id);
                    }
                }
                next.drop_stopped_nested(&behind_stop_ids);
            }
            if !killed_descendants.is_empty() {
                sort_deepest_first(&mut killed_descendants, &next.subagent_parents);
                deferred_finished.push(
                    killed_descendants
                        .iter()
                        .map(|id| DeferredEvent::new(stopped_event(id)))
                        .collect(),
                );
            }
            let mut pre_interrupt_stopped = scratch.pre_interrupt_stopped;
            if !pre_interrupt_stopped.is_empty() {
                sort_deepest_first(&mut pre_interrupt_stopped, &next.subagent_parents);
                deferred_finished.push(
                    pre_interrupt_stopped
                        .iter()
                        .map(|id| DeferredEvent::new(stopped_event(id)))
                        .collect(),
                );
            }
            for finished in deferred_finished.into_iter().rev() {
                events.extend(finished.into_iter().map(|entry| entry.event));
            }
            if !woken_stopped.is_empty() {
                sort_deepest_first(&mut woken_stopped, &next.subagent_parents);
                events.extend(woken_stopped.iter().map(stopped_event));
            }
            if events.is_empty()
                && let Some(err) = first_error
            {
                return Err(err);
            }
            if first_error.is_none() {
                next.mark_unread_live_poll_frontier(&parent, &read_ok);
            }
            self.child_poll = next;
            return Ok(events);
        }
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
                cut_off_nested: BTreeSet::new(),
                cleared_cut_off_nested: BTreeSet::new(),
                re_cut_off_pending_clear: BTreeSet::new(),
                re_cut_off_watermark: BTreeSet::new(),
                seen_by_poll: false,
                had_live_step: false,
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
                    ..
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
                            settled_by_child: false,
                            ignored_cut_off: false,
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
    let mut content: Vec<ContentBlock> = blocks
        .iter()
        .filter_map(|block| block["text"].as_str().map(ContentBlock::text))
        .collect();
    // Strip any prompt-borne `<stead_instructions>` block so `LiveStep.prompt` matches the
    // stripped `UserMessage` returned by `AgyReader`.
    crate::instructions::strip_prompt_block(&mut content);
    Some(user_message_prompt(&content))
}

/// A prompt's text blocks as one, to compare what was sent with what the transcript holds.
fn prompt_text<'a>(blocks: impl Iterator<Item = &'a str>) -> String {
    blocks.collect::<Vec<_>>().join("\n").trim().to_owned()
}

/// Extracts and normalizes the text blocks of a transcript `UserMessage`.
fn user_message_prompt(content: &[ContentBlock]) -> String {
    let blocks = content.iter().filter_map(|block| match block {
        ContentBlock::Text { text } => Some(text.as_str()),
        _ => None,
    });
    prompt_text(blocks)
}

fn stopped_event(subagent: &NativeSessionId) -> Event {
    Event::new(EventKind::SubagentFinished {
        subagent: SubagentScope::new(subagent.as_str()),
        outcome: SubagentOutcome::Stopped,
        result: None,
    })
}

fn prune_stopped_event(deferred_finished: &mut [Vec<DeferredEvent>], subagent: &NativeSessionId) {
    let target = stopped_event(subagent);
    for finished in deferred_finished {
        finished.retain(|entry| entry.finalized || entry.event != target);
    }
}

/// Removes the first non-finalized matching `Stopped` event for `subagent` from
/// `deferred_finished` whose recorded `stop_watermark` is `<= max_watermark` (oldest first,
/// starting with `parent_finished`), returning whether one was removed.
fn take_first_stopped_event_at_or_before(
    deferred_finished: &mut [Vec<DeferredEvent>],
    subagent: &NativeSessionId,
    max_watermark: usize,
) -> bool {
    let target = stopped_event(subagent);
    for finished in deferred_finished {
        if let Some(pos) = finished.iter().position(|entry| {
            !entry.finalized
                && entry.event == target
                && entry.stop_watermark.is_some_and(|w| w <= max_watermark)
        }) {
            finished.remove(pos);
            return true;
        }
    }
    false
}

fn has_stopped_event_at_or_before(
    deferred_finished: &[Vec<DeferredEvent>],
    subagent: &NativeSessionId,
    max_watermark: usize,
) -> bool {
    let target = stopped_event(subagent);
    deferred_finished.iter().any(|finished| {
        finished.iter().any(|entry| {
            !entry.finalized
                && entry.event == target
                && entry.stop_watermark.is_some_and(|w| w <= max_watermark)
        })
    })
}

fn has_killed_descendant_at_or_before(
    killed_descendants: &[NativeSessionId],
    killed_descendant_watermarks: &BTreeMap<NativeSessionId, usize>,
    subagent: &NativeSessionId,
    max_watermark: usize,
) -> bool {
    killed_descendants.contains(subagent)
        && killed_descendant_watermarks
            .get(subagent)
            .is_none_or(|&w| w <= max_watermark)
}

fn take_killed_descendant_at_or_before(
    killed_descendants: &mut Vec<NativeSessionId>,
    killed_descendant_watermarks: &mut BTreeMap<NativeSessionId, usize>,
    subagent: &NativeSessionId,
    max_watermark: usize,
) -> bool {
    if !has_killed_descendant_at_or_before(
        killed_descendants,
        killed_descendant_watermarks,
        subagent,
        max_watermark,
    ) {
        return false;
    }
    killed_descendant_watermarks.remove(subagent);
    remove_from_vec(killed_descendants, subagent)
}

/// Takes the queued `Stopped` of `subagent` that a stop at or before `max_watermark` caused, from
/// both queues, returning whether there was one.
fn take_queued_stop_at_or_before(
    killed_descendants: &mut Vec<NativeSessionId>,
    killed_descendant_watermarks: &mut BTreeMap<NativeSessionId, usize>,
    deferred_finished: &mut [Vec<DeferredEvent>],
    subagent: &NativeSessionId,
    max_watermark: usize,
) -> bool {
    let took_killed = take_killed_descendant_at_or_before(
        killed_descendants,
        killed_descendant_watermarks,
        subagent,
        max_watermark,
    );
    let took_deferred =
        take_first_stopped_event_at_or_before(deferred_finished, subagent, max_watermark);
    took_killed || took_deferred
}

fn has_stopped_event(deferred_finished: &[Vec<DeferredEvent>], subagent: &NativeSessionId) -> bool {
    let target = stopped_event(subagent);
    deferred_finished.iter().any(|finished| {
        finished
            .iter()
            .any(|entry| !entry.finalized && entry.event == target)
    })
}

/// Whether the last `SubagentFinished` event queued in `deferred_finished` for `subagent` is
/// `Stopped` (in emission order, which reverses `deferred_finished`).
fn last_deferred_is_stopped(
    deferred_finished: &[Vec<DeferredEvent>],
    subagent: &NativeSessionId,
) -> bool {
    deferred_finished
        .iter()
        .flat_map(|finished| finished.iter().rev())
        .find_map(|entry| match &entry.event.kind {
            EventKind::SubagentFinished {
                subagent: id,
                outcome,
                ..
            } if id.as_str() == subagent.as_str() => Some(*outcome == SubagentOutcome::Stopped),
            _ => None,
        })
        .unwrap_or(false)
}

/// The Subagents reported as stopped within one transcript step.
fn mapper_stopped_in_step(step: &[SessionEvent]) -> BTreeSet<NativeSessionId> {
    step.iter()
        .filter_map(|se| stopped_subagent(&se.event))
        .collect()
}

/// Whether `event` is agy's `All your subagents...` info notice.
fn is_stop_notice_event(event: &Event) -> bool {
    matches!(
        &event.kind,
        EventKind::Notice {
            level: NoticeLevel::Info,
            text,
        } if events::is_stop_notice_text(text)
    )
}

/// Whether `step` in the parent transcript consists solely of events that a `SYSTEM_MESSAGE`
/// record can emit (excluding compaction checkpoints and empty `CANCELED` planner responses).
fn is_parent_system_message_step(step: &[SessionEvent]) -> bool {
    !step.is_empty()
        && step.iter().any(|se| {
            matches!(
                &se.event.kind,
                EventKind::SubagentFinished { .. }
                    | EventKind::Notice {
                        level: NoticeLevel::Info,
                        ..
                    }
            )
        })
        && step.iter().all(|se| {
            matches!(
                &se.event.kind,
                EventKind::TurnStarted { .. }
                    | EventKind::SubagentFinished { .. }
                    | EventKind::TurnUsage { .. }
                    | EventKind::TurnFinished {
                        outcome: TurnOutcome::Interrupted,
                    }
            ) || matches!(
                &se.event.kind,
                EventKind::Notice {
                    level: NoticeLevel::Info,
                    text,
                } if text != events::COMPACTED_NOTICE
            )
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

fn remove_from_vec(ids: &mut Vec<NativeSessionId>, target: &NativeSessionId) -> bool {
    let before = ids.len();
    ids.retain(|id| id != target);
    ids.len() != before
}

fn is_nested(id: &NativeSessionId, parents: &BTreeMap<NativeSessionId, NativeSessionId>) -> bool {
    parents.get(id).is_some_and(|by| parents.contains_key(by))
}

fn is_cut_off_recipient(
    id: &NativeSessionId,
    parents: &BTreeMap<NativeSessionId, NativeSessionId>,
    cut_off: &BTreeSet<NativeSessionId>,
) -> bool {
    is_nested(id, parents) && cut_off.contains(id)
}

/// Whether `step` resumed (while not cut off, when `cut_off` is supplied) or started an ancestor
/// of `id`.
fn step_resumes_ancestor_of(
    step: &LiveStep,
    id: &NativeSessionId,
    parents: &BTreeMap<NativeSessionId, NativeSessionId>,
    cut_off: Option<&BTreeSet<NativeSessionId>>,
) -> bool {
    has_ancestor(id, parents, |ancestor| {
        (step.resumes(ancestor)
            && cut_off.is_none_or(|cut_off| !is_cut_off_recipient(ancestor, parents, cut_off)))
            || step
                .call
                .as_ref()
                .filter(|live| live.succeeded)
                .and_then(|live| live.started.as_ref())
                == Some(ancestor)
    })
}

/// Whether every ancestor of `id` strictly below `root` was read without error in this poll.
fn all_ancestors_read(
    id: &NativeSessionId,
    root: &NativeSessionId,
    parents: &BTreeMap<NativeSessionId, NativeSessionId>,
    read_ok: &BTreeSet<NativeSessionId>,
) -> bool {
    let mut current = id;
    let mut saw_ancestor = false;
    for _ in 0..=parents.len() {
        let Some(parent) = parents.get(current) else {
            return false;
        };
        if parent == root {
            return saw_ancestor;
        }
        if !read_ok.contains(parent) {
            return false;
        }
        saw_ancestor = true;
        current = parent;
    }
    false
}

/// The direct child of the root session that `id` descends from, or `None` if `id` is not nested.
fn top_level_ancestor<'a>(
    id: &'a NativeSessionId,
    parents: &'a BTreeMap<NativeSessionId, NativeSessionId>,
) -> Option<&'a NativeSessionId> {
    let mut current = parents.get(id)?;
    if !parents.contains_key(current) {
        return None;
    }
    for _ in 0..parents.len() {
        let Some(parent) = parents.get(current) else {
            break;
        };
        if !parents.contains_key(parent) {
            return Some(current);
        }
        current = parent;
    }
    None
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
            ProbeKind::Models => launch::parse_models(stdout),
        }
    }

    fn native_attachment(&self, media_type: &str, contents: &[u8]) -> Option<Attachment> {
        self.inner.native_attachment(media_type, contents)
    }

    fn knows_native_attachments(&self) -> bool {
        self.inner.knows_native_attachments()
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

    fn exit_requested(&self) -> bool {
        self.inner.exit_requested()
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
        let mut adapter: Self = blob.decode(Self::ID, Self::STATE_VERSION)?;
        adapter.child_poll.migrate_legacy_cut_off(&blob.payload);
        adapter
            .child_poll
            .migrate_legacy_stopped_while_idle(&blob.payload);
        adapter
            .child_poll
            .migrate_legacy_cut_off_awaiting(&blob.payload);
        adapter
            .child_poll
            .migrate_legacy_watermarks_and_interrupts(&blob.payload);
        Ok(adapter)
    }
}

/// Decrements `id`'s counter in `counts`, removing it at zero. Returns `true` if a unit existed.
fn take_count(counts: &mut BTreeMap<NativeSessionId, usize>, id: &NativeSessionId) -> bool {
    let Some(count) = counts.get_mut(id) else {
        return false;
    };
    if *count == 0 {
        counts.remove(id);
        return false;
    }
    *count -= 1;
    if *count == 0 {
        counts.remove(id);
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sent_prompt_strips_trailing_stead_instructions_block() {
        let wrapped = crate::instructions::wrap_prompt_block(&crate::instructions::build());
        let wire = serde_json::json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "session/prompt",
            "params": {
                "sessionId": "s1",
                "prompt": [
                    { "type": "text", "text": "Look at this" },
                    { "type": "text", "text": wrapped },
                ]
            }
        });
        let bytes = serde_json::to_vec(&wire).unwrap();
        assert_eq!(sent_prompt(&bytes).as_deref(), Some("Look at this"));
    }
}
