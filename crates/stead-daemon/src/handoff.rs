//! Handoffs: starting a Thread's next Harness session when its current one can't be continued.
//!
//! Everything that needs a Handoff comes through [`start_session`]. So far the new session
//! starts with nothing: the digest of the Thread log that it is to be given, and the `handoff`
//! item that records it, are #188's. The session keeps that it [started](SessionStart::Handoff)
//! with one, and why. Until the Harness has started a Turn in it, the Handoff is still to come.

use stead_protocol::Timestamp;
use stead_protocol::thread_log::{HandoffReason, ThreadId};

use crate::database::harness_sessions::{self, SessionStart};
use crate::database::{WriteTx, threads};

/// Starts a Thread's next Harness session with a Handoff. The process of its current one must
/// have ended.
pub fn start_session(
    tx: &mut WriteTx<'_>,
    thread_id: &ThreadId,
    reason: HandoffReason,
    now: Timestamp,
) -> rusqlite::Result<()> {
    harness_sessions::begin(tx, thread_id, SessionStart::Handoff { reason }, now)
}

/// Starts the Harness session that a Thread was to get once the process of its current one had
/// ended, if any.
pub fn start_next_session(
    tx: &mut WriteTx<'_>,
    thread_id: &ThreadId,
    now: Timestamp,
) -> rusqlite::Result<()> {
    let Some(start) = threads::next_session(tx, thread_id)? else {
        return Ok(());
    };
    threads::set_next_session(tx, thread_id, None)?;
    match start {
        SessionStart::Handoff { reason } => start_session(tx, thread_id, reason, now),
        start => harness_sessions::begin(tx, thread_id, start, now),
    }
}
