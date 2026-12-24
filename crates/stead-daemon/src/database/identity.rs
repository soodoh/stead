//! Which database this is: the Environment it belongs to and the epoch of its cursors.
//!
//! The epoch must change when the database is replaced, even by an older copy of itself,
//! which carries the epoch it had. Two things that a copy gets wrong give it away:
//!
//! - **Its progress**: how many commits have changed a Thread's log or the Environment index.
//!   Steady counts them in the database, and after each one notes the epoch and the count in a
//!   file in the state directory. A copy put back is behind that note, unless neither has
//!   changed since.
//! - **Its file**, by inode and birth time, for when the state directory was put back along
//!   with the data directory. The copy is then another file, unless its bytes were written
//!   over the original's.
//!
//! So only putting both directories back at once keeps the epoch, and only when they are
//! written over in place or the whole filesystem is rolled back. The reverse mistake is
//! harmless: a needless new epoch only costs clients a snapshot.

#[cfg(target_os = "linux")]
use std::ffi::CString;
use std::fs::{self, File, OpenOptions};
use std::io;
#[cfg(target_os = "linux")]
use std::mem::MaybeUninit;
#[cfg(target_os = "linux")]
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{FileExt, MetadataExt};
use std::path::Path;

use rusqlite::types::Type;
use rusqlite::{Connection, OptionalExtension, TransactionBehavior};
use stead_protocol::stream::Epoch;
use stead_protocol::{Timestamp, Ulid};

use super::{OpenError, create_private_file};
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
        progress_note: &Path,
        now: Timestamp,
    ) -> Result<(Self, Progress), OpenError> {
        create_private_file(progress_note)?;
        let noted = Note::parse(&fs::read(progress_note)?);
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
            note: OpenOptions::new().write(true).open(progress_note)?,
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

/// How far a database had got: its epoch, and how many commits had changed a Thread's log or
/// the Environment index.
#[derive(Clone, Copy, Debug)]
struct Note {
    epoch: Ulid,
    commits: u64,
}

impl Note {
    /// `None` for a new or damaged note.
    fn parse(bytes: &[u8]) -> Option<Self> {
        let (epoch, commits) = str::from_utf8(bytes).ok()?.trim_end().split_once(' ')?;
        Some(Self {
            epoch: epoch.parse().ok()?,
            commits: commits.parse().ok()?,
        })
    }
}

/// Counts the commits that change a Thread's log or the Environment index, in the database and
/// in the note.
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
        // The key is from before there was an index, whose changes count too.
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
    let inode = fs::metadata(path)?.ino();
    let born = birth_nanos(path).unwrap_or(0);
    Ok(format!("{inode}-{born}"))
}

/// When the file at `path` was created, in nanoseconds of Unix time, or `None` when the
/// system can't say.
///
/// std's `Metadata::created` never can on musl, which Steady's Linux releases use, so this
/// asks the kernel itself.
#[cfg(target_os = "linux")]
fn birth_nanos(path: &Path) -> Option<i128> {
    let path = CString::new(path.as_os_str().as_bytes()).ok()?;
    let mut found = MaybeUninit::<libc::statx>::zeroed();
    // SAFETY: `path` is a C string and `found` is valid for writes, and both outlive the call.
    let result = unsafe {
        libc::statx(
            libc::AT_FDCWD,
            path.as_ptr(),
            0,
            libc::STATX_BTIME,
            found.as_mut_ptr(),
        )
    };
    if result != 0 {
        return None;
    }
    // SAFETY: `statx` is plain integers, for which zeroes are valid, and the call succeeded.
    let found = unsafe { found.assume_init() };
    let born = found.stx_btime;
    (found.stx_mask & libc::STATX_BTIME != 0)
        .then(|| i128::from(born.tv_sec) * 1_000_000_000 + i128::from(born.tv_nsec))
}

/// When the file at `path` was created, in nanoseconds of Unix time, or `None` when the
/// system can't say.
#[cfg(not(target_os = "linux"))]
fn birth_nanos(path: &Path) -> Option<i128> {
    let born = fs::metadata(path).ok()?.created().ok()?;
    let since = born.duration_since(std::time::UNIX_EPOCH).ok()?;
    i128::try_from(since.as_nanos()).ok()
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

#[cfg(test)]
mod tests {
    use super::*;

    // std can tell on glibc and macOS, though never on musl, where `None == None` would hide a
    // `birth_nanos` that finds nothing. So there a value is required: the modification time of
    // a file that is never written to is about when it was created.
    #[test]
    fn a_files_birth_time_is_found() {
        let path = std::env::temp_dir().join(format!("steady-birth-{}", std::process::id()));
        fs::write(&path, "").unwrap();
        let metadata = fs::metadata(&path).unwrap();
        let nanos = |time: std::time::SystemTime| {
            time.duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos() as i128
        };
        let found = birth_nanos(&path);
        if cfg!(target_env = "musl") {
            let born = found.expect("the temporary directory's filesystem records birth times");
            assert!((born - nanos(metadata.modified().unwrap())).abs() < 1_000_000_000);
        } else {
            assert_eq!(found, metadata.created().ok().map(nanos));
        }
        fs::remove_file(path).unwrap();
    }
}
