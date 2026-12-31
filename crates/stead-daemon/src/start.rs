//! `steady start`: starts a detached `steady serve` and returns once its socket accepts.
//!
//! Placement by platform:
//! - Linux with a systemd user manager (`$XDG_RUNTIME_DIR/systemd/private` and `systemd-run`):
//!   starts a transient systemd user service (`systemd-run --user`) with `OOMPolicy=continue`,
//!   `KillMode=process`, and the caller's environment passed via `--setenv`.
//! - macOS: moves the process into the per-user Mach bootstrap namespace before detaching so
//!   Steady and its holders outlive GUI/SSH login sessions while inheriting the caller's
//!   environment.
//! - Elsewhere (containers, headless machines without a user manager, or fallback on failure):
//!   forks twice around `setsid`, so Steady has no controlling terminal and its parent is init.

use std::collections::BTreeMap;
#[cfg(target_os = "linux")]
use std::env;
use std::ffi::OsString;
use std::io;
use std::os::unix::net::UnixStream;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
#[cfg(target_os = "macos")]
use std::sync::{Mutex, PoisonError};
use std::thread;
use std::time::{Duration, Instant};
#[cfg(target_os = "linux")]
use std::time::{SystemTime, UNIX_EPOCH};

#[cfg(target_os = "linux")]
use stead_protocol::Timestamp;

#[cfg(target_os = "linux")]
use crate::diagnostics::systemd::has_user_manager;
use crate::paths::{self, Paths};
#[cfg(target_os = "linux")]
use crate::profile::find_on_path;
#[cfg(target_os = "linux")]
use crate::random;

/// How long `steady start` waits for the new Steady's socket to accept.
pub const START_TIMEOUT: Duration = Duration::from_secs(10);
/// How often it tries the socket while waiting.
const POLL_INTERVAL: Duration = Duration::from_millis(20);

/// Environment variables owned by a parent systemd unit or an in-place upgrade that must not be
/// forwarded to a newly launched transient systemd unit.
const TRANSIENT_ENV_SKIP: &[&str] = &[
    "STEAD_INHERITED_FDS",
    "NOTIFY_SOCKET",
    "INVOCATION_ID",
    "JOURNAL_STREAM",
    "LISTEN_PID",
    "LISTEN_FDS",
    "LISTEN_FDNAMES",
    "MANAGERPID",
    "SYSTEMD_EXEC_PID",
];

/// What `steady start` found.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Started {
    /// A Steady was already accepting on the socket.
    AlreadyRunning,
    /// It started one, which now accepts.
    Started,
}

/// Starts `steady serve` from the binary at `steady`, detached, unless a Steady already
/// accepts on `paths`' socket, and waits for the socket to accept. Another Steady that
/// starts at the same time counts as success: the loser of the lock exits, and the
/// winner's socket accepts.
///
/// On macOS, per-user Mach bootstrap placement temporarily switches the process's
/// `TASK_BOOTSTRAP_PORT` around spawning (serialized across concurrent in-process callers
/// and restored before returning).
pub fn start(paths: &Paths, steady: &Path) -> io::Result<Started> {
    let socket = paths.socket();
    if accepts(&socket) {
        return Ok(Started::AlreadyRunning);
    }
    // Made here too, so a directory problem is reported to the caller rather than only
    // to a detached process with no terminal.
    paths.prepare()?;
    let rel_overrides = paths::absolute_relative_variables()?;
    spawn_placed(steady, &rel_overrides)?;
    let deadline = Instant::now() + START_TIMEOUT;
    while Instant::now() < deadline {
        if accepts(&socket) {
            return Ok(Started::Started);
        }
        thread::sleep(POLL_INTERVAL);
    }
    Err(io::Error::new(
        io::ErrorKind::TimedOut,
        format!(
            "Steady didn't accept on {} within {}s; see {}",
            socket.display(),
            START_TIMEOUT.as_secs(),
            paths.log().display()
        ),
    ))
}

/// Collects the caller environment to forward into a transient systemd unit via `--setenv`,
/// applying `overrides` (absolutized relative path variables) and stripping internal systemd /
/// upgrade variables and values that cannot be passed in `--setenv`.
pub fn collect_transient_env(
    vars: impl IntoIterator<Item = (OsString, OsString)>,
    overrides: &[(&str, PathBuf)],
) -> BTreeMap<String, String> {
    let mut env_map = BTreeMap::new();
    for (key, value) in vars {
        let (Ok(key), Ok(value)) = (key.into_string(), value.into_string()) else {
            continue;
        };
        if key.is_empty()
            || key.contains(['=', '\0', '\r', '\n'])
            || value.contains(['\0', '\r', '\n'])
            || TRANSIENT_ENV_SKIP.contains(&key.as_str())
        {
            continue;
        }
        env_map.insert(key, value);
    }
    for (key, value) in overrides {
        if let Some(text) = value.to_str()
            && !text.contains(['\0', '\r', '\n'])
        {
            env_map.insert((*key).to_owned(), text.to_owned());
        }
    }
    env_map
}

fn spawn_placed(steady: &Path, rel_overrides: &[(&str, PathBuf)]) -> io::Result<()> {
    #[cfg(target_os = "linux")]
    {
        if has_user_manager(|name| env::var_os(name))
            && let Some(path_var) = env::var_os("PATH")
            && let Some(systemd_run) = find_on_path("systemd-run", &path_var)
        {
            match spawn_systemd_transient(&systemd_run, steady, rel_overrides) {
                Ok(()) => return Ok(()),
                Err(error) => {
                    eprintln!(
                        "steady: systemd-run --user failed ({error}); falling back to setsid"
                    );
                }
            }
        }
    }

    #[cfg(target_os = "macos")]
    let _bootstrap_lock = BOOTSTRAP_LOCK
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    #[cfg(target_os = "macos")]
    let _bootstrap = match attach_per_user_bootstrap() {
        Ok(guard) => Some(guard),
        Err(error) => {
            eprintln!("steady: per-user bootstrap unavailable ({error}); falling back to setsid");
            None
        }
    };

    spawn_detached(steady, rel_overrides)
}

#[cfg(target_os = "linux")]
fn spawn_systemd_transient(
    systemd_run: &Path,
    steady: &Path,
    rel_overrides: &[(&str, PathBuf)],
) -> io::Result<()> {
    let millis = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |since| since.as_millis());
    let now = i64::try_from(millis)
        .ok()
        .and_then(Timestamp::from_unix_millis)
        .expect("the system clock is before the year 10000");
    let id = random::ulid(now)?;
    let unit = format!("steady-run-{id}.service");
    let forwarded = collect_transient_env(env::vars_os(), rel_overrides);

    let mut command = Command::new(systemd_run);
    command
        .arg("--user")
        .arg("--quiet")
        .arg(format!("--unit={unit}"))
        .arg("--description=Steady daemon")
        .arg("--collect")
        .arg("--service-type=simple")
        .arg("--working-directory=/")
        .arg("--property=OOMPolicy=continue")
        .arg("--property=KillMode=process");
    for (key, value) in forwarded {
        command.arg(format!("--setenv={key}={value}"));
    }
    command
        .arg("--")
        .arg(steady)
        .arg("serve")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped());

    let output = command.output()?;
    if output.status.success() {
        return Ok(());
    }
    let stderr = String::from_utf8_lossy(&output.stderr).trim().to_owned();
    Err(io::Error::other(if stderr.is_empty() {
        format!("exited with {}", output.status)
    } else {
        stderr
    }))
}

#[cfg(target_os = "macos")]
static BOOTSTRAP_LOCK: Mutex<()> = Mutex::new(());

#[cfg(target_os = "macos")]
const TASK_BOOTSTRAP_PORT: libc::c_int = 4;

#[cfg(target_os = "macos")]
unsafe extern "C" {
    fn task_get_special_port(
        task: libc::mach_port_t,
        which_port: libc::c_int,
        special_port: *mut libc::mach_port_t,
    ) -> libc::kern_return_t;
    fn task_set_special_port(
        task: libc::mach_port_t,
        which_port: libc::c_int,
        special_port: libc::mach_port_t,
    ) -> libc::kern_return_t;
    fn mach_port_deallocate(
        task: libc::mach_port_t,
        name: libc::mach_port_t,
    ) -> libc::kern_return_t;
}

/// Restores the caller's original `TASK_BOOTSTRAP_PORT` once `spawn_detached` has forked, so
/// in-process callers of [`start`] do not keep a mutated Mach bootstrap namespace.
#[cfg(target_os = "macos")]
struct BootstrapGuard {
    task: libc::mach_port_t,
    previous: libc::mach_port_t,
}

#[cfg(target_os = "macos")]
impl Drop for BootstrapGuard {
    fn drop(&mut self) {
        // SAFETY: `self.previous` is a live Mach send right returned by `task_get_special_port`.
        unsafe {
            let _ = task_set_special_port(self.task, TASK_BOOTSTRAP_PORT, self.previous);
            let _ = mach_port_deallocate(self.task, self.previous);
        }
    }
}

/// Moves this process into the user's per-user Mach bootstrap namespace (the same mechanism
/// `tmux` uses on macOS) so the detached `steady serve` and its holders survive login-session
/// teardown while inheriting the caller's environment.
#[cfg(target_os = "macos")]
fn attach_per_user_bootstrap() -> io::Result<BootstrapGuard> {
    type MachPortT = libc::mach_port_t;
    type KernReturnT = libc::kern_return_t;
    type BootstrapGetRootFn = unsafe extern "C" fn(MachPortT, *mut MachPortT) -> KernReturnT;
    type BootstrapLookUpPerUserFn = unsafe extern "C" fn(
        MachPortT,
        *const libc::c_char,
        libc::uid_t,
        *mut MachPortT,
    ) -> KernReturnT;

    const MACH_PORT_NULL: MachPortT = 0;

    // Resolve private liblaunch SPIs dynamically so builds never hard-link non-SDK symbols.
    // SAFETY: `dlsym` with `RTLD_DEFAULT` and NUL-terminated static C strings is safe.
    let (get_root_ptr, lookup_per_user_ptr) = unsafe {
        (
            libc::dlsym(libc::RTLD_DEFAULT, c"bootstrap_get_root".as_ptr()),
            libc::dlsym(libc::RTLD_DEFAULT, c"bootstrap_look_up_per_user".as_ptr()),
        )
    };
    if get_root_ptr.is_null() || lookup_per_user_ptr.is_null() {
        return Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "macOS per-user bootstrap SPIs unavailable",
        ));
    }
    // SAFETY: function pointers match Apple's liblaunch SPI signatures.
    let bootstrap_get_root: BootstrapGetRootFn = unsafe { std::mem::transmute(get_root_ptr) };
    let bootstrap_look_up_per_user: BootstrapLookUpPerUserFn =
        unsafe { std::mem::transmute(lookup_per_user_ptr) };

    // SAFETY: `mach_task_self` returns the current task's Mach port.
    #[expect(
        deprecated,
        reason = "uses libc's mach_task_self wrapper without adding a mach2 dependency"
    )]
    let task = unsafe { libc::mach_task_self() };
    let mut current_bootstrap: MachPortT = MACH_PORT_NULL;
    // SAFETY: `current_bootstrap` is a valid out-pointer.
    let kr =
        unsafe { task_get_special_port(task, TASK_BOOTSTRAP_PORT, &raw mut current_bootstrap) };
    if kr != libc::KERN_SUCCESS || current_bootstrap == MACH_PORT_NULL {
        return Err(io::Error::other(format!(
            "task_get_special_port(TASK_BOOTSTRAP_PORT) failed: {kr}"
        )));
    }

    let mut root_port: MachPortT = MACH_PORT_NULL;
    // SAFETY: `current_bootstrap` is a valid Mach send right.
    let kr_root = unsafe { bootstrap_get_root(current_bootstrap, &raw mut root_port) };
    if kr_root != libc::KERN_SUCCESS || root_port == MACH_PORT_NULL {
        // SAFETY: release our send right to `current_bootstrap` before failing.
        unsafe {
            let _ = mach_port_deallocate(task, current_bootstrap);
        }
        return Err(io::Error::other(format!(
            "bootstrap_get_root failed: {kr_root}"
        )));
    }

    let mut per_user_port: MachPortT = MACH_PORT_NULL;
    // SAFETY: `root_port` is a valid Mach send right and `getuid()` always succeeds.
    let kr_user = unsafe {
        bootstrap_look_up_per_user(
            root_port,
            std::ptr::null(),
            libc::getuid(),
            &raw mut per_user_port,
        )
    };
    // SAFETY: release our send right to `root_port`.
    unsafe {
        let _ = mach_port_deallocate(task, root_port);
    }
    if kr_user != libc::KERN_SUCCESS || per_user_port == MACH_PORT_NULL {
        // SAFETY: release our send right to `current_bootstrap` before failing.
        unsafe {
            let _ = mach_port_deallocate(task, current_bootstrap);
        }
        return Err(io::Error::other(format!(
            "bootstrap_look_up_per_user failed: {kr_user}"
        )));
    }

    // SAFETY: `per_user_port` is a valid Mach send right for the per-user bootstrap namespace.
    let kr_set = unsafe { task_set_special_port(task, TASK_BOOTSTRAP_PORT, per_user_port) };
    // SAFETY: `task_set_special_port` retains its own reference; release ours.
    unsafe {
        let _ = mach_port_deallocate(task, per_user_port);
    }
    if kr_set != libc::KERN_SUCCESS {
        // SAFETY: release our send right to `current_bootstrap` before failing.
        unsafe {
            let _ = mach_port_deallocate(task, current_bootstrap);
        }
        return Err(io::Error::other(format!(
            "task_set_special_port(TASK_BOOTSTRAP_PORT) failed: {kr_set}"
        )));
    }
    Ok(BootstrapGuard {
        task,
        previous: current_bootstrap,
    })
}

/// Whether something accepts connections on the socket at `path`.
fn accepts(path: &Path) -> bool {
    UnixStream::connect(path).is_ok()
}

/// Runs `<steady> serve` detached: the child calls `setsid` and forks again, the
/// intermediate exits at once, and the grandchild, reparented to init, execs. Its stdio is
/// `/dev/null` and its working directory `/`, so `env` must carry absolute values for any
/// path variable this process had set relative to its own working directory.
fn spawn_detached(steady: &Path, env: &[(&str, PathBuf)]) -> io::Result<()> {
    let mut command = Command::new(steady);
    command
        .arg("serve")
        .envs(env.iter().map(|(name, value)| (name, value)))
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .current_dir("/");
    // SAFETY: the closure runs in the forked child before exec and calls only `setsid`,
    // `fork` and `_exit`, which are async-signal-safe.
    unsafe {
        command.pre_exec(|| {
            if libc::setsid() == -1 {
                return Err(io::Error::last_os_error());
            }
            match libc::fork() {
                -1 => Err(io::Error::last_os_error()),
                0 => Ok(()),
                _ => libc::_exit(0),
            }
        });
    }
    // `spawn` returns once the grandchild has exec'd (or reports why it couldn't), because
    // that is when the last copy of std's error pipe closes.
    let status = command.spawn()?.wait()?;
    if status.success() {
        Ok(())
    } else {
        Err(io::Error::other(format!(
            "detaching steady serve failed: {status}"
        )))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn transient_env_forwards_caller_vars_applies_overrides_and_skips_internal_vars() {
        let vars = vec![
            (
                OsString::from("PATH"),
                OsString::from("/caller/bin:/usr/bin"),
            ),
            (OsString::from("CUSTOM_VAR"), OsString::from("hello")),
            (OsString::from("STEAD_HOME"), OsString::from("rel-home")),
            (
                OsString::from("NOTIFY_SOCKET"),
                OsString::from("/run/notify"),
            ),
            (OsString::from("INVOCATION_ID"), OsString::from("abc")),
            (OsString::from("STEAD_INHERITED_FDS"), OsString::from("3,4")),
            (OsString::from("MULTILINE"), OsString::from("a\nb")),
        ];
        let overrides = [("STEAD_HOME", PathBuf::from("/abs/rel-home"))];
        let env = collect_transient_env(vars, &overrides);
        assert_eq!(
            env.get("PATH").map(String::as_str),
            Some("/caller/bin:/usr/bin")
        );
        assert_eq!(env.get("CUSTOM_VAR").map(String::as_str), Some("hello"));
        assert_eq!(
            env.get("STEAD_HOME").map(String::as_str),
            Some("/abs/rel-home")
        );
        assert!(!env.contains_key("NOTIFY_SOCKET"));
        assert!(!env.contains_key("INVOCATION_ID"));
        assert!(!env.contains_key("STEAD_INHERITED_FDS"));
        assert!(!env.contains_key("MULTILINE"));
    }
}
