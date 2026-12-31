//! Where Steady keeps its files.
//!
//! Steady follows the XDG base directories on Linux and macOS alike:
//!
//! - the **runtime directory**, `$XDG_RUNTIME_DIR/stead/`, or `${TMPDIR:-/tmp}/stead-<uid>/`
//!   without one, holds `steady.sock`, the single-instance lock and the holder sockets;
//! - the **data directory**, `$XDG_DATA_HOME/stead/`, holds `steady.db`, the secret store,
//!   the Attachments and the Worktrees;
//! - the **state directory**, `$XDG_STATE_HOME/stead/`, holds the logs, the holder spools, the
//!   note of the database's progress and what Workflows are type-checked with;
//! - the **config directory**, `$XDG_CONFIG_HOME/stead/`, holds `steady.toml` and the workflows
//!   folder.
//!
//! `STEAD_HOME` puts all four under one root, for a fully isolated Steady: the runtime
//! directory is the root itself (where `stead-client` looks for `steady.sock`), and the
//! others are its `data`, `state` and `config` subdirectories.

use std::ffi::OsString;
use std::fs::{self, DirBuilder};
use std::io;
use std::os::unix::fs::{DirBuilderExt, MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};

/// The Unix socket's file name, in the runtime directory.
const SOCKET_NAME: &str = "steady.sock";
/// The macOS Notifier helper's Unix socket file name, in the runtime directory.
const NOTIFIER_SOCKET_NAME: &str = "notifier.sock";
/// The single-instance lock's file name, in the runtime directory.
const LOCK_NAME: &str = "steady.lock";
/// The database's file name, in the data directory.
const DATABASE_NAME: &str = "steady.db";
/// The file name of the note of the database's progress, in the state directory.
const PROGRESS_NOTE_NAME: &str = "steady.db.progress";
/// The settings' file name, in the config directory.
const SETTINGS_NAME: &str = "steady.toml";
/// The secret store's file name, in the data directory.
const SECRETS_NAME: &str = "secrets.json";
/// Steady's log file name, in the state directory.
const LOG_NAME: &str = "steady.log";
/// Directory under data that Worktrees go in by default.
const WORKTREES_DIR: &str = "worktrees";
/// The workflows folder's name, in the config directory.
const WORKFLOWS_DIR: &str = "workflows";
/// Directory under state holding what Workflows are type-checked with.
const WORKFLOW_CHECK_DIR: &str = "workflow-check";
/// Directory under runtime holding mode-`0600` `{file}` input files for running Terminals.
const TERMINAL_INPUTS_DIR: &str = "terminal-inputs";

/// The environment variables that place Steady's directories.
pub const VARIABLES: [&str; 7] = [
    "STEAD_HOME",
    "XDG_RUNTIME_DIR",
    "XDG_DATA_HOME",
    "XDG_STATE_HOME",
    "XDG_CONFIG_HOME",
    "TMPDIR",
    "HOME",
];

/// Each of [`VARIABLES`] that this process has set to a relative path, made absolute
/// against the working directory, so a child that starts elsewhere resolves the same
/// [`Paths`].
pub fn absolute_relative_variables() -> io::Result<Vec<(&'static str, PathBuf)>> {
    let cwd = std::env::current_dir()?;
    Ok(VARIABLES
        .into_iter()
        .filter_map(|name| {
            let value = PathBuf::from(std::env::var_os(name)?);
            (!value.as_os_str().is_empty() && value.is_relative()).then(|| (name, cwd.join(value)))
        })
        .collect())
}

/// Every directory Steady uses.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Paths {
    /// Holds `steady.sock`, the single-instance lock and the holder sockets. Mode 0700.
    pub runtime: PathBuf,
    /// Holds `steady.db`, the secret store, the Attachments and the Worktrees.
    pub data: PathBuf,
    /// Holds the logs, the holder spools, the note of the database's progress and what Workflows
    /// are type-checked with.
    pub state: PathBuf,
    /// Holds `steady.toml` and the workflows folder.
    pub config: PathBuf,
}

impl Paths {
    /// The paths for this process's environment, user and working directory.
    pub fn from_env() -> io::Result<Self> {
        let cwd = std::env::current_dir()?;
        Self::resolve(|name| std::env::var_os(name), current_uid(), &cwd)
    }

    /// The paths for the environment `var` reads, the user `uid` and the working directory
    /// `cwd`. A variable that is set but empty counts as unset. A relative value is taken
    /// relative to `cwd`, so every path is absolute and still means the same directory
    /// after `steady start`'s detached Steady changes directory to `/`. It fails only when
    /// neither an XDG variable nor `HOME` says where a directory goes.
    pub fn resolve(
        var: impl Fn(&str) -> Option<OsString>,
        uid: u32,
        cwd: &Path,
    ) -> io::Result<Self> {
        let var = |name: &str| {
            var(name)
                .filter(|value| !value.is_empty())
                .map(|value| cwd.join(value))
        };
        if let Some(root) = var("STEAD_HOME") {
            return Ok(Self {
                data: root.join("data"),
                state: root.join("state"),
                config: root.join("config"),
                runtime: root,
            });
        }
        let runtime = match var("XDG_RUNTIME_DIR") {
            Some(dir) => dir.join("stead"),
            None => var("TMPDIR")
                .unwrap_or_else(|| PathBuf::from("/tmp"))
                .join(format!("stead-{uid}")),
        };
        let home = var("HOME");
        let base = |xdg: &str, under_home: &str| -> io::Result<PathBuf> {
            var(xdg)
                .or_else(|| home.as_ref().map(|home| home.join(under_home)))
                .map(|dir| dir.join("stead"))
                .ok_or_else(|| {
                    io::Error::new(
                        io::ErrorKind::NotFound,
                        format!("neither {xdg} nor HOME is set"),
                    )
                })
        };
        Ok(Self {
            runtime,
            data: base("XDG_DATA_HOME", ".local/share")?,
            state: base("XDG_STATE_HOME", ".local/state")?,
            config: base("XDG_CONFIG_HOME", ".config")?,
        })
    }

    /// The local Steady's Unix socket.
    pub fn socket(&self) -> PathBuf {
        self.runtime.join(SOCKET_NAME)
    }

    /// The local Unix socket that macOS's `Stead Notifier.app` connects to.
    pub fn notifier_socket(&self) -> PathBuf {
        self.runtime.join(NOTIFIER_SOCKET_NAME)
    }

    /// The single-instance lock.
    pub fn lock(&self) -> PathBuf {
        self.runtime.join(LOCK_NAME)
    }

    /// Steady's database. Its backups sit beside it as `steady.db.bak-<version>`.
    pub fn database(&self) -> PathBuf {
        self.data.join(DATABASE_NAME)
    }

    /// Where Steady notes how far its database has got. It is kept out of the data directory,
    /// so that putting back an old copy of that directory leaves the note as it was.
    pub fn progress_note(&self) -> PathBuf {
        self.state.join(PROGRESS_NOTE_NAME)
    }

    /// Steady's settings. There may be no such file, or directory.
    pub fn settings(&self) -> PathBuf {
        self.config.join(SETTINGS_NAME)
    }

    /// Steady's secret store. There may be no such file.
    pub fn secrets(&self) -> PathBuf {
        self.data.join(SECRETS_NAME)
    }

    /// Steady's log file. Rotated copies sit beside it as `steady.log.1`, `steady.log.2`, …
    pub fn log(&self) -> PathBuf {
        self.state.join(LOG_NAME)
    }

    /// Where Worktrees go, unless `worktree.dir` says otherwise.
    pub fn worktrees(&self) -> PathBuf {
        self.data.join(WORKTREES_DIR)
    }

    /// The folder that the user's Workflows are in. There may be no such folder, and Steady doesn't
    /// make it.
    pub fn workflows(&self) -> PathBuf {
        self.config.join(WORKFLOWS_DIR)
    }

    /// Where Steady keeps what it type-checks Workflows with, apart from the Workflows themselves.
    pub fn workflow_check(&self) -> PathBuf {
        self.state.join(WORKFLOW_CHECK_DIR)
    }

    /// Directory inside Steady's runtime directory for mode-`0600` `{file}` input files passed to
    /// `terminal_open`.
    pub fn terminal_inputs(&self) -> PathBuf {
        self.runtime.join(TERMINAL_INPUTS_DIR)
    }

    /// Creates the runtime, data and state directories that don't exist yet, each with
    /// mode 0700. The runtime directory must then be a real directory owned by this user,
    /// not a symlink, because under a shared `/tmp` another user could have made it first;
    /// its mode is reset to 0700. The config directory is made only when a client changes the
    /// settings.
    pub fn prepare(&self) -> io::Result<()> {
        ensure_private_dir(&self.runtime)?;
        create_private_dir(&self.data)?;
        create_private_dir(&self.state)?;
        Ok(())
    }
}

/// `steady_binary`, and the file it leads to when it is a link: what is installed with a `steady`
/// is beside either.
pub(crate) fn binary_paths(steady_binary: &Path) -> Vec<PathBuf> {
    let mut paths = vec![steady_binary.to_path_buf()];
    if let Ok(canonical) = fs::canonicalize(steady_binary)
        && canonical != steady_binary
    {
        paths.push(canonical);
    }
    paths
}

/// Where the `libexec/stead/` that ships with the `steady` in `bin_dir` can be: under the prefix
/// of a `<prefix>/bin/steady`, or beside a `steady` in an unpacked archive or Cargo's target
/// directory.
pub(crate) fn libexec_dirs(bin_dir: &Path) -> impl Iterator<Item = PathBuf> {
    [bin_dir.parent(), Some(bin_dir)]
        .into_iter()
        .flatten()
        .map(|dir| dir.join("libexec").join("stead"))
}

/// Creates `dir` if needed, verifies it is a real directory (not a symlink) owned by this user,
/// and tightens its mode to `0700`.
pub(crate) fn ensure_private_dir(dir: &Path) -> io::Result<()> {
    create_private_dir(dir)?;
    check_private_dir(dir, effective_uid())
}

fn create_private_dir(dir: &Path) -> io::Result<()> {
    DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(dir)
        .map_err(|error| with_path(error, "create", dir))
}

/// Fails unless `dir` is a directory, not a symlink, owned by `uid`, and then makes it
/// mode 0700.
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

/// This process's real user id, which names the `stead-<uid>` runtime directory, as
/// `stead-client` does.
pub fn current_uid() -> u32 {
    // SAFETY: getuid(2) always succeeds and touches no memory.
    unsafe { libc::getuid() }
}

/// This process's effective user id, which owns what Steady creates and is what the
/// listener compares a peer's effective uid with.
pub fn effective_uid() -> u32 {
    // SAFETY: geteuid(2) always succeeds and touches no memory.
    unsafe { libc::geteuid() }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    fn resolve(vars: &[(&str, &str)], uid: u32) -> io::Result<Paths> {
        let vars: HashMap<String, OsString> = vars
            .iter()
            .map(|(name, value)| ((*name).to_owned(), OsString::from(value)))
            .collect();
        Paths::resolve(|name| vars.get(name).cloned(), uid, Path::new("/work"))
    }

    fn paths(runtime: &str, data: &str, state: &str, config: &str) -> Paths {
        Paths {
            runtime: runtime.into(),
            data: data.into(),
            state: state.into(),
            config: config.into(),
        }
    }

    #[test]
    fn it_follows_the_xdg_variables() {
        assert_eq!(
            resolve(
                &[
                    ("HOME", "/home/me"),
                    ("XDG_RUNTIME_DIR", "/run/user/1000"),
                    ("XDG_DATA_HOME", "/d"),
                    ("XDG_STATE_HOME", "/s"),
                    ("XDG_CONFIG_HOME", "/c"),
                    ("TMPDIR", "/var/tmp"),
                ],
                1000
            )
            .unwrap(),
            paths("/run/user/1000/stead", "/d/stead", "/s/stead", "/c/stead")
        );
    }

    #[test]
    fn without_xdg_variables_it_uses_home_and_a_per_user_dir_under_tmpdir() {
        assert_eq!(
            resolve(
                &[("HOME", "/Users/me"), ("TMPDIR", "/var/folders/xy/T/")],
                501
            )
            .unwrap(),
            paths(
                "/var/folders/xy/T/stead-501",
                "/Users/me/.local/share/stead",
                "/Users/me/.local/state/stead",
                "/Users/me/.config/stead"
            )
        );
    }

    #[test]
    fn without_tmpdir_the_runtime_dir_is_under_tmp() {
        assert_eq!(
            resolve(&[("HOME", "/home/me")], 1000).unwrap().runtime,
            PathBuf::from("/tmp/stead-1000")
        );
    }

    #[test]
    fn stead_home_isolates_every_directory() {
        assert_eq!(
            resolve(
                &[
                    ("STEAD_HOME", "/home/me/.stead-dev"),
                    ("HOME", "/home/me"),
                    ("XDG_RUNTIME_DIR", "/run/user/1000"),
                    ("XDG_DATA_HOME", "/d"),
                    ("XDG_STATE_HOME", "/s"),
                    ("XDG_CONFIG_HOME", "/c"),
                ],
                1000
            )
            .unwrap(),
            paths(
                "/home/me/.stead-dev",
                "/home/me/.stead-dev/data",
                "/home/me/.stead-dev/state",
                "/home/me/.stead-dev/config"
            )
        );
    }

    #[test]
    fn an_empty_variable_counts_as_unset() {
        assert_eq!(
            resolve(
                &[
                    ("STEAD_HOME", ""),
                    ("XDG_RUNTIME_DIR", ""),
                    ("XDG_DATA_HOME", ""),
                    ("TMPDIR", ""),
                    ("HOME", "/home/me"),
                ],
                7
            )
            .unwrap(),
            paths(
                "/tmp/stead-7",
                "/home/me/.local/share/stead",
                "/home/me/.local/state/stead",
                "/home/me/.config/stead"
            )
        );
    }

    #[test]
    fn relative_values_are_taken_from_the_working_directory() {
        assert_eq!(
            resolve(&[("STEAD_HOME", ".stead-dev")], 1000).unwrap(),
            paths(
                "/work/.stead-dev",
                "/work/.stead-dev/data",
                "/work/.stead-dev/state",
                "/work/.stead-dev/config"
            )
        );
        assert_eq!(
            resolve(
                &[
                    ("HOME", "me"),
                    ("TMPDIR", "tmp"),
                    ("XDG_DATA_HOME", "d"),
                    ("XDG_STATE_HOME", "s"),
                ],
                7
            )
            .unwrap(),
            paths(
                "/work/tmp/stead-7",
                "/work/d/stead",
                "/work/s/stead",
                "/work/me/.config/stead"
            )
        );
        assert_eq!(
            resolve(&[("HOME", "/h"), ("XDG_RUNTIME_DIR", "run")], 7)
                .unwrap()
                .runtime,
            PathBuf::from("/work/run/stead")
        );
    }

    #[test]
    fn without_home_or_xdg_variables_it_fails() {
        assert!(resolve(&[], 1000).is_err());
    }

    #[test]
    fn the_files_sit_in_their_directories() {
        let paths = paths("/r", "/d", "/s", "/c");
        assert_eq!(paths.socket(), PathBuf::from("/r/steady.sock"));
        assert_eq!(paths.notifier_socket(), PathBuf::from("/r/notifier.sock"));
        assert_eq!(paths.lock(), PathBuf::from("/r/steady.lock"));
        assert_eq!(paths.database(), PathBuf::from("/d/steady.db"));
        assert_eq!(
            paths.progress_note(),
            PathBuf::from("/s/steady.db.progress")
        );
        assert_eq!(paths.settings(), PathBuf::from("/c/steady.toml"));
        assert_eq!(paths.secrets(), PathBuf::from("/d/secrets.json"));
        assert_eq!(paths.log(), PathBuf::from("/s/steady.log"));
        assert_eq!(paths.terminal_inputs(), PathBuf::from("/r/terminal-inputs"));
        assert_eq!(paths.workflows(), PathBuf::from("/c/workflows"));
        assert_eq!(paths.workflow_check(), PathBuf::from("/s/workflow-check"));
    }

    fn scratch(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("steady-paths-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn prepare_makes_private_directories() {
        let root = scratch("prepare");
        let paths = Paths {
            runtime: root.join("run/stead"),
            data: root.join("data/stead"),
            state: root.join("state/stead"),
            config: root.join("config/stead"),
        };
        paths.prepare().unwrap();
        for dir in [&paths.runtime, &paths.data, &paths.state] {
            assert_eq!(fs::metadata(dir).unwrap().mode() & 0o777, 0o700, "{dir:?}");
        }
        assert!(!paths.config.exists());
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn prepare_tightens_an_existing_runtime_dir() {
        let root = scratch("tighten");
        fs::set_permissions(&root, fs::Permissions::from_mode(0o755)).unwrap();
        let paths = Paths {
            runtime: root.clone(),
            data: root.join("data"),
            state: root.join("state"),
            config: root.join("config"),
        };
        paths.prepare().unwrap();
        assert_eq!(fs::metadata(&root).unwrap().mode() & 0o777, 0o700);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn a_runtime_dir_that_is_a_symlink_is_refused() {
        let root = scratch("symlink");
        fs::create_dir(root.join("real")).unwrap();
        std::os::unix::fs::symlink(root.join("real"), root.join("link")).unwrap();
        let error = check_private_dir(&root.join("link"), effective_uid()).unwrap_err();
        assert!(error.to_string().contains("not a directory"), "{error}");
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn a_runtime_dir_owned_by_another_user_is_refused() {
        let root = scratch("owner");
        let error = check_private_dir(&root, effective_uid().wrapping_add(1)).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::PermissionDenied);
        fs::remove_dir_all(root).unwrap();
    }
}
