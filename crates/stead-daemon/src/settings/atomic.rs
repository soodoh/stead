//! Replaces a file in one step.
//!
//! `stead` replaces its own files in the same way, with code of its own, because it can't depend
//! on this crate (ADR 0014).

use std::fs::{self, DirBuilder, File, OpenOptions};
use std::io::{self, ErrorKind, Write};
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::path::{Path, PathBuf};

/// Who may use the file afterwards.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Access {
    /// Whoever could before, or only its owner when the file is new.
    Unchanged,
    /// Only its owner.
    Private,
    /// An explicit permission mode (masked to `0o777`).
    Mode(u32),
}

/// A file that is written, beside the one it is to replace. It goes when it is dropped instead.
pub(crate) struct Replacement {
    unfinished: PathBuf,
    target: PathBuf,
}

/// Writes `contents` to replace the file at `path`. A link stays, and the file that it leads to is
/// replaced. The directory is made if it's missing.
///
/// The unfinished file always has the same name, so one that a crash left behind doesn't stay.
/// Only one thread at a time may replace a file.
pub(crate) fn prepare(path: &Path, contents: &[u8], access: Access) -> io::Result<Replacement> {
    let target = follow(path)?;
    let mut name = std::ffi::OsString::from(".");
    name.push(target.file_name().unwrap_or_default());
    name.push(".tmp");
    let unfinished = target.with_file_name(name);
    match fs::remove_file(&unfinished) {
        Err(error) if error.kind() != ErrorKind::NotFound => return Err(error),
        _ => {}
    }
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&unfinished)?;
    let replacement = Replacement { unfinished, target };
    match access {
        Access::Unchanged => {
            if let Ok(old) = fs::metadata(&replacement.target) {
                file.set_permissions(old.permissions())?;
            }
        }
        Access::Private => {}
        Access::Mode(mode) => {
            use std::os::unix::fs::PermissionsExt;
            file.set_permissions(fs::Permissions::from_mode(mode & 0o777))?;
        }
    }
    file.write_all(contents)?;
    file.sync_all()?;
    Ok(replacement)
}

impl Replacement {
    /// Puts it in place, so that whoever reads the file finds the old one or this, also after a
    /// crash.
    pub(crate) fn put_in_place(self) -> io::Result<()> {
        fs::rename(&self.unfinished, &self.target)?;
        // Without this, a power loss could bring the old file back. Some file systems can't do
        // it, and the new file is in place either way.
        if let Some(directory) = self.target.parent() {
            let _ = File::open(directory).and_then(|directory| directory.sync_all());
        }
        Ok(())
    }
}

impl Drop for Replacement {
    fn drop(&mut self) {
        // Once it is in place, there is nothing here.
        let _ = fs::remove_file(&self.unfinished);
    }
}

/// The file itself, where `path` is a link to it. It may be missing, but its directory is there
/// afterwards.
pub(crate) fn follow(path: &Path) -> io::Result<PathBuf> {
    match fs::canonicalize(path) {
        Err(error) if error.kind() == ErrorKind::NotFound => {
            let (Some(directory), Some(name)) = (path.parent(), path.file_name()) else {
                return Err(error);
            };
            // A link to a file that doesn't exist yet.
            if let Ok(target) = fs::read_link(path) {
                return follow(&directory.join(target));
            }
            DirBuilder::new()
                .recursive(true)
                .mode(0o700)
                .create(directory)?;
            Ok(fs::canonicalize(directory)?.join(name))
        }
        target => target,
    }
}
