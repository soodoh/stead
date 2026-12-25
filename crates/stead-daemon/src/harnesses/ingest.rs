//! The ingest transaction. Everything a batch changed commits at once: the Thread log
//! entries, the mapper's and the adapter's state, how far the spool has been read, and the
//! outbox. So wherever Steady stops, the next one goes on from exactly there.

use std::io;

use stead_harness::{Anchor, CommandId, Event, EventKind, ExitRequest, StateBlob, SwitchCause};
use stead_holder::paths::HolderId;
use stead_holder::spool::Seq;
use stead_protocol::thread::ThreadState;
use stead_protocol::thread_log::{InterruptReason, ThreadId, TurnOutcome};
use stead_protocol::{Timestamp, Ulid};

use super::Context;
use crate::database::holders::{self, HolderState};
use crate::database::outbox::{self, Input, Keep};
use crate::database::thread_log::{self, NewEntry};
use crate::database::{WriteTx, harness_sessions, threads};
use crate::mapper::{self, MappedEntry, MappingState};
use crate::{handoff, random};

/// How a batch changed a session's pending Claude Rewind cut.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PendingRewindChange {
    /// The adapter's pending Rewind cut did not change during this batch.
    Unchanged,
    /// The adapter staged or updated a pending Rewind cut.
    Set(Anchor),
    /// The adapter settled or cancelled its pending Rewind cut.
    Cleared,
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
    /// What the adapter wants written.
    pub inputs: Vec<Input>,
    /// The adapter's state after all of it.
    pub adapter_state: StateBlob,
    /// Change to a Claude pending Rewind cut during this batch.
    pub pending_rewind: PendingRewindChange,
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
    /// Steady ended it between two Turns, for another process to take its place. It was given
    /// nothing that it didn't finish, so its Thread's messages go to the next one as if it had
    /// never been.
    Replaced,
    /// Its holder went away first, or Steady could no longer go on with it.
    HolderLost,
    /// It couldn't be started.
    NeverStarted,
    /// Steady never recorded that it had started, and its holder isn't there. It was sent
    /// nothing, so its Thread's messages go to the next process as if it had never been.
    NeverCameUp,
}

/// Commits a batch from the process that `holder_id` holds.
pub fn apply(
    tx: &mut WriteTx<'_>,
    thread_id: &ThreadId,
    holder_id: &HolderId,
    batch: &Batch,
    now: Timestamp,
) -> rusqlite::Result<()> {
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
    record_events(tx, thread_id, &batch.events, batch.saves_session, now)?;
    match &batch.pending_rewind {
        PendingRewindChange::Unchanged => {}
        PendingRewindChange::Set(cut) => {
            harness_sessions::set_pending_rewind(tx, thread_id, Some(cut))?;
        }
        PendingRewindChange::Cleared => {
            harness_sessions::set_pending_rewind(tx, thread_id, None)?;
        }
    }
    if let Some(end) = batch.end {
        settle(tx, thread_id, Some(holder_id), end, None, now)?;
    }
    Ok(())
}

/// Appends what a batch's `events` map to, and records what they change on the current Harness
/// session. `saves_session` tells whether a `TurnStarted` means the Harness has a session to
/// resume.
pub fn record_events(
    tx: &mut WriteTx<'_>,
    thread_id: &ThreadId,
    events: &[Event],
    saves_session: bool,
    now: Timestamp,
) -> rusqlite::Result<()> {
    if events.is_empty() {
        return Ok(());
    }
    let mut state = harness_sessions::mapping(tx, thread_id)?;
    let mut ids = Ids::new(now);
    for event in events {
        let mapped = mapper::map_event(state, event, || ids.next());
        state = mapped.state;
        append(tx, thread_id, mapped.entries, now)?;
        if let Some(update) = mapped.session {
            harness_sessions::report(tx, thread_id, &update)?;
        }
        match &event.kind {
            EventKind::TurnStarted { .. } if saves_session => {
                harness_sessions::set_resumable(tx, thread_id)?;
            }
            EventKind::SessionSwitched { to, cause, .. } if *cause != SwitchCause::Fork => {
                harness_sessions::follow(tx, thread_id, to, state.is_in_turn())?;
            }
            _ => {}
        }
        if event.scope.is_none()
            && let Some(anchor) = &event.anchor
        {
            harness_sessions::set_last_anchor(tx, thread_id, anchor)?;
        }
    }
    ids.check()?;
    save(tx, thread_id, &state)
}

/// Commits the end of a process that can't say so itself.
pub fn end_process(
    context: &Context,
    thread_id: &ThreadId,
    holder_id: HolderId,
    end: ProcessEnd,
) -> rusqlite::Result<()> {
    let now = (context.clock)();
    let thread_id = thread_id.clone();
    context
        .database
        .write(move |tx| settle(tx, &thread_id, Some(&holder_id), end, None, now))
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
    let thread_id = thread_id.clone();
    context.database.write(move |tx| {
        let (holder_id, end) = (holder_id.as_ref(), ProcessEnd::NeverStarted);
        settle(tx, &thread_id, holder_id, end, Some(&problem), now)
    })
}

/// Settles everything that waited for a process that has ended.
fn settle(
    tx: &mut WriteTx<'_>,
    thread_id: &ThreadId,
    holder_id: Option<&HolderId>,
    end: ProcessEnd,
    problem: Option<&str>,
    now: Timestamp,
) -> rusqlite::Result<()> {
    let lost = TurnOutcome::Interrupted {
        reason: InterruptReason::HolderLost,
    };
    let (holder_state, keep, outcome) = match end {
        ProcessEnd::Exited => (HolderState::Exited, Keep::Unwritten, TurnOutcome::Failed),
        ProcessEnd::Replaced => (HolderState::Exited, Keep::Everything, TurnOutcome::Failed),
        ProcessEnd::HolderLost => (HolderState::Lost, Keep::Unsent, lost),
        ProcessEnd::NeverCameUp => (HolderState::Lost, Keep::Everything, lost),
        ProcessEnd::NeverStarted => (HolderState::Lost, Keep::Nothing, TurnOutcome::Failed),
    };
    if let Some(holder_id) = holder_id {
        holders::ended(tx, holder_id, holder_state)?;
    }
    harness_sessions::end_process(tx, thread_id)?;
    let kept = outbox::settle(tx, thread_id, keep)?;
    let state = harness_sessions::mapping(tx, thread_id)?;
    let mut ids = Ids::new(now);
    let mapped = mapper::process_ended(state, outcome, &kept, problem, || ids.next());
    ids.check()?;
    append(tx, thread_id, mapped.entries, now)?;
    save(tx, thread_id, &mapped.state)?;
    handoff::start_next_session(tx, thread_id, now)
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

/// Saves the mapper's state, and what the Thread is doing by it.
fn save(tx: &mut WriteTx<'_>, thread_id: &ThreadId, state: &MappingState) -> rusqlite::Result<()> {
    harness_sessions::set_mapping(tx, thread_id, state)?;
    let state = if state.is_working() {
        ThreadState::Working
    } else {
        ThreadState::Idle
    };
    threads::set_state(tx, thread_id, state)
}

/// Fresh ids for the mapper, which can't take a failure to make one. The transaction checks
/// for it afterwards, and rolls back.
pub(super) struct Ids {
    now: Timestamp,
    failure: Option<io::Error>,
}

impl Ids {
    pub(super) fn new(now: Timestamp) -> Self {
        Self { now, failure: None }
    }

    pub(super) fn next(&mut self) -> Ulid {
        random::ulid(self.now).unwrap_or_else(|error| {
            self.failure = Some(error);
            Ulid::from_u128(0)
        })
    }

    pub(super) fn check(self) -> rusqlite::Result<()> {
        match self.failure {
            Some(error) => Err(rusqlite::Error::ToSqlConversionFailure(Box::new(error))),
            None => Ok(()),
        }
    }
}
