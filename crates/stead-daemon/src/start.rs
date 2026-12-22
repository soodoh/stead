//! `steady start`: starts a detached `steady serve` and returns once its socket accepts.
//!
//! In M1 it detaches on every platform by forking twice around `setsid`, so the new Steady
//! has no controlling terminal and its parent is init. M2 adds the systemd transient unit
//! and the macOS bootstrap.

use std::io;
use std::os::unix::net::UnixStream;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use crate::paths::{self, Paths};

/// How long `steady start` waits for the new Steady's socket to accept.
pub const START_TIMEOUT: Duration = Duration::from_secs(10);
/// How often it tries the socket while waiting.
const POLL_INTERVAL: Duration = Duration::from_millis(20);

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
pub fn start(paths: &Paths, steady: &Path) -> io::Result<Started> {
    let socket = paths.socket();
    if accepts(&socket) {
        return Ok(Started::AlreadyRunning);
    }
    // Made here too, so a directory problem is reported to the caller rather than only
    // to a detached process with no terminal.
    paths.prepare()?;
    spawn_detached(steady, &paths::absolute_relative_variables()?)?;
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
