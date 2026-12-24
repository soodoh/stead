//! The files of a Codex home: which rollouts it holds, how they are read, the names of the
//! sessions and whether one is being written.

use std::collections::BTreeMap;
use std::fs::{self, File};
use std::io::{self, BufRead, BufReader, Read};
use std::path::{Path, PathBuf};

use ruzstd::decoding::FrameDecoder;
use ruzstd::decoding::StreamingDecoder;
use serde::Deserialize;

use super::read_error;
use crate::reader::ReaderError;

/// What Codex adds to the name of a rollout it compresses.
const COMPRESSED: &str = ".zst";

/// One rollout file, as its name describes it.
#[derive(Debug, Clone)]
pub(super) struct RolloutFile {
    pub(super) path: PathBuf,
    /// The session it belongs to.
    pub(super) session_id: String,
    /// The file's own id, which is the session's unless the session was reverted.
    pub(super) rollout_id: String,
    /// When it was started, as written in the name, which sorts by time.
    pub(super) stamp: String,
}

impl RolloutFile {
    /// Reads the name `rollout-<YYYY-MM-DDTHH-MM-SS>-<session>[_<rollout>].jsonl[.zst]`.
    fn parse(path: PathBuf) -> Option<Self> {
        let name = path.file_name()?.to_str()?;
        let name = name.strip_suffix(COMPRESSED).unwrap_or(name);
        let name = name.strip_prefix("rollout-")?.strip_suffix(".jsonl")?;
        let (stamp, ids) = (name.get(..19)?, name.get(19..)?.strip_prefix('-')?);
        let (session_id, rollout_id) = ids.split_once('_').unwrap_or((ids, ids));
        Some(Self {
            session_id: session_id.to_owned(),
            rollout_id: rollout_id.to_owned(),
            stamp: stamp.to_owned(),
            path,
        })
    }
}

/// The rollouts of a home, by name.
pub(super) struct Index {
    /// The current rollout of each session under `sessions/`.
    pub(super) sessions: BTreeMap<String, RolloutFile>,
    /// The current rollout of each session that is only under `archived_sessions/`.
    pub(super) archived: BTreeMap<String, RolloutFile>,
    /// Every rollout, the archived ones included, by its own id.
    pub(super) rollouts: BTreeMap<String, RolloutFile>,
}

impl Index {
    pub(super) fn scan(home: &Path) -> Result<Self, ReaderError> {
        let mut rollouts = BTreeMap::new();
        let mut current = |dir: &str| -> Result<BTreeMap<String, RolloutFile>, ReaderError> {
            let mut sessions: BTreeMap<String, RolloutFile> = BTreeMap::new();
            for file in walk(&home.join(dir))? {
                let newest = sessions.get(&file.session_id).is_none_or(|known| {
                    (&file.stamp, &file.rollout_id) > (&known.stamp, &known.rollout_id)
                });
                if newest {
                    sessions.insert(file.session_id.clone(), file.clone());
                }
                rollouts.insert(file.rollout_id.clone(), file);
            }
            Ok(sessions)
        };
        let mut archived = current("archived_sessions")?;
        let sessions = current("sessions")?;
        archived.retain(|id, _| !sessions.contains_key(id));
        Ok(Self {
            sessions,
            archived,
            rollouts,
        })
    }

    /// The current rollout of the session `id`, archived or not.
    pub(super) fn file(&self, id: &str) -> Option<&RolloutFile> {
        self.sessions.get(id).or_else(|| self.archived.get(id))
    }
}

/// The rollouts under `dir`. While Codex compresses one, both forms can be there, and the
/// plain one counts.
fn walk(dir: &Path) -> Result<Vec<RolloutFile>, ReaderError> {
    let mut paths = Vec::new();
    let mut dirs = vec![dir.to_path_buf()];
    while let Some(dir) = dirs.pop() {
        let entries = match fs::read_dir(&dir) {
            Ok(entries) => entries,
            Err(err) if err.kind() == io::ErrorKind::NotFound => continue,
            Err(err) => return Err(read_error(&dir, err)),
        };
        for entry in entries {
            let entry = entry.map_err(|err| read_error(&dir, err))?;
            if entry.file_type().is_ok_and(|kind| kind.is_dir()) {
                dirs.push(entry.path());
            } else {
                paths.push(entry.path());
            }
        }
    }
    // The plain name sorts first, so it is the one kept.
    paths.sort();
    let mut files: Vec<RolloutFile> = paths.into_iter().filter_map(RolloutFile::parse).collect();
    files.dedup_by(|a, b| a.stamp == b.stamp && a.rollout_id == b.rollout_id);
    Ok(files)
}

/// Opens a rollout's lines, decompressing them if it is compressed. Codex may have compressed
/// or restored the file since it was listed, so the other form is tried too.
pub(super) fn open(path: &Path) -> io::Result<Box<dyn BufRead>> {
    let (file, path) = match File::open(path) {
        Ok(file) => (file, path.to_path_buf()),
        Err(err) if err.kind() == io::ErrorKind::NotFound => {
            let name = path.as_os_str().to_string_lossy();
            let other = match name.strip_suffix(COMPRESSED) {
                Some(plain) => PathBuf::from(plain),
                None => PathBuf::from(format!("{name}{COMPRESSED}")),
            };
            (File::open(&other).map_err(|_| err)?, other)
        }
        Err(err) => return Err(err),
    };
    let file = BufReader::new(file);
    Ok(if path.to_string_lossy().ends_with(COMPRESSED) {
        Box::new(BufReader::new(Frames::Between(file)))
    } else {
        Box::new(file)
    })
}

/// The decompressed content of a zstd file, which is one frame after another.
enum Frames {
    Between(BufReader<File>),
    Inside(Box<StreamingDecoder<BufReader<File>, FrameDecoder>>),
    Done,
}

impl Read for Frames {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let undecodable = |err: String| io::Error::new(io::ErrorKind::InvalidData, err);
        loop {
            match std::mem::replace(self, Self::Done) {
                Self::Inside(mut frame) => {
                    let read = frame
                        .read(buf)
                        .map_err(|err| undecodable(err.to_string()))?;
                    if read > 0 || buf.is_empty() {
                        *self = Self::Inside(frame);
                        return Ok(read);
                    }
                    *self = Self::Between(frame.into_inner());
                }
                Self::Between(mut file) => {
                    if file.fill_buf()?.is_empty() {
                        return Ok(0);
                    }
                    let frame =
                        StreamingDecoder::new(file).map_err(|err| undecodable(err.to_string()))?;
                    *self = Self::Inside(Box::new(frame));
                }
                Self::Done => return Ok(0),
            }
        }
    }
}

/// The name of each session that has one. Codex appends a line for every rename, so the last
/// one counts.
pub(super) fn titles(home: &Path) -> Result<BTreeMap<String, String>, ReaderError> {
    #[derive(Deserialize)]
    struct Named {
        id: String,
        thread_name: String,
    }

    let path = home.join("session_index.jsonl");
    let bytes = match fs::read(&path) {
        Ok(bytes) => bytes,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(BTreeMap::new()),
        Err(err) => return Err(read_error(&path, err)),
    };
    let mut titles = BTreeMap::new();
    for line in bytes.split(|&byte| byte == b'\n') {
        let Ok(named) = serde_json::from_slice::<Named>(line) else {
            continue;
        };
        if named.thread_name.is_empty() {
            titles.remove(&named.id);
        } else {
            titles.insert(named.id, named.thread_name);
        }
    }
    Ok(titles)
}

/// Whether a Codex process holds the session's writer lock. Trying the lock would take it, so
/// the kernel's list of locks is read instead. Where there is no such list, the lock file
/// being there counts: Codex removes it when the writer is done.
///
/// A Codex from before writer locks leaves no lock file, and its sessions read as idle.
pub(super) fn is_being_written(home: &Path, session_id: &str) -> bool {
    let lock = home
        .join("thread-writer-locks")
        .join(format!("{session_id}.lock"));
    let Ok(metadata) = fs::metadata(&lock) else {
        return false;
    };
    #[cfg(unix)]
    if let Ok(locks) = fs::read_to_string("/proc/locks") {
        let inode = std::os::unix::fs::MetadataExt::ino(&metadata);
        return locks.lines().any(|line| holds(line, inode));
    }
    metadata.is_file()
}

/// Whether a line of `/proc/locks`, such as `1: FLOCK  ADVISORY  WRITE 812 08:01:42 0 EOF`,
/// says that the file with `inode` is exclusively locked.
#[cfg(unix)]
fn holds(line: &str, inode: u64) -> bool {
    let fields: Vec<&str> = line.split_whitespace().collect();
    matches!(
        fields.as_slice(),
        [_, "FLOCK", _, "WRITE", _, file, ..]
            if file.rsplit(':').next().is_some_and(|locked| locked.parse() == Ok(inode))
    )
}
