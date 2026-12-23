//! Where this Device's files are, and how they are read and replaced.

use std::ffi::OsString;
use std::fs::{self, DirBuilder, File};
use std::io::{self, ErrorKind, Write};
use std::os::unix::fs::DirBuilderExt;
use std::path::{Path, PathBuf};

use sha2::{Digest, Sha256};

/// Where this Device's own files are.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ClientFiles {
    /// `$XDG_CONFIG_HOME/stead/config.toml`.
    pub config: PathBuf,
    /// `$XDG_STATE_HOME/stead/client-state.json`.
    pub client_state: PathBuf,
}

impl ClientFiles {
    /// The files for this process's environment.
    pub fn from_env() -> io::Result<Self> {
        Self::resolve(|name| std::env::var_os(name))
    }

    /// The files for the environment that `var` reads. As for Steady, a variable that is set but
    /// empty counts as unset, and `STEAD_HOME` puts both under one root, in its `config` and
    /// `state` directories. It fails when neither an XDG variable nor `HOME` says where a file
    /// goes.
    pub fn resolve(var: impl Fn(&str) -> Option<OsString>) -> io::Result<Self> {
        let var = |name: &str| {
            var(name)
                .filter(|value| !value.is_empty())
                .map(PathBuf::from)
        };
        let directory = |in_stead_home: &str, xdg: &str, in_home: &str| {
            None.or_else(|| Some(var("STEAD_HOME")?.join(in_stead_home)))
                .or_else(|| Some(var(xdg)?.join("stead")))
                .or_else(|| Some(var("HOME")?.join(in_home).join("stead")))
                .ok_or_else(|| {
                    io::Error::new(
                        ErrorKind::NotFound,
                        format!("neither {xdg} nor HOME is set"),
                    )
                })
        };
        Ok(Self {
            config: directory("config", "XDG_CONFIG_HOME", ".config")?.join("config.toml"),
            client_state: directory("state", "XDG_STATE_HOME", ".local/state")?
                .join("client-state.json"),
        })
    }
}

/// One version of a file: a hash of its text, or that there is none.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Revision(State);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum State {
    Missing,
    Unreadable,
    Text([u8; 32]),
}

impl Revision {
    pub(super) const MISSING: Self = Self(State::Missing);
    pub(super) const UNREADABLE: Self = Self(State::Unreadable);

    /// The revision of a file with this text.
    pub(super) fn of(text: Option<&str>) -> Self {
        Self(match text {
            None => State::Missing,
            Some(text) => State::Text(Sha256::digest(text).into()),
        })
    }
}

/// The text of the file at `path`, if there is one.
pub(super) fn read(path: &Path) -> io::Result<Option<String>> {
    match fs::read_to_string(path) {
        Ok(text) => Ok(Some(text)),
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}

/// A file that no other `stead` changes while this exists.
pub(super) struct Exclusive {
    /// The file itself, where `path` was a link to it.
    target: PathBuf,
    _lock: Option<File>,
}

impl Exclusive {
    /// Waits for whichever `stead` is changing the file at `path`. The file may be missing, and
    /// its directory is made if that is.
    pub(super) fn open(path: &Path) -> io::Result<Self> {
        let target = match fs::canonicalize(path) {
            Ok(target) => target,
            Err(error) if error.kind() == ErrorKind::NotFound => {
                let (Some(directory), Some(name)) = (path.parent(), path.file_name()) else {
                    return Err(error);
                };
                // A link to a file that doesn't exist yet.
                if let Ok(target) = fs::read_link(path) {
                    return Self::open(&directory.join(target));
                }
                // The mode is Steady's, which shares these directories.
                DirBuilder::new()
                    .recursive(true)
                    .mode(0o700)
                    .create(directory)?;
                fs::canonicalize(directory)?.join(name)
            }
            Err(error) => return Err(error),
        };
        // The directory carries the lock, since the file is replaced. Where the file system has
        // no locks, two `stead`s that write in the same instant can lose one of the two changes.
        // That is better than writing nothing at all.
        let lock = target.parent().and_then(|directory| {
            let directory = File::open(directory).ok()?;
            directory.lock().ok()?;
            Some(directory)
        });
        Ok(Self {
            target,
            _lock: lock,
        })
    }

    /// Its text, if there is a file.
    pub(super) fn read(&self) -> io::Result<Option<String>> {
        read(&self.target)
    }

    /// Replaces it in one step, so that nobody ever reads half of it.
    pub(super) fn write(&self, text: &str) -> io::Result<()> {
        let mut name = OsString::from(".");
        name.push(self.target.file_name().unwrap_or_default());
        name.push(format!(".{}.tmp", std::process::id()));
        let unfinished = self.target.with_file_name(name);
        let written = (|| {
            let mut file = File::create(&unfinished)?;
            if let Ok(old) = fs::metadata(&self.target) {
                file.set_permissions(old.permissions())?;
            }
            file.write_all(text.as_bytes())?;
            file.sync_all()?;
            fs::rename(&unfinished, &self.target)
        })();
        if written.is_err() {
            let _ = fs::remove_file(&unfinished);
        }
        written
    }
}
