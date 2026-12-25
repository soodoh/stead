//! External-writer detection and catch-up.
//!
//! Before every Turn and when a View of a Thread opens, Steady asks the session reader whether
//! the Thread's current Harness session grew past its last anchor. When it did, Steady imports
//! the new records into the Thread log as [`Origin::External`](stead_protocol::thread_log::Origin::External)
//! preceded by an [`ItemKind::ExternalCatchUp`](stead_protocol::thread_log::ItemKind::ExternalCatchUp)
//! item, advances the session's last anchor, clears any pending Claude Rewind cut so the next
//! Turn doesn't cut the imported Turns away, and marks any running headless process stale so its
//! runner replaces it at once without waiting for Background work.
//!
//! Sessions that another program moved to (such as Claude `/clear` or `/branch`, or pi `/new` or
//! `/fork`) are never followed: Steady checks only the current session id. Turns that Steady's
//! own live Harness process started itself (such as finished Background work or a scheduled
//! wake-up) arrive on the live wire and are not external.

use rusqlite::Connection;
use stead_harness::{
    Anchor, EventKind, GrowthCheck, NativeSessionId, ReaderError, SessionEvent, TurnCause,
};
use stead_protocol::thread_log::ThreadId;

use super::ingest::Ids;
use crate::connections::Clock;
use crate::database::thread_log::{self, NewEntry};
use crate::database::{Database, harness_sessions, outbox, threads};
use crate::mapper;
use crate::profile::{ContinuationKey, ProfileSource};

/// Whether checking a Thread's current Harness session found and recorded external writes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CatchUpOutcome {
    /// Nothing was imported: the Thread has no readable session or anchor, is in a Turn, is
    /// leaving its session, hasn't grown, or couldn't be read.
    NoChange,
    /// External records were imported into the Thread log, or the session's last anchor advanced
    /// past records that produced no items.
    CaughtUp,
}

/// What a read-only snapshot needs to check for external writes without holding the write lock.
struct Snapshot {
    session_index: u32,
    native_id: NativeSessionId,
    last_anchor: Anchor,
    continuation_key: Option<ContinuationKey>,
    profile: String,
    has_process: bool,
}

/// Checks whether `thread_id`'s current Harness session grew past its last anchor and, if so,
/// imports the new records and marks any running headless process stale.
///
/// File I/O runs outside SQLite transactions; the final write transaction re-verifies that the
/// Thread is still on the same session, at the same anchor, and between Turns before committing.
pub fn check_thread(
    database: &Database,
    profiles: &ProfileSource,
    clock: &Clock,
    thread_id: &ThreadId,
) -> rusqlite::Result<CatchUpOutcome> {
    let Some(snapshot) = database.read(|connection| read_snapshot(connection, thread_id))? else {
        return Ok(CatchUpOutcome::NoChange);
    };
    let current_profiles = profiles.current();
    let key = snapshot
        .continuation_key
        .clone()
        .unwrap_or_else(|| current_profiles.first_continuation_key());
    let Some(reader) = current_profiles.growth_reader(&key, &snapshot.profile) else {
        return Ok(CatchUpOutcome::NoChange);
    };

    let events = match reader.has_grown(&snapshot.native_id, &snapshot.last_anchor) {
        Ok(false) => return Ok(CatchUpOutcome::NoChange),
        Ok(true) => match reader.read(&snapshot.native_id, Some(&snapshot.last_anchor)) {
            Ok(events) => events,
            Err(ReaderError::AnchorNotFound(_)) => read_after_truncation(
                database,
                thread_id,
                snapshot.session_index,
                &*reader,
                &snapshot.native_id,
            )?,
            Err(error) => {
                log_reader_error(thread_id, &snapshot.native_id, &error);
                return Ok(CatchUpOutcome::NoChange);
            }
        },
        Err(ReaderError::AnchorNotFound(_)) => read_after_truncation(
            database,
            thread_id,
            snapshot.session_index,
            &*reader,
            &snapshot.native_id,
        )?,
        Err(error) => {
            log_reader_error(thread_id, &snapshot.native_id, &error);
            return Ok(CatchUpOutcome::NoChange);
        }
    };
    if events.is_empty() {
        return Ok(CatchUpOutcome::NoChange);
    }
    if snapshot.has_process && is_harness_initiated(&events) {
        return Ok(CatchUpOutcome::NoChange);
    }

    let now = (clock)();
    let thread_id = thread_id.clone();
    let expected_index = snapshot.session_index;
    let expected_native_id = snapshot.native_id;
    let expected_anchor = snapshot.last_anchor;
    database.write(move |tx| {
        if threads::get(tx, &thread_id)?.is_none()
            || threads::next_session(tx, &thread_id)?.is_some()
        {
            return Ok(CatchUpOutcome::NoChange);
        }
        let Some(session) = harness_sessions::current_optional(tx, &thread_id)? else {
            return Ok(CatchUpOutcome::NoChange);
        };
        if session.index != expected_index
            || session.native_id.as_ref() != Some(&expected_native_id)
            || session.last_anchor.as_ref() != Some(&expected_anchor)
        {
            return Ok(CatchUpOutcome::NoChange);
        }
        let state = harness_sessions::mapping(tx, &thread_id)?;
        let waiting = outbox::accepted(tx, &thread_id)?;
        if !state.is_between_turns(&waiting) {
            return Ok(CatchUpOutcome::NoChange);
        }
        if session.process.is_some() && is_harness_initiated(&events) {
            return Ok(CatchUpOutcome::NoChange);
        }

        let mut ids = Ids::new(now);
        let mapped = mapper::map_external_events(state, &events, now, || ids.next());
        ids.check()?;
        let has_entries = !mapped.entries.is_empty();
        if !has_entries && mapped.last_anchor.is_none() {
            return Ok(CatchUpOutcome::NoChange);
        }
        for entry in mapped.entries {
            let new_entry = NewEntry {
                timestamp: entry.timestamp,
                turn_id: entry.turn_id,
                body: entry.body,
            };
            thread_log::append(tx, &thread_id, new_entry)?;
        }
        if let Some(anchor) = &mapped.last_anchor {
            harness_sessions::set_last_anchor(tx, &thread_id, anchor)?;
        }
        if has_entries {
            if session.pending_rewind.is_some() {
                harness_sessions::set_pending_rewind(tx, &thread_id, None)?;
            }
            if session.process.is_some() {
                harness_sessions::mark_process_stale(tx, &thread_id)?;
            }
        }
        harness_sessions::set_mapping(tx, &thread_id, &mapped.state)?;
        Ok(CatchUpOutcome::CaughtUp)
    })
}

fn read_snapshot(
    connection: &Connection,
    thread_id: &ThreadId,
) -> rusqlite::Result<Option<Snapshot>> {
    let Some(thread) = threads::get(connection, thread_id)? else {
        return Ok(None);
    };
    if threads::next_session(connection, thread_id)?.is_some() {
        return Ok(None);
    }
    let Some(session) = harness_sessions::current_optional(connection, thread_id)? else {
        return Ok(None);
    };
    let (Some(native_id), Some(last_anchor)) = (session.native_id, session.last_anchor) else {
        return Ok(None);
    };
    let mapping = harness_sessions::mapping(connection, thread_id)?;
    let waiting = outbox::accepted(connection, thread_id)?;
    if !mapping.is_between_turns(&waiting) {
        return Ok(None);
    }
    Ok(Some(Snapshot {
        session_index: session.index,
        native_id,
        last_anchor,
        continuation_key: session.continuation_key,
        profile: thread.profile,
        has_process: session.process.is_some(),
    }))
}

/// Falls back to reading the whole session when the last known anchor is no longer present (for
/// example after Claude truncated the transcript in place), skipping through the last event whose
/// anchor is already recorded in the Thread log for this session.
fn read_after_truncation(
    database: &Database,
    thread_id: &ThreadId,
    session_index: u32,
    reader: &dyn GrowthCheck,
    native_id: &NativeSessionId,
) -> rusqlite::Result<Vec<SessionEvent>> {
    tracing::warn!(
        %thread_id,
        %native_id,
        "last session anchor is no longer in Harness storage; reading full session for catch-up"
    );
    let all = match reader.read(native_id, None) {
        Ok(events) => events,
        Err(error) => {
            log_reader_error(thread_id, native_id, &error);
            return Ok(Vec::new());
        }
    };
    if all.is_empty() {
        return Ok(Vec::new());
    }
    let known = database
        .read(|connection| thread_log::session_anchors(connection, thread_id, session_index))?;
    let start = all
        .iter()
        .rposition(|se| {
            se.event.scope.is_none()
                && se
                    .event
                    .anchor
                    .as_ref()
                    .is_some_and(|anchor| known.contains(&anchor.value))
        })
        .map_or(0, |last_known| last_known + 1);
    Ok(all.into_iter().skip(start).collect())
}

/// Whether events read from storage while Steady's own Harness process is alive represent a Turn
/// (or background-work completion) the Harness started itself rather than an external user prompt.
fn is_harness_initiated(events: &[SessionEvent]) -> bool {
    let has_external_prompt = events.iter().any(|se| {
        se.event.scope.is_none()
            && matches!(
                se.event.kind,
                EventKind::UserMessage { .. }
                    | EventKind::TurnStarted {
                        cause: TurnCause::Message
                    }
            )
    });
    if has_external_prompt {
        return false;
    }
    events.iter().any(|se| {
        se.event.scope.is_none()
            && matches!(
                se.event.kind,
                EventKind::TurnStarted {
                    cause: TurnCause::BackgroundWork { .. } | TurnCause::Harness
                } | EventKind::SubagentFinished { .. }
            )
    })
}

fn log_reader_error(thread_id: &ThreadId, native_id: &NativeSessionId, error: &ReaderError) {
    match error {
        ReaderError::SessionNotFound(_) => {
            tracing::debug!(%thread_id, %native_id, %error, "Harness session file not on disk");
        }
        _ => {
            tracing::warn!(%thread_id, %native_id, %error, "cannot check Harness session for external writes");
        }
    }
}
