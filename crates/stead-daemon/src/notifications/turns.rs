//! When a completed Turn counts as finished, which is when the user is told.
//!
//! A Thread may go on by itself after its Turn has ended, so the end is held:
//!
//! - while Subagents or other agent work run in the background, or a Delegated thread hasn't
//!   finished its task. Commands and monitors don't hold it;
//! - then for [`GRACE`] more, in which the Harness may start a Turn for what came of it, or the
//!   Thread be sent the results.
//!
//! A new Turn takes the place of the held one, and its own end is judged alike. The wait also counts
//! from an agent that ended just before the Turn did. An end that nothing holds goes out at once.
//!
//! A Delegated thread's end is its parent's business, so nobody is told of it. Here it only marks
//! the task as done, after the same wait, for which every kind of Background work counts. What the
//! owner has it do after that is like any other Thread's work.
//!
//! All of it is in the database, so it goes on after a restart.

use std::time::Duration;

use rusqlite::Connection;
use stead_protocol::Timestamp;
use stead_protocol::thread::{ThreadParent, ThreadState};
use stead_protocol::thread_log::{ThreadId, TurnId};

use super::NotificationFact;
use crate::database::turn_ends::{self, TurnEnd};
use crate::database::{WriteTx, harness_sessions, stead_messages, thread_queue, threads};
use crate::usage_limits::after;

/// How long the Harness has to start a Turn once nothing holds the last one's end any more.
pub const GRACE: Duration = Duration::from_secs(10);

/// A Turn started, by a message of the owner's or not. The end of the one before no longer matters.
pub(crate) fn started(
    tx: &mut WriteTx<'_>,
    thread_id: &ThreadId,
    by_owner: bool,
) -> rusqlite::Result<()> {
    let end = turn_ends::get(tx, thread_id)?;
    let mut started = end.without_turn();
    if by_owner {
        // A Turn that the Harness or Stead starts goes on with what the last one was for.
        started.for_owner = end.task_done;
    }
    if started != end {
        turn_ends::set(tx, thread_id, &started)?;
    }
    Ok(())
}

/// The last agent that ran in the background ended, in a Turn or after it. The Harness may start a
/// Turn for that.
pub(crate) fn agents_ended(
    tx: &mut WriteTx<'_>,
    thread_id: &ThreadId,
    now: Timestamp,
) -> rusqlite::Result<()> {
    let mut end = turn_ends::get(tx, thread_id)?;
    end.agents_ended_at = Some(now);
    turn_ends::set(tx, thread_id, &end)
}

/// A Turn ended, and wasn't interrupted and didn't fail. `has_agents` says whether agents work on in
/// the background.
///
/// What holds the end is noted right away. It may be over by the time that [`settle`] looks, such as
/// when Steady reads both after a restart.
pub(crate) fn completed(
    tx: &mut WriteTx<'_>,
    thread_id: &ThreadId,
    turn_id: TurnId,
    has_agents: bool,
    now: Timestamp,
) -> rusqlite::Result<()> {
    let mut end = turn_ends::get(tx, thread_id)?;
    end.turn_id = Some(turn_id);
    let grace_from = if is_delegated(tx, thread_id)? && !end.for_owner {
        Some(now)
    } else {
        end.agents_ended_at
    };
    end.due_at = grace_from
        .map(|from| after(from, GRACE))
        .filter(|due_at| *due_at > now);
    end.held = end.due_at.is_some() || has_agents || awaits_delegated(tx, thread_id)?;
    turn_ends::set(tx, thread_id, &end)
}

/// Something else came of the last Turn's end, so it needs no telling.
pub(crate) fn forget(tx: &mut WriteTx<'_>, thread_id: &ThreadId) -> rusqlite::Result<()> {
    let end = turn_ends::get(tx, thread_id)?;
    if end.turn_id.is_none() {
        return Ok(());
    }
    turn_ends::set(tx, thread_id, &end.without_turn())
}

/// The user archived the Thread, which marks it as done, and with it a Delegated thread's task.
pub(crate) fn archived(tx: &mut WriteTx<'_>, thread_id: &ThreadId) -> rusqlite::Result<()> {
    let mut end = turn_ends::get(tx, thread_id)?.without_turn();
    end.task_done |= is_delegated(tx, thread_id)?;
    turn_ends::set(tx, thread_id, &end)
}

/// Emits [`NotificationFact::TurnFinished`] for each Turn whose end nothing holds any more, and
/// returns when to look again, if a wait is under way. Until then, only a change to a Thread can
/// make a difference.
pub(crate) fn settle(tx: &mut WriteTx<'_>, now: Timestamp) -> rusqlite::Result<Option<Timestamp>> {
    let mut next: Option<Timestamp> = None;
    let mut is_any_done = true;
    // A Delegated thread that is done can release its parent, whose wait then starts.
    while std::mem::take(&mut is_any_done) {
        next = None;
        for (thread_id, end) in turn_ends::pending(tx)? {
            match settle_one(tx, &thread_id, end, now)? {
                Settled::Held => {}
                Settled::Waits(due_at) => next = Some(next.map_or(due_at, |it| it.min(due_at))),
                Settled::Done => is_any_done = true,
            }
        }
    }
    Ok(next)
}

enum Settled {
    Held,
    Waits(Timestamp),
    Done,
}

fn settle_one(
    tx: &mut WriteTx<'_>,
    thread_id: &ThreadId,
    mut end: TurnEnd,
    now: Timestamp,
) -> rusqlite::Result<Settled> {
    let mapping = harness_sessions::mapping(tx, thread_id)?;
    // The next Turn is about to start, and takes this one's place.
    if mapping.is_working() {
        return Ok(Settled::Held);
    }
    let is_task = is_delegated(tx, thread_id)? && !end.for_owner;
    let works_on = if is_task {
        mapping.has_background_work()
    } else {
        mapping.has_background_agents()
    };
    if works_on || awaits_delegated(tx, thread_id)? {
        if !end.held || end.due_at.is_some() {
            end.held = true;
            end.due_at = None;
            turn_ends::set(tx, thread_id, &end)?;
        }
        return Ok(Settled::Held);
    }
    if end.held {
        let due_at = match end.due_at {
            Some(due_at) => due_at,
            None => {
                let due_at = after(now, GRACE);
                end.due_at = Some(due_at);
                turn_ends::set(tx, thread_id, &end)?;
                due_at
            }
        };
        if due_at > now {
            return Ok(Settled::Waits(due_at));
        }
    }
    let mut told = end.without_turn();
    told.task_done |= is_task;
    turn_ends::set(tx, thread_id, &told)?;
    if let Some(turn_id) = end.turn_id
        && !is_task
    {
        tx.notify(NotificationFact::TurnFinished {
            thread_id: thread_id.clone(),
            turn_id,
            still_running: mapping.still_running(),
            at: now,
        });
    }
    Ok(Settled::Done)
}

fn is_delegated(connection: &Connection, thread_id: &ThreadId) -> rusqlite::Result<bool> {
    let thread = threads::get(connection, thread_id)?;
    let parent = thread.and_then(|thread| thread.parent);
    Ok(matches!(
        parent.as_deref(),
        Some(ThreadParent::Delegated { .. })
    ))
}

/// Whether a Thread that this one delegated to hasn't finished its task.
///
/// One whose last Turn failed or was stopped has nothing more to come by itself, so it holds nobody
/// up, and neither does one that is archived. One that works on for the owner is done with its task.
fn awaits_delegated(connection: &Connection, thread_id: &ThreadId) -> rusqlite::Result<bool> {
    for child in threads::delegated_by(connection, thread_id)? {
        if threads::is_archived(connection, &child)? {
            continue;
        }
        let end = turn_ends::get(connection, &child)?;
        if end.task_done {
            continue;
        }
        if end.turn_id.is_some() || is_at_work(connection, &child)? {
            return Ok(true);
        }
    }
    Ok(false)
}

fn is_at_work(connection: &Connection, thread_id: &ThreadId) -> rusqlite::Result<bool> {
    if threads::state(connection, thread_id)? == Some(ThreadState::SetupFailed) {
        return Ok(false);
    }
    let mapping = harness_sessions::mapping(connection, thread_id)?;
    if mapping.is_working() || mapping.has_blocking_request() {
        return Ok(true);
    }
    let queue = thread_queue::get(connection, thread_id)?;
    Ok(!queue.held
        && (!queue.messages.is_empty() || stead_messages::any_waiting(connection, thread_id)?))
}
