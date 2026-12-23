//! Reads a Harness's SQLite database without leaving a trace in the Harness's home.

use std::ffi::{CStr, OsString, c_char, c_int};
use std::fmt::Write as _;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::thread;
use std::time::{Duration, Instant};

use rusqlite::config::DbConfig;
use rusqlite::{Connection, ErrorCode, OpenFlags, ffi};

/// Runs `query` on the database at `path`. It sees everything committed to the database, also
/// what is still in its write-ahead log.
///
/// SQLite's plain read-only mode isn't enough: on a WAL database it creates and updates the
/// `-wal` and `-shm` files beside it. So every file is opened through a [`Vfs`] that can't write,
/// and the files that are there decide how to read:
///
/// - **`-wal` and `-shm`:** a program may have the database open, so the connection takes part in
///   SQLite's shared read lock, which never keeps a writer from writing.
/// - **Only a `-wal` with something in it:** the program that wrote it is gone, because a running
///   one has the `-shm` file too. The connection indexes the log in memory, without locks.
/// - **Otherwise** the database file holds everything, and it is read as an immutable file.
pub(crate) fn read<T>(
    path: &Path,
    query: impl Fn(&Connection) -> rusqlite::Result<T>,
) -> io::Result<T> {
    /// Far longer than a program takes to open or close a database.
    const PATIENCE: Duration = Duration::from_secs(2);
    const PAUSE: Duration = Duration::from_millis(5);

    let start = Instant::now();
    loop {
        match open(path).and_then(|database| query(&database)) {
            Err(err) if is_transient(&err) && start.elapsed() < PATIENCE => thread::sleep(PAUSE),
            result => return result.map_err(io::Error::other),
        }
    }
}

/// Whether another program can have caused the error by using the database at the same moment.
/// The first one to open it sets the `-wal` and `-shm` files up, and the last one to close it
/// writes the log back and deletes them.
fn is_transient(err: &rusqlite::Error) -> bool {
    matches!(
        err.sqlite_error_code(),
        Some(ErrorCode::CannotOpen | ErrorCode::ReadOnly | ErrorCode::DatabaseCorrupt)
    )
}

fn open(path: &Path) -> rusqlite::Result<Connection> {
    let log_len = fs::metadata(beside(path, "-wal")).map(|log| log.len());
    let is_shared = log_len.is_ok() && beside(path, "-shm").exists();
    let has_log = log_len.is_ok_and(|len| len > 0);
    let (vfs, options) = match (is_shared, has_log) {
        (true, _) => (Vfs::Locking, "?readonly_shm=1"),
        (false, true) => (Vfs::Unlocked, ""),
        (false, false) => (Vfs::Unlocked, "?immutable=1"),
    };
    let flags = OpenFlags::SQLITE_OPEN_READ_ONLY
        | OpenFlags::SQLITE_OPEN_URI
        | OpenFlags::SQLITE_OPEN_NO_MUTEX;
    let uri = uri(path) + options;
    let connection = Connection::open_with_flags_and_vfs(uri, flags, vfs.name()?)?;
    // Closing the last connection must not try to write the log back and delete it.
    connection.set_db_config(DbConfig::SQLITE_DBCONFIG_NO_CKPT_ON_CLOSE, true)?;
    if !is_shared {
        // Keeps the log's index in memory instead of in a new `-shm` file.
        connection.pragma_update(None, "locking_mode", "exclusive")?;
    }
    Ok(connection)
}

/// SQLite's own file access on Unix, minus every way to create, change or delete a file.
#[derive(Clone, Copy)]
enum Vfs {
    /// With SQLite's usual locks.
    Locking,
    /// Without locks.
    Unlocked,
}

type OpenFile = unsafe extern "C" fn(
    *mut ffi::sqlite3_vfs,
    ffi::sqlite3_filename,
    *mut ffi::sqlite3_file,
    c_int,
    *mut c_int,
) -> c_int;

/// How SQLite opens a file, which is the same function for all of its Unix VFSes.
static OPEN_FILE: OnceLock<OpenFile> = OnceLock::new();

impl Vfs {
    /// Returns the name to open a database with, registering the VFS on first use.
    fn name(self) -> rusqlite::Result<&'static CStr> {
        static LOCKING: OnceLock<bool> = OnceLock::new();
        static UNLOCKED: OnceLock<bool> = OnceLock::new();
        let (registered, base, name) = match self {
            Self::Locking => (&LOCKING, c"unix", c"stead-read-only"),
            Self::Unlocked => (&UNLOCKED, c"unix-none", c"stead-read-only-unlocked"),
        };
        if *registered.get_or_init(|| register(base, name)) {
            Ok(name)
        } else {
            Err(rusqlite::Error::InvalidParameterName(format!(
                "SQLite has no {base:?} VFS"
            )))
        }
    }
}

/// Registers a copy of SQLite's VFS `base` that only opens files for reading, as `name`.
fn register(base: &CStr, name: &'static CStr) -> bool {
    // SAFETY: SQLite returns null or a VFS that stays registered for the life of the process.
    let Some(base) = (unsafe { ffi::sqlite3_vfs_find(base.as_ptr()).as_ref() }) else {
        return false;
    };
    let Some(open) = base.xOpen else {
        return false;
    };
    OPEN_FILE.get_or_init(|| open);
    let vfs = Box::leak(Box::new(ffi::sqlite3_vfs {
        pNext: std::ptr::null_mut(),
        zName: name.as_ptr(),
        xOpen: Some(open_for_reading),
        xDelete: Some(refuse_to_delete),
        ..*base
    }));
    // SAFETY: the VFS and its name are never freed. Everything else in it is SQLite's own, and
    // only depends on `pAppData`, which is copied too.
    unsafe { ffi::sqlite3_vfs_register(vfs, 0) == ffi::SQLITE_OK }
}

/// Opens a file as SQLite does, but never creates it and only for reading.
unsafe extern "C" fn open_for_reading(
    vfs: *mut ffi::sqlite3_vfs,
    name: ffi::sqlite3_filename,
    file: *mut ffi::sqlite3_file,
    flags: c_int,
    opened_flags: *mut c_int,
) -> c_int {
    let Some(open) = OPEN_FILE.get() else {
        return ffi::SQLITE_CANTOPEN;
    };
    // A file without a name is a temporary one outside the Harness's home.
    let flags = if name.is_null() {
        flags
    } else {
        flags & !(ffi::SQLITE_OPEN_READWRITE | ffi::SQLITE_OPEN_CREATE) | ffi::SQLITE_OPEN_READONLY
    };
    // SAFETY: the arguments are the ones SQLite calls its own function with.
    unsafe { open(vfs, name, file, flags, opened_flags) }
}

/// SQLite would delete the log of an empty database, even one it opened for reading.
unsafe extern "C" fn refuse_to_delete(
    _: *mut ffi::sqlite3_vfs,
    _: *const c_char,
    _: c_int,
) -> c_int {
    ffi::SQLITE_IOERR_DELETE
}

/// The file SQLite keeps beside the database at `path`.
pub(crate) fn beside(path: &Path, suffix: &str) -> PathBuf {
    let mut name = OsString::from(path);
    name.push(suffix);
    name.into()
}

/// `path` as a `file:` URI, in which `?`, `#` and `%` would mean something else.
fn uri(path: &Path) -> String {
    let mut uri = "file:".to_owned();
    for &byte in path.as_os_str().as_encoded_bytes() {
        if byte.is_ascii_alphanumeric() || b"/._-~".contains(&byte) {
            uri.push(char::from(byte));
        } else {
            let _ = write!(uri, "%{byte:02X}");
        }
    }
    uri
}
