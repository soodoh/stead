//! The Threads' Harness sessions: what Steady needs to resume each one, the mapper's state,
//! and the process that runs it, if one does. A Thread's current session is its last.
//!
//! The mapping state changes both when the Harness says something and when a request is
//! accepted, so nothing keeps a copy of it between transactions. The adapter's state changes
//! only with its process's runner, which does keep it in memory.

use rusqlite::{Connection, params};
use stead_harness::{NativeSessionId, StateBlob};
use stead_holder::paths::HolderId;
use stead_protocol::thread_log::ThreadId;

use super::holders::decode_id;
use super::{WriteTx, json};
use crate::mapper::{MappingState, SessionUpdate};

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
    /// The Harness's own id for it, once a process has been launched for it.
    pub native_id: Option<NativeSessionId>,
    /// Whether the Harness has started a Turn in it, so there is something to resume.
    pub resumable: bool,
    /// The process that runs it, unless that has ended.
    pub process: Option<SessionProcess>,
}

/// The process that runs a Harness session.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SessionProcess {
    /// The holder that owns it.
    pub holder_id: HolderId,
    /// The adapter's state at the holder's cursor.
    pub adapter_state: StateBlob,
}

/// Adds a Thread's next Harness session, which becomes its current one.
pub fn create(
    tx: &mut WriteTx<'_>,
    thread_id: &ThreadId,
    session_index: u32,
) -> rusqlite::Result<()> {
    tx.prepare_cached(
        "INSERT INTO harness_sessions (thread_id, session_index, mapping_state)
         VALUES (?1, ?2, ?3)",
    )?
    .execute(params![
        thread_id.as_str(),
        session_index,
        json::encode(&MappingState::new(session_index))?
    ])?;
    Ok(())
}

/// A Thread's current Harness session. It fails when there is no such Thread.
pub fn current(connection: &Connection, thread_id: &ThreadId) -> rusqlite::Result<HarnessSession> {
    connection
        .prepare_cached(current!(
            "SELECT native_id, resumable, holder_id, adapter_state FROM harness_sessions"
        ))?
        .query_row([thread_id.as_str()], |row| {
            let holder_id = row
                .get::<_, Option<String>>(2)?
                .map(|text| decode_id(text, 2))
                .transpose()?;
            let process = match holder_id {
                Some(holder_id) => Some(SessionProcess {
                    holder_id,
                    adapter_state: json::get(row, 3)?,
                }),
                None => None,
            };
            Ok(HarnessSession {
                native_id: row.get::<_, Option<String>>(0)?.map(NativeSessionId::new),
                resumable: row.get(1)?,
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

/// Records the process about to run a Thread's current Harness session, and the id the
/// session has from now on.
pub fn start_process(
    tx: &mut WriteTx<'_>,
    thread_id: &ThreadId,
    native_id: &NativeSessionId,
    process: &SessionProcess,
) -> rusqlite::Result<()> {
    tx.prepare_cached(current!(
        "UPDATE harness_sessions SET native_id = ?2, holder_id = ?3, adapter_state = ?4"
    ))?
    .execute(params![
        thread_id.as_str(),
        native_id.as_str(),
        process.holder_id.as_str(),
        json::encode(&process.adapter_state)?
    ])?;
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
        "UPDATE harness_sessions SET holder_id = NULL, adapter_state = NULL"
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
