//! What is in the workflows folder, and hearing of changes to it.

use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsStr;
use std::fs;
use std::io::{self, ErrorKind};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::mpsc::Sender;
use std::time::Instant;

use notify::event::ModifyKind;
use notify::{EventKind, RecommendedWatcher, RecursiveMode, Watcher};

use super::{Event, RETRY_INTERVAL, editor};

/// Directories that no Workflow's code is in: what Steady writes for editors, and what other tools
/// keep beside the code.
const SKIPPED_DIRS: [&str; 3] = [editor::DIR, ".git", "node_modules"];

/// The workflows folder, as far as loading it depends on it.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum Folder {
    /// There is none.
    Missing,
    /// It can't be read, for this reason.
    Unreadable(String),
    /// What counts in it, by its path there.
    Entries(BTreeMap<PathBuf, Entry>),
}

/// What is at a path in the workflows folder.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum Entry {
    /// A TypeScript file with these contents.
    File(Vec<u8>),
    /// A further name for the directory with this real path, whose files are under another name.
    Alias(PathBuf),
    /// Something with a TypeScript file's name, or a directory, that can't be read for this reason.
    Unreadable(String),
}

impl Folder {
    /// What is in the folder at `root` now.
    pub(super) fn read(root: &Path) -> Self {
        // A link that leads nowhere is a folder that can't be read, not a missing one.
        if let Err(error) = fs::symlink_metadata(root)
            && error.kind() == ErrorKind::NotFound
        {
            return Self::Missing;
        }
        let mut entries = BTreeMap::new();
        match walk(root, Path::new(""), &mut BTreeSet::new(), &mut entries) {
            Ok(()) => Self::Entries(entries),
            Err(error) => Self::Unreadable(error.to_string()),
        }
    }

    /// The paths in the folder of its `.d.ts` files, which can declare something for every file.
    pub(super) fn declaration_files(&self) -> impl Iterator<Item = PathBuf> {
        let entries = match self {
            Self::Entries(entries) => Some(entries),
            Self::Missing | Self::Unreadable(_) => None,
        };
        entries
            .into_iter()
            .flatten()
            .filter(|(path, entry)| {
                matches!(entry, Entry::File(_)) && has_suffix(path.as_os_str(), ".d.ts")
            })
            .map(|(path, _)| path.clone())
    }
}

/// Adds what counts under `root`'s directory `dir` to `found`. It follows links, as loading does, but
/// goes into each of the directories `entered` once.
fn walk(
    root: &Path,
    dir: &Path,
    entered: &mut BTreeSet<(u64, u64)>,
    found: &mut BTreeMap<PathBuf, Entry>,
) -> io::Result<()> {
    let path = root.join(dir);
    let metadata = fs::metadata(&path)?;
    if !entered.insert((metadata.dev(), metadata.ino())) {
        // Another name for a directory whose files are here already: only where it leads counts.
        found.insert(dir.to_path_buf(), Entry::Alias(fs::canonicalize(&path)?));
        return Ok(());
    }
    let entries = fs::read_dir(&path)?.collect::<io::Result<Vec<_>>>()?;
    let mut names: Vec<_> = entries.iter().map(fs::DirEntry::file_name).collect();
    names.sort();
    for name in names {
        // Editors keep locks and unfinished files under names with a dot first.
        let is_typescript = has_suffix(&name, ".ts") && !name.as_bytes().starts_with(b".");
        let path = dir.join(&name);
        let full_path = root.join(&path);
        let entry = match fs::metadata(&full_path) {
            Ok(metadata) if metadata.is_dir() => {
                if SKIPPED_DIRS.iter().any(|skipped| name == *skipped) {
                    continue;
                }
                match walk(root, &path, entered, found) {
                    Ok(()) => continue,
                    Err(error) => Entry::Unreadable(error.to_string()),
                }
            }
            _ if !is_typescript => continue,
            Ok(metadata) if metadata.is_file() => match fs::read(&full_path) {
                Ok(contents) => Entry::File(contents),
                Err(error) => Entry::Unreadable(error.to_string()),
            },
            // Reading a pipe could wait forever.
            Ok(_) => Entry::Unreadable("it isn't a file".to_owned()),
            Err(error) => Entry::Unreadable(error.to_string()),
        };
        found.insert(path, entry);
    }
    Ok(())
}

fn has_suffix(name: &OsStr, suffix: &str) -> bool {
    name.as_bytes().ends_with(suffix.as_bytes())
}

/// Hears of changes in the workflows folder. When the system can't report them, whoever uses this
/// has to look for them, so that is only logged.
pub(super) struct FolderWatch {
    watcher: Option<RecommendedWatcher>,
    /// The directory that is watched.
    watched: Option<Directory>,
    /// The directory that couldn't be watched last, and when to try it again. Trying goes through
    /// all of it.
    failed: Option<(Directory, Instant)>,
}

/// A directory's real path, and what tells it from another one there.
#[derive(PartialEq, Eq)]
struct Directory {
    path: PathBuf,
    device: u64,
    inode: u64,
}

impl Directory {
    fn at(path: &Path) -> io::Result<Self> {
        let path = fs::canonicalize(path)?;
        let metadata = fs::metadata(&path)?;
        Ok(Self {
            path,
            device: metadata.dev(),
            inode: metadata.ino(),
        })
    }
}

impl FolderWatch {
    /// Sends `events` an [`Event::Changed`] for every change.
    pub(super) fn new(events: Sender<Event>) -> Self {
        let watcher = notify::recommended_watcher(move |event| {
            if let Some(event) = event_for(event) {
                let _ = events.send(event);
            }
        });
        let watcher = watcher
            .inspect_err(|error| tracing::warn!(%error, "cannot watch the workflows folder"))
            .ok();
        Self {
            watcher,
            watched: None,
            failed: None,
        }
    }

    /// Watches the directory that is at `folder` now, if it isn't watched yet.
    pub(super) fn follow(&mut self, folder: &Path) {
        let Some(watcher) = &mut self.watcher else {
            return;
        };
        let found = Directory::at(folder).ok();
        if found == self.watched {
            return;
        }
        if let Some(old) = self.watched.take() {
            // It fails when that directory is gone.
            let _ = watcher.unwatch(&old.path);
        }
        let Some(found) = found else {
            return;
        };
        let failed = self.failed.take_if(|(failed, _)| *failed == found);
        let is_known = failed.is_some();
        if let Some((_, retry_at)) = failed
            && Instant::now() < retry_at
        {
            self.failed = Some((found, retry_at));
            return;
        }
        // One watch for all of it: macOS allows a process only a few.
        match watcher.watch(&found.path, RecursiveMode::Recursive) {
            Ok(()) => {
                self.watched = Some(found);
                self.failed = None;
            }
            Err(error) => {
                // Some of it may be watched.
                let _ = watcher.unwatch(&found.path);
                if !is_known {
                    tracing::warn!(%error, folder = %found.path.display(), "cannot watch the workflows folder; changes to it take longer to load");
                }
                self.failed = Some((found, Instant::now() + RETRY_INTERVAL));
            }
        }
    }

    /// Has the next [`follow`](Self::follow) watch the folder anew if the watch may have ended:
    /// because the folder is one of the `stale_paths`, or because changes `were_missed`.
    pub(super) fn invalidate(&mut self, stale_paths: &[PathBuf], were_missed: bool) {
        let Some(watched) = &self.watched else {
            return;
        };
        if were_missed || stale_paths.contains(&watched.path) {
            if let Some(watcher) = &mut self.watcher {
                let _ = watcher.unwatch(&watched.path);
            }
            self.watched = None;
        }
    }
}

/// What to tell the monitor of `event`, if anything.
fn event_for(event: notify::Result<notify::Event>) -> Option<Event> {
    let missed = Event::Changed {
        stale_paths: Vec::new(),
        were_missed: true,
    };
    match event {
        // Whatever kind such an event has, others were lost.
        Ok(event) if event.need_rescan() => Some(missed),
        // Steady reads the folder itself.
        Ok(event) if matches!(event.kind, EventKind::Access(_)) => None,
        Ok(event) => Some(Event::Changed {
            stale_paths: match event.kind {
                EventKind::Remove(_) | EventKind::Modify(ModifyKind::Name(_)) => event.paths,
                _ => Vec::new(),
            },
            were_missed: false,
        }),
        Err(error) => {
            tracing::warn!(%error, "watching the workflows folder failed");
            Some(missed)
        }
    }
}
