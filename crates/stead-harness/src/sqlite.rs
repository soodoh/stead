//! Opens a Harness's SQLite database without leaving a trace in the Harness's home.

use std::ffi::OsString;
use std::fmt::Write as _;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use rusqlite::config::DbConfig;
use rusqlite::{Connection, OpenFlags};

/// Opens the database at `path` for reading, with everything committed to it, also what is
/// still in its write-ahead log.
///
/// SQLite's plain read-only mode isn't enough: on a WAL database it creates and updates the
/// `-wal` and `-shm` files beside it. How to avoid that depends on which of them are there:
///
/// - **Both:** a program may have the database open, so the connection takes part in SQLite's
///   shared read lock, which never holds up a writer. It maps the `-shm` file read-only.
/// - **Only a log with something in it:** the program that wrote it is gone, because a running
///   one has the `-shm` file too. The connection indexes the log in memory, without locks.
/// - **Otherwise** the database file holds everything, and it is read as an immutable file.
pub(crate) fn open_read_only(path: &Path) -> io::Result<Connection> {
    let log_len = fs::metadata(beside(path, "-wal")).map(|log| log.len());
    let is_shared = log_len.is_ok() && beside(path, "-shm").exists();
    let has_log = log_len.is_ok_and(|len| len > 0);
    let options = match (is_shared, has_log) {
        (true, _) => "readonly_shm=1",
        (false, true) => "vfs=unix-none",
        (false, false) => "immutable=1",
    };
    open(&format!("{}?{options}", uri(path)), !is_shared).map_err(io::Error::other)
}

fn open(uri: &str, exclusive: bool) -> rusqlite::Result<Connection> {
    let flags = OpenFlags::SQLITE_OPEN_READ_ONLY
        | OpenFlags::SQLITE_OPEN_URI
        | OpenFlags::SQLITE_OPEN_NO_MUTEX;
    let connection = Connection::open_with_flags(uri, flags)?;
    // Closing the last connection must not try to write the log back into the database.
    connection.set_db_config(DbConfig::SQLITE_DBCONFIG_NO_CKPT_ON_CLOSE, true)?;
    if exclusive {
        // Keeps the log's index in memory instead of in a new `-shm` file.
        connection.pragma_update(None, "locking_mode", "exclusive")?;
    }
    Ok(connection)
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
