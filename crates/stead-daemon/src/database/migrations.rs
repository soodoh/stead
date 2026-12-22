//! The database's schema, as a list of forward-only migrations, and the backups made before
//! running them.
//!
//! To go back to a backup, stop Steady, delete `steady.db-wal` and `steady.db-shm` if they
//! exist, copy the backup over `steady.db`, and start the Steady that it's from.

use std::cmp::Reverse;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use rusqlite::backup::NO_PROGRESS;
use rusqlite::{Connection, TransactionBehavior};

use super::{OpenError, beside, create_private_file};

/// How many backups are kept.
const KEPT_BACKUPS: usize = 3;

/// Every migration, oldest first. A database's schema version, its `user_version`, is how
/// many of them it has had. So a migration that has shipped never changes, and a new one
/// goes at the end.
pub const MIGRATIONS: &[&str] = &[
    "
    -- Facts about the database itself, by name.
    CREATE TABLE meta (
        key TEXT PRIMARY KEY,
        value TEXT NOT NULL
    ) STRICT;

    CREATE TABLE threads (
        id TEXT PRIMARY KEY
    ) STRICT;

    -- Each Thread's log. An entry is its JSON on the wire.
    CREATE TABLE thread_log (
        thread_id TEXT NOT NULL REFERENCES threads (id),
        seq INTEGER NOT NULL,
        entry TEXT NOT NULL,
        PRIMARY KEY (thread_id, seq)
    ) STRICT;

    -- The response to each mutating request, by who sent it and their id for it.
    CREATE TABLE dedupe (
        -- `local`, or a Device's id.
        principal TEXT NOT NULL,
        client_request_id TEXT NOT NULL,
        -- Unix time in milliseconds.
        recorded_at INTEGER NOT NULL,
        -- The outcome's JSON on the wire.
        outcome TEXT NOT NULL,
        PRIMARY KEY (principal, client_request_id)
    ) STRICT;
    CREATE INDEX dedupe_by_age ON dedupe (recorded_at);
",
    "
    -- Nothing could create a Thread before this, so the table is empty. If it weren't, a
    -- Thread's log entries would stop the DROP.
    DROP TABLE threads;
    CREATE TABLE threads (
        -- Counts up in the order the Threads were created in, which their ids don't within a
        -- millisecond or after the clock steps back.
        position INTEGER PRIMARY KEY,
        id TEXT NOT NULL UNIQUE,
        cwd TEXT NOT NULL,
        title TEXT,
        -- The state's JSON on the wire.
        state TEXT NOT NULL,
        -- The slug of its Harness profile.
        profile TEXT NOT NULL
    ) STRICT;

    -- The commands for each Thread's Harness, numbered in the order they were accepted in.
    CREATE TABLE outbox (
        position INTEGER PRIMARY KEY,
        command_id TEXT NOT NULL UNIQUE,
        thread_id TEXT NOT NULL REFERENCES threads (id),
        -- The command's body, as JSON.
        body TEXT NOT NULL,
        -- For a message, the user_message item it became.
        item_id TEXT
    ) STRICT;
    CREATE INDEX outbox_by_thread ON outbox (thread_id, position);
",
];

/// Runs the `migrations` the database at `path` hasn't had, all in one transaction, after
/// backing it up. A database that has had none is new, and isn't backed up.
pub fn run(connection: &mut Connection, path: &Path, migrations: &[&str]) -> Result<(), OpenError> {
    let known = migrations.len();
    let found: usize = connection.pragma_query_value(None, "user_version", |row| {
        row.get::<_, u32>(0).map(|version| version as usize)
    })?;
    if found > known {
        return Err(OpenError::NewerSchema { found, known });
    }
    if found == known {
        return Ok(());
    }
    if found > 0 {
        back_up(connection, path, found)?;
    }
    let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
    for migration in &migrations[found..] {
        transaction.execute_batch(migration)?;
    }
    transaction.pragma_update(None, "user_version", known as u32)?;
    transaction.commit()?;
    tracing::info!(from = found, to = known, "migrated the database");
    Ok(())
}

/// Copies the database at `path` to `<path>.bak-<version>`, and deletes all but the last
/// [`KEPT_BACKUPS`] backups.
fn back_up(connection: &Connection, path: &Path, version: usize) -> Result<(), OpenError> {
    // Renamed once it's whole, so a crash never leaves half a backup under the real name.
    let partial = beside(path, ".bak.partial");
    remove_if_present(&partial)?;
    create_private_file(&partial)?;
    connection.backup("main", &partial, NO_PROGRESS)?;
    let backup = beside(path, &format!(".bak-{version}"));
    fs::rename(&partial, &backup)?;
    tracing::info!(backup = %backup.display(), "backed up the database");

    let mut older = backups(path)?;
    older.retain(|(_, other)| *other != version);
    older.sort_by_key(|&order| Reverse(order));
    for (_, version) in older.into_iter().skip(KEPT_BACKUPS - 1) {
        remove_if_present(&beside(path, &format!(".bak-{version}")))?;
    }
    Ok(())
}

/// When each backup of the database at `path` was made, and its version.
fn backups(path: &Path) -> io::Result<Vec<(SystemTime, usize)>> {
    let prefix = beside(path, ".bak-");
    let prefix = prefix.file_name().and_then(|name| name.to_str());
    let directory = path.parent().map_or_else(PathBuf::new, Path::to_owned);
    let mut found = Vec::new();
    for entry in fs::read_dir(directory)? {
        let entry = entry?;
        let name = entry.file_name();
        let version = name
            .to_str()
            .zip(prefix)
            .and_then(|(name, prefix)| name.strip_prefix(prefix)?.parse().ok());
        if let Some(version) = version {
            found.push((entry.metadata()?.modified()?, version));
        }
    }
    Ok(found)
}

fn remove_if_present(path: &Path) -> io::Result<()> {
    match fs::remove_file(path) {
        Err(error) if error.kind() != io::ErrorKind::NotFound => Err(error),
        _ => Ok(()),
    }
}
