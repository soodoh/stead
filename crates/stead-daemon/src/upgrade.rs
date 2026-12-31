//! Upgrades in place: Steady replaces itself with another `steady` by `execve`, which keeps
//! its PID, its listener, the single-instance lock and every holder.
//!
//! Two things ask for one: a `steady_restart` request, which names any `steady`, and a local
//! client of a newer build, whose own `steady` Steady then moves to (see [`policy`]).
//!
//! Steady is crash-only, so an upgrade doesn't have to wind anything down. It only waits for
//! what a crash would cost something:
//!
//! 1. It stops accepting connections, which wait in the listener's queue for the new Steady,
//!    and starting processes. One that is being started now would inherit the descriptors, and
//!    a holder whose start is cut short would lose its Turn.
//! 2. It lets the database finish every transaction it was asked for, and start no other.
//! 3. It checks that the target runs, by asking for its build.
//! 4. It hands over the [descriptors] and execs.
//!
//! When any of that fails, everything goes on where it stopped.

use std::fmt;
use std::io;
use std::os::fd::AsFd;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::{
    Arc, OnceLock, PoisonError, RwLock, RwLockReadGuard, RwLockWriteGuard, TryLockError,
};
use std::thread;
use std::time::{Duration, Instant};

use stead_protocol::Timestamp;
use stead_protocol::handshake::Build;
use stead_protocol::request::{ErrorCode, Outcome, RequestBody, RequestError, ResponseBody};
use stead_protocol::server::{BuildMismatchDecision, DedupeKey};

use crate::database::{Database, WriteTx, dedupe};
use crate::keep_awake::Lease;
use crate::listener;
use crate::lock::InstanceLock;
use crate::stop::Shutdown;

pub mod descriptors;
pub mod policy;
mod target;

use target::BuildError;

/// How long an upgrade waits for what holds it off. Starting a Harness takes far less, unless
/// it hangs, which must not hang Steady too. Cloning a repository can take longer, and then the
/// upgrade fails rather than cut it short.
const PATIENCE: Duration = Duration::from_secs(10);
/// How often it looks whether it still has to wait.
const POLL_INTERVAL: Duration = Duration::from_millis(1);

/// Why Steady is still the old one.
#[derive(Debug)]
enum UpgradeError {
    /// Something held the upgrade off for longer than [`PATIENCE`].
    Busy,
    /// The target doesn't run.
    Target(BuildError),
    /// The target isn't of the build it has to be.
    OtherBuild(Build),
    /// This Steady has no listener yet to hand over.
    NotListening,
    /// This Steady is already stopping and must not exec into a new process.
    Stopping,
    /// `execve` failed.
    Exec(io::Error),
}

impl fmt::Display for UpgradeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Busy => f.write_str(
                "something that has to finish first, such as a `project_clone`, is taking too long",
            ),
            Self::Target(error) => error.fmt(f),
            Self::OtherBuild(build) => write!(
                f,
                "it is of another build: {} ({})",
                build.version, build.git_sha
            ),
            Self::NotListening => f.write_str("Steady is still starting"),
            Self::Stopping => f.write_str("Steady is stopping"),
            Self::Exec(error) => write!(f, "cannot exec it: {error}"),
        }
    }
}

/// Upgrades this Steady. It owns what outlives one Steady in the process: the
/// single-instance lock and the listener.
pub struct Upgrader {
    /// Held for reading by whatever an upgrade has to wait for, and for writing by the
    /// upgrade.
    under_way: RwLock<()>,
    listener: OnceLock<UnixListener>,
    lock: InstanceLock,
    awake: Lease,
    shutdown: Option<Arc<Shutdown>>,
}

impl Upgrader {
    /// An upgrader for the Steady that holds `lock`.
    pub fn new(lock: InstanceLock) -> Self {
        Self {
            under_way: RwLock::new(()),
            listener: OnceLock::new(),
            lock,
            awake: Lease::default(),
            shutdown: None,
        }
    }

    /// An upgrader that refuses to `execve` once `shutdown` has started.
    pub fn with_shutdown(lock: InstanceLock, shutdown: Arc<Shutdown>) -> Self {
        Self {
            under_way: RwLock::new(()),
            listener: OnceLock::new(),
            lock,
            awake: Lease::default(),
            shutdown: Some(shutdown),
        }
    }

    fn is_stopping(&self) -> bool {
        self.shutdown
            .as_ref()
            .is_some_and(|shutdown| shutdown.is_stopping())
    }

    /// What keeps the machine awake.
    pub(crate) fn awake(&self) -> &Lease {
        &self.awake
    }

    /// Takes over the listener that Steady accepts connections from. It is called once.
    pub fn listen(&self, listener: UnixListener) -> &UnixListener {
        self.listener.get_or_init(|| listener)
    }

    /// Holds off an upgrade until the guard is dropped, after waiting for the one under way,
    /// if there is one. Whatever accepts a connection, starts a process, writes `steady.toml` or
    /// clones a repository holds this.
    ///
    /// Until then, the caller may use the database, but must not call this again.
    pub fn hold_off(&self) -> RwLockReadGuard<'_, ()> {
        self.under_way
            .read()
            .unwrap_or_else(PoisonError::into_inner)
    }

    /// Answers a `steady_restart` that passed [`check`]. It returns only when the restart
    /// failed, or when the request is a repeat of one that is answered already.
    ///
    /// A repeat is also how the client hears that a restart worked. It never got a response
    /// from the old Steady, so it asks the new one, which finds the response that was
    /// recorded just before the `execve`. So a target that gives its build but then can't
    /// serve still counts as restarted into, should another Steady be started later.
    pub fn restart(
        self: &Arc<Self>,
        database: &Database,
        target: PathBuf,
        key: DedupeKey,
        now: Timestamp,
    ) -> rusqlite::Result<Outcome> {
        let error = match self.begin() {
            Ok(under_way) => {
                if let Some(outcome) = database.write(move |tx| dedupe::current(tx, &key, now))? {
                    return Ok(outcome);
                }
                let restarted = Outcome::Result(ResponseBody::SteadyRestarted);
                self.replace(&under_way, database, target.clone(), None, move |tx| {
                    dedupe::record(tx, &key, now, &restarted)
                })?
            }
            Err(error) => error,
        };
        tracing::error!(steady = %target.display(), %error, "cannot restart");
        let failed = Outcome::Error(RequestError {
            code: ErrorCode::RestartFailed,
            message: format!("cannot restart into {}: {error}", target.display()),
            details: None,
        });
        database.write(move |tx| {
            dedupe::record(tx, &key, now, &failed)?;
            Ok(failed)
        })
    }

    /// Upgrades this Steady, of build `own`, to the build of the local client on `stream` if
    /// [`policy`] says so. It returns only when Steady stays what it is, and the client must
    /// then be refused.
    pub fn follow(
        self: &Arc<Self>,
        database: &Database,
        own: &Build,
        client: &Build,
        stream: &UnixStream,
    ) {
        // Asked first, so that no other client makes Steady run anything.
        if !policy::is_newer(client, own) {
            return;
        }
        let peer = match listener::peer_pid(stream).and_then(peer_executable) {
            Ok(peer) => peer,
            Err(error) => {
                tracing::warn!(%error, "cannot tell which program a newer client is");
                return;
            }
        };
        let target = policy::target(&peer);
        let build = {
            let _starting = self.hold_off();
            target::build_of(&target)
        };
        let error = match build {
            Ok(build) if policy::decide(client, own, &build) == BuildMismatchDecision::ReExec => {
                let replaced = self.begin().map(|under_way| {
                    self.replace(
                        &under_way,
                        database,
                        target.clone(),
                        Some(build),
                        |_| Ok(()),
                    )
                });
                match replaced {
                    Ok(Ok(error)) | Err(error) => error,
                    Ok(Err(error)) => {
                        tracing::error!(%error, "the database failed before an upgrade");
                        return;
                    }
                }
            }
            Ok(build) => UpgradeError::OtherBuild(build),
            Err(error) => UpgradeError::Target(error),
        };
        tracing::error!(steady = %target.display(), %error, "cannot upgrade to a newer client's Steady");
    }

    /// Waits until nothing holds an upgrade off, and keeps it so until the guard is dropped.
    ///
    /// It doesn't queue for the lock, because connections would then wait behind it for as
    /// long as it does.
    fn begin(&self) -> Result<RwLockWriteGuard<'_, ()>, UpgradeError> {
        let deadline = Instant::now() + PATIENCE;
        loop {
            if self.is_stopping() {
                return Err(UpgradeError::Stopping);
            }
            match self.under_way.try_write() {
                Ok(guard) => {
                    if self.is_stopping() {
                        return Err(UpgradeError::Stopping);
                    }
                    return Ok(guard);
                }
                Err(TryLockError::Poisoned(poisoned)) => return Ok(poisoned.into_inner()),
                Err(TryLockError::WouldBlock) if Instant::now() >= deadline => {
                    return Err(UpgradeError::Busy);
                }
                Err(TryLockError::WouldBlock) => thread::sleep(POLL_INTERVAL),
            }
        }
    }

    /// Runs `work` while an upgrade is under way, asserts that it can't finish before the upgrade
    /// is over, and returns what it then returns. It is for tests of what starts a process.
    #[cfg(test)]
    pub(crate) fn assert_waits_for_an_upgrade<T: Send>(
        &self,
        work: impl FnOnce() -> T + Send,
    ) -> T {
        let under_way = self.begin().expect("nothing holds an upgrade off");
        thread::scope(|scope| {
            let work = scope.spawn(work);
            thread::sleep(Duration::from_millis(300));
            assert!(!work.is_finished(), "it didn't wait for the upgrade");
            drop(under_way);
            work.join().unwrap()
        })
    }

    /// Takes the steps of an upgrade into `target`, which must be of the `expected` build if
    /// there is one, and returns why it failed. `last_change` is the last transaction before
    /// the `execve`. An `Err` means the database failed.
    fn replace(
        self: &Arc<Self>,
        _under_way: &RwLockWriteGuard<'_, ()>,
        database: &Database,
        target: PathBuf,
        expected: Option<Build>,
        last_change: impl FnOnce(&mut WriteTx<'_>) -> rusqlite::Result<()> + Send + 'static,
    ) -> rusqlite::Result<UpgradeError> {
        let upgrader = Arc::clone(self);
        database.pause(move |paused| {
            let build = match target::build_of(&target) {
                Ok(build) => build,
                Err(error) => return Ok(UpgradeError::Target(error)),
            };
            if expected.is_some_and(|expected| expected != build) {
                return Ok(UpgradeError::OtherBuild(build));
            }
            paused.write(last_change)?;
            Ok(upgrader.exec(&target, &build))
        })
    }

    /// Replaces this process with `target`, of build `build`, and returns why it couldn't.
    /// Nothing else may be under way.
    fn exec(&self, target: &Path, build: &Build) -> UpgradeError {
        if self.is_stopping() {
            return UpgradeError::Stopping;
        }
        let Some(listener) = self.listener.get() else {
            return UpgradeError::NotListening;
        };
        tracing::info!(
            steady = %target.display(),
            version = build.version,
            git_sha = build.git_sha,
            "upgrading in place"
        );
        // The new Steady has this pid, so it couldn't tell that the child is there.
        let _asleep = self.awake.suspend();
        match descriptors::exec_serve(target, self.lock.as_fd(), listener.as_fd()) {
            Ok(never) => match never {},
            Err(error) => UpgradeError::Exec(error),
        }
    }
}

/// Why the `steady_restart` `body` is wrong in itself, if it is.
pub fn check(body: &RequestBody) -> Option<RequestError> {
    let RequestBody::SteadyRestart { path } = body else {
        return None;
    };
    (!Path::new(path).is_absolute()).then(|| RequestError {
        code: ErrorCode::InvalidSteadyPath,
        message: "the path of the `steady` to run is empty or isn't absolute".to_owned(),
        details: None,
    })
}

/// The executable that the process `pid` runs.
#[cfg(any(target_os = "linux", target_os = "android"))]
fn peer_executable(pid: libc::pid_t) -> io::Result<PathBuf> {
    std::fs::read_link(format!("/proc/{pid}/exe"))
}

/// The executable that the process `pid` runs.
#[cfg(target_vendor = "apple")]
fn peer_executable(pid: libc::pid_t) -> io::Result<PathBuf> {
    use std::os::unix::ffi::OsStringExt;

    let mut path = vec![0_u8; libc::PROC_PIDPATHINFO_MAXSIZE as usize];
    // SAFETY: `path` is valid for writes of its length, which is what the call is told.
    let len = unsafe { libc::proc_pidpath(pid, path.as_mut_ptr().cast(), path.len() as u32) };
    if len <= 0 {
        return Err(io::Error::last_os_error());
    }
    path.truncate(len as usize);
    Ok(std::ffi::OsString::from_vec(path).into())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_peer_executable_is_the_program_on_the_other_end() {
        let (stream, _peer) = UnixStream::pair().unwrap();
        let peer = listener::peer_pid(&stream)
            .and_then(peer_executable)
            .unwrap();
        assert_eq!(
            peer.canonicalize().unwrap(),
            std::env::current_exe().unwrap().canonicalize().unwrap()
        );
    }

    #[test]
    fn a_restart_needs_an_absolute_path() {
        for path in ["", " ", "steady", "./steady"] {
            let error = check(&RequestBody::SteadyRestart {
                path: path.to_owned(),
            });
            assert_eq!(
                error.unwrap().code,
                ErrorCode::InvalidSteadyPath,
                "{path:?}"
            );
        }
        let absolute = RequestBody::SteadyRestart {
            path: "/bin/steady".to_owned(),
        };
        assert_eq!(check(&absolute), None);
        assert_eq!(check(&RequestBody::ThreadList), None);
    }
}
