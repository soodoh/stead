//! Where a holder puts its Unix socket and durable spool.
//!
//! Holder sockets live under `$XDG_RUNTIME_DIR/stead/h/<holder-id>.sock` (or
//! `${TMPDIR:-/tmp}/stead-<uid>/h/<holder-id>.sock` when `XDG_RUNTIME_DIR` is unset),
//! keeping paths short for macOS's `sun_path` limit (spec #95, default 5). Spools live
//! under `$XDG_STATE_HOME/stead/holders/<holder-id>.spool` (or
//! `$HOME/.local/state/stead/holders/<holder-id>.spool`).
//!
//! When `STEAD_HOME` is set, both sit under that isolated root: `<STEAD_HOME>/h/<id>.sock`
//! and `<STEAD_HOME>/state/holders/<id>.spool`.

use std::ffi::OsString;
use std::fmt;
use std::fs::{self, DirBuilder};
use std::io;
use std::os::unix::fs::{DirBuilderExt, MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Deserializer, Serialize};

/// The environment variable in which a holder gives its child the path of its socket, for
/// link shims such as `steady hook` to connect to.
pub const SOCKET_ENV: &str = "STEAD_HOLDER_SOCKET";
/// The subdirectory inside Steady's runtime directory that holds holder sockets.
pub const SOCKETS_SUBDIR: &str = "h";
/// The subdirectory inside Steady's state directory that holds holder spools.
pub const SPOOLS_SUBDIR: &str = "holders";
/// Maximum length of a [`HolderId`] in bytes.
pub const MAX_HOLDER_ID_LEN: usize = 64;

/// Why a candidate [`HolderId`] was rejected.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum HolderIdError {
    /// The id was empty.
    Empty,
    /// The id exceeded [`MAX_HOLDER_ID_LEN`] bytes.
    TooLong {
        /// The id's length in bytes.
        len: usize,
    },
    /// The id contained a character outside ASCII alphanumerics, `-` and `_`.
    InvalidCharacter {
        /// The offending character.
        ch: char,
    },
}

impl fmt::Display for HolderIdError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Empty => f.write_str("holder id must not be empty"),
            Self::TooLong { len } => write!(
                f,
                "holder id of {len} bytes exceeds the {MAX_HOLDER_ID_LEN}-byte limit"
            ),
            Self::InvalidCharacter { ch } => write!(
                f,
                "holder id contains invalid character {ch:?} (allowed: ASCII letters, digits, '-' and '_')"
            ),
        }
    }
}

impl std::error::Error for HolderIdError {}

/// Identifies one holder process and names its socket and spool files.
///
/// Restricted to 1..=64 ASCII letters, digits, `-` and `_` so it is always a safe file name
/// and keeps Unix socket paths within macOS's `sun_path` limit.
#[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize)]
#[serde(transparent)]
pub struct HolderId(String);

impl HolderId {
    /// Validates and constructs a [`HolderId`].
    pub fn new(id: impl Into<String>) -> Result<Self, HolderIdError> {
        let id = id.into();
        if id.is_empty() {
            return Err(HolderIdError::Empty);
        }
        if id.len() > MAX_HOLDER_ID_LEN {
            return Err(HolderIdError::TooLong { len: id.len() });
        }
        if let Some(ch) = id
            .chars()
            .find(|ch| !(ch.is_ascii_alphanumeric() || *ch == '-' || *ch == '_'))
        {
            return Err(HolderIdError::InvalidCharacter { ch });
        }
        Ok(Self(id))
    }

    /// The id's string form.
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for HolderId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl AsRef<str> for HolderId {
    fn as_ref(&self) -> &str {
        &self.0
    }
}

impl<'de> Deserialize<'de> for HolderId {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let raw = String::deserialize(deserializer)?;
        Self::new(raw).map_err(serde::de::Error::custom)
    }
}

/// Where one holder keeps its Unix socket and durable spool.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct HolderPaths {
    /// Unix domain socket path (`<runtime>/h/<holder-id>.sock`).
    pub socket: PathBuf,
    /// Durable spool path (`<state>/holders/<holder-id>.spool`).
    pub spool: PathBuf,
}

impl HolderPaths {
    /// Explicit socket and spool paths.
    pub fn new(socket: impl Into<PathBuf>, spool: impl Into<PathBuf>) -> Self {
        Self {
            socket: socket.into(),
            spool: spool.into(),
        }
    }

    /// Builds holder paths from Steady's runtime and state directories and a [`HolderId`].
    pub fn from_dirs(runtime_dir: &Path, state_dir: &Path, id: &HolderId) -> Self {
        Self {
            socket: runtime_dir.join(SOCKETS_SUBDIR).join(format!("{id}.sock")),
            spool: state_dir.join(SPOOLS_SUBDIR).join(format!("{id}.spool")),
        }
    }

    /// Resolves holder paths from this process's environment, real uid and working directory.
    pub fn from_env(id: &HolderId) -> io::Result<Self> {
        let cwd = std::env::current_dir()?;
        Self::resolve(|name| std::env::var_os(name), current_uid(), &cwd, id)
    }

    /// Resolves holder paths from `var`, `uid` and `cwd`.
    ///
    /// Empty environment variables count as unset. Relative paths are resolved against `cwd`,
    /// so the resulting paths stay valid after a detached holder changes directory to `/`.
    pub fn resolve(
        var: impl Fn(&str) -> Option<OsString>,
        uid: u32,
        cwd: &Path,
        id: &HolderId,
    ) -> io::Result<Self> {
        let var = |name: &str| {
            var(name)
                .filter(|value| !value.is_empty())
                .map(|value| cwd.join(value))
        };
        if let Some(root) = var("STEAD_HOME") {
            return Ok(Self::from_dirs(&root, &root.join("state"), id));
        }
        let runtime = match var("XDG_RUNTIME_DIR") {
            Some(dir) => dir.join("stead"),
            None => var("TMPDIR")
                .unwrap_or_else(|| PathBuf::from("/tmp"))
                .join(format!("stead-{uid}")),
        };
        let state = var("XDG_STATE_HOME")
            .or_else(|| var("HOME").map(|home| home.join(".local/state")))
            .map(|dir| dir.join("stead"))
            .ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::NotFound,
                    "neither XDG_STATE_HOME nor HOME is set",
                )
            })?;
        Ok(Self::from_dirs(&runtime, &state, id))
    }

    /// Resolves any relative socket or spool path against `cwd`.
    pub fn absolutize(&self, cwd: &Path) -> Self {
        Self {
            socket: if self.socket.is_relative() {
                cwd.join(&self.socket)
            } else {
                self.socket.clone()
            },
            spool: if self.spool.is_relative() {
                cwd.join(&self.spool)
            } else {
                self.spool.clone()
            },
        }
    }

    /// Creates the parent directories for the socket and spool with mode 0700 and verifies
    /// that the runtime and socket directories are real directories owned by the effective user.
    pub fn prepare(&self) -> io::Result<()> {
        let uid = effective_uid();
        if let Some(socket_dir) = self.socket.parent()
            && !socket_dir.as_os_str().is_empty()
        {
            // When the socket sits in `<runtime>/h/`, verify `<runtime>` itself before
            // creating `h/` so another user cannot pre-create `<runtime>` under `/tmp`.
            if socket_dir.file_name() == Some(std::ffi::OsStr::new(SOCKETS_SUBDIR))
                && let Some(runtime_dir) = socket_dir.parent()
                && !runtime_dir.as_os_str().is_empty()
            {
                create_private_dir(runtime_dir)?;
                check_private_dir(runtime_dir, uid)?;
            }
            create_private_dir(socket_dir)?;
            check_private_dir(socket_dir, uid)?;
        }
        if let Some(spool_dir) = self.spool.parent()
            && !spool_dir.as_os_str().is_empty()
        {
            create_private_dir(spool_dir)?;
            check_private_dir(spool_dir, uid)?;
        }
        Ok(())
    }
}

fn create_private_dir(dir: &Path) -> io::Result<()> {
    DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(dir)
        .map_err(|error| with_path(error, "create", dir))
}

fn check_private_dir(dir: &Path, uid: u32) -> io::Result<()> {
    let metadata = fs::symlink_metadata(dir).map_err(|error| with_path(error, "inspect", dir))?;
    if !metadata.file_type().is_dir() {
        return Err(io::Error::other(format!(
            "{} is not a directory",
            dir.display()
        )));
    }
    if metadata.uid() != uid {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!(
                "{} belongs to uid {}, not to this user (uid {uid})",
                dir.display(),
                metadata.uid()
            ),
        ));
    }
    if metadata.mode() & 0o777 != 0o700 {
        fs::set_permissions(dir, fs::Permissions::from_mode(0o700))
            .map_err(|error| with_path(error, "set the mode of", dir))?;
    }
    Ok(())
}

fn with_path(error: io::Error, action: &str, path: &Path) -> io::Error {
    io::Error::new(
        error.kind(),
        format!("cannot {action} {}: {error}", path.display()),
    )
}

/// This process's real user id.
pub(crate) fn current_uid() -> u32 {
    // SAFETY: getuid(2) always succeeds and touches no memory.
    unsafe { libc::getuid() }
}

/// This process's effective user id.
pub(crate) fn effective_uid() -> u32 {
    // SAFETY: geteuid(2) always succeeds and touches no memory.
    unsafe { libc::geteuid() }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    fn resolve(vars: &[(&str, &str)], uid: u32, id: &str) -> io::Result<HolderPaths> {
        let vars: HashMap<String, OsString> = vars
            .iter()
            .map(|(k, v)| ((*k).to_owned(), OsString::from(v)))
            .collect();
        let id = HolderId::new(id).unwrap();
        HolderPaths::resolve(|name| vars.get(name).cloned(), uid, Path::new("/work"), &id)
    }

    #[test]
    fn holder_id_validation() {
        assert!(HolderId::new("h-01_ABC").is_ok());
        assert_eq!(HolderId::new(""), Err(HolderIdError::Empty));
        assert_eq!(
            HolderId::new("a".repeat(MAX_HOLDER_ID_LEN + 1)),
            Err(HolderIdError::TooLong {
                len: MAX_HOLDER_ID_LEN + 1
            })
        );
        assert_eq!(
            HolderId::new("../escape"),
            Err(HolderIdError::InvalidCharacter { ch: '.' })
        );
        assert_eq!(
            HolderId::new("a/b"),
            Err(HolderIdError::InvalidCharacter { ch: '/' })
        );
        let parsed: Result<HolderId, _> = serde_json::from_str("\"../bad\"");
        assert!(parsed.is_err());
    }

    #[test]
    fn resolves_xdg_socket_and_spool_paths() {
        let paths = resolve(
            &[
                ("XDG_RUNTIME_DIR", "/run/user/1000"),
                ("XDG_STATE_HOME", "/state"),
                ("HOME", "/home/me"),
            ],
            1000,
            "h-1",
        )
        .unwrap();
        assert_eq!(
            paths.socket,
            PathBuf::from("/run/user/1000/stead/h/h-1.sock")
        );
        assert_eq!(paths.spool, PathBuf::from("/state/stead/holders/h-1.spool"));
    }

    #[test]
    fn resolves_fallbacks_without_xdg() {
        let paths = resolve(&[("HOME", "/home/me"), ("TMPDIR", "/var/tmp")], 501, "h2").unwrap();
        assert_eq!(paths.socket, PathBuf::from("/var/tmp/stead-501/h/h2.sock"));
        assert_eq!(
            paths.spool,
            PathBuf::from("/home/me/.local/state/stead/holders/h2.spool")
        );
    }

    #[test]
    fn stead_home_isolates_holder_paths() {
        let paths = resolve(
            &[
                ("STEAD_HOME", "/isolated"),
                ("XDG_RUNTIME_DIR", "/run/user/1000"),
                ("XDG_STATE_HOME", "/state"),
            ],
            1000,
            "h3",
        )
        .unwrap();
        assert_eq!(paths.socket, PathBuf::from("/isolated/h/h3.sock"));
        assert_eq!(
            paths.spool,
            PathBuf::from("/isolated/state/holders/h3.spool")
        );
    }

    #[test]
    fn relative_env_paths_resolve_against_cwd() {
        let paths = resolve(
            &[("XDG_RUNTIME_DIR", "run"), ("XDG_STATE_HOME", "st")],
            1000,
            "h4",
        )
        .unwrap();
        assert_eq!(paths.socket, PathBuf::from("/work/run/stead/h/h4.sock"));
        assert_eq!(
            paths.spool,
            PathBuf::from("/work/st/stead/holders/h4.spool")
        );
    }

    #[test]
    fn prepare_refuses_symlink_runtime_dir() {
        let root = std::env::temp_dir().join(format!("sh-paths-sym-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(root.join("real")).unwrap();
        std::os::unix::fs::symlink(root.join("real"), root.join("rt")).unwrap();
        let id = HolderId::new("h5").unwrap();
        let paths = HolderPaths::from_dirs(&root.join("rt"), &root.join("st"), &id);
        let err = paths.prepare().unwrap_err();
        assert!(err.to_string().contains("not a directory"), "{err}");
        let _ = fs::remove_dir_all(&root);
    }
}
