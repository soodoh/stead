//! Which database this is: the Environment it belongs to and the epoch of its cursors.
//!
//! The epoch must change when the database is replaced, even by an older copy of itself,
//! which carries the epoch it had. Two things that a copy gets wrong give it away:
//!
//! - **The opening**, an id Steady writes at every start both in the database and in
//!   `steady.db.opening` beside it. A copy made before the last start has an older one.
//! - **The file** the database was in, by its inode and birth time. A copy made since the
//!   last start is another file, unless its bytes were written over the original's.
//!
//! So only a copy made since the last start and written over the original in place, or a
//! rollback of the whole filesystem, keeps its epoch. The reverse mistake is harmless: a
//! needless new epoch only costs clients a snapshot.

use std::fs;
use std::io;
use std::os::unix::fs::MetadataExt;
use std::path::Path;
use std::time::UNIX_EPOCH;

use rusqlite::types::Type;
use rusqlite::{Connection, OptionalExtension, TransactionBehavior};
use stead_protocol::stream::Epoch;
use stead_protocol::{Timestamp, Ulid};

use super::{OpenError, beside, create_private_file};
use crate::random;

/// Which database this is.
#[derive(Clone, Copy, Debug)]
pub struct Identity {
    pub environment_id: Ulid,
    pub epoch: Epoch,
}

impl Identity {
    /// Reads the identity of the database at `path`, assigning whatever it lacks, and a new
    /// epoch if the database isn't the one Steady last had open here.
    pub fn settle(
        connection: &mut Connection,
        path: &Path,
        now: Timestamp,
    ) -> Result<Self, OpenError> {
        let openings = beside(path, ".opening");
        let file = file_id(path)?;
        let tx = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let last_opening = get(&tx, "opening")?;
        let same_database = get(&tx, "file")?.as_ref() == Some(&file)
            && match &last_opening {
                Some(opening) => read_if_present(&openings)?
                    .lines()
                    .any(|line| line == opening),
                None => false,
            };

        let environment_id = match get_ulid(&tx, "environment_id")? {
            Some(id) => id,
            None => assign(&tx, "environment_id", now)?,
        };
        let epoch = match get_ulid(&tx, "epoch")? {
            Some(epoch) if same_database => epoch,
            Some(_) => {
                tracing::warn!("the database was replaced or restored; starting a new epoch");
                assign(&tx, "epoch", now)?
            }
            None => assign(&tx, "epoch", now)?,
        };

        // Both openings are good until the commit says which one the database has, so a crash
        // around it changes nothing.
        let opening = assign(&tx, "opening", now)?.to_string();
        set(&tx, "file", &file)?;
        create_private_file(&openings)?;
        let last_opening = last_opening.unwrap_or_default();
        fs::write(&openings, format!("{last_opening}\n{opening}\n"))?;
        tx.commit()?;
        fs::write(&openings, format!("{opening}\n"))?;
        Ok(Self {
            environment_id,
            epoch: Epoch(epoch),
        })
    }
}

/// Tells the file at `path` apart from any other that has been there. Inodes are reused, so
/// it takes the birth time too, where the filesystem has one.
fn file_id(path: &Path) -> io::Result<String> {
    let metadata = fs::metadata(path)?;
    let born = metadata
        .created()
        .ok()
        .and_then(|born| born.duration_since(UNIX_EPOCH).ok())
        .map_or(0, |since| since.as_nanos());
    Ok(format!("{}-{born}", metadata.ino()))
}

fn read_if_present(path: &Path) -> io::Result<String> {
    match fs::read_to_string(path) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(String::new()),
        result => result,
    }
}

fn assign(connection: &Connection, key: &str, now: Timestamp) -> Result<Ulid, OpenError> {
    let id = random::ulid(now)?;
    set(connection, key, &id.to_string())?;
    Ok(id)
}

fn set(connection: &Connection, key: &str, value: &str) -> rusqlite::Result<()> {
    connection.execute(
        "INSERT OR REPLACE INTO meta (key, value) VALUES (?1, ?2)",
        [key, value],
    )?;
    Ok(())
}

fn get(connection: &Connection, key: &str) -> rusqlite::Result<Option<String>> {
    connection
        .query_row("SELECT value FROM meta WHERE key = ?1", [key], |row| {
            row.get(0)
        })
        .optional()
}

fn get_ulid(connection: &Connection, key: &str) -> rusqlite::Result<Option<Ulid>> {
    get(connection, key)?
        .map(|value| {
            value.parse().map_err(|error| {
                rusqlite::Error::FromSqlConversionFailure(0, Type::Text, Box::new(error))
            })
        })
        .transpose()
}
