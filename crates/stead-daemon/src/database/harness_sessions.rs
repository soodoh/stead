//! The Threads' Harness sessions: what Steady needs to resume each one, the mapper's state,
//! and the process that runs it, if one does. A Thread's current session is its last.
//!
//! Only the current session has a process, so a Thread gets its next one once the process of the
//! current one has ended. The exception is a Harness that moves to another session by itself,
//! which takes its process [along](follow).
//!
//! The mapping state changes both when the Harness says something and when a request is
//! accepted, so nothing keeps a copy of it between transactions. The adapter's state changes
//! only with its process's runner, which does keep it in memory.

use rusqlite::{Connection, params};
use serde::{Deserialize, Serialize};
use stead_harness::{Capabilities, NativeSessionId, StateBlob};
use stead_holder::paths::HolderId;
use stead_protocol::Timestamp;
use stead_protocol::thread_log::{HandoffReason, ThreadId};

use super::holders::decode_id;
use super::{WriteTx, json, thread_log, threads};
use crate::harnesses::replacement::RunsWith;
use crate::mapper::{MappingState, SessionUpdate};
use crate::profile::ContinuationKey;

/// Selects the current Harness session of the Thread `?1`.
macro_rules! current {
    ($statement:literal) => {
        concat!(
            $statement,
            " WHERE thread_id = ?1 AND session_index =
             (SELECT max(session_index) FROM harness_sessions WHERE thread_id = ?1)"
        )
    };
}

/// A Harness session.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HarnessSession {
    /// Its place among the Thread's Harness sessions, from 0.
    pub index: u32,
    /// How it started, unless it is the Thread's first.
    pub start: Option<SessionStart>,
    /// The Harness's own id for it, once it is known.
    pub native_id: Option<NativeSessionId>,
    /// Whether the Harness has started a Turn in it, so there is something to resume.
    pub resumable: bool,
    /// The Harness and home directory it was last launched with. It is `None` until then, and for
    /// a session from before these were kept.
    pub continuation_key: Option<ContinuationKey>,
    /// What it supports, as the Harness last reported.
    pub capabilities: Option<Capabilities>,
    /// The process that runs it, unless that has ended.
    pub process: Option<SessionProcess>,
}

/// How a Thread's Harness session started, other than its first.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum SessionStart {
    /// As a Fresh session, with nothing of what came before.
    Fresh,
    /// With a Handoff.
    Handoff {
        /// Why the session before couldn't go on.
        reason: HandoffReason,
    },
    /// The Harness moved to it by itself, such as for a command of its own.
    Harness,
}

/// The process that runs a Harness session.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SessionProcess {
    /// The holder that owns it.
    pub holder_id: HolderId,
    /// The adapter's state at the holder's cursor.
    pub adapter_state: StateBlob,
    /// What it runs with. A process from before this was kept has none.
    pub runs_with: Option<RunsWith>,
}

/// Adds a Thread's first Harness session.
pub fn create_first(tx: &mut WriteTx<'_>, thread_id: &ThreadId) -> rusqlite::Result<()> {
    insert(tx, thread_id, None, &MappingState::new(0))
}

/// Adds a Thread's next Harness session, which becomes its current one, and takes over the
/// messages that wait for a process. The process of the last one must have ended.
pub fn begin(
    tx: &mut WriteTx<'_>,
    thread_id: &ThreadId,
    start: SessionStart,
    now: Timestamp,
) -> rusqlite::Result<()> {
    let state = mapping(tx, thread_id)?.into_next_session();
    insert(tx, thread_id, Some(start), &state)?;
    take_waiting_messages(tx, thread_id, &state, now)
}

/// Has the messages that still wait belong to the session that `state` is for, wherever they were
/// to go when they were sent.
fn take_waiting_messages(
    tx: &mut WriteTx<'_>,
    thread_id: &ThreadId,
    state: &MappingState,
    now: Timestamp,
) -> rusqlite::Result<()> {
    for item_id in state.accepted_items() {
        thread_log::move_to_session(tx, thread_id, item_id, state.session_index(), now)?;
    }
    Ok(())
}

/// Has a Thread go on in its current Harness session after all, instead of the next one it was
/// about to leave for.
pub fn stay(tx: &mut WriteTx<'_>, thread_id: &ThreadId, now: Timestamp) -> rusqlite::Result<()> {
    threads::set_next_session(tx, thread_id, None)?;
    let state = mapping(tx, thread_id)?;
    take_waiting_messages(tx, thread_id, &state, now)
}

fn insert(
    tx: &mut WriteTx<'_>,
    thread_id: &ThreadId,
    start: Option<SessionStart>,
    state: &MappingState,
) -> rusqlite::Result<()> {
    tx.prepare_cached(
        "INSERT INTO harness_sessions (thread_id, session_index, start, mapping_state)
         VALUES (?1, ?2, ?3, ?4)",
    )?
    .execute(params![
        thread_id.as_str(),
        state.session_index(),
        json::encode_optional(start.as_ref())?,
        json::encode(state)?
    ])?;
    Ok(())
}

/// Follows a Thread's Harness to the session `native_id`, which it moved to by itself. That
/// becomes the Thread's current one, and the process now runs it. There is something to resume in
/// it already when that was `in_turn`.
///
/// The caller [saves](set_mapping) the mapper's state for it.
pub fn follow(
    tx: &mut WriteTx<'_>,
    thread_id: &ThreadId,
    native_id: &NativeSessionId,
    in_turn: bool,
) -> rusqlite::Result<()> {
    tx.prepare_cached(current!(
        "INSERT INTO harness_sessions
         (thread_id, session_index, start, native_id, resumable, harness_version, capabilities,
          mapping_state, holder_id, adapter_state, continuation_key, runs_with)
         SELECT thread_id, session_index + 1, ?2, ?3, ?4, harness_version, capabilities,
             mapping_state, holder_id, adapter_state, continuation_key, runs_with
         FROM harness_sessions"
    ))?
    .execute(params![
        thread_id.as_str(),
        json::encode(&SessionStart::Harness)?,
        native_id.as_str(),
        in_turn
    ])?;
    tx.prepare_cached(
        "UPDATE harness_sessions
         SET holder_id = NULL, adapter_state = NULL, runs_with = NULL
         WHERE thread_id = ?1 AND session_index <
         (SELECT max(session_index) FROM harness_sessions WHERE thread_id = ?1)",
    )?
    .execute([thread_id.as_str()])?;
    Ok(())
}

/// A Thread's current Harness session. It fails when there is no such Thread.
pub fn current(connection: &Connection, thread_id: &ThreadId) -> rusqlite::Result<HarnessSession> {
    connection
        .prepare_cached(current!(
            "SELECT session_index, start, native_id, resumable, continuation_key, capabilities,
                 holder_id, adapter_state, runs_with
             FROM harness_sessions"
        ))?
        .query_row([thread_id.as_str()], |row| {
            let holder_id = row
                .get::<_, Option<String>>(6)?
                .map(|text| decode_id(text, 6))
                .transpose()?;
            let process = match holder_id {
                Some(holder_id) => Some(SessionProcess {
                    holder_id,
                    adapter_state: json::get(row, 7)?,
                    runs_with: json::get_optional(row, 8)?,
                }),
                None => None,
            };
            Ok(HarnessSession {
                index: row.get(0)?,
                start: json::get_optional(row, 1)?,
                native_id: row.get::<_, Option<String>>(2)?.map(NativeSessionId::new),
                resumable: row.get(3)?,
                continuation_key: json::get_optional(row, 4)?,
                capabilities: json::get_optional(row, 5)?,
                process,
            })
        })
}

/// The mapper's state for a Thread's current Harness session.
pub fn mapping(connection: &Connection, thread_id: &ThreadId) -> rusqlite::Result<MappingState> {
    connection
        .prepare_cached(current!("SELECT mapping_state FROM harness_sessions"))?
        .query_row([thread_id.as_str()], |row| json::get(row, 0))
}

/// Replaces the mapper's state for a Thread's current Harness session.
pub fn set_mapping(
    tx: &mut WriteTx<'_>,
    thread_id: &ThreadId,
    state: &MappingState,
) -> rusqlite::Result<()> {
    tx.prepare_cached(current!("UPDATE harness_sessions SET mapping_state = ?2"))?
        .execute(params![thread_id.as_str(), json::encode(state)?])?;
    Ok(())
}

/// Changes the mapper's state for a Thread's current Harness session.
pub fn update_mapping(
    tx: &mut WriteTx<'_>,
    thread_id: &ThreadId,
    change: impl FnOnce(&mut MappingState),
) -> rusqlite::Result<()> {
    let mut state = mapping(tx, thread_id)?;
    change(&mut state);
    set_mapping(tx, thread_id, &state)
}

/// Records the process about to run a Thread's current Harness session, with the Continuation
/// key it is launched with. `native_id` is the id the session has from now on, unless the
/// Harness is to choose it.
pub fn start_process(
    tx: &mut WriteTx<'_>,
    thread_id: &ThreadId,
    native_id: Option<&NativeSessionId>,
    continuation_key: &ContinuationKey,
    process: &SessionProcess,
) -> rusqlite::Result<()> {
    // What it supports is known again once the Harness says so.
    tx.prepare_cached(current!(
        "UPDATE harness_sessions
         SET native_id = ?2, continuation_key = ?3, capabilities = NULL, holder_id = ?4,
             adapter_state = ?5, runs_with = ?6"
    ))?
    .execute(params![
        thread_id.as_str(),
        native_id.map(NativeSessionId::as_str),
        json::encode(continuation_key)?,
        process.holder_id.as_str(),
        json::encode(&process.adapter_state)?,
        json::encode_optional(process.runs_with.as_ref())?
    ])?;
    Ok(())
}

/// What the process of a Thread's current Harness session runs with, if one runs and that was
/// kept.
pub fn runs_with(
    connection: &Connection,
    thread_id: &ThreadId,
) -> rusqlite::Result<Option<RunsWith>> {
    connection
        .prepare_cached(current!("SELECT runs_with FROM harness_sessions"))?
        .query_row([thread_id.as_str()], |row| json::get_optional(row, 0))
}

/// Records what the process of a Thread's current Harness session runs with, once it has been
/// told of a change.
pub fn set_runs_with(
    tx: &mut WriteTx<'_>,
    thread_id: &ThreadId,
    runs_with: &RunsWith,
) -> rusqlite::Result<()> {
    tx.prepare_cached(current!("UPDATE harness_sessions SET runs_with = ?2"))?
        .execute(params![thread_id.as_str(), json::encode(runs_with)?])?;
    Ok(())
}

/// Gives the profile `from` its new slug `to` in what every process runs with, so that the new
/// name replaces none.
pub fn rename_profile(tx: &mut WriteTx<'_>, from: &str, to: &str) -> rusqlite::Result<()> {
    tx.prepare_cached(
        "UPDATE harness_sessions SET runs_with = json_set(runs_with, '$.profile', ?2)
         WHERE runs_with ->> '$.profile' = ?1",
    )?
    .execute([from, to])?;
    Ok(())
}

/// Replaces the adapter's state for the process of a Thread's current Harness session.
pub fn set_adapter_state(
    tx: &mut WriteTx<'_>,
    thread_id: &ThreadId,
    state: &StateBlob,
) -> rusqlite::Result<()> {
    tx.prepare_cached(current!("UPDATE harness_sessions SET adapter_state = ?2"))?
        .execute(params![thread_id.as_str(), json::encode(state)?])?;
    Ok(())
}

/// Records that the process of a Thread's current Harness session has ended.
pub fn end_process(tx: &mut WriteTx<'_>, thread_id: &ThreadId) -> rusqlite::Result<()> {
    tx.prepare_cached(current!(
        "UPDATE harness_sessions
         SET holder_id = NULL, adapter_state = NULL, runs_with = NULL"
    ))?
    .execute([thread_id.as_str()])?;
    Ok(())
}

/// Records what a Thread's current Harness session reported about itself.
pub fn report(
    tx: &mut WriteTx<'_>,
    thread_id: &ThreadId,
    update: &SessionUpdate,
) -> rusqlite::Result<()> {
    tx.prepare_cached(current!(
        "UPDATE harness_sessions SET native_id = ?2, harness_version = ?3, capabilities = ?4"
    ))?
    .execute(params![
        thread_id.as_str(),
        update.native_session_id.as_str(),
        update.harness_version,
        json::encode(&update.capabilities)?
    ])?;
    Ok(())
}

/// Records that a Thread's current Harness session has something to resume.
pub fn set_resumable(tx: &mut WriteTx<'_>, thread_id: &ThreadId) -> rusqlite::Result<()> {
    tx.prepare_cached(current!("UPDATE harness_sessions SET resumable = 1"))?
        .execute([thread_id.as_str()])?;
    Ok(())
}
