//! The Worktrees that Steady made, and how far each one is with its setup command. The Threads in
//! one are those with its id in the Threads' table.
//!
//! What a Worktree needs next is always here, so that a Steady that stops part way leaves the rest
//! to the next one: see [`worktrees`](crate::worktrees).

use std::path::Path;

use rusqlite::{Connection, OptionalExtension, Row, params};
use serde::{Deserialize, Serialize};
use stead_protocol::terminal::TerminalId;
use stead_protocol::thread_log::ThreadId;

use super::{WriteTx, json};

/// How far a Worktree is.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Stage {
    /// Git is making it, and nobody uses it yet. One that a Steady left like this is discarded.
    Making,
    /// Git is making its missing directory again. Until that is whole, nobody may use it, and
    /// whoever comes next starts over.
    BringingBack,
    /// Its setup command is to run.
    SetupDue,
    /// Its setup command runs, in its setup Terminal.
    SettingUp,
    /// Its setup command failed, and the user hasn't said yet how to go on.
    SetupFailed,
    /// Its Threads can work in it.
    Ready,
    /// Its last Thread was deleted with `remove_worktree: true`, and it is being removed.
    Removing,
}

/// A Worktree.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StoredWorktree {
    /// Its id.
    pub id: i64,
    /// The path of its Project's repository.
    pub repo: String,
    /// Its directory.
    pub path: String,
    /// The branch that Steady last knew it to be on.
    pub branch: String,
    /// The commit that it was on without a branch, until it is [made again](Stage::BringingBack).
    pub detached_at: Option<String>,
    /// Whether its branch has the name that it keeps. One that hasn't is renamed after the title
    /// of its Thread.
    pub is_named: bool,
    /// How far it is.
    pub stage: Stage,
    /// The Thread that gets the Tab of its setup Terminal, unless a workflow made it.
    pub setup_thread_id: Option<ThreadId>,
    /// The Terminal that its setup command last ran in.
    pub setup_terminal_id: Option<TerminalId>,
    /// Whether this Worktree holds a pull request from a fork (#319). Such Worktrees always launch
    /// pi with `--no-approve`, even in a trusted Project.
    pub holds_fork_pr: bool,
}

/// Selects the columns that [`decode`] reads.
macro_rules! select {
    ($rest:literal) => {
        concat!(
            "SELECT id, repo, path, branch, is_named, stage, setup_thread_id, setup_terminal_id,
                 detached_at, holds_fork_pr
             FROM worktrees ",
            $rest
        )
    };
}

/// Adds a Worktree that git is about to make, and returns its id.
pub fn insert(
    tx: &mut WriteTx<'_>,
    repo: &str,
    path: &str,
    branch: &str,
    is_named: bool,
) -> rusqlite::Result<i64> {
    tx.prepare_cached(
        "INSERT INTO worktrees (repo, path, branch, is_named, stage) VALUES (?1, ?2, ?3, ?4, ?5)",
    )?
    .execute(params![
        repo,
        path,
        branch,
        is_named,
        json::encode(&Stage::Making)?
    ])?;
    Ok(tx.last_insert_rowid())
}

/// Detaches every Thread from a Worktree so the Worktree row can be deleted without violating
/// `threads.worktree_id`'s foreign key.
pub fn clear_threads(tx: &mut WriteTx<'_>, id: i64) -> rusqlite::Result<()> {
    tx.prepare_cached("UPDATE threads SET worktree_id = NULL WHERE worktree_id = ?1")?
        .execute([id])?;
    Ok(())
}

/// Forgets a Worktree that no Thread is in.
pub fn delete(tx: &mut WriteTx<'_>, id: i64) -> rusqlite::Result<()> {
    tx.prepare_cached("DELETE FROM worktrees WHERE id = ?1")?
        .execute([id])?;
    Ok(())
}

/// Every Worktree, in the order they were made in.
pub fn all(connection: &Connection) -> rusqlite::Result<Vec<StoredWorktree>> {
    connection
        .prepare_cached(select!("ORDER BY id"))?
        .query_map([], decode)?
        .collect()
}

/// The Worktree with this id, if there is one.
pub fn get(connection: &Connection, id: i64) -> rusqlite::Result<Option<StoredWorktree>> {
    connection
        .prepare_cached(select!("WHERE id = ?1"))?
        .query_row([id], decode)
        .optional()
}

/// The Worktree that `dir` is, or is inside.
pub fn containing(connection: &Connection, dir: &Path) -> rusqlite::Result<Option<StoredWorktree>> {
    let mut by_path = connection.prepare_cached(select!("WHERE path = ?1"))?;
    for path in dir.ancestors().filter_map(Path::to_str) {
        if let Some(worktree) = by_path.query_row([path], decode).optional()? {
            return Ok(Some(worktree));
        }
    }
    Ok(None)
}

/// The Worktree that a Thread works in, if it is in one.
pub fn of_thread(
    connection: &Connection,
    thread_id: &ThreadId,
) -> rusqlite::Result<Option<StoredWorktree>> {
    connection
        .prepare_cached(select!(
            "WHERE id = (SELECT worktree_id FROM threads WHERE threads.id = ?1)"
        ))?
        .query_row([thread_id.as_str()], decode)
        .optional()
}

/// The Threads that work in a Worktree, oldest first.
pub fn threads_in(connection: &Connection, id: i64) -> rusqlite::Result<Vec<ThreadId>> {
    connection
        .prepare_cached("SELECT id FROM threads WHERE worktree_id = ?1 ORDER BY position")?
        .query_map([id], |row| Ok(ThreadId::new(row.get::<_, String>(0)?)))?
        .collect()
}

/// The title of the first Thread in a Worktree that has one.
pub fn title(connection: &Connection, id: i64) -> rusqlite::Result<Option<String>> {
    connection
        .prepare_cached(
            "SELECT title FROM threads WHERE worktree_id = ?1 AND title IS NOT NULL
             ORDER BY position LIMIT 1",
        )?
        .query_row([id], |row| row.get(0))
        .optional()
}

/// Whether a Thread's messages wait, because its Worktree isn't set up.
pub fn holds_back(connection: &Connection, thread_id: &ThreadId) -> rusqlite::Result<bool> {
    let worktree = of_thread(connection, thread_id)?;
    Ok(worktree.is_some_and(|worktree| worktree.stage != Stage::Ready))
}

/// Records how far a Worktree is. [`worktrees::set_stage`](crate::worktrees) does this for the
/// Worktree's Threads too.
pub fn set_stage(tx: &mut WriteTx<'_>, id: i64, stage: Stage) -> rusqlite::Result<()> {
    tx.prepare_cached("UPDATE worktrees SET stage = ?2 WHERE id = ?1")?
        .execute(params![id, json::encode(&stage)?])?;
    tx.worktrees_changed();
    Ok(())
}

/// Marks an unused Worktree as [`Stage::Removing`] after its last Thread was deleted with
/// `remove_worktree: true`. Does not wake the setup supervisor so the Harness cleanup thread can
/// stop the deleted Thread's holders before removing the directory; a restart still recovers it.
pub fn mark_removing(tx: &mut WriteTx<'_>, id: i64) -> rusqlite::Result<()> {
    tx.prepare_cached("UPDATE worktrees SET stage = ?2 WHERE id = ?1")?
        .execute(params![id, json::encode(&Stage::Removing)?])?;
    Ok(())
}

/// Whether any Worktree is currently marked [`Stage::Removing`].
pub fn has_removing(connection: &Connection) -> rusqlite::Result<bool> {
    connection
        .prepare_cached("SELECT EXISTS (SELECT 1 FROM worktrees WHERE stage = ?1)")?
        .query_row([json::encode(&Stage::Removing)?], |row| row.get(0))
}

/// Records the branch that a Worktree is on, and whether it keeps that name.
pub fn set_branch(
    tx: &mut WriteTx<'_>,
    id: i64,
    branch: &str,
    is_named: bool,
) -> rusqlite::Result<()> {
    tx.prepare_cached("UPDATE worktrees SET branch = ?2, is_named = ?3 WHERE id = ?1")?
        .execute(params![id, branch, is_named])?;
    tx.git_targets_changed();
    Ok(())
}

/// Records the commit that a Worktree is to be made again on, if it wasn't on a branch.
pub fn set_detached_at(
    tx: &mut WriteTx<'_>,
    id: i64,
    commit: Option<&str>,
) -> rusqlite::Result<()> {
    tx.prepare_cached("UPDATE worktrees SET detached_at = ?2 WHERE id = ?1")?
        .execute(params![id, commit])?;
    Ok(())
}

/// Records whether a Worktree holds a pull request from a fork (#319). A fork PR Worktree always
/// launches pi with `--no-approve`, even when its Project is trusted.
pub fn set_holds_fork_pr(
    tx: &mut WriteTx<'_>,
    id: i64,
    holds_fork_pr: bool,
) -> rusqlite::Result<()> {
    tx.prepare_cached("UPDATE worktrees SET holds_fork_pr = ?2 WHERE id = ?1")?
        .execute(params![id, holds_fork_pr])?;
    Ok(())
}

/// Records which Thread gets the Tab of a Worktree's next setup Terminal.
pub fn set_setup_thread(
    tx: &mut WriteTx<'_>,
    id: i64,
    thread_id: Option<&ThreadId>,
) -> rusqlite::Result<()> {
    tx.prepare_cached("UPDATE worktrees SET setup_thread_id = ?2 WHERE id = ?1")?
        .execute(params![id, thread_id.map(ThreadId::as_str)])?;
    Ok(())
}

/// Records that a Worktree's setup command runs, in this Terminal. The Terminal is recorded in the
/// same transaction, so the command never runs twice.
pub(crate) fn setting_up(
    tx: &mut WriteTx<'_>,
    id: i64,
    terminal_id: &TerminalId,
) -> rusqlite::Result<()> {
    let updated = tx
        .prepare_cached("UPDATE worktrees SET setup_terminal_id = ?2 WHERE id = ?1 AND stage = ?3")?
        .execute(params![
            id,
            terminal_id.as_str(),
            json::encode(&Stage::SetupDue)?
        ])?;
    // Its directory can have gone since, and is being made again. Then it is set up after that.
    if updated == 0 {
        return Ok(());
    }
    set_stage(tx, id, Stage::SettingUp)
}

/// Has the Worktrees of the repository at `from` follow it to `to`.
pub(super) fn move_repo(tx: &mut WriteTx<'_>, from: &str, to: &str) -> rusqlite::Result<()> {
    tx.prepare_cached("UPDATE worktrees SET repo = ?2 WHERE repo = ?1")?
        .execute([from, to])?;
    Ok(())
}

/// Has the Worktrees looked at if a Terminal that ended, or was deleted, ran a setup command.
pub(super) fn terminal_ended(
    tx: &mut WriteTx<'_>,
    terminal_id: &TerminalId,
) -> rusqlite::Result<()> {
    let is_setup: bool = tx
        .prepare_cached("SELECT EXISTS (SELECT 1 FROM worktrees WHERE setup_terminal_id = ?1)")?
        .query_row([terminal_id.as_str()], |row| row.get(0))?;
    if is_setup {
        tx.worktrees_changed();
    }
    Ok(())
}

/// The hook for a Thread that got a title: it has the branch of the Thread's Worktree renamed after
/// the title, unless the branch has a name to keep. Whatever sets a title calls it.
pub fn thread_titled(tx: &mut WriteTx<'_>, thread_id: &ThreadId) -> rusqlite::Result<()> {
    if of_thread(tx, thread_id)?.is_some_and(|worktree| !worktree.is_named) {
        tx.worktrees_changed();
    }
    Ok(())
}

fn decode(row: &Row<'_>) -> rusqlite::Result<StoredWorktree> {
    Ok(StoredWorktree {
        id: row.get(0)?,
        repo: row.get(1)?,
        path: row.get(2)?,
        branch: row.get(3)?,
        is_named: row.get(4)?,
        stage: json::get(row, 5)?,
        setup_thread_id: row.get::<_, Option<String>>(6)?.map(ThreadId::new),
        setup_terminal_id: row.get::<_, Option<String>>(7)?.map(TerminalId::new),
        detached_at: row.get(8)?,
        holds_fork_pr: row.get(9)?,
    })
}
