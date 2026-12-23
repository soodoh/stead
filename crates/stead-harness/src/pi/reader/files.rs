//! pi's session files, which are only ever opened for reading.
//!
//! A file holds one JSON record per line: a header, then an entry per line. pi appends a whole
//! line at a time, so a last line without its newline is still being written and is left out.
//! Like pi, a reader skips a line it can't parse.

use std::collections::BTreeSet;
use std::fs::{self, File};
use std::io::{self, BufRead, BufReader, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};

use serde_json::Value;

use super::events::Entry;
use crate::jsonl;
use crate::reader::{FlagReason, ReaderError};
use crate::time::Timestamp;

/// The first record of a session file.
pub(super) struct Header {
    pub(super) id: String,
    pub(super) cwd: Option<String>,
    pub(super) created_at: Option<Timestamp>,
    /// The file of the session this one was forked from.
    pub(super) parent_session: Option<PathBuf>,
}

/// What the first line of a file says it is.
pub(super) enum FirstLine {
    Session(Header),
    /// A session in a format the reader can't decode, with its header if that could be read.
    Undecodable {
        detail: String,
        header: Option<Header>,
    },
    /// Nothing yet: the file is empty, or the line is still being written.
    Unfinished,
}

/// Reads the first line of the file at `path`, which holds a session's header.
pub(super) fn first_line(path: &Path) -> Result<FirstLine, ReaderError> {
    let mut line = Vec::new();
    File::open(path)
        .and_then(|file| BufReader::new(file).read_until(b'\n', &mut line))
        .map_err(|source| io_error(path, source))?;
    if !line.ends_with(b"\n") {
        return Ok(FirstLine::Unfinished);
    }
    let undecodable = |detail: String, header| Ok(FirstLine::Undecodable { detail, header });
    let Some(record) = jsonl::parse(line.trim_ascii()).filter(|record| record["type"] == "session")
    else {
        return undecodable("it has no session header".to_owned(), None);
    };
    let text = |field: &str| record[field].as_str().map(str::to_owned);
    let header = text("id").map(|id| Header {
        id,
        cwd: text("cwd"),
        created_at: text("timestamp").and_then(|at| Timestamp::from_rfc3339(&at)),
        parent_session: text("parentSession").map(PathBuf::from),
    });
    // Version 1, which has no version field, has no entry ids to anchor at. Version 2 differs
    // from 3 only in a role the reader leaves out.
    let version = record["version"].as_u64().unwrap_or(1);
    if !(2..=3).contains(&version) {
        return undecodable(format!("session format version {version}"), header);
    }
    match header {
        Some(header) => Ok(FirstLine::Session(header)),
        None => undecodable("its header has no id".to_owned(), None),
    }
}

/// Every entry of the session file at `path`, in the order pi added them.
pub(super) fn entries(path: &Path) -> Result<Vec<Entry>, ReaderError> {
    let bytes = fs::read(path).map_err(|source| io_error(path, source))?;
    Ok(bytes
        .split_inclusive(|&byte| byte == b'\n')
        .filter_map(|line| entry(line.strip_suffix(b"\n")?))
        .collect())
}

fn entry(line: &[u8]) -> Option<Entry> {
    Entry::new(jsonl::parse(line.trim_ascii())?)
}

/// The entries of a session file from the last to the first, read only as far as they are
/// asked for.
pub(super) struct EntriesFromEnd {
    file: File,
    path: PathBuf,
    /// How much of the file comes before `tail`.
    before: u64,
    /// What was read and not returned yet.
    tail: Vec<u8>,
}

impl EntriesFromEnd {
    pub(super) fn open(path: &Path) -> Result<Self, ReaderError> {
        let mut file = File::open(path).map_err(|source| io_error(path, source))?;
        let before = file
            .seek(SeekFrom::End(0))
            .map_err(|source| io_error(path, source))?;
        let mut entries = Self {
            file,
            path: path.to_owned(),
            before,
            tail: Vec::new(),
        };
        // Leave out a line that is still being written.
        loop {
            if let Some(newline) = entries.tail.iter().rposition(|&byte| byte == b'\n') {
                entries.tail.truncate(newline + 1);
                return Ok(entries);
            }
            if !entries.read_more()? {
                entries.tail.clear();
                return Ok(entries);
            }
        }
    }

    /// Reads the part of the file before `tail`, and returns whether there was any.
    fn read_more(&mut self) -> Result<bool, ReaderError> {
        if self.before == 0 {
            return Ok(false);
        }
        // Doubling keeps a long line from being read over and over.
        let wanted = self.before.min(16 * 1024.max(self.tail.len() as u64));
        self.before -= wanted;
        let mut chunk = Vec::new();
        self.file
            .seek(SeekFrom::Start(self.before))
            .and_then(|_| {
                Read::by_ref(&mut self.file)
                    .take(wanted)
                    .read_to_end(&mut chunk)
            })
            .map_err(|source| io_error(&self.path, source))?;
        chunk.append(&mut self.tail);
        self.tail = chunk;
        Ok(true)
    }

    fn next_line(&mut self) -> Result<Option<Vec<u8>>, ReaderError> {
        loop {
            let Some(line) = self.tail.strip_suffix(b"\n") else {
                return Ok(None);
            };
            if let Some(newline) = line.iter().rposition(|&byte| byte == b'\n') {
                let line = line[newline + 1..].to_vec();
                self.tail.truncate(newline + 1);
                return Ok(Some(line));
            }
            if !self.read_more()? {
                // It is the first line of the file.
                let mut line = std::mem::take(&mut self.tail);
                line.pop();
                return Ok(Some(line));
            }
        }
    }

    pub(super) fn next_entry(&mut self) -> Result<Option<Entry>, ReaderError> {
        while let Some(line) = self.next_line()? {
            if let Some(entry) = entry(&line) {
                return Ok(Some(entry));
            }
        }
        Ok(None)
    }
}

/// Where pi keeps the sessions of the agent directory `home`: `sessions`, and the directory
/// that `session_dir` or else the agent's settings name in its place. Sessions from before that
/// was set are still in `sessions`.
pub(super) fn session_dirs(
    home: &Path,
    user_home: Option<&Path>,
    session_dir: Option<&Path>,
) -> Vec<PathBuf> {
    let configured = session_dir.map(Path::to_owned).or_else(|| {
        let settings = fs::read(home.join("settings.json")).ok()?;
        let settings: Value = serde_json::from_slice(&settings).ok()?;
        settings["sessionDir"].as_str().map(PathBuf::from)
    });
    let configured = configured.and_then(|dir| match dir.strip_prefix("~") {
        Ok(rest) => Some(user_home?.join(rest)),
        // pi takes a relative one from the directory it runs in, which isn't known here.
        Err(_) => dir.is_absolute().then_some(dir),
    });
    configured
        .into_iter()
        .chain([home.join("sessions")])
        .collect()
}

/// The session files in `dirs` and in their directories, one of which pi makes for each `cwd`.
pub(super) fn session_files(dirs: &[PathBuf]) -> Result<BTreeSet<PathBuf>, ReaderError> {
    let mut files = BTreeSet::new();
    for dir in dirs {
        for path in children(dir)? {
            let is_session = |path: &PathBuf| {
                path.extension()
                    .is_some_and(|extension| extension == "jsonl")
                    && path.is_file()
            };
            if path.is_dir() {
                // One that can't be read must not hide the sessions in the others.
                let inside = children(&path).unwrap_or_default();
                files.extend(inside.into_iter().filter(is_session));
            } else if is_session(&path) {
                files.insert(path);
            }
        }
    }
    Ok(files)
}

/// What is in a directory, or nothing when it doesn't exist.
fn children(dir: &Path) -> Result<Vec<PathBuf>, ReaderError> {
    let read = || -> io::Result<Vec<PathBuf>> {
        fs::read_dir(dir)?.map(|entry| Ok(entry?.path())).collect()
    };
    match read() {
        // A `sessionDir` that names a file holds no sessions either.
        Err(err)
            if matches!(
                err.kind(),
                io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
            ) =>
        {
            Ok(Vec::new())
        }
        children => children.map_err(|source| io_error(dir, source)),
    }
}

/// The session id in a name pi gave a file: `<timestamp>_<session id>.jsonl`.
pub(super) fn id_in_name(path: &Path) -> Option<&str> {
    let (timestamp, id) = path.file_stem()?.to_str()?.split_once('_')?;
    timestamp
        .starts_with(|first: char| first.is_ascii_digit())
        .then_some(id)
}

pub(super) fn undecodable(detail: String) -> ReaderError {
    ReaderError::Flagged(FlagReason::Undecodable { detail })
}

pub(super) fn io_error(path: &Path, source: io::Error) -> ReaderError {
    ReaderError::Io {
        path: path.to_owned(),
        source,
    }
}
