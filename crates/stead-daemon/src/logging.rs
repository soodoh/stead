//! Steady's log: structured JSON lines through `tracing`, in a file rotated by size.

use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use tracing::level_filters::LevelFilter;
use tracing_subscriber::layer::SubscriberExt;
use tracing_subscriber::util::SubscriberInitExt;
use tracing_subscriber::{Registry, reload};

use crate::settings::sections::LogLevel;

/// Rotate the log once it would grow past this many bytes.
pub const MAX_LOG_BYTES: u64 = 10 * 1024 * 1024;
/// How many rotated logs to keep beside the live one.
pub const KEPT_LOGS: usize = 5;

/// Sends `tracing` events at `level` and above to `path` as JSON lines, rotated by size.
/// Returns what changes the level. It fails when the log file can't be opened, or when a global
/// subscriber is already set.
pub fn init(path: &Path, level: LogLevel) -> io::Result<LevelHandle> {
    let writer = RotatingFile::open(path, MAX_LOG_BYTES, KEPT_LOGS)?;
    let (level, handle) = reload::Layer::new(filter(level));
    let lines = tracing_subscriber::fmt::layer()
        .json()
        .with_writer(Mutex::new(writer));
    tracing_subscriber::registry()
        .with(level)
        .with(lines)
        .try_init()
        .map_err(io::Error::other)?;
    Ok(LevelHandle(handle))
}

/// Changes the level of the log while Steady runs.
pub struct LevelHandle(reload::Handle<LevelFilter, Registry>);

impl LevelHandle {
    /// Logs events at `level` and above from now on.
    pub fn set(&self, level: LogLevel) {
        // It fails only once the subscriber is gone, and the global one never goes.
        let _ = self.0.reload(filter(level));
    }
}

fn filter(level: LogLevel) -> LevelFilter {
    match level {
        LogLevel::Error => LevelFilter::ERROR,
        LogLevel::Warn => LevelFilter::WARN,
        LogLevel::Info => LevelFilter::INFO,
        LogLevel::Debug => LevelFilter::DEBUG,
        LogLevel::Trace => LevelFilter::TRACE,
    }
}

/// A log file that moves itself aside once it reaches a size: `steady.log` becomes
/// `steady.log.1`, `steady.log.1` becomes `steady.log.2`, and so on, and the oldest beyond
/// the kept count is deleted.
///
/// It rotates only between lines, so a line is never split across two files.
#[derive(Debug)]
pub struct RotatingFile {
    path: PathBuf,
    max_bytes: u64,
    kept: usize,
    file: File,
    len: u64,
    /// Whether the last byte written ended a line.
    at_line_start: bool,
}

impl RotatingFile {
    /// Opens `path` for appending (mode 0600), keeping what's already in it.
    pub fn open(path: &Path, max_bytes: u64, kept: usize) -> io::Result<Self> {
        let file = open_append(path)?;
        let len = file.metadata()?.len();
        Ok(Self {
            path: path.to_owned(),
            max_bytes,
            kept,
            file,
            len,
            at_line_start: true,
        })
    }

    fn rotated(&self, n: usize) -> PathBuf {
        let mut name = self.path.clone().into_os_string();
        name.push(format!(".{n}"));
        PathBuf::from(name)
    }

    fn rotate(&mut self) -> io::Result<()> {
        if self.kept == 0 {
            fs::remove_file(&self.path).or_else(ignore_missing)?;
        } else {
            fs::remove_file(self.rotated(self.kept)).or_else(ignore_missing)?;
            for n in (1..self.kept).rev() {
                fs::rename(self.rotated(n), self.rotated(n + 1)).or_else(ignore_missing)?;
            }
            fs::rename(&self.path, self.rotated(1)).or_else(ignore_missing)?;
        }
        self.file = open_append(&self.path)?;
        self.len = 0;
        Ok(())
    }
}

impl Write for RotatingFile {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        if self.at_line_start && self.len > 0 && self.len + buf.len() as u64 > self.max_bytes {
            self.rotate()?;
        }
        let written = self.file.write(buf)?;
        self.len += written as u64;
        if let Some(last) = buf[..written].last() {
            self.at_line_start = *last == b'\n';
        }
        Ok(written)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.file.flush()
    }
}

fn open_append(path: &Path) -> io::Result<File> {
    OpenOptions::new()
        .create(true)
        .append(true)
        .mode(0o600)
        .open(path)
}

fn ignore_missing(error: io::Error) -> io::Result<()> {
    if error.kind() == io::ErrorKind::NotFound {
        Ok(())
    } else {
        Err(error)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scratch(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("steady-log-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn read(path: PathBuf) -> String {
        fs::read_to_string(path).unwrap_or_default()
    }

    #[test]
    fn it_rotates_before_a_line_would_pass_the_limit() {
        let dir = scratch("rotate");
        let path = dir.join("steady.log");
        let mut log = RotatingFile::open(&path, 10, 2).unwrap();
        log.write_all(b"aaaa\n").unwrap();
        log.write_all(b"bbbb\n").unwrap();
        log.write_all(b"cccc\n").unwrap();
        log.write_all(b"dddd\n").unwrap();
        log.write_all(b"eeee\n").unwrap();
        log.write_all(b"ffff\n").unwrap();
        assert_eq!(read(path.clone()), "eeee\nffff\n");
        assert_eq!(read(dir.join("steady.log.1")), "cccc\ndddd\n");
        assert_eq!(read(dir.join("steady.log.2")), "aaaa\nbbbb\n");
        log.write_all(b"gggg\n").unwrap();
        assert_eq!(read(path), "gggg\n");
        assert_eq!(read(dir.join("steady.log.2")), "cccc\ndddd\n");
        assert!(!dir.join("steady.log.3").exists());
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_line_longer_than_the_limit_is_written_whole() {
        let dir = scratch("long");
        let path = dir.join("steady.log");
        let mut log = RotatingFile::open(&path, 4, 1).unwrap();
        log.write_all(b"a long line\n").unwrap();
        assert_eq!(read(path), "a long line\n");
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_line_written_in_pieces_stays_in_one_file() {
        let dir = scratch("pieces");
        let path = dir.join("steady.log");
        let mut log = RotatingFile::open(&path, 6, 1).unwrap();
        log.write_all(b"aaaa").unwrap();
        log.write_all(b"bbbb\n").unwrap();
        log.write_all(b"cc\n").unwrap();
        assert_eq!(read(dir.join("steady.log.1")), "aaaabbbb\n");
        assert_eq!(read(path), "cc\n");
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn reopening_counts_what_is_already_there() {
        let dir = scratch("reopen");
        let path = dir.join("steady.log");
        fs::write(&path, "old line\n").unwrap();
        let mut log = RotatingFile::open(&path, 12, 1).unwrap();
        log.write_all(b"new line\n").unwrap();
        assert_eq!(read(dir.join("steady.log.1")), "old line\n");
        assert_eq!(read(path), "new line\n");
        fs::remove_dir_all(dir).unwrap();
    }
}
