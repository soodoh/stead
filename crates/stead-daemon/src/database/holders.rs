//! The holder registry: every holder process Steady started, and how far each one's spool
//! has been read. A row is committed before its holder is started, so Steady never has a
//! holder it doesn't know of.

use std::path::Path;

use rusqlite::{Connection, OptionalExtension, params};
use serde::{Deserialize, Serialize};
use stead_holder::paths::{HolderId, HolderPaths};
use stead_holder::spool::Seq;
use stead_protocol::thread_log::ThreadId;

use super::thread_log::{from_sql, to_sql};
use super::{WriteTx, json};

/// What a holder holds.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HolderKind {
    /// The stdio pipes of a headless Harness process.
    Pipe,
}

/// What has become of a holder.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HolderState {
    /// Steady is about to start it, or was when it crashed.
    Spawning,
    /// It has started.
    Running,
    /// Its process exited, and everything it spooled has been read.
    Exited,
    /// It never started, or went away before its process was known to have exited.
    Lost,
}

/// A holder.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Holder {
    /// Its id.
    pub id: HolderId,
    /// What it holds.
    pub kind: HolderKind,
    /// The Thread whose Harness it holds.
    pub thread_id: ThreadId,
    /// Its socket and its spool.
    pub paths: HolderPaths,
    /// Its process id, if it is known to have started.
    pub pid: Option<u32>,
    /// The holder protocol version it speaks, if it has answered.
    pub protocol_version: Option<u32>,
    /// What has become of it.
    pub state: HolderState,
    /// The seq of the last spool record whose effects are in the database.
    pub cursor: Seq,
}

/// Adds a holder.
pub fn insert(tx: &mut WriteTx<'_>, holder: &Holder) -> rusqlite::Result<()> {
    // A holder can't be started on paths that aren't UTF-8, so it doesn't matter if they
    // are changed here.
    let text = |path: &Path| path.to_string_lossy().into_owned();
    tx.prepare_cached(
        "INSERT INTO holders
         (id, kind, owner_kind, owner_id, socket, spool, pid, protocol_version, state, cursor)
         VALUES (?1, ?2, 'thread', ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
    )?
    .execute(params![
        holder.id.as_str(),
        json::encode(&holder.kind)?,
        holder.thread_id.as_str(),
        text(&holder.paths.socket),
        text(&holder.paths.spool),
        holder.pid,
        holder.protocol_version,
        json::encode(&holder.state)?,
        to_sql(holder.cursor),
    ])?;
    Ok(())
}

/// The holder with this id, if there is one.
pub fn get(connection: &Connection, id: &HolderId) -> rusqlite::Result<Option<Holder>> {
    connection
        .prepare_cached(
            "SELECT kind, owner_id, socket, spool, pid, protocol_version, state, cursor
             FROM holders WHERE id = ?1 AND owner_kind = 'thread'",
        )?
        .query_row([id.as_str()], |row| {
            Ok(Holder {
                id: id.clone(),
                kind: json::get(row, 0)?,
                thread_id: ThreadId::new(row.get::<_, String>(1)?),
                paths: HolderPaths::new(row.get::<_, String>(2)?, row.get::<_, String>(3)?),
                pid: row.get(4)?,
                protocol_version: row.get(5)?,
                state: json::get(row, 6)?,
                cursor: from_sql(row.get(7)?),
            })
        })
        .optional()
}

/// Records that a holder has started, with its process id.
pub fn started(tx: &mut WriteTx<'_>, id: &HolderId, pid: u32) -> rusqlite::Result<()> {
    tx.prepare_cached("UPDATE holders SET state = ?2, pid = ?3 WHERE id = ?1")?
        .execute(params![
            id.as_str(),
            json::encode(&HolderState::Running)?,
            pid
        ])?;
    Ok(())
}

/// Records that a holder has answered, so it has started, and the protocol version it speaks.
pub fn answered(
    tx: &mut WriteTx<'_>,
    id: &HolderId,
    protocol_version: u32,
) -> rusqlite::Result<()> {
    tx.prepare_cached("UPDATE holders SET state = ?2, protocol_version = ?3 WHERE id = ?1")?
        .execute(params![
            id.as_str(),
            json::encode(&HolderState::Running)?,
            protocol_version
        ])?;
    Ok(())
}

/// Records that a holder has ended, and how.
pub fn ended(tx: &mut WriteTx<'_>, id: &HolderId, state: HolderState) -> rusqlite::Result<()> {
    tx.prepare_cached("UPDATE holders SET state = ?2 WHERE id = ?1")?
        .execute(params![id.as_str(), json::encode(&state)?])?;
    Ok(())
}

/// Records how far a holder's spool has been read.
pub fn set_cursor(tx: &mut WriteTx<'_>, id: &HolderId, cursor: Seq) -> rusqlite::Result<()> {
    tx.prepare_cached("UPDATE holders SET cursor = ?2 WHERE id = ?1")?
        .execute(params![id.as_str(), to_sql(cursor)])?;
    Ok(())
}
