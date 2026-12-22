//! `steady serve`: Steady in the foreground. It is the one entry point under systemd,
//! launchd, a container and `steady start`.

use std::fmt;
use std::io::{self, Read};
use std::os::unix::net::UnixStream;
use std::thread;

use tracing::level_filters::LevelFilter;

use crate::build;
use crate::listener::{self, ConnectionHandler};
use crate::lock::{InstanceLock, LockError};
use crate::logging;
use crate::paths::{Paths, current_uid};
use crate::startup::{self, Recovery};

/// `steady serve`'s exit code when another Steady holds the single-instance lock.
/// `stead`'s auto-start treats it as "already running" (EX_TEMPFAIL in sysexits).
pub const ALREADY_RUNNING_EXIT_CODE: i32 = 75;

/// Why `steady serve` stopped.
#[derive(Debug)]
pub enum ServeError {
    /// Another Steady holds the single-instance lock.
    AlreadyRunning,
    /// Anything else, with what Steady was doing.
    Failed(String, io::Error),
}

impl fmt::Display for ServeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ServeError::AlreadyRunning => f.write_str("another Steady is already running"),
            ServeError::Failed(context, error) => write!(f, "cannot {context}: {error}"),
        }
    }
}

impl ServeError {
    /// The process exit code for this error.
    pub fn exit_code(&self) -> i32 {
        match self {
            ServeError::AlreadyRunning => ALREADY_RUNNING_EXIT_CODE,
            ServeError::Failed(..) => 1,
        }
    }
}

fn failed(context: &str) -> impl FnOnce(io::Error) -> ServeError + '_ {
    move |error| ServeError::Failed(context.to_owned(), error)
}

/// Runs Steady in the foreground at `paths`: it makes the directories, takes the
/// single-instance lock, starts the log, then runs the recovery start, whose last phase
/// accepts connections until Steady exits.
pub fn serve(paths: &Paths) -> Result<(), ServeError> {
    paths
        .prepare()
        .map_err(failed("prepare Steady's directories"))?;
    let _lock = match InstanceLock::acquire(&paths.lock()) {
        Ok(lock) => lock,
        Err(LockError::AlreadyRunning) => return Err(ServeError::AlreadyRunning),
        Err(LockError::Io(error)) => {
            return Err(failed("take the single-instance lock")(error));
        }
    };
    logging::init(&paths.log(), LevelFilter::INFO).map_err(failed("open the log"))?;
    let build = build::current();
    tracing::info!(
        version = build.version,
        git_sha = build.git_sha,
        pid = std::process::id(),
        runtime_dir = %paths.runtime.display(),
        data_dir = %paths.data.display(),
        state_dir = %paths.state.display(),
        config_dir = %paths.config.display(),
        "steady starting"
    );
    let mut steady = Steady { paths };
    startup::run(&mut steady).map_err(failed("start"))
}

/// Steady's recovery start. Until the store, settings, holders and Threads land, only
/// accepting does anything.
struct Steady<'a> {
    paths: &'a Paths,
}

impl Recovery for Steady<'_> {
    fn accept(&mut self) -> io::Result<()> {
        let socket = self.paths.socket();
        let listener = listener::bind(&socket)?;
        tracing::info!(socket = %socket.display(), "listening");
        listener::serve(&listener, current_uid(), &mut HoldOpen)
    }
}

/// Keeps each admitted connection open until its peer closes it, discarding what it sends.
/// The server session replaces it once the store lands.
struct HoldOpen;

impl ConnectionHandler for HoldOpen {
    fn handle(&mut self, mut stream: UnixStream) {
        tracing::debug!("connection admitted");
        thread::spawn(move || {
            let _ = io::copy(&mut stream.by_ref(), &mut io::sink());
            tracing::debug!("connection closed");
        });
    }
}
