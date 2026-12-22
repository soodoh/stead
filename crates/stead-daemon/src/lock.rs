//! The single-instance lock: one Steady per runtime directory.

use std::fs::{File, OpenOptions, TryLockError};
use std::io;
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;

/// An exclusive lock on the lock file, held until it is dropped or the process exits.
/// The kernel releases it when the process dies, so a crash never leaves it stuck.
#[derive(Debug)]
pub struct InstanceLock {
    _file: File,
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
            Ok(()) => Ok(Self { _file: file }),
            Err(TryLockError::WouldBlock) => Err(LockError::AlreadyRunning),
            Err(TryLockError::Error(error)) => Err(LockError::Io(error)),
        }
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
}
