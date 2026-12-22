//! Steady's database: one SQLite file in WAL mode, with every change made by one writer.
//!
//! - [`Database::write`] runs a change as one transaction on the writer thread, which owns the
//!   only connection that writes. Changes therefore apply one at a time, in the order they
//!   were asked for.
//! - [`Database::read`] runs a query on one of a few read-only connections, which never wait
//!   for the writer.
//!
//! `synchronous=NORMAL` means a crash of Steady loses nothing, and a power loss can roll
//! back the last few commits but never part of one.

use std::collections::BTreeSet;
use std::fmt;
use std::fs::OpenOptions;
use std::io;
use std::ops::Deref;
use std::os::unix::fs::OpenOptionsExt;
use std::panic::{AssertUnwindSafe, catch_unwind, resume_unwind};
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Condvar, Mutex, MutexGuard, PoisonError};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use rusqlite::{Connection, OpenFlags, Transaction, TransactionBehavior};
use stead_protocol::stream::Epoch;
use stead_protocol::thread_log::ThreadId;
use stead_protocol::{Timestamp, Ulid};

pub mod dedupe;
mod identity;
mod json;
mod migrations;
pub mod outbox;
pub mod thread_log;
pub mod threads;

use identity::{Identity, Progress};
pub use migrations::MIGRATIONS;

/// How many read-only connections the database keeps.
const READERS: usize = 4;
/// How long a connection waits for a lock another process holds, such as a `sqlite3` shell.
const BUSY_TIMEOUT: Duration = Duration::from_secs(5);

/// Why the database couldn't be opened.
#[derive(Debug)]
pub enum OpenError {
    /// SQLite failed.
    Sqlite(rusqlite::Error),
    /// A file beside the database couldn't be read or written.
    Io(io::Error),
    /// A newer Steady has migrated the database past what this one knows.
    NewerSchema {
        /// The database's schema version.
        found: usize,
        /// The newest schema version this Steady knows.
        known: usize,
    },
    /// SQLite wouldn't use WAL mode, for example on a filesystem without shared memory.
    NoWal {
        /// The journal mode it kept.
        mode: String,
    },
}

impl fmt::Display for OpenError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Sqlite(error) => error.fmt(f),
            Self::Io(error) => error.fmt(f),
            Self::NewerSchema { found, known } => write!(
                f,
                "the database has schema version {found}, from a newer Steady; this one knows up to {known}"
            ),
            Self::NoWal { mode } => write!(
                f,
                "the database can't use WAL mode here; its journal mode is {mode}"
            ),
        }
    }
}

impl std::error::Error for OpenError {}

impl From<rusqlite::Error> for OpenError {
    fn from(error: rusqlite::Error) -> Self {
        Self::Sqlite(error)
    }
}

impl From<io::Error> for OpenError {
    fn from(error: io::Error) -> Self {
        Self::Io(error)
    }
}

/// A transaction on the writer. It commits when the work it was handed to succeeds, and
/// rolls back when that fails. It dereferences to the connection, for its SQL.
pub struct WriteTx<'a> {
    transaction: Transaction<'a>,
    changed_logs: BTreeSet<ThreadId>,
}

impl Deref for WriteTx<'_> {
    type Target = Connection;

    fn deref(&self) -> &Connection {
        &self.transaction
    }
}

/// What the writer thread runs.
type Job = Box<dyn FnOnce(&mut Writer) + Send>;

/// Hears which Threads' logs a commit changed.
type OnCommit = Box<dyn Fn(&BTreeSet<ThreadId>) + Send>;

/// The writer thread's state.
struct Writer {
    connection: Connection,
    progress: Progress,
    on_commit: OnCommit,
}

impl Writer {
    fn run(mut self, jobs: &Receiver<Job>) {
        while let Ok(job) = jobs.recv() {
            job(&mut self);
        }
    }

    fn transact<T>(
        &mut self,
        work: impl FnOnce(&mut WriteTx<'_>) -> rusqlite::Result<T>,
    ) -> rusqlite::Result<T> {
        let mut tx = WriteTx {
            transaction: self
                .connection
                .transaction_with_behavior(TransactionBehavior::Immediate)?,
            changed_logs: BTreeSet::new(),
        };
        let result = work(&mut tx)?;
        if tx.changed_logs.is_empty() {
            tx.transaction.commit()?;
            return Ok(result);
        }
        let commit = self.progress.next(&tx.transaction)?;
        tx.transaction.commit()?;
        self.progress.committed(commit);
        (self.on_commit)(&tx.changed_logs);
        Ok(result)
    }
}

/// Steady's open database. Dropping it finishes the changes already asked for, then closes
/// it.
pub struct Database {
    identity: Identity,
    readers: ReaderPool,
    /// `None` only while the database is being dropped.
    jobs: Option<Sender<Job>>,
    writer: Option<JoinHandle<()>>,
}

impl Database {
    /// Opens the database at `path`, creating it if it's missing, and brings its schema up
    /// to date with `migrations`, which is [`MIGRATIONS`] outside tests.
    ///
    /// `progress_note` is a file for noting how far the database has got, which gives away an
    /// older copy put in its place. It belongs in another directory, so that it isn't put
    /// back along with the copy.
    ///
    /// `on_commit` hears which Threads' logs each commit changed, on the writer thread, once
    /// the change is visible to every reader. It must not block or use the database.
    ///
    /// Only the holder of the single-instance lock may call this.
    pub fn open(
        path: &Path,
        progress_note: &Path,
        migrations: &[&str],
        now: Timestamp,
        on_commit: impl Fn(&BTreeSet<ThreadId>) + Send + 'static,
    ) -> Result<Self, OpenError> {
        // SQLite would make the file readable by others; its `-wal` and `-shm` files copy
        // the mode this one has.
        create_private_file(path)?;
        let mut connection = Connection::open(path)?;
        connection.busy_timeout(BUSY_TIMEOUT)?;
        let mode: String =
            connection.query_row("PRAGMA journal_mode = WAL", [], |row| row.get(0))?;
        if mode != "wal" {
            return Err(OpenError::NoWal { mode });
        }
        connection.pragma_update(None, "synchronous", "NORMAL")?;
        // On macOS a plain fsync leaves data in the drive's cache, and a power loss during a
        // checkpoint could then corrupt the database. Elsewhere this changes nothing.
        connection.pragma_update(None, "checkpoint_fullfsync", true)?;
        connection.pragma_update(None, "foreign_keys", true)?;
        migrations::run(&mut connection, path, migrations)?;
        let (identity, progress) = Identity::settle(&mut connection, path, progress_note, now)?;
        let readers = ReaderPool::open(path)?;
        let writer = Writer {
            connection,
            progress,
            on_commit: Box::new(on_commit),
        };
        let (jobs, inbox) = mpsc::channel();
        let writer = thread::Builder::new()
            .name("steady-writer".to_owned())
            .spawn(move || writer.run(&inbox))?;
        Ok(Self {
            identity,
            readers,
            jobs: Some(jobs),
            writer: Some(writer),
        })
    }

    /// The Environment this database belongs to, assigned when it was created.
    pub fn environment_id(&self) -> Ulid {
        self.identity.environment_id
    }

    /// The epoch of every cursor into this database.
    pub fn epoch(&self) -> Epoch {
        self.identity.epoch
    }

    /// Runs `work` as one transaction on the writer, and returns once it has committed. When
    /// `work` or the commit fails, nothing it did is kept.
    pub fn write<T: Send + 'static>(
        &self,
        work: impl FnOnce(&mut WriteTx<'_>) -> rusqlite::Result<T> + Send + 'static,
    ) -> rusqlite::Result<T> {
        let (reply, result) = mpsc::sync_channel(1);
        let job: Job = Box::new(move |writer| {
            // A panic belongs to whoever asked, and mustn't end the writer for everyone else.
            let result = catch_unwind(AssertUnwindSafe(|| writer.transact(work)));
            let _ = reply.send(result);
        });
        self.jobs
            .as_ref()
            .expect("the database is open")
            .send(job)
            .expect("the writer runs as long as the database");
        result
            .recv()
            .expect("the writer answers every job")
            .unwrap_or_else(|panic| resume_unwind(panic))
    }

    /// Runs `query` on a read-only connection, waiting for one if they are all in use. It
    /// sees one state of the database throughout, with every change committed before it
    /// began. `query` must not call this again.
    pub fn read<T>(
        &self,
        query: impl FnOnce(&Connection) -> rusqlite::Result<T>,
    ) -> rusqlite::Result<T> {
        let reader = self.readers.take();
        let snapshot = reader.unchecked_transaction()?;
        query(&snapshot)
    }
}

impl Drop for Database {
    fn drop(&mut self) {
        // The last connection to close moves the WAL into the database and deletes it, which
        // a read-only one can't do.
        self.readers.idle().clear();
        drop(self.jobs.take());
        if let Some(writer) = self.writer.take() {
            let _ = writer.join();
        }
    }
}

/// The read-only connections that aren't in use.
struct ReaderPool {
    idle: Mutex<Vec<Connection>>,
    returned: Condvar,
}

impl ReaderPool {
    fn open(path: &Path) -> rusqlite::Result<Self> {
        let idle = (0..READERS)
            .map(|_| {
                let flags = OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX;
                let connection = Connection::open_with_flags(path, flags)?;
                connection.busy_timeout(BUSY_TIMEOUT)?;
                Ok(connection)
            })
            .collect::<rusqlite::Result<_>>()?;
        Ok(Self {
            idle: Mutex::new(idle),
            returned: Condvar::new(),
        })
    }

    fn take(&self) -> Reader<'_> {
        let mut idle = self.idle();
        loop {
            if let Some(connection) = idle.pop() {
                return Reader {
                    pool: self,
                    connection: Some(connection),
                };
            }
            idle = self
                .returned
                .wait(idle)
                .unwrap_or_else(PoisonError::into_inner);
        }
    }

    fn idle(&self) -> MutexGuard<'_, Vec<Connection>> {
        self.idle.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// A connection out of the pool, which it goes back to when this is dropped.
struct Reader<'a> {
    pool: &'a ReaderPool,
    /// `None` only while this is being dropped.
    connection: Option<Connection>,
}

impl Deref for Reader<'_> {
    type Target = Connection;

    fn deref(&self) -> &Connection {
        self.connection.as_ref().expect("the reader is in use")
    }
}

impl Drop for Reader<'_> {
    fn drop(&mut self) {
        self.pool.idle().extend(self.connection.take());
        self.pool.returned.notify_one();
    }
}

/// The path whose file name is `path`'s followed by `suffix`.
fn beside(path: &Path, suffix: &str) -> PathBuf {
    let mut name = path.as_os_str().to_owned();
    name.push(suffix);
    PathBuf::from(name)
}

/// Makes sure the file at `path` exists, with mode 0600 if this creates it.
fn create_private_file(path: &Path) -> io::Result<()> {
    OpenOptions::new()
        .append(true)
        .create(true)
        .mode(0o600)
        .open(path)
        .map(drop)
}
