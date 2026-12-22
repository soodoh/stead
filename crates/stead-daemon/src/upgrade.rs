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
use std::sync::{Arc, OnceLock, PoisonError, RwLock, RwLockReadGuard};

use stead_protocol::Timestamp;
use stead_protocol::handshake::Build;
use stead_protocol::request::{ErrorCode, Outcome, RequestBody, RequestError, ResponseBody};
use stead_protocol::server::{BuildMismatchDecision, DedupeKey};

use crate::database::{Database, dedupe};
use crate::listener;
use crate::lock::InstanceLock;

pub mod descriptors;
pub mod policy;
mod target;

use target::BuildError;

/// Why Steady is still the old one.
#[derive(Debug)]
enum UpgradeError {
    /// The target doesn't run.
    Target(BuildError),
    /// The target isn't of the build it has to be.
    OtherBuild(Build),
    /// This Steady has no listener yet to hand over.
    NotListening,
    /// `execve` failed.
    Exec(io::Error),
}

impl fmt::Display for UpgradeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Target(error) => error.fmt(f),
            Self::OtherBuild(build) => write!(
                f,
                "it is now of build {} ({})",
                build.version, build.git_sha
            ),
            Self::NotListening => f.write_str("Steady is still starting"),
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
}

impl Upgrader {
    /// An upgrader for the Steady that holds `lock`.
    pub fn new(lock: InstanceLock) -> Self {
        Self {
            under_way: RwLock::new(()),
            listener: OnceLock::new(),
            lock,
        }
    }

    /// Takes over the listener that Steady accepts connections from. It is called once.
    pub fn listen(&self, listener: UnixListener) -> &UnixListener {
        self.listener.get_or_init(|| listener)
    }

    /// Holds off an upgrade until the guard is dropped, after waiting for the one under way,
    /// if there is one. Whatever accepts a connection or starts a process holds this.
    ///
    /// The holder may use the database, but must not call this again.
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
    /// recorded just before the `execve`.
    pub fn restart(
        self: &Arc<Self>,
        database: &Database,
        target: PathBuf,
        key: DedupeKey,
        now: Timestamp,
    ) -> rusqlite::Result<Outcome> {
        let _under_way = self
            .under_way
            .write()
            .unwrap_or_else(PoisonError::into_inner);
        let upgrader = Arc::clone(self);
        database.pause(move |paused| {
            if let Some(outcome) = paused.write(|tx| dedupe::current(tx, &key, now))? {
                return Ok(outcome);
            }
            let restarted = Outcome::Result(ResponseBody::SteadyRestarted);
            let error = match target::build_of(&target) {
                Ok(build) => {
                    paused.write(|tx| dedupe::record(tx, &key, now, &restarted))?;
                    upgrader.exec(&target, &build)
                }
                Err(error) => UpgradeError::Target(error),
            };
            tracing::error!(steady = %target.display(), %error, "cannot restart");
            let failed = refuse(
                ErrorCode::RestartFailed,
                format!("cannot restart into {}: {error}", target.display()),
            );
            paused.write(|tx| dedupe::record(tx, &key, now, &failed))?;
            Ok(failed)
        })
    }

    /// Upgrades this Steady, of build `own`, to the build of the local client on `stream` if
    /// [`policy`] says so. It returns only when Steady stays what it is, and the client is
    /// then refused.
    pub fn follow(
        self: &Arc<Self>,
        database: &Database,
        own: &Build,
        client: &Build,
        stream: &UnixStream,
    ) -> BuildMismatchDecision {
        // Asked first, so that no other client makes Steady run anything.
        if !policy::is_newer(client, own) {
            return BuildMismatchDecision::Refuse;
        }
        let peer = match listener::peer_pid(stream).and_then(peer_executable) {
            Ok(peer) => peer,
            Err(error) => {
                tracing::warn!(%error, "cannot tell which program a newer client is");
                return BuildMismatchDecision::Refuse;
            }
        };
        let target = policy::target(&peer);
        let build = {
            let _starting = self.hold_off();
            target::build_of(&target)
        };
        let build = match build {
            Ok(build) => build,
            Err(error) => {
                tracing::warn!(steady = %target.display(), %error, "cannot upgrade to a newer client's Steady");
                return BuildMismatchDecision::Refuse;
            }
        };
        if policy::decide(client, own, &build) == BuildMismatchDecision::Refuse {
            tracing::warn!(
                steady = %target.display(),
                version = build.version,
                git_sha = build.git_sha,
                "a newer client's Steady is of another build than the client"
            );
            return BuildMismatchDecision::Refuse;
        }

        let _under_way = self
            .under_way
            .write()
            .unwrap_or_else(PoisonError::into_inner);
        let upgrader = Arc::clone(self);
        let paused = database.pause(move |_| {
            // The file may have changed since.
            let error = match target::build_of(&target) {
                Ok(now) if now == build => upgrader.exec(&target, &build),
                Ok(now) => UpgradeError::OtherBuild(now),
                Err(error) => UpgradeError::Target(error),
            };
            tracing::error!(steady = %target.display(), %error, "cannot upgrade");
            Ok(())
        });
        if let Err(error) = paused {
            tracing::error!(%error, "cannot pause the database for an upgrade");
        }
        BuildMismatchDecision::Refuse
    }

    /// Replaces this process with `target`, of build `build`, and returns why it couldn't.
    /// Nothing else may be under way.
    fn exec(&self, target: &Path, build: &Build) -> UpgradeError {
        let Some(listener) = self.listener.get() else {
            return UpgradeError::NotListening;
        };
        tracing::info!(
            steady = %target.display(),
            version = build.version,
            git_sha = build.git_sha,
            "upgrading in place"
        );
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
    })
}

fn refuse(code: ErrorCode, message: String) -> Outcome {
    Outcome::Error(RequestError { code, message })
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
