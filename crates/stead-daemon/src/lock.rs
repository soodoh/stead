//! The single-instance lock: one Steady per runtime directory.

use std::fs::{File, OpenOptions, TryLockError};
use std::io;
use std::os::fd::{AsFd, BorrowedFd, OwnedFd};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::Path;

/// An exclusive lock on the lock file, held until it is dropped or the process exits.
/// The kernel releases it when the process dies, so a crash never leaves it stuck.
#[derive(Debug)]
pub struct InstanceLock {
    file: File,
}

/// Why [`InstanceLock::acquire`] failed.
#[derive(Debug)]
pub enum LockError {
    /// Another Steady holds the lock.
    AlreadyRunning,
    /// The lock file couldn't be opened or locked.
    Io(io::Error),
}

impl InstanceLock {
    /// Takes the lock at `path`, creating the file (mode 0600) if it's missing. It never
    /// waits: when another process holds the lock, it fails with
    /// [`LockError::AlreadyRunning`].
    pub fn acquire(path: &Path) -> Result<Self, LockError> {
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .mode(0o600)
            .open(path)
            .map_err(LockError::Io)?;
        match file.try_lock() {
            Ok(()) => Ok(Self { file }),
            Err(TryLockError::WouldBlock) => Err(LockError::AlreadyRunning),
            Err(TryLockError::Error(error)) => Err(LockError::Io(error)),
        }
    }

    /// Goes on holding the lock at `path` through `file`, which the Steady before this one in
    /// the same process locked. When `file` isn't what is at `path` any more, it is closed,
    /// and there is no lock.
    pub fn adopt(file: OwnedFd, path: &Path) -> Option<Self> {
        let file = File::from(file);
        let (ours, theirs) = (file.metadata().ok()?, std::fs::metadata(path).ok()?);
        let is_at_path = (ours.dev(), ours.ino()) == (theirs.dev(), theirs.ino());
        // Locking it again changes nothing when it is locked, as it should be.
        (is_at_path && file.try_lock().is_ok()).then_some(Self { file })
    }
}

impl AsFd for InstanceLock {
    fn as_fd(&self) -> BorrowedFd<'_> {
        self.file.as_fd()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_second_lock_fails_until_the_first_is_dropped() {
        let path = std::env::temp_dir().join(format!("steady-lock-{}", std::process::id()));
        let first = InstanceLock::acquire(&path).unwrap();
        assert!(matches!(
            InstanceLock::acquire(&path),
            Err(LockError::AlreadyRunning)
        ));
        drop(first);
        InstanceLock::acquire(&path).unwrap();
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn an_adopted_lock_was_never_released() {
        let path = std::env::temp_dir().join(format!("steady-adopt-{}", std::process::id()));
        let first = InstanceLock::acquire(&path).unwrap();
        // A duplicate shares the lock, as a descriptor kept across `execve` does.
        let inherited = first.as_fd().try_clone_to_owned().unwrap();
        drop(first);
        let adopted = InstanceLock::adopt(inherited, &path).unwrap();
        assert!(matches!(
            InstanceLock::acquire(&path),
            Err(LockError::AlreadyRunning)
        ));

        // Once the file is gone, the old lock keeps nobody out, so it isn't worth having.
        std::fs::remove_file(&path).unwrap();
        let replaced = InstanceLock::acquire(&path).unwrap();
        let stale = adopted.as_fd().try_clone_to_owned().unwrap();
        assert!(InstanceLock::adopt(stale, &path).is_none());
        drop(replaced);
        std::fs::remove_file(path).unwrap();
    }
}
