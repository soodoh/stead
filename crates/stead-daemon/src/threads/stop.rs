//! Stop: ends what a Thread does, and everything that the Threads it launched do.

use stead_protocol::Timestamp;
use stead_protocol::request::{ErrorCode, Outcome, ResponseBody};
use stead_protocol::thread_log::{SteadReasonKind, ThreadId};

use super::stead_messages::forget_interrupted_turn;
use super::{index, messages, queue, refuse, unknown_thread};
use crate::database::stead_messages as db_stead_messages;
use crate::database::{WriteTx, harness_sessions, outbox, thread_queue, threads};
use crate::harnesses;
use crate::mapper::MappingState;
use crate::notifications::turns;
use crate::profile::Profiles;
use crate::usage_limits;

/// Answers `thread_stop`.
///
/// A Thread whose Background work has to end gets its Harness's process ended, since that ends all
/// of it whatever the Harness can do, and leaves no agent to start a Turn because of it. Claude
/// would start one for a Subagent that is stopped by itself. The next message resumes the session
/// in another process.
pub fn stop(
    tx: &mut WriteTx<'_>,
    thread_id: &ThreadId,
    profiles: &Profiles,
    now: Timestamp,
) -> rusqlite::Result<Outcome> {
    if threads::state(tx, thread_id)?.is_none() {
        return Ok(unknown_thread());
    }
    let mut has_stopped = false;
    if usage_limits::cancel(tx, thread_id, false, now)? {
        index::publish(tx, thread_id, profiles, now)?;
        has_stopped = true;
    }
    let mapping = harness_sessions::mapping(tx, thread_id)?;
    if mapping.is_working_visible() {
        queue::hold(tx, thread_id, now)?;
        forget_interrupted_turn(tx, thread_id)?;
        db_stead_messages::forget(tx, thread_id, &SteadReasonKind::UsageLimitReset)?;
        let cancelled_trust = crate::project_trust::cancel_thread(tx, thread_id, now)?;
        if messages::return_unread(tx, thread_id, now)?.is_working_visible() && !cancelled_trust {
            messages::interrupt_turn(tx, thread_id, now)?;
        }
        index::publish(tx, thread_id, profiles, now)?;
        has_stopped = true;
    } else if crate::project_trust::cancel_thread(tx, thread_id, now)? {
        queue::hold(tx, thread_id, now)?;
        index::publish(tx, thread_id, profiles, now)?;
        has_stopped = true;
    } else if mapping.has_background_work() {
        end_all(tx, thread_id, profiles, now)?;
        has_stopped = true;
    } else if mapping.is_scheduled_resume_suppressed()
        && hold_pending_after_probe(tx, thread_id, profiles, now)?
    {
        has_stopped = true;
    }
    let below = threads::delegated_below(tx, thread_id)?;
    for delegated in &below {
        if usage_limits::cancel(tx, delegated, false, now)? {
            index::publish(tx, delegated, profiles, now)?;
            has_stopped = true;
        }
        let mapping = harness_sessions::mapping(tx, delegated)?;
        if mapping.is_working_visible()
            || mapping.has_background_work()
            || mapping.has_open_requests()
        {
            end_all(tx, delegated, profiles, now)?;
            has_stopped = true;
        } else if mapping.is_scheduled_resume_suppressed()
            && hold_pending_after_probe(tx, delegated, profiles, now)?
        {
            has_stopped = true;
        }
    }
    if has_stopped {
        // An end that waits for what has just been stopped is no news either. Agents of the Thread's
        // own that a Stop during a Turn leaves running still are.
        for delegated in &below {
            turns::forget(tx, delegated)?;
        }
        if !harness_sessions::mapping(tx, thread_id)?.has_background_agents() {
            turns::forget(tx, thread_id)?;
        }
    }
    Ok(if has_stopped {
        Outcome::Result(ResponseBody::ThreadStopRequested)
    } else {
        refuse(
            ErrorCode::ThreadNotWorking,
            "neither the Thread nor any that it launched has anything to stop",
        )
    })
}

/// Holds any unheld user or Stead messages waiting behind an unwinding suppressed probe,
/// returning `true` if there was anything pending to stop.
fn hold_pending_after_probe(
    tx: &mut WriteTx<'_>,
    thread_id: &ThreadId,
    profiles: &Profiles,
    now: Timestamp,
) -> rusqlite::Result<bool> {
    let queue = thread_queue::get(tx, thread_id)?;
    if queue.held || (queue.messages.is_empty() && !db_stead_messages::any_waiting(tx, thread_id)?)
    {
        return Ok(false);
    }
    queue::hold(tx, thread_id, now)?;
    forget_interrupted_turn(tx, thread_id)?;
    db_stead_messages::forget(tx, thread_id, &SteadReasonKind::UsageLimitReset)?;
    index::publish(tx, thread_id, profiles, now)?;
    Ok(true)
}

/// Holds the Thread's queue, clears pending turn notifications, auto-resume notes, unsent
/// messages, and outbox, and marks its mapping state as stopping by the user.
pub(crate) fn prepare_end_all(
    tx: &mut WriteTx<'_>,
    thread_id: &ThreadId,
    now: Timestamp,
) -> rusqlite::Result<()> {
    queue::hold(tx, thread_id, now)?;
    turns::forget(tx, thread_id)?;
    forget_interrupted_turn(tx, thread_id)?;
    db_stead_messages::forget(tx, thread_id, &SteadReasonKind::UsageLimitReset)?;
    crate::project_trust::cancel_thread(tx, thread_id, now)?;
    messages::end_never_sent(tx, thread_id, now)?;
    outbox::clear(tx, thread_id)?;
    harness_sessions::update_mapping(tx, thread_id, MappingState::stop)
}

/// Ends everything that a Thread does, along with its Harness's process. The messages that the
/// agent hasn't read are over too, but one that is sent from now on goes to the next process.
pub(super) fn end_all(
    tx: &mut WriteTx<'_>,
    thread_id: &ThreadId,
    profiles: &Profiles,
    now: Timestamp,
) -> rusqlite::Result<()> {
    prepare_end_all(tx, thread_id, now)?;
    if harness_sessions::current(tx, thread_id)?.process.is_some() {
        // Its runner ends it.
        tx.wake_harness(thread_id);
        return Ok(());
    }
    harnesses::settle_stopped(tx, thread_id, profiles, now)
}
