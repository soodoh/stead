//! Steady's database: one SQLite file in WAL mode, with every change made by one writer.
//!
//! - [`Database::write`] runs a change as one transaction on the writer thread, which owns the
//!   only connection that writes. Changes therefore apply one at a time, in the order they
//!   were asked for.
//! - [`Database::pause`] runs something else there, between two changes.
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
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use rusqlite::{Connection, OpenFlags, Row, Transaction, TransactionBehavior};
use stead_protocol::request::Outcome;
use stead_protocol::server::DedupeKey;
use stead_protocol::stream::Epoch;
use stead_protocol::terminal::TerminalId;
use stead_protocol::thread_log::ThreadId;
use stead_protocol::{Timestamp, Ulid};

pub mod attachments;
pub mod checkpoints;
pub mod dedupe;
pub mod devices;
pub mod environment_index;
pub mod harness_sessions;
pub mod holders;
mod identity;
mod json;
pub mod links;
pub mod migration;
mod migrations;
pub mod needs_you;
pub mod open_items;
pub mod open_requests;
pub mod outbox;
pub mod pairing_codes;
pub mod projects;
pub mod quota;
pub mod search;
pub mod stead_messages;
pub mod terminals;
pub mod thread_log;
pub mod thread_queue;
pub mod threads;
pub mod turn_ends;
pub mod turn_usage;
pub mod untested_notices;
pub mod usage_limit_resumes;
pub mod workflows;
pub mod worktrees;

use crate::notifications::NotificationFact;
use crate::threads::lifecycle::DeletedThread;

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

/// A newly minted pairing code recorded in memory on commit for `pair_mint` deduplication
/// without ever writing the plaintext code or link into SQLite.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MintedPairingCode {
    /// The request's dedupe key (`principal` and `client_request_id`).
    pub key: DedupeKey,
    /// The pairing code's id.
    pub code_id: Ulid,
    /// The Device that minted it, or `None` when minted by a local client.
    pub minted_by: Option<Ulid>,
    /// When the code stops working.
    pub expires_at: Timestamp,
    /// When `pair_mint` ran.
    pub recorded_at: Timestamp,
    /// The `PairMinted` outcome returned to the caller.
    pub outcome: Outcome,
}

/// What a commit changed that others wait to hear of.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
#[must_use = "nobody hears of the changes until they are published"]
pub struct Changes {
    /// The Threads whose logs gained entries.
    pub logs: BTreeSet<ThreadId>,
    /// Whether the Environment index changed.
    pub index: bool,
    /// The Threads whose Harnesses were sent commands, or are to be replaced.
    pub outboxes: BTreeSet<ThreadId>,
    /// The Threads that were permanently deleted, whose holders are still to be ended.
    pub deleted_threads: BTreeSet<ThreadId>,
    /// The persisted Terminals that were deleted, whose PTY holders are still to be ended.
    pub deleted_terminals: BTreeSet<TerminalId>,
    /// The complete set of known Project repository paths after a commit that added, moved, or
    /// removed a Project. Applied in strict commit order inside `on_commit` so concurrent
    /// Project mutations never lose an update.
    pub project_paths: Option<BTreeSet<String>>,
    /// Whether a Project or Thread directory target was added, moved, or changed presence, so the
    /// git status monitor should refresh promptly.
    pub git_targets_changed: bool,
    /// Whether a Worktree has something to be done for it, such as running its setup command.
    pub worktrees: bool,
    /// Whether it became known what came of taking a message back.
    pub withdrawals_settled: bool,
    /// Whether a Thread's usage-limit resume schedule changed.
    pub usage_limits_changed: bool,
    /// Whether stored quota readings changed.
    pub quota_changed: bool,
    /// Whether the titles worker has a pending title job to run.
    pub titles_changed: bool,
    /// Whether the auto-archive monitor should re-check pending or due archives.
    pub recheck_archive: bool,
    /// Deleted Thread metadata emitted for cleanup hooks (search rows, optional Worktree removal).
    pub deleted_thread_events: Vec<DeletedThread>,
    /// Notification facts produced by this transaction, dispatched after commit.
    pub notification_facts: Vec<NotificationFact>,
    /// Paired Devices revoked by this transaction, whose active connections must close at once.
    pub revoked_devices: Vec<Ulid>,
    /// Newly minted pairing codes to cache in memory for dedupe once committed.
    pub minted_pairing_codes: Vec<MintedPairingCode>,
    /// Pairing codes that are no longer outstanding (used, revoked, or exhausted wrong attempts),
    /// evicted from the in-memory `pair_mint` dedupe cache once committed.
    pub invalidated_pairing_codes: Vec<Ulid>,
}

impl Changes {
    /// Whether clients have something new to resume from: a Thread's log or the Environment
    /// index changed.
    fn moved_a_cursor(&self) -> bool {
        self.index || !self.logs.is_empty()
    }
}

/// A transaction on the writer. It commits when the work it was handed to succeeds, and
/// rolls back when that fails. It dereferences to the connection, for its SQL.
pub struct WriteTx<'a> {
    transaction: Transaction<'a>,
    changes: Changes,
}

impl Deref for WriteTx<'_> {
    type Target = Connection;

    fn deref(&self) -> &Connection {
        &self.transaction
    }
}

impl WriteTx<'_> {
    /// Has the runner of a Thread's Harness look at what there is to do, once this commits.
    pub fn wake_harness(&mut self, thread_id: &ThreadId) {
        self.changes.outboxes.insert(thread_id.clone());
    }

    /// Tells the Harness supervisor that a Thread was permanently deleted, once this commits.
    pub fn thread_deleted(&mut self, thread_id: &ThreadId) {
        self.changes.deleted_threads.insert(thread_id.clone());
    }

    /// Tells the Terminals supervisor that a persisted Terminal was deleted, once this commits.
    pub fn terminal_deleted(&mut self, terminal_id: &TerminalId) {
        self.changes.deleted_terminals.insert(terminal_id.clone());
    }

    /// Records the updated set of known Project repository paths to publish to `SettingsFiles`
    /// once this transaction commits.
    pub fn projects_changed(&mut self, paths: BTreeSet<String>) {
        self.changes.project_paths = Some(paths);
    }

    /// Tells the git status monitor that a Project or Thread directory target changed, once this
    /// transaction commits.
    pub fn git_targets_changed(&mut self) {
        self.changes.git_targets_changed = true;
    }

    /// Has the Worktrees supervisor look at what there is to do, once this commits.
    pub fn worktrees_changed(&mut self) {
        self.changes.worktrees = true;
    }

    /// Tells the requests that wait for a Harness to take a message back that it is known what came
    /// of it, once this transaction commits.
    pub fn withdrawal_settled(&mut self) {
        self.changes.withdrawals_settled = true;
    }

    /// Wakes the usage-limit resume timer monitor once this transaction commits.
    pub fn usage_limits_changed(&mut self) {
        self.changes.usage_limits_changed = true;
    }

    /// Wakes the quota monitor (for staleness tracking) once this transaction commits.
    pub fn quota_changed(&mut self) {
        self.changes.quota_changed = true;
    }

    /// Wakes the titles worker once this transaction commits.
    pub fn titles_changed(&mut self) {
        self.changes.titles_changed = true;
    }

    /// Wakes the auto-archive monitor once this transaction commits.
    pub fn recheck_archive(&mut self) {
        self.changes.recheck_archive = true;
    }

    /// Records a [`DeletedThread`] event for post-commit cleanup hooks.
    pub fn thread_deleted_event(&mut self, deleted: DeletedThread) {
        self.changes.deleted_thread_events.push(deleted);
    }

    /// Enqueues a [`NotificationFact`] to dispatch once this transaction commits.
    pub fn notify(&mut self, fact: NotificationFact) {
        self.changes.notification_facts.push(fact);
    }

    /// Records that `device_id` was revoked so active sessions close and cached minted codes clear
    /// once this transaction commits.
    pub fn device_revoked(&mut self, device_id: Ulid) {
        self.changes.revoked_devices.push(device_id);
    }

    /// Records a newly minted pairing code to cache in memory for dedupe once this transaction
    /// commits.
    pub fn pairing_code_minted(&mut self, minted: MintedPairingCode) {
        self.changes.minted_pairing_codes.push(minted);
    }

    /// Records that `code_id` is no longer outstanding so its cached `pair_mint` outcome is evicted
    /// once this transaction commits.
    pub fn pairing_code_invalidated(&mut self, code_id: Ulid) {
        self.changes.invalidated_pairing_codes.push(code_id);
    }
}

/// What the writer thread runs.
type Job = Box<dyn FnOnce(&mut Writer) + Send>;

/// Hears what each commit changed.
type OnCommit = Arc<dyn Fn(&Changes) + Send + Sync>;

/// The writer thread's state.
struct Writer {
    connection: Connection,
    progress: Progress,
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
    ) -> rusqlite::Result<(T, Changes)> {
        let mut tx = WriteTx {
            transaction: self
                .connection
                .transaction_with_behavior(TransactionBehavior::Immediate)?,
            changes: Changes::default(),
        };
        let result = work(&mut tx)?;
        if !tx.changes.moved_a_cursor() {
            tx.transaction.commit()?;
            return Ok((result, tx.changes));
        }
        let commit = self.progress.next(&tx.transaction)?;
        tx.transaction.commit()?;
        self.progress.committed(commit);
        Ok((result, tx.changes))
    }
}

/// The database between two transactions, for as long as [`Database::pause`]'s work takes.
pub struct Paused<'a> {
    writer: &'a mut Writer,
    on_commit: OnCommit,
}

impl Paused<'_> {
    /// Like [`Database::write`], for the one that paused it.
    pub fn write<T>(
        &mut self,
        work: impl FnOnce(&mut WriteTx<'_>) -> rusqlite::Result<T>,
    ) -> rusqlite::Result<T> {
        let (result, changes) = self.writer.transact(work)?;
        (self.on_commit)(&changes);
        Ok(result)
    }
}

/// Steady's open database. Dropping it finishes the changes already asked for, then closes
/// it.
pub struct Database {
    identity: Identity,
    on_commit: OnCommit,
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
    /// `on_commit` hears what each commit changed, once the change is visible to every reader.
    /// It runs on the writer thread, or on the one that calls [`publish`](Self::publish), so
    /// it must not block or use the database.
    ///
    /// Only the holder of the single-instance lock may call this.
    pub fn open(
        path: &Path,
        progress_note: &Path,
        migrations: &[&str],
        now: Timestamp,
        on_commit: impl Fn(&Changes) + Send + Sync + 'static,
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
        };
        let (jobs, inbox) = mpsc::channel();
        let writer = thread::Builder::new()
            .name("steady-writer".to_owned())
            .spawn(move || writer.run(&inbox))?;
        Ok(Self {
            identity,
            on_commit: Arc::new(on_commit),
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
        let on_commit = Arc::clone(&self.on_commit);
        self.run(move |writer| {
            let (result, changes) = writer.transact(work)?;
            on_commit(&changes);
            Ok(result)
        })
    }

    /// Like [`write`](Self::write), but leaves it to the caller to [`publish`](Self::publish)
    /// what changed, for one that has something to do between the commit and that.
    pub fn write_unpublished<T: Send + 'static>(
        &self,
        work: impl FnOnce(&mut WriteTx<'_>) -> rusqlite::Result<T> + Send + 'static,
    ) -> rusqlite::Result<(T, Changes)> {
        self.run(move |writer| writer.transact(work))
    }

    /// Tells everyone waiting what a commit changed.
    pub fn publish(&self, changes: &Changes) {
        (self.on_commit)(changes);
    }

    /// Runs `work` between two transactions: every change asked for before this has committed,
    /// and those asked for later wait until `work` returns. Reads go on.
    pub fn pause<T: Send + 'static>(
        &self,
        work: impl FnOnce(&mut Paused<'_>) -> rusqlite::Result<T> + Send + 'static,
    ) -> rusqlite::Result<T> {
        let on_commit = Arc::clone(&self.on_commit);
        self.run(move |writer| work(&mut Paused { writer, on_commit }))
    }

    /// Runs `job` on the writer thread, and returns its result.
    fn run<T: Send + 'static>(
        &self,
        job: impl FnOnce(&mut Writer) -> rusqlite::Result<T> + Send + 'static,
    ) -> rusqlite::Result<T> {
        let (reply, result) = mpsc::sync_channel(1);
        let job: Job = Box::new(move |writer| {
            // A panic belongs to whoever asked, and mustn't end the writer for everyone else.
            let result = catch_unwind(AssertUnwindSafe(|| job(writer)));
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

/// The time in a column of Unix milliseconds.
fn get_timestamp(row: &Row<'_>, column: usize) -> rusqlite::Result<Timestamp> {
    let millis = row.get(column)?;
    Timestamp::from_unix_millis(millis)
        .ok_or(rusqlite::Error::IntegralValueOutOfRange(column, millis))
}

/// The optional time in a column of nullable Unix milliseconds.
fn get_optional_timestamp(row: &Row<'_>, column: usize) -> rusqlite::Result<Option<Timestamp>> {
    let Some(millis) = row.get::<_, Option<i64>>(column)? else {
        return Ok(None);
    };
    Timestamp::from_unix_millis(millis)
        .map(Some)
        .ok_or(rusqlite::Error::IntegralValueOutOfRange(column, millis))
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
