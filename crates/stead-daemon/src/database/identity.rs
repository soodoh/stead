//! Which database this is: the Environment it belongs to and the epoch of its cursors.
//!
//! The epoch must change when the database is replaced, even by an older copy of itself,
//! which carries the epoch it had. Two things that a copy gets wrong give it away:
//!
//! - **Its progress**: how many commits have changed a Thread's log. Steady counts them in
//!   the database, and after each one notes the epoch and the count in `steady.db.progress`
//!   beside it. A copy put back is behind that note, unless no log has changed since.
//! - **Its file**, by inode and birth time, for when the note was put back with the copy. The
//!   copy is then another file, unless its bytes were written over the original's.
//!
//! So only a whole data directory written back in place, or a rollback of the whole
//! filesystem, keeps the epoch. The reverse mistake is harmless: a needless new epoch only
//! costs clients a snapshot.

use std::fs::{self, File, OpenOptions};
use std::io;
use std::os::unix::fs::{FileExt, MetadataExt};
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
    ) -> Result<(Self, Progress), OpenError> {
        let note = beside(path, ".progress");
        create_private_file(&note)?;
        let noted = Note::parse(&fs::read_to_string(&note)?);
        let file = file_id(path)?;

        let tx = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let environment_id = match get_ulid(&tx, "environment_id")? {
            Some(id) => id,
            None => assign(&tx, "environment_id", now)?,
        };
        let commits = get(&tx, "log_commits")?
            .and_then(|commits| commits.parse().ok())
            .unwrap_or(0);
        let same_file = get(&tx, "file")?.as_ref() == Some(&file);
        let epoch = match get_ulid(&tx, "epoch")? {
            Some(epoch)
                if same_file
                    && noted
                        .is_some_and(|noted| noted.epoch == epoch && noted.commits <= commits) =>
            {
                epoch
            }
            Some(_) => {
                tracing::warn!("the database was replaced or restored; starting a new epoch");
                assign(&tx, "epoch", now)?
            }
            None => assign(&tx, "epoch", now)?,
        };
        set(&tx, "file", &file)?;
        tx.commit()?;

        let progress = Progress {
            note: OpenOptions::new().write(true).open(&note)?,
            last: Note { epoch, commits },
        };
        progress.write()?;
        let identity = Self {
            environment_id,
            epoch: Epoch(epoch),
        };
        Ok((identity, progress))
    }
}

/// How far a database had got: its epoch, and how many commits had changed a Thread's log.
#[derive(Clone, Copy, Debug)]
struct Note {
    epoch: Ulid,
    commits: u64,
}

impl Note {
    fn parse(text: &str) -> Option<Self> {
        let (epoch, commits) = text.trim_end().split_once(' ')?;
        Some(Self {
            epoch: epoch.parse().ok()?,
            commits: commits.parse().ok()?,
        })
    }
}

/// Counts the commits that change a Thread's log, in the database and in the note beside it.
#[derive(Debug)]
pub struct Progress {
    note: File,
    last: Note,
}

impl Progress {
    /// Counts one more commit in the transaction that is about to make it, and returns the
    /// count for [`committed`](Self::committed).
    pub fn next(&self, transaction: &Connection) -> rusqlite::Result<u64> {
        let commits = self.last.commits + 1;
        set(transaction, "log_commits", &commits.to_string())?;
        Ok(commits)
    }

    /// Notes that the transaction has committed. Until it does, the note is behind the
    /// database, which is how a crash in between leaves them, and is no sign of a copy.
    pub fn committed(&mut self, commits: u64) {
        self.last.commits = commits;
        if let Err(error) = self.write() {
            tracing::warn!(%error, "cannot note the database's progress");
        }
    }

    fn write(&self) -> io::Result<()> {
        let Note { epoch, commits } = self.last;
        // Always the same length, so writing over the last one leaves nothing of it.
        self.note
            .write_all_at(format!("{epoch} {commits:020}\n").as_bytes(), 0)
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

fn assign(connection: &Connection, key: &str, now: Timestamp) -> Result<Ulid, OpenError> {
    let id = random::ulid(now)?;
    set(connection, key, &id.to_string())?;
    Ok(id)
}

fn set(connection: &Connection, key: &str, value: &str) -> rusqlite::Result<()> {
    connection
        .prepare_cached("INSERT OR REPLACE INTO meta (key, value) VALUES (?1, ?2)")?
        .execute([key, value])?;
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
