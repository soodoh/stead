//! What is still to be done about the end of each Thread's last Turn, and how far each Delegated
//! thread has got with its task. [`turns`](crate::notifications::turns) has the rules.

use rusqlite::{Connection, OptionalExtension, Row, params};
use stead_protocol::Timestamp;
use stead_protocol::thread_log::{ThreadId, TurnId};

use super::WriteTx;
use super::threads::get_optional_timestamp;

/// How a Thread stands. One without a row stands as the default says.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct TurnEnd {
    /// The completed Turn that nothing has come of yet.
    pub turn_id: Option<TurnId>,
    /// Whether something has held it up, so that it waits a little once nothing does.
    pub held: bool,
    /// When that wait is over, while it lasts.
    pub due_at: Option<Timestamp>,
    /// When the last agent that ran in the background ended, since the last Turn started.
    pub agents_ended_at: Option<Timestamp>,
    /// Whether a Delegated thread has finished its task.
    pub task_done: bool,
    /// Whether what a Delegated thread does now goes back to a message that the owner sent after it
    /// had finished its task.
    pub for_owner: bool,
}

impl TurnEnd {
    /// How the Thread stands once its last Turn no longer matters. How far a Delegated thread has
    /// got with its task stays.
    pub fn without_turn(&self) -> Self {
        Self {
            task_done: self.task_done,
            for_owner: self.for_owner,
            ..Self::default()
        }
    }
}

const COLUMNS: &str = "thread_id, turn_id, held, due_at, agents_ended_at, task_done, for_owner";

/// How `thread_id` stands.
pub fn get(connection: &Connection, thread_id: &ThreadId) -> rusqlite::Result<TurnEnd> {
    let found = connection
        .prepare_cached(&format!(
            "SELECT {COLUMNS} FROM turn_ends WHERE thread_id = ?1"
        ))?
        .query_row([thread_id.as_str()], decode)
        .optional()?;
    Ok(found.map(|(_, end)| end).unwrap_or_default())
}

/// Every Thread with a completed Turn that nothing has come of yet.
pub fn pending(connection: &Connection) -> rusqlite::Result<Vec<(ThreadId, TurnEnd)>> {
    connection
        .prepare_cached(&format!(
            "SELECT {COLUMNS} FROM turn_ends WHERE turn_id IS NOT NULL ORDER BY turn_id"
        ))?
        .query_map([], decode)?
        .collect()
}

/// Whether [`pending`] has any.
pub fn any_pending(connection: &Connection) -> rusqlite::Result<bool> {
    connection
        .prepare_cached("SELECT EXISTS (SELECT 1 FROM turn_ends WHERE turn_id IS NOT NULL)")?
        .query_row([], |row| row.get(0))
}

/// Records how `thread_id` stands. It fails when there is no such Thread.
pub fn set(tx: &mut WriteTx<'_>, thread_id: &ThreadId, end: &TurnEnd) -> rusqlite::Result<()> {
    if *end == TurnEnd::default() {
        tx.prepare_cached("DELETE FROM turn_ends WHERE thread_id = ?1")?
            .execute([thread_id.as_str()])?;
        return Ok(());
    }
    tx.prepare_cached(&format!(
        "INSERT OR REPLACE INTO turn_ends ({COLUMNS}) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)"
    ))?
    .execute(params![
        thread_id.as_str(),
        end.turn_id.as_ref().map(TurnId::as_str),
        end.held,
        end.due_at.map(Timestamp::unix_millis),
        end.agents_ended_at.map(Timestamp::unix_millis),
        end.task_done,
        end.for_owner,
    ])?;
    Ok(())
}

fn decode(row: &Row<'_>) -> rusqlite::Result<(ThreadId, TurnEnd)> {
    Ok((
        ThreadId::new(row.get::<_, String>(0)?),
        TurnEnd {
            turn_id: row.get::<_, Option<String>>(1)?.map(TurnId::new),
            held: row.get(2)?,
            due_at: get_optional_timestamp(row, 3)?,
            agents_ended_at: get_optional_timestamp(row, 4)?,
            task_done: row.get(5)?,
            for_owner: row.get(6)?,
        },
    ))
}
