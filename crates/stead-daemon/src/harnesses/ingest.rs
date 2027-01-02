//! The ingest transaction. Everything a batch changed commits at once: the Thread log
//! entries, the mapper's and the adapter's state, open requests and their Needs you items, live
//! session state, the Thread's Environment index record, how far the spool has been read, and
//! the outbox. So wherever Steady stops, the next one goes on from exactly there.

use std::collections::BTreeMap;
use std::io;

use stead_harness::catalogue;
use stead_harness::{
    Anchor, Capability, Command, CommandBody, CommandId, Event, EventKind, ExitRequest,
    NoticeLevel, StateBlob, SwitchCause,
};
use stead_holder::paths::HolderId;
use stead_holder::spool::{LinkId, Seq};
use stead_protocol::quota::{QuotaSource, QuotaWindow};
use stead_protocol::thread::{BackgroundWork, BackgroundWorkKind, ThreadState};
use stead_protocol::thread_log::{
    EntryBody, HandoffReason, HarnessAnchor, InterruptReason, Item, ItemId, ItemKind,
    NoticeLevel as LogNoticeLevel, Origin, Patch, SteadReason, SteadReasonKind, ThreadId, TurnId,
    TurnOutcome,
};
use stead_protocol::{Timestamp, Ulid};

use super::{Context, adapter, recovery};
use crate::attachments::{self, ToolImages};
use crate::checkpoints::git::{self as checkpoint_git, RefOp};
use crate::database::checkpoints::{
    self as db_checkpoints, NewTurnStart, PendingStart, TurnEndUpdate,
};
use crate::database::harness_sessions::{PromptInstructions, SessionStart, SteadMcpState};
use crate::database::holders::{self, HolderState};
use crate::database::open_requests::{self, RequestStatus};
use crate::database::outbox::{self, Input, Keep};
use crate::database::quota::{self, HARNESS_STALE_AFTER_SECS};
use crate::database::thread_log::{self, NewEntry};
use crate::database::turn_usage::{self, TurnUsageRow};
use crate::database::{
    WriteTx, harness_sessions, stead_messages as db_stead_messages, thread_queue, threads,
    usage_limit_resumes,
};
use crate::mapper::{
    self, MappedEntry, MappingState, ModeUpdate, ModelOptionsUpdate, ModelUpdate, RequestChange,
    Resent, ScheduledResumeEvent, StateUpdates, TurnUsageUpdate,
};
use crate::model_options::{Report, SetBackBy, Settled, Situation};
use crate::notifications::{NotificationFact, turns};
use crate::profile::Profiles;
use crate::threads::messages::attach_notes;
use crate::threads::stead_messages::{self, SteadMessage};
use crate::threads::{index, queue};
use crate::{handoff, model_options, random, usage_limits};

/// A Claude Fork anchor translation map computed outside the SQLite write lock.
pub struct ForkAnchorTranslation {
    /// The seq of the last copied item in the forked Thread's log.
    pub limit: u64,
    /// Mapping from parent `claude_uuid` anchor to forked `claude_uuid` anchor.
    pub map: BTreeMap<Anchor, Anchor>,
}

/// How a batch changed a session's pending Claude Rewind cut.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PendingRewindChange {
    /// The adapter did not settle a pending Rewind cut during this batch.
    Unchanged,
    /// The adapter settled or cancelled this pending Rewind cut.
    Cleared(Anchor),
}

/// Workspace git snapshots captured outside the SQLite write lock for Turn boundaries in a batch.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct CheckpointSnapshots {
    /// Pre-prompt snapshot captured before delivering a `CommandBody::Prompt` to the Harness.
    pub pending_start: Option<PendingStart>,
    /// Fallback snapshot captured when this batch contains an unscoped `TurnStarted` with no
    /// pre-prompt `pending_start` (for example a `BackgroundWork` or `Harness`-started Turn).
    pub turn_start: Option<PendingStart>,
    /// Whether `turn_start` pinned `refs/stead/checkpoints/<thread-id>/pending-start` in git.
    pub turn_start_pinned: bool,
    /// Turn-end snapshot captured outside SQLite, paired with pull/merge detection results.
    pub turn_end: Option<CapturedEnd>,
}

/// Turn-end workspace snapshot ready to be committed alongside `TurnFinished`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CapturedEnd {
    /// Canonical repository path holding the objects and refs.
    pub repo: String,
    /// Commit OID of the end snapshot.
    pub commit_oid: String,
    /// `HEAD` commit OID at Turn end, or `None` on unborn `HEAD`.
    pub head_oid: Option<String>,
    /// Whether the Turn ran `git pull`.
    pub pulled: bool,
    /// Whether the Turn ran `git merge` or created a merge commit.
    pub merged: bool,
}

/// Hidden-ref updates to apply in git after the ingest transaction commits and before publishing
/// log changes to subscribers.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PendingRefSync {
    /// The Thread whose Turn refs were committed.
    pub thread_id: ThreadId,
    /// The Turn whose refs were committed.
    pub turn_id: TurnId,
    /// Canonical path of the repository holding the refs.
    pub repo: String,
    /// Ordered ref updates/deletions to apply in `repo`.
    pub ops: Vec<RefOp>,
}

/// What spool records and commands led to, to be committed together.
pub struct Batch {
    /// The seq of the last record read.
    pub cursor: Seq,
    /// The commands the holder recorded writing.
    pub written: Vec<CommandId>,
    /// The commands the adapter was given.
    pub given: Vec<CommandId>,
    /// The commands the adapter keeps for later, whenever it was given them.
    pub held: Vec<CommandId>,
    /// Whether the Harness has started a Turn of its own in its current session.
    pub saves_session: bool,
    /// What the Harness did.
    pub events: Vec<Event>,
    /// What became of the images that the `events` had, which are no longer in them.
    pub tool_images: ToolImages,
    /// What the adapter wants written.
    pub inputs: Vec<Input>,
    /// Link-shim frames spooled in this batch, dispatched to Steady's MCP server after commit.
    pub link_frames: Vec<(LinkId, Vec<u8>)>,
    /// Whether this batch contained a `ToolsListed` or `ToolsCall` link frame proving the Harness
    /// connected to Stead's MCP server.
    pub mcp_tools_listed: bool,
    /// The adapter's state after all of it.
    pub adapter_state: StateBlob,
    /// Change to a Claude pending Rewind cut during this batch.
    pub pending_rewind: PendingRewindChange,
    /// Translated Claude Fork anchors computed outside SQLite for this batch, if ready.
    pub fork_translation: Option<ForkAnchorTranslation>,
    /// Git checkpoint snapshots captured outside SQLite for Turn boundaries in this batch.
    pub checkpoints: CheckpointSnapshots,
    /// How the process ended, if it has.
    pub end: Option<ProcessEnd>,
    /// The adapter's request to end the process, which is carried out after the commit.
    pub exit_request: Option<ExitRequest>,
}

/// How a Harness's process came to its end.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ProcessEnd {
    /// It exited, and its holder said so.
    Exited,
    /// Steady ended it, for another process to take its place: between two Turns, or because the
    /// user stopped the Thread. It was given nothing that it didn't finish or that isn't over, so
    /// its Thread's messages go to the next one as if it had never been.
    Replaced,
    /// Its holder went away first, or Steady could no longer go on with it.
    HolderLost,
    /// Steady stopped it because its holder speaks another protocol version, and read what it had
    /// spooled.
    Incompatible,
    /// It couldn't be started.
    NeverStarted,
    /// Steady never recorded that it had started, and its holder isn't there. It was sent
    /// nothing, so its Thread's messages go to the next process as if it had never been.
    NeverCameUp,
}

/// Commits a batch from the process that `holder_id` holds, returning any hidden git-ref updates
/// to write before publishing the committed entries to subscribers.
#[cfg(test)]
pub fn apply(
    tx: &mut WriteTx<'_>,
    thread_id: &ThreadId,
    holder_id: &HolderId,
    batch: &Batch,
    profiles: &Profiles,
    now: Timestamp,
) -> rusqlite::Result<Vec<PendingRefSync>> {
    apply_with_auto_titles(tx, thread_id, holder_id, batch, profiles, now, true)
}

/// Commits a batch from the process that `holder_id` holds, controlling whether completed owner
/// Turns queue automatic titling jobs, and returning any hidden git-ref updates to write before
/// publishing the committed entries to subscribers.
pub fn apply_with_auto_titles(
    tx: &mut WriteTx<'_>,
    thread_id: &ThreadId,
    holder_id: &HolderId,
    batch: &Batch,
    profiles: &Profiles,
    now: Timestamp,
    auto_titles: bool,
) -> rusqlite::Result<Vec<PendingRefSync>> {
    for command_id in &batch.written {
        outbox::remove(tx, command_id)?;
    }
    outbox::give(tx, &batch.given)?;
    for input in &batch.inputs {
        outbox::record_input(tx, thread_id, input)?;
    }
    outbox::drop_ignored(tx, thread_id, &batch.held)?;
    holders::set_cursor(tx, holder_id, batch.cursor)?;
    harness_sessions::set_adapter_state(tx, thread_id, &batch.adapter_state)?;
    if batch.mcp_tools_listed
        && harness_sessions::stead_mcp(tx, thread_id)? != SteadMcpState::Disabled
    {
        harness_sessions::set_stead_mcp(tx, thread_id, &SteadMcpState::Available)?;
    }
    if let Some(pending) = &batch.checkpoints.pending_start {
        db_checkpoints::set_pending_start(tx, thread_id, pending)?;
    }
    let mut fork_appended = false;
    if let Some(translation) = &batch.fork_translation {
        fork_appended = apply_fork_anchor_translation(tx, thread_id, translation, now)?;
    }
    if let PendingRewindChange::Cleared(previous) = &batch.pending_rewind
        && harness_sessions::current_optional(tx, thread_id)?
            .and_then(|session| session.pending_rewind)
            .as_ref()
            == Some(previous)
    {
        harness_sessions::set_pending_rewind(tx, thread_id, None)?;
    }
    let mut ref_syncs = Vec::new();
    let published = record_events_with_checkpoints(
        tx,
        thread_id,
        &batch.events,
        &batch.tool_images,
        batch.saves_session,
        batch.end.is_some(),
        auto_titles,
        &batch.checkpoints,
        &mut ref_syncs,
        profiles,
        now,
    )?;
    if fork_appended && !published && batch.end.is_none() {
        index::publish(tx, thread_id, profiles, now)?;
    }
    if let Some(end) = batch.end {
        settle(
            tx,
            thread_id,
            Some(holder_id),
            end,
            None,
            &batch.checkpoints,
            &mut ref_syncs,
            profiles,
            now,
        )?;
    }
    Ok(ref_syncs)
}

/// Emits `set_anchor` patches for copied items of a native Claude Fork whose anchors remapped in
/// the forked session's transcript, and clears `fork_anchor_limit` when done.
fn apply_fork_anchor_translation(
    tx: &mut WriteTx<'_>,
    thread_id: &ThreadId,
    translation: &ForkAnchorTranslation,
    now: Timestamp,
) -> rusqlite::Result<bool> {
    let Some(session) = harness_sessions::current_optional(tx, thread_id)? else {
        return Ok(false);
    };
    if session.index != 0 || session.fork_anchor_limit != Some(translation.limit) {
        return Ok(false);
    }
    let mut appended = false;
    if !translation.map.is_empty() {
        let items = thread_log::items_at(tx, thread_id, translation.limit)?;
        for item in items.as_slice() {
            if item.session_index != 0 || item.scope.is_some() {
                continue;
            }
            let Some(old_anchor) = &item.anchor else {
                continue;
            };
            let lookup = Anchor::claude_uuid(old_anchor.as_str());
            if let Some(new_anchor) = translation.map.get(&lookup)
                && new_anchor.value != old_anchor.as_str()
            {
                thread_log::append(
                    tx,
                    thread_id,
                    NewEntry {
                        timestamp: now,
                        turn_id: None,
                        body: EntryBody::Patch {
                            item_id: item.id.clone(),
                            patch: Patch::SetAnchor {
                                anchor: HarnessAnchor::new(new_anchor.value.clone()),
                            },
                        },
                    },
                )?;
                appended = true;
            }
        }
    }
    harness_sessions::set_fork_anchor_limit(tx, thread_id, None)?;
    Ok(appended)
}

/// Appends what a batch's `events` map to, and records what they change on the current Harness
/// session, open requests, Thread metadata, and Environment index. `saves_session` tells
/// whether a `TurnStarted` means the Harness has a session to resume. None of the `events` may be
/// a tool's result, whose images would have to be stored first.
pub fn record_events(
    tx: &mut WriteTx<'_>,
    thread_id: &ThreadId,
    events: &[Event],
    saves_session: bool,
    profiles: &Profiles,
    now: Timestamp,
) -> rusqlite::Result<()> {
    let mut ref_syncs = Vec::new();
    record_events_with_checkpoints(
        tx,
        thread_id,
        events,
        &ToolImages::default(),
        saves_session,
        false,
        true,
        &CheckpointSnapshots::default(),
        &mut ref_syncs,
        profiles,
        now,
    )?;
    Ok(())
}

#[expect(
    clippy::too_many_arguments,
    reason = "ingest transaction context plus checkpoint snapshots and post-commit ref sync sink"
)]
fn record_events_with_checkpoints(
    tx: &mut WriteTx<'_>,
    thread_id: &ThreadId,
    events: &[Event],
    tool_images: &ToolImages,
    saves_session: bool,
    process_ending: bool,
    auto_titles: bool,
    checkpoints: &CheckpointSnapshots,
    ref_syncs: &mut Vec<PendingRefSync>,
    profiles: &Profiles,
    now: Timestamp,
) -> rusqlite::Result<bool> {
    if events.is_empty() {
        return Ok(false);
    }
    let mut state = harness_sessions::mapping(tx, thread_id)?;
    let state_before = threads::state(tx, thread_id)?;
    let context_before = threads::context_usage(tx, thread_id)?;
    let mut is_record_changed = false;
    let mut entries_appended = false;
    let mut interrupt_cancelled_probe = false;
    let mut ids = Ids::new(now);
    for (at, event) in events.iter().enumerate() {
        let turn_was_owner = state.is_owner_turn();
        let work_before = turns::Work::of(&state);
        let had_work = state.has_reported_background_work();
        let images = tool_images.of(at);
        let mapped = mapper::map_event_with_images(state, event, images, || ids.next());
        state = mapped.state;
        let mut has_completed = false;
        let mut has_failed = false;
        for outcome in mapped.entries.iter().filter_map(MappedEntry::turn_outcome) {
            match outcome {
                TurnOutcome::Completed => has_completed = true,
                TurnOutcome::Failed => has_failed = true,
                TurnOutcome::Interrupted { .. } => {}
            }
        }
        let has_work = state.has_reported_background_work();
        if had_work && !has_work {
            state.background_work_ended(now);
        }
        // What the agent went on with isn't over yet while work runs whose loss would have it go on
        // again. A Turn of the user's own starts over anyway.
        if (has_completed && turn_was_owner)
            || (has_completed || (had_work && !state.is_in_turn()))
                && !state.loss_resumes(threads::resume_any_lost_work(tx, thread_id)?)
        {
            threads::set_recoveries(tx, thread_id, 0)?;
        }
        if has_failed {
            let reason = match &event.kind {
                EventKind::TurnFinished {
                    outcome: stead_harness::TurnOutcome::Failed { error },
                } if !error.is_empty() => Some(error.clone()),
                _ => None,
            };
            tx.notify(NotificationFact::ThreadFailed {
                thread_id: thread_id.clone(),
                reason,
                at: now,
            });
        }
        let completed_turn = mapped.entries.iter().rev().find_map(|entry| {
            let is_completed = entry.turn_outcome() == Some(TurnOutcome::Completed);
            is_completed.then(|| entry.turn_id.clone()).flatten()
        });
        entries_appended |= !mapped.entries.is_empty();
        let turn_started = mapped.entries.iter().any(|entry| {
            matches!(
                entry.body,
                EntryBody::Create {
                    item: Item {
                        scope: None,
                        kind: ItemKind::TurnStarted { .. },
                        ..
                    }
                }
            )
        });
        let turn_completed = mapped.entries.iter().any(|entry| {
            matches!(
                entry.body,
                EntryBody::Create {
                    item: Item {
                        scope: None,
                        kind: ItemKind::TurnFinished {
                            outcome: TurnOutcome::Completed,
                        },
                        ..
                    }
                }
            )
        });
        append_with_checkpoints(
            tx,
            thread_id,
            mapped.entries,
            checkpoints,
            ref_syncs,
            &mut ids,
            now,
        )?;
        is_record_changed |= mapped.session.is_some() || !mapped.updates.is_empty();
        if let Some(update) = mapped.session {
            harness_sessions::report(tx, thread_id, &update)?;
        }
        let mut updates = mapped.updates;
        interrupt_cancelled_probe |= updates.interrupt_cancelled_probe;
        let model_options = updates.model_options.take();
        let mcp_rejected = updates.mcp_rejected.take();
        apply_updates(
            tx,
            thread_id,
            updates,
            state.has_uncancelled_scheduled_resume(),
            process_ending,
            profiles,
            now,
        )?;
        if let Some(reason) = mcp_rejected
            && record_stead_mcp_unavailable(
                tx,
                thread_id,
                state.session_index(),
                SteadMcpState::Rejected { reason },
                now,
            )?
        {
            entries_appended = true;
            is_record_changed = true;
        }
        if turn_completed
            && harness_sessions::stead_mcp(tx, thread_id)? == SteadMcpState::Pending
            && record_stead_mcp_unavailable(
                tx,
                thread_id,
                state.session_index(),
                SteadMcpState::NeverListed,
                now,
            )?
        {
            entries_appended = true;
            is_record_changed = true;
        }
        if auto_titles && has_completed && event.scope.is_none() && turn_was_owner {
            let titles_settings = profiles
                .settings()
                .get::<crate::settings::sections::Titles>();
            crate::titles::on_turn_finished(tx, thread_id, titles_settings)?;
        }
        if turn_started {
            is_record_changed |= harness_sessions::set_suggested_reply(tx, thread_id, None)?;
            // One that also ended in this event has left no trace of it in the state.
            let by_owner = if state.is_in_turn() {
                state.is_owner_turn()
            } else {
                turn_was_owner
            };
            turns::started(tx, thread_id, by_owner)?;
        } else {
            turns::work_changed(tx, thread_id, work_before, &state, now)?;
        }
        // The user stopped what is still to end by itself.
        if let Some(turn_id) = completed_turn.filter(|_| !state.is_stopping()) {
            turns::completed(tx, thread_id, turn_id, &state, now)?;
        }
        if let Some(update) = model_options {
            apply_model_options(tx, thread_id, &mut state, update, &mut ids, now)?;
        }
        match &event.kind {
            EventKind::TurnStarted { .. } if saves_session => {
                harness_sessions::set_resumable(tx, thread_id)?;
            }
            EventKind::SessionSwitched { to, cause, .. } if *cause != SwitchCause::Fork => {
                let start = if *cause == SwitchCause::FreshSession {
                    SessionStart::Fresh
                } else {
                    SessionStart::Harness
                };
                harness_sessions::follow_as(tx, thread_id, start, to, state.is_in_turn())?;
                is_record_changed = true;
            }
            EventKind::Compacted if event.scope.is_none() => {
                let compacted_at_seq = thread_log::last_seq(tx, thread_id)?.unwrap_or(0);
                harness_sessions::on_compacted(tx, thread_id, compacted_at_seq)?;
            }
            EventKind::PromptInstructionsDelivered {
                command_id,
                fingerprint,
            } if event.scope.is_none() => {
                let delivered = PromptInstructions {
                    fingerprint: fingerprint.clone(),
                    item_id: state.accepted_item(command_id).cloned(),
                    anchor: event.anchor.clone(),
                };
                harness_sessions::set_prompt_instructions(tx, thread_id, Some(&delivered))?;
            }
            _ => {}
        }
        if event.scope.is_none()
            && let Some(anchor) = &event.anchor
        {
            harness_sessions::advance_last_anchor(tx, thread_id, anchor)?;
        }
        if event.scope.is_none()
            && is_rewind_refusal_notice(&event.kind)
            && threads::next_session(tx, thread_id)?
                .is_none_or(|start| start.is_reversible_profile_switch())
        {
            crate::threads::leave_session(
                tx,
                thread_id,
                SessionStart::Handoff {
                    reason: HandoffReason::Rewind,
                },
                now,
            )?;
            is_record_changed = true;
        }
    }
    if interrupt_cancelled_probe
        && state.is_in_scheduled_resume_turn()
        && state.is_scheduled_resume_cancelled()
    {
        outbox::push(
            tx,
            thread_id,
            &Command::interrupt(CommandId::new(ids.next().to_string())),
        )?;
    }
    ids.check()?;
    save(tx, thread_id, &state)?;
    if !process_ending && crate::threads::settle_pending_switch(tx, thread_id, profiles, now)? {
        is_record_changed = true;
        state = harness_sessions::mapping(tx, thread_id)?;
    }
    // Most batches only stream text while Working, which isn't in the record.
    let published = is_record_changed
        || context_before != threads::context_usage(tx, thread_id)?
        || state_before != Some(state.thread_state())
        || (entries_appended && state.thread_state() != ThreadState::Working);
    if published {
        index::publish(tx, thread_id, profiles, now)?;
    }
    queue::advance(tx, thread_id, &state, profiles, now)?;
    Ok(published)
}

/// Records that Stead's MCP server is unavailable for `thread_id`'s current session and emits a
/// Warning notice once. Returns `true` if a new notice was appended.
fn record_stead_mcp_unavailable(
    tx: &mut WriteTx<'_>,
    thread_id: &ThreadId,
    session_index: u32,
    next: SteadMcpState,
    now: Timestamp,
) -> rusqlite::Result<bool> {
    let Some(reason) = next.unavailable_reason() else {
        return Ok(false);
    };
    let current = harness_sessions::stead_mcp(tx, thread_id)?;
    if matches!(
        current,
        SteadMcpState::Disabled | SteadMcpState::Rejected { .. } | SteadMcpState::NeverListed
    ) {
        return Ok(false);
    }
    let notice = format!("This Thread has no Stead tools: {reason}");
    harness_sessions::set_stead_mcp(tx, thread_id, &next)?;
    crate::threads::add_item(
        tx,
        thread_id,
        session_index,
        ItemKind::Notice {
            level: LogNoticeLevel::Warning,
            text: notice,
        },
        now,
    )?;
    Ok(true)
}

/// Settles a Thread that the user stopped before its Harness had a process.
pub fn settle_stopped(
    tx: &mut WriteTx<'_>,
    thread_id: &ThreadId,
    profiles: &Profiles,
    now: Timestamp,
) -> rusqlite::Result<()> {
    let mut ref_syncs = Vec::new();
    settle(
        tx,
        thread_id,
        None,
        ProcessEnd::Replaced,
        None,
        &CheckpointSnapshots::default(),
        &mut ref_syncs,
        profiles,
        now,
    )
}

/// Settles a Thread whose Harness holder was stopped by the user (for example via
/// `steady stop --all`). Holds its queue, clears pending outbox and auto-resume notes, and ends
/// any running Turn as interrupted by the user so Steady does not auto-resume it on restart.
pub fn settle_stopped_by_user(
    tx: &mut WriteTx<'_>,
    thread_id: &ThreadId,
    holder_id: Option<&HolderId>,
    profiles: &Profiles,
    now: Timestamp,
) -> rusqlite::Result<()> {
    crate::threads::prepare_end_all(tx, thread_id, now)?;
    let mut ref_syncs = Vec::new();
    settle(
        tx,
        thread_id,
        holder_id,
        ProcessEnd::Replaced,
        None,
        &CheckpointSnapshots::default(),
        &mut ref_syncs,
        profiles,
        now,
    )
}

/// Settles the end of a Thread's process, for tests that have none.
#[cfg(test)]
pub(crate) fn end_process(
    tx: &mut WriteTx<'_>,
    thread_id: &ThreadId,
    end: ProcessEnd,
    profiles: &Profiles,
    now: Timestamp,
) -> rusqlite::Result<()> {
    let (checkpoints, mut ref_syncs) = (CheckpointSnapshots::default(), Vec::new());
    settle(
        tx,
        thread_id,
        None,
        end,
        None,
        &checkpoints,
        &mut ref_syncs,
        profiles,
        now,
    )
}

/// Commits the end of a process that can't say so itself, optionally committing an `end`
/// checkpoint snapshot captured outside SQLite and returning its ref updates to sync before
/// publishing.
pub fn end_process_with_checkpoints(
    context: &Context,
    thread_id: &ThreadId,
    holder_id: HolderId,
    end: ProcessEnd,
    checkpoints: CheckpointSnapshots,
) -> rusqlite::Result<(Vec<PendingRefSync>, crate::database::Changes)> {
    let now = (context.clock)();
    let profiles = context.profiles.current();
    let thread_id = thread_id.clone();
    context.database.write_unpublished(move |tx| {
        let mut ref_syncs = Vec::new();
        settle(
            tx,
            &thread_id,
            Some(&holder_id),
            end,
            None,
            &checkpoints,
            &mut ref_syncs,
            &profiles,
            now,
        )?;
        Ok(ref_syncs)
    })
}

/// Commits that a process couldn't be started, and tells the user what the `problem` is.
/// `holder_id` is the holder it was to have, if it got that far.
pub fn fail_launch(
    context: &Context,
    thread_id: &ThreadId,
    holder_id: Option<HolderId>,
    problem: String,
) -> rusqlite::Result<()> {
    let now = (context.clock)();
    let profiles = context.profiles.current();
    let thread_id = thread_id.clone();
    context.database.write(move |tx| {
        let (holder_id, end) = (holder_id.as_ref(), ProcessEnd::NeverStarted);
        let mut ref_syncs = Vec::new();
        settle(
            tx,
            &thread_id,
            holder_id,
            end,
            Some(&problem),
            &CheckpointSnapshots::default(),
            &mut ref_syncs,
            &profiles,
            now,
        )
    })
}

/// Applies non-log Thread and session updates produced by mapping one event.
fn apply_updates(
    tx: &mut WriteTx<'_>,
    thread_id: &ThreadId,
    updates: StateUpdates,
    has_uncancelled_scheduled_resume: bool,
    process_ending: bool,
    profiles: &Profiles,
    now: Timestamp,
) -> rusqlite::Result<()> {
    for change in &updates.requests {
        match change {
            RequestChange::Opened { request } => {
                open_requests::record_open(tx, thread_id, request, now)?;
            }
            RequestChange::Withdrawn { request_id } | RequestChange::Cancelled { request_id } => {
                let status = RequestStatus::Cancelled;
                open_requests::resolve(tx, thread_id, request_id, status, None, now)?;
            }
        }
    }
    if let Some(title) = &updates.title
        && crate::titles::has_owner_user_message(tx, thread_id)?
    {
        threads::set_title_from_harness(tx, thread_id, title)?;
    }
    if let Some(suggested_reply) = &updates.suggested_reply
        && can_accept_suggested_reply(tx, thread_id, process_ending)?
    {
        harness_sessions::set_suggested_reply(tx, thread_id, Some(suggested_reply))?;
    }
    if let Some(mode) = &updates.mode {
        apply_mode_update(tx, thread_id, mode)?;
    }
    if let Some(model) = &updates.model {
        apply_model_update(tx, thread_id, model)?;
    }
    if let Some(commands) = &updates.commands {
        harness_sessions::set_commands(tx, thread_id, commands)?;
    }
    if let Some(models_update) = &updates.models {
        record_session_models(tx, thread_id, models_update, profiles, now)?;
    }
    if let Some(background_work) = &updates.background_work {
        harness_sessions::set_background_work(tx, thread_id, background_work)?;
    }
    for command_id in &updates.withdrawn {
        // The next process mustn't get it.
        outbox::remove(tx, command_id)?;
    }
    for Resent {
        refused,
        command,
        item_id,
    } in updates.resent
    {
        // The holder may not have said yet that it wrote the first one, which must not go to another
        // process as well.
        outbox::remove(tx, &refused)?;
        let command = match item_id {
            Some(item_id) => attachments::with_paths(tx, thread_id, &item_id, command)?,
            None => command,
        };
        outbox::push(tx, thread_id, &command)?;
    }
    queue::put_back(tx, thread_id, &updates.requeued, now)?;
    for item_id in &updates.unread_from_stead {
        db_stead_messages::put_back(tx, thread_id, item_id)?;
    }
    for item_id in &updates.read_from_stead {
        db_stead_messages::drop_item(tx, thread_id, item_id)?;
    }
    if updates.withdrawal_settled {
        tx.withdrawal_settled();
    }
    if let Some(usage) = &updates.turn_usage {
        record_turn_usage(tx, thread_id, usage, profiles, now)?;
    }
    if let Some(windows) = &updates.rate_limits {
        record_harness_rate_limits(tx, thread_id, windows, profiles, now)?;
    }
    if let Some(usage_limit) = &updates.usage_limit {
        record_harness_usage_limit(
            tx,
            thread_id,
            usage_limit.limit.as_deref(),
            usage_limit.resets_at,
            profiles,
            now,
        )?;
        if usage_limit.updates_thread {
            threads::set_resets_at(tx, thread_id, usage_limit.resets_at)?;
            if !has_uncancelled_scheduled_resume {
                usage_limit_resumes::clear(tx, thread_id)?;
            }
        }
    }
    if let Some(event) = updates.scheduled_resume {
        match event {
            ScheduledResumeEvent::Resumed => {
                usage_limit_resumes::clear(tx, thread_id)?;
                queue::release(tx, thread_id, now)?;
                tx.notify(NotificationFact::ResumedAtReset {
                    thread_id: thread_id.clone(),
                    at: now,
                });
            }
            ScheduledResumeEvent::UsageLimited { limit, resets_at } => {
                usage_limits::on_scheduled_resume_refused(tx, thread_id, limit, resets_at, now)?;
            }
            ScheduledResumeEvent::Failed => {
                usage_limit_resumes::clear(tx, thread_id)?;
            }
        }
    }
    if updates.owner_activity {
        threads::touch_activity(tx, thread_id, now)?;
    }
    Ok(())
}

/// Persists the models reported by a live generic ACP session into `model_lists` for the
/// running process's Harness profile. Profiles whose Harness supports `ProbeKind::Models`
/// (Claude, pi, agy) ignore live session model lists so partial session updates never overwrite
/// probe results, and outdated processes whose settings no longer match the profile are skipped
/// so they never stamp the new profile settings onto an old agent's models.
fn record_session_models(
    tx: &mut WriteTx<'_>,
    thread_id: &ThreadId,
    update: &crate::mapper::ModelsUpdate,
    profiles: &Profiles,
    now: Timestamp,
) -> rusqlite::Result<()> {
    let Some(thread) = threads::get(tx, thread_id)? else {
        return Ok(());
    };
    let session = harness_sessions::current_optional(tx, thread_id)?;
    let runs_with = session
        .as_ref()
        .and_then(|s| s.process.as_ref())
        .and_then(|p| p.runs_with.as_ref());
    let profile_slug = runs_with
        .map(|rw| rw.profile.as_str())
        .unwrap_or(thread.profile.as_str());
    let Ok(profile) = profiles.find(profile_slug) else {
        return Ok(());
    };
    if session
        .as_ref()
        .and_then(|s| s.continuation_key.as_ref())
        .is_some_and(|key| key.harness != profile.harness.id)
    {
        return Ok(());
    }
    if crate::harnesses::adapter::HarnessAdapter::supports_models_probe(profile.harness) {
        return Ok(());
    }
    if runs_with.is_some_and(|rw| rw.settings != profile.fingerprint()) {
        return Ok(());
    }
    let fingerprint = profiles
        .resolve(&profile)
        .ok()
        .map(|launch| crate::model_list::probe_fingerprint(&profile, &launch));
    crate::database::model_lists::record_session_models(
        tx,
        &crate::database::model_lists::ModelListSnapshot {
            profile: &profile.slug,
            harness: profile.harness.id,
            fingerprint: fingerprint.as_deref(),
            harness_version: None,
            models: &update.models,
            default_model: update.default_model.as_deref(),
            read_at: now,
            expected_generation: None,
        },
    )
}

/// Whether a late `SuggestedReply` from the current process still matches the Thread's latest
/// conversation state and may populate `harness_sessions.suggested_reply`.
fn can_accept_suggested_reply(
    tx: &WriteTx<'_>,
    thread_id: &ThreadId,
    process_ending: bool,
) -> rusqlite::Result<bool> {
    if threads::next_session(tx, thread_id)?
        .is_some_and(|start| process_ending || !start.is_reversible_profile_switch())
    {
        return Ok(false);
    }
    let Some(session) = harness_sessions::current_optional(tx, thread_id)? else {
        return Ok(false);
    };
    if session
        .process
        .as_ref()
        .is_some_and(|process| process.stale)
        || session.pending_rewind.is_some()
        || harness_sessions::mapping(tx, thread_id)?.has_pending_fresh_session()
    {
        return Ok(false);
    }
    if outbox::has_rewind(tx, thread_id)? {
        return Ok(false);
    }
    let queue = thread_queue::get(tx, thread_id)?;
    Ok(
        queue.held
            || (queue.messages.is_empty() && !db_stead_messages::any_waiting(tx, thread_id)?),
    )
}

/// Resolves `(profile_slug, harness_id, billing_account)` for the running (or current) process
/// of `thread_id`.
fn billing_identity(
    tx: &WriteTx<'_>,
    thread_id: &ThreadId,
    profiles: &Profiles,
) -> rusqlite::Result<Option<(String, String, String)>> {
    let Some(thread) = threads::get(tx, thread_id)? else {
        return Ok(None);
    };
    let session = harness_sessions::current_optional(tx, thread_id)?;
    let profile_slug = session
        .as_ref()
        .and_then(|s| s.process.as_ref())
        .and_then(|p| p.runs_with.as_ref())
        .map(|rw| rw.profile.clone())
        .unwrap_or(thread.profile);
    let profile = profiles.find(&profile_slug).ok();
    let harness = session
        .as_ref()
        .and_then(|s| s.continuation_key.as_ref())
        .map(|key| key.harness.clone())
        .or_else(|| profile.as_ref().map(|p| p.harness.id.to_owned()))
        .unwrap_or_default();
    let billing_account = match &profile {
        Some(profile) => profiles.billing_account(profile),
        None => match session.as_ref().and_then(|s| s.continuation_key.as_ref()) {
            Some(key) => key.to_string(),
            None => format!("{harness}:"),
        },
    };
    Ok(Some((profile_slug, harness, billing_account)))
}

fn record_turn_usage(
    tx: &mut WriteTx<'_>,
    thread_id: &ThreadId,
    usage: &TurnUsageUpdate,
    profiles: &Profiles,
    now: Timestamp,
) -> rusqlite::Result<()> {
    let Some((profile, harness, billing_account)) = billing_identity(tx, thread_id, profiles)?
    else {
        return Ok(());
    };
    let row = TurnUsageRow {
        thread_id: thread_id.clone(),
        turn_id: usage
            .turn_id
            .as_ref()
            .map(|id| id.as_str().to_owned())
            .unwrap_or_default(),
        ended_at: now,
        harness,
        profile,
        billing_account,
        model: usage.model.clone(),
        speed: usage.speed.clone().unwrap_or_default(),
        input_tokens: usage.input_tokens,
        cache_read_tokens: usage.cache_read_tokens,
        cache_write_tokens: usage.cache_write_tokens,
        output_tokens: usage.output_tokens,
        cost_nanos: usage.cost.as_ref().map(|cost| cost.nanos),
        cost_currency: usage.cost.as_ref().map(|cost| cost.currency.clone()),
    };
    turn_usage::record(tx, &row)
}

fn record_harness_rate_limits(
    tx: &mut WriteTx<'_>,
    thread_id: &ThreadId,
    windows: &[stead_harness::launch::UsageWindow],
    profiles: &Profiles,
    now: Timestamp,
) -> rusqlite::Result<()> {
    let Some((_, harness, billing_account)) = billing_identity(tx, thread_id, profiles)? else {
        return Ok(());
    };
    let quota_windows: Vec<QuotaWindow> = windows
        .iter()
        .cloned()
        .map(quota::window_from_harness)
        .collect();
    let reading = quota::QuotaReading {
        account: billing_account,
        source: QuotaSource::Harness { harness },
        windows: quota_windows,
        updated_at: now,
        stale_after_secs: HARNESS_STALE_AFTER_SECS,
    };
    quota::merge_windows(tx, &reading, profiles, now)
}

fn record_harness_usage_limit(
    tx: &mut WriteTx<'_>,
    thread_id: &ThreadId,
    limit: Option<&str>,
    resets_at: Option<Timestamp>,
    profiles: &Profiles,
    now: Timestamp,
) -> rusqlite::Result<()> {
    let Some((_, harness, billing_account)) = billing_identity(tx, thread_id, profiles)? else {
        return Ok(());
    };
    let window = QuotaWindow {
        name: limit
            .unwrap_or(quota::FALLBACK_USAGE_LIMIT_WINDOW)
            .to_owned(),
        used: 100.0,
        limit: 100.0,
        resets_at,
    };
    let reading = quota::QuotaReading {
        account: billing_account,
        source: QuotaSource::Harness { harness },
        windows: vec![window],
        updated_at: now,
        stale_after_secs: HARNESS_STALE_AFTER_SECS,
    };
    quota::merge_windows(tx, &reading, profiles, now)
}

/// Copies a Harness-reported mode update onto the Thread and `RunsWith` in the same transaction,
/// skipping what differs between the two because the process is to be replaced.
fn apply_mode_update(
    tx: &mut WriteTx<'_>,
    thread_id: &ThreadId,
    mode: &ModeUpdate,
) -> rusqlite::Result<()> {
    let Some(mut thread) = threads::get(tx, thread_id)? else {
        return Ok(());
    };
    let Some(session) = harness_sessions::current_optional(tx, thread_id)? else {
        return Ok(());
    };
    let Some(mut runs_with) = session.process.and_then(|process| process.runs_with) else {
        return Ok(());
    };
    if runs_with.profile != thread.profile {
        return Ok(());
    }
    let mut changed = false;
    if let Some(plan_mode) = mode.plan_mode
        && runs_with.plan_mode == thread.plan_mode
        && thread.plan_mode != plan_mode
    {
        thread.plan_mode = plan_mode;
        runs_with.plan_mode = plan_mode;
        changed = true;
    }
    if let Some(level) = mode.access_level
        && runs_with.access_level == thread.access_level
        && thread.access_level != level
    {
        thread.access_level = level;
        runs_with.access_level = level;
        changed = true;
    }
    if changed {
        threads::set_options(tx, &thread)?;
        harness_sessions::set_runs_with(tx, thread_id, &runs_with)?;
    }
    Ok(())
}

/// Copies the Harness's own change of model or effort onto the Thread and `RunsWith` in the same
/// transaction, skipping what differs between the two because the process is to be replaced.
fn apply_model_update(
    tx: &mut WriteTx<'_>,
    thread_id: &ThreadId,
    update: &ModelUpdate,
) -> rusqlite::Result<()> {
    let Some(mut thread) = threads::get(tx, thread_id)? else {
        return Ok(());
    };
    let Some(session) = harness_sessions::current_optional(tx, thread_id)? else {
        return Ok(());
    };
    let Some(mut runs_with) = session.process.and_then(|process| process.runs_with) else {
        return Ok(());
    };
    if runs_with.profile != thread.profile {
        return Ok(());
    }
    let mut changed = false;
    if let Some(model) = &update.model
        && runs_with.model == thread.model
    {
        thread.model = Some(model.clone());
        runs_with.model = Some(model.clone());
        changed = true;
    }
    if let Some(effort) = &update.effort
        && runs_with.effort == thread.effort
    {
        thread.effort.clone_from(effort);
        runs_with.effort.clone_from(effort);
        changed = true;
    }
    if changed {
        threads::set_options(tx, &thread)?;
        harness_sessions::set_runs_with(tx, thread_id, &runs_with)?;
    }
    Ok(())
}

/// Records the options that the Harness offers, with the profile and model that its process runs
/// with. Now that their types are known, the values that the Thread chose take their form. Then it
/// [settles](model_options::settle) what the Harness did with them, on the Thread and `RunsWith` in
/// the same transaction, so that a change to both doesn't replace the process.
fn apply_model_options(
    tx: &mut WriteTx<'_>,
    thread_id: &ThreadId,
    state: &mut MappingState,
    mut update: ModelOptionsUpdate,
    ids: &mut Ids,
    now: Timestamp,
) -> rusqlite::Result<()> {
    // A message may have waited for it.
    tx.wake_harness(thread_id);
    let Some(mut thread) = threads::get(tx, thread_id)? else {
        return Ok(());
    };
    let Some(session) = harness_sessions::current_optional(tx, thread_id)? else {
        return Ok(());
    };
    let process = session.process.as_ref();
    let runs_with = process.and_then(|process| process.runs_with.clone());
    let (Some(mut runs_with), Some(key)) = (runs_with, &session.continuation_key) else {
        return Ok(());
    };
    let before = (thread.clone(), runs_with.clone());
    model_options::accept(&mut runs_with.model_options, &update.options);
    if thread.profile == runs_with.profile {
        model_options::accept(&mut thread.model_options, &update.options);
    }
    let mut settled = Settled::default();
    // Otherwise the process is to be replaced, and it isn't about what the Thread runs on now.
    if thread.profile == runs_with.profile && thread.model == runs_with.model {
        let harness = catalogue::harness(&key.harness);
        let is_live = adapter::capabilities(&session).supports(Capability::SetModelOption);
        let set_back_by = if is_live {
            SetBackBy::Command
        } else if harness.is_some_and(|it| adapter::supported(it).1.model_options) {
            SetBackBy::Replacement
        } else {
            SetBackBy::Nothing
        };
        let model = runs_with.model.clone();
        let model = model.or_else(|| state.reported_model().map(str::to_owned));
        let situation = Situation {
            harness: harness.map_or("The Harness", |harness| harness.name),
            model: model.as_deref(),
            set_back_by,
            chosen: &mut thread.model_options,
            runs_with: &mut runs_with.model_options,
        };
        settled = model_options::settle(&mut update, state.options_mut(), situation);
    }
    let report = Report {
        profile: runs_with.profile.clone(),
        harness: key.harness.clone(),
        model: runs_with.model.clone(),
        options: update.options,
    };
    harness_sessions::set_model_options(tx, thread_id, &report)?;
    if before != (thread.clone(), runs_with.clone()) {
        threads::set_options(tx, &thread)?;
        harness_sessions::set_runs_with(tx, thread_id, &runs_with)?;
    }
    for asked in settled.set_back {
        let command = CommandBody::SetModelOption {
            option: asked.option.clone(),
            value: asked.value.clone(),
        };
        state.options_mut().ask(asked);
        let id = CommandId::new(ids.next().to_string());
        outbox::push(tx, thread_id, &Command::new(id, command))?;
    }
    let notices = settled.notices.into_iter();
    let notices = notices.map(|(level, text)| mapper::notice(state, level, text, ids.next()));
    append(tx, thread_id, notices.collect(), now)
}

/// Settles everything that waited for a process that has ended.
#[expect(
    clippy::too_many_arguments,
    reason = "process settlement state plus checkpoint snapshots and ref sync sink"
)]
fn settle(
    tx: &mut WriteTx<'_>,
    thread_id: &ThreadId,
    holder_id: Option<&HolderId>,
    end: ProcessEnd,
    problem: Option<&str>,
    checkpoints: &CheckpointSnapshots,
    ref_syncs: &mut Vec<PendingRefSync>,
    profiles: &Profiles,
    now: Timestamp,
) -> rusqlite::Result<()> {
    let interrupted = |reason| TurnOutcome::Interrupted { reason };
    let lost = interrupted(InterruptReason::HolderLost);
    let mut state = harness_sessions::mapping(tx, thread_id)?;
    if end == ProcessEnd::NeverStarted {
        state.keep_stead_message();
    }
    let (holder_state, keep, outcome) = match end {
        ProcessEnd::Exited => (HolderState::Exited, Keep::Unwritten, TurnOutcome::Failed),
        ProcessEnd::Replaced => (HolderState::Exited, Keep::Everything, TurnOutcome::Failed),
        ProcessEnd::HolderLost => (HolderState::Lost, Keep::Unsent, lost),
        ProcessEnd::Incompatible => (
            HolderState::Exited,
            Keep::Unwritten,
            interrupted(InterruptReason::SteadyRestart),
        ),
        ProcessEnd::NeverCameUp => (HolderState::Lost, Keep::Everything, lost),
        ProcessEnd::NeverStarted => (HolderState::Lost, Keep::Nothing, TurnOutcome::Failed),
    };
    let can_go_on = state.can_go_on();
    let work_before = turns::Work::of(&state);
    let had_open_requests = state.has_open_requests();
    let was_stopping = state.is_stopping();
    let had_pending_fresh = state.has_pending_fresh_session();
    let is_archived = threads::is_archived(tx, thread_id)?;
    let next_session_before = threads::next_session(tx, thread_id)?;
    let is_fresh_stop = next_session_before == Some(SessionStart::Fresh);
    // The user went back to before what the agent would go on with.
    let is_rewind = matches!(
        next_session_before,
        Some(SessionStart::Handoff {
            reason: HandoffReason::Rewind
        })
    ) || outbox::has_rewind(tx, thread_id)?
        || harness_sessions::current(tx, thread_id)?
            .pending_rewind
            .is_some();
    let is_stopped_by_user = was_stopping || is_fresh_stop;
    let lost_work = LostWork::of(&state, is_stopped_by_user);
    let has_lost_work = state.has_reported_background_work()
        && !matches!(end, ProcessEnd::NeverStarted | ProcessEnd::NeverCameUp);
    let lost_work_resumes = has_lost_work
        && !is_archived
        && !is_stopped_by_user
        && !is_rewind
        && !had_pending_fresh
        && state.loss_resumes(threads::resume_any_lost_work(tx, thread_id)?);
    let (keep, outcome) = if was_stopping && end != ProcessEnd::NeverStarted {
        // However it ended, the user wanted it to. What was in its outbox then is gone already.
        (Keep::Everything, interrupted(InterruptReason::User))
    } else {
        (keep, outcome)
    };
    if let Some(holder_id) = holder_id {
        holders::ended(tx, holder_id, holder_state)?;
    }
    harness_sessions::end_process(tx, thread_id)?;
    for command_id in state.withdrawing() {
        // Nobody is left to say that it was read, and the user wants it back.
        outbox::remove(tx, command_id)?;
    }
    if state.is_scheduled_resume_suppressed()
        && let Some(command_id) = state.scheduled_resume_command()
    {
        // A cancelled or refused probe must not survive into the next process (and removing it
        // first lets `outbox::settle` drop any orphaned trailing `Command::Interrupt`).
        outbox::remove(tx, command_id)?;
    }
    let current_session = harness_sessions::current(tx, thread_id)?;
    if current_session.pending_rewind.is_some() || threads::next_session(tx, thread_id)?.is_some() {
        outbox::remove_rewinds(tx, thread_id)?;
    }
    let kept = outbox::settle(tx, thread_id, keep)?;
    let given_up: Vec<ItemId> = state.given_up(&kept).cloned().collect();
    let mut ids = Ids::new(now);
    let mut mapped = mapper::process_ended(state, outcome, &kept, problem, || ids.next());
    let turn_interrupted_by_loss = mapped.entries.iter().any(|entry| {
        matches!(
            entry.turn_outcome(),
            Some(TurnOutcome::Interrupted {
                reason: InterruptReason::HolderLost | InterruptReason::SteadyRestart
            })
        )
    });
    let goes_on = can_go_on && (turn_interrupted_by_loss || lost_work_resumes);
    if goes_on && !turn_interrupted_by_loss {
        mapped.state.mark_interrupted();
    }
    let failed_in_settle = mapped
        .entries
        .iter()
        .any(|entry| entry.turn_outcome() == Some(TurnOutcome::Failed));
    let has_ended_turn = mapped
        .entries
        .iter()
        .any(|entry| entry.turn_outcome().is_some());
    if was_stopping || has_ended_turn {
        turns::forget(tx, thread_id)?;
    }
    let lost_hold = turns::work_lost(tx, thread_id, work_before, had_open_requests)?;
    append_with_checkpoints(
        tx,
        thread_id,
        mapped.entries,
        checkpoints,
        ref_syncs,
        &mut ids,
        now,
    )?;
    if has_lost_work {
        let level = if lost_work.ended.is_empty() {
            LogNoticeLevel::Info
        } else {
            LogNoticeLevel::Warning
        };
        let text = lost_work.notice();
        crate::threads::add_item(
            tx,
            thread_id,
            current_session.index,
            ItemKind::Notice { level, text },
            now,
        )?;
    }
    ids.check()?;
    apply_updates(
        tx,
        thread_id,
        mapped.updates,
        mapped.state.has_uncancelled_scheduled_resume(),
        true,
        profiles,
        now,
    )?;
    save(tx, thread_id, &mapped.state)?;
    if had_pending_fresh && threads::next_session(tx, thread_id)?.is_none() {
        threads::set_next_session(tx, thread_id, Some(SessionStart::Fresh))?;
    }
    if matches!(current_session.start, Some(SessionStart::Fork { .. }))
        && !current_session.resumable
        && end == ProcessEnd::Exited
        && !was_stopping
        && threads::next_session(tx, thread_id)?.is_none()
    {
        handoff::start_fork_fallback(tx, thread_id, now)?;
    }
    handoff::start_next_session(tx, thread_id, now)?;
    if !is_archived {
        crate::threads::apply_pending_switch(tx, thread_id, profiles, now)?;
    }
    if end == ProcessEnd::NeverStarted {
        // The queued messages would fail to start it too, one after another.
        queue::hold(tx, thread_id, now)?;
    }
    for item_id in &given_up {
        // The agent may never have got the notes in it, and only Stead can tell it again.
        db_stead_messages::put_back_notes(tx, thread_id, item_id)?;
    }
    let resumed = if goes_on {
        recovery::go_on(tx, thread_id, &given_up, profiles, now)?
    } else {
        false
    };
    // The agent of a Fresh session knows nothing of the work.
    if has_lost_work && !is_fresh_stop {
        let note = SteadMessage {
            reasons: vec![SteadReason {
                kind: SteadReasonKind::LostBackgroundWork,
                threads: Vec::new(),
            }],
            text: lost_work.note(),
        };
        stead_messages::queue_note(tx, thread_id, note)?;
    }
    if !resumed {
        attach_notes(tx, thread_id, now)?;
    }
    // A Thread that goes on by itself hasn't failed yet.
    if (failed_in_settle || lost_hold.is_some()) && !resumed {
        let reason = problem
            .map(str::to_owned)
            .or_else(|| lost_hold.map(|lost| lost.reason().to_owned()));
        tx.notify(NotificationFact::ThreadFailed {
            thread_id: thread_id.clone(),
            reason,
            at: now,
        });
    }
    index::publish(tx, thread_id, profiles, now)?;
    let state = harness_sessions::mapping(tx, thread_id)?;
    queue::advance(tx, thread_id, &state, profiles, now)
}

/// How much of the description of each lost entry the user and the agent are told.
const MAX_LISTED_CHARS: usize = 200;

/// `text` on one line and cut to [`MAX_LISTED_CHARS`], since a command can be a whole script.
fn one_line(text: &str) -> String {
    let mut line = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if let Some((end, _)) = line.char_indices().nth(MAX_LISTED_CHARS) {
        line.truncate(end);
        line.push('…');
    }
    line
}

/// Formats the bullet list of Background work entries that ended with a Harness process.
fn describe_background_work(entries: &[BackgroundWork]) -> String {
    entries
        .iter()
        .map(|entry| {
            let kind = match entry.kind {
                BackgroundWorkKind::Command => "command",
                BackgroundWorkKind::Monitor => "monitor",
                BackgroundWorkKind::Subagent => "subagent",
                _ => "background work",
            };
            format!("- {kind}: {}", one_line(&entry.description))
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// The Background work that was left when a Harness process ended.
struct LostWork {
    /// What ended only because the process did.
    ended: Vec<BackgroundWork>,
    /// What the user had stopped.
    stopped: Vec<BackgroundWork>,
}

impl LostWork {
    /// The work in `state`, all of it stopped by the user if they ended the process.
    fn of(state: &MappingState, is_stopped_by_user: bool) -> Self {
        let entries = state.reported_background_work().iter().cloned();
        let (stopped, ended) =
            entries.partition(|entry| is_stopped_by_user || state.is_work_stopped(&entry.id));
        Self { ended, stopped }
    }

    /// The text of the `notice` in the Thread log.
    fn notice(&self) -> String {
        self.describe(
            "Background work stopped when the Harness process ended:",
            "Background work stopped by the user:",
        )
    }

    /// The text of the note from Stead that tells the agent.
    fn note(&self) -> String {
        self.describe(
            "The following Background work stopped when the Harness process ended:",
            "The user stopped the following Background work:",
        )
    }

    /// Lists the entries under a heading for each way they stopped.
    fn describe(&self, ended: &str, stopped: &str) -> String {
        [(ended, &self.ended), (stopped, &self.stopped)]
            .into_iter()
            .filter(|(_, entries)| !entries.is_empty())
            .map(|(heading, entries)| format!("{heading}\n{}", describe_background_work(entries)))
            .collect::<Vec<_>>()
            .join("\n\n")
    }
}

/// Whether an unscoped adapter notice reports that a live native Rewind failed or could not be
/// applied, so Steady should fall back to a Rewind Handoff before the next Turn.
fn is_rewind_refusal_notice(kind: &EventKind) -> bool {
    match kind {
        EventKind::Notice {
            level: NoticeLevel::Error,
            text,
        } => {
            text.starts_with("pi couldn't rewind the session")
                || text.contains("didn't rewind the session")
        }
        EventKind::Notice {
            level: NoticeLevel::Warning,
            text,
        } => text.contains("doesn't offer a way to rewind to that point"),
        _ => false,
    }
}

fn append(
    tx: &mut WriteTx<'_>,
    thread_id: &ThreadId,
    entries: Vec<MappedEntry>,
    now: Timestamp,
) -> rusqlite::Result<()> {
    for MappedEntry { turn_id, body } in entries {
        let entry = NewEntry {
            timestamp: now,
            turn_id,
            body,
        };
        thread_log::append(tx, thread_id, entry)?;
    }
    Ok(())
}

/// Appends `entries`, recording Turn `start` checkpoints when `TurnStarted` is appended and
/// recording Turn `end` checkpoints + emitting `ItemKind::TurnDiff` right before `TurnFinished`.
fn append_with_checkpoints(
    tx: &mut WriteTx<'_>,
    thread_id: &ThreadId,
    entries: Vec<MappedEntry>,
    checkpoints: &CheckpointSnapshots,
    ref_syncs: &mut Vec<PendingRefSync>,
    ids: &mut Ids,
    now: Timestamp,
) -> rusqlite::Result<()> {
    for MappedEntry { turn_id, body } in entries {
        let is_unscoped_start = match &body {
            EntryBody::Create { item } if item.scope.is_none() => match &item.kind {
                ItemKind::TurnStarted { cause } => Some(cause.is_message()),
                _ => None,
            },
            _ => None,
        };
        let unscoped_finish_session = match &body {
            EntryBody::Create { item }
                if item.scope.is_none() && matches!(item.kind, ItemKind::TurnFinished { .. }) =>
            {
                Some(item.session_index)
            }
            _ => None,
        };

        // Emit `TurnDiff` right before `TurnFinished` so `TurnFinished` stays last in the Turn
        // and any client or Fork observing `TurnFinished` already sees `TurnDiff`.
        if let (Some(session_index), Some(tid), Some(end_snap)) =
            (unscoped_finish_session, &turn_id, &checkpoints.turn_end)
            && let Some(cp) = db_checkpoints::get(tx, thread_id, tid)?
            && cp.repo == end_snap.repo
            && cp.end_ref.is_none()
        {
            let eref = checkpoint_git::end_ref(thread_id, tid);
            db_checkpoints::record_end(
                tx,
                thread_id,
                tid,
                &TurnEndUpdate {
                    end_ref: eref.clone(),
                    end_commit: end_snap.commit_oid.clone(),
                    end_head: end_snap.head_oid.clone(),
                    pulled: end_snap.pulled,
                    merged: end_snap.merged,
                },
            )?;
            let diff_item = Item {
                id: ItemId::new(ids.next().to_string()),
                turn_id: None,
                scope: None,
                session_index,
                anchor: None,
                origin: Origin::Live,
                rewound_by: None,
                resolution: None,
                kind: ItemKind::TurnDiff {
                    start_ref: cp.start_ref,
                    end_ref: eref.clone(),
                },
            };
            thread_log::append(
                tx,
                thread_id,
                NewEntry {
                    timestamp: now,
                    turn_id: Some(tid.clone()),
                    body: EntryBody::Create { item: diff_item },
                },
            )?;
            ref_syncs.push(PendingRefSync {
                thread_id: thread_id.clone(),
                turn_id: tid.clone(),
                repo: end_snap.repo.clone(),
                ops: vec![
                    RefOp::Update {
                        ref_name: eref.as_str().to_owned(),
                        oid: end_snap.commit_oid.clone(),
                    },
                    RefOp::Delete {
                        ref_name: checkpoint_git::pending_end_ref(thread_id)
                            .as_str()
                            .to_owned(),
                    },
                ],
            });
        }

        thread_log::append(
            tx,
            thread_id,
            NewEntry {
                timestamp: now,
                turn_id: turn_id.clone(),
                body,
            },
        )?;

        if let (Some(is_message), Some(tid)) = (is_unscoped_start, &turn_id) {
            let (chosen, clear_pending_ref) = if is_message {
                match db_checkpoints::take_pending_start(tx, thread_id)? {
                    Some(pending) => (Some(pending), true),
                    None => (
                        checkpoints.turn_start.clone(),
                        checkpoints.turn_start_pinned,
                    ),
                }
            } else {
                match checkpoints.turn_start.clone() {
                    Some(start) => (Some(start), checkpoints.turn_start_pinned),
                    None => match db_checkpoints::take_pending_start(tx, thread_id)? {
                        Some(pending) => (Some(pending), true),
                        None => (None, false),
                    },
                }
            };
            if let Some(snap) = chosen {
                let sref = checkpoint_git::start_ref(thread_id, tid);
                db_checkpoints::record_start(
                    tx,
                    &NewTurnStart {
                        thread_id: thread_id.clone(),
                        turn_id: tid.clone(),
                        repo: snap.repo.clone(),
                        start_ref: sref.clone(),
                        start_commit: snap.commit_oid.clone(),
                        start_head: snap.head_oid.clone(),
                        start_reflog_count: snap.reflog_count,
                    },
                )?;
                let mut ops = vec![RefOp::Update {
                    ref_name: sref.as_str().to_owned(),
                    oid: snap.commit_oid,
                }];
                if clear_pending_ref {
                    ops.push(RefOp::Delete {
                        ref_name: checkpoint_git::pending_start_ref(thread_id)
                            .as_str()
                            .to_owned(),
                    });
                }
                ref_syncs.push(PendingRefSync {
                    thread_id: thread_id.clone(),
                    turn_id: tid.clone(),
                    repo: snap.repo,
                    ops,
                });
            }
        }
    }
    Ok(())
}

/// Saves the mapper's state, and the Thread's state that it implies.
fn save(tx: &mut WriteTx<'_>, thread_id: &ThreadId, state: &MappingState) -> rusqlite::Result<()> {
    harness_sessions::set_mapping(tx, thread_id, state)?;
    threads::set_state(tx, thread_id, state.thread_state())?;
    // The limit comes before the end of the Turn, which can be in a later batch.
    if !state.is_usage_limited() && !state.has_uncancelled_scheduled_resume() {
        threads::set_resets_at(tx, thread_id, None)?;
    } else {
        // A blocking Turn or open request may have just cleared while a scheduled timer exists;
        // wake the monitor so any due timer fires without busy-polling while blocked.
        usage_limits::wake_if_ready(tx, thread_id, state)?;
    }
    Ok(())
}

/// Fresh ids for the mapper, which can't take a failure to make one. The transaction checks
/// for it afterwards, and rolls back.
pub(crate) struct Ids {
    now: Timestamp,
    failure: Option<io::Error>,
}

impl Ids {
    pub(crate) fn new(now: Timestamp) -> Self {
        Self { now, failure: None }
    }

    pub(crate) fn next(&mut self) -> Ulid {
        random::ulid(self.now).unwrap_or_else(|error| {
            self.failure = Some(error);
            Ulid::from_u128(0)
        })
    }

    pub(crate) fn check(self) -> rusqlite::Result<()> {
        match self.failure {
            Some(error) => Err(rusqlite::Error::ToSqlConversionFailure(Box::new(error))),
            None => Ok(()),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::path::PathBuf;
    use std::sync::Arc;

    use stead_harness::request::{OptionId, Question, QuestionId, QuestionOption, RequestId};
    use stead_harness::{
        Capabilities, Capability, ClaudeAdapter, Command, CommandBody, ContentBlock,
        NativeSessionId, SubagentScope, TurnCause, TurnOutcome as HarnessOutcome,
    };
    use stead_holder::paths::HolderPaths;
    use stead_protocol::request::Outcome;
    use stead_protocol::request::{ErrorCode, ResponseBody};
    use stead_protocol::server::Principal;
    use stead_protocol::thread::{THREAD_RECORD_KIND, ThreadState};
    use stead_protocol::thread_log::{
        ChoiceId, ContentRef, HarnessRequestId, ItemKind, PromptAnswer, PromptId, StoredAttachment,
    };

    use super::*;
    use crate::database::attachments as db_attachments;
    use crate::database::harness_sessions::SessionProcess;
    use crate::database::holders::{Holder, HolderKind, HolderOwner};
    use crate::database::{Database, MIGRATIONS, environment_index};
    use crate::harnesses::adapter::HarnessAdapter;
    use crate::mapper::SessionUpdate;
    use crate::profile::ProfileSource;
    use crate::settings::files::SettingsFiles;
    use crate::settings::registry;
    use crate::settings::watch::Watcher;
    use crate::threads as requests;
    use crate::threads::messages::{Delivery, Message, write_and_send};

    /// A Steady's database with one Thread, and no Harness.
    struct Fixture {
        dir: PathBuf,
        database: Database,
        profiles: ProfileSource,
        _watcher: Watcher,
        thread_id: ThreadId,
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.dir);
        }
    }

    fn at(millis: i64) -> Timestamp {
        Timestamp::from_unix_millis(millis).unwrap()
    }

    impl Fixture {
        fn new() -> Self {
            Self::with_settings("")
        }

        fn with_settings(settings_toml: &str) -> Self {
            let dir =
                std::env::temp_dir().join(format!("stead-ingest-{}", random::uuid().unwrap()));
            fs::create_dir_all(&dir).unwrap();
            if !settings_toml.is_empty() {
                fs::write(dir.join("steady.toml"), settings_toml).unwrap();
            }
            let (path, note) = (dir.join("steady.db"), dir.join("progress"));
            let database = Database::open(&path, &note, MIGRATIONS, at(0), |_| ()).unwrap();
            let files = Arc::new(SettingsFiles::new(
                dir.join("steady.toml"),
                dir.join("secrets.json"),
                registry(),
            ));
            let watcher = Watcher::start(Arc::clone(&files), |_| ()).unwrap();
            let profiles = ProfileSource {
                settings: watcher.settings().clone(),
                files,
                variables: Arc::new(|name| (name == "HOME").then(|| "/home/dev".into())),
            };
            let current = profiles.current();
            let created = database
                .write(move |tx| {
                    let new = requests::NewThread {
                        cwd: "/".to_owned(),
                        ..requests::NewThread::default()
                    };
                    requests::create(tx, new, None, &current, at(1_000))
                })
                .unwrap();
            let Outcome::Result(ResponseBody::ThreadCreated { thread }) = created else {
                panic!("the Thread wasn't created: {created:?}");
            };
            Self {
                dir,
                database,
                profiles,
                _watcher: watcher,
                thread_id: thread.id,
            }
        }

        /// Runs `change` in a transaction.
        fn write<T: Send + 'static>(
            &self,
            change: impl FnOnce(&mut WriteTx<'_>, &ThreadId, &Profiles) -> rusqlite::Result<T>
            + Send
            + 'static,
        ) -> T {
            let (thread_id, profiles) = (self.thread_id.clone(), self.profiles.current());
            let written = self
                .database
                .write(move |tx| change(tx, &thread_id, &profiles));
            written.unwrap()
        }

        /// Takes in `events` as one batch.
        fn record(&self, events: Vec<EventKind>) {
            let events: Vec<Event> = events.into_iter().map(Event::new).collect();
            self.write(move |tx, thread_id, profiles| {
                record_events(tx, thread_id, &events, false, profiles, at(2_000))
            });
        }

        fn end_process(&self) {
            self.write(|tx, thread_id, profiles| {
                end_process(tx, thread_id, ProcessEnd::Exited, profiles, at(3_000))
            });
        }

        fn answer(&self, request_id: &str, answer: PromptAnswer) -> Outcome {
            let request_id = HarnessRequestId::new(request_id);
            self.write(move |tx, thread_id, profiles| {
                let (who, answers) = (Principal::Local, vec![answer]);
                requests::answer_question(
                    tx,
                    who,
                    thread_id,
                    request_id,
                    answers,
                    profiles,
                    at(2_500),
                )
            })
        }

        /// The Thread's record in the Environment index.
        fn record_in_index(&self) -> serde_json::Value {
            let (_, records) = self.database.read(environment_index::snapshot).unwrap();
            let record = records.get(THREAD_RECORD_KIND, self.thread_id.as_str());
            record.unwrap().clone()
        }

        fn queued(&self) -> Vec<CommandBody> {
            let queued = |connection: &_| outbox::accepted(connection, &self.thread_id);
            let queued = self.database.read(queued).unwrap();
            queued.into_iter().map(|command| command.body).collect()
        }
    }

    fn turn_started() -> EventKind {
        EventKind::TurnStarted {
            cause: TurnCause::Message,
        }
    }

    fn turn_finished() -> EventKind {
        EventKind::TurnFinished {
            outcome: HarnessOutcome::Completed,
        }
    }

    fn question(request_id: &str, blocking: bool) -> EventKind {
        let option = |id: &str| QuestionOption {
            id: OptionId::new(id),
            label: id.to_uppercase(),
            description: None,
            preview: None,
        };
        EventKind::QuestionAsked {
            request_id: RequestId::new(request_id),
            call_id: None,
            questions: vec![Question {
                id: QuestionId::new("p"),
                header: None,
                text: "Pick two".to_owned(),
                options: vec![option("a"), option("b")],
                multi_select: true,
                free_text: false,
                required: true,
                default: None,
                min_selected: Some(2),
                max_selected: Some(2),
            }],
            blocking,
        }
    }

    fn picks(choices: &[&str], other: Option<&str>) -> PromptAnswer {
        PromptAnswer {
            prompt_id: PromptId::new("p"),
            choices: choices.iter().map(|id| ChoiceId::new(*id)).collect(),
            other: other.map(str::to_owned),
        }
    }

    /// It comes back with the files as one Harness takes them, and may go to another.
    #[test]
    fn a_refused_message_waits_with_the_paths_of_its_files() {
        let fixture = Fixture::new();
        let stored = StoredAttachment {
            content_ref: ContentRef::new("file-1"),
            name: "Image 1".to_owned(),
            media_type: "image/png".to_owned(),
            size: 2,
            dimensions: None,
        };
        fixture.write(move |tx, thread_id, _| {
            let stored = db_attachments::add(tx, &stored, "hash", "hash.png", at(0))?;
            let id = ItemId::new("message");
            let message = Message::from_user(id, "See [Image 1]".to_owned(), vec![stored]);
            write_and_send(tx, thread_id, message, Delivery::Prompt, at(1_000))
        });
        let sent = fixture
            .database
            .read(|connection| outbox::accepted(connection, &fixture.thread_id))
            .unwrap();
        let mut refused = sent[0].clone();
        let CommandBody::Prompt { content } = &mut refused.body else {
            panic!("not a prompt: {refused:?}");
        };
        let block = serde_json::json!({ "type": "image", "data": "aGk=" });
        content[1] = ContentBlock::attachment(stead_harness::Attachment::native(block));
        fixture.record(vec![EventKind::MessageRefused { command: refused }]);
        assert_eq!(fixture.queued(), [sent[0].body.clone()]);
    }

    #[test]
    fn the_index_record_follows_the_context_of_the_threads_own_agent_only() {
        let fixture = Fixture::new();
        let usage = |used_tokens, window_tokens| {
            Event::new(EventKind::ContextUsage {
                used_tokens,
                window_tokens,
            })
        };
        let of_subagent = |event| Event {
            scope: Some(SubagentScope::new("sub-1")),
            ..event
        };
        let record = |event: Event| {
            fixture.write(move |tx, thread_id, profiles| {
                record_events(tx, thread_id, &[event], false, profiles, at(2_000))
            });
            fixture.record_in_index()["context_usage"].clone()
        };

        let none = serde_json::Value::Null;
        assert_eq!(record(Event::new(turn_started())), none);
        assert_eq!(record(of_subagent(usage(700, Some(1_000)))), none);
        let first = serde_json::json!({ "used_tokens": 5_000 });
        assert_eq!(record(usage(5_000, None)), first);
        // A Subagent's later report, in a new item or an old one, changes nothing.
        assert_eq!(record(of_subagent(usage(800, Some(1_000)))), first);
        let latest = serde_json::json!({ "used_tokens": 6_000, "window_tokens": 200_000 });
        assert_eq!(record(usage(6_000, Some(200_000))), latest);
        // It stays when the Turn ends, and until the next one reports.
        assert_eq!(record(Event::new(turn_finished())), latest);
        assert_eq!(record(Event::new(turn_started())), latest);
    }

    #[test]
    fn only_a_blocking_question_makes_the_thread_wait_on_the_user() {
        let fixture = Fixture::new();
        fixture.record(vec![turn_started(), question("q-1", false)]);
        assert_eq!(fixture.record_in_index()["state"], "working");
        fixture.record(vec![question("q-2", true)]);
        assert_eq!(fixture.record_in_index()["state"], "waiting_on_user");
    }

    #[test]
    fn an_answer_that_does_not_fit_its_question_leaves_it_open() {
        let fixture = Fixture::new();
        fixture.record(vec![turn_started(), question("q-1", true)]);
        for bad in [
            picks(&[], None),
            picks(&["a"], None),
            picks(&["a", "b"], Some("and more")),
        ] {
            let refused = fixture.answer("q-1", bad);
            assert!(
                matches!(&refused, Outcome::Error(error) if error.code == ErrorCode::InvalidAnswer),
                "{refused:?}"
            );
            assert_eq!(fixture.record_in_index()["state"], "waiting_on_user");
        }
        let answered = Outcome::Result(ResponseBody::QuestionAnswered);
        assert_eq!(fixture.answer("q-1", picks(&["a", "b"], None)), answered);
        assert_eq!(fixture.record_in_index()["state"], "working");
    }

    #[test]
    fn a_later_process_can_use_the_id_of_a_settled_request_again() {
        let fixture = Fixture::new();
        fixture.record(vec![turn_started(), question("q-1", true)]);
        fixture.end_process();
        let late = fixture.answer("q-1", picks(&["a", "b"], None));
        assert!(
            matches!(&late, Outcome::Error(error) if error.code == ErrorCode::AlreadyAnswered),
            "{late:?}"
        );

        fixture.record(vec![turn_started(), question("q-1", true)]);
        let answered = Outcome::Result(ResponseBody::QuestionAnswered);
        assert_eq!(fixture.answer("q-1", picks(&["a", "b"], None)), answered);
    }

    #[test]
    fn an_answer_does_not_outlive_the_process_that_asked() {
        let fixture = Fixture::new();
        fixture.record(vec![turn_started(), question("q-1", true)]);
        fixture.answer("q-1", picks(&["a", "b"], None));
        assert_eq!(fixture.queued().len(), 1);
        // It would start another process, which never asked.
        fixture.end_process();
        assert_eq!(fixture.queued(), []);
    }

    #[test]
    fn a_reset_time_outlasts_the_turn_that_hit_the_limit() {
        let fixture = Fixture::new();
        let limit = EventKind::UsageLimit {
            limit: None,
            resets_at: Some(stead_harness::Timestamp::from_unix_millis(
                1_735_000_000_000,
            )),
        };
        // The end of the Turn comes in a batch of its own.
        fixture.record(vec![turn_started(), limit]);
        assert_eq!(fixture.record_in_index()["state"], "working");
        fixture.record(vec![turn_finished()]);
        let record = fixture.record_in_index();
        assert_eq!(record["state"], "waiting_for_reset");
        assert_eq!(record["resets_at"], "2024-12-24T00:26:40.000Z");

        fixture.record(vec![turn_started()]);
        assert_eq!(fixture.record_in_index().get("resets_at"), None);
    }

    #[test]
    fn a_subagent_can_be_steered_where_its_harness_supports_it() {
        let fixture = Fixture::new();
        let holder_id = HolderId::new("01JFQ0000000000000000000ST").unwrap();
        let paths = HolderPaths::from_dirs(&fixture.dir, &fixture.dir, &holder_id);
        fixture.write(move |tx, thread_id, profiles| {
            let holder = Holder {
                id: holder_id.clone(),
                kind: HolderKind::Pipe,
                owner: HolderOwner::Thread(thread_id.clone()),
                paths,
                pid: None,
                protocol_version: None,
                state: HolderState::Running,
                cursor: 0,
            };
            holders::insert(tx, &holder)?;
            let session_id = NativeSessionId::new("s");
            let adapter = ClaudeAdapter::new(session_id.clone());
            let adapter = HarnessAdapter::Claude(Box::new(adapter));
            let process = SessionProcess {
                holder_id,
                adapter_state: adapter.save_state().unwrap(),
                runs_with: None,
                stale: false,
                replace_now: false,
            };
            let key = profiles.continuation_key(&profiles.find("claude").unwrap());
            harness_sessions::start_process(tx, thread_id, Some(&session_id), &key, &process)?;
            let mut capabilities = Capabilities::empty();
            capabilities.insert(Capability::SteerSubagent);
            let update = SessionUpdate {
                native_session_id: session_id,
                harness_version: None,
                capabilities,
            };
            harness_sessions::report(tx, thread_id, &update)
        });
        fixture.record(vec![EventKind::SubagentStarted {
            subagent: SubagentScope::new("sub"),
            call_id: None,
            description: "Helper".to_owned(),
            agent_type: None,
            prompt: None,
        }]);
        let steered = fixture.write(|tx, thread_id, profiles| {
            let (_, items) = thread_log::snapshot(tx, thread_id)?.unwrap();
            let ItemKind::SubagentStarted { subagent_id, .. } = &items.as_slice()[0].kind else {
                panic!("expected a Subagent, got {items:?}");
            };
            let text = "Change approach".to_owned();
            requests::steer_subagent(tx, thread_id, subagent_id, text, profiles, at(2_500))
        });
        assert_eq!(
            steered,
            Outcome::Result(ResponseBody::SubagentSteerRequested)
        );
        let queued = fixture.queued();
        assert!(
            matches!(&queued[..], [CommandBody::SteerSubagent { subagent, .. }] if subagent.as_str() == "sub"),
            "{queued:?}"
        );
        // What was for that Subagent goes with its process, and a message stays.
        fixture.write(|tx, thread_id, _| {
            let message = Command::prompt_text(CommandId::new("m-1"), "Hi");
            outbox::push(tx, thread_id, &message)
        });
        fixture.end_process();
        let queued = fixture.queued();
        assert!(
            matches!(&queued[..], [CommandBody::Prompt { .. }]),
            "{queued:?}"
        );
    }

    #[test]
    fn a_failed_setup_shows_in_the_index() {
        let fixture = Fixture::new();
        fixture.write(|tx, thread_id, profiles| {
            threads::set_state(tx, thread_id, ThreadState::SetupFailed)?;
            index::publish(tx, thread_id, profiles, at(2_000))
        });
        assert_eq!(fixture.record_in_index()["state"], "setup_failed");
    }

    #[test]
    fn agy_step_last_anchor_advances_monotonically_without_regressing_on_late_events() {
        use stead_harness::MessageId;
        use stead_protocol::thread_log::HarnessAnchor;

        let fixture = Fixture::new();
        let make_msg = |id: &str, step: &str| Event {
            scope: None,
            anchor: Some(Anchor::agy_step_index(step)),
            kind: EventKind::AssistantMessageStarted {
                message_id: MessageId::new(id),
            },
        };
        let events = vec![
            make_msg("m-5", "5"),
            // Late-arriving live *Started at an older step keeps its own item anchor without
            // regressing `harness_sessions.last_anchor`.
            make_msg("m-4", "4"),
        ];
        fixture.write(move |tx, thread_id, profiles| {
            record_events(tx, thread_id, &events, false, profiles, at(2_000))
        });
        let session = fixture
            .database
            .read(|c| harness_sessions::current(c, &fixture.thread_id))
            .unwrap();
        assert_eq!(session.last_anchor, Some(Anchor::agy_step_index("5")));

        let (_, items) = fixture
            .database
            .read(|c| thread_log::snapshot(c, &fixture.thread_id))
            .unwrap()
            .unwrap();
        let anchors: Vec<Option<&HarnessAnchor>> = items
            .as_slice()
            .iter()
            .map(|item| item.anchor.as_ref())
            .collect();
        assert_eq!(
            anchors,
            vec![
                Some(&HarnessAnchor::new("5")),
                Some(&HarnessAnchor::new("4")),
            ]
        );

        // Numeric comparison: step 10 > step 5, and step 9 < step 10 must not regress from 10.
        let more = vec![make_msg("m-10", "10"), make_msg("m-9", "9")];
        fixture.write(move |tx, thread_id, profiles| {
            record_events(tx, thread_id, &more, false, profiles, at(2_100))
        });
        let session = fixture
            .database
            .read(|c| harness_sessions::current(c, &fixture.thread_id))
            .unwrap();
        assert_eq!(session.last_anchor, Some(Anchor::agy_step_index("10")));
    }

    #[test]
    fn rewind_refusal_upgrades_reversible_profile_switch_and_preserves_fresh() {
        use stead_protocol::thread::ThreadOptions;

        use crate::harnesses::replacement::{self, Replacement, RunsWith};

        let dir = std::env::temp_dir().join(format!(
            "stead-ingest-rewind-refusal-{}",
            random::uuid().unwrap()
        ));
        fs::create_dir_all(&dir).unwrap();
        let config_path = dir.join("steady.toml");
        fs::write(
            &config_path,
            format!(
                "[profiles.pi_a]\nharness = \"pi\"\nhome = \"{}\"\n\n\
                 [profiles.pi_b]\nharness = \"pi\"\nhome = \"{}\"\n",
                dir.join("home-a").display(),
                dir.join("home-b").display(),
            ),
        )
        .unwrap();

        let (path, note) = (dir.join("steady.db"), dir.join("progress"));
        let database = Database::open(&path, &note, MIGRATIONS, at(0), |_| ()).unwrap();
        let files = Arc::new(SettingsFiles::new(
            config_path,
            dir.join("secrets.json"),
            registry(),
        ));
        let watcher = Watcher::start(Arc::clone(&files), |_| ()).unwrap();
        let profiles = ProfileSource {
            settings: watcher.settings().clone(),
            files,
            variables: Arc::new(|name| (name == "HOME").then(|| "/home/dev".into())),
        };
        let created = database
            .write({
                let current = profiles.current();
                move |tx| {
                    let new = requests::NewThread {
                        cwd: "/".to_owned(),
                        options: ThreadOptions {
                            profile: Some("pi_a".to_owned()),
                            ..ThreadOptions::default()
                        },
                        ..requests::NewThread::default()
                    };
                    requests::create(tx, new, None, &current, at(1_000))
                }
            })
            .unwrap();
        let Outcome::Result(ResponseBody::ThreadCreated { thread }) = created else {
            panic!("the Thread wasn't created: {created:?}");
        };
        let thread_id = thread.id.clone();

        // Start a resumable running process P0 on `pi_a`.
        let holder_id = HolderId::new("01JFQ0000000000000000000RR").unwrap();
        let paths = HolderPaths::from_dirs(&dir, &dir, &holder_id);
        database
            .write({
                let thread_id = thread_id.clone();
                let current = profiles.current();
                let thread = (*thread).clone();
                move |tx| {
                    holders::insert(
                        tx,
                        &Holder {
                            id: holder_id.clone(),
                            kind: HolderKind::Pipe,
                            owner: HolderOwner::Thread(thread_id.clone()),
                            paths,
                            pid: None,
                            protocol_version: None,
                            state: HolderState::Running,
                            cursor: 0,
                        },
                    )?;
                    let profile = current.find("pi_a").unwrap();
                    let session_id = NativeSessionId::new("pi-sess-0");
                    let adapter =
                        HarnessAdapter::Claude(Box::new(ClaudeAdapter::new(session_id.clone())));
                    let process = SessionProcess {
                        holder_id,
                        adapter_state: adapter.save_state().unwrap(),
                        runs_with: Some(RunsWith::of(&thread, &profile)),
                        stale: false,
                        replace_now: false,
                    };
                    let key = current.continuation_key(&profile);
                    harness_sessions::start_process(
                        tx,
                        &thread_id,
                        Some(&session_id),
                        &key,
                        &process,
                    )?;
                    harness_sessions::set_resumable(tx, &thread_id)
                }
            })
            .unwrap();

        // 1. Switch profile away to `pi_b` (different Continuation key) while P0 is still running.
        let switched = database
            .write({
                let thread_id = thread_id.clone();
                let current = profiles.current();
                move |tx| {
                    requests::set_options(
                        tx,
                        &thread_id,
                        ThreadOptions {
                            profile: Some("pi_b".to_owned()),
                            ..ThreadOptions::default()
                        },
                        None,
                        &current,
                        at(1_500),
                    )
                }
            })
            .unwrap();
        assert!(matches!(switched, Outcome::Result(_)));
        assert_eq!(
            database
                .read(|c| threads::next_session(c, &thread_id))
                .unwrap(),
            Some(SessionStart::Handoff {
                reason: HandoffReason::ProfileSwitch,
            })
        );

        // 2. P0 reports a rewind refusal notice before exiting -> must upgrade reversible
        //    `ProfileSwitch` to irreversible `Handoff { Rewind }`.
        let refusal = vec![Event::new(EventKind::Notice {
            level: NoticeLevel::Error,
            text: "pi couldn't rewind the session: unknown entry".to_owned(),
        })];
        database
            .write({
                let thread_id = thread_id.clone();
                let current = profiles.current();
                move |tx| record_events(tx, &thread_id, &refusal, false, &current, at(2_000))
            })
            .unwrap();
        assert_eq!(
            database
                .read(|c| threads::next_session(c, &thread_id))
                .unwrap(),
            Some(SessionStart::Handoff {
                reason: HandoffReason::Rewind,
            })
        );

        // 3. Switch profile back to `pi_a` before P0 exits -> `stay()` must NOT clear
        //    `next_session`, and P0 must still be scheduled for replacement.
        let switched_back = database
            .write({
                let thread_id = thread_id.clone();
                let current = profiles.current();
                move |tx| {
                    requests::set_options(
                        tx,
                        &thread_id,
                        ThreadOptions {
                            profile: Some("pi_a".to_owned()),
                            ..ThreadOptions::default()
                        },
                        None,
                        &current,
                        at(2_500),
                    )
                }
            })
            .unwrap();
        assert!(matches!(switched_back, Outcome::Result(_)));
        assert_eq!(
            database
                .read(|c| threads::next_session(c, &thread_id))
                .unwrap(),
            Some(SessionStart::Handoff {
                reason: HandoffReason::Rewind,
            })
        );
        let current = profiles.current();
        let agenda = database
            .read(|c| replacement::agenda(c, &thread_id, &current, at(1_000)))
            .unwrap();
        assert_eq!(agenda.replacement, Replacement::Now);

        // 4. A pending `SessionStart::Fresh` must NOT be overwritten by a rewind refusal.
        let fresh = database
            .write({
                let thread_id = thread_id.clone();
                let current = profiles.current();
                move |tx| requests::start_fresh_session(tx, &thread_id, None, &current, at(3_000))
            })
            .unwrap();
        assert!(matches!(fresh, Outcome::Result(_)));
        let acp_refusal = vec![Event::new(EventKind::Notice {
            level: NoticeLevel::Warning,
            text: "the agent doesn't offer a way to rewind to that point".to_owned(),
        })];
        database
            .write({
                let thread_id = thread_id.clone();
                let current = profiles.current();
                move |tx| record_events(tx, &thread_id, &acp_refusal, false, &current, at(3_500))
            })
            .unwrap();
        assert_eq!(
            database
                .read(|c| threads::next_session(c, &thread_id))
                .unwrap(),
            Some(SessionStart::Fresh)
        );

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn cancelled_or_refused_adapter_held_probe_is_not_resurrected_by_settle() {
        use stead_protocol::thread_log::{EntryBody, Item, ItemId, Origin};

        use crate::harnesses::replacement::{self, Replacement};
        use crate::mapper::MappedEntry;

        for (end, cancelled) in [
            (ProcessEnd::Replaced, true),
            (ProcessEnd::Exited, true),
            (ProcessEnd::HolderLost, true),
            (ProcessEnd::Incompatible, true),
            (ProcessEnd::Exited, false),
        ] {
            let fixture = Fixture::new();
            let probe_cmd = CommandId::new("cmd-probe-held");
            let probe_item = ItemId::new("item-probe-held");

            // Put Thread in waiting_for_reset with an armed schedule and an adapter-held probe
            // (`given = 1, bytes IS NULL`).
            fixture.write({
                let probe_cmd = probe_cmd.clone();
                let probe_item = probe_item.clone();
                move |tx, thread_id, _| {
                    usage_limit_resumes::set_scheduled(tx, thread_id, at(10_000), 0)?;
                    let mut mapping = harness_sessions::mapping(tx, thread_id)?;
                    let entry = MappedEntry {
                        turn_id: None,
                        body: EntryBody::Create {
                            item: Item {
                                id: probe_item.clone(),
                                turn_id: None,
                                scope: None,
                                session_index: 0,
                                anchor: None,
                                origin: Origin::Live,
                                rewound_by: None,
                                resolution: None,
                                kind: ItemKind::UserMessage {
                                    text: "Resume".to_owned(),
                                    attachments: Vec::new(),
                                    withdrawn: false,
                                    sender: None,
                                },
                            },
                        },
                    };
                    mapping.begin_scheduled_resume(probe_cmd.clone(), probe_item, entry);
                    harness_sessions::set_mapping(tx, thread_id, &mapping)?;
                    outbox::push(
                        tx,
                        thread_id,
                        &Command::prompt_text(probe_cmd.clone(), "Resume"),
                    )?;
                    outbox::give(tx, &[probe_cmd])
                }
            });

            if cancelled {
                // Cancel via `thread_fresh_session`: `take_back` fails because `given = 1`, so
                // `probe.cancelled = true` and `Command::Interrupt` is pushed to `outbox`.
                let fresh = fixture.write(|tx, thread_id, profiles| {
                    requests::start_fresh_session(tx, thread_id, None, profiles, at(2_000))
                });
                assert_eq!(
                    fresh,
                    Outcome::Result(ResponseBody::ThreadFreshSessionStarted)
                );
                // `is_between_turns` sees the adapter-held probe in `outbox::unsent` -> `Now`.
                let current = fixture.profiles.current();
                let agenda = fixture
                    .database
                    .read(|c| replacement::agenda(c, &fixture.thread_id, &current, at(1_000)))
                    .unwrap();
                assert_eq!(agenda.replacement, Replacement::Now);
            } else {
                // Simulate a refused probe whose outbox row is still held.
                fixture.record(vec![EventKind::UsageLimit {
                    limit: Some("five_hour".to_owned()),
                    resets_at: None,
                }]);
            }

            // Settle the ended process: the suppressed probe MUST be removed before
            // `outbox::settle`, dropping any orphaned `Command::Interrupt` as well.
            fixture.write(move |tx, thread_id, profiles| {
                let mut ref_syncs = Vec::new();
                settle(
                    tx,
                    thread_id,
                    None,
                    end,
                    None,
                    &CheckpointSnapshots::default(),
                    &mut ref_syncs,
                    profiles,
                    at(3_000),
                )
            });

            assert_eq!(
                fixture.queued(),
                [],
                "suppressed probe and interrupt must not survive settle for {end:?} (cancelled={cancelled})"
            );
            let unsent = fixture
                .database
                .read(|c| outbox::unsent(c, &fixture.thread_id))
                .unwrap();
            assert!(
                unsent.is_empty(),
                "outbox must be completely empty after settle: {unsent:?}"
            );
            let mapping = fixture
                .database
                .read(|c| harness_sessions::mapping(c, &fixture.thread_id))
                .unwrap();
            assert!(!mapping.has_scheduled_resume());
            let (_, items) = fixture
                .database
                .read(|c| thread_log::snapshot(c, &fixture.thread_id))
                .unwrap()
                .unwrap();
            assert!(
                items
                    .as_slice()
                    .iter()
                    .all(|item| !matches!(item.kind, ItemKind::UserMessage { .. })),
                "suppressed probe must never write a UserMessage into the log"
            );
            if cancelled && end == ProcessEnd::Replaced {
                let session = fixture
                    .database
                    .read(|c| harness_sessions::current(c, &fixture.thread_id))
                    .unwrap();
                assert_eq!(session.index, 1, "Fresh session should be active now");
            }
            if !cancelled {
                // Refused probe settled through `settle_refused_probe` and armed retry 1.
                let resume = fixture
                    .database
                    .read(|c| usage_limit_resumes::get(c, &fixture.thread_id))
                    .unwrap();
                assert!(matches!(
                    resume,
                    Some(stead_protocol::thread::UsageLimitResume::Scheduled { retry: 1, .. })
                ));
            }
        }
    }

    #[test]
    fn scoped_usage_limit_preserves_thread_reset_schedule_and_answering_request_omits_probe_turn_id()
     {
        use stead_protocol::thread::UsageLimitResume;
        use stead_protocol::thread_log::{EntryBody, Item, ItemId, Origin};

        use crate::mapper::MappedEntry;

        let fixture = Fixture::new();
        let reset_at = at(100_000);
        fixture.record(vec![
            turn_started(),
            EventKind::UsageLimit {
                limit: Some("five_hour".to_owned()),
                resets_at: Some(stead_harness::Timestamp::from_unix_millis(
                    reset_at.unix_millis(),
                )),
            },
            turn_finished(),
        ]);
        fixture.write(move |tx, thread_id, _| {
            usage_limit_resumes::set_scheduled(tx, thread_id, reset_at, 0)
        });

        // A scoped UsageLimit from a background Subagent must NOT wipe `usage_limit_resumes` or
        // overwrite `threads.resets_at`.
        let mut scoped_limit = Event::new(EventKind::UsageLimit {
            limit: Some("subagent".to_owned()),
            resets_at: None,
        });
        scoped_limit.scope = Some(SubagentScope::new("bg-sub"));
        fixture.write(move |tx, thread_id, profiles| {
            record_events(tx, thread_id, &[scoped_limit], false, profiles, at(2_100))
        });
        let schedule = fixture
            .database
            .read(|c| usage_limit_resumes::get(c, &fixture.thread_id))
            .unwrap();
        assert_eq!(
            schedule,
            Some(UsageLimitResume::Scheduled {
                resume_at: reset_at,
                retry: 0
            })
        );
        assert_eq!(
            fixture.record_in_index()["resets_at"],
            "1970-01-01T00:01:40.000Z"
        );

        let mut scoped_question = Event::new(question("bg-q", true));
        scoped_question.scope = Some(SubagentScope::new("bg-sub"));
        fixture.write(move |tx, thread_id, profiles| {
            record_events(
                tx,
                thread_id,
                &[scoped_question],
                false,
                profiles,
                at(2_150),
            )
        });

        // Arm an uncommitted probe Turn, then answer the background Subagent's question: the
        // `Patch::Resolve` entry must carry `turn_id: None`, never the uncommitted probe's id.
        fixture.write(|tx, thread_id, _| {
            let mut mapping = harness_sessions::mapping(tx, thread_id)?;
            let entry = MappedEntry {
                turn_id: None,
                body: EntryBody::Create {
                    item: Item {
                        id: ItemId::new("probe-item"),
                        turn_id: None,
                        scope: None,
                        session_index: 0,
                        anchor: None,
                        origin: Origin::Live,
                        rewound_by: None,
                        resolution: None,
                        kind: ItemKind::UserMessage {
                            text: "Resume".to_owned(),
                            attachments: Vec::new(),
                            withdrawn: false,
                            sender: None,
                        },
                    },
                },
            };
            mapping.begin_scheduled_resume(
                CommandId::new("probe-cmd"),
                ItemId::new("probe-item"),
                entry,
            );
            harness_sessions::set_mapping(tx, thread_id, &mapping)
        });
        fixture.record(vec![turn_started()]);
        let answer_outcome = fixture.answer("bg-q", picks(&["a", "b"], None));
        assert_eq!(
            answer_outcome,
            Outcome::Result(ResponseBody::QuestionAnswered)
        );
        let log_entries = fixture
            .database
            .read(|c| thread_log::entries_after(c, &fixture.thread_id, 0, 100))
            .unwrap();
        let resolve_entry = log_entries
            .iter()
            .find(|e| {
                matches!(
                    &e.body,
                    EntryBody::Patch {
                        patch: stead_protocol::thread_log::Patch::Resolve { .. },
                        ..
                    }
                )
            })
            .expect("Patch::Resolve entry");
        assert_eq!(
            resolve_entry.turn_id, None,
            "answering a background Subagent request during an uncommitted probe must not stamp phantom probe turn_id"
        );
    }

    #[test]
    fn background_work_with_adapter_held_probe_preserves_turn_and_enforces_guards() {
        use stead_harness::WithdrawalOutcome;
        use stead_protocol::request::FollowUp;
        use stead_protocol::thread::{QueuedMessage, ThreadOptions, ThreadQueue};
        use stead_protocol::thread_log::{EntryBody, Item, ItemId, Origin};

        use crate::database::thread_queue;
        use crate::mapper::MappedEntry;

        let setup_bg_with_held_probe = |supports_steer: bool, with_alt_profile: bool| {
            let fixture = if with_alt_profile {
                Fixture::with_settings(
                    "[profiles.alt]\nharness = \"claude\"\nhome = \"/tmp/stead-alt-profile\"\n",
                )
            } else {
                Fixture::new()
            };
            let mut caps = Capabilities::empty();
            caps.insert(Capability::WithdrawSteer);
            if supports_steer {
                caps.insert(Capability::Steer);
            }
            let holder_id = HolderId::new("01JFQ0000000000000000000BG").unwrap();
            let paths = HolderPaths::from_dirs(&fixture.dir, &fixture.dir, &holder_id);
            let probe_cmd = CommandId::new("cmd-probe-bg");
            let probe_item = ItemId::new("item-probe-bg");
            fixture.write({
                let probe_cmd = probe_cmd.clone();
                let probe_item = probe_item.clone();
                move |tx, thread_id, profiles| {
                    let holder = Holder {
                        id: holder_id.clone(),
                        kind: HolderKind::Pipe,
                        owner: HolderOwner::Thread(thread_id.clone()),
                        paths,
                        pid: None,
                        protocol_version: None,
                        state: HolderState::Running,
                        cursor: 0,
                    };
                    holders::insert(tx, &holder)?;
                    let session_id = NativeSessionId::new("sess-bg");
                    let adapter =
                        HarnessAdapter::Claude(Box::new(ClaudeAdapter::new(session_id.clone())));
                    let thread = threads::get(tx, thread_id)?.unwrap();
                    let claude = profiles.find("claude").unwrap();
                    let process = SessionProcess {
                        holder_id,
                        adapter_state: adapter.save_state().unwrap(),
                        runs_with: Some(crate::harnesses::replacement::RunsWith::of(
                            &thread, &claude,
                        )),
                        stale: false,
                        replace_now: false,
                    };
                    let key = profiles.continuation_key(&claude);
                    harness_sessions::start_process(
                        tx,
                        thread_id,
                        Some(&session_id),
                        &key,
                        &process,
                    )?;
                    harness_sessions::report(
                        tx,
                        thread_id,
                        &SessionUpdate {
                            native_session_id: session_id,
                            harness_version: None,
                            capabilities: caps,
                        },
                    )?;
                    usage_limit_resumes::set_scheduled(tx, thread_id, at(10_000), 0)?;
                    let mut mapping = harness_sessions::mapping(tx, thread_id)?;
                    let entry = MappedEntry {
                        turn_id: None,
                        body: EntryBody::Create {
                            item: Item {
                                id: probe_item.clone(),
                                turn_id: None,
                                scope: None,
                                session_index: 0,
                                anchor: None,
                                origin: Origin::Live,
                                rewound_by: None,
                                resolution: None,
                                kind: ItemKind::UserMessage {
                                    text: "Resume".to_owned(),
                                    attachments: Vec::new(),
                                    withdrawn: false,
                                    sender: None,
                                },
                            },
                        },
                    };
                    mapping.begin_scheduled_resume(probe_cmd.clone(), probe_item, entry);
                    harness_sessions::set_mapping(tx, thread_id, &mapping)?;
                    outbox::push(
                        tx,
                        thread_id,
                        &Command::prompt_text(probe_cmd.clone(), "Resume"),
                    )?;
                    outbox::give(tx, &[probe_cmd])
                }
            });
            // Visible BackgroundWork Turn starts while the probe is held by the adapter.
            fixture.record(vec![EventKind::TurnStarted {
                cause: TurnCause::BackgroundWork { finished: vec![] },
            }]);
            (fixture, probe_cmd)
        };

        // 1. Non-interrupting `thread_send(Queue)`, `thread_send(Steer)`, and profile switch
        //    `thread_set_options` must NOT push `Command::Interrupt` while `BackgroundWork` runs;
        //    instead they withdraw the held probe and defer `Interrupt` until the probe opens a
        //    Turn of its own.
        for kind in ["queue", "steer", "profile_switch"] {
            let (fixture, probe_cmd) = setup_bg_with_held_probe(true, kind == "profile_switch");
            let outcome = match kind {
                "queue" => fixture.write(|tx, tid, profiles| {
                    requests::send(
                        tx,
                        tid,
                        "Next task".to_owned(),
                        &[],
                        Some(FollowUp::Queue),
                        profiles,
                        at(2_100),
                    )
                }),
                "steer" => fixture.write(|tx, tid, profiles| {
                    requests::send(
                        tx,
                        tid,
                        "Steer text".to_owned(),
                        &[],
                        Some(FollowUp::Steer),
                        profiles,
                        at(2_100),
                    )
                }),
                "profile_switch" => fixture.write(|tx, tid, profiles| {
                    requests::set_options(
                        tx,
                        tid,
                        ThreadOptions {
                            profile: Some("alt".to_owned()),
                            ..ThreadOptions::default()
                        },
                        None,
                        profiles,
                        at(2_100),
                    )
                }),
                _ => unreachable!(),
            };
            assert!(
                matches!(outcome, Outcome::Result(_)),
                "{kind} should succeed: {outcome:?}"
            );
            let queued = fixture.queued();
            assert!(
                queued.iter().all(|c| !matches!(c, CommandBody::Interrupt)),
                "{kind} must NOT interrupt running BackgroundWork Turn: {queued:?}"
            );
            assert!(
                queued.contains(&CommandBody::WithdrawSteer {
                    steer: probe_cmd.clone(),
                }),
                "{kind} should ask adapter to withdraw held probe: {queued:?}"
            );
            // BackgroundWork finishes cleanly as Completed (never Failed).
            fixture.record(vec![turn_finished()]);
            let entries = fixture
                .database
                .read(|c| thread_log::entries_after(c, &fixture.thread_id, 0, 100))
                .unwrap();
            assert!(entries.iter().any(|e| matches!(
                &e.body,
                EntryBody::Create { item }
                    if matches!(item.kind, ItemKind::TurnFinished { outcome: TurnOutcome::Completed })
            )));

            // If the cancelled probe wasn't withdrawn and later opens its own Turn, ingest pushes
            // `Command::Interrupt` then.
            fixture.record(vec![turn_started()]);
            let after_probe_start = fixture.queued();
            assert_eq!(
                after_probe_start
                    .iter()
                    .filter(|c| matches!(c, CommandBody::Interrupt))
                    .count(),
                1,
                "{kind}: cancelled probe opening TurnStarted should push one deferred Interrupt: {after_probe_start:?}"
            );
        }

        // Same-batch TurnStarted + TurnFinished for a deferred cancelled probe must NOT leave a
        // stale `Command::Interrupt` in outbox.
        {
            let (fixture, _) = setup_bg_with_held_probe(true, false);
            fixture.write(|tx, tid, profiles| {
                requests::send(
                    tx,
                    tid,
                    "After batch".to_owned(),
                    &[],
                    Some(FollowUp::Queue),
                    profiles,
                    at(2_100),
                )
            });
            fixture.record(vec![turn_finished()]);
            fixture.record(vec![turn_started(), turn_finished()]);
            let queued = fixture.queued();
            assert!(
                queued.iter().all(|c| !matches!(c, CommandBody::Interrupt)),
                "same-batch cancelled probe TurnStarted+TurnFinished must not leak Interrupt: {queued:?}"
            );
        }

        // 2. `thread_stop` while BackgroundWork runs + adapter-held probe sends `WithdrawSteer`
        //    and EXACTLY ONE `Command::Interrupt` (with `user_interrupted` set -> Interrupted(User)).
        {
            let (fixture, probe_cmd) = setup_bg_with_held_probe(true, false);
            let stop_outcome =
                fixture.write(|tx, tid, profiles| requests::stop(tx, tid, profiles, at(2_100)));
            assert_eq!(
                stop_outcome,
                Outcome::Result(ResponseBody::ThreadStopRequested)
            );
            let queued = fixture.queued();
            assert_eq!(
                queued
                    .iter()
                    .filter(|c| matches!(c, CommandBody::Interrupt))
                    .count(),
                1,
                "thread_stop must push exactly one Interrupt (no double interrupt): {queued:?}"
            );
            assert!(queued.contains(&CommandBody::WithdrawSteer { steer: probe_cmd }));
            fixture.record(vec![EventKind::TurnFinished {
                outcome: HarnessOutcome::Interrupted,
            }]);
            let entries = fixture
                .database
                .read(|c| thread_log::entries_after(c, &fixture.thread_id, 0, 100))
                .unwrap();
            assert!(entries.iter().any(|e| matches!(
                &e.body,
                EntryBody::Create { item }
                    if matches!(
                        item.kind,
                        ItemKind::TurnFinished {
                            outcome: TurnOutcome::Interrupted {
                                reason: InterruptReason::User
                            }
                        }
                    )
            )));
        }

        // 3. Once the probe is ALREADY cancelled (`!probe.in_turn`, BackgroundWork still running),
        //    both `thread_interrupt_and_send` and `thread_queue_send_now` MUST still interrupt the
        //    visible BackgroundWork Turn (with `user_interrupted`) and place the message at front.
        {
            let (fixture, _) = setup_bg_with_held_probe(true, false);
            fixture.write(|tx, tid, _| usage_limits::cancel(tx, tid, false, at(2_100)));
            assert!(
                fixture
                    .queued()
                    .iter()
                    .all(|c| !matches!(c, CommandBody::Interrupt))
            );
            let res = fixture.write(|tx, tid, profiles| {
                requests::interrupt_and_send(tx, tid, "Urgent".to_owned(), &[], profiles, at(2_200))
            });
            assert!(matches!(
                res,
                Outcome::Result(ResponseBody::ThreadSent { queued: true, .. })
            ));
            assert_eq!(
                fixture
                    .queued()
                    .iter()
                    .filter(|c| matches!(c, CommandBody::Interrupt))
                    .count(),
                1,
                "interrupt_and_send must interrupt running BackgroundWork even when probe was already cancelled"
            );
            fixture.record(vec![EventKind::TurnFinished {
                outcome: HarnessOutcome::Interrupted,
            }]);
            let entries = fixture
                .database
                .read(|c| thread_log::entries_after(c, &fixture.thread_id, 0, 100))
                .unwrap();
            assert!(entries.iter().any(|e| matches!(
                &e.body,
                EntryBody::Create { item }
                    if matches!(
                        item.kind,
                        ItemKind::TurnFinished {
                            outcome: TurnOutcome::Interrupted {
                                reason: InterruptReason::User
                            }
                        }
                    )
            )));
        }
        {
            let (fixture, _) = setup_bg_with_held_probe(true, false);
            let qid = ItemId::new("queued-1");
            fixture.write({
                let qid = qid.clone();
                move |tx, tid, _| {
                    usage_limits::cancel(tx, tid, false, at(2_100))?;
                    thread_queue::set(
                        tx,
                        tid,
                        &ThreadQueue {
                            held: false,
                            messages: vec![
                                QueuedMessage {
                                    id: ItemId::new("queued-0"),
                                    text: "First".to_owned(),
                                    attachments: Vec::new(),
                                },
                                QueuedMessage {
                                    id: qid,
                                    text: "Send now".to_owned(),
                                    attachments: Vec::new(),
                                },
                            ],
                        },
                    )
                }
            });
            let res = fixture.write({
                let qid = qid.clone();
                move |tx, tid, profiles| {
                    requests::queue::send_now(tx, tid, &qid, profiles, at(2_200))
                }
            });
            assert!(matches!(
                res,
                Outcome::Result(ResponseBody::ThreadSent {
                    ref item_id,
                    queued: true,
                }) if *item_id == qid
            ));
            assert_eq!(
                fixture
                    .queued()
                    .iter()
                    .filter(|c| matches!(c, CommandBody::Interrupt))
                    .count(),
                1,
                "queue::send_now must interrupt running BackgroundWork even when probe was already cancelled"
            );
            let queue = fixture
                .database
                .read(|c| thread_queue::get(c, &fixture.thread_id))
                .unwrap();
            assert_eq!(queue.messages[0].id, qid);
        }

        // 4. Blocking question on running BackgroundWork Turn alongside adapter-held probe:
        //    - Steering-capable session (`Replacement::NotNeeded`): `send(Steer)` and `send_now`
        //      refuse `QuestionPending` BEFORE mutating/cancelling probe; `send(Queue)` queues
        //      without interrupting BackgroundWork.
        //    - Non-steering session: `send_now` interrupts BackgroundWork (ending its question).
        {
            let (fixture, probe_cmd) = setup_bg_with_held_probe(true, false);
            fixture.record(vec![question("bg-q", true)]);
            let qid = ItemId::new("q-send-now");
            fixture.write({
                let qid = qid.clone();
                move |tx, tid, _| {
                    thread_queue::set(
                        tx,
                        tid,
                        &ThreadQueue {
                            held: false,
                            messages: vec![QueuedMessage {
                                id: qid,
                                text: "Blocked by bg question".to_owned(),
                                attachments: Vec::new(),
                            }],
                        },
                    )
                }
            });
            let steer_res = fixture.write(|tx, tid, profiles| {
                requests::send(
                    tx,
                    tid,
                    "Steer".to_owned(),
                    &[],
                    Some(FollowUp::Steer),
                    profiles,
                    at(2_200),
                )
            });
            assert!(
                matches!(steer_res, Outcome::Error(ref e) if e.code == ErrorCode::QuestionPending),
                "send(Steer) on steering-capable BackgroundWork with blocking question must refuse QuestionPending: {steer_res:?}"
            );
            let send_now_res = fixture.write({
                let qid = qid.clone();
                move |tx, tid, profiles| {
                    requests::queue::send_now(tx, tid, &qid, profiles, at(2_250))
                }
            });
            assert!(
                matches!(send_now_res, Outcome::Error(ref e) if e.code == ErrorCode::QuestionPending),
                "send_now on steering-capable BackgroundWork with blocking question must refuse QuestionPending: {send_now_res:?}"
            );
            // Probe is still uncancelled and no WithdrawSteer/Interrupt was sent!
            let mapping = fixture
                .database
                .read(|c| harness_sessions::mapping(c, &fixture.thread_id))
                .unwrap();
            assert!(mapping.has_uncancelled_scheduled_resume());
            assert!(fixture.queued().is_empty());

            // Explicit `FollowUp::Queue` still succeeds and withdraws the probe without interrupting.
            let queue_res = fixture.write(|tx, tid, profiles| {
                requests::send(
                    tx,
                    tid,
                    "Queued behind question".to_owned(),
                    &[],
                    Some(FollowUp::Queue),
                    profiles,
                    at(2_300),
                )
            });
            assert!(matches!(
                queue_res,
                Outcome::Result(ResponseBody::ThreadSent { queued: true, .. })
            ));
            let queued = fixture.queued();
            assert!(queued.iter().all(|c| !matches!(c, CommandBody::Interrupt)));
            assert!(queued.contains(&CommandBody::WithdrawSteer {
                steer: probe_cmd.clone(),
            }));
            // Withdrawal clears the probe cleanly while BackgroundWork stays alive.
            fixture.record(vec![EventKind::SteerWithdrawalFinished {
                steer: probe_cmd,
                outcome: WithdrawalOutcome::Withdrawn,
            }]);
            let mapping = fixture
                .database
                .read(|c| harness_sessions::mapping(c, &fixture.thread_id))
                .unwrap();
            assert!(!mapping.has_scheduled_resume());
            assert!(mapping.is_working_visible());
        }
        {
            let (fixture, _) = setup_bg_with_held_probe(false, false);
            fixture.record(vec![question("bg-q-nonsteer", true)]);
            let qid = ItemId::new("q-nonsteer");
            fixture.write({
                let qid = qid.clone();
                move |tx, tid, _| {
                    thread_queue::set(
                        tx,
                        tid,
                        &ThreadQueue {
                            held: false,
                            messages: vec![QueuedMessage {
                                id: qid,
                                text: "Interrupt non-steer".to_owned(),
                                attachments: Vec::new(),
                            }],
                        },
                    )
                }
            });
            let res = fixture.write({
                let qid = qid.clone();
                move |tx, tid, profiles| {
                    requests::queue::send_now(tx, tid, &qid, profiles, at(2_200))
                }
            });
            assert!(matches!(
                res,
                Outcome::Result(ResponseBody::ThreadSent {
                    ref item_id,
                    queued: true,
                }) if *item_id == qid
            ));
            assert_eq!(
                fixture
                    .queued()
                    .iter()
                    .filter(|c| matches!(c, CommandBody::Interrupt))
                    .count(),
                1
            );
        }
    }

    #[test]
    fn unscoped_background_work_usage_limit_updates_resets_at_with_probe_present() {
        use stead_harness::WithdrawalOutcome;
        use stead_protocol::thread::UsageLimitResume;
        use stead_protocol::thread_log::{EntryBody, Item, ItemId, Origin};

        use crate::mapper::MappedEntry;

        let arm_probe = |fixture: &Fixture, old_reset: Timestamp, cancelled: bool| {
            let probe_cmd = CommandId::new("cmd-probe-r3");
            fixture.write({
                let probe_cmd = probe_cmd.clone();
                move |tx, tid, _| {
                    threads::set_resets_at(tx, tid, Some(old_reset))?;
                    usage_limit_resumes::set_scheduled(tx, tid, old_reset, 0)?;
                    let mut mapping = harness_sessions::mapping(tx, tid)?;
                    let entry = MappedEntry {
                        turn_id: None,
                        body: EntryBody::Create {
                            item: Item {
                                id: ItemId::new("item-probe-r3"),
                                turn_id: None,
                                scope: None,
                                session_index: 0,
                                anchor: None,
                                origin: Origin::Live,
                                rewound_by: None,
                                resolution: None,
                                kind: ItemKind::UserMessage {
                                    text: "Resume".to_owned(),
                                    attachments: Vec::new(),
                                    withdrawn: false,
                                    sender: None,
                                },
                            },
                        },
                    };
                    mapping.begin_scheduled_resume(
                        probe_cmd.clone(),
                        ItemId::new("item-probe-r3"),
                        entry,
                    );
                    if cancelled {
                        mapping.cancel_scheduled_resume();
                        mapping.clear_usage_limit();
                        threads::set_resets_at(tx, tid, None)?;
                        usage_limit_resumes::clear(tx, tid)?;
                    }
                    harness_sessions::set_mapping(tx, tid, &mapping)
                }
            });
            probe_cmd
        };

        // Part A: Cancelled probe in `scheduled_resume` while unscoped `BackgroundWork` Turn hits
        // `UsageLimit` with `T_new`: must persist `T_new` so `thread_resume_at_reset` succeeds.
        {
            let fixture = Fixture::new();
            let probe_cmd = arm_probe(&fixture, at(50_000), true);
            let t_new = at(200_000);
            fixture.record(vec![
                EventKind::TurnStarted {
                    cause: TurnCause::BackgroundWork { finished: vec![] },
                },
                EventKind::UsageLimit {
                    limit: Some("five_hour".to_owned()),
                    resets_at: Some(stead_harness::Timestamp::from_unix_millis(
                        t_new.unix_millis(),
                    )),
                },
                EventKind::TurnFinished {
                    outcome: HarnessOutcome::Failed {
                        error: "limit".to_owned(),
                    },
                },
            ]);
            let meta = fixture
                .database
                .read(|c| threads::metadata(c, &fixture.thread_id))
                .unwrap()
                .unwrap();
            assert_eq!(meta.resets_at, Some(t_new));
            assert_eq!(meta.usage_limit_resume, None);
            assert_eq!(fixture.record_in_index()["state"], "waiting_for_reset");
            assert_eq!(fixture.record_in_index()["resets_at"], t_new.to_string());

            let scheduled = fixture.write(|tx, tid, profiles| {
                usage_limits::resume_at_reset(tx, tid, profiles, at(3_000))
            });
            assert_eq!(
                scheduled,
                Outcome::Result(ResponseBody::ThreadResumeScheduled { resume_at: t_new })
            );

            // Unwinding the old cancelled probe afterwards must preserve `resets_at = T_new`.
            fixture.record(vec![EventKind::SteerWithdrawalFinished {
                steer: probe_cmd,
                outcome: WithdrawalOutcome::Withdrawn,
            }]);
            let meta_after = fixture
                .database
                .read(|c| threads::metadata(c, &fixture.thread_id))
                .unwrap()
                .unwrap();
            assert_eq!(meta_after.resets_at, Some(t_new));
        }

        // Part B: Uncancelled probe in `scheduled_resume` while unscoped `BackgroundWork` Turn hits
        // `UsageLimit` with `T_new`: updates `threads.resets_at` to `T_new` while preserving the
        // existing `usage_limit_resumes` schedule for the armed probe.
        {
            let fixture = Fixture::new();
            let t_old = at(50_000);
            let t_new = at(250_000);
            let _probe_cmd = arm_probe(&fixture, t_old, false);
            fixture.record(vec![
                EventKind::TurnStarted {
                    cause: TurnCause::BackgroundWork { finished: vec![] },
                },
                EventKind::UsageLimit {
                    limit: Some("five_hour".to_owned()),
                    resets_at: Some(stead_harness::Timestamp::from_unix_millis(
                        t_new.unix_millis(),
                    )),
                },
                EventKind::TurnFinished {
                    outcome: HarnessOutcome::Failed {
                        error: "limit".to_owned(),
                    },
                },
            ]);
            let meta = fixture
                .database
                .read(|c| threads::metadata(c, &fixture.thread_id))
                .unwrap()
                .unwrap();
            assert_eq!(meta.resets_at, Some(t_new));
            assert_eq!(
                meta.usage_limit_resume,
                Some(UsageLimitResume::Scheduled {
                    resume_at: t_old,
                    retry: 0
                })
            );
        }
    }

    #[test]
    fn stop_during_unwinding_probe_forgets_interrupted_turn_and_holds_stead_messages() {
        use stead_protocol::thread_log::{
            EntryBody, Item, ItemId, Origin, SteadReason, SteadReasonKind,
        };

        use crate::database::stead_messages as db_stead_messages;
        use crate::database::thread_queue;
        use crate::mapper::MappedEntry;
        use crate::threads::stead_messages::{self, SteadMessage};

        let fixture = Fixture::new();
        fixture.write(|tx, tid, profiles| {
            let mut mapping = harness_sessions::mapping(tx, tid)?;
            let entry = MappedEntry {
                turn_id: None,
                body: EntryBody::Create {
                    item: Item {
                        id: ItemId::new("item-probe-stop"),
                        turn_id: None,
                        scope: None,
                        session_index: 0,
                        anchor: None,
                        origin: Origin::Live,
                        rewound_by: None,
                        resolution: None,
                        kind: ItemKind::UserMessage {
                            text: "Resume".to_owned(),
                            attachments: Vec::new(),
                            withdrawn: false,
                            sender: None,
                        },
                    },
                },
            };
            mapping.begin_scheduled_resume(
                CommandId::new("cmd-probe-stop"),
                ItemId::new("item-probe-stop"),
                entry,
            );
            mapping.cancel_scheduled_resume();
            mapping.clear_usage_limit();
            harness_sessions::set_mapping(tx, tid, &mapping)?;
            stead_messages::queue(
                tx,
                tid,
                SteadMessage {
                    text: "Continue interrupted turn".to_owned(),
                    reasons: vec![SteadReason {
                        kind: SteadReasonKind::InterruptedTurn,
                        threads: Vec::new(),
                    }],
                },
                profiles,
                at(2_000),
            )
        });

        let stop1 = fixture.write(|tx, tid, profiles| requests::stop(tx, tid, profiles, at(2_100)));
        assert_eq!(stop1, Outcome::Result(ResponseBody::ThreadStopRequested));
        let queue = fixture
            .database
            .read(|c| thread_queue::get(c, &fixture.thread_id))
            .unwrap();
        assert!(queue.held);
        let waiting = fixture
            .database
            .read(|c| db_stead_messages::waiting(c, &fixture.thread_id))
            .unwrap();
        assert!(
            waiting.is_empty(),
            "stop during unwinding probe must forget InterruptedTurn Stead message: {waiting:?}"
        );

        let stop2 = fixture.write(|tx, tid, profiles| requests::stop(tx, tid, profiles, at(2_200)));
        assert!(matches!(
            stop2,
            Outcome::Error(err) if err.code == ErrorCode::ThreadNotWorking
        ));
    }

    #[test]
    fn refused_probe_settling_during_background_work_preserves_completed_turn_outcome() {
        use std::sync::{Arc, Mutex};

        use stead_harness::{ContentBlock, WithdrawalOutcome};
        use stead_protocol::thread::UsageLimitResume;
        use stead_protocol::thread_log::{EntryBody, Item, ItemId, Origin};

        use crate::mapper::MappedEntry;

        for (label, settle_event) in [
            (
                "UserMessage",
                EventKind::UserMessage {
                    command_id: Some(CommandId::new("cmd-probe-bg")),
                    content: vec![ContentBlock::text("Resume")],
                },
            ),
            (
                "SteerWithdrawalFinished",
                EventKind::SteerWithdrawalFinished {
                    steer: CommandId::new("cmd-probe-bg"),
                    outcome: WithdrawalOutcome::Withdrawn,
                },
            ),
            (
                "MessageRefused",
                EventKind::MessageRefused {
                    command: Command::prompt_text(CommandId::new("cmd-probe-bg"), "Resume"),
                },
            ),
        ] {
            let dir = std::env::temp_dir().join(format!(
                "stead-ingest-refused-bg-{}",
                random::uuid().unwrap()
            ));
            fs::create_dir_all(&dir).unwrap();
            let notifications: Arc<Mutex<Vec<NotificationFact>>> = Arc::new(Mutex::new(Vec::new()));
            let notif_cb = Arc::clone(&notifications);
            let database = Database::open(
                &dir.join("steady.db"),
                &dir.join("progress"),
                MIGRATIONS,
                at(0),
                move |changes| {
                    notif_cb
                        .lock()
                        .unwrap()
                        .extend(changes.notification_facts.iter().cloned());
                },
            )
            .unwrap();
            let files = Arc::new(SettingsFiles::new(
                dir.join("steady.toml"),
                dir.join("secrets.json"),
                registry(),
            ));
            let watcher = Watcher::start(Arc::clone(&files), |_| ()).unwrap();
            let profiles = ProfileSource {
                settings: watcher.settings().clone(),
                files,
                variables: Arc::new(|name| (name == "HOME").then(|| "/home/dev".into())),
            };
            let current = profiles.current();
            let Outcome::Result(ResponseBody::ThreadCreated { thread }) = database
                .write(move |tx| {
                    requests::create(
                        tx,
                        requests::NewThread {
                            cwd: "/".to_owned(),
                            ..requests::NewThread::default()
                        },
                        None,
                        &current,
                        at(1_000),
                    )
                })
                .unwrap()
            else {
                panic!("{label}: thread not created");
            };
            let thread_id = thread.id;
            let t_reset = at(10_000);
            database
                .write({
                    let thread_id = thread_id.clone();
                    move |tx| {
                        threads::set_recoveries(tx, &thread_id, 2)?;
                        threads::set_resets_at(tx, &thread_id, Some(t_reset))?;
                        usage_limit_resumes::set_scheduled(tx, &thread_id, t_reset, 0)?;
                        let mut mapping = harness_sessions::mapping(tx, &thread_id)?;
                        let entry = MappedEntry {
                            turn_id: None,
                            body: EntryBody::Create {
                                item: Item {
                                    id: ItemId::new("item-probe-bg"),
                                    turn_id: None,
                                    scope: None,
                                    session_index: 0,
                                    anchor: None,
                                    origin: Origin::Live,
                                    rewound_by: None,
                                    resolution: None,
                                    kind: ItemKind::UserMessage {
                                        text: "Resume".to_owned(),
                                        attachments: Vec::new(),
                                        withdrawn: false,
                                        sender: None,
                                    },
                                },
                            },
                        };
                        mapping.begin_scheduled_resume(
                            CommandId::new("cmd-probe-bg"),
                            ItemId::new("item-probe-bg"),
                            entry,
                        );
                        harness_sessions::set_mapping(tx, &thread_id, &mapping)
                    }
                })
                .unwrap();

            let events: Vec<Event> = vec![
                Event::new(EventKind::UsageLimit {
                    limit: Some("five_hour".to_owned()),
                    resets_at: None,
                }),
                Event::new(EventKind::TurnStarted {
                    cause: TurnCause::BackgroundWork { finished: vec![] },
                }),
                Event::new(settle_event),
                Event::new(EventKind::TurnFinished {
                    outcome: HarnessOutcome::Completed,
                }),
            ];
            let current = profiles.current();
            database
                .write({
                    let thread_id = thread_id.clone();
                    move |tx| record_events(tx, &thread_id, &events, false, &current, at(20_000))
                })
                .unwrap();

            let log_entries = database
                .read({
                    let thread_id = thread_id.clone();
                    move |c| thread_log::entries_after(c, &thread_id, 0, 100)
                })
                .unwrap();
            let outcomes: Vec<TurnOutcome> = log_entries
                .iter()
                .filter_map(|e| match &e.body {
                    EntryBody::Create { item } => match &item.kind {
                        ItemKind::TurnFinished { outcome } => Some(*outcome),
                        _ => None,
                    },
                    _ => None,
                })
                .collect();
            assert_eq!(
                outcomes,
                vec![TurnOutcome::Completed],
                "{label}: BackgroundWork Turn must persist Completed"
            );

            let recoveries = database
                .read({
                    let thread_id = thread_id.clone();
                    move |c| threads::recoveries(c, &thread_id)
                })
                .unwrap();
            assert_eq!(
                recoveries, 0,
                "{label}: completed BackgroundWork Turn must reset recoveries to 0"
            );

            let emitted = notifications.lock().unwrap().clone();
            assert!(
                !emitted
                    .iter()
                    .any(|f| matches!(f, NotificationFact::ThreadFailed { .. })),
                "{label}: must not emit spurious ThreadFailed: {emitted:?}"
            );

            let meta = database
                .read({
                    let thread_id = thread_id.clone();
                    move |c| threads::metadata(c, &thread_id)
                })
                .unwrap()
                .unwrap();
            assert_eq!(
                meta.resets_at,
                Some(t_reset),
                "{label}: resets_at must be preserved"
            );
            assert!(
                matches!(
                    meta.usage_limit_resume,
                    Some(UsageLimitResume::Scheduled { retry: 1, .. })
                ),
                "{label}: probe refusal must schedule retry 1, got {:?}",
                meta.usage_limit_resume
            );

            let (_, records) = database.read(environment_index::snapshot).unwrap();
            let record = records.get(THREAD_RECORD_KIND, thread_id.as_str()).unwrap();
            assert_eq!(
                record["state"], "waiting_for_reset",
                "{label}: Thread must return to waiting_for_reset"
            );

            drop(watcher);
            let _ = fs::remove_dir_all(&dir);
        }
    }

    #[test]
    fn head_seq_updates_on_idle_notice_single_batch_background_turn_and_fork_translation() {
        let fixture = Fixture::new();
        let read_head_seq = |fixture: &Fixture| -> u64 {
            let tid = fixture.thread_id.clone();
            let rec = fixture
                .database
                .read(move |c| environment_index::get(c, THREAD_RECORD_KIND, tid.as_str()))
                .unwrap()
                .expect("thread index record");
            rec["head_seq"].as_u64().expect("head_seq")
        };
        let log_last_seq = |fixture: &Fixture| -> u64 {
            let tid = fixture.thread_id.clone();
            fixture
                .database
                .read(move |c| thread_log::last_seq(c, &tid))
                .unwrap()
                .unwrap_or(0)
        };

        // 1. Unscoped Notice while Idle must advance head_seq.
        fixture.record(vec![EventKind::Notice {
            level: NoticeLevel::Info,
            text: "idle notice".to_owned(),
        }]);
        let after_notice = log_last_seq(&fixture);
        assert!(after_notice > 0);
        assert_eq!(read_head_seq(&fixture), after_notice);

        // 2. Single-batch BackgroundWork Turn (Idle -> Working -> Idle) must advance head_seq.
        fixture.record(vec![
            EventKind::TurnStarted {
                cause: TurnCause::BackgroundWork { finished: vec![] },
            },
            EventKind::TurnFinished {
                outcome: HarnessOutcome::Completed,
            },
        ]);
        let after_bg_turn = log_last_seq(&fixture);
        assert!(after_bg_turn > after_notice);
        assert_eq!(read_head_seq(&fixture), after_bg_turn);

        // 3. `apply` with only a fork anchor translation appending Patch::SetAnchor must advance head_seq.
        let holder_id = HolderId::new(random::ulid(at(3_000)).unwrap().to_string()).unwrap();
        let session_id = NativeSessionId::new("new-session");
        let adapter_state =
            HarnessAdapter::Claude(Box::new(ClaudeAdapter::new(session_id.clone())))
                .save_state()
                .unwrap();
        let paths = HolderPaths::from_dirs(&fixture.dir, &fixture.dir, &holder_id);
        let limit = fixture.write({
            let holder_id = holder_id.clone();
            let adapter_state = adapter_state.clone();
            move |tx, thread_id, profiles| {
                holders::insert(
                    tx,
                    &Holder {
                        id: holder_id.clone(),
                        kind: HolderKind::Pipe,
                        owner: HolderOwner::Thread(thread_id.clone()),
                        paths,
                        protocol_version: None,
                        pid: None,
                        cursor: 0,
                        state: HolderState::Running,
                    },
                )?;
                let entry = thread_log::append(
                    tx,
                    thread_id,
                    NewEntry {
                        timestamp: at(3_000),
                        turn_id: None,
                        body: EntryBody::Create {
                            item: Item {
                                id: ItemId::new("forked-item"),
                                turn_id: None,
                                scope: None,
                                session_index: 0,
                                anchor: Some(HarnessAnchor::new("old-uuid".to_owned())),
                                origin: Origin::Live,
                                rewound_by: None,
                                resolution: None,
                                kind: ItemKind::AssistantMessage {
                                    text: "copied".to_owned(),
                                },
                            },
                        },
                    },
                )?;
                let process = SessionProcess {
                    holder_id,
                    adapter_state,
                    runs_with: None,
                    stale: false,
                    replace_now: false,
                };
                let key = profiles.continuation_key(&profiles.find("claude").unwrap());
                harness_sessions::start_process(tx, thread_id, Some(&session_id), &key, &process)?;
                harness_sessions::set_fork_anchor_limit(tx, thread_id, Some(entry.seq))?;
                index::publish(tx, thread_id, profiles, at(3_000))?;
                Ok(entry.seq)
            }
        });
        assert_eq!(read_head_seq(&fixture), limit);

        let mut map = BTreeMap::new();
        map.insert(
            Anchor::claude_uuid("old-uuid"),
            Anchor::claude_uuid("new-uuid"),
        );
        let batch = Batch {
            cursor: 0,
            written: vec![],
            given: vec![],
            held: vec![],
            saves_session: false,
            events: vec![],
            tool_images: ToolImages::default(),
            inputs: vec![],
            link_frames: vec![],
            mcp_tools_listed: false,
            adapter_state,
            pending_rewind: PendingRewindChange::Unchanged,
            fork_translation: Some(ForkAnchorTranslation { limit, map }),
            checkpoints: CheckpointSnapshots::default(),
            end: None,
            exit_request: None,
        };
        fixture.write(move |tx, thread_id, profiles| {
            apply(tx, thread_id, &holder_id, &batch, profiles, at(4_000))?;
            Ok(())
        });
        let after_fork = log_last_seq(&fixture);
        assert!(after_fork > limit);
        assert_eq!(read_head_seq(&fixture), after_fork);
    }

    #[test]
    fn head_seq_updates_when_fork_translation_accompanies_zero_entry_events() {
        let fixture = Fixture::new();
        let holder_id = HolderId::new(random::ulid(at(3_000)).unwrap().to_string()).unwrap();
        let session_id = NativeSessionId::new("new-session-unrecognized");
        let adapter_state =
            HarnessAdapter::Claude(Box::new(ClaudeAdapter::new(session_id.clone())))
                .save_state()
                .unwrap();
        let paths = HolderPaths::from_dirs(&fixture.dir, &fixture.dir, &holder_id);
        let limit = fixture.write({
            let holder_id = holder_id.clone();
            let adapter_state = adapter_state.clone();
            move |tx, thread_id, profiles| {
                holders::insert(
                    tx,
                    &Holder {
                        id: holder_id.clone(),
                        kind: HolderKind::Pipe,
                        owner: HolderOwner::Thread(thread_id.clone()),
                        paths,
                        protocol_version: None,
                        pid: None,
                        cursor: 0,
                        state: HolderState::Running,
                    },
                )?;
                let entry = thread_log::append(
                    tx,
                    thread_id,
                    NewEntry {
                        timestamp: at(3_000),
                        turn_id: None,
                        body: EntryBody::Create {
                            item: Item {
                                id: ItemId::new("forked-item-unrecognized"),
                                turn_id: None,
                                scope: None,
                                session_index: 0,
                                anchor: Some(HarnessAnchor::new("old-uuid-2".to_owned())),
                                origin: Origin::Live,
                                rewound_by: None,
                                resolution: None,
                                kind: ItemKind::AssistantMessage {
                                    text: "copied".to_owned(),
                                },
                            },
                        },
                    },
                )?;
                let process = SessionProcess {
                    holder_id,
                    adapter_state,
                    runs_with: None,
                    stale: false,
                    replace_now: false,
                };
                let key = profiles.continuation_key(&profiles.find("claude").unwrap());
                harness_sessions::start_process(tx, thread_id, Some(&session_id), &key, &process)?;
                harness_sessions::set_fork_anchor_limit(tx, thread_id, Some(entry.seq))?;
                index::publish(tx, thread_id, profiles, at(3_000))?;
                Ok(entry.seq)
            }
        });

        let mut map = BTreeMap::new();
        map.insert(
            Anchor::claude_uuid("old-uuid-2"),
            Anchor::claude_uuid("new-uuid-2"),
        );
        let batch = Batch {
            cursor: 0,
            written: vec![],
            given: vec![],
            held: vec![],
            saves_session: false,
            events: vec![Event::new(EventKind::Unrecognized {
                wire_type: Some("noop".to_owned()),
                raw: serde_json::json!({"type": "noop"}),
            })],
            tool_images: ToolImages::default(),
            inputs: vec![],
            link_frames: vec![],
            mcp_tools_listed: false,
            adapter_state,
            pending_rewind: PendingRewindChange::Unchanged,
            fork_translation: Some(ForkAnchorTranslation { limit, map }),
            checkpoints: CheckpointSnapshots::default(),
            end: None,
            exit_request: None,
        };
        fixture.write(move |tx, thread_id, profiles| {
            apply(tx, thread_id, &holder_id, &batch, profiles, at(4_000))?;
            Ok(())
        });

        let tid = fixture.thread_id.clone();
        let after_fork = fixture
            .database
            .read(move |c| thread_log::last_seq(c, &tid))
            .unwrap()
            .unwrap_or(0);
        assert!(after_fork > limit);
        let tid = fixture.thread_id.clone();
        let rec = fixture
            .database
            .read(move |c| environment_index::get(c, THREAD_RECORD_KIND, tid.as_str()))
            .unwrap()
            .expect("thread index record");
        assert_eq!(rec["head_seq"].as_u64(), Some(after_fork));
    }

    #[test]
    fn late_suggested_reply_is_ignored_when_leaving_session_and_kept_for_profile_switch() {
        let fixture = Fixture::new();

        for start in [
            SessionStart::Fresh,
            SessionStart::Handoff {
                reason: HandoffReason::Rewind,
            },
        ] {
            let label = format!("{start:?}");
            fixture.write(move |tx, thread_id, profiles| {
                harness_sessions::set_suggested_reply(tx, thread_id, None)?;
                threads::set_next_session(tx, thread_id, Some(start))?;
                index::publish(tx, thread_id, profiles, at(1_500))
            });
            fixture.record(vec![EventKind::SuggestedReply {
                text: format!("late-{label}"),
            }]);
            let tid = fixture.thread_id.clone();
            let stored = fixture
                .database
                .read(move |c| harness_sessions::current(c, &tid))
                .unwrap()
                .suggested_reply;
            assert_eq!(stored, None, "must ignore late suggestion during {label}");
            let tid = fixture.thread_id.clone();
            let rec = fixture
                .database
                .read(move |c| environment_index::get(c, THREAD_RECORD_KIND, tid.as_str()))
                .unwrap()
                .expect("thread index record");
            assert!(
                rec.get("suggested_reply").is_none(),
                "index must not repopulate during {label}: {rec}"
            );
        }

        // Reversible ProfileSwitch keeps the current session's suggestion until `begin` runs.
        fixture.write(|tx, thread_id, _| {
            threads::set_next_session(
                tx,
                thread_id,
                Some(SessionStart::Handoff {
                    reason: HandoffReason::ProfileSwitch,
                }),
            )
        });
        fixture.record(vec![EventKind::SuggestedReply {
            text: "kept-on-profile-switch".to_owned(),
        }]);
        let tid = fixture.thread_id.clone();
        let stored = fixture
            .database
            .read(move |c| harness_sessions::current(c, &tid))
            .unwrap()
            .suggested_reply;
        assert_eq!(stored.as_deref(), Some("kept-on-profile-switch"));
    }

    #[test]
    fn resume_now_clears_suggested_reply_when_promoting_or_unwinding_probe() {
        for suppress in [false, true] {
            let fixture = Fixture::new();
            let cmd_id = CommandId::new("cmd-probe");
            let item_id = ItemId::new("item-probe");
            let probe_entry = MappedEntry {
                turn_id: None,
                body: EntryBody::Create {
                    item: Item {
                        id: item_id.clone(),
                        turn_id: None,
                        scope: None,
                        session_index: 0,
                        anchor: None,
                        origin: Origin::Live,
                        rewound_by: None,
                        resolution: None,
                        kind: ItemKind::UserMessage {
                            text: "Resume".to_owned(),
                            attachments: Vec::new(),
                            withdrawn: false,
                            sender: None,
                        },
                    },
                },
            };
            fixture.write(move |tx, thread_id, profiles| {
                harness_sessions::set_suggested_reply(tx, thread_id, Some("Stale suggestion"))?;
                outbox::push(
                    tx,
                    thread_id,
                    &Command::prompt_text(cmd_id.clone(), "Resume"),
                )?;
                outbox::give(tx, std::slice::from_ref(&cmd_id))?;
                let state = harness_sessions::mapping(tx, thread_id)?;
                let state = mapper::map_event(
                    state,
                    &Event::new(EventKind::UsageLimit {
                        limit: Some("five_hour".to_owned()),
                        resets_at: Some(stead_harness::Timestamp::from_unix_millis(50_000)),
                    }),
                    || Ulid::from_u128(10),
                )
                .state;
                let mut state = state;
                state.begin_scheduled_resume(cmd_id, item_id, probe_entry);
                if suppress {
                    state.cancel_scheduled_resume();
                }
                harness_sessions::set_mapping(tx, thread_id, &state)?;
                threads::set_state(tx, thread_id, ThreadState::WaitingForReset)?;
                index::publish(tx, thread_id, profiles, at(2_000))?;
                let outcome = usage_limits::resume_now(tx, thread_id, profiles, at(3_000))?;
                assert_eq!(outcome, Outcome::Result(ResponseBody::ThreadResumed));
                Ok(())
            });
            let tid = fixture.thread_id.clone();
            let stored = fixture
                .database
                .read(move |c| harness_sessions::current(c, &tid))
                .unwrap()
                .suggested_reply;
            assert_eq!(stored, None, "suppress={suppress}");
            let tid = fixture.thread_id.clone();
            let rec = fixture
                .database
                .read(move |c| environment_index::get(c, THREAD_RECORD_KIND, tid.as_str()))
                .unwrap()
                .expect("thread index record");
            assert!(
                rec.get("suggested_reply").is_none(),
                "suppress={suppress}: {rec}"
            );
        }
    }

    #[test]
    fn notes_attached_to_a_resume_promoted_in_turn_wait_again_if_the_process_ends_before_echo() {
        use stead_harness::TurnCause as HarnessTurnCause;

        let fixture = Fixture::new();
        let cmd_id = CommandId::new("cmd-probe");
        let item_id = ItemId::new("item-probe");
        let probe_entry = MappedEntry {
            turn_id: None,
            body: EntryBody::Create {
                item: Item {
                    id: item_id.clone(),
                    turn_id: None,
                    scope: None,
                    session_index: 0,
                    anchor: None,
                    origin: Origin::Live,
                    rewound_by: None,
                    resolution: None,
                    kind: ItemKind::UserMessage {
                        text: "Resume".to_owned(),
                        attachments: Vec::new(),
                        withdrawn: false,
                        sender: Some(stead_protocol::thread_log::MessageSender::Stead {
                            reasons: vec![SteadReason {
                                kind: SteadReasonKind::UsageLimitReset,
                                threads: Vec::new(),
                            }],
                        }),
                    },
                },
            },
        };
        fixture.write(move |tx, thread_id, profiles| {
            outbox::push(
                tx,
                thread_id,
                &Command::prompt_text(cmd_id.clone(), "Resume"),
            )?;
            outbox::give(tx, std::slice::from_ref(&cmd_id))?;
            db_stead_messages::add_note(
                tx,
                thread_id,
                &SteadMessage {
                    reasons: vec![SteadReason {
                        kind: SteadReasonKind::LostBackgroundWork,
                        threads: Vec::new(),
                    }],
                    text: "The watcher stopped.".to_owned(),
                },
            )?;
            db_stead_messages::sent_notes(tx, thread_id, &item_id)?;
            let mut state = harness_sessions::mapping(tx, thread_id)?;
            state.begin_scheduled_resume(cmd_id, item_id, probe_entry);
            harness_sessions::set_mapping(tx, thread_id, &state)?;
            threads::set_state(tx, thread_id, ThreadState::WaitingForReset)?;
            index::publish(tx, thread_id, profiles, at(2_000))?;
            Ok(())
        });
        fixture.record(vec![EventKind::TurnStarted {
            cause: HarnessTurnCause::Message,
        }]);
        fixture.write(|tx, thread_id, profiles| {
            let outcome = usage_limits::resume_now(tx, thread_id, profiles, at(3_000))?;
            assert_eq!(outcome, Outcome::Result(ResponseBody::ThreadResumed));
            Ok(())
        });
        fixture.write(|tx, thread_id, profiles| {
            end_process(tx, thread_id, ProcessEnd::Exited, profiles, at(4_000))
        });
        let waiting = fixture
            .database
            .read(|conn| db_stead_messages::waiting(conn, &fixture.thread_id))
            .unwrap();
        let texts: Vec<&str> = waiting.iter().map(|m| m.text.as_str()).collect();
        assert_eq!(texts, ["The watcher stopped."]);
    }

    fn start_test_claude_process(fixture: &Fixture, session_name: &str) -> (HolderId, StateBlob) {
        let holder_id = HolderId::new(random::ulid(at(1_200)).unwrap().to_string()).unwrap();
        let session_id = NativeSessionId::new(session_name);
        let adapter_state =
            HarnessAdapter::Claude(Box::new(ClaudeAdapter::new(session_id.clone())))
                .save_state()
                .unwrap();
        let paths = HolderPaths::from_dirs(&fixture.dir, &fixture.dir, &holder_id);
        fixture.write({
            let holder_id = holder_id.clone();
            let adapter_state = adapter_state.clone();
            move |tx, thread_id, profiles| {
                holders::insert(
                    tx,
                    &Holder {
                        id: holder_id.clone(),
                        kind: HolderKind::Pipe,
                        owner: HolderOwner::Thread(thread_id.clone()),
                        paths,
                        protocol_version: None,
                        pid: None,
                        cursor: 0,
                        state: HolderState::Running,
                    },
                )?;
                let process = SessionProcess {
                    holder_id,
                    adapter_state,
                    runs_with: None,
                    stale: false,
                    replace_now: false,
                };
                let key = profiles.continuation_key(&profiles.find("claude").unwrap());
                harness_sessions::start_process(tx, thread_id, Some(&session_id), &key, &process)?;
                index::publish(tx, thread_id, profiles, at(1_200))
            }
        });
        (holder_id, adapter_state)
    }

    fn read_suggested_reply_and_index(fixture: &Fixture) -> (Option<String>, serde_json::Value) {
        let tid = fixture.thread_id.clone();
        let stored = fixture
            .database
            .read(move |c| harness_sessions::current(c, &tid))
            .unwrap()
            .suggested_reply;
        let tid = fixture.thread_id.clone();
        let rec = fixture
            .database
            .read(move |c| environment_index::get(c, THREAD_RECORD_KIND, tid.as_str()))
            .unwrap()
            .expect("thread index record");
        (stored, rec)
    }

    fn assert_no_suggested_reply_in_index_changes(fixture: &Fixture, after_seq: u64) {
        use stead_protocol::environment_index::IndexChange;

        let tid = fixture.thread_id.clone();
        let changes = fixture
            .database
            .read(move |c| environment_index::changes_after(c, after_seq, 100))
            .unwrap()
            .expect("index changes retained");
        for recorded in changes {
            if let IndexChange::Upsert { record } = recorded.change
                && record.kind == THREAD_RECORD_KIND
                && record.key == tid.as_str()
            {
                assert!(
                    record.value.get("suggested_reply").is_none(),
                    "unexpected suggested_reply published in index_changes: {record:?}"
                );
            }
        }
    }

    #[test]
    fn late_suggested_reply_is_ignored_for_stale_process() {
        let fixture = Fixture::new();
        let (holder_id, adapter_state) = start_test_claude_process(&fixture, "sess-stale");
        fixture.write(|tx, thread_id, profiles| {
            harness_sessions::set_suggested_reply(tx, thread_id, None)?;
            harness_sessions::mark_process_stale(tx, thread_id)?;
            index::publish(tx, thread_id, profiles, at(1_500))
        });

        // Spooled late suggestion before the stale process exits is dropped.
        let batch = Batch {
            cursor: 1,
            written: vec![],
            given: vec![],
            held: vec![],
            saves_session: false,
            events: vec![Event::new(EventKind::SuggestedReply {
                text: "late-from-stale".to_owned(),
            })],
            tool_images: ToolImages::default(),
            inputs: vec![],
            link_frames: vec![],
            mcp_tools_listed: false,
            adapter_state: adapter_state.clone(),
            pending_rewind: PendingRewindChange::Unchanged,
            fork_translation: None,
            checkpoints: CheckpointSnapshots::default(),
            end: None,
            exit_request: None,
        };
        fixture.write({
            let holder_id = holder_id.clone();
            move |tx, thread_id, profiles| {
                apply(tx, thread_id, &holder_id, &batch, profiles, at(2_000))?;
                Ok(())
            }
        });
        let (stored, rec) = read_suggested_reply_and_index(&fixture);
        assert_eq!(stored, None);
        assert!(rec.get("suggested_reply").is_none(), "{rec}");

        // A late suggestion arriving in the stale process's exit batch does not survive end_process.
        let exit_batch = Batch {
            cursor: 2,
            written: vec![],
            given: vec![],
            held: vec![],
            saves_session: false,
            events: vec![Event::new(EventKind::SuggestedReply {
                text: "late-from-stale-exit".to_owned(),
            })],
            tool_images: ToolImages::default(),
            inputs: vec![],
            link_frames: vec![],
            mcp_tools_listed: false,
            adapter_state,
            pending_rewind: PendingRewindChange::Unchanged,
            fork_translation: None,
            checkpoints: CheckpointSnapshots::default(),
            end: Some(ProcessEnd::Replaced),
            exit_request: None,
        };
        fixture.write(move |tx, thread_id, profiles| {
            apply(tx, thread_id, &holder_id, &exit_batch, profiles, at(2_500))?;
            Ok(())
        });
        let (stored, rec) = read_suggested_reply_and_index(&fixture);
        assert_eq!(stored, None);
        assert!(rec.get("suggested_reply").is_none(), "{rec}");
    }

    #[test]
    fn late_suggested_reply_respects_pending_rewind_until_settled() {
        let fixture = Fixture::new();
        let (holder_id, adapter_state) = start_test_claude_process(&fixture, "sess-rewind");
        let anchor = Anchor::claude_uuid("a1");
        fixture.write({
            let anchor = anchor.clone();
            move |tx, thread_id, profiles| {
                harness_sessions::set_suggested_reply(tx, thread_id, None)?;
                harness_sessions::set_pending_rewind(tx, thread_id, Some(&anchor))?;
                index::publish(tx, thread_id, profiles, at(1_500))
            }
        });

        // Dropped while `pending_rewind` is unchanged.
        let pending_batch = Batch {
            cursor: 1,
            written: vec![],
            given: vec![],
            held: vec![],
            saves_session: false,
            events: vec![Event::new(EventKind::SuggestedReply {
                text: "late-pre-rewind".to_owned(),
            })],
            tool_images: ToolImages::default(),
            inputs: vec![],
            link_frames: vec![],
            mcp_tools_listed: false,
            adapter_state: adapter_state.clone(),
            pending_rewind: PendingRewindChange::Unchanged,
            fork_translation: None,
            checkpoints: CheckpointSnapshots::default(),
            end: None,
            exit_request: None,
        };
        fixture.write({
            let holder_id = holder_id.clone();
            move |tx, thread_id, profiles| {
                apply(
                    tx,
                    thread_id,
                    &holder_id,
                    &pending_batch,
                    profiles,
                    at(2_000),
                )?;
                Ok(())
            }
        });
        let (stored, rec) = read_suggested_reply_and_index(&fixture);
        assert_eq!(stored, None);
        assert!(rec.get("suggested_reply").is_none(), "{rec}");

        // Still dropped when a batch tries to clear an older/mismatched `pending_rewind`.
        let mismatched_batch = Batch {
            cursor: 2,
            written: vec![],
            given: vec![],
            held: vec![],
            saves_session: false,
            events: vec![Event::new(EventKind::SuggestedReply {
                text: "late-mismatched-rewind".to_owned(),
            })],
            tool_images: ToolImages::default(),
            inputs: vec![],
            link_frames: vec![],
            mcp_tools_listed: false,
            adapter_state: adapter_state.clone(),
            pending_rewind: PendingRewindChange::Cleared(Anchor::claude_uuid("a0")),
            fork_translation: None,
            checkpoints: CheckpointSnapshots::default(),
            end: None,
            exit_request: None,
        };
        fixture.write({
            let holder_id = holder_id.clone();
            move |tx, thread_id, profiles| {
                apply(
                    tx,
                    thread_id,
                    &holder_id,
                    &mismatched_batch,
                    profiles,
                    at(2_200),
                )?;
                Ok(())
            }
        });
        let tid = fixture.thread_id.clone();
        let current_rewind = fixture
            .database
            .read(move |c| harness_sessions::current(c, &tid))
            .unwrap()
            .pending_rewind;
        assert_eq!(current_rewind, Some(anchor.clone()));
        let (stored, rec) = read_suggested_reply_and_index(&fixture);
        assert_eq!(stored, None);
        assert!(rec.get("suggested_reply").is_none(), "{rec}");

        // Kept when a single batch settles `pending_rewind`, completes the new Turn, and emits
        // the new Turn's Suggested reply.
        let settled_batch = Batch {
            cursor: 3,
            written: vec![],
            given: vec![],
            held: vec![],
            saves_session: true,
            events: vec![
                Event::new(EventKind::TurnStarted {
                    cause: TurnCause::Message,
                }),
                Event::new(EventKind::TurnFinished {
                    outcome: HarnessOutcome::Completed,
                }),
                Event::new(EventKind::SuggestedReply {
                    text: "fresh-after-rewind".to_owned(),
                }),
            ],
            tool_images: ToolImages::default(),
            inputs: vec![],
            link_frames: vec![],
            mcp_tools_listed: false,
            adapter_state,
            pending_rewind: PendingRewindChange::Cleared(anchor),
            fork_translation: None,
            checkpoints: CheckpointSnapshots::default(),
            end: None,
            exit_request: None,
        };
        fixture.write(move |tx, thread_id, profiles| {
            apply(
                tx,
                thread_id,
                &holder_id,
                &settled_batch,
                profiles,
                at(3_000),
            )?;
            Ok(())
        });
        let tid = fixture.thread_id.clone();
        let current_rewind = fixture
            .database
            .read(move |c| harness_sessions::current(c, &tid))
            .unwrap()
            .pending_rewind;
        assert_eq!(current_rewind, None);
        let (stored, rec) = read_suggested_reply_and_index(&fixture);
        assert_eq!(stored.as_deref(), Some("fresh-after-rewind"));
        assert_eq!(rec["suggested_reply"], "fresh-after-rewind");
    }

    #[test]
    fn late_suggested_reply_is_ignored_while_rewind_to_is_in_outbox() {
        let fixture = Fixture::new();
        let cmd_id = CommandId::new("cmd-rewind-to");
        fixture.write({
            let cmd_id = cmd_id.clone();
            move |tx, thread_id, profiles| {
                outbox::push(
                    tx,
                    thread_id,
                    &Command::new(
                        cmd_id,
                        CommandBody::RewindTo {
                            anchor: Anchor::claude_uuid("a1"),
                        },
                    ),
                )?;
                index::publish(tx, thread_id, profiles, at(1_500))
            }
        });

        // Dropped while `RewindTo` is unsent in the outbox.
        fixture.record(vec![EventKind::SuggestedReply {
            text: "late-unsent-rewind".to_owned(),
        }]);
        let (stored, rec) = read_suggested_reply_and_index(&fixture);
        assert_eq!(stored, None);
        assert!(rec.get("suggested_reply").is_none(), "{rec}");

        // Still dropped while `RewindTo` is serialized and awaiting holder write confirmation.
        fixture.write({
            let cmd_id = cmd_id.clone();
            move |tx, thread_id, _| {
                outbox::give(tx, std::slice::from_ref(&cmd_id))?;
                outbox::record_input(
                    tx,
                    thread_id,
                    &Input {
                        command_id: cmd_id,
                        bytes: b"rewind\n".to_vec(),
                    },
                )
            }
        });
        fixture.record(vec![EventKind::SuggestedReply {
            text: "late-serialized-rewind".to_owned(),
        }]);
        let (stored, rec) = read_suggested_reply_and_index(&fixture);
        assert_eq!(stored, None);
        assert!(rec.get("suggested_reply").is_none(), "{rec}");

        // Accepted once the `RewindTo` command leaves the outbox.
        fixture.write(move |tx, _, _| outbox::remove(tx, &cmd_id));
        fixture.record(vec![EventKind::SuggestedReply {
            text: "after-rewind-written".to_owned(),
        }]);
        let (stored, rec) = read_suggested_reply_and_index(&fixture);
        assert_eq!(stored.as_deref(), Some("after-rewind-written"));
        assert_eq!(rec["suggested_reply"], "after-rewind-written");
    }

    #[test]
    fn late_suggested_reply_is_ignored_with_unheld_queued_messages() {
        use stead_protocol::request::FollowUp;

        let fixture = Fixture::new();
        // Open a blocking question between Turns so `FollowUp::Queue` queues while idle.
        fixture.record(vec![question("q-between", true)]);
        fixture.write(|tx, thread_id, profiles| {
            harness_sessions::set_suggested_reply(tx, thread_id, Some("Old suggestion"))?;
            index::publish(tx, thread_id, profiles, at(2_200))?;
            let outcome = requests::send(
                tx,
                thread_id,
                "Queued while question open".to_owned(),
                &[],
                Some(FollowUp::Queue),
                profiles,
                at(2_500),
            )?;
            assert!(matches!(
                outcome,
                Outcome::Result(ResponseBody::ThreadSent { queued: true, .. })
            ));
            Ok(())
        });

        let (stored, rec) = read_suggested_reply_and_index(&fixture);
        assert_eq!(stored, None);
        assert!(rec.get("suggested_reply").is_none(), "{rec}");

        // Late suggestion arriving while the unheld queued message waits must be ignored.
        fixture.record(vec![EventKind::SuggestedReply {
            text: "late-while-queued".to_owned(),
        }]);
        let (stored, rec) = read_suggested_reply_and_index(&fixture);
        assert_eq!(stored, None);
        assert!(rec.get("suggested_reply").is_none(), "{rec}");

        // Holding the queue stops automatic dispatch, so a subsequent suggestion is accepted.
        fixture.write(|tx, thread_id, _| queue::hold(tx, thread_id, at(3_000)));
        fixture.record(vec![EventKind::SuggestedReply {
            text: "accepted-when-held".to_owned(),
        }]);
        let (stored, rec) = read_suggested_reply_and_index(&fixture);
        assert_eq!(stored.as_deref(), Some("accepted-when-held"));
        assert_eq!(rec["suggested_reply"], "accepted-when-held");
    }

    #[test]
    fn late_suggested_reply_is_ignored_with_unheld_waiting_stead_messages() {
        use stead_protocol::thread_log::{SteadReason, SteadReasonKind};

        use crate::threads::stead_messages::{self, SteadMessage};

        // Case 1: unheld waiting Stead message held back by a blocking question between Turns.
        let fixture = Fixture::new();
        fixture.record(vec![question("q-stead", true)]);
        fixture.write(|tx, thread_id, profiles| {
            harness_sessions::set_suggested_reply(tx, thread_id, None)?;
            stead_messages::queue(
                tx,
                thread_id,
                SteadMessage {
                    text: "Resume now.".to_owned(),
                    reasons: vec![SteadReason {
                        kind: SteadReasonKind::UsageLimitReset,
                        threads: Vec::new(),
                    }],
                },
                profiles,
                at(2_200),
            )?;
            index::publish(tx, thread_id, profiles, at(2_200))
        });

        fixture.record(vec![EventKind::SuggestedReply {
            text: "late-while-stead-waiting".to_owned(),
        }]);
        let (stored, rec) = read_suggested_reply_and_index(&fixture);
        assert_eq!(stored, None);
        assert!(rec.get("suggested_reply").is_none(), "{rec}");

        // Holding the queue stops automatic dispatch of waiting Stead messages too.
        fixture.write(|tx, thread_id, _| queue::hold(tx, thread_id, at(2_500)));
        fixture.record(vec![EventKind::SuggestedReply {
            text: "accepted-when-stead-held".to_owned(),
        }]);
        let (stored, rec) = read_suggested_reply_and_index(&fixture);
        assert_eq!(stored.as_deref(), Some("accepted-when-stead-held"));
        assert_eq!(rec["suggested_reply"], "accepted-when-stead-held");

        // Case 2: unwinding suppressed probe + `resume_now` queues a Stead message; a single batch
        // ending the probe and carrying a late suggestion must not emit a phantom `index_changes`
        // entry before `queue::advance` dispatches the Stead message.
        let fixture = Fixture::new();
        let cmd_id = CommandId::new("cmd-probe-stead");
        let item_id = ItemId::new("item-probe-stead");
        let probe_entry = MappedEntry {
            turn_id: None,
            body: EntryBody::Create {
                item: Item {
                    id: item_id.clone(),
                    turn_id: None,
                    scope: None,
                    session_index: 0,
                    anchor: None,
                    origin: Origin::Live,
                    rewound_by: None,
                    resolution: None,
                    kind: ItemKind::UserMessage {
                        text: "Resume".to_owned(),
                        attachments: Vec::new(),
                        withdrawn: false,
                        sender: None,
                    },
                },
            },
        };
        let seq_before = fixture.write(move |tx, thread_id, profiles| {
            harness_sessions::set_suggested_reply(tx, thread_id, Some("Stale suggestion"))?;
            outbox::push(
                tx,
                thread_id,
                &Command::prompt_text(cmd_id.clone(), "Resume"),
            )?;
            outbox::give(tx, std::slice::from_ref(&cmd_id))?;
            let state = harness_sessions::mapping(tx, thread_id)?;
            let mut state = mapper::map_event(
                state,
                &Event::new(EventKind::UsageLimit {
                    limit: Some("five_hour".to_owned()),
                    resets_at: Some(stead_harness::Timestamp::from_unix_millis(50_000)),
                }),
                || Ulid::from_u128(11),
            )
            .state;
            state.begin_scheduled_resume(cmd_id, item_id, probe_entry);
            state.cancel_scheduled_resume();
            let state = mapper::map_event(
                state,
                &Event::new(EventKind::TurnStarted {
                    cause: TurnCause::Message,
                }),
                || Ulid::from_u128(12),
            )
            .state;
            harness_sessions::set_mapping(tx, thread_id, &state)?;
            threads::set_state(tx, thread_id, ThreadState::WaitingForReset)?;
            index::publish(tx, thread_id, profiles, at(2_000))?;
            let outcome = usage_limits::resume_now(tx, thread_id, profiles, at(3_000))?;
            assert_eq!(outcome, Outcome::Result(ResponseBody::ThreadResumed));
            Ok(environment_index::head(tx)?.last_seq)
        });

        fixture.record(vec![
            EventKind::TurnFinished {
                outcome: HarnessOutcome::Completed,
            },
            EventKind::SuggestedReply {
                text: "phantom-from-probe".to_owned(),
            },
        ]);

        let (stored, rec) = read_suggested_reply_and_index(&fixture);
        assert_eq!(stored, None);
        assert!(rec.get("suggested_reply").is_none(), "{rec}");
        assert_no_suggested_reply_in_index_changes(&fixture, seq_before);
    }

    #[test]
    fn late_suggested_reply_in_profile_switch_exit_batch_emits_no_index_blip() {
        let fixture = Fixture::new();
        let (holder_id, adapter_state) = start_test_claude_process(&fixture, "sess-profile-exit");
        let seq_before = fixture.write(|tx, thread_id, profiles| {
            harness_sessions::set_suggested_reply(tx, thread_id, None)?;
            threads::set_next_session(
                tx,
                thread_id,
                Some(SessionStart::Handoff {
                    reason: HandoffReason::ProfileSwitch,
                }),
            )?;
            index::publish(tx, thread_id, profiles, at(1_500))?;
            Ok(environment_index::head(tx)?.last_seq)
        });

        let exit_batch = Batch {
            cursor: 1,
            written: vec![],
            given: vec![],
            held: vec![],
            saves_session: false,
            events: vec![Event::new(EventKind::SuggestedReply {
                text: "late-on-profile-switch-exit".to_owned(),
            })],
            tool_images: ToolImages::default(),
            inputs: vec![],
            link_frames: vec![],
            mcp_tools_listed: false,
            adapter_state,
            pending_rewind: PendingRewindChange::Unchanged,
            fork_translation: None,
            checkpoints: CheckpointSnapshots::default(),
            end: Some(ProcessEnd::Replaced),
            exit_request: None,
        };
        fixture.write(move |tx, thread_id, profiles| {
            apply(tx, thread_id, &holder_id, &exit_batch, profiles, at(2_000))?;
            Ok(())
        });

        let (stored, rec) = read_suggested_reply_and_index(&fixture);
        assert_eq!(stored, None);
        assert!(rec.get("suggested_reply").is_none(), "{rec}");
        assert_no_suggested_reply_in_index_changes(&fixture, seq_before);
    }

    #[test]
    fn lost_work_resumes_only_when_the_user_would_want_it_and_the_agent_is_told_until_it_knows() {
        use stead_harness::{
            BackgroundWork as HarnessBg, BackgroundWorkId as HarnessBgId,
            BackgroundWorkKind as HarnessBgKind, BackgroundWorkReport as HarnessBgReport,
            Timestamp as HarnessTimestamp,
        };
        use stead_protocol::thread::BackgroundWorkId;

        // 1. The agent never goes on by itself after a Fresh session, a Rewind, or once the user has
        //    stopped the work, whatever ends the process. The log has what stopped, and only an
        //    agent that keeps its context is told.
        type Before = fn(&mut WriteTx<'_>, &ThreadId) -> rusqlite::Result<()>;
        let fresh: Before =
            |tx, thread_id| threads::set_next_session(tx, thread_id, Some(SessionStart::Fresh));
        let rewound: Before = |tx, thread_id| {
            let start = SessionStart::Handoff {
                reason: HandoffReason::Rewind,
            };
            threads::set_next_session(tx, thread_id, Some(start))
        };
        let rewound_by_claude: Before = |tx, thread_id| {
            harness_sessions::set_pending_rewind(tx, thread_id, Some(&Anchor::claude_uuid("a1")))
        };
        let stopped: Before = |tx, thread_id| {
            harness_sessions::update_mapping(tx, thread_id, |mapping| {
                mapping.background_work_stopped(BackgroundWorkId::new("sub-1"));
            })
        };
        for (before, is_told) in [
            (fresh, false),
            (rewound, true),
            (rewound_by_claude, true),
            (stopped, true),
        ] {
            let fixture = Fixture::new();
            start_test_claude_process(&fixture, "sess-fresh-race");
            fixture.record(vec![EventKind::BackgroundWorkChanged {
                report: HarnessBgReport::Reported {
                    entries: vec![HarnessBg {
                        id: HarnessBgId("sub-1".to_owned()),
                        kind: HarnessBgKind::Subagent,
                        description: "audit".to_owned(),
                        started_at: None,
                    }],
                },
            }]);
            fixture.write(move |tx, thread_id, profiles| {
                before(tx, thread_id)?;
                end_process(tx, thread_id, ProcessEnd::HolderLost, profiles, at(3_000))
            });
            let (state, has_stead, notices) = fixture
                .database
                .read(|conn| {
                    let state = harness_sessions::mapping(conn, &fixture.thread_id)?.thread_state();
                    let has_stead =
                        !db_stead_messages::waiting(conn, &fixture.thread_id)?.is_empty();
                    let (_, items) = thread_log::snapshot(conn, &fixture.thread_id)?.unwrap();
                    let notices: Vec<_> = items
                        .into_iter()
                        .filter(|item| matches!(item.kind, ItemKind::Notice { .. }))
                        .collect();
                    Ok((state, has_stead, notices))
                })
                .unwrap();
            assert_eq!(state, ThreadState::Idle);
            assert_eq!(has_stead, is_told);
            assert_eq!(notices.len(), 1);
        }

        // 2. When the next process is lost too, before the agent is known to have got the message
        //    that says so, the message after that says it again.
        {
            let fixture = Fixture::new();
            start_test_claude_process(&fixture, "sess-lost-twice");
            fixture.record(vec![EventKind::BackgroundWorkChanged {
                report: HarnessBgReport::Reported {
                    entries: vec![HarnessBg {
                        id: HarnessBgId("sub-1".to_owned()),
                        kind: HarnessBgKind::Subagent,
                        description: "audit".to_owned(),
                        started_at: None,
                    }],
                },
            }]);
            for lost in [3_000, 4_000] {
                let sent = fixture.write(move |tx, thread_id, profiles| {
                    end_process(tx, thread_id, ProcessEnd::HolderLost, profiles, at(lost))?;
                    let sent = outbox::accepted(tx, thread_id)?;
                    for command in &sent {
                        let input = Input {
                            command_id: command.id.clone(),
                            bytes: b"{}".to_vec(),
                        };
                        outbox::record_input(tx, thread_id, &input)?;
                    }
                    Ok(sent)
                });
                assert_eq!(sent.len(), 1);
                let told = format!("{:?}", sent[0].body);
                assert!(told.contains("Continue where you left off"), "{told}");
                assert!(told.contains("- subagent: audit"), "{told}");
            }
        }

        // 3. Losing a Subagent while WaitingForReset must not leave sticky Interrupted once
        //    the usage limit clears.
        {
            let fixture = Fixture::new();
            start_test_claude_process(&fixture, "sess-limit-subagent");
            fixture.record(vec![
                EventKind::TurnStarted {
                    cause: stead_harness::TurnCause::Message,
                },
                EventKind::BackgroundWorkChanged {
                    report: HarnessBgReport::Reported {
                        entries: vec![HarnessBg {
                            id: HarnessBgId("sub-2".to_owned()),
                            kind: HarnessBgKind::Subagent,
                            description: "research".to_owned(),
                            started_at: None,
                        }],
                    },
                },
                EventKind::UsageLimit {
                    limit: Some("five_hour".to_owned()),
                    resets_at: Some(HarnessTimestamp(60_000)),
                },
                EventKind::TurnFinished {
                    outcome: HarnessOutcome::Failed {
                        error: "limit".to_owned(),
                    },
                },
            ]);
            fixture.write(|tx, thread_id, profiles| {
                end_process(tx, thread_id, ProcessEnd::HolderLost, profiles, at(4_000))
            });
            let mut mapping = fixture
                .database
                .read(|conn| harness_sessions::mapping(conn, &fixture.thread_id))
                .unwrap();
            assert_eq!(mapping.thread_state(), ThreadState::WaitingForReset);
            mapping.clear_usage_limit();
            assert_eq!(
                mapping.thread_state(),
                ThreadState::Idle,
                "clearing usage limit must not expose a stale Interrupted state"
            );
        }
    }

    #[test]
    fn what_comes_back_unread_to_an_archived_thread_leaves_only_its_notes() {
        let fixture = Fixture::new();
        let left = fixture.write(|tx, thread_id, _| {
            let message = |text: &str| SteadMessage {
                reasons: Vec::new(),
                text: text.to_owned(),
            };
            db_stead_messages::add(tx, thread_id, &message("Go on"))?;
            db_stead_messages::add_note(tx, thread_id, &message("The server stopped"))?;
            let item_id = ItemId::new("sent");
            db_stead_messages::sent(tx, thread_id, &item_id)?;
            threads::set_archived_at(tx, thread_id, Some(at(2_000)))?;
            db_stead_messages::put_back(tx, thread_id, &item_id)?;
            db_stead_messages::waiting(tx, thread_id)
        });
        let left: Vec<&str> = left.iter().map(|message| message.text.as_str()).collect();
        assert_eq!(left, ["The server stopped"]);
    }

    #[test]
    fn double_keep_fresh_session_and_mid_turn_switch_back_stay_consistent() {
        use std::sync::Arc;

        use stead_harness::{
            BackgroundWork as HarnessBg, BackgroundWorkId as HarnessBgId,
            BackgroundWorkKind as HarnessBgKind, BackgroundWorkReport as HarnessBgReport,
            Capabilities, Capability, CommandBody,
        };
        use stead_protocol::request::{
            FreshSessionBackgroundWork, Outcome, ProfileSwitchTiming, ResponseBody,
        };
        use stead_protocol::thread::ThreadOptions;

        use crate::profile::ProfileSource;
        use crate::settings::files::SettingsFiles;
        use crate::settings::registry;
        use crate::settings::watch::Watcher;

        // 1. Calling FreshSession(Keep) twice then FreshSession(Stop) before init never
        //    double-increments next_message_session or leaves pending_fresh_session stuck.
        {
            let fixture = Fixture::new();
            start_test_claude_process(&fixture, "sess-double-keep");
            fixture.write(|tx, thread_id, _| {
                let mut caps = Capabilities::default();
                caps.insert(Capability::FreshSession);
                harness_sessions::report(
                    tx,
                    thread_id,
                    &crate::mapper::SessionUpdate {
                        native_session_id: NativeSessionId::new("sess-double-keep"),
                        harness_version: None,
                        capabilities: caps,
                    },
                )
            });
            fixture.record(vec![EventKind::BackgroundWorkChanged {
                report: HarnessBgReport::Reported {
                    entries: vec![HarnessBg {
                        id: HarnessBgId("bg-1".to_owned()),
                        kind: HarnessBgKind::Command,
                        description: "dev server".to_owned(),
                        started_at: None,
                    }],
                },
            }]);

            let (next_after_keep2, fresh_cmd_count, next_after_stop) =
                fixture.write(|tx, thread_id, profiles| {
                    assert_eq!(
                        crate::threads::start_fresh_session(
                            tx,
                            thread_id,
                            Some(FreshSessionBackgroundWork::Keep),
                            profiles,
                            at(2_000),
                        )?,
                        Outcome::Result(ResponseBody::ThreadFreshSessionStarted)
                    );
                    assert_eq!(
                        crate::threads::start_fresh_session(
                            tx,
                            thread_id,
                            Some(FreshSessionBackgroundWork::Keep),
                            profiles,
                            at(2_100),
                        )?,
                        Outcome::Result(ResponseBody::ThreadFreshSessionStarted)
                    );
                    let next_after_keep2 = crate::threads::next_message_session(tx, thread_id)?;
                    let fresh_cmd_count = outbox::accepted(tx, thread_id)?
                        .into_iter()
                        .filter(|cmd| matches!(cmd.body, CommandBody::FreshSession))
                        .count();
                    assert_eq!(
                        crate::threads::start_fresh_session(
                            tx,
                            thread_id,
                            Some(FreshSessionBackgroundWork::Stop),
                            profiles,
                            at(2_200),
                        )?,
                        Outcome::Result(ResponseBody::ThreadFreshSessionStarted)
                    );
                    let next_after_stop = crate::threads::next_message_session(tx, thread_id)?;
                    Ok((next_after_keep2, fresh_cmd_count, next_after_stop))
                });
            assert_eq!(next_after_keep2, 1);
            assert_eq!(fresh_cmd_count, 1);
            assert_eq!(next_after_stop, 1);
        }

        // 2. Mid-Turn profile switch back to the running process's own profile is allowed without
        //    BackgroundWorkRunning refusal.
        {
            let fixture = Fixture::new();
            let dir = std::env::temp_dir().join(format!(
                "stead-ingest-switch-back-{}",
                crate::random::uuid().unwrap()
            ));
            std::fs::create_dir_all(&dir).unwrap();
            std::fs::write(
                dir.join("steady.toml"),
                "[profiles.claude]\nharness = \"claude\"\n[profiles.other]\nharness = \"claude\"\n",
            )
            .unwrap();
            let files = Arc::new(SettingsFiles::new(
                dir.join("steady.toml"),
                dir.join("secrets.json"),
                registry(),
            ));
            let watcher = Watcher::start(Arc::clone(&files), |_| ()).unwrap();
            let source = ProfileSource {
                settings: watcher.settings().clone(),
                files,
                variables: Arc::new(|var| (var == "HOME").then(|| "/home/dev".into())),
            };
            let profiles = source.current();
            start_test_claude_process(&fixture, "sess-switch-back");
            fixture.record(vec![
                EventKind::TurnStarted {
                    cause: stead_harness::TurnCause::Message,
                },
                EventKind::BackgroundWorkChanged {
                    report: HarnessBgReport::Reported {
                        entries: vec![HarnessBg {
                            id: HarnessBgId("bg-1".to_owned()),
                            kind: HarnessBgKind::Command,
                            description: "dev server".to_owned(),
                            started_at: None,
                        }],
                    },
                },
            ]);

            fixture
                .database
                .write({
                    let thread_id = fixture.thread_id.clone();
                    move |tx| {
                        let thread = threads::get(tx, &thread_id)?.unwrap();
                        let claude_profile = profiles.find("claude").unwrap();
                        harness_sessions::set_runs_with(
                            tx,
                            &thread_id,
                            &crate::harnesses::replacement::RunsWith::of(&thread, &claude_profile),
                        )?;
                        let to_other = ThreadOptions {
                            profile: Some("other".to_owned()),
                            ..ThreadOptions::default()
                        };
                        let switched = crate::threads::set_options(
                            tx,
                            &thread_id,
                            to_other,
                            Some(ProfileSwitchTiming::Now),
                            &profiles,
                            at(3_000),
                        )?;
                        assert!(matches!(switched, Outcome::Result(_)));
                        // Switch back to `claude` without `on_background_work`: must succeed
                        // because the running process already runs `claude`.
                        let back_to_claude = ThreadOptions {
                            profile: Some("claude".to_owned()),
                            ..ThreadOptions::default()
                        };
                        let reverted = crate::threads::set_options(
                            tx,
                            &thread_id,
                            back_to_claude,
                            None,
                            &profiles,
                            at(3_100),
                        )?;
                        assert!(
                            matches!(reverted, Outcome::Result(_)),
                            "expected switch back to running profile to succeed, got {reverted:?}"
                        );
                        Ok(())
                    }
                })
                .unwrap();
            let _ = std::fs::remove_dir_all(&dir);
        }
    }

    #[test]
    fn session_models_attribute_to_running_process_profile_and_skip_outdated_settings() {
        let fixture = Fixture::new();
        let dir = std::env::temp_dir().join(format!(
            "stead-ingest-acp-models-{}",
            crate::random::uuid().unwrap()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("steady.toml"),
            "[profiles.acp-a]\nharness = \"acp\"\nbinary_path = \"/bin/sh\"\n\
             [profiles.acp-b]\nharness = \"acp\"\nbinary_path = \"/bin/sh\"\n",
        )
        .unwrap();
        let files = Arc::new(SettingsFiles::new(
            dir.join("steady.toml"),
            dir.join("secrets.json"),
            registry(),
        ));
        let watcher = Watcher::start(Arc::clone(&files), |_| ()).unwrap();
        let source = ProfileSource {
            settings: watcher.settings().clone(),
            files,
            variables: Arc::new(|var| (var == "HOME").then(|| "/home/dev".into())),
        };
        let profiles = source.current();

        // Start a process running `acp-a`, while the Thread's profile has already been switched to `acp-b`.
        let holder_id = HolderId::new(random::ulid(at(1_200)).unwrap().to_string()).unwrap();
        let session_id = NativeSessionId::new("acp-sess-1");
        let adapter_state =
            HarnessAdapter::without_session(profiles.find("acp-a").unwrap().harness)
                .save_state()
                .unwrap();
        let paths = HolderPaths::from_dirs(&fixture.dir, &fixture.dir, &holder_id);
        fixture
            .database
            .write({
                let thread_id = fixture.thread_id.clone();
                let profiles = source.current();
                move |tx| {
                    let mut thread = threads::get(tx, &thread_id)?.unwrap();
                    let profile_a = profiles.find("acp-a").unwrap();
                    thread.profile = "acp-b".to_owned();
                    threads::set_options(tx, &thread)?;
                    holders::insert(
                        tx,
                        &Holder {
                            id: holder_id.clone(),
                            kind: HolderKind::Pipe,
                            owner: HolderOwner::Thread(thread_id.clone()),
                            paths,
                            protocol_version: None,
                            pid: None,
                            cursor: 0,
                            state: HolderState::Running,
                        },
                    )?;
                    let mut runs_with =
                        crate::harnesses::replacement::RunsWith::of(&thread, &profile_a);
                    runs_with.profile = "acp-a".to_owned();
                    let process = SessionProcess {
                        holder_id,
                        adapter_state,
                        runs_with: Some(runs_with),
                        stale: false,
                        replace_now: false,
                    };
                    let key = profiles.continuation_key(&profile_a);
                    harness_sessions::start_process(
                        tx,
                        &thread_id,
                        Some(&session_id),
                        &key,
                        &process,
                    )
                }
            })
            .unwrap();

        let models_a = vec![stead_harness::HarnessModel {
            id: "agent-a-model".to_owned(),
            name: "Agent A Model".to_owned(),
            description: None,
            effort_levels: None,
            default_effort: None,
        }];
        let event = Event::new(EventKind::ModelsChanged {
            models: models_a.clone(),
            default_model: Some("agent-a-model".to_owned()),
        });
        fixture
            .database
            .write({
                let thread_id = fixture.thread_id.clone();
                let profiles = source.current();
                move |tx| record_events(tx, &thread_id, &[event], false, &profiles, at(2_000))
            })
            .unwrap();

        // Must attribute to `acp-a` (the running process's profile), NOT `acp-b` (the Thread's new profile).
        let row_a = fixture
            .database
            .read(|conn| crate::database::model_lists::get(conn, "acp-a"))
            .unwrap();
        let row_b = fixture
            .database
            .read(|conn| crate::database::model_lists::get(conn, "acp-b"))
            .unwrap();
        assert_eq!(
            row_a.as_ref().and_then(|r| r.models.as_ref()),
            Some(&models_a)
        );
        assert!(
            row_b.is_none(),
            "old acp-a process must not overwrite acp-b's model list: {row_b:?}"
        );

        // If `runs_with.settings` no longer matches `acp-a`'s current settings (outdated process),
        // late `ModelsChanged` must NOT overwrite `acp-a`'s cache with the new fingerprint.
        fixture
            .database
            .write({
                let thread_id = fixture.thread_id.clone();
                let profiles = source.current();
                move |tx| {
                    let session = harness_sessions::current(tx, &thread_id)?;
                    let mut runs_with = session.process.unwrap().runs_with.unwrap();
                    runs_with.settings = "outdated-fingerprint".to_owned();
                    harness_sessions::set_runs_with(tx, &thread_id, &runs_with)?;
                    let stale_event = Event::new(EventKind::ModelsChanged {
                        models: vec![stead_harness::HarnessModel {
                            id: "stale-model".to_owned(),
                            name: "Stale".to_owned(),
                            description: None,
                            effort_levels: None,
                            default_effort: None,
                        }],
                        default_model: Some("stale-model".to_owned()),
                    });
                    record_events(tx, &thread_id, &[stale_event], false, &profiles, at(2_500))
                }
            })
            .unwrap();

        let row_a_after = fixture
            .database
            .read(|conn| crate::database::model_lists::get(conn, "acp-a"))
            .unwrap();
        assert_eq!(
            row_a_after.as_ref().and_then(|r| r.models.as_ref()),
            Some(&models_a),
            "outdated process must not overwrite acp-a's model list"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}
