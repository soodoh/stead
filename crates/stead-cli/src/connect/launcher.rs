//! Finding and starting the local `steady` binary via `steady start`.

use std::ffi::OsStr;
use std::fs;
use std::io;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

/// Exit code `steady` uses when another Steady already holds the single-instance lock
/// (`EX_TEMPFAIL`), treated by auto-start as success alongside exit code 0.
pub const ALREADY_RUNNING_EXIT_CODE: i32 = 75;

/// Name of the Steady daemon binary.
const STEADY_BIN_NAME: &str = "steady";

/// Resolves the `steady` binary to execute for auto-start.
///
/// Looks beside `current_exe` first, then searches `path_env` in order, and finally
/// falls back to `"steady"` so process spawning reports the missing binary clearly.
pub fn resolve_steady_binary(current_exe: Option<&Path>, path_env: Option<&OsStr>) -> PathBuf {
    let bin_name = steady_filename();
    if let Some(dir) = current_exe.and_then(Path::parent) {
        let sibling = dir.join(&bin_name);
        if is_executable_file(&sibling) {
            return sibling;
        }
    }
    if let Some(path_env) = path_env {
        for dir in std::env::split_paths(path_env) {
            if dir.as_os_str().is_empty() {
                continue;
            }
            let candidate = dir.join(&bin_name);
            if is_executable_file(&candidate) {
                return candidate;
            }
        }
    }
    PathBuf::from(bin_name)
}

/// The `steady` beside the running `stead`, if there is one. It looks beside the path that
/// `stead` was run by first, so that a link which an upgrade repoints is named as it is, and then
/// beside the binary itself.
pub fn steady_beside_stead() -> Option<PathBuf> {
    let current_exe = std::env::current_exe().ok()?;
    let argv0 = std::env::args_os().next();
    let path_env = std::env::var_os("PATH");
    let invoked = argv0.and_then(|argv0| invoked_path(&argv0, path_env.as_deref(), &current_exe));
    invoked
        .iter()
        .chain([&current_exe])
        .filter_map(|stead| Some(stead.parent()?.join(steady_filename())))
        .find(|steady| is_executable_file(steady))
}

/// The absolute path, with its links left in place, by which `argv0` ran `current_exe`.
fn invoked_path(argv0: &OsStr, path_env: Option<&OsStr>, current_exe: &Path) -> Option<PathBuf> {
    let file = |path: &Path| {
        let metadata = fs::metadata(path).ok()?;
        Some((metadata.dev(), metadata.ino()))
    };
    let current = file(current_exe)?;
    let candidates: Vec<PathBuf> = if Path::new(argv0).components().count() > 1 {
        vec![PathBuf::from(argv0)]
    } else {
        let directories = path_env.map(std::env::split_paths).into_iter().flatten();
        directories.map(|directory| directory.join(argv0)).collect()
    };
    let invoked = candidates
        .into_iter()
        .find(|candidate| file(candidate) == Some(current))?;
    std::path::absolute(invoked).ok()
}

fn steady_filename() -> String {
    format!("{STEADY_BIN_NAME}{}", std::env::consts::EXE_SUFFIX)
}

fn is_executable_file(path: &Path) -> bool {
    let Ok(metadata) = fs::metadata(path) else {
        return false;
    };
    if !metadata.is_file() {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        metadata.permissions().mode() & 0o111 != 0
    }
    #[cfg(not(unix))]
    {
        true
    }
}

/// Result of executing `steady start`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StartOutput {
    /// Path to the `steady` binary that was executed.
    pub path: PathBuf,
    /// Exit code returned by `steady start`, or `None` if terminated by a signal.
    pub status_code: Option<i32>,
    /// Captured standard error from `steady start`.
    pub stderr: String,
}

impl StartOutput {
    /// Returns `true` when `steady start` succeeded or reported that Steady is already
    /// running (exit code 0 or [`ALREADY_RUNNING_EXIT_CODE`]).
    pub const fn is_success(&self) -> bool {
        matches!(self.status_code, Some(0) | Some(ALREADY_RUNNING_EXIT_CODE))
    }
}

/// Failure spawning the `steady` binary before it could exit.
#[derive(Debug)]
pub struct StartSpawnError {
    /// Path to the `steady` binary that was tried.
    pub path: PathBuf,
    /// Underlying OS error.
    pub source: io::Error,
}

/// Starts the local Steady daemon when auto-start triggers.
pub trait SteadyLauncher: Send + 'static {
    /// Runs `steady start` and returns its exit outcome.
    fn start_steady(&mut self) -> Result<StartOutput, StartSpawnError>;
}

/// Launches the real `steady` binary via `steady start`.
#[derive(Clone, Debug, Default)]
pub struct ProcessSteadyLauncher {
    explicit_path: Option<PathBuf>,
}

impl ProcessSteadyLauncher {
    /// A launcher that resolves `steady` beside `std::env::current_exe()`, else `PATH`.
    pub fn new() -> Self {
        Self::default()
    }

    /// A launcher that always executes `path` instead of resolving beside `current_exe`.
    pub fn with_binary(path: PathBuf) -> Self {
        Self {
            explicit_path: Some(path),
        }
    }

    /// Resolves the `steady` binary path that [`start_steady`](Self::start_steady) will run.
    pub fn resolved_path(&self) -> PathBuf {
        if let Some(path) = &self.explicit_path {
            return path.clone();
        }
        let current_exe = std::env::current_exe().ok();
        let path_env = std::env::var_os("PATH");
        resolve_steady_binary(current_exe.as_deref(), path_env.as_deref())
    }
}

impl SteadyLauncher for ProcessSteadyLauncher {
    fn start_steady(&mut self) -> Result<StartOutput, StartSpawnError> {
        let path = self.resolved_path();
        let output = Command::new(&path)
            .arg("start")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .output()
            .map_err(|source| StartSpawnError {
                path: path.clone(),
                source,
            })?;
        Ok(StartOutput {
            path,
            status_code: output.status.code(),
            stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;
    use std::sync::atomic::{AtomicUsize, Ordering};

    fn scratch_dir(name: &str) -> PathBuf {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let dir = std::env::temp_dir().join(format!(
            "sc-launcher-{name}-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn write_file(path: &Path, executable: bool) {
        fs::write(path, "#!/bin/sh\nexit 0\n").unwrap();
        let mode = if executable { 0o755 } else { 0o644 };
        fs::set_permissions(path, fs::Permissions::from_mode(mode)).unwrap();
    }

    #[test]
    fn resolve_steady_prefers_executable_sibling_over_path() {
        let root = scratch_dir("sibling");
        let exe_dir = root.join("bin");
        let path_dir = root.join("path");
        fs::create_dir_all(&exe_dir).unwrap();
        fs::create_dir_all(&path_dir).unwrap();

        let sibling = exe_dir.join("steady");
        let on_path = path_dir.join("steady");
        write_file(&sibling, true);
        write_file(&on_path, true);

        let exe = exe_dir.join("stead");
        let resolved = resolve_steady_binary(Some(&exe), Some(path_dir.as_os_str()));
        assert_eq!(resolved, sibling);

        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn resolve_steady_falls_back_to_path_when_sibling_missing_or_not_executable() {
        let root = scratch_dir("path-fallback");
        let exe_dir = root.join("bin");
        let path_first = root.join("p1");
        let path_second = root.join("p2");
        fs::create_dir_all(&exe_dir).unwrap();
        fs::create_dir_all(&path_first).unwrap();
        fs::create_dir_all(&path_second).unwrap();

        // Non-executable sibling should be ignored.
        write_file(&exe_dir.join("steady"), false);
        let on_second = path_second.join("steady");
        write_file(&on_second, true);

        let joined = std::env::join_paths([&path_first, &path_second]).unwrap();
        let exe = exe_dir.join("stead");
        let resolved = resolve_steady_binary(Some(&exe), Some(joined.as_os_str()));
        assert_eq!(resolved, on_second);

        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn resolve_steady_falls_back_to_bare_name_when_not_found() {
        let root = scratch_dir("not-found");
        let resolved = resolve_steady_binary(Some(&root.join("stead")), Some(root.as_os_str()));
        assert_eq!(resolved, PathBuf::from("steady"));
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn start_output_accepts_zero_and_already_running_exit_codes() {
        let outcome = |code| StartOutput {
            path: PathBuf::from("/bin/steady"),
            status_code: code,
            stderr: String::new(),
        };
        assert!(outcome(Some(0)).is_success());
        assert!(outcome(Some(ALREADY_RUNNING_EXIT_CODE)).is_success());
        assert!(!outcome(Some(1)).is_success());
        assert!(!outcome(Some(2)).is_success());
        assert!(!outcome(None).is_success());
    }
}
