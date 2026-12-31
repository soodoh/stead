//! The holder registry: every holder process Steady started, and how far each one's spool
//! has been read. A row is committed before its holder is started, so Steady never has a
//! holder it doesn't know of.

use std::collections::BTreeSet;
use std::path::Path;

use rusqlite::types::Type;
use rusqlite::{Connection, OptionalExtension, Row, params};
use serde::{Deserialize, Serialize};
use stead_holder::paths::{HolderId, HolderPaths};
use stead_holder::spool::Seq;
use stead_protocol::terminal::TerminalId;
use stead_protocol::thread_log::ThreadId;

use super::thread_log::{from_sql, to_sql};
use super::{WriteTx, json};

/// What a holder holds.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HolderKind {
    /// The stdio pipes of a headless Harness process.
    Pipe,
    /// A PTY running a Terminal's program.
    Pty,
}

/// What Steady object a holder runs for.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum HolderOwner {
    /// A Thread's headless Harness process (`owner_kind = 'thread'`).
    Thread(ThreadId),
    /// A Terminal, ephemeral or not (`owner_kind = 'terminal'`).
    Terminal(TerminalId),
    /// A short-lived one-shot text-generation process (`owner_kind = 'one_shot'`).
    OneShot(HolderId),
}

impl HolderOwner {
    fn kind_str(&self) -> &'static str {
        match self {
            Self::Thread(_) => "thread",
            Self::Terminal(_) => "terminal",
            Self::OneShot(_) => "one_shot",
        }
    }

    fn id_str(&self) -> &str {
        match self {
            Self::Thread(id) => id.as_str(),
            Self::Terminal(id) => id.as_str(),
            Self::OneShot(id) => id.as_str(),
        }
    }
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
    /// It never started, or Steady lost it before its process was known to have exited.
    Lost,
    /// Steady couldn't speak to it, as happens during M2 when it speaks an incompatible holder
    /// protocol version. A Terminal's was left running, and the Terminal marked not attachable. A
    /// Thread's is being stopped.
    Incompatible,
}

impl HolderState {
    /// Whether Steady expects nothing more of the holder.
    pub fn is_over(self) -> bool {
        matches!(self, Self::Exited | Self::Lost)
    }
}

/// A holder.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Holder {
    /// Its id.
    pub id: HolderId,
    /// What it holds.
    pub kind: HolderKind,
    /// The Thread, Terminal, or one-shot invocation this holder runs for.
    pub owner: HolderOwner,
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

impl Holder {
    /// The Thread this holder belongs to, if it is a Thread's Harness holder.
    pub fn thread_id(&self) -> Option<&ThreadId> {
        match &self.owner {
            HolderOwner::Thread(id) => Some(id),
            HolderOwner::Terminal(_) | HolderOwner::OneShot(_) => None,
        }
    }
}

/// Selects the columns that [`decode`] reads.
macro_rules! select {
    ($rest:literal) => {
        concat!(
            "SELECT id, kind, owner_kind, owner_id, socket, spool, pid, protocol_version, state,
                    cursor
             FROM holders ",
            $rest
        )
    };
}

/// Adds a holder.
pub fn insert(tx: &mut WriteTx<'_>, holder: &Holder) -> rusqlite::Result<()> {
    // A holder can't be started on paths that aren't UTF-8, so it doesn't matter if they
    // are changed here.
    let text = |path: &Path| path.to_string_lossy().into_owned();
    tx.prepare_cached(
        "INSERT INTO holders
         (id, kind, owner_kind, owner_id, socket, spool, pid, protocol_version, state, cursor)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)",
    )?
    .execute(params![
        holder.id.as_str(),
        json::encode(&holder.kind)?,
        holder.owner.kind_str(),
        holder.owner.id_str(),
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
        .prepare_cached(select!("WHERE id = ?1"))?
        .query_row([id.as_str()], decode)
        .optional()
}

/// Every holder, in the order of their ids.
pub fn all(connection: &Connection) -> rusqlite::Result<Vec<Holder>> {
    connection
        .prepare_cached(select!("ORDER BY id"))?
        .query_map([], decode)?
        .collect()
}

/// The Thread Harness holders whose processes have exited.
pub fn exited_for_threads(connection: &Connection) -> rusqlite::Result<Vec<Holder>> {
    threads_in_state(connection, HolderState::Exited)
}

/// The Thread Harness holders that may still be there: those that were being started, those that had
/// started, and incompatible ones that were being stopped.
pub fn open_for_threads(connection: &Connection) -> rusqlite::Result<Vec<Holder>> {
    let mut open = threads_in_state(connection, HolderState::Spawning)?;
    open.extend(threads_in_state(connection, HolderState::Running)?);
    open.extend(threads_in_state(connection, HolderState::Incompatible)?);
    Ok(open)
}

/// Every holder of a Thread, whatever has become of it.
pub fn of_thread(connection: &Connection, thread_id: &ThreadId) -> rusqlite::Result<Vec<Holder>> {
    connection
        .prepare_cached(select!("WHERE owner_kind = 'thread' AND owner_id = ?1"))?
        .query_map([thread_id.as_str()], decode)?
        .collect()
}

/// Every holder of a Terminal, whatever has become of it.
pub fn of_terminal(
    connection: &Connection,
    terminal_id: &TerminalId,
) -> rusqlite::Result<Vec<Holder>> {
    connection
        .prepare_cached(select!("WHERE owner_kind = 'terminal' AND owner_id = ?1"))?
        .query_map([terminal_id.as_str()], decode)?
        .collect()
}

/// The Threads that were deleted, but whose holders aren't all known to have ended.
pub fn deleted_threads(connection: &Connection) -> rusqlite::Result<BTreeSet<ThreadId>> {
    connection
        .prepare_cached(
            "SELECT DISTINCT owner_id FROM holders
             WHERE owner_kind = 'thread' AND owner_id NOT IN (SELECT id FROM threads)",
        )?
        .query_map([], |row| Ok(ThreadId::new(row.get::<_, String>(0)?)))?
        .collect()
}

/// The PTY holders that no Terminal uses: those of an ephemeral or deleted Terminal, and one
/// that a Restart was starting when Steady ended.
pub fn abandoned_by_terminals(connection: &Connection) -> rusqlite::Result<Vec<Holder>> {
    connection
        .prepare_cached(select!(
            "WHERE owner_kind = 'terminal'
               AND id NOT IN (SELECT holder_id FROM terminals WHERE holder_id IS NOT NULL)"
        ))?
        .query_map([], decode)?
        .collect()
}

/// Any short-lived one-shot text-generation holders still registered (for startup recovery).
pub fn one_shot(connection: &Connection) -> rusqlite::Result<Vec<Holder>> {
    connection
        .prepare_cached(select!("WHERE owner_kind = 'one_shot'"))?
        .query_map([], decode)?
        .collect()
}

/// Forgets a holder that has ended.
pub fn delete(tx: &mut WriteTx<'_>, id: &HolderId) -> rusqlite::Result<()> {
    tx.prepare_cached("DELETE FROM holders WHERE id = ?1")?
        .execute([id.as_str()])?;
    if super::worktrees::has_removing(tx)? {
        tx.worktrees_changed();
    }
    Ok(())
}

fn threads_in_state(connection: &Connection, state: HolderState) -> rusqlite::Result<Vec<Holder>> {
    connection
        .prepare_cached(select!("WHERE owner_kind = 'thread' AND state = ?1"))?
        .query_map([json::encode(&state)?], decode)?
        .collect()
}

fn decode(row: &Row<'_>) -> rusqlite::Result<Holder> {
    let owner_kind: String = row.get(2)?;
    let owner_id: String = row.get(3)?;
    let owner = match owner_kind.as_str() {
        "thread" => HolderOwner::Thread(ThreadId::new(owner_id)),
        "terminal" => HolderOwner::Terminal(TerminalId::new(owner_id)),
        "one_shot" => HolderOwner::OneShot(decode_id(owner_id, 3)?),
        other => {
            return Err(rusqlite::Error::FromSqlConversionFailure(
                2,
                Type::Text,
                Box::new(std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    format!("unknown holder owner_kind `{other}`"),
                )),
            ));
        }
    };
    Ok(Holder {
        id: decode_id(row.get(0)?, 0)?,
        kind: json::get(row, 1)?,
        owner,
        paths: HolderPaths::new(row.get::<_, String>(4)?, row.get::<_, String>(5)?),
        pid: row.get(6)?,
        protocol_version: row.get(7)?,
        state: json::get(row, 8)?,
        cursor: from_sql(row.get(9)?),
    })
}

/// The holder id that `column` holds as `text`.
pub(super) fn decode_id(text: String, column: usize) -> rusqlite::Result<HolderId> {
    HolderId::new(text).map_err(|error| {
        rusqlite::Error::FromSqlConversionFailure(column, Type::Text, Box::new(error))
    })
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

/// Records that Steady couldn't speak to a holder, with the protocol version it speaks if it said so.
pub fn incompatible(
    tx: &mut WriteTx<'_>,
    id: &HolderId,
    protocol_version: Option<u32>,
) -> rusqlite::Result<()> {
    tx.prepare_cached("UPDATE holders SET state = ?2, protocol_version = ?3 WHERE id = ?1")?
        .execute(params![
            id.as_str(),
            json::encode(&HolderState::Incompatible)?,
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
