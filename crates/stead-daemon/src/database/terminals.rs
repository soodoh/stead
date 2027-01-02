//! The non-ephemeral Terminals' table and Environment index publishing.
//!
//! Ephemeral Terminals (popups and sign-in Terminals) are kept only in memory and never stored here,
//! though their holders are in the [registry](super::holders) and they still publish and delete their `terminal` Environment index records through
//! [`publish_record`] and [`delete_index_record`].

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use rusqlite::types::Type;
use rusqlite::{Connection, OptionalExtension, Row, params};
use serde::{Deserialize, Serialize};
use stead_holder::paths::HolderId;
use stead_protocol::Timestamp;
use stead_protocol::environment_index::{IndexRecord, MAX_RECORD_LEN};
use stead_protocol::project::ProjectId;
use stead_protocol::terminal::{
    ForegroundProgram, TERMINAL_RECORD_KIND, TerminalId, TerminalKind, TerminalOnExit,
    TerminalRecord, TerminalSize, TerminalState,
};
use stead_protocol::thread_log::ThreadId;

use super::holders::decode_id;
use super::thread_log::{from_sql, to_sql};
use super::{WriteTx, environment_index, json, open_items, worktrees};

/// Bounds applied when publishing a [`TerminalRecord`] to the Environment index so an
/// adversarial program emitting a multi-megabyte OSC title can never overflow [`MAX_RECORD_LEN`].
const MAX_INDEX_TITLE_LEN: usize = 4096;
const MAX_INDEX_CWD_LEN: usize = 4096;
const MAX_INDEX_PROGRAM_LEN: usize = 512;

/// How a Terminal's program is launched (and re-launched on Restart).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum TerminalCommand {
    /// Interactive shell (`terminal.shell`, else `$SHELL`, else `/bin/sh`).
    Shell,
    /// Shell command string executed via `<shell> -lc <command>`.
    ShellCommand {
        /// The command string passed to `-lc`.
        command: String,
    },
    /// Direct executable with explicit arguments and extra environment variables (used for
    /// `sign_in` Terminals and programmatic launches).
    Exec {
        /// Executable path or name.
        program: PathBuf,
        /// Command-line arguments.
        #[serde(default)]
        args: Vec<String>,
        /// Extra environment variables to remove from the inherited environment before applying
        /// `env` and Steady's own Terminal variables.
        #[serde(default)]
        env_remove: Vec<String>,
        /// Extra environment variables layered underneath Steady's own variables.
        #[serde(default)]
        env: BTreeMap<String, String>,
    },
}

/// One persisted non-ephemeral Terminal row in SQLite.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StoredTerminal {
    /// The Terminal's id.
    pub id: TerminalId,
    /// The Project this Terminal belongs to.
    pub project_id: ProjectId,
    /// The Thread this Terminal belongs to, if any.
    pub thread_id: Option<ThreadId>,
    /// What sort of Terminal it is (`shell` or `command`).
    pub kind: TerminalKind,
    /// What happens when its program exits.
    pub on_exit: TerminalOnExit,
    /// Launch working directory used on initial spawn and Restart.
    pub launch_cwd: String,
    /// How to launch and Restart its program.
    pub command: TerminalCommand,
    /// Last reported OSC 0/2 title, if any.
    pub title: Option<String>,
    /// Current working directory (OSC 7, else foreground process cwd, else `launch_cwd`).
    pub cwd: String,
    /// Last reported foreground program, if known.
    pub foreground_program: Option<ForegroundProgram>,
    /// Current size in character cells.
    pub size: TerminalSize,
    /// Whether the Terminal is running or has ended (and why).
    pub state: TerminalState,
    /// Whether clients can attach to this Terminal.
    pub attachable: bool,
    /// Total bell count since the current process started.
    pub bell_count: u64,
    /// Bytes of output seen since the current process started.
    pub output_count: u64,
    /// Current PTY holder id, if one has been registered.
    pub holder_id: Option<HolderId>,
    /// Optional mode-`0600` input file path in Steady's runtime directory, deleted when the
    /// Terminal ends.
    pub input_file: Option<PathBuf>,
}

impl StoredTerminal {
    /// Converts this stored Terminal into its [`TerminalRecord`] for the Environment index.
    pub fn to_record(&self) -> TerminalRecord {
        TerminalRecord {
            id: self.id.clone(),
            project_id: Some(self.project_id.clone()),
            thread_id: self.thread_id.clone(),
            kind: self.kind,
            ephemeral: false,
            on_exit: self.on_exit,
            title: self.title.clone(),
            cwd: self.cwd.clone(),
            foreground_program: self.foreground_program.clone(),
            size: self.size,
            state: self.state.clone(),
            attachable: self.attachable,
            bell_count: self.bell_count,
            output_count: self.output_count,
        }
    }

    /// Whether this non-ephemeral Terminal is currently running a program (either a running
    /// `command` Terminal, or a running `shell` Terminal whose foreground process is not its own
    /// shell).
    fn is_running_program(&self) -> bool {
        if !matches!(self.state, TerminalState::Running) {
            return false;
        }
        match self.kind {
            TerminalKind::Shell => self
                .foreground_program
                .as_ref()
                .is_some_and(|fg| !fg.is_shell),
            TerminalKind::Command => true,
            TerminalKind::SignIn => false,
            _ => true,
        }
    }
}

/// Selects the columns that [`decode`] reads.
macro_rules! select {
    ($rest:literal) => {
        concat!(
            "SELECT id, project_id, thread_id, kind, on_exit, launch_cwd, command, title, cwd,
                    foreground_program, columns, rows, state, attachable, bell_count, output_count,
                    holder_id, input_file
             FROM terminals ",
            $rest
        )
    };
}

/// Inserts a non-ephemeral Terminal, publishes its Environment index record, and adds it to its
/// Project's Open items.
pub fn create(
    tx: &mut WriteTx<'_>,
    terminal: &StoredTerminal,
    now: Timestamp,
) -> rusqlite::Result<()> {
    insert_and_publish(tx, terminal, now)?;
    if let Err(error) = open_items::add_terminal(tx, &terminal.project_id, &terminal.id, now)? {
        tracing::error!(
            terminal_id = %terminal.id,
            project_id = %terminal.project_id,
            %error,
            "cannot add Terminal to Open items"
        );
    }
    Ok(())
}

/// Inserts a non-ephemeral Terminal row and publishes its `terminal` Environment index record,
/// leaving Open items updates to the caller (for atomic Terminal creation with layout placement).
pub(crate) fn insert_and_publish(
    tx: &mut WriteTx<'_>,
    terminal: &StoredTerminal,
    now: Timestamp,
) -> rusqlite::Result<()> {
    tx.prepare_cached(
        "INSERT INTO terminals
         (id, project_id, thread_id, kind, on_exit, launch_cwd, command, title, cwd,
          foreground_program, columns, rows, state, attachable, bell_count, output_count,
          holder_id, input_file)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17, ?18)",
    )?
    .execute(params![
        terminal.id.as_str(),
        terminal.project_id.as_str(),
        terminal.thread_id.as_ref().map(ThreadId::as_str),
        json::encode(&terminal.kind)?,
        json::encode(&terminal.on_exit)?,
        terminal.launch_cwd,
        json::encode(&terminal.command)?,
        terminal.title,
        terminal.cwd,
        json::encode_optional(terminal.foreground_program.as_ref())?,
        u32::from(terminal.size.columns.get()),
        u32::from(terminal.size.rows.get()),
        json::encode(&terminal.state)?,
        terminal.attachable,
        to_sql(terminal.bell_count),
        to_sql(terminal.output_count),
        terminal.holder_id.as_ref().map(HolderId::as_str),
        terminal
            .input_file
            .as_ref()
            .map(|path| path.to_string_lossy().into_owned()),
    ])?;
    publish_record(tx, &terminal.to_record(), now)
}

/// Every persisted non-ephemeral Terminal, in the order they were created in.
pub fn all(connection: &Connection) -> rusqlite::Result<Vec<StoredTerminal>> {
    connection
        .prepare_cached(select!("ORDER BY position"))?
        .query_map([], decode)?
        .collect()
}

/// Whether a Terminal of `thread_id` is running a program, which holds off auto-archive. An
/// ephemeral Terminal isn't stored, so it never counts.
pub fn thread_has_running_program(
    connection: &Connection,
    thread_id: &ThreadId,
) -> rusqlite::Result<bool> {
    let terminals: Vec<StoredTerminal> = connection
        .prepare_cached(select!("WHERE thread_id = ?1"))?
        .query_map([thread_id.as_str()], decode)?
        .collect::<rusqlite::Result<_>>()?;
    Ok(terminals.iter().any(StoredTerminal::is_running_program))
}

/// Whether any persisted non-ephemeral Terminal running a program has its launch or current
/// working directory inside `dir` (including Project-level Terminals with `thread_id = NULL` and
/// symlinks / non-canonical paths pointing into `dir`).
pub fn path_has_running_program(connection: &Connection, dir: &Path) -> rusqlite::Result<bool> {
    let in_dir = |candidate: &str| {
        let path = Path::new(candidate);
        path.starts_with(dir) || std::fs::canonicalize(path).is_ok_and(|p| p.starts_with(dir))
    };
    Ok(all(connection)?.iter().any(|terminal| {
        terminal.is_running_program() && (in_dir(&terminal.cwd) || in_dir(&terminal.launch_cwd))
    }))
}

/// The persisted Terminal with this id, if there is one.
pub fn get(
    connection: &Connection,
    terminal_id: &TerminalId,
) -> rusqlite::Result<Option<StoredTerminal>> {
    connection
        .prepare_cached(select!("WHERE id = ?1"))?
        .query_row([terminal_id.as_str()], decode)
        .optional()
}

/// Updates a persisted Terminal's live metadata and publishes its updated Environment index record.
/// Returns `false` if the Terminal row was already deleted.
pub fn update_live(
    tx: &mut WriteTx<'_>,
    terminal: &StoredTerminal,
    now: Timestamp,
) -> rusqlite::Result<bool> {
    let updated = tx
        .prepare_cached(
            "UPDATE terminals
             SET title = ?2, cwd = ?3, foreground_program = ?4, columns = ?5, rows = ?6,
                 state = ?7, attachable = ?8, bell_count = ?9, output_count = ?10, holder_id = ?11,
                 input_file = ?12
             WHERE id = ?1",
        )?
        .execute(params![
            terminal.id.as_str(),
            terminal.title,
            terminal.cwd,
            json::encode_optional(terminal.foreground_program.as_ref())?,
            u32::from(terminal.size.columns.get()),
            u32::from(terminal.size.rows.get()),
            json::encode(&terminal.state)?,
            terminal.attachable,
            to_sql(terminal.bell_count),
            to_sql(terminal.output_count),
            terminal.holder_id.as_ref().map(HolderId::as_str),
            terminal
                .input_file
                .as_ref()
                .map(|path| path.to_string_lossy().into_owned()),
        ])?;
    if updated > 0 {
        publish_record(tx, &terminal.to_record(), now)?;
        if matches!(terminal.state, TerminalState::Ended { .. }) {
            worktrees::terminal_ended(tx, &terminal.id)?;
        }
        if !terminal.is_running_program() && terminal.thread_id.is_some() {
            tx.recheck_archive();
        }
    }
    Ok(updated > 0)
}

/// Deletes a persisted Terminal, removes its Environment index record, and notifies the Terminals
/// supervisor so its PTY holder is ended. Returns whether a row was deleted.
pub fn delete(
    tx: &mut WriteTx<'_>,
    terminal_id: &TerminalId,
    now: Timestamp,
) -> rusqlite::Result<bool> {
    open_items::remove_terminal(tx, terminal_id, now)?;
    let deleted: Option<Option<String>> = tx
        .prepare_cached("DELETE FROM terminals WHERE id = ?1 RETURNING thread_id")?
        .query_row([terminal_id.as_str()], |row| row.get(0))
        .optional()?;
    if let Some(ref thread_id) = deleted {
        delete_index_record(tx, terminal_id, now)?;
        tx.terminal_deleted(terminal_id);
        worktrees::terminal_ended(tx, terminal_id)?;
        if thread_id.is_some() {
            tx.recheck_archive();
        }
    }
    Ok(deleted.is_some())
}

/// Deletes every persisted Terminal belonging to `project_id`.
pub fn delete_by_project(
    tx: &mut WriteTx<'_>,
    project_id: &ProjectId,
    now: Timestamp,
) -> rusqlite::Result<()> {
    let sql = "SELECT id FROM terminals WHERE project_id = ?1 ORDER BY position";
    delete_selected(tx, sql, project_id.as_str(), now)
}

/// Deletes every persisted Terminal belonging to `thread_id`.
pub fn delete_by_thread(
    tx: &mut WriteTx<'_>,
    thread_id: &ThreadId,
    now: Timestamp,
) -> rusqlite::Result<()> {
    let sql = "SELECT id FROM terminals WHERE thread_id = ?1 ORDER BY position";
    delete_selected(tx, sql, thread_id.as_str(), now)
}

/// Deletes the Terminals whose ids `sql` selects for `owner`.
fn delete_selected(
    tx: &mut WriteTx<'_>,
    sql: &str,
    owner: &str,
    now: Timestamp,
) -> rusqlite::Result<()> {
    let ids: Vec<String> = tx
        .prepare_cached(sql)?
        .query_map([owner], |row| row.get(0))?
        .collect::<rusqlite::Result<_>>()?;
    for id in ids {
        delete(tx, &TerminalId::new(id), now)?;
    }
    Ok(())
}

/// Removes any `terminal` records in the Environment index that have no row in `terminals`
/// (such as ephemeral Terminals left behind before a crash).
pub fn delete_stale_index_records(tx: &mut WriteTx<'_>, now: Timestamp) -> rusqlite::Result<()> {
    let stale: Vec<String> = tx
        .prepare_cached(
            "SELECT key FROM index_records
             WHERE kind = ?1 AND key NOT IN (SELECT id FROM terminals)",
        )?
        .query_map([TERMINAL_RECORD_KIND], |row| row.get(0))?
        .collect::<rusqlite::Result<_>>()?;
    for key in stale {
        environment_index::delete(tx, TERMINAL_RECORD_KIND, &key, now)?;
    }
    Ok(())
}

/// Publishes `record` to the Environment index under [`TERMINAL_RECORD_KIND`], clamping long
/// dynamic strings so the record always fits within [`MAX_RECORD_LEN`].
pub fn publish_record(
    tx: &mut WriteTx<'_>,
    record: &TerminalRecord,
    now: Timestamp,
) -> rusqlite::Result<()> {
    let mut bounded = record.clone();
    if let Some(title) = &mut bounded.title {
        truncate_utf8(title, MAX_INDEX_TITLE_LEN);
    }
    truncate_utf8(&mut bounded.cwd, MAX_INDEX_CWD_LEN);
    if let Some(fg) = &mut bounded.foreground_program {
        truncate_utf8(&mut fg.name, MAX_INDEX_PROGRAM_LEN);
    }
    let index_record = IndexRecord {
        kind: TERMINAL_RECORD_KIND.to_owned(),
        key: bounded.id.as_str().to_owned(),
        value: serde_json::to_value(&bounded).expect("a TerminalRecord serializes to JSON"),
    };
    if environment_index::upsert(tx, &index_record, now)?.is_err() {
        tracing::error!(
            terminal_id = %bounded.id,
            max_len = MAX_RECORD_LEN,
            "the Terminal record is still too large for the Environment index after trimming"
        );
    }
    Ok(())
}

/// Deletes an ephemeral Terminal, which has only its index record, and notifies the Terminals
/// supervisor so its PTY holder is ended. Returns whether there was one.
pub fn delete_ephemeral(
    tx: &mut WriteTx<'_>,
    terminal_id: &TerminalId,
    now: Timestamp,
) -> rusqlite::Result<bool> {
    let id = terminal_id.as_str();
    if environment_index::get(tx, TERMINAL_RECORD_KIND, id)?.is_none() {
        return Ok(false);
    }
    delete_index_record(tx, terminal_id, now)?;
    tx.terminal_deleted(terminal_id);
    Ok(true)
}

/// Deletes every ephemeral Terminal belonging to `thread_id` (found via its `terminal`
/// Environment index record) and notifies the Terminals supervisor so its PTY holder is ended.
pub fn delete_ephemeral_by_thread(
    tx: &mut WriteTx<'_>,
    thread_id: &ThreadId,
    now: Timestamp,
) -> rusqlite::Result<()> {
    let records: Vec<(String, serde_json::Value)> = tx
        .prepare_cached("SELECT key, value FROM index_records WHERE kind = ?1")?
        .query_map([TERMINAL_RECORD_KIND], |row| {
            Ok((row.get(0)?, json::get(row, 1)?))
        })?
        .collect::<rusqlite::Result<_>>()?;
    for (key, value) in records {
        let Ok(record) = serde_json::from_value::<TerminalRecord>(value) else {
            continue;
        };
        if record.ephemeral && record.thread_id.as_ref() == Some(thread_id) {
            delete_ephemeral(tx, &TerminalId::new(key), now)?;
        }
    }
    Ok(())
}

/// Deletes the Environment index record for `terminal_id`.
pub fn delete_index_record(
    tx: &mut WriteTx<'_>,
    terminal_id: &TerminalId,
    now: Timestamp,
) -> rusqlite::Result<()> {
    environment_index::delete(tx, TERMINAL_RECORD_KIND, terminal_id.as_str(), now)
}

fn truncate_utf8(text: &mut String, max_bytes: usize) {
    if text.len() > max_bytes {
        let end = text.floor_char_boundary(max_bytes);
        text.truncate(end);
    }
}

fn decode(row: &Row<'_>) -> rusqlite::Result<StoredTerminal> {
    let cols: u16 = row.get(10)?;
    let rows: u16 = row.get(11)?;
    let size = TerminalSize::new(cols, rows).ok_or_else(|| {
        rusqlite::Error::FromSqlConversionFailure(
            10,
            Type::Integer,
            Box::new(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                format!("terminal size ({cols}x{rows}) must be non-zero"),
            )),
        )
    })?;
    let holder_id = row
        .get::<_, Option<String>>(16)?
        .map(|text| decode_id(text, 16))
        .transpose()?;
    Ok(StoredTerminal {
        id: TerminalId::new(row.get::<_, String>(0)?),
        project_id: ProjectId::new(row.get::<_, String>(1)?),
        thread_id: row.get::<_, Option<String>>(2)?.map(ThreadId::new),
        kind: json::get(row, 3)?,
        on_exit: json::get(row, 4)?,
        launch_cwd: row.get(5)?,
        command: json::get(row, 6)?,
        title: row.get(7)?,
        cwd: row.get(8)?,
        foreground_program: json::get_optional(row, 9)?,
        size,
        state: json::get(row, 12)?,
        attachable: row.get(13)?,
        bell_count: from_sql(row.get(14)?),
        output_count: from_sql(row.get(15)?),
        holder_id,
        input_file: row.get::<_, Option<String>>(17)?.map(PathBuf::from),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exec_command_deserializes_without_env_remove() {
        let json = r#"{"type":"exec","program":"/bin/sh","args":["-c","true"],"env":{"FOO":"1"}}"#;
        let cmd: TerminalCommand = serde_json::from_str(json).expect("deserialize legacy Exec");
        assert_eq!(
            cmd,
            TerminalCommand::Exec {
                program: PathBuf::from("/bin/sh"),
                args: vec!["-c".to_owned(), "true".to_owned()],
                env_remove: Vec::new(),
                env: BTreeMap::from([("FOO".to_owned(), "1".to_owned())]),
            }
        );
    }
}
