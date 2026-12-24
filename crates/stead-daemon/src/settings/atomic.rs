//! Replaces a file in one step.

use std::fs::{self, DirBuilder, File, OpenOptions};
use std::io::{self, ErrorKind, Write};
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::path::{Path, PathBuf};

/// Who may use the file afterwards.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Access {
    /// Whoever could before, or only its owner when the file is new.
    Unchanged,
    /// Only its owner.
    Private,
}

/// Makes `contents` the file at `path`, so that whoever reads it finds the old file or the new
/// one, also after a crash. A link stays, and the file that it leads to is replaced. The directory
/// is made if it's missing.
///
/// The unfinished file always has the same name, so one that a crash left behind doesn't stay.
/// Only one thread at a time may replace a file.
pub(super) fn replace(path: &Path, contents: &[u8], access: Access) -> io::Result<()> {
    let target = follow(path)?;
    let mut name = std::ffi::OsString::from(".");
    name.push(target.file_name().unwrap_or_default());
    name.push(".tmp");
    let unfinished = target.with_file_name(name);
    match fs::remove_file(&unfinished) {
        Err(error) if error.kind() != ErrorKind::NotFound => return Err(error),
        _ => {}
    }
    let written = (|| {
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&unfinished)?;
        if access == Access::Unchanged
            && let Ok(old) = fs::metadata(&target)
        {
            file.set_permissions(old.permissions())?;
        }
        file.write_all(contents)?;
        file.sync_all()?;
        fs::rename(&unfinished, &target)
    })();
    if written.is_err() {
        let _ = fs::remove_file(&unfinished);
    }
    written?;
    // Without this, a power loss could bring the old file back. Some file systems can't do it,
    // and the new file is in place either way.
    if let Some(directory) = target.parent() {
        let _ = File::open(directory).and_then(|directory| directory.sync_all());
    }
    Ok(())
}

/// The file itself, where `path` is a link to it. It may be missing, but its directory is there
/// afterwards.
fn follow(path: &Path) -> io::Result<PathBuf> {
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
