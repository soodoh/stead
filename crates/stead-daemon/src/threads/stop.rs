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
        if messages::return_unread(tx, thread_id, now)?.is_working_visible() {
            messages::interrupt_turn(tx, thread_id, now)?;
        }
        index::publish(tx, thread_id, profiles, now)?;
        has_stopped = true;
    } else if mapping.has_background_work() {
        end_all(tx, thread_id, profiles, now)?;
        has_stopped = true;
    } else if mapping.is_scheduled_resume_suppressed() && has_pending_after_probe(tx, thread_id)? {
        queue::hold(tx, thread_id, now)?;
        db_stead_messages::forget(tx, thread_id, &SteadReasonKind::UsageLimitReset)?;
        index::publish(tx, thread_id, profiles, now)?;
        has_stopped = true;
    }
    for delegated in threads::delegated_below(tx, thread_id)? {
        if usage_limits::cancel(tx, &delegated, false, now)? {
            index::publish(tx, &delegated, profiles, now)?;
            has_stopped = true;
        }
        let mapping = harness_sessions::mapping(tx, &delegated)?;
        if mapping.is_working_visible()
            || mapping.has_background_work()
            || mapping.has_open_requests()
        {
            end_all(tx, &delegated, profiles, now)?;
            has_stopped = true;
        } else if mapping.is_scheduled_resume_suppressed()
            && has_pending_after_probe(tx, &delegated)?
        {
            queue::hold(tx, &delegated, now)?;
            db_stead_messages::forget(tx, &delegated, &SteadReasonKind::UsageLimitReset)?;
            index::publish(tx, &delegated, profiles, now)?;
            has_stopped = true;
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

/// Whether a Thread with an unwinding suppressed probe has an unheld user message or a pending
/// `UsageLimitReset` Stead message waiting to fire as soon as the probe finishes.
fn has_pending_after_probe(tx: &WriteTx<'_>, thread_id: &ThreadId) -> rusqlite::Result<bool> {
    let queue = thread_queue::get(tx, thread_id)?;
    let has_unheld_user_messages = !queue.held && !queue.messages.is_empty();
    let has_resume_stead = db_stead_messages::waiting(tx, thread_id)?
        .iter()
        .any(|msg| {
            msg.reasons
                .iter()
                .any(|reason| reason.kind == SteadReasonKind::UsageLimitReset)
        });
    Ok(has_unheld_user_messages || has_resume_stead)
}

/// Ends everything that a Thread does, along with its Harness's process. The messages that the
/// agent hasn't read are over too, but one that is sent from now on goes to the next process.
fn end_all(
    tx: &mut WriteTx<'_>,
    thread_id: &ThreadId,
    profiles: &Profiles,
    now: Timestamp,
) -> rusqlite::Result<()> {
    queue::hold(tx, thread_id, now)?;
    forget_interrupted_turn(tx, thread_id)?;
    db_stead_messages::forget(tx, thread_id, &SteadReasonKind::UsageLimitReset)?;
    messages::end_never_sent(tx, thread_id, now)?;
    outbox::clear(tx, thread_id)?;
    harness_sessions::update_mapping(tx, thread_id, MappingState::stop)?;
    if harness_sessions::current(tx, thread_id)?.process.is_some() {
        // Its runner ends it.
        tx.wake_harness(thread_id);
        return Ok(());
    }
    harnesses::settle_stopped(tx, thread_id, profiles, now)
}
